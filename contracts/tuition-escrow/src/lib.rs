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
//! sponsor disputes it and the admin refunds — funds are never stranded.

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
use types::TermRecord;
pub use types::{Config, DataKey, Grant, GrantStatus, Term, TermStatus, MAX_EVIDENCE_HASH_LEN};

use soroban_sdk::{contract, contractimpl, token, Address, Env, String, Vec};

const DAY_IN_LEDGERS: u32 = 17_280;
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Most grants a single `sweep` will settle. Each one costs a grant read, a
/// term read, a cross-contract call and a token transfer, so the cap keeps a
/// batch inside the ledger's resource budget.
const MAX_SWEEP: u32 = 20;
/// Grants outlive the instance bump cadence; a multi-year degree is in scope.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;
/// Maximum grants a single prune call will inspect.
const MAX_PRUNE: u32 = 20;
/// Bits used per term status in the packed term-state bitmap.
const TERM_STATUS_BITS: u32 = 3;
/// Three-bit term statuses packed into one `u32` bitmap word.
const TERMS_PER_STATE_WORD: u32 = 32 / TERM_STATUS_BITS;
const TERM_STATUS_MASK: u32 = 0b111;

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

        Self::enter_token_transfer(&env)?;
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

        Self::exit_token_transfer(&env);
        Ok(grant_id)
    }

    /// Records that the beneficiary completed a term, starting the dispute
    /// window. Moves no funds.
    ///
    /// Terms must be attested in order, so an institution cannot claim term 5
    /// while term 2 is unresolved. An optional off-chain proof hash (an IPFS
    /// CID or SHA-256 digest) can be attached to the attestation for audit.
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

        Self::enter_token_transfer(&env)?;
        let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
        Self::pay(&env, &grant.token, &payout, grant.term_amount);

        term.status = TermStatus::Released;
        Self::put_term(&env, grant_id, term_index, &term);
        grant.total_released += grant.term_amount;
        Self::advance(&env, grant_id, &mut grant);

        events::TermReleased {
            grant_id,
            term_index,
            payout,
            amount: grant.term_amount,
        }
        .publish(&env);
        Self::exit_token_transfer(&env);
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

        Self::enter_token_transfer(&env)?;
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

        Self::exit_token_transfer(&env);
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

        Self::enter_token_transfer(&env)?;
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
        Self::put_term(&env, grant_id, term_index, &term);
        Self::advance(&env, grant_id, &mut grant);

        events::DisputeResolved {
            grant_id,
            term_index,
            released: release,
            amount: grant.term_amount,
        }
        .publish(&env);
        Self::exit_token_transfer(&env);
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

        Self::enter_token_transfer(&env)?;
        if refund > 0 {
            Self::pay(&env, &grant.token, &grant.sponsor, refund);
        }

        grant.total_refunded += refund;
        grant.status = GrantStatus::Cancelled;
        let total_released = grant.total_released;
        let total_refunded = grant.total_refunded;
        let total_disputed = grant.total_disputed;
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
            total_disputed,
        }
        .publish(&env);
        Self::exit_token_transfer(&env);
        Ok(())
    }

    /// Removes completed or cancelled grant records from persistent storage.
    ///
    /// Active grants and unknown ids are skipped. The packed term-state bitmap
    /// and term metadata of a pruned grant are removed with its grant record;
    /// callers should rely on the event history for historical grant data.
    /// Permissionless and limited to `MAX_PRUNE` ids per call.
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
                .remove(&DataKey::TermStates(grant_id));
            env.storage()
                .persistent()
                .remove(&DataKey::TermRecords(grant_id));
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

    // ----- views ------------------------------------------------------------

    pub fn get_grant(env: Env, grant_id: u64) -> Result<Grant, EscrowError> {
        Self::get_grant_or_err(&env, grant_id)
    }

    pub fn get_term(env: Env, grant_id: u64, term_index: u32) -> Result<Term, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_in_range(&grant, term_index)?;
        Ok(Self::load_term(&env, grant_id, term_index))
    }

    /// Every term of a grant, in order, in one read.
    ///
    /// The status bitmap and metadata vector are each read once, then reused
    /// for every term. Terms that have never been attested are synthesised as
    /// `Pending` to return a complete `terms_total`-long timeline. It saves a
    /// client — the backend reconciler, or the grant-detail page — from issuing
    /// one call per term. The position in the returned vector is the term
    /// index.
    pub fn get_terms(env: Env, grant_id: u64) -> Result<Vec<Term>, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        let states = Self::load_term_states(&env, grant_id);
        let records = Self::load_term_records(&env, grant_id);
        let mut terms = Vec::new(&env);
        for term_index in 0..grant.terms_total {
            terms.push_back(Self::term_from_state(&states, &records, term_index));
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

    fn put_grant(env: &Env, grant_id: u64, grant: &Grant) {
        let key = DataKey::Grant(grant_id);
        env.storage().persistent().set(&key, grant);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    /// Terms default to `Pending`; only their three-bit status is stored in
    /// one packed bitmap entry per grant, so unattested terms cost nothing.
    fn load_term(env: &Env, grant_id: u64, term_index: u32) -> Term {
        let states = Self::load_term_states(env, grant_id);
        let records = Self::load_term_records(env, grant_id);
        Self::term_from_state(&states, &records, term_index)
    }

    fn load_term_states(env: &Env, grant_id: u64) -> Vec<u32> {
        env.storage()
            .persistent()
            .get(&DataKey::TermStates(grant_id))
            .unwrap_or_else(|| Vec::new(env))
    }

    fn load_term_records(env: &Env, grant_id: u64) -> Vec<TermRecord> {
        env.storage()
            .persistent()
            .get(&DataKey::TermRecords(grant_id))
            .unwrap_or_else(|| Vec::new(env))
    }

    fn term_from_state(states: &Vec<u32>, records: &Vec<TermRecord>, term_index: u32) -> Term {
        let status = Self::term_status_at(states, term_index);
        let (attested_at, release_after, evidence_hash) = match records.get(term_index) {
            Some(record) => (
                record.attested_at,
                record.release_after,
                record.evidence_hash.clone(),
            ),
            None => (0, 0, None),
        };
        Term {
            status,
            attested_at,
            release_after,
            evidence_hash,
        }
    }

    fn term_status_at(states: &Vec<u32>, term_index: u32) -> TermStatus {
        let word_index = term_index / TERMS_PER_STATE_WORD;
        let Some(word) = states.get(word_index) else {
            return TermStatus::Pending;
        };
        let shift = (term_index % TERMS_PER_STATE_WORD) * TERM_STATUS_BITS;
        match (word >> shift) & TERM_STATUS_MASK {
            1 => TermStatus::Attested,
            2 => TermStatus::Disputed,
            3 => TermStatus::Released,
            4 => TermStatus::Refunded,
            _ => TermStatus::Pending,
        }
    }

    fn status_bits(status: TermStatus) -> u32 {
        match status {
            TermStatus::Pending => 0,
            TermStatus::Attested => 1,
            TermStatus::Disputed => 2,
            TermStatus::Released => 3,
            TermStatus::Refunded => 4,
        }
    }

    fn put_term(env: &Env, grant_id: u64, term_index: u32, term: &Term) {
        if term.status == TermStatus::Pending {
            return;
        }

        let state_key = DataKey::TermStates(grant_id);
        let mut states: Vec<u32> = env
            .storage()
            .persistent()
            .get(&state_key)
            .unwrap_or_else(|| Vec::new(env));
        let word_index = term_index / TERMS_PER_STATE_WORD;
        while states.len() <= word_index {
            states.push_back(0);
        }
        let shift = (term_index % TERMS_PER_STATE_WORD) * TERM_STATUS_BITS;
        let word = states.get(word_index).unwrap_or(0);
        let updated =
            (word & !(TERM_STATUS_MASK << shift)) | (Self::status_bits(term.status) << shift);
        states.set(word_index, updated);
        env.storage().persistent().set(&state_key, &states);
        env.storage()
            .persistent()
            .extend_ttl(&state_key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        let record_key = DataKey::TermRecords(grant_id);
        let mut records: Vec<TermRecord> = env
            .storage()
            .persistent()
            .get(&record_key)
            .unwrap_or_else(|| Vec::new(env));
        while records.len() <= term_index {
            records.push_back(TermRecord {
                attested_at: 0,
                release_after: 0,
                evidence_hash: None,
            });
        }
        records.set(
            term_index,
            TermRecord {
                attested_at: term.attested_at,
                release_after: term.release_after,
                evidence_hash: term.evidence_hash.clone(),
            },
        );
        env.storage().persistent().set(&record_key, &records);
        env.storage()
            .persistent()
            .extend_ttl(&record_key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn enter_token_transfer(env: &Env) -> Result<(), EscrowError> {
        // Temporary storage is visible across nested call frames; instance
        // storage is cached per frame and may not be visible on re-entry.
        let key = DataKey::ReentrancyGuard;
        if env.storage().temporary().has(&key) {
            return Err(EscrowError::Reentrancy);
        }
        env.storage().temporary().set(&key, &true);
        Self::bump_instance(env);
        Ok(())
    }

    fn exit_token_transfer(env: &Env) {
        env.storage().temporary().remove(&DataKey::ReentrancyGuard);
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
