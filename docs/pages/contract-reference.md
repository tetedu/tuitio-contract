# Smart contract reference

> This page is a hand-written overview. The generated reference, built from the
> contract spec embedded in each WASM artifact, is in
> [Generated API reference](api-reference.md).

Both contracts are deployed on Stellar testnet. Errors are `contracterror`
enums; values below are the on-chain codes. Every code, the exact condition
that raises it, and the recommended client handling are listed in
[Error reference](#error-reference).

For calling these entrypoints from JavaScript or Go, see the
[integration guide](integration-guide.md).

## institution-registry

Errors: `AlreadyInitialized=1, NotInitialized=2, NotAdmin=3,
InstitutionNotFound=4, InstitutionExists=5, InvalidStatus=6, InvalidMetadata=7,
NoPendingAdmin=8, NoPendingOperator=9, NoPendingUpgrade=10,
UpgradeTimelockActive=11`
NoPendingAdmin=8` — see [Error reference](#registry-errors) for causes and
handling.

### `initialize(admin: Address) -> Result<(), Error>`
Sets the registry admin. Callable once. **Auth:** none (deployment-time).

### `register(caller: Address, payout: Address, name: String, country: String) -> Result<(), Error>`
Self-register as an institution, starting `Pending`. `name` is 1–128 bytes;
`country` is exactly 2 bytes (ISO alpha-2). Re-registering an existing address
fails with `InstitutionExists`, so a `Verified` or `Suspended` record cannot be
reset to `Pending`. **Auth:** `caller`. Emits `institution_registered`.

### `verify(institution: Address) -> Result<(), Error>`
Promote a `Pending` or `Suspended` institution to `Verified`. A `Deactivated`
institution is refused with `InvalidStatus`, so the admin cannot bypass its
cooldown. **Auth:** registry admin. Emits `institution_verified`.

### `suspend(institution: Address) -> Result<(), Error>`
Move a `Verified` institution to `Suspended`. Existing grants are untouched;
new grants naming the institution are rejected. **Auth:** registry admin.
Emits `institution_suspended`.

### `deactivate(institution: Address) -> Result<u64, Error>`
The institution withdraws its own registration. Allowed from `Pending` or
`Verified`. Refused with `InvalidStatus` from `Suspended`, so a suspension cannot
be shed by re-registering, and from `Deactivated`, so a running cooldown cannot
be restarted. Like suspension, it makes `is_verified` false and `payout_of`
trap. The re-registration time is fixed at this point as `now + cooldown()`,
and is returned. **Auth:** the institution's own admin address. Emits
`institution_deactivated`.

### `set_cooldown(seconds: u64) -> Result<(), Error>`
Set the cooldown applied to *future* deactivations. Must be between 1 and
31,536,000 (365 days), `InvalidCooldown` otherwise. Defaults to 2,592,000
(30 days) until set. Cooldowns already running keep their end time.
**Auth:** registry admin. Emits `cooldown_updated`.

### `update_payout(institution: Address, new_payout: Address) -> Result<(), Error>`
Rotate the address that receives tuition. **Auth:** the institution's
operator key (the record's `admin` field). Emits `payout_updated` (topic `institution`, data fields
`old_payout` and `new_payout`) when the payout address changes; passing the
current payout address is a no-op and emits no event.

### `update_contact(institution: Address, contact_hash: Option<String>, contact_channel: Option<String>) -> Result<(), Error>`
Set or clear optional dispute contact metadata. `contact_hash` carries an
encrypted email hash and `contact_channel` a communication identifier; each is
1–128 bytes when present, and `None` clears it. Stores values as supplied, so
callers must hash or encrypt before submitting. **Auth:** the institution's
operator key. Emits `institution_contact_updated`.

### `propose_operator(institution: Address, new_operator: Address) -> Result<(), Error>`
Invite `new_operator` to take over managing the institution's record. The
operator is the key that manages the record — payout and contact changes
here, term attestation in the escrow — and is distinct from the payout
address, which rotation never touches. It starts as the registering
address, so existing records keep working unchanged. The role does not
move here: the current operator keeps every power until the invited
address accepts, so a mistyped address costs a second call rather than
control of the record. Proposing again overwrites any outstanding
invitation; proposing the current operator is a no-op with no event.
**Auth:** current operator. Emits `operator_proposed`.

### `accept_operator(institution: Address) -> Result<(), Error>`
Complete an operator handover started by `propose_operator`. Traps with
`NoPendingOperator` when nothing is outstanding. The payout address is
unchanged. **Auth:** the proposed operator — this is what proves the
incoming address is signable. Emits `operator_changed`.

### `cancel_operator_proposal(institution: Address) -> Result<(), Error>`
Withdraw an outstanding operator handover. Traps with
`NoPendingOperator` when there is none. **Auth:** current operator.
Emits `operator_proposal_cancelled`.

### `operator_of(institution: Address) -> Result<Address, Error>` · `pending_operator(institution: Address) -> Option<Address>`
Reads. `operator_of` is the key currently managing the record, distinct
from the payout address; it traps with `InstitutionNotFound` for unknown
institutions. `pending_operator` is `None` when no handover is in flight.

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

### `cooldown() -> u64` · `reregister_after(institution: Address) -> Option<u64>`
Reads. The configured cooldown in seconds, and the earliest timestamp at which
a deactivated institution may register again (`None` when it is not
deactivated).

## tuition-escrow

Errors: `AlreadyInitialized=1, NotInitialized=2, GrantNotFound=3,
TermNotFound=4, InstitutionNotVerified=5, InvalidAmount=6, InvalidTermCount=7,
GrantNotActive=8, TermNotPending=9, TermNotAttested=10, TermNotDisputed=11,
OutOfOrderTerm=12, DisputeWindowOpen=13, DisputeWindowClosed=14, Overflow=15,
SettlementInFlight=16, InvalidDisputeWindow=17, BatchTooLarge=18,
NoAttester=19`
InvalidEvidenceHash=19`
InvalidEvidenceHash=19, TemplateNotFound=20, InvalidBatchSize=21`
InvalidEvidenceHash=19, TemplateNotFound=20, InvalidBatchSize=21,
InvalidToken=22, NoPendingAdmin=23, NoPendingUpgrade=24,
UpgradeTimelockActive=25`
TokenNotAllowed=19`
InvalidEvidenceHash=19, InvalidRateLimit=20, RateLimitExceeded=21`

### `initialize(admin: Address, registry: Address, dispute_window: u64) -> Result<(), Error>`
Configure the escrow. `admin` resolves disputes (separate role from the
registry admin by design). `dispute_window` is in seconds and must be
non-zero. **Auth:** `admin` (the address being installed). The stored `Config`
also includes `max_batch_size`, initialised to `MAX_SWEEP` (20), which bounds
every batched entrypoint.

### `create_grant(sponsor, beneficiary, institution, token_id, term_amount: i128, terms_total: u32, dispute_window: Option<u64>) -> Result<u64, Error>`
Creates a grant and pulls `term_amount × terms_total` from the sponsor into
the contract. `beneficiary` is the student address, recorded for attribution
and dashboards; it has no authority over grant state and can never receive
escrowed funds. `dispute_window` optionally overrides the contract's default
window for this grant; when `Some(seconds)`, it must be between 1 hour
(`3_600`s) and 90 days (`7_776_000`s) or the call fails with
`InvalidDisputeWindow`. When `None`, the contract-wide `dispute_window` from
`initialize` is used. Also rejects unverified institutions, non-positive
amounts, zero terms, and overflow. The token must be a deployed contract
answering the SEP-41 interface: a non-contract or non-token address fails
fast with `InvalidToken` before any funds move or state is written (the
same check applies to every token in `create_multi_token_grant`). That
proves the address is a token contract, not that the token is
trustworthy. **Auth:** `sponsor`. Emits `grant_created`.
Returns the grant id.
the contract. Rejects tokens not on the allowlist (`TokenNotAllowed`),
unverified institutions, non-positive amounts, zero terms, and overflow.
**Auth:** `sponsor`. Emits `grant_created`. Returns the grant id. Also appends
the id to the sponsor and institution indexes.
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

### `allow_token(token: Address) -> Result<(), Error>`
Adds a SEP-41 token to the admin-managed allowlist. Idempotent; emits
`token_allowed` only when the token is newly added. **Auth:** escrow admin.

### `remove_token(token: Address) -> Result<(), Error>`
Removes a token from the allowlist. Existing grants keep working; new grants
using the token are rejected. Idempotent; emits `token_removed` only when the
token was present. **Auth:** escrow admin.

### `set_attester(institution: Address, attester: Address) -> Result<(), Error>`
The institution nominates a third-party attester, such as an auditor or
academic registrar. While set, only `attester` can call `attest_term` for
grants naming `institution`. The delegate has no other escrow powers and no
access to the payout address. **Auth:** `institution`. Emits
`attester_delegated`.

### `revoke_attester(institution: Address) -> Result<(), Error>`
Removes the delegate and restores the institution's own authority to attest.
Rejects with `NoAttester` when no delegation is active. **Auth:**
`institution`. Emits `attester_revoked`.

### `attest_term(grant_id: u64, term_index: u32) -> Result<(), Error>`
The institution attests a completed term. Only the grant's *next* term is
accepted. Moves no funds; starts the dispute window. **Auth:** the grant's
institution, or its nominated delegate when one is set. Emits `term_attested`.
### `attest_term(grant_id: u64, term_index: u32, evidence_hash: Option<String>) -> Result<(), Error>`
The institution attests a completed term. Only the grant's *next* term is
accepted. Moves no funds; starts the dispute window. `evidence_hash` is an
optional off-chain proof, such as an IPFS CID or SHA-256 digest, of 1–256
bytes when present. **Auth:** the institution's operator key in the
registry (see `operator_of`). Emits `term_attested`.
accepted. A suspended or unverified institution is rejected with
`InstitutionNotVerified` before any state changes. Moves no funds; starts the
dispute window. **Auth:** the grant's institution. Emits `term_attested`.

### `release_term(grant_id: u64, term_index: u32) -> Result<(), Error>`
Pays an attested term to the institution's registered payout address, once
the dispute window has elapsed. For a scheduled grant, it pays the grant's next
term once its unlock time has arrived: `TermLocked` before then,
`OutOfOrderTerm` for any other index. Traps if the institution has been
suspended or deactivated. **Auth:** none — permissionless. Emits
`term_released`.

### `sweep(grant_ids: Vec<u64>) -> Result<u32, Error>`
Settles every grant in the batch whose current term is attested and past its
dispute window, returning how many were released. Permissionless, like
`release_term`. Entries that are not due are skipped rather than failing the
batch: cancelled grants, unattested or still-disputable terms, unknown ids,
and institutions suspended after attesting — that last case would otherwise
trap and revert every other settlement in the same transaction. Rejects a
batch larger than the configured `max_batch_size` with `BatchTooLarge`. The
default is 20 and the allowed ceiling is 100; keep batches at or below the
recommended size of 20 for predictable resource use.

### `settleable(grant_ids: Vec<u64>) -> Result<Vec<u64>, Error>`
Read-only preview of which grants in a batch `sweep` would settle right now,
preserving input order and dropping unknown or ineligible ids. Enforces the
same configurable `max_batch_size` limit as `sweep`; the recommended batch
size is 20.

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
`BatchTooLarge`. Per-term records and release schedules expire through their
existing storage TTL.
Pruned grant and term views are no longer available, so indexers should retain
the emitted event history. Pruning also removes the grant id from its
beneficiary's grant index. Emits `grant_pruned` once per removed grant.

### `propose_recovery(grant_id: u64, recipient: Address) -> Result<(), Error>`
Last-resort admin path for grants wedged by an external failure (such as a
frozen token account or a suspended institution after the dispute window has
closed). Moves no funds; records a pending recovery to `recipient` with a
timelock of `max(dispute_window, MIN_RECOVERY_DELAY)` seconds (at least 7
days), giving the sponsor time to object before execution. Rejects inactive
grants, duplicate proposals (`RecoveryAlreadyPending`), and the escrow
contract itself as `recipient` (`InvalidRecipient`). **Auth:** escrow admin.
Emits `recovery_proposed`.

### `cancel_recovery(grant_id: u64, caller: Address) -> Result<(), Error>`
Cancels a pending emergency recovery before execution — either by the grant's
sponsor objecting during the timelock, or by the escrow admin withdrawing the
proposal. Rejects any other caller with `Unauthorized` and traps with
`NoPendingRecovery` when none is pending. **Auth:** `caller` (must be
`grant.sponsor` or `config.admin`). Emits `recovery_cancelled`.

### `execute_recovery(grant_id: u64) -> Result<(), Error>`
Executes a pending recovery once `ledger.timestamp >= execute_after`.
Transfers all remaining unsettled funds (`term_amount × (terms_total −
next_term)` computed at execution time) to the proposed `recipient` and closes
the grant as `Recovered`. Succeeds even when a term is attested or disputed.
Rejects before the timelock elapses (`RecoveryTimelockActive`). **Auth:**
escrow admin. Emits `recovery_executed`.

### Reads
- `get_attester(institution) -> Option<Address>` — current delegate, if any
- `get_grant(grant_id) -> Result<Grant, Error>`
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
  read as `Pending`
- `get_terms(grant_id) -> Result<Vec<Term>, Error>` — full term timeline
- `locked_amount(grant_id) -> Result<i128, Error>` — amount still in escrow
- `settleable(grant_ids) -> Result<Vec<u64>, Error>` — grants due for sweep
- `get_config() -> Result<Config, Error>` · `next_grant_id() -> u64`
- `is_token_allowed(token) -> bool` — allowlist membership
- `grants_by_sponsor(sponsor) -> Vec<u64>` — sponsor's grants in creation order
- `grants_by_institution(institution) -> Vec<u64>` — institution's grants in
  creation order

### Batch configuration
- `get_max_batch_size() -> Result<u32, Error>` returns the active limit
  (default 20).
- `set_max_batch_size(max_batch_size: u32) -> Result<(), Error>` updates it.
  **Auth:** escrow admin. Accepts 1..=100 (`MAX_BATCH_SIZE_CEILING`); zero or
  above the ceiling returns `InvalidBatchSize`.
- Both batched entrypoints (`sweep` and `settleable`) enforce the limit. The
  recommended batch size for each is 20; there is no `batch_attest` entrypoint
  in this contract.

## Upgrades

Both contracts can be upgraded in place, so a change to the interface does not
need new contract IDs and does not orphan escrowed grants. Upgrades are
admin-gated and delayed (option B in [issue #11](https://github.com/tetedu/tuitio-contract/issues/11)).

### `propose_upgrade(new_wasm_hash: BytesN<32>) -> Result<(), Error>`
Admin only. Records the hash and sets `executable_after` to now plus
`UPGRADE_TIMELOCK_SECS` (7 days). A new proposal replaces the old one and
restarts the clock. Emits `upgrade_proposed`.

### `cancel_upgrade() -> Result<(), Error>`
Admin only. Clears the pending proposal; `NoPendingUpgrade` if there is none.
Emits `upgrade_cancelled`.

### `apply_upgrade() -> Result<(), Error>`
Admin only. Fails with `NoPendingUpgrade`, or `UpgradeTimelockActive` before
`executable_after`. Otherwise replaces the contract code with the proposed hash
and emits `upgraded` with that hash. Only code changes: grant records, the
registry, and the tokens the escrow holds stay as they are.

### `pending_upgrade() -> Option<PendingUpgrade>`
Public. The pending hash and its earliest apply time.

**If you are a sponsor and disagree with a pending upgrade:** you have at least
seven days. Check `pending_upgrade()`, and if you object call `cancel_grant`
to take back every term that has not been settled (a term already attested or
disputed must be settled first). After the delay the admin can deploy any code,
so the delay is a warning period and an exit, not a guarantee; the admin key's
custody matters as much.

### Authorization audit

Every mutating entrypoint has an explicit authorisation rule. The tests in
`contracts/tuition-escrow/src/test.rs` present a valid signature from the
wrong party (or no signature at all) and assert that the call fails with no
state change. Authorisation failures trap as a host auth error, not as an
`EscrowError`.

| Entrypoint | Required signer |
|---|---|
| `initialize` | `admin` (the address being installed) |
| `create_grant` | `sponsor` |
| `attest_term` | the grant's `institution` |
| `dispute_term` | the grant's `sponsor` |
| `resolve_dispute` | escrow `admin` |
| `cancel_grant` | the grant's `sponsor` |
| `release_term` | none — permissionless by design |
| `sweep` | none — permissionless by design |

Read-only entrypoints require no signer.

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

Every state change emits a typed event (`registry_initialized`,
`escrow_initialized`, `institution_registered`, `grant_created`,
`grant_scheduled`, `term_attested`, `term_released`, `term_disputed`,
`dispute_resolved`, `term_refunded`, `grant_cancelled`, `grant_completed`,
`grant_pruned`,
`institution_verified`, `institution_suspended`, `payout_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`,
`attester_delegated`, `attester_revoked`). The indexer decodes these to build the read model; field
`grant_lifecycle_complete`, `grant_pruned`, `institution_verified`,
`institution_suspended`, `payout_updated`, `institution_contact_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`,
`operator_proposed`, `operator_proposal_cancelled`, `operator_changed`,

`upgrade_proposed`, `upgrade_cancelled`, `upgraded`).
`grant_lifecycle_complete` is the single terminal summary event for both
completion and cancellation, including `total_released`, `total_refunded`,
and `total_disputed`. The indexer decodes these to build the read model; field
`token_allowed`, `token_removed`, `institution_verified`,
`institution_suspended`, `payout_updated`, `admin_proposed`,
`admin_proposal_cancelled`, `admin_changed`). The indexer decodes these to build the read model; field
names in events are a public interface for downstream consumers.

## Contract spec snapshot

The escrow's exported `contractspecv0` interface is pinned by a golden snapshot
in `contracts/tuition-escrow/spec/tuition_escrow.contractspec.xdr.txt` and
checked by `contracts/tuition-escrow/tests/contract_spec_golden.rs`. Build the
wasm with `stellar contract build` before running `cargo test`. Any change to
the public interface fails the test with a readable diff. For an intentional
change, regenerate the snapshot with
`UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden`
and review the diff in the pull request.
