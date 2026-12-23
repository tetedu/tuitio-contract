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

pub use errors::RegistryError;
pub use types::{DataKey, Institution, InstitutionStatus, COUNTRY_LEN, MAX_NAME_LEN, MAX_PAGE};

use soroban_sdk::{contract, contractimpl, Address, Env, String, Vec};

/// Ledgers produced in roughly one day at ~5s close time.
const DAY_IN_LEDGERS: u32 = 17_280;
/// Extend the instance TTL when it drops below 30 days.
const INSTANCE_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
/// Extend the instance TTL out to 60 days.
const INSTANCE_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 60;
/// Institution records are long-lived; keep them further out than the instance.
const ENTRY_TTL_THRESHOLD: u32 = DAY_IN_LEDGERS * 30;
const ENTRY_TTL_EXTEND: u32 = DAY_IN_LEDGERS * 90;

#[contract]
pub struct InstitutionRegistry;

#[contractimpl]
impl InstitutionRegistry {
    /// Sets the registry administrator. Callable once.
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// let admin = Address::generate(&env);
    /// client.initialize(&admin);
    /// assert_eq!(client.admin(), admin);
    /// ```
    pub fn initialize(env: Env, admin: Address) -> Result<(), RegistryError> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(RegistryError::AlreadyInitialized);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Count, &0u32);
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
    /// Authorises: `caller`.
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// let school = Address::generate(&env);
    /// let payout = Address::generate(&env);
    /// client.register(
    ///     &school,
    ///     &payout,
    ///     &String::from_str(&env, "Kigali Technical College"),
    ///     &String::from_str(&env, "RW"),
    /// );
    /// assert_eq!(client.count(), 1);
    /// assert!(!client.is_verified(&school)); // starts Pending
    /// ```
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// client.verify(&school);
    /// assert!(client.is_verified(&school));
    /// ```
    pub fn verify(env: Env, institution: Address) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        let mut record = Self::load(&env, &institution)?;
        if record.status == InstitutionStatus::Verified {
            return Err(RegistryError::InvalidStatus);
        }
        record.status = InstitutionStatus::Verified;
        Self::store(&env, &institution, &record);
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// # client.verify(&school);
    /// client.suspend(&school);
    /// assert!(!client.is_verified(&school));
    /// ```
    pub fn suspend(env: Env, institution: Address) -> Result<(), RegistryError> {
        Self::require_admin(&env)?;
        let mut record = Self::load(&env, &institution)?;
        if record.status != InstitutionStatus::Verified {
            return Err(RegistryError::InvalidStatus);
        }
        record.status = InstitutionStatus::Suspended;
        Self::store(&env, &institution, &record);
        events::InstitutionSuspended {
            institution,
            suspended_at: env.ledger().timestamp(),
        }
        .publish(&env);
        Ok(())
    }

    /// Rotates the address that receives tuition transfers.
    ///
    /// Authorises: the institution's own `admin` address.
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// # client.verify(&school);
    /// let new_payout = Address::generate(&env);
    /// client.update_payout(&school, &new_payout);
    /// assert_eq!(client.payout_of(&school), new_payout);
    /// ```
    pub fn update_payout(
        env: Env,
        institution: Address,
        new_payout: Address,
    ) -> Result<(), RegistryError> {
        let mut record = Self::load(&env, &institution)?;
        record.admin.require_auth();
        let old = record.payout.clone();
        record.payout = new_payout.clone();
        Self::store(&env, &institution, &record);
        events::PayoutUpdated {
            institution,
            old_payout: old,
            new_payout,
        }
        .publish(&env);
        Ok(())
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// let next = Address::generate(&env);
    /// client.propose_admin(&next);
    /// assert_eq!(client.pending_admin(), Some(next));
    /// ```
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let next = Address::generate(&env);
    /// # client.propose_admin(&next);
    /// client.cancel_admin_proposal();
    /// assert_eq!(client.pending_admin(), None);
    /// ```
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let next = Address::generate(&env);
    /// # client.propose_admin(&next);
    /// client.accept_admin();
    /// assert_eq!(client.admin(), next);
    /// ```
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// let record = client.get_institution(&school);
    /// assert_eq!(record.payout, payout);
    /// ```
    pub fn get_institution(env: Env, institution: Address) -> Result<Institution, RegistryError> {
        Self::load(&env, &institution)
    }

    /// Returns the payout address, but only for a `Verified` institution.
    /// The escrow uses this so a suspended school cannot be paid.
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// # client.verify(&school);
    /// assert_eq!(client.payout_of(&school), payout);
    /// ```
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// assert!(!client.is_verified(&school));
    /// client.verify(&school);
    /// assert!(client.is_verified(&school));
    /// ```
    pub fn is_verified(env: Env, institution: Address) -> bool {
        match Self::load(&env, &institution) {
            Ok(record) => record.status == InstitutionStatus::Verified,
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// assert_eq!(client.list(&0, &10).len(), 1);
    /// ```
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
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// # let school = Address::generate(&env);
    /// # let payout = Address::generate(&env);
    /// # client.register(&school, &payout, &String::from_str(&env, "Kigali Technical College"), &String::from_str(&env, "RW"));
    /// assert_eq!(client.count(), 1);
    /// ```
    pub fn count(env: Env) -> u32 {
        env.storage().instance().get(&DataKey::Count).unwrap_or(0)
    }

    /// Current registry administrator.
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// assert_eq!(client.admin(), admin);
    /// ```
    pub fn admin(env: Env) -> Result<Address, RegistryError> {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(RegistryError::NotInitialized)
    }

    /// Address with an outstanding invitation to take over administration,
    /// or `None` when no handover is in flight.
    ///
    /// # Example
    ///
    /// ```
    /// # use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
    /// # use soroban_sdk::{testutils::Address as _, Address, Env, String};
    /// # let env = Env::default();
    /// # env.mock_all_auths();
    /// # let id = env.register(InstitutionRegistry, ());
    /// # let client = InstitutionRegistryClient::new(&env, &id);
    /// # let admin = Address::generate(&env);
    /// # client.initialize(&admin);
    /// assert_eq!(client.pending_admin(), None);
    /// ```
    pub fn pending_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::PendingAdmin)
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
