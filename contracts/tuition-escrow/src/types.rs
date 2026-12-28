use soroban_sdk::{contracttype, Address, BytesN, String, Vec};

/// Lifecycle of a whole grant.
///
/// INVARIANT[INV-ESC-011]: `Completed` and `Cancelled` are terminal.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GrantStatus {
    /// Terms remain to be settled.
    Active = 0,
    /// Every term was released or refunded.
    Completed = 1,
    /// The sponsor withdrew before all terms settled; remainder refunded.
    Cancelled = 2,
    /// Admin recovered remaining funds after the emergency timelock elapsed.
    Recovered = 3,
}

/// Lifecycle of a single term within a grant.
///
/// Terms settle strictly in order. A term moves
/// `Pending -> Attested -> Released`, or diverts through
/// `Disputed -> Released | Refunded` when the sponsor objects.
///
/// INVARIANT[INV-ESC-003]: these are the only transitions, and `Released` and
/// `Refunded` are final.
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
    /// Default seconds a sponsor has to dispute after an attestation, used when
    /// a grant does not specify a custom window.
    pub dispute_window: u64,
    /// Maximum number of grants processed by a single batched call.
    pub max_batch_size: u32,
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
/// contract at creation, so a grant is always fully collateralised.
/// INVARIANT[INV-ESC-001]: the contract's balance therefore covers every
/// outstanding term of every active grant. The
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
    ///
    /// Derived from the term records by `get_grant` and `total_released`
    /// rather than written on every settlement.
    pub total_released: i128,
    /// Cumulative amount returned to the sponsor, including cancellation refunds.
    ///
    /// Derived from the term records and grant status by `get_grant` and
    /// `total_refunded` rather than written on every settlement.
    pub total_refunded: i128,
    /// Cumulative amount of terms that entered dispute.
    ///
    /// Stored on dispute because a resolved term no longer records that it was
    /// once disputed.
    pub total_disputed: i128,
    /// Effective seconds a sponsor has to dispute an attestation for this
    /// grant — either the per-grant override passed at creation or the
    /// contract-wide default from [`Config`].
    pub dispute_window: u64,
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
/// recovered_grants + archived_grants` is the number of grants the sponsor
/// ever created.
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
    /// Grants terminated by an admin emergency recovery. Counted apart from
    /// `cancelled_grants` because the remainder went to a recovery recipient
    /// rather than back to the sponsor.
    pub recovered_grants: u32,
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
            recovered_grants: 0,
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
    /// Earliest timestamp at which `release_term` may run. For an attested
    /// term this is the end of the dispute window. For a scheduled term it is
    /// the term's unlock time. 0 for an unattested term of an attested grant.
    pub release_after: u64,
    /// Optional document proof submitted with the attestation, such as an
    /// IPFS CID or a SHA-256 hex digest.
    pub evidence_hash: Option<String>,
}

/// Counts of a grant's terms grouped by [`TermStatus`].
///
/// Returned by `term_counts` so a client can render progress without pulling
/// the full per-term timeline. The five fields always sum to `grant.terms_total`.
#[contracttype]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TermCounts {
    pub pending: u32,
    pub attested: u32,
    pub disputed: u32,
    pub released: u32,
    pub refunded: u32,
}

/// Contract version reported by [`crate::TuitionEscrow::version`].
pub const CONTRACT_VERSION: &str = "0.1.0";

/// Per-grant settings added after the original grant layout was deployed.
///
/// The grant's dispute window lives on [`Grant`]. This record only carries the
/// optional expiry timestamp, so existing grant records keep decoding.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantSettings {
    /// Unix timestamp after which no new term may be attested; 0 means none.
    pub expires_at: u64,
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

impl Analytics {
    pub const fn empty() -> Self {
        Self {
            total_locked: 0,
            total_released: 0,
            total_refunded: 0,
            active_grants: 0,
            released_terms: 0,
            release_time_sum: 0,
        }
    }
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    /// Admin proposed by `propose_admin`, awaiting `accept_admin`.
    PendingAdmin,
    /// Semver version stored at initialization so it survives upgrades.
    Version,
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
    /// Packed 3-bit [`TermStatus`] values for every term of a grant.
    TermStates(u64),
    /// Attested-term metadata for a grant, indexed by term index.
    TermRecords(u64),
    /// Set while a token-transfer entrypoint is executing.
    ReentrancyGuard,
    /// Optional third-party attester nominated by an institution.
    Attester(Address),
    /// Per-term unlock timestamps of a scheduled grant.
    Schedule(u64),
    /// Pending admin emergency recovery for a grant, holding the recipient
    /// and the timestamp after which it may be executed.
    Recovery(u64),
    /// Grant ids created for a beneficiary, in creation order.
    BeneficiaryGrants(Address),
    /// Compact record of an archived grant.
    ArchivedGrant(u64),
    /// Running aggregates for a sponsor.
    SponsorPortfolio(Address),
    /// (token, amount) of one term in a multi-token grant.
    TermAsset(u64, u32),
    /// Set for a grant created with per-term tokens. Its absence means every
    /// term pays the grant's own token and amount, which lets a reader price
    /// the whole grant without opening each term.
    MultiToken(u64),
    /// Amount already claimed from a term by partial release.
    Claimed(u64, u32),
    NextTemplateId,
    /// (term_amount, terms_total) by template id.
    Template(u64),
    /// Upgrade proposed by the admin and awaiting its timelock.
    PendingUpgrade,
    /// Monotonic count of grants created by a sponsor.
    SponsorGrantCount(Address),
    /// Grant id by (sponsor, creation position), so a sponsor's grants can be
    /// walked on-chain without loading every grant in the contract.
    SponsorGrantAt(Address, u32),
    /// Optional expiry timestamp for a grant.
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
    /// True when the token address is on the admin-managed allowlist.
    AllowedToken(Address),
    /// Grant ids created by a sponsor, in creation order.
    SponsorGrants(Address),
    /// Grant ids naming an institution, in creation order.
    InstitutionGrants(Address),
}

/// An upgrade the admin has proposed but not yet applied. It cannot apply
/// before `executable_after`, which gives sponsors time to withdraw.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingUpgrade {
    pub wasm_hash: BytesN<32>,
    /// Earliest ledger timestamp at which `apply_upgrade` may run.
    pub executable_after: u64,
}

/// Why `sweep` declined one grant, reported on the `sweep_skipped` event so a
/// batch caller can tell a transient refusal from a permanent one.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipReason {
    /// No grant exists under that id.
    UnknownGrant,
    /// The grant is no longer active.
    GrantNotActive,
    /// The grant has no term ready to settle.
    NoDueTerm,
    /// The current term's dispute window has not closed yet.
    WindowOpen,
    /// The registry will not pay the institution right now.
    InstitutionUnavailable,
    /// The current term has not been attested.
    NotAttested,
}

/// Metadata for a term that has left `Pending`.
///
/// Statuses live in the packed bitmap under [`DataKey::TermStates`]. This
/// record holds only the timestamps and optional proof hash, so a grant needs
/// one metadata entry instead of one full record per term.
#[contracttype]
#[derive(Clone, Debug)]
pub struct TermRecord {
    pub attested_at: u64,
    pub release_after: u64,
    pub evidence_hash: Option<String>,
}

/// Maximum accepted length for an evidence hash, in bytes.
pub const MAX_EVIDENCE_HASH_LEN: u32 = 256;

/// Largest page returned by paginated index views, to keep a call inside the
/// ledger's read budget regardless of what the caller asks for.
///
/// Mainnet allows 400 ledger entries in a transaction's footprint. A page of
/// 100 would spend a quarter of that on one read and leave little room for the
/// rest of the transaction, so the cap is half that.
pub const MAX_PAGE: u32 = 50;

/// Largest authorized signer set the contract accepts.
pub const MAX_SIGNERS: u32 = 20;
/// Default seconds a multi-signature proposal stays executable.
pub const DEFAULT_PROPOSAL_TTL: u64 = 7 * 24 * 60 * 60;
/// Seconds an amendment proposal stays executable.
pub const AMENDMENT_TTL: u64 = 30 * 24 * 60 * 60;

/// An emergency recovery the escrow admin has proposed but not yet executed.
///
/// Recovery is the last resort for a grant that external failure has wedged —
/// a frozen token, or a suspended institution whose dispute window has already
/// closed — where neither settlement nor sponsor cancellation can proceed and
/// the funds would otherwise be stranded. Because it lets the admin move a
/// sponsor's money to an address the sponsor did not choose, it is deliberately
/// slow and vetoable: proposing moves nothing, `execute_after` is at least
/// `MIN_RECOVERY_DELAY` away, and either the sponsor or the admin may cancel it
/// in the meantime.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryProposal {
    /// Address the remaining funds would be sent to.
    pub recipient: Address,
    /// Ledger timestamp at which the proposal was made.
    pub proposed_at: u64,
    /// Earliest ledger timestamp at which `execute_recovery` may run.
    pub execute_after: u64,
}
