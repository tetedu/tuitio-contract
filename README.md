<p align="center">
  <img src="docs/banner.svg" alt="Tuitio" width="480">
</p>

# Tuitio · Smart Contracts

[![CI](https://github.com/tetedu/tuitio-contract/actions/workflows/ci.yml/badge.svg)](https://github.com/tetedu/tuitio-contract/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)
[![Network](https://img.shields.io/badge/network-Stellar%20testnet-7d00ff)](https://stellar.expert/explorer/testnet/contract/CCJ7LTVWVJQJOHAZKJWXDM5RSTSRVUQ2VC4ANB7UWCLSHBRUMIHBBJMU)

**Run it:** `./scripts/demo.sh` runs the full grant lifecycle on testnet with one command; see [How to run](#how-to-run-judges-start-here).
**Live app:** <https://tuitio-frontend.vercel.app> (Stellar testnet, Freighter wallet)

**Soroban contracts that hold a student's tuition in escrow and release it to a verified institution, one academic term at a time.**

The problem: education money sent across borders leaks. A sponsor pays for a
term of school; the money arrives as general household cash and gets spent on
something more urgent. Tuitio binds the funds to the institution itself — the
student is recorded for attribution but can never touch the principal, and the
only address that can ever be paid is the school's registered payout address.

## How it works

Two contracts, one dependency:

1. **`institution-registry`** — answers one question: *is this address a
   legitimate tuition payee?* Registration is permissionless (records start
   `Pending`); only the registry admin promotes to `Verified`. Suspension
   blocks new grants and makes `payout_of` trap, so a suspended school cannot
   be paid. Administration itself hands over in two steps — `propose_admin`
   then `accept_admin` from the incoming address — so a mistyped address
   cannot strand the power to verify and suspend. An institution can
   `deactivate` itself. It then cannot be paid, and it can only register
   again, as a fresh `Pending` record, after a cooldown (30 days by default),
   so deactivating and re-registering cannot be used to shed its history.
2. **`tuition-escrow`** — holds funds and settles terms. Creating a grant
   transfers the **full commitment** (`term_amount × terms_total`) into the
   contract. The lifecycle per term:

```
Pending ──attest──▶ Attested ──(dispute window closes)──▶ Released
                        │                                    ▲
                     dispute                              resolve
                        ▼                                    │
                     Disputed ──────────── admin ─────────────┘
```

- **Attesting moves no money.** It starts a dispute window (7 days by default
  on testnet, or an optional per-grant override between 1 hour and 90 days).
  This is deliberate: the institution both attests and gets paid, which is a
  real conflict of interest — the window plus sponsor dispute plus registry
  suspension are what constrain it.
- **Release is permissionless** once the window closes, so nobody can stall an
  owed payment by withholding a signature. `sweep` settles a batch of due
  grants in one transaction; entries that are not due — or whose institution
  has since been suspended — are skipped rather than failing the batch. The
  read-only `settleable` view applies the identical eligibility test, so a
  keeper can pre-filter a batch down to the grants that will actually settle
  before paying for a `sweep`.
- **Settlement is lazy as well as batched.** Soroban has no timers, so a due
  term is released by the next interaction that touches it: `release_term`,
  `sweep`, or the institution's own `attest_term`, which settles the previous
  term before accepting the next one. A disputed term is never auto-released,
  however long it sits.
- **Sponsors can extend a grant** with `extend_grant`, which funds more terms
  on the same grant id instead of fragmenting the student's funding history.
  It follows the cancellation rule: refused while a term is attested or
  disputed, so a grant's economics never shift under an open claim.
- **Institutions carry an on-chain reputation**, derived only from escrow-
  reported history: timeliness of attestations, dispute rate, and completed
  grants, scored 0–1000 by `reputation()` on the registry. The registry trusts
  one escrow address, set by its admin, so no caller can submit a score.
- **Batches are bounded.** Each batch entrypoint accepts at most the
  configured `max_batch_size` entries (20 by default, and the hard ceiling);
  the admin can lower it with `set_max_batch_size`.
- **Renewals clone a grant.** `clone_grant` opens a new grant with the same
  term amount, term count, token and beneficiary as an existing one, funded
  fresh from the new sponsor. Only the sponsor and institution change.
- **Cancellation** refunds every unsettled term, and is refused while a term
  is attested or disputed — the sponsor cannot pull funds out from under an
  open claim.
- **Emergency recovery** is a last-resort, timelocked admin path
  (`propose_recovery` → timelock → `execute_recovery`) for grants wedged by an
  external failure such as a frozen token. Proposing emits `recovery_proposed`
  and moves no funds; during the delay (at least 7 days) the sponsor can
  object and cancel via `cancel_recovery`.

- **Scheduled grants** (`create_scheduled_grant`) suit stipend-style
  disbursement with no milestone to verify. Each term unlocks at a fixed
  ledger timestamp instead of by attestation, then releases through the same
  permissionless `release_term` / `sweep` path, in order, to the same verified
  payout address.

Integrating from JavaScript or Go? See the
[integration guide](docs/pages/integration-guide.md). Auditing? Start with
[`audit/`](audit/).

## Term lifecycle sequence

The diagram below walks through one term and highlights which party must
authorise each transition.

```mermaid
sequenceDiagram
    participant S as Sponsor
    participant I as Institution
    participant E as Tuition escrow
    participant A as Escrow admin
    participant R as Institution registry

    S->>E: create_grant (sponsor auth) funds term_amount * terms_total
    E->>R: payout_of(institution) rejects when suspended
    E-->>S: grant Active, term 0 Pending
    I->>E: attest_term (institution auth, no funds move)
    E-->>I: term Attested, dispute window opens until release_after

    alt Sponsor disputes before release_after
        S->>E: dispute_term (sponsor auth)
        E-->>S: term Disputed
        A->>E: resolve_dispute (escrow admin auth)
        alt Institution payout
            E->>I: transfer term_amount
            E-->>A: term Released, grant advances
        else Sponsor refund
            E->>S: refund term_amount
            E-->>A: term Refunded, grant advances
        end
    else Release after the dispute window
        S->>E: release_term (permissionless once now >= release_after)
        E->>I: transfer term_amount via registered payout
        E-->>S: term Released, grant advances
    end

    Note over S,E: sweep settles a batch of eligible grants; settleable previews eligibility and registry suspension skips payout
    alt Sponsor cancels while current term is Pending
        S->>E: cancel_grant (sponsor auth)
        E->>S: refund term_amount * remaining_terms
        E-->>S: grant Cancelled
    end
    Note over S,E: The grant becomes Completed when its final term settles
```

## How to run (judges start here)

**One command, real testnet transactions, no secrets, no Rust needed:**

```bash
git clone https://github.com/tetedu/tuitio-contract && cd tuitio-contract
./scripts/demo.sh
```

Requirements: the [Stellar CLI](https://developers.stellar.org/docs/tools/cli/install-cli)
(v23 or newer), `curl`, and `sha256sum` or `shasum`. No environment variables
are needed. It takes about 4–5 minutes, mostly waiting for testnet ledgers and
one 30-second dispute window. It works on Linux, macOS and Git Bash on Windows.

What it does, and checks after every step:

1. Creates throwaway accounts (admin, school, sponsor, student, token issuer)
   and funds them from friendbot. The keys live in a temp directory that is
   deleted on exit.
2. Deploys a **fresh** registry and escrow from the WASM already uploaded to
   testnet, and prints both contract IDs.
3. Issues TUSD, a test dollar, as a classic Stellar asset with its Stellar
   Asset Contract, the same shape as USDC on mainnet.
4. Onboards the school through staged KYB: register → submit documents →
   review → verify.
5. **Grant A, the happy path.** The sponsor locks 3 terms × 500 TUSD. The school
   attests enrolment with an evidence hash. An early release is refused
   (`DisputeWindowOpen`). After the window, anyone releases the term and 500
   TUSD reaches the school. The student drops out, the sponsor cancels, and
   the 1,000 TUSD of unearned terms comes back.
6. **Grant B, the dispute path.** The school attests, the sponsor disputes, and
   the admin rules for the sponsor, who gets a full refund. The escrow ends
   holding 0.

It finishes by printing every transaction hash with a stellar.expert link and
writes `demo-receipt.json`.

| Variable | Default | Purpose |
|---|---|---|
| `DISPUTE_WINDOW` | `30` | seconds a sponsor has to dispute an attestation |
| `BUILD` | `0` | `1` builds the contracts from this checkout and deploys those bytes instead (needs Rust 1.96 + `wasm32v1-none`) |
| `STELLAR_RPC_URL`, `STELLAR_NETWORK_PASSPHRASE`, `FRIENDBOT_URL` | testnet | point at another network, such as a local quickstart (CI does this on every PR) |

**Check that the on-chain code is this source.** The deployed bytes are the
`contract-artifacts` that CI builds on Linux with Rust 1.96 and Stellar CLI
27.0.0. The **Reproducible build verification** job rebuilds them from source on
every pull request and compares the result with the manifest and with the
bytecode fetched from testnet. To reproduce it with the same toolchain:

```bash
stellar contract build --locked --out-dir out && sha256sum out/*.wasm
# 0d9fb0c70583fb73987863b7b4e9e7a8d88df77d7ed3340d035fa1b076db1d40  out/institution_registry.wasm
# 3eac6168f3f404675b94aaeb768c63c6f293622d29067f7b70292cfffa0d3104  out/tuition_escrow.wasm
```

Those are the WASM hashes the contracts below run
(`stellar contract info interface --wasm-hash <hash> --network testnet` reads
them back).

### Verified run on testnet

Recorded in [`deployments/demo-receipt-testnet.json`](deployments/demo-receipt-testnet.json)
from a run on 2026-12-30:

| Contract | ID |
|---|---|
| institution-registry | [`CD6UI6FXQ2OM23EJBJNR7ORHV7UQWDSMQNFM2X4LJAME7YP2ZJ5TOD2M`](https://stellar.expert/explorer/testnet/contract/CD6UI6FXQ2OM23EJBJNR7ORHV7UQWDSMQNFM2X4LJAME7YP2ZJ5TOD2M) |
| tuition-escrow | [`CCV6TUWRYXAUHCGEVTNVRHKKRM3WEFNEDM7D3RLO3ZNMF43XADVMWKTD`](https://stellar.expert/explorer/testnet/contract/CCV6TUWRYXAUHCGEVTNVRHKKRM3WEFNEDM7D3RLO3ZNMF43XADVMWKTD) |
| TUSD token (SAC) | [`CC26I4XQYEA3O2MGOLGZ4YDTC2CD47MUIKPTRDAKFC2OGBOVDBBN7KVJ`](https://stellar.expert/explorer/testnet/contract/CC26I4XQYEA3O2MGOLGZ4YDTC2CD47MUIKPTRDAKFC2OGBOVDBBN7KVJ) |

| Step | Transaction |
|---|---|
| deploy institution-registry | [`695382d61de8…`](https://stellar.expert/explorer/testnet/tx/695382d61de8510adf031e507b58f10bfc19946a3930ed40c56521a24ed6fff4) |
| deploy tuition-escrow | [`4ba86b50fe39…`](https://stellar.expert/explorer/testnet/tx/4ba86b50fe39b0b45154468a057f5075013c07e81617ee1c894b0c6d6639f4af) |
| registry.initialize | [`18107aca69e8…`](https://stellar.expert/explorer/testnet/tx/18107aca69e811fc4c3c018ac4a95b30061f8b843bf3c6e8aeae5196c37953a4) |
| escrow.initialize | [`9b7dde013d7d…`](https://stellar.expert/explorer/testnet/tx/9b7dde013d7d6da902e0eb6fe06c8097fbcffe18bdb4cf94f9845b5d34a84386) |
| registry.set_escrow | [`f26fd8564c1a…`](https://stellar.expert/explorer/testnet/tx/f26fd8564c1a9d5bfbfbeec57f94a43ac74a4eeeba7a520eb27219ba5a07d17f) |
| deploy TUSD asset contract | [`0710e4e667b3…`](https://stellar.expert/explorer/testnet/tx/0710e4e667b327f99865215decdb96fd583670d8281308bc6fbecfd187d68896) |
| sponsor trusts TUSD | [`20974dc363f2…`](https://stellar.expert/explorer/testnet/tx/20974dc363f214da6371dc9170f1a50736f5f91a26956575353f2a175262e73f) |
| school trusts TUSD | [`c4e1471cf204…`](https://stellar.expert/explorer/testnet/tx/c4e1471cf204ba0f6eb21377e9e91341970cd5bedf22a959c28a4ef4533ef897) |
| issue 2,000 TUSD to sponsor | [`1cd8d5a342f7…`](https://stellar.expert/explorer/testnet/tx/1cd8d5a342f710e87774d2d34734a17e739a74ad85ab9afa35b72cd0d2aad180) |
| escrow.allow_token | [`5014c587ecb8…`](https://stellar.expert/explorer/testnet/tx/5014c587ecb896643c4111304e0447c64d9bab73a4674b5c59189e168d13cbb9) |
| registry.register | [`3649c8e15076…`](https://stellar.expert/explorer/testnet/tx/3649c8e1507655f1c4bba2111cd72638e4451d66ab773de8cdcab84847dbc8a4) |
| registry.submit_documentation | [`5fefc5dc64a9…`](https://stellar.expert/explorer/testnet/tx/5fefc5dc64a9949784d90726976e02dd569c71c88032a261f97db00c9f52f5ad) |
| registry.begin_verification | [`b90db411c702…`](https://stellar.expert/explorer/testnet/tx/b90db411c7027589b43148372937208590e60709d50b73adf5a2c017bb94a11c) |
| registry.verify | [`363f5559a421…`](https://stellar.expert/explorer/testnet/tx/363f5559a4211f63ac2cccd3154ac998505bacd6760444065261d0446bc188ac) |
| escrow.create_grant (A) | [`41039da2a67a…`](https://stellar.expert/explorer/testnet/tx/41039da2a67a58c5520c49be7aa0fdf27d9c1472f0b5febc10cf46d9d94ada33) |
| escrow.attest_term (A, term 1) | [`fa732d6f9e16…`](https://stellar.expert/explorer/testnet/tx/fa732d6f9e165c6ee83a35956c9ca3da962d839cf9274551b505ac75baef6f07) |
| escrow.release_term (A, term 1) | [`f0f4021ee25b…`](https://stellar.expert/explorer/testnet/tx/f0f4021ee25bced0b943ed7e717431b92ad572f11afd0f5da4041b78348a0ec2) |
| escrow.cancel_grant (A) | [`8a284ca009fa…`](https://stellar.expert/explorer/testnet/tx/8a284ca009faf98ad67c1191e0d5ff67b2e25764e46671258fa84964cacc054c) |
| escrow.create_grant (B) | [`1689f75f4e2a…`](https://stellar.expert/explorer/testnet/tx/1689f75f4e2af23074ca8a23ca20166c34565ff85ade945d3f84b139eae057ed) |
| escrow.attest_term (B) | [`17bab10c5126…`](https://stellar.expert/explorer/testnet/tx/17bab10c512624dc3e472a535c0d83c4b35483e190276cd06c89d1341e4d5ed6) |
| escrow.dispute_term (B) | [`d402e1a742c4…`](https://stellar.expert/explorer/testnet/tx/d402e1a742c44c6e3f527ea72e83c522e199011c212334e4969abcae821b350d) |
| escrow.resolve_dispute (B, refund) | [`e7434c17f37a…`](https://stellar.expert/explorer/testnet/tx/e7434c17f37acce9a76b7bfcce53cf4ebcfce4bbb60103589f75ee0a81dc45e9) |

### The app deployment

The [web app](https://tuitio-frontend.vercel.app) and the
[indexer](https://github.com/tetedu/tuitio-backend) use a long-lived instance
built from the same WASM. It allows native XLM, so a Freighter wallet funded by
friendbot can act as a sponsor. Its dispute window is 300 s, and it has one
verified demo institution, `GDU4KGU64HVECQAHX47JGU54QU4TQY66GJGYAFZAYTUGHM7UTX6HUUVK`.

| Contract | ID | WASM hash |
|---|---|---|
| institution-registry | [`CCNTDFXVFQDEEQNEAO6XVJKFZJVXJ6RWMXPGH47C6WU727QENTD2NT4X`](https://stellar.expert/explorer/testnet/contract/CCNTDFXVFQDEEQNEAO6XVJKFZJVXJ6RWMXPGH47C6WU727QENTD2NT4X) | `0d9fb0c70583fb73987863b7b4e9e7a8d88df77d7ed3340d035fa1b076db1d40` |
| tuition-escrow | [`CCJ7LTVWVJQJOHAZKJWXDM5RSTSRVUQ2VC4ANB7UWCLSHBRUMIHBBJMU`](https://stellar.expert/explorer/testnet/contract/CCJ7LTVWVJQJOHAZKJWXDM5RSTSRVUQ2VC4ANB7UWCLSHBRUMIHBBJMU) | `3eac6168f3f404675b94aaeb768c63c6f293622d29067f7b70292cfffa0d3104` |

Machine-readable: [`deployments/testnet-addresses.json`](deployments/testnet-addresses.json).
Read it without a key:

```bash
stellar contract invoke --network testnet --id CCJ7LTVWVJQJOHAZKJWXDM5RSTSRVUQ2VC4ANB7UWCLSHBRUMIHBBJMU \
  --source-account GDU4KGU64HVECQAHX47JGU54QU4TQY66GJGYAFZAYTUGHM7UTX6HUUVK --send no -- get_grant --grant_id 0
```

### What is finished, and what is not

Honest status, as the submission rules ask:

- **Done and exercised on testnet:** institution registry with staged KYB and
  suspension, grant escrow, attestation with evidence hashes, the dispute
  window, permissionless release and `sweep`, sponsor disputes and admin
  resolution, cancellation refunds, and the token allowlist. All of it runs in
  `demo.sh` and in the quickstart CI job on every pull request.
- **Implemented and unit-tested, not in the demo:** tiered dispute escalation
  (mediator, then admin, with a refund by default at the deadline),
  mutual-consent amendments, scheduled (stipend) grants, term dependencies,
  grant templates and cloning, archival, timelocked upgrades, timelocked
  emergency recovery, and the analytics views.
- **Not done:** no security audit (the threat model and known limitations are
  in [`audit/`](audit/)). Mainnet is not deployed. Institution verification is
  a manual admin decision, with no KYB provider behind it. The escrow admin is
  a single address. For multi-party control, make it a Stellar multisig
  account; see the note in `lib.rs`.
- **Escrow size:** 120,711 bytes optimized, against Soroban's 131,072-byte
  limit. CI refuses any size budget above the network limit.

## Quick start

Requires Rust 1.96 with the `wasm32v1-none` target and Stellar CLI 27.0.0.

```bash
stellar contract build      # wasm artifacts into target/; the golden spec test reads them
cargo test                              # unit + property + golden spec tests, both contracts
./scripts/build_contracts.sh            # optimized wasm + spec JSON
python3 scripts/check_wasm_size.py      # enforce config/wasm-budgets.json
python3 scripts/generate_api_reference.py --check
python3 scripts/verify_wasm_hashes.py --build-source --fetch-onchain
SOURCE=my-key ./scripts/deploy_testnet.sh   # deploy + initialize, in order
```

The escrow's exported contract spec is pinned by a golden snapshot at
`contracts/tuition-escrow/spec/tuition_escrow.contractspec.xdr.txt`. An
intentional public-interface change fails `cargo test` with a readable diff;
regenerate the snapshot with
`UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden`
and review the result.

Or use the one-command targets in the `justfile` / `Makefile` (identical
recipes either way; run `just` or `make` to list them):

```bash
just build        # stellar contract build
just test         # cargo test
just fmt          # cargo fmt --all
just clippy       # cargo clippy --all-targets -- -D warnings
just check        # fmt-check + clippy + test + build, as CI runs them
just optimize     # stellar contract build --optimize
SOURCE=my-key just deploy   # deploy + initialize, in order
just clean        # cargo clean
```

`make build`, `make test`, … work the same. Deploy settings come from the
environment: `SOURCE` (Stellar CLI identity, default `tuitio-deployer`),
`NETWORK` (default `testnet`), and `DISPUTE_WINDOW` (seconds, default
`604800`).

The registry deploys **before** the escrow: the escrow stores the registry
address at initialization and cross-calls it on every grant creation.

## CI and deployments

Every pull request runs formatting, clippy, the Rust test suite, the CI tooling
tests, a canonical optimized build, WASM size-budget checks, API-reference
drift checks, and reproducible-build plus deployed-hash verification. Merging a
pull request into `main` deploys the same artifacts to Stellar testnet and
records the verified addresses in `deployments/testnet-addresses.json`. The
workflow never targets mainnet.

See [CI and testnet deployments](docs/pages/ci-and-deployments.md) for the
checks, required GitHub secrets, local commands, and recovery steps. Promoting a
tested commit to mainnet is a manual procedure with its own address
bookkeeping: see the
[testnet-to-mainnet promotion runbook](docs/pages/mainnet-promotion.md).

## Repository layout

```
contracts/institution-registry/   verification of tuition payees
contracts/tuition-escrow/         grant lifecycle and fund custody
justfile / Makefile               one-command build/test/deploy targets
config/wasm-budgets.json          committed size budget per contract
scripts/build_contracts.sh        canonical optimized build + spec JSON
scripts/check_wasm_size.py        size-budget enforcement
scripts/verify_wasm_hashes.py     reproducible build + on-chain hash checks
scripts/generate_api_reference.py generated API reference
scripts/deploy_testnet.sh         ordered deploy, verify, record
deployments/testnet-addresses.json authoritative testnet manifest
deployments/testnet.json          legacy v0.2.0 deployment record
docs/pages/api-reference.md       generated API reference
```

## Related repositories

- [`tuitio-backend`](https://github.com/tetedu/tuitio-backend) — Go indexer and REST API serving the indexed read model
- [`tuitio-frontend`](https://github.com/tetedu/tuitio-frontend) — Next.js web app with Freighter wallet actions

## Maintainers

| Name | Role | Contact |
|---|---|---|
| [temieehade-coder](https://github.com/temieehade-coder) | Maintainer | temieehade@gmail.com |

## Contributing

Issues labeled `Stellar Wave` are part of the [Drips Wave](https://www.drips.network/wave/stellar)
program and carry point values. See [CONTRIBUTING.md](CONTRIBUTING.md). The
contracts are **unaudited** — see [SECURITY.md](SECURITY.md).

## License

Apache-2.0. See [LICENSE](LICENSE).

## Threat model

See the [threat model](docs/pages/threat-model.md) for every privileged action and its limits.
