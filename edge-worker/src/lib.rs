//! # Edge-Alpha Tracer — Cloudflare Worker entry point.
//!
//! This file is intentionally index-only: module declarations plus the two
//! Workers event handlers (`fetch`, `scheduled`). All business logic lives in
//! the layered modules; this crate root just routes HTTP onto the pipeline and
//! wires the cron-driven backstop poll.
//!
//! ## Routes
//!
//! | Method | Path         | Layer exercise                                        |
//! |--------|--------------|-------------------------------------------------------|
//! | GET    | `/dashboard` | Live visual dashboard (embedded HTML, same-origin).   |
//! | GET    | `/health`    | Liveness probe (no pipeline work).                    |
//! | GET    | `/`          | Build/version info.                                   |
//! | GET    | `/state`     | Read-only snapshot of every cached market.            |
//! | GET    | `/state/:id` | Single-market detail (cached verdict + brain state).  |
//! | DELETE | `/state/:id` | Admin: drop one market from the in-isolate cache.     |
//! | GET    | `/audit`     | Recent audit ring (optional `?market=` / `?limit=`).  |
//! | POST   | `/evaluate`  | **Push path** — one packet → Brain → Execution.       |
//! | POST   | `/tick`      | Manual trigger (optional inline packets).             |
//! | POST   | `/reset`     | Admin: wipe the in-memory cache.                      |
//!
//! The `#[event(scheduled)]` handler drives the asynchronous-poll backstop via
//! [`pipeline::run_tick`]; the sub-second latency advantage comes from the
//! synchronous `POST /evaluate` push path via [`pipeline::run_single`].

#![forbid(unsafe_code)]
// This crate compiles to a wasm payload consumed only by the workers-rs JS shim;
// it has no downstream Rust consumer. Several `pub` helpers on the layer modules
// (`evaluate_packet`, `IngestionBatch::{is_empty,total}`, `TickReport::merged`,
// the `MemoryCache` inspection methods, …) are exercised only by the inline
// `#[cfg(test)]` modules (the `tests/` directory is empty) and reserved for
// future HTTP routes rather than by in-crate callers. They are intentionally
// retained, so we silence the otherwise-noisy dead-code lint instead of
// deleting real API. Note: `MemoryCache::forget` + the `forget_market`
// accessor are now wired to `DELETE /state/:market_id` (no longer dead).
#![allow(dead_code)]
// The `#[event(scheduled)]` macro expands to a runtime callback that drops the
// `Result` returned by our handler (the V8 scheduled hook ignores it); the
// resulting `unused_must_use` fires against the macro-generated glue, not our
// fn, so a per-fn attribute can't reach it. We allow it crate-wide with this
// explicit note instead.
#![allow(unused_must_use)]

mod brain;
mod config;
mod execution;
mod ingestion;
mod onchain;
mod pipeline;
mod state;
mod subtle;
mod types;

use serde::{Deserialize, Serialize};
use worker::{
    console_error, console_log, console_warn, Context, Date, Env, Method, Request, Response,
    Result, ScheduleContext, ScheduledEvent,
};

use brain::{decision_to_response, request_to_packet};
use config::EdgeConfig;
use pipeline::{run_manual_tick, run_single, run_tick_streaming};
use state::{
    audit_view, forget_market, market_detail, reset_cache, snapshot_state, AUDIT_RING_CAPACITY,
};
use types::{Envelope, EvaluateRequest, TickRequest};

/// Edge-Alpha Tracer crate name, surfaced by the `GET /` info endpoint.
const CRATE_NAME: &str = env!("CARGO_PKG_NAME");
/// Edge-Alpha Tracer crate version, surfaced by the `GET /` info endpoint.
const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Top-level routes surfaced by `GET /` for discovery. Path-parameter routes
/// (e.g. `/state/:market_id`) are documented in the route table above and
/// matched prefix-aware by [`is_known_path`], so they intentionally do not
/// appear in this flat list.
const KNOWN_PATHS: &[&str] = &[
    "/",
    "/health",
    "/state",
    "/audit",
    "/evaluate",
    "/tick",
    "/reset",
    // Phase 0 spike (issue 003): validate V8 SubtleCrypto Ed25519 against
    // RFC 8032 / Solana signatures. Removed after the spike resolves.
    "/spike/ed25519",
];

// ---------------------------------------------------------------------------
// Event handlers
// ---------------------------------------------------------------------------

/// HTTP fetch handler. Builds the per-request [`EdgeConfig`] from the
/// environment, routes onto the pipeline, and folds every error into a uniform
/// JSON [`Envelope`] so callers always see one response shape.
///
/// The `_ctx: Context` is accepted for future `wait_until` use (e.g. background
/// audit flushes) but is not currently needed — every path awaits its work to
/// completion before returning.
#[worker::event(fetch)]
pub async fn main(mut req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let ts = now_ms();
    match route(&mut req, &env, ts).await {
        Ok(response) => Ok(response),
        Err(err) => {
            // Surface the failure reason in the envelope AND in the edge logs
            // so a misconfigured binding is diagnosable from either side.
            console_error!("fetch handler error: {err}");
            envelope_err(format!("edge error: {err}"), 500, ts)
        }
    }
}

/// Scheduled (cron) handler — the asynchronous-poll backstop.
///
/// Cloudflare cron has a one-minute floor, so this does not deliver the
/// project's sub-second advantage; it re-syncs the per-market EMA/threshold
/// state so the micro-transformer stays warm between `POST /evaluate` pushes.
/// Failures are logged and propagated so the Workers dashboard marks the
/// invocation as failed.
#[worker::event(scheduled)]
pub async fn scheduled(_event: ScheduledEvent, env: Env, _ctx: ScheduleContext) -> Result<()> {
    let cfg = match EdgeConfig::from_env(&env) {
        Ok(cfg) => cfg,
        Err(err) => {
            console_error!("scheduled tick aborted — config error: {err}");
            return Err(err);
        }
    };

    // Streaming path (Path D): consumes the TxLINE SSE body chunk-by-chunk and
    // evaluates each packet as soon as its event boundary is observed, rather
    // than buffering the full body before parsing. Lower memory + lower
    // within-poll latency; the push path (`POST /evaluate`) remains the primary
    // sub-second channel. Reversible: swap back to `run_tick` to restore the
    // full-body-buffer model.
    match run_tick_streaming(&env, &cfg).await {
        Ok(report) => {
            console_log!("scheduled tick complete: {report:?}");
            Ok(())
        }
        Err(err) => {
            console_error!("scheduled tick failed: {err}");
            Err(err)
        }
    }
}

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

/// Inner router. Split out from [`main`] so the error-folding wrapper stays a
/// single `match` arm and the routing logic is readable on its own.
///
/// Returns the full JSON [`Envelope`] response on success; propagates the raw
/// [`worker::Error`] on failure so [`main`] can fold it into a 500 envelope.
async fn route(req: &mut Request, env: &Env, ts: u64) -> Result<Response> {
    let path = req.path();
    let method = req.method();

    match path.as_str() {
        // Live visual dashboard — embedded via `include_str!` so it is served
        // at the SAME origin as `/state` + `/audit` + `/evaluate`. Same-origin
        // means the browser fetches need NO CORS headers, so the security
        // posture (no `Access-Control-Allow-Origin: *` on a route that can
        // fire real on-chain hedges) is unchanged. Read-only: polls the JSON
        // endpoints; POSTs to `/evaluate` only when the operator clicks
        // "Fire packet". See `src/dashboard.html` for the asset.
        "/dashboard" if method == Method::Get => {
            Response::from_html(include_str!("dashboard.html"))
        }

        "/health" if method == Method::Get => Response::ok("ok"),

        "/" if method == Method::Get => envelope_ok(info_payload(), ts),

        "/state" if method == Method::Get => {
            // Read-only: no pipeline work, no mutation. Best-effort config
            // merge so a misconfigured worker (missing required env) still
            // serves a usable monitoring endpoint — the dashboard's own
            // fallback handles an unset `gate_floor`/`program_id`. This is a
            // deliberate softening of the `/evaluate` + `/tick` pattern (both
            // hard-fail on config errors) because `/state` is the operator's
            // window into a broken worker, not a hedge path.
            let mut view = snapshot_state();
            match EdgeConfig::from_env(env) {
                Ok(cfg) => {
                    view.gate_floor = cfg.risk.gate_floor;
                    view.program_id = cfg.solana_program_id;
                }
                Err(err) => {
                    console_warn!(
                        "state view served with default gate_floor/program_id — EdgeConfig load failed: {err}"
                    );
                }
            }
            envelope_ok(view, ts)
        }

        // Single-market detail: `/state/<market_id>`. Matched by prefix because
        // the market id is a path parameter, not a static route. The exact
        // `"/state"` arm above handles the bare aggregate view; this arm only
        // fires when there is a non-empty `/state/...` tail (see
        // [`handle_state_market`] for the empty-tail 400 case).
        p if method == Method::Get && p.starts_with("/state/") => handle_state_market(p, ts),

        // `DELETE /state/:market_id` — operator-only in-isolate eviction of a
        // single market's warm brain + last verdict. The durable `EDGE_AUDIT`
        // KV trail is intentionally NOT touched (forgets the live state, not
        // the history). Mirrors the GET arm's prefix match so the same
        // [`state_market_id`] extractor handles both verbs.
        p if method == Method::Delete && p.starts_with("/state/") => handle_delete_market(p, ts),

        "/audit" if method == Method::Get => {
            // Read-only audit trail. `?limit=` caps the page (default 50, hard
            // ceiling at the ring capacity); `?market=` filters to one market.
            // A malformed query (e.g. `?limit=abc`) is a client error → 400.
            let query: AuditQuery = match req.query() {
                Ok(q) => q,
                Err(e) => return envelope_err(format!("invalid query: {e}"), 400, ts),
            };
            let limit = query.effective_limit();
            let resp = audit_view(limit, query.market.as_deref());
            envelope_ok(resp, ts)
        }

        "/evaluate" if method == Method::Post => {
            // --- Push path: the lowest-latency route in the system. ---
            // Layer 1 is bypassed (the caller IS the feeder); the packet goes
            // straight through Brain → Execution in a single request.
            let body: EvaluateRequest = req.json().await?;
            let cfg = EdgeConfig::from_env(env)?;
            let packet = request_to_packet(&body, ts);

            let (decision, outcome) = run_single(env, &cfg, packet).await?;

            // Combine the verdict and the dispatch outcome so the caller can
            // confirm whether an EXECUTE_HEDGE was actually relayed on-chain.
            let evaluation = decision_to_response(&body.market_id, &decision);
            let payload = serde_json::json!({
                "evaluation": evaluation,
                "dispatch": outcome,
            });
            envelope_ok(payload, ts)
        }

        "/tick" if method == Method::Post => {
            // Manual trigger. An empty body — or `{}` — falls through to a
            // real TxLINE poll (useful for operator-driven backstop runs
            // outside the cron). A non-empty body is parsed as a `TickRequest`
            // carrying caller-supplied packets. Reading the body as text first
            // and inspecting its length avoids the `req.json()` "failed to get
            // JSON for body value" error on a truly empty body (the JS fetch
            // API rejects `JSON.parse("")` even though `TickRequest` has only
            // `#[serde(default)]` fields).
            let body_text = req.text().await?;
            let body: TickRequest = parse_tick_body(&body_text)?;
            let cfg = EdgeConfig::from_env(env)?;
            let report = run_manual_tick(env, &cfg, body).await?;
            envelope_ok(report, ts)
        }

        "/reset" if method == Method::Post => {
            // Admin / test escape hatch. Wipes only the in-isolate cache; the
            // durable EDGE_AUDIT KV trail is untouched.
            reset_cache();
            envelope_ok(serde_json::json!({ "reset": true }), ts)
        }

        "/spike/ed25519" if method == Method::Post => {
            // Phase 0 spike (issue 003): validate that V8 SubtleCrypto in the
            // workerd runtime produces RFC 8032 / Solana-compatible Ed25519
            // signatures. If this passes, the relayer's signing surface can
            // move into the worker (true 100% CF Workers free-tier story).
            //
            // Body (all optional; defaults run RFC 8032 Test 1):
            //   { "seed_hex": "<32-byte-seed-as-hex>", "msg_hex": "<msg-bytes-as-hex>" }
            // Empty body → runs RFC 8032 Test 1 (empty message) by default.
            //
            // Returns: { alg, via, seed_hex, msg_hex, pubkey_hex, signature_hex }
            // Compare `signature_hex` against a known Solana-sdk signature of
            // the same inputs to confirm byte-identical output.
            use serde_json::json;

            let body_text = req.text().await.unwrap_or_default();
            let req_json: serde_json::Value = if body_text.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&body_text).unwrap_or_else(|_| json!({}))
            };

            // Default to RFC 8032 Test 1 when caller omits fields. The constants
            // live in `subtle` so the test vectors are reusable from anywhere
            // that wants to validate the bridge (e.g. a future wasm-bindgen-test).
            let seed_hex = req_json
                .get("seed_hex")
                .and_then(|v| v.as_str())
                .unwrap_or(subtle::RFC8032_TEST_1.seed_hex);
            let msg_hex = req_json
                .get("msg_hex")
                .and_then(|v| v.as_str())
                .unwrap_or(subtle::RFC8032_TEST_1.msg_hex);

            let seed = match subtle::decode_hex(seed_hex) {
                Ok(b) => b,
                Err(e) => return envelope_err(format!("seed_hex invalid: {e}"), 400, ts),
            };
            let msg = match subtle::decode_hex(msg_hex) {
                Ok(b) => b,
                Err(e) => return envelope_err(format!("msg_hex invalid: {e}"), 400, ts),
            };

            // Derive pubkey first — if `"raw"` Ed25519 importKey is unsupported
            // in workerd's V8, this is where it fails with a NotSupportedError.
            let pubkey = match subtle::derive_public_key(&seed).await {
                Ok(b) => b,
                Err(e) => {
                    return envelope_err(
                        format!("derive_public_key failed (spike failure signal): {e}"),
                        500,
                        ts,
                    )
                }
            };
            let signature = match subtle::sign_ed25519(&seed, &msg).await {
                Ok(b) => b,
                Err(e) => {
                    return envelope_err(
                        format!("sign_ed25519 failed (spike failure signal): {e}"),
                        500,
                        ts,
                    )
                }
            };

            let payload = json!({
                "alg": "Ed25519",
                "via": "V8 SubtleCrypto (workerd)",
                "seed_hex": seed_hex,
                "msg_hex": msg_hex,
                "pubkey_hex": subtle::encode_hex(&pubkey),
                "signature_hex": subtle::encode_hex(&signature),
                // Convenience: the RFC 8032 published signature for Test 1, so
                // a caller running the default can eyeball a match without
                // consulting the RFC. Only populated for the default case.
                "expected_sig_hex": if seed_hex == subtle::RFC8032_TEST_1.seed_hex
                    && msg_hex == subtle::RFC8032_TEST_1.msg_hex
                {
                    Some(subtle::RFC8032_TEST_1.expected_sig_hex)
                } else {
                    None
                },
            });
            envelope_ok(payload, ts)
        }

        _ => {
            // Distinguish "I don't know this path" (404) from "wrong verb"
            // (405) so clients can tell a typo from a protocol mismatch.
            // Prefix-aware so `/state/<market_id>` counts as a known path
            // (→ 405 on a wrong verb) rather than a 404.
            let known = is_known_path(&path);
            let status = if known { 405 } else { 404 };
            envelope_err(
                format!("{} {} not routed", method.as_ref(), path),
                status,
                ts,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------

/// Wrap a serialisable value in a success [`Envelope`] and serialise to a JSON
/// [`Response`] (HTTP 200).
fn envelope_ok<T: Serialize>(value: T, ts: u64) -> Result<Response> {
    Response::from_json(&Envelope::ok(value, ts))
}

/// Wrap an error message in a failure [`Envelope`] and serialise to a JSON
/// [`Response`] with the given HTTP status (caller-supplied so routes can emit
/// 404/405 distinctly from 500).
fn envelope_err(message: impl Into<String>, status: u16, ts: u64) -> Result<Response> {
    let body = Envelope::<serde_json::Value>::err(message, ts);
    Response::from_json(&body).map(|r| r.with_status(status))
}

/// Parse a `POST /tick` body into a [`TickRequest`].
///
/// Extracted from the `/tick` route handler so the empty-body fallback is
/// unit-testable without spinning up a Workers `Request`/`Env`. Behaviour:
/// - truly empty (or whitespace-only) body ⇒ [`TickRequest::default`] — the
///   manual-poll-with-no-packets case. This is the fix for the original
///   `req.json()` 500 on a truly empty body (the JS fetch API rejects
///   `JSON.parse("")` even though `TickRequest` has only `#[serde(default)]`
///   fields; `{}` works, but a raw empty POST does not).
/// - any non-empty body ⇒ parsed as `TickRequest` JSON; a malformed payload
///   surfaces as a [`worker::Error`] carrying the underlying serde message so
///   the operator sees `400 invalid /tick body: ...` rather than a generic 500.
fn parse_tick_body(body_text: &str) -> Result<TickRequest> {
    if body_text.trim().is_empty() {
        return Ok(TickRequest::default());
    }
    serde_json::from_str(body_text).map_err(|e| {
        worker::Error::from(format!(
            "invalid /tick body: expected TickRequest JSON ({e})"
        ))
    })
}

/// `GET /` info payload — crate identity only, no runtime secrets.
fn info_payload() -> serde_json::Value {
    serde_json::json!({
        "name": CRATE_NAME,
        "version": CRATE_VERSION,
        "kind": "edge-alpha-tracer",
        "endpoints": KNOWN_PATHS,
    })
}

// ---------------------------------------------------------------------------
// Route helpers (path-parameter extraction + query parsing)
// ---------------------------------------------------------------------------

/// Whether `path` corresponds to a route we serve (exact or by prefix), used by
/// the catch-all to distinguish 404 (unknown path) from 405 (known path, wrong
/// method). Prefix-aware so `/state/<market_id>` counts as known even though it
/// is not in the flat [`KNOWN_PATHS`] list.
#[must_use]
fn is_known_path(path: &str) -> bool {
    KNOWN_PATHS.contains(&path) || path.starts_with("/state/")
}

/// Strip the `/state/` prefix from `path` and return the market id tail, or
/// `None` when the tail is empty (the bare `/state/` case). Shared by both
/// [`handle_state_market`] (GET) and [`handle_delete_market`] (DELETE) so the
/// empty-tail 400 behaviour stays identical across verbs.
///
/// The route guards guarantee `starts_with("/state/")`, so the `unwrap_or`
/// fallback never actually fires — it exists only to satisfy the type system.
#[must_use]
fn state_market_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/state/").unwrap_or("");
    (!id.is_empty()).then_some(id)
}

/// `GET /state/:market_id` — surface the cached detail view, or a 404/400
/// envelope when the market is unknown or the id segment is empty.
fn handle_state_market(path: &str, ts: u64) -> Result<Response> {
    let market_id = match state_market_id(path) {
        Some(id) => id,
        None => return envelope_err("missing market_id in path", 400, ts),
    };
    match market_detail(market_id) {
        Some(view) => envelope_ok(view, ts),
        None => envelope_err(format!("market `{market_id}` not found"), 404, ts),
    }
}

/// `DELETE /state/:market_id` — drop a single market's warm brain + last
/// verdict from the in-isolate cache. Returns 200 with the forgotten id on
/// success, 404 when the market was not cached, 400 on an empty id. The
/// durable `EDGE_AUDIT` KV trail is intentionally NOT touched.
fn handle_delete_market(path: &str, ts: u64) -> Result<Response> {
    let market_id = match state_market_id(path) {
        Some(id) => id,
        None => return envelope_err("missing market_id in path", 400, ts),
    };
    match forget_market(market_id) {
        true => envelope_ok(serde_json::json!({ "forgotten": market_id }), ts),
        false => envelope_err(format!("market `{market_id}` not found"), 404, ts),
    }
}

/// Query parameters for `GET /audit`, deserialized from the URL via
/// `serde_urlencoded` (through `worker::Request::query`).
///
/// - `limit` — optional cap on returned entries. Clamped to
///   `[0, AUDIT_RING_CAPACITY]` by [`effective_limit`](Self::effective_limit);
///   defaults to [`DEFAULT_LIMIT`](Self::DEFAULT_LIMIT) when absent.
/// - `market` — optional market id filter; when set, only entries for that
///   market are returned.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
struct AuditQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    market: Option<String>,
}

impl AuditQuery {
    /// Default page size for `GET /audit` when `limit` is omitted.
    const DEFAULT_LIMIT: usize = 50;

    /// Resolve the effective limit: fall back to the default, then cap at the
    /// ring capacity so a huge `?limit=` can never clone more than the ring
    /// holds anyway.
    #[must_use]
    fn effective_limit(&self) -> usize {
        match self.limit {
            Some(n) => n.min(AUDIT_RING_CAPACITY),
            None => Self::DEFAULT_LIMIT,
        }
    }
}

/// Single source of edge-side wall-clock time (milliseconds since Unix epoch).
///
/// Funnelled through here so every layer agrees on one tick timestamp and so
/// the ingestion parser's `default_ts_ms` parameter has one obvious source.
/// On `wasm32` this reads the V8 isolate's `Date.now()` — exactly the "edge
/// time" we want for audit ordering. Centralising it also keeps the rest of the
/// crate free of a direct `worker::Date` dependency outside this module.
#[must_use]
pub(crate) fn now_ms() -> u64 {
    Date::now().as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_known_path_matches_exact_routes() {
        for known in [
            "/",
            "/health",
            "/state",
            "/audit",
            "/evaluate",
            "/tick",
            "/reset",
        ] {
            assert!(is_known_path(known), "{known} should be known");
        }
    }

    #[test]
    fn is_known_path_matches_state_market_prefix() {
        assert!(is_known_path("/state/m1"));
        assert!(is_known_path("/state/br-arg"));
        // The bare trailing slash also matches the prefix; the route layer
        // separately turns the empty market_id into a 400.
        assert!(is_known_path("/state/"));
    }

    #[test]
    fn is_known_path_rejects_unknown_and_lookalikes() {
        assert!(!is_known_path("/unknown"));
        assert!(
            !is_known_path("/stateextra"),
            "prefix guard requires the trailing slash"
        );
        assert!(!is_known_path(""));
    }

    #[test]
    fn state_market_id_extracts_nonempty_tail() {
        assert_eq!(state_market_id("/state/m1"), Some("m1"));
        assert_eq!(state_market_id("/state/br-arg"), Some("br-arg"));
        // Multi-segment tails are returned verbatim — no further splitting.
        assert_eq!(state_market_id("/state/a/b"), Some("a/b"));
    }

    #[test]
    fn state_market_id_rejects_empty_tail() {
        // Bare `/state/` → None (route layer maps this to a 400).
        assert_eq!(state_market_id("/state/"), None);
    }

    #[test]
    fn effective_limit_defaults_to_50() {
        assert_eq!(
            AuditQuery::default().effective_limit(),
            AuditQuery::DEFAULT_LIMIT
        );
        assert_eq!(AuditQuery::default().effective_limit(), 50);
    }

    #[test]
    fn effective_limit_passes_through_small_explicit_value() {
        let q = AuditQuery {
            limit: Some(10),
            market: None,
        };
        assert_eq!(q.effective_limit(), 10);
    }

    #[test]
    fn effective_limit_caps_at_ring_capacity() {
        let q = AuditQuery {
            limit: Some(100_000),
            market: None,
        };
        assert_eq!(q.effective_limit(), AUDIT_RING_CAPACITY);
    }

    #[test]
    fn effective_limit_allows_zero() {
        let q = AuditQuery {
            limit: Some(0),
            market: None,
        };
        assert_eq!(q.effective_limit(), 0);
    }

    // --- parse_tick_body ----------------------------------------------------
    //
    // The empty-body fallback is the fix for issue 002's "trivial bug": a
    // truly empty POST /tick body used to 500 because `req.json()` rejects
    // `JSON.parse("")`. The route now reads text first and maps empty →
    // `TickRequest::default()`, which `run_manual_tick` then treats as a
    // real TxLINE poll. The cases below lock that contract in.

    #[test]
    fn parse_tick_body_empty_string_yields_default() {
        let body = parse_tick_body("").unwrap();
        assert_eq!(body, TickRequest::default());
        assert!(body.packets.is_empty());
    }

    #[test]
    fn parse_tick_body_whitespace_only_yields_default() {
        // A body of pure whitespace (spaces, tabs, newlines) is treated the
        // same as truly empty — `curl -X POST /tick` with no `-d` flag sends
        // an empty Content-Length: 0 body, but some clients pad with
        // whitespace; both should fall through to the default poll.
        let body = parse_tick_body("   \n\t  ").unwrap();
        assert_eq!(body, TickRequest::default());
    }

    #[test]
    fn parse_tick_body_empty_json_object_yields_default() {
        // `{}` deserialises cleanly via `#[serde(default)]` on every field of
        // `TickRequest` — this is the originally-documented "empty body"
        // shape and continues to work.
        let body = parse_tick_body("{}").unwrap();
        assert_eq!(body, TickRequest::default());
    }

    #[test]
    fn parse_tick_body_array_of_packets_round_trips() {
        // A non-empty manual trigger payload carrying caller-supplied
        // packets. The pipeline bypasses Layer 1 and evaluates exactly these.
        let raw = r#"{"packets":[{"market_id":"m1","txodds_line":2.0,"onchain_line":2.1}]}"#;
        let body = parse_tick_body(raw).unwrap();
        assert_eq!(body.packets.len(), 1);
        assert_eq!(body.packets[0].market_id, "m1");
    }

    #[test]
    fn parse_tick_body_malformed_json_returns_descriptive_error() {
        // A non-empty but malformed body must surface as an error carrying
        // the serde message — not a generic 500 and not a silent default.
        let err = parse_tick_body("{not valid json").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("invalid /tick body"), "msg was: {msg}");
        assert!(msg.contains("TickRequest"), "msg was: {msg}");
    }
}
