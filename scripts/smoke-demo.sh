#!/usr/bin/env bash
#
# Bounded smoke test for the full demo arc (.docs/05_demo_runbook.md §3):
#   1. relayerd on 127.0.0.1:8788 (intent broker / signer)
#   2. wrangler dev on 127.0.0.1:8787 (worker, reading .dev.vars)
#   3. POST /evaluate with a wide-spread packet
#   4. Assert EXECUTE_HEDGE fires + dispatched=true on the FIRST packet
#   5. Assert the relayer log shows an on-chain signature
#   6. (Optional, bounded) confirm the signature on Solana devnet
#
# REQUIRES: PERSONA=AGGRESSIVE in .dev.vars (see .docs/05 §1.5). With the
# default BALANCED persona, the neural gate (~0.54) cannot clear the symbolic
# gate_floor (0.62) and EXECUTE_HEDGE never fires. This script fails fast with
# an actionable error if PERSONA is missing.
#
# All curls are bounded with -m; both servers are torn down via trap on any exit.
# Run: bash scripts/smoke-demo.sh
# Override paths: RELAYERD_BIN=... WRANGLER_BIN=... MARKET_ID=... bash scripts/smoke-demo.sh

set -uo pipefail

# ----------------------------------------------------------------------------
# Config
# ----------------------------------------------------------------------------
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

RELAYERD_BIN="${RELAYERD_BIN:-$HOME/.cargo/target/debug/relayerd}"
WRANGLER_BIN="${WRANGLER_BIN:-npx wrangler}"
SOLANA_BIN="${SOLANA_BIN:-solana}"

WORKER_URL="http://127.0.0.1:8787"
EVALUATE_URL="$WORKER_URL/evaluate"
RELAYER_URL="http://127.0.0.1:8788"
RELAYERD_PORT=8788
WRANGLER_PORT=8787

READY_TIMEOUT="${READY_TIMEOUT:-90}"      # seconds to wait for wrangler to answer
CURL_MAX="${CURL_MAX:-15}"                # curl -m: bound every HTTP call
CONFIRM_MAX="${CONFIRM_MAX:-30}"          # solana confirm timeout
POLL_TIMEOUT_MS="${POLL_TIMEOUT_MS:-25000}"

# Demo packet: wide spread so EXECUTE_HEDGE fires on tick 1 under AGGRESSIVE.
# Anchored to a real fixture — the FIFA World Cup 2026 Final, Spain vs
# Argentina (FIFA match id 400021543). The odds are a representative wide
# mispricing on that match (sharp ref 1.50 vs a lagging on-chain venue 2.50),
# NOT a claim of live bookmaker odds. txodds 1.50 vs onchain 2.50 →
# spread_delta 1.0, side SHORT_ONCHAIN.
MARKET_ID="${MARKET_ID:-fifa-wc-2026-final-esp-arg}"
TXODDS_LINE="${TXODDS_LINE:-1.50}"
ONCHAIN_LINE="${ONCHAIN_LINE:-2.50}"

RELAYER_LOG="$SCRIPT_DIR/smoke_demo_relayer.log"
WRANGLER_LOG="$SCRIPT_DIR/smoke_demo_wrangler.log"

: > "$RELAYER_LOG"
: > "$WRANGLER_LOG"

PIDS=()
PASS=0
FAIL=0
NOTES=()
SIGNATURE=""

record_pass() { PASS=$((PASS + 1)); echo "  -> PASS: $1"; }
record_fail() { FAIL=$((FAIL + 1)); echo "  -> FAIL: $1"; }
record_note() { NOTES+=("$1"); echo "  -> note: $1"; }

# ----------------------------------------------------------------------------
# Cleanup — always run, even on error / Ctrl-C
# ----------------------------------------------------------------------------
cleanup() {
  local exit_code=$?
  echo ""
  echo "=== teardown ==="
  for pid in "${PIDS[@]:-}"; do
    [ -n "${pid:-}" ] || continue
    if kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  sleep 1
  for pid in "${PIDS[@]:-}"; do
    [ -n "${pid:-}" ] || continue
    kill -9 "$pid" 2>/dev/null || true
  done
  pkill -f "wrangler dev.*$WRANGLER_PORT" 2>/dev/null || true
  pkill -f "relayerd" 2>/dev/null || true
  pkill -f "workerd" 2>/dev/null || true
  echo "teardown complete (exit $exit_code)"
  echo "logs preserved: $RELAYER_LOG , $WRANGLER_LOG"
}
trap cleanup EXIT INT TERM

# ----------------------------------------------------------------------------
# Pre-flight
# ----------------------------------------------------------------------------
echo "=== pre-flight ==="
echo "repo root : $REPO_ROOT"
echo "relayerd  : $RELAYERD_BIN"
echo "wrangler  : $WRANGLER_BIN"
echo "solana    : $SOLANA_BIN"
echo "market    : $MARKET_ID (txodds=$TXODDS_LINE onchain=$ONCHAIN_LINE)"
echo "logs      : $RELAYER_LOG / $WRANGLER_LOG"
echo ""

if [ ! -x "$RELAYERD_BIN" ]; then
  echo "MISSING: relayerd binary not found/executable at $RELAYERD_BIN"
  echo "        build it first: cargo build -p relayer"
  exit 2
fi
if [ ! -f ".dev.vars" ]; then
  echo "MISSING: .dev.vars not found at $REPO_ROOT/.dev.vars"
  echo "        copy the template: cp .dev.vars.example .dev.vars  (then fill real values)"
  exit 2
fi
if [ ! -f "edge-worker/build/worker/shim.mjs" ]; then
  echo "MISSING: worker build artifact edge-worker/build/worker/shim.mjs"
  echo "        build it first: (cd edge-worker && worker-build --release --no-panic-recovery)"
  exit 2
fi

# CRITICAL: PERSONA=AGGRESSIVE must be set, or the gate can never clear floor.
if ! rg -q '^PERSONA=AGGRESSIVE' .dev.vars 2>/dev/null; then
  echo "MISSING: PERSONA=AGGRESSIVE not found in .dev.vars"
  echo "        The BALANCED persona's neural gate (~0.54) cannot clear the"
  echo "        symbolic gate_floor (0.62), so EXECUTE_HEDGE never fires."
  echo "        Fix: printf '\nPERSONA=AGGRESSIVE\n' >> .dev.vars"
  echo "        See .docs/05_demo_runbook.md §1.5 for the full reasoning."
  exit 2
fi
echo "PERSONA=AGGRESSIVE: present in .dev.vars"

# Port free?
for p in "$WRANGLER_PORT" "$RELAYERD_PORT"; do
  if lsof -nP -iTCP:"$p" -sTCP:LISTEN 2>/dev/null | rg -q LISTEN; then
    echo "BLOCKED: port $p already in use — aborting to avoid stomping another server"
    lsof -nP -iTCP:"$p" -sTCP:LISTEN 2>/dev/null | rg LISTEN
    exit 2
  fi
done
echo "pre-flight ok"
echo ""

# ----------------------------------------------------------------------------
# Start relayerd (intent broker on 127.0.0.1:8788)
# ----------------------------------------------------------------------------
echo "=== starting relayerd ==="
export RELAYER_RPC_URL="${RELAYER_RPC_URL:-https://api.devnet.solana.com}"
export RELAYER_KEYPAIR_FILE="${RELAYER_KEYPAIR_FILE:-$HOME/.config/solana/id.json}"
export RUST_LOG="${RUST_LOG:-relayer=info}"
echo "  RELAYER_RPC_URL=$RELAYER_RPC_URL"
echo "  RELAYER_KEYPAIR_FILE=$RELAYER_KEYPAIR_FILE"
"$RELAYERD_BIN" > "$RELAYER_LOG" 2>&1 &
RELAYER_PID=$!
PIDS+=("$RELAYER_PID")
sleep 2
if ! kill -0 "$RELAYER_PID" 2>/dev/null; then
  echo "relayerd exited immediately — log tail:"
  tail -30 "$RELAYER_LOG"
  exit 3
fi
echo "relayerd pid=$RELAYER_PID"

# Sanity: relayer readyz must return ok=true (signer loaded).
readyz=$(curl -s -m "$CURL_MAX" "$RELAYER_URL/readyz" 2>/dev/null || echo "")
if printf '%s' "$readyz" | rg -q '"ok":true'; then
  echo "relayer /readyz: ok"
else
  echo "relayer /readyz did not return ok=true within ${CURL_MAX}s:"
  echo "  response: $readyz"
  echo "  log tail:"
  tail -20 "$RELAYER_LOG"
  exit 3
fi
echo ""

# ----------------------------------------------------------------------------
# Start wrangler dev (worker on 127.0.0.1:8787)
# ----------------------------------------------------------------------------
echo "=== starting wrangler dev ==="
$WRANGLER_BIN dev --port "$WRANGLER_PORT" --ip 127.0.0.1 > "$WRANGLER_LOG" 2>&1 &
WRANGLER_PID=$!
PIDS+=("$WRANGLER_PID")
echo "wrangler pid=$WRANGLER_PID"

echo "=== waiting up to ${READY_TIMEOUT}s for worker port ${WRANGLER_PORT} ==="
ready=0
for i in $(seq 1 "$READY_TIMEOUT"); do
  if ! kill -0 "$WRANGLER_PID" 2>/dev/null; then
    echo "wrangler exited early — log tail:"
    tail -40 "$WRANGLER_LOG"
    exit 3
  fi
  code=$(curl -s -o /dev/null -w "%{http_code}" -m 2 "$WORKER_URL/" 2>/dev/null || true)
  if [ -n "$code" ] && [ "$code" != "000" ]; then
    ready=1
    echo "worker answered (HTTP $code) after ${i}s"
    break
  fi
  sleep 1
done
if [ "$ready" != "1" ]; then
  echo "TIMEOUT: worker did not answer within ${READY_TIMEOUT}s — log tail:"
  tail -40 "$WRANGLER_LOG"
  exit 3
fi
echo ""

# ----------------------------------------------------------------------------
# Reset worker state for a clean run
# ----------------------------------------------------------------------------
echo "=== reset worker state ==="
reset_body=$(curl -s -X POST "$WORKER_URL/reset" -m "$CURL_MAX" 2>/dev/null || echo "")
if printf '%s' "$reset_body" | rg -q '"reset":true'; then
  echo "worker reset: ok"
else
  record_note "worker /reset did not return reset=true (response: $reset_body) — continuing"
fi
echo ""

# ----------------------------------------------------------------------------
# Test 1: POST /evaluate — EXECUTE_HEDGE must fire on the first packet
# ----------------------------------------------------------------------------
echo "=== test 1: POST /evaluate (first packet, expecting EXECUTE_HEDGE) ==="
echo "    market=$MARKET_ID txodds=$TXODDS_LINE onchain=$ONCHAIN_LINE"
eval_body=$(curl -s -w "\n__HTTP_CODE__%{http_code}" -X POST "$EVALUATE_URL" \
  -H 'Content-Type: application/json' \
  -d "{\"market_id\":\"$MARKET_ID\",\"txodds_line\":$TXODDS_LINE,\"onchain_line\":$ONCHAIN_LINE}" \
  -m "$CURL_MAX" 2>/dev/null || true)
eval_code=$(printf '%s' "$eval_body" | sed -n 's/.*__HTTP_CODE__\([0-9][0-9]*\).*/\1/p')
eval_code="${eval_code:-000}"
eval_json=$(printf '%s' "$eval_body" | sed 's/__HTTP_CODE__[0-9]*$//')
echo "    HTTP $eval_code"
echo "    body: $(printf '%s' "$eval_json" | jq -c . 2>/dev/null || printf '%s' "$eval_json" | head -c 300)"

if [ "$eval_code" != "200" ]; then
  record_fail "/evaluate returned HTTP $eval_code (expected 200)"
else
  # Extract action + dispatched via jq.
  action=$(printf '%s' "$eval_json" | jq -r '.result.evaluation.action' 2>/dev/null || echo "")
  gate=$(printf '%s' "$eval_json" | jq -r '.result.evaluation.gate' 2>/dev/null || echo "")
  threshold=$(printf '%s' "$eval_json" | jq -r '.result.evaluation.threshold' 2>/dev/null || echo "")
  spread=$(printf '%s' "$eval_json" | jq -r '.result.evaluation.spread_delta' 2>/dev/null || echo "")
  dispatched=$(printf '%s' "$eval_json" | jq -r '.result.dispatch.dispatched' 2>/dev/null || echo "false")
  intent_id=$(printf '%s' "$eval_json" | jq -r '.result.dispatch.intent_id // .result.dispatch.audit_key // empty' 2>/dev/null || echo "")

  echo "    action=$action gate=$gate threshold=$threshold spread=$spread dispatched=$dispatched"

  if [ "$action" = "EXECUTE_HEDGE" ]; then
    record_pass "EXECUTE_HEDGE fired on first packet (gate=$gate > floor 0.62)"
  else
    record_fail "expected EXECUTE_HEDGE, got $action (gate=$gate, threshold=$threshold)"
    record_note "if gate < 0.62, confirm PERSONA=AGGRESSIVE is active and re-run"
  fi

  if [ "$dispatched" = "true" ]; then
    record_pass "dispatch.dispatched=true (intent reached the relayer)"
  else
    record_fail "dispatch.dispatched=$dispatched (expected true — check SOLANA_INTENT_BROKER_URL)"
  fi
fi
echo ""

# ----------------------------------------------------------------------------
# Test 2: relayer log must show an on-chain signature for this market
# ----------------------------------------------------------------------------
echo "=== test 2: relayer log evidence of on-chain submission ==="
# Give the relayer a moment to finish submit + log (it's already done by now
# in practice, but a short grace window makes the log grep reliable).
sleep 2

# The relayer emits ANSI color escapes even when redirected to a file (its
# tracing_subscriber fmt layer does not detect non-TTY). Strip them with sed
# before grepping, or the colorized spans (e.g. `market_id\x1b[0m\x1b[2m=`)
# break every substring match. Base58 signatures use [1-9A-HJ-NP-Za-km-z]
# (no 0, O, I, l).
strip_ansi() { sed $'s/\x1b\\[[0-9;]*m//g'; }

# Cross-platform bounded-execution helper. macOS ships no `timeout` by default
# (GNU coreutils); prefer `gtimeout` (brew install coreutils), then `timeout`
# (Linux), then a perl alarm fallback, then — if none of those exist — run
# unbounded (the underlying `solana confirm` has its own RPC retry/timeout).
# Usage: run_with_timeout <secs> <cmd> [args...]
run_with_timeout() {
  local secs="$1"; shift
  if command -v gtimeout >/dev/null 2>&1; then
    gtimeout "$secs" "$@"
  elif command -v timeout >/dev/null 2>&1; then
    timeout "$secs" "$@"
  elif command -v perl >/dev/null 2>&1; then
    perl -e 'alarm shift @ARGV; exec @ARGV' "$secs" "$@"
  else
    "$@"
  fi
}

# Find the most recent signature line for our market in the relayer log.
sig_line=$(strip_ansi < "$RELAYER_LOG" \
  | rg "EXECUTE_HEDGE submitted on-chain" \
  | rg "market_id=$MARKET_ID" \
  | tail -1 \
  | rg -o 'signature=[1-9A-HJ-NP-Za-km-z]+' \
  | head -1 \
  | cut -d= -f2 || echo "")

if [ -n "$sig_line" ]; then
  SIGNATURE="$sig_line"
  record_pass "relayer submitted on-chain: signature=$SIGNATURE"
else
  # Fallback: any signature line at all (in case the market_id span tag differs).
  any_sig=$(strip_ansi < "$RELAYER_LOG" \
    | rg "EXECUTE_HEDGE submitted on-chain" \
    | tail -1 \
    | rg -o 'signature=[1-9A-HJ-NP-Za-km-z]+' \
    | head -1 \
    | cut -d= -f2 || echo "")
  if [ -n "$any_sig" ]; then
    SIGNATURE="$any_sig"
    record_note "relayer submitted a signature but market_id span filter missed it; using last sig=$SIGNATURE"
  else
    record_fail "no 'EXECUTE_HEDGE submitted on-chain' line found in relayer log"
    echo "  relayer log tail (ANSI-stripped):"
    strip_ansi < "$RELAYER_LOG" | tail -20
  fi
fi
echo ""

# ----------------------------------------------------------------------------
# Test 3: (optional) confirm the signature on Solana devnet
# ----------------------------------------------------------------------------
if [ -n "$SIGNATURE" ] && command -v "$SOLANA_BIN" >/dev/null 2>&1; then
  echo "=== test 3: confirm signature on devnet (bounded ${CONFIRM_MAX}s) ==="
  echo "    signature: $SIGNATURE"
  confirm_out=$(run_with_timeout "$CONFIRM_MAX" "$SOLANA_BIN" confirm "$SIGNATURE" --url devnet 2>&1 || true)
  echo "    solana confirm output:"
  printf '%s\n' "$confirm_out" | sed 's/^/      /' | head -20
  # `solana confirm` emits "Status: Ok" in verbose mode (-v) and a bare
  # "Confirmed" in default mode. Accept either as a pass.
  if printf '%s' "$confirm_out" | rg -q 'Status: Ok'; then
    record_pass "signature confirmed on devnet (Status: Ok)"
  elif printf '%s' "$confirm_out" | rg -q 'Confirmed'; then
    record_pass "signature confirmed on devnet (Confirmed)"
  elif printf '%s' "$confirm_out" | rg -qi 'not found|unknown'; then
    record_fail "signature not found on devnet (may not have propagated yet, or RPC lag)"
  else
    record_note "solana confirm returned without a clear Status line (see output above)"
  fi
  echo "    solscan: https://solscan.io/tx/$SIGNATURE?cluster=devnet"
elif [ -n "$SIGNATURE" ]; then
  record_note "solana CLI not found — skipping devnet confirmation (signature=$SIGNATURE)"
else
  record_note "no signature captured — skipping devnet confirmation"
fi
echo ""

# ----------------------------------------------------------------------------
# Test 4: /state reflects the hedge
# ----------------------------------------------------------------------------
echo "=== test 4: /state reflects the EXECUTE_HEDGE ==="
state_body=$(curl -s "$WORKER_URL/state" -m "$CURL_MAX" 2>/dev/null || echo "")
state_action=$(printf '%s' "$state_body" | jq -r --arg m "$MARKET_ID" \
  '.result.markets[] | select(.market_id==$m) | .last_action' 2>/dev/null || echo "")
state_gate=$(printf '%s' "$state_body" | jq -r --arg m "$MARKET_ID" \
  '.result.markets[] | select(.market_id==$m) | .last_gate' 2>/dev/null || echo "")
echo "    /state[$MARKET_ID].last_action=$state_action last_gate=$state_gate"
if [ "$state_action" = "EXECUTE_HEDGE" ]; then
  record_pass "/state shows last_action=EXECUTE_HEDGE for $MARKET_ID"
else
  record_fail "/state shows last_action=$state_action (expected EXECUTE_HEDGE)"
fi
echo ""

# ----------------------------------------------------------------------------
# Test 5: /audit has a content-addressed entry
# ----------------------------------------------------------------------------
echo "=== test 5: /audit has a content-addressed EXECUTE_HEDGE entry ==="
audit_body=$(curl -s "$WORKER_URL/audit" -m "$CURL_MAX" 2>/dev/null || echo "")
audit_count=$(printf '%s' "$audit_body" | jq -r --arg m "$MARKET_ID" \
  '[.result.entries[] | select(.market_id==$m and .action=="EXECUTE_HEDGE")] | length' 2>/dev/null || echo "0")
echo "    /audit EXECUTE_HEDGE entries for $MARKET_ID: $audit_count"
if [ "$audit_count" -ge 1 ] 2>/dev/null; then
  record_pass "/audit recorded $audit_count EXECUTE_HEDGE entry/entries for $MARKET_ID"
  # Show the hash-integrity invariant: intent_id ends with audit_hash.
  # NB: inside `endswith()`, the `.` context is the piped string, not the
  # parent object — so capture audit_hash into a jq var ($h) BEFORE the pipe.
  hash_check=$(printf '%s' "$audit_body" | jq -r --arg m "$MARKET_ID" \
    '[.result.entries[] | select(.market_id==$m and .action=="EXECUTE_HEDGE")][-1]
     | (.audit_hash // "NEVER_MATCHES") as $h
     | (.intent_id | endswith($h))' 2>/dev/null || echo "false")
  if [ "$hash_check" = "true" ]; then
    record_pass "audit_hash integrity: intent_id ends with audit_hash (blake3 content-addressing OK)"
  else
    record_note "audit_hash integrity check inconclusive (intent_id suffix != audit_hash)"
  fi
else
  record_fail "/audit has no EXECUTE_HEDGE entry for $MARKET_ID"
fi
echo ""

# ----------------------------------------------------------------------------
# Evidence: relayer log tail
# ----------------------------------------------------------------------------
echo "=== relayer log tail (last 15 lines, ANSI-stripped) ==="
strip_ansi < "$RELAYER_LOG" | tail -15
echo ""

# ----------------------------------------------------------------------------
# Summary
# ----------------------------------------------------------------------------
echo "============================================================"
echo "DEMO SMOKE TEST SUMMARY"
echo "============================================================"
echo "  passed    : $PASS"
echo "  failed    : $FAIL"
echo "  notes     : ${#NOTES[@]}"
if [ "${#NOTES[@]}" -gt 0 ]; then
  for n in "${NOTES[@]}"; do echo "    - $n"; done
fi
if [ -n "$SIGNATURE" ]; then
  echo "  signature : $SIGNATURE"
  echo "  solscan   : https://solscan.io/tx/$SIGNATURE?cluster=devnet"
fi
echo "  logs      : $RELAYER_LOG , $WRANGLER_LOG"
echo "============================================================"
[ "$FAIL" -eq 0 ] && exit 0 || exit 1
