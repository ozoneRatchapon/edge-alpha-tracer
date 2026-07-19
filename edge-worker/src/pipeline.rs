//! Pipeline orchestrator — ties the three layers into one tick.
//!
//! This module is the conductor of the 3-layer lifecycle described in the spec:
//!
//! ```text
//! [1. INGESTION]  poll_txline      → Vec<MarketPacket>
//!        │
//! [2. BRAIN]      evaluate_...     → (Decision, HedgeIntent)   (sync, cache-bound)
//!        │
//! [3. EXECUTION]  execute_intent   → DispatchOutcome           (async: KV + relayer)
//! ```
//!
//! Two hard rules are enforced here, both consequences of the Wasm/V8 runtime:
//!
//! 1. **No `RefCell` borrow crosses an `.await`.** The Brain Layer
//!    ([`crate::brain::evaluate_and_build_intent`]) does all of its synchronous
//!    cache work inside one [`crate::state::with_cache`] closure and returns
//!    before this orchestrator awaits anything. Only then does the Execution
//!    Layer ([`crate::execution::execute_intent`]) perform its async KV/relayer
//!    I/O. This is the single most important invariant in the worker.
//! 2. **No `std::thread`.** Everything is driven by the V8 single-threaded
//!    async runtime; the orchestrator is just `async fn`s awaiting in order.
//!
//! Three entry points are exposed:
//!
//! * [`run_tick`]           — the scheduled batch-poll path (Layer 1 fetch,
//!   full-body buffer). Retained as the testable baseline.
//! * [`run_tick_streaming`] — the scheduled streaming-poll path: consumes the
//!   TxLINE SSE response chunk-by-chunk and evaluates each packet as soon as
//!   its event boundary is observed, rather than buffering the whole body.
//!   This is the path the live `#[event(scheduled)]` handler uses.
//! * [`run_manual_tick`] — the `POST /tick` path (caller supplies the packets).
//! * [`run_single`]      — the `POST /evaluate` push path: one packet, evaluated
//!   and (if `EXECUTE_HEDGE`) dispatched with sub-round-trip latency. This is
//!   the path that delivers the project's latency advantage.

use std::time::Duration;

use futures_util::StreamExt;
use katgpt_core::{Decision, MarketPacket};
use wasm_bindgen_futures::spawn_local;
use worker::{
    console_debug, console_log, console_warn, AbortController, AbortSignal, Delay, Env, Result,
};

use crate::brain::{evaluate_and_build_intent, request_to_packet};
use crate::config::EdgeConfig;
use crate::execution::{execute_intent, DispatchOutcome};
use crate::ingestion::{
    fetch_txline_response, parse_payload_to_packet, poll_txline, IngestionBatch, StreamingSseParser,
};
use crate::types::{TickReport, TickRequest};

// Wall-clock time is centralised in `crate::now_ms` (the sole place the worker
// reads `worker::Date`) so every layer agrees on one tick timestamp and the
// ingestion parser's `default_ts_ms` has one obvious source.

/// Ensure a packet carries a concrete timestamp, stamping it if the feeder
/// omitted one. Pure / move-by-value; unit-tested below.
#[inline]
#[must_use]
fn ensure_ts(mut packet: MarketPacket, ts_ms: u64) -> MarketPacket {
    if packet.ts_ms.is_none() {
        packet.ts_ms = Some(ts_ms);
    }
    packet
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Scheduled / asynchronous-poll path.
///
/// Polls the TxLINE SSE endpoint once (Layer 1), then runs every valid packet
/// through the Brain → Execution layers. Malformed frames are counted in the
/// report's `skipped` field and dropped; they never reach the brain.
///
/// This is the path wired to the `#[event(scheduled)]` cron trigger. The cron
/// has a one-minute floor, so it is a *backstop re-sync* of the EMA/threshold
/// state; the sub-second latency advantage comes from [`run_single`] pushes.
pub async fn run_tick(env: &Env, cfg: &EdgeConfig) -> Result<TickReport> {
    let ts_ms = crate::now_ms();
    let batch: IngestionBatch = poll_txline(cfg, ts_ms).await?;
    evaluate_batch(env, cfg, batch.packets, batch.skipped, ts_ms).await
}

/// Manual trigger path (`POST /tick`).
///
/// When the caller supplies packets, Layer 1 is bypassed entirely (no TxLINE
/// fetch) and the supplied packets are evaluated directly — useful for replay,
/// integration tests, and operator-driven dry runs. An empty `packets` vector
/// falls through to a real TxLINE poll via [`run_tick`].
pub async fn run_manual_tick(env: &Env, cfg: &EdgeConfig, req: TickRequest) -> Result<TickReport> {
    if req.packets.is_empty() {
        return run_tick(env, cfg).await;
    }
    let ts_ms = crate::now_ms();
    let packets: Vec<MarketPacket> = req
        .packets
        .iter()
        .map(|r| request_to_packet(r, ts_ms))
        .map(|p| ensure_ts(p, ts_ms))
        .collect();
    evaluate_batch(env, cfg, packets, 0, ts_ms).await
}

/// Single-packet push path (`POST /evaluate`).
///
/// This is the lowest-latency path in the system: a TxLINE push (or any
/// caller) supplies one packet, the brain evaluates it synchronously, and —
/// if the verdict is `EXECUTE_HEDGE` — the execution layer records the audit
/// footprint and dispatches the intent to the relayer in the same request.
/// Returns both the [`Decision`] (for the HTTP response) and the
/// [`DispatchOutcome`] (for telemetry).
pub async fn run_single(
    env: &Env,
    cfg: &EdgeConfig,
    packet: MarketPacket,
) -> Result<(Decision, DispatchOutcome)> {
    let ts_ms = crate::now_ms();
    let packet = ensure_ts(packet, ts_ms);

    // Brain Layer — synchronous, cache-bound, no await.
    let (decision, intent) = evaluate_and_build_intent(&packet, cfg)?;

    // Execution Layer — async (KV audit + relayer); cache borrow already gone.
    let outcome = execute_intent(env, cfg, intent).await?;

    console_debug!(
        "edge::run_single market={} action={} delta={:.4} threshold={:.4} gate={:.4} dispatched={} audit={:?}",
        outcome.market_id,
        outcome.action,
        decision.spread_delta,
        decision.threshold,
        decision.gate,
        outcome.dispatched,
        outcome.audit_key
    );

    Ok((decision, outcome))
}

// ---------------------------------------------------------------------------
// Shared batch evaluator
// ---------------------------------------------------------------------------

/// Evaluate one packet through the Brain → Execution layers and return the
/// verdict + dispatch outcome.
///
/// Extracted from [`evaluate_batch`] so the per-packet Brain → Execution
/// sequence is shared verbatim by the batch path ([`evaluate_batch`]) and the
/// streaming path ([`run_tick_streaming`]).
///
/// Enforces the orchestrator's core invariant: the Brain Layer's cache borrow
/// is acquired and released entirely inside [`evaluate_and_build_intent`]
/// before the Execution Layer's first `.await`. See the module docs for why
/// this is the single most important rule in the worker.
///
/// # Errors
/// Returns a [`worker::Error`] if the brain or execution layer fails.
async fn evaluate_one(
    env: &Env,
    cfg: &EdgeConfig,
    packet: MarketPacket,
    ts_ms: u64,
) -> Result<(Decision, DispatchOutcome)> {
    let packet = ensure_ts(packet, ts_ms);

    // --- Brain Layer: synchronous forward pass + symbolic rule + EMA adapt.
    // The cache borrow is acquired and released entirely inside this call,
    // before we await anything below.
    let (decision, intent) = evaluate_and_build_intent(&packet, cfg)?;

    // --- Execution Intent Layer: finalize (blake3) → audit (KV + ring) →
    // relayer dispatch (only on EXECUTE_HEDGE). Best-effort audit; a hedge
    // is flagged/audited even when no broker is configured.
    let outcome = execute_intent(env, cfg, intent).await?;

    Ok((decision, outcome))
}

/// Evaluate a batch of packets through the Brain → Execution layers and fold
/// the results into a [`TickReport`].
///
/// `skipped_in` is the count of frames the ingestion layer already dropped
/// (malformed payloads); it is folded into `report.skipped` so the operator
/// sees the full picture in one place.
///
/// Counting semantics (kept self-consistent: `evaluated == executed + held`):
///
/// * `polled`     — frames received this tick (valid + skipped).
/// * `evaluated`  — valid packets run through the brain.
/// * `executed`   — packets the brain flagged as `EXECUTE_HEDGE`. Dispatch to
///   the relayer is best-effort and telemetered per-intent via
///   [`DispatchOutcome`]; a flagged hedge is always audited even
///   if the broker URL is unset.
/// * `held`       — packets the brain flagged as `HOLD`.
/// * `skipped`    — malformed frames never evaluated.
async fn evaluate_batch(
    env: &Env,
    cfg: &EdgeConfig,
    packets: Vec<MarketPacket>,
    skipped_in: usize,
    ts_ms: u64,
) -> Result<TickReport> {
    let polled = packets.len() + skipped_in;
    let evaluated = packets.len();
    let mut executed = 0usize;
    let mut held = 0usize;

    for packet in packets {
        let (decision, outcome) = evaluate_one(env, cfg, packet, ts_ms).await?;
        if decision.execute {
            executed += 1;
        } else {
            held += 1;
        }

        console_debug!(
            "edge::tick market={} action={} delta={:.4} threshold={:.4} gate={:.4} dispatched={} audit={:?} broker_status={:?}",
            outcome.market_id,
            outcome.action,
            decision.spread_delta,
            decision.threshold,
            decision.gate,
            outcome.dispatched,
            outcome.audit_key,
            outcome.broker_status
        );
    }

    Ok(TickReport {
        polled,
        evaluated,
        executed,
        held,
        skipped: skipped_in,
    })
}

/// Process one SSE event payload through parse → brain → execution, returning
/// the count deltas `(packets, executed, held, skipped)`.
///
/// The payload is the joined `data:` lines of a single SSE event, already
/// boundary-split by [`StreamingSseParser`]. Uses [`parse_payload_to_packet`]
/// directly — one payload maps to at most one packet — so multi-line `data:`
/// payloads (joined into a single JSON string by the parser) parse correctly.
/// Routing through the batch helper `parse_packets_from_text` instead would
/// re-attempt SSE framing on the extracted payload and mis-handle multi-line
/// JSON via its NDJSON fallback.
async fn process_streaming_payload(
    env: &Env,
    cfg: &EdgeConfig,
    payload: &str,
    ts_ms: u64,
) -> Result<(usize, usize, usize, usize)> {
    match parse_payload_to_packet(payload, Some(ts_ms)) {
        None => Ok((0, 0, 0, 1)),
        Some(packet) => {
            let (decision, outcome) = evaluate_one(env, cfg, packet, ts_ms).await?;
            let executed = usize::from(decision.execute);
            let held = 1 - executed;

            console_debug!(
                "edge::stream market={} action={} delta={:.4} threshold={:.4} gate={:.4} dispatched={} audit={:?} broker_status={:?}",
                outcome.market_id,
                outcome.action,
                decision.spread_delta,
                decision.threshold,
                decision.gate,
                outcome.dispatched,
                outcome.audit_key,
                outcome.broker_status
            );

            Ok((1, executed, held, 0))
        }
    }
}

/// Scheduled streaming-poll path — the architectural decision called "Path D".
///
/// Like [`run_tick`] but consumes the TxLINE SSE response body chunk-by-chunk
/// via [`worker::ByteStream`], parsing and evaluating each packet as soon as
/// its event boundary is observed — rather than buffering the full body with
/// `resp.text()` before parsing.
///
/// This is the path the live `#[event(scheduled)]` handler uses. Trade-off vs.
/// the batch path ([`run_tick`]): lower memory (only the current partial event
/// is buffered, not the whole body) and lower within-poll latency (early
/// packets are evaluated while later chunks are still downloading). The push
/// path ([`run_single`]) remains the primary sub-second channel; streaming
/// upgrades the backstop.
///
/// **Reversibility**: switching the scheduled handler back to [`run_tick`]
/// restores the full-body-buffer model with no other code changes. The batch
/// path and its tests are retained unchanged.
///
/// **Why not Durable Objects**: Workers are request-scoped, so true continuous
/// (cross-request) streaming would require a Durable Object holding the SSE
/// socket. That is a larger re-scope unjustified while the push path
/// (`POST /evaluate`) already delivers sub-second latency. This incremental
/// stream-consumption captures the within-request benefits (bounded memory,
/// early evaluation) without the DO complexity.
///
/// # Wall-clock budget
/// Bounded by [`EdgeConfig::txline_poll_timeout_ms`] via an
/// [`AbortController`]. If the timer fires before the stream completes (the
/// silent-SSE case: 200 OK but no body bytes arrive because no live odds are
/// flowing), the loop flushes whatever partial event is buffered and returns
/// the report rather than hanging. Set the timeout to `0` to disable the
/// bound (local debugging only — the Workers cron runtime has its own
/// wall-clock limit).
///
/// The abort signal is attached only to the TxLINE fetch (headers + body
/// stream); the per-packet `EXECUTE_HEDGE` dispatch inside
/// [`process_streaming_payload`] makes its own independent fetch to the
/// relayer, so an in-flight dispatch is never cut off by this timeout.
///
/// # Errors
/// Returns a [`worker::Error`] if the fetch fails for a reason *other* than
/// the poll timeout aborting, the response is non-2xx, a chunk read fails for
/// a reason *other* than the abort, or any per-packet Brain/Execution layer
/// fails. A timeout-aborted fetch or chunk read is NOT an error — it yields
/// the partial report.
pub async fn run_tick_streaming(env: &Env, cfg: &EdgeConfig) -> Result<TickReport> {
    let ts_ms = crate::now_ms();
    let timeout_ms = cfg.txline_poll_timeout_ms;

    // Arm an AbortController when a wall-clock budget is configured. The same
    // signal aborts the fetch *and* any in-progress body streaming — so a
    // silent-but-open SSE connection (no events flowing outside live match
    // windows) cannot wedge the cron invocation indefinitely. The Workers
    // runtime has its own wall-clock limit; this gives finer-grained control
    // and a cleaner exit (graceful flush of partial events) than the runtime
    // killing the isolate mid-tick.
    let signal_owned: Option<AbortSignal> = if timeout_ms == 0 {
        None
    } else {
        let controller = AbortController::default();
        let signal = controller.signal();
        let armed_ms = timeout_ms;
        spawn_local(async move {
            Delay::from(Duration::from_millis(u64::from(armed_ms))).await;
            controller.abort();
        });
        Some(signal)
    };

    // Fetch the SSE response under the abort signal. If the fetch itself is
    // aborted (silent-SSE before headers, or slow network), surface an empty
    // report rather than an error — same treatment as [`poll_txline`].
    let mut resp = match fetch_txline_response(cfg, signal_owned.as_ref()).await {
        Ok(r) => r,
        Err(_e) if signal_owned.as_ref().is_some_and(|s| s.aborted()) => {
            console_warn!(
                "edge::stream-tick TxLINE fetch aborted after {timeout_ms}ms \
                 (silent SSE or slow network); returning empty report"
            );
            return Ok(TickReport {
                polled: 0,
                evaluated: 0,
                executed: 0,
                held: 0,
                skipped: 0,
            });
        }
        Err(e) => return Err(e),
    };
    let mut stream = resp.stream()?;

    let mut parser = StreamingSseParser::new();
    let mut packets = 0usize;
    let mut executed = 0usize;
    let mut held = 0usize;
    let mut skipped = 0usize;
    // Set true when the chunk loop exits due to a timeout abort (so we log a
    // warning at the end rather than treating the abort as a hard error).
    let mut aborted_by_timeout = false;

    while let Some(chunk_result) = stream.next().await {
        let chunk = match chunk_result {
            Ok(c) => c,
            Err(e) => {
                // The chunk read failed. If the abort signal fired, this is
                // the silent-SSE case — break out and flush whatever partial
                // event the parser has buffered. Otherwise propagate the
                // error (real network fault).
                if signal_owned.as_ref().is_some_and(|s| s.aborted()) {
                    aborted_by_timeout = true;
                    break;
                }
                return Err(e);
            }
        };
        for payload in parser.push_bytes(&chunk) {
            let (p, e, h, s) = process_streaming_payload(env, cfg, &payload, ts_ms).await?;
            packets += p;
            executed += e;
            held += h;
            skipped += s;
        }
    }

    // Flush any trailing event not terminated by a blank line — tolerant of
    // real-world servers that omit the final `\n\n`. Also covers the
    // timeout-abort case: any partial event buffered before the abort is
    // flushed and evaluated here rather than dropped silently.
    for payload in parser.flush() {
        let (p, e, h, s) = process_streaming_payload(env, cfg, &payload, ts_ms).await?;
        packets += p;
        executed += e;
        held += h;
        skipped += s;
    }

    if aborted_by_timeout {
        console_warn!(
            "edge::stream-tick TxLINE stream aborted after {timeout_ms}ms \
             (silent SSE or slow network); flushed partial buffer and completed"
        );
    }

    let report = TickReport {
        polled: packets + skipped,
        evaluated: packets,
        executed,
        held,
        skipped,
    };
    console_log!("edge::stream-tick complete: {report:?}");
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use katgpt_core::MarketPacket;

    fn packet(ts: Option<u64>) -> MarketPacket {
        MarketPacket {
            market_id: "m1".into(),
            txodds_line: 2.0,
            onchain_line: 2.1,
            ts_ms: ts,
        }
    }

    #[test]
    fn ensure_ts_stamps_when_missing() {
        let p = ensure_ts(packet(None), 1234);
        assert_eq!(p.ts_ms, Some(1234));
    }

    #[test]
    fn ensure_ts_preserves_existing_timestamp() {
        let p = ensure_ts(packet(Some(42)), 1234);
        assert_eq!(p.ts_ms, Some(42));
    }

    #[test]
    fn ensure_ts_is_idempotent_for_already_stamped_packets() {
        let once = ensure_ts(packet(None), 7);
        let twice = ensure_ts(once, 99);
        assert_eq!(twice.ts_ms, Some(7));
    }

    #[test]
    fn ensure_ts_moves_packet_without_cloning_fields() {
        // Sanity: the function consumes and returns the packet, so the market_id
        // survives the stamp untouched.
        let p = ensure_ts(packet(None), 1);
        assert_eq!(p.market_id, "m1");
        assert!((p.txodds_line - 2.0).abs() < f64::EPSILON);
        assert!((p.onchain_line - 2.1).abs() < f64::EPSILON);
    }
}
