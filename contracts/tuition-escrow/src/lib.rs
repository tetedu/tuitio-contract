#![no_std]
// Contract entry points keep their arguments flat so the generated client stays
// readable; the dependency-aware constructor needs one slot past the lint budget.
#![allow(clippy::too_many_arguments)]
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
//! sponsor disputes it and the admin refunds — funds are never stranded.
//!
//! ## Milestone ordering across grants
//!
//! Terms inside one grant already settle strictly in order. A grant may also be
//! created with a predecessor ([`TuitionEscrow::create_dependent_grant`]), which
//! blocks attestation of its first term until the predecessor has released
//! every term of its own. That is how a multi-year programme chains its phases:
//! year two cannot start until year one finished.
//!
//! ## Cold storage
//!
//! [`TuitionEscrow::archive`] moves a finished grant out of hot state, keeping a
//! compact [`ArchivedGrant`] as proof. [`TuitionEscrow::prune`] is the heavier
//! option that drops the record entirely.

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
    ArchivedGrant, Config, DataKey, Grant, GrantStatus, SponsorPortfolio, Term, TermStatus,
    MAX_EVIDENCE_HASH_LEN,
};

use soroban_sdk::{contract, contractimpl, token, Address, Env, String, Vec};

const DAY_IN_LEDGERS: u32 = 17_280;
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Most grants a single `sweep` will settle. Each one costs a grant read, a
/// term read, a cross-contract call and a token transfer, so the cap keeps a
/// batch inside the ledger's resource budget. The cap also has to leave room
/// for the events a settling grant emits — a term release plus the completion
/// summary, roughly 830 bytes each — because a batch of grants that all finish
/// in the same call is what pushes a larger batch over the 16 KiB event limit.
const MAX_SWEEP: u32 = 15;
/// Grants outlive the instance bump cadence; a multi-year degree is in scope.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;
/// Maximum grants a single prune call will inspect.
const MAX_PRUNE: u32 = 20;
/// Maximum grants a single `archive` call will move. Archiving also deletes
/// every per-term entry of each grant, so this cap is half of `MAX_PRUNE` to
/// keep the write set inside the ledger's budget.
const MAX_ARCHIVE: u32 = 10;
/// Archived records are the long-lived proof of a finished grant, so they are
/// kept further out than live entries.
const ARCHIVE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 90;
const ARCHIVE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 365;

#[contract]
pub struct TuitionEscrow;

#[contractimpl]
impl TuitionEscrow {
    /// Configures the escrow. Callable once.
    ///
    /// `admin` resolves disputes and is deliberately a separate role from the
    /// registry admin. `dispute_window` is in seconds and must be non-zero —
    /// a zero window would let an institution attest and release atomically,
    /// removing the sponsor's only check.
    pub fn initialize(
        env: Env,
        admin: Address,
        registry: Address,
        dispute_window: u64,
    ) -> Result<(), EscrowError> {
        if env.storage().instance().has(&DataKey::Config) {
            return Err(EscrowError::AlreadyInitialized);
        }
        if dispute_window == 0 {
            return Err(EscrowError::InvalidDisputeWindow);
        }
        env.storage().instance().set(
            &DataKey::Config,
            &Config {
                admin: admin.clone(),
                registry: registry.clone(),
                dispute_window,
            },
        );
        env.storage().instance().set(&DataKey::NextGrantId, &0u64);
        Self::bump_instance(&env);

        events::EscrowInitialized {
            admin,
            registry,
            dispute_window,
            initialized_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Creates a grant and pulls the full commitment into escrow.
    ///
    /// Transfers `term_amount * terms_total` from `sponsor` to this contract,
    /// so a grant is fully collateralised from the moment it exists. A sponsor
    /// cannot promise money it does not have.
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
        Self::create_grant_inner(
            env,
            sponsor,
            beneficiary,
            institution,
            token_id,
            term_amount,
            terms_total,
            None,
        )
    }

    /// Creates a grant whose terms stay locked behind `depends_on`.
    ///
    /// Nothing about funding changes — the full commitment is still pulled in
    /// at creation — but [`Self::attest_term`] refuses to record a completion
    /// for this grant until `depends_on` has released every one of its terms
    /// and reached `Completed`. This is the milestone ordering a phased
    /// programme needs: phase two is funded up front but cannot claim work
    /// until phase one is fully paid out.
    ///
    /// The predecessor must already exist and must have been created earlier,
    /// which makes a dependency cycle impossible. Chaining works by pointing a
    /// third grant at the second, so a chain of any length resolves in order.
    ///
    /// A predecessor that is later cancelled can never reach `Completed`, so a
    /// dependent grant would stay locked. The sponsor's way out is
    /// [`Self::cancel_grant`], which refunds the untouched remainder.
    ///
    /// Authorises: `sponsor`.
    pub fn create_dependent_grant(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        terms_total: u32,
        depends_on: u64,
    ) -> Result<u64, EscrowError> {
        Self::create_grant_inner(
            env,
            sponsor,
            beneficiary,
            institution,
            token_id,
            term_amount,
            terms_total,
            Some(depends_on),
        )
    }

    fn create_grant_inner(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        terms_total: u32,
        depends_on: Option<u64>,
    ) -> Result<u64, EscrowError> {
        sponsor.require_auth();
        let config = Self::config(&env)?;

        if term_amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if terms_total == 0 {
            return Err(EscrowError::InvalidTermCount);
        }

        let grant_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextGrantId)
            .unwrap_or(0);
        if let Some(predecessor) = depends_on {
            // Ids are allocated in creation order, so requiring an earlier id
            // rules out self-dependency and cycles in one check.
            if predecessor >= grant_id {
                return Err(EscrowError::InvalidDependency);
            }
            match Self::grant_status(&env, predecessor) {
                Some(GrantStatus::Cancelled) | None => {
                    return Err(EscrowError::InvalidDependency);
                }
                Some(_) => {}
            }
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
            depends_on,
        };
        Self::put_grant(&env, grant_id, &grant);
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
        Self::update_portfolio(&env, &sponsor, |p| {
            p.total_funded += total;
            p.active_grants += 1;
        });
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
    /// Terms must be attested in order, so an institution cannot claim term 5
    /// while term 2 is unresolved. A grant created with a predecessor is also
    /// gated on that predecessor finishing: until it reaches `Completed`, no
    /// term of this grant can be attested, which is what keeps the phases of a
    /// programme in order. An optional off-chain proof hash (an IPFS CID or
    /// SHA-256 digest) can be attached to the attestation for audit.
    ///
    /// Authorises: the grant's `institution` address.
    pub fn attest_term(
        env: Env,
        grant_id: u64,
        term_index: u32,
        evidence_hash: Option<String>,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.institution.require_auth();

        if let Some(hash) = &evidence_hash {
            if hash.is_empty() || hash.len() > MAX_EVIDENCE_HASH_LEN {
                return Err(EscrowError::InvalidEvidenceHash);
            }
        }

        Self::require_active(&grant)?;
        if let Some(predecessor) = grant.depends_on {
            if !Self::predecessor_settled(&env, predecessor) {
                return Err(EscrowError::DependencyNotReleased);
            }
        }
        Self::require_in_range(&grant, term_index)?;
        if term_index != grant.next_term {
            return Err(EscrowError::OutOfOrderTerm);
        }

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Pending {
            return Err(EscrowError::TermNotPending);
        }

        let now = env.ledger().timestamp();
        term.status = TermStatus::Attested;
        term.attested_at = now;
        term.release_after = now + config.dispute_window;
        term.evidence_hash = evidence_hash.clone();
        Self::put_term(&env, grant_id, term_index, &term);

        events::TermAttested {
            grant_id,
            term_index,
            institution: grant.institution,
            attested_at: now,
            release_after: term.release_after,
            evidence_hash,
        }
        .publish(&env);
        Ok(())
    }

    /// Pays one attested term to the institution's payout address.
    ///
    /// Permissionless on purpose: once the dispute window has elapsed without
    /// objection, the transfer is owed, and no party should be able to stall it
    /// by withholding a signature.
    ///
    /// Traps if the institution has since been suspended — see the module docs
    /// for how that unwinds.
    pub fn release_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Attested {
            return Err(EscrowError::TermNotAttested);
        }
        if env.ledger().timestamp() < term.release_after {
            return Err(EscrowError::DisputeWindowOpen);
        }

        let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
        Self::pay(&env, &grant.token, &payout, grant.term_amount);

        term.status = TermStatus::Released;
        Self::put_term(&env, grant_id, term_index, &term);
        grant.total_released += grant.term_amount;
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.total_released += grant.term_amount;
        });
        Self::advance(&env, grant_id, &mut grant);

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
    /// past its dispute window.
    ///
    /// Permissionless, like [`Self::release_term`], and for the same reason: a
    /// term that is owed should not wait on any particular party showing up.
    /// This exists because releasing one term per transaction does not scale —
    /// a sponsor funding twelve terms should not need twelve calls, and nor
    /// should whoever keeps the protocol moving.
    ///
    /// Entries that are not due are skipped rather than failing the batch: a
    /// grant that is cancelled, not yet attested, still inside its window, or
    /// whose institution has since been suspended simply does not settle. One
    /// bad entry cannot block the rest, which is the whole point of batching.
    ///
    /// Returns how many terms were released.
    pub fn sweep(env: Env, grant_ids: Vec<u64>) -> Result<u32, EscrowError> {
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

            // A suspended or deregistered institution makes `payout_of` trap.
            // Calling it through `try_` keeps that failure local to this grant
            // instead of reverting every settlement in the batch.
            let payout = match registry.try_payout_of(&grant.institution) {
                Ok(Ok(address)) => address,
                _ => continue,
            };

            Self::pay(&env, &grant.token, &payout, grant.term_amount);
            term.status = TermStatus::Released;
            Self::put_term(&env, grant_id, term_index, &term);
            grant.total_released += grant.term_amount;
            Self::update_portfolio(&env, &grant.sponsor, |p| {
                p.total_released += grant.term_amount;
            });
            Self::advance(&env, grant_id, &mut grant);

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

    /// Freezes an attested term before its window closes.
    ///
    /// Authorises: the grant's `sponsor`.
    pub fn dispute_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.sponsor.require_auth();

        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Attested {
            return Err(EscrowError::TermNotAttested);
        }
        if env.ledger().timestamp() >= term.release_after {
            return Err(EscrowError::DisputeWindowClosed);
        }

        term.status = TermStatus::Disputed;
        Self::put_term(&env, grant_id, term_index, &term);
        grant.total_disputed += grant.term_amount;
        Self::put_grant(&env, grant_id, &grant);
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.total_disputed += grant.term_amount;
            p.pending_disputes += 1;
        });

        events::TermDisputed {
            grant_id,
            term_index,
            sponsor: grant.sponsor,
            disputed_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Settles a disputed term, either paying the institution or refunding the
    /// sponsor. Either way the term is final and the grant advances.
    ///
    /// Authorises: the escrow `admin`.
    pub fn resolve_dispute(
        env: Env,
        grant_id: u64,
        term_index: u32,
        release: bool,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        config.admin.require_auth();

        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Disputed {
            return Err(EscrowError::TermNotDisputed);
        }

        if release {
            let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
            Self::pay(&env, &grant.token, &payout, grant.term_amount);
            grant.total_released += grant.term_amount;
            term.status = TermStatus::Released;
        } else {
            Self::pay(&env, &grant.token, &grant.sponsor, grant.term_amount);
            grant.total_refunded += grant.term_amount;
            term.status = TermStatus::Refunded;
            events::TermRefunded {
                grant_id,
                term_index,
                sponsor: grant.sponsor.clone(),
                amount: grant.term_amount,
            }
            .publish(&env);
        }
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.pending_disputes = p.pending_disputes.saturating_sub(1);
            if release {
                p.total_released += grant.term_amount;
            } else {
                p.total_refunded += grant.term_amount;
            }
        });
        Self::put_term(&env, grant_id, term_index, &term);
        Self::advance(&env, grant_id, &mut grant);

        events::DisputeResolved {
            grant_id,
            term_index,
            released: release,
            amount: grant.term_amount,
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraws every unsettled term and closes the grant.
    ///
    /// Refused while a term is attested or disputed: the institution has
    /// already done the work it is claiming for, so the sponsor cannot pull
    /// funds out from under an open claim.
    ///
    /// Authorises: the grant's `sponsor`.
    pub fn cancel_grant(env: Env, grant_id: u64) -> Result<(), EscrowError> {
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

        let remaining_terms = grant.terms_total - grant.next_term;
        let refund = grant
            .term_amount
            .checked_mul(i128::from(remaining_terms))
            .ok_or(EscrowError::Overflow)?;

        if refund > 0 {
            Self::pay(&env, &grant.token, &grant.sponsor, refund);
        }

        grant.total_refunded += refund;
        grant.status = GrantStatus::Cancelled;
        let total_released = grant.total_released;
        let total_refunded = grant.total_refunded;
        let total_disputed = grant.total_disputed;
        Self::put_grant(&env, grant_id, &grant);
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.total_refunded += refund;
            p.active_grants = p.active_grants.saturating_sub(1);
            p.cancelled_grants += 1;
        });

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
            total_disputed,
        }
        .publish(&env);
        Ok(())
    }

    /// Removes completed or cancelled grant records from persistent storage.
    ///
    /// Active grants and unknown ids are skipped. The per-term records of
    /// pruned grants are left to expire under their existing TTL; callers
    /// should rely on the event history for historical grant data.
    /// Permissionless and limited to `MAX_PRUNE` ids per call.
    ///
    /// Pruning leaves nothing behind. Use [`Self::archive`] instead when the
    /// settlement summary must stay readable on-chain.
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

            Self::drop_grant_record(&env, grant_id, &grant);
            events::GrantPruned { grant_id }.publish(&env);
            pruned += 1;
        }

        Self::bump_instance(&env);
        Ok(pruned)
    }

    /// Moves finished grants into cold storage as compact archival entries.
    ///
    /// A grant is eligible once it is `Completed` or `Cancelled`; active,
    /// unknown and already-archived ids are skipped. Archiving deletes the full
    /// grant record and every per-term record for it, then writes a single
    /// [`ArchivedGrant`] carrying the settlement summary. That removes the
    /// largest part of a finished grant's footprint — the per-term entries and
    /// their TTL bumps — while keeping on-chain proof that the grant existed
    /// and how its money settled.
    ///
    /// Permissionless, like [`Self::prune`], and capped at `MAX_ARCHIVE` ids
    /// per call because each id also writes off `terms_total` term entries.
    /// Archived grants stay readable through [`Self::get_archived_grant`];
    /// [`Self::get_grant`] no longer finds them, so clients should fall back to
    /// the archival record.
    pub fn archive(env: Env, grant_ids: Vec<u64>) -> Result<u32, EscrowError> {
        Self::config(&env)?;
        if grant_ids.len() > MAX_ARCHIVE {
            return Err(EscrowError::BatchTooLarge);
        }

        let now = env.ledger().timestamp();
        let mut archived: u32 = 0;
        for grant_id in grant_ids.iter() {
            let Some(grant) = Self::load_grant(&env, grant_id) else {
                continue;
            };
            if grant.status == GrantStatus::Active {
                continue;
            }

            for term_index in 0..grant.terms_total {
                env.storage()
                    .persistent()
                    .remove(&DataKey::Term(grant_id, term_index));
            }
            Self::drop_grant_record(&env, grant_id, &grant);
            Self::put_archived(
                &env,
                grant_id,
                &ArchivedGrant {
                    sponsor: grant.sponsor.clone(),
                    beneficiary: grant.beneficiary.clone(),
                    institution: grant.institution.clone(),
                    token: grant.token.clone(),
                    term_amount: grant.term_amount,
                    terms_total: grant.terms_total,
                    status: grant.status,
                    total_released: grant.total_released,
                    total_refunded: grant.total_refunded,
                    total_disputed: grant.total_disputed,
                    archived_at: now,
                },
            );
            Self::update_portfolio(&env, &grant.sponsor, |p| {
                p.archived_grants += 1;
                if grant.status == GrantStatus::Completed {
                    p.completed_grants = p.completed_grants.saturating_sub(1);
                } else {
                    p.cancelled_grants = p.cancelled_grants.saturating_sub(1);
                }
            });

            events::GrantArchived {
                grant_id,
                status: grant.status,
                total_released: grant.total_released,
                total_refunded: grant.total_refunded,
                archived_at: now,
            }
            .publish(&env);
            archived += 1;
        }

        Self::bump_instance(&env);
        Ok(archived)
    }

    // ----- views ------------------------------------------------------------

    pub fn get_grant(env: Env, grant_id: u64) -> Result<Grant, EscrowError> {
        Self::get_grant_or_err(&env, grant_id)
    }

    /// Compact record of an archived grant.
    ///
    /// Archival removes the live grant record, so a client reading a finished
    /// grant should fall back to this when [`Self::get_grant`] returns
    /// `GrantNotFound`. Returns `GrantNotArchived` when the grant is still in
    /// hot state or was pruned outright.
    pub fn get_archived_grant(env: Env, grant_id: u64) -> Result<ArchivedGrant, EscrowError> {
        let key = DataKey::ArchivedGrant(grant_id);
        let record: ArchivedGrant = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(EscrowError::GrantNotArchived)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, ARCHIVE_TTL_THRESHOLD, ARCHIVE_TTL_EXTEND);
        Ok(record)
    }

    /// Lifetime aggregates for one sponsor: what it funded, what was paid out,
    /// what came back, how its grants are distributed, and how many disputed
    /// terms are still waiting on the admin.
    ///
    /// Reads a running total rather than walking the sponsor's grants, so the
    /// cost is one storage read whether the sponsor funded one grant or a
    /// thousand. A sponsor that never funded anything reads as all zeros.
    pub fn get_sponsor_portfolio(env: Env, sponsor: Address) -> SponsorPortfolio {
        Self::load_portfolio(&env, &sponsor)
    }

    pub fn get_term(env: Env, grant_id: u64, term_index: u32) -> Result<Term, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_in_range(&grant, term_index)?;
        Ok(Self::load_term(&env, grant_id, term_index))
    }

    /// Every term of a grant, in order, in one read.
    ///
    /// Terms that have never been attested are not stored (see
    /// [`Self::load_term`]), so this synthesises them as `Pending` to return a
    /// complete `terms_total`-long timeline. It saves a client — the backend
    /// reconciler, or the grant-detail page — from issuing one call per term.
    /// The position in the returned vector is the term index.
    pub fn get_terms(env: Env, grant_id: u64) -> Result<Vec<Term>, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        let mut terms = Vec::new(&env);
        for term_index in 0..grant.terms_total {
            terms.push_back(Self::load_term(&env, grant_id, term_index));
        }
        Ok(terms)
    }

    /// Filters `grant_ids` down to those whose current term would release right
    /// now, applying exactly the eligibility rules [`Self::sweep`] uses: the
    /// grant is active, its current term is attested, its dispute window has
    /// elapsed, and its institution still resolves a payout address (a suspended
    /// or deregistered one traps, so its term is not in fact settleable).
    ///
    /// A keeper calls this read-only to build the smallest `sweep` batch that
    /// does real work, instead of paying for a `sweep` whose entries mostly get
    /// skipped. Membership and order follow the input; unknown and ineligible
    /// ids are dropped. The same `MAX_SWEEP` cap applies, so whatever this
    /// returns can be handed straight back to `sweep` in one call.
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
            // Mirror sweep's suspension guard: a trapping payout means this term
            // cannot actually settle, so it does not belong in the queue.
            if !matches!(registry.try_payout_of(&grant.institution), Ok(Ok(_))) {
                continue;
            }
            due.push_back(grant_id);
        }

        Ok(due)
    }

    /// Grant ids created for a beneficiary, in creation order.
    ///
    /// Lets a student-facing dashboard list the grants a student can follow
    /// without scanning every grant in the contract.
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

    /// Amount still held in escrow for a grant.
    pub fn locked_amount(env: Env, grant_id: u64) -> Result<i128, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        if grant.status != GrantStatus::Active {
            return Ok(0);
        }
        grant
            .term_amount
            .checked_mul(i128::from(grant.terms_total - grant.next_term))
            .ok_or(EscrowError::Overflow)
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

    // ----- internal ---------------------------------------------------------

    fn config(env: &Env) -> Result<Config, EscrowError> {
        env.storage()
            .instance()
            .get(&DataKey::Config)
            .ok_or(EscrowError::NotInitialized)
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

    /// Grant record without a TTL bump, for callers that only need a status.
    fn load_grant(env: &Env, grant_id: u64) -> Option<Grant> {
        env.storage().persistent().get(&DataKey::Grant(grant_id))
    }

    /// Terminal status of a grant, looking through an archived record when the
    /// live one is gone.
    fn grant_status(env: &Env, grant_id: u64) -> Option<GrantStatus> {
        match Self::load_grant(env, grant_id) {
            Some(grant) => Some(grant.status),
            None => env
                .storage()
                .persistent()
                .get::<_, ArchivedGrant>(&DataKey::ArchivedGrant(grant_id))
                .map(|archived| archived.status),
        }
    }

    /// True once a predecessor grant has released every term of its own.
    ///
    /// Archiving keeps a completed predecessor working as a dependency, so a
    /// chain does not break when its earlier phases are moved to cold storage.
    fn predecessor_settled(env: &Env, grant_id: u64) -> bool {
        matches!(
            Self::grant_status(env, grant_id),
            Some(GrantStatus::Completed)
        )
    }

    fn put_archived(env: &Env, grant_id: u64, record: &ArchivedGrant) {
        let key = DataKey::ArchivedGrant(grant_id);
        env.storage().persistent().set(&key, record);
        env.storage()
            .persistent()
            .extend_ttl(&key, ARCHIVE_TTL_THRESHOLD, ARCHIVE_TTL_EXTEND);
    }

    /// Drops a finished grant record and its id from the beneficiary index.
    fn drop_grant_record(env: &Env, grant_id: u64, grant: &Grant) {
        env.storage().persistent().remove(&DataKey::Grant(grant_id));
        let beneficiary_key = DataKey::BeneficiaryGrants(grant.beneficiary.clone());
        if let Some(ids) = env
            .storage()
            .persistent()
            .get::<_, Vec<u64>>(&beneficiary_key)
        {
            let mut remaining = Vec::new(env);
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
    }

    fn load_portfolio(env: &Env, sponsor: &Address) -> SponsorPortfolio {
        let key = DataKey::SponsorPortfolio(sponsor.clone());
        match env.storage().persistent().get::<_, SponsorPortfolio>(&key) {
            Some(portfolio) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                portfolio
            }
            None => SponsorPortfolio::empty(),
        }
    }

    fn update_portfolio(env: &Env, sponsor: &Address, change: impl FnOnce(&mut SponsorPortfolio)) {
        let key = DataKey::SponsorPortfolio(sponsor.clone());
        let mut portfolio = Self::load_portfolio(env, sponsor);
        change(&mut portfolio);
        env.storage().persistent().set(&key, &portfolio);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn put_grant(env: &Env, grant_id: u64, grant: &Grant) {
        let key = DataKey::Grant(grant_id);
        env.storage().persistent().set(&key, grant);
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
    fn advance(env: &Env, grant_id: u64, grant: &mut Grant) {
        grant.next_term += 1;
        if grant.next_term == grant.terms_total {
            grant.status = GrantStatus::Completed;
            Self::update_portfolio(env, &grant.sponsor, |p| {
                p.active_grants = p.active_grants.saturating_sub(1);
                p.completed_grants += 1;
            });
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
                total_disputed: grant.total_disputed,
            }
            .publish(env);
        }
        Self::put_grant(env, grant_id, grant);
    }

    fn bump_instance(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND);
    }
}
