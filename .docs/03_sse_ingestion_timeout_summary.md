# 03 — SSE Ingestion Timeout Summary

> Resolution documentation for `.issues/002_sse_ingestion_hang`.
> Status: **merged into `develop` (fast-forward)**, awaiting operator smoke test.

| | |
|---|---|
| **Branch** | `feature/02_sse_ingestion_timeout` → merged into `develop` |
| **Commit** | `0b5bcd5` — `fix(ingestion): bound TxLINE SSE poll with AbortController timeout` |
| **Parent**  | `89f9c9a` — `feat(ingestion): wire TxLINE two-credential auth + Guest JWT renewal` |
| **Diff**    | 7 files, +366 / −21 |
| **Date**    | 2026-07-19 |
| **Issue**   | `.issues/002_sse_ingestion_hang.md` (marked resolved, §10) |

---

## 1. Problem

Both ingestion paths into the TxLINE `/api/odds/stream` SSE endpoint hung indefinitely
when the connection was accepted (auth passed, `200 OK`) but no body bytes arrived.
This is the steady state **outside live match windows** — exactly when an operator
is most likely to manually poll via `POST /tick`.

- **`poll_txline`** (`POST /tick` manual trigger) blocked on `resp.text().await`
  forever waiting for body bytes that never arrived.
- **`run_tick_streaming`** (cron backstop) blocked on `stream.next().await` in the
  chunk-consume loop for the same reason.
- **Production soft-mitigated** by the Workers wall-clock limit (30 s free / 5 min paid)
  killing the isolate mid-tick, but with no graceful exit and no partial-event flush.
- **Local `wrangler dev` hung forever**, breaking the operator workflow.

A bundled trivial bug compounded this: `POST /tick` with a **truly empty body**
(_zero bytes, not `{}`) returned `HTTP 500` with `"failed to get JSON for body value"`
because `req.json().await?` invokes `JSON.parse("")` under the hood, which throws —
even though every field of `TickRequest` is `#[serde(default)]`.

The push path (`POST /evaluate`) was entirely unaffected; it bypasses ingestion.

## 2. Solution — Option A: `AbortController` Wall-Clock Timeout

Arm a `worker::AbortController` via `spawn_local(Delay + abort)`, bounded by
`TXLINE_POLL_TIMEOUT_MS` (default `25_000` ms — under the 30 s free-tier cron
wall-clock limit). The signal threads through the full fetch stack:

```
poll_txline
  └─ fetch_txline_response(cfg, Some(&signal))
       └─ send_stream_request(cfg, jwt, Some(&signal))
            └─ Fetch::Request(req).send_with_signal(&signal)
```

`Fetch::send_with_signal` aborts **both** the outbound fetch and any in-progress
body streaming. On abort:

- **`poll_txline`** returns an empty `IngestionBatch` (graceful degradation —
  the caller treats it as "no new odds this tick").
- **`run_tick_streaming`** breaks the chunk loop and flushes whatever partial SSE
  event the parser has buffered, returning a partial `TickReport` rather than
  dropping data silently.

**`TXLINE_POLL_TIMEOUT_MS=0`** is the documented escape hatch — disables the bound
entirely. Intended for local debugging only; production should always keep a
non-zero value under the cron wall-clock limit.

### Abort scoping

The abort is attached **only** to the TxLINE fetch. Per-packet `EXECUTE_HEDGE`
intents dispatch to the relayer via their own independent `Fetch::Request(...).send()`
call inside `process_streaming_payload` — they are never cut off by this timeout.

### Timer-lifetime note

The `Delay` future is moved into a detached `spawn_local` task. If the body
arrives before the timer fires (the common case when events are flowing),
the `Delay`'s `PinnedDrop` cancels the underlying `setTimeout` when the isolate
recycles — no leaked timer. (Aborting an already-completed fetch is a no-op,
so even a stray late-firing timer is harmless.)

## 3. Bundled Fix — `parse_tick_body` Pure Helper

Extracted the `/tick` body-parsing logic into a pure, unit-testable helper:

```rust
fn parse_tick_body(body_text: &str) -> Result<TickRequest> {
    if body_text.trim().is_empty() {
        return Ok(TickRequest::default());
    }
    serde_json::from_str::<TickRequest>(body_text).map_err(|e| {
        worker::Error::from(format!(
            "invalid /tick body: expected TickRequest JSON ({e})"
        ))
    })
}
```

The route handler now reads the body as text first and routes through this helper:

- **truly empty / whitespace-only body** → `TickRequest::default()` → manual poll
  with no caller-supplied packets (the documented operator workflow).
- **`{}`** → still deserialises via `#[serde(default)]` → same default poll.
- **non-empty `TickRequest` JSON** → parsed normally, packets drive the pipeline.
- **malformed JSON** → surfaces as a descriptive `worker::Error` carrying the
  serde message, not a generic 500.

## 4. Files Changed

| File | Changes |
|---|---|
| `edge-worker/src/config.rs` | `txline_poll_timeout_ms: u32` field on `EdgeConfig`; `DEFAULT_TXLINE_POLL_TIMEOUT_MS = 25_000` const; `parse_u32` / `parse_u32_str` pure helpers; **3 unit tests** for the parser. |
| `edge-worker/src/ingestion.rs` | Abort-aware `poll_txline` (arms controller via `spawn_local(Delay + abort)`); `fetch_txline_response(cfg, signal)` and `send_stream_request(cfg, jwt, signal)` thread the signal through to `Fetch::send_with_signal`. |
| `edge-worker/src/pipeline.rs` | Abort-aware `run_tick_streaming` with graceful flush on abort: breaks chunk loop, flushes partial parser buffer, returns partial `TickReport`. |
| `edge-worker/src/lib.rs` | Extracted `parse_tick_body` pure helper; route reads body as text first; **5 unit tests** covering empty / whitespace / `{}` / valid-payload / malformed cases. |
| `edge-worker/src/brain.rs` | Test fixture `EdgeConfig` updated to include the new field. |
| `wrangler.jsonc` | Documented `TXLINE_POLL_TIMEOUT_MS = "25000"` in `[vars]`. |
| `README.md` | Added "Optional ingestion knobs" subsection describing the var, default, escape hatch, and abort scoping. |

## 5. How to Test

### Automated (all green on `0b5bcd5`)

```sh
# Format check
cargo fmt --check

# Lint (must be 0 warnings)
cargo clippy --workspace --all-targets

# Full test suite — expected: 189 passed + 1 ignored
#   edge-worker:    97 passed
#   katgpt-core:    27 passed
#   relayer:        65 passed + 1 ignored
cargo test --workspace

# WASM build (must succeed for Cloudflare Workers deploy)
cargo build --target wasm32-unknown-unknown -p edge-worker
```

**Test delta vs parent `89f9c9a`:** 181 → 189 passed (+8 new unit tests —
3 in `config.rs::tests`, 5 in `lib.rs::tests`).

### Manual operator check — ✅ validated empirically (2026-07-19)

The `signal.aborted()` runtime branch is not directly unit-testable — it requires
the live Workers runtime and a hanging SSE source — so it was validated live via
`scripts/smoke-tick.sh` against the full local stack (relayerd on 127.0.0.1:8788
with devnet RPC + the operator's Solana CLI keypair; wrangler dev on
127.0.0.1:8787 reading `.dev.vars`; live TxLINE SSE endpoint). **All three
contracts below passed** (3/3, 0 failed); see `.issues/002 §11` for the full
evidence table. The contracts exercised were:

1. `curl -X POST http://localhost:8787/tick` (truly empty body) — previously 500,
   now accepted and triggers a real TxLINE poll.
2. `curl -X POST http://localhost:8787/tick -d '{}'` — accepted (unchanged).
3. Outside a live match window, the `/tick` poll terminates within
   ~25 s (default timeout) instead of hanging; worker logs show
   `TxLINE stream aborted after 25000ms ... flushed partial buffer and completed`.
4. `TXLINE_POLL_TIMEOUT_MS=5000` in `wrangler.jsonc` shortens the bound to ~5 s
   for faster manual iteration.

The push path (`POST /evaluate`) remains the intended demo channel and is
unaffected by any of these changes.

## 6. Quality Gates (verified post-merge on `develop` @ `0b5bcd5`)

| Gate | Result |
|---|---|
| `cargo fmt --check` | clean |
| `cargo clippy --workspace --all-targets` | 0 warnings |
| `cargo test --workspace` | 189 passed + 1 ignored (97 + 27 + 65) |
| `cargo build --target wasm32-unknown-unknown -p edge-worker` | clean |

## 7. Design Notes & Honest Caveats

- **`worker::AbortSignal` is `unsafe impl Send + Sync`** in the `worker` crate.
  This is a wasm-only type that never actually crosses threads in the Workers
  runtime; the safety annotation is the crate's responsibility, not ours.
- **`spawn_local` timer pattern** means that on every poll where the body
  arrives before the timeout, a `setTimeout` lives in the JS runtime until it
  fires or the isolate is recycled. Harmless (abort on completed fetch is a
  no-op) but worth noting for awareness.
- **Production already soft-mitigated** via the Workers wall-clock limit; this
  fix's value is in (a) local dev usability, (b) clean graceful-exit semantics
  for the cron path, and (c) the bundled empty-body `/tick` fix.
- **Demo path is unaffected.** The push path (`POST /evaluate`) bypasses
  ingestion entirely and should still be used for the demo video.

## 8. Issue Reference

- **`.issues/002_sse_ingestion_hang.md`** — root-cause analysis, Options A/B/C
  comparison, reproduction steps (§7), §10 Resolution marking this
  implementation as the accepted fix, and §11 Empirical Validation recording
  the live smoke-test PASS.
- **`.handovers/005_live_activation_and_e2e_validation.md`** — prior session
  that discovered the hang during live activation testing.
- **`scripts/smoke-tick.sh`** — the bounded, reproducible smoke-test runner
  that validated the fix against the live local stack.

## 9. Remaining Work

- ✅ **Operator smoke test** — DONE (2026-07-19). `scripts/smoke-tick.sh`
  3/3 PASS; both `/tick` paths returned HTTP 200 in ~25s with the expected
  `aborted after 25000ms ... returning empty batch` log line. See §5 above
  and `.issues/002 §11`.
- 🟡 **Merge `develop` → `main`** when ready for production deploy (`develop`
  is now 6 commits ahead of `origin/main` at `89f9c9a`; `main` was not touched
  and no push has been performed).
- 👤 **Demo video** — use `POST /evaluate`, not `/tick`.
- 👤 **Relayer hosting** for any public deploy (all-local is validated for the demo).