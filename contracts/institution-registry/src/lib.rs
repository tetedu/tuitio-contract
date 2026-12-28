#![no_std]
//! # Institution Registry
//!
//! Answers exactly one question for the rest of the protocol: *is this address
//! a legitimate tuition payee?*
//!
//! Onboarding runs in stages. Registration is permissionless — any address may
//! submit itself as `Pending`, which puts it at
//! [`OnboardingStage::Application`]. The institution then supplies a
//! documentation hash, the admin opens the review, and finally the admin
//! activates the record. Only an activated (`Verified`) institution passes
//! [`InstitutionRegistry::is_verified`], which the tuition escrow calls before
//! it will accept a grant.
//!
//! Suspension is reversible and does not claw back funds already escrowed; it
//! only prevents new grants from naming the institution.
//!
//! An institution may also leave on its own with
//! [`InstitutionRegistry::deactivate`]. A deactivated address cannot be paid,
//! the admin cannot reinstate it, and it can only register again once a
//! cooldown has passed. The cooldown has two jobs. It stops an institution
//! from cycling deactivate/re-register to shed its history, and it gives
//! grants already escrowed against it time to wind down before the same
//! address can appear again as a fresh record.

mod errors;
mod events;
mod types;

#[cfg(test)]
mod test;
#[cfg(test)]
mod version_test;

pub use errors::RegistryError;
pub use types::{
    DataKey, Institution, InstitutionReputation, InstitutionStatus, OnboardingStage,
    PendingUpgrade, RegistryStats, CONTRACT_VERSION, COUNTRY_LEN, MAX_CONTACT_LEN, MAX_NAME_LEN,
    MAX_DOCUMENT_HASH_LEN, MAX_PAGE, MAX_REPUTATION_SCORE,
};

use soroban_sdk::{contract, contractimpl, Address, BytesN, Env, String, Vec};

/// Ledgers produced in roughly one day at ~5s close time.
const DAY_IN_LEDGERS: u32 = 17_280;
/// Suspension takes effect after 1 day (roughly).
const SUSPENSION_TIMELOCK: u64 = 86_400;

/// Default cooldown a deactivated institution waits before it may register
/// again: long enough that deactivation is not a way to shed a bad record,
/// short enough that an honest closure is not permanent.
const DEFAULT_COOLDOWN: u64 = 30 * 24 * 60 * 60;

/// Longest cooldown `set_cooldown` accepts, so a mistaken call cannot lock an
/// institution out effectively forever.
pub const MAX_COOLDOWN: u64 = 365 * 24 * 60 * 60;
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


/// Delay between proposing and applying an upgrade: a week for a sponsor who
/// objects to see the proposal and cancel their grant first.
pub const UPGRADE_TIMELOCK_SECS: u64 = 7 * 24 * 60 * 60;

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
        // INVARIANT[INV-REG-001]: administration is set once and then only moved
        // by an accepted handover, never re-initialised.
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

    /// Submits a self-registration, the first onboarding stage. The record
    /// starts in [`InstitutionStatus::Pending`] at
    /// [`OnboardingStage::Application`] and cannot receive tuition until it has
    /// supplied documentation, been taken into review, and been activated.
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
        // INVARIANT[INV-REG-005]: an address registers itself and nobody else.
        caller.require_auth();
        Self::require_init(&env)?;

        // INVARIANT[INV-REG-006]: metadata bounds are checked before anything is
        // stored, so no record can hold an out-of-range name or country.
        if name.is_empty() || name.len() > MAX_NAME_LEN || country.len() != COUNTRY_LEN {
            return Err(RegistryError::InvalidMetadata);
        }
        let key = DataKey::Institution(caller.clone());
        // INVARIANT[INV-REG-004]: one record per address, ever.
        let returning = match env.storage().persistent().get::<_, Institution>(&key) {
            None => false,
            Some(existing) if existing.status == InstitutionStatus::Deactivated => {
                let gate = DataKey::ReregisterAfter(caller.clone());
                let reopens: u64 = env.storage().persistent().get(&gate).unwrap_or(0);
                if env.ledger().timestamp() < reopens {
                    return Err(RegistryError::CooldownActive);
                }
                env.storage().persistent().remove(&gate);
                true
            }
            Some(_) => return Err(RegistryError::InstitutionExists),
        };

        let record = Institution {
            admin: caller.clone(),
            payout: payout.clone(),
            name: name.clone(),
            country: country.clone(),
            status: InstitutionStatus::Pending,
            registered_at: env.ledger().timestamp(),
            contact_hash: None,
            contact_channel: None,
            stage: OnboardingStage::Application,
            documentation_hash: None,
        };
        env.storage().persistent().set(&key, &record);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        // Record the registration position so `list` can page through the
        // registry. Positions are append-only and never reused, so a page
        // taken now stays stable as more institutions register.
        // INVARIANT[INV-REG-004]: Count and the position index advance together,
        // append-only, so list() enumerates exactly the registered addresses.
        // taken now stays stable as more institutions register. A returning
        // institution already holds a position, so it is not indexed twice.
        if !returning {
            let count: u32 = env.storage().instance().get(&DataKey::Count).unwrap_or(0);
            let position = DataKey::InstitutionAt(count);
            env.storage().persistent().set(&position, &caller);
            env.storage()
                .persistent()
                .extend_ttl(&position, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
            env.storage().instance().set(&DataKey::Count, &(count + 1));
        }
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

    /// Second onboarding stage: the institution supplies proof of its
    /// documentation.
    ///
    /// `document_hash` is stored as supplied, so it should be an IPFS CID or a
    /// SHA-256 digest of the KYB pack, never the documents themselves. Moves
    /// the record from [`OnboardingStage::Application`] to
    /// [`OnboardingStage::Documentation`]. Re-submitting while the admin is
    /// already reviewing is refused, so a record cannot change its evidence
    /// out from under an open review.
    ///
    /// Authorises: the institution's own `admin` address.
    pub fn submit_documentation(
        env: Env,
        institution: Address,
        document_hash: String,
    ) -> Result<(), RegistryError> {
        let mut record = Self::load(&env, &institution)?;
        record.admin.require_auth();

        if record.stage != OnboardingStage::Application {
            return Err(RegistryError::InvalidOnboardingStage);
        }
        if document_hash.is_empty() || document_hash.len() > MAX_DOCUMENT_HASH_LEN {
            return Err(RegistryError::InvalidMetadata);
        }

        record.documentation_hash = Some(document_hash.clone());
        record.stage = OnboardingStage::Documentation;
        Self::store(&env, &institution, &record);

        events::DocumentationSubmitted {
            institution,
            document_hash,
            submitted_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Third onboarding stage: the institution asks for its review to start.
    ///
    /// Requires documentation to be on file, which is what makes the review
    /// auditable — an application cannot queue itself before saying what it is
    /// submitting. Moves the record from [`OnboardingStage::Documentation`] to
    /// [`OnboardingStage::Verification`], where it waits for the admin's
    /// [`Self::verify`].
    ///
    /// Authorises: the institution's own `admin` address.
    pub fn begin_verification(env: Env, institution: Address) -> Result<(), RegistryError> {
        let mut record = Self::load(&env, &institution)?;
        record.admin.require_auth();
        if record.stage != OnboardingStage::Documentation {
            return Err(RegistryError::InvalidOnboardingStage);
        }

        record.stage = OnboardingStage::Verification;
        Self::store(&env, &institution, &record);

        events::VerificationStarted {
            institution,
            started_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Final onboarding stage: activates a reviewed institution as `Verified`.
    ///
    /// Refused with `OnboardingIncomplete` until the record has reached
    /// [`OnboardingStage::Verification`], so the single-step path this replaces
    /// can no longer skip documentation and review. An already-activated
    /// institution stays eligible, which is what lets a suspended institution
    /// be brought back.
    ///
    /// A `Deactivated` institution is refused. Letting the admin bring it back
    /// would skip the cooldown; the way back is [`Self::register`].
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
# client.submit_documentation(&school, &String::from_str(&env, "sha256:kyb-pack"));
# client.begin_verification(&school);
client.verify(&school);
assert!(client.is_verified(&school));
```
"#
    )]
    pub fn verify(env: Env, institution: Address) -> Result<(), RegistryError> {
        // INVARIANT[INV-REG-005]: only the registry admin promotes a record.
        Self::require_admin(&env)?;
        let mut record = Self::load(&env, &institution)?;
        // INVARIANT[INV-REG-002]: Pending | Suspended -> Verified; verifying an
        // already verified record is rejected.
        if matches!(
            record.status,
            InstitutionStatus::Verified | InstitutionStatus::Deactivated
        ) {
            return Err(RegistryError::InvalidStatus);
        }
        if !matches!(
            record.stage,
            OnboardingStage::Verification | OnboardingStage::Activated
        ) {
            return Err(RegistryError::OnboardingIncomplete);
        }
        record.status = InstitutionStatus::Verified;
        record.stage = OnboardingStage::Activated;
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
# client.submit_documentation(&school, &String::from_str(&env, "sha256:kyb-pack"));
# client.begin_verification(&school);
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
        // INVARIANT[INV-REG-005]: only the registry admin suspends a record.
        Self::require_admin(&env)?;
        let mut record = Self::load(&env, &institution)?;
        // INVARIANT[INV-REG-002]: Verified -> Suspended is the only inbound edge.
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

    /// Withdraws the institution's own registration and starts a cooldown
    /// during which the address cannot register again.
    ///
    /// Allowed from `Pending` (withdrawing an application) or `Verified`
    /// (leaving the protocol). Refused from `Suspended` with `InvalidStatus`,
    /// because the admin's suspension must not be shed by deactivating and
    /// re-registering, and from `Deactivated`, so a running cooldown cannot be
    /// restarted.
    ///
    /// The effect on the escrow is the same as suspension: `is_verified` turns
    /// false, so no new grant can name the institution, and `payout_of` traps,
    /// so no term can be released to it. Sponsors with grants in flight can
    /// still dispute an attested term inside its window and have it refunded,
    /// or cancel a grant whose current term is unattested.
    ///
    /// The cooldown end is fixed now from the configured [`Self::cooldown`].
    ///
    /// Authorises: the institution's own `admin` address.
    pub fn deactivate(env: Env, institution: Address) -> Result<u64, RegistryError> {
        let mut record = Self::load(&env, &institution)?;
        record.admin.require_auth();
        if !matches!(
            record.status,
            InstitutionStatus::Pending | InstitutionStatus::Verified
        ) {
            return Err(RegistryError::InvalidStatus);
        }

        let now = env.ledger().timestamp();
        let reopens = now.saturating_add(Self::cooldown(env.clone()));
        record.status = InstitutionStatus::Deactivated;
        Self::store(&env, &institution, &record);

        let gate = DataKey::ReregisterAfter(institution.clone());
        env.storage().persistent().set(&gate, &reopens);
        env.storage()
            .persistent()
            .extend_ttl(&gate, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);

        events::InstitutionDeactivated {
            institution,
            deactivated_at: now,
            reregister_after: reopens,
        }
        .publish(&env);
        Ok(reopens)
    }

    /// The cooldown, in seconds, applied to a deactivation from now on.
    pub fn cooldown(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::Cooldown)
            .unwrap_or(DEFAULT_COOLDOWN)
    }

    /// Sets the cooldown, in seconds, applied to future deactivations.
    /// Must be between 1 and [`MAX_COOLDOWN`] (`InvalidCooldown` otherwise).
    /// Cooldowns already running are not affected.
    ///
    /// Authorises: registry admin.
    pub fn set_cooldown(env: Env, seconds: u64) -> Result<(), RegistryError> {
        let admin = Self::require_admin(&env)?;
        if seconds == 0 || seconds > MAX_COOLDOWN {
            return Err(RegistryError::InvalidCooldown);
        }
        let old = Self::cooldown(env.clone());
        env.storage().instance().set(&DataKey::Cooldown, &seconds);
        Self::bump_instance(&env);

        events::CooldownUpdated {
            admin,
            old_cooldown: old,
            new_cooldown: seconds,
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
    /// Authorises: the institution's operator (the record's `admin` address).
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
# client.submit_documentation(&school, &String::from_str(&env, "sha256:kyb-pack"));
# client.begin_verification(&school);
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
        // INVARIANT[INV-REG-005]: only the institution's own admin may redirect its
        // tuition payments.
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
    /// Authorises: the institution's operator (the record's `admin` address).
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

    /// Invites `new_operator` to take over managing this institution's
    /// record.
    ///
    /// The operator is the key that manages the record — payout and contact
    /// changes here, term attestation in the escrow — and is distinct from
    /// the payout address, which rotation never touches. It starts as the
    /// registering address, so existing records keep working unchanged.
    ///
    /// The role does not move here. It moves when `new_operator` calls
    /// [`InstitutionRegistry::accept_operator`], which proves the address is
    /// controlled by someone who can sign for it. Until then the current
    /// operator keeps every power it had, so a mistyped address costs a
    /// second call rather than control of the record. Proposing again
    /// overwrites any outstanding invitation; proposing the current
    /// operator is a no-op and emits no event.
    ///
    /// Authorises: the institution's current operator.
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
let next_operator = Address::generate(&env);
client.propose_operator(&school, &next_operator);
assert_eq!(client.pending_operator(&school), Some(next_operator));
assert_eq!(client.operator_of(&school), school); // not moved yet
```
"#
    )]
    pub fn propose_operator(
        env: Env,
        institution: Address,
        new_operator: Address,
    ) -> Result<(), RegistryError> {
        let record = Self::load(&env, &institution)?;
        record.admin.require_auth();
        if record.admin == new_operator {
            return Ok(());
        }
        let key = DataKey::PendingOperator(institution.clone());
        env.storage().persistent().set(&key, &new_operator);
        env.storage()
            .persistent()
            .extend_ttl(&key, ENTRY_TTL_THRESHOLD, ENTRY_TTL_EXTEND);
        Self::bump_instance(&env);

        events::OperatorProposed {
            institution,
            current_operator: record.admin,
            pending_operator: new_operator,
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraws an outstanding operator handover.
    ///
    /// Authorises: the institution's current operator.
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
# let next_operator = Address::generate(&env);
# client.propose_operator(&school, &next_operator);
client.cancel_operator_proposal(&school);
assert_eq!(client.pending_operator(&school), None);
```
"#
    )]
    pub fn cancel_operator_proposal(env: Env, institution: Address) -> Result<(), RegistryError> {
        let record = Self::load(&env, &institution)?;
        record.admin.require_auth();
        let pending = Self::pending_operator_or_err(&env, &institution)?;
        env.storage()
            .persistent()
            .remove(&DataKey::PendingOperator(institution.clone()));
        Self::bump_instance(&env);

        events::OperatorProposalCancelled {
            institution,
            current_operator: record.admin,
            cancelled_operator: pending,
        }
        .publish(&env);
        Ok(())
    }

    /// Completes an operator handover started by
    /// [`InstitutionRegistry::propose_operator`]. The payout address is not
    /// changed: where funds land and who manages the record stay separate.
    ///
    /// Authorises: the proposed operator.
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
# let next_operator = Address::generate(&env);
# client.propose_operator(&school, &next_operator);
client.accept_operator(&school);
assert_eq!(client.operator_of(&school), next_operator);
assert_eq!(client.get_institution(&school).payout, payout);
```
"#
    )]
    pub fn accept_operator(env: Env, institution: Address) -> Result<(), RegistryError> {
        let mut record = Self::load(&env, &institution)?;
        let pending = Self::pending_operator_or_err(&env, &institution)?;
        pending.require_auth();

        let old_operator = record.admin;
        record.admin = pending.clone();
        Self::store(&env, &institution, &record);
        env.storage()
            .persistent()
            .remove(&DataKey::PendingOperator(institution.clone()));

        events::OperatorChanged {
            institution,
            old_operator,
            new_operator: pending,
        }
        .publish(&env);
        Ok(())
    }

    /// The operator key currently managing the institution's record,
    /// distinct from its payout address. The escrow authorises term
    /// attestation against this address.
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
assert_eq!(client.operator_of(&school), school);
```
"#
    )]
    pub fn operator_of(env: Env, institution: Address) -> Result<Address, RegistryError> {
        Ok(Self::load(&env, &institution)?.admin)
    }

    /// Address with an outstanding invitation to become the institution's
    /// operator, or `None` when no handover is in flight.
    pub fn pending_operator(env: Env, institution: Address) -> Option<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingOperator(institution))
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
        // INVARIANT[INV-REG-001]: proposing records intent only; Admin is unchanged
        // until the proposed address accepts.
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
        // INVARIANT[INV-REG-001]: withdrawing a handover leaves Admin untouched.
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
        // INVARIANT[INV-REG-001]: the role moves only when the proposed address
        // proves control of it, in the same call that clears PendingAdmin.
        // INVARIANT[INV-REG-005]: and only to that proposed address.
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

    /// Current position of an institution in the onboarding flow.
    ///
    /// Lets a dashboard render the onboarding checklist — application,
    /// documentation, review, activation — without reading the whole record,
    /// and lets the admin find records waiting for review.
    pub fn onboarding_stage(
        env: Env,
        institution: Address,
    ) -> Result<OnboardingStage, RegistryError> {
        Ok(Self::load(&env, &institution)?.stage)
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
# client.submit_documentation(&school, &String::from_str(&env, "sha256:kyb-pack"));
# client.begin_verification(&school);
# client.verify(&school);
assert_eq!(client.payout_of(&school), payout);
```
"#
    )]
    pub fn payout_of(env: Env, institution: Address) -> Result<Address, RegistryError> {
        let record = Self::load(&env, &institution)?;
        // INVARIANT[INV-REG-003]: a suspended or unknown institution resolves no
        // payout address, which is what blocks the escrow from paying it.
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
# client.submit_documentation(&school, &String::from_str(&env, "sha256:kyb-pack"));
# client.begin_verification(&school);
client.verify(&school);
assert!(client.is_verified(&school));
```
"#
    )]
    pub fn is_verified(env: Env, institution: Address) -> bool {
        // INVARIANT[INV-REG-003]: true exactly when the record exists and is
        // Verified; unknown addresses are false, not an error.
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
        // INVARIANT[INV-REG-004]: the page walks the append-only position index, so
        // it cannot return an address that never registered or repeat one.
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

    /// Proposes replacing this contract's code. Starts the upgrade timelock:
    /// the proposal cannot be applied for [`UPGRADE_TIMELOCK_SECS`], so sponsors
    /// can inspect [`Self::pending_upgrade`] and withdraw if they object. A new
    /// proposal replaces an earlier one and restarts the clock.
    ///
    /// Authorises: the contract admin.
    pub fn propose_upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        let executable_after = env.ledger().timestamp() + UPGRADE_TIMELOCK_SECS;
        env.storage().instance().set(
            &DataKey::PendingUpgrade,
            &PendingUpgrade {
                wasm_hash: new_wasm_hash.clone(),
                executable_after,
            },
        );
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND);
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
    pub fn cancel_upgrade(env: Env) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        let pending: PendingUpgrade = env
            .storage()
            .instance()
            .get(&DataKey::PendingUpgrade)
            .ok_or(RegistryError::NoPendingUpgrade)?;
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
    pub fn apply_upgrade(env: Env) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        let pending: PendingUpgrade = env
            .storage()
            .instance()
            .get(&DataKey::PendingUpgrade)
            .ok_or(RegistryError::NoPendingUpgrade)?;
        if env.ledger().timestamp() < pending.executable_after {
            return Err(RegistryError::UpgradeTimelockActive);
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

    // ----- reputation -------------------------------------------------

    /// Names the tuition escrow allowed to report attestation outcomes.
    ///
    /// The registry stores reputation, but only the escrow witnesses the
    /// events it is derived from, so exactly one address may report them.
    /// Calling again rotates the reporter, which is how an escrow upgrade
    /// deployed at a new address keeps reporting.
    ///
    /// Emits [`events::EscrowSet`].
    ///
    /// Authorises: registry admin.
    pub fn set_escrow(env: Env, escrow: Address) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Escrow, &escrow);
        Self::bump_instance(&env);

        events::EscrowSet {
            escrow: escrow.clone(),
        }
        .publish(&env);
        Ok(())
    }

    /// The escrow currently allowed to report outcomes, or `None` before the
    /// admin has named one.
    pub fn escrow(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::Escrow)
    }

    /// An institution's reputation record.
    ///
    /// A registered institution that has no history yet reads as a zeroed
    /// record with `score == 0`: unknown, not disreputable. An address that
    /// was never registered is `InstitutionNotFound`, so a caller cannot
    /// mistake "no such institution" for "no history".
    pub fn reputation(
        env: Env,
        institution: Address,
    ) -> Result<InstitutionReputation, RegistryError> {
        Self::load(&env, &institution)?;
        Ok(load_reputation(&env, &institution))
    }

    /// Records one attested term. `timely` is the escrow's judgement of
    /// whether the attestation arrived inside the timeliness window.
    ///
    /// Emits [`events::ReputationUpdated`].
    ///
    /// Authorises: the configured escrow.
    pub fn record_attestation(
        env: Env,
        institution: Address,
        timely: bool,
    ) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::Attested { timely })
    }

    /// Records that a sponsor disputed a term.
    ///
    /// Emits [`events::ReputationUpdated`].
    ///
    /// Authorises: the configured escrow.
    pub fn record_dispute(env: Env, institution: Address) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::Disputed)
    }

    /// Records that a dispute was resolved against the institution and the
    /// term refunded, which costs more than a merely contested term.
    ///
    /// Emits [`events::ReputationUpdated`].
    ///
    /// Authorises: the configured escrow.
    pub fn record_dispute_refunded(env: Env, institution: Address) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::DisputeRefunded)
    }

    /// Records that a grant naming this institution settled every term.
    ///
    /// Emits [`events::ReputationUpdated`].
    ///
    /// Authorises: the configured escrow.
    pub fn record_grant_completed(env: Env, institution: Address) -> Result<(), RegistryError> {
        record(&env, &institution, Outcome::GrantCompleted)
    }

    // ----- internal helpers -------------------------------------------------

    fn require_init(env: &Env) -> Result<(), RegistryError> {
        if env.storage().instance().has(&DataKey::Admin) {
            Ok(())
        } else {
            Err(RegistryError::NotInitialized)
        }
    }

    /// INVARIANT[INV-REG-005]: every admin-gated call authorises the stored
    /// Admin address; PendingAdmin never carries authority.
    fn require_admin(env: &Env) -> Result<Address, RegistryError> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(RegistryError::NotInitialized)?;
        admin.require_auth();
        Ok(admin)
    }

    fn pending_operator_or_err(env: &Env, institution: &Address) -> Result<Address, RegistryError> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingOperator(institution.clone()))
            .ok_or(RegistryError::NoPendingOperator)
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
