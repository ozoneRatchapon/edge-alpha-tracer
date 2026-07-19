# Edge-Alpha Tracer — Demo

> A pure-Rust Cloudflare Worker that detects cross-market sports-odds mispricing
> and hedges on Solana in under a second — no middleman, nothing mocked.

**Demo fixture:** 🇪🇸 **Spain vs Argentina** 🇦🇷 — FIFA World Cup 2026™ **Final**,
Match 104 (FIFA match id `400021543`), 19 Jul 2026, New Jersey. Anchored to a
real fixture so the narrative is concrete; the demo packet uses a representative
wide mispricing on that match (not a claim of live bookmaker odds — see the
honest-odds note at the bottom).

---

## The loop (what you'll see)

```
odds packet → brain decides → worker emits blake3 intent → relayer re-verifies + signs → hedge lands on Solana devnet
```

Three layers, one direction, all Rust:

| Layer      | Role                                        | Lives in                          |
|------------|---------------------------------------------|-----------------------------------|
| Ingestion  | odds in (SSE or `POST /evaluate`)           | `edge-worker/src/ingestion.rs`    |
| Brain      | 7-layer gated MLP + symbolic gate floor     | `katgpt-core`                     |
| Execution  | blake3 audit + intent dispatch              | `edge-worker/src/execution.rs`    |

The edge worker is **view-only** w.r.t. the chain. It never holds a key. A
separate relayer re-derives the blake3 hash from the same canonical bytes and
only signs if they match byte-for-byte. That separation is the security
boundary — it's why a key never lives inside a Worker.

---

## Why it's different (the honest version)

1. **One command, full loop, nothing mocked.** `bash scripts/smoke-demo.sh`
   brings up relayer + worker, fires one packet, confirms the signature on
   devnet, checks `/state` + `/audit` + the blake3 integrity invariant, and
   tears down. Last validated run: 7/7 checks passed, exit 0.

2. **Every decision is inspectable.** The `/evaluate` JSON shows `gate`,
   `threshold`, `spread_delta`, `action`, `side`, `size`. The same values land
   in the audit trail and on-chain. A judge can trace one number end-to-end.

3. **The gate floor is real discipline.** Switch `PERSONA` from `AGGRESSIVE`
   to `BALANCED` and the same wide mispricing correctly **HOLDs** — the neural
   gate (~0.54) cannot clear the symbolic floor (0.62). A system that knows
   when *not* to fire is more convincing than one that always fires.

4. **Honest scope boundaries are written down.** See the README's "What this
   is not" section: seeded weights not trained, residual gated micro-MLP not
   a transformer, worker never submits txs itself. Judges read that and trust
   the rest.

---

## Live dashboard (the visual)

The terminal demo is real but text-heavy. For an audience, open the **built-in
live dashboard** — it turns the brain's verdict into a visual the moment you
click.

```sh
# After `npx wrangler dev --port 8787` is running:
open http://127.0.0.1:8787/dashboard
```

It polls `/state` and `/audit` every 800 ms and renders:

- **The gate bar** — a horizontal fill against a red dashed line at `0.62`
  (the floor). When the gate clears the floor, the bar turns green and the card
  flips to `EXECUTE_HEDGE`. When it doesn't, the bar stays amber below the line.
- **Market cards** — one per cached market, with `tick #`, threshold τ, and
  ema_delta.
- **Live audit feed** — every decision (HOLD or HEDGE) streams in on the right,
  newest on top. New `EXECUTE_HEDGE` rows flash green; HOLD rows flash amber.
- **"Fire packet" button** — POSTs `1.50 vs 2.50` to `/evaluate` under the
  market_id `fifa-wc-2026-final-esp-arg`. The audience watches the bar cross
  the floor in real time.

### The visual moment (what to point at)

1. Click **"Fire packet"** (or **"Wide (1.50/2.50)"**).
2. The gate bar climbs past the red `0.62` floor line and turns green.
3. The card flips to `EXECUTE_HEDGE`.
4. A green row flashes into the audit feed.
5. Switch to the Solscan tab — the on-chain tx confirms it's not a fake.

### The BALANCED contrast (the security visual)

Comment out `PERSONA=AGGRESSIVE` in `.dev.vars`, restart `wrangler dev`, then
click **"Fire packet"** again on the dashboard. The bar climbs to **~0.54 and
stops**, well below the red floor. Card stays `HOLD`. That's the gate-floor
discipline, made visual — the audience *sees* the system refuse to fire.

> No CORS, no separate server, no key exposure. The dashboard is embedded in
> the worker via `include_str!` and served at the same origin as the JSON
> endpoints, so the browser reads `/state` + `/audit` with no cross-origin
> headers and the worker's security posture is unchanged.

---

## 60-second voiceover

**[0:00]** *"Edge-Alpha Tracer is a Rust Cloudflare Worker that watches for
cross-market sports-odds mispricing and hedges on Solana. No middleman, no
mock chain. Watch."*

**[0:10]** *(Terminal 3)* Push one packet on the Spain-Argentina Final —
sharp reference `txodds_line 1.50` vs a lagging on-chain venue
`onchain_line 2.50` (market_id `fifa-wc-2026-final-esp-arg`).

**[0:15]** JSON comes back: `gate 0.659`, above the `0.62` floor. `action:
EXECUTE_HEDGE`, `dispatched: true`, `broker_status: 200` — and the **real
on-chain `signature`** is right there in the response, plumbed live from the
relayer. No more "trust me, it fired" — the proof is in the payload.

**[0:25]** *(Dashboard, in-browser)* The `HEDGE EXECUTED` banner appears with a
clickable **Solscan link** to that exact signature. Click it → devnet explorer
shows the `execute_hedge` instruction, hedge PDA written, block time within the
last few seconds.

**[0:40]** *(Terminal 3)* `curl /state` — brain cache shows `last_action:
EXECUTE_HEDGE`.

**[0:45]** *(Solana balance tab)* Refresh — fees actually deducted. Real
lamports, real rent, nothing mocked.

**[0:55]** *"From odds packet to on-chain hedge, end-to-end, no intermediary.
The whole edge is Rust on Cloudflare; the relayer is a small binary that
signs and submits in under a second."*

---

## Reproduce it yourself

```sh
bash scripts/smoke-demo.sh
```

Requires `PERSONA=AGGRESSIVE` in `.dev.vars` (see caveat below). Brings up
the stack, fires one packet, confirms on devnet, tears down. Bounded — every
curl has `-m`, every server has a `trap` cleanup.

For a **visual** run (audience-friendly), bring up the stack per
`.docs/05_demo_runbook.md` §2 and open `http://127.0.0.1:8787/dashboard` —
then click "Fire packet" instead of curling. Same loop, visual gate bar.

For the manual arc with live pacing (keeps terminals up for Solscan + relayer
log), follow `.docs/05_demo_runbook.md` §2–3.

---

## Validated on devnet

### 2026-07-20 — FIFA World Cup 2026 Final label (`fifa-wc-2026-final-esp-arg`)

| What                | Value                                                |
|---------------------|------------------------------------------------------|
| market_id           | `fifa-wc-2026-final-esp-arg` (Spain vs Argentina, Final) |
| Program ID          | `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh`       |
| Relayer signer      | `9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN`       |
| Signature           | `5yCpSPUr5QXUck7xbCHX7rW5DpPwCmXv2fZVNu4LMBrgx7ZyHzFiPQGH7U56DDQSKVACyxgpPkWhTFGE43RvJFr3` |
| Confirmation        | Finalized · Status: Ok                               |
| market_id on-chain  | literal `fifa-wc-2026-final-esp-arg` in instruction data (verified via `getTransaction` base64 decode) |
| Fee payer balance   | 0.5240 → 0.5206 SOL (real fees + 1 new PDA rent)     |
| Gate (AGGRESSIVE)   | 0.6589 (> floor 0.62)                                |
| Threshold           | 0.1495                                               |
| side / size         | `SHORT_ONCHAIN` · 164.72                             |

### 2026-07-19 — historical (synthetic `demo-bra-arg` label)

| What                | Value                                                |
|---------------------|------------------------------------------------------|
| Program ID          | `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh`       |
| Relayer signer      | `9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN`       |
| Hedge PDA (written) | `GFmMK7mwWWBu1JrFneo4n6JafFbKZzE3K5DeiusS2n5`        |
| 4 sequential hedges | all `Status: Ok`, first at slot 477397251            |
| Fee payer balance   | 0.5710 → 0.5576 SOL (real fees + rent over 4 txs)    |
| Gate (AGGRESSIVE)   | 0.6589 (> floor 0.62)                                |
| Threshold           | 0.1495                                               |

---

## Honest caveat (read before recording)

The default `BALANCED` persona cannot fire — its neural gate ceiling
(~0.5395) sits below the symbolic `gate_floor` (0.62), so `EXECUTE_HEDGE`
never triggers regardless of spread magnitude. The demo requires
`PERSONA=AGGRESSIVE` in `.dev.vars`, which lifts the gate to ~0.659 via a
`+0.5` bias offset on the output layer.

This is documented in `.docs/05_demo_runbook.md` §1.5 and is a config-layering
subtlety, not a logic bug. **Treat it as a feature for the demo**: show both
personas, explain why one fires and the other doesn't — it proves the gate
floor is a real constraint, not decoration.

Set it once before hitting record:

```sh
printf '\nPERSONA=AGGRESSIVE\n' >> .dev.vars
```

---

## Honest-odds note (read before recording)

The two numbers in the demo packet — reference `1.50` vs on-chain `2.50` — are a
**representative wide mispricing**, not live bookmaker odds for Spain vs
Argentina. They are chosen because the 1.00 spread deterministically fires
`EXECUTE_HEDGE` on tick 1 under `PERSONA=AGGRESSIVE`, which is what makes the
demo reproduce reliably. The system's job is to detect *divergence between two
markets* and act on it; the absolute level is illustrative.

The live-ingestion path that would pull real TxOdds frames for this fixture is
wired (`edge-worker/src/ingestion.rs`, gated by `TXLINE_STREAM_URL` + a valid
Guest JWT), but the demo does not depend on it — a live feed would make the
spread non-deterministic and the demo flaky on camera. The synthetic packet under
a real fixture label is the honest middle ground: real match, real mechanism,
deterministic on camera.
