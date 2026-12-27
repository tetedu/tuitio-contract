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
mod privilege_test;
#[cfg(test)]
mod property_test;
#[cfg(test)]
mod test;
#[cfg(test)]
mod version_test;

pub use errors::EscrowError;
pub use registry::{RegistryClient, RegistryInterface};
pub use types::{
    ArchivedGrant, Config, DataKey, Grant, GrantStatus, SponsorPortfolio, Term, TermCounts,
    TermStatus, CONTRACT_VERSION, MAX_EVIDENCE_HASH_LEN, MAX_PAGE,
};

use soroban_sdk::{contract, contractimpl, token, Address, Env, String, Vec};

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
        Self::create_grant_inner(
            env,
            sponsor,
            beneficiary,
            institution,
            token_id,
            term_amount,
            terms_total,
            dispute_window,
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
    /// `dispute_window` behaves exactly as on [`Self::create_grant`].
    ///
    /// Authorises: `sponsor`.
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
# registry.register(&institution, &Address::generate(&env), &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
# let phase_one = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &2, &None);
let phase_two = escrow.create_dependent_grant(
    &sponsor,
    &beneficiary,
    &institution,
    &token_id,
    &50_0000000,
    &2,
    &None,          // dispute window override
    &phase_one,     // cannot attest until phase one completes
);
assert!(matches!(
    escrow.try_attest_term(&phase_two, &0, &None),
    Err(Ok(EscrowError::DependencyNotReleased))
));
```
"#
    )]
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
        Self::create_grant_inner(
            env,
            sponsor,
            beneficiary,
            institution,
            token_id,
            term_amount,
            terms_total,
            dispute_window,
            Some(depends_on),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_grant_inner(
        env: Env,
        sponsor: Address,
        beneficiary: Address,
        institution: Address,
        token_id: Address,
        term_amount: i128,
        terms_total: u32,
        dispute_window: Option<u64>,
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

        let effective_window = match dispute_window {
            Some(window) => {
                if !(MIN_DISPUTE_WINDOW..=MAX_DISPUTE_WINDOW).contains(&window) {
                    return Err(EscrowError::InvalidDisputeWindow);
                }
                window
            }
            None => config.dispute_window,
        };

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
            dispute_window: effective_window,
            depends_on,
        };
        Self::put_grant(&env, grant_id, &grant);
        Self::index_beneficiary(&env, &beneficiary, grant_id);
        Self::index_sponsor_grant(&env, &sponsor, grant_id)?;
        env.storage()
            .instance()
            .set(&DataKey::NextGrantId, &(grant_id + 1));
        Self::update_portfolio(&env, &sponsor, |p| {
            p.total_funded += total;
            p.active_grants += 1;
        });
        Self::bump_instance(&env);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &token_id);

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
    /// programme in order. An optional off-chain proof hash (an IPFS CID or a
    /// SHA-256 digest) can be attached to the attestation for audit.
    ///
    /// Authorises: the grant's `institution` address.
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
        Self::config(&env)?;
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
        term.release_after = now
            .checked_add(grant.dispute_window)
            .ok_or(EscrowError::Overflow)?;
        term.evidence_hash = evidence_hash.clone();
        Self::put_term(&env, grant_id, term_index, &term);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);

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
            Self::update_portfolio(&env, &grant.sponsor, |p| {
                p.total_released += amount;
            });
        }
        Self::advance(&env, grant_id, &mut grant);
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

            // One read per term, reused below: term_owed() hits persistent
            // storage and this loop runs once per grant in the batch.
            let (token_id, amount) = Self::term_owed(&env, grant_id, term_index, &grant);
            Self::pay(&env, &token_id, &payout, amount);
            term.status = TermStatus::Released;
            Self::put_term(&env, grant_id, term_index, &term);
            if token_id == grant.token {
                grant.total_released += amount;
                Self::update_portfolio(&env, &grant.sponsor, |p| {
                    p.total_released += amount;
                });
            }
            Self::advance(&env, grant_id, &mut grant);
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
            released += 1;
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
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);
        let disputed = Self::first_token_owed(&env, grant_id, term_index, &grant);
        grant.total_disputed += disputed;
        Self::put_grant(&env, grant_id, &grant);
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.total_disputed += disputed;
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
        config.admin.require_auth();

        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        Self::require_active(&grant)?;
        Self::require_in_range(&grant, term_index)?;

        let mut term = Self::load_term(&env, grant_id, term_index);
        if term.status != TermStatus::Disputed {
            return Err(EscrowError::TermNotDisputed);
        }

        // Read once: the outcome moves the same amount, in the term's own
        // token, whichever way it goes.
        let (token_id, amount) = Self::term_owed(&env, grant_id, term_index, &grant);
        let counts_toward_totals = token_id == grant.token;
        Self::update_portfolio(&env, &grant.sponsor, |p| {
            p.pending_disputes = p.pending_disputes.saturating_sub(1);
            if counts_toward_totals {
                if release {
                    p.total_released += amount;
                } else {
                    p.total_refunded += amount;
                }
            }
        });
        if release {
            let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
            Self::pay(&env, &token_id, &payout, amount);
            if counts_toward_totals {
                grant.total_released += amount;
            }
            term.status = TermStatus::Released;
        } else {
            Self::pay(&env, &token_id, &grant.sponsor, amount);
            if counts_toward_totals {
                grant.total_refunded += amount;
            }
            term.status = TermStatus::Refunded;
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

        // `next_term` never exceeds `terms_total`, but guard the subtraction
        // explicitly so a broken invariant fails as an error, not a wrap.
        let remaining_terms = grant
            .terms_total
            .checked_sub(grant.next_term)
            .ok_or(EscrowError::Overflow)?;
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

    /// Creates a grant in which term `i` holds `amounts[i]` of `tokens[i]`.
    /// The grant record shows the first term's token and amount.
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
    /// Authorises: the grant's `institution`.
    pub fn release_partial(
        env: Env,
        grant_id: u64,
        term_index: u32,
        amount: i128,
    ) -> Result<(), EscrowError> {
        let config = Self::config(&env)?;
        let mut grant = Self::get_grant_or_err(&env, grant_id)?;
        grant.institution.require_auth();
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
        Self::get_grant_or_err(&env, grant_id)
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
        Ok(Self::load_term(&env, grant_id, term_index))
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
        let mut terms = Vec::new(&env);
        for term_index in 0..grant.terms_total {
            terms.push_back(Self::load_term(&env, grant_id, term_index));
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
    /// grant is active, its current term is attested, its dispute window has
    /// elapsed, and its institution still resolves a payout address (a suspended
    /// or deregistered one traps, so its term is not in fact settleable).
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
# registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
# registry.begin_verification(&institution);
# registry.verify(&institution);
assert_eq!(escrow.get_config().dispute_window, 604_800);
```
"#
    )]
    pub fn get_config(env: Env) -> Result<Config, EscrowError> {
        Self::config(&env)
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

    fn config(env: &Env) -> Result<Config, EscrowError> {
        let config: Config = env
            .storage()
            .instance()
            .get(&DataKey::Config)
            .ok_or(EscrowError::NotInitialized)?;
        Self::bump_instance(env);
        Ok(config)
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
