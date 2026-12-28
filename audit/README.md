# Security audit preparation package

This folder is the starting point for anyone auditing the Tuitio contracts.
It is meant to get an auditor from a fresh clone to the questions that matter
in an hour, not a week.

> **Status: unaudited.** Everything deployed is on Stellar testnet. See
> [SECURITY.md](../SECURITY.md) for disclosure.

| Document | What it answers |
|---|---|
| [scope.md](scope.md) | What is in scope, every entrypoint, who can call it, and where trust boundaries are crossed |
| [invariants.md](invariants.md) | The properties the contracts claim to uphold, where each is enforced, and which tests check it |
| [known-limitations.md](known-limitations.md) | Accepted limitations, and the areas where we most want an auditor's attention, ranked |

## The system in one paragraph

A **sponsor** escrows tuition for a **beneficiary** (a student) at an
**institution**. `tuition-escrow` holds the full commitment from the moment a
grant is created, and releases it one term at a time, only to the payout
address that `institution-registry` holds for a `Verified` institution. A
term releases either after the institution **attests** it and a sponsor
**dispute window** passes, or, for a **scheduled grant**, once a fixed unlock
timestamp passes. Disputes are settled by an escrow **admin**. The registry
has its own admin, who verifies and suspends institutions. Institutions can
**deactivate** themselves and must wait out a cooldown before registering
again. The beneficiary can never receive funds.

## Reproducing the build and tests

Requires Rust 1.96 (pinned in `rust-toolchain.toml`) with the
`wasm32v1-none` target, and the Stellar CLI 27+ for deployment.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test                                   # unit + property tests, both contracts
cargo build --release --target wasm32v1-none # or: stellar contract build
```

The release profile in the workspace `Cargo.toml` sets
`overflow-checks = true`, so arithmetic overflow traps instead of wrapping in
the deployed wasm as well as in tests.

## Suggested reading order

1. [`../docs/pages/how-it-works.md`](../docs/pages/how-it-works.md). The
   protocol in prose.
2. `contracts/tuition-escrow/src/lib.rs`. The module docs state the threat
   model ("the attestation conflict, stated plainly"). Then
   `create_grant` → `attest_term` → `release_term` → `sweep` → `dispute_term`
   → `resolve_dispute` → `cancel_grant`, then the scheduled-grant paths.
3. `contracts/institution-registry/src/lib.rs`. A smaller state machine whose
   main output is `payout_of`.
4. `contracts/tuition-escrow/src/property_test.rs`. The conservation and
   ordering invariants, under random action sequences.
5. [known-limitations.md](known-limitations.md), to see what we already know.

## Pinning the audited revision

An audit should name a single commit. Record it here when one is scheduled:

| Field | Value |
|---|---|
| Commit | _to be filled in when the audit is scheduled_ |
| Testnet deployment audited | see [`deployments/testnet.json`](../deployments/testnet.json) |
| wasm hashes | `stellar contract build`, then `sha256sum target/wasm32v1-none/release/*.wasm` |

The contracts are **not upgradeable**: there is no `update_current_contract_wasm`
call anywhere. A fix ships as a new deployment with new contract IDs, so the
audited wasm hash is exactly what runs at the audited address.

## Keeping this package current

A pull request that adds or changes an entrypoint, an auth check, a storage
key or an invariant should update the matching document here, in the same PR.
