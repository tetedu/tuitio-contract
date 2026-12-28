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
use types::TermRecord;
pub use types::{
    Amendment, Analytics, ArchivedGrant, Config, DataKey, Dispute, DisputeTier, DisputeTierConfig,
    Grant, GrantRateLimitConfig, GrantSettings, GrantStatus, MultiSigConfig, MultiSigProposal,
    Operation, PendingUpgrade, RecoveryProposal, SkipReason, SponsorGrantRateLimit,
    SponsorPortfolio, Term, TermCounts, TermStatus, AMENDMENT_TTL, CONTRACT_VERSION,
    DEFAULT_PROPOSAL_TTL, MAX_EVIDENCE_HASH_LEN, MAX_PAGE, MAX_SIGNERS,
};

use soroban_sdk::{contract, contractimpl, token, Address, BytesN, Env, String, Vec};

const DAY_IN_LEDGERS: u32 = 17_280;
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Most grants a single `sweep` will settle. Each one costs a grant read, a
/// term read, a cross-contract call and a token transfer, so the cap keeps a
/// batch inside the ledger's resource budget.
/// The batch size a contract starts with, changeable by the admin through
/// [`TuitionEscrow::set_max_batch_size`]. The cap keeps a batch inside the
/// ledger's resource budget and has to leave room for the events a settling
/// grant emits — a term release plus the completion summary, roughly 830 bytes
/// each — because a batch of grants that all finish in the same call is what
/// pushes a larger batch over the 16 KiB event limit.
const MAX_SWEEP: u32 = 15;
/// Highest maximum batch size an admin may configure. Keeps every batched
/// entrypoint within the ledger's resource budget.
const MAX_BATCH_SIZE_CEILING: u32 = 100;
/// Grants outlive the instance bump cadence; a multi-year degree is in scope.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;
const DEFAULT_MAX_GRANTS_PER_WINDOW: u32 = 10;
const DEFAULT_GRANT_RATE_LIMIT_WINDOW_LEDGERS: u32 = DAY_IN_LEDGERS;

/// Most terms one grant may carry, so a schedule cannot grow past what a
/// single settlement pass can walk.
pub const MAX_TERMS: u32 = 120;

/// Bits used per term status in the packed term-state bitmap.
const TERM_STATUS_BITS: u32 = 3;
/// Three-bit term statuses packed into one `u32` bitmap word.
const TERMS_PER_STATE_WORD: u32 = 32 / TERM_STATUS_BITS;
const TERM_STATUS_MASK: u32 = 0b111;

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

/// Maximum grants a single `archive` call will move. Archiving writes off a
/// grant's packed term entries as well as its record, so it carries a fixed
/// cap of its own rather than the configurable batch limit.
const MAX_ARCHIVE: u32 = 10;
/// Archived records are the long-lived proof of a finished grant, so they are
/// kept further out than live entries.
const ARCHIVE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 90;
const ARCHIVE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 365;

const HOUR_IN_SECONDS: u64 = 60 * 60;
const DAY_IN_SECONDS: u64 = 24 * HOUR_IN_SECONDS;
/// Shortest per-grant dispute window allowed (1 hour). Prevents a window so
/// short that a sponsor cannot realistically react to an attestation.
pub const MIN_DISPUTE_WINDOW: u64 = HOUR_IN_SECONDS;
/// Longest per-grant dispute window allowed (90 days). Prevents a misconfigured
/// or hostile window from locking funds past the persistent entry TTL
/// (`ENTRY_TTL_EXTEND`) or overflowing `attested_at + dispute_window`.
pub const MAX_DISPUTE_WINDOW: u64 = DAY_IN_SECONDS * 90;

const DEFAULT_TIER1_TIMEOUT: u64 = 3 * DAY_IN_SECONDS;
const DEFAULT_TIER2_TIMEOUT: u64 = 7 * DAY_IN_SECONDS;
const DEFAULT_TIER3_TIMEOUT: u64 = 14 * DAY_IN_SECONDS;

/// The complete set of replacement values carried by an amendment.
struct TermChange {
    term_amount: i128,
    terms_total: u32,
    dispute_window: u64,
    expires_at: u64,
}

#[contract]
pub struct TuitionEscrow;

#[contractimpl]
impl TuitionEscrow {
    /// Configures the escrow with a single signer. Callable once.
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
        // INVARIANT[INV-ESC-008]: a zero window would let attestation and
        // release happen atomically, so initialization refuses it outright.
        admin.require_auth();
        // Single-admin setup is the 1-of-1 case of the signer set, so it goes
        // through the same initialize_state as initialize_multisig. A second
        // copy of this body used to set Config directly and skipped the genesis
        // event, the multisig config, the dispute-tier table, the analytics
        // record and the paused flag.
        let signers = Vec::from_array(&env, [admin.clone()]);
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
            dispute_window,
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
        Self::require_not_paused(&env)?;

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

        Self::enter_token_transfer(&env)?;
        Self::charge_grant_rate_limit(&env, &sponsor)?;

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
            depends_on: None,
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
        Self::add_locked(&env, total)?;
        Self::change_active_grants(&env, 1)?;
        Self::update_portfolio(&env, &sponsor, |p| {
            p.total_funded += total;
            p.active_grants += 1;
        });
        Self::bump_instance(&env);

        token::TokenClient::new(&env, &token_id).transfer(
            &sponsor,
            &env.current_contract_address(),
            &total,
        );
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &token_id);

        Self::exit_token_transfer(&env);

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
    /// while term 2 is unresolved. A grant created with a predecessor is also
    /// gated on that predecessor finishing: until it reaches `Completed`, no
    /// term of this grant can be attested, which is what keeps the phases of a
    /// programme in order. An optional off-chain proof hash (an IPFS CID or a
    /// SHA-256 digest) can be attached to the attestation for audit.
    ///
    /// Before the attestation is validated, a previous term that is already
    /// past its dispute window is settled in the same call (lazy release). That
    /// keeps a due term from blocking the next attestation when nobody has
    /// called [`Self::sweep`] or [`Self::release_term`]. Lazy settlement is
    /// best effort: a term that is not due, disputed, or whose institution the
    /// registry will not pay is left untouched, and the attestation then fails
    /// or succeeds on its own merits.
    ///
    /// Authorises: the delegate nominated with [`Self::set_attester`] when a
    /// delegation is active, otherwise the institution's operator key in the
    /// registry. That key starts as the institution address and can rotate
    /// without touching the payout address.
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
        // The circuit breaker has to stop attestation, not just the calls that
        // obviously move money: an attestation starts a dispute window that
        // ends in a payout, and this call settles a previous due term on its
        // way through. `release_term`, `sweep` and `cancel_grant` all check
        // this; a merge left the one claim-making path without it.
        Self::require_not_paused(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        // INVARIANT[INV-ESC-005]: the grant's institution attests, nobody else.
        //
        // One signature, from one of two sources: the delegate the institution
        // nominated, or failing that the operator key the registry holds for
        // it. The operator starts out as the institution's own address, so the
        // common case is still the institution signing; rotating the operator
        // moves that right to the new key without touching the payout address.
        // Requiring both the institution and the operator, as a merge once left
        // this doing, makes attestation impossible the moment a key rotates.
        match Self::attester_of(&env, &grant.institution) {
            Some(attester) => attester.require_auth(),
            None => RegistryClient::new(&env, &config.registry)
                .operator_of(&grant.institution)
                .require_auth(),
        }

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
        if let Some(predecessor) = grant.depends_on {
            if !Self::predecessor_settled(&env, predecessor) {
                return Err(EscrowError::DependencyNotReleased);
            }
        }
        Self::require_in_range(&grant, term_index)?;
        // INVARIANT[INV-ESC-004]: terms settle strictly in order, so only the
        // current term can be attested.
        if term_index != grant.next_term {
            return Err(EscrowError::OutOfOrderTerm);
        }

        let settings = Self::grant_settings(&env, grant_id);
        if settings.expires_at != 0 && env.ledger().timestamp() > settings.expires_at {
            return Err(EscrowError::GrantExpired);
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

        Self::enter_token_transfer(&env)?;
        events::AttesterDelegated {
            institution,
            attester,
        }
        .publish(&env);
        Self::exit_token_transfer(&env);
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
        Self::require_not_paused(&env)?;
        // Before anything is read. This call hands control to the token, and a
        // token that calls back into it arrives after the term has been marked
        // Released: taking the guard later would let that nested call report
        // `TermNotAttested`, describing the symptom instead of the reentrancy
        // that caused it.
        Self::enter_token_transfer(&env)?;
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
        let attested_at = term.attested_at;
        let now = env.ledger().timestamp();
        term.status = TermStatus::Released;
        Self::put_term(&env, grant_id, term_index, &term);
        if token_id == grant.token {
            grant.total_released += amount;
            Self::record_release(&env, amount, now, attested_at)?;
            Self::update_portfolio(&env, &grant.sponsor, |p| {
                p.total_released += amount;
            });
        }
        Self::advance(&env, grant_id, &mut grant)?;
        // One payout, after the state is settled, as the comment above
        // requires. A union merge left a second pay() here that sent
        // grant.term_amount again, so every release paid the institution twice.
        Self::pay(&env, &token_id, &payout, amount);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &token_id);

        Self::exit_token_transfer(&env);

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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
        Self::require_not_paused(&env)?;
        if grant_ids.len() > config.max_batch_size {
            return Err(EscrowError::BatchTooLarge);
        }

        let now = env.ledger().timestamp();
        let registry = RegistryClient::new(&env, &config.registry);
        let mut released: u32 = 0;
        let mut analytics_released_amount: i128 = 0;
        let mut analytics_released_terms: u64 = 0;
        let mut analytics_release_time_sum: u64 = 0;
        // Only the post-batch invariant check reads this, so it does not
        // exist in a release build.
        #[cfg(any(test, debug_assertions))]
        let mut settled_token: Option<Address> = None;

        Self::enter_token_transfer(&env)?;
        for grant_id in grant_ids.iter() {
            // Every id this batch declines reports why, as the documentation
            // above promises: a keeper reads the skip events instead of
            // re-deriving the state of each grant it handed over.
            let mut grant = match Self::get_grant_or_err(&env, grant_id) {
                Ok(g) => g,
                Err(err) => {
                    events::SweepSkipped {
                        grant_id,
                        reason: Self::skip_reason(&err),
                    }
                    .publish(&env);
                    continue;
                }
            };
            if grant.status != GrantStatus::Active {
                events::SweepSkipped {
                    grant_id,
                    reason: SkipReason::GrantNotActive,
                }
                .publish(&env);
                continue;
            }
            let (term_index, mut term) = match Self::due_term(&env, grant_id, &grant, now) {
                Some(due) => due,
                None => {
                    events::SweepSkipped {
                        grant_id,
                        reason: SkipReason::NoDueTerm,
                    }
                    .publish(&env);
                    continue;
                }
            };

            // A suspended or deregistered institution makes `payout_of` trap.
            // Calling it through `try_` keeps that failure local to this grant
            // instead of reverting every settlement in the batch.
            let payout = match registry.try_payout_of(&grant.institution) {
                Ok(Ok(address)) => address,
                _ => {
                    events::SweepSkipped {
                        grant_id,
                        reason: SkipReason::InstitutionUnavailable,
                    }
                    .publish(&env);
                    continue;
                }
            };

            // Effects before interaction, matching `release_term`.
            // One read per term, reused below: term_owed() hits persistent
            // storage and this loop runs once per grant in the batch.
            let (token_id, amount) = Self::term_owed(&env, grant_id, term_index, &grant);
            let attested_at = term.attested_at;
            term.status = TermStatus::Released;
            Self::put_term(&env, grant_id, term_index, &term);
            if token_id == grant.token {
                grant.total_released += amount;
                analytics_released_amount = analytics_released_amount
                    .checked_add(amount)
                    .ok_or(EscrowError::Overflow)?;
                analytics_released_terms = analytics_released_terms
                    .checked_add(1)
                    .ok_or(EscrowError::Overflow)?;
                analytics_release_time_sum = analytics_release_time_sum
                    .checked_add(now.saturating_sub(attested_at))
                    .ok_or(EscrowError::Overflow)?;
                Self::update_portfolio(&env, &grant.sponsor, |p| {
                    p.total_released += amount;
                });
            }
            Self::advance(&env, grant_id, &mut grant)?;
            // One payout, after the state is settled. A union merge left a
            // second pay() here sending grant.term_amount again.
            Self::pay(&env, &token_id, &payout, amount);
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
            // The count of terms this batch actually settled. Every path that
            // declines a grant `continue`s above, so reaching here means one
            // more term was released.
            released = released.checked_add(1).ok_or(EscrowError::Overflow)?;
        }

        // Balance conservation is a property of the whole escrow, not of one
        // settlement, so a single check after the batch asserts exactly what a
        // check per grant did. Running it inside the loop made the cost
        // quadratic in the batch size: the checker itself walks every grant.
        Self::record_release_batch(
            &env,
            analytics_released_amount,
            analytics_released_terms,
            analytics_release_time_sum,
        )?;

        #[cfg(any(test, debug_assertions))]
        if let Some(token) = settled_token {
            Self::debug_assert_balance_conservation(&env, &token);
        }

        Self::exit_token_transfer(&env);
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
        // Opening the dispute record is what starts the tiered resolution
        // clock. Without it `escalate_to_mediator`, `escalate_to_admin` and
        // every `resolve_tier*` entry point read a record that was never
        // written and fail with `DisputeNotFound`, which left the whole tier
        // system unreachable from the only call that can open a dispute.
        let now = env.ledger().timestamp();
        let tiers = Self::tier_config(&env)?;
        Self::put_dispute(
            &env,
            grant_id,
            term_index,
            &Dispute {
                tier: DisputeTier::Tier1,
                opened_at: now,
                deadline: now
                    .checked_add(tiers.tier1_timeout)
                    .ok_or(EscrowError::Overflow)?,
                mediator: None,
                escalated_at: 0,
                resolved: false,
            },
        );
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);
        let disputed = Self::first_token_owed(&env, grant_id, term_index, &grant);
        grant.total_disputed += disputed;
        Self::put_grant(&env, grant_id, &grant);
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.total_disputed += disputed;
            p.pending_disputes += 1;
        });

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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
        // INVARIANT[INV-ESC-005]: only the escrow admin, a role distinct from
        // the registry admin, resolves a dispute.
        config.admin.require_auth();
        // settle_dispute is the single settlement implementation, shared with
        // the tiered escalation paths. This function used to inline a second
        // copy of it and then call it as well, so the term was already Released
        // or Refunded by the time settle_dispute re-checked it and every
        // resolution failed with TermNotDisputed.
        //
        // Once a dispute has escalated, the tier that holds it is the only one
        // that may settle it: a mediator's dispute belongs to `resolve_tier2`
        // and the authority's to `resolve_tier3`. Letting the admin's legacy
        // path settle it anyway would hand one signer the outcome the
        // escalation was meant to take away from them.
        if let Ok(dispute) = Self::get_dispute_or_err(&env, grant_id, term_index) {
            if !dispute.resolved && dispute.tier != DisputeTier::Tier1 {
                return Err(EscrowError::InvalidDisputeTier);
            }
        }
        Self::settle_dispute(&env, grant_id, term_index, release, None, None)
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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

        Self::enter_token_transfer(&env)?;
        // Effects before interaction: close the grant before refunding, so a
        // reentrant cancel or sweep sees it as already cancelled.
        grant.status = GrantStatus::Cancelled;
        Self::put_grant(&env, grant_id, &grant);
        // A recovery proposal is a claim on funds this grant still holds. The
        // refund below empties it, so the proposal has to go with it: leaving
        // it behind would let the timelock expire against a cancelled grant.
        Self::clear_recovery(&env, grant_id);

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

        grant.status = GrantStatus::Cancelled;
        let (total_released, total_refunded) = Self::derived_totals(&env, grant_id, &grant);
        let total_disputed = grant.total_disputed;
        Self::put_grant(&env, grant_id, &grant);
        Self::record_refund(&env, refund)?;
        Self::change_active_grants(&env, -1)?;
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.total_refunded += refund;
            p.active_grants = p.active_grants.saturating_sub(1);
            p.cancelled_grants += 1;
        });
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
        Self::exit_token_transfer(&env);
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
    /// Permissionless and limited to the configured maximum batch size.
    ///
    /// Pruning leaves nothing behind. Use [`Self::archive`] instead when the
    /// settlement summary must stay readable on-chain.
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.cancel_grant(&grant_id);
let pruned = escrow.prune(&vec![&env, grant_id]);
assert_eq!(pruned, 1);
```
"#
    )]
    pub fn prune(env: Env, grant_ids: Vec<u64>) -> Result<u32, EscrowError> {
        let config = Self::config(&env)?;
        Self::require_batch_within_limit(&config, grant_ids.len())?;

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
    ///
    /// Authorises: none.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{GrantStatus, TuitionEscrow, TuitionEscrowClient};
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# escrow.cancel_grant(&grant_id);
assert_eq!(escrow.archive(&vec![&env, grant_id]), 1);
assert_eq!(escrow.get_archived_grant(&grant_id).status, GrantStatus::Cancelled);
```
"#
    )]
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

            // The settlement totals are derived from the term records rather
            // than stored on the grant, so they have to be read before those
            // records are deleted. Taking them from the raw grant instead left
            // an archived cancellation reporting nothing refunded.
            let (total_released, total_refunded) = Self::derived_totals(&env, grant_id, &grant);

            // Two packed entries per grant, not one per term.
            env.storage()
                .persistent()
                .remove(&DataKey::TermStates(grant_id));
            env.storage()
                .persistent()
                .remove(&DataKey::TermRecords(grant_id));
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
                    total_released,
                    total_refunded,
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
        Self::require_not_paused(&env)?;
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
        let mut total_funded: i128 = 0;
        for (i, (token_id, amount)) in tokens.iter().zip(amounts.iter()).enumerate() {
            token::TokenClient::new(&env, &token_id).transfer(
                &sponsor,
                env.current_contract_address(),
                &amount,
            );
            total_funded = total_funded
                .checked_add(amount)
                .ok_or(EscrowError::Overflow)?;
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
            // Dependencies are expressed on create_grant and
            // create_dependent_grant; a multi-token grant stands alone.
            depends_on: None,
        };
        Self::put_grant(&env, grant_id, &grant);
        Self::index_beneficiary(&env, &beneficiary, grant_id);
        env.storage()
            .instance()
            .set(&DataKey::NextGrantId, &(grant_id + 1));
        let primary_token = grant.token.clone();
        let mut primary_locked = 0i128;
        for (token_id, amount) in tokens.iter().zip(amounts.iter()) {
            if token_id == primary_token {
                primary_locked = primary_locked
                    .checked_add(amount)
                    .ok_or(EscrowError::Overflow)?;
            }
        }
        Self::add_locked(&env, primary_locked)?;
        Self::change_active_grants(&env, 1)?;
        Self::update_portfolio(&env, &sponsor, |p| {
            p.total_funded += total_funded;
            p.active_grants += 1;
        });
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
        Self::require_not_paused(&env)?;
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
            Self::record_partial_release(&env, amount)?;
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

    /// Creates a new grant with the same term structure as an existing one,
    /// funded by `new_sponsor` and paid to `new_institution`.
    ///
    /// Repeat funding is the common case — a sponsor renewing a scholarship for
    /// the next academic year, or extending the same package to a second
    /// school — and restating the term structure by hand risks a typo in the
    /// amount or the term count. The clone copies `beneficiary`, `token`,
    /// `term_amount` and `terms_total` from the source grant and nothing else:
    /// it starts at term 0 with a fresh timeline, whatever progress the source
    /// has made, and the source grant is not touched.
    ///
    /// The source grant may be in any status; a completed or cancelled grant is
    /// still a valid template for the next one. `new_institution` must be
    /// `Verified` and `new_sponsor` is charged the full commitment, exactly as
    /// in [`Self::create_grant`].
    ///
    /// Returns `GrantNotFound` if `source_id` does not exist.
    ///
    /// Authorises: `new_sponsor`. Emits `grant_created`.
    pub fn clone_grant(
        env: Env,
        source_id: u64,
        new_sponsor: Address,
        new_institution: Address,
    ) -> Result<u64, EscrowError> {
        // INVARIANT[INV-ESC-005]: only the sponsor can commit its own funds.
        new_sponsor.require_auth();
        let config = Self::config(&env)?;
        let source = Self::get_grant_or_err(&env, source_id)?;

        // Carry the source's window only when it was an explicit override. A
        // source that simply tracks the contract default should keep tracking
        // it, and re-asserting the default as an override would also fail
        // validation on a deployment whose default sits outside the per-grant
        // range.
        let dispute_window = if source.dispute_window == config.dispute_window {
            None
        } else {
            Some(source.dispute_window)
        };

        Self::open_grant(
            &env,
            &config,
            new_sponsor,
            source.beneficiary,
            new_institution,
            source.token,
            source.term_amount,
            source.terms_total,
            dispute_window,
        )
    }

    // ----- emergency recovery ------------------------------------------

    /// The pending emergency recovery for a grant, if any.
    pub fn get_recovery(env: Env, grant_id: u64) -> Option<RecoveryProposal> {
        env.storage().persistent().get(&DataKey::Recovery(grant_id))
    }

    /// Proposes moving a wedged grant's remaining funds to `recipient`, and
    /// starts the recovery timelock. Moves no funds.
    ///
    /// This is the escrow's last resort, for a grant that external failure has
    /// wedged so that neither settlement nor sponsor cancellation can proceed —
    /// a frozen token, or a suspended institution whose dispute window has
    /// already closed. Without it those funds are stranded for good.
    ///
    /// Because it ends with the admin sending a sponsor's money to an address
    /// the sponsor never chose, it is deliberately slow and vetoable:
    /// `execute_after` is `max(dispute_window, MIN_RECOVERY_DELAY)` away, and
    /// until then either the sponsor or the admin can call
    /// [`Self::cancel_recovery`]. One proposal at a time
    /// (`RecoveryAlreadyProposed`); cancel before re-targeting.
    ///
    /// Only an `Active` grant can be recovered — a completed or cancelled one
    /// holds nothing.
    ///
    /// Emits [`events::RecoveryProposed`].
    ///
    /// Authorises: escrow admin.
    pub fn propose_recovery(
        env: Env,
        grant_id: u64,
        recipient: Address,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        // INVARIANT[INV-ESC-005]: only the escrow admin may start a recovery.
        config.admin.require_auth();

        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        if recipient == env.current_contract_address() {
            return Err(EscrowError::InvalidAddress);
        }
        if env.storage().persistent().has(&DataKey::Recovery(grant_id)) {
            return Err(EscrowError::RecoveryAlreadyProposed);
        }

        let now = env.ledger().timestamp();
        let execute_after = now
            .checked_add(Self::recovery_delay(&config))
            .ok_or(EscrowError::Overflow)?;
        let proposal = RecoveryProposal {
            recipient: recipient.clone(),
            proposed_at: now,
            execute_after,
        };
        let key = DataKey::Recovery(grant_id);
        env.storage().persistent().set(&key, &proposal);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Self::bump_instance(&env);

        events::RecoveryProposed {
            grant_id,
            recipient,
            amount: Self::locked_amount(env.clone(), grant_id)?,
            proposed_at: now,
            execute_after,
        }
        .publish(&env);
        Ok(())
    }

    /// Vetoes a pending recovery. The grant carries on as if it had never been
    /// proposed, and a later proposal starts a fresh timelock.
    ///
    /// `canceller` must be the grant's sponsor or the escrow admin
    /// (`NotRecoveryCanceller` otherwise) and must authorise the call: the
    /// sponsor is the party whose funds are at stake, and the admin keeps the
    /// ability to withdraw its own proposal.
    ///
    /// Emits [`events::RecoveryCancelled`].
    ///
    /// Authorises: `canceller`, who must be the sponsor or the admin.
    pub fn cancel_recovery(env: Env, grant_id: u64, canceller: Address) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        if canceller != grant.sponsor && canceller != config.admin {
            return Err(EscrowError::NotRecoveryCanceller);
        }
        canceller.require_auth();

        if !env.storage().persistent().has(&DataKey::Recovery(grant_id)) {
            return Err(EscrowError::NoPendingRecovery);
        }
        Self::clear_recovery(&env, grant_id);
        Self::bump_instance(&env);

        events::RecoveryCancelled {
            grant_id,
            cancelled_by: canceller,
            cancelled_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Executes a recovery whose timelock has elapsed: sends the grant's
    /// unreleased terms to the proposal's recipient and closes the grant as
    /// [`GrantStatus::Recovered`].
    ///
    /// Refused before `execute_after` (`RecoveryTimelockActive`) and when no
    /// proposal is outstanding (`NoPendingRecovery`). The proposal is cleared
    /// either way, so a recovered grant never retains one.
    ///
    /// Emits [`events::RecoveryExecuted`] and
    /// [`events::GrantLifecycleComplete`].
    ///
    /// Authorises: escrow admin.
    pub fn execute_recovery(env: Env, grant_id: u64) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        // INVARIANT[INV-ESC-005]: only the escrow admin may complete a recovery.
        config.admin.require_auth();

        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        let proposal: RecoveryProposal = env
            .storage()
            .persistent()
            .get(&DataKey::Recovery(grant_id))
            .ok_or(EscrowError::NoPendingRecovery)?;
        if env.ledger().timestamp() < proposal.execute_after {
            return Err(EscrowError::RecoveryTimelockActive);
        }

        Self::enter_token_transfer(&env)?;
        // Effects before interaction: close the grant and drop the proposal
        // before any transfer, so a reentrant call sees a terminal grant with
        // nothing left to recover.
        grant.status = GrantStatus::Recovered;
        Self::put_grant(&env, grant_id, &grant);
        Self::clear_recovery(&env, grant_id);

        // One transfer per unreleased term, since a multi-token grant gives
        // each term its own token. `recovered` is the reported figure and the
        // grant's totals are single-token, so it counts the grant's own token.
        let mut recovered: i128 = 0;
        for term_index in grant.next_term..grant.terms_total {
            let (token_id, amount) = Self::term_asset(&env, grant_id, term_index, &grant);
            if amount > 0 {
                Self::pay(&env, &token_id, &proposal.recipient, amount);
            }
            if token_id == grant.token {
                recovered = recovered.checked_add(amount).ok_or(EscrowError::Overflow)?;
            }
        }

        let (total_released, total_refunded) = Self::derived_totals(&env, grant_id, &grant);
        let total_disputed = grant.total_disputed;
        Self::change_active_grants(&env, -1)?;
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.active_grants = p.active_grants.saturating_sub(1);
            p.recovered_grants += 1;
        });

        events::RecoveryExecuted {
            grant_id,
            recipient: proposal.recipient,
            amount: recovered,
            executed_at: env.ledger().timestamp(),
        }
        .publish(&env);
        events::GrantLifecycleComplete {
            grant_id,
            status: GrantStatus::Recovered,
            total_released,
            total_refunded,
            total_disputed,
        }
        .publish(&env);
        Self::exit_token_transfer(&env);
        Ok(())
    }

    /// Creates a grant that cannot attest any term until `depends_on` has
    /// released every term of its own.
    ///
    /// A multi-year programme is funded as a sequence of phases, and the
    /// sponsor's intent is that phase two is not attestable before phase one
    /// has actually been delivered and paid. Funding is not deferred: the
    /// dependent grant is collateralised the moment it is created, exactly as
    /// in [`Self::create_grant`]. Only attestation waits.
    ///
    /// `depends_on` must name an existing grant that is still `Active` or has
    /// `Completed`, and cannot be the id this call is about to allocate
    /// (`InvalidDependency` otherwise). A `Cancelled` predecessor is refused
    /// outright because it can never complete, and so is one whose record has
    /// been pruned — in both cases the dependent grant would be permanently
    /// unattestable.
    ///
    /// A predecessor cancelled *after* this grant exists leaves it locked. The
    /// sponsor's way out is [`Self::cancel_grant`], which returns the
    /// remainder.
    ///
    /// Authorises: `sponsor`. Emits `grant_created`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_dependent_grant(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        terms_total: u32,
        dispute_window: Option<u64>,
        depends_on: u64,
    ) -> Result<u64, EscrowError> {
        // INVARIANT[INV-ESC-005]: only the sponsor can commit its own funds.
        sponsor.require_auth();
        let config = Self::config(&env)?;

        // Reject a self-reference or a forward reference before any funds move:
        // ids are allocated in order, so anything at or past the next id cannot
        // name an existing predecessor.
        if depends_on >= Self::next_grant_id(env.clone()) {
            return Err(EscrowError::InvalidDependency);
        }
        // A predecessor that can never complete would lock the dependent grant
        // for good, so only a live or finished one is accepted.
        match Self::grant_status(&env, depends_on) {
            Some(GrantStatus::Active) | Some(GrantStatus::Completed) => {}
            _ => return Err(EscrowError::InvalidDependency),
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
            dispute_window,
        )?;

        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.depends_on = Some(depends_on);
        Self::put_grant(&env, grant_id, &grant);

        Ok(grant_id)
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
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        proposer.require_auth();
        Self::require_grant_party(&grant, &proposer)?;
        Self::require_active(&grant)?;
        Self::require_settlement_clear(&env, grant_id, &grant)?;
        let settings = Self::grant_settings(&env, grant_id);
        let now = env.ledger().timestamp();
        if settings.expires_at != 0 && now > settings.expires_at {
            return Err(EscrowError::GrantExpired);
        }

        let new_term_amount = term_amount.unwrap_or(grant.term_amount);
        let new_terms_total = terms_total.unwrap_or(grant.terms_total);
        let new_dispute_window = dispute_window.unwrap_or(grant.dispute_window);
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
            old_dispute_window: grant.dispute_window,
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
        let grant = Self::get_grant_or_err(&env, amendment.grant_id)?;
        approver.require_auth();
        Self::require_grant_party(&grant, &approver)?;
        Self::require_active(&grant)?;
        Self::require_settlement_clear(&env, amendment.grant_id, &grant)?;
        let settings = Self::grant_settings(&env, amendment.grant_id);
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
        let mut grant = Self::get_grant_or_err(&env, amendment.grant_id)?;
        Self::require_active(&grant)?;
        Self::require_settlement_clear(&env, amendment.grant_id, &grant)?;
        let mut settings = Self::grant_settings(&env, amendment.grant_id);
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
        grant.dispute_window = amendment.new_dispute_window;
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
                total_disputed: grant.total_disputed,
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
let grant = escrow.get_grant(&grant_id);
assert_eq!(grant.terms_total, 4);
```
"#
    )]
    pub fn get_grant(env: Env, grant_id: u64) -> Result<Grant, EscrowError> {
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        let (released, refunded) = Self::derived_totals(&env, grant_id, &grant);
        grant.total_released = released;
        grant.total_refunded = refunded;
        Ok(grant)
    }

    /// Cumulative amount paid to the institution, derived from term records.
    pub fn total_released(env: Env, grant_id: u64) -> Result<i128, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Ok(Self::derived_totals(&env, grant_id, &grant).0)
    }

    /// Cumulative amount returned to the sponsor, derived from term records
    /// and the cancellation refund.
    pub fn total_refunded(env: Env, grant_id: u64) -> Result<i128, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        Ok(Self::derived_totals(&env, grant_id, &grant).1)
    }

    /// Cumulative amount of terms that entered dispute.
    pub fn total_disputed(env: Env, grant_id: u64) -> Result<i128, EscrowError> {
        Ok(Self::get_grant_or_err(&env, grant_id)?.total_disputed)
    }

    /// Number of terms still awaiting settlement. Zero once a grant is
    /// completed or cancelled.
    pub fn releasable_terms(env: Env, grant_id: u64) -> Result<u32, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        if grant.status != GrantStatus::Active {
            return Ok(0);
        }
        Ok(grant.terms_total - grant.next_term)
    }

    /// Compact record of an archived grant.
    ///
    /// Archival removes the live grant record, so a client reading a finished
    /// grant should fall back to this when [`Self::get_grant`] returns
    /// `GrantNotFound`. Returns `GrantNotArchived` when the grant is still in
    /// hot state or was pruned outright.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{EscrowError, GrantStatus, TuitionEscrow, TuitionEscrowClient};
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
# assert!(matches!(
#     escrow.try_get_archived_grant(&grant_id),
#     Err(Ok(EscrowError::GrantNotArchived))
# ));
# escrow.cancel_grant(&grant_id);
# escrow.archive(&vec![&env, grant_id]);
let archived = escrow.get_archived_grant(&grant_id);
assert_eq!(archived.status, GrantStatus::Cancelled);
assert_eq!(archived.terms_total, 4);
```
"#
    )]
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
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, token, vec, Address, Env, String};
# use tuition_escrow::{TuitionEscrow, TuitionEscrowClient};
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
let empty = escrow.get_sponsor_portfolio(&sponsor);
assert_eq!(empty.active_grants, 0);
# escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4, &None);
let portfolio = escrow.get_sponsor_portfolio(&sponsor);
assert_eq!(portfolio.total_funded, 200_0000000);
assert_eq!(portfolio.active_grants, 1);
```
"#
    )]
    pub fn get_sponsor_portfolio(env: Env, sponsor: Address) -> SponsorPortfolio {
        Self::load_portfolio(&env, &sponsor)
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
    /// ids are dropped. The same `max_batch_size` cap applies, so whatever this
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
assert_eq!(escrow.get_config().dispute_window, 604_800);
```
"#
    )]
    pub fn get_grant_settings(env: Env, grant_id: u64) -> Result<GrantSettings, EscrowError> {
        Self::get_grant_or_err(&env, grant_id)?;
        Ok(Self::grant_settings(&env, grant_id))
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
        events::BatchSizeUpdated {
            max_batch_size,
            updated_at: env.ledger().timestamp(),
        }
        .publish(&env);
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
# escrow.allow_token(&token_id);
# registry.set_escrow(&escrow_id);
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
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
                max_batch_size: MAX_SWEEP,
            },
        );
        env.storage().instance().set(&DataKey::NextGrantId, &0u64);
        env.storage()
            .instance()
            .set(&DataKey::Version, &String::from_str(env, CONTRACT_VERSION));
        env.storage().instance().set(
            &DataKey::GrantRateLimitConfig,
            &GrantRateLimitConfig {
                max_grants: DEFAULT_MAX_GRANTS_PER_WINDOW,
                window_ledgers: DEFAULT_GRANT_RATE_LIMIT_WINDOW_LEDGERS,
                generation: 0,
            },
        );
        Self::put_multisig(
            env,
            &MultiSigConfig {
                signers,
                threshold,
                epoch: 1,
                proposal_ttl: DEFAULT_PROPOSAL_TTL,
            },
        );
        Self::put_tier_config(env, &Self::default_tier_config());
        Self::put_analytics(env, &Analytics::empty());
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

    /// Rejects an address that would make the contract call itself.
    fn require_not_self(env: &Env, address: &Address) -> Result<(), EscrowError> {
        if address == &env.current_contract_address() {
            Err(EscrowError::InvalidAddress)
        } else {
            Ok(())
        }
    }

    fn require_batch_within_limit(config: &Config, len: u32) -> Result<(), EscrowError> {
        if len > config.max_batch_size {
            return Err(EscrowError::BatchTooLarge);
        }
        Ok(())
    }

    /// Reconstructs the cumulative released and refunded amounts from the term
    /// records instead of storing them on every settlement. A cancelled grant
    /// also refunds its still-pending tail, which has no term records of its
    /// own, so that remainder is added here.
    fn derived_totals(env: &Env, grant_id: u64, grant: &Grant) -> (i128, i128) {
        let mut released = 0i128;
        let mut refunded = 0i128;
        for term_index in 0..grant.terms_total {
            match Self::load_term(env, grant_id, term_index).status {
                TermStatus::Released => released += grant.term_amount,
                TermStatus::Refunded => refunded += grant.term_amount,
                _ => {}
            }
        }
        if grant.status == GrantStatus::Cancelled && grant.next_term < grant.terms_total {
            refunded += grant.term_amount * i128::from(grant.terms_total - grant.next_term);
        }
        (released, refunded)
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
                Self::put_tier_config(env, &tiers);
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
                Self::put_tier_config(env, config);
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
        let key = DataKey::MultiSigConfig;
        if let Some(config) = env.storage().persistent().get::<_, MultiSigConfig>(&key) {
            env.storage()
                .persistent()
                .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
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
        let key = DataKey::MultiSigConfig;
        env.storage().persistent().set(&key, multisig);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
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

        Self::enter_token_transfer(env)?;
        // Read once: the outcome moves the same amount, in the term's own
        // token, whichever way it goes. A multi-token grant gives each term its
        // own asset, and the grant's totals are single-token figures, so they
        // move only when the term pays in the grant's own token.
        let (token_id, amount) = Self::term_owed(env, grant_id, term_index, &grant);
        let counts_toward_totals = token_id == grant.token;

        if release {
            // INVARIANT[INV-ESC-006]: a released dispute pays the registry
            // payout address, never the caller.
            let payout = RegistryClient::new(env, &config.registry).payout_of(&grant.institution);
            Self::pay(env, &token_id, &payout, amount);
            if counts_toward_totals {
                grant.total_released = grant
                    .total_released
                    .checked_add(amount)
                    .ok_or(EscrowError::Overflow)?;
                Self::record_release(env, amount, now, term.attested_at)?;
            }
            term.status = TermStatus::Released;
        } else {
            Self::pay(env, &token_id, &grant.sponsor, amount);
            if counts_toward_totals {
                grant.total_refunded = grant
                    .total_refunded
                    .checked_add(amount)
                    .ok_or(EscrowError::Overflow)?;
                Self::record_refund(env, amount)?;
            }
            term.status = TermStatus::Refunded;
            events::TermRefunded {
                grant_id,
                term_index,
                sponsor: grant.sponsor.clone(),
                amount,
            }
            .publish(env);
        }
        Self::update_portfolio(env, &grant.sponsor, |p| {
            p.pending_disputes = p.pending_disputes.saturating_sub(1);
            if counts_toward_totals {
                if release {
                    p.total_released += amount;
                } else {
                    p.total_refunded += amount;
                }
            }
        });
        Self::put_term(env, grant_id, term_index, &term);
        Self::mark_dispute_resolved(env, grant_id, term_index);
        Self::advance(env, grant_id, &mut grant)?;
        Self::exit_token_transfer(env);

        events::DisputeResolved {
            grant_id,
            term_index,
            released: release,
            amount,
        }
        .publish(env);

        if let Some(resolved_tier) = tier {
            events::DisputeTierResolved {
                grant_id,
                term_index,
                tier: resolved_tier,
                released: release,
                amount,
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
        let key = DataKey::DisputeTierConfig;
        match env.storage().persistent().get(&key) {
            Some(config) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                Ok(config)
            }
            None => Ok(Self::default_tier_config()),
        }
    }

    fn put_tier_config(env: &Env, config: &DisputeTierConfig) {
        let key = DataKey::DisputeTierConfig;
        env.storage().persistent().set(&key, config);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Self::bump_instance(env);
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
            && amendment.old_dispute_window == grant.dispute_window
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
        let key = DataKey::Analytics;
        match env.storage().persistent().get(&key) {
            Some(analytics) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                analytics
            }
            None => Analytics::empty(),
        }
    }

    fn put_analytics(env: &Env, analytics: &Analytics) {
        let key = DataKey::Analytics;
        env.storage().persistent().set(&key, analytics);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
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

    fn record_release_batch(
        env: &Env,
        amount: i128,
        terms: u64,
        release_time_sum: u64,
    ) -> Result<(), EscrowError> {
        if amount == 0 && terms == 0 && release_time_sum == 0 {
            return Ok(());
        }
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
            .checked_add(terms)
            .ok_or(EscrowError::Overflow)?;
        analytics.release_time_sum = analytics
            .release_time_sum
            .checked_add(release_time_sum)
            .ok_or(EscrowError::Overflow)?;
        Self::put_analytics(env, &analytics);
        Ok(())
    }

    fn record_partial_release(env: &Env, amount: i128) -> Result<(), EscrowError> {
        let mut analytics = Self::load_analytics(env);
        analytics.total_locked = analytics
            .total_locked
            .checked_sub(amount)
            .ok_or(EscrowError::Overflow)?;
        analytics.total_released = analytics
            .total_released
            .checked_add(amount)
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

    fn grant_settings(env: &Env, grant_id: u64) -> GrantSettings {
        let key = DataKey::GrantSettings(grant_id);
        match env.storage().persistent().get::<_, GrantSettings>(&key) {
            Some(settings) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                settings
            }
            None => GrantSettings { expires_at: 0 },
        }
    }

    fn put_grant_settings(env: &Env, grant_id: u64, settings: &GrantSettings) {
        let key = DataKey::GrantSettings(grant_id);
        env.storage().persistent().set(&key, settings);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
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

        // One read, reused for the transfer, the running total and the event.
        // A multi-token grant gives each term its own asset, and the grant's
        // totals are single-token figures, so they move only when the term pays
        // in the grant's own token.
        let (token_id, amount) = Self::term_owed(env, grant_id, due.term_index, &grant);

        // Effects before interaction, matching release_term and sweep.
        term.status = TermStatus::Released;
        Self::put_term(env, grant_id, due.term_index, &term);
        if token_id == grant.token {
            grant.total_released = grant
                .total_released
                .checked_add(amount)
                .ok_or(EscrowError::Overflow)?;
        }
        Self::advance(env, grant_id, &mut grant)?;
        Self::pay(env, &token_id, &due.payout, amount);

        events::TermReleased {
            grant_id,
            term_index: due.term_index,
            payout: due.payout,
            amount,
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
    /// Reads one term out of the packed per-grant entries.
    ///
    /// Term state lives in two entries per grant rather than one per term: a
    /// bitmap of three-bit statuses (`DataKey::TermStates`) and a vector of
    /// attestation metadata (`DataKey::TermRecords`). A 120-term grant
    /// therefore costs a constant number of ledger entries and TTL extensions
    /// instead of 120. `put_term` has always written this layout; its matching
    /// reader was lost in a merge, leaving reads pointed at the old per-term
    /// `DataKey::Term` entries that nothing writes any more.
    fn load_term(env: &Env, grant_id: u64, term_index: u32) -> Term {
        let status = Self::term_status(env, grant_id, term_index);

        let record_key = DataKey::TermRecords(grant_id);
        let record = match env
            .storage()
            .persistent()
            .get::<_, Vec<TermRecord>>(&record_key)
        {
            Some(records) => {
                env.storage().persistent().extend_ttl(
                    &record_key,
                    ENTRY_TTL_THRESHOLD,
                    ENTRY_TTL_EXTEND,
                );
                records.get(term_index)
            }
            None => None,
        };

        match record {
            Some(record) => Term {
                status,
                attested_at: record.attested_at,
                release_after: record.release_after,
                evidence_hash: record.evidence_hash,
            },
            None => Term {
                status,
                attested_at: 0,
                release_after: 0,
                evidence_hash: None,
            },
        }
    }

    /// Decodes one term's status from the packed bitmap. An index that was
    /// never written reads as `Pending`.
    fn term_status(env: &Env, grant_id: u64, term_index: u32) -> TermStatus {
        let state_key = DataKey::TermStates(grant_id);
        let states: Vec<u32> = match env.storage().persistent().get(&state_key) {
            Some(states) => {
                env.storage().persistent().extend_ttl(
                    &state_key,
                    ENTRY_TTL_THRESHOLD,
                    ENTRY_TTL_EXTEND,
                );
                states
            }
            None => return TermStatus::Pending,
        };
        let word_index = term_index / TERMS_PER_STATE_WORD;
        let word = match states.get(word_index) {
            Some(word) => word,
            None => return TermStatus::Pending,
        };
        let shift = (term_index % TERMS_PER_STATE_WORD) * TERM_STATUS_BITS;
        Self::status_from_bits((word >> shift) & TERM_STATUS_MASK)
    }

    /// Inverse of [`Self::status_bits`].
    fn status_from_bits(bits: u32) -> TermStatus {
        match bits {
            1 => TermStatus::Attested,
            2 => TermStatus::Disputed,
            3 => TermStatus::Released,
            4 => TermStatus::Refunded,
            _ => TermStatus::Pending,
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
    /// Shared creation path for every attestation-released grant:
    /// `create_grant`, `create_grant_from_template`, `clone_grant` and
    /// `create_dependent_grant`.
    ///
    /// Validation, then state, then the transfer (effects before interaction),
    /// all inside the reentrancy guard — the same order as
    /// `create_scheduled_grant`, which is the sibling path for schedule-
    /// released grants.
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
        dispute_window: Option<u64>,
    ) -> Result<u64, EscrowError> {
        Self::require_not_paused(env)?;

        // An address that would make the contract call itself, or the registry
        // standing in for a token, is rejected before anything else happens.
        Self::require_not_self(env, &sponsor)?;
        Self::require_not_self(env, &beneficiary)?;
        Self::require_not_self(env, &institution)?;
        Self::require_not_self(env, &token_id)?;
        if token_id == config.registry {
            return Err(EscrowError::InvalidToken);
        }
        if !Self::is_token_allowed(env.clone(), token_id.clone()) {
            // A token the admin never allowed and an address that is not a
            // token at all are different mistakes, and the sponsor can only fix
            // the second one. Prove the address answers the token interface
            // before blaming the allowlist, so a typo or a plain account
            // address reports `InvalidToken` rather than looking like a policy
            // decision the admin could reverse. Nothing has moved at this point
            // and the call is a read, so the worst case is a wasted query.
            Self::validate_token(env, &token_id)?;
            return Err(EscrowError::TokenNotAllowed);
        }
        if term_amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if terms_total == 0 {
            return Err(EscrowError::InvalidTermCount);
        }
        if terms_total > MAX_TERMS {
            return Err(EscrowError::TooManyTerms);
        }
        // A per-grant window is the sponsor's protection: it sets how long they
        // have to contest an attestation before it pays out. Validate it where
        // the grant is written, so an out-of-range value is refused rather than
        // silently replaced by the contract-wide default.
        let grant_dispute_window = match dispute_window {
            Some(seconds) => {
                if !(MIN_DISPUTE_WINDOW..=MAX_DISPUTE_WINDOW).contains(&seconds) {
                    return Err(EscrowError::InvalidDisputeWindow);
                }
                seconds
            }
            None => config.dispute_window,
        };

        Self::enter_token_transfer(env)?;
        Self::charge_grant_rate_limit(env, &sponsor)?;

        let registry_client = RegistryClient::new(env, &config.registry);
        if !registry_client.is_verified(&institution) {
            return Err(EscrowError::InstitutionNotVerified);
        }
        // Proves the address is a token contract before any funds move.
        Self::validate_token(env, &token_id)?;

        // INVARIANT[INV-ESC-010]: the commitment is computed with checked
        // arithmetic and rejected on overflow before any transfer happens.
        let total = term_amount
            .checked_mul(i128::from(terms_total))
            .ok_or(EscrowError::Overflow)?;

        // INVARIANT[INV-ESC-001]: the full commitment enters the contract in
        // the same call that creates the grant, so no active grant is
        // underfunded.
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
            dispute_window: grant_dispute_window,
            depends_on: None,
        };

        // Effects before interaction: record the grant and every index before
        // calling the token. A trap rolls each write back.
        Self::put_grant(env, grant_id, &grant);
        Self::index_beneficiary(env, &beneficiary, grant_id);
        Self::index_sponsor_grant(env, &sponsor, grant_id)?;
        Self::append_index(
            env,
            &DataKey::InstitutionGrants(institution.clone()),
            grant_id,
        );
        env.storage()
            .instance()
            // INVARIANT[INV-ESC-009]: the id came from a counter that only ever
            // increases, so ids are unique and never reused.
            .set(&DataKey::NextGrantId, &(grant_id + 1));
        Self::add_locked(env, total)?;
        Self::change_active_grants(env, 1)?;
        Self::update_portfolio(env, &sponsor, |p| {
            p.total_funded += total;
            p.active_grants += 1;
        });
        Self::bump_instance(env);

        token::TokenClient::new(env, &token_id).transfer(
            &sponsor,
            &env.current_contract_address(),
            &total,
        );
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(env, &token_id);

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
        Self::exit_token_transfer(env);

        Ok(grant_id)
    }

    /// Writes one term into the packed per-grant entries read by
    /// [`Self::load_term`].
    fn put_term(env: &Env, grant_id: u64, term_index: u32, term: &Term) {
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

    fn status_bits(status: TermStatus) -> u32 {
        match status {
            TermStatus::Pending => 0,
            TermStatus::Attested => 1,
            TermStatus::Disputed => 2,
            TermStatus::Released => 3,
            TermStatus::Refunded => 4,
        }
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
    fn advance(env: &Env, grant_id: u64, grant: &mut Grant) -> Result<(), EscrowError> {
        // INVARIANT[INV-ESC-002]: the only writer of next_term, incremented by
        // exactly one after a settlement.
        // INVARIANT[INV-ESC-004]: next_term never decreases and stops at
        // terms_total, where the grant becomes Completed.
        grant.next_term += 1;
        if grant.next_term == grant.terms_total {
            grant.status = GrantStatus::Completed;
            Self::clear_recovery(env, grant_id);
            Self::update_portfolio(env, &grant.sponsor, |p| {
                p.active_grants = p.active_grants.saturating_sub(1);
                p.completed_grants += 1;
            });
            events::GrantCompleted {
                grant_id,
                terms_total: grant.terms_total,
            }
            .publish(env);
            let (total_released, total_refunded) = Self::derived_totals(env, grant_id, grant);
            events::GrantLifecycleComplete {
                grant_id,
                status: GrantStatus::Completed,
                total_released,
                total_refunded,
                total_disputed: grant.total_disputed,
            }
            .publish(env);
            Self::change_active_grants(env, -1)?;
        }
        Self::put_grant(env, grant_id, grant);
        Ok(())
    }

    /// Counts one grant against the sponsor's per-window creation limit, or
    /// fails with `RateLimitExceeded`.
    ///
    /// Every creation path goes through here, so the counter cannot be checked
    /// without also being incremented — reading it without writing it back,
    /// which is what this replaced, left the limit permanently unreachable.
    /// The window is derived from the ledger sequence, so it advances without a
    /// stored timer, and a `generation` bump from `set_grant_rate_limit`
    /// invalidates counters recorded under the previous policy.
    fn charge_grant_rate_limit(env: &Env, sponsor: &Address) -> Result<(), EscrowError> {
        let rate_limit = Self::grant_rate_limit_config(env)?;
        let window_index = env.ledger().sequence() / rate_limit.window_ledgers;
        let key = DataKey::SponsorGrantRateLimit(sponsor.clone());
        let previous: Option<SponsorGrantRateLimit> = env.storage().persistent().get(&key);

        let count = match previous {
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

        env.storage().persistent().set(
            &key,
            &SponsorGrantRateLimit {
                window_index,
                generation: rate_limit.generation,
                count,
            },
        );
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Ok(())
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
