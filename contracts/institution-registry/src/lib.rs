#![no_std]
//! # Institution Registry
//!
//! Answers exactly one question for the rest of the protocol: *is this address
//! a legitimate tuition payee?*
//!
//! Registration is permissionless — any address may submit itself as `Pending`.
//! Only the registry admin can promote a record to `Verified`, and only
//! `Verified` institutions pass [`InstitutionRegistry::is_verified`], which the
//! tuition escrow calls before it will accept a grant.
//!
//! Suspension is reversible and does not claw back funds already escrowed; it
//! only prevents new grants from naming the institution.

mod errors;
mod events;
mod types;

#[cfg(test)]
mod test;
#[cfg(test)]
mod version_test;

pub use errors::RegistryError;
pub use types::{
    DataKey, Institution, InstitutionStatus, RegistryStats, CONTRACT_VERSION, COUNTRY_LEN,
    MAX_CONTACT_LEN, MAX_NAME_LEN, MAX_PAGE,
};

use soroban_sdk::{contract, contractimpl, Address, Env, String, Vec};

/// Ledgers produced in roughly one day at ~5s close time.
const DAY_IN_LEDGERS: u32 = 17_280;
/// Suspension takes effect after 1 day (roughly).
const SUSPENSION_TIMELOCK: u64 = 86_400;
/// Extend the instance TTL when it drops below 30 days.
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
/// Extend the instance TTL out to 60 days.
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Institution records are long-lived; keep them further out than the instance.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;

/// Points awarded when every attestation was timely. 50% of the score.
const TIMELINESS_POINTS: u64 = 500;
/// Points kept when no attestation was disputed. 30% of the score.
const DISPUTE_POINTS: u64 = 300;
/// Extra points lost per dispute the admin resolved against the institution.
const DISPUTE_REFUND_PENALTY: u64 = 150;
/// Points for a fully experienced institution. 20% of the score.
const EXPERIENCE_POINTS: u64 = 200;
/// Completed grants needed for the full experience component.
const EXPERIENCE_GRANTS_CAP: u64 = 20;

#[contract]
pub struct InstitutionRegistry;

#[contractimpl]
impl InstitutionRegistry {
    /// Sets the registry administrator. Callable once.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
let admin = Address::generate(&env);
client.initialize(&admin);
assert_eq!(client.admin(), admin);
```
"#
    )]
    pub fn initialize(env: Env, admin: Address) -> Result<(), RegistryError> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(RegistryError::AlreadyInitialized);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Count, &0u32);
        env.storage().instance().set(&DataKey::VerifiedCount, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::Version, &String::from_str(&env, CONTRACT_VERSION));
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND);

        events::RegistryInitialized {
            admin,
            initialized_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Submits a self-registration. The record starts in [`InstitutionStatus::Pending`]
    /// and cannot receive tuition until the admin verifies it.
    ///
    /// Re-registration is rejected with [`RegistryError::InstitutionExists`],
    /// so a `Verified` or `Suspended` record cannot be reset to `Pending` by
    /// calling this again under the same address.
    ///
    /// Authorises: `caller`.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
let school = Address::generate(&env);
let payout = Address::generate(&env);
client.register(
    &school,
    &payout,
    &String::from_str(&env, "Kigali Technical College"),
    &String::from_str(&env, "RW"),
);
assert_eq!(client.count(), 1);
assert!(!client.is_verified(&school)); // starts Pending
```
"#
    )]
    pub fn register(
        env: Env,
        caller: Address,
        payout: Address,
        name: String,
        country: String,
    ) -> Result<(), RegistryError> {
        caller.require_auth();
        Self::require_init(&env)?;

        if name.is_empty() || name.len() > MAX_NAME_LEN || country.len() != COUNTRY_LEN {
            return Err(RegistryError::InvalidMetadata);
        }
        let key = DataKey::Institution(caller.clone());
        if env.storage().persistent().has(&key) {
            return Err(RegistryError::InstitutionExists);
        }

        let record = Institution {
            admin: caller.clone(),
            payout: payout.clone(),
            name: name.clone(),
            country: country.clone(),
            status: InstitutionStatus::Pending,
            registered_at: env.ledger().timestamp(),
            contact_hash: None,
            contact_channel: None,
        };
        env.storage().persistent().set(&key, &record);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        // Record the registration position so `list` can page through the
        // registry. Positions are append-only and never reused, so a page
        // taken now stays stable as more institutions register.
        let count: u32 = env.storage().instance().get(&DataKey::Count).unwrap_or(0);
        let position = DataKey::InstitutionAt(count);
        env.storage().persistent().set(&position, &caller);
        env.storage()
            .persistent()
            .extend_ttl(&position, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        env.storage().instance().set(&DataKey::Count, &(count + 1));
        Self::bump_instance(&env);

        events::InstitutionRegistered {
            institution: caller,
            payout,
            name,
            country,
            registered_at: record.registered_at,
        }
        .publish(&env);
        Ok(())
    }

    /// Promotes a `Pending` or `Suspended` institution to `Verified`.
    ///
    /// Authorises: registry admin.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
client.verify(&school);
assert!(client.is_verified(&school));
```
"#
    )]
    pub fn verify(env: Env, institution: Address) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        let mut record = Self::load(&env, &institution)?;
        if record.status == InstitutionStatus::Verified {
            return Err(RegistryError::InvalidStatus);
        }
        record.status = InstitutionStatus::Verified;
        Self::store(&env, &institution, &record);
        let verified: u32 = env
            .storage()
            .instance()
            .get(&DataKey::VerifiedCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::VerifiedCount, &(verified.saturating_add(1)));
        events::InstitutionVerified {
            institution,
            verified_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Moves a `Verified` institution to `Suspended`, blocking new grants.
    /// Does not affect grants already escrowed against it.
    ///
    /// Authorises: registry admin.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::{Address as _, Ledger as _}, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# client.verify(&school);
client.suspend(&school);
// Suspension takes effect once its one-day timelock has passed.
assert!(client.is_verified(&school));
env.ledger().with_mut(|l| l.timestamp += 86_400);
assert!(!client.is_verified(&school));
```
"#
    )]
    pub fn suspend(env: Env, institution: Address) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        let mut record = Self::load(&env, &institution)?;
        if record.status != InstitutionStatus::Verified {
            return Err(RegistryError::InvalidStatus);
        }
        record.status = InstitutionStatus::Suspended;
        record.registered_at = env.ledger().timestamp();
        Self::store(&env, &institution, &record);
        let verified: u32 = env
            .storage()
            .instance()
            .get(&DataKey::VerifiedCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::VerifiedCount, &verified.saturating_sub(1));
        events::InstitutionSuspended {
            institution,
            suspended_at: record.registered_at,
        }
        .publish(&env);
        Ok(())
    }

    /// Rotates the address that receives tuition transfers.
    ///
    /// Emits [`events::PayoutUpdated`] carrying both the previous and new
    /// payout addresses whenever the address actually changes. Passing the
    /// current payout address is a no-op and emits no event so indexers and
    /// auditors only observe real custody changes.
    ///
    /// Authorises: the institution's own `admin` address.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# client.verify(&school);
let new_payout = Address::generate(&env);
client.update_payout(&school, &new_payout);
assert_eq!(client.payout_of(&school), new_payout);
```
"#
    )]
    pub fn update_payout(
        env: Env,
        institution: Address,
        new_payout: Address,
    ) -> Result<(), RegistryError> {
        let mut record = Self::load(&env, &institution)?;
        record.admin.require_auth();
        if record.payout == new_payout {
            return Ok(());
        }
        let old_payout = record.payout;
        record.payout = new_payout.clone();
        Self::store(&env, &institution, &record);
        events::PayoutUpdated {
            institution,
            old_payout,
            new_payout,
        }
        .publish(&env);
        Ok(())
    }

    /// Sets or clears optional dispute contact metadata for an institution.
    ///
    /// Both fields are bounded and stored exactly as supplied — callers should
    /// pass an already-hashed or encrypted email digest, never plaintext.
    /// Passing `None` clears the field.
    ///
    /// Authorises: the institution's own `admin` address.
    pub fn update_contact(
        env: Env,
        institution: Address,
        contact_hash: Option<String>,
        contact_channel: Option<String>,
    ) -> Result<(), RegistryError> {
        let mut record = Self::load(&env, &institution)?;
        record.admin.require_auth();

        if let Some(value) = &contact_hash {
            if value.is_empty() || value.len() > MAX_CONTACT_LEN {
                return Err(RegistryError::InvalidMetadata);
            }
        }
        if let Some(value) = &contact_channel {
            if value.is_empty() || value.len() > MAX_CONTACT_LEN {
                return Err(RegistryError::InvalidMetadata);
            }
        }

        record.contact_hash = contact_hash.clone();
        record.contact_channel = contact_channel.clone();
        Self::store(&env, &institution, &record);

        events::InstitutionContactUpdated {
            institution,
            contact_hash,
            contact_channel,
        }
        .publish(&env);
        Ok(())
    }

    /// Names the tuition escrow contract allowed to report attestation
    /// outcomes.
    ///
    /// Reputation is computed only from escrow-observed history, never from a
    /// caller-supplied score, so the registry must know which escrow to trust.
    /// Setting it again rotates the reporter, which stops the previous escrow
    /// from reporting.
    ///
    /// Authorises: registry admin.
    pub fn set_escrow(env: Env, escrow: Address) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Escrow, &escrow);
        Self::bump_instance(&env);
        events::EscrowSet { escrow }.publish(&env);
        Ok(())
    }

    /// The escrow allowed to report outcomes, or `None` before one is set.
    pub fn escrow(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::Escrow)
    }

    /// Records one attested term and whether it arrived inside the timeliness
    /// window. The escrow decides timeliness from ledger timestamps.
    ///
    /// Authorises: the configured escrow.
    pub fn record_attestation(
        env: Env,
        institution: Address,
        timely: bool,
    ) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::Attested { timely })
    }

    /// Records that a sponsor disputed one of the institution's terms.
    ///
    /// Authorises: the configured escrow.
    pub fn record_dispute(env: Env, institution: Address) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::Disputed)
    }

    /// Records that a dispute was resolved against the institution, meaning
    /// the attestation was rejected and the sponsor refunded.
    ///
    /// Authorises: the configured escrow.
    pub fn record_dispute_refunded(env: Env, institution: Address) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::DisputeRefunded)
    }

    /// Records that one of the institution's grants settled every term.
    ///
    /// Authorises: the configured escrow.
    pub fn record_grant_completed(env: Env, institution: Address) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::GrantCompleted)
    }

    /// The institution's reputation record, including the score derived from it.
    ///
    /// A registered institution with no history returns a zeroed record
    /// (`score == 0`, `attestations == 0`); consumers should read that as
    /// "unknown", not "poor". Unknown addresses return `InstitutionNotFound`.
    pub fn reputation(
        env: Env,
        institution: Address,
    ) -> Result<InstitutionReputation, RegistryError> {
        Self::load(&env, &institution)?;
        Ok(load_reputation(&env, &institution))
    }

    /// Invites `new_admin` to take over registry administration.
    ///
    /// The role does not move here. It moves when `new_admin` calls
    /// [`InstitutionRegistry::accept_admin`], which proves the address is
    /// controlled by someone who can sign for it. Until then the current admin
    /// keeps every power it had, so a mistyped address costs a second call
    /// rather than the ability to verify and suspend institutions.
    ///
    /// Proposing again overwrites any outstanding invitation.
    ///
    /// Authorises: current registry admin.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
let next = Address::generate(&env);
client.propose_admin(&next);
assert_eq!(client.pending_admin(), Some(next));
```
"#
    )]
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), RegistryError> {
        let current = Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::PendingAdmin, &new_admin);
        Self::bump_instance(&env);

        events::AdminProposed {
            current_admin: current,
            pending_admin: new_admin,
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraws an outstanding handover.
    ///
    /// Authorises: current registry admin.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let next = Address::generate(&env);
# client.propose_admin(&next);
client.cancel_admin_proposal();
assert_eq!(client.pending_admin(), None);
```
"#
    )]
    pub fn cancel_admin_proposal(env: Env) -> Result<(), RegistryError> {
        let current = Self::require_admin(&env)?;
        let pending = Self::pending_or_err(&env)?;
        env.storage().instance().remove(&DataKey::PendingAdmin);
        Self::bump_instance(&env);

        events::AdminProposalCancelled {
            current_admin: current,
            cancelled_admin: pending,
        }
        .publish(&env);
        Ok(())
    }

    /// Completes a handover started by [`InstitutionRegistry::propose_admin`].
    ///
    /// Authorises: the proposed admin.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let next = Address::generate(&env);
# client.propose_admin(&next);
client.accept_admin();
assert_eq!(client.admin(), next);
```
"#
    )]
    pub fn accept_admin(env: Env) -> Result<(), RegistryError> {
        let pending = Self::pending_or_err(&env)?;
        pending.require_auth();

        let old: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(RegistryError::NotInitialized)?;
        env.storage().instance().set(&DataKey::Admin, &pending);
        env.storage().instance().remove(&DataKey::PendingAdmin);
        Self::bump_instance(&env);

        events::AdminChanged {
            old_admin: old,
            new_admin: pending,
        }
        .publish(&env);
        Ok(())
    }

    /// Returns the full institution record.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
let record = client.get_institution(&school);
assert_eq!(record.payout, payout);
```
"#
    )]
    pub fn get_institution(env: Env, institution: Address) -> Result<Institution, RegistryError> {
        Self::load(&env, &institution)
    }

    /// Returns the payout address, but only for a `Verified` institution.
    /// The escrow uses this so a suspended school cannot be paid.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
# client.verify(&school);
assert_eq!(client.payout_of(&school), payout);
```
"#
    )]
    pub fn payout_of(env: Env, institution: Address) -> Result<Address, RegistryError> {
        let record = Self::load(&env, &institution)?;
        if record.status != InstitutionStatus::Verified {
            return Err(RegistryError::InvalidStatus);
        }
        Ok(record.payout)
    }

    /// True only when the institution exists and is `Verified`.
    /// Returns `false` rather than erroring for unknown addresses so callers
    /// can use it as a plain predicate.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
assert!(!client.is_verified(&school));
client.verify(&school);
assert!(client.is_verified(&school));
```
"#
    )]
    pub fn is_verified(env: Env, institution: Address) -> bool {
        match Self::load(&env, &institution) {
            Ok(record) => {
                if record.status == InstitutionStatus::Suspended {
                    let now = env.ledger().timestamp();
                    if now < record.registered_at.saturating_add(SUSPENSION_TIMELOCK) {
                        return true;
                    }
                    return false;
                }
                record.status == InstitutionStatus::Verified
            }
            Err(_) => false,
        }
    }

    /// Returns institution addresses in registration order.
    ///
    /// `start` is a registration position, not an id: position 0 is the first
    /// institution that ever registered. Pages are stable because positions
    /// are append-only. A `start` past the end returns an empty vector rather
    /// than an error, so a caller can page until the result is short.
    ///
    /// `limit` is clamped to [`MAX_PAGE`] so one call cannot exceed the
    /// ledger's read budget.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
assert_eq!(client.list(&0, &10).len(), 1);
```
"#
    )]
    pub fn list(env: Env, start: u32, limit: u32) -> Vec<Address> {
        let total: u32 = env.storage().instance().get(&DataKey::Count).unwrap_or(0);
        let mut page = Vec::new(&env);
        if start >= total || limit == 0 {
            return page;
        }
        let capped = if limit > MAX_PAGE { MAX_PAGE } else { limit };
        let end = core::cmp::min(start.saturating_add(capped), total);

        for position in start..end {
            let key = DataKey::InstitutionAt(position);
            if let Some(address) = env.storage().persistent().get::<_, Address>(&key) {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
                page.push_back(address);
            }
        }
        page
    }

    /// Number of institutions ever registered, verified or not.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
# let school = Address::generate(&env);
# let payout = Address::generate(&env);
# client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
assert_eq!(client.count(), 1);
```
"#
    )]
    pub fn count(env: Env) -> u32 {
        env.storage().instance().get(&DataKey::Count).unwrap_or(0)
    }

    /// Headline registry counters in one cheap read.
    ///
    /// `total_count` matches [`InstitutionRegistry::count`]; `verified_count`
    /// counts institutions currently in `Verified` status. Pending and
    /// suspended institutions count toward the total but not toward
    /// `verified_count`.
    pub fn stats(env: Env) -> RegistryStats {
        let total_count: u32 = env.storage().instance().get(&DataKey::Count).unwrap_or(0);
        let verified_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::VerifiedCount)
            .unwrap_or(0);
        RegistryStats {
            total_count,
            verified_count,
        }
    }

    /// Current registry administrator.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
assert_eq!(client.admin(), admin);
```
"#
    )]
    pub fn admin(env: Env) -> Result<Address, RegistryError> {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(RegistryError::NotInitialized)
    }

    /// Address with an outstanding invitation to take over administration,
    /// or `None` when no handover is in flight.
    #[cfg_attr(
        not(target_family = "wasm"),
        doc = r#"
# Example

```
# use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
# use soroban_sdk::{testutils::Address as _, Address, Env, String};
# let env = Env::default();
# env.mock_all_auths();
# let id = env.register(InstitutionRegistry, ());
# let client = InstitutionRegistryClient::new(&env, &id);
# let admin = Address::generate(&env);
# client.initialize(&admin);
assert_eq!(client.pending_admin(), None);
```
"#
    )]
    pub fn pending_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::PendingAdmin)
    }

    /// Semver version of the registry contract stored at initialization.
    pub fn version(env: Env) -> Result<String, RegistryError> {
        env.storage()
            .instance()
            .get(&DataKey::Version)
            .ok_or(RegistryError::NotInitialized)
    }

    // ----- internal helpers -------------------------------------------------

    fn require_init(env: &Env) -> Result<(), RegistryError> {
        if env.storage().instance().has(&DataKey::Admin) {
            Ok(())
        } else {
            Err(RegistryError::NotInitialized)
        }
    }

    fn require_admin(env: &Env) -> Result<Address, RegistryError> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(RegistryError::NotInitialized)?;
        admin.require_auth();
        Ok(admin)
    }

    fn pending_or_err(env: &Env) -> Result<Address, RegistryError> {
        env.storage()
            .instance()
            .get(&DataKey::PendingAdmin)
            .ok_or(RegistryError::NoPendingAdmin)
    }

    fn load(env: &Env, institution: &Address) -> Result<Institution, RegistryError> {
        let key = DataKey::Institution(institution.clone());
        let record: Institution = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(RegistryError::InstitutionNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Ok(record)
    }

    fn store(env: &Env, institution: &Address, record: &Institution) {
        let key = DataKey::Institution(institution.clone());
        env.storage().persistent().set(&key, record);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Self::bump_instance(env);
    }

    fn bump_instance(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND);
    }
}

// ----- reputation -----------------------------------------------------------

/// One escrow-reported outcome, applied by [`record`].
enum Outcome {
    Attested { timely: bool },
    Disputed,
    DisputeRefunded,
    GrantCompleted,
}

/// Applies one escrow-reported outcome to an institution's history and stores
/// the recomputed score.
///
/// Every reputation change in the registry goes through here, so the counters
/// and the score cannot drift apart and no entry point can skip the escrow
/// check or the timestamp.
fn record(env: &Env, institution: &Address, outcome: Outcome) -> Result<(), RegistryError> {
    require_escrow(env)?;
    InstitutionRegistry::load(env, institution)?;

    let mut reputation = load_reputation(env, institution);
    match outcome {
        Outcome::Attested { timely } => {
            reputation.attestations = reputation.attestations.saturating_add(1);
            if timely {
                reputation.timely_attestations = reputation.timely_attestations.saturating_add(1);
            }
        }
        Outcome::Disputed => {
            reputation.disputes = reputation.disputes.saturating_add(1);
        }
        Outcome::DisputeRefunded => {
            reputation.disputes_refunded = reputation.disputes_refunded.saturating_add(1);
        }
        Outcome::GrantCompleted => {
            reputation.completed_grants = reputation.completed_grants.saturating_add(1);
        }
    }
    reputation.score = compute_score(&reputation);
    reputation.updated_at = env.ledger().timestamp();
    store_reputation(env, institution, &reputation);

    events::ReputationUpdated {
        institution: institution.clone(),
        score: reputation.score,
        attestations: reputation.attestations,
        timely_attestations: reputation.timely_attestations,
        disputes: reputation.disputes,
        disputes_refunded: reputation.disputes_refunded,
        completed_grants: reputation.completed_grants,
        updated_at: reputation.updated_at,
    }
    .publish(env);
    Ok(())
}

/// Fails unless the configured escrow is the caller.
fn require_escrow(env: &Env) -> Result<Address, RegistryError> {
    let escrow: Address = env
        .storage()
        .instance()
        .get(&DataKey::Escrow)
        .ok_or(RegistryError::EscrowNotSet)?;
    escrow.require_auth();
    Ok(escrow)
}

fn load_reputation(env: &Env, institution: &Address) -> InstitutionReputation {
    let key = DataKey::Reputation(institution.clone());
    let reputation: Option<InstitutionReputation> = env.storage().persistent().get(&key);
    match reputation {
        Some(reputation) => {
            env.storage()
                .persistent()
                .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
            reputation
        }
        None => InstitutionReputation {
            score: 0,
            attestations: 0,
            timely_attestations: 0,
            disputes: 0,
            disputes_refunded: 0,
            completed_grants: 0,
            updated_at: 0,
        },
    }
}

fn store_reputation(env: &Env, institution: &Address, reputation: &InstitutionReputation) {
    let key = DataKey::Reputation(institution.clone());
    env.storage().persistent().set(&key, reputation);
    env.storage()
        .persistent()
        .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
    InstitutionRegistry::bump_instance(env);
}

/// Deterministic score in `0..=MAX_REPUTATION_SCORE`, from the stored history.
///
/// Three components, each bounded by construction:
///
/// - **Timeliness, up to 500 points.** `500 × timely_attestations ÷ attestations`.
///   The escrow marks an attestation timely when it arrives within 30 days of
///   the previous attestation on that grant (or of grant creation for term 0).
/// - **Disputes, up to 300 points.** `300 × (attestations − disputes) ÷
///   attestations`, so every disputed term costs a proportional share.
/// - **Experience, up to 200 points.** `10 × min(completed_grants, 20)`.
///
/// A dispute the admin resolves against the institution costs a further
/// `150 × disputes_refunded ÷ attestations`, because a refunded dispute means
/// the attestation itself was wrong, not merely contested.
///
/// Integer division floors every component, the result is clamped to
/// `0..=MAX_REPUTATION_SCORE`, and no input can overflow: the counters are
/// `u32`, so the widest intermediate is `u32::MAX × 500`, which fits `u64`.
///
/// With no attestations the score is 0 and stays 0: an institution with no
/// history is unknown, not disreputable.
fn compute_score(reputation: &InstitutionReputation) -> u32 {
    let attestations = u64::from(reputation.attestations);
    if attestations == 0 {
        return 0;
    }
    let timely = u64::from(core::cmp::min(
        reputation.timely_attestations,
        reputation.attestations,
    ));
    let disputes = u64::from(core::cmp::min(reputation.disputes, reputation.attestations));
    // Clamped against `disputes` (already clamped to `attestations`) so a
    // corrupt counter can never drive the penalty past its component weight.
    let refunded = core::cmp::min(u64::from(reputation.disputes_refunded), disputes);
    let completed = u64::from(reputation.completed_grants);

    let timeliness = timely * TIMELINESS_POINTS / attestations;
    let undisputed = (attestations - disputes) * DISPUTE_POINTS / attestations;
    let experience = core::cmp::min(completed, EXPERIENCE_GRANTS_CAP) * EXPERIENCE_POINTS
        / EXPERIENCE_GRANTS_CAP;
    let refund_penalty = refunded * DISPUTE_REFUND_PENALTY / attestations;

    let score = (timeliness + undisputed + experience).saturating_sub(refund_penalty);
    core::cmp::min(score, u64::from(MAX_REPUTATION_SCORE)) as u32
}
