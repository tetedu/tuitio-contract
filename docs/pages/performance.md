# Resource limits and benchmarks

Soroban charges for an invocation in modelled CPU instructions, memory, and
ledger-entry reads and writes, not elapsed time. Both contracts are small enough
that every operation fits comfortably inside a single mainnet transaction, but
two operations scale with a caller-supplied size:

| Operation | Scaling input | Bound |
|---|---|---|
| `tuition-escrow::get_terms` | a grant's `terms_total` | one ledger-entry read per term |
| `tuition-escrow::sweep` | batch length | `MAX_SWEEP = 20` |

The measurements below come from the SDK's own invocation meter
(`Env::cost_estimate().resources()`), not estimates. They run as ordinary tests
so CI checks them on every pull request.

## Running the benchmarks

```bash
cargo build --release --target wasm32v1-none -p tuition-escrow
cargo test -p tuition-escrow resource_benchmark -- --nocapture
```

Each test builds a real registry and Stellar Asset Contract, performs the
operation once at its maximum size, then asserts every resource dimension
against the mainnet limits. The test environment enforces those limits by
default, so an over-budget invocation fails before the assertions run.

The fixture consumes the test environment's root CPU budget, so each test calls
`budget().reset_unlimited()` immediately before the measured call. Invocation
resource limits stay enabled; only the artificial whole-test CPU cap is lifted.
The meter does not model transaction size or the wasm VM's instantiation and
execution, so treat the numbers as host-side lower bounds.

## Mainnet limits

Snapshot from `soroban-sdk` 27.0.6's `InvocationResourceLimits::mainnet()`
(2026-07-10). Current values are published on
[Stellar Lab](https://lab.stellar.org/network-limits).

| Resource | Limit |
|---|---:|
| CPU instructions | 400,000,000 |
| Memory | 41,943,040 bytes |
| Ledger entries (read + write footprint) | 400 |
| Disk read entries | 200 |
| Write entries | 200 |
| Disk read bytes | 200,000 |
| Write bytes | 132,096 |
| Contract event bytes | 16,384 |

## `get_terms` at the maximum grant size

`terms_total` has no on-chain cap: `create_grant` only rejects zero and i128
overflow. The real ceiling is the transaction footprint. `get_terms` touches the
instance entry, the grant and one entry per term, so a single call can return at
most `400 - 2 = 398` terms. A 398-term grant is creatable, and its full timeline
is exactly at the footprint limit. A larger grant is still creatable, but a
single `get_terms` call cannot return the whole timeline under mainnet limits.

Measured on a 398-term grant (one storage lookup per term; unattested terms read
as `Pending`):

| Resource | Measured | Limit | Used |
|---|---:|---:|---:|
| CPU instructions | 50,821,462 | 400,000,000 | 12.71% |
| Memory | 8,948,702 B | 41,943,040 B | 21.34% |
| Ledger entries | 400 | 400 | 100% |
| Disk read bytes | 0 | 200,000 | 0% |
| Write entries / bytes | 0 | 200 / 132,096 | 0% |

Remaining headroom is 349,178,538 instructions and 32,994,338 bytes of memory,
but zero ledger entries: the 398-term read is the largest full timeline one
transaction can carry. Paginating the view would raise that ceiling; it is not
needed for the multi-year grants this protocol targets (a twelve-term degree
uses 14 of 400 entries).

## `sweep` at `MAX_SWEEP`

Measured on 20 active grants, each with two terms, its first term attested and
past the dispute window, so all 20 settle:

| Resource | Measured | Limit | Used |
|---|---:|---:|---:|
| CPU instructions | 8,849,770 | 400,000,000 | 2.21% |
| Memory | 1,542,338 B | 41,943,040 B | 3.68% |
| Ledger entries | 89 | 400 | 22.25% |
| — memory reads | 46 | — | — |
| — disk reads | 1 | 200 | 0.5% |
| — writes | 42 | 200 | 21% |
| Disk read bytes | 92 | 200,000 | 0.05% |
| Write bytes | 14,368 | 132,096 | 10.88% |
| Contract event bytes | 8,720 | 16,384 | 53.22% |

Remaining headroom: 391,150,230 instructions, 40,400,702 bytes of memory, 311
ledger entries, 158 write entries, 117,728 write bytes and 7,664 event bytes.
The tightest dimension is emitted events, still at roughly half the budget, so
`MAX_SWEEP = 20` is deliberately conservative.

## If a benchmark fails

A failure means a change pushed an operation past a mainnet limit, or past the
measured shape the ceiling assumes. Do not relax the assertion or the network
limits. Investigate the regression: an extra storage read, an extra cross-contract
call or a larger event payload is the usual cause. If a larger limit is genuinely
required, document why and keep the measured evidence with the change.
