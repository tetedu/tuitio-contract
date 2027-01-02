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
    /// The circuit breaker is engaged.
    ContractPaused = 54,
    /// Caller is not an authorized multi-signature signer.
    NotASigner = 55,
    /// The threshold was zero or exceeded the signer count.
    InvalidThreshold = 56,
    /// The signer is already in the authorized set.
    DuplicateSigner = 57,
    /// The signer is not in the authorized set.
    SignerNotFound = 40,
    /// No proposal exists under the supplied id.
    ProposalNotFound = 41,
    /// The proposal's execution window has elapsed.
    ProposalExpired = 42,
    /// The proposal has already been executed.
    ProposalAlreadyExecuted = 43,
    /// The proposal was cancelled.
    ProposalCancelled = 44,
    /// The proposal belongs to an earlier signer epoch.
    ProposalStale = 45,
    /// This signer already approved the proposal.
    AlreadyApproved = 46,
    /// The proposal has fewer approvals than the configured threshold.
    ThresholdNotMet = 47,
    /// The operation is not valid for the current state.
    InvalidOperation = 48,
    /// The operation requires the multi-signature authority.
    MultiSigRequired = 49,
    /// Caller is not the mediator assigned to this dispute.
    NotMediator = 50,
    /// No mediator is configured, so tier 2 cannot be entered.
    NoMediatorConfigured = 51,
    /// A mediator is configured, so tier 2 must be attempted first.
    MediatorRequired = 52,
    /// The dispute is not at the tier this operation requires.
    InvalidDisputeTier = 53,
    /// The current tier's deadline has not been reached.
    TierDeadlineNotReached = 34,
    /// The current tier's deadline has elapsed.
    TierDeadlineExpired = 35,
    /// Tier 1 cannot resolve this dispute without human review.
    Tier1RequiresReview = 36,
    /// The dispute is already resolved.
    DisputeAlreadyResolved = 37,
    /// The dispute cannot be escalated from its current tier.
    DisputeNotEscalatable = 38,
    /// No amendment exists under the supplied id.
    AmendmentNotFound = 39,
    /// The amendment has already been executed.
    AmendmentAlreadyExecuted = 58,
    /// The amendment's execution window has elapsed.
    AmendmentExpired = 59,
    /// The amendment was superseded by a newer proposal.
    AmendmentSuperseded = 60,
    /// Both grant parties have not approved the amendment.
    AmendmentNotApproved = 61,
    /// This party already approved the amendment.
    AlreadyApprovedByParty = 62,
    /// Caller is not the grant's sponsor or institution.
    NotGrantParty = 63,
    /// The supplied deadline is in the past.
    InvalidExpiry = 64,
    /// The grant's deadline has elapsed.
    GrantExpired = 65,
    /// The signer set is empty, duplicated, or too large.
    InvalidSignerSet = 66,
    /// A tier timeout was zero or the automatic amount was negative.
    InvalidTierConfig = 67,
    /// No dispute record exists for the term.
    DisputeNotFound = 68,
    /// The amendment was cancelled by a grant party.
    AmendmentCancelled = 69,
    /// The grant's predecessor has not finished releasing its terms yet.
    DependencyNotReleased = 70,
    /// No archived record exists for the supplied grant id.
    GrantNotArchived = 71,
    /// A dependency must name an existing grant created earlier.
    InvalidDependency = 72,
    /// A token callback re-entered a transfer entrypoint.
    Reentrancy = 73,
    /// `terms_total` exceeded `MAX_TERMS`.
    TooManyTerms = 74,
    /// An address argument is unusable, such as the escrow contract itself.
    InvalidAddress = 75,
    /// A recovery proposal is already outstanding for this grant.
    RecoveryAlreadyProposed = 76,
    /// No recovery proposal is outstanding for this grant.
    NoPendingRecovery = 77,
    /// The recovery proposal's timelock has not yet elapsed.
    RecoveryTimelockActive = 78,
    /// Only the grant's sponsor or the escrow admin may veto a recovery.
    NotRecoveryCanceller = 79,
    /// No active renegotiation proposal exists for this grant.
    RenegotiationNotFound = 80,
}
