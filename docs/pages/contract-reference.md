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
NoPendingAdmin=8, EscrowNotSet=9`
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
Promote a `Pending` or `Suspended` institution to `Verified`. A `Deactivated`
institution is refused with `InvalidStatus`, so the admin cannot bypass its
cooldown. **Auth:** registry admin. Emits `institution_verified`.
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
Move a `Verified` institution to `Suspended`. Existing grants are untouched.
`is_verified` keeps returning `true` for a 24-hour appeal window, then rejects
new grants naming the institution. **Auth:** registry admin. Emits
`institution_suspended`.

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

### `cooldown() -> u64` · `reregister_after(institution: Address) -> Option<u64>`
Reads. The configured cooldown in seconds, and the earliest timestamp at which
a deactivated institution may register again (`None` when it is not
deactivated).

## tuition-escrow

Token-transfer entrypoints reject a re-entrant call with `Reentrancy=20`.
Term statuses are packed three bits per term in one bitmap entry per grant;
attested-term timestamps and evidence hashes live in one metadata entry.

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
InvalidEvidenceHash=19, TemplateNotFound=20, InvalidBatchSize=21,
DependencyNotReleased=22, GrantNotArchived=23, InvalidDependency=24`
InvalidEvidenceHash=19, Reentrancy=20`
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
non-zero. **Auth:** `admin` (the address being installed). The stored `Config`
also includes `max_batch_size`, initialised to `MAX_SWEEP` (20), which bounds
every batched entrypoint.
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
bytes when present. **Auth:** the institution's operator key in the
registry (see `operator_of`). Emits `term_attested`.
accepted. A suspended or unverified institution is rejected with
`InstitutionNotVerified` before any state changes. Moves no funds; starts the
dispute window. **Auth:** the grant's institution. Emits `term_attested`.

Before validating the attestation, the call settles the previous term if it is
already past its dispute window (lazy release), so a due term cannot block the
next attestation when nobody has called `sweep` or `release_term`. The
settlement is best effort and shares the exact eligibility and payment path of
those entry points: a term that is not due, disputed, or whose institution the
registry will not pay is left untouched, and the attestation then succeeds or
fails on its own merits.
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
cancelled grants, returning the number removed. Active grants and unknown ids
are skipped. Accepts at most 20 ids per call; larger batches return
`BatchTooLarge`. Per-term records and release schedules expire through their
existing storage TTL.
cancelled grants, returning the number removed. Unlike `archive` it keeps no
summary, so the event history becomes the only record. Active grants and
unknown ids are skipped. Accepts at most 20 ids per call; larger batches return
`BatchTooLarge`. Per-term records expire through their existing storage TTL.
are skipped. Accepts at most the configured `max_batch_size` ids per call
(20 by default); larger batches return `BatchTooLarge`. Per-term records expire
through their existing storage TTL.
Pruned grant and term views are no longer available, so indexers should retain
the emitted event history. Pruning also removes the grant id from its
beneficiary's grant index. Emits `grant_pruned` once per removed grant.
`BatchTooLarge`. The grant's packed term-state bitmap and term metadata are
removed with its grant record. Pruned grant and term views are no longer
available, so indexers should retain the emitted event history. Pruning also
removes the grant id from its beneficiary's grant index. Emits `grant_pruned`
once per removed grant.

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
  `total_released`, `total_refunded`, and `total_disputed` amounts. Released and
  refunded totals are derived from term records on read; disputed is stored
- `total_released(grant_id) -> Result<i128, Error>` ·
  `total_refunded(grant_id) -> Result<i128, Error>` ·
  `total_disputed(grant_id) -> Result<i128, Error>` — lazy cumulative totals
- `releasable_terms(grant_id) -> Result<u32, Error>` — terms still awaiting
  settlement; zero once the grant is completed or cancelled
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
  (default 15).
- `set_max_batch_size(max_batch_size: u32) -> Result<(), Error>` updates it.
  **Auth:** escrow admin. Accepts 1..=100 (`MAX_BATCH_SIZE_CEILING`); zero or
  above the ceiling returns `InvalidBatchSize`.
- Both batched entrypoints (`sweep` and `settleable`) enforce the limit. The
  default of 15 is sized for the contract-event budget, not the CPU budget:
  raising it is safe for compute but risks an oversized event set when a whole
  batch completes at once. There is no `batch_attest` entrypoint in this
  contract.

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
- `get_config() -> Result<Config, Error>` — includes `admin`, `registry`,
  `dispute_window`, `max_batch_size`
- `next_grant_id() -> u64`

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
`grant_lifecycle_complete`, `grant_archived`, `grant_pruned`,
`documentation_submitted`, `verification_started`, `institution_verified`,
`institution_suspended`, `payout_updated`, `institution_contact_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`,
`operator_proposed`, `operator_proposal_cancelled`, `operator_changed`,

`upgrade_proposed`, `upgrade_cancelled`, `upgraded`).
`grant_extended`, `sweep_skipped`, `grant_lifecycle_complete`, `grant_pruned`,
`institution_verified`, `institution_suspended`, `payout_updated`,
`institution_contact_updated`, `escrow_set`, `reputation_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`).
`batch_size_updated`).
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
