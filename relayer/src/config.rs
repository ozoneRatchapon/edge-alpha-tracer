//! Config-driven runtime wiring for the relayer service.
//!
//! Per the project's architecture rules: server URLs, the RPC endpoint, and
//! HTTP bind addresses are loaded from the environment, never hard-coded and
//! never passed as per-call parameters. [`RelayerConfig::from_env`] is the
//! single place that reads the operator's bindings into the typed config the
//! relayer consumes.
//!
//! ## Source variables
//!
//! | Variable           | Required | Purpose                                            |
//! |--------------------|----------|----------------------------------------------------|
//! | `RELAYER_RPC_URL`  | yes      | Solana JSON-RPC endpoint the submitter broadcasts to. |
//! | `RELAYER_BIND`     | no       | `host:port` the HTTP intake binds to (default `0.0.0.0:8788`). |
//! | `RELAYER_KEYPAIR`  | one-of   | base58 full 64-byte keypair (see [`crate::signer`]). |
//! | `RELAYER_KEYPAIR_FILE` | one-of | path to a Solana CLI `id.json` keypair file. |
//! | `RUST_LOG`         | no       | `tracing_subscriber` filter (default `relayer=info`). |
//!
//! The keypair is NOT read here — it is loaded lazily by [`crate::signer`] so
//! that a config read never accidentally surfaces secret bytes into logs. The
//! config carries only the non-secret bindings.

#![forbid(unsafe_code)]

use std::env;
use std::net::SocketAddr;

use crate::types::{RelayerError, RelayerResult};

/// Default HTTP bind address for the intake server. `0.0.0.0` so a container
/// orchestrator's port-mapping is the only networking decision the operator
/// makes; override with `RELAYER_BIND` to restrict to loopback.
const DEFAULT_BIND: &str = "0.0.0.0:8788";

/// Default `RUST_LOG` filter if the operator has not set one. Keeps the relayer
/// quiet by default — only its own crate's `info`-level spans surface.
const DEFAULT_RUST_LOG: &str = "relayer=info";

/// Environment variable holding the Solana JSON-RPC URL.
pub const ENV_RPC_URL: &str = "RELAYER_RPC_URL";

/// Environment variable holding the HTTP bind address.
pub const ENV_BIND: &str = "RELAYER_BIND";

/// Typed view of every non-secret environment binding the relayer reads.
///
/// Cheap to clone (two small strings + a parsed socket address); built once at
/// startup from [`Self::from_env`] and threaded through the service. The
/// keypair is deliberately NOT part of this struct — see the module docs.
#[derive(Debug, Clone)]
pub struct RelayerConfig {
    /// Solana JSON-RPC URL the submitter broadcasts signed transactions to.
    pub rpc_url: String,
    /// `host:port` the HTTP intake server binds to.
    pub bind: SocketAddr,
    /// `tracing_subscriber` filter directive (e.g. `relayer=debug`).
    pub log_filter: String,
}

impl RelayerConfig {
    /// Read every non-secret binding from the environment.
    ///
    /// Missing required bindings (`RELAYER_RPC_URL`) surface as a typed
    /// [`RelayerError::Config`]. Optional bindings fall back to documented
    /// defaults so a minimal dev deploy boots without extra configuration.
    ///
    /// # Errors
    /// Only [`RelayerError::Config`]; no I/O and no secrets are touched.
    pub fn from_env() -> RelayerResult<Self> {
        let rpc_url = required_env(ENV_RPC_URL)?;
        let bind = parse_bind(&optional_env(ENV_BIND, DEFAULT_BIND))?;
        let log_filter = optional_env("RUST_LOG", DEFAULT_RUST_LOG);
        Ok(Self {
            rpc_url,
            bind,
            log_filter,
        })
    }
}

/// Read a required environment variable or fail with a typed config error.
///
/// Whitespace-only values are treated as missing so a misconfigured shell
/// (e.g. `RELAYER_RPC_URL=` with nothing after) produces the same actionable
/// error as a fully unset variable.
fn required_env(name: &str) -> RelayerResult<String> {
    match env::var(name) {
        Ok(v) if !v.trim().is_empty() => Ok(v.trim().to_string()),
        _ => Err(RelayerError::Config(format!(
            "required binding `{name}` is not set; set it to the Solana JSON-RPC URL"
        ))),
    }
}

/// Read an optional environment variable with a fallback default.
fn optional_env(name: &str, default: &str) -> String {
    match env::var(name) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => default.to_string(),
    }
}

/// Parse a `host:port` string into a [`SocketAddr`].
///
/// Lifted out of [`RelayerConfig::from_env`] so a malformed bind surfaces a
/// precise, single-cause error rather than a generic io error downstream.
fn parse_bind(raw: &str) -> RelayerResult<SocketAddr> {
    raw.parse::<SocketAddr>().map_err(|e| {
        RelayerError::Config(format!(
            "`{ENV_BIND}={raw}` is not a valid `host:port` socket address: {e}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env-var mutation is process-global; serialize the env-touching tests.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// RAII guard: hold the env lock and clear the config vars on entry + drop.
    struct EnvGuard {
        _guard: std::sync::MutexGuard<'static, ()>,
    }
    impl EnvGuard {
        fn lock() -> Self {
            let guard = ENV_LOCK.lock().expect("env lock poisoned");
            env::remove_var(ENV_RPC_URL);
            env::remove_var(ENV_BIND);
            env::remove_var("RUST_LOG");
            Self { _guard: guard }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            env::remove_var(ENV_RPC_URL);
            env::remove_var(ENV_BIND);
            env::remove_var("RUST_LOG");
        }
    }

    #[test]
    fn missing_rpc_url_is_a_typed_config_error() {
        let _g = EnvGuard::lock();
        let err = RelayerConfig::from_env().expect_err("missing RPC url");
        assert!(matches!(err, RelayerError::Config(_)));
        let msg = format!("{err}");
        assert!(msg.contains(ENV_RPC_URL), "msg should name the var: {msg}");
        assert_eq!(err.http_status(), 500);
        assert!(
            err.is_retriable(),
            "config errors are retriable after operator fix"
        );
    }

    #[test]
    fn whitespace_rpc_url_is_treated_as_missing() {
        let _g = EnvGuard::lock();
        env::set_var(ENV_RPC_URL, "   ");
        let err = RelayerConfig::from_env().expect_err("whitespace rejected");
        assert!(matches!(err, RelayerError::Config(_)));
    }

    #[test]
    fn defaults_apply_when_optional_vars_are_unset() {
        let _g = EnvGuard::lock();
        env::set_var(ENV_RPC_URL, "https://api.mainnet-beta.solana.com");
        let cfg = RelayerConfig::from_env().expect("from_env");
        assert_eq!(
            cfg.rpc_url, "https://api.mainnet-beta.solana.com",
            "rpc_url should be trimmed and read verbatim"
        );
        assert_eq!(
            cfg.bind,
            DEFAULT_BIND.parse::<SocketAddr>().expect("default binds"),
            "bind should fall back to DEFAULT_BIND when unset"
        );
        assert_eq!(cfg.log_filter, DEFAULT_RUST_LOG);
    }

    #[test]
    fn bind_is_parsed_and_trimmed() {
        let _g = EnvGuard::lock();
        env::set_var(ENV_RPC_URL, "https://api.devnet.solana.com");
        env::set_var(ENV_BIND, "  127.0.0.1:9100  ");
        let cfg = RelayerConfig::from_env().expect("from_env");
        assert_eq!(cfg.bind, "127.0.0.1:9100".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn a_malformed_bind_surfaces_a_config_error() {
        let _g = EnvGuard::lock();
        env::set_var(ENV_RPC_URL, "https://api.mainnet-beta.solana.com");
        env::set_var(ENV_BIND, "not-a-socket-address");
        let err = RelayerConfig::from_env().expect_err("bad bind rejected");
        assert!(matches!(err, RelayerError::Config(_)));
        let msg = format!("{err}");
        assert!(msg.contains(ENV_BIND), "msg should name the var: {msg}");
        assert!(
            msg.contains("not-a-socket-address"),
            "msg should echo the bad value: {msg}"
        );
    }

    #[test]
    fn log_filter_is_respected_when_set() {
        let _g = EnvGuard::lock();
        env::set_var(ENV_RPC_URL, "https://api.mainnet-beta.solana.com");
        env::set_var("RUST_LOG", "relayer=debug,warn");
        let cfg = RelayerConfig::from_env().expect("from_env");
        assert_eq!(cfg.log_filter, "relayer=debug,warn");
    }

    #[test]
    fn empty_log_filter_falls_back_to_default() {
        let _g = EnvGuard::lock();
        env::set_var(ENV_RPC_URL, "https://api.mainnet-beta.solana.com");
        env::set_var("RUST_LOG", "   ");
        let cfg = RelayerConfig::from_env().expect("from_env");
        assert_eq!(cfg.log_filter, DEFAULT_RUST_LOG);
    }
}
