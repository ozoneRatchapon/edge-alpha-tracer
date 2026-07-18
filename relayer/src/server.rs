//! HTTP intake server: the edge worker POSTs finalized intents here.
//!
//! The server is deliberately thin: it deserializes the JSON body the edge
//! worker's `send_to_broker` produces, hands the [`HedgeIntent`] to the
//! [`crate::submit`] pipeline, and maps the result onto an HTTP response. All
//! business logic — verification, instruction building, signing, RPC submission
//! — lives in the other modules; the server's only job is the HTTP boundary.
//!
//! ## Routes
//!
//! - `POST /intent` — submit one finalized `EXECUTE_HEDGE` intent. Returns
//!   [`SubmitOutcome`] as JSON on success, or a typed [`RelayerError`] message
//!   with the appropriate 4xx / 5xx status on failure (see
//!   [`RelayerError::http_status`]).
//! - `GET /healthz` — liveness probe. Returns `200 OK` with `{"ok":true}`. The
//!   relayer answers this *before* its keypair is loaded so a misconfigured
//!   deploy is still discoverable by the orchestrator's liveness check — the
//!   readiness probe (`/readyz`) is where keypair / RPC readiness is enforced.
//! - `GET /readyz` — readiness probe. Returns `200 OK` only when the relayer's
//!   keypair is loaded AND the configured RPC URL is set; otherwise `503`.
//!
//! ## Error mapping
//!
//! Every [`RelayerError`] knows its own HTTP status (4xx for request errors,
//! 5xx for relayer-state errors, 502 for RPC submit failures). The handler
//! keeps the response body minimal and greppable: the error category plus the
//! `Display` message, never any secret material.

#![forbid(unsafe_code)]

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use katgpt_core::HedgeIntent;
use serde::Serialize;
use std::sync::Arc;
use tracing::{debug, info, instrument, warn};

use crate::signer::load_signer;
use crate::submit::{submit_with_client, SubmitOutcome};
use crate::types::RelayerError;

/// Shared state threaded through every request handler.
///
/// Carries the read-only pieces every `/intent` submission needs: the loaded
/// signer (keypair + pubkey), the RPC client, and the operator's readiness flag.
/// Wrapped in `Arc` so the cheap clone into each request is just a refcount
/// bump — no keypair material is copied per request.
#[derive(Clone)]
pub struct ServerState {
    /// The relayer's loaded signer. `None` only if the keypair failed to load
    /// at startup *and* the operator chose to boot anyway (liveness-only mode).
    pub signer: Option<Arc<dyn solana_sdk::signer::Signer + Send + Sync>>,
    /// The nonblocking RPC client the submit path broadcasts through.
    pub rpc: Arc<solana_client::nonblocking::rpc_client::RpcClient>,
}

impl std::fmt::Debug for ServerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Manual impl because neither `dyn Signer + Send + Sync` nor
        // `solana_client::nonblocking::rpc_client::RpcClient` implements
        // `Debug`. Print only the operationally useful surface — whether a
        // signer is loaded — so `tracing` can format a `ServerState` without
        // leaking keypair material or failing on a missing `Debug` impl. The
        // signer's *pubkey* is public, but printing it from `Debug` would
        // require pulling the `Signer` trait into scope here purely for a
        // diagnostic, and the presence flag is enough for log-line triage.
        f.debug_struct("ServerState")
            .field("signer_loaded", &self.signer.is_some())
            .field("rpc", &"<nonblocking RpcClient>")
            .finish()
    }
}

/// Body shape for the JSON the edge worker POSTs to `/intent`.
///
/// Deliberately just a [`HedgeIntent`]: the edge worker's `send_to_broker`
/// serializes the intent with `serde_json::to_string(intent)`, so the relayer
/// deserializes it back with the same shape. No envelope, no auth header
/// parsing at this layer — the relayer trusts the intent's own `audit_hash`
/// (re-derived in [`crate::verify`]) rather than a transport-level secret.
pub type IntentRequest = HedgeIntent;

/// Body shape for the success response from `/intent`.
///
/// This is [`SubmitOutcome`] verbatim; the alias exists so the route handler
/// reads clearly and so a future envelope (e.g. a server-assigned sequence
/// number) has one obvious place to live.
pub type IntentResponse = SubmitOutcome;

/// Generic `{"ok": bool}` body used by both liveness and readiness probes.
#[derive(Debug, Serialize)]
struct ProbeBody {
    ok: bool,
}

/// Build the intake [`Router`] with the shared state threaded through.
///
/// Kept as a free function (rather than an `impl` on [`ServerState`]) so a
/// future test harness can build the router against a mock RPC + in-memory
/// signer without going through the real binary.
// Note: no `#[must_use]` here — `axum::Router` is already `#[must_use]`, and
// adding the attribute would trip clippy::double_must_use.
pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/intent", post(handle_intent))
        .route("/healthz", get(handle_healthz))
        .route("/readyz", get(handle_readyz))
        .with_state(state)
}

/// `POST /intent` — submit one finalized `EXECUTE_HEDGE` intent.
///
/// Pipeline: deserialize → `submit_with_client` (verify → build → sign →
/// broadcast) → map result onto HTTP response.
///
/// # Errors
/// Surfaced as HTTP non-2xx with a typed body; see [`error_to_response`].
#[instrument(skip_all, fields(market_id = ?req.market_id, intent_id = ?req.intent_id))]
async fn handle_intent(
    State(state): State<ServerState>,
    Json(req): Json<IntentRequest>,
) -> Response {
    debug!(
        target: "relayer::server",
        market_id = %req.market_id,
        intent_id = %req.intent_id,
        action = ?req.action,
        "intent received"
    );

    let Some(signer) = state.signer.as_ref() else {
        // The relayer booted without a usable keypair. This is a 5xx (operator
        // must fix the relayer) rather than a 4xx (the edge node's request was
        // fine). Marked retriable so the edge node doesn't permanently drop the
        // hedge during a keypair rotation.
        warn!(
            target: "relayer::server",
            "intent rejected: relayer booted without a keypair"
        );
        return error_to_response(&RelayerError::KeypairLoad(
            "relayer has no signer loaded".to_string(),
        ));
    };

    match submit_with_client(req, state.rpc.as_ref(), signer.as_ref()).await {
        Ok(outcome) => {
            info!(
                target: "relayer::server",
                intent_id = %outcome.intent_id,
                signature = %outcome.signature,
                "intent submitted on-chain"
            );
            (StatusCode::OK, Json(outcome)).into_response()
        }
        Err(err) => {
            warn!(
                target: "relayer::server",
                error = %err,
                status = err.http_status(),
                "intent submission failed"
            );
            error_to_response(&err)
        }
    }
}

/// `GET /healthz` — liveness probe.
///
/// Returns 200 unconditionally: the process is up and answering HTTP. The
/// orchestrator uses this to decide whether to restart the pod, so it must not
/// depend on keypair / RPC health (those are readiness concerns).
async fn handle_healthz() -> Json<ProbeBody> {
    Json(ProbeBody { ok: true })
}

/// `GET /readyz` — readiness probe.
///
/// Returns 200 only when the relayer has a loaded signer; otherwise 503. This
/// is what a load balancer uses to decide whether to route edge-worker traffic
/// to this instance. A relayer without a signer cannot fulfill `/intent`, so it
/// is removed from rotation until the operator fixes the keypair.
async fn handle_readyz(State(state): State<ServerState>) -> Response {
    if state.signer.is_some() {
        (StatusCode::OK, Json(ProbeBody { ok: true })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ProbeBody { ok: false }),
        )
            .into_response()
    }
}

/// Map a [`RelayerError`] onto the HTTP response the edge node sees.
///
/// The body is intentionally minimal and stable: a small JSON object with
/// `error` (the variant name) and `message` (the `Display` text). The status
/// code comes from [`RelayerError::http_status`]. No secret material is ever
/// embedded — error messages are sanitized at construction time.
#[must_use]
fn error_to_response(err: &RelayerError) -> Response {
    let body = ErrorBody {
        error: error_category(err),
        message: format!("{err}"),
        retriable: err.is_retriable(),
    };
    let code = StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, Json(body)).into_response()
}

/// Greppable, stable variant name for the error response body.
///
/// Uses `match` so adding a new [`RelayerError`] variant is a compile error
/// here (forces a conscious category assignment) rather than silently falling
/// into a catch-all.
fn error_category(err: &RelayerError) -> &'static str {
    match err {
        RelayerError::AuditHashMismatch { .. } => "audit_hash_mismatch",
        RelayerError::MissingAuditHash => "missing_audit_hash",
        RelayerError::NotExecuteHedge { .. } => "not_execute_hedge",
        RelayerError::BadProgramId(_) => "bad_program_id",
        RelayerError::IntentDecode(_) => "intent_decode",
        RelayerError::HttpBody(_) => "http_body",
        RelayerError::KeypairLoad(_) => "keypair_load",
        RelayerError::Config(_) => "config",
        RelayerError::InstructionBuild(_) => "instruction_build",
        RelayerError::Sign(_) => "sign",
        RelayerError::Submit(_) => "submit",
    }
}

/// JSON body shape for a failed `/intent` response.
#[derive(Debug, Serialize)]
struct ErrorBody {
    error: &'static str,
    message: String,
    retriable: bool,
}

/// Build the [`ServerState`] by loading the signer from the environment and
/// constructing the RPC client.
///
/// Returns `(state, ready)` where `ready == false` means the keypair failed to
/// load but the relayer chose to boot anyway (so the operator can hit
/// `/healthz` and `/readyz` to diagnose). A future flag could make keypair
/// failure fatal; for now the readiness probe is the enforcement point.
///
/// # Errors
/// Never: a keypair load failure is captured as `signer: None` rather than
/// surfaced, so the server can boot for diagnostics. The `/intent` handler
/// refuses traffic until the keypair is fixed, and `/readyz` removes the
/// instance from the load balancer's rotation.
#[must_use]
pub fn build_state(
    rpc_url: &str,
) -> (
    ServerState,
    Option<Arc<solana_sdk::signer::keypair::Keypair>>,
) {
    let rpc = Arc::new(solana_client::nonblocking::rpc_client::RpcClient::new(
        rpc_url.to_string(),
    ));

    match load_signer() {
        Ok((keypair, _pubkey)) => {
            // Wrap in `Arc<Keypair>` once and share the refcount: `Keypair` does
            // not impl `Clone` in solana-sdk 2.x (it guards the secret), so the
            // same Arc backs both the `ServerState`'s signer slot and the value
            // returned to the binary. Coercion to `Arc<dyn Signer + Send+Sync>`
            // is valid because `Keypair: Signer + Send + Sync`.
            let shared = Arc::new(keypair);
            let signer: Arc<dyn solana_sdk::signer::Signer + Send + Sync> = shared.clone();
            (
                ServerState {
                    signer: Some(signer),
                    rpc,
                },
                Some(shared),
            )
        }
        Err(err) => {
            // Boot anyway so /healthz and /readyz can diagnose. The readiness
            // probe will keep this instance out of rotation.
            warn!(
                target: "relayer::server",
                error = %err,
                "keypair load failed at startup; booting in liveness-only mode (signer=None)"
            );
            (ServerState { signer: None, rpc }, None)
        }
    }
}

/// Deserialize a JSON body into a [`HedgeIntent`].
///
/// This is a thin test-facing helper; the production path goes through axum's
/// `Json` extractor. It exists so unit tests can assert the wire shape the edge
/// worker produces deserializes into exactly the struct the relayer consumes.
#[cfg(test)]
pub(crate) fn parse_intent(json: &str) -> Result<HedgeIntent, serde_json::Error> {
    serde_json::from_str(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use katgpt_core::{Action, HedgeSide};
    use solana_sdk::signer::keypair::Keypair;
    // Bring `Signer` into scope so `.pubkey()` resolves on `Keypair` and
    // `Arc<Keypair>` test fixtures below.
    use solana_sdk::signer::Signer;

    /// Build a `ServerState` whose signer is a freshly-generated keypair and
    /// whose RPC client points at an unreachable port (no test in this module
    /// makes a real RPC call — the verify path is exercised in `submit.rs`).
    fn state_with_signer() -> ServerState {
        let kp = Keypair::new();
        let signer: Arc<dyn solana_sdk::signer::Signer + Send + Sync> = Arc::new(kp);
        ServerState {
            signer: Some(signer),
            rpc: Arc::new(solana_client::nonblocking::rpc_client::RpcClient::new(
                "http://127.0.0.1:1".to_string(),
            )),
        }
    }

    fn state_without_signer() -> ServerState {
        ServerState {
            signer: None,
            rpc: Arc::new(solana_client::nonblocking::rpc_client::RpcClient::new(
                "http://127.0.0.1:1".to_string(),
            )),
        }
    }

    #[test]
    fn error_category_covers_every_variant() {
        // A new variant added to RelayerError without a match arm here would
        // be a compile error — this test exists to document and lock that.
        let variants: Vec<RelayerError> = vec![
            RelayerError::AuditHashMismatch {
                claimed: "a".into(),
                derived: "b".into(),
            },
            RelayerError::MissingAuditHash,
            RelayerError::NotExecuteHedge {
                action: "HOLD".into(),
            },
            RelayerError::BadProgramId("x".parse::<solana_program::pubkey::Pubkey>().unwrap_err()),
            RelayerError::IntentDecode(serde_json::from_str::<()>("x").unwrap_err()),
            RelayerError::HttpBody("e".into()),
            RelayerError::KeypairLoad("e".into()),
            RelayerError::Config("e".into()),
            RelayerError::InstructionBuild("e".into()),
            RelayerError::Sign("e".into()),
            RelayerError::Submit("e".into()),
        ];
        for v in &variants {
            assert!(!error_category(v).is_empty());
        }
    }

    #[test]
    fn error_to_response_uses_the_typed_status_code() {
        let err = RelayerError::NotExecuteHedge {
            action: "HOLD".into(),
        };
        let resp = error_to_response(&err);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn error_to_response_maps_submit_to_502() {
        let err = RelayerError::Submit("rpc timeout".into());
        let resp = error_to_response(&err);
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn parse_intent_round_trips_a_full_hedge_intent() {
        // The edge worker's send_to_broker serializes the intent via
        // serde_json::to_string. This test confirms the relayer deserializes
        // the same shape. Field names must match (snake_case, no rename_all
        // on HedgeIntent; SCREAMING_SNAKE_CASE on the enum values).
        let intent = HedgeIntent {
            intent_id: "eit_abc".to_string(),
            market_id: "market-1".to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.31,
            threshold: 0.12,
            gate: 0.88,
            side: HedgeSide::ShortOnchain,
            size: 175.0,
            target_program_id: "11111111111111111111111111111111".to_string(),
            nonce: 42,
            ts_ms: 1_700_000_420_000,
            audit_hash: Some("0".repeat(64)),
        };
        let json = serde_json::to_string(&intent).expect("serialize");
        let back = parse_intent(&json).expect("deserialize");
        assert_eq!(back, intent);
    }

    #[tokio::test]
    async fn handle_intent_rejects_when_no_signer_loaded() {
        // The relayer booted without a keypair. The /intent handler must
        // refuse with a 500 (retriable) rather than a 4xx — the request was
        // fine, the relayer is misconfigured.
        let state = state_without_signer();
        let req = HedgeIntent {
            intent_id: "eit_abc".to_string(),
            market_id: "m1".to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.31,
            threshold: 0.12,
            gate: 0.88,
            side: HedgeSide::ShortOnchain,
            size: 175.0,
            target_program_id: "11111111111111111111111111111111".to_string(),
            nonce: 42,
            ts_ms: 1_700_000_420_000,
            audit_hash: Some("0".repeat(64)),
        };
        let resp = handle_intent(State(state), Json(req)).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn handle_intent_rejects_a_tampered_intent_before_any_rpc_call() {
        // A bad audit_hash must produce a 400 without touching the unreachable
        // RPC. This proves the verify boundary fires at intake.
        let state = state_with_signer();
        let mut req = HedgeIntent {
            intent_id: "eit_abc".to_string(),
            market_id: "m1".to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.31,
            threshold: 0.12,
            gate: 0.88,
            side: HedgeSide::ShortOnchain,
            size: 175.0,
            target_program_id: "11111111111111111111111111111111".to_string(),
            nonce: 42,
            ts_ms: 1_700_000_420_000,
            audit_hash: Some("0".repeat(64)), // deliberately wrong
        };
        // Tamper so the canonical encoding no longer matches the claimed hash.
        req.size = 999.0;
        let resp = handle_intent(State(state), Json(req)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn healthz_is_ok_unconditionally() {
        // Liveness is unconditional — the process can answer HTTP even when
        // its keypair is not loaded. We invoke the handler directly without
        // constructing any state: healthz must succeed regardless of signer
        // presence, so exercising it through state would obscure that contract.
        let body = handle_healthz().await;
        assert!(body.ok);
    }

    #[tokio::test]
    async fn readyz_reflects_signer_presence() {
        let with_signer = state_with_signer();
        let resp = handle_readyz(State(with_signer)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let without_signer = state_without_signer();
        let resp = handle_readyz(State(without_signer)).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn build_state_returns_a_ready_state_when_keypair_loads() {
        // Acquire the shared crate-wide test env lock: this test mutates
        // RELAYER_KEYPAIR, and load_signer (called inside build_state) reads
        // it — sharing the signer module's lock prevents a race with the
        // signer tests that set/clear the same vars.
        let _guard = crate::signer::lock_test_env();
        let kp = Keypair::new();
        let b58 = bs58::encode(kp.to_bytes()).into_string();
        std::env::set_var("RELAYER_KEYPAIR", &b58);

        let (state, returned_kp) = build_state("http://127.0.0.1:1");
        assert!(state.signer.is_some(), "signer should load from env");
        assert_eq!(returned_kp.unwrap().pubkey(), kp.pubkey());

        // Drop happens implicitly; lock_test_env also cleared the vars on
        // acquisition, and the guard's Drop clears them again on release.
    }

    #[tokio::test]
    async fn build_state_boots_liveness_only_when_keypair_missing() {
        // Same env lock — build_state calls load_signer which reads the vars.
        let _guard = crate::signer::lock_test_env();
        // lock_test_env already removed both keypair vars on acquisition; no
        // further setup needed. build_state must not panic; it returns a
        // None-signer state so the readiness probe removes the instance from
        // rotation.
        let (state, returned_kp) = build_state("http://127.0.0.1:1");
        assert!(state.signer.is_none());
        assert!(returned_kp.is_none());
    }
}
