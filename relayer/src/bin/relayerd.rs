//! `relayerd` — the Edge-Alpha Tracer off-chain relayer service binary.
//!
//! Responsibilities, in order:
//!
//! 1. Read non-secret config from the environment via [`relayer::RelayerConfig`].
//! 2. Install a `tracing_subscriber` filter so operator-controlled `RUST_LOG`
//!    governs verbosity from the first log line onward.
//! 3. Build the shared [`ServerState`] — this is where the keypair is loaded
//!    from `RELAYER_KEYPAIR` / `RELAYER_KEYPAIR_FILE`. A load failure does NOT
//!    abort the process: the relayer boots in liveness-only mode so the
//!    operator can hit `/healthz` and `/readyz` to diagnose, and the readiness
//!    probe keeps this instance out of the load balancer's rotation until the
//!    keypair is fixed.
//! 4. Bind an axum server to `RELAYER_BIND` and serve until interrupted.
//!
//! ## Signals
//! The server shuts down gracefully on `SIGINT` (Ctrl-C) and `SIGTERM` so a
//! container orchestrator's rolling restart drains in-flight `/intent`
//! requests rather than dropping them mid-submit.
//!
//! ## Exit codes
//! - `0` — clean shutdown after a signal.
//! - `1` — config or fatal startup error before the server bound.
//!
//! The binary is intentionally thin: all business logic lives in the library
//! crates; this file is wiring only.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use relayer::server::{build_router, build_state};
use relayer::RelayerConfig;
// Bring `Signer` into scope so `.pubkey()` resolves on the `Arc<Keypair>` that
// `build_state` returns (the Arc derefs to `Keypair`, and `pubkey` is a `Signer`
// trait method — auto-deref handles the rest once the trait is visible).
use solana_sdk::signer::Signer;
use tokio::signal;
use tracing::{error, info, warn};

#[tokio::main]
async fn main() -> ExitCode {
    // 1. Config first — every subsequent log line can reference real values.
    let cfg = match RelayerConfig::from_env() {
        Ok(c) => c,
        Err(err) => {
            // We have no subscriber yet; fall back to eprintln so the operator
            // sees the startup failure even if RUST_LOG is misconfigured.
            eprintln!("relayerd: config load failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    // 2. Install the tracing subscriber using the operator's filter (or the
    //    documented default). Doing this AFTER config load means a malformed
    //    RUST_LOG surfaces as a precise error rather than a silent fall-back.
    init_tracing(&cfg.log_filter);

    info!(
        target: "relayerd",
        bind = %cfg.bind,
        rpc_url = %cfg.rpc_url,
        "relayerd starting"
    );

    // 3. Build shared state. This loads the keypair from the environment; a
    //    failure is logged but does NOT abort — the readiness probe enforces
    //    that no traffic reaches `/intent` until the signer is healthy. The
    //    second tuple element is the `Arc<Keypair>` backing `ServerState`'s
    //    signer slot; we hold it only to log the pubkey here.
    let (state, keypair) = build_state(&cfg.rpc_url);
    match &keypair {
        Some(kp) => info!(
            target: "relayerd",
            pubkey = %kp.pubkey(),
            "signer loaded; relayer is ready to sign EXECUTE_HEDGE intents"
        ),
        None => warn!(
            target: "relayerd",
            "no signer loaded — booting in liveness-only mode (/readyz will return 503)"
        ),
    }

    // 4. Build the router and bind. axum's `serve` takes ownership of the
    //    listener; we construct it explicitly so a bind failure is a precise
    //    startup error rather than a panic inside the runtime.
    let router = build_router(state);
    let listener = match tokio::net::TcpListener::bind(cfg.bind).await {
        Ok(l) => l,
        Err(err) => {
            error!(
                target: "relayerd",
                error = %err,
                bind = %cfg.bind,
                "failed to bind HTTP listener"
            );
            return ExitCode::FAILURE;
        }
    };

    info!(
        target: "relayerd",
        bind = %cfg.bind,
        "HTTP intake listening (POST /intent, GET /healthz, GET /readyz)"
    );

    // 5. Serve until interrupted. `with_graceful_shutdown` drains in-flight
    //    requests on SIGINT / SIGTERM so a rolling restart never drops an
    //    `/intent` submission mid-broadcast.
    let serve = axum::serve(listener, router);
    if let Err(err) = serve.with_graceful_shutdown(shutdown_signal()).await {
        error!(target: "relayerd", error = %err, "HTTP server exited with an error");
        return ExitCode::FAILURE;
    }

    info!(target: "relayerd", "shutdown complete");
    ExitCode::SUCCESS
}

/// Install a `tracing_subscriber` fmt layer gated by the given filter directive.
///
/// Pulling this into a helper keeps `main` linear and gives the filter a single
/// application point. Errors here (a malformed directive) fall back to the
/// default filter so a typo in `RUST_LOG` never silences the relayer entirely.
fn init_tracing(filter_directive: &str) {
    let try_filter = filter_directive
        .parse::<tracing_subscriber::EnvFilter>()
        .ok()
        .unwrap_or_else(|| {
            // If the operator's directive is malformed, fall back rather than
            // silently disabling logging.
            tracing_subscriber::EnvFilter::try_new("relayer=info")
                .expect("static fallback filter is valid")
        });

    tracing_subscriber::fmt()
        .with_env_filter(try_filter)
        .with_target(true)
        .with_level(true)
        .init();
}

/// Resolve on `SIGINT` (Ctrl-C) or `SIGTERM`, whichever fires first.
///
/// Used as axum's graceful-shutdown future: when this resolves, axum stops
/// accepting new requests and waits for in-flight ones to complete before
/// returning from `serve`.
///
/// # Platform notes
/// On Unix (the production target), `SIGTERM` is the signal a container
/// orchestrator sends during a rolling restart. On non-Unix, only Ctrl-C is
/// wired (the `signal::unix` module is Unix-only); this scaffold's deploy
/// target is Linux containers, so that is acceptable.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = signal::ctrl_c().await {
            warn!(
                target: "relayerd",
                error = %err,
                "failed to install ctrl-c handler"
            );
            // Fall through to the SIGTERM branch below — one signal path is
            // enough to shut down, and the orchestrator will SIGTERM next.
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                warn!(
                    target: "relayerd",
                    error = %err,
                    "failed to install SIGTERM handler"
                );
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!(target: "relayerd", "received SIGINT (Ctrl-C); shutting down"),
        _ = terminate => info!(target: "relayerd", "received SIGTERM; shutting down"),
    }
}
