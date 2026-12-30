# AGENTS.md

Instructions for agents and reviewers who need to build, run or verify this
repository.

## Run the demo (one command)

```bash
./scripts/demo.sh
```

- Needs: Stellar CLI v23+ (tested with 28.1.0 and 30.1.0), `curl`, and
  `sha256sum` or `shasum`. No Rust, no secrets, no environment variables.
- Runs about 4–5 minutes against Stellar **testnet**. It deploys a fresh
  registry and escrow, then runs a release path and a dispute path. It prints
  every transaction hash and writes `demo-receipt.json`.
- It exits non-zero, with `FAIL: <step>`, on the first transaction or balance
  check that does not match.
- Optional: `BUILD=1` builds from source first (Rust 1.96 + `wasm32v1-none`),
  and `DISPUTE_WINDOW=<seconds>` sets the dispute window (default 30).

## Build and test

```bash
rustup target add wasm32v1-none
cargo test --locked                         # all unit, property and integration tests
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo fmt --all -- --check
stellar contract build --locked --out-dir out   # optimized WASM; sha256 = on-chain hash
python3 scripts/check_wasm_size.py          # size budgets (never above the 128 KiB network limit)
python3 scripts/storage_layout.py --check
```

The quickstart CI job (`scripts/local_integration.sh`, which needs Docker)
runs `demo.sh` with `BUILD=1` against a local network.

## Where things are

- `contracts/institution-registry`: who may be paid (KYB, suspension, reputation).
- `contracts/tuition-escrow`: grants, terms, attestation, disputes, settlement.
- `deployments/testnet-addresses.json`: the app deployment used by the web app
  and the indexer.
- `deployments/demo-receipt-testnet.json`: the last recorded `demo.sh` run.
- `docs/pages/api-reference.md`: generated from the contract spec. Regenerate it
  with `python3 scripts/generate_api_reference.py`.
- `audit/`: threat model and known limitations.

## Conventions

- Error discriminants are published ABI. Never renumber an existing code.
- A public-interface change must update the golden spec:
  `UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden`.
- Doc comments are compiled into the WASM spec, so editing one changes the
  WASM hash. Redeploy after any change under `contracts/`.
