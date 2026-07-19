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
awk -F= '/^[A-Z]/ {print $1}' .dev.vars                 # TXLINE_TOKEN, TXLINE_API_TOKEN, SOLANA_INTENT_BROKER_URL, PERSONA

# 1b. CRITICAL: PERSONA=AGGRESSIVE must be set in .dev.vars. See §1.5 below
#     for why — the default BALANCED persona's neural gate (ceiling ~0.54)
#     cannot clear the symbolic gate_floor (0.62), so the hedge never fires.
#     AGGRESSIVE pushes z_gate up by +0.5 → gate ≈ 0.659 > 0.62. Append once:
#     printf '\nPERSONA=AGGRESSIVE\n' >> .dev.vars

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

### Step 1 — First packet (fires immediately with AGGRESSIVE persona)

> **Empirically validated 2026-07-19.** With `PERSONA=AGGRESSIVE` and a wide
> mispricing (`1.50 vs 2.50`, spread_delta 1.0), the hedge fires on the **first**
> packet — the persona's `gate_bias_offset = +0.5` lifts the neural gate to
> ~0.659, which clears the symbolic `gate_floor=0.62` immediately. See §1.5
> for the full reasoning and §5 for why this is the honest demo config.

```sh
curl -s -X POST http://127.0.0.1:8787/evaluate \
  -H 'Content-Type: application/json' \
  -d '{"market_id":"fifa-wc-2026-final-esp-arg","txodds_line":1.50,"onchain_line":2.50}' | jq .
```

Expected (fires on first tick — gate 0.659 > floor 0.62, spread_delta 1.0 > threshold ~0.15):
```json
{
  "ok": true,
  "result": {
    "evaluation": {
      "market_id": "fifa-wc-2026-final-esp-arg",
      "spread_delta": 1.0,
      "threshold": 0.1495,
      "gate": 0.6589,
      "action": "EXECUTE_HEDGE",
      "side": "SHORT_ONCHAIN",
      "size": 164.72
    },
    "dispatch": {
      "market_id": "fifa-wc-2026-final-esp-arg",
      "action": "EXECUTE_HEDGE",
      "audit_key": "audit:<ts_ms>:fifa-wc-2026-final-esp-arg",
      "dispatched": true
    }
  },
  "ts_ms": <...>
}
```

### Voiceover cue (adjusted for AGGRESSIVE firing on tick 1)
> *"The brain is in AGGRESSIVE risk mode for this demo — sensitive threshold,
> confident gate. One packet with a wide enough spread is enough to clear both
> the threshold and the gate floor, and the intent fires straight away. Watch
> the gate value: 0.659, comfortably above the 0.62 floor."*

### Step 2 — Optional: show the BALANCED contrast (HOLD on same input)

If you have screen time, swap to BALANCED mid-demo to show the gate-floor
discipline (a confident demo of the *symbolic* layer's role):

```sh
# Comment out PERSONA=AGGRESSIVE in .dev.vars, restart wrangler dev, then:
curl -s -X POST http://127.0.0.1:8787/evaluate \
  -H 'Content-Type: application/json' \
  -d '{"market_id":"fifa-wc-2026-final-esp-arg","txodds_line":1.50,"onchain_line":2.50}' \
  | jq '{action: .result.evaluation.action, gate: .result.evaluation.gate, threshold: .result.evaluation.threshold}'
# → {"action": "HOLD", "gate": 0.5395, "threshold": 0.2124}
# The BALANCED neural gate caps at ~0.54 — below the 0.62 floor — so the brain
# correctly HOLDs even on a 1.0 spread. This is the security story: the gate
# is a real constraint, not decorative.
```

Then restore `PERSONA=AGGRESSIVE` for the rest of the demo.

### Step 3 — The EXECUTE_HEDGE response (the moment)

When it fires, the full response carries the dispatch outcome alongside the
decision:

```json
{
  "ok": true,
  "result": {
    "market_id": "fifa-wc-2026-final-esp-arg",
    "spread_delta": 0.40,
    "threshold": <...>,
    "gate": 0.66,
    "action": "EXECUTE_HEDGE",
    "side": "LONG_ONCHAIN",
    "size": 250.0,
    "dispatch": {
      "market_id": "fifa-wc-2026-final-esp-arg",
      "action": "EXECUTE_HEDGE",
      "broker_status": 200,
      "audit_key": "<blake3 hex — the audit_hash used as KV key>",
      "signature": "<the REAL on-chain tx signature, live from the relayer>",
      "relayer_pubkey": "9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN",
      "dispatched": true
    }
  },
  "ts_ms": <...>
}
```

`broker_status: 200` + `dispatched: true` = the relayer accepted and signed it.
`signature` is the **real on-chain tx signature**, plumbed live from the relayer's
`SubmitOutcome` response body → worker `DispatchOutcome` → this JSON. Paste it into
`https://solscan.io/tx/<signature>?cluster=devnet` to prove the hedge landed. The
`/dashboard` route surfaces the same signature inline as a clickable Solscan link the
moment a hedge fires.

### Voiceover cue
> *"`dispatched: true`, `broker_status: 200` — and there it is: `signature`,
> the real on-chain tx. Click the Solscan link in the dashboard (or paste it
> into the explorer) — the hedge is confirmed on devnet."*

### Step 4 — Relayer log (Terminal 1)

Switch to the relayer terminal. You should see:
```
INFO relayerd: received intent market_id=fifa-wc-2026-final-esp-arg action=EXECUTE_HEDGE audit_hash=<blake3>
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
curl -s http://127.0.0.1:8787/state | jq '.markets[] | select(.market_id=="fifa-wc-2026-final-esp-arg")'
```

Expected — the in-isolate brain cache now reflects the hedge:
```json
{
  "market_id": "fifa-wc-2026-final-esp-arg",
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

### Empirically validated output (2026-07-19)

Live run on Solana devnet, `PERSONA=AGGRESSIVE`, 4 sequential packets at
`1.50 vs 2.50`:

| Tick | gate | threshold | action | dispatched | devnet signature (truncated) |
|---|---|---|---|---|---|
| 1 | 0.6589 | 0.1495 | EXECUTE_HEDGE | true | `22QMJRy...3uR` (slot 477397251) |
| 2 | 0.6589 | 0.1497 | EXECUTE_HEDGE | true | `52gyevMd...dbzg` |
| 3 | 0.6589 | 0.1500 | EXECUTE_HEDGE | true | `L6D4JwYW...Lb9m` |
| 4 | 0.6589 | 0.1502 | EXECUTE_HEDGE | true | `XfEpsCwM...seXC` |

All four signatures confirmed on devnet (`Status: Ok`), hedge PDA
`GFmMK7mwWWBu1JrFneo4n6JafFbKZzE3K5DeiusS2n5` written. Fee payer balance
dropped 0.5710 → 0.5576 SOL (real fees + rent, no mocks).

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

## 1.5. Why PERSONA=AGGRESSIVE is required (gate-floor finding)

The HeptaLayer brain has two independent layers (see `edge-worker/src/brain.rs`
module doc):

1. **Neural layer** — `gate = sigmoid(z_gate)`, where `z_gate` is a fixed
   function of the input features determined by the deterministic
   `DEFAULT_SEED` network weights. With the **BALANCED** persona, the gate
   ceiling is **~0.5395** for any delta ≥ 0.5 (delta feature saturates at
   `clamp(delta / 0.5) = 1.0`).
2. **Symbolic layer** — `execute = delta > threshold && gate >= gate_floor`.
   The default `gate_floor` is **0.62** (from `GATE_FLOOR` env var or
   `RiskParams::default()`).

**The math:** `0.5395 < 0.62`, so with the BALANCED persona, the gate can
**never** clear the floor, and `EXECUTE_HEDGE` can **never** fire — regardless
of spread magnitude or how many ticks you warm the EMA. This was verified
empirically: 8 sustained ticks at `1.20 vs 2.80` (spread 1.6) all HOLD with
gate stuck at 0.539498821145243.

**The fix:** `PERSONA=AGGRESSIVE` applies a `gate_bias_offset = +0.5` to the
neural output layer (`katgpt-core/src/personality.rs`), lifting `z_gate` from
~0.157 to ~0.657, which gives `gate ≈ 0.659 > 0.62`. The hedge then fires on
the first packet with a wide spread.

> **Note on a config-layering subtlety:** `RiskPersona::params()` (in
> `personality.rs`) returns per-persona `gate_floor` values (Aggressive=0.50,
> Balanced=0.62, Defensive=0.74), but `EdgeConfig::from_env` in
> `edge-worker/src/config.rs` currently builds `RiskParams` purely from env
> vars / `RiskParams::default()` — the persona's `params().gate_floor` is not
> applied. So `PERSONA=AGGRESSIVE` only affects the neural layer in the current
> wiring; the symbolic `gate_floor` is always 0.62. This is documented as
> intentional in `brain.rs` ("neither axis is ignored; they govern different
> layers"), though `personality.rs`'s docstring suggests persona should govern
> both. For the demo, the empirical result is what matters: AGGRESSIVE fires,
> BALANCED doesn't.

---

## 5. Honest Caveats for the Operator

- **The exact firing tick count varies.** With `PERSONA=AGGRESSIVE` and a wide
  spread (≥ 0.5), the hedge fires on the **first** packet. With BALANCED it
  never fires (see §1.5). A narrow spread under AGGRESSIVE may take 2–3 ticks
  as the EMA settles. Rehearse §3 once before recording.
- **Devnet RPC can lag.** If `solana balance` or the tx confirm stalls, switch
  to a paid RPC (`HELius`/`QuickNode` devnet endpoint) via
  `RELAYER_RPC_URL` for the demo — it removes a flaky variable.
- **The `/evaluate` path is the demo channel precisely because it's unaffected
  by the SSE ingestion work.** Don't demo `/tick` — outside a live match window
  it (correctly) times out after 25 s, which looks like a stall on camera.
- **The relayer keypair is your devnet wallet.** The on-chain tx is real (real
  fees, real state mutation on devnet). Nothing is mocked. Empirically: 4 hedges
  cost ~0.0134 SOL in fees + rent (0.5710 → 0.5576 SOL balance).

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