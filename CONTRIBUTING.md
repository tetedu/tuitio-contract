# Contributing to tuitio-contract

Thanks for considering a contribution. Issues labeled **Stellar Wave** are
part of the [Drips Wave](https://www.drips.network/wave/stellar) program and
carry point values (Trivial 100 / Medium 150 / High 200) — solving them earns
a share of the wave's reward pool.

## Setup

Stack: Rust / Soroban (soroban-sdk 27, wasm32v1-none), plus Python 3 for the CI
tooling.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --locked
python3 -m unittest discover -s scripts/tests -v
./scripts/build_contracts.sh
python3 scripts/check_wasm_size.py
python3 scripts/generate_api_reference.py --check
python3 scripts/verify_wasm_hashes.py --build-source --fetch-onchain
```

All checks must pass before a PR is reviewable. The last command needs network
access to Stellar testnet RPC; CI runs it on every pull request.

### WASM size budgets

`config/wasm-budgets.json` caps each optimized artifact. If a legitimate change
needs more room, edit the budget in the same PR, update `baseline_bytes` to the
measured size, and explain the increase in the PR description. Do not bump a
budget just to make CI green.

### Generated API reference

`docs/pages/api-reference.md` is generated from the contract spec JSON. After a
contract change run:

```bash
./scripts/build_contracts.sh
python3 scripts/generate_api_reference.py
```

Commit the regenerated file. CI fails when it drifts from the built contracts.
Do not hand-edit the generated page.

### Testnet deployments

Deployment happens automatically after a pull request merges into `main`. Do not
commit addresses by hand. See
[docs/pages/ci-and-deployments.md](docs/pages/ci-and-deployments.md) for the
required secrets, local deployment steps, and recovery procedures.

## Workflow

1. Comment on the issue you want to take, so work isn't duplicated.
2. Branch from `main`: `feat/short-description` or `fix/short-description`.
3. Keep PRs scoped to one issue. Conventional commit style
   (`feat(scope): …`, `fix(scope): …`, `test: …`, `docs: …`).
4. PRs require a passing CI run and one approval before merging.

`CHANGELOG.md` is regenerated from `feat`, `fix`, `test`, and `docs` commits
on each push to `main`. Pushing a `v*` tag creates a GitHub release with
generated notes for that version.

## Code expectations

- Match the existing style of the file you are touching.
- New contract functions need tests covering the failure paths, not just the
  happy path. New API endpoints need handler tests. New UI needs to typecheck
  and lint clean.
- No secrets in code or config — everything network-specific goes through
  environment variables.

## Reporting security issues

Do **not** open a public issue for security problems. See [SECURITY.md](SECURITY.md).
