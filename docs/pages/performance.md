# Performance benchmarks

The escrow has two read/batch shapes that grow with user input: `get_terms`
for a grant with many terms, and `sweep` for a batch of grants. The
integration test `contracts/tuition-escrow/tests/max-size-benchmark.rs`
measures both with Soroban's host cost estimator and asserts that each call
fits inside Stellar mainnet's per-invocation resource limits.

## Methodology

- Environment: Soroban SDK 27.0.6 test host with
  `EnvTestConfig { capture_snapshot_at_drop: false }` and
  `env.cost_estimate().budget().reset_unlimited()`, so the measured values are
  the full invocation cost rather than the default test budget.
- `get_terms`: a single grant with 100 terms, which is used as the high-end
  grant size because the contract does not currently cap `terms_total`. One
  term is attested before reading the full timeline.
- `sweep`: as many grants as the contract's default `max_batch_size` reports
  (15), each with two terms and the first term attested. The ledger timestamp is advanced past the
  dispute window before calling `sweep`.
- Run with:

```bash
cargo test -p tuition-escrow --test max-size-benchmark -- --nocapture
```

The test prints the CPU instruction and memory byte costs for each call and
fails if either exceeds Stellar mainnet's limits of 400,000,000 CPU
instructions and 41,943,040 memory bytes.

## Observed costs

| Call | CPU instructions | CPU limit used | Memory bytes | Memory limit used |
| --- | ---: | ---: | ---: | ---: |
| `get_terms` (100 terms) | 5,440,788 | 1.36% | 1,265,149 | 3.02% |
| `sweep` (15 grants) | 15,063,993 | 3.77% | 3,525,756 | 8.41% |

Both operations use well under 10% of the mainnet per-invocation budget in
this benchmark, leaving headroom for larger term lists and batch entries when
the issuer or sponsors also pay their own transaction footprint.

## Regression ceilings

The test also asserts generous ceilings around the observed costs so a future
change that unexpectedly increases work per item fails CI:

- `get_terms` (100 terms): CPU <= 10,000,000, memory <= 2,500,000 bytes.
- `sweep` (default batch): CPU <= 26,000,000, memory <= 5,000,000 bytes.

These ceilings are not protocol limits; they are early-warning guards for
this benchmark shape. Update them alongside the documented numbers when the
contract intentionally changes the cost profile.

## Per-entrypoint resource baseline

`contracts/tuition-escrow/tests/resource_baseline.rs` measures every exported
entrypoint once on a deterministic native fixture after
`budget().reset_unlimited()`. The committed baseline in
`contracts/tuition-escrow/tests/resource_baseline.tsv` records the CPU
instructions and memory bytes for each call. Normal `cargo test` runs assert
that:

- every wasm-exported entrypoint has a benchmark scenario and baseline row;
- no baseline row is missing or extra;
- actual CPU instructions and memory bytes stay within 10% of the baseline.

Because it is an ordinary integration test it runs in CI on every pull request.
Native contract calls do not model wasm execution, so read the numbers as a
relative regression guard rather than an absolute mainnet estimate.

Regenerate the baseline after an intentional cost change and include the
updated file in the same review:

```bash
UPDATE_RESOURCE_BASELINE=1 cargo test -p tuition-escrow --test resource_baseline
```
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
