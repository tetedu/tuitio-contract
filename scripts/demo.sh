#!/usr/bin/env bash
# Tuitio end-to-end demo on Stellar testnet: one command, real transactions.
#
#   ./scripts/demo.sh
#
# What it does, with every step a transaction you can open on stellar.expert:
#
#   1. Creates throwaway accounts (admin, school, sponsor, student, token
#      issuer) and funds them from friendbot.
#   2. Deploys a fresh institution-registry and tuition-escrow. By default it
#      instantiates the WASM already uploaded to testnet (hashes below), so no
#      Rust toolchain is needed; BUILD=1 builds from source first and deploys
#      that instead.
#   3. Issues a test dollar (TUSD) as a classic Stellar asset and wraps it in
#      its Stellar Asset Contract, the same way USDC is used on mainnet.
#   4. Onboards the school through staged KYB: register -> submit documents ->
#      review -> verify.
#   5. Grant A, the happy path: a sponsor locks 3 terms of tuition. The school
#      attests enrolment for term 1 with an evidence hash, the dispute window
#      passes, and anyone releases the term: the money goes to the school. The
#      student then drops out, the sponsor cancels, and the two unearned terms
#      come back to the sponsor.
#   6. Grant B, the dispute path: the school attests, the sponsor disputes
#      within the window, and the escrow admin rules for the sponsor, who is
#      refunded.
#
# It checks every balance along the way and stops on the first mismatch. At
# the end it prints the contract IDs and every transaction hash, and writes
# them to demo-receipt.json.
#
# Requirements: stellar CLI (v23 or newer), curl, sha256sum or shasum.
# Environment (all optional):
#   DISPUTE_WINDOW  seconds a sponsor has to dispute an attestation (default 30)
#   BUILD=1         build the contracts from source and deploy those bytes
#   RECEIPT         where to write the JSON receipt (default ./demo-receipt.json)
#   STELLAR_RPC_URL / STELLAR_NETWORK_PASSPHRASE / FRIENDBOT_URL to point at
#                   another network, such as a local quickstart.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

STELLAR="${STELLAR_BIN:-stellar}"
RPC_URL="${STELLAR_RPC_URL:-https://soroban-testnet.stellar.org}"
PASSPHRASE="${STELLAR_NETWORK_PASSPHRASE:-Test SDF Network ; September 2015}"
FRIENDBOT_URL="${FRIENDBOT_URL:-https://friendbot.stellar.org}"
EXPLORER="${EXPLORER:-https://stellar.expert/explorer/testnet}"
DISPUTE_WINDOW="${DISPUTE_WINDOW:-30}"
BUILD="${BUILD:-0}"
RECEIPT="${RECEIPT:-$ROOT/demo-receipt.json}"

# WASM uploaded to testnet from this repository (see deployments/).
# Rebuild with `stellar contract build` and compare with sha256sum: the hash
# of the optimized artifact is the on-chain WASM hash.
REGISTRY_WASM_HASH="${REGISTRY_WASM_HASH:-50b92a52198644ae1f342cf47a68923aa4e2fd4b8b84d48c7ba755a6d0c85998}"
ESCROW_WASM_HASH="${ESCROW_WASM_HASH:-ac8dc4239a2e614d1b6cdf67a71cfcdd6c7c9f889b4eacfbe99de14e0bd9371e}"

TERM_AMOUNT=5000000000   # 500 TUSD per term (7 decimals)
TERMS=3
SPONSOR_FUNDS=20000000000 # 2,000 TUSD

bold() { printf '\033[1m%s\033[0m\n' "$*"; }
step() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
info() { printf '    %s\n' "$*"; }
fail() { printf '\n\033[1;31mFAIL:\033[0m %s\n' "$*" >&2; exit 1; }

command -v "$STELLAR" >/dev/null 2>&1 \
  || fail "stellar CLI not found. Install: https://developers.stellar.org/docs/tools/cli/install-cli"
command -v curl >/dev/null 2>&1 || fail "curl is required"
if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -c1-64; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -c1-64; }
else
  fail "sha256sum or shasum is required"
fi
[[ "$DISPUTE_WINDOW" =~ ^[1-9][0-9]*$ ]] || fail "DISPUTE_WINDOW must be a positive integer"

# Keys and network settings live in a private config dir, so the demo never
# touches (or depends on) the caller's own stellar identities.
WORK="$(mktemp -d "${TMPDIR:-/tmp}/tuitio-demo.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
CFG=(--config-dir "$WORK/cfg")
NET=(--rpc-url "$RPC_URL" --network-passphrase "$PASSPHRASE")

TX_LOG="$WORK/txs.tsv"
: >"$TX_LOG"

# Records the transaction hash found in a CLI transcript.
record_tx() {
  local label="$1" transcript="$2" hash
  # The CLI names the hash on its "Signing transaction:" line and in the
  # explorer link. Other 64-hex strings in the transcript (WASM hashes,
  # evidence hashes echoed in events) are not transaction hashes.
  hash="$(grep -oE '(/tx/|Signing transaction: )[0-9a-f]{64}' <<<"$transcript" | grep -oE '[0-9a-f]{64}' | tail -n1 || true)"
  if [[ -n "$hash" ]]; then
    printf '%s\t%s\n' "$label" "$hash" >>"$TX_LOG"
    info "tx  $EXPLORER/tx/$hash"
  fi
}

# Submits a contract call. Prints the return value on stdout; the transcript
# goes to the transaction log.
invoke() {
  local label="$1" id="$2" source="$3" out
  shift 3
  out="$("$STELLAR" contract invoke "${CFG[@]}" "${NET[@]}" --id "$id" --source "$source" --send yes -- "$@" 2>&1)" \
    || { printf '%s\n' "$out" >&2; fail "$label"; }
  record_tx "$label" "$out" >&2
  grep -vE '^(ℹ|✅|🌎|🔗|📅|⚠|\s*$)' <<<"$out" | grep -vE 'Signing transaction|Submitting|Simulating|transaction hash|Transaction hash' | tail -n1
}

# Read-only call, simulated and never submitted.
view() {
  local id="$1"
  shift
  "$STELLAR" contract invoke "${CFG[@]}" "${NET[@]}" --id "$id" --source viewer --send no -- "$@" 2>/dev/null \
    | tail -n1 | tr -d '"[:space:]'
}

classic_tx() {
  local label="$1" out
  shift
  out="$("$STELLAR" tx new "$@" "${CFG[@]}" "${NET[@]}" 2>&1)" \
    || { printf '%s\n' "$out" >&2; fail "$label"; }
  record_tx "$label" "$out"
}

balance() { view "$TOKEN" balance --id "$1"; }

expect_eq() {
  [[ "$1" == "$2" ]] || fail "$3: expected $2, got $1"
  info "ok  $3 = $(fmt "$1")"
}

fmt() {
  # Stroops to whole TUSD, for display.
  if [[ "$1" =~ ^-?[0-9]+$ ]]; then
    printf '%s TUSD' "$(( $1 / 10000000 ))"
  else
    printf '%s' "$1"
  fi
}

json_field() { grep -oE "\"$1\":[^,}]*" | head -n1 | cut -d: -f2 | tr -d '"'; }

wait_for_window() {
  local seconds=$((DISPUTE_WINDOW + 6))
  info "waiting ${seconds}s for the ${DISPUTE_WINDOW}s dispute window to close"
  sleep "$seconds"
}

bold "Tuitio — milestone-gated tuition escrow on Stellar"
info "network: $RPC_URL"

# --------------------------------------------------------------------------
step "1/6  Creating and funding throwaway accounts"
for key in admin school sponsor student issuer viewer; do
  "$STELLAR" keys generate "$key" "${CFG[@]}" >/dev/null 2>&1
  address="$("$STELLAR" keys address "$key" "${CFG[@]}")"
  curl -fsS --retry 10 --retry-delay 3 --retry-all-errors --max-time 30 \
    "$FRIENDBOT_URL?addr=$address" >/dev/null || fail "friendbot could not fund $key"
  printf -v "ADDR_$(tr '[:lower:]' '[:upper:]' <<<"$key")" '%s' "$address"
  info "$(printf '%-8s %s' "$key" "$address")"
done

# --------------------------------------------------------------------------
step "2/6  Deploying the contracts"
if [[ "$BUILD" == "1" ]]; then
  info "building from source (stellar contract build)"
  "$STELLAR" contract build --locked --out-dir "$WORK/wasm" >/dev/null 2>&1 \
    || fail "stellar contract build failed"
  for pair in "institution_registry:REGISTRY_WASM_HASH" "tuition_escrow:ESCROW_WASM_HASH"; do
    wasm="$WORK/wasm/${pair%%:*}.wasm"
    out="$("$STELLAR" contract upload "${CFG[@]}" "${NET[@]}" --source admin --wasm "$wasm" 2>&1)" \
      || { printf '%s\n' "$out" >&2; fail "upload ${pair%%:*}"; }
    printf -v "${pair##*:}" '%s' "$(sha256 "$wasm")"
    record_tx "upload ${pair%%:*}" "$out"
  done
fi
info "registry wasm $REGISTRY_WASM_HASH"
info "escrow wasm   $ESCROW_WASM_HASH"

deploy() {
  local label="$1" hash="$2" out id
  out="$("$STELLAR" contract deploy "${CFG[@]}" "${NET[@]}" --source admin --wasm-hash "$hash" 2>&1)" \
    || { printf '%s\n' "$out" >&2; fail "deploy $label (is the WASM uploaded to this network? try BUILD=1)"; }
  id="$(grep -oE 'C[A-Z2-7]{55}' <<<"$out" | tail -n1)"
  [[ -n "$id" ]] || fail "could not read a contract id for $label"
  record_tx "deploy $label" "$out" >&2
  printf '%s' "$id"
}
REGISTRY="$(deploy institution-registry "$REGISTRY_WASM_HASH")"
info "registry $REGISTRY"
ESCROW="$(deploy tuition-escrow "$ESCROW_WASM_HASH")"
info "escrow   $ESCROW"

invoke "registry.initialize" "$REGISTRY" admin initialize --admin "$ADDR_ADMIN" >/dev/null
invoke "escrow.initialize" "$ESCROW" admin initialize \
  --admin "$ADDR_ADMIN" --registry "$REGISTRY" --dispute_window "$DISPUTE_WINDOW" >/dev/null
# The registry accepts reputation updates only from the escrow it names.
invoke "registry.set_escrow" "$REGISTRY" admin set_escrow --escrow "$ESCROW" >/dev/null

# --------------------------------------------------------------------------
step "3/6  Issuing TUSD, a test dollar, as a Stellar asset"
ASSET="TUSD:$ADDR_ISSUER"
out="$("$STELLAR" contract asset deploy "${CFG[@]}" "${NET[@]}" --source issuer --asset "$ASSET" 2>&1)" \
  || { printf '%s\n' "$out" >&2; fail "deploy TUSD asset contract"; }
record_tx "deploy TUSD asset contract" "$out"
TOKEN="$(grep -oE 'C[A-Z2-7]{55}' <<<"$out" | tail -n1)"
[[ -n "$TOKEN" ]] || TOKEN="$("$STELLAR" contract id asset "${CFG[@]}" "${NET[@]}" --asset "$ASSET")"
info "token    $TOKEN"
classic_tx "sponsor trusts TUSD" change-trust --source sponsor --line "$ASSET"
classic_tx "school trusts TUSD" change-trust --source school --line "$ASSET"
classic_tx "issue 2,000 TUSD to sponsor" payment --source issuer \
  --destination "$ADDR_SPONSOR" --asset "$ASSET" --amount "$SPONSOR_FUNDS"
invoke "escrow.allow_token" "$ESCROW" admin allow_token --token "$TOKEN" >/dev/null
expect_eq "$(balance "$ADDR_SPONSOR")" "$SPONSOR_FUNDS" "sponsor balance"

# --------------------------------------------------------------------------
step "4/6  Onboarding the school (staged KYB)"
invoke "registry.register" "$REGISTRY" school register --caller "$ADDR_SCHOOL" \
  --payout "$ADDR_SCHOOL" --name "Kigali Technical College" --country RW >/dev/null
invoke "registry.submit_documentation" "$REGISTRY" school submit_documentation \
  --institution "$ADDR_SCHOOL" \
  --document_hash "sha256:$(printf 'accreditation-certificate-2026.pdf' | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64)" >/dev/null
invoke "registry.begin_verification" "$REGISTRY" admin begin_verification --institution "$ADDR_SCHOOL" >/dev/null
invoke "registry.verify" "$REGISTRY" admin verify --institution "$ADDR_SCHOOL" >/dev/null
expect_eq "$(view "$REGISTRY" is_verified --institution "$ADDR_SCHOOL")" "true" "school verified"

# --------------------------------------------------------------------------
step "5/6  Grant A: lock 3 terms, release term 1, cancel the rest"
GRANT_A="$(invoke "escrow.create_grant (A)" "$ESCROW" sponsor create_grant \
  --sponsor "$ADDR_SPONSOR" --beneficiary "$ADDR_STUDENT" --institution "$ADDR_SCHOOL" \
  --token_id "$TOKEN" --term_amount "$TERM_AMOUNT" --terms_total "$TERMS" | tr -d '"[:space:]')"
[[ "$GRANT_A" =~ ^[0-9]+$ ]] || fail "create_grant returned '$GRANT_A'"
info "grant id $GRANT_A"
expect_eq "$(balance "$ESCROW")" "$((TERM_AMOUNT * TERMS))" "escrow holds all 3 terms"

EVIDENCE="sha256:$(printf 'enrolment-register-term-1-student-%s' "$ADDR_STUDENT" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64)"
invoke "escrow.attest_term (A, term 1)" "$ESCROW" school attest_term \
  --grant_id "$GRANT_A" --term_index 0 --evidence_hash "\"$EVIDENCE\"" >/dev/null
info "school attested enrolment, evidence $EVIDENCE"
early="$("$STELLAR" contract invoke "${CFG[@]}" "${NET[@]}" --id "$ESCROW" --source viewer --send no -- \
  release_term --grant_id "$GRANT_A" --term_index 0 2>&1 || true)"
grep -qiE 'DisputeWindowOpen|#13|Error' <<<"$early" \
  || fail "release before the window closed should be refused"
info "ok  release inside the dispute window is refused (DisputeWindowOpen)"
wait_for_window
invoke "escrow.release_term (A, term 1)" "$ESCROW" viewer release_term \
  --grant_id "$GRANT_A" --term_index 0 >/dev/null
expect_eq "$(balance "$ADDR_SCHOOL")" "$TERM_AMOUNT" "school received term 1"

invoke "escrow.cancel_grant (A)" "$ESCROW" sponsor cancel_grant --grant_id "$GRANT_A" >/dev/null
expect_eq "$(balance "$ADDR_SPONSOR")" "$((SPONSOR_FUNDS - TERM_AMOUNT))" "sponsor refunded the 2 unearned terms"

# --------------------------------------------------------------------------
step "6/6  Grant B: the school attests, the sponsor disputes, the admin refunds"
GRANT_B="$(invoke "escrow.create_grant (B)" "$ESCROW" sponsor create_grant \
  --sponsor "$ADDR_SPONSOR" --beneficiary "$ADDR_STUDENT" --institution "$ADDR_SCHOOL" \
  --token_id "$TOKEN" --term_amount "$TERM_AMOUNT" --terms_total 1 | tr -d '"[:space:]')"
info "grant id $GRANT_B"
invoke "escrow.attest_term (B)" "$ESCROW" school attest_term \
  --grant_id "$GRANT_B" --term_index 0 >/dev/null
invoke "escrow.dispute_term (B)" "$ESCROW" sponsor dispute_term \
  --grant_id "$GRANT_B" --term_index 0 >/dev/null
info "sponsor disputed: the student never attended"
invoke "escrow.resolve_dispute (B, refund)" "$ESCROW" admin resolve_dispute \
  --grant_id "$GRANT_B" --term_index 0 --release false >/dev/null
expect_eq "$(balance "$ADDR_SPONSOR")" "$((SPONSOR_FUNDS - TERM_AMOUNT))" "sponsor refunded the disputed term"
expect_eq "$(balance "$ESCROW")" "0" "escrow holds nothing once every grant is settled"

# --------------------------------------------------------------------------
TX_COUNT="$(wc -l <"$TX_LOG" | tr -d ' ')"
{
  printf '{\n  "network": "%s",\n  "rpc_url": "%s",\n' "$PASSPHRASE" "$RPC_URL"
  printf '  "created_at": "%s",\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  printf '  "contracts": {"institution_registry": "%s", "tuition_escrow": "%s", "tusd_token": "%s"},\n' \
    "$REGISTRY" "$ESCROW" "$TOKEN"
  printf '  "wasm_hashes": {"institution_registry": "%s", "tuition_escrow": "%s"},\n' \
    "$REGISTRY_WASM_HASH" "$ESCROW_WASM_HASH"
  printf '  "grants": {"happy_path": %s, "dispute_path": %s},\n' "$GRANT_A" "$GRANT_B"
  printf '  "transactions": [\n'
  n=0
  while IFS=$'\t' read -r label hash; do
    n=$((n + 1))
    sep=","; [[ "$n" == "$TX_COUNT" ]] && sep=""
    printf '    {"step": "%s", "hash": "%s"}%s\n' "$label" "$hash" "$sep"
  done <"$TX_LOG"
  printf '  ]\n}\n'
} >"$RECEIPT"

echo
bold "DEMO PASSED — $TX_COUNT transactions on testnet"
info "registry  $EXPLORER/contract/$REGISTRY"
info "escrow    $EXPLORER/contract/$ESCROW"
info "token     $EXPLORER/contract/$TOKEN"
echo
while IFS=$'\t' read -r label hash; do
  printf '    %-36s %s\n' "$label" "$hash"
done <"$TX_LOG"
echo
info "receipt written to $RECEIPT"
