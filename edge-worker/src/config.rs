//! Config-driven runtime wiring for the edge worker.
//!
//! Per the architecture rules: server URLs and risk knobs are loaded from the
//! Worker environment (vars + secrets), never hard-coded and never passed as
//! per-call parameters. [`EdgeConfig::from_env`] is the single place that knows
//! how to turn the `wrangler.jsonc` bindings into the typed configuration the
//! pipeline consumes.

use katgpt_core::{RiskParams, RiskPersona};
use worker::{Env, Error, Result};

/// Where `EXECUTE_HEDGE` intents are signed + submitted (Plan 002 §2 D1).
///
/// - [`Relayer`](SignMode::Relayer) (default, production): the worker POSTs the
///   intent JSON to `SOLANA_INTENT_BROKER_URL`; the native relayer on Fly.io
///   signs + broadcasts and returns `{ signature, relayer_pubkey }`. The
///   existing `execution::send_to_broker` path, byte-untouched.
/// - [`Worker`](SignMode::Worker) (free-tier / dev / demo): the worker signs +
///   submits in-process via SubtleCrypto + `sendTransaction`, reading
///   `RELAYER_SEED` and `SOLANA_RPC_URL`. The native relayer is bypassed.
///
/// A Worker secret has no process boundary between the brain and the signer
/// (Plan 002 risk R5), so `Worker` is the devnet / demo mode, never the
/// mainnet default. The seam is a single `match` in
/// `execution::send_to_broker`; the relayer HTTP path stays byte-identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignMode {
    /// Sign + submit via the native relayer at `SOLANA_INTENT_BROKER_URL`
    /// (production default). Preserves today's behaviour when `SIGN_MODE` is
    /// unset.
    Relayer,
    /// Sign + submit in-worker via SubtleCrypto + JSON-RPC `sendTransaction`.
    /// Requires `RELAYER_SEED` + `SOLANA_RPC_URL` (Plan 002 §2 D8).
    Worker,
}

/// Typed view of every environment binding the worker reads.
///
/// `EdgeConfig` is the single source of truth consumed by the ingestion,
/// brain and execution layers. It is intentionally cheap to clone (it is built
/// once per request from [`Env`]) and `Debug`-safe: secrets are kept behind the
/// `Secret` newtype so they never leak into logs.
#[derive(Debug, Clone)]
pub struct EdgeConfig {
    /// Layer 1 — TxLINE SSE endpoint polled by the ingestion layer.
    pub txline_stream_url: String,
    /// Layer 1 — TxLINE Guest JWT used as the `Authorization: Bearer` header
    /// (`None` ⇒ unauthenticated). Time-limited; [`Self::txline_auth_url`]
    /// is used to renew it on `401` via `/auth/guest/start`.
    pub txline_token: Option<Secret>,
    /// Layer 1 — TxLINE API token activated via `/api/token/activate`, sent as
    /// the `X-Api-Token` header. Persistent across Guest JWT renewals.
    pub txline_api_token: Option<Secret>,
    /// Layer 1 — absolute URL of the `/auth/guest/start` endpoint on the
    /// same TxLINE host as [`Self::txline_stream_url`]. Derived once at
    /// config build time by [`derive_txline_auth_url`] so the ingestion
    /// layer can renew the Guest JWT without re-parsing the stream URL on
    /// every tick.
    pub txline_auth_url: String,
    /// Layer 1 — wall-clock budget (ms) for a single TxLINE SSE poll. Bounds
    /// both [`poll_txline`] and [`run_tick_streaming`] via an
    /// [`AbortController`](worker::AbortController) so a silent-but-open
    /// SSE connection (no events flowing outside live match windows) cannot
    /// wedge a request indefinitely. Default 25_000 ms — comfortably under
    /// the Workers cron wall-clock limit (30 s free / 5 min paid). Set to 0
    /// to disable the timeout (not recommended outside local debugging).
    pub txline_poll_timeout_ms: u32,
    /// Layer 3 — relayer / signer endpoint for `EXECUTE_HEDGE` intents
    /// (`None` ⇒ intents are recorded but not dispatched on-chain).
    pub solana_intent_broker_url: Option<Secret>,
    /// Layer 3 — target Solana program id the relayer hands the intent to.
    pub solana_program_id: String,
    /// Layer 3 — where `EXECUTE_HEDGE` intents are signed + submitted
    /// (Plan 002 §2 D1). [`SignMode::Relayer`] (default) routes through
    /// [`Self::solana_intent_broker_url`]; [`SignMode::Worker`] signs in-process
    /// and requires [`Self::relayer_seed`] + [`Self::solana_rpc_url`].
    pub sign_mode: SignMode,
    /// Layer 3 — Solana JSON-RPC endpoint (required when
    /// [`Self::sign_mode`] == [`SignMode::Worker`]). `None` ⇒ the worker path
    /// records the intent without dispatching (Plan 002 §2 D7 / risk R7).
    pub solana_rpc_url: Option<Secret>,
    /// Layer 3 — the 32-byte Ed25519 seed as hex (64 chars) the worker-resident
    /// signer signs with (Plan 002 §2 D8). `None` ⇒ worker path records only.
    /// Mainnet hazard: no process boundary between brain and signer (risk R5);
    /// keep the worker path on devnet / demo.
    pub relayer_seed: Option<Secret>,
    /// Brain Layer — risk persona (only used when `personality_composition`
    /// is enabled, which the worker always turns on).
    pub persona: RiskPersona,
    /// Brain Layer — runtime risk knobs.
    pub risk: RiskParams,
}

/// Opaque wrapper around a secret string so we can derive `Debug` without ever
/// printing the inner value.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl From<String> for Secret {
    #[inline]
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl EdgeConfig {
    /// Read every binding from the Worker environment, applying documented
    /// defaults for optional risk knobs so a minimal `wrangler.jsonc` still
    /// boots. Missing *required* bindings (TxLINE URL, Solana program id)
    /// surface as a [`worker::Error`].
    pub fn from_env(env: &Env) -> Result<Self> {
        let txline_stream_url = required_var(env, "TXLINE_STREAM_URL")?;
        let solana_program_id = required_var(env, "SOLANA_PROGRAM_ID")?;

        // Derive the matching `/auth/guest/start` URL from the stream URL so
        // the operator only configures the data endpoint; the auth host is
        // always the same TxLINE host (documented invariant of the API).
        let txline_auth_url = derive_txline_auth_url(&txline_stream_url);

        let txline_token = optional_secret(env, "TXLINE_TOKEN")?;
        let txline_api_token = optional_secret(env, "TXLINE_API_TOKEN")?;
        let solana_intent_broker_url = optional_secret(env, "SOLANA_INTENT_BROKER_URL")?;
        // Plan 002 §2 D1/D7/D8: the worker-resident signer bindings. All three
        // are optional at boot; the dispatch layer (execution::send_to_broker)
        // validates them per-tick when sign_mode == Worker, so a missing
        // RELAYER_SEED / SOLANA_RPC_URL degrades to record-only (risk R5) and
        // never fails the whole worker.
        let solana_rpc_url = optional_secret(env, "SOLANA_RPC_URL")?;
        let relayer_seed = optional_secret(env, "RELAYER_SEED")?;
        let sign_mode = parse_sign_mode(&optional_var(env, "SIGN_MODE")?)?;

        let txline_poll_timeout_ms = parse_u32(
            env,
            "TXLINE_POLL_TIMEOUT_MS",
            DEFAULT_TXLINE_POLL_TIMEOUT_MS,
        )?;

        let persona = parse_persona(&optional_var(env, "PERSONA")?)?;
        let risk = RiskParams {
            tau_min: parse_f64(env, "TAU_MIN", default_risk().tau_min)?,
            tau_max: parse_f64(env, "TAU_MAX", default_risk().tau_max)?,
            gate_floor: parse_f64(env, "GATE_FLOOR", default_risk().gate_floor)?,
            safety_margin: parse_f64(env, "SAFETY_MARGIN", default_risk().safety_margin)?,
            ema_alpha: parse_f64(env, "EMA_ALPHA", default_risk().ema_alpha)?,
            adapt_lr: parse_f64(env, "ADAPT_LR", default_risk().adapt_lr)?,
            max_hedge_size: parse_f64(env, "MAX_HEDGE_SIZE", default_risk().max_hedge_size)?,
        };

        Ok(Self {
            txline_stream_url,
            txline_token,
            txline_api_token,
            txline_auth_url,
            txline_poll_timeout_ms,
            solana_intent_broker_url,
            solana_program_id,
            sign_mode,
            solana_rpc_url,
            relayer_seed,
            persona,
            risk,
        })
    }
}

/// The fall-back [`RiskParams`]. We read the [`RiskParams::default`] once and
/// clone per config build rather than re-evaluating the `Default` impl on every
/// field, so a single env miss doesn't perturb the documented baseline.
fn default_risk() -> RiskParams {
    RiskParams::default()
}

/// Default wall-clock budget (ms) for a single TxLINE SSE poll. See
/// [`EdgeConfig::txline_poll_timeout_ms`].
pub(crate) const DEFAULT_TXLINE_POLL_TIMEOUT_MS: u32 = 25_000;

/// Derive the `/auth/guest/start` URL from a TxLINE data endpoint.
///
/// TxLINE serves both data and auth from the same host (documented invariant
/// of the access flow), so given a stream URL like
/// `https://txline-dev.txodds.com/api/odds/stream` we strip the path to the
/// origin and append `/auth/guest/start`. Used by [`EdgeConfig::from_env`] so
/// the operator never configures the auth URL separately and the ingestion
/// layer can renew an expired Guest JWT without a second binding.
///
/// Behaviour:
/// - Input with a path (`scheme://host[:port]/...`) → `scheme://host[:port]/auth/guest/start`
/// - Input with no path (`scheme://host[:port]`) → `scheme://host[:port]/auth/guest/start`
/// - Input without `://` falls back to appending `/auth/guest/start` after
///   trimming any trailing slash (defensive; `TXLINE_STREAM_URL` is required
///   and is always absolute in practice).
#[must_use]
pub(crate) fn derive_txline_auth_url(stream_url: &str) -> String {
    let Some(scheme_end) = stream_url.find("://") else {
        let base = stream_url.trim_end_matches('/');
        return format!("{base}/auth/guest/start");
    };
    // Search for the first `/` after the scheme separator — that marks the
    // start of the path. Everything before it is the origin
    // (`scheme://host[:port]`).
    let after_scheme = scheme_end + 3;
    let origin = match stream_url[after_scheme..].find('/') {
        Some(path_offset) => &stream_url[..after_scheme + path_offset],
        None => stream_url,
    };
    format!("{origin}/auth/guest/start")
}

fn required_var(env: &Env, name: &str) -> Result<String> {
    match env.var(name) {
        Ok(v) => Ok(v.to_string()),
        Err(_) => Err(Error::from(format!(
            "required binding `{name}` is not set; add it to wrangler.jsonc `vars` or `wrangler secret put {name}`"
        ))),
    }
}

fn optional_var(env: &Env, name: &str) -> Result<String> {
    Ok(env.var(name).map(|v| v.to_string()).unwrap_or_default())
}

fn optional_secret(env: &Env, name: &str) -> Result<Option<Secret>> {
    match env.secret(name) {
        Ok(s) => {
            let trimmed = s.to_string();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(Secret(trimmed)))
            }
        }
        Err(_) => Ok(None),
    }
}

fn parse_f64(env: &Env, name: &str, default: f64) -> Result<f64> {
    let raw = optional_var(env, name)?;
    if raw.is_empty() {
        return Ok(default);
    }
    raw.parse::<f64>()
        .map_err(|e| Error::from(format!("binding `{name}` must be a number ({e}): {raw}")))
}

/// Parse a non-negative [`u32`] binding, applying the supplied default when the
/// var is absent or empty. Negative values, non-numeric input, or values above
/// [`u32::MAX`] surface as a [`worker::Error`] so a typo in `wrangler.jsonc`
/// fails loudly at first request instead of silently degrading.
fn parse_u32(env: &Env, name: &str, default: u32) -> Result<u32> {
    let raw = optional_var(env, name)?;
    parse_u32_str(&raw, name, default)
}

/// Pure inner parser for [`parse_u32`], extracted so the wire-format handling
/// is unit-testable without the Workers runtime. Behaviour:
/// - empty input ⇒ `default`
/// - valid `u32` ⇒ the parsed value
/// - anything else ⇒ a [`worker::Error`] naming the binding at fault
fn parse_u32_str(raw: &str, name: &str, default: u32) -> Result<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    trimmed.parse::<u32>().map_err(|e| {
        Error::from(format!(
            "binding `{name}` must be a non-negative integer ({e}): {raw}"
        ))
    })
}

fn parse_persona(raw: &str) -> Result<RiskPersona> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "" | "BALANCED" => Ok(RiskPersona::Balanced),
        "AGGRESSIVE" => Ok(RiskPersona::Aggressive),
        "DEFENSIVE" => Ok(RiskPersona::Defensive),
        other => Err(Error::from(format!(
            "unknown PERSONA `{other}`; expected AGGRESSIVE | BALANCED | DEFENSIVE"
        ))),
    }
}

/// Parse the `SIGN_MODE` binding into a [`SignMode`] (Plan 002 §2 D1).
///
/// Mirrors [`parse_persona`] in shape but lowercases (the values read more
/// naturally lowercase): case-insensitive, blank defaults to the
/// production-safe [`SignMode::Relayer`] (today's behaviour, preserved byte-
/// for-byte). An unknown value fails loudly at first request so a typo never
/// silently disables the worker path — or worse, silently routes mainnet
/// traffic through it.
fn parse_sign_mode(raw: &str) -> Result<SignMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "relayer" => Ok(SignMode::Relayer),
        "worker" => Ok(SignMode::Worker),
        other => Err(Error::from(format!(
            "unknown SIGN_MODE `{other}`; expected RELAYER | WORKER"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_does_not_leak() {
        let s = Secret::from("super-secret-token".to_string());
        let dbg = format!("{s:?}");
        assert!(dbg.contains("***"));
        assert!(!dbg.contains("super-secret-token"));
    }

    #[test]
    fn persona_parser_handles_case_and_blank() {
        assert_eq!(parse_persona("").unwrap(), RiskPersona::Balanced);
        assert_eq!(
            parse_persona("  aggressive ").unwrap(),
            RiskPersona::Aggressive
        );
        assert_eq!(parse_persona("Defensive").unwrap(), RiskPersona::Defensive);
        assert!(parse_persona("rouge").is_err());
    }

    #[test]
    fn sign_mode_parser_defaults_to_relayer_and_is_case_insensitive() {
        // Blank / whitespace ⇒ Relayer (the production default; preserves
        // today's behaviour when SIGN_MODE is unset — risk R2).
        assert_eq!(parse_sign_mode("").unwrap(), SignMode::Relayer);
        assert_eq!(parse_sign_mode("   ").unwrap(), SignMode::Relayer);
        // Explicit, case-insensitive both ways.
        assert_eq!(parse_sign_mode("relayer").unwrap(), SignMode::Relayer);
        assert_eq!(parse_sign_mode("RELAYER").unwrap(), SignMode::Relayer);
        assert_eq!(parse_sign_mode("worker").unwrap(), SignMode::Worker);
        assert_eq!(parse_sign_mode("WORKER").unwrap(), SignMode::Worker);
        assert_eq!(parse_sign_mode("  Worker ").unwrap(), SignMode::Worker);
        // Unknown value fails loudly — never silently switch the signing mode.
        let err = parse_sign_mode("wroker").unwrap_err();
        assert!(format!("{err}").contains("SIGN_MODE"));
    }

    #[test]
    fn u32_parser_returns_default_for_empty_or_blank() {
        assert_eq!(parse_u32_str("", "X", 25_000).unwrap(), 25_000);
        assert_eq!(parse_u32_str("   ", "X", 25_000).unwrap(), 25_000);
    }

    #[test]
    fn u32_parser_accepts_valid_non_negative_integer() {
        assert_eq!(parse_u32_str("0", "X", 25_000).unwrap(), 0);
        assert_eq!(parse_u32_str("30000", "X", 25_000).unwrap(), 30_000);
        assert_eq!(parse_u32_str("  42 ", "X", 25_000).unwrap(), 42);
    }

    #[test]
    fn u32_parser_rejects_negative_float_and_overflow() {
        // Negative, float, and >u32::MAX all surface as errors carrying the
        // binding name so a typo in wrangler.jsonc is obvious at first boot.
        assert!(parse_u32_str("-1", "TIMEOUT_MS", 25_000).is_err());
        assert!(parse_u32_str("1.5", "TIMEOUT_MS", 25_000).is_err());
        assert!(parse_u32_str("5000000000", "TIMEOUT_MS", 25_000).is_err());
        // Sanity: the error message includes the binding name.
        let err = parse_u32_str("garbage", "TIMEOUT_MS", 25_000).unwrap_err();
        assert!(format!("{err}").contains("TIMEOUT_MS"));
    }

    #[test]
    fn derive_auth_url_strips_path_under_api() {
        // Devnet odds stream (the canonical hackathon configuration).
        assert_eq!(
            derive_txline_auth_url("https://txline-dev.txodds.com/api/odds/stream"),
            "https://txline-dev.txodds.com/auth/guest/start"
        );
    }

    #[test]
    fn derive_auth_url_handles_origin_only() {
        // No path component — origin is the entire string.
        assert_eq!(
            derive_txline_auth_url("https://txline.txodds.com"),
            "https://txline.txodds.com/auth/guest/start"
        );
    }

    #[test]
    fn derive_auth_url_preserves_port() {
        assert_eq!(
            derive_txline_auth_url("http://localhost:8787/api/odds/stream"),
            "http://localhost:8787/auth/guest/start"
        );
    }

    #[test]
    fn derive_auth_url_falls_back_for_no_scheme() {
        // Defensive path: a non-absolute stream URL still produces something
        // downstream code can call without panicking.
        assert_eq!(
            derive_txline_auth_url("local-api/"),
            "local-api/auth/guest/start"
        );
    }
}
