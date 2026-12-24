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
    /// Number of funded terms. The sponsor can raise this with `extend_grant`,
    /// which pulls `term_amount × additional_terms` into escrow, so the grant
    /// stays fully collateralised.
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

/// Why a `sweep` entry was left unsettled.
///
/// Emitted with [`crate::events::SweepSkipped`] so a keeper can tell a term
/// that is simply not due yet from one the contract could not pay.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SkipReason {
    /// No grant exists under that id.
    UnknownGrant = 0,
    /// The grant is already cancelled or completed.
    GrantNotActive = 1,
    /// The grant has no unsettled term left to inspect.
    NoDueTerm = 2,
    /// The current term is not attested, or is disputed and awaiting the admin.
    NotAttested = 3,
    /// The dispute window on the current term is still open.
    WindowOpen = 4,
    /// The registry refused a payout address, e.g. the institution was
    /// suspended or deregistered after attesting.
    InstitutionUnavailable = 5,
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
}

/// Maximum accepted length for an evidence hash, in bytes.
pub const MAX_EVIDENCE_HASH_LEN: u32 = 256;
