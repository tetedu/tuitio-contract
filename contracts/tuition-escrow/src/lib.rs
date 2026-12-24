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
pub use types::{
    Config, DataKey, Grant, GrantStatus, SkipReason, Term, TermStatus, MAX_EVIDENCE_HASH_LEN,
};

use soroban_sdk::{contract, contractimpl, token, Address, Env, String, Vec};

const DAY_IN_LEDGERS: u32 = 17_280;
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Most grants a single `sweep` will settle.
///
/// Each settlement costs a grant read, a term read, a payout cross-call, a
/// token transfer and a `term_released` event. The binding constraint is the
/// 16 KiB transaction event budget: a settlement that also completes its grant
/// emits `term_released`, `grant_completed` and `grant_lifecycle_complete`,
/// measured at ~1.2 KiB. Ten keeps a worst-case batch near 12 KiB, leaving
/// headroom for the larger events a bigger grant shape could produce, while
/// CPU instructions (~5M) and ledger writes stay far below their limits.
const MAX_SWEEP: u32 = 10;
/// An attestation counts as timely for institution reputation when it arrives
/// within this long after the previous attestation on the same grant (or after
/// grant creation, for term 0). 30 days matches a normal academic reporting
/// cadence; see `institution-registry` for how the score is composed.
const TIMELY_ATTESTATION_WINDOW: u64 = 30 * 24 * 60 * 60;
/// Grants outlive the instance bump cadence; a multi-year degree is in scope.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;
/// Maximum grants a single prune call will inspect.
const MAX_PRUNE: u32 = 20;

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

        Ok(grant_id)
    }

    /// Records that the beneficiary completed a term, starting the dispute
    /// window. Moves no funds.
    ///
    /// Terms must be attested in order, so an institution cannot claim term 5
    /// while term 2 is unresolved. An optional off-chain proof hash (an IPFS
    /// CID or SHA-256 digest) can be attached to the attestation for audit.
    ///
    /// Before the attestation is validated, a previous term that is already
    /// past its dispute window is settled in the same call (lazy release). That
    /// keeps a due term from blocking the next attestation when nobody has
    /// called [`Self::sweep`] or [`Self::release_term`]. Lazy settlement is
    /// best effort: a term that is not due, disputed, or whose institution the
    /// registry will not pay is left untouched, and the attestation then fails
    /// or succeeds on its own merits.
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

        let now = env.ledger().timestamp();
        let registry = RegistryClient::new(&env, &config.registry);
        let _ = Self::settle_due(&env, &registry, grant_id, now, false);

        // Re-read: lazy settlement may have advanced or completed the grant.
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;
        if term_index != grant.next_term {
            return Err(EscrowError::OutOfOrderTerm);
        }

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Pending {
            return Err(EscrowError::TermNotPending);
        }

        let previous_at = if term_index == 0 {
            grant.created_at
        } else {
            Self::load_term(&env, grant_id, term_index - 1).attested_at
        };
        let timely = now.saturating_sub(previous_at) <= TIMELY_ATTESTATION_WINDOW;

        term.status = TermStatus::Attested;
        term.attested_at = now;
        term.release_after = now + config.dispute_window;
        term.evidence_hash = evidence_hash.clone();
        Self::put_term(&env, grant_id, term_index, &term);

        registry.record_attestation(&grant.institution, &timely);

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
    /// by withholding a signature. Shares its eligibility checks and payment
    /// path with [`Self::sweep`] and with the lazy settlement inside
    /// [`Self::attest_term`].
    ///
    /// Traps if the institution has since been suspended — see the module docs
    /// for how that unwinds.
    pub fn release_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;
        if term_index != grant.next_term {
            return Err(EscrowError::TermNotAttested);
        }

        let registry = RegistryClient::new(&env, &config.registry);
        Self::settle_due(&env, &registry, grant_id, env.ledger().timestamp(), true)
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
    /// Each skipped id emits `sweep_skipped` with a typed reason, so a keeper
    /// can see what is left without re-reading every grant.
    ///
    /// Failure isolation is bounded by Soroban transaction semantics: a skip
    /// is decided before any token moves, but if a transfer or storage write
    /// does trap, the whole transaction reverts. Keepers should pre-filter with
    /// [`Self::settleable`] to hand over a batch that will settle in full.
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
            // A suspended or deregistered institution makes `payout_of` trap.
            // Resolving it through `try_` keeps that failure local to this
            // grant instead of reverting every settlement in the batch.
            match Self::settle_due(&env, &registry, grant_id, now, false) {
                Ok(()) => released += 1,
                Err(err) => {
                    events::SweepSkipped {
                        grant_id,
                        reason: Self::skip_reason(&err),
                    }
                    .publish(&env);
                }
            }
        }

        Ok(released)
    }

    /// Freezes an attested term before its window closes.
    ///
    /// Authorises: the grant's `sponsor`.
    pub fn dispute_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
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

        RegistryClient::new(&env, &config.registry).record_dispute(&grant.institution);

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

        let registry = RegistryClient::new(&env, &config.registry);
        if release {
            let payout = registry.payout_of(&grant.institution);
            Self::pay(&env, &grant.token, &payout, grant.term_amount);
            grant.total_released += grant.term_amount;
            term.status = TermStatus::Released;
        } else {
            Self::pay(&env, &grant.token, &grant.sponsor, grant.term_amount);
            grant.total_refunded += grant.term_amount;
            term.status = TermStatus::Refunded;
            registry.record_dispute_refunded(&grant.institution);
            events::TermRefunded {
                grant_id,
                term_index,
                sponsor: grant.sponsor.clone(),
                amount: grant.term_amount,
            }
            .publish(&env);
        }
        Self::put_term(&env, grant_id, term_index, &term);
        Self::advance(&env, &registry, grant_id, &mut grant);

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
        Self::require_no_settlement_in_flight(&env, grant_id, &grant)?;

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

    /// Adds funded terms to an existing grant, keeping the same grant id.
    ///
    /// Transfers `term_amount × additional_terms` from the grant's sponsor into
    /// escrow, so the grant stays fully collateralised: the added terms are
    /// payable from the moment they exist. A student continuing past the funded
    /// terms does not need a second grant, so their funding history stays on one
    /// record and the institution tracks one escrow.
    ///
    /// Refused on a cancelled or completed grant, and while the current term is
    /// attested or disputed — the same rule as [`Self::cancel_grant`], because
    /// the grant's economics must not shift under an open claim. A later
    /// cancellation refunds the extended terms at `term_amount` each, since
    /// `terms_total` now includes them.
    ///
    /// Authorises: the grant's `sponsor`.
    pub fn extend_grant(env: Env, grant_id: u64, additional_terms: u32) -> Result<(), EscrowError> {
        Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.sponsor.require_auth();
        Self::require_active(&grant)?;
        if additional_terms == 0 {
            return Err(EscrowError::InvalidTermCount);
        }
        Self::require_no_settlement_in_flight(&env, grant_id, &grant)?;

        let terms_total = grant
            .terms_total
            .checked_add(additional_terms)
            .ok_or(EscrowError::Overflow)?;
        let amount = grant
            .term_amount
            .checked_mul(i128::from(additional_terms))
            .ok_or(EscrowError::Overflow)?;

        token::TokenClient::new(&env, &grant.token).transfer(
            &grant.sponsor,
            env.current_contract_address(),
            &amount,
        );

        grant.terms_total = terms_total;
        let total_funded = grant
            .term_amount
            .checked_mul(i128::from(terms_total))
            .ok_or(EscrowError::Overflow)?;
        Self::put_grant(&env, grant_id, &grant);

        events::GrantExtended {
            grant_id,
            sponsor: grant.sponsor,
            additional_terms,
            terms_total,
            amount_funded: amount,
            total_funded,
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
            // Same eligibility test `sweep` and `release_term` apply, including
            // the suspension guard: a trapping payout means this term cannot
            // actually settle, so it does not belong in the queue.
            if Self::due_term(&env, &registry, grant_id, now, false).is_ok() {
                due.push_back(grant_id);
            }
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

    /// Refuses state changes that would shift a grant's economics under an
    /// open claim. Shared by `cancel_grant` and `extend_grant` so the two
    /// cannot drift apart.
    fn require_no_settlement_in_flight(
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

    /// A grant's current term, resolved far enough to pay it.
    ///
    /// Produced only after every eligibility rule has passed, so `release_term`,
    /// `sweep`, `settleable` and lazy settlement cannot disagree about what is
    /// due. `strict` controls how a registry refusal is reported: `release_term`
    /// lets the registry trap (the institution is not payable), while batch and
    /// lazy paths turn it into [`EscrowError::InstitutionUnavailable`] so one
    /// grant cannot take the rest of the call down.
    fn due_term(
        env: &Env,
        registry: &RegistryClient,
        grant_id: u64,
        now: u64,
        strict: bool,
    ) -> Result<DueTerm, EscrowError> {
        let grant = Self::get_grant_or_err(env, grant_id)?;
        if grant.status != GrantStatus::Active {
            return Err(EscrowError::GrantNotActive);
        }
        let term_index = grant.next_term;
        if term_index >= grant.terms_total {
            return Err(EscrowError::TermNotFound);
        }
        let term = Self::load_term(env, grant_id, term_index);
        if term.status != TermStatus::Attested {
            return Err(EscrowError::TermNotAttested);
        }
        if now < term.release_after {
            return Err(EscrowError::DisputeWindowOpen);
        }

        let payout = if strict {
            registry.payout_of(&grant.institution)
        } else {
            match registry.try_payout_of(&grant.institution) {
                Ok(Ok(address)) => address,
                _ => return Err(EscrowError::InstitutionUnavailable),
            }
        };

        Ok(DueTerm {
            grant,
            term_index,
            term,
            payout,
        })
    }

    /// Releases the grant's current term if it is due. The single payment path
    /// behind `release_term`, `sweep` and the lazy release in `attest_term`.
    fn settle_due(
        env: &Env,
        registry: &RegistryClient,
        grant_id: u64,
        now: u64,
        strict: bool,
    ) -> Result<(), EscrowError> {
        let due = Self::due_term(env, registry, grant_id, now, strict)?;
        let mut grant = due.grant;
        let mut term = due.term;

        Self::pay(env, &grant.token, &due.payout, grant.term_amount);

        term.status = TermStatus::Released;
        Self::put_term(env, grant_id, due.term_index, &term);
        grant.total_released += grant.term_amount;
        Self::advance(env, registry, grant_id, &mut grant);

        events::TermReleased {
            grant_id,
            term_index: due.term_index,
            payout: due.payout,
            amount: grant.term_amount,
        }
        .publish(env);
        Ok(())
    }

    /// Why `settle_due` declined a grant, for the `sweep_skipped` event.
    fn skip_reason(err: &EscrowError) -> SkipReason {
        match err {
            EscrowError::GrantNotFound => SkipReason::UnknownGrant,
            EscrowError::GrantNotActive => SkipReason::GrantNotActive,
            EscrowError::TermNotFound => SkipReason::NoDueTerm,
            EscrowError::DisputeWindowOpen => SkipReason::WindowOpen,
            EscrowError::InstitutionUnavailable => SkipReason::InstitutionUnavailable,
            _ => SkipReason::NotAttested,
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
    fn advance(env: &Env, registry: &RegistryClient, grant_id: u64, grant: &mut Grant) {
        grant.next_term += 1;
        if grant.next_term == grant.terms_total {
            grant.status = GrantStatus::Completed;
            registry.record_grant_completed(&grant.institution);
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

/// A grant's current term, resolved past every eligibility check and ready to
/// pay. Built by `TuitionEscrow::due_term`.
struct DueTerm {
    grant: Grant,
    term_index: u32,
    term: Term,
    payout: Address,
}
