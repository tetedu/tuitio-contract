# Sweep resource budget

`sweep` settles at most `MAX_SWEEP = 20` grants per transaction. Each entry
reads a grant and a term, calls the registry for the payout address, transfers
tokens, and writes the updated term and grant back. The cap was measured, not
guessed.

## Measured cost at the cap

`contracts/tuition-escrow/src/test.rs` has
`test::sweep_at_batch_cap_fits_within_network_limits`. It creates 20 active
grants, attests term 0 for each, advances past the dispute window, sweeps all
20, and reads `env.cost_estimate().resources()`.

Measured in the test host (soroban-sdk 27.0.6, 2026-12-23):

| Resource | Full sweep (20 grants) | Mainnet limit | Headroom |
|---|---:|---:|---:|
| CPU instructions | 8,868,161 | 400,000,000 | ~97.8% |
| Memory (bytes) | 1,550,366 | 41,943,040 (40 MiB) | ~96.3% |
| Ledger read entries (in-memory) | 46 | 400 | ~88.5% |
| Disk read entries (restored) | 1 | 200 | ~99.5% |
| Write entries | 42 | 200 | ~79% |

The limits are written as constants in the test and cited from the Stellar
network limits snapshot in `InvocationResourceLimits::mainnet()`
(`soroban-sdk` 27.0.6, `src/testutils/cost_estimate.rs`), which points to
<https://lab.stellar.org/network-limits> and
`stellar network settings --network mainnet`. The test fails if any measured
value exceeds its constant.

These numbers come from the Rust test host, not from Wasm execution on a real
ledger. The SDK notes that test overhead and Wasm execution are not identical,
so treat the values as a lower-bound estimate with margin. The test runs with
no network access.

## Should `MAX_SWEEP` change?

No. A full batch leaves over 75% headroom on every dimension, and write entries
are the tightest at about 21% of the limit. Raising the cap would push write
entries toward 200 before CPU or memory becomes a concern, so there is no need
to raise it. Keep 20 unless a future change adds significant per-entry storage
writes; re-measure with this test if that happens.
