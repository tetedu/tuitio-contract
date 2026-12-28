use soroban_sdk::{contracttype, Address, BytesN, String};

/// Lifecycle of a registered institution.
///
/// INVARIANT[INV-REG-002]: the only transitions are `Pending -> Verified`,
/// `Verified -> Suspended` and `Suspended -> Verified`; every other move is
/// rejected by the entry points.
///
/// `Pending` institutions cannot receive tuition disbursements. Only the
/// registry admin can move an institution to `Verified`, and only a
/// `Verified` institution passes `is_verified`.
///
/// `Deactivated` is the institution's own choice, not the admin's. For payment
/// purposes it acts like `Suspended`, but only the institution can enter it,
/// the admin cannot lift it, and the address can only come back by
/// registering again after its cooldown has run out.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InstitutionStatus {
    Pending = 0,
    Verified = 1,
    Suspended = 2,
    Deactivated = 3,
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
    /// Operator key managing this record, distinct from `payout`. Authorises
    /// payout and contact changes and, through the escrow, term attestation.
    /// Starts as the registering address and rotates through the two-step
    /// `propose_operator` / `accept_operator` handover. The field keeps its
    /// original name so records stored before operator rotation existed
    /// still decode.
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
    /// Cooldown, in seconds, applied to a deactivation.
    Cooldown,
    /// Timestamp from which a deactivated institution may register again.
    ReregisterAfter(Address),
    /// Current number of institutions in `Verified` status.
    VerifiedCount,
    /// Institution address by registration position, so the registry can be
    /// walked without loading every record.
    InstitutionAt(u32),
    /// Upgrade proposed by the admin and awaiting its timelock.
    PendingUpgrade,
    /// Address invited to become an institution's operator, pending its
    /// acceptance. Keyed by institution so handovers are independent.
    PendingOperator(Address),
    /// The tuition escrow allowed to report attestation outcomes.
    Escrow,
    /// Reputation record, keyed by the institution's controlling address.
    Reputation(Address),
}

/// An institution's on-chain track record, with the score derived from it.
///
/// The counters are the authoritative history: the escrow reports each
/// attestation, dispute, dispute outcome and completed grant as it happens, and
/// the registry recomputes `score` from them on every update. Storing the
/// inputs alongside the score means a consumer can audit or re-derive it, and a
/// policy change can be applied by re-reporting rather than by trusting a
/// caller-supplied number.
///
/// A record with `attestations == 0` means "no history", not "bad history".
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstitutionReputation {
    /// 0–1000, see [`MAX_REPUTATION_SCORE`]. 0 when there is no history yet.
    pub score: u32,
    /// Terms attested across every grant naming this institution.
    pub attestations: u32,
    /// Attestations that arrived inside the timeliness window.
    pub timely_attestations: u32,
    /// Terms a sponsor disputed.
    pub disputes: u32,
    /// Disputes the escrow admin resolved against the institution.
    pub disputes_refunded: u32,
    /// Grants that settled every term.
    pub completed_grants: u32,
    /// Ledger timestamp of the last update.
    pub updated_at: u64,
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

/// An upgrade the admin has proposed but not yet applied. It cannot apply
/// before `executable_after`, which gives sponsors time to withdraw.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingUpgrade {
    pub wasm_hash: BytesN<32>,
    /// Earliest ledger timestamp at which `apply_upgrade` may run.
    pub executable_after: u64,
}
/// Highest reputation score the model can produce.
pub const MAX_REPUTATION_SCORE: u32 = 1000;
/// Maximum accepted length for the onboarding documentation hash, in bytes.
pub const MAX_DOCUMENT_HASH_LEN: u32 = 128;
