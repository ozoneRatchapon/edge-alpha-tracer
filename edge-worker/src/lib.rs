//! # Edge-Alpha Tracer — Cloudflare Worker entry point.
//!
//! This file is intentionally index-only: module declarations plus the two
//! Workers event handlers (`fetch`, `scheduled`). All business logic lives in
//! the layered modules; this crate root just routes HTTP onto the pipeline and
//! wires the cron-driven backstop poll.
//!
//! ## Routes
//!
//! | Method | Path       | Layer exercise                                  |
//! |--------|------------|-------------------------------------------------|
//! | GET    | `/health`  | Liveness probe (no pipeline work).              |
//! | GET    | `/`        | Build/version info.                             |
//! | GET    | `/state`   | Read-only view of the in-isolate memory cache.  |
//! | POST   | `/evaluate`| **Push path** — one packet → Brain → Execution. |
//! | POST   | `/tick`    | Manual trigger (optional inline packets).       |
//! | POST   | `/reset`   | Admin: wipe the in-memory cache.                |
//!
//! The `#[event(scheduled)]` handler drives the asynchronous-poll backstop via
//! [`pipeline::run_tick`]; the sub-second latency advantage comes from the
//! synchronous `POST /evaluate` push path via [`pipeline::run_single`].

#![forbid(unsafe_code)]
// This crate compiles to a wasm payload consumed only by the workers-rs JS shim;
// it has no downstream Rust consumer. Several `pub` helpers on the layer modules
// (`evaluate_packet`, `IngestionBatch::{is_empty,total}`, `TickReport::merged`,
// the `MemoryCache` inspection methods, …) are operator-facing / integration-test
// API that are exercised by the `tests/` suite and reserved for future HTTP
// routes rather than by in-crate callers. They are intentionally retained, so we
// silence the otherwise-noisy dead-code lint instead of deleting real API.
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
mod pipeline;
mod state;
mod types;

use serde::Serialize;
use worker::{
    console_error, console_log, Context, Date, Env, Method, Request, Response, Result,
    ScheduleContext, ScheduledEvent,
};

use brain::{decision_to_response, request_to_packet};
use config::EdgeConfig;
use pipeline::{run_manual_tick, run_single, run_tick};
use state::{reset_cache, snapshot_state};
use types::{Envelope, EvaluateRequest, TickRequest};

/// Edge-Alpha Tracer crate name, surfaced by the `GET /` info endpoint.
const CRATE_NAME: &str = env!("CARGO_PKG_NAME");
/// Edge-Alpha Tracer crate version, surfaced by the `GET /` info endpoint.
const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Known-route set, used to distinguish 404 (unknown path) from 405 (known path,
/// wrong method) in the catch-all arm.
const KNOWN_PATHS: &[&str] = &["/", "/health", "/state", "/evaluate", "/tick", "/reset"];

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

    match run_tick(&env, &cfg).await {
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
        "/health" if method == Method::Get => Response::ok("ok"),

        "/" if method == Method::Get => envelope_ok(info_payload(), ts),

        "/state" if method == Method::Get => {
            // Read-only: no config needed, no pipeline work, no mutation.
            let view = snapshot_state();
            envelope_ok(view, ts)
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
            // Manual trigger. An empty body falls through to a real TxLINE poll
            // (useful for operator-driven backstop runs outside the cron).
            let body: TickRequest = req.json().await?;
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

        _ => {
            // Distinguish "I don't know this path" (404) from "wrong verb"
            // (405) so clients can tell a typo from a protocol mismatch.
            let known = KNOWN_PATHS.contains(&path.as_str());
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

/// `GET /` info payload — crate identity only, no runtime secrets.
fn info_payload() -> serde_json::Value {
    serde_json::json!({
        "name": CRATE_NAME,
        "version": CRATE_VERSION,
        "kind": "edge-alpha-tracer",
        "endpoints": KNOWN_PATHS,
    })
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
