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
//! * [`run_tick`]        — the scheduled/asynchronous-poll path (Layer 1 fetch).
//! * [`run_manual_tick`] — the `POST /tick` path (caller supplies the packets).
//! * [`run_single`]      — the `POST /evaluate` push path: one packet, evaluated
//!   and (if `EXECUTE_HEDGE`) dispatched with sub-round-trip latency. This is
//!   the path that delivers the project's latency advantage.

use katgpt_core::{Decision, MarketPacket};
use worker::{console_debug, Env, Result};

use crate::brain::{evaluate_and_build_intent, request_to_packet};
use crate::config::EdgeConfig;
use crate::execution::{execute_intent, DispatchOutcome};
use crate::ingestion::{poll_txline, IngestionBatch};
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
        let packet = ensure_ts(packet, ts_ms);

        // --- Brain Layer: synchronous forward pass + symbolic rule + EMA adapt.
        // The cache borrow is acquired and released entirely inside this call,
        // before we await anything below.
        let (decision, intent) = evaluate_and_build_intent(&packet, cfg)?;
        if decision.execute {
            executed += 1;
        } else {
            held += 1;
        }

        // --- Execution Intent Layer: finalize (blake3) → audit (KV + ring) →
        // relayer dispatch (only on EXECUTE_HEDGE). Best-effort audit; a hedge
        // is flagged/audited even when no broker is configured.
        let outcome = execute_intent(env, cfg, intent).await?;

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
