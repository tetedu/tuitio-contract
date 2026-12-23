# Contributing to tuitio-contract

Thanks for considering a contribution. Issues labeled **Stellar Wave** are
part of the [Drips Wave](https://www.drips.network/wave/stellar) program and
carry point values (Trivial 100 / Medium 150 / High 200) — solving them earns
a share of the wave's reward pool.

## Setup

Stack: Rust / Soroban (soroban-sdk 27, wasm32v1-none).

```bash
cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test
```

All three checks must pass before a PR is reviewable.

Two lighter checks keep the documentation honest and run in CI as well:

```bash
python3 scripts/check_invariants.py                              # spec <-> source <-> docs
python3 -m unittest discover -s scripts/release -p 'test_*.py'   # release tooling
```

## Coverage

CI also gates line coverage of the contract code. Run the same gate locally:

```bash
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --locked
./scripts/coverage.sh
```

The script fails when line coverage drops below the threshold in
`scripts/coverage.sh` (currently 97%, baseline 98.21%). Override it for a
one-off run with `COVERAGE_MIN_LINES=95 ./scripts/coverage.sh`. Test modules
are excluded from the figure — they run on every invocation, so their own
coverage measures nothing.

## Invariants

Critical properties — balance conservation, the term state machine, authorization
— are recorded in [`spec/invariants.toml`](spec/invariants.toml) with their
enforcement points marked `INVARIANT[...]` in the contract source. If you change
a state transition, a transfer or an authorization check, update the matching
invariant and run the checker. See the
[invariants page](docs/pages/invariants.md) for the format. These are reviewed
statements, not proofs.

## Releasing

Releases are cut by pushing a `vMAJOR.MINOR.PATCH` tag; the workflow derives the
release notes from Conventional Commit messages and publishes the WASM, contract
specs and changelog. The full process, including tag protection and the
local dry run, is in the [releasing page](docs/pages/releasing.md).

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
