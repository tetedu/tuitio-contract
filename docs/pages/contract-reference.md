# Smart contract reference

Both contracts are deployed on Stellar testnet. Errors are `contracterror`
enums; values below are the on-chain codes. Every code, the exact condition
that raises it, and the recommended client handling are listed in
[Error reference](#error-reference).

## institution-registry

Errors: `AlreadyInitialized=1, NotInitialized=2, NotAdmin=3,
InstitutionNotFound=4, InstitutionExists=5, InvalidStatus=6, InvalidMetadata=7,
NoPendingAdmin=8` — see [Error reference](#registry-errors) for causes and
handling.

### `initialize(admin: Address) -> Result<(), Error>`
Sets the registry admin. Callable once. **Auth:** none (deployment-time).

### `register(caller: Address, payout: Address, name: String, country: String) -> Result<(), Error>`
Self-register as an institution, starting `Pending`. `name` is 1–128 bytes;
`country` is exactly 2 bytes (ISO alpha-2). **Auth:** `caller`. Emits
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
admin address. Emits `payout_updated`.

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
Read. Returns `{admin, payout, name, country, status, registered_at}`.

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
SettlementInFlight=16, InvalidDisputeWindow=17, BatchTooLarge=18` — see
[Error reference](#escrow-errors) for causes and handling.

### `initialize(admin: Address, registry: Address, dispute_window: u64) -> Result<(), Error>`
Configure the escrow. `admin` resolves disputes (separate role from the
registry admin by design). `dispute_window` is in seconds and must be
non-zero. **Auth:** none (deployment-time).

### `create_grant(sponsor, beneficiary, institution, token_id, term_amount: i128, terms_total: u32) -> Result<u64, Error>`
Creates a grant and pulls `term_amount × terms_total` from the sponsor into
the contract. Rejects unverified institutions, non-positive amounts, zero
terms, and overflow. **Auth:** `sponsor`. Emits `grant_created`. Returns the
grant id.

### `attest_term(grant_id: u64, term_index: u32) -> Result<(), Error>`
The institution attests a completed term. Only the grant's *next* term is
accepted. Moves no funds; starts the dispute window. **Auth:** the grant's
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
grant's sponsor. Emits `grant_cancelled`.

### `prune(grant_ids: Vec<u64>) -> Result<u32, Error>`
Permissionlessly removes the persistent grant records for completed or
cancelled grants, returning the number removed. Active grants and unknown ids
are skipped. Accepts at most 20 ids per call; larger batches return
`BatchTooLarge`. Per-term records expire through their existing storage TTL.
Pruned grant and term views are no longer available, so indexers should retain
the emitted event history. Emits `grant_pruned` once per removed grant.

### Reads
- `get_grant(grant_id) -> Result<Grant, Error>`
- `get_term(grant_id, term_index) -> Result<Term, Error>` — unattested terms
  read as `Pending`
- `locked_amount(grant_id) -> Result<i128, Error>` — amount still in escrow
- `get_config() -> Result<Config, Error>` · `next_grant_id() -> u64`

## Error reference

Every failure a caller can observe as a `contracterror` value, with the exact
condition that raises it and what a client should do about it. Codes are part
of the on-chain ABI and are never renumbered.

Checked order matters when one call can fail several ways: the first failing
check in the function wins. For example `create_grant` rejects `InvalidAmount`
before it consults the registry, so a zero amount reports `InvalidAmount` even
for an unverified institution.

### Escrow errors

`EscrowError` in `tuition-escrow`.

| Code | Error | Raised when | Client handling |
|---|---|---|---|
| 1 | `AlreadyInitialized` | `initialize` is called while the escrow config already exists. | Initialisation is one-shot. Read `get_config` to confirm the deployed settings and do not retry — a second call means the deploy script ran twice. |
| 2 | `NotInitialized` | `create_grant`, `attest_term`, `release_term`, `sweep`, `settleable`, `dispute_term`, `resolve_dispute`, `cancel_grant`, or `get_config` runs before `initialize` (no config stored). | Initialise the escrow first; every dependent call needs the config. Retrying after initialisation succeeds. `get_grant`, `get_term`, `get_terms`, `locked_amount` and `next_grant_id` do not read the config, but no grant can exist yet either. |
| 3 | `GrantNotFound` | The grant id has no stored record: `get_grant`, `get_term`, `get_terms`, `locked_amount`, `attest_term`, `release_term`, `dispute_term`, `resolve_dispute`, `cancel_grant`. `sweep` and `settleable` skip unknown ids instead of failing. | The id does not exist. Ids start at `0` and come from `grant_created` events or `next_grant_id`. Do not retry; refresh the id from the indexer. |
| 4 | `TermNotFound` | `term_index >= grant.terms_total` in `attest_term`, `release_term`, `dispute_term`, `resolve_dispute`, or `get_term`. | Read the grant and use an index in `0 .. terms_total`. Attest and settle only `next_term`. |
| 5 | `InstitutionNotVerified` | `create_grant` when the registry's `is_verified` returns `false` for `institution` — unknown, `Pending`, or `Suspended`. | Have the institution register and the registry admin verify it. Check `is_verified` before building the transaction. |
| 6 | `InvalidAmount` | `create_grant` with `term_amount <= 0`. | Pass a positive `i128` in the token's smallest unit (XLM has 7 decimals, so `500000000` = 50 XLM). |
| 7 | `InvalidTermCount` | `create_grant` with `terms_total == 0`. | Fund at least one term. |
| 8 | `GrantNotActive` | `attest_term`, `release_term`, `dispute_term`, `resolve_dispute`, or `cancel_grant` on a grant that is `Cancelled` or `Completed`. | The grant is closed; there is nothing left to settle. Read `get_grant` and stop. `locked_amount` returns `0` for these instead of erroring. |
| 9 | `TermNotPending` | `attest_term` when the stored term is no longer `Pending` — already `Attested`, `Disputed`, `Released`, or `Refunded`. | Attest each term exactly once, and only the grant's `next_term`. Read `get_term` to see where the term stands. |
| 10 | `TermNotAttested` | `release_term` or `dispute_term` when the term is not `Attested` (`Pending`, `Disputed`, `Released`, or `Refunded`). | Attest the term first. A `Released` or `Refunded` term is final, so stop; a `Disputed` term is settled by the admin via `resolve_dispute`. |
| 11 | `TermNotDisputed` | `resolve_dispute` when the term is not `Disputed`. | Only resolve after `dispute_term` has frozen the term. Read the term status first. |
| 12 | `OutOfOrderTerm` | `attest_term` with `term_index != grant.next_term`. | Attest `next_term`. Earlier terms must be released or refunded before the grant advances. |
| 13 | `DisputeWindowOpen` | `release_term` while the ledger timestamp is below `term.release_after`. | Wait until `release_after` from `get_term` / the `term_attested` event. `settleable` lists grants that are due right now. |
| 14 | `DisputeWindowClosed` | `dispute_term` at or after `term.release_after`. | Too late to dispute: the term is owed to the institution. Let `release_term` or `sweep` pay it, or dispute a later term. |
| 15 | `Overflow` | `term_amount * terms_total` in `create_grant`, or `term_amount * remaining_terms` in `cancel_grant` / `locked_amount`, exceeds `i128::MAX`. | Reduce the per-term amount or the term count; split the commitment across several grants. |
| 16 | `SettlementInFlight` | `cancel_grant` while the current term is not `Pending` — in practice `Attested` or `Disputed`, since a released or refunded term has already advanced the grant. | The institution has an open claim. Wait for release or for the admin to resolve the dispute, then cancel. |
| 17 | `InvalidDisputeWindow` | `initialize` with `dispute_window == 0`. | Deploy with a non-zero window; testnet uses `604800` (7 days). A zero window would let attestation and release happen atomically. |
| 18 | `BatchTooLarge` | `sweep` or `settleable` with more than `MAX_SWEEP` (20) grant ids. | Chunk into batches of at most 20. `settleable` enforces the same cap, so its output can be passed straight back to `sweep`. |

### Registry errors

`RegistryError` in `institution-registry`.

| Code | Error | Raised when | Client handling |
|---|---|---|---|
| 1 | `AlreadyInitialized` | `initialize` is called while the admin key already exists. | One-shot. Read `admin()` to confirm the configured address; do not retry. |
| 2 | `NotInitialized` | `register`, `verify`, `suspend`, `propose_admin`, `cancel_admin_proposal`, or `admin()` runs before `initialize` (no admin stored). `accept_admin` returns it only if the admin key was removed. | Initialise the registry before use. Retrying after initialisation succeeds. `get_institution`, `payout_of`, `is_verified`, `update_payout`, `list`, `count` and `pending_admin` do not check initialisation. |
| 3 | `NotAdmin` | Never returned by the current implementation. Admin-only calls authorise through `require_auth`, so a wrong signer fails as a host auth trap instead. | Treat a failed simulation on `verify`, `suspend`, `propose_admin`, `cancel_admin_proposal` as "wrong signer" and compare the signer with `admin()`. Do not branch on code `3`. |
| 4 | `InstitutionNotFound` | `get_institution`, `payout_of`, `update_payout`, `verify`, or `suspend` for an address with no record. | Register the institution first. `is_verified` is the non-erroring predicate for "does this address exist and is it verified". |
| 5 | `InstitutionExists` | `register` from an address that already has a record, whatever its status. | One record per address. Use `update_payout` to rotate the payout address; there is no re-registration. |
| 6 | `InvalidStatus` | `verify` on an already `Verified` institution; `suspend` on a `Pending` or `Suspended` one; `payout_of` for anything other than `Verified`. | Read `get_institution` and act on the current status. Only `Verified` institutions have a payable `payout_of`. |
| 7 | `InvalidMetadata` | `register` with an empty `name`, a `name` longer than `MAX_NAME_LEN` (128 bytes), or a `country` that is not exactly `COUNTRY_LEN` (2 bytes, ISO 3166-1 alpha-2). | Validate name and country client-side before submitting. |
| 8 | `NoPendingAdmin` | `accept_admin` or `cancel_admin_proposal` when no handover is outstanding. | Check `pending_admin()` first; `propose_admin` starts a handover, `cancel_admin_proposal` withdraws it. |

### Non-`contracterror` failures

Some failures have no code in the tables above because they surface as a trap
rather than a returned `Result` error:

- **Authorisation.** `require_auth` failures abort the call. The transaction
  must be signed by the address the function names: `caller` for `register`,
  `sponsor` for `create_grant` and `cancel_grant`, the grant's `institution`
  for `attest_term`, the grant's `sponsor` for `dispute_term`, the escrow
  `admin` for `resolve_dispute`, the registry `admin` for `verify`, `suspend`,
  `propose_admin` and `cancel_admin_proposal`, the institution's own admin for
  `update_payout`, and the proposed admin for `accept_admin`. Sign with the
  wrong key and the call traps with an auth error, not with `NotAdmin`.
- **Token transfers.** `create_grant`, `release_term`, `sweep`,
  `resolve_dispute` and `cancel_grant` call the token contract's `transfer`.
  An insufficient balance or missing allowance traps with the token contract's
  own error. Check the sponsor's balance before `create_grant` and the token
  contract's auth requirements before the settlement calls.
- **Cross-contract `payout_of`.** `release_term` and `resolve_dispute` fetch
  the payout address before paying, so an institution that became `Suspended`
  or was never registered after attestation traps the whole call with the
  registry's `InvalidStatus` (6) or `InstitutionNotFound` (4). `sweep` and
  `settleable` use `try_payout_of` instead and skip those grants, which is why
  a suspended institution's term is not released by a batch. The remedy is the
  same either way: the sponsor disputes and the escrow admin refunds with
  `resolve_dispute(..., release = false)`.

## Events

Every state change emits a typed event (`registry_initialized`, `escrow_initialized`, `institution_registered`,
`grant_created`, `term_attested`, `term_released`, `term_disputed`,
`dispute_resolved`, `term_refunded`, `grant_cancelled`, `grant_completed`,
`grant_pruned`,
`institution_verified`, `institution_suspended`, `payout_updated`,
`admin_proposed`, `admin_proposal_cancelled`, `admin_changed`). The indexer decodes these to build the read model; field
names in events are a public interface for downstream consumers.
