//! Config-driven runtime wiring for the edge worker.
//!
//! Per the architecture rules: server URLs and risk knobs are loaded from the
//! Worker environment (vars + secrets), never hard-coded and never passed as
//! per-call parameters. [`EdgeConfig::from_env`] is the single place that knows
//! how to turn the `wrangler.jsonc` bindings into the typed configuration the
//! pipeline consumes.

use katgpt_core::{RiskParams, RiskPersona};
use worker::{Env, Error, Result};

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
    /// Layer 1 — bearer token for the TxLINE feed (`None` ⇒ unauthenticated).
    pub txline_token: Option<Secret>,
    /// Layer 3 — relayer / signer endpoint for `EXECUTE_HEDGE` intents
    /// (`None` ⇒ intents are recorded but not dispatched on-chain).
    pub solana_intent_broker_url: Option<Secret>,
    /// Layer 3 — target Solana program id the relayer hands the intent to.
    pub solana_program_id: String,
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

        let txline_token = optional_secret(env, "TXLINE_TOKEN")?;
        let solana_intent_broker_url = optional_secret(env, "SOLANA_INTENT_BROKER_URL")?;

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
            solana_intent_broker_url,
            solana_program_id,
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
}
