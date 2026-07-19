# 05 — Demo Runbook (≤ 5 min recording)

> Recording script for the hackathon demo. Uses the **push path** (`POST /evaluate`)
> — the lowest-latency route, unaffected by the SSE ingestion work in `.docs/03`.
> Shows the full loop: mispricing detection → `EXECUTE_HEDGE` → relayer signs →
> on-chain PDA on Solscan → live `/state` mutation.

---

## 0. What the Demo Proves (the narrative)

> *"Edge-Alpha Tracer is a pure-Rust Cloudflare Worker that detects cross-market
> sports-odds mispricing and hedges on-chain in under a second — no intermediary,
> no off-chain sequencer. Watch me push one odds packet and watch the hedge land
> on Solana devnet."*

The demo arc:
1. **Push** a mispriced odds packet to `/evaluate` (the feeder → worker edge).
2. **Brain** warms its EMA + gate confidence across a few packets, then fires `EXECUTE_HEDGE`.
3. **Worker** POSTs the intent to the relayer and writes a blake3 audit snapshot to KV.
4. **Relayer** re-verifies the audit hash, signs, and submits the on-chain hedge tx.
5. **On-chain PDA** appears on Solscan (devnet).
6. **`/state`** reflects the new hedge live — no refresh, no backend restart.

---

## 1. Pre-Recording Checklist (5 min before hitting record)

Run through the whole sequence once off-camera so nothing surprises you live.

```sh
# 1. Relayer built + worker built + secrets present (all validated in .docs/03).
ls ~/.cargo/target/debug/relayerd                       # relayer binary
ls edge-worker/build/worker/shim.mjs                    # worker wasm shim
jq -r 'keys[]' .dev.vars                                # TXLINE_TOKEN, TXLINE_API_TOKEN, SOLANA_INTENT_BROKER_URL

# 2. Devnet wallet funded (hedge tx needs lamports for fees).
solana balance --url devnet                             # keep this tab open for the demo
#   If 0 SOL: solana airdrop 2 --url devnet   (devnet faucet is rate-limited; may need retries)

# 3. Open these tabs/windows before recording:
#    - Terminal 1: relayer log (will tail live)
#    - Terminal 2: wrangler dev (will start here)
#    - Terminal 3: the curl commands (the demo itself)
#    - Browser 1: https://solscan.io/account/<RELAYER_PUBKEY>?cluster=devnet
#    - Browser 2: (will navigate to the hedge PDA after the tx lands)
```

The relayer pubkey (for the Solscan tab) — capture it once:
```sh
# After bringing the relayer up in §2, grab it from the readyz response:
curl -s http://127.0.0.1:8788/readyz | jq -r .pubkey
```

---

## 2. Bring Up the Stack (record this part — it shows the local-first design)

```sh
# Terminal 1: relayer (intent broker / signer on 127.0.0.1:8788)
export RELAYER_RPC_URL=https://api.devnet.solana.com
export RELAYER_KEYPAIR_FILE="$HOME/.config/solana/id.json"
export RUST_LOG=relayer=info
~/.cargo/target/debug/relayerd
```

Expected first lines:
```
INFO relayerd: relayerd starting bind=0.0.0.0:8788 rpc_url=https://api.devnet.solana.com
INFO relayerd: signer loaded; relayer is ready to sign EXECUTE_HEDGE intents pubkey=9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN
INFO relayerd: HTTP intake listening (POST /intent, GET /healthz, GET /readyz) bind=0.0.0.0:8788
```

```sh
# Terminal 2: worker (edge on 127.0.0.1:8787, reading .dev.vars)
npx wrangler dev --port 8787 --ip 127.0.0.1
```

Wait for:
```
⎔ Starting local server...
[wrangler:info] Ready on http://127.0.0.1:8787
```

Sanity (Terminal 3, off-camera ok):
```sh
curl -s http://127.0.0.1:8787/health        # -> ok
curl -s http://127.0.0.1:8787/ | jq .ok     # -> true
```

---

## 3. The Demo (≤ 90 seconds of footage)

### Voiceover cue
> *"I'll push a single odds packet for a fictional market. The worker evaluates
> it through the Brain — EMA-smoothed spread, adaptive threshold, confidence
> gate — and if the mispricing clears the gate, it fires an EXECUTE_HEDGE intent
> straight to the relayer."*

### Step 1 — First packet (cold EMA → HOLD, shows the gate isn't trigger-happy)

```sh
curl -s -X POST http://127.0.0.1:8787/evaluate \
  -H 'Content-Type: application/json' \
  -d '{"market_id":"demo-bra-arg","txodds_line":1.50,"onchain_line":2.50}' | jq .
```

Expected (first tick, gate below floor — `HOLD`):
```json
{
  "ok": true,
  "result": {
    "market_id": "demo-bra-arg",
    "spread_delta": 0.40,
    "threshold": <...>,
    "gate": 0.<...>,
    "action": "HOLD",
    "side": "NONE",
    "size": 0
  },
  "ts_ms": <...>
}
```

### Voiceover cue
> *"One tick isn't enough — the Brain needs to confirm the mispricing is
> sustained, not a stale-quote blip. A few more packets warm the EMA and the
> confidence gate climbs."*

### Step 2 — Warm the EMA (2–3 more identical packets, gate climbs)

```sh
# Repeat the same curl 2-3 times quickly. Watch `gate` rise toward the floor (0.62).
for i in 1 2 3; do
  curl -s -X POST http://127.0.0.1:8787/evaluate \
    -H 'Content-Type: application/json' \
    -d '{"market_id":"demo-bra-arg","txodds_line":1.50,"onchain_line":2.50}' | jq '{action, gate, spread_delta}'
  sleep 0.5
done
```

You should see `gate` climb across iterations. When it crosses `GATE_FLOOR=0.62`
*minus* `SAFETY_MARGIN=0.04`, the action flips:

```json
{"action": "EXECUTE_HEDGE", "gate": 0.66, "spread_delta": 0.40}
```

> **Note:** if the hedge doesn't fire after 4 packets, widen the mispricing
> (e.g. `txodds_line:1.20, onchain_line:2.80`) — the exact firing point depends
> on the EMA convergence, which is config-tunable via `EMA_ALPHA` / `GATE_FLOOR`.

### Step 3 — The EXECUTE_HEDGE response (the moment)

When it fires, the full response carries the dispatch outcome alongside the
decision:

```json
{
  "ok": true,
  "result": {
    "market_id": "demo-bra-arg",
    "spread_delta": 0.40,
    "threshold": <...>,
    "gate": 0.66,
    "action": "EXECUTE_HEDGE",
    "side": "LONG_ONCHAIN",
    "size": 250.0,
    "dispatch": {
      "market_id": "demo-bra-arg",
      "action": "EXECUTE_HEDGE",
      "broker_status": 200,
      "audit_key": "audit:<ts_ms>:demo-bra-arg",
      "dispatched": true
    }
  },
  "ts_ms": <...>
}
```

`broker_status: 200` + `dispatched: true` = the relayer accepted and signed it.

### Voiceover cue
> *"`dispatched: true`, `broker_status: 200` — the relayer took it. Let's watch
> the signature land on-chain."*

### Step 4 — Relayer log (Terminal 1)

Switch to the relayer terminal. You should see:
```
INFO relayerd: received intent market_id=demo-bra-arg action=EXECUTE_HEDGE audit_hash=<blake3>
INFO relayerd: signature confirmed sig=<58-base58...> slot=<...>
```

### Step 5 — On-chain PDA (Browser 2)

Open the signature on Solscan:
```sh
# Grab the sig from the relayer log, or query the relayer's last outcome:
# (if the relayer exposes a /last endpoint — otherwise copy from the log line above)
```

Paste into: `https://solscan.io/tx/<SIG>?cluster=devnet`

Show:
- The `EXECUTE_HEDGE` instruction decoded.
- The hedge PDA created/updated.
- Block time within the last few seconds.

### Step 6 — Live `/state` mutation (Terminal 3)

```sh
curl -s http://127.0.0.1:8787/state | jq '.markets[] | select(.market_id=="demo-bra-arg")'
```

Expected — the in-isolate brain cache now reflects the hedge:
```json
{
  "market_id": "demo-bra-arg",
  "tick_count": 4,
  "ema_delta": <...>,
  "last_threshold": <...>,
  "last_gate": 0.66,
  "last_action": "EXECUTE_HEDGE"
}
```

### Voiceover cue (close)
> *"From odds packet to on-chain hedge, end-to-end, no intermediary. The whole
> edge pipeline is Rust, running on a Cloudflare Worker; the relayer is a
> 12 MB binary that signs and submits in under a second."*

---

## 4. Optional Add-Ons (if time allows)

### 4.1 Audit trail durability

```sh
curl -s http://127.0.0.1:8787/audit | jq '.entries[-3:]'
```

Shows the last 3 audit entries with their blake3 `audit_hash` — proves every
decision (HOLD or HEDGE) is content-addressed and persisted to the `EDGE_AUDIT`
KV namespace.

### 4.2 Risk-personality swap

In `wrangler.jsonc`, change `PERSONA` from `BALANCED` to `AGGRESSIVE`, restart
`wrangler dev`, re-run §3 — the gate fires sooner. Shows the config-driven risk
model.

### 4.3 Teardown

```sh
# Ctrl-C in Terminal 2 (wrangler), then Terminal 1 (relayer).
# Confirm ports freed:
lsof -nP -iTCP:8787 -sTCP:LISTEN ; lsof -nP -iTCP:8788 -sTCP:LISTEN
```

---

## 5. Honest Caveats for the Operator

- **The exact firing tick count varies.** The gate is an online-learned
  confidence, not a fixed threshold. A wider mispricing (`1.20 vs 2.80`) fires
  in 1–2 ticks; a narrow one may take 4–5 or never fire. Rehearse §3 once before
  recording so you know the count for your chosen numbers.
- **Devnet RPC can lag.** If `solana balance` or the tx confirm stalls, switch
  to a paid RPC (`HELius`/`QuickNode` devnet endpoint) via
  `RELAYER_RPC_URL` for the demo — it removes a flaky variable.
- **The `/evaluate` path is the demo channel precisely because it's unaffected
  by the SSE ingestion work.** Don't demo `/tick` — outside a live match window
  it (correctly) times out after 25 s, which looks like a stall on camera.
- **The relayer keypair is your devnet wallet.** The on-chain tx is real (real
  fees, real state mutation on devnet). Nothing is mocked.

---

## 6. Recording Tips

- **Screen layout:** Terminal 1 (relayer) bottom-left, Terminal 3 (curl) top-left,
  Browser (Solscan) right-half. Hide everything else.
- **Pace:** the whole arc is ~90 s. Don't rush §3 Step 2 (the warming) — it's
  the proof the system isn't trigger-happy, which is the whole security story.
- **Zoom the JSON.** Pipe every curl through `| jq .` so the `action` field is
  legible at 1080p.
- **Keep a `solana balance` tab open** and refresh it after the hedge — the
  fee deduction is a satisfying visible proof the tx really landed.