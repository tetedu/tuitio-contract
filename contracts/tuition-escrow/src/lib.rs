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
    Config, DataKey, Grant, GrantStatus, Term, TermStatus, CONTRACT_VERSION, MAX_EVIDENCE_HASH_LEN,
};

use soroban_sdk::{contract, contractimpl, token, Address, Env, String, Vec};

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
);
assert_eq!(escrow.locked_amount(&grant_id), 200_0000000);
```
"#
    )]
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
    /// while term 2 is unresolved. An optional off-chain proof hash (an IPFS
    /// CID or SHA-256 digest) can be attached to the attestation for audit.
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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
        // owed() reads a persistent entry; the amount cannot change inside this
        // call, so read it once and reuse it for the transfer, the running
        // total and the event.
        let amount = Self::owed(&env, grant_id, term_index, &grant);
        Self::pay(&env, &grant.token, &payout, amount);

        term.status = TermStatus::Released;
        Self::put_term(&env, grant_id, term_index, &term);
        grant.total_released += amount;
        Self::advance(&env, grant_id, &mut grant);
        #[cfg(any(test, debug_assertions))]
        Self::debug_assert_balance_conservation(&env, &grant.token);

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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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

            // One read per term, reused below: owed() hits persistent storage
            // and this loop runs once per grant in the batch.
            let amount = Self::owed(&env, grant_id, term_index, &grant);
            Self::pay(&env, &grant.token, &payout, amount);
            term.status = TermStatus::Released;
            Self::put_term(&env, grant_id, term_index, &term);
            grant.total_released += amount;
            Self::advance(&env, grant_id, &mut grant);
            #[cfg(any(test, debug_assertions))]
            {
                settled_token = Some(grant.token.clone());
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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
        grant.total_disputed += Self::owed(&env, grant_id, term_index, &grant);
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
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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

        // Read once: the outcome moves the same amount whichever way it goes.
        let amount = Self::owed(&env, grant_id, term_index, &grant);
        if release {
            let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
            Self::pay(&env, &grant.token, &payout, amount);
            grant.total_released += amount;
            term.status = TermStatus::Released;
        } else {
            Self::pay(&env, &grant.token, &grant.sponsor, amount);
            grant.total_refunded += amount;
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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
        let refund = grant
            .term_amount
            .checked_mul(i128::from(remaining_terms))
            .ok_or(EscrowError::Overflow)?;
        // The current term is Pending here, so it has no partial claims.

        if refund > 0 {
            Self::pay(&env, &grant.token, &grant.sponsor, refund);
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

    /// Removes completed or cancelled grant records from persistent storage.
    ///
    /// Active grants and unknown ids are skipped. The per-term records of
    /// pruned grants are left to expire under their existing TTL; callers
    /// should rely on the event history for historical grant data.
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
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
        let owed = Self::owed(&env, grant_id, term_index, &grant);
        if amount <= 0 || amount >= owed {
            return Err(EscrowError::InvalidAmount);
        }

        let payout = RegistryClient::new(&env, &config.registry).payout_of(&grant.institution);
        Self::pay(&env, &grant.token, &payout, amount);
        let key = DataKey::Claimed(grant_id, term_index);
        env.storage()
            .persistent()
            .set(&key, &(grant.term_amount - owed + amount));
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        grant.total_released += amount;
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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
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
# registry.verify(&institution);
# let grant_id = escrow.create_grant(&sponsor, &beneficiary, &institution, &token_id, &50_0000000, &4);
assert_eq!(escrow.locked_amount(&grant_id), 200_0000000);
```
"#
    )]
    pub fn locked_amount(env: Env, grant_id: u64) -> Result<i128, EscrowError> {
        let grant = Self::get_grant_or_err(&env, grant_id)?;
        if grant.status != GrantStatus::Active {
            return Ok(0);
        }
        let locked = grant
            .term_amount
            .checked_mul(i128::from(grant.terms_total - grant.next_term))
            .ok_or(EscrowError::Overflow)?;
        let claimed = grant.term_amount - Self::owed(&env, grant_id, grant.next_term, &grant);
        Ok(locked - claimed)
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

    fn put_grant(env: &Env, grant_id: u64, grant: &Grant) {
        let key = DataKey::Grant(grant_id);
        env.storage().persistent().set(&key, grant);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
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

    /// What a term still owes after any partial claims.
    fn owed(env: &Env, grant_id: u64, term_index: u32, grant: &Grant) -> i128 {
        let claimed: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::Claimed(grant_id, term_index))
            .unwrap_or(0);
        grant.term_amount - claimed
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
            if grant.token != token_id.clone() || grant.status != GrantStatus::Active {
                continue;
            }

            // Every index below next_term is settled; the remaining terms are
            // liabilities, less whatever a partial release has already paid out
            // of them. attest_term refuses any index but next_term, and only an
            // attested term can be released in part, so next_term is the one
            // term that can carry a claim and a single read covers the grant.
            let remaining_terms = grant
                .terms_total
                .checked_sub(grant.next_term)
                .expect("grant next term exceeds total terms");
            let mut grant_liability = grant
                .term_amount
                .checked_mul(i128::from(remaining_terms))
                .expect("grant liability overflowed");
            if remaining_terms > 0 {
                let claimed =
                    grant.term_amount - Self::owed(env, grant_id, grant.next_term, &grant);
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
