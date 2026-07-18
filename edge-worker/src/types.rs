//! Transport-layer DTOs for the edge worker.
//!
//! These types live here (not in `katgpt-core`) because they are purely about
//! how the worker *talks to the outside world*: HTTP request/response shapes,
//! the SSE frame model the ingestion layer parses, and the pipeline run report
//! surfaced to operators. The brain's domain types (`MarketPacket`, `Decision`,
//! `HedgeIntent`, …) stay in `katgpt-core`; this module only adds the thin
//! transport envelope around them.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Inbound HTTP request bodies
// ---------------------------------------------------------------------------

/// Body for `POST /evaluate` — a single packet evaluated synchronously against
/// the worker's cached brain for that `market_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluateRequest {
    pub market_id: String,
    pub txodds_line: f64,
    pub onchain_line: f64,
    /// Optional feeder timestamp in milliseconds. When omitted, the worker
    /// stamps the packet with `worker::Date::now()` before evaluation.
    #[serde(default)]
    pub ts_ms: Option<u64>,
}

/// Body for `POST /tick` — an optional manual trigger payload. If `packets`
/// are supplied, the pipeline skips the TxLINE poll and evaluates exactly those;
/// otherwise it runs the scheduled asynchronous-poll path.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TickRequest {
    #[serde(default)]
    pub packets: Vec<EvaluateRequest>,
}

// ---------------------------------------------------------------------------
// Outbound HTTP response envelopes
// ---------------------------------------------------------------------------

/// Standard JSON envelope the fetch handler returns. `result` carries the
/// payload on success; `error` is populated on failure so callers get a single,
/// predictable shape regardless of the route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Edge-side wall-clock milliseconds, filled from `worker::Date::now()`.
    pub ts_ms: u64,
}

impl<T> Envelope<T> {
    #[inline]
    #[must_use]
    pub fn ok(result: T, ts_ms: u64) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
            ts_ms,
        }
    }

    #[inline]
    #[must_use]
    pub fn err(message: impl Into<String>, ts_ms: u64) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(message.into()),
            ts_ms,
        }
    }
}

/// Evaluation result surfaced by `GET/POST /evaluate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluateResponse {
    pub market_id: String,
    pub spread_delta: f64,
    pub threshold: f64,
    pub gate: f64,
    pub action: String,
    pub side: String,
    pub size: f64,
}

/// Cached brain snapshot surfaced by `GET /state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketStateView {
    pub market_id: String,
    pub tick_count: u64,
    pub ema_delta: f64,
    pub last_threshold: f64,
    pub last_gate: f64,
    pub last_action: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateResponse {
    pub markets: Vec<MarketStateView>,
    pub audit_buffered: usize,
}

/// Per-tick summary surfaced by `POST /tick` and the scheduled handler logs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TickReport {
    /// Number of packets ingested this tick (from TxLINE poll or manual body).
    pub polled: usize,
    /// Number of packets evaluated through the brain.
    pub evaluated: usize,
    /// Number of `EXECUTE_HEDGE` intents dispatched to the relayer.
    pub executed: usize,
    /// Number of packets that held (no hedge).
    pub held: usize,
    /// Number of packets skipped due to a malformed payload.
    pub skipped: usize,
}

impl TickReport {
    /// Fold two reports together (used when evaluating in batches).
    #[inline]
    #[must_use]
    pub fn merged(self, other: &TickReport) -> Self {
        Self {
            polled: self.polled + other.polled,
            evaluated: self.evaluated + other.evaluated,
            executed: self.executed + other.executed,
            held: self.held + other.held,
            skipped: self.skipped + other.skipped,
        }
    }
}

// ---------------------------------------------------------------------------
// TxLINE SSE frame model
// ---------------------------------------------------------------------------

/// Raw JSON payload TxLINE emits inside each SSE `data:` line.
///
/// Field names are deliberately tolerant: TxLINE feeds vary field casing
/// (`txodds_line` vs `txOddsLine`) and sometimes nest the on-chain price under
/// either `onchain_line` or `on_chain_line`. The ingestion layer normalises via
/// `#[serde(alias = …)]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TxLineFrame {
    #[serde(alias = "marketId", alias = "market")]
    pub market_id: String,
    #[serde(alias = "txOddsLine", alias = "txodds")]
    pub txodds_line: f64,
    #[serde(alias = "onChainLine", alias = "on_chain_line", alias = "onchain")]
    pub onchain_line: f64,
    #[serde(default)]
    pub ts_ms: Option<u64>,
}

/// Dispatch outcome from the execution layer — surfaced in logs/telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DispatchOutcome {
    pub market_id: String,
    pub action: String,
    /// HTTP status the relayer returned, if it was called.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_status: Option<u16>,
    /// KV key the audit snapshot was written under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_key: Option<String>,
    pub dispatched: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_ok_carries_result_and_timestamp() {
        let env = Envelope::ok("payload", 1234);
        assert!(env.ok);
        assert_eq!(env.result, Some("payload"));
        assert!(env.error.is_none());
        assert_eq!(env.ts_ms, 1234);
    }

    #[test]
    fn envelope_err_omits_result() {
        let env: Envelope<String> = Envelope::err("boom", 9);
        assert!(!env.ok);
        assert_eq!(env.error, Some("boom".to_string()));
        assert_eq!(env.result, None);
        assert_eq!(env.ts_ms, 9);
    }

    #[test]
    fn txline_frame_accepts_camel_and_snake_aliases() {
        let snake = r#"{"market_id":"m1","txodds_line":2.0,"onchain_line":2.1,"ts_ms":7}"#;
        let camel = r#"{"marketId":"m1","txOddsLine":2.0,"onChainLine":2.1}"#;
        let a: TxLineFrame = serde_json::from_str(snake).unwrap();
        let b: TxLineFrame = serde_json::from_str(camel).unwrap();
        assert_eq!(a.market_id, "m1");
        assert_eq!(b.market_id, "m1");
        assert!((a.txodds_line - 2.0).abs() < f64::EPSILON);
        assert!((b.onchain_line - 2.1).abs() < f64::EPSILON);
        assert_eq!(a.ts_ms, Some(7));
        assert_eq!(b.ts_ms, None);
    }

    #[test]
    fn tick_report_merges_counters() {
        let a = TickReport {
            polled: 1,
            evaluated: 1,
            executed: 1,
            held: 0,
            skipped: 0,
        };
        let b = TickReport {
            polled: 2,
            evaluated: 2,
            executed: 0,
            held: 1,
            skipped: 1,
        };
        let m = a.merged(&b);
        assert_eq!(m.polled, 3);
        assert_eq!(m.evaluated, 3);
        assert_eq!(m.executed, 1);
        assert_eq!(m.held, 1);
        assert_eq!(m.skipped, 1);
    }
}
