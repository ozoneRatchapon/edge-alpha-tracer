# Edge-Alpha Tracer

An ultra-low-latency, edge-resident validation node for cross-market sports-odds
mispricing. It runs a small neuro-symbolic evaluator **locally inside a
Cloudflare Worker (Wasm)** to flag `EXECUTE_HEDGE` intents when a TxOdds
reference line and an on-chain price diverge beyond a learned threshold, and it
content-addresses every verdict into an auditable trail.

> **Demoing this project?** See [`DEMO.md`](DEMO.md) — the judge-facing
> one-pager with the 60-second voiceover and the one-command reproduce script.

This README is written to be honest about what the system is, what it is not,
and where the hard scope boundaries sit.

---

## What this is

- A **pure-Rust, `wasm32-unknown-unknown` Cloudflare Worker** built on
  `workers-rs` (pinned to the `0.8` line). It compiles strictly inside the
  edge stack: no `tokio`, no `async_std`, no `std::thread`, single-threaded V8
  async only.
- A **3-layer data pipeline**: Ingestion (TxLINE SSE/NDJSON) → Brain
  (HeptaLayer evaluator) → Execution (audit + Solana intent hook).
- A **deterministic, seeded micro-evaluator** (`katgpt-core`) whose entire
  decision surface is unit-testable on native without a Workers runtime.

## What this is not (explicit scope boundaries)

- **`katgpt-core` is a local workspace crate, not a published crates.io
  dependency.** The project spec named a `katgpt-core` dependency with a
  `personality_composition` feature; since no such published crate exists, the
  neuro-symbolic engine is implemented locally under that exact name and feature
  flag rather than fabricated as a registry dependency. Depending on a
  nonexistent crate would fail to compile.
- **The "micro-transformer" is a residual gated recurrent micro-MLP**, not a
  multi-head attention model. Calling it a transformer in the colloquial sense
  would overclaim. It is a 7-layer sigmoid-gated stack with one residual skip
  connection and an EMA recurrent context — honest capability, spec-honouring
  naming.
- **Weights are deterministically seeded, not trained.** Reproducibility across
  native tests and the Wasm target is a hard requirement; online EMA-feedback
  bias adaptation happens per tick at runtime.
- **The edge Worker emits signed *intents*, it never submits on-chain
  transactions itself.** Embedding a keypair in a Worker would be a security
  anti-pattern. The edge node is view-only w.r.t. the chain: it produces a
  blake3 content-addressed intent that a separate off-chain relayer/signer
  (the `relayer` crate) re-verifies and submits. The relayer submits against a
  real, deployed Anchor program (`hedge_program`, live on Solana devnet at
  `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh`) — see "The on-chain hedge
  program" below.
- **The sub-second latency advantage comes from the push path
  (`POST /evaluate`), not the cron.** Cloudflare cron has a one-minute floor;
  the scheduled handler is a backstop re-sync of EMA/threshold state, not the
  low-latency path.

---

## Architecture — the 3-layer lifecycle

    [1. INGESTION]   stream_txline / POST body  ->  Vec<MarketPacket>
           |         (chunk-by-chunk SSE consumer; backstop batch path retained)
           |
    [2. BRAIN]        HeptaLayer forward pass  ->  (Decision, HedgeIntent)
           |          (synchronous, cache-bound)
    [3. EXECUTION]    blake3 finalize          ->  DispatchOutcome
                    KV audit + relayer dispatch (async)

### Layer 1 — Ingestion (`edge-worker/src/ingestion.rs`)
The scheduled handler consumes the TxLINE SSE response **chunk-by-chunk** via
`worker::ByteStream` (`run_tick_streaming`), parsing and validating each event
as soon as its blank-line boundary is observed — rather than buffering the full
body with `resp.text()` before parsing. `StreamingSseParser` is a pure,
unit-tested incremental SSE parser that tolerates chunk boundaries (including
splits inside multi-byte UTF-8). The legacy batch path (`poll_txline` /
`run_tick`) is retained as the testable baseline; `POST /evaluate` pushes bypass
Layer 1 entirely and feed a single packet straight to the brain.

**Two-credential auth + JWT renewal.** TxLINE's documented access flow requires
*two* credentials on every data request: the time-limited **Guest JWT** as
`Authorization: Bearer` and the persistent **API token** (activated on-chain
via `/api/token/activate`) as `X-Api-Token`. `fetch_txline_response` attaches
both. Because the Guest JWT is short-lived, a cold isolate may start with an
already-expired seed (`TXLINE_TOKEN`); on `HTTP 401` the worker renews the JWT
in place by calling `POST /auth/guest/start` on the host derived from
`TXLINE_STREAM_URL`, then retries the stream request once with the same API
token. The renewal is one-shot per tick (no retry loop); a second `401` surfaces
as a hard error so a broken activation is never silently masked.

### Layer 2 — Brain (`katgpt-core`, adapter in `edge-worker/src/brain.rs`)
A 7-layer gated MLP (`HeptaLayerComposition`, widths `[5,8,8,8,8,8,8,2]`) runs a
forward pass over five normalized features: `txodds`, `onchain`, `spread_delta`,
`ema_delta`, and a volatility proxy. The output produces a learned threshold `τ`
and a confidence `gate`. A crisp symbolic rule then decides:

    execute = (spread_delta > τ * (1 + safety_margin)) AND (gate >= gate_floor)

Each tick also performs one online gradient step on the threshold-producing
output bias, scaled by `adapt_lr` — the "Exponential Moving Average learning
feedback rate" from the spec. The recurrent EMA context is fed back as an input
feature on the next tick.

### Layer 3 — Execution (`edge-worker/src/execution.rs`)
Finalizes the intent with a blake3 digest (`intent_id = eit_<hash>`,
`audit_hash = <hash>` over a canonical little-endian byte encoding shared via
`katgpt_core::canonical_intent_bytes`), writes the audit footprint to the
`EDGE_AUDIT` KV namespace *and* the in-memory ring (durable trail before
dispatch), then POSTs the intent to the configured `SOLANA_INTENT_BROKER_URL`
only when the action is `EXECUTE_HEDGE`. The canonical byte encoding lives in
the dependency-light core so the off-chain relayer can reproduce the exact
digest at verify time without depending on the Worker runtime.

---

## Workspace layout

    edge-alpha-tracer/
    ├── Cargo.toml              workspace root (release profile, panic=abort)
    ├── rust-toolchain.toml     pins Rust 1.96 + wasm32 target
    ├── wrangler.jsonc          Cloudflare Worker config (cron, KV, vars)
    ├── katgpt-core/            the neuro-symbolic engine (serde-only)
    │   └── src/
    │       ├── lib.rs          index only
    │       ├── math.rs         SplitMix64 PRNG, sigmoid gate, EMA, helpers
    │       ├── heptalayer.rs   composition, per-market brain, domain types
    │       ├── encoding.rs     canonical byte encoding for cross-crate audit hashing
    │       └── personality.rs  personality_composition feature (risk personas)
    ├── edge-worker/            the workers-rs entry point
    │   └── src/
    │       ├── lib.rs          fetch + scheduled event handlers, routing
    │       ├── config.rs       config-driven env wiring (vars + secrets)
    │       ├── ingestion.rs    Layer 1: TxLINE SSE/NDJSON poll + parse
    │       ├── brain.rs        Layer 2 adapter: config + cache -> katgpt eval
    │       ├── execution.rs    Layer 3: blake3 audit, KV trail, relayer POST
    │       ├── pipeline.rs     orchestrator (run_tick / run_tick_streaming / run_single / run_manual)
    │       ├── state.rs        single-threaded in-isolate memory cache + audit ring
    │       └── types.rs        transport DTOs (HTTP envelopes, SSE frames)
    └── relayer/                off-chain signer/submitter for EXECUTE_HEDGE intents
        ├── Cargo.toml          solana-sdk/program/client + axum + blake3 + borsh
        ├── src/
        │   ├── lib.rs          index only
        │   ├── types.rs        RelayerError / RelayerResult (typed error surface)
        │   ├── verify.rs       blake3 audit-hash re-derivation (the security boundary)
        │   ├── instruction.rs  map verified intent -> pure Solana Instruction
        │   ├── signer.rs       load keypair from env (never embedded)
        │   ├── submit.rs       orchestrate verify -> build -> sign -> broadcast
        │   ├── config.rs       typed env wiring (RELAYER_RPC_URL, RELAYER_BIND, ...)
        │   ├── server.rs       axum HTTP intake: POST /intent, GET /healthz, /readyz
        │   └── bin/relayerd.rs the relayerd service binary
        └── (tests inline per the project convention)

Every file is under 1024 lines. `lib.rs` files are index-only.

---

## Runtime constraints (enforced)

- **No `std::thread`.** State lives in a `thread_local!` `RefCell` (Workers are
  single-threaded inside a V8 isolate). The pipeline never holds a `RefCell`
  borrow across an `.await` — all synchronous brain work happens inside one
  `with_cache` closure before any async I/O.
- **No tokio / async_std.** Async is driven by the V8 runtime via `worker`.
- **`wasm32-unknown-unknown` clean.** Verified with
  `cargo check --workspace --target wasm32-unknown-unknown`.
- **Deterministic inference.** `SplitMix64`-seeded weight init; identical seed
  produces bit-identical weights on native and Wasm.

---

## Build, test, lint

    # Native: check + clippy + tests
    cargo check --workspace
    cargo clippy --workspace --all-targets
    cargo test --workspace                       # 169 tests across three crates

    # The hard constraint: strict Wasm edge compilation.
    # The relayer is a native off-chain service (axum, tokio, solana-client)
    # and intentionally excluded from the wasm target — including it via
    # `--workspace` fails on `getrandom`'s lack of wasm32-unknown-unknown
    # support. Only the two edge crates compile to wasm.
    cargo check -p katgpt-core -p edge-worker --target wasm32-unknown-unknown

    # Local Worker dev / deploy (needs wrangler + worker-build)
    npx wrangler dev
    npx wrangler deploy

### CI

GitHub Actions (`.github/workflows/ci.yml`) gates every push and PR on:
`cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test --workspace`,
the wasm32 edge check (same exclusions as above), and a `cargo build` of the
`relayerd` binary. The toolchain pin in `rust-toolchain.toml` is honored
verbatim — CI never overrides the channel.

The test suite covers: deterministic weight init, sigmoid/EMA numerics, the
symbolic decision rule, EMA-feedback adaptation drift, persona composition,
SSE/NDJSON parsing tolerance, validation rejection, blake3 hashing determinism,
cache independence, and audit-ring eviction.

---

## Configuration (config-driven, from the environment)

All runtime wiring is read from Worker vars/secrets — never hard-coded, never
passed per-call.

Required vars (in `wrangler.jsonc`):

    TXLINE_STREAM_URL     TxLINE SSE endpoint (e.g. https://txline-dev.txodds.com/api/odds/stream)
                          The matching /auth/guest/start host is derived from this URL.
    SOLANA_PROGRAM_ID     target program id for hedge intents

Optional risk knobs (defaults shown):

    EMA_ALPHA=0.18        EMA feedback rate for the recurrent delta context
    ADAPT_LR=0.05         online learning rate for the threshold-bias step
    GATE_FLOOR=0.62       minimum confidence gate to fire EXECUTE_HEDGE
    SAFETY_MARGIN=0.04    fractional dead-band above tau
    MAX_HEDGE_SIZE=250    hard cap on notional hedge size per intent
    PERSONA=BALANCED      AGGRESSIVE | BALANCED | DEFENSIVE

Optional ingestion knobs (defaults shown):

    TXLINE_POLL_TIMEOUT_MS=25000  Wall-clock budget (ms) for a single TxLINE SSE poll.
                                  Bounds both `POST /tick` and the cron backstop via an
                                  `AbortController`, so a silent-but-open SSE connection
                                  (no live odds flowing outside match windows) cannot
                                  wedge a request indefinitely. Set to 0 to disable
                                  (local debugging only — the Workers cron runtime has
                                  its own wall-clock limit).

Secrets (set with `wrangler secret put`, never committed):

    TXLINE_TOKEN              TxLINE Guest JWT (Authorization: Bearer header). Time-limited;
                              obtained from POST /auth/guest/start on the matching host. The
                              worker renews it automatically on HTTP 401 using the derived host.
    TXLINE_API_TOKEN          TxLINE API token (X-Api-Token header). Persistent across JWT
                              renewals; obtained from POST /api/token/activate after the
                              on-chain subscribe transaction confirms.
    SOLANA_INTENT_BROKER_URL  relayer/signer endpoint for EXECUTE_HEDGE intents
                              (SIGN_MODE=relayer only; see below).
    RELAYER_SEED              Plan 002 — worker-resident signer (SIGN_MODE=worker only).
                              The 32-byte Ed25519 seed as LOWERCASE HEX (64 chars) the
                              worker signs with. Mainnet hazard: no process boundary
                              between brain and signer — keep on devnet / demo.
    SOLANA_RPC_URL            Plan 002 — Solana JSON-RPC endpoint the worker broadcasts
                              via when SIGN_MODE=worker (e.g. https://api.devnet.solana.com).

Worker-resident signer (Plan 002, `SIGN_MODE`):

    SIGN_MODE=relayer         default (production). EXECUTE_HEDGE intents POST to
                              `SOLANA_INTENT_BROKER_URL`; the native relayer signs +
                              broadcasts and returns `{ signature, relayer_pubkey }`.
                              Byte-untouched when `SIGN_MODE` is unset or `relayer`.
    SIGN_MODE=worker          free-tier / dev / demo. The worker signs + submits
                              in-process via V8 SubtleCrypto (Ed25519 + SHA-256) and
                              JSON-RPC `sendTransaction`, reading `RELAYER_SEED` +
                              `SOLANA_RPC_URL`. If either is unset the intent is
                              recorded but not dispatched (record-only, like an unset
                              broker URL). Phase 0 (issue 003) proved V8 SubtleCrypto
                              produces byte-identical Ed25519 signatures to
                              `ed25519-dalek`; the full port is byte-parity tested
                              against `solana-sdk` (instruction data, PDA, message,
                              transaction assembly). Mainnet stays `SIGN_MODE=relayer`.

KV binding:

    EDGE_AUDIT   durable audit trail namespace

Local development (`wrangler dev`):

    For local dev, secrets are read from `.dev.vars` (dotenv format, gitignored)
    rather than `wrangler secret put`. A copy-ready template is committed as
    `.dev.vars.example`:

        cp .dev.vars.example .dev.vars      # then paste real values

    The TxLINE credentials (`TXLINE_TOKEN`, `TXLINE_API_TOKEN`) are obtained by
    running `scripts/txline-activate/activate.mjs` (Phase A flow — Guest JWT →
    Token-2022 ATA → on-chain subscribe → API token activation). That script
    writes `jwt.txt` / `api_token.txt` next to itself; copy their contents into
    the matching keys in `.dev.vars`.

    `SOLANA_INTENT_BROKER_URL` defaults to the local relayerd dev server
    (`http://127.0.0.1:8788`); build and run it with:

        cargo build -p relayer && ~/.cargo/target/debug/relayerd

---

## HTTP API

All responses use a uniform `Envelope<T>` shape: `{ ok, result, error, ts_ms }`.

    GET    /health       liveness probe ("ok")
    GET    /dashboard    live visual dashboard (embedded HTML, same-origin; see DEMO.md)
    GET    /             build/version info
    GET    /state        read-only view of the in-isolate memory cache
    GET    /state/:id    single-market detail (cached verdict + brain state)
    GET    /audit        recent audit ring (optional `?market=` / `?limit=`)
    DELETE /state/:id    admin: drop one market from the in-isolate cache (KV trail untouched)
    POST   /evaluate     push path: one packet -> Brain -> Execution (lowest latency)
    POST   /tick         manual trigger (optional inline packets; else real TxLINE poll)
    POST   /reset        admin: wipe the entire in-memory cache (KV trail untouched)

`POST /evaluate` is the lowest-latency path: a feeder pushes one packet, the
brain evaluates it synchronously, and — if the verdict is `EXECUTE_HEDGE` — the
execution layer records the audit footprint and dispatches the intent to the
relayer within the same request.

---

## Honest notes on the model

- The decision geometry is fixed by a seed; the only "learning" is the online
  threshold-bias EMA step. This is deliberate: it keeps inference reproducible
  and auditable, which matters for a system whose output is a hedge intent.
- `RiskPersona` composition offsets the two output-layer biases and swaps the
  runtime `RiskParams`; it is a deterministic, auditable transform, not an
  opaque "AI mood".
- The audit hash covers a canonical little-endian byte encoding of the intent's
  fields (not its JSON), so the digest is reproducible bit-for-bit across crate
  versions, float-formatting, and targets. The encoding now lives in
  `katgpt-core` (`canonical_intent_bytes`), so the edge worker at finalize time
  and the relayer at verify time share a single source of truth rather than
  duplicating the layout.

---

## The off-chain relayer (`relayer/`)

A native Rust service that consumes the `EXECUTE_HEDGE` intents the edge worker
POSTs to `SOLANA_INTENT_BROKER_URL`. It is the other half of the edge node's
view-only contract: the Worker never holds a keypair, so signing and on-chain
submission happen here, behind a security boundary.

**Security boundary.** `verify::verify_intent` re-derives the blake3 audit hash
from the canonical byte encoding and refuses any intent whose claimed
`audit_hash` does not match. The relayer never trusts the edge transport — it
trusts only the math it can reproduce itself. A tampered `size`, `side`,
`market_id`, or `nonce` produces a divergent digest and is rejected with a
non-retriable 400 before any RPC call.

**Pipeline.** `POST /intent` → deserialize → verify → build instruction → fetch
recent blockhash → sign → broadcast → return the on-chain signature. Verify and
build are pure and unit-testable without an RPC; only the submit step does I/O.

**Keypair.** Loaded from `RELAYER_KEYPAIR` (base58 of the full 64-byte
seed+pubkey) or `RELAYER_KEYPAIR_FILE` (path to a Solana CLI `id.json`), never
embedded. A load failure at startup does not abort: the service boots in
liveness-only mode, `/readyz` returns 503, and `/intent` refuses traffic until
the operator fixes the keypair. Error messages are sanitized so the secret
bytes never appear in logs or HTTP responses.

**On-chain target (deployed).** The relayer submits against the real Anchor
`hedge_program`, deployed and verified live on Solana devnet at
`FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh` (see "The on-chain hedge
program" below for the program, its IDL, and the E2E-verified wire contract).
The instruction discriminator in `instruction.rs` is the real Anchor convention
for `execute_hedge` — the first 8 bytes of `sha256("global:execute_hedge")`,
matching the deployed IDL byte-for-byte. The Borsh args layout (`ExecuteHedgeArgs`
in both `instruction.rs` and the program's `state.rs`) is locked: any future
field change (e.g. redefining `size` as `u64` quanta) MUST be applied on both
sides simultaneously, since the wire format is raw Borsh with no version tag.
The relayer builds against whatever `target_program_id` the intent carries, so
routing a market to a different cluster/program is the operator's choice.

**Run.**

    RELAYER_RPC_URL=https://api.mainnet-beta.solana.com \
    RELAYER_KEYPAIR=<base58> \
    cargo run -p relayer --bin relayerd

### Relayer configuration (from the environment)

Required:

    RELAYER_RPC_URL    Solana JSON-RPC endpoint the submitter broadcasts to

One-of (signer; if absent, boots liveness-only):

    RELAYER_KEYPAIR        base58 of full 64-byte keypair (seed + pubkey)
    RELAYER_KEYPAIR_FILE   path to a Solana CLI id.json keypair file

Optional:

    RELAYER_BIND   HTTP bind address (default 0.0.0.0:8788)
    RUST_LOG       tracing filter (default `relayer=info`)

### Relayer HTTP API

    POST /intent    submit one finalized EXECUTE_HEDGE intent (JSON HedgeIntent)
    GET  /healthz   liveness probe (200 unconditional, {"ok":true})
    GET  /readyz    readiness probe (200 with signer; 503 without)

Error bodies carry a typed `error` category, a `message`, and a `retriable`
flag. Request errors (tampered hash, non-hedge action, bad program id) return
4xx and are never retriable; relayer-state errors (keypair/config) return 500
and are retriable after operator fix; RPC submit failures return 502 and are
retriable.

## The on-chain hedge program (`hedge-program/`)

A real, deployed Anchor 1.x program that is the autonomous agent's on-chain
execution footprint. It lives in its own Cargo workspace
(`hedge-program/`, excluded from the worker/relayer workspace so it can never
break the core build) and ships a single instruction, `execute_hedge`, that
the relayer calls the instant the brain layer flags a mispricing.

**Deployed & verified on Solana devnet.**

| Field              | Value                                                        |
|--------------------|--------------------------------------------------------------|
| Program id         | `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh`               |
| Cluster            | devnet                                                       |
| Owner              | `BPFLoaderUpgradeab1e` (standard upgradeable loader)         |
| Authority          | the deployer wallet (upgradeable)                            |
| `.so` size         | 147,696 bytes                                                |
| Compute per ix     | ~10,080 CU (verified on-chain)                               |

**Instruction: `execute_hedge`.** Validates the payload (side tag, gate range,
size finiteness), initialises a `HedgePosition` PDA, and emits a
`HedgeExecuted` event. The account layout is the three-account shape the
relayer builds:

| # | account          | signer | writable | role                                |
|---|------------------|:------:|:--------:|-------------------------------------|
| 0 | `relayer`        |   ✓    |    ✓     | fee payer + recorded authority      |
| 1 | `hedge_position` |        |    ✓     | PDA being initialised (rent-funded) |
| 2 | `system_program` |        |          | required by `init` for rent         |

**PDA seed scheme (replay protection).** Seeds are `[b"hedge",
blake3(intent_id)]`. The raw `intent_id` is 68 bytes
(`eit_` + 64-char blake3 hex), which exceeds Solana's 32-byte-per-seed cap and
silently yields no bump — so both sides seed on its 32-byte blake3 digest
instead. A replayed submission of the same intent collides at `init` (account
already exists), giving the on-chain half of the replay protection the relayer
also enforces via its monotonic nonce.

**Wire contract (E2E-verified).** The instruction discriminator
(`sha256("global:execute_hedge")[..8]` = `364769e92a979a6e`) and the Borsh
`ExecuteHedgeArgs` layout (10 fields, including the trailing `hash: [u8;32]`)
are byte-for-byte mirrors on both the relayer (`instruction.rs`) and the
program (`state.rs`). The contract has been verified live: multiple relayer →
devnet submissions landed, each creating a `HedgePosition` PDA with the correct
Anchor account discriminator (`sha256("account:HedgePosition")[..8]` =
`58532aee7d63fc34`), the correct owner, and the intent's `intent_id` stored
verbatim in the account data.

**IDL.** The generated IDL is committed at `idl/hedge_program.json` for
inspection. The on-chain `.so` and keypair live under the gitignored
`hedge-program/target/`.

**E2E test.** `relayer::submit::tests::submit_lands_execute_hedge_on_devnet`
is a gated (`#[ignore]`) integration test that drives the full relayer →
devnet → PDA-init path against the deployed program. Run it with a funded
keypair:

    cargo test -p relayer --lib submit_lands_execute_hedge_on_devnet -- --ignored --nocapture

**Roadmap (post-hackathon).** Vault custody (SPL-USDC), `size` as `u64`
quanta, an authority allow-list for relayers, and a `settle_position`
instruction that CPIs into TxLINE's `validate_stat` via Merkle proofs for
trustless resolution.

## License

Apache-2.0.