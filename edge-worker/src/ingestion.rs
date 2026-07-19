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

use std::time::Duration;

use katgpt_core::MarketPacket;
use wasm_bindgen_futures::spawn_local;
use worker::{
    console_warn, AbortController, AbortSignal, Delay, Fetch, Method, Request, Response, Result,
};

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
/// # Wall-clock budget
/// The poll is bounded by [`EdgeConfig::txline_poll_timeout_ms`] via an
/// [`AbortController`]. If the timer fires before the body read completes
/// (the silent-SSE case: connection accepted, 200 OK, but no body bytes
/// arrive because no live odds are flowing), the poll returns an empty
/// [`IngestionBatch`] rather than hanging indefinitely. Set the timeout to
/// `0` to disable the bound (local debugging only — production cron has its
/// own wall-clock limit).
///
/// # Errors
/// Returns a [`worker::Error`] if the outbound fetch fails, the response is
/// non-2xx, or the body cannot be read as text for a reason *other* than the
/// poll timeout aborting. Malformed *frames* inside a 2xx body are NOT errors
/// — they are counted in [`IngestionBatch::skipped`]. A timeout-aborted body
/// read is also NOT an error — it yields an empty batch.
pub async fn poll_txline(cfg: &EdgeConfig, now_ms: u64) -> Result<IngestionBatch> {
    let timeout_ms = cfg.txline_poll_timeout_ms;
    if timeout_ms == 0 {
        // Timeout disabled — original behaviour (may hang on a silent SSE
        // connection outside live match windows; intended for local debugging
        // only).
        let mut resp = fetch_txline_response(cfg, None).await?;
        let text = resp.text().await?;
        return Ok(parse_packets_from_text(&text, Some(now_ms)));
    }

    // Arm an AbortController that fires after `timeout_ms` of wall-clock time.
    // The controller is moved into a detached timer future; the signal is
    // borrowed by the fetch and the body read below. If the body arrives
    // before the timer fires (the common case when events are flowing), the
    // timer's `Delay` future is dropped when the isolate recycles and its
    // `PinnedDrop` cancels the underlying `setTimeout` — no leaked timer.
    let controller = AbortController::default();
    let signal = controller.signal();
    let armed_ms = timeout_ms;
    spawn_local(async move {
        Delay::from(Duration::from_millis(u64::from(armed_ms))).await;
        controller.abort();
    });

    // Fetch + body read under the abort signal. Two failure modes are both
    // treated as "no data this tick":
    //  1. Abort fires during the fetch (headers never arrived) — a network
    //     timeout. The cron/manual poll degrades to an empty batch rather
    //     than an error cascade.
    //  2. Abort fires during `.text()` — the silent-SSE case (connection
    //     accepted, 200 OK, but no body bytes ever arrive). Same treatment.
    let result: Result<IngestionBatch> = async {
        let mut resp = fetch_txline_response(cfg, Some(&signal)).await?;
        let text = resp.text().await?;
        Ok(parse_packets_from_text(&text, Some(now_ms)))
    }
    .await;

    match result {
        Ok(batch) => Ok(batch),
        Err(_e) if signal.aborted() => {
            console_warn!(
                "edge::poll TxLINE aborted after {timeout_ms}ms \
                 (silent SSE or slow network); returning empty batch"
            );
            Ok(IngestionBatch::default())
        }
        Err(e) => Err(e),
    }
}

/// Open the outbound SSE connection to TxLINE and verify a 2xx status.
///
/// Extracted from [`poll_txline`] so the streaming path
/// ([`crate::pipeline::run_tick_streaming`]) can reuse the exact same request
/// shape (headers, auth, source hint) without duplicating the construction.
///
/// # Auth model
/// TxLINE requires two credentials on every data request (documented
/// "Access Flow" step 5):
/// - `Authorization: Bearer <guest-jwt>` — the time-limited Guest JWT.
/// - `X-Api-Token: <api-token>` — the persistent token from
///   `/api/token/activate`.
///
/// The Guest JWT is short-lived. Per the documented credential lifecycle,
/// when a data request returns `401`, the worker renews the JWT by calling
/// `POST /auth/guest/start` on the same host (`cfg.txline_auth_url`) and
/// retries the request once with the new JWT and the same API token. The
/// API token persists across renewals.
///
/// # Errors
/// Returns a [`worker::Error`] if the request cannot be built, the response
/// is non-2xx (after an optional one-shot renewal), or a required renewal
/// call itself fails.
/// `signal` — an optional [`AbortSignal`] threaded through to the underlying
/// `fetch`. When the signal aborts, both the in-flight fetch *and* any
/// subsequent body read (`.text()`, `.stream()`) error out. Pass `None` for
/// an unbounded fetch (the original behaviour; used when the timeout is
/// disabled).
pub async fn fetch_txline_response(
    cfg: &EdgeConfig,
    signal: Option<&AbortSignal>,
) -> Result<Response> {
    // First attempt with the seed Guest JWT (`cfg.txline_token`). The JWT may
    // already be stale if the isolate was cold for longer than the JWT TTL,
    // in which case the server replies `401` and we renew below.
    let resp =
        send_stream_request(cfg, cfg.txline_token.as_ref().map(|s| s.as_str()), signal).await?;
    if resp.status_code() != 401 || cfg.txline_api_token.is_none() {
        return require_2xx(resp);
    }

    // `401` with an API token configured ⇒ the Guest JWT expired (or was
    // never seeded). Renew it from `/auth/guest/start` on the same host and
    // retry exactly once. Without an API token there is nothing to gain from
    // renewal, so we surface the original `401` via `require_2xx`.
    let fresh_jwt = renew_guest_jwt(&cfg.txline_auth_url).await?;
    let resp = send_stream_request(cfg, Some(&fresh_jwt), signal).await?;
    require_2xx(resp)
}

/// Build and send one SSE stream request with the TxLINE header set.
///
/// Both credentials are optional at the type level (so the worker still boots
/// against an unauthenticated fixture endpoint), but real TxLINE data APIs
/// require both. See [`fetch_txline_response`] for the renewal policy.
/// `signal` — an optional [`AbortSignal`] attached to the outbound `fetch`
/// via `Fetch::send_with_signal`. When the signal fires, the fetch (including
/// any in-progress body streaming) is aborted. See [`fetch_txline_response`]
/// for the timeout policy.
async fn send_stream_request(
    cfg: &EdgeConfig,
    jwt: Option<&str>,
    signal: Option<&AbortSignal>,
) -> Result<Response> {
    let mut req = Request::new(&cfg.txline_stream_url, Method::Get)?;
    attach_txline_headers(
        &mut req,
        jwt,
        cfg.txline_api_token.as_ref().map(|s| s.as_str()),
    )?;
    match signal {
        Some(sig) => Fetch::Request(req).send_with_signal(sig).await,
        None => Fetch::Request(req).send().await,
    }
}

/// Attach the SSE + TxLINE auth headers to an outbound request.
///
/// Extracted as a helper so the full header set is documented in one place
/// and easy to audit against the TxLINE "Access Flow" reference. Header names
/// are lowercase per the existing convention and the HTTP/2 requirement.
fn attach_txline_headers(
    req: &mut Request,
    jwt: Option<&str>,
    api_token: Option<&str>,
) -> Result<()> {
    let h = req.headers_mut()?;
    h.set("accept", "text/event-stream")?;
    h.set("cache-control", "no-cache")?;
    // TxLINE 104-feed gateway recognises this hint and prefers the premium
    // TxOdds reference line in the response.
    h.set("x-txline-source", "txodds-premium")?;
    if let Some(jwt) = jwt {
        h.set("authorization", &format!("Bearer {jwt}"))?;
    }
    // The persistent API token activated via `/api/token/activate`. Required
    // alongside the Guest JWT for every data request.
    if let Some(token) = api_token {
        h.set("x-api-token", token)?;
    }
    Ok(())
}

/// Surface a non-2xx [`Response`] as a [`worker::Error`].
fn require_2xx(resp: Response) -> Result<Response> {
    let status = resp.status_code();
    if !(200..300).contains(&status) {
        return Err(worker::Error::from(format!(
            "TxLINE poll failed: HTTP {status}"
        )));
    }
    Ok(resp)
}

/// Renew the TxLINE Guest JWT by calling `POST /auth/guest/start`.
///
/// `/auth/guest/start` is unauthenticated (documented "Access Flow" step 1)
/// and returns a fresh Guest JWT valid for the standard short TTL. The body
/// shape is `{ "token": "<jwt>" }` — see [`parse_guest_jwt_response`].
///
/// # Errors
/// Returns a [`worker::Error`] if the request fails, the response is non-2xx,
/// the body cannot be read as text, or the body is not the expected JSON
/// shape.
async fn renew_guest_jwt(auth_url: &str) -> Result<String> {
    let req = Request::new(auth_url, Method::Post)?;
    // `Response::text` takes `&mut self`, so the binding must be mutable.
    let mut resp = Fetch::Request(req).send().await?;
    let status = resp.status_code();
    if !(200..300).contains(&status) {
        return Err(worker::Error::from(format!(
            "TxLINE guest JWT renewal failed: HTTP {status}"
        )));
    }
    let body = resp.text().await?;
    parse_guest_jwt_response(&body)
}

/// Extract the `token` field from a `/auth/guest/start` JSON response.
///
/// Pure helper extracted from [`renew_guest_jwt`] so the wire-format handling
/// is unit-testable without the Workers runtime. The response is
/// `{ "token": "<jwt>" }`; we tolerate extra fields (expiry, scope, etc.) the
/// server may add without notice.
///
/// # Errors
/// Returns a [`worker::Error`] if the body is not valid JSON or does not
/// contain a non-empty string `token` field.
fn parse_guest_jwt_response(body: &str) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct GuestStart {
        token: String,
    }

    let parsed: GuestStart = serde_json::from_str(body).map_err(|e| {
        worker::Error::from(format!(
            "TxLINE guest JWT response was not the expected `{{token}}` shape: {e}"
        ))
    })?;
    let trimmed = parsed.token.trim();
    if trimmed.is_empty() {
        return Err(worker::Error::from(
            "TxLINE guest JWT response contained an empty `token` field",
        ));
    }
    Ok(trimmed.to_string())
}

/// Parse a response body into validated packets, trying SSE framing first and
/// falling back to raw NDJSON. See module docs for the tolerance policy.
#[must_use]
pub fn parse_packets_from_text(body: &str, default_ts_ms: Option<u64>) -> IngestionBatch {
    // First attempt: proper SSE framing (`data:` lines). If the body contained
    // no framed events, fall back to raw NDJSON (one JSON object per line) —
    // some TxLINE regional gateways emit that instead of framed SSE.
    //
    // Both branches route through `parse_payload_to_packet` so the batch path
    // and the streaming path (`StreamingSseParser` consumers) share one
    // payload→packet mapping.
    let payloads = parse_sse_events(body);
    let (candidate_count, payloads): (usize, Vec<String>) = if payloads.is_empty() {
        let count = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .count();
        // NDJSON fallback: re-parse each line as a JSON payload string so the
        // same `parse_payload_to_packet` helper handles both wire shapes.
        let ndjson_payloads = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        (count, ndjson_payloads)
    } else {
        (payloads.len(), payloads)
    };

    let mut packets = Vec::with_capacity(payloads.len());
    for payload in &payloads {
        if let Some(packet) = parse_payload_to_packet(payload, default_ts_ms) {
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

// ---------------------------------------------------------------------------
// Streaming SSE parser
// ---------------------------------------------------------------------------

/// Incremental SSE parser that tolerates chunk boundaries.
///
/// The batch path ([`parse_sse_events`]) assumes the full body is available
/// and splits it on `\n`. The streaming path receives the body in arbitrary
/// `Vec<u8>` chunks from [`worker::ByteStream`]; an event boundary (`\n\n`)
/// or any byte of a multi-byte UTF-8 character may fall between chunks.
///
/// `StreamingSseParser` accumulates raw bytes in an internal buffer and
/// dispatches a complete event payload each time a blank line is observed.
/// Because `\n` (`0x0A`) is a single-byte UTF-8 boundary (never a
/// continuation byte), a line extracted up to the next `\n` is always valid
/// UTF-8 if the original stream is.
///
/// The state machine mirrors [`parse_sse_events`]: comments (`:` prefix),
/// `event:`/`id:`/`retry:` fields, and multi-line `data:` payloads (joined
/// with `\n`) are handled identically. Only `data:` content is surfaced.
///
/// Memory is bounded by the size of one event: once a blank line dispatches
/// the accumulated payload, the buffer is drained up to that point.
#[derive(Debug, Default)]
pub struct StreamingSseParser {
    /// Incomplete bytes not yet terminated by `\n` (partial line buffer).
    byte_buf: Vec<u8>,
    /// Accumulated `data:` lines for the in-flight event.
    event_lines: Vec<String>,
    /// True once at least one `data:` line has been seen for the in-flight event.
    have_data: bool,
}

impl StreamingSseParser {
    /// Construct an empty parser.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk of bytes and return any event payloads that became
    /// complete as a result.
    ///
    /// Each returned `String` is the joined `data:` payload of one complete
    /// event (ready for `serde_json::from_str`). The parser retains any
    /// trailing partial line in its internal buffer for the next chunk.
    #[must_use]
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<String> {
        self.byte_buf.extend_from_slice(chunk);
        self.drain_complete_payloads()
    }

    /// Flush any trailing event not terminated by a blank line.
    ///
    /// Per the SSE spec, an event is only dispatched on a blank line; many
    /// real-world servers omit the trailing blank line, so this tolerant
    /// flush is called when the stream ends. Mirrors the trailing-flush in
    /// [`parse_sse_events`].
    ///
    /// Drains every complete line still in the byte buffer first (in case the
    /// trailing chunk contained multiple `data:` lines or an unprocessed
    /// blank-line dispatch), then surfaces any remaining accumulated event.
    #[must_use]
    pub fn flush(mut self) -> Vec<String> {
        let mut out = self.drain_complete_payloads();
        // If bytes remain (no terminating `\n`), process them as a final
        // partial line so any trailing `data:` content is accumulated.
        if !self.byte_buf.is_empty() {
            let line = take_valid_utf8_line(&mut self.byte_buf);
            self.process_line(&line, &mut out);
        }
        if self.have_data {
            out.push(self.event_lines.join("\n"));
        }
        out
    }

    /// Pull complete payloads out of `byte_buf` until no `\n` remains.
    fn drain_complete_payloads(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(nl_pos) = self.byte_buf.iter().position(|&b| b == b'\n') {
            // Split the buffer at the newline: `line_bytes` is everything
            // before, the remainder stays in the buffer.
            let line_bytes: Vec<u8> = self.byte_buf.drain(..=nl_pos).collect();
            // Strip the trailing `\n` (and `\r` for CRLF normalisation).
            let mut line_str = String::from_utf8_lossy(&line_bytes).into_owned();
            if line_str.ends_with('\n') {
                line_str.pop();
            }
            if line_str.ends_with('\r') {
                line_str.pop();
            }
            self.process_line(&line_str, &mut out);
        }
        out
    }

    /// Apply the per-line SSE semantics (same as `parse_sse_events`).
    fn process_line(&mut self, line: &str, out: &mut Vec<String>) {
        if line.is_empty() {
            // Blank line dispatches the accumulated event.
            if self.have_data {
                out.push(std::mem::take(&mut self.event_lines).join("\n"));
                self.have_data = false;
            }
            return;
        }

        // Comment line — ignore entirely.
        if line.starts_with(':') {
            return;
        }

        // Split once on the first ':' into (field, value).
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };

        if field == "data" {
            self.event_lines.push(value.to_string());
            self.have_data = true;
        }
        // Other fields (event/id/retry) are ignored for data extraction.
    }
}

/// Extract the leading bytes of `buf` up to (and including) the first `\n`
/// as a UTF-8 string with `\r\n` normalised to `\n`. If no `\n` is present,
/// drains the entire buffer.
///
/// Used by [`StreamingSseParser::flush`] for the final partial line.
fn take_valid_utf8_line(buf: &mut Vec<u8>) -> String {
    let nl_pos = buf.iter().position(|&b| b == b'\n');
    let drained: Vec<u8> = match nl_pos {
        Some(pos) => buf.drain(..=pos).collect(),
        None => std::mem::take(buf),
    };
    let mut s = String::from_utf8_lossy(&drained).into_owned();
    if s.ends_with('\n') {
        s.pop();
    }
    if s.ends_with('\r') {
        s.pop();
    }
    s
}

/// Parse one SSE data payload (the joined `data:` lines of a single event)
/// into a validated [`MarketPacket`], tolerating JSON or validation failures
/// by returning `None`.
///
/// Extracted as a helper so both the batch path
/// ([`parse_packets_from_text`]) and the streaming path
/// ([`StreamingSseParser`] consumers) share one payload→packet mapping.
#[inline]
#[must_use]
pub(crate) fn parse_payload_to_packet(
    payload: &str,
    default_ts_ms: Option<u64>,
) -> Option<MarketPacket> {
    let frame = serde_json::from_str::<TxLineFrame>(payload).ok()?;
    normalise_frame(frame, default_ts_ms)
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

    // ---- parse_guest_jwt_response (TxLINE auth renewal) -------------------

    #[test]
    fn guest_jwt_response_parses_token_field() {
        let body = r#"{"token":"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJndWVzdCJ9.sig"}"#;
        assert_eq!(
            parse_guest_jwt_response(body).unwrap(),
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJndWVzdCJ9.sig"
        );
    }

    #[test]
    fn guest_jwt_response_tolerates_extra_fields() {
        // The server may add expiry/scope metadata alongside the token.
        let body = r#"{"token":"abc.def.ghi","expiresIn":300,"scope":"guest"}"#;
        assert_eq!(parse_guest_jwt_response(body).unwrap(), "abc.def.ghi");
    }

    #[test]
    fn guest_jwt_response_trims_whitespace_around_token() {
        let body = r#"{"token":"  trimmed-token  "}"#;
        assert_eq!(parse_guest_jwt_response(body).unwrap(), "trimmed-token");
    }

    #[test]
    fn guest_jwt_response_rejects_missing_token_field() {
        let body = r#"{"expiresIn":300}"#;
        let err = parse_guest_jwt_response(body).unwrap_err();
        assert!(format!("{err}").contains("expected"));
    }

    #[test]
    fn guest_jwt_response_rejects_empty_token() {
        let body = r#"{"token":"  "}"#;
        let err = parse_guest_jwt_response(body).unwrap_err();
        assert!(format!("{err}").contains("empty"));
    }

    #[test]
    fn guest_jwt_response_rejects_non_json_body() {
        let err = parse_guest_jwt_response("not json").unwrap_err();
        assert!(format!("{err}").contains("expected"));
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

    // ---- StreamingSseParser ------------------------------------------------

    #[test]
    fn streaming_parses_single_event_in_one_chunk() {
        let mut parser = StreamingSseParser::new();
        let payload = format!("data: {}\n\n", frame_json("m1", 2.0, 2.1));
        let payloads = parser.push_bytes(payload.as_bytes());
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0], frame_json("m1", 2.0, 2.1));
        // Nothing left after a clean `\n\n`-terminated event.
        assert!(parser.flush().is_empty());
    }

    #[test]
    fn streaming_parses_event_split_across_chunks_at_arbitrary_byte() {
        let body = format!("data: {}\n\n", frame_json("m1", 2.0, 2.1));
        let split = body.len() / 2;

        let mut parser = StreamingSseParser::new();
        // First half — no complete event yet (no `\n\n` observed).
        let first = parser.push_bytes(&body.as_bytes()[..split]);
        assert!(
            first.is_empty(),
            "no event should complete on a partial chunk"
        );

        // Second half — event completes.
        let second = parser.push_bytes(&body.as_bytes()[split..]);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0], frame_json("m1", 2.0, 2.1));
    }

    #[test]
    fn streaming_parses_multiple_events_in_one_chunk() {
        let body = format!(
            "data: {}\n\ndata: {}\n\n",
            frame_json("m1", 2.0, 2.1),
            frame_json("m2", 3.0, 3.3)
        );
        let mut parser = StreamingSseParser::new();
        let payloads = parser.push_bytes(body.as_bytes());
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0], frame_json("m1", 2.0, 2.1));
        assert_eq!(payloads[1], frame_json("m2", 3.0, 3.3));
    }

    #[test]
    fn streaming_joins_multiline_data_payloads_with_newline() {
        // Two `data:` lines for one event → joined with '\n' per the SSE spec.
        let body =
            "data: {\"market_id\":\"m1\",\ndata: \"txodds_line\":2.0,\"onchain_line\":2.1}\n\n";
        let mut parser = StreamingSseParser::new();
        let payloads = parser.push_bytes(body.as_bytes());
        assert_eq!(payloads.len(), 1);
        assert_eq!(
            payloads[0],
            "{\"market_id\":\"m1\",\n\"txodds_line\":2.0,\"onchain_line\":2.1}"
        );
    }

    #[test]
    fn streaming_ignores_comments_and_unknown_fields() {
        let body = format!(
            ": keep-alive comment\nevent: txline\ndata: {}\nid: 42\n\nretry: 1000\n\ndata: {}\n\n",
            frame_json("m1", 2.0, 2.1),
            frame_json("m2", 3.0, 3.3),
        );
        let mut parser = StreamingSseParser::new();
        let payloads = parser.push_bytes(body.as_bytes());
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0], frame_json("m1", 2.0, 2.1));
        assert_eq!(payloads[1], frame_json("m2", 3.0, 3.3));
    }

    #[test]
    fn streaming_handles_crlf_line_endings() {
        let body = format!("data: {}\r\n\r\n", frame_json("m1", 2.0, 2.1));
        let mut parser = StreamingSseParser::new();
        let payloads = parser.push_bytes(body.as_bytes());
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0], frame_json("m1", 2.0, 2.1));
    }

    #[test]
    fn streaming_flush_surfaces_trailing_event_without_blank_line() {
        // No terminating `\n\n` — tolerant flush dispatches the in-flight event.
        let body = format!("data: {}", frame_json("m1", 2.0, 2.1));
        let mut parser = StreamingSseParser::new();
        let payloads = parser.push_bytes(body.as_bytes());
        assert!(payloads.is_empty(), "no blank line → no dispatch yet");
        let flushed = parser.flush();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0], frame_json("m1", 2.0, 2.1));
    }

    #[test]
    fn streaming_flush_returns_empty_for_empty_stream() {
        let parser = StreamingSseParser::new();
        assert!(parser.flush().is_empty());
    }

    #[test]
    fn streaming_preserves_utf8_market_ids_within_a_line() {
        // Multi-byte UTF-8 within a line is safe: `\n` (0x0A) is never a UTF-8
        // continuation byte, so line extraction always lands on a char boundary.
        let json = r#"{"market_id":"fifa-Über","txodds_line":2.0,"onchain_line":2.1}"#;
        let body = format!("data: {json}\n\n");
        let mut parser = StreamingSseParser::new();
        let payloads = parser.push_bytes(body.as_bytes());
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0], json);
    }

    #[test]
    fn streaming_preserves_utf8_split_through_multibyte_char() {
        // Deliberately split the body through the middle of 'ü' (0xC3 0xBC) to
        // confirm the byte-buffer strategy never decodes a partial sequence.
        let json = r#"{"market_id":"fifa-Über","txodds_line":2.0,"onchain_line":2.1}"#;
        let body = format!("data: {json}\n\n");
        // Operate on raw bytes so the split can land inside a multi-byte UTF-8
        // sequence without panicking on `str` slicing (which requires char
        // boundaries). `body` itself is valid UTF-8; only the CHUNK boundary
        // is mid-char, which the parser's byte-buffer strategy tolerates.
        let bytes = body.into_bytes();
        // All-ASCII prefix, then +1 lands inside 'ü' (between 0xC3 and 0xBC).
        let prefix = b"data: {\"market_id\":\"fifa-";
        let split = prefix.len() + 1;

        let mut parser = StreamingSseParser::new();
        let first = parser.push_bytes(&bytes[..split]);
        assert!(first.is_empty(), "partial line should not dispatch");
        let second = parser.push_bytes(&bytes[split..]);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0], json);
    }

    #[test]
    fn streaming_split_between_the_two_newlines_of_blank_line() {
        // `\n\n` split exactly between the two newlines: the event should only
        // dispatch when the second `\n` arrives.
        let json = frame_json("m1", 2.0, 2.1);
        let mut parser = StreamingSseParser::new();
        let first = parser.push_bytes(format!("data: {json}\n").as_bytes());
        assert!(first.is_empty(), "one \\n is not a blank line");
        let second = parser.push_bytes(b"\n");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0], json);
    }

    #[test]
    fn streaming_end_to_end_through_parse_payload_to_packet() {
        // Wire the parser through `parse_payload_to_packet` to confirm the full
        // streaming → packet path produces validated MarketPackets.
        let body = format!("data: {}\n\ndata: {{}}\n\n", frame_json("m1", 2.0, 2.1));
        let mut parser = StreamingSseParser::new();
        let payloads = parser.push_bytes(body.as_bytes());
        assert_eq!(payloads.len(), 2);

        let p1 = parse_payload_to_packet(&payloads[0], Some(7)).unwrap();
        assert_eq!(p1.market_id, "m1");
        assert_eq!(p1.ts_ms, Some(7));
        // Second payload is `{}` — missing market_id → None (counted as skipped).
        assert!(parse_payload_to_packet(&payloads[1], Some(7)).is_none());
    }
}
