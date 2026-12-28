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
//! ## Last-resort emergency recovery
//!
//! External failures (such as a frozen token or a suspended institution whose
//! dispute window has already elapsed) can still wedge an active grant so
//! normal settlement and sponsor cancellation cannot proceed. The escrow admin
//! can recover remaining funds through a two-step, timelocked path:
//! [`TuitionEscrow::propose_recovery`] announces the target recipient and
//! starts a delay of at least [`MIN_RECOVERY_DELAY`] seconds (or
//! `dispute_window`, whichever is longer) without moving funds. During that
//! window the sponsor (or admin) may call [`TuitionEscrow::cancel_recovery`]
//! to veto the proposal. Only after the timelock elapses without objection may
//! the admin call [`TuitionEscrow::execute_recovery`].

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

#[cfg(test)]
extern crate std;

mod errors;
mod events;
mod registry;
mod types;

#[cfg(test)]
mod negative_test;
#[cfg(test)]
mod privilege_test;
#[cfg(test)]
mod property_test;
#[cfg(test)]
mod resource_benchmark;
#[cfg(test)]
mod test;
#[cfg(test)]
mod version_test;

pub use errors::EscrowError;
pub use registry::{RegistryClient, RegistryInterface};
pub use types::{
    Config, DataKey, Grant, GrantRateLimitConfig, GrantStatus, PendingUpgrade, SkipReason,
    SponsorGrantRateLimit, Term, TermCounts, TermStatus, CONTRACT_VERSION, MAX_EVIDENCE_HASH_LEN,
    MAX_PAGE,
};

use soroban_sdk::{contract, contractimpl, token, Address, BytesN, Env, String, Vec};

const DAY_IN_LEDGERS: u32 = 17_280;
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Most grants a single `sweep` will settle. Each one costs a grant read, a
/// term read, a cross-contract call and a token transfer, so the cap keeps a
/// batch inside the ledger's resource budget.
const MAX_SWEEP: u32 = 20;
/// Highest maximum batch size an admin may configure. Keeps every batched
/// entrypoint within the ledger's resource budget.
const MAX_BATCH_SIZE_CEILING: u32 = 100;
/// Grants outlive the instance bump cadence; a multi-year degree is in scope.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;
/// Maximum grants a single prune call will inspect.
const MAX_PRUNE: u32 = 20;
const DEFAULT_MAX_GRANTS_PER_WINDOW: u32 = 10;
const DEFAULT_GRANT_RATE_LIMIT_WINDOW_LEDGERS: u32 = DAY_IN_LEDGERS;

/// Most terms one grant may carry, so a schedule cannot grow past what a
/// single settlement pass can walk.
const MAX_TERMS: u32 = 120;

/// How soon after the previous term settled an attestation still counts as
/// timely, for the registry's reputation score.
const TIMELY_ATTESTATION_WINDOW: u64 = 30 * 24 * 60 * 60;

/// Delay between proposing and applying an upgrade: a week for a sponsor who
/// objects to see the proposal and cancel their grant first.
pub const UPGRADE_TIMELOCK_SECS: u64 = 7 * 24 * 60 * 60;

/// Shortest delay an admin emergency recovery must wait before it can be
/// executed. The effective delay is the longer of this and the grant's
/// dispute window, so recovery can never outrun a dispute.
pub const MIN_RECOVERY_DELAY: u64 = 7 * 24 * 60 * 60;

const HOUR_IN_SECONDS: u64 = 60 * 60;
const DAY_IN_SECONDS: u64 = 24 * HOUR_IN_SECONDS;
/// Shortest per-grant dispute window allowed (1 hour). Prevents a window so
/// short that a sponsor cannot realistically react to an attestation.
pub const MIN_DISPUTE_WINDOW: u64 = HOUR_IN_SECONDS;
/// Longest per-grant dispute window allowed (90 days). Prevents a misconfigured
/// or hostile window from locking funds past the persistent entry TTL
/// (`ENTRY_TTL_EXTEND`) or overflowing `attested_at + dispute_window`.
pub const MAX_DISPUTE_WINDOW: u64 = DAY_IN_SECONDS * 90;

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
    ///
    /// Authorises: `admin`.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
assert_eq!(escrow.get_config().dispute_window, 604_800);
```
"#
    )]
    pub fn initialize(
        env: Env,
        admin: Address,
        registry: Address,
        dispute_window: u64,
    ) -> Result<(), EscrowError> {
        if env.storage().instance().has(&DataKey::Config) {
            return Err(EscrowError::AlreadyInitialized);
        }
        // INVARIANT[INV-ESC-008]: a zero window would let attestation and release
        // happen atomically, so initialization refuses it outright.
        admin.require_auth();
        if dispute_window == 0 {
            return Err(EscrowError::InvalidDisputeWindow);
        }
        env.storage().instance().set(
            &DataKey::Config,
            &Config {
                admin: admin.clone(),
                registry: registry.clone(),
                dispute_window,
                max_batch_size: MAX_SWEEP,
            },
        );
        env.storage().instance().set(&DataKey::NextGrantId, &0u64);
        env.storage()
            .instance()
            .set(&DataKey::Version, &String::from_str(&env, CONTRACT_VERSION));
        env.storage().instance().set(
            &DataKey::GrantRateLimitConfig,
            &GrantRateLimitConfig {
                max_grants: DEFAULT_MAX_GRANTS_PER_WINDOW,
                window_ledgers: DEFAULT_GRANT_RATE_LIMIT_WINDOW_LEDGERS,
                generation: 0,
            },
        );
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

    /// Adds a SEP-41 token to the admin-managed allowlist of approved grant
    /// tokens. Idempotent: allowing an already-allowed token succeeds without
    /// emitting another event.
    ///
    /// Authorises: escrow `admin`.
    pub fn allow_token(env: Env, token: Address) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        config.admin.require_auth();

        let key = DataKey::AllowedToken(token.clone());
        if env.storage().persistent().has(&key) {
            return Ok(());
        }
        env.storage().persistent().set(&key, &true);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Self::bump_instance(&env);

        events::TokenAllowed { token }.publish(&env);
        Ok(())
    }

    /// Removes a token from the allowlist. Existing grants funded with it are
    /// unaffected; only new grants are blocked.
    ///
    /// Authorises: escrow `admin`.
    pub fn remove_token(env: Env, token: Address) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        config.admin.require_auth();

        let key = DataKey::AllowedToken(token.clone());
        if !env.storage().persistent().has(&key) {
            return Ok(());
        }
        env.storage().persistent().remove(&key);
        Self::bump_instance(&env);

        events::TokenRemoved { token }.publish(&env);
        Ok(())
    }

    /// Creates a grant and pulls the full commitment into escrow.
    ///
    /// Transfers `term_amount * terms_total` from `sponsor` to this contract,
    /// so a grant is fully collateralised from the moment it exists. A sponsor
    /// cannot promise money it does not have. The token must be on the
    /// admin-managed allowlist.
    ///
    /// `token_id` must be a deployed contract answering the SEP-41 token
    /// interface; a non-contract or non-token address fails fast with
    /// [`EscrowError::InvalidToken`] before any funds move or state is
    /// written. That check proves the address is a token contract, not
    /// that the token is trustworthy — sponsors still choose the asset.
    ///
    /// `dispute_window` optionally overrides the contract-wide default set at
    /// [`Self::initialize`] for this grant. When `Some(seconds)`, it must fall
    /// within [`MIN_DISPUTE_WINDOW`]..=[`MAX_DISPUTE_WINDOW`] (1 hour to 90
    /// days); when `None`, the contract's default window is used.
    ///
    /// Authorises: `sponsor`.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
let grant_id = escrow.create_grant(
    &sponsor,
    &beneficiary,
    &institution,
    &token_id,
    &50_0000000, // per term, 7 decimals
    &4,
    &None, // dispute window override; None uses the contract default
);
assert_eq!(escrow.locked_amount(&grant_id), 200_0000000);
```
"#
    )]
    #[allow(clippy::too_many_arguments)]
    pub fn create_grant(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        terms_total: u32,
        dispute_window: Option<u64>,
    ) -> Result<u64, EscrowError> {
        // INVARIANT[INV-ESC-005]: only the sponsor can commit its own funds.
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

        if !Self::is_token_allowed(env.clone(), token_id.clone()) {
            return Err(EscrowError::TokenNotAllowed);
        }
        let terms_total = unlock_times.len();
        if terms_total == 0 || terms_total > MAX_TERMS {
            return Err(EscrowError::InvalidTermCount);
        }
        if term_amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        // The schedule must run forwards, so term n is never owed before
        // term n-1: release order and unlock order have to agree.
        let mut previous = 0u64;
        for index in 0..terms_total {
            let unlock = unlock_times
                .get(index)
                .ok_or(EscrowError::InvalidSchedule)?;
            if unlock <= previous {
                return Err(EscrowError::InvalidSchedule);
            }
            previous = unlock;
        }

        let total = term_amount
            .checked_mul(i128::from(terms_total))
            .ok_or(EscrowError::Overflow)?;

        let rate_limit = Self::grant_rate_limit_config(&env)?;
        let window_index = env.ledger().sequence() / rate_limit.window_ledgers;
        let rate_key = DataKey::SponsorGrantRateLimit(sponsor.clone());
        let previous: Option<SponsorGrantRateLimit> = env.storage().persistent().get(&rate_key);
        let next_count = match previous {
            Some(previous)
                if previous.generation == rate_limit.generation
                    && previous.window_index == window_index =>
            {
                if previous.count >= rate_limit.max_grants {
                    return Err(EscrowError::RateLimitExceeded);
                }
                previous.count + 1
            }
            _ => 1,
        };

        let registry_client = RegistryClient::new(&env, &config.registry);
        if !registry_client.is_verified(&institution) {
            return Err(EscrowError::InstitutionNotVerified);
        }

        // INVARIANT[INV-ESC-010]: the commitment is computed with checked
        // arithmetic and rejected on overflow before any transfer happens.
        Self::validate_token(&env, &token_id)?;

        let total = term_amount
            .checked_mul(i128::from(terms_total))
            .ok_or(EscrowError::Overflow)?;

        // INVARIANT[INV-ESC-001]: the full commitment enters the contract in the
        // same call that creates the grant, so no active grant is underfunded.
        let grant_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextGrantId)
            .unwrap_or(0);
        // A scheduled term unlocks by the clock, so it carries no dispute
        // window: the sponsor's check is cancelling before the term unlocks.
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
            dispute_window: 0,
        };
        // Effects before interaction: record the grant and its schedule before
        // calling the token. A trap rolls every write back.
        Self::put_grant(&env, grant_id, &grant);
        let schedule_key = DataKey::Schedule(grant_id);
        env.storage().persistent().set(&schedule_key, &unlock_times);
        env.storage()
            .persistent()
            .extend_ttl(&schedule_key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Self::index_beneficiary(&env, &beneficiary, grant_id);
        Self::index_sponsor_grant(&env, &sponsor, grant_id)?;
        Self::append_index(
            &env,
            &DataKey::InstitutionGrants(institution.clone()),
            grant_id,
        );
        env.storage()
            .instance()
            // INVARIANT[INV-ESC-009]: the id came from a counter that only ever
            // increases, so ids are unique and never reused.
            .set(&DataKey::NextGrantId, &(grant_id + 1));
        Self::bump_instance(&env);

        token::TokenClient::new(&env, &token_id).transfer(
            &sponsor,
            &env.current_contract_address(),
            &total,
        );
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &token_id);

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
    /// Before the attestation is validated, a previous term that is already
    /// past its dispute window is settled in the same call (lazy release). That
    /// keeps a due term from blocking the next attestation when nobody has
    /// called [`Self::sweep`] or [`Self::release_term`]. Lazy settlement is
    /// best effort: a term that is not due, disputed, or whose institution the
    /// registry will not pay is left untouched, and the attestation then fails
    /// or succeeds on its own merits.
    ///
    /// Authorises: the grant's `institution` address.
    /// Authorises: the grant's `institution` address, or the delegate it
    /// nominated with [`Self::set_attester`] when a delegation is active.
    /// Authorises: the institution's operator key in the registry, which
    /// starts as the institution address and can rotate without touching
    /// the payout address.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
escrow.attest_term(&grant_id, &0, &None);
assert_eq!(escrow.get_term(&grant_id, &0).status, TermStatus::Attested);
```
"#
    )]
    pub fn attest_term(
        env: Env,
        grant_id: u64,
        term_index: u32,
        evidence_hash: Option<String>,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        // INVARIANT[INV-ESC-005]: the grant's institution attests, nobody else.
        match Self::attester_of(&env, &grant.institution) {
            Some(attester) => attester.require_auth(),
            None => grant.institution.require_auth(),
        }
        RegistryClient::new(&env, &config.registry)
            .operator_of(&grant.institution)
            .require_auth();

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
        // A suspended institution cannot make new claims against its grants.
        let registry_client = RegistryClient::new(&env, &config.registry);
        if !registry_client.is_verified(&grant.institution) {
            return Err(EscrowError::InstitutionNotVerified);
        }
        if Self::schedule(&env, grant_id).is_some() {
            return Err(EscrowError::ScheduledGrant);
        }
        Self::require_in_range(&grant, term_index)?;
        // INVARIANT[INV-ESC-004]: terms settle strictly in order, so only the
        // current term can be attested.
        if term_index != grant.next_term {
            return Err(EscrowError::OutOfOrderTerm);
        }

        let mut term = Self::load_term(&env, grant_id, term_index);
        // INVARIANT[INV-ESC-003]: Pending -> Attested is the only inbound edge.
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
        term.release_after = now
            .checked_add(grant.dispute_window)
            .ok_or(EscrowError::Overflow)?;
        term.evidence_hash = evidence_hash.clone();
        Self::put_term(&env, grant_id, term_index, &term);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);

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

    /// Nominates a third-party attester for `institution`.
    ///
    /// While a delegate is set it is the only address that can call
    /// [`Self::attest_term`] for grants naming `institution`. The delegate has
    /// no other escrow powers: it cannot release, cancel, or dispute, and it
    /// never gets access to the payout address. The institution keeps the
    /// ability to revoke the delegation at any time.
    ///
    /// Authorises: `institution`.
    pub fn set_attester(
        env: Env,
        institution: Address,
        attester: Address,
    ) -> Result<(), EscrowError> {
        Self::config(&env)?;
        institution.require_auth();

        let key = DataKey::Attester(institution.clone());
        env.storage().persistent().set(&key, &attester);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        events::AttesterDelegated {
            institution,
            attester,
        }
        .publish(&env);
        Ok(())
    }

    /// Revokes any attester delegation for `institution`, restoring the
    /// institution's own authority to attest. Traps with `NoAttester` when no
    /// delegation is active.
    ///
    /// Authorises: `institution`.
    pub fn revoke_attester(env: Env, institution: Address) -> Result<(), EscrowError> {
        Self::config(&env)?;
        institution.require_auth();

        let key = DataKey::Attester(institution.clone());
        if !env.storage().persistent().has(&key) {
            return Err(EscrowError::NoAttester);
        }
        env.storage().persistent().remove(&key);

        events::AttesterRevoked { institution }.publish(&env);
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
    /// For a scheduled grant the term must be the grant's next one
    /// (`OutOfOrderTerm`) and its unlock time must have arrived (`TermLocked`);
    /// no attestation is involved.
    ///
    /// Traps if the institution has since been suspended — see the module docs
    /// for how that unwinds.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.attest_term(&grant_id, &0, &None);
# env.ledger().with_mut(|l| l.timestamp += 604_801);
escrow.release_term(&grant_id, &0);
assert_eq!(escrow.get_term(&grant_id, &0).status, TermStatus::Released);
```
"#
    )]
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

        // INVARIANT[INV-ESC-007]: payout_of fails for a suspended institution, so
        // suspension blocks release of a term already escrowed.
        // INVARIANT[INV-ESC-006]: the payee is the registry's payout address, never
        // the caller and never the beneficiary.
        let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
        // Checks-effects-interactions: persist the settled state before the
        // token transfer, so a reentrant call cannot observe the term as still
        // owed. A trap rolls the writes back.
        // term_owed() reads persistent entries; nothing in this call changes
        // them, so read once and reuse for the transfer, the running total and
        // the event. The term carries its own token in a multi-token grant, and
        // the grant's totals are single-token figures, so they move only when
        // the term pays in the grant's own token.
        let (token_id, amount) = Self::term_owed(&env, grant_id, term_index, &grant);
        Self::pay(&env, &token_id, &payout, amount);

        term.status = TermStatus::Released;
        Self::put_term(&env, grant_id, term_index, &term);
        if token_id == grant.token {
            grant.total_released += amount;
        }
        Self::advance(&env, grant_id, &mut grant);
        Self::pay(&env, &grant.token, &payout, grant.term_amount);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &token_id);

        events::TermReleased {
            grant_id,
            term_index,
            payout,
            amount,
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
    /// Each skipped id emits `sweep_skipped` with a typed reason, so a keeper
    /// can see what is left without re-reading every grant.
    ///
    /// Failure isolation is bounded by Soroban transaction semantics: a skip
    /// is decided before any token moves, but if a transfer or storage write
    /// does trap, the whole transaction reverts. Keepers should pre-filter with
    /// [`Self::settleable`] to hand over a batch that will settle in full.
    ///
    /// Returns how many terms were released.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.attest_term(&grant_id, &0, &None);
# env.ledger().with_mut(|l| l.timestamp += 604_801);
let released = escrow.sweep(&vec![&env, grant_id]);
assert_eq!(released, 1);
```
"#
    )]
    pub fn sweep(env: Env, grant_ids: Vec<u64>) -> Result<u32, EscrowError> {
        let config = Self::config(&env)?;
        if grant_ids.len() > config.max_batch_size {
            return Err(EscrowError::BatchTooLarge);
        }

        let now = env.ledger().timestamp();
        let registry = RegistryClient::new(&env, &config.registry);
        let mut released: u32 = 0;
        // Only the post-batch invariant check reads this, so it does not
        // exist in a release build.
        #[cfg(any(test, debug_assertions))]
        let mut settled_token: Option<Address> = None;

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

            // Effects before interaction, matching `release_term`.
            // One read per term, reused below: term_owed() hits persistent
            // storage and this loop runs once per grant in the batch.
            let (token_id, amount) = Self::term_owed(&env, grant_id, term_index, &grant);
            Self::pay(&env, &token_id, &payout, amount);
            term.status = TermStatus::Released;
            Self::put_term(&env, grant_id, term_index, &term);
            if token_id == grant.token {
                grant.total_released += amount;
            }
            Self::advance(&env, grant_id, &mut grant);
            Self::pay(&env, &grant.token, &payout, grant.term_amount);
            #[cfg(any(test, debug_assertions))]
            {
                settled_token = Some(token_id.clone());
            }

            events::TermReleased {
                grant_id,
                term_index,
                payout,
                amount,
            }
            .publish(&env);
        }

        // Balance conservation is a property of the whole escrow, not of one
        // settlement, so a single check after the batch asserts exactly what a
        // check per grant did. Running it inside the loop made the cost
        // quadratic in the batch size: the checker itself walks every grant.
        #[cfg(any(test, debug_assertions))]
        if let Some(token) = settled_token {
            Self::debug_assert_balance_conservation(&env, &token);
        }

        Ok(released)
    }

    /// Freezes an attested term before its window closes.
    ///
    /// Authorises: the grant's `sponsor`.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.attest_term(&grant_id, &0, &None);
escrow.dispute_term(&grant_id, &0);
assert_eq!(escrow.get_term(&grant_id, &0).status, TermStatus::Disputed);
```
"#
    )]
    pub fn dispute_term(env: Env, grant_id: u64, term_index: u32) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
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
        // INVARIANT[INV-ESC-003]: Attested -> Disputed is the only way in.
        if term.status != TermStatus::Attested {
            return Err(EscrowError::TermNotAttested);
        }
        // INVARIANT[INV-ESC-008]: dispute and release are mutually exclusive; the
        // window is the boundary between them.
        if env.ledger().timestamp() >= term.release_after {
            return Err(EscrowError::DisputeWindowClosed);
        }

        term.status = TermStatus::Disputed;
        Self::put_term(&env, grant_id, term_index, &term);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);
        grant.total_disputed += Self::first_token_owed(&env, grant_id, term_index, &grant);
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
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.attest_term(&grant_id, &0, &None);
# escrow.dispute_term(&grant_id, &0);
escrow.resolve_dispute(&grant_id, &0, &false); // refund the sponsor
assert_eq!(escrow.get_term(&grant_id, &0).status, TermStatus::Refunded);
```
"#
    )]
    pub fn resolve_dispute(
        env: Env,
        grant_id: u64,
        term_index: u32,
        release: bool,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        // INVARIANT[INV-ESC-005]: only the escrow admin, a role distinct from the
        // registry admin, resolves a dispute.
        config.admin.require_auth();

        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(&env, grant_id, term_index);
        // INVARIANT[INV-ESC-003]: Disputed -> Released | Refunded, and both are final.
        if term.status != TermStatus::Disputed {
            return Err(EscrowError::TermNotDisputed);
        }

        // Read once: the outcome moves the same amount, in the term's own
        // token, whichever way it goes.
        let (token_id, amount) = Self::term_owed(&env, grant_id, term_index, &grant);
        let counts_toward_totals = token_id == grant.token;
        if release {
            // INVARIANT[INV-ESC-006]: a released dispute pays the registry payout.
            let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
            Self::pay(&env, &token_id, &payout, amount);
            if counts_toward_totals {
                grant.total_released += amount;
            }
            term.status = TermStatus::Released;
            Self::put_term(&env, grant_id, term_index, &term);
            Self::advance(&env, grant_id, &mut grant);
            Self::pay(&env, &grant.token, &payout, grant.term_amount);
        } else {
            Self::pay(&env, &token_id, &grant.sponsor, amount);
            if counts_toward_totals {
                grant.total_refunded += amount;
            }
            term.status = TermStatus::Refunded;
            Self::put_term(&env, grant_id, term_index, &term);
            Self::advance(&env, grant_id, &mut grant);
            Self::pay(&env, &grant.token, &grant.sponsor, grant.term_amount);
            events::TermRefunded {
                grant_id,
                term_index,
                sponsor: grant.sponsor.clone(),
                amount,
            }
            .publish(&env);
        }
        Self::put_term(&env, grant_id, term_index, &term);
        Self::advance(&env, grant_id, &mut grant);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);

        events::DisputeResolved {
            grant_id,
            term_index,
            released: release,
            amount,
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
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
escrow.cancel_grant(&grant_id);
assert_eq!(escrow.get_grant(&grant_id).status, GrantStatus::Cancelled);
```
"#
    )]
    pub fn cancel_grant(env: Env, grant_id: u64) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        // INVARIANT[INV-ESC-005]: only the sponsor withdraws its own commitment.
        grant.sponsor.require_auth();
        Self::require_active(&grant)?;

        // INVARIANT[INV-ESC-011]: cancellation cannot interrupt a live claim.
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

        // `next_term` never exceeds `terms_total`, but guard the subtraction
        // explicitly so a broken invariant fails as an error, not a wrap.
        let remaining_terms = grant
            .terms_total
            .checked_sub(grant.next_term)
            .ok_or(EscrowError::Overflow)?;

        // Effects before interaction: close the grant before refunding, so a
        // reentrant cancel or sweep sees it as already cancelled.
        grant.status = GrantStatus::Cancelled;
        Self::put_grant(&env, grant_id, &grant);

        // One transfer per term, since a multi-token grant gives each term its
        // own token. The current term is Pending here — release_partial needs
        // an attested term — so no term carries a partial claim and each is
        // refunded in full. `refund` is the reported figure and the grant's
        // totals are single-token, so it counts the grant's own token only.
        let mut refund: i128 = 0;
        for term_index in grant.next_term..grant.terms_total {
            let (token_id, amount) = Self::term_asset(&env, grant_id, term_index, &grant);
            if amount > 0 {
                Self::pay(&env, &token_id, &grant.sponsor, amount);
            }
            if token_id == grant.token {
                refund = refund.checked_add(amount).ok_or(EscrowError::Overflow)?;
            }
        }

        grant.total_refunded += refund;
        grant.status = GrantStatus::Cancelled;
        let total_released = grant.total_released;
        let total_refunded = grant.total_refunded;
        let total_disputed = grant.total_disputed;
        Self::put_grant(&env, grant_id, &grant);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);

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
    /// Active grants and unknown ids are skipped. The per-term records
    /// and release schedule of a pruned grant are left to expire under their
    /// existing TTL; callers should rely on the event history for historical grant data.
    /// Permissionless and limited to `MAX_PRUNE` ids per call.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.cancel_grant(&grant_id);
let pruned = escrow.prune(&vec![&env, grant_id]);
assert_eq!(pruned, 1);
```
"#
    )]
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

    /// Creates a grant in which term `i` holds `amounts[i]` of `tokens[i]`.
    /// The grant record shows the first term's token and amount. Every token
    /// is validated as a deployed SEP-41 contract (see
    /// [`Self::create_grant`]) before any transfer, so one invalid token
    /// rejects the whole grant with [`EscrowError::InvalidToken`].
    ///
    /// Authorises: `sponsor`.
    pub fn create_multi_token_grant(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        tokens: Vec<Address>,
        amounts: Vec<i128>,
    ) -> Result<u64, EscrowError> {
        sponsor.require_auth();
        let config = Self::config(&env)?;
        if tokens.is_empty() || tokens.len() != amounts.len() {
            return Err(EscrowError::InvalidTermCount);
        }
        if amounts.iter().any(|a| a <= 0) {
            return Err(EscrowError::InvalidAmount);
        }
        if !RegistryClient::new(&env, &config.registry).is_verified(&institution) {
            return Err(EscrowError::InstitutionNotVerified);
        }
        for token_id in tokens.iter() {
            Self::validate_token(&env, &token_id)?;
        }

        let grant_id = Self::next_grant_id(env.clone());
        for (i, (token_id, amount)) in tokens.iter().zip(amounts.iter()).enumerate() {
            token::TokenClient::new(&env, &token_id).transfer(
                &sponsor,
                env.current_contract_address(),
                &amount,
            );
            let key = DataKey::TermAsset(grant_id, i as u32);
            env.storage().persistent().set(&key, &(token_id, amount));
            env.storage()
                .persistent()
                .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        }
        // Mark the grant so a reader pricing it knows the per-term entries
        // exist and must be opened; without this every reader would have to
        // open them to find out, which costs a read per term on the single
        // token grants that have none.
        let multi_key = DataKey::MultiToken(grant_id);
        env.storage().persistent().set(&multi_key, &true);
        env.storage()
            .persistent()
            .extend_ttl(&multi_key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        let grant = Grant {
            sponsor: sponsor.clone(),
            beneficiary: beneficiary.clone(),
            institution: institution.clone(),
            token: tokens.get_unchecked(0),
            term_amount: amounts.get_unchecked(0),
            terms_total: tokens.len(),
            next_term: 0,
            status: GrantStatus::Active,
            created_at: env.ledger().timestamp(),
            total_released: 0,
            total_refunded: 0,
            total_disputed: 0,
            // Multi-token grants take the contract-wide window: there is no
            // per-grant override on this entrypoint to carry one.
            dispute_window: config.dispute_window,
        };
        Self::put_grant(&env, grant_id, &grant);
        Self::index_beneficiary(&env, &beneficiary, grant_id);
        env.storage()
            .instance()
            .set(&DataKey::NextGrantId, &(grant_id + 1));
        Self::bump_instance(&env);

        events::GrantCreated {
            grant_id,
            sponsor,
            institution,
            beneficiary,
            token: grant.token,
            term_amount: grant.term_amount,
            terms_total: grant.terms_total,
            total_funded: grant.term_amount,
        }
        .publish(&env);
        Ok(grant_id)
    }

    /// Pays part of an attested term once its dispute window has elapsed. The
    /// rest stays locked and settles through the usual paths, so `amount` must
    /// be less than what is still owed.
    ///
    /// Authorises: the institution's operator key in the registry. Funds
    /// still go only to the registered payout address.
    pub fn release_partial(
        env: Env,
        grant_id: u64,
        term_index: u32,
        amount: i128,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        RegistryClient::new(&env, &config.registry)
            .operator_of(&grant.institution)
            .require_auth();
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Attested {
            return Err(EscrowError::TermNotAttested);
        }
        if env.ledger().timestamp() < term.release_after {
            return Err(EscrowError::DisputeWindowOpen);
        }
        // A term of a multi-token grant is paid in its own token, and Claimed
        // is measured against that term's own amount rather than the grant's.
        let (token_id, term_amount) = Self::term_asset(&env, grant_id, term_index, &grant);
        let owed = Self::term_owed(&env, grant_id, term_index, &grant).1;
        if amount <= 0 || amount >= owed {
            return Err(EscrowError::InvalidAmount);
        }

        let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
        Self::pay(&env, &token_id, &payout, amount);
        let key = DataKey::Claimed(grant_id, term_index);
        env.storage()
            .persistent()
            .set(&key, &(term_amount - owed + amount));
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        // The grant's totals are single-token figures.
        if token_id == grant.token {
            grant.total_released += amount;
        }
        Self::put_grant(&env, grant_id, &grant);

        events::TermPartiallyReleased {
            grant_id,
            term_index,
            payout,
            amount,
        }
        .publish(&env);
        Ok(())
    }

    /// Stores a reusable term structure and returns its id.
    ///
    /// Authorises: `owner`.
    pub fn create_template(
        env: Env,
        owner: Address,
        term_amount: i128,
        terms_total: u32,
    ) -> Result<u64, EscrowError> {
        owner.require_auth();
        Self::config(&env)?;
        if term_amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if terms_total == 0 {
            return Err(EscrowError::InvalidTermCount);
        }
        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextTemplateId)
            .unwrap_or(0);
        let key = DataKey::Template(id);
        env.storage()
            .persistent()
            .set(&key, &(term_amount, terms_total));
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        env.storage()
            .instance()
            .set(&DataKey::NextTemplateId, &(id + 1));
        Self::bump_instance(&env);
        Ok(id)
    }

    /// [`Self::create_grant`] with the amount and term count of a template.
    ///
    /// Authorises: `sponsor`.
    pub fn create_grant_from_template(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        template_id: u64,
    ) -> Result<u64, EscrowError> {
        let (term_amount, terms_total): (i128, u32) = env
            .storage()
            .persistent()
            .get(&DataKey::Template(template_id))
            .ok_or(EscrowError::TemplateNotFound)?;
        Self::create_grant(
            env,
            sponsor,
            beneficiary,
            institution,
            token_id,
            term_amount,
            terms_total,
            // Templates carry an amount and a term count, not a window, so a
            // grant made from one takes the contract-wide default.
            None,
        )
    }

    /// Changes the per-sponsor grant creation limit.
    ///
    /// Both values must be non-zero. Updating the settings starts a fresh
    /// counting generation, so prior counters cannot unexpectedly block or
    /// bypass the new limit.
    ///
    /// Authorises: escrow admin.
    pub fn set_grant_rate_limit(
        env: Env,
        max_grants: u32,
        window_ledgers: u32,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        config.admin.require_auth();
        if max_grants == 0 || window_ledgers == 0 {
            return Err(EscrowError::InvalidRateLimit);
        }
        let mut rate_limit = Self::grant_rate_limit_config(&env)?;
        rate_limit.generation = rate_limit
            .generation
            .checked_add(1)
            .ok_or(EscrowError::Overflow)?;
        rate_limit.max_grants = max_grants;
        rate_limit.window_ledgers = window_ledgers;
        env.storage()
            .instance()
            .set(&DataKey::GrantRateLimitConfig, &rate_limit);
        Self::bump_instance(&env);
        Ok(())
    }

    /// Returns the current grant creation limit.
    pub fn get_grant_rate_limit(env: Env) -> Result<GrantRateLimitConfig, EscrowError> {
        Self::grant_rate_limit_config(&env)
    }

    // ----- views ------------------------------------------------------------

    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
let grant = escrow.get_grant(&grant_id);
assert_eq!(grant.terms_total, 4);
```
"#
    )]
    pub fn get_grant(env: Env, grant_id: u64) -> Result<Grant, EscrowError> {
        Self::get_grant_or_err(&env, grant_id)
    }

    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
assert_eq!(escrow.get_term(&grant_id, &0).status, TermStatus::Pending);
```
"#
    )]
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
    /// The position in the returned vector is the term index.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
assert_eq!(escrow.get_terms(&grant_id).len(), 4);
```
"#
    )]
    pub fn get_terms(env: Env, grant_id: u64) -> Result<Vec<Term>, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        let schedule = Self::schedule(&env, grant_id);
        let mut terms = Vec::new(&env);
        for term_index in 0..grant.terms_total {
            terms.push_back(Self::view_term(&env, grant_id, term_index, &schedule));
        }
        Ok(terms)
    }

    /// Counts of a grant's terms broken down by [`TermStatus`].
    ///
    /// Returns the summary in one read so a client can render progress without
    /// pulling the full timeline via [`Self::get_terms`]. Because terms settle
    /// strictly in order, nothing past `next_term` has ever been written to
    /// storage, so only indices up through `next_term` are read and the
    /// remaining tail is folded directly into `pending`.
    ///
    /// Counts match the statuses reported by [`Self::get_terms`] and always sum
    /// to `grant.terms_total`. On a cancelled grant, unsettled terms were never
    /// written as `Refunded` and therefore still count as `pending`.
    pub fn term_counts(env: Env, grant_id: u64) -> Result<TermCounts, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        let mut counts = TermCounts::default();
        let written_end = core::cmp::min(grant.next_term.saturating_add(1), grant.terms_total);
        for term_index in 0..written_end {
            match Self::load_term(&env, grant_id, term_index).status {
                TermStatus::Pending => counts.pending += 1,
                TermStatus::Attested => counts.attested += 1,
                TermStatus::Disputed => counts.disputed += 1,
                TermStatus::Released => counts.released += 1,
                TermStatus::Refunded => counts.refunded += 1,
            }
        }
        counts.pending += grant.terms_total - written_end;
        Ok(counts)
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
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.attest_term(&grant_id, &0, &None);
# env.ledger().with_mut(|l| l.timestamp += 604_801);
assert_eq!(escrow.settleable(&vec![&env, grant_id]), vec![&env, grant_id]);
```
"#
    )]
    pub fn settleable(env: Env, grant_ids: Vec<u64>) -> Result<Vec<u64>, EscrowError> {
        let config = Self::config(&env)?;
        if grant_ids.len() > config.max_batch_size {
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
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
assert_eq!(escrow.locked_amount(&grant_id), 200_0000000);
```
"#
    )]
    pub fn locked_amount(env: Env, grant_id: u64) -> Result<i128, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        // INVARIANT[INV-ESC-002]: a finished or cancelled grant owes nothing.
        if grant.status != GrantStatus::Active {
            return Ok(0);
        }
        // Amounts denominated in different tokens cannot be added, so this
        // reports what is still locked in the grant's own token only.
        let remaining_terms = grant
            .terms_total
            .checked_sub(grant.next_term)
            .ok_or(EscrowError::Overflow)?;

        if Self::is_multi_token(&env, grant_id) {
            // Each term has its own token and amount, so they are summed one
            // by one rather than multiplied, each net of any partial release.
            let mut locked: i128 = 0;
            for term_index in grant.next_term..grant.terms_total {
                locked = locked
                    .checked_add(Self::first_token_owed(&env, grant_id, term_index, &grant))
                    .ok_or(EscrowError::Overflow)?;
            }
            return Ok(locked);
        }

        let locked = grant
            .term_amount
            .checked_mul(i128::from(remaining_terms))
            .ok_or(EscrowError::Overflow)?;
        if remaining_terms == 0 {
            return Ok(0);
        }
        let claimed =
            grant.term_amount - Self::term_owed(&env, grant_id, grant.next_term, &grant).1;
        locked.checked_sub(claimed).ok_or(EscrowError::Overflow)
    }

    /// Current attester delegate for `institution`, if one is set.
    pub fn get_attester(env: Env, institution: Address) -> Option<Address> {
        Self::attester_of(&env, &institution)
    }

    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
assert_eq!(escrow.get_config().dispute_window, 604_800);
```
"#
    )]
    pub fn get_config(env: Env) -> Result<Config, EscrowError> {
        Self::config(&env)
    }

    /// Starts a handover of the dispute-resolution role.
    ///
    /// The new admin only takes over once it calls `accept_admin`, so a
    /// mistyped address cannot capture the role. Proposing again replaces any
    /// pending proposal. This never touches the registry admin.
    ///
    /// Authorises: the current escrow `admin`.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        config.admin.require_auth();

        env.storage()
            .instance()
            .set(&DataKey::PendingAdmin, &new_admin);
        Self::bump_instance(&env);

        events::AdminProposed {
            admin: config.admin,
            new_admin,
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraws a pending admin proposal.
    ///
    /// Authorises: the current escrow `admin`.
    pub fn cancel_admin_proposal(env: Env) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        config.admin.require_auth();
        if !env.storage().instance().has(&DataKey::PendingAdmin) {
            return Err(EscrowError::NoPendingAdmin);
        }
        env.storage().instance().remove(&DataKey::PendingAdmin);
        Ok(())
    }

    /// Completes the handover: the pending admin becomes the admin.
    ///
    /// Authorises: the pending admin.
    pub fn accept_admin(env: Env) -> Result<(), EscrowError> {
        let mut config = Self::config(&env)?;
        let pending: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingAdmin)
            .ok_or(EscrowError::NoPendingAdmin)?;
        pending.require_auth();

        let old_admin = config.admin.clone();
        config.admin = pending.clone();
        env.storage().instance().set(&DataKey::Config, &config);
        env.storage().instance().remove(&DataKey::PendingAdmin);
        Self::bump_instance(&env);

        events::AdminChanged {
            old_admin,
            new_admin: pending,
        }
        .publish(&env);
        Ok(())
    }

    /// The admin proposed by `propose_admin`, if any.
    pub fn pending_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::PendingAdmin)
    }

    /// Semver version of the escrow contract stored at initialization.
    pub fn version(env: Env) -> Result<String, EscrowError> {
        env.storage()
            .instance()
            .get(&DataKey::Version)
            .ok_or(EscrowError::NotInitialized)
    }

    /// Update the maximum batch size accepted by batched entrypoints.
    ///
    /// Only the escrow admin may call this. The value must be between 1 and
    /// `MAX_BATCH_SIZE_CEILING` inclusive so a batch stays inside the ledger
    /// resource budget.
    pub fn set_max_batch_size(env: Env, max_batch_size: u32) -> Result<(), EscrowError> {
        let mut config = Self::config(&env)?;
        config.admin.require_auth();
        if max_batch_size == 0 || max_batch_size > MAX_BATCH_SIZE_CEILING {
            return Err(EscrowError::InvalidBatchSize);
        }
        config.max_batch_size = max_batch_size;
        env.storage().instance().set(&DataKey::Config, &config);
        Self::bump_instance(&env);
        Ok(())
    }

    /// Current configured maximum batch size.
    pub fn get_max_batch_size(env: Env) -> Result<u32, EscrowError> {
        Ok(Self::config(&env)?.max_batch_size)
    }

    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};
# let env = Env::default();
# env.mock_all_auths();
# let registry_id = env.register(InstitutionRegistry, ());
# let registry = InstitutionRegistryClient::new(&env, &registry_id);
# registry.initialize(&Address::generate(&env));
# let escrow_id = env.register(TuitionEscrow, ());
# let escrow = TuitionEscrowClient::new(&env, &escrow_id);
# escrow.initialize(&Address::generate(&env), &registry_id, &604_800);
# let sponsor = Address::generate(&env);
# let beneficiary = Address::generate(&env);
# let institution = Address::generate(&env);
# let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
# let token_id = sac.address();
# token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &10_000_0000000);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.verify(&institution);
assert_eq!(escrow.next_grant_id(), 0);
```
"#
    )]
    pub fn next_grant_id(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::NextGrantId)
            .unwrap_or(0)
    }

    /// True when `token` is on the admin-managed allowlist.
    pub fn is_token_allowed(env: Env, token: Address) -> bool {
        let key = DataKey::AllowedToken(token);
        let allowed = env.storage().persistent().has(&key);
        if allowed {
            env.storage()
                .persistent()
                .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        }
        allowed
    }

    /// Every grant id naming `institution`, in creation order.
    pub fn grants_by_institution(env: Env, institution: Address) -> Vec<u64> {
        Self::read_index(&env, &DataKey::InstitutionGrants(institution))
    }

    /// Proposes replacing this contract's code. Starts the upgrade timelock:
    /// the proposal cannot be applied for [`UPGRADE_TIMELOCK_SECS`], so sponsors
    /// can inspect [`Self::pending_upgrade`] and withdraw if they object. A new
    /// proposal replaces an earlier one and restarts the clock.
    ///
    /// Authorises: the contract admin.
    pub fn propose_upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), EscrowError> {
        Self::config(&env)?.admin.require_auth();
        let executable_after = env.ledger().timestamp() + UPGRADE_TIMELOCK_SECS;
        env.storage().instance().set(
            &DataKey::PendingUpgrade,
            &PendingUpgrade {
                wasm_hash: new_wasm_hash.clone(),
                executable_after,
            },
        );
        Self::bump_instance(&env);
        events::UpgradeProposed {
            wasm_hash: new_wasm_hash,
            executable_after,
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraws the pending upgrade proposal.
    ///
    /// Authorises: the contract admin.
    pub fn cancel_upgrade(env: Env) -> Result<(), EscrowError> {
        Self::config(&env)?.admin.require_auth();
        let pending: PendingUpgrade = env
            .storage()
            .instance()
            .get(&DataKey::PendingUpgrade)
            .ok_or(EscrowError::NoPendingUpgrade)?;
        env.storage().instance().remove(&DataKey::PendingUpgrade);
        events::UpgradeCancelled {
            wasm_hash: pending.wasm_hash,
        }
        .publish(&env);
        Ok(())
    }

    /// Applies the pending upgrade once its timelock has elapsed. Only the code
    /// changes: storage, and any tokens the contract holds, are untouched.
    ///
    /// Authorises: the contract admin.
    pub fn apply_upgrade(env: Env) -> Result<(), EscrowError> {
        Self::config(&env)?.admin.require_auth();
        let pending: PendingUpgrade = env
            .storage()
            .instance()
            .get(&DataKey::PendingUpgrade)
            .ok_or(EscrowError::NoPendingUpgrade)?;
        if env.ledger().timestamp() < pending.executable_after {
            return Err(EscrowError::UpgradeTimelockActive);
        }
        env.storage().instance().remove(&DataKey::PendingUpgrade);
        events::Upgraded {
            wasm_hash: pending.wasm_hash.clone(),
        }
        .publish(&env);
        env.deployer()
            .update_current_contract_wasm(pending.wasm_hash);
        Ok(())
    }

    /// The pending upgrade proposal, if any.
    pub fn pending_upgrade(env: Env) -> Option<PendingUpgrade> {
        env.storage().instance().get(&DataKey::PendingUpgrade)
    }

    /// Returns grant ids created by `sponsor` in creation order.
    ///
    /// `start` is a per-sponsor position, not a grant id: position 0 is the
    /// first grant this sponsor ever created. Pages are stable because
    /// positions are append-only and never reused, even after a grant
    /// completes or is cancelled — filtering by status is the caller's
    /// decision. A `start` past the end (or an unknown sponsor) returns an
    /// empty vector rather than an error, so a caller can page until the
    /// result is short.
    ///
    /// `limit` is clamped to [`MAX_PAGE`] so one call cannot exceed the
    /// ledger's read budget.
    pub fn grants_by_sponsor(env: Env, sponsor: Address, start: u32, limit: u32) -> Vec<u64> {
        let total = Self::load_sponsor_grant_count(&env, &sponsor);
        let mut page = Vec::new(&env);
        if start >= total || limit == 0 {
            return page;
        }
        let capped = limit.min(MAX_PAGE);
        let end = start.saturating_add(capped).min(total);

        for position in start..end {
            let key = DataKey::SponsorGrantAt(sponsor.clone(), position);
            if let Some(grant_id) = env.storage().persistent().get::<_, u64>(&key) {
                // An expired entry is skipped by the branch above, which would
                // silently shorten a page, so a read keeps the index alive.
                // This adds no footprint entries: the key is already in it.
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                page.push_back(grant_id);
            }
        }
        page
    }

    /// Number of grants ever created by `sponsor`, regardless of current status.
    pub fn sponsor_grant_count(env: Env, sponsor: Address) -> u32 {
        Self::load_sponsor_grant_count(&env, &sponsor)
    }

    // ----- internal ---------------------------------------------------------

    /// Fails fast unless `token_id` is a deployed contract answering the
    /// SEP-41 metadata interface. Calling `decimals` through the `try_`
    /// client turns a non-contract address, or a contract that is not a
    /// token, into a typed error instead of a trap inside `transfer` after
    /// the sponsor has authorised the grant. Stellar Asset Contracts and
    /// other SEP-41 tokens answer `decimals`; this proves the address is a
    /// token contract, not that the token itself is trustworthy.
    fn validate_token(env: &Env, token_id: &Address) -> Result<(), EscrowError> {
        match token::TokenClient::new(env, token_id).try_decimals() {
            Ok(Ok(_)) => Ok(()),
            _ => Err(EscrowError::InvalidToken),
        }
    }

    fn config(env: &Env) -> Result<Config, EscrowError> {
        let config: Config = env
            .storage()
            .instance()
            .get(&DataKey::Config)
            .ok_or(EscrowError::NotInitialized)?;
        Self::bump_instance(env);
        Ok(config)
    }

    /// INVARIANT[INV-ESC-011]: Completed and Cancelled are terminal; every
    /// state-changing entry point funnels through this guard.
    fn attester_of(env: &Env, institution: &Address) -> Option<Address> {
        let key = DataKey::Attester(institution.clone());
        let attester: Option<Address> = env.storage().persistent().get(&key);
        if attester.is_some() {
            env.storage()
                .persistent()
                .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        }
        attester
    }

    fn grant_rate_limit_config(env: &Env) -> Result<GrantRateLimitConfig, EscrowError> {
        env.storage()
            .instance()
            .get(&DataKey::GrantRateLimitConfig)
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
    fn due_term_checked(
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
        let due = Self::due_term_checked(env, registry, grant_id, now, strict)?;
        let mut grant = due.grant;
        let mut term = due.term;

        Self::pay(env, &grant.token, &due.payout, grant.term_amount);

        term.status = TermStatus::Released;
        Self::put_term(env, grant_id, due.term_index, &term);
        grant.total_released += grant.term_amount;
        Self::advance(env, grant_id, &mut grant);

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

    fn append_index(env: &Env, key: &DataKey, grant_id: u64) {
        let mut ids: Vec<u64> = env.storage().persistent().get(key).unwrap_or(Vec::new(env));
        ids.push_back(grant_id);
        env.storage().persistent().set(key, &ids);
        env.storage()
            .persistent()
            .extend_ttl(key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    fn read_index(env: &Env, key: &DataKey) -> Vec<u64> {
        match env.storage().persistent().get::<_, Vec<u64>>(key) {
            Some(ids) => {
                env.storage()
                    .persistent()
                    .extend_ttl(key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                ids
            }
            None => Vec::new(env),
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
        Self::bump_instance(env);
        Ok(grant)
    }

    fn put_grant(env: &Env, grant_id: u64, grant: &Grant) {
        let key = DataKey::Grant(grant_id);
        env.storage().persistent().set(&key, grant);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    }

    /// Records the grant's per-sponsor creation position so
    /// [`Self::grants_by_sponsor`] can page through a sponsor's grants without
    /// loading every grant in the contract. Positions are append-only and never
    /// reused, so existing pages stay stable as the sponsor creates more
    /// grants.
    fn index_sponsor_grant(env: &Env, sponsor: &Address, grant_id: u64) -> Result<(), EscrowError> {
        let count_key = DataKey::SponsorGrantCount(sponsor.clone());
        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        let next_count = count.checked_add(1).ok_or(EscrowError::Overflow)?;

        let pos_key = DataKey::SponsorGrantAt(sponsor.clone(), count);
        env.storage().persistent().set(&pos_key, &grant_id);
        env.storage()
            .persistent()
            .extend_ttl(&pos_key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        env.storage().persistent().set(&count_key, &next_count);
        env.storage()
            .persistent()
            .extend_ttl(&count_key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Ok(())
    }

    fn load_sponsor_grant_count(env: &Env, sponsor: &Address) -> u32 {
        let key = DataKey::SponsorGrantCount(sponsor.clone());
        match env.storage().persistent().get::<_, u32>(&key) {
            Some(count) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                count
            }
            None => 0,
        }
    }

    /// Terms default to `Pending` rather than being written at creation, so a
    /// 12-term grant costs one storage entry instead of thirteen. Stored
    /// terms are extended on read, like grants, so periodic reads keep an
    /// attested term alive across a multi-year grant.
    fn load_term(env: &Env, grant_id: u64, term_index: u32) -> Term {
        let key = DataKey::Term(grant_id, term_index);
        match env.storage().persistent().get::<_, Term>(&key) {
            Some(term) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                term
            }
            None => Term {
                status: TermStatus::Pending,
                attested_at: 0,
                release_after: 0,
                evidence_hash: None,
            },
        }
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
            total_released: 0,
            total_refunded: 0,
            total_disputed: 0,
            dispute_window: config.dispute_window,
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

    fn index_beneficiary(env: &Env, beneficiary: &Address, grant_id: u64) {
        let beneficiary_key = DataKey::BeneficiaryGrants(beneficiary.clone());
        let mut beneficiary_grants: Vec<u64> = env
            .storage()
            .persistent()
            .get(&beneficiary_key)
            .unwrap_or_else(|| Vec::new(env));
        beneficiary_grants.push_back(grant_id);
        env.storage()
            .persistent()
            .set(&beneficiary_key, &beneficiary_grants);
        env.storage().persistent().extend_ttl(
            &beneficiary_key,
            ENTRY_TTL_THRESHOLD,
            ENTRY_TTL_EXTEND,
        );
    }

    /// What a term still owes, and the token it owes it in.
    ///
    /// A multi-token grant gives each term its own token and amount, and a
    /// partial release pays part of a term without advancing it, so both have
    /// to be read together: the amount still owed is the term's own amount
    /// less whatever has already been claimed against it.
    fn term_owed(env: &Env, grant_id: u64, term_index: u32, grant: &Grant) -> (Address, i128) {
        let (token_id, amount) = Self::term_asset(env, grant_id, term_index, grant);
        let claimed: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::Claimed(grant_id, term_index))
            .unwrap_or(0);
        (token_id, amount - claimed)
    }

    /// Whether a grant was created with per-term tokens.
    fn is_multi_token(env: &Env, grant_id: u64) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::MultiToken(grant_id))
            .unwrap_or(false)
    }

    fn term_asset(env: &Env, grant_id: u64, term_index: u32, grant: &Grant) -> (Address, i128) {
        env.storage()
            .persistent()
            .get(&DataKey::TermAsset(grant_id, term_index))
            .unwrap_or((grant.token.clone(), grant.term_amount))
    }

    /// What a term still owes, counted only when it pays in the grant's own
    /// token. The running totals on a grant record are single-token figures,
    /// so a term of a multi-token grant that pays in some other token
    /// contributes nothing to them.
    fn first_token_owed(env: &Env, grant_id: u64, term_index: u32, grant: &Grant) -> i128 {
        let (token_id, owed) = Self::term_owed(env, grant_id, term_index, grant);
        if token_id == grant.token {
            owed
        } else {
            0
        }
    }

    #[cfg(any(test, debug_assertions))]
    fn debug_assert_balance_conservation(env: &Env, token_id: &Address) {
        let next_grant_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextGrantId)
            .unwrap_or(0);
        let mut liabilities = 0i128;

        for grant_id in 0..next_grant_id {
            let grant: Grant = match env.storage().persistent().get(&DataKey::Grant(grant_id)) {
                Some(grant) => grant,
                None => continue,
            };
            if grant.status != GrantStatus::Active {
                continue;
            }

            // Every index below next_term is settled; the remaining terms are
            // liabilities, each net of whatever a partial release has already
            // paid out of it.
            let remaining_terms = grant
                .terms_total
                .checked_sub(grant.next_term)
                .expect("grant next term exceeds total terms");

            if Self::is_multi_token(env, grant_id) {
                // Each term carries its own token, so a grant whose own token
                // is not the one being checked can still hold terms payable in
                // it: they have to be walked individually.
                for term_index in grant.next_term..grant.terms_total {
                    let (term_token, owed) = Self::term_owed(env, grant_id, term_index, &grant);
                    if term_token != token_id.clone() {
                        continue;
                    }
                    liabilities = liabilities
                        .checked_add(owed)
                        .expect("escrow liability sum overflowed");
                }
                continue;
            }

            if grant.token != token_id.clone() {
                continue;
            }
            // Every term pays the grant's own amount. attest_term refuses any
            // index but next_term, and only an attested term can be released
            // in part, so next_term is the one term that can carry a claim and
            // a single read covers the grant.
            let mut grant_liability = grant
                .term_amount
                .checked_mul(i128::from(remaining_terms))
                .expect("grant liability overflowed");
            if remaining_terms > 0 {
                let claimed =
                    grant.term_amount - Self::term_owed(env, grant_id, grant.next_term, &grant).1;
                grant_liability = grant_liability
                    .checked_sub(claimed)
                    .expect("grant liability underflowed");
            }
            liabilities = liabilities
                .checked_add(grant_liability)
                .expect("escrow liability sum overflowed");
        }

        let balance =
            token::TokenClient::new(env, token_id).balance(&env.current_contract_address());
        assert_eq!(
            balance, liabilities,
            "escrow token balance does not match outstanding term liabilities"
        );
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
        // INVARIANT[INV-ESC-002]: the only writer of next_term, incremented by
        // exactly one after a settlement.
        // INVARIANT[INV-ESC-004]: next_term never decreases and stops at
        // terms_total, where the grant becomes Completed.
        grant.next_term += 1;
        if grant.next_term == grant.terms_total {
            grant.status = GrantStatus::Completed;
            Self::clear_recovery(env, grant_id);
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

    fn recovery_delay(config: &Config) -> u64 {
        core::cmp::max(config.dispute_window, MIN_RECOVERY_DELAY)
    }

    fn clear_recovery(env: &Env, grant_id: u64) {
        let key = DataKey::Recovery(grant_id);
        if env.storage().persistent().has(&key) {
            env.storage().persistent().remove(&key);
        }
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
