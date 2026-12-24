//! Typed contract events consumed by the `tuitio-backend` indexer.
//!
//! Topic names and field order are a public interface. Changing them breaks
//! downstream consumers and requires an indexer migration.

use crate::types::{DisputeTier, DisputeTierConfig, GrantStatus, Operation};
use soroban_sdk::{contractevent, Address, String, Vec};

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

/// A disputed term was resolved, at whichever tier applied.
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

/// The grant reached a terminal state, either fully settled or cancelled.
///
/// This is the single summary event an indexer can use to detect a finished
/// grant without scanning every term. `status` is `Completed` (1) when every
/// term settled or `Cancelled` (2) when the sponsor withdrew the remainder.
/// `total_disputed` is intentionally omitted: it is derivable from
/// `term_disputed` events and the field pushed a 20-grant `sweep` batch over
/// the ledger's 16 KiB event budget.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantLifecycleComplete {
    #[topic]
    pub grant_id: u64,
    pub status: GrantStatus,
    pub total_released: i128,
    pub total_refunded: i128,
}

/// A completed or cancelled grant record was removed from persistent storage.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantPruned {
    #[topic]
    pub grant_id: u64,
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
