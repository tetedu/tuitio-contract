#!/usr/bin/env bash
# End-to-end lifecycle smoke test against a running Stellar network.
#
# Deploys both contracts and the native Stellar Asset Contract, registers and
# verifies an institution, creates and funds a grant, attests a term, waits for
# the dispute window and sweeps the payout. Every call goes through the network
# RPC; nothing is mocked.
#
# Prerequisites:
#   * stellar CLI 27.x on PATH (or STELLAR_BIN)
#   * wasm built: cargo build --release --target wasm32v1-none --workspace
#   * a reachable RPC and friendbot
#
# Usage:
#   ./scripts/local_smoke_test.sh
#   RPC_URL=http://localhost:8001/rpc FRIENDBOT_URL=http://localhost:8001/friendbot \
#     ./scripts/local_smoke_test.sh
#
# scripts/local_integration.sh starts quickstart and sets these for you.
set -euo pipefail

STELLAR_BIN="${STELLAR_BIN:-stellar}"
NETWORK_NAME="${NETWORK_NAME:-local}"
RPC_URL="${RPC_URL:-http://localhost:8000/rpc}"
FRIENDBOT_URL="${FRIENDBOT_URL:-http://localhost:8000/friendbot}"
NETWORK_PASSPHRASE="${NETWORK_PASSPHRASE:-Standalone Network ; February 2017}"
WASM_DIR="${WASM_DIR:-target/wasm32v1-none/release}"
DISPUTE_WINDOW="${DISPUTE_WINDOW:-5}"
TERM_AMOUNT="${TERM_AMOUNT:-100000000}"
SETTLE_TIMEOUT="${SETTLE_TIMEOUT:-120}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

log() { printf '\n==> %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
expect_eq() {
  local actual="$1" expected="$2" message="$3"
  [ "$actual" = "$expected" ] || fail "$message (expected '$expected', got '$actual')"
}

command -v "$STELLAR_BIN" >/dev/null 2>&1 \
  || fail "stellar CLI not found; install 27.0.0 or set STELLAR_BIN"
for wasm in institution_registry tuition_escrow; do
  [ -f "$WASM_DIR/$wasm.wasm" ] \
    || fail "missing $WASM_DIR/$wasm.wasm; run: cargo build --release --target wasm32v1-none --workspace"
done

# Isolate keys, network config and cached transactions from the caller.
WORK="$(mktemp -d "${TMPDIR:-/tmp}/tuitio-smoke.XXXXXX")"
export XDG_CONFIG_HOME="$WORK/config"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

"$STELLAR_BIN" network add "$NETWORK_NAME" \
  --rpc-url "$RPC_URL" --network-passphrase "$NETWORK_PASSPHRASE" >/dev/null

log "Generating funded test accounts"
for key in admin institution sponsor beneficiary viewer; do
  "$STELLAR_BIN" keys generate "$key" --network "$NETWORK_NAME" >/dev/null
done
ADMIN="$("$STELLAR_BIN" keys address admin)"
INSTITUTION="$("$STELLAR_BIN" keys address institution)"
SPONSOR="$("$STELLAR_BIN" keys address sponsor)"
BENEFICIARY="$("$STELLAR_BIN" keys address beneficiary)"
VIEWER="$("$STELLAR_BIN" keys address viewer)"

fund() {
  curl -fsS --retry 20 --retry-delay 2 --retry-all-errors --max-time 15 \
    "$FRIENDBOT_URL?addr=$1" >/dev/null \
    || fail "friendbot could not fund $1"
}
for address in "$ADMIN" "$INSTITUTION" "$SPONSOR" "$BENEFICIARY" "$VIEWER"; do
  fund "$address"
done
echo "    admin=$ADMIN"
echo "    institution=$INSTITUTION"
echo "    sponsor=$SPONSOR"
echo "    beneficiary=$BENEFICIARY"

# Deploys a wasm and prints only the contract id on stdout; diagnostics stay on
# stderr so callers can capture the id with $(...).
deploy() {
  local wasm="$1" out id
  # The wasm already comes from cargo's release profile; skip the CLI's optional
  # wasm-opt pass so this test does not depend on that build feature.
  out="$("$STELLAR_BIN" contract deploy --wasm "$wasm" --source admin \
    --network "$NETWORK_NAME" --optimize=false 2>&1)" \
    || { printf '%s\n' "$out" >&2; fail "deploy failed for $wasm"; }
  printf '%s\n' "$out" >&2
  id="$(printf '%s\n' "$out" | grep -oE 'C[A-Z0-9]{55}' | tail -n1)"
  [ -n "$id" ] || fail "could not parse a contract id from deploy output"
  printf '%s\n' "$id"
}

# Sends a transaction, prints its full output on stderr and returns the numeric
# result (if any) on stdout.
invoke_tx() {
  local id="$1" out result
  shift
  out="$("$STELLAR_BIN" contract invoke --id "$id" --network "$NETWORK_NAME" "$@" 2>&1)" \
    || { printf '%s\n' "$out" >&2; fail "invoke failed on $id: $*"; }
  printf '%s\n' "$out" >&2
  result="$(printf '%s\n' "$out" | awk '/^[0-9]+$/{value=$0} END{if (value != "") print value}')"
  printf '%s\n' "$result"
}

invoke_read() {
  local id="$1" out
  shift
  out="$("$STELLAR_BIN" contract invoke --id "$id" --source viewer \
    --network "$NETWORK_NAME" --send no "$@" 2>"$WORK/read.err")" \
    || { cat "$WORK/read.err" >&2; fail "read failed on $id: $*"; }
  printf '%s\n' "$out"
}

balance() {
  invoke_read "$TOKEN" -- balance --id "$1" | tr -d '"[:space:]'
}

json_number() {
  grep -o "\"$1\":[0-9]*" | head -n1 | cut -d: -f2
}

log "Deploying and initializing institution-registry"
REGISTRY_ID="$(deploy "$WASM_DIR/institution_registry.wasm")"
echo "    registry=$REGISTRY_ID"
invoke_tx "$REGISTRY_ID" --source admin -- initialize --admin "$ADMIN" >/dev/null

log "Deploying and initializing tuition-escrow (dispute_window=${DISPUTE_WINDOW}s)"
ESCROW_ID="$(deploy "$WASM_DIR/tuition_escrow.wasm")"
echo "    escrow=$ESCROW_ID"
invoke_tx "$ESCROW_ID" --source admin -- initialize \
  --admin "$ADMIN" --registry "$REGISTRY_ID" --dispute_window "$DISPUTE_WINDOW" >/dev/null

log "Deploying the native Stellar Asset Contract"
TOKEN="$("$STELLAR_BIN" contract id asset --asset native --network "$NETWORK_NAME")"
if ! "$STELLAR_BIN" contract invoke --id "$TOKEN" --source viewer \
    --network "$NETWORK_NAME" --send no -- balance --id "$ADMIN" >/dev/null 2>&1; then
  "$STELLAR_BIN" contract asset deploy --asset native --source admin \
    --network "$NETWORK_NAME" >/dev/null
fi
echo "    token=$TOKEN"

log "Registering and verifying the institution"
invoke_tx "$REGISTRY_ID" --source institution -- register \
  --caller "$INSTITUTION" --payout "$INSTITUTION" \
  --name "Kigali Technical College" --country RW >/dev/null
invoke_tx "$REGISTRY_ID" --source admin -- verify --institution "$INSTITUTION" >/dev/null
expect_eq "$(invoke_read "$REGISTRY_ID" -- count)" "1" "registry count"
INSTITUTION_STATUS="$(invoke_read "$REGISTRY_ID" -- get_institution --institution "$INSTITUTION" | json_number status)"
expect_eq "$INSTITUTION_STATUS" "1" "institution should be Verified"
expect_eq "$(invoke_read "$REGISTRY_ID" -- payout_of --institution "$INSTITUTION" | tr -d '"')" \
  "$INSTITUTION" "registry payout"

log "Creating and funding a grant (${TERM_AMOUNT} stroops per term)"
GRANT_ID="$(invoke_tx "$ESCROW_ID" --source sponsor -- create_grant \
  --sponsor "$SPONSOR" --beneficiary "$BENEFICIARY" \
  --institution "$INSTITUTION" --token_id "$TOKEN" \
  --term_amount "$TERM_AMOUNT" --terms_total 1)"
[ -n "$GRANT_ID" ] || fail "create_grant did not return a grant id"
echo "    grant_id=$GRANT_ID"
expect_eq "$(balance "$ESCROW_ID")" "$TERM_AMOUNT" "escrow should hold the full grant"
expect_eq "$(invoke_read "$ESCROW_ID" -- locked_amount --grant_id "$GRANT_ID" | tr -d '"[:space:]')" \
  "$TERM_AMOUNT" "locked amount after funding"

log "Attesting term 0"
invoke_tx "$ESCROW_ID" --source institution -- attest_term \
  --grant_id "$GRANT_ID" --term_index 0 >/dev/null
TERM_STATUS="$(invoke_read "$ESCROW_ID" -- get_term --grant_id "$GRANT_ID" --term_index 0 | json_number status)"
expect_eq "$TERM_STATUS" "1" "term should be Attested"

log "Waiting for the dispute window to elapse"
deadline=$((SECONDS + SETTLE_TIMEOUT))
while :; do
  due="$(invoke_read "$ESCROW_ID" -- settleable --grant_ids "[$GRANT_ID]")"
  if printf '%s' "$due" | grep -q "$GRANT_ID"; then
    break
  fi
  [ "$SECONDS" -lt "$deadline" ] || fail "grant $GRANT_ID did not become settleable within ${SETTLE_TIMEOUT}s"
  sleep 1
done
echo "    settleable=$due"

PAYOUT_BEFORE="$(balance "$INSTITUTION")"
log "Sweeping the due term"
RELEASED="$(invoke_tx "$ESCROW_ID" --source admin -- sweep --grant_ids "[$GRANT_ID]")"
expect_eq "$RELEASED" "1" "sweep should release one term"

GRANT_STATUS="$(invoke_read "$ESCROW_ID" -- get_grant --grant_id "$GRANT_ID" | json_number status)"
NEXT_TERM="$(invoke_read "$ESCROW_ID" -- get_grant --grant_id "$GRANT_ID" | json_number next_term)"
TERM_STATUS="$(invoke_read "$ESCROW_ID" -- get_term --grant_id "$GRANT_ID" --term_index 0 | json_number status)"
PAYOUT_AFTER="$(balance "$INSTITUTION")"

expect_eq "$GRANT_STATUS" "1" "grant should be Completed"
expect_eq "$NEXT_TERM" "1" "grant should have no unsettled terms"
expect_eq "$TERM_STATUS" "3" "term should be Released"
expect_eq "$(balance "$ESCROW_ID")" "0" "escrow should hold nothing after settlement"
expect_eq "$((PAYOUT_AFTER - PAYOUT_BEFORE))" "$TERM_AMOUNT" "payout delta"

cat <<SUMMARY

LIFECYCLE PASSED
  registry: $REGISTRY_ID
  escrow:   $ESCROW_ID
  token:    $TOKEN
  grant:    $GRANT_ID (Completed, term 0 Released)
  payout:   +$TERM_AMOUNT stroops, escrow balance 0
SUMMARY
