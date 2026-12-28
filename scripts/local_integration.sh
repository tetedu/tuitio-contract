#!/usr/bin/env bash
# Starts a pinned stellar-quickstart container, builds both contracts and runs
# the end-to-end lifecycle smoke test against it.
#
# Requirements: Docker (running), cargo with the wasm32v1-none target, and
# stellar CLI 30.x on PATH (or STELLAR_BIN).
#
# Usage:
#   ./scripts/local_integration.sh
#   QUICKSTART_PORT=8001 ./scripts/local_integration.sh
#   DOCKER="sudo docker" ./scripts/local_integration.sh
#
# The container is removed on exit, including failures.
set -euo pipefail

DOCKER="${DOCKER:-docker}"
STELLAR_BIN="${STELLAR_BIN:-stellar}"
# stellar/quickstart:latest as of 2026-12-17. Pin the multi-arch digest so the
# protocol and bundled RPC only change when this line is updated.
QUICKSTART_IMAGE="${QUICKSTART_IMAGE:-stellar/quickstart@sha256:f71acf58972277966ca954ae24c8cec4c028b1dd7e0ee2d588d50e099e6ae14c}"
# The image defaults to its newest protocol; pin it to match the CLI and keep
# the test reproducible.
QUICKSTART_PROTOCOL="${QUICKSTART_PROTOCOL:-30}"
QUICKSTART_PORT="${QUICKSTART_PORT:-8000}"
QUICKSTART_NAME="${QUICKSTART_NAME:-tuitio-quickstart-$$}"
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-180}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
RPC_URL="http://localhost:${QUICKSTART_PORT}/rpc"
HORIZON_URL="http://localhost:${QUICKSTART_PORT}"
FRIENDBOT_URL="${HORIZON_URL}/friendbot"

log() { printf '\n==> %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
cleanup() {
  local status="$1"
  if [ "$status" -ne 0 ]; then
    printf '\n==> quickstart container logs (last 200 lines)\n' >&2
    $DOCKER logs --tail 200 "$QUICKSTART_NAME" >&2 2>&1 || true
  fi
  $DOCKER rm -f "$QUICKSTART_NAME" >/dev/null 2>&1 || true
}
trap 'status=$?; cleanup "$status"' EXIT

command -v "${DOCKER%% *}" >/dev/null 2>&1 || fail "docker not found; start Docker or set DOCKER"
command -v "$STELLAR_BIN" >/dev/null 2>&1 || fail "stellar CLI not found; install 30.1.0 or set STELLAR_BIN"
command -v cargo >/dev/null 2>&1 || fail "cargo not found; install the Rust 1.96 toolchain"

if curl -sS -o /dev/null --max-time 2 "$HORIZON_URL" 2>/dev/null; then
  fail "something already serves $HORIZON_URL; stop it or set QUICKSTART_PORT"
fi

log "Starting $QUICKSTART_IMAGE (protocol $QUICKSTART_PROTOCOL) on port $QUICKSTART_PORT"
$DOCKER rm -f "$QUICKSTART_NAME" >/dev/null 2>&1 || true
$DOCKER run -d --name "$QUICKSTART_NAME" -p "${QUICKSTART_PORT}:8000" \
  "$QUICKSTART_IMAGE" --local --protocol-version "$QUICKSTART_PROTOCOL" \
  --enable core,horizon,rpc --limits testnet >/dev/null

log "Waiting for RPC health at $RPC_URL"
deadline=$((SECONDS + HEALTH_TIMEOUT))
until curl -fsS --max-time 3 -X POST "$RPC_URL" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getHealth"}' 2>/dev/null \
  | grep -q '"status":"healthy"'; do
  [ "$SECONDS" -lt "$deadline" ] || fail "RPC did not become healthy within ${HEALTH_TIMEOUT}s"
  sleep 2
done
until curl -fsS --max-time 3 -o /dev/null "$HORIZON_URL" 2>/dev/null; do
  [ "$SECONDS" -lt "$deadline" ] || fail "Horizon did not become healthy within ${HEALTH_TIMEOUT}s"
  sleep 2
done
echo "    RPC and Horizon are healthy"

log "Building both contracts for wasm32v1-none"
cargo build --release --target wasm32v1-none --workspace

log "Running the lifecycle smoke test"
STELLAR_BIN="$STELLAR_BIN" \
  RPC_URL="$RPC_URL" \
  FRIENDBOT_URL="$FRIENDBOT_URL" \
  WASM_DIR="$ROOT/target/wasm32v1-none/release" \
  "$ROOT/scripts/local_smoke_test.sh"

log "Cleaning up"
