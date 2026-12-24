# Smart contract reference

> This page is a hand-written overview. The generated reference, built from the
> contract spec embedded in each WASM artifact, is in
> [Generated API reference](api-reference.md).

Both contracts are deployed on Stellar testnet. Errors are `contracterror`
enums; values below are the on-chain codes.

## institution-registry

Errors: `AlreadyInitialized=1, NotInitialized=2, NotAdmin=3,
InstitutionNotFound=4, InstitutionExists=5, InvalidStatus=6, InvalidMetadata=7,
NoPendingAdmin=8`

### `initialize(admin: Address) -> Result<(), Error>`
Sets the registry admin. Callable once. **Auth:** none (deployment-time).

### `register(caller: Address, payout: Address, name: String, country: String) -> Result<(), Error>`
Self-register as an institution, starting `Pending`. `name` is 1–128 bytes;
`country` is exactly 2 bytes (ISO alpha-2). Contact metadata starts empty and
can be set with `update_contact`. **Auth:** `caller`. Emits
`institution_registered`.

### `verify(institution: Address) -> Result<(), Error>`
Promote a `Pending` or `Suspended` institution to `Verified`. **Auth:** registry
admin. Emits `institution_verified`.

### `suspend(institution: Address) -> Result<(), Error>`
Move a `Verified` institution to `Suspended`. Existing grants are untouched;
new grants naming the institution are rejected. **Auth:** registry admin.
Emits `institution_suspended`.

### `update_payout(institution: Address, new_payout: Address) -> Result<(), Error>`
Rotate the address that receives tuition. **Auth:** the institution's own
admin address. Emits `payout_updated` (topic `institution`, data fields
`old_payout` and `new_payout`) when the payout address changes; passing the
current payout address is a no-op and emits no event.

### `update_contact(institution: Address, contact_hash: Option<String>, contact_channel: Option<String>) -> Result<(), Error>`
Set or clear optional dispute contact metadata. `contact_hash` carries an
encrypted email hash and `contact_channel` a communication identifier; each is
1–128 bytes when present, and `None` clears it. Stores values as supplied, so
callers must hash or encrypt before submitting. **Auth:** the institution's own
admin address. Emits `institution_contact_updated`.

### `propose_admin(new_admin: Address) -> Result<(), Error>`
Invite `new_admin` to take over registry administration. The role does not
move here: the current admin keeps every power until the invited address
accepts, so a mistyped address costs a second call rather than the ability to
verify and suspend institutions. Proposing again overwrites any outstanding
invitation. **Auth:** current admin. Emits `admin_proposed`.

### `accept_admin() -> Result<(), Error>`
Complete a handover started by `propose_admin`. Traps with `NoPendingAdmin`
when nothing is outstanding. **Auth:** the proposed admin — this is what proves
the incoming address is signable. Emits `admin_changed`.

### `cancel_admin_proposal() -> Result<(), Error>`
Withdraw an outstanding handover. Traps with `NoPendingAdmin` when there is
none. **Auth:** current admin. Emits `admin_proposal_cancelled`.

### `get_institution(institution: Address) -> Result<Institution, Error>`
Read. Returns `{admin, payout, name, country, status, registered_at,
contact_hash, contact_channel}`.

### `payout_of(institution: Address) -> Result<Address, Error>`
Read, but only for `Verified` institutions — traps with `InvalidStatus`
otherwise. This is what the escrow calls before paying.

### `is_verified(institution: Address) -> bool`
Read. `false` for unknown or non-verified addresses, never an error.

### `list(start: u32, limit: u32) -> Vec<Address>`
Read. Institution addresses in registration order. `start` is a registration
position, not an id, and positions are append-only, so a page stays stable as
the registry grows. `limit` is clamped to 100; a `start` past the end returns
an empty vector rather than an error, so a caller can page until the result is
short. Every record is indexed regardless of status — filtering is the
caller's decision.

### `count() -> u32` · `admin() -> Result<Address, Error>` · `pending_admin() -> Option<Address>`
Reads. `pending_admin` is `None` when no handover is in flight.

## tuition-escrow

Errors: `AlreadyInitialized=1, NotInitialized=2, GrantNotFound=3,
TermNotFound=4, InstitutionNotVerified=5, InvalidAmount=6, InvalidTermCount=7,
GrantNotActive=8, TermNotPending=9, TermNotAttested=10, TermNotDisputed=11,
OutOfOrderTerm=12, DisputeWindowOpen=13, DisputeWindowClosed=14, Overflow=15,
SettlementInFlight=16, InvalidDisputeWindow=17, BatchTooLarge=18,
InvalidEvidenceHash=19, ContractPaused=20, NotASigner=21, InvalidThreshold=22,
DuplicateSigner=23, SignerNotFound=24, ProposalNotFound=25, ProposalExpired=26,
ProposalAlreadyExecuted=27, ProposalCancelled=28, ProposalStale=29,
AlreadyApproved=30, ThresholdNotMet=31, InvalidOperation=32,
MultiSigRequired=33, NotMediator=34, NoMediatorConfigured=35,
MediatorRequired=36, InvalidDisputeTier=37, TierDeadlineNotReached=38,
TierDeadlineExpired=39, Tier1RequiresReview=40, DisputeAlreadyResolved=41,
DisputeNotEscalatable=42, AmendmentNotFound=43, AmendmentAlreadyExecuted=44,
AmendmentExpired=45, AmendmentSuperseded=46, AmendmentNotApproved=47,
AlreadyApprovedByParty=48, NotGrantParty=49, InvalidExpiry=50, GrantExpired=51,
InvalidSignerSet=52, InvalidTierConfig=53, DisputeNotFound=54,
AmendmentCancelled=55`

### `initialize(admin: Address, registry: Address, dispute_window: u64) -> Result<(), Error>`
Legacy single-signer configuration. `admin` becomes the sole signer of a
1-of-1 authority; `dispute_window` is in seconds and must be non-zero.
**Auth:** none (deployment-time).

### `initialize_multisig(registry: Address, dispute_window: u64, signers: Vec<Address>, threshold: u32) -> Result<(), Error>`
Configures an N-of-M authority. `threshold` must be non-zero and no larger
than the number of distinct `signers`; the signer set must be non-empty and at
most `MAX_SIGNERS` (20). The first signer is mirrored into the legacy
`Config.admin` field. **Auth:** none (deployment-time).

### `create_grant(sponsor, beneficiary, institution, token_id, term_amount: i128, terms_total: u32) -> Result<u64, Error>`
Creates a grant and pulls `term_amount × terms_total` from the sponsor into
the contract. `beneficiary` is recorded for attribution only. Rejects
unverified institutions, non-positive amounts, zero terms, overflow, and a
paused contract. **Auth:** `sponsor`. Emits `grant_created`. Returns the grant
id.

### `attest_term(grant_id: u64, term_index: u32, evidence_hash: Option<String>) -> Result<(), Error>`
The institution attests a completed term. Only the grant's *next* term is
accepted. Moves no funds; starts the dispute window. `evidence_hash` is an
optional off-chain proof of 1–256 bytes. **Auth:** the grant's institution.
Emits `term_attested`.

### `release_term(grant_id: u64, term_index: u32) -> Result<(), Error>`
Pays an attested term to the institution's registered payout address once the
dispute window has elapsed. Traps if the institution has been suspended since
attestation. **Auth:** none — permissionless. Emits `term_released`.

### `sweep(grant_ids: Vec<u64>) -> Result<u32, Error>`
Settles every due grant in the batch, skipping entries that are not due rather
than failing the batch. Rejects a batch larger than 20 with `BatchTooLarge`.
Permissionless.

### `dispute_term(grant_id: u64, term_index: u32) -> Result<(), Error>`
Freezes an attested term before its window closes and opens tier 1 with the
configured tier-1 timeout. **Auth:** the grant's sponsor. Emits
`term_disputed`.

### Dispute tiers
Every disputed term carries a `Dispute` record: current tier, deadline,
assigned mediator, escalation timestamp, and a resolved flag. Tiers only move
forward. A dispute enters tier 1 automatically; tier 2 is the designated
mediator; tier 3 is the N-of-M authority.

- `escalate_to_mediator(actor, grant_id, term_index)` — after the tier-1
  deadline, by the sponsor or institution. Fails with `NoMediatorConfigured`
  when no mediator is set. **Auth:** `actor`.
- `escalate_to_admin(actor, grant_id, term_index)` — from tier 1 after the
  tier-1 deadline only when no mediator is configured; from tier 2 after the
  tier-2 deadline by either party or the assigned mediator. **Auth:** `actor`.
- `resolve_tier1(grant_id, term_index)` — permissionless automatic resolution
  after the tier-1 deadline. It refuses amounts above
  `tier1_max_auto_amount` (`Tier1RequiresReview`) and, for a release outcome,
  refuses institutions that are not currently payable.
- `resolve_tier2(mediator, grant_id, term_index, release)` — the assigned
  mediator resolves before the tier-2 deadline. **Auth:** `mediator`.
- `resolve_tier3_default(grant_id, term_index)` — permissionless refund after
  the tier-3 deadline, so an unresolved final-tier dispute cannot freeze funds
  forever.

Tier-3 releases and refunds are executed through a multi-signature
`ResolveDispute` proposal before the tier-3 deadline. A tier-1 automatic
release never overrides registry verification, and a tier-2 or tier-3 dispute
cannot be resolved through the legacy `resolve_dispute` path.

### `resolve_dispute(grant_id: u64, term_index: u32, release: bool) -> Result<(), Error>`
Legacy single-signer resolution. Allowed only when the configured threshold is
1 and the dispute is still in tier 1; otherwise returns `MultiSigRequired` or
`InvalidDisputeTier`. Pre-upgrade disputes with no tier record remain
resolvable. **Auth:** the sole signer.

### Multi-signature governance
`propose_operation(proposer, operation)` records the proposer's approval and
returns a proposal id. `approve_operation(approver, proposal_id)` adds a
distinct signer approval. `execute_operation(executor, proposal_id)` requires
at least the configured threshold of approvals and a current-epoch proposal
before dispatching. `cancel_operation(canceller, proposal_id)` prevents
execution. Proposals expire after `DEFAULT_PROPOSAL_TTL` (7 days). Changing the
signer set or threshold bumps the epoch, invalidating every pending proposal.
All four entrypoints require an authorized signer.

Supported operations: `ResolveDispute(grant_id, term_index, release)`,
`Pause`, `Unpause`, `AddSigner(address)`, `RemoveSigner(address)`,
`SetThreshold(u32)`, `SetMediator(Option<Address>)`, and
`SetDisputeTiers(DisputeTierConfig)`. A signer cannot be removed if that would
leave fewer signers than the threshold, and the last signer cannot be removed.
Pause blocks grant creation, attestation, release, disputes, tier resolution,
and amendments, but not governance or signer management.

### Mutual-consent amendments
`propose_amendment(proposer, grant_id, term_amount, terms_total,
dispute_window, expires_at)` lets either grant party propose changes; omitted
fields keep their current value. The proposer's approval is recorded
immediately. `approve_amendment(approver, amendment_id)` records the other
party's approval, bound to the exact amendment contents and grant state.
`execute_amendment(amendment_id)` applies the change atomically once both
parties approve and the grant is still active with no settlement in flight.
`cancel_amendment(actor, amendment_id)` lets either party veto.

Amendments may only target active grants whose current term is `Pending`.
Increasing the commitment pulls the delta from the sponsor (requiring sponsor
auth at execution); decreasing it refunds the delta to the sponsor and counts
it as refunded value. A new proposal supersedes the previous open amendment
for the grant. Amendments expire after `AMENDMENT_TTL` (30 days). Executing an
amendment that reduces `terms_total` to `next_term` completes the grant and
refunds the remaining commitment.

### `cancel_grant(grant_id: u64) -> Result<(), Error>`
Refunds every unsettled term and closes the grant. Refused while a term is
attested or disputed. **Auth:** the grant's sponsor. Emits `grant_cancelled`
and `grant_lifecycle_complete`.

### `prune(grant_ids: Vec<u64>) -> Result<u32, Error>`
Permissionlessly removes terminal grant records, at most 20 per call.
Per-term and dispute records expire through their TTL. Emits `grant_pruned`.

### Analytics reads
All values are cumulative over the contract's lifetime and use the token's
smallest unit unless noted.

- `total_locked_value() -> i128` — sum of
  `term_amount × (terms_total − next_term)` over `Active` grants. Decreases on
  release, refund, cancellation, and amendment decreases; increases on
  funding and amendment increases.
- `total_released_value() -> i128` — cumulative value paid to institutions,
  including releases through `release_term`, `sweep`, and every dispute tier.
- `total_refunded_value() -> i128` — cumulative value returned to sponsors,
  including dispute refunds, cancellation refunds, and amendment decreases.
- `active_grant_count() -> u32` — grants whose status is `Active`.
- `released_term_count() -> u64` — number of released terms.
- `average_time_to_release() -> u64` — `release_time_sum / released_terms`,
  in seconds, rounded down. Returns `0` when no term has been released.
- `analytics() -> Analytics` — one read returning all counters.

The accounting invariant is that the contract's token balance equals
`total_locked_value()`; `total_locked + total_released + total_refunded`
equals the cumulative value that entered escrow, adjusted for amendment
changes.

### Upgrade compatibility
Deployments created before multi-signature and tiered-dispute support have no
stored signer set or tier configuration. Until governance writes them, the
contract treats `Config.admin` as a 1-of-1 authority and uses the default tier
timeouts (3, 7, and 14 days) with automatic refunds and no mediator.
Pre-upgrade disputes without a tier record remain resolvable through the
legacy single-signer path.

Analytics counters begin at zero on an upgraded contract and only reflect
activity recorded after the upgrade. Existing deployments that need exact
historical aggregates must backfill them off-chain or redeploy; the contract
does not scan existing grants to reconstruct totals.

### Other reads
- `get_grant(grant_id) -> Result<Grant, Error>` — includes cumulative
  `total_released`, `total_refunded`, and `total_disputed`
- `get_term` · `get_terms` · `beneficiary_grants` · `settleable`
- `locked_amount(grant_id) -> Result<i128, Error>`
- `get_dispute` · `get_dispute_tiers` · `get_mediator`
- `get_multisig_config` · `signers` · `threshold` · `is_signer`
- `get_proposal` · `next_proposal_id` · `is_paused`
- `get_amendment` · `active_amendment` · `next_amendment_id`
- `get_grant_settings` · `get_config` · `next_grant_id`

## Events

Every state change emits a typed event (`registry_initialized`, `escrow_initialized`, `institution_registered`,
`grant_created`, `term_attested`, `term_released`, `term_disputed`,
`dispute_resolved`, `dispute_escalated`, `dispute_tier_resolved`,
`term_refunded`, `grant_cancelled`, `grant_completed`,
`grant_lifecycle_complete`, `grant_pruned`, `institution_verified`,
`institution_suspended`, `payout_updated`, `institution_contact_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`,
`multisig_initialized`, `operation_proposed`, `operation_approved`,
`operation_executed`, `operation_cancelled`, `circuit_breaker_changed`,
`signer_added`, `signer_removed`, `threshold_updated`, `mediator_updated`,
`dispute_tiers_updated`, `amendment_proposed`, `amendment_approved`,
`amendment_executed`, `amendment_cancelled`, `amendment_superseded`).
`grant_lifecycle_complete` is the terminal summary event for both completion
and cancellation, including `total_released` and `total_refunded`. Amendment
events carry before-and-after values so indexers can reconstruct history. The
indexer decodes these to build the read model; field names in events are a
public interface for downstream consumers.
