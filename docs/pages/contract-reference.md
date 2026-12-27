# Smart contract reference

> This page is a hand-written overview. The generated reference, built from the
> contract spec embedded in each WASM artifact, is in
> [Generated API reference](api-reference.md).

Both contracts are deployed on Stellar testnet. Errors are `contracterror`
enums; values below are the on-chain codes.

## institution-registry

Errors: `AlreadyInitialized=1, NotInitialized=2, NotAdmin=3,
InstitutionNotFound=4, InstitutionExists=5, InvalidStatus=6, InvalidMetadata=7,
NoPendingAdmin=8, InvalidOnboardingStage=9, OnboardingIncomplete=10`

### `initialize(admin: Address) -> Result<(), Error>`
Sets the registry admin. Callable once. **Auth:** none (deployment-time).

### `register(caller: Address, payout: Address, name: String, country: String) -> Result<(), Error>`
Self-register as an institution, starting `Pending` at onboarding stage
`Application`. `name` is 1–128 bytes; `country` is exactly 2 bytes (ISO
alpha-2). Contact metadata starts empty and can be set with `update_contact`.
Re-registering an existing address fails with `InstitutionExists`, so a
`Verified` or `Suspended` record cannot be reset to `Application`.
**Auth:** `caller`. Emits `institution_registered`.

### Onboarding

A registration walks four stages before it can be paid:

| Stage | Reached by | Payable |
| --- | --- | --- |
| `Application` | `register` | no |
| `Documentation` | `submit_documentation` | no |
| `Verification` | `begin_verification` | no |
| `Activated` | `verify` | yes |

### `submit_documentation(institution: Address, documentation_hash: String) -> Result<(), Error>`
Record the KYB pack for a registration. `documentation_hash` is 1–128 bytes,
normally a SHA-256 digest of the uploaded bundle; the document itself stays
off-chain. Accepted once, and only from `Application` — a later call returns
`InvalidOnboardingStage`. **Auth:** the institution's own admin address. Emits
`documentation_submitted`.

### `begin_verification(institution: Address) -> Result<(), Error>`
Move a registration from `Documentation` to `Verification`, the queue the
registry admin reviews. Returns `InvalidOnboardingStage` when no documentation
is on file. **Auth:** the institution's own admin address. Emits
`verification_started`.

### `verify(institution: Address) -> Result<(), Error>`
Promote a registration to `Verified` and stage `Activated`, or reinstate a
`Suspended` institution. A first-time verification needs the registration to
be in `Verification`; otherwise it returns `OnboardingIncomplete`, so the admin
cannot activate a registration that never submitted documentation. Suspended
institutions keep their `Activated` stage, so reinstatement needs no new
paperwork. **Auth:** registry admin. Emits `institution_verified`.

### `onboarding_stage(institution: Address) -> Result<OnboardingStage, Error>`
Read. Current stage of one registration, for onboarding dashboards and for
checking where an application is stuck.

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
Read. Returns `{admin, payout, name, country, status, stage, documentation_hash,
registered_at, contact_hash, contact_channel}`.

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
InvalidEvidenceHash=19, TemplateNotFound=20, InvalidBatchSize=21,
DependencyNotReleased=22, GrantNotArchived=23, InvalidDependency=24`

### `initialize(admin: Address, registry: Address, dispute_window: u64) -> Result<(), Error>`
Configure the escrow. `admin` resolves disputes (separate role from the
registry admin by design). `dispute_window` is in seconds and must be
non-zero. **Auth:** none (deployment-time). The stored `Config` also includes
`max_batch_size`, initialised to `MAX_SWEEP` (15), which bounds every batched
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

### `create_dependent_grant(sponsor, beneficiary, institution, token_id, term_amount: i128, terms_total: u32, dispute_window: Option<u64>, depends_on: u64) -> Result<u64, Error>`
Same as `create_grant`, plus a milestone link: no term of the new grant may be
attested until grant `depends_on` has released every one of its terms. A
predecessor must already exist, cannot be cancelled, and must have a lower id,
which makes cycles impossible; chaining works by pointing a third grant at the
second. The grant is funded in full up front, like any other. Returns
`InvalidDependency` for a predecessor that cannot complete.
**Auth:** `sponsor`. Emits `grant_created`.

### `attest_term(grant_id: u64, term_index: u32, evidence_hash: Option<String>) -> Result<(), Error>`
The institution attests a completed term. Only the grant's *next* term is
accepted, so term N needs term N−1 released first (`OutOfOrderTerm`
otherwise), and a grant created with `depends_on` stays locked until its
predecessor completes (`DependencyNotReleased`). Moves no funds; starts the
dispute window. `evidence_hash` is an optional off-chain proof, such as an
IPFS CID or SHA-256 digest, of 1–256 bytes when present. **Auth:** the grant's
institution. Emits `term_attested`.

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
trap and revert every other settlement in the same transaction. Rejects a
batch larger than the configured `max_batch_size` with `BatchTooLarge`. It
defaults to 15 and the admin may raise it up to a ceiling of 100 through
`set_max_batch_size`. The default is deliberately small: a settling grant emits
a release event plus the completion summary, and a larger batch of grants that
all finish in one call would overflow the ledger's 16 KiB contract-event
budget.

### `settleable(grant_ids: Vec<u64>) -> Result<Vec<u64>, Error>`
Read-only preview of which grants in a batch `sweep` would settle right now,
preserving input order and dropping unknown or ineligible ids. Enforces the
same configurable `max_batch_size` limit as `sweep`.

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

### `archive(grant_ids: Vec<u64>) -> Result<u32, Error>`
Permissionlessly moves completed or cancelled grants to cold storage,
returning how many were archived. Each one loses its grant record and its
per-term records, and gains a compact `ArchivedGrant` summary instead, so the
working set shrinks while the on-chain proof of settlement survives. Active
grants and unknown ids are skipped, and archiving an already archived grant is
a no-op. Accepts at most 10 ids per call; larger batches return
`BatchTooLarge`. Emits `grant_archived` once per grant moved.

### `prune(grant_ids: Vec<u64>) -> Result<u32, Error>`
Permissionlessly removes the persistent grant records for completed or
cancelled grants, returning the number removed. Unlike `archive` it keeps no
summary, so the event history becomes the only record. Active grants and
unknown ids are skipped. Accepts at most 20 ids per call; larger batches return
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
- `get_archived_grant(grant_id) -> Result<ArchivedGrant, Error>` — the cold
  storage summary; `GrantNotArchived` while the grant is still live
- `get_sponsor_portfolio(sponsor) -> SponsorPortfolio` — lifetime totals plus
  live counters, never an error: `{total_funded, total_released,
  total_refunded, total_disputed, active_grants, completed_grants,
  cancelled_grants, archived_grants, pending_disputes}`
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
  (default 15).
- `set_max_batch_size(max_batch_size: u32) -> Result<(), Error>` updates it.
  **Auth:** escrow admin. Accepts 1..=100 (`MAX_BATCH_SIZE_CEILING`); zero or
  above the ceiling returns `InvalidBatchSize`.
- Both batched entrypoints (`sweep` and `settleable`) enforce the limit. The
  default of 15 is sized for the contract-event budget, not the CPU budget:
  raising it is safe for compute but risks an oversized event set when a whole
  batch completes at once. There is no `batch_attest` entrypoint in this
  contract.

## Events

Every state change emits a typed event (`registry_initialized`, `escrow_initialized`, `institution_registered`,
`grant_created`, `term_attested`, `term_released`, `term_disputed`,
`dispute_resolved`, `term_refunded`, `grant_cancelled`, `grant_completed`,
`grant_lifecycle_complete`, `grant_archived`, `grant_pruned`,
`documentation_submitted`, `verification_started`, `institution_verified`,
`institution_suspended`, `payout_updated`, `institution_contact_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`).
`grant_lifecycle_complete` is the single terminal summary event for both
completion and cancellation, including `total_released`, `total_refunded`,
and `total_disputed`. The indexer decodes these to build the read model; field
names in events are a public interface for downstream consumers.
