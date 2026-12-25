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
//!
//! ## Scheduled grants
//!
//! Some disbursements, such as a monthly stipend, have no milestone to verify.
//! [`TuitionEscrow::create_scheduled_grant`] fixes one unlock timestamp per
//! term when the grant is created. A scheduled term needs no attestation and
//! has no dispute window. Once the ledger clock reaches its unlock time it is
//! owed, and anyone can release it through `release_term` or `sweep`, still
//! strictly in order and still only to a `Verified` institution's payout
//! address. The sponsor's check is cancelling before a term unlocks. The
//! schedule cannot be edited afterwards, because the institution relies on it.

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
pub use types::{Config, DataKey, Grant, GrantStatus, Term, TermStatus, MAX_EVIDENCE_HASH_LEN};

use soroban_sdk::{contract, contractimpl, token, Address, Env, String, Vec};

const DAY_IN_LEDGERS: u32 = 17_280;
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Most grants a single `sweep` will settle. Each one costs a grant read, a
/// term read, a cross-contract call and a token transfer, so the cap keeps a
/// batch inside the ledger's resource budget.
const MAX_SWEEP: u32 = 20;
/// Most terms a release schedule may hold: ten years of monthly stipends. The
/// schedule is a single storage entry, and the cap keeps it, and the
/// `get_terms` walk over it, inside the ledger's resource limits.
pub const MAX_SCHEDULE: u32 = 120;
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
        Self::open_grant(
            &env,
            &config,
            sponsor,
            beneficiary,
            institution,
            token_id,
            term_amount,
            terms_total,
        )
    }

    /// Creates a grant whose terms unlock at fixed ledger timestamps instead
    /// of by attestation, and pulls the full commitment into escrow.
    ///
    /// `unlock_times[i]` is the earliest timestamp at which term `i` may be
    /// released, so the grant has `unlock_times.len()` terms of `term_amount`
    /// each. The schedule must be non-empty, at most [`MAX_SCHEDULE`] long,
    /// strictly ascending, and must not start in the past (`InvalidSchedule`
    /// otherwise). It is fixed for the life of the grant.
    ///
    /// Everything else matches [`Self::create_grant`]: the institution must be
    /// `Verified`, the grant is fully collateralised, and funds can only ever
    /// reach the institution's registered payout address.
    ///
    /// Authorises: `sponsor`. Emits `grant_created`, then `grant_scheduled`.
    pub fn create_scheduled_grant(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        unlock_times: Vec<u64>,
    ) -> Result<u64, EscrowError> {
        sponsor.require_auth();
        let config = Self::config(&env)?;

        let terms_total = unlock_times.len();
        if terms_total == 0 || terms_total > MAX_SCHEDULE {
            return Err(EscrowError::InvalidSchedule);
        }
        // Starting at the current timestamp is allowed: a stipend may be
        // payable from day one. A timestamp in the past is a mistake.
        let mut previous = env.ledger().timestamp();
        for (index, unlock) in unlock_times.iter().enumerate() {
            let in_order = if index == 0 {
                unlock >= previous
            } else {
                unlock > previous
            };
            if !in_order {
                return Err(EscrowError::InvalidSchedule);
            }
            previous = unlock;
        }

        let grant_id = Self::open_grant(
            &env,
            &config,
            sponsor,
            beneficiary,
            institution,
            token_id,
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
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        events::GrantScheduled {
            grant_id,
            unlock_times,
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
    /// Refused with `ScheduledGrant` for a grant created by
    /// [`Self::create_scheduled_grant`], whose terms release on their own.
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
        if Self::schedule(&env, grant_id).is_some() {
            return Err(EscrowError::ScheduledGrant);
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
    /// For a scheduled grant the term must be the grant's next one
    /// (`OutOfOrderTerm`) and its unlock time must have arrived (`TermLocked`);
    /// no attestation is involved.
    ///
    /// Traps if the institution has since been suspended — see the module docs
    /// for how that unwinds.
    pub fn release_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let now = env.ledger().timestamp();
        let mut term = Self::load_term(&env, grant_id, term_index);
        match Self::schedule(&env, grant_id) {
            Some(unlock_times) => {
                if term_index != grant.next_term {
                    return Err(EscrowError::OutOfOrderTerm);
                }
                if term.status != TermStatus::Pending {
                    return Err(EscrowError::TermNotPending);
                }
                let unlock = unlock_times
                    .get(term_index)
                    .ok_or(EscrowError::TermNotFound)?;
                if now < unlock {
                    return Err(EscrowError::TermLocked);
                }
                term.release_after = unlock;
            }
            None => {
                if term.status != TermStatus::Attested {
                    return Err(EscrowError::TermNotAttested);
                }
                if now < term.release_after {
                    return Err(EscrowError::DisputeWindowOpen);
                }
            }
        }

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
        Ok(())
    }

    /// Settles every grant in `grant_ids` whose current term is due: attested
    /// and past its dispute window or, for a scheduled grant, past its unlock
    /// time.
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
            let (term_index, mut term) = match Self::due_term(&env, grant_id, &grant, now) {
                Some(due) => due,
                None => continue,
            };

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
        // Scheduled terms are never attested, so there is nothing to dispute.
        // The sponsor's lever is cancelling before a term unlocks.
        if Self::schedule(&env, grant_id).is_some() {
            return Err(EscrowError::ScheduledGrant);
        }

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
        Ok(())
    }

    /// Withdraws every unsettled term and closes the grant.
    ///
    /// Refused while a term is attested or disputed: the institution has
    /// already done the work it is claiming for, so the sponsor cannot pull
    /// funds out from under an open claim.
    ///
    /// For a scheduled grant, an unlocked term counts the same way: it is owed
    /// once its time arrives, so cancelling is refused until it is released.
    /// There is one exception. If the institution can no longer be paid
    /// (suspended or deactivated, so `payout_of` traps), the unlocked term
    /// cannot settle, and the sponsor may cancel and recover it. That keeps a
    /// scheduled grant from stranding funds, since it has no dispute path.
    ///
    /// Authorises: the grant's `sponsor`.
    pub fn cancel_grant(env: Env, grant_id: u64) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.sponsor.require_auth();
        Self::require_active(&grant)?;

        if grant.next_term < grant.terms_total {
            let current = Self::load_term(&env, grant_id, grant.next_term);
            if current.status != TermStatus::Pending {
                return Err(EscrowError::SettlementInFlight);
            }
            if let Some(unlock_times) = Self::schedule(&env, grant_id) {
                let unlock = unlock_times.get(grant.next_term).unwrap_or(u64::MAX);
                if env.ledger().timestamp() >= unlock {
                    let payable = matches!(
                        RegistryClient::new(&env, &config.registry)
                            .try_payout_of(&grant.institution),
                        Ok(Ok(_))
                    );
                    if payable {
                        return Err(EscrowError::SettlementInFlight);
                    }
                }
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
    /// Active grants and unknown ids are skipped. The per-term records
    /// and release schedule of a pruned grant are left to expire under their
    /// existing TTL; callers should rely on the event history for historical grant data.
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

    /// One term's settlement state. For a scheduled grant, `release_after`
    /// is the term's unlock time.
    pub fn get_term(env: Env, grant_id: u64, term_index: u32) -> Result<Term, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_in_range(&grant, term_index)?;
        let schedule = Self::schedule(&env, grant_id);
        Ok(Self::view_term(&env, grant_id, term_index, &schedule))
    }

    /// The unlock timestamps of a scheduled grant, one per term, or `None` for
    /// a grant that releases by attestation.
    pub fn get_schedule(env: Env, grant_id: u64) -> Result<Option<Vec<u64>>, EscrowError> {
        Self::get_grant_or_err(&env, grant_id)?;
        Ok(Self::schedule(&env, grant_id))
    }

    /// Every term of a grant, in order, in one read.
    ///
    /// Terms that have never been attested are not stored (see
    /// [`Self::load_term`]), so this synthesises them as `Pending` to return a
    /// complete `terms_total`-long timeline. It saves a client — the backend
    /// reconciler, or the grant-detail page — from issuing one call per term.
    /// The position in the returned vector is the term index. For a scheduled
    /// grant each term's `release_after` is its unlock time.
    pub fn get_terms(env: Env, grant_id: u64) -> Result<Vec<Term>, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        let schedule = Self::schedule(&env, grant_id);
        let mut terms = Vec::new(&env);
        for term_index in 0..grant.terms_total {
            terms.push_back(Self::view_term(&env, grant_id, term_index, &schedule));
        }
        Ok(terms)
    }

    /// Filters `grant_ids` down to those whose current term would release right
    /// now, applying exactly the eligibility rules [`Self::sweep`] uses: the
    /// grant is active, its current term is due (attested with its dispute
    /// window elapsed, or scheduled with its unlock time reached), and its
    /// institution still resolves a payout address (a suspended or
    /// deregistered one traps, so its term is not in fact settleable).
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
            if Self::due_term(&env, grant_id, &grant, now).is_none() {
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

    /// [`Self::load_term`], with a scheduled term's unlock time filled in as
    /// `release_after` so readers see when it becomes payable.
    fn view_term(env: &Env, grant_id: u64, term_index: u32, schedule: &Option<Vec<u64>>) -> Term {
        let mut term = Self::load_term(env, grant_id, term_index);
        if let Some(unlock_times) = schedule {
            if term.release_after == 0 {
                term.release_after = unlock_times.get(term_index).unwrap_or(0);
            }
        }
        term
    }

    /// Unlock timestamps of a scheduled grant, or `None` for one that
    /// releases by attestation.
    fn schedule(env: &Env, grant_id: u64) -> Option<Vec<u64>> {
        let key = DataKey::Schedule(grant_id);
        let unlock_times: Option<Vec<u64>> = env.storage().persistent().get(&key);
        if unlock_times.is_some() {
            env.storage()
                .persistent()
                .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        }
        unlock_times
    }

    /// The grant's current term, if it is due for release at `now`, ignoring
    /// whether the institution can still be paid. Shared by `sweep` and
    /// `settleable` so the two can never disagree about eligibility.
    ///
    /// An attested grant's term is due once attested and past its dispute
    /// window. A scheduled grant's term is due once still pending and past its
    /// unlock time; the returned term then carries that time in `release_after`.
    fn due_term(env: &Env, grant_id: u64, grant: &Grant, now: u64) -> Option<(u32, Term)> {
        if grant.status != GrantStatus::Active || grant.next_term >= grant.terms_total {
            return None;
        }
        let term_index = grant.next_term;
        let mut term = Self::load_term(env, grant_id, term_index);
        let due = match Self::schedule(env, grant_id) {
            Some(unlock_times) => {
                let unlock = unlock_times.get(term_index).unwrap_or(u64::MAX);
                term.release_after = unlock;
                term.status == TermStatus::Pending && now >= unlock
            }
            None => term.status == TermStatus::Attested && now >= term.release_after,
        };
        if due {
            Some((term_index, term))
        } else {
            None
        }
    }

    /// Validates economics, checks the institution, pulls the full commitment
    /// into escrow and records the grant. The caller has already authorised
    /// `sponsor`; a second `require_auth` in the same frame would need a second
    /// signature.
    #[allow(clippy::too_many_arguments)]
    fn open_grant(
        env: &Env,
        config: &Config,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        terms_total: u32,
    ) -> Result<u64, EscrowError> {
        if term_amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if terms_total == 0 {
            return Err(EscrowError::InvalidTermCount);
        }

        let registry_client = RegistryClient::new(env, &config.registry);
        if !registry_client.is_verified(&institution) {
            return Err(EscrowError::InstitutionNotVerified);
        }

        let total = term_amount
            .checked_mul(i128::from(terms_total))
            .ok_or(EscrowError::Overflow)?;

        token::TokenClient::new(env, &token_id).transfer(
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
        };
        Self::put_grant(env, grant_id, &grant);
        env.storage()
            .instance()
            .set(&DataKey::NextGrantId, &(grant_id + 1));
        Self::bump_instance(env);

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
        .publish(env);

        Ok(grant_id)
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
