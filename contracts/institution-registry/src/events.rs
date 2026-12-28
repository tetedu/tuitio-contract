//! Typed contract events.
//!
//! Each struct below is one event. The indexer in `tuitio-backend` decodes
//! these by topic, so the field order and topic names here are a public
//! interface — changing them is a breaking change for downstream consumers.

use soroban_sdk::{contractevent, Address, BytesN, String};

/// An institution submitted a registration. Status is `Pending` at this point.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstitutionRegistered {
    #[topic]
    pub institution: Address,
    pub payout: Address,
    pub name: String,
    pub country: String,
    pub registered_at: u64,
}

/// An institution set or cleared its dispute contact metadata.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstitutionContactUpdated {
    #[topic]
    pub institution: Address,
    pub contact_hash: Option<String>,
    pub contact_channel: Option<String>,
}

/// An institution supplied its onboarding documentation.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DocumentationSubmitted {
    #[topic]
    pub institution: Address,
    pub document_hash: String,
    pub submitted_at: u64,
}

/// The admin opened the onboarding review for an institution.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationStarted {
    #[topic]
    pub institution: Address,
    pub started_at: u64,
}

/// The admin promoted an institution to `Verified`. It can now receive tuition.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstitutionVerified {
    #[topic]
    pub institution: Address,
    pub verified_at: u64,
}

/// The admin suspended an institution. Existing grants are unaffected.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstitutionSuspended {
    #[topic]
    pub institution: Address,
    pub suspended_at: u64,
}

/// An institution withdrew its own registration. It cannot receive tuition,
/// and cannot register again before `reregister_after`.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstitutionDeactivated {
    #[topic]
    pub institution: Address,
    pub deactivated_at: u64,
    pub reregister_after: u64,
}

/// The admin changed the cooldown that applies to future deactivations.
/// Cooldowns already running keep the end time they were given.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CooldownUpdated {
    #[topic]
    pub admin: Address,
    pub old_cooldown: u64,
    pub new_cooldown: u64,
}

/// An institution rotated the address that receives tuition transfers.
/// Carries both the previous and new payout addresses so indexers and auditors
/// can track custody changes.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayoutUpdated {
    #[topic]
    pub institution: Address,
    pub old_payout: Address,
    pub new_payout: Address,
}

/// The admin invited another address to take over administration. Nothing has
/// changed hands yet — the role only moves once the invited address accepts.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminProposed {
    #[topic]
    pub current_admin: Address,
    pub pending_admin: Address,
}

/// The admin withdrew an outstanding handover before it was accepted.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminProposalCancelled {
    #[topic]
    pub current_admin: Address,
    pub cancelled_admin: Address,
}

/// Registry administration was transferred, after the incoming admin accepted.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminChanged {
    pub old_admin: Address,
    pub new_admin: Address,
}

/// The registry was configured. Gives indexers and explorers a genesis
/// record rather than having to infer deployment from configuration.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistryInitialized {
    #[topic]
    pub admin: Address,
    pub initialized_at: u64,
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

/// An institution's operator invited another address to take over managing
/// the record. Nothing has changed hands yet — the operator only moves once
/// the invited address accepts, and the payout address is never touched.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperatorProposed {
    #[topic]
    pub institution: Address,
    pub current_operator: Address,
    pub pending_operator: Address,
}

/// An institution's operator withdrew an outstanding handover before it was
/// accepted.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperatorProposalCancelled {
    #[topic]
    pub institution: Address,
    pub current_operator: Address,
    pub cancelled_operator: Address,
}

/// An institution's operator key rotated, after the incoming operator
/// accepted. Carries both addresses so indexers and auditors can track who
/// manages the record; the payout address is unchanged by this event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperatorChanged {
    #[topic]
    pub institution: Address,
    pub old_operator: Address,
    pub new_operator: Address,
}

/// The admin named the escrow contract allowed to report attestation outcomes.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EscrowSet {
    #[topic]
    pub escrow: Address,
}

/// An institution's reputation changed, with the counters it was derived from.
///
/// The indexer can rebuild the current score from this event alone, and the
/// counters let it verify the score rather than trust it.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReputationUpdated {
    #[topic]
    pub institution: Address,
    pub score: u32,
    pub attestations: u32,
    pub timely_attestations: u32,
    pub disputes: u32,
    pub disputes_refunded: u32,
    pub completed_grants: u32,
    pub updated_at: u64,
}
