use soroban_sdk::contracterror;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum EscrowError {
    /// `initialize` has already been called on this contract instance.
    AlreadyInitialized = 1,
    /// A public function was called before `initialize`.
    NotInitialized = 2,
    /// No grant exists under the supplied id.
    GrantNotFound = 3,
    /// The term index is outside the grant's term count.
    TermNotFound = 4,
    /// The named institution is not `Verified` in the registry.
    InstitutionNotVerified = 5,
    /// `term_amount` was zero or negative.
    InvalidAmount = 6,
    /// `terms_total` was zero.
    InvalidTermCount = 7,
    /// The grant is cancelled or already completed.
    GrantNotActive = 8,
    /// The term is not awaiting attestation.
    TermNotPending = 9,
    /// The term has not been attested by the institution.
    TermNotAttested = 10,
    /// The term is not under dispute.
    TermNotDisputed = 11,
    /// Terms must be settled in order; this is not the grant's next term.
    OutOfOrderTerm = 12,
    /// The sponsor's dispute window has not yet elapsed.
    DisputeWindowOpen = 13,
    /// The sponsor's dispute window has already closed.
    DisputeWindowClosed = 14,
    /// `term_amount * terms_total` overflowed i128.
    Overflow = 15,
    /// A term is attested or disputed, so the grant cannot be cancelled yet.
    SettlementInFlight = 16,
    /// The configured dispute window was zero or outside the allowed range.
    InvalidDisputeWindow = 17,
    /// A batch operation received more grant ids than it supports.
    BatchTooLarge = 18,
    /// The institution has no attester delegation to revoke.
    NoAttester = 19,
    /// An evidence hash was empty or exceeded `MAX_EVIDENCE_HASH_LEN`.
    InvalidEvidenceHash = 26,
    /// A term operation that needs attestation was called on a scheduled
    /// grant, whose terms unlock by the clock instead.
    ScheduledGrant = 27,
    /// A grant schedule was empty, not strictly ascending, or shorter than its
    /// term count.
    InvalidSchedule = 28,
    /// A scheduled term was released before its unlock timestamp.
    TermLocked = 29,
    /// The sponsor has already created as many grants as the current window
    /// allows.
    RateLimitExceeded = 31,
    /// `set_grant_rate_limit` was given a zero limit or a zero window.
    InvalidRateLimit = 32,
    /// The registry will not pay this institution right now, so the term
    /// cannot settle in a batch or lazy pass.
    InstitutionUnavailable = 33,
    /// No template exists under the supplied id.
    TemplateNotFound = 20,
    /// The configured maximum batch size was zero or above the allowed ceiling.
    InvalidBatchSize = 21,
    /// The supplied token address is not a deployed contract answering the
    /// SEP-41 token interface, so no grant was created against it.
    InvalidToken = 22,
    /// No admin handover is pending.
    NoPendingAdmin = 23,
    /// No upgrade proposal is pending.
    NoPendingUpgrade = 24,
    /// The pending upgrade's timelock has not yet elapsed.
    UpgradeTimelockActive = 25,
    /// The token is not on the admin-managed allowlist.
    TokenNotAllowed = 30,
}
