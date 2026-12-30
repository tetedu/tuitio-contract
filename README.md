<p align="center">
  <img src="docs/banner.svg" alt="Tuitio" width="480">
</p>

# Tuitio · Smart Contracts

[![CI](https://github.com/tetedu/tuitio-contract/actions/workflows/ci.yml/badge.svg)](https://github.com/tetedu/tuitio-contract/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)
[![Network](https://img.shields.io/badge/network-Stellar%20testnet-7d00ff)](https://stellar.expert/explorer/testnet/contract/CALP3P4LD7V5BQ2JSZTLR22CPHAZDUZM4CEJKS6HNXFB64YHI7WWWVFF)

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

**Check that the on-chain code is this source.** With Rust 1.96 and Stellar
CLI 28.1.0, which built the deployed bytes:

```bash
stellar contract build --locked --out-dir out && sha256sum out/*.wasm
# 50b92a52198644ae1f342cf47a68923aa4e2fd4b8b84d48c7ba755a6d0c85998  out/institution_registry.wasm
# ac8dc4239a2e614d1b6cdf67a71cfcdd6c7c9f889b4eacfbe99de14e0bd9371e  out/tuition_escrow.wasm
```

Those are the WASM hashes the contracts below run
(`stellar contract info interface --wasm-hash <hash> --network testnet` reads
them back).

### Verified run on testnet

Recorded in [`deployments/demo-receipt-testnet.json`](deployments/demo-receipt-testnet.json)
from a run on 2026-12-30:

| Contract | ID |
|---|---|
| institution-registry | [`CBS3QX3XVR5NEOPTI5RH2JLL5ZTDGBQVWZSFFAXEEBLF3ADR5UK27D3D`](https://stellar.expert/explorer/testnet/contract/CBS3QX3XVR5NEOPTI5RH2JLL5ZTDGBQVWZSFFAXEEBLF3ADR5UK27D3D) |
| tuition-escrow | [`CBN3R4QNQQDGILFBH46MQPAI2BMBJ27I7MHAFFNCAM5GFFU6ULMERKY2`](https://stellar.expert/explorer/testnet/contract/CBN3R4QNQQDGILFBH46MQPAI2BMBJ27I7MHAFFNCAM5GFFU6ULMERKY2) |
| TUSD token (SAC) | [`CBG4DAO4TT2K37BNZYXCKREQFRHU2C3GLWJWFU5VHXH5PMRZ3NY23YTY`](https://stellar.expert/explorer/testnet/contract/CBG4DAO4TT2K37BNZYXCKREQFRHU2C3GLWJWFU5VHXH5PMRZ3NY23YTY) |

| Step | Transaction |
|---|---|
| deploy institution-registry | [`5733ab42052b…`](https://stellar.expert/explorer/testnet/tx/5733ab42052bc189e8e28709a6bcb32e57316472dc500ce69d44d189948fa1ff) |
| deploy tuition-escrow | [`2e6558e159e7…`](https://stellar.expert/explorer/testnet/tx/2e6558e159e7d893918046d5b603d1cd50ed23ddf082f43723516d2921f75b47) |
| registry.initialize | [`97233a16c2fd…`](https://stellar.expert/explorer/testnet/tx/97233a16c2fd6b749a2c0c7ece7ca8cdebb8b3fe41d889511c4f4361948ca516) |
| escrow.initialize | [`43034e827300…`](https://stellar.expert/explorer/testnet/tx/43034e8273000dee84fcb7916fae2e179ba20dae25c3fb970ee626733e740f7a) |
| registry.set_escrow | [`3e4a3fac0412…`](https://stellar.expert/explorer/testnet/tx/3e4a3fac0412b7e1a1a0b573d348854a73bd8d13fadfc2ea9eb708a7cc395223) |
| deploy TUSD asset contract | [`93bc38c1a4e8…`](https://stellar.expert/explorer/testnet/tx/93bc38c1a4e8eb144e41b366d16d256fa49ff7264c763a18e25e6f85a89b003e) |
| sponsor trusts TUSD | [`7fe760b3c0bd…`](https://stellar.expert/explorer/testnet/tx/7fe760b3c0bdffb0d3a09ce763a8c8e76fc8f8174b85ee8d0fa71e5ed8401062) |
| school trusts TUSD | [`94041c154eec…`](https://stellar.expert/explorer/testnet/tx/94041c154eec6096fc2f7b71d26dd06efbd9bd1db4baa76a44c0d1a38e14734d) |
| issue 2,000 TUSD to sponsor | [`a60a51fd7839…`](https://stellar.expert/explorer/testnet/tx/a60a51fd78394389e9b9ed04c5a12b100d1b6a036be7f2ca501cbab0aa405ea9) |
| escrow.allow_token | [`f57cc6e48970…`](https://stellar.expert/explorer/testnet/tx/f57cc6e489706294b53b175213501a7b07cefbb2fddc30e14766be1e6f12cbad) |
| registry.register | [`31eb0b0dc910…`](https://stellar.expert/explorer/testnet/tx/31eb0b0dc9100512544bf10f49ca133b0d274f029add5984b15b2707af002801) |
| registry.submit_documentation | [`786b54ab35b8…`](https://stellar.expert/explorer/testnet/tx/786b54ab35b8a4f9dd1e4da8c714b7971b3f2f3bfaffe0670ad4714189f6ea3b) |
| registry.begin_verification | [`b1adec984011…`](https://stellar.expert/explorer/testnet/tx/b1adec984011fe69166cdc5e7e67beda9e5e10286a8aefdb2bedb2ff13f3f499) |
| registry.verify | [`7bb847f995ff…`](https://stellar.expert/explorer/testnet/tx/7bb847f995ff87b272a4f67342d15b5df1e885a61708fdcbe5f915d1e3a1a11c) |
| escrow.create_grant (A) | [`ae945f9fb7a2…`](https://stellar.expert/explorer/testnet/tx/ae945f9fb7a279169cd00fde86679aa4c9781573b17777100192f01edeba6234) |
| escrow.attest_term (A, term 1) | [`3b387a7b0b6d…`](https://stellar.expert/explorer/testnet/tx/3b387a7b0b6dd79ad4f91cbad491657ec5dc4dd3af5fffd38bb8101cb25f57c6) |
| escrow.release_term (A, term 1) | [`76752cf1aa7f…`](https://stellar.expert/explorer/testnet/tx/76752cf1aa7fc0e8336a4bb8929c0550b18a88552617cb88bf17a30a2a390537) |
| escrow.cancel_grant (A) | [`79a7f94c8d8e…`](https://stellar.expert/explorer/testnet/tx/79a7f94c8d8efe6499eb5f13705c125cef3c1dd0e7efbd54439922aac08602f8) |
| escrow.create_grant (B) | [`12b668f29bbb…`](https://stellar.expert/explorer/testnet/tx/12b668f29bbba22bc3672fbfe92c54aa18d46c095e55e3d1ade5a059a9785ec0) |
| escrow.attest_term (B) | [`9c2ecba6a8f7…`](https://stellar.expert/explorer/testnet/tx/9c2ecba6a8f7ebc21a47b04560d7b276f19689bcbc1390c490a65e4c6d374d8f) |
| escrow.dispute_term (B) | [`d10430793f02…`](https://stellar.expert/explorer/testnet/tx/d10430793f021205b227dc4ea63ce89a8c70482411bfaa23d0f8ad44339ef18d) |
| escrow.resolve_dispute (B, refund) | [`f9c10035a67d…`](https://stellar.expert/explorer/testnet/tx/f9c10035a67dff81e0073665869ca496e7f619f288d56bd7f9328f1801d00b4b) |

### The app deployment

The [web app](https://tuitio-frontend.vercel.app) and the
[indexer](https://github.com/tetedu/tuitio-backend) use a long-lived instance
built from the same WASM. It allows native XLM, so a Freighter wallet funded by
friendbot can act as a sponsor. Its dispute window is 300 s, and it has one
verified demo institution, `GDU4KGU64HVECQAHX47JGU54QU4TQY66GJGYAFZAYTUGHM7UTX6HUUVK`.

| Contract | ID | WASM hash |
|---|---|---|
| institution-registry | [`CDYFA47XELM66KKFGLWWZWZZ2FQSDWIXOMYLAYZF7HOIADT5NBAIGCAY`](https://stellar.expert/explorer/testnet/contract/CDYFA47XELM66KKFGLWWZWZZ2FQSDWIXOMYLAYZF7HOIADT5NBAIGCAY) | `50b92a52198644ae1f342cf47a68923aa4e2fd4b8b84d48c7ba755a6d0c85998` |
| tuition-escrow | [`CALP3P4LD7V5BQ2JSZTLR22CPHAZDUZM4CEJKS6HNXFB64YHI7WWWVFF`](https://stellar.expert/explorer/testnet/contract/CALP3P4LD7V5BQ2JSZTLR22CPHAZDUZM4CEJKS6HNXFB64YHI7WWWVFF) | `ac8dc4239a2e614d1b6cdf67a71cfcdd6c7c9f889b4eacfbe99de14e0bd9371e` |

Machine-readable: [`deployments/testnet-addresses.json`](deployments/testnet-addresses.json).
Read it without a key:

```bash
stellar contract invoke --network testnet --id CALP3P4LD7V5BQ2JSZTLR22CPHAZDUZM4CEJKS6HNXFB64YHI7WWWVFF \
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
