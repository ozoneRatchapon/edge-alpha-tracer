#!/usr/bin/env bash
#
# Bounded smoke test for POST /tick — validates the AbortController timeout
# fix (.issues/002) against the live local stack:
#   1. relayerd on 127.0.0.1:8788 (intent broker)
#   2. wrangler dev on 127.0.0.1:8787 (worker, reading .dev.vars)
#
# Validates two contracts:
#   - Empty-body POST /tick no longer returns 500 (the bundled parse_tick_body fix).
#   - POST /tick -d '{}' returns within TXLINE_POLL_TIMEOUT_MS (~25s) + slack,
#     not hanging indefinitely (the AbortController timeout fix).
#
# All curls are bounded with -m; both servers are torn down via trap on any exit.
# Run: bash .logs/smoke_tick.sh
# Override paths: RELAYERD_BIN=... WRANGLER_BIN=... TICK_MAX=... bash .logs/smoke_tick.sh

set -uo pipefail

# ----------------------------------------------------------------------------
# Config
# ----------------------------------------------------------------------------
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

RELAYERD_BIN="${RELAYERD_BIN:-$HOME/.cargo/target/debug/relayerd}"
WRANGLER_BIN="${WRANGLER_BIN:-npx wrangler}"

WORKER_URL="http://127.0.0.1:8787"
TICK_URL="$WORKER_URL/tick"
RELAYERD_PORT=8788
WRANGLER_PORT=8787

READY_TIMEOUT="${READY_TIMEOUT:-90}"   # seconds to wait for wrangler to answer
TICK_MAX="${TICK_MAX:-40}"             # curl -m: poll timeout is 25s + slack
POLL_TIMEOUT_MS="${POLL_TIMEOUT_MS:-25000}"  # expected worker-side bound (for log evidence)

RELAYER_LOG="$SCRIPT_DIR/smoke_relayer.log"
WRANGLER_LOG="$SCRIPT_DIR/smoke_wrangler.log"

# Truncate prior logs
: > "$RELAYER_LOG"
: > "$WRANGLER_LOG"

PIDS=()
PASS=0
FAIL=0
NOTES=()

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
  # Force-kill stragglers
  for pid in "${PIDS[@]:-}"; do
    [ -n "${pid:-}" ] || continue
    kill -9 "$pid" 2>/dev/null || true
  done
  # Safety net in case backgrounded children spawned their own
  pkill -f "wrangler dev.*$WRANGLER_PORT" 2>/dev/null || true
  pkill -f "relayerd" 2>/dev/null || true
  pkill -f "workerd" 2>/dev/null || true
  echo "teardown complete (exit $exit_code)"
}
trap cleanup EXIT INT TERM

# ----------------------------------------------------------------------------
# Pre-flight
# ----------------------------------------------------------------------------
echo "=== pre-flight ==="
echo "repo root : $REPO_ROOT"
echo "relayerd  : $RELAYERD_BIN"
echo "wrangler  : $WRANGLER_BIN"
echo "logs      : $RELAYER_LOG / $WRANGLER_LOG"
echo "bounds    : READY_TIMEOUT=${READY_TIMEOUT}s  TICK_MAX=${TICK_MAX}s  POLL_TIMEOUT_MS=${POLL_TIMEOUT_MS}ms"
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
# relayerd needs RELAYER_RPC_URL (required) + a keypair (one-of). Default to
# devnet + the operator's Solana CLI keypair so the full local stack boots
# without extra setup (matches handover 005 §8). Override via env if needed.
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
echo "relayerd pid=$RELAYER_PID (log: $RELAYER_LOG)"

# ----------------------------------------------------------------------------
# Start wrangler dev (worker on 127.0.0.1:8787)
# ----------------------------------------------------------------------------
echo "=== starting wrangler dev ==="
$WRANGLER_BIN dev --port "$WRANGLER_PORT" --ip 127.0.0.1 > "$WRANGLER_LOG" 2>&1 &
WRANGLER_PID=$!
PIDS+=("$WRANGLER_PID")
echo "wrangler pid=$WRANGLER_PID (log: $WRANGLER_LOG)"

# Wait for the worker port to answer ANY HTTP request (poll-based, not log-grep).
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
# Test 1: empty-body POST /tick (bundled fix — must NOT 500)
# ----------------------------------------------------------------------------
echo "=== test 1: POST /tick with NO body (empty-body → default poll fix) ==="
echo "    expecting: HTTP 200 after ~${POLL_TIMEOUT_MS}ms (empty body falls through"
echo "    to a real TxLINE poll, which itself hits the timeout bound)"
t1_start=$(date +%s)
t1_code=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$TICK_URL" -m "$TICK_MAX" 2>/dev/null || true)
t1_end=$(date +%s)
t1_elapsed=$((t1_end - t1_start))
echo "    result: HTTP $t1_code in ${t1_elapsed}s"
if [ -z "$t1_code" ] || [ "$t1_code" = "000" ]; then
  record_fail "empty-body /tick did not return within -m ${TICK_MAX}s (curl got no response)"
elif [ "$t1_code" = "500" ]; then
  record_fail "empty-body /tick returned 500 — the bundled parse_tick_body bug is NOT fixed"
elif [ "$t1_code" = "200" ]; then
  record_pass "empty-body /tick returned 200 (no 500, no hang)"
else
  record_note "empty-body /tick returned HTTP $t1_code (review whether this is acceptable)"
fi
echo ""

# ----------------------------------------------------------------------------
# Test 2: POST /tick -d '{}' (main: AbortController timeout — must return < TICK_MAX)
# ----------------------------------------------------------------------------
echo "=== test 2: POST /tick -d '{}' (AbortController timeout — must not hang) ==="
echo "    expecting: HTTP 200 after ~${POLL_TIMEOUT_MS}ms, NOT a hang past ${TICK_MAX}s"
t2_start=$(date +%s)
t2_body=$(curl -s -w "\n__HTTP_CODE__%{http_code}" -X POST "$TICK_URL" \
  -H 'Content-Type: application/json' -d '{}' -m "$TICK_MAX" 2>/dev/null || true)
t2_end=$(date +%s)
t2_elapsed=$((t2_end - t2_start))
t2_code=$(printf '%s' "$t2_body" | sed -n 's/.*__HTTP_CODE__\([0-9][0-9]*\).*/\1/p')
t2_code="${t2_code:-000}"
t2_json=$(printf '%s' "$t2_body" | sed 's/__HTTP_CODE__[0-9]*$//' )
echo "    result: HTTP $t2_code in ${t2_elapsed}s"
if [ "$t2_elapsed" -ge "$TICK_MAX" ]; then
  record_fail "/tick {} reached -m ${TICK_MAX}s — the AbortController timeout did NOT fire"
elif [ -z "$t2_code" ] || [ "$t2_code" = "000" ]; then
  record_fail "/tick {} returned no HTTP code (curl error before ${TICK_MAX}s)"
elif [ "$t2_code" = "200" ]; then
  # Sanity: the body should be a TickReport envelope, not an error.
  if printf '%s' "$t2_json" | rg -q '"ok"'; then
    record_pass "/tick {} returned 200 envelope in ${t2_elapsed}s (< ${TICK_MAX}s, no hang)"
  else
    record_note "/tick {} returned 200 but body lacks envelope 'ok' field: $(printf '%s' "$t2_json" | head -c 200)"
  fi
else
  record_note "/tick {} returned HTTP $t2_code in ${t2_elapsed}s (review)"
fi
echo ""

# ----------------------------------------------------------------------------
# Evidence: wrangler log lines showing the abort + graceful flush
# ----------------------------------------------------------------------------
echo "=== wrangler log: abort / flush / graceful-exit evidence ==="
abort_hits=$(rg -ci "abort|flush|silent sse|stream aborted|partial buffer" "$WRANGLER_LOG" 2>/dev/null || echo 0)
if [ "$abort_hits" -gt 0 ]; then
  echo "found $abort_hits matching line(s):"
  rg -i "abort|flush|silent sse|stream aborted|partial buffer" "$WRANGLER_LOG" 2>/dev/null | tail -10
  record_pass "wrangler logged the expected timeout/flush behaviour"
else
  echo "(no abort/flush lines yet — wrangler log tail below)"
  record_note "no explicit abort/flush log line found (may not have fired yet, or wording differs)"
fi
echo ""
echo "=== wrangler log tail (last 20 lines) ==="
tail -20 "$WRANGLER_LOG"
echo ""

# ----------------------------------------------------------------------------
# Summary
# ----------------------------------------------------------------------------
echo "============================================================"
echo "SMOKE TEST SUMMARY"
echo "============================================================"
echo "  passed : $PASS"
echo "  failed : $FAIL"
echo "  notes  : ${#NOTES[@]}"
if [ "${#NOTES[@]}" -gt 0 ]; then
  for n in "${NOTES[@]}"; do echo "    - $n"; done
fi
echo "  logs   : $RELAYER_LOG , $WRANGLER_LOG"
echo "============================================================"
[ "$FAIL" -eq 0 ] && exit 0 || exit 1
