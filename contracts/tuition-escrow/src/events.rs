//! Typed contract events consumed by the `tuitio-backend` indexer.
//!
//! Topic names and field order are a public interface. Changing them breaks
//! downstream consumers and requires an indexer migration.

use crate::types::{DisputeTier, DisputeTierConfig, GrantStatus, Operation};
use soroban_sdk::{contractevent, Address, BytesN, String, Vec};

/// A sponsor created and fully funded a grant.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantCreated {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub sponsor: Address,
    #[topic]
    pub institution: Address,
    pub beneficiary: Address,
    pub token: Address,
    pub term_amount: i128,
    pub terms_total: u32,
    pub total_funded: i128,
}

/// The grant just created releases on a timetable rather than by
/// attestation. Published right after `GrantCreated` in the same transaction,
/// so `GrantCreated` stays unchanged for consumers that do not need schedules.
/// `unlock_times[i]` is the ledger timestamp from which term `i` may release.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantScheduled {
    #[topic]
    pub grant_id: u64,
    pub unlock_times: Vec<u64>,
}

/// An institution attested that a term was completed. Starts the dispute window.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TermAttested {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    pub institution: Address,
    pub attested_at: u64,
    pub release_after: u64,
    /// Optional off-chain proof hash submitted alongside the attestation.
    pub evidence_hash: Option<String>,
}

/// Term funds moved to the institution's payout address.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TermReleased {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    pub payout: Address,
    pub amount: i128,
}

/// Sponsor objected to an attestation inside the dispute window.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TermDisputed {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    pub sponsor: Address,
    pub disputed_at: u64,
}

/// Admin resolved a disputed term.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeResolved {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    /// True when funds went to the institution, false when refunded to sponsor.
    pub released: bool,
    pub amount: i128,
}

/// Term funds returned to the sponsor.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TermRefunded {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    pub sponsor: Address,
    pub amount: i128,
}

/// Sponsor cancelled a grant; unsettled terms were refunded in one transfer.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantCancelled {
    #[topic]
    pub grant_id: u64,
    pub sponsor: Address,
    pub terms_refunded: u32,
    pub amount_refunded: i128,
}

/// Every term of a grant has settled.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantCompleted {
    #[topic]
    pub grant_id: u64,
    pub terms_total: u32,
}

/// An institution delegated attestation authority to a third party.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttesterDelegated {
    #[topic]
    pub institution: Address,
    pub attester: Address,
}

/// An institution revoked its delegated attester.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttesterRevoked {
    #[topic]
    pub institution: Address,
}

/// Sponsor added funded terms to an existing grant.
///
/// The grant id is preserved, so the student's funding history stays on one
/// record instead of fragmenting across grants.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantExtended {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub sponsor: Address,
    /// Terms added by this call.
    pub additional_terms: u32,
    /// Funded term count after the extension.
    pub terms_total: u32,
    /// `term_amount × additional_terms`, transferred into escrow by this call.
    pub amount_funded: i128,
    /// Amount held in escrow for the grant after the extension.
    pub total_funded: i128,
}

/// A `sweep` entry was inspected and deliberately left unsettled.
///
/// Emitted once per skipped id, alongside `term_released` for each entry that
/// did settle, so a keeper can tell which grants still need attention and why.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SweepSkipped {
    #[topic]
    pub grant_id: u64,
    pub reason: crate::types::SkipReason,
}

/// The grant reached a terminal state, either fully settled or cancelled.
///
/// This is the single summary event an indexer can use to detect a finished
/// grant without scanning every term. `status` is `Completed` (1) when every
/// term settled or `Cancelled` (2) when the sponsor withdrew the remainder.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantLifecycleComplete {
    #[topic]
    pub grant_id: u64,
    pub status: GrantStatus,
    pub total_released: i128,
    pub total_refunded: i128,
    pub total_disputed: i128,
}

/// A completed or cancelled grant record was removed from persistent storage.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantPruned {
    #[topic]
    pub grant_id: u64,
}

/// A finished grant was moved to cold storage, leaving a compact record.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantArchived {
    #[topic]
    pub grant_id: u64,
    /// Terminal status of the archived grant: `Completed` or `Cancelled`.
    pub status: GrantStatus,
    pub total_released: i128,
    pub total_refunded: i128,
    pub archived_at: u64,
}

/// The escrow was configured. Records the registry it trusts and the dispute
/// window it enforces, so both are auditable from the event log alone.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EscrowInitialized {
    #[topic]
    pub admin: Address,
    pub registry: Address,
    pub dispute_window: u64,
    pub initialized_at: u64,
}

/// The admin proposed a successor. The role has not moved yet.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminProposed {
    #[topic]
    pub admin: Address,
    pub new_admin: Address,
}

/// The pending admin accepted; dispute resolution now belongs to `new_admin`.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminChanged {
    #[topic]
    pub old_admin: Address,
    pub new_admin: Address,
}

/// Part of an attested term was paid; the rest stays locked.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TermPartiallyReleased {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    pub payout: Address,
    pub amount: i128,
}

/// The admin proposed an upgrade; it cannot apply before `executable_after`.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradeProposed {
    #[topic]
    pub wasm_hash: BytesN<32>,
    pub executable_after: u64,
}

/// The admin withdrew a pending upgrade proposal.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradeCancelled {
    #[topic]
    pub wasm_hash: BytesN<32>,
}

/// The contract code was replaced with the given WASM hash.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Upgraded {
    #[topic]
    pub wasm_hash: BytesN<32>,
}

/// The admin added a token to the approved grant-token allowlist.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TokenAllowed {
    #[topic]
    pub token: Address,
}

/// The admin removed a token from the approved grant-token allowlist.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TokenRemoved {
    #[topic]
    pub token: Address,
}

/// The authorized signer set and threshold were configured at deployment.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MultiSigInitialized {
    pub signers: Vec<Address>,
    pub threshold: u32,
    pub initialized_at: u64,
}

/// A privileged operation was proposed.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationProposed {
    #[topic]
    pub proposal_id: u64,
    #[topic]
    pub proposer: Address,
    pub operation: Operation,
    pub deadline: u64,
    pub created_at: u64,
}

/// An authorized signer approved a pending proposal.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationApproved {
    #[topic]
    pub proposal_id: u64,
    #[topic]
    pub approver: Address,
    pub approvals: u32,
    pub threshold: u32,
    pub approved_at: u64,
}

/// A proposal reached its threshold and was executed.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationExecuted {
    #[topic]
    pub proposal_id: u64,
    #[topic]
    pub executor: Address,
    pub executed_at: u64,
}

/// A proposal was withdrawn before execution.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationCancelled {
    #[topic]
    pub proposal_id: u64,
    #[topic]
    pub canceller: Address,
    pub cancelled_at: u64,
}

/// An authorized signer was added and the signer epoch advanced.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerAdded {
    #[topic]
    pub signer: Address,
    pub threshold: u32,
    pub epoch: u32,
    pub added_at: u64,
}

/// An authorized signer was removed and the signer epoch advanced.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerRemoved {
    #[topic]
    pub signer: Address,
    pub threshold: u32,
    pub epoch: u32,
    pub removed_at: u64,
}

/// The approval threshold changed and the signer epoch advanced.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThresholdUpdated {
    pub old_threshold: u32,
    pub new_threshold: u32,
    pub epoch: u32,
    pub updated_at: u64,
}

/// The circuit breaker was engaged or released.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CircuitBreakerChanged {
    #[topic]
    pub paused: bool,
    pub proposal_id: u64,
    pub changed_at: u64,
}

/// The designated tier-2 mediator changed.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediatorUpdated {
    pub old_mediator: Option<Address>,
    pub new_mediator: Option<Address>,
    pub updated_at: u64,
}

/// Dispute tier timeouts and automatic-resolution rules changed.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeTiersUpdated {
    pub config: DisputeTierConfig,
    pub updated_at: u64,
}

/// A dispute moved to a higher tier.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeEscalated {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    pub from_tier: DisputeTier,
    pub to_tier: DisputeTier,
    pub actor: Address,
    pub deadline: u64,
    pub escalated_at: u64,
}

/// A dispute was resolved at a specific tier.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeTierResolved {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub term_index: u32,
    pub tier: DisputeTier,
    pub released: bool,
    pub amount: i128,
    /// Mediator for tier 2, executor for tier 3, `None` for automatic tier 1.
    pub resolved_by: Option<Address>,
    pub resolved_at: u64,
}

/// An amendment was proposed. Carries the complete new terms so indexers can
/// reconstruct what the parties are being asked to approve.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AmendmentProposed {
    #[topic]
    pub amendment_id: u64,
    #[topic]
    pub grant_id: u64,
    pub proposer: Address,
    pub term_amount: i128,
    pub terms_total: u32,
    pub dispute_window: u64,
    pub expires_at: u64,
    pub proposed_at: u64,
}

/// A grant party approved an amendment.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AmendmentApproved {
    #[topic]
    pub amendment_id: u64,
    #[topic]
    pub party: Address,
    pub approved_at: u64,
}

/// An amendment was executed with both parties' consent.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AmendmentExecuted {
    #[topic]
    pub amendment_id: u64,
    #[topic]
    pub grant_id: u64,
    pub sponsor: Address,
    pub institution: Address,
    pub old_term_amount: i128,
    pub new_term_amount: i128,
    pub old_terms_total: u32,
    pub new_terms_total: u32,
    pub old_dispute_window: u64,
    pub new_dispute_window: u64,
    pub old_expires_at: u64,
    pub new_expires_at: u64,
    pub executed_at: u64,
}

/// An amendment was withdrawn before execution.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AmendmentCancelled {
    #[topic]
    pub amendment_id: u64,
    #[topic]
    pub grant_id: u64,
    pub actor: Address,
    pub cancelled_at: u64,
}

/// A newer amendment replaced a pending one.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AmendmentSuperseded {
    #[topic]
    pub amendment_id: u64,
    #[topic]
    pub grant_id: u64,
    pub superseded_by: u64,
    pub superseded_at: u64,
}
/// The admin changed the largest batch a batch entrypoint will accept.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchSizeUpdated {
    pub max_batch_size: u32,
    pub updated_at: u64,
}

/// The escrow admin proposed an emergency recovery, starting its timelock. No
/// funds move on this event; it exists so a sponsor can see the proposal in
/// time to veto it.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryProposed {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub recipient: Address,
    pub amount: i128,
    pub proposed_at: u64,
    pub execute_after: u64,
}

/// A pending recovery was vetoed, by the sponsor or by the admin.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryCancelled {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub cancelled_by: Address,
    pub cancelled_at: u64,
}

/// A recovery executed: the grant's remaining funds left escrow for the
/// recipient and the grant is terminal.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryExecuted {
    #[topic]
    pub grant_id: u64,
    #[topic]
    pub recipient: Address,
    pub amount: i128,
    pub executed_at: u64,
}
