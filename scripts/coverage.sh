#!/usr/bin/env bash
# Test coverage gate: fails when line coverage of the contract code drops below
# COVERAGE_MIN_LINES, so missing tests cannot slip in unnoticed.
#
# Requires `cargo-llvm-cov` and the `llvm-tools-preview` component:
#   rustup component add llvm-tools-preview
#   cargo install cargo-llvm-cov --locked
#
# Baseline when the gate was introduced: 98.21% lines. The committed threshold
# leaves a small margin for refactors while still catching untested additions.
set -euo pipefail

cd "$(dirname "$0")/.."

MIN_LINES="${COVERAGE_MIN_LINES:-97}"

# Test modules are executed by definition, so their own coverage says nothing
# about whether the contracts are covered. Everything else counts.
IGNORE='(^|/)(test|.*_test)\.rs$'

cargo llvm-cov --workspace \
  --ignore-filename-regex "$IGNORE" \
  --fail-under-lines "$MIN_LINES" \
  "$@"
