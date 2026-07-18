//! Layer 1 — TxLINE Gateway: asynchronous SSE polling + frame parsing.
//!
//! This is the entry point of the 3-layer pipeline. The ingestion layer's only
//! jobs are:
//!
//! 1. Open a short-lived poll against the TxLINE SSE endpoint described by
//!    `TXLINE_STREAM_URL` (the asynchronous-poll path; the per-request push
//!    path supplies packets directly via `POST /evaluate`).
//! 2. Parse the `text/event-stream` body into [`TxLineFrame`]s — tolerantly,
//!    because TxLINE feeds vary field casing and occasionally emit raw NDJSON
//!    instead of framed SSE.
//! 3. Validate and normalise those frames into [`MarketPacket`]s the Brain
//!    Layer can consume, stamping any missing feeder timestamp with the
//!    edge-side clock.
//!
//! The parsing logic is deliberately split out into pure functions
//! ([`parse_sse_events`], [`parse_packets_from_text`]) so it is unit-testable
//! without the Workers runtime; only [`poll_txline`] touches the network, and
//! it is kept as thin as possible.
//!
//! Network model: a single outbound `fetch` per tick, no long-lived sockets —
//! Workers are request-scoped and `std::thread` is banned by the stack
//! constraints, so we do not hold an SSE reader open between ticks. The
//! scheduled cron + per-request pushes provide the polling cadence.

use katgpt_core::MarketPacket;
use worker::{Fetch, Method, Request, Result};

use crate::config::EdgeConfig;
use crate::types::TxLineFrame;

/// Output of parsing one ingestion window: the validated packets plus a count
/// of frames that were dropped as malformed (fed back into the tick report).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IngestionBatch {
    /// Validated, timestamp-stamped packets ready for the Brain Layer.
    pub packets: Vec<MarketPacket>,
    /// Frames that failed validation (empty market_id, non-finite or
    /// non-sensical odds, unparseable JSON). Tracked for telemetry, dropped
    /// from evaluation.
    pub skipped: usize,
}

impl IngestionBatch {
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    #[inline]
    #[must_use]
    pub fn total(&self) -> usize {
        self.packets.len() + self.skipped
    }
}

/// Asynchronously poll the TxLINE endpoint once and parse the response.
///
/// `now_ms` is the edge-side wall clock (caller passes `worker::Date::now()`)
/// so that this function has no hidden time dependency and the parse path stays
/// unit-testable.
///
/// # Errors
/// Returns a [`worker::Error`] if the outbound fetch fails, the response is
/// non-2xx, or the body cannot be read as text. Malformed *frames* inside a
/// 2xx body are NOT errors — they are counted in [`IngestionBatch::skipped`].
pub async fn poll_txline(cfg: &EdgeConfig, now_ms: u64) -> Result<IngestionBatch> {
    // Build the request with SSE-appropriate headers. We construct a
    // `worker::Request` (rather than using `Fetch::Url`) so we can attach the
    // bearer token when the feed requires authentication.
    let mut req = Request::new(&cfg.txline_stream_url, Method::Get)?;
    {
        let h = req.headers_mut()?;
        h.set("accept", "text/event-stream")?;
        h.set("cache-control", "no-cache")?;
        // TxLINE 104-feed gateway recognises this hint and prefers the
        // premium TxOdds reference line in the response.
        h.set("x-txline-source", "txodds-premium")?;
        if let Some(token) = cfg.txline_token.as_ref() {
            h.set("authorization", &format!("Bearer {}", token.as_str()))?;
        }
    }

    let mut resp = Fetch::Request(req).send().await?;
    let status = resp.status_code();
    if !(200..300).contains(&status) {
        return Err(worker::Error::from(format!(
            "TxLINE poll failed: HTTP {status}"
        )));
    }

    let text = resp.text().await?;
    Ok(parse_packets_from_text(&text, Some(now_ms)))
}

/// Parse a response body into validated packets, trying SSE framing first and
/// falling back to raw NDJSON. See module docs for the tolerance policy.
#[must_use]
pub fn parse_packets_from_text(body: &str, default_ts_ms: Option<u64>) -> IngestionBatch {
    // First attempt: proper SSE framing (`data:` lines). If the body contained
    // no framed events, fall back to raw NDJSON (one JSON object per line) —
    // some TxLINE regional gateways emit that instead of framed SSE.
    let payloads = parse_sse_events(body);
    let (candidate_count, frames): (usize, Vec<TxLineFrame>) = if payloads.is_empty() {
        let count = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .count();
        (count, parse_ndjson(body))
    } else {
        let count = payloads.len();
        let frames = payloads
            .iter()
            .filter_map(|payload| serde_json::from_str::<TxLineFrame>(payload).ok())
            .collect();
        (count, frames)
    };

    let mut packets = Vec::with_capacity(frames.len());
    for frame in frames {
        if let Some(packet) = normalise_frame(frame, default_ts_ms) {
            packets.push(packet);
        }
    }
    // `skipped` folds together every candidate that did not become a packet —
    // whether it failed JSON parsing or failed validation — so the operator
    // sees the total drop count for the tick in one place.
    let skipped = candidate_count.saturating_sub(packets.len());
    IngestionBatch { packets, skipped }
}

/// Parse a `text/event-stream` body into the raw data payloads (one `String`
/// per SSE event, with multi-line `data:` fields joined by `\n` per the spec).
///
/// Unknown fields (`event:`, `id:`, `retry:`) and comment lines (`:`) are
/// ignored — we only need the `data:` payload, which carries the JSON frame.
#[must_use]
pub fn parse_sse_events(body: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut buffer = String::new();
    let mut have_data = false;

    for raw_line in body.split('\n') {
        // Normalise CRLF -> LF by trimming a trailing '\r'.
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if line.is_empty() {
            // Blank line dispatches the accumulated event.
            if have_data {
                events.push(std::mem::take(&mut buffer));
                have_data = false;
            }
            continue;
        }

        // Comment line — ignore entirely.
        if let Some(rest) = line.strip_prefix(':') {
            let _ = rest; // spec: lines starting with ':' are comments
            continue;
        }

        // Split once on the first ':' into (field, value).
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""), // field with no value, e.g. a bare `data`
        };

        if field == "data" {
            if have_data {
                buffer.push('\n');
            }
            buffer.push_str(value);
            have_data = true;
        }
        // Other fields (event/id/retry) are ignored for data extraction.
    }

    // Flush a trailing event not terminated by a blank line.
    if have_data {
        events.push(buffer);
    }

    // Return the raw joined payloads; JSON parsing + validation happen one
    // level up in `parse_packets_from_text` so this function stays a pure
    // SSE-framing utility.
    events
}

/// Parse raw NDJSON (one JSON object per line) into frames. Blank lines and
/// parse failures are skipped.
#[must_use]
pub fn parse_ndjson(body: &str) -> Vec<TxLineFrame> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<TxLineFrame>(line).ok())
        .collect()
}

/// Validate a frame and convert it into a [`MarketPacket`].
///
/// Validation rules (each failure increments the tick's `skipped` counter):
/// - `market_id` must be non-empty after trimming.
/// - Both odds must be finite.
/// - Decimal odds are physically `> 1.0`; anything `<= 1.0` implies a corrupt
///   or synthetic line and is rejected.
fn normalise_frame(frame: TxLineFrame, default_ts_ms: Option<u64>) -> Option<MarketPacket> {
    let market_id = frame.market_id.trim();
    if market_id.is_empty() {
        return None;
    }
    if !frame.txodds_line.is_finite() || !frame.onchain_line.is_finite() {
        return None;
    }
    if frame.txodds_line <= 1.0 || frame.onchain_line <= 1.0 {
        return None;
    }

    Some(MarketPacket {
        market_id: market_id.to_string(),
        txodds_line: frame.txodds_line,
        onchain_line: frame.onchain_line,
        ts_ms: frame.ts_ms.or(default_ts_ms),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_json(market: &str, tx: f64, on: f64) -> String {
        format!(r#"{{"market_id":"{market}","txodds_line":{tx},"onchain_line":{on}}}"#)
    }

    // ---- normalise_frame / validation --------------------------------------

    #[test]
    fn valid_frame_normalises_with_default_timestamp() {
        let frame = TxLineFrame {
            market_id: "fifa-wc-br-arg".into(),
            txodds_line: 2.1,
            onchain_line: 2.02,
            ts_ms: None,
        };
        let packet = normalise_frame(frame, Some(999)).unwrap();
        assert_eq!(packet.market_id, "fifa-wc-br-arg");
        assert!((packet.txodds_line - 2.1).abs() < 1e-12);
        assert!((packet.onchain_line - 2.02).abs() < 1e-12);
        assert_eq!(packet.ts_ms, Some(999));
    }

    #[test]
    fn feeder_timestamp_is_preserved_over_default() {
        let frame = TxLineFrame {
            market_id: "m".into(),
            txodds_line: 3.0,
            onchain_line: 3.0,
            ts_ms: Some(42),
        };
        let packet = normalise_frame(frame, Some(999)).unwrap();
        assert_eq!(packet.ts_ms, Some(42));
    }

    #[test]
    fn rejects_empty_degenerate_and_non_finite_odds() {
        let mk = |id: &str, tx: f64, on: f64| TxLineFrame {
            market_id: id.into(),
            txodds_line: tx,
            onchain_line: on,
            ts_ms: None,
        };
        assert!(normalise_frame(mk("  ", 2.0, 2.0), None).is_none());
        assert!(normalise_frame(mk("m", 1.0, 2.0), None).is_none()); // tx <= 1.0
        assert!(normalise_frame(mk("m", 2.0, 0.5), None).is_none()); // on <= 1.0
        assert!(normalise_frame(mk("m", f64::NAN, 2.0), None).is_none());
        assert!(normalise_frame(mk("m", 2.0, f64::INFINITY), None).is_none());
    }

    // ---- SSE parsing --------------------------------------------------------

    #[test]
    fn parses_single_sse_event() {
        let body = format!("data: {}\n\n", frame_json("m1", 2.0, 2.1));
        let batch = parse_packets_from_text(&body, Some(7));
        assert_eq!(batch.packets.len(), 1);
        assert_eq!(batch.skipped, 0);
        assert_eq!(batch.packets[0].market_id, "m1");
        assert_eq!(batch.packets[0].ts_ms, Some(7));
    }

    #[test]
    fn parses_multiple_sse_events_and_ignores_comments_and_unknown_fields() {
        let body = format!(
            ": keep-alive comment\n\
             event: txline\n\
             data: {}\n\
             id: 42\n\n\
             retry: 1000\n\n\
             data: {}\n\n",
            frame_json("m1", 2.0, 2.1),
            frame_json("m2", 3.0, 3.3),
        );
        let batch = parse_packets_from_text(&body, None);
        assert_eq!(batch.packets.len(), 2);
        assert_eq!(batch.packets[0].market_id, "m1");
        assert_eq!(batch.packets[1].market_id, "m2");
    }

    #[test]
    fn joins_multiline_sse_data_with_newline_before_json_parse() {
        // A JSON object split across two `data:` lines is spec-legal SSE; the
        // joined payload must still parse.
        let body =
            "data: {\"market_id\":\"m1\",\ndata: \"txodds_line\":2.0,\"onchain_line\":2.1}\n\n";
        let batch = parse_packets_from_text(body, None);
        assert_eq!(batch.packets.len(), 1);
        assert_eq!(batch.packets[0].market_id, "m1");
    }

    #[test]
    fn sse_parser_handles_crlf_line_endings() {
        let body = format!("data: {}\r\n\r\n", frame_json("m1", 2.0, 2.1));
        let batch = parse_packets_from_text(&body, None);
        assert_eq!(batch.packets.len(), 1);
    }

    #[test]
    fn unparseable_sse_payload_is_dropped_and_counted_as_skipped() {
        // Valid SSE framing, but neither payload is a valid TxLineFrame:
        // "not-json" fails JSON parsing and "{}" is missing the required
        // `market_id` field. Both count as skipped candidates.
        let body = "data: not-json\n\ndata: {}\n\n";
        let batch = parse_packets_from_text(body, None);
        assert_eq!(batch.packets.len(), 0);
        assert_eq!(batch.skipped, 2);
        assert_eq!(batch.total(), 2);
    }

    // ---- NDJSON fallback ----------------------------------------------------

    #[test]
    fn falls_back_to_ndjson_when_no_sse_framing_present() {
        let body = format!(
            "{}\n{}\n",
            frame_json("m1", 2.0, 2.1),
            frame_json("m2", 3.0, 3.3)
        );
        let batch = parse_packets_from_text(&body, None);
        assert_eq!(batch.packets.len(), 2);
        assert_eq!(batch.packets[0].market_id, "m1");
        assert_eq!(batch.packets[1].market_id, "m2");
    }

    #[test]
    fn ndjson_with_blank_lines_and_garbage_is_tolerated() {
        let body = format!(
            "\n{}\n\ngarbage line\n{}\n",
            frame_json("m1", 2.0, 2.1),
            frame_json("m2", 3.0, 3.3),
        );
        let batch = parse_packets_from_text(&body, None);
        assert_eq!(batch.packets.len(), 2);
    }

    // ---- empty / degenerate bodies -----------------------------------------

    #[test]
    fn empty_body_yields_empty_batch() {
        let batch = parse_packets_from_text("", None);
        assert!(batch.is_empty());
        assert_eq!(batch.total(), 0);
    }

    #[test]
    fn comment_only_body_yields_empty_batch() {
        let batch = parse_packets_from_text(": ping\n: pong\n\n", None);
        assert!(batch.is_empty());
    }

    #[test]
    fn ingestion_batch_counters_are_consistent() {
        let body = format!("data: {}\n\ndata: {{}}\n\n", frame_json("ok", 2.0, 2.1),);
        let batch = parse_packets_from_text(&body, None);
        assert_eq!(batch.packets.len(), 1);
        assert_eq!(batch.skipped, 1);
        assert_eq!(batch.total(), 2);
    }

    // ---- parse_sse_events unit tests (payload-level) -----------------------

    #[test]
    fn parse_sse_events_returns_joined_payloads_only() {
        let body = "data: hello\ndata: world\n\ndata: second\n\n";
        let ev = parse_sse_events(body);
        // The two `data:` lines of the first event are joined with '\n' per the
        // SSE spec; the second event is a single payload.
        assert_eq!(ev, vec!["hello\nworld".to_string(), "second".to_string()]);
    }
}
