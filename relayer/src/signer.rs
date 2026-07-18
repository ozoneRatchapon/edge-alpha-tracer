//! Keypair loading from the environment — never embedded in code.
//!
//! ## Security model
//! The README is explicit that embedding a Solana keypair inside the edge
//! Worker is a security anti-pattern; the same applies to the relayer binary.
//! [`load_keypair`] reads the keypair from the operator's environment at
//! startup, so the secret can be supplied via a secret manager / sealed file
//! / `systemd` credentials and never touches version control or the binary
//! image.
//!
//! ## Sources (precedence: env var, then file)
//! 1. `RELAYER_KEYPAIR` — base58 encoding of the *full 64-byte* keypair
//!    (secret + pubkey, the same shape Phantom / Sollet export). This is the
//!    rotation-friendly path: a redeploy with a new env var swaps the signer.
//! 2. `RELAYER_KEYPAIR_FILE` — path to a Solana CLI-format `id.json` file
//!    (a JSON array of 64 bytes, exactly what `solana-keygen new -o` writes).
//!    Useful where the operator prefers filesystem permissions over env vars.
//!
//! If both are set, the env var wins. If neither is set, [`load_keypair`]
//! returns a typed [`RelayerError::KeypairLoad`] so the operator sees the
//! expected variable names in the startup error.
//!
//! ## No secret leakage
//! Error messages are *sanitized*: they name the variable or path that failed
//! and the underlying parse error, never the secret bytes. The returned
//! `solana_sdk::signer::keypair::Keypair` carries its own `Debug`-safe impl
//! (it prints only the pubkey), so tracing through a keypair value does not
//! leak the seed either.

#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::PathBuf;
// `Mutex` is only needed by the `#[cfg(test)] static ENV_LOCK` below; gate the
// import so non-test builds don't carry an unused-import warning.
#[cfg(test)]
use std::sync::Mutex;

use solana_sdk::signer::keypair::Keypair;
use solana_sdk::signer::Signer;

use crate::types::{RelayerError, RelayerResult};

/// Base58-encoded full 64-byte keypair (env var).
pub const ENV_KEYPAIR: &str = "RELAYER_KEYPAIR";

/// Path to a Solana CLI `id.json` keypair file (env var).
pub const ENV_KEYPAIR_FILE: &str = "RELAYER_KEYPAIR_FILE";

/// A keypair byte array in the Solana CLI format is exactly 64 bytes
/// (32-byte ed25519 seed + 32-byte pubkey). Locking this in a constant keeps
/// the validation explicit and greppable.
const KEYPAIR_BYTE_LEN: usize = 64;

/// Load the relayer's signer keypair from the environment.
///
/// Precedence: `RELAYER_KEYPAIR` (base58) wins over `RELAYER_KEYPAIR_FILE`
/// (path). Empty / whitespace-only values are treated as unset so an operator
/// can blank out an env var to force the file path.
///
/// # Errors
/// Returns [`RelayerError::KeypairLoad`] with a sanitized message when:
/// - neither variable is set;
/// - the base58 string is malformed or the wrong length;
/// - the file path does not exist or is unreadable;
/// - the file is not a valid 64-byte JSON array.
///
/// The error message names the variable or path involved but never embeds the
/// secret bytes themselves.
///
/// # Panics
/// None. All fallible paths flow through typed errors.
pub fn load_keypair() -> RelayerResult<Keypair> {
    match (env::var(ENV_KEYPAIR), env::var(ENV_KEYPAIR_FILE)) {
        // Env var present and non-empty → parse as base58.
        (Ok(b58), _) if !b58.trim().is_empty() => load_from_base58(&b58),
        // Env var unset/empty but file path present and non-empty → parse file.
        (_, Ok(path)) if !path.trim().is_empty() => load_from_file(&path),
        // Neither source configured. Surface both variable names so the
        // operator sees exactly what to set.
        _ => Err(RelayerError::KeypairLoad(format!(
            "no keypair configured; set {ENV_KEYPAIR} (base58 of full 64-byte keypair) or {ENV_KEYPAIR_FILE} (path to id.json)"
        ))),
    }
}

/// Convenience: load the keypair and return it together with its derived
/// pubkey, so callers that need both (e.g. the instruction builder + the
/// submitter) don't pay the `Signer::pubkey` call twice or carry the keypair
/// handle around just to recompute its pubkey.
///
/// # Errors
/// Surfaced from [`load_keypair`].
pub fn load_signer() -> RelayerResult<(Keypair, solana_sdk::pubkey::Pubkey)> {
    let keypair = load_keypair()?;
    let pubkey = keypair.pubkey();
    Ok((keypair, pubkey))
}

/// Parse a base58-encoded full keypair.
///
/// Expects the encoding of all 64 bytes (seed + pubkey) — the same shape
/// Phantom exports under "Show Private Key". A bare pubkey base58 will fail
/// the length check with a typed error.
///
/// # Implementation note (version stability)
/// We decode the base58 ourselves with `bs58` and hand the raw 64 bytes to
/// [`Keypair::from_bytes`], rather than calling any `Keypair::from_base58_*`
/// constructor. solana-sdk renamed the base58 constructors between minor 2.x
/// releases (and changed whether they return `Result` or panic), so parsing
/// through `from_bytes` — which has been stable across the whole 2.x line —
/// keeps this path forward-compatible without per-version `cfg` shims.
fn load_from_base58(raw: &str) -> RelayerResult<Keypair> {
    let trimmed = raw.trim();
    let bytes = bs58::decode(trimmed).into_vec().map_err(|e| {
        // Sanitized message: variable name + decode error, never the secret.
        RelayerError::KeypairLoad(format!(
            "{ENV_KEYPAIR} is not valid base58 ({e}); expected base58 of the full 64-byte seed+pubkey"
        ))
    })?;
    if bytes.len() != KEYPAIR_BYTE_LEN {
        return Err(RelayerError::KeypairLoad(format!(
            "{ENV_KEYPAIR} decoded to {} bytes; expected {KEYPAIR_BYTE_LEN} (32-byte seed + 32-byte pubkey)",
            bytes.len()
        )));
    }
    // `try_from(&[u8])` is the non-deprecated entry point in solana-sdk 2.x
    // (the legacy `from_bytes` is marked deprecated in 2.3+). Both accept the
    // raw 64-byte seed+pubkey slice and return a `Result<Keypair, SignerError>`.
    Keypair::try_from(bytes.as_slice()).map_err(|e| {
        RelayerError::KeypairLoad(format!(
            "{ENV_KEYPAIR} decoded to {KEYPAIR_BYTE_LEN} bytes but the SDK rejected the keypair: {e}"
        ))
    })
}

/// Read and parse a Solana CLI-format `id.json` keypair file.
///
/// The file is a JSON array of 64 `u8` (the format `solana-keygen new`
/// produces). We read the bytes, deserialize, length-check, then hand to
/// [`Keypair::try_from`]. The length check fires before the SDK parse so
/// the error message can name the precise mismatch.
fn load_from_file(raw_path: &str) -> RelayerResult<Keypair> {
    let trimmed_path = raw_path.trim();
    let path = PathBuf::from(trimmed_path);

    let file_bytes = fs::read(&path).map_err(|e| {
        RelayerError::KeypairLoad(format!(
            "{ENV_KEYPAIR_FILE} at {trimmed_path} could not be read: {e}"
        ))
    })?;

    let arr: Vec<u8> = serde_json::from_slice(&file_bytes).map_err(|e| {
        RelayerError::KeypairLoad(format!(
            "{ENV_KEYPAIR_FILE} at {trimmed_path} must be a JSON array of bytes: {e}"
        ))
    })?;

    if arr.len() != KEYPAIR_BYTE_LEN {
        return Err(RelayerError::KeypairLoad(format!(
            "{ENV_KEYPAIR_FILE} at {trimmed_path} is {} bytes; expected {KEYPAIR_BYTE_LEN} (32-byte seed + 32-byte pubkey)",
            arr.len()
        )));
    }

    Keypair::try_from(arr.as_slice()).map_err(|e| {
        RelayerError::KeypairLoad(format!(
            "{ENV_KEYPAIR_FILE} at {trimmed_path} parsed {KEYPAIR_BYTE_LEN} bytes but the SDK rejected the keypair: {e}"
        ))
    })
}

/// Process-wide lock serializing every test that mutates the relayer's keypair
/// env vars. Hoisted to module scope and re-exported so other modules' tests
/// (notably `server::tests`, whose `build_state` path reads the keypair env via
/// [`load_signer`]) can share the same guard and avoid racing on
/// `set_var` / `remove_var`.
#[cfg(test)]
pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Acquire the shared test env lock and clear both keypair env vars, returning
/// a `'static` guard that releases on drop. Intended for `#[cfg(test)]` callers
/// across this crate that need to mutate `RELAYER_KEYPAIR*` deterministically.
#[cfg(test)]
pub(crate) fn lock_test_env() -> std::sync::MutexGuard<'static, ()> {
    // Recover from a poisoned lock rather than propagating the poison: a
    // previous test that panicked while holding this guard would otherwise
    // cascade-fail every subsequent env-touching test, masking the real
    // failure. Recovery is safe here because we *immediately* reset the env
    // vars to a known state (both cleared) on acquisition, so no stale state
    // from the panicking test can leak into the next one.
    let guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::remove_var(ENV_KEYPAIR);
    std::env::remove_var(ENV_KEYPAIR_FILE);
    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RAII guard: hold the env lock for the duration of a test and clear both
    /// keypair env vars on entry and drop for hygiene. The stored guard is
    /// `'static` because `ENV_LOCK` is a process-lifetime static, so the borrow
    /// is implicitly `'static` — no `unsafe` needed and the crate's
    /// `#![forbid(unsafe_code)]` is preserved.
    struct EnvGuard {
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn lock() -> Self {
            // Delegate to the crate-visible helper so server::tests' build_state
            // path shares the exact same serialization point as we do.
            Self {
                _guard: super::lock_test_env(),
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            env::remove_var(ENV_KEYPAIR);
            env::remove_var(ENV_KEYPAIR_FILE);
            // The held `_guard` releases the mutex automatically when it goes
            // out of scope — no manual re-lock bookkeeping required.
        }
    }

    fn temp_keypair_path() -> PathBuf {
        // Process-unique filename. Tests holding ENV_LOCK run serially, so a
        // single name per process is safe.
        std::env::temp_dir().join(format!(
            "edge-alpha-tracer-relayer-signer-test-{}.json",
            std::process::id()
        ))
    }

    #[test]
    fn load_fails_when_nothing_is_configured() {
        let _g = EnvGuard::lock();
        let err = load_keypair().expect_err("nothing configured");
        assert!(matches!(err, RelayerError::KeypairLoad(_)));
        let msg = format!("{err}");
        assert!(msg.contains(ENV_KEYPAIR), "msg should name env var: {msg}");
        assert!(
            msg.contains(ENV_KEYPAIR_FILE),
            "msg should name file var: {msg}"
        );
        assert_eq!(err.http_status(), 500);
        assert!(
            err.is_retriable(),
            "keypair load is retriable after operator fix"
        );
    }

    #[test]
    fn load_round_trips_a_base58_keypair_from_env() {
        let _g = EnvGuard::lock();
        let kp = Keypair::new();
        let b58 = bs58::encode(kp.to_bytes()).into_string();

        env::set_var(ENV_KEYPAIR, &b58);

        let loaded = load_keypair().expect("base58 round-trip");
        assert_eq!(
            loaded.pubkey(),
            kp.pubkey(),
            "pubkey must match after round-trip"
        );
        assert_eq!(
            loaded.to_bytes(),
            kp.to_bytes(),
            "secret must match after round-trip"
        );
    }

    #[test]
    fn load_round_trips_a_json_file() {
        let _g = EnvGuard::lock();
        let kp = Keypair::new();
        let path = temp_keypair_path();
        let json = serde_json::to_string(&kp.to_bytes().to_vec()).expect("serialize");
        fs::write(&path, json).expect("write temp file");

        env::set_var(ENV_KEYPAIR_FILE, path.to_string_lossy().as_ref());

        let loaded = load_keypair().expect("file round-trip");
        assert_eq!(loaded.pubkey(), kp.pubkey());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn env_var_takes_precedence_over_file() {
        let _g = EnvGuard::lock();
        let env_kp = Keypair::new();
        let file_kp = Keypair::new();
        let env_b58 = bs58::encode(env_kp.to_bytes()).into_string();
        let path = temp_keypair_path();
        let json = serde_json::to_string(&file_kp.to_bytes().to_vec()).expect("serialize");
        fs::write(&path, json).expect("write temp file");

        env::set_var(ENV_KEYPAIR, &env_b58);
        env::set_var(ENV_KEYPAIR_FILE, path.to_string_lossy().as_ref());

        let loaded = load_keypair().expect("precedence load");
        assert_eq!(
            loaded.pubkey(),
            env_kp.pubkey(),
            "env var must win when both are set"
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn empty_env_var_falls_back_to_file() {
        let _g = EnvGuard::lock();
        let file_kp = Keypair::new();
        let path = temp_keypair_path();
        let json = serde_json::to_string(&file_kp.to_bytes().to_vec()).expect("serialize");
        fs::write(&path, json).expect("write temp file");

        // Whitespace-only env var should be treated as unset.
        env::set_var(ENV_KEYPAIR, "   ");
        env::set_var(ENV_KEYPAIR_FILE, path.to_string_lossy().as_ref());

        let loaded = load_keypair().expect("fallback to file");
        assert_eq!(loaded.pubkey(), file_kp.pubkey());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_malformed_base58_string_is_rejected() {
        let _g = EnvGuard::lock();
        env::set_var(ENV_KEYPAIR, "not-valid-base58-!!!");
        let err = load_keypair().expect_err("bad base58 rejected");
        assert!(matches!(err, RelayerError::KeypairLoad(_)));
        let msg = format!("{err}");
        assert!(msg.contains(ENV_KEYPAIR));
        // Sanitization: the bad input must NOT appear verbatim in the message.
        assert!(
            !msg.contains("not-valid-base58"),
            "raw input must not leak: {msg}"
        );
    }

    #[test]
    fn a_missing_file_is_rejected_with_a_path_in_the_message() {
        let _g = EnvGuard::lock();
        let path = "/nonexistent/edge-alpha-tracer/keypair.json";
        env::set_var(ENV_KEYPAIR_FILE, path);
        let err = load_keypair().expect_err("missing file rejected");
        assert!(matches!(err, RelayerError::KeypairLoad(_)));
        let msg = format!("{err}");
        assert!(msg.contains(path), "message should name the path: {msg}");
        assert!(msg.contains(ENV_KEYPAIR_FILE));
    }

    #[test]
    fn a_wrong_length_json_array_is_rejected() {
        let _g = EnvGuard::lock();
        let path = temp_keypair_path();
        // 32 bytes, not 64 — the seed alone is not a valid CLI keypair.
        let short: Vec<u8> = vec![0u8; 32];
        let json = serde_json::to_string(&short).expect("serialize");
        fs::write(&path, json).expect("write temp file");

        env::set_var(ENV_KEYPAIR_FILE, path.to_string_lossy().as_ref());
        let err = load_keypair().expect_err("wrong length rejected");
        let msg = format!("{err}");
        assert!(
            msg.contains("32 bytes"),
            "msg should report actual length: {msg}"
        );
        assert!(
            msg.contains("64"),
            "msg should report expected length: {msg}"
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_non_array_json_file_is_rejected() {
        let _g = EnvGuard::lock();
        let path = temp_keypair_path();
        fs::write(&path, "{\"not\":\"an array\"}").expect("write temp file");

        env::set_var(ENV_KEYPAIR_FILE, path.to_string_lossy().as_ref());
        let err = load_keypair().expect_err("non-array json rejected");
        assert!(matches!(err, RelayerError::KeypairLoad(_)));
        let msg = format!("{err}");
        assert!(
            msg.contains("JSON array"),
            "msg should describe expected shape: {msg}"
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn load_signer_returns_keypair_and_consistent_pubkey() {
        let _g = EnvGuard::lock();
        let kp = Keypair::new();
        let b58 = bs58::encode(kp.to_bytes()).into_string();
        env::set_var(ENV_KEYPAIR, &b58);

        let (loaded, pubkey) = load_signer().expect("load_signer");
        assert_eq!(pubkey, kp.pubkey());
        assert_eq!(
            loaded.pubkey(),
            pubkey,
            "pubkey must agree with returned keypair"
        );
    }

    #[test]
    fn keypair_debug_does_not_leak_the_seed() {
        // Defense-in-depth: even if a future log line formats the loaded
        // keypair, the SDK's Debug impl must redact the secret half. We assert
        // ONLY the redaction contract — NOT the precise shape of the Debug
        // output. solana-sdk has changed `Keypair`'s Debug representation
        // across minor releases (fully redacted, pubkey-only, structured),
        // so locking a specific format here would make the test brittle against
        // a routine SDK bump. The security-relevant invariant is "the secret
        // never appears", and that is what we pin.
        let _g = EnvGuard::lock();
        let kp = Keypair::new();
        let b58 = bs58::encode(kp.to_bytes()).into_string();
        env::set_var(ENV_KEYPAIR, &b58);

        let loaded = load_keypair().expect("load");
        let dbg = format!("{loaded:?}");
        assert!(
            !dbg.contains(&b58),
            "Debug must not contain the base58 secret: {dbg}"
        );
        // Also assert the raw 32-byte seed never appears (the b58 check above
        // covers the encoded form; this covers any byte-level leak).
        let seed_str = format!("{:?}", kp.to_bytes());
        assert!(
            !dbg.contains(&seed_str),
            "Debug must not contain the raw seed byte slice: {dbg}"
        );
    }
}
