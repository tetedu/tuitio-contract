use soroban_sdk::{contracttype, Address, String, Vec};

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
    /// Sponsor objected inside the window; awaiting resolution.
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
    /// Legacy single-admin address, retained for deployment compatibility.
    /// Under N-of-M governance this mirrors the first authorized signer.
    pub admin: Address,
    /// `institution-registry` contract consulted for payee legitimacy.
    pub registry: Address,
    /// Default seconds a sponsor has to dispute after an attestation.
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
}

/// Per-grant terms added after the original grant layout was deployed.
///
/// Keeping these out of [`Grant`] means existing grant records continue to
/// decode. Missing records fall back to the protocol defaults.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantSettings {
    /// Seconds a sponsor has to dispute an attestation on this grant.
    pub dispute_window: u64,
    /// Unix timestamp after which no new term may be attested; 0 means none.
    pub expires_at: u64,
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

/// Escalation stage of a disputed term.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub enum DisputeTier {
    /// Automatic, time-based resolution.
    Tier1 = 0,
    /// Designated mediator resolution.
    Tier2 = 1,
    /// N-of-M admin multi-signature resolution.
    Tier3 = 2,
}

/// On-chain dispute state for one term.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dispute {
    pub tier: DisputeTier,
    pub opened_at: u64,
    /// Deadline of the current tier. Semantics depend on `tier`.
    pub deadline: u64,
    /// Mediator assigned when the dispute entered tier 2.
    pub mediator: Option<Address>,
    pub escalated_at: u64,
    pub resolved: bool,
}

/// Timeouts and automatic-resolution rules for the three dispute tiers.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeTierConfig {
    /// Seconds after a dispute opens before tier 1 may auto-resolve.
    pub tier1_timeout: u64,
    /// Seconds a mediator has to resolve after entering tier 2.
    pub tier2_timeout: u64,
    /// Seconds the multi-signature authority has to resolve after tier 3.
    pub tier3_timeout: u64,
    /// Outcome of a tier-1 automatic resolution: true releases, false refunds.
    pub tier1_outcome_release: bool,
    /// Largest term amount tier 1 may resolve without human review.
    pub tier1_max_auto_amount: i128,
    /// Designated tier-2 mediator, if one is configured.
    pub mediator: Option<Address>,
}

/// On-chain N-of-M authorization state.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MultiSigConfig {
    pub signers: Vec<Address>,
    pub threshold: u32,
    /// Bumped whenever the signer set or threshold changes. Proposals are
    /// bound to the epoch in which they were created.
    pub epoch: u32,
    /// Seconds a proposal stays executable after creation.
    pub proposal_ttl: u64,
}

/// A privileged operation executed through the multi-signature authority.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Operation {
    /// (grant_id, term_index, release)
    ResolveDispute(u64, u32, bool),
    Pause,
    Unpause,
    AddSigner(Address),
    RemoveSigner(Address),
    SetThreshold(u32),
    SetMediator(Option<Address>),
    SetDisputeTiers(DisputeTierConfig),
}

/// A pending multi-signature proposal.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MultiSigProposal {
    pub id: u64,
    pub operation: Operation,
    pub proposer: Address,
    pub approvals: Vec<Address>,
    pub created_at: u64,
    pub deadline: u64,
    pub epoch: u32,
    pub executed: bool,
    pub cancelled: bool,
}

/// A mutual-consent grant amendment.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Amendment {
    pub id: u64,
    pub grant_id: u64,
    pub proposer: Address,
    pub old_term_amount: i128,
    pub new_term_amount: i128,
    pub old_terms_total: u32,
    pub new_terms_total: u32,
    pub old_dispute_window: u64,
    pub new_dispute_window: u64,
    pub old_expires_at: u64,
    pub new_expires_at: u64,
    pub sponsor_approved: bool,
    pub institution_approved: bool,
    pub created_at: u64,
    pub deadline: u64,
    pub executed: bool,
    pub cancelled: bool,
    pub superseded: bool,
}

/// Aggregate escrow statistics maintained with every lifecycle transition.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Analytics {
    /// Sum of `term_amount * (terms_total - next_term)` over active grants.
    pub total_locked: i128,
    /// Cumulative value released to institutions.
    pub total_released: i128,
    /// Cumulative value refunded to sponsors.
    pub total_refunded: i128,
    /// Number of grants currently `Active`.
    pub active_grants: u32,
    /// Number of terms released, used to average time-to-release.
    pub released_terms: u64,
    /// Sum of `released_at - attested_at` over released terms, in seconds.
    pub release_time_sum: u64,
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
    /// Per-grant dispute window and deadline.
    GrantSettings(u64),
    /// Dispute state for a (grant id, term index).
    Dispute(u64, u32),
    /// Timeout and automatic-resolution configuration.
    DisputeTierConfig,
    /// N-of-M signer set and threshold.
    MultiSigConfig,
    /// Multi-signature proposal by id.
    Proposal(u64),
    NextProposalId,
    /// Circuit breaker state.
    Paused,
    /// Amendment by id.
    Amendment(u64),
    /// Id of the open amendment for a grant, if any.
    ActiveAmendment(u64),
    NextAmendmentId,
    /// Aggregate escrow statistics.
    Analytics,
}

/// Maximum accepted length for an evidence hash, in bytes.
pub const MAX_EVIDENCE_HASH_LEN: u32 = 256;
/// Largest authorized signer set the contract accepts.
pub const MAX_SIGNERS: u32 = 20;
/// Default seconds a multi-signature proposal stays executable.
pub const DEFAULT_PROPOSAL_TTL: u64 = 7 * 24 * 60 * 60;
/// Seconds an amendment proposal stays executable.
pub const AMENDMENT_TTL: u64 = 30 * 24 * 60 * 60;
