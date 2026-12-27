# Smart contract reference

> This page is a hand-written overview. The generated reference, built from the
> contract spec embedded in each WASM artifact, is in
> [Generated API reference](api-reference.md).

Both contracts are deployed on Stellar testnet. Errors are `contracterror`
enums; values below are the on-chain codes.

## institution-registry

Errors: `AlreadyInitialized=1, NotInitialized=2, NotAdmin=3,
InstitutionNotFound=4, InstitutionExists=5, InvalidStatus=6, InvalidMetadata=7,
NoPendingAdmin=8, EscrowNotSet=9`

### `initialize(admin: Address) -> Result<(), Error>`
Sets the registry admin. Callable once. **Auth:** none (deployment-time).

### `register(caller: Address, payout: Address, name: String, country: String) -> Result<(), Error>`
Self-register as an institution, starting `Pending`. `name` is 1–128 bytes;
`country` is exactly 2 bytes (ISO alpha-2). Re-registering an existing address
fails with `InstitutionExists`, so a `Verified` or `Suspended` record cannot be
reset to `Pending`. **Auth:** `caller`. Emits `institution_registered`.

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

### `set_escrow(escrow: Address) -> Result<(), Error>`
Names the escrow contract allowed to report attestation outcomes. Reputation is
computed only from escrow-observed history, never from a caller-supplied score,
so the registry has to know which escrow to trust. Setting it again rotates the
reporter and stops the previous escrow from reporting. **Auth:** registry admin.
Emits `escrow_set`.

### `escrow() -> Option<Address>`
Read. The configured reporter, or `None` before one is set.

### `record_attestation(institution: Address, timely: bool) -> Result<(), Error>`
Adds one attested term to the institution's history. `timely` is decided by the
escrow from ledger timestamps: an attestation is timely when it arrives within
30 days of the previous attestation on that grant (or of grant creation for
term 0). Traps with `EscrowNotSet` before an escrow is configured, and with
`InstitutionNotFound` for unknown addresses. **Auth:** the configured escrow.
Emits `reputation_updated`.

### `record_dispute(institution: Address) -> Result<(), Error>`
Adds one disputed term. **Auth:** the configured escrow. Emits
`reputation_updated`.

### `record_dispute_refunded(institution: Address) -> Result<(), Error>`
Adds one dispute the admin resolved against the institution, meaning the
attestation was rejected and the sponsor refunded. **Auth:** the configured
escrow. Emits `reputation_updated`.

### `record_grant_completed(institution: Address) -> Result<(), Error>`
Adds one grant that settled every term. **Auth:** the configured escrow. Emits
`reputation_updated`.

### `reputation(institution: Address) -> Result<InstitutionReputation, Error>`
Read. Returns `{score, attestations, timely_attestations, disputes,
disputes_refunded, completed_grants, updated_at}`. A registered institution with
no history returns a zeroed record; read `score == 0` with
`attestations == 0` as "unknown", not "poor". Unknown addresses trap with
`InstitutionNotFound`.

#### Reputation score

`score` is in `0..=1000` and is recomputed from the stored counters on every
update — it is never supplied by a caller. Three components, each bounded by
construction, plus one penalty:

| Component | Weight | Formula |
| --- | --- | --- |
| Timeliness | 500 | `500 × timely_attestations ÷ attestations` |
| Undisputed | 300 | `300 × (attestations − disputes) ÷ attestations` |
| Experience | 200 | `10 × min(completed_grants, 20)` |
| Refund penalty | −150 | `150 × disputes_refunded ÷ attestations` |

Integer division floors each term, the total is clamped to `0..=1000`, and no
input can overflow: counters are `u32`, so the widest intermediate is
`u32::MAX × 500`, which fits `u64`. Counters are clamped to each other before
use, so an inconsistent record can never produce an out-of-range score. With
`attestations == 0` the score is `0`, which keeps a new institution "unknown"
rather than disreputable.

Every counter is incremented by exactly one escrow transition:
`attest_term` records the attestation, `dispute_term` the dispute,
`resolve_dispute(release=false)` the refund, and the transition that settles a
grant's last term the completion. Each fires once, so repeated calls cannot
inflate or degrade a score; a rejected transition changes nothing, and the
score is stored in the same invocation as the counters it derives from.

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
InvalidEvidenceHash=19, TemplateNotFound=20, InvalidBatchSize=21`

### `initialize(admin: Address, registry: Address, dispute_window: u64) -> Result<(), Error>`
Configure the escrow. `admin` resolves disputes (separate role from the
registry admin by design). `dispute_window` is in seconds and must be
non-zero. **Auth:** none (deployment-time). The stored `Config` also includes
`max_batch_size`, initialised to `MAX_SWEEP` (20), which bounds every batched
entrypoint.

### `create_grant(sponsor, beneficiary, institution, token_id, term_amount: i128, terms_total: u32, dispute_window: Option<u64>) -> Result<u64, Error>`
Creates a grant and pulls `term_amount × terms_total` from the sponsor into
the contract. `beneficiary` is the student address, recorded for attribution
and dashboards; it has no authority over grant state and can never receive
escrowed funds. `dispute_window` optionally overrides the contract's default
window for this grant; when `Some(seconds)`, it must be between 1 hour
(`3_600`s) and 90 days (`7_776_000`s) or the call fails with
`InvalidDisputeWindow`. When `None`, the contract-wide `dispute_window` from
`initialize` is used. Also rejects unverified institutions, non-positive
amounts, zero terms, and overflow. **Auth:** `sponsor`. Emits `grant_created`.
Returns the grant id.

### `attest_term(grant_id: u64, term_index: u32, evidence_hash: Option<String>) -> Result<(), Error>`
The institution attests a completed term. Only the grant's *next* term is
accepted. Moves no funds; starts the dispute window. `evidence_hash` is an
optional off-chain proof, such as an IPFS CID or SHA-256 digest, of 1–256
bytes when present. **Auth:** the grant's institution. Emits `term_attested`.

Before validating the attestation, the call settles the previous term if it is
already past its dispute window (lazy release), so a due term cannot block the
next attestation when nobody has called `sweep` or `release_term`. The
settlement is best effort and shares the exact eligibility and payment path of
those entry points: a term that is not due, disputed, or whose institution the
registry will not pay is left untouched, and the attestation then succeeds or
fails on its own merits.

### `release_term(grant_id: u64, term_index: u32) -> Result<(), Error>`
Pays an attested term to the institution's registered payout address, once
the dispute window has elapsed. Traps if the institution has been suspended
since attestation. **Auth:** none — permissionless. Emits `term_released`.

### `sweep(grant_ids: Vec<u64>) -> Result<u32, Error>`
Settles every grant in the batch whose current term is attested and past its
dispute window, returning how many were released. Permissionless, like
`release_term`. Entries that are not due are skipped rather than failing the
batch: cancelled grants, unattested or still-disputable terms, unknown ids,
and institutions suspended after attesting — that last case would otherwise
trap and revert every other settlement in the same transaction. Each skipped id
emits `sweep_skipped` with a typed reason (`UnknownGrant`, `GrantNotActive`,
`NotAttested`, `WindowOpen`, `InstitutionUnavailable`, `NoDueTerm`), so a
keeper can see what is left without re-reading every grant. Rejects a batch
larger than 10 with `BatchTooLarge`.

The cap is chosen against the 16 KiB transaction event budget, which binds
before CPU or ledger-entry limits: a settlement that also completes its grant
emits `term_released`, `grant_completed` and `grant_lifecycle_complete`,
measured at ~1.2 KiB, so a full batch stays near 12 KiB. The same batch costs
~5M of the 400M instruction budget and ~22 of the 200 write entries.

Failure isolation is bounded by Soroban transaction semantics: a skip is
decided before any token moves, but if a transfer or storage write traps, the
whole transaction reverts. Keepers should pre-filter with `settleable` to hand
over a batch that will settle in full.

### `extend_grant(grant_id: u64, additional_terms: u32) -> Result<(), Error>`
Adds funded terms to an existing grant, keeping the same grant id so the
student's funding history stays on one record. Transfers
`term_amount × additional_terms` from the grant's sponsor into escrow, so the
added terms are payable from the moment they exist, and raises `terms_total` by
`additional_terms`. Both the new total and the transfer amount use checked
arithmetic and trap with `Overflow`. Rejected with `InvalidTermCount` for zero
terms, `GrantNotActive` on a cancelled or completed grant, and
`SettlementInFlight` while the current term is attested or disputed — the same
rule as `cancel_grant`, because a grant's economics must not shift under an
open claim. A later cancellation refunds the extended terms at `term_amount`
each, since `terms_total` now includes them. **Auth:** the grant's sponsor.
Emits `grant_extended`.

### `dispute_term(grant_id: u64, term_index: u32) -> Result<(), Error>`
Freezes an attested term before its window closes. **Auth:** the grant's
sponsor. Emits `term_disputed`.

### `resolve_dispute(grant_id: u64, term_index: u32, release: bool) -> Result<(), Error>`
Admin settles a disputed term: `release=true` pays the institution,
`release=false` refunds the sponsor. The term becomes final and the grant
advances either way. **Auth:** escrow admin. Emits `term_refunded` (refund
path) and `dispute_resolved`.

### `cancel_grant(grant_id: u64) -> Result<(), Error>`
Refunds every unsettled term (`term_amount × (terms_total − next_term)`) and
closes the grant. Refused while a term is attested or disputed. **Auth:** the
grant's sponsor. Emits `grant_cancelled` and `grant_lifecycle_complete`.

### `prune(grant_ids: Vec<u64>) -> Result<u32, Error>`
Permissionlessly removes the persistent grant records for completed or
cancelled grants, returning the number removed. Active grants and unknown ids
are skipped. Accepts at most 20 ids per call; larger batches return
`BatchTooLarge`. Per-term records expire through their existing storage TTL.
Pruned grant and term views are no longer available, so indexers should retain
the emitted event history. Pruning also removes the grant id from its
beneficiary's grant index. Emits `grant_pruned` once per removed grant.

### Reads
- `get_grant(grant_id) -> Result<Grant, Error>` — includes cumulative
  `total_released`, `total_refunded`, and `total_disputed` amounts
- `get_term(grant_id, term_index) -> Result<Term, Error>` — unattested terms
  read as `Pending`; attested terms expose the stored `evidence_hash`
- `term_counts(grant_id) -> Result<TermCounts, Error>` — returns
  `{pending, attested, disputed, released, refunded}` counts for a grant so a
  client can render progress without pulling the whole timeline
- `get_terms(grant_id) -> Result<Vec<Term>, Error>` — full ordered timeline
- `beneficiary_grants(beneficiary) -> Vec<u64>` — grant ids for one student
- `grants_by_sponsor(sponsor: Address, start: u32, limit: u32) -> Vec<u64>` —
  paginated grant ids created by `sponsor` in creation order; `start` is a
  per-sponsor append-only position, `limit` is clamped to 50, and an unknown
  sponsor or out-of-range `start` returns an empty vector. Includes active,
  completed, and cancelled grants
- `sponsor_grant_count(sponsor: Address) -> u32` — total number of grants ever
  created by `sponsor`
- `settleable(grant_ids) -> Result<Vec<u64>, Error>` — prefilter a sweep batch
- `locked_amount(grant_id) -> Result<i128, Error>` — amount still in escrow
- `get_config() -> Result<Config, Error>` · `next_grant_id() -> u64`

### Batch configuration
- `get_max_batch_size() -> Result<u32, Error>` returns the active limit
  (default 20).
- `set_max_batch_size(max_batch_size: u32) -> Result<(), Error>` updates it.
  **Auth:** escrow admin. Accepts 1..=100 (`MAX_BATCH_SIZE_CEILING`); zero or
  above the ceiling returns `InvalidBatchSize`.
- Both batched entrypoints (`sweep` and `settleable`) enforce the limit. The
  recommended batch size for each is 20; there is no `batch_attest` entrypoint
  in this contract.

## Events

Every state change emits a typed event (`registry_initialized`, `escrow_initialized`, `institution_registered`,
`grant_created`, `term_attested`, `term_released`, `term_disputed`,
`dispute_resolved`, `term_refunded`, `grant_cancelled`, `grant_completed`,
`grant_extended`, `sweep_skipped`, `grant_lifecycle_complete`, `grant_pruned`,
`institution_verified`, `institution_suspended`, `payout_updated`,
`institution_contact_updated`, `escrow_set`, `reputation_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`).
`grant_lifecycle_complete` is the single terminal summary event for both
completion and cancellation, including `total_released`, `total_refunded`,
and `total_disputed`. The indexer decodes these to build the read model; field
names in events are a public interface for downstream consumers.
