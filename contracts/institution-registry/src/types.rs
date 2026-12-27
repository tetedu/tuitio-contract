use soroban_sdk::{contracttype, Address, String};

/// Lifecycle of a registered institution.
///
/// `Pending` institutions cannot receive tuition disbursements. Only the
/// registry admin can move an institution to `Verified`, and only a
/// `Verified` institution passes `is_verified`.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InstitutionStatus {
    Pending = 0,
    Verified = 1,
    Suspended = 2,
}

/// Position of an institution in the onboarding flow.
///
/// Registration is not one step but four, mirroring how a real KYB review
/// runs: an application is submitted, the institution supplies its
/// documentation, the admin opens the review, and only then is the record
/// activated. Every step is its own call so each one can be audited, and the
/// current position is readable with
/// [`crate::InstitutionRegistry::onboarding_stage`].
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OnboardingStage {
    /// Application submitted by `register`; no documentation yet.
    Application = 0,
    /// Documentation hash supplied; waiting for the admin to pick it up.
    Documentation = 1,
    /// Admin opened the review; activation is the only step left.
    Verification = 2,
    /// Activated and able to receive tuition.
    Activated = 3,
}

/// A school, university, or training provider eligible to receive tuition.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Institution {
    /// Address controlling this record. Authorises payout changes.
    pub admin: Address,
    /// Address that actually receives tuition transfers.
    pub payout: Address,
    /// Legal or trading name, for off-chain display.
    pub name: String,
    /// ISO 3166-1 alpha-2 country code, for off-chain display and filtering.
    pub country: String,
    pub status: InstitutionStatus,
    /// Ledger timestamp at registration.
    pub registered_at: u64,
    /// Optional encrypted email hash for dispute notifications.
    pub contact_hash: Option<String>,
    /// Optional communication channel identifier, such as an email address or
    /// messaging handle, used to reach the institution during a dispute.
    pub contact_channel: Option<String>,
    /// Position in the onboarding flow.
    pub stage: OnboardingStage,
    /// Document proof supplied during onboarding, such as an IPFS CID or a
    /// SHA-256 digest of the submitted KYB pack.
    pub documentation_hash: Option<String>,
}

/// Contract version reported by [`crate::InstitutionRegistry::version`].
pub const CONTRACT_VERSION: &str = "0.1.0";

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Registry administrator address.
    Admin,
    /// Semver version stored at initialization so it survives upgrades.
    Version,
    /// Address invited to take over administration, pending its acceptance.
    PendingAdmin,
    /// Institution record, keyed by the institution's controlling address.
    Institution(Address),
    /// Monotonic count of registered institutions.
    Count,
    /// Current number of institutions in `Verified` status.
    VerifiedCount,
    /// Institution address by registration position, so the registry can be
    /// walked without loading every record.
    InstitutionAt(u32),
}

/// Headline counters for the registry, returned by a single view call.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistryStats {
    /// Number of institutions ever registered, matching `count`.
    pub total_count: u32,
    /// Number of institutions currently in `Verified` status.
    pub verified_count: u32,
}

/// Maximum accepted length for the `name` field, in bytes.
pub const MAX_NAME_LEN: u32 = 128;
/// Exact accepted length for the `country` field (ISO alpha-2), in bytes.
pub const COUNTRY_LEN: u32 = 2;
/// Largest page `list` will return, to keep a call inside the ledger's
/// read budget regardless of what the caller asks for.
pub const MAX_PAGE: u32 = 100;
/// Maximum accepted length for each institution contact field, in bytes.
pub const MAX_CONTACT_LEN: u32 = 128;
/// Maximum accepted length for the onboarding documentation hash, in bytes.
pub const MAX_DOCUMENT_HASH_LEN: u32 = 128;
