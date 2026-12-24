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
InvalidEvidenceHash=19, InvalidRateLimit=20, RateLimitExceeded=21`

### `initialize(admin: Address, registry: Address, dispute_window: u64) -> Result<(), Error>`
Configure the escrow. `admin` resolves disputes (separate role from the
registry admin by design). `dispute_window` is in seconds and must be
non-zero. **Auth:** none (deployment-time).

### `create_grant(sponsor, beneficiary, institution, token_id, term_amount: i128, terms_total: u32) -> Result<u64, Error>`
Creates a grant and pulls `term_amount × terms_total` from the sponsor into
the contract. `beneficiary` is the student address, recorded for attribution
and dashboards; it has no authority over grant state and can never receive
escrowed funds. Rejects unverified institutions, non-positive amounts, zero
terms, overflow, and grants beyond the sponsor's configured rate limit.
**Auth:** `sponsor`. Emits `grant_created`. Returns the grant id.

### `set_grant_rate_limit(max_grants: u32, window_ledgers: u32) -> Result<(), Error>`
Sets the maximum successful grant creations per sponsor per ledger window.
Both values must be non-zero. Updating either value starts a new counting
generation. Windows are fixed ledger-sequence buckets. The default is 10
grants per sponsor per 17,280 ledgers (approximately one day). **Auth:** escrow
admin.

### `get_grant_rate_limit() -> Result<GrantRateLimitConfig, Error>`
Returns the current maximum, window length, and internal configuration
generation.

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
batch larger than 20 with `BatchTooLarge`.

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
- `get_terms(grant_id) -> Result<Vec<Term>, Error>` — full ordered timeline
- `beneficiary_grants(beneficiary) -> Vec<u64>` — grant ids for one student
- `settleable(grant_ids) -> Result<Vec<u64>, Error>` — prefilter a sweep batch
- `locked_amount(grant_id) -> Result<i128, Error>` — amount still in escrow
- `get_config() -> Result<Config, Error>` · `next_grant_id() -> u64`

## Storage layout and access patterns

The machine-readable key/value types and Soroban storage classes are captured
in [`config/storage-layout.json`](../../config/storage-layout.json). Check the
snapshot with `python3 scripts/storage_layout.py --check`; CI also compares it
with the pull request's base revision and rejects removed or changed existing
keys and stored types. For every persistent record read that refreshes its TTL,
that expiry extension is metadata housekeeping rather than a change to the
stored value. Mutating entrypoints also extend the contract instance TTL; these
TTL adjustments do not change the stored values listed below.

### `institution-registry`

| Entrypoint | Reads | Value writes/removals |
| --- | --- | --- |
| `initialize` | Instance `Admin` existence | Instance `Admin`, `Count` |
| `register` | Instance `Admin`, `Count`; persistent `Institution(caller)` existence | Persistent `Institution(caller)`, `InstitutionAt(count)`; instance `Count` |
| `verify`, `suspend` | Instance `Admin`; persistent `Institution(institution)` | Persistent `Institution(institution)` |
| `update_payout`, `update_contact` | Persistent `Institution(institution)` | Persistent `Institution(institution)` when changed (`update_contact` always stores the supplied values) |
| `propose_admin` | Instance `Admin` | Instance `PendingAdmin` |
| `cancel_admin_proposal` | Instance `Admin`, `PendingAdmin` | Removes instance `PendingAdmin` |
| `accept_admin` | Instance `PendingAdmin`, `Admin` | Instance `Admin`; removes `PendingAdmin` |
| `get_institution`, `payout_of`, `is_verified` | Persistent `Institution(institution)` | None |
| `list` | Instance `Count`; persistent `InstitutionAt(position)` for the requested page | None |
| `count`, `admin`, `pending_admin` | Instance `Count`, `Admin`, or `PendingAdmin`, respectively | None |

### `tuition-escrow`

| Entrypoint | Reads | Value writes/removals |
| --- | --- | --- |
| `initialize` | Instance `Config` existence | Instance `Config`, `NextGrantId`, `GrantRateLimitConfig` |
| `create_grant` | Instance `Config`, `GrantRateLimitConfig`, `NextGrantId`; persistent sponsor counter and beneficiary index | Persistent sponsor counter, `Grant(id)`, `BeneficiaryGrants(beneficiary)`; instance `NextGrantId` |
| `set_grant_rate_limit` | Instance `Config`, `GrantRateLimitConfig` | Instance `GrantRateLimitConfig` |
| `attest_term` | Instance `Config`; persistent `Grant(id)`, `Term(id, index)` | Persistent `Term(id, index)` |
| `release_term` | Instance `Config`; persistent `Grant`, `Term`; registry `Institution` through `payout_of` | Persistent `Term`, `Grant` |
| `sweep` | Instance `Config`; persistent `Grant`, `Term` for each candidate; registry institution records for eligible candidates | Persistent `Term`, `Grant` for successful releases |
| `dispute_term` | Instance `Config`; persistent `Grant`, `Term` | Persistent `Term`, `Grant` |
| `resolve_dispute` | Instance `Config`; persistent `Grant`, `Term`; registry `Institution` when releasing | Persistent `Term`, `Grant` |
| `cancel_grant` | Instance `Config`; persistent `Grant`, current `Term` when unsettled terms remain | Persistent `Grant` |
| `prune` | Instance `Config`; persistent `Grant`, `BeneficiaryGrants` | Removes persistent `Grant`; updates or removes `BeneficiaryGrants` |
| `get_grant`, `locked_amount` | Persistent `Grant(id)` | None |
| `get_term` | Persistent `Grant(id)`, `Term(id, index)` | None |
| `get_terms` | Persistent `Grant(id)` and each `Term(id, index)` | None |
| `settleable` | Instance `Config`; persistent `Grant`, `Term`; registry `Institution` for candidates | None |
| `beneficiary_grants` | Persistent `BeneficiaryGrants(beneficiary)` | None |
| `get_config` | Instance `Config` | None |
| `get_grant_rate_limit` | Instance `GrantRateLimitConfig` | None |
| `next_grant_id` | Instance `NextGrantId` | None |

## Events

Every state change emits a typed event (`registry_initialized`, `escrow_initialized`, `institution_registered`,
`grant_created`, `term_attested`, `term_released`, `term_disputed`,
`dispute_resolved`, `term_refunded`, `grant_cancelled`, `grant_completed`,
`grant_lifecycle_complete`, `grant_pruned`, `institution_verified`,
`institution_suspended`, `payout_updated`, `institution_contact_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`).
`grant_lifecycle_complete` is the single terminal summary event for both
completion and cancellation, including `total_released`, `total_refunded`,
and `total_disputed`. The indexer decodes these to build the read model; field
names in events are a public interface for downstream consumers.
