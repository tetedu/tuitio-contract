# Storage reference

Every ledger entry the two contracts write, keyed by `DataKey`, its storage
class, value schema, TTL policy and the entrypoints that touch it. The reference
tracks the code in `contracts/institution-registry/src/types.rs` and
`contracts/tuition-escrow/src/types.rs`.

Both contracts use **instance** and **persistent** storage. Neither uses
temporary storage. Instance keys live in the contract's single instance entry
and therefore share one TTL. Persistent keys are separate ledger entries with
independent TTLs.

This reference covers the data keys written by contract code. The uploaded wasm
code entry and the contract instance entry itself are created by
`stellar contract deploy` and are not written by either contract.

## TTL constants

Both contracts define identical policies:

| Constant | Ledgers | Approx. time at 5s close |
|---|---:|---:|
| `DAY_IN_LEDGERS` | 17,280 | 1 day |
| `INSTANCE_TTL_THRESHOLD` | 518,400 | 30 days |
| `INSTANCE_TTL_EXTEND` | 1,036,800 | 60 days |
| `ENTRY_TTL_THRESHOLD` | 518,400 | 30 days |
| `ENTRY_TTL_EXTEND` | 1,555,200 | 90 days |

The values are ledger counts, not seconds. A quickstart network closes a ledger
roughly every second, so wall-clock TTL there is shorter than on mainnet.
`extend_ttl(threshold, extend_to)` extends the entry only when its remaining TTL
is below `threshold`; the new TTL is `extend_to` ledgers from the current
ledger.

## Key coverage

| Contract | Key | Storage | Kind |
|---|---|---|---|
| `institution-registry` | `Admin` | instance | administrative |
| `institution-registry` | `PendingAdmin` | instance | administrative |
| `institution-registry` | `Institution(Address)` | persistent | institution record |
| `institution-registry` | `Count` | instance | accounting/index |
| `institution-registry` | `InstitutionAt(u32)` | persistent | index |
| `tuition-escrow` | `Config` | instance | configuration |
| `tuition-escrow` | `NextGrantId` | instance | accounting |
| `tuition-escrow` | `Grant(u64)` | persistent | grant record |
| `tuition-escrow` | `Term(u64, u32)` | persistent | term record |

That is all nine `DataKey` variants declared by the two contracts. Storage
access was audited with a search for every `DataKey::` use and every
`storage().instance()`, `storage().persistent()` and `storage().temporary()`
call.

## institution-registry

### `Admin`

- **Identifier:** `DataKey::Admin`, instance, variant 0.
- **Schema:** `Address`. The registry administrator that verifies and suspends
  institutions and can propose a successor.
- **TTL:** Instance TTL only. Extended to 60 days whenever `bump_instance` runs.
- **Read by:** `initialize` (`has` check), `register` (`require_init`),
  `verify`, `suspend`, `propose_admin`, `cancel_admin_proposal`,
  `accept_admin` (all through `require_admin`), and `admin`.
- **Written by:** `initialize` (set), `accept_admin` (replace with
  `PendingAdmin`).
- **Deleted by:** never.

### `PendingAdmin`

- **Identifier:** `DataKey::PendingAdmin`, instance, variant 1.
- **Schema:** `Address`. An invited successor that has not accepted yet. The
  value is absent when no handover is in flight.
- **TTL:** Instance TTL only; extended when `bump_instance` runs.
- **Read by:** `pending_admin`, `cancel_admin_proposal` (`pending_or_err`),
  `accept_admin` (`pending_or_err`).
- **Written by:** `propose_admin` (set, overwriting an existing invitation).
- **Deleted by:** `cancel_admin_proposal` and `accept_admin` (remove).

### `Institution(Address)`

- **Identifier:** `DataKey::Institution(address)`, persistent, variant 2. The
  key is the institution's controlling address; it is not a sequential id.
- **Schema:**

  ```rust
  struct Institution {
      admin: Address,          // same address as the key; authorises payout changes
      payout: Address,         // receives tuition transfers
      name: String,            // 1..=128 bytes
      country: String,         // exactly 2 bytes (ISO 3166-1 alpha-2)
      status: InstitutionStatus,
      registered_at: u64,      // ledger timestamp at registration
  }

  enum InstitutionStatus { Pending = 0, Verified = 1, Suspended = 2 }
  ```

- **TTL:** 30-day threshold, 90-day extension. Extended on every successful
  read through `load` and every write through `store`.
- **Read by:** `register` (`has` existence check), `verify` (`load`), `suspend`
  (`load`), `update_payout` (`load`), `get_institution` (`load`), `payout_of`
  (`load`), `is_verified` (`load`). The escrow also reads it indirectly through
  `is_verified` in `create_grant` and through `payout_of`/`try_payout_of` in
  `release_term`, `resolve_dispute`, `sweep` and `settleable`.
- **Written by:** `register` (create as `Pending`), `verify` (status →
  `Verified`), `suspend` (status → `Suspended`), `update_payout`
  (`payout` replaced).
- **Deleted by:** never. Suspension is a status change, not a delete.

### `Count`

- **Identifier:** `DataKey::Count`, instance, variant 3.
- **Schema:** `u32`. Number of institutions ever registered, including
  `Pending` and `Suspended` ones.
- **TTL:** Instance TTL only; extended when `bump_instance` runs.
- **Read by:** `register`, `list`, `count`.
- **Written by:** `initialize` (set to 0), `register` (set to `count + 1`).
- **Deleted by:** never.

### `InstitutionAt(u32)`

- **Identifier:** `DataKey::InstitutionAt(position)`, persistent, variant 4.
  `position` is a zero-based registration position, not an id.
- **Schema:** `Address`. The institution controlling address registered at that
  position.
- **TTL:** 30-day threshold, 90-day extension. Extended by `register` on write
  and by `list` on read.
- **Read by:** `list` (positions `start..min(start + limit, count)`).
- **Written by:** `register` (appends at `Count` before incrementing it).
- **Deleted by:** never. Positions are append-only and never reused, so pages
  stay stable.

## tuition-escrow

### `Config`

- **Identifier:** `DataKey::Config`, instance, variant 0.
- **Schema:**

  ```rust
  struct Config {
      admin: Address,        // resolves disputes
      registry: Address,     // institution-registry contract
      dispute_window: u64,   // seconds, non-zero
  }
  ```

- **TTL:** Instance TTL only; extended when `bump_instance` runs.
- **Read by:** `initialize` (`has` guard), `get_config`, and every entrypoint
  that calls `config()`: `create_grant`, `attest_term`, `release_term`,
  `sweep`, `dispute_term`, `resolve_dispute`, `cancel_grant`, `settleable`.
  The views `get_grant`, `get_term`, `get_terms`, `locked_amount` and
  `next_grant_id` do not read it.
- **Written by:** `initialize` (set once).
- **Deleted by:** never.

### `NextGrantId`

- **Identifier:** `DataKey::NextGrantId`, instance, variant 1.
- **Schema:** `u64`. Monotonic id to allocate on the next `create_grant`.
- **TTL:** Instance TTL only; extended when `bump_instance` runs.
- **Read by:** `create_grant`, `next_grant_id`.
- **Written by:** `initialize` (set to 0), `create_grant` (set to
  `grant_id + 1`).
- **Deleted by:** never.

### `Grant(u64)`

- **Identifier:** `DataKey::Grant(grant_id)`, persistent, variant 2.
- **Schema:**

  ```rust
  struct Grant {
      sponsor: Address,
      beneficiary: Address,   // attribution only; never a payee
      institution: Address,   // key into registry Institution(address)
      token: Address,         // SEP-41 token contract
      term_amount: i128,      // smallest token unit per term
      terms_total: u32,
      next_term: u32,         // 0..=terms_total
      status: GrantStatus,
      created_at: u64,        // ledger timestamp
  }

  enum GrantStatus { Active = 0, Completed = 1, Cancelled = 2 }
  ```

- **TTL:** 30-day threshold, 90-day extension. Extended by `get_grant_or_err`
  on every successful read and by `put_grant` on every write.
- **Read by:** `attest_term`, `release_term`, `sweep`, `dispute_term`,
  `resolve_dispute`, `cancel_grant`, `get_grant`, `get_term`, `get_terms`,
  `settleable`, `locked_amount`. `create_grant` only writes a new grant; it
  reads `NextGrantId` to choose the id.
- **Written by:** `create_grant` (create `Active`), `release_term`, `sweep`
  and `resolve_dispute` (via `advance`, bumping `next_term` and completing the
  grant), `cancel_grant` (status → `Cancelled`).
- **Deleted by:** never.

### `Term(u64, u32)`

- **Identifier:** `DataKey::Term(grant_id, term_index)`, persistent, variant 3.
- **Schema:**

  ```rust
  struct Term {
      status: TermStatus,
      attested_at: u64,     // 0 until attested
      release_after: u64,   // attested_at + dispute_window, 0 until attested
  }

  enum TermStatus {
      Pending = 0,
      Attested = 1,
      Disputed = 2,
      Released = 3,
      Refunded = 4,
  }
  ```

- **TTL:** 30-day threshold, 90-day extension, applied only by `put_term` on
  write. `load_term` reads without extending TTL.
- **Absent by default:** `create_grant` does not write terms. `load_term`
  returns `Term { Pending, 0, 0 }` when the key is missing, so a pending term
  costs no storage until it is attested.
- **Read by:** `attest_term`, `release_term`, `sweep`, `dispute_term`,
  `resolve_dispute`, `cancel_grant` (current term only), `get_term`,
  `get_terms` (every index), `settleable` (current term only).
- **Written by:** `attest_term` (create/set `Attested`), `release_term` and
  `sweep` (set `Released`), `dispute_term` (set `Disputed`),
  `resolve_dispute` (set `Released` or `Refunded`). `cancel_grant` does not
  write a term.
- **Deleted by:** never.

## TTL extension points

| Contract | Bumps instance TTL | Extends persistent entries |
|---|---|---|
| `institution-registry` | `initialize`, `register`, `propose_admin`, `cancel_admin_proposal`, `accept_admin`, `store` (called by `verify`, `suspend`, `update_payout`) | `load` and `store` extend `Institution`; `register` and `list` extend `InstitutionAt` |
| `tuition-escrow` | `initialize`, `create_grant` | `get_grant_or_err` and `put_grant` extend `Grant`; `put_term` extends `Term` |

Consequences worth knowing:

- View calls do not bump the instance TTL. A long period with only views, or
  only escrow settlement calls, lets the instance entry age toward expiry; it is
  bumped by the operations listed above.
- `Term` entries are extended only when written. Repeated reads through
  `get_terms` do not extend them.
- The registry's `is_verified`/`payout_of` calls from the escrow extend the
  institution record, because they go through `load`.

## Relationships and dependencies

- `Config.registry` points at the `institution-registry` contract. Grant
  creation checks `is_verified`; releases check `payout_of`, falling back to
  `try_payout_of` in `sweep`/`settleable` so one suspended institution cannot
  block a batch.
- `Grant.institution` is the same `Address` used as the
  `Institution(Address)` key in the registry. Suspending or deregistering the
  registry record does not modify any `Grant`; it only blocks future payouts.
- `Term(grant_id, term_index)` is a child of `Grant(grant_id)`.
  `term_index` is always `< Grant.terms_total`. Terms are created lazily on
  first attestation.
- `InstitutionAt(position) -> Address -> Institution(Address)`. `Count` equals
  the number of positions; positions are append-only, so `list` pages remain
  stable.
- `PendingAdmin` is independent of `Admin` until `accept_admin` swaps them in
  one transaction.
- `NextGrantId` is monotonic. Every id in `0..NextGrantId` has a `Grant` entry,
  because the counter is incremented only after the grant is stored.
- Escrow accounting is derived, not stored: `locked_amount` computes
  `term_amount * (terms_total - next_term)` for active grants, and actual token
  balances live in the SEP-41 token contract. There is no separate balance key
  in either contract.
- The only deletion anywhere is `PendingAdmin` on cancel/accept. Persistent
  records are never deleted.

## Upgrade and layout conventions

Neither contract exposes an upgrade entrypoint, and `deployments/testnet.json`
records that v0.1.0 had to be redeployed rather than upgraded. Storage
compatibility is therefore a redeployment concern, not an in-place migration:

- `DataKey` is a `#[contracttype]` enum; its variant order is part of the
  encoded key. Reordering or removing a variant changes the on-chain encoding.
- Value structs and enums are `#[contracttype]`; changing field order or enum
  discriminants changes the stored XDR.
- Any such change requires a new deployment, a documented migration path for
  off-chain indexers, and an update to this reference and the contract spec
  golden snapshot.
