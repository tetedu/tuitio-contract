#![no_std]
//! # Tuition Escrow
//!
//! Holds sponsor funds and releases them, one academic term at a time, only to
//! an institution that `institution-registry` marks `Verified`.
//!
//! ## Why the beneficiary never holds the principal
//!
//! The problem this contract exists to solve is leakage: education money sent
//! to a household arrives as general cash and gets spent on more urgent needs.
//! So the student is recorded as `beneficiary` for attribution, but the only
//! address that can ever receive escrowed funds is the institution's registered
//! payout address.
//!
//! ## The attestation conflict, stated plainly
//!
//! The institution both attests that a term happened and is the payee. That is
//! a genuine conflict of interest and this contract does not pretend to remove
//! it. It constrains it three ways:
//!
//! 1. Attesting does not move money. It starts a `dispute_window` timer.
//! 2. The sponsor can dispute inside that window, freezing the term.
//! 3. Registry verification gates who may be named at all, and suspension
//!    blocks release because `payout_of` traps for a suspended institution.
//!
//! A suspended institution's attested term therefore cannot be released. The
//! sponsor disputes it and a dispute tier refunds it — funds are never stranded.
//!
//! ## Graduated dispute authority
//!
//! A disputed term enters tier 1. If the configured automatic rule cannot
//! resolve it, either party may escalate to a designated mediator (tier 2) and
//! then to the N-of-M multi-signature authority (tier 3). Tiers only move
//! forward, each has its own deadline, and tier 3 is the only tier that can
//! release funds without either the automatic rule or a single mediator.

mod errors;
mod events;
mod registry;
mod types;

#[cfg(test)]
mod negative_test;
#[cfg(test)]
mod property_test;
#[cfg(test)]
mod test;

pub use errors::EscrowError;
pub use registry::{RegistryClient, RegistryInterface};
pub use types::{
    Amendment, Analytics, Config, DataKey, Dispute, DisputeTier, DisputeTierConfig, Grant,
    GrantSettings, GrantStatus, MultiSigConfig, MultiSigProposal, Operation, Term, TermStatus,
    AMENDMENT_TTL, DEFAULT_PROPOSAL_TTL, MAX_EVIDENCE_HASH_LEN, MAX_SIGNERS,
};

use soroban_sdk::{contract, contractimpl, token, Address, Env, String, Vec};

const DAY_IN_LEDGERS: u32 = 17_280;
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Most grants a single `sweep` will settle.
const MAX_SWEEP: u32 = 20;
/// Grants outlive the instance bump cadence; a multi-year degree is in scope.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;
/// Maximum grants a single prune call will inspect.
const MAX_PRUNE: u32 = 20;

const DEFAULT_TIER1_TIMEOUT: u64 = 3 * 24 * 60 * 60;
const DEFAULT_TIER2_TIMEOUT: u64 = 7 * 24 * 60 * 60;
const DEFAULT_TIER3_TIMEOUT: u64 = 14 * 24 * 60 * 60;

#[contract]
pub struct TuitionEscrow;

#[contractimpl]
impl TuitionEscrow {
    /// Configures the escrow with a single signer. Callable once.
    ///
    /// This legacy entry point preserves deployment compatibility: the admin
    /// becomes the sole signer of a 1-of-1 authority. Use
    /// [`Self::initialize_multisig`] for an N-of-M deployment.
    pub fn initialize(
        env: Env,
        admin: Address,
        registry: Address,
        dispute_window: u64,
    ) -> Result<(), EscrowError> {
        let mut signers = Vec::new(&env);
        signers.push_back(admin.clone());
        Self::initialize_state(&env, admin, registry, dispute_window, signers, 1)
    }

    /// Configures the escrow with an N-of-M signer set. Callable once.
    ///
    /// `threshold` must be non-zero and no larger than the number of distinct
    /// `signers`. The first signer is mirrored into the legacy `Config.admin`
    /// field so older clients keep reading a meaningful address.
    pub fn initialize_multisig(
        env: Env,
        registry: Address,
        dispute_window: u64,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), EscrowError> {
        let admin = signers.first().ok_or(EscrowError::InvalidSignerSet)?;
        Self::initialize_state(
            &env,
            admin,
            registry.clone(),
            dispute_window,
            signers.clone(),
            threshold,
        )?;
        events::MultiSigInitialized {
            signers,
            threshold,
            initialized_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Creates a grant and pulls the full commitment into escrow.
    ///
    /// Transfers `term_amount * terms_total` from `sponsor` to this contract,
    /// so a grant is fully collateralised from the moment it exists.
    ///
    /// Authorises: `sponsor`.
    pub fn create_grant(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        terms_total: u32,
    ) -> Result<u64, EscrowError> {
        Self::require_not_paused(&env)?;
        sponsor.require_auth();
        let config = Self::config(&env)?;

        if term_amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if terms_total == 0 {
            return Err(EscrowError::InvalidTermCount);
        }

        let registry_client = RegistryClient::new(&env, &config.registry);
        if !registry_client.is_verified(&institution) {
            return Err(EscrowError::InstitutionNotVerified);
        }

        let total = term_amount
            .checked_mul(i128::from(terms_total))
            .ok_or(EscrowError::Overflow)?;

        token::TokenClient::new(&env, &token_id).transfer(
            &sponsor,
            env.current_contract_address(),
            &total,
        );

        let grant_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextGrantId)
            .unwrap_or(0);
        let grant = Grant {
            sponsor: sponsor.clone(),
            beneficiary: beneficiary.clone(),
            institution: institution.clone(),
            token: token_id.clone(),
            term_amount,
            terms_total,
            next_term: 0,
            status: GrantStatus::Active,
            created_at: env.ledger().timestamp(),
            total_released: 0,
            total_refunded: 0,
            total_disputed: 0,
        };
        Self::put_grant(&env, grant_id, &grant);
        Self::put_grant_settings(
            &env,
            grant_id,
            &GrantSettings {
                dispute_window: config.dispute_window,
                expires_at: 0,
            },
        );
        let beneficiary_key = DataKey::BeneficiaryGrants(beneficiary.clone());
        let mut beneficiary_grants: Vec<u64> = env
            .storage()
            .persistent()
            .get(&beneficiary_key)
            .unwrap_or_else(|| Vec::new(&env));
        beneficiary_grants.push_back(grant_id);
        env.storage()
            .persistent()
            .set(&beneficiary_key, &beneficiary_grants);
        env.storage().persistent().extend_ttl(
            &beneficiary_key,
            ENTRY_TTL_THRESHOLD,
            ENTRY_TTL_EXTEND,
        );
        env.storage()
            .instance()
            .set(&DataKey::NextGrantId, &(grant_id + 1));
        Self::add_locked(&env, total)?;
        Self::change_active_grants(&env, 1)?;
        Self::bump_instance(&env);

        events::GrantCreated {
            grant_id,
            sponsor,
            institution,
            beneficiary,
            token: token_id,
            term_amount,
            terms_total,
            total_funded: total,
        }
        .publish(&env);

        Ok(grant_id)
    }

    /// Records that the beneficiary completed a term, starting the dispute
    /// window. Moves no funds.
    ///
    /// Terms must be attested in order. An optional off-chain proof hash can be
    /// attached for audit.
    ///
    /// Authorises: the grant's `institution` address.
    pub fn attest_term(
        env: Env,
        grant_id: u64,
        term_index: u32,
        evidence_hash: Option<String>,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let config = Self::config(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.institution.require_auth();

        if let Some(hash) = &evidence_hash {
            if hash.is_empty() || hash.len() > MAX_EVIDENCE_HASH_LEN {
                return Err(EscrowError::InvalidEvidenceHash);
            }
        }

        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;
        if term_index != grant.next_term {
            return Err(EscrowError::OutOfOrderTerm);
        }

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Pending {
            return Err(EscrowError::TermNotPending);
        }

        let settings = Self::grant_settings(&env, grant_id, &config);
        let now = env.ledger().timestamp();
        if settings.expires_at != 0 && now > settings.expires_at {
            return Err(EscrowError::GrantExpired);
        }
        let release_after = now
            .checked_add(settings.dispute_window)
            .ok_or(EscrowError::Overflow)?;

        term.status = TermStatus::Attested;
        term.attested_at = now;
        term.release_after = release_after;
        term.evidence_hash = evidence_hash.clone();
        Self::put_term(&env, grant_id, term_index, &term);

        events::TermAttested {
            grant_id,
            term_index,
            institution: grant.institution,
            attested_at: now,
            release_after,
            evidence_hash,
        }
        .publish(&env);
        Ok(())
    }

    /// Pays one attested term to the institution's payout address.
    ///
    /// Permissionless on purpose: once the dispute window has elapsed without
    /// objection, the transfer is owed.
    pub fn release_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Attested {
            return Err(EscrowError::TermNotAttested);
        }
        let now = env.ledger().timestamp();
        if now < term.release_after {
            return Err(EscrowError::DisputeWindowOpen);
        }

        let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
        Self::pay(&env, &grant.token, &payout, grant.term_amount);

        term.status = TermStatus::Released;
        Self::put_term(&env, grant_id, term_index, &term);
        grant.total_released = grant
            .total_released
            .checked_add(grant.term_amount)
            .ok_or(EscrowError::Overflow)?;
        Self::record_release(&env, grant.term_amount, now, term.attested_at)?;
        Self::advance(&env, grant_id, &mut grant)?;

        events::TermReleased {
            grant_id,
            term_index,
            payout,
            amount: grant.term_amount,
        }
        .publish(&env);
        Ok(())
    }

    /// Settles every grant in `grant_ids` whose current term is attested and
    /// past its dispute window. Returns how many terms were released.
    pub fn sweep(env: Env, grant_ids: Vec<u64>) -> Result<u32, EscrowError> {
        Self::require_not_paused(&env)?;
        let config = Self::config(&env)?;
        if grant_ids.len() > MAX_SWEEP {
            return Err(EscrowError::BatchTooLarge);
        }

        let now = env.ledger().timestamp();
        let registry = RegistryClient::new(&env, &config.registry);
        let mut released: u32 = 0;

        for grant_id in grant_ids.iter() {
            let mut grant = match Self::get_grant_or_err(&env, grant_id) {
                Ok(g) => g,
                Err(_) => continue,
            };
            if grant.status != GrantStatus::Active {
                continue;
            }
            let term_index = grant.next_term;
            if term_index >= grant.terms_total {
                continue;
            }
            let mut term = Self::load_term(&env, grant_id, term_index);
            if term.status != TermStatus::Attested || now < term.release_after {
                continue;
            }

            let payout = match registry.try_payout_of(&grant.institution) {
                Ok(Ok(address)) => address,
                _ => continue,
            };

            Self::pay(&env, &grant.token, &payout, grant.term_amount);
            term.status = TermStatus::Released;
            Self::put_term(&env, grant_id, term_index, &term);
            grant.total_released = grant
                .total_released
                .checked_add(grant.term_amount)
                .ok_or(EscrowError::Overflow)?;
            Self::record_release(&env, grant.term_amount, now, term.attested_at)?;
            Self::advance(&env, grant_id, &mut grant)?;

            events::TermReleased {
                grant_id,
                term_index,
                payout,
                amount: grant.term_amount,
            }
            .publish(&env);
            released += 1;
        }

        Ok(released)
    }

    /// Freezes an attested term before its window closes and opens tier 1 of
    /// the dispute process.
    ///
    /// Authorises: the grant's `sponsor`.
    pub fn dispute_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.sponsor.require_auth();

        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Attested {
            return Err(EscrowError::TermNotAttested);
        }
        let now = env.ledger().timestamp();
        if now >= term.release_after {
            return Err(EscrowError::DisputeWindowClosed);
        }

        let tiers = Self::tier_config(&env)?;
        let deadline = now
            .checked_add(tiers.tier1_timeout)
            .ok_or(EscrowError::Overflow)?;

        term.status = TermStatus::Disputed;
        Self::put_term(&env, grant_id, term_index, &term);
        grant.total_disputed = grant
            .total_disputed
            .checked_add(grant.term_amount)
            .ok_or(EscrowError::Overflow)?;
        Self::put_grant(&env, grant_id, &grant);
        Self::put_dispute(
            &env,
            grant_id,
            term_index,
            &Dispute {
                tier: DisputeTier::Tier1,
                opened_at: now,
                deadline,
                mediator: None,
                escalated_at: 0,
                resolved: false,
            },
        );

        events::TermDisputed {
            grant_id,
            term_index,
            sponsor: grant.sponsor,
            disputed_at: now,
        }
        .publish(&env);
        Ok(())
    }

    /// Legacy single-signer dispute resolution.
    ///
    /// Retained so existing 1-of-1 deployments keep working. It is refused
    /// whenever the configured threshold is greater than one: those deployments
    /// must resolve through a tier-3 multi-signature proposal.
    ///
    /// Authorises: the sole configured signer.
    pub fn resolve_dispute(
        env: Env,
        grant_id: u64,
        term_index: u32,
        release: bool,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let multisig = Self::multisig(&env)?;
        if multisig.threshold != 1 {
            return Err(EscrowError::MultiSigRequired);
        }
        let admin = multisig
            .signers
            .first()
            .ok_or(EscrowError::InvalidSignerSet)?;
        admin.require_auth();
        // Pre-upgrade disputes have no tier record; treat those as tier 1.
        if let Some(dispute) = env
            .storage()
            .persistent()
            .get::<_, Dispute>(&DataKey::Dispute(grant_id, term_index))
        {
            if dispute.tier != DisputeTier::Tier1 {
                return Err(EscrowError::InvalidDisputeTier);
            }
        }
        Self::settle_dispute(&env, grant_id, term_index, release, None, None)
    }

    /// Withdraws every unsettled term and closes the grant.
    ///
    /// Authorises: the grant's `sponsor`.
    pub fn cancel_grant(env: Env, grant_id: u64) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.sponsor.require_auth();
        Self::require_active(&grant)?;

        if grant.next_term < grant.terms_total {
            let current = Self::load_term(&env, grant_id, grant.next_term);
            if current.status != TermStatus::Pending {
                return Err(EscrowError::SettlementInFlight);
            }
        }

        let remaining_terms = grant
            .terms_total
            .checked_sub(grant.next_term)
            .ok_or(EscrowError::Overflow)?;
        let refund = grant
            .term_amount
            .checked_mul(i128::from(remaining_terms))
            .ok_or(EscrowError::Overflow)?;

        if refund > 0 {
            Self::pay(&env, &grant.token, &grant.sponsor, refund);
        }

        grant.total_refunded = grant
            .total_refunded
            .checked_add(refund)
            .ok_or(EscrowError::Overflow)?;
        grant.status = GrantStatus::Cancelled;
        let total_released = grant.total_released;
        let total_refunded = grant.total_refunded;
        Self::record_refund(&env, refund)?;
        Self::change_active_grants(&env, -1)?;
        Self::put_grant(&env, grant_id, &grant);

        events::GrantCancelled {
            grant_id,
            sponsor: grant.sponsor,
            terms_refunded: remaining_terms,
            amount_refunded: refund,
        }
        .publish(&env);
        events::GrantLifecycleComplete {
            grant_id,
            status: GrantStatus::Cancelled,
            total_released,
            total_refunded,
        }
        .publish(&env);
        Ok(())
    }

    /// Removes completed or cancelled grant records from persistent storage.
    pub fn prune(env: Env, grant_ids: Vec<u64>) -> Result<u32, EscrowError> {
        Self::config(&env)?;
        if grant_ids.len() > MAX_PRUNE {
            return Err(EscrowError::BatchTooLarge);
        }

        let mut pruned: u32 = 0;
        for grant_id in grant_ids.iter() {
            let key = DataKey::Grant(grant_id);
            let grant: Option<Grant> = env.storage().persistent().get(&key);
            let Some(grant) = grant else {
                continue;
            };
            if grant.status == GrantStatus::Active {
                continue;
            }

            env.storage().persistent().remove(&key);
            env.storage()
                .persistent()
                .remove(&DataKey::GrantSettings(grant_id));
            let beneficiary_key = DataKey::BeneficiaryGrants(grant.beneficiary.clone());
            if let Some(ids) = env
                .storage()
                .persistent()
                .get::<_, Vec<u64>>(&beneficiary_key)
            {
                let mut remaining = Vec::new(&env);
                for id in ids.iter() {
                    if id != grant_id {
                        remaining.push_back(id);
                    }
                }
                if remaining.is_empty() {
                    env.storage().persistent().remove(&beneficiary_key);
                } else {
                    env.storage().persistent().set(&beneficiary_key, &remaining);
                    env.storage().persistent().extend_ttl(
                        &beneficiary_key,
                        ENTRY_TTL_THRESHOLD,
                        ENTRY_TTL_EXTEND,
                    );
                }
            }
            events::GrantPruned { grant_id }.publish(&env);
            pruned += 1;
        }

        Self::bump_instance(&env);
        Ok(pruned)
    }

    // ----- multi-signature governance ---------------------------------------

    /// Creates a privileged-operation proposal. The proposer's approval is
    /// recorded immediately.
    ///
    /// Authorises: `proposer`, who must be an authorized signer.
    pub fn propose_operation(
        env: Env,
        proposer: Address,
        operation: Operation,
    ) -> Result<u64, EscrowError> {
        let multisig = Self::require_signer(&env, &proposer)?;
        let now = env.ledger().timestamp();
        let proposal_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextProposalId)
            .unwrap_or(0);
        let deadline = now
            .checked_add(multisig.proposal_ttl)
            .ok_or(EscrowError::Overflow)?;
        let mut approvals = Vec::new(&env);
        approvals.push_back(proposer.clone());

        let proposal = MultiSigProposal {
            id: proposal_id,
            operation: operation.clone(),
            proposer: proposer.clone(),
            approvals,
            created_at: now,
            deadline,
            epoch: multisig.epoch,
            executed: false,
            cancelled: false,
        };
        Self::put_proposal(&env, &proposal);
        env.storage()
            .instance()
            .set(&DataKey::NextProposalId, &(proposal_id + 1));
        Self::bump_instance(&env);

        events::OperationProposed {
            proposal_id,
            proposer,
            operation,
            deadline,
            created_at: now,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Adds a distinct signer's approval to a proposal.
    ///
    /// Authorises: `approver`, who must be an authorized signer.
    pub fn approve_operation(
        env: Env,
        approver: Address,
        proposal_id: u64,
    ) -> Result<(), EscrowError> {
        let multisig = Self::require_signer(&env, &approver)?;
        let mut proposal = Self::get_proposal_or_err(&env, proposal_id)?;
        Self::require_proposal_live(&env, &proposal, &multisig)?;

        let mut index = 0;
        while index < proposal.approvals.len() {
            if let Some(existing) = proposal.approvals.get(index) {
                if existing == approver {
                    return Err(EscrowError::AlreadyApproved);
                }
            }
            index += 1;
        }
        proposal.approvals.push_back(approver.clone());
        let approvals = proposal.approvals.len();
        Self::put_proposal(&env, &proposal);

        events::OperationApproved {
            proposal_id,
            approver,
            approvals,
            threshold: multisig.threshold,
            approved_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Executes a proposal once at least `threshold` distinct signers approved.
    ///
    /// Authorises: `executor`, who must be an authorized signer in the current
    /// epoch.
    pub fn execute_operation(
        env: Env,
        executor: Address,
        proposal_id: u64,
    ) -> Result<(), EscrowError> {
        let multisig = Self::require_signer(&env, &executor)?;
        let mut proposal = Self::get_proposal_or_err(&env, proposal_id)?;
        Self::require_proposal_live(&env, &proposal, &multisig)?;
        if proposal.approvals.len() < multisig.threshold {
            return Err(EscrowError::ThresholdNotMet);
        }

        // Mark executed before dispatching. A reentrant call through a token
        // transfer sees a consumed proposal; a failure reverts this write too.
        proposal.executed = true;
        Self::put_proposal(&env, &proposal);
        let operation = proposal.operation.clone();
        Self::apply_operation(&env, &executor, &operation, proposal_id)?;

        events::OperationExecuted {
            proposal_id,
            executor,
            executed_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraws a proposal. Any authorized signer may cancel, which cannot
    /// bypass the threshold: it only prevents execution.
    pub fn cancel_operation(
        env: Env,
        canceller: Address,
        proposal_id: u64,
    ) -> Result<(), EscrowError> {
        let _multisig = Self::require_signer(&env, &canceller)?;
        let mut proposal = Self::get_proposal_or_err(&env, proposal_id)?;
        if proposal.executed {
            return Err(EscrowError::ProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(EscrowError::ProposalCancelled);
        }
        proposal.cancelled = true;
        Self::put_proposal(&env, &proposal);

        events::OperationCancelled {
            proposal_id,
            canceller,
            cancelled_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    // ----- tiered dispute escalation ----------------------------------------

    /// Moves a tier-1 dispute to the designated mediator.
    ///
    /// Authorises: the grant's sponsor or institution. The tier-1 deadline must
    /// have elapsed, and a mediator must be configured.
    pub fn escalate_to_mediator(
        env: Env,
        actor: Address,
        grant_id: u64,
        term_index: u32,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        actor.require_auth();
        Self::require_grant_party(&grant, &actor)?;

        let mut dispute = Self::get_dispute_or_err(&env, grant_id, term_index)?;
        if dispute.resolved {
            return Err(EscrowError::DisputeAlreadyResolved);
        }
        if dispute.tier != DisputeTier::Tier1 {
            return Err(EscrowError::InvalidDisputeTier);
        }
        let now = env.ledger().timestamp();
        if now < dispute.deadline {
            return Err(EscrowError::TierDeadlineNotReached);
        }
        let tiers = Self::tier_config(&env)?;
        let mediator = tiers.mediator.ok_or(EscrowError::NoMediatorConfigured)?;
        let deadline = now
            .checked_add(tiers.tier2_timeout)
            .ok_or(EscrowError::Overflow)?;

        dispute.tier = DisputeTier::Tier2;
        dispute.mediator = Some(mediator);
        dispute.deadline = deadline;
        dispute.escalated_at = now;
        Self::put_dispute(&env, grant_id, term_index, &dispute);

        events::DisputeEscalated {
            grant_id,
            term_index,
            from_tier: DisputeTier::Tier1,
            to_tier: DisputeTier::Tier2,
            actor,
            deadline,
            escalated_at: now,
        }
        .publish(&env);
        Ok(())
    }

    /// Moves a dispute to the N-of-M authority.
    ///
    /// From tier 1 this is allowed only after the tier-1 deadline and only when
    /// no mediator is configured. From tier 2 it is allowed after the mediator
    /// deadline, by either grant party or the assigned mediator.
    pub fn escalate_to_admin(
        env: Env,
        actor: Address,
        grant_id: u64,
        term_index: u32,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        actor.require_auth();
        let tiers = Self::tier_config(&env)?;
        let mut dispute = Self::get_dispute_or_err(&env, grant_id, term_index)?;
        if dispute.resolved {
            return Err(EscrowError::DisputeAlreadyResolved);
        }
        let now = env.ledger().timestamp();
        let from_tier = dispute.tier;
        match from_tier {
            DisputeTier::Tier1 => {
                if now < dispute.deadline {
                    return Err(EscrowError::TierDeadlineNotReached);
                }
                if tiers.mediator.is_some() {
                    return Err(EscrowError::MediatorRequired);
                }
                Self::require_grant_party(&grant, &actor)?;
            }
            DisputeTier::Tier2 => {
                if now < dispute.deadline {
                    return Err(EscrowError::TierDeadlineNotReached);
                }
                let is_party = actor == grant.sponsor || actor == grant.institution;
                let is_mediator = dispute.mediator.as_ref() == Some(&actor);
                if !is_party && !is_mediator {
                    return Err(EscrowError::NotGrantParty);
                }
            }
            DisputeTier::Tier3 => return Err(EscrowError::InvalidDisputeTier),
        }

        let deadline = now
            .checked_add(tiers.tier3_timeout)
            .ok_or(EscrowError::Overflow)?;
        dispute.tier = DisputeTier::Tier3;
        dispute.deadline = deadline;
        dispute.escalated_at = now;
        Self::put_dispute(&env, grant_id, term_index, &dispute);

        events::DisputeEscalated {
            grant_id,
            term_index,
            from_tier,
            to_tier: DisputeTier::Tier3,
            actor,
            deadline,
            escalated_at: now,
        }
        .publish(&env);
        Ok(())
    }

    /// Permissionless tier-1 automatic resolution.
    ///
    /// Applies the configured outcome once the tier-1 deadline has elapsed, but
    /// only when the term amount is within the automatic-resolution ceiling. A
    /// release outcome additionally requires the institution to remain verified
    /// and payable. Anything else must be escalated.
    pub fn resolve_tier1(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let tiers = Self::tier_config(&env)?;
        let dispute = Self::get_dispute_or_err(&env, grant_id, term_index)?;
        if dispute.resolved {
            return Err(EscrowError::DisputeAlreadyResolved);
        }
        if dispute.tier != DisputeTier::Tier1 {
            return Err(EscrowError::InvalidDisputeTier);
        }
        let now = env.ledger().timestamp();
        if now < dispute.deadline {
            return Err(EscrowError::TierDeadlineNotReached);
        }

        let grant = Self::get_grant_or_err(&env, grant_id)?;
        if grant.term_amount > tiers.tier1_max_auto_amount {
            return Err(EscrowError::Tier1RequiresReview);
        }
        if tiers.tier1_outcome_release {
            let config = Self::config(&env)?;
            let registry = RegistryClient::new(&env, &config.registry);
            if !matches!(registry.try_payout_of(&grant.institution), Ok(Ok(_))) {
                return Err(EscrowError::Tier1RequiresReview);
            }
        }

        Self::settle_dispute(
            &env,
            grant_id,
            term_index,
            tiers.tier1_outcome_release,
            Some(DisputeTier::Tier1),
            None,
        )
    }

    /// Resolves a tier-2 dispute by the assigned mediator.
    ///
    /// Authorises: the mediator stored when the dispute entered tier 2. The
    /// resolution must happen before the tier-2 deadline.
    pub fn resolve_tier2(
        env: Env,
        mediator: Address,
        grant_id: u64,
        term_index: u32,
        release: bool,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let dispute = Self::get_dispute_or_err(&env, grant_id, term_index)?;
        if dispute.resolved {
            return Err(EscrowError::DisputeAlreadyResolved);
        }
        if dispute.tier != DisputeTier::Tier2 {
            return Err(EscrowError::InvalidDisputeTier);
        }
        let assigned = dispute
            .mediator
            .clone()
            .ok_or(EscrowError::NoMediatorConfigured)?;
        mediator.require_auth();
        if mediator != assigned {
            return Err(EscrowError::NotMediator);
        }
        let now = env.ledger().timestamp();
        if now >= dispute.deadline {
            return Err(EscrowError::TierDeadlineExpired);
        }

        Self::settle_dispute(
            &env,
            grant_id,
            term_index,
            release,
            Some(DisputeTier::Tier2),
            Some(mediator),
        )
    }

    /// Permissionless refund after the tier-3 multi-signature deadline passes.
    ///
    /// This is the conservative default for an unresolved final-tier dispute:
    /// funds return to the sponsor rather than remaining frozen indefinitely.
    pub fn resolve_tier3_default(
        env: Env,
        grant_id: u64,
        term_index: u32,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let dispute = Self::get_dispute_or_err(&env, grant_id, term_index)?;
        if dispute.resolved {
            return Err(EscrowError::DisputeAlreadyResolved);
        }
        if dispute.tier != DisputeTier::Tier3 {
            return Err(EscrowError::InvalidDisputeTier);
        }
        if env.ledger().timestamp() < dispute.deadline {
            return Err(EscrowError::TierDeadlineNotReached);
        }
        Self::settle_dispute(
            &env,
            grant_id,
            term_index,
            false,
            Some(DisputeTier::Tier3),
            None,
        )
    }

    // ----- mutual-consent amendments ----------------------------------------

    /// Proposes a grant amendment. Either party may propose; the proposal
    /// records that party's approval immediately.
    ///
    /// Omitted fields keep their current value. Only active grants whose
    /// current term is `Pending` may be amended, so a settlement in flight can
    /// never have its economics rewritten underneath it.
    pub fn propose_amendment(
        env: Env,
        proposer: Address,
        grant_id: u64,
        term_amount: Option<i128>,
        terms_total: Option<u32>,
        dispute_window: Option<u64>,
        expires_at: Option<u64>,
    ) -> Result<u64, EscrowError> {
        Self::require_not_paused(&env)?;
        let config = Self::config(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        proposer.require_auth();
        Self::require_grant_party(&grant, &proposer)?;
        Self::require_active(&grant)?;
        Self::require_settlement_clear(&env, grant_id, &grant)?;
        let settings = Self::grant_settings(&env, grant_id, &config);
        let now = env.ledger().timestamp();
        if settings.expires_at != 0 && now > settings.expires_at {
            return Err(EscrowError::GrantExpired);
        }

        let new_term_amount = term_amount.unwrap_or(grant.term_amount);
        let new_terms_total = terms_total.unwrap_or(grant.terms_total);
        let new_dispute_window = dispute_window.unwrap_or(settings.dispute_window);
        let new_expires_at = expires_at.unwrap_or(settings.expires_at);
        Self::validate_amendment_terms(
            &grant,
            now,
            &TermChange {
                term_amount: new_term_amount,
                terms_total: new_terms_total,
                dispute_window: new_dispute_window,
                expires_at: new_expires_at,
            },
        )?;

        let amendment_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextAmendmentId)
            .unwrap_or(0);
        if let Some(old_id) = Self::load_active_amendment(&env, grant_id) {
            if let Some(mut old) = env
                .storage()
                .persistent()
                .get::<_, Amendment>(&DataKey::Amendment(old_id))
            {
                if !old.executed && !old.cancelled && !old.superseded {
                    old.superseded = true;
                    Self::put_amendment(&env, &old);
                    events::AmendmentSuperseded {
                        amendment_id: old_id,
                        grant_id,
                        superseded_by: amendment_id,
                        superseded_at: now,
                    }
                    .publish(&env);
                }
            }
        }

        let proposer_is_sponsor = proposer == grant.sponsor;
        let amendment = Amendment {
            id: amendment_id,
            grant_id,
            proposer: proposer.clone(),
            old_term_amount: grant.term_amount,
            new_term_amount,
            old_terms_total: grant.terms_total,
            new_terms_total,
            old_dispute_window: settings.dispute_window,
            new_dispute_window,
            old_expires_at: settings.expires_at,
            new_expires_at,
            sponsor_approved: proposer_is_sponsor,
            institution_approved: !proposer_is_sponsor,
            created_at: now,
            deadline: now
                .checked_add(AMENDMENT_TTL)
                .ok_or(EscrowError::Overflow)?,
            executed: false,
            cancelled: false,
            superseded: false,
        };
        Self::put_amendment(&env, &amendment);
        env.storage()
            .instance()
            .set(&DataKey::ActiveAmendment(grant_id), &amendment_id);
        env.storage()
            .instance()
            .set(&DataKey::NextAmendmentId, &(amendment_id + 1));
        Self::bump_instance(&env);

        events::AmendmentProposed {
            amendment_id,
            grant_id,
            proposer,
            term_amount: new_term_amount,
            terms_total: new_terms_total,
            dispute_window: new_dispute_window,
            expires_at: new_expires_at,
            proposed_at: now,
        }
        .publish(&env);
        Ok(amendment_id)
    }

    /// Records one grant party's approval of an amendment.
    ///
    /// Authorises: `approver`, who must be the grant's sponsor or institution.
    pub fn approve_amendment(
        env: Env,
        approver: Address,
        amendment_id: u64,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let mut amendment = Self::get_amendment_or_err(&env, amendment_id)?;
        Self::require_amendment_live(&env, &amendment)?;
        let config = Self::config(&env)?;
        let grant = Self::get_grant_or_err(&env, amendment.grant_id)?;
        approver.require_auth();
        Self::require_grant_party(&grant, &approver)?;
        Self::require_active(&grant)?;
        Self::require_settlement_clear(&env, amendment.grant_id, &grant)?;
        let settings = Self::grant_settings(&env, amendment.grant_id, &config);
        if !Self::amendment_matches(&amendment, &grant, &settings) {
            return Err(EscrowError::AmendmentSuperseded);
        }
        if settings.expires_at != 0 && env.ledger().timestamp() > settings.expires_at {
            return Err(EscrowError::GrantExpired);
        }

        if approver == grant.sponsor {
            if amendment.sponsor_approved {
                return Err(EscrowError::AlreadyApprovedByParty);
            }
            amendment.sponsor_approved = true;
        } else {
            if amendment.institution_approved {
                return Err(EscrowError::AlreadyApprovedByParty);
            }
            amendment.institution_approved = true;
        }
        Self::put_amendment(&env, &amendment);

        events::AmendmentApproved {
            amendment_id,
            party: approver,
            approved_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Executes a fully approved amendment, transferring any funding delta.
    ///
    /// Permissionless: both parties already consented, and the on-chain terms
    /// are bound to the proposal, so any caller can relay the execution.
    pub fn execute_amendment(env: Env, amendment_id: u64) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let mut amendment = Self::get_amendment_or_err(&env, amendment_id)?;
        Self::require_amendment_live(&env, &amendment)?;
        if !amendment.sponsor_approved || !amendment.institution_approved {
            return Err(EscrowError::AmendmentNotApproved);
        }
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, amendment.grant_id)?;
        Self::require_active(&grant)?;
        Self::require_settlement_clear(&env, amendment.grant_id, &grant)?;
        let mut settings = Self::grant_settings(&env, amendment.grant_id, &config);
        if !Self::amendment_matches(&amendment, &grant, &settings) {
            return Err(EscrowError::AmendmentSuperseded);
        }
        let now = env.ledger().timestamp();
        if settings.expires_at != 0 && now > settings.expires_at {
            return Err(EscrowError::GrantExpired);
        }
        Self::validate_amendment_terms(
            &grant,
            now,
            &TermChange {
                term_amount: amendment.new_term_amount,
                terms_total: amendment.new_terms_total,
                dispute_window: amendment.new_dispute_window,
                expires_at: amendment.new_expires_at,
            },
        )?;

        let old_locked = Self::locked_for(&grant, grant.next_term)?;
        let remaining = amendment
            .new_terms_total
            .checked_sub(grant.next_term)
            .ok_or(EscrowError::InvalidTermCount)?;
        let new_locked = amendment
            .new_term_amount
            .checked_mul(i128::from(remaining))
            .ok_or(EscrowError::Overflow)?;

        if new_locked > old_locked {
            let delta = new_locked
                .checked_sub(old_locked)
                .ok_or(EscrowError::Overflow)?;
            // The sponsor must authorize the additional principal transfer at
            // execution time; the earlier approval cannot authorize a token
            // movement in a later transaction.
            grant.sponsor.require_auth();
            token::TokenClient::new(&env, &grant.token).transfer(
                &grant.sponsor,
                env.current_contract_address(),
                &delta,
            );
        } else if old_locked > new_locked {
            let delta = old_locked
                .checked_sub(new_locked)
                .ok_or(EscrowError::Overflow)?;
            if delta > 0 {
                Self::pay(&env, &grant.token, &grant.sponsor, delta);
                grant.total_refunded = grant
                    .total_refunded
                    .checked_add(delta)
                    .ok_or(EscrowError::Overflow)?;
                Self::record_refund_flow(&env, delta)?;
            }
        }

        let old_term_amount = grant.term_amount;
        let old_terms_total = grant.terms_total;
        grant.term_amount = amendment.new_term_amount;
        grant.terms_total = amendment.new_terms_total;
        settings.dispute_window = amendment.new_dispute_window;
        settings.expires_at = amendment.new_expires_at;
        Self::put_grant_settings(&env, amendment.grant_id, &settings);

        let completed = grant.next_term == grant.terms_total;
        if completed {
            grant.status = GrantStatus::Completed;
        }
        Self::adjust_locked_for_amendment(&env, old_locked, new_locked)?;
        if completed {
            Self::change_active_grants(&env, -1)?;
        }
        Self::put_grant(&env, amendment.grant_id, &grant);

        amendment.executed = true;
        Self::put_amendment(&env, &amendment);
        env.storage()
            .instance()
            .remove(&DataKey::ActiveAmendment(amendment.grant_id));

        events::AmendmentExecuted {
            amendment_id,
            grant_id: amendment.grant_id,
            sponsor: grant.sponsor.clone(),
            institution: grant.institution.clone(),
            old_term_amount,
            new_term_amount: amendment.new_term_amount,
            old_terms_total,
            new_terms_total: amendment.new_terms_total,
            old_dispute_window: amendment.old_dispute_window,
            new_dispute_window: amendment.new_dispute_window,
            old_expires_at: amendment.old_expires_at,
            new_expires_at: amendment.new_expires_at,
            executed_at: now,
        }
        .publish(&env);

        if completed {
            events::GrantCompleted {
                grant_id: amendment.grant_id,
                terms_total: grant.terms_total,
            }
            .publish(&env);
            events::GrantLifecycleComplete {
                grant_id: amendment.grant_id,
                status: GrantStatus::Completed,
                total_released: grant.total_released,
                total_refunded: grant.total_refunded,
            }
            .publish(&env);
        }
        Ok(())
    }

    /// Withdraws a pending amendment. Either grant party may veto.
    pub fn cancel_amendment(
        env: Env,
        actor: Address,
        amendment_id: u64,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let mut amendment = Self::get_amendment_or_err(&env, amendment_id)?;
        if amendment.executed {
            return Err(EscrowError::AmendmentAlreadyExecuted);
        }
        if amendment.cancelled || amendment.superseded {
            return Err(EscrowError::AmendmentSuperseded);
        }
        let grant = Self::get_grant_or_err(&env, amendment.grant_id)?;
        actor.require_auth();
        Self::require_grant_party(&grant, &actor)?;
        amendment.cancelled = true;
        Self::put_amendment(&env, &amendment);
        env.storage()
            .instance()
            .remove(&DataKey::ActiveAmendment(amendment.grant_id));

        events::AmendmentCancelled {
            amendment_id,
            grant_id: amendment.grant_id,
            actor,
            cancelled_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    // ----- views ------------------------------------------------------------

    pub fn get_grant(env: Env, grant_id: u64) -> Result<Grant, EscrowError> {
        Self::get_grant_or_err(&env, grant_id)
    }

    pub fn get_term(env: Env, grant_id: u64, term_index: u32) -> Result<Term, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_in_range(&grant, term_index)?;
        Ok(Self::load_term(&env, grant_id, term_index))
    }

    pub fn get_terms(env: Env, grant_id: u64) -> Result<Vec<Term>, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        let mut terms = Vec::new(&env);
        for term_index in 0..grant.terms_total {
            terms.push_back(Self::load_term(&env, grant_id, term_index));
        }
        Ok(terms)
    }

    pub fn settleable(env: Env, grant_ids: Vec<u64>) -> Result<Vec<u64>, EscrowError> {
        let config = Self::config(&env)?;
        if grant_ids.len() > MAX_SWEEP {
            return Err(EscrowError::BatchTooLarge);
        }

        let now = env.ledger().timestamp();
        let registry = RegistryClient::new(&env, &config.registry);
        let mut due = Vec::new(&env);

        for grant_id in grant_ids.iter() {
            let grant = match Self::get_grant_or_err(&env, grant_id) {
                Ok(g) => g,
                Err(_) => continue,
            };
            if grant.status != GrantStatus::Active {
                continue;
            }
            let term_index = grant.next_term;
            if term_index >= grant.terms_total {
                continue;
            }
            let term = Self::load_term(&env, grant_id, term_index);
            if term.status != TermStatus::Attested || now < term.release_after {
                continue;
            }
            if !matches!(registry.try_payout_of(&grant.institution), Ok(Ok(_))) {
                continue;
            }
            due.push_back(grant_id);
        }

        Ok(due)
    }

    pub fn beneficiary_grants(env: Env, beneficiary: Address) -> Vec<u64> {
        let key = DataKey::BeneficiaryGrants(beneficiary);
        match env.storage().persistent().get::<_, Vec<u64>>(&key) {
            Some(ids) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                ids
            }
            None => Vec::new(&env),
        }
    }

    pub fn locked_amount(env: Env, grant_id: u64) -> Result<i128, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        if grant.status != GrantStatus::Active {
            return Ok(0);
        }
        Self::locked_for(&grant, grant.next_term)
    }

    pub fn get_grant_settings(env: Env, grant_id: u64) -> Result<GrantSettings, EscrowError> {
        let config = Self::config(&env)?;
        Self::get_grant_or_err(&env, grant_id)?;
        Ok(Self::grant_settings(&env, grant_id, &config))
    }

    pub fn get_config(env: Env) -> Result<Config, EscrowError> {
        Self::config(&env)
    }

    pub fn next_grant_id(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::NextGrantId)
            .unwrap_or(0)
    }

    pub fn get_dispute(env: Env, grant_id: u64, term_index: u32) -> Result<Dispute, EscrowError> {
        Self::get_dispute_or_err(&env, grant_id, term_index)
    }

    pub fn get_dispute_tiers(env: Env) -> Result<DisputeTierConfig, EscrowError> {
        Self::tier_config(&env)
    }

    pub fn get_mediator(env: Env) -> Option<Address> {
        match Self::tier_config(&env) {
            Ok(config) => config.mediator,
            Err(_) => None,
        }
    }

    pub fn get_multisig_config(env: Env) -> Result<MultiSigConfig, EscrowError> {
        Self::multisig(&env)
    }

    pub fn signers(env: Env) -> Vec<Address> {
        match Self::multisig(&env) {
            Ok(config) => config.signers,
            Err(_) => Vec::new(&env),
        }
    }

    pub fn threshold(env: Env) -> u32 {
        match Self::multisig(&env) {
            Ok(config) => config.threshold,
            Err(_) => 0,
        }
    }

    pub fn is_signer(env: Env, who: Address) -> bool {
        match Self::multisig(&env) {
            Ok(config) => Self::contains(&config.signers, &who),
            Err(_) => false,
        }
    }

    pub fn get_proposal(env: Env, proposal_id: u64) -> Result<MultiSigProposal, EscrowError> {
        Self::get_proposal_or_err(&env, proposal_id)
    }

    pub fn next_proposal_id(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::NextProposalId)
            .unwrap_or(0)
    }

    pub fn is_paused(env: Env) -> bool {
        Self::paused(&env)
    }

    pub fn get_amendment(env: Env, amendment_id: u64) -> Result<Amendment, EscrowError> {
        Self::get_amendment_or_err(&env, amendment_id)
    }

    pub fn active_amendment(env: Env, grant_id: u64) -> Option<u64> {
        env.storage()
            .instance()
            .get(&DataKey::ActiveAmendment(grant_id))
    }

    pub fn next_amendment_id(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::NextAmendmentId)
            .unwrap_or(0)
    }

    /// Total value still held for active grants, in token smallest units.
    pub fn total_locked_value(env: Env) -> i128 {
        Self::load_analytics(&env).total_locked
    }

    /// Cumulative value transferred to institutions, in token smallest units.
    pub fn total_released_value(env: Env) -> i128 {
        Self::load_analytics(&env).total_released
    }

    /// Cumulative value refunded to sponsors, in token smallest units.
    pub fn total_refunded_value(env: Env) -> i128 {
        Self::load_analytics(&env).total_refunded
    }

    /// Number of grants currently `Active`.
    pub fn active_grant_count(env: Env) -> u32 {
        Self::load_analytics(&env).active_grants
    }

    /// Number of terms released across all grants.
    pub fn released_term_count(env: Env) -> u64 {
        Self::load_analytics(&env).released_terms
    }

    /// Average seconds between attestation and release across all released
    /// terms, rounded down. Returns 0 when nothing has been released.
    pub fn average_time_to_release(env: Env) -> u64 {
        let analytics = Self::load_analytics(&env);
        analytics
            .release_time_sum
            .checked_div(analytics.released_terms)
            .unwrap_or(0)
    }

    /// Snapshot of all aggregate counters in one read.
    pub fn analytics(env: Env) -> Analytics {
        Self::load_analytics(&env)
    }
}

/// The complete set of replacement values carried by an amendment.
struct TermChange {
    term_amount: i128,
    terms_total: u32,
    dispute_window: u64,
    expires_at: u64,
}

impl TuitionEscrow {
    // ----- initialization ---------------------------------------------------

    fn initialize_state(
        env: &Env,
        admin: Address,
        registry: Address,
        dispute_window: u64,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), EscrowError> {
        if env.storage().instance().has(&DataKey::Config) {
            return Err(EscrowError::AlreadyInitialized);
        }
        if dispute_window == 0 {
            return Err(EscrowError::InvalidDisputeWindow);
        }
        Self::validate_signers(&signers, threshold)?;

        env.storage().instance().set(
            &DataKey::Config,
            &Config {
                admin: admin.clone(),
                registry: registry.clone(),
                dispute_window,
            },
        );
        env.storage().instance().set(&DataKey::NextGrantId, &0u64);
        env.storage().instance().set(
            &DataKey::MultiSigConfig,
            &MultiSigConfig {
                signers,
                threshold,
                epoch: 1,
                proposal_ttl: DEFAULT_PROPOSAL_TTL,
            },
        );
        env.storage()
            .instance()
            .set(&DataKey::DisputeTierConfig, &Self::default_tier_config());
        env.storage()
            .instance()
            .set(&DataKey::Analytics, &Analytics::empty());
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage()
            .instance()
            .set(&DataKey::NextProposalId, &0u64);
        env.storage()
            .instance()
            .set(&DataKey::NextAmendmentId, &0u64);
        Self::bump_instance(env);

        events::EscrowInitialized {
            admin,
            registry,
            dispute_window,
            initialized_at: env.ledger().timestamp(),
        }
        .publish(env);
        Ok(())
    }

    fn default_tier_config() -> DisputeTierConfig {
        DisputeTierConfig {
            tier1_timeout: DEFAULT_TIER1_TIMEOUT,
            tier2_timeout: DEFAULT_TIER2_TIMEOUT,
            tier3_timeout: DEFAULT_TIER3_TIMEOUT,
            tier1_outcome_release: false,
            tier1_max_auto_amount: i128::MAX,
            mediator: None,
        }
    }

    fn validate_signers(signers: &Vec<Address>, threshold: u32) -> Result<(), EscrowError> {
        if signers.is_empty() || signers.len() > MAX_SIGNERS {
            return Err(EscrowError::InvalidSignerSet);
        }
        if threshold == 0 || threshold > signers.len() {
            return Err(EscrowError::InvalidThreshold);
        }
        let mut i = 0;
        while i < signers.len() {
            let mut j = i + 1;
            while j < signers.len() {
                if signers.get(i) == signers.get(j) {
                    return Err(EscrowError::InvalidSignerSet);
                }
                j += 1;
            }
            i += 1;
        }
        Ok(())
    }

    // ----- multi-signature internals ---------------------------------------

    fn apply_operation(
        env: &Env,
        executor: &Address,
        operation: &Operation,
        proposal_id: u64,
    ) -> Result<(), EscrowError> {
        let now = env.ledger().timestamp();
        match operation {
            Operation::ResolveDispute(grant_id, term_index, release) => {
                Self::require_not_paused(env)?;
                Self::execute_tier3_resolution(env, *grant_id, *term_index, *release, executor)
            }
            Operation::Pause => {
                if Self::paused(env) {
                    return Err(EscrowError::InvalidOperation);
                }
                env.storage().instance().set(&DataKey::Paused, &true);
                Self::bump_instance(env);
                events::CircuitBreakerChanged {
                    paused: true,
                    proposal_id,
                    changed_at: now,
                }
                .publish(env);
                Ok(())
            }
            Operation::Unpause => {
                if !Self::paused(env) {
                    return Err(EscrowError::InvalidOperation);
                }
                env.storage().instance().set(&DataKey::Paused, &false);
                Self::bump_instance(env);
                events::CircuitBreakerChanged {
                    paused: false,
                    proposal_id,
                    changed_at: now,
                }
                .publish(env);
                Ok(())
            }
            Operation::AddSigner(signer) => {
                let mut multisig = Self::multisig(env)?;
                if Self::contains(&multisig.signers, signer) {
                    return Err(EscrowError::DuplicateSigner);
                }
                if multisig.signers.len() >= MAX_SIGNERS {
                    return Err(EscrowError::InvalidSignerSet);
                }
                multisig.signers.push_back(signer.clone());
                multisig.epoch = multisig.epoch.checked_add(1).ok_or(EscrowError::Overflow)?;
                Self::put_multisig(env, &multisig);
                events::SignerAdded {
                    signer: signer.clone(),
                    threshold: multisig.threshold,
                    epoch: multisig.epoch,
                    added_at: now,
                }
                .publish(env);
                Ok(())
            }
            Operation::RemoveSigner(signer) => {
                let mut multisig = Self::multisig(env)?;
                let index =
                    Self::index_of(&multisig.signers, signer).ok_or(EscrowError::SignerNotFound)?;
                if multisig.signers.len() <= 1 {
                    return Err(EscrowError::InvalidSignerSet);
                }
                let mut remaining = Vec::new(env);
                let mut i = 0;
                while i < multisig.signers.len() {
                    if i != index {
                        if let Some(existing) = multisig.signers.get(i) {
                            remaining.push_back(existing);
                        }
                    }
                    i += 1;
                }
                if multisig.threshold > remaining.len() {
                    return Err(EscrowError::InvalidThreshold);
                }
                multisig.signers = remaining;
                multisig.epoch = multisig.epoch.checked_add(1).ok_or(EscrowError::Overflow)?;
                Self::put_multisig(env, &multisig);
                events::SignerRemoved {
                    signer: signer.clone(),
                    threshold: multisig.threshold,
                    epoch: multisig.epoch,
                    removed_at: now,
                }
                .publish(env);
                Ok(())
            }
            Operation::SetThreshold(new_threshold) => {
                let mut multisig = Self::multisig(env)?;
                if *new_threshold == 0 || *new_threshold > multisig.signers.len() {
                    return Err(EscrowError::InvalidThreshold);
                }
                let old_threshold = multisig.threshold;
                multisig.threshold = *new_threshold;
                multisig.epoch = multisig.epoch.checked_add(1).ok_or(EscrowError::Overflow)?;
                Self::put_multisig(env, &multisig);
                events::ThresholdUpdated {
                    old_threshold,
                    new_threshold: *new_threshold,
                    epoch: multisig.epoch,
                    updated_at: now,
                }
                .publish(env);
                Ok(())
            }
            Operation::SetMediator(mediator) => {
                let mut tiers = Self::tier_config(env)?;
                let old_mediator = tiers.mediator.clone();
                tiers.mediator = mediator.clone();
                env.storage()
                    .instance()
                    .set(&DataKey::DisputeTierConfig, &tiers);
                Self::bump_instance(env);
                events::MediatorUpdated {
                    old_mediator,
                    new_mediator: mediator.clone(),
                    updated_at: now,
                }
                .publish(env);
                Ok(())
            }
            Operation::SetDisputeTiers(config) => {
                Self::validate_tier_config(config)?;
                env.storage()
                    .instance()
                    .set(&DataKey::DisputeTierConfig, config);
                Self::bump_instance(env);
                events::DisputeTiersUpdated {
                    config: config.clone(),
                    updated_at: now,
                }
                .publish(env);
                Ok(())
            }
        }
    }

    fn execute_tier3_resolution(
        env: &Env,
        grant_id: u64,
        term_index: u32,
        release: bool,
        executor: &Address,
    ) -> Result<(), EscrowError> {
        let dispute = Self::get_dispute_or_err(env, grant_id, term_index)?;
        if dispute.resolved {
            return Err(EscrowError::DisputeAlreadyResolved);
        }
        if dispute.tier != DisputeTier::Tier3 {
            return Err(EscrowError::InvalidDisputeTier);
        }
        if env.ledger().timestamp() >= dispute.deadline {
            return Err(EscrowError::TierDeadlineExpired);
        }
        Self::settle_dispute(
            env,
            grant_id,
            term_index,
            release,
            Some(DisputeTier::Tier3),
            Some(executor.clone()),
        )
    }

    fn require_signer(env: &Env, who: &Address) -> Result<MultiSigConfig, EscrowError> {
        who.require_auth();
        let multisig = Self::multisig(env)?;
        if !Self::contains(&multisig.signers, who) {
            return Err(EscrowError::NotASigner);
        }
        Ok(multisig)
    }

    fn require_proposal_live(
        env: &Env,
        proposal: &MultiSigProposal,
        multisig: &MultiSigConfig,
    ) -> Result<(), EscrowError> {
        if proposal.executed {
            return Err(EscrowError::ProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(EscrowError::ProposalCancelled);
        }
        if proposal.epoch != multisig.epoch {
            return Err(EscrowError::ProposalStale);
        }
        if env.ledger().timestamp() > proposal.deadline {
            return Err(EscrowError::ProposalExpired);
        }
        Ok(())
    }

    fn multisig(env: &Env) -> Result<MultiSigConfig, EscrowError> {
        if let Some(config) = env
            .storage()
            .instance()
            .get::<_, MultiSigConfig>(&DataKey::MultiSigConfig)
        {
            return Ok(config);
        }
        // Deployments created before multi-signature support have only
        // `Config.admin`; treat it as a 1-of-1 authority until governance
        // writes an explicit signer set.
        let config = Self::config(env)?;
        let mut signers = Vec::new(env);
        signers.push_back(config.admin);
        Ok(MultiSigConfig {
            signers,
            threshold: 1,
            epoch: 1,
            proposal_ttl: DEFAULT_PROPOSAL_TTL,
        })
    }

    fn put_multisig(env: &Env, multisig: &MultiSigConfig) {
        env.storage()
            .instance()
            .set(&DataKey::MultiSigConfig, multisig);
        Self::sync_admin(env, multisig);
        Self::bump_instance(env);
    }

    fn sync_admin(env: &Env, multisig: &MultiSigConfig) {
        if let (Some(first), Some(mut config)) = (
            multisig.signers.first(),
            env.storage().instance().get::<_, Config>(&DataKey::Config),
        ) {
            if config.admin != first {
                config.admin = first;
                env.storage().instance().set(&DataKey::Config, &config);
            }
        }
    }

    fn contains(list: &Vec<Address>, who: &Address) -> bool {
        let mut i = 0;
        while i < list.len() {
            if let Some(existing) = list.get(i) {
                if &existing == who {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    fn index_of(list: &Vec<Address>, who: &Address) -> Option<u32> {
        let mut i = 0;
        while i < list.len() {
            if let Some(existing) = list.get(i) {
                if &existing == who {
                    return Some(i);
                }
            }
            i += 1;
        }
        None
    }

    fn put_proposal(env: &Env, proposal: &MultiSigProposal) {
        let key = DataKey::Proposal(proposal.id);
        env.storage().persistent().set(&key, proposal);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn get_proposal_or_err(env: &Env, proposal_id: u64) -> Result<MultiSigProposal, EscrowError> {
        let key = DataKey::Proposal(proposal_id);
        let proposal: MultiSigProposal = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(EscrowError::ProposalNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Ok(proposal)
    }

    // ----- dispute internals -----------------------------------------------

    fn settle_dispute(
        env: &Env,
        grant_id: u64,
        term_index: u32,
        release: bool,
        tier: Option<DisputeTier>,
        actor: Option<Address>,
    ) -> Result<(), EscrowError> {
        let config = Self::config(env)?;
        let mut grant = Self::get_grant_or_err(env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(env, grant_id, term_index);
        if term.status != TermStatus::Disputed {
            return Err(EscrowError::TermNotDisputed);
        }
        let now = env.ledger().timestamp();

        if release {
            let payout = RegistryClient::new(env, &config.registry).payout_of(&grant.institution);
            Self::pay(env, &grant.token, &payout, grant.term_amount);
            grant.total_released = grant
                .total_released
                .checked_add(grant.term_amount)
                .ok_or(EscrowError::Overflow)?;
            term.status = TermStatus::Released;
            Self::record_release(env, grant.term_amount, now, term.attested_at)?;
        } else {
            Self::pay(env, &grant.token, &grant.sponsor, grant.term_amount);
            grant.total_refunded = grant
                .total_refunded
                .checked_add(grant.term_amount)
                .ok_or(EscrowError::Overflow)?;
            term.status = TermStatus::Refunded;
            Self::record_refund(env, grant.term_amount)?;
            events::TermRefunded {
                grant_id,
                term_index,
                sponsor: grant.sponsor.clone(),
                amount: grant.term_amount,
            }
            .publish(env);
        }
        Self::put_term(env, grant_id, term_index, &term);
        Self::mark_dispute_resolved(env, grant_id, term_index);
        Self::advance(env, grant_id, &mut grant)?;

        events::DisputeResolved {
            grant_id,
            term_index,
            released: release,
            amount: grant.term_amount,
        }
        .publish(env);

        if let Some(resolved_tier) = tier {
            events::DisputeTierResolved {
                grant_id,
                term_index,
                tier: resolved_tier,
                released: release,
                amount: grant.term_amount,
                resolved_by: actor,
                resolved_at: now,
            }
            .publish(env);
        }
        Ok(())
    }

    fn mark_dispute_resolved(env: &Env, grant_id: u64, term_index: u32) {
        let key = DataKey::Dispute(grant_id, term_index);
        if let Some(mut dispute) = env.storage().persistent().get::<_, Dispute>(&key) {
            dispute.resolved = true;
            Self::put_dispute(env, grant_id, term_index, &dispute);
        }
    }

    fn put_dispute(env: &Env, grant_id: u64, term_index: u32, dispute: &Dispute) {
        let key = DataKey::Dispute(grant_id, term_index);
        env.storage().persistent().set(&key, dispute);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn get_dispute_or_err(
        env: &Env,
        grant_id: u64,
        term_index: u32,
    ) -> Result<Dispute, EscrowError> {
        let key = DataKey::Dispute(grant_id, term_index);
        let dispute: Dispute = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(EscrowError::DisputeNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Ok(dispute)
    }

    fn tier_config(env: &Env) -> Result<DisputeTierConfig, EscrowError> {
        Ok(env
            .storage()
            .instance()
            .get(&DataKey::DisputeTierConfig)
            .unwrap_or_else(Self::default_tier_config))
    }

    fn validate_tier_config(config: &DisputeTierConfig) -> Result<(), EscrowError> {
        if config.tier1_timeout == 0
            || config.tier2_timeout == 0
            || config.tier3_timeout == 0
            || config.tier1_max_auto_amount < 0
        {
            return Err(EscrowError::InvalidTierConfig);
        }
        Ok(())
    }

    fn require_grant_party(grant: &Grant, actor: &Address) -> Result<(), EscrowError> {
        if actor == &grant.sponsor || actor == &grant.institution {
            Ok(())
        } else {
            Err(EscrowError::NotGrantParty)
        }
    }

    // ----- amendment internals ---------------------------------------------

    fn validate_amendment_terms(
        grant: &Grant,
        now: u64,
        change: &TermChange,
    ) -> Result<(), EscrowError> {
        if change.term_amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if change.terms_total == 0 || change.terms_total < grant.next_term {
            return Err(EscrowError::InvalidTermCount);
        }
        if change.dispute_window == 0 {
            return Err(EscrowError::InvalidDisputeWindow);
        }
        if change.expires_at != 0 && change.expires_at <= now {
            return Err(EscrowError::InvalidExpiry);
        }
        change
            .term_amount
            .checked_mul(i128::from(change.terms_total))
            .ok_or(EscrowError::Overflow)?;
        Ok(())
    }

    fn amendment_matches(amendment: &Amendment, grant: &Grant, settings: &GrantSettings) -> bool {
        amendment.old_term_amount == grant.term_amount
            && amendment.old_terms_total == grant.terms_total
            && amendment.old_dispute_window == settings.dispute_window
            && amendment.old_expires_at == settings.expires_at
    }

    fn require_amendment_live(env: &Env, amendment: &Amendment) -> Result<(), EscrowError> {
        if amendment.executed {
            return Err(EscrowError::AmendmentAlreadyExecuted);
        }
        if amendment.cancelled {
            return Err(EscrowError::AmendmentCancelled);
        }
        if amendment.superseded {
            return Err(EscrowError::AmendmentSuperseded);
        }
        if env.ledger().timestamp() > amendment.deadline {
            return Err(EscrowError::AmendmentExpired);
        }
        if Self::load_active_amendment(env, amendment.grant_id) != Some(amendment.id) {
            return Err(EscrowError::AmendmentSuperseded);
        }
        Ok(())
    }

    fn load_active_amendment(env: &Env, grant_id: u64) -> Option<u64> {
        env.storage()
            .instance()
            .get(&DataKey::ActiveAmendment(grant_id))
    }

    fn put_amendment(env: &Env, amendment: &Amendment) {
        let key = DataKey::Amendment(amendment.id);
        env.storage().persistent().set(&key, amendment);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn get_amendment_or_err(env: &Env, amendment_id: u64) -> Result<Amendment, EscrowError> {
        let key = DataKey::Amendment(amendment_id);
        let amendment: Amendment = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(EscrowError::AmendmentNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Ok(amendment)
    }

    // ----- analytics internals ---------------------------------------------

    fn load_analytics(env: &Env) -> Analytics {
        env.storage()
            .instance()
            .get(&DataKey::Analytics)
            .unwrap_or(Analytics::empty())
    }

    fn put_analytics(env: &Env, analytics: &Analytics) {
        env.storage().instance().set(&DataKey::Analytics, analytics);
    }

    fn add_locked(env: &Env, amount: i128) -> Result<(), EscrowError> {
        let mut analytics = Self::load_analytics(env);
        analytics.total_locked = analytics
            .total_locked
            .checked_add(amount)
            .ok_or(EscrowError::Overflow)?;
        Self::put_analytics(env, &analytics);
        Ok(())
    }

    fn record_release(
        env: &Env,
        amount: i128,
        released_at: u64,
        attested_at: u64,
    ) -> Result<(), EscrowError> {
        let mut analytics = Self::load_analytics(env);
        analytics.total_locked = analytics
            .total_locked
            .checked_sub(amount)
            .ok_or(EscrowError::Overflow)?;
        analytics.total_released = analytics
            .total_released
            .checked_add(amount)
            .ok_or(EscrowError::Overflow)?;
        analytics.released_terms = analytics
            .released_terms
            .checked_add(1)
            .ok_or(EscrowError::Overflow)?;
        analytics.release_time_sum = analytics
            .release_time_sum
            .checked_add(released_at.saturating_sub(attested_at))
            .ok_or(EscrowError::Overflow)?;
        Self::put_analytics(env, &analytics);
        Ok(())
    }

    fn record_refund(env: &Env, amount: i128) -> Result<(), EscrowError> {
        let mut analytics = Self::load_analytics(env);
        analytics.total_locked = analytics
            .total_locked
            .checked_sub(amount)
            .ok_or(EscrowError::Overflow)?;
        analytics.total_refunded = analytics
            .total_refunded
            .checked_add(amount)
            .ok_or(EscrowError::Overflow)?;
        Self::put_analytics(env, &analytics);
        Ok(())
    }

    fn record_refund_flow(env: &Env, amount: i128) -> Result<(), EscrowError> {
        let mut analytics = Self::load_analytics(env);
        analytics.total_refunded = analytics
            .total_refunded
            .checked_add(amount)
            .ok_or(EscrowError::Overflow)?;
        Self::put_analytics(env, &analytics);
        Ok(())
    }

    fn adjust_locked_for_amendment(
        env: &Env,
        old_locked: i128,
        new_locked: i128,
    ) -> Result<(), EscrowError> {
        let mut analytics = Self::load_analytics(env);
        let without_old = analytics
            .total_locked
            .checked_sub(old_locked)
            .ok_or(EscrowError::Overflow)?;
        analytics.total_locked = without_old
            .checked_add(new_locked)
            .ok_or(EscrowError::Overflow)?;
        Self::put_analytics(env, &analytics);
        Ok(())
    }

    fn change_active_grants(env: &Env, delta: i32) -> Result<(), EscrowError> {
        let mut analytics = Self::load_analytics(env);
        if delta >= 0 {
            analytics.active_grants = analytics
                .active_grants
                .checked_add(delta as u32)
                .ok_or(EscrowError::Overflow)?;
        } else {
            analytics.active_grants = analytics
                .active_grants
                .checked_sub((-delta) as u32)
                .ok_or(EscrowError::Overflow)?;
        }
        Self::put_analytics(env, &analytics);
        Ok(())
    }

    fn locked_for(grant: &Grant, next_term: u32) -> Result<i128, EscrowError> {
        let remaining = grant
            .terms_total
            .checked_sub(next_term)
            .ok_or(EscrowError::Overflow)?;
        grant
            .term_amount
            .checked_mul(i128::from(remaining))
            .ok_or(EscrowError::Overflow)
    }

    // ----- shared storage and guards ---------------------------------------

    fn config(env: &Env) -> Result<Config, EscrowError> {
        env.storage()
            .instance()
            .get(&DataKey::Config)
            .ok_or(EscrowError::NotInitialized)
    }

    fn paused(env: &Env) -> bool {
        env.storage()
            .instance()
            .get::<_, bool>(&DataKey::Paused)
            .unwrap_or(false)
    }

    fn require_not_paused(env: &Env) -> Result<(), EscrowError> {
        if Self::paused(env) {
            Err(EscrowError::ContractPaused)
        } else {
            Ok(())
        }
    }

    fn require_active(grant: &Grant) -> Result<(), EscrowError> {
        if grant.status == GrantStatus::Active {
            Ok(())
        } else {
            Err(EscrowError::GrantNotActive)
        }
    }

    fn require_in_range(grant: &Grant, term_index: u32) -> Result<(), EscrowError> {
        if term_index < grant.terms_total {
            Ok(())
        } else {
            Err(EscrowError::TermNotFound)
        }
    }

    fn require_settlement_clear(
        env: &Env,
        grant_id: u64,
        grant: &Grant,
    ) -> Result<(), EscrowError> {
        if grant.next_term < grant.terms_total {
            let current = Self::load_term(env, grant_id, grant.next_term);
            if current.status != TermStatus::Pending {
                return Err(EscrowError::SettlementInFlight);
            }
        }
        Ok(())
    }

    fn get_grant_or_err(env: &Env, grant_id: u64) -> Result<Grant, EscrowError> {
        let key = DataKey::Grant(grant_id);
        let grant: Grant = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(EscrowError::GrantNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Ok(grant)
    }

    fn put_grant(env: &Env, grant_id: u64, grant: &Grant) {
        let key = DataKey::Grant(grant_id);
        env.storage().persistent().set(&key, grant);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn grant_settings(env: &Env, grant_id: u64, config: &Config) -> GrantSettings {
        let key = DataKey::GrantSettings(grant_id);
        match env.storage().persistent().get::<_, GrantSettings>(&key) {
            Some(settings) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                settings
            }
            None => GrantSettings {
                dispute_window: config.dispute_window,
                expires_at: 0,
            },
        }
    }

    fn put_grant_settings(env: &Env, grant_id: u64, settings: &GrantSettings) {
        let key = DataKey::GrantSettings(grant_id);
        env.storage().persistent().set(&key, settings);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    /// Terms default to `Pending` rather than being written at creation, so a
    /// 12-term grant costs one storage entry instead of thirteen.
    fn load_term(env: &Env, grant_id: u64, term_index: u32) -> Term {
        env.storage()
            .persistent()
            .get(&DataKey::Term(grant_id, term_index))
            .unwrap_or(Term {
                status: TermStatus::Pending,
                attested_at: 0,
                release_after: 0,
                evidence_hash: None,
            })
    }

    fn put_term(env: &Env, grant_id: u64, term_index: u32, term: &Term) {
        let key = DataKey::Term(grant_id, term_index);
        env.storage().persistent().set(&key, term);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn pay(env: &Env, token_id: &Address, to: &Address, amount: i128) {
        token::TokenClient::new(env, token_id).transfer(
            &env.current_contract_address(),
            to,
            &amount,
        );
    }

    /// Moves the grant to its next term, completing it when none remain.
    fn advance(env: &Env, grant_id: u64, grant: &mut Grant) -> Result<(), EscrowError> {
        grant.next_term = grant
            .next_term
            .checked_add(1)
            .ok_or(EscrowError::Overflow)?;
        if grant.next_term == grant.terms_total {
            grant.status = GrantStatus::Completed;
            Self::put_grant(env, grant_id, grant);
            Self::change_active_grants(env, -1)?;
            events::GrantCompleted {
                grant_id,
                terms_total: grant.terms_total,
            }
            .publish(env);
            events::GrantLifecycleComplete {
                grant_id,
                status: GrantStatus::Completed,
                total_released: grant.total_released,
                total_refunded: grant.total_refunded,
            }
            .publish(env);
        } else {
            Self::put_grant(env, grant_id, grant);
        }
        Ok(())
    }

    fn bump_instance(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND);
    }
}

impl Analytics {
    fn empty() -> Self {
        Analytics {
            total_locked: 0,
            total_released: 0,
            total_refunded: 0,
            active_grants: 0,
            released_terms: 0,
            release_time_sum: 0,
        }
    }
}
