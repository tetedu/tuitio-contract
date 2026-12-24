use soroban_sdk::{contracttype, Address, String};

/// Lifecycle of a whole grant.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GrantStatus {
    /// Terms remain to be settled.
    Active = 0,
    /// Every term was released or refunded.
    Completed = 1,
    /// The sponsor withdrew before all terms settled; remainder refunded.
    Cancelled = 2,
}

/// Lifecycle of a single term within a grant.
///
/// Terms settle strictly in order. A term moves
/// `Pending -> Attested -> Released`, or diverts through
/// `Disputed -> Released | Refunded` when the sponsor objects.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TermStatus {
    /// Awaiting the institution's attestation.
    Pending = 0,
    /// Institution attested; the sponsor's dispute window is running.
    Attested = 1,
    /// Sponsor objected inside the window; awaiting admin resolution.
    Disputed = 2,
    /// Funds transferred to the institution's payout address.
    Released = 3,
    /// Funds returned to the sponsor.
    Refunded = 4,
}

/// Protocol configuration, set once at initialization.
#[contracttype]
#[derive(Clone, Debug)]
pub struct Config {
    /// Resolves disputes. Intentionally a distinct role from the registry admin.
    pub admin: Address,
    /// `institution-registry` contract consulted for payee legitimacy.
    pub registry: Address,
    /// Seconds a sponsor has to dispute after an attestation.
    pub dispute_window: u64,
}

/// Administrator-controlled grant creation limit.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantRateLimitConfig {
    /// Maximum successful grants each sponsor may create in one window.
    pub max_grants: u32,
    /// Window length in ledgers.
    pub window_ledgers: u32,
    /// Incremented on every configuration change to invalidate old counters.
    pub generation: u64,
}

/// The most recent grant-creation count for one sponsor.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SponsorGrantRateLimit {
    pub window_index: u32,
    pub generation: u64,
    pub count: u32,
}

/// A sponsor's commitment to fund one student at one institution.
///
/// The full amount (`term_amount * terms_total`) is transferred into the
/// contract at creation, so a grant is always fully collateralised. The
/// beneficiary never has a claim on the principal — only the institution's
/// registered payout address can receive it.
#[contracttype]
#[derive(Clone, Debug)]
pub struct Grant {
    pub sponsor: Address,
    /// The student. Recorded for attribution and off-chain display only;
    /// this address can never receive escrowed funds.
    pub beneficiary: Address,
    /// Institution address as registered in `institution-registry`.
    pub institution: Address,
    /// SEP-41 token held in escrow, normally USDC.
    pub token: Address,
    /// Amount released per term, in the token's smallest unit.
    pub term_amount: i128,
    pub terms_total: u32,
    /// Index of the next term to settle. Equals `terms_total` when done.
    pub next_term: u32,
    pub status: GrantStatus,
    pub created_at: u64,
    /// Cumulative amount paid to the institution across settled terms.
    pub total_released: i128,
    /// Cumulative amount returned to the sponsor, including cancellation refunds.
    pub total_refunded: i128,
    /// Cumulative amount of terms that entered dispute.
    pub total_disputed: i128,
}

/// Per-term settlement state.
#[contracttype]
#[derive(Clone, Debug)]
pub struct Term {
    pub status: TermStatus,
    /// Ledger timestamp of the institution's attestation, 0 if never attested.
    pub attested_at: u64,
    /// Earliest timestamp at which `release_term` may run, 0 if not attested.
    pub release_after: u64,
    /// Optional document proof submitted with the attestation, such as an
    /// IPFS CID or a SHA-256 hex digest.
    pub evidence_hash: Option<String>,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    /// Next grant id to allocate.
    NextGrantId,
    /// Admin-controlled grant creation limit.
    GrantRateLimitConfig,
    /// Most recent window's count for one grant sponsor.
    SponsorGrantRateLimit(Address),
    /// Grant record by id.
    Grant(u64),
    /// Term record by (grant id, term index).
    Term(u64, u32),
    /// Grant ids created for a beneficiary, in creation order.
    BeneficiaryGrants(Address),
}

/// Maximum accepted length for an evidence hash, in bytes.
pub const MAX_EVIDENCE_HASH_LEN: u32 = 256;
