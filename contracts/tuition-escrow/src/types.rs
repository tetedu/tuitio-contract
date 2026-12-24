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
    /// Predecessor grant that must be `Completed` before this grant's terms
    /// may be attested. `None` for a standalone grant.
    pub depends_on: Option<u64>,
}

/// Compact record of a finished grant, kept after its hot state is archived.
///
/// Archival drops the grant record and its per-term entries, so the fields that
/// only matter while a grant can still move — `next_term`, `created_at` and the
/// dependency link — are not carried over. What remains is the on-chain proof
/// that the grant existed and how its money settled.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchivedGrant {
    pub sponsor: Address,
    pub beneficiary: Address,
    pub institution: Address,
    pub token: Address,
    pub term_amount: i128,
    pub terms_total: u32,
    /// Always `Completed` or `Cancelled`; an active grant cannot be archived.
    pub status: GrantStatus,
    pub total_released: i128,
    pub total_refunded: i128,
    pub total_disputed: i128,
    pub archived_at: u64,
}

/// Lifetime aggregates for one sponsor, maintained as grants move.
///
/// Kept as a running total rather than recomputed from a list of grant ids so
/// the sponsor dashboard costs one read no matter how many grants a sponsor
/// has funded. `active_grants + completed_grants + cancelled_grants +
/// archived_grants` is the number of grants the sponsor ever created.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SponsorPortfolio {
    /// Principal pulled into escrow by this sponsor, across every grant.
    pub total_funded: i128,
    /// Lifetime amount paid out to institutions.
    pub total_released: i128,
    /// Lifetime amount returned to the sponsor.
    pub total_refunded: i128,
    /// Lifetime amount of terms that entered dispute.
    pub total_disputed: i128,
    pub active_grants: u32,
    pub completed_grants: u32,
    pub cancelled_grants: u32,
    /// Grants moved to cold storage; counted apart from the live buckets.
    pub archived_grants: u32,
    /// Terms sitting in dispute right now, awaiting admin resolution.
    pub pending_disputes: u32,
}

impl SponsorPortfolio {
    /// Zeroed portfolio, used for a sponsor that has not funded anything yet.
    pub fn empty() -> Self {
        Self {
            total_funded: 0,
            total_released: 0,
            total_refunded: 0,
            total_disputed: 0,
            active_grants: 0,
            completed_grants: 0,
            cancelled_grants: 0,
            archived_grants: 0,
            pending_disputes: 0,
        }
    }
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
    /// Grant record by id.
    Grant(u64),
    /// Term record by (grant id, term index).
    Term(u64, u32),
    /// Grant ids created for a beneficiary, in creation order.
    BeneficiaryGrants(Address),
    /// Compact record of an archived grant.
    ArchivedGrant(u64),
    /// Running aggregates for a sponsor.
    SponsorPortfolio(Address),
}

/// Maximum accepted length for an evidence hash, in bytes.
pub const MAX_EVIDENCE_HASH_LEN: u32 = 256;
