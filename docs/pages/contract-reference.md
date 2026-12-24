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
Move a `Verified` institution to `Suspended`. Existing grants are untouched.
`is_verified` keeps returning `true` for a 24-hour appeal window, then rejects
new grants naming the institution. **Auth:** registry admin. Emits
`institution_suspended`.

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
InvalidEvidenceHash=19, TooManyTerms=20, InvalidAddress=21, InvalidToken=22,
InvalidBatchSize=23`

Batch entrypoints (`sweep`, `settleable`, `prune`) accept at most the
configured `max_batch_size` entries per call. It defaults to 20, the hard
ceiling; the admin may lower it with `set_max_batch_size`. Use 20 for
`settleable` and `prune`, and for `sweep` batches that settle mid-grant terms.
When a batch may complete grants, keep it to about 10 entries: completion emits
`term_released`, `grant_completed` and `grant_lifecycle_complete` per grant, so
20 completions in one transaction exceed the 16 KiB event budget.

### `initialize(admin: Address, registry: Address, dispute_window: u64) -> Result<(), Error>`
Configure the escrow. `admin` resolves disputes (separate role from the
registry admin by design). `dispute_window` is in seconds and must be
non-zero. **Auth:** none (deployment-time).

### `create_grant(sponsor, beneficiary, institution, token_id, term_amount: i128, terms_total: u32) -> Result<u64, Error>`
Creates a grant and pulls `term_amount × terms_total` from the sponsor into
the contract. `beneficiary` is the student address, recorded for attribution
and dashboards; it has no authority over grant state and can never receive
escrowed funds. Rejects unverified institutions, non-positive amounts, zero
terms, more than 60 terms, the escrow contract as any party, the registry as
the token, and overflow. **Auth:** `sponsor`. Emits `grant_created`. Returns the
grant id.

### `clone_grant(source_grant_id: u64, sponsor, institution) -> Result<u64, Error>`
Opens a new grant with the same `term_amount`, `terms_total`, token and
beneficiary as `source_grant_id`, funded fresh from `sponsor`. Only the sponsor
and the institution are new, so a renewal keeps the same student while the
funding and the school can change. The cloned grant starts at term zero.
Applies the same validation as `create_grant`. **Auth:** `sponsor`. Emits
`grant_created`. Returns the new grant id.

### `set_max_batch_size(new_size: u32) -> Result<(), Error>`
Sets how many entries `sweep`, `settleable` and `prune` accept per call. Must
be between 1 and 20; values above the hard ceiling return `BatchTooLarge` and
zero returns `InvalidBatchSize`. **Auth:** escrow admin. Emits
`batch_size_updated`.

### `attest_term(grant_id: u64, term_index: u32, evidence_hash: Option<String>) -> Result<(), Error>`
The institution attests a completed term. Only the grant's *next* term is
accepted. Moves no funds; starts the dispute window. `evidence_hash` is an
optional off-chain proof, such as an IPFS CID or SHA-256 digest, of 1–256
bytes when present. **Auth:** the grant's institution. Emits `term_attested`.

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
batch larger than the configured `max_batch_size` (20 by default) with
`BatchTooLarge`.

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
are skipped. Accepts at most the configured `max_batch_size` ids per call
(20 by default); larger batches return `BatchTooLarge`. Per-term records expire
through their existing storage TTL.
Pruned grant and term views are no longer available, so indexers should retain
the emitted event history. Pruning also removes the grant id from its
beneficiary's grant index. Emits `grant_pruned` once per removed grant.

### Reads
- `get_grant(grant_id) -> Result<Grant, Error>` — includes cumulative
  `total_released`, `total_refunded`, and `total_disputed` amounts. Released and
  refunded totals are derived from term records on read; disputed is stored
- `total_released(grant_id) -> Result<i128, Error>` ·
  `total_refunded(grant_id) -> Result<i128, Error>` ·
  `total_disputed(grant_id) -> Result<i128, Error>` — lazy cumulative totals
- `releasable_terms(grant_id) -> Result<u32, Error>` — terms still awaiting
  settlement; zero once the grant is completed or cancelled
- `get_term(grant_id, term_index) -> Result<Term, Error>` — unattested terms
  read as `Pending`; attested terms expose the stored `evidence_hash`
- `get_terms(grant_id) -> Result<Vec<Term>, Error>` — full ordered timeline
- `beneficiary_grants(beneficiary) -> Vec<u64>` — grant ids for one student
- `settleable(grant_ids) -> Result<Vec<u64>, Error>` — prefilter a sweep batch
- `locked_amount(grant_id) -> Result<i128, Error>` — amount still in escrow
- `get_config() -> Result<Config, Error>` — includes `admin`, `registry`,
  `dispute_window`, `max_batch_size`
- `next_grant_id() -> u64`

## Events

Every state change emits a typed event (`registry_initialized`, `escrow_initialized`, `institution_registered`,
`grant_created`, `term_attested`, `term_released`, `term_disputed`,
`dispute_resolved`, `term_refunded`, `grant_cancelled`, `grant_completed`,
`grant_lifecycle_complete`, `grant_pruned`, `institution_verified`,
`institution_suspended`, `payout_updated`, `institution_contact_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`,
`batch_size_updated`).
`grant_lifecycle_complete` is the single terminal summary event for both
completion and cancellation, including `total_released`, `total_refunded`,
and `total_disputed`. The indexer decodes these to build the read model; field
names in events are a public interface for downstream consumers.
