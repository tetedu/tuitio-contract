use soroban_sdk::{contracttype, Address, String};

/// Lifecycle of a registered institution.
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
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Registry administrator address.
    Admin,
    /// Address invited to take over administration, pending its acceptance.
    PendingAdmin,
    /// Institution record, keyed by the institution's controlling address.
    Institution(Address),
    /// Monotonic count of registered institutions.
    Count,
    /// Institution address by registration position, so the registry can be
    /// walked without loading every record.
    InstitutionAt(u32),
    /// Seconds a deactivated institution must wait before registering again.
    /// Absent until the admin sets it; [`DEFAULT_COOLDOWN`] applies until then.
    Cooldown,
    /// Earliest ledger timestamp at which a deactivated institution may
    /// register again. Fixed when it deactivates, so a later change to
    /// `Cooldown` never shortens or extends a cooldown that is already running.
    ReregisterAfter(Address),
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
