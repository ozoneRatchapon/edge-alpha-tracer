//! Decoupled error and result types for the relayer.
//!
//! [`RelayerError`] is the single error enum surfaced by every relayer module
//! (intake, verification, signing, submission, config). It is intentionally
//! non-`unwrap`-friendly: every fallible path in the crate flows through
//! [`RelayerResult`], so a missing keypair, a tampered audit hash, or an RPC
//! outage all produce a typed variant rather than a panic.
//!
//! ## Categorization
//!
//! Each variant knows whether it is a **request error** (the edge node sent a
//! malformed, un-finalized, or tampered intent) or a **relayer error** (the
//! relayer's own keypair / RPC / config is unhealthy). The HTTP intake layer
//! uses [`RelayerError::http_status`] to map the variant onto a 4xx / 5xx
//! response, and the edge node uses [`RelayerError::is_retriable`] to decide
//! whether to back off and re-POST the same intent.

#![forbid(unsafe_code)]

use thiserror::Error;

/// Every fallible operation in the relayer returns a [`RelayerError`].
///
/// Variant naming is intentionally specific so logs read as a diagnosis:
/// `AuditHashMismatch`, `NotExecuteHedge`, `KeypairLoad`, etc. rather than a
/// sea of generic `BadInput` / `Internal` variants.
///
/// # Security
/// No variant carries secret material. [`Self::KeypairLoad`] takes a *sanitized*
/// message string — callers must never embed the keypair bytes into the message
/// (the message is formatted into logs and HTTP responses).
#[derive(Debug, Error)]
pub enum RelayerError {
    /// The intent's `audit_hash` does not match the relayer's independent
    /// re-derivation over the canonical byte encoding. This is the security
    /// boundary firing: the relayer refuses to sign anything it cannot
    /// re-content-address.
    #[error("audit hash mismatch: intent claimed {claimed} but relayer re-derived {derived}")]
    AuditHashMismatch { claimed: String, derived: String },

    /// The intent reached the relayer without an `audit_hash` at all. The edge
    /// worker is supposed to run `finalize_intent` before `send_to_broker`; an
    /// un-finalized intent means a pipeline bug upstream.
    #[error("intent missing audit_hash (un-finalized intent rejected)")]
    MissingAuditHash,

    /// The intent's `action` is not `EXECUTE_HEDGE`. The relayer signs hedges
    /// only — it never co-signs `HOLD` telemetry ticks even if they are
    /// accidentally POSTed to the broker endpoint.
    #[error(
        "intent action is not EXECUTE_HEDGE (got {action}); relayer refuses to sign non-hedge"
    )]
    NotExecuteHedge { action: String },

    /// The intent's `target_program_id` is not a valid base58 Solana pubkey.
    #[error("invalid target_program_id: {0}")]
    BadProgramId(#[from] solana_program::pubkey::ParsePubkeyError),

    /// The HTTP request body could not be deserialized into a [`HedgeIntent`].
    #[error("intent deserialization failed: {0}")]
    IntentDecode(#[from] serde_json::Error),

    /// The axum body extractor failed (truncated stream, wrong content-type,
    /// size limit, etc.). Kept as a `String` so the relayer crate does not need
    /// to depend on axum's error type in its core error enum.
    #[error("http body extraction failed: {0}")]
    HttpBody(String),

    /// Keypair could not be loaded from `RELAYER_KEYPAIR` / `RELAYER_KEYPAIR_FILE`.
    /// The message is sanitized by the caller — never the secret itself.
    #[error("keypair load failed: {0}")]
    KeypairLoad(String),

    /// A required environment binding is missing or malformed.
    #[error("config error: {0}")]
    Config(String),

    /// The Solana instruction could not be built from the intent (e.g. a size
    /// that is not finite or a negative notional). Indicates a malformed intent
    /// payload rather than a relayer fault.
    #[error("solana instruction build failed: {0}")]
    InstructionBuild(String),

    /// Transaction signing failed (keypair present but the SDK rejected the
    /// signing operation — e.g. a mismatched recent-blockhash or a degenerate
    /// transaction).
    #[error("signing failed: {0}")]
    Sign(String),

    /// The signed transaction was rejected by the RPC node, or the RPC call
    /// itself failed (transport, rate-limit, simulation error). Retriable at
    /// the discretion of the caller — see [`Self::is_retriable`].
    #[error("solana rpc submit failed: {0}")]
    Submit(String),
}

/// Convenience alias so every module can write `RelayerResult<T>` instead of
/// `Result<T, RelayerError>`.
pub type RelayerResult<T> = Result<T, RelayerError>;

impl RelayerError {
    /// HTTP status code the intake endpoint should return when surfacing this
    /// error to the edge worker.
    ///
    /// - **4xx** — the edge node sent a malformed, un-finalized, tampered, or
    ///   non-hedge intent. Retrying the same body will fail the same way; the
    ///   edge node should *not* retry.
    /// - **5xx** — the relayer is unhealthy (missing keypair, bad config) or
    ///   its downstream RPC is failing. Retrying may help if the operator
    ///   fixes the relayer, but the edge node should treat it as a hard
    ///   dispatch failure for the current tick.
    /// - **502** — the relayer is healthy but the Solana RPC submit failed;
    ///   the edge node may retry the same intent once the RPC recovers.
    #[must_use]
    pub const fn http_status(&self) -> u16 {
        match self {
            Self::AuditHashMismatch { .. }
            | Self::MissingAuditHash
            | Self::NotExecuteHedge { .. }
            | Self::BadProgramId(_)
            | Self::IntentDecode(_)
            | Self::HttpBody(_)
            | Self::InstructionBuild(_) => 400,
            Self::KeypairLoad(_) | Self::Config(_) | Self::Sign(_) => 500,
            Self::Submit(_) => 502,
        }
    }

    /// Whether the edge node should re-POST the same intent body after a
    /// backoff, rather than treating the dispatch as permanently failed.
    ///
    /// Request errors (4xx) are **never** retriable: resending an identical
    /// body will hit the identical validation failure. Relayer-state errors
    /// (5xx except `Submit`) are retriable only after operator remediation.
    /// `Submit` failures are retriable because the RPC layer is transient.
    #[must_use]
    pub const fn is_retriable(&self) -> bool {
        match self {
            // Transient downstream — worth a bounded retry.
            Self::Submit(_) => true,
            // Relayer state wrong; retryable only after the operator fixes the
            // relayer (we still report it as retriable so the edge node doesn't
            // permanently drop the hedge intent during a keypair rotation).
            Self::KeypairLoad(_) | Self::Config(_) | Self::Sign(_) => true,
            // The request itself is the problem — never retry the same body.
            Self::AuditHashMismatch { .. }
            | Self::MissingAuditHash
            | Self::NotExecuteHedge { .. }
            | Self::BadProgramId(_)
            | Self::IntentDecode(_)
            | Self::HttpBody(_)
            | Self::InstructionBuild(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_errors_map_to_4xx_and_are_not_retriable() {
        let cases = [
            RelayerError::AuditHashMismatch {
                claimed: "a".to_string(),
                derived: "b".to_string(),
            },
            RelayerError::MissingAuditHash,
            RelayerError::NotExecuteHedge {
                action: "HOLD".to_string(),
            },
            RelayerError::HttpBody("truncated".to_string()),
            RelayerError::InstructionBuild("negative size".to_string()),
        ];
        for err in cases {
            assert_eq!(err.http_status(), 400, "{err:?} should be 400");
            assert!(!err.is_retriable(), "{err:?} should not be retriable");
        }
    }

    #[test]
    fn relayer_state_errors_map_to_5xx_and_are_retriable() {
        let cases = [
            RelayerError::KeypairLoad("file not found".to_string()),
            RelayerError::Config("RELAYER_BIND is unset".to_string()),
            RelayerError::Sign("bad blockhash".to_string()),
        ];
        for err in cases {
            assert_eq!(err.http_status(), 500, "{err:?} should be 500");
            assert!(err.is_retriable(), "{err:?} should be retriable");
        }
    }

    #[test]
    fn submit_errors_map_to_502_and_are_retriable() {
        let err = RelayerError::Submit("rpc timeout".to_string());
        assert_eq!(err.http_status(), 502);
        assert!(err.is_retriable());
    }

    #[test]
    fn display_does_not_panic_on_any_variant() {
        // Smoke-test every variant's Display impl — guards against a future
        // variant being added without an #[error("...")] attribute.
        let variants: Vec<RelayerError> = vec![
            RelayerError::AuditHashMismatch {
                claimed: "x".to_string(),
                derived: "y".to_string(),
            },
            RelayerError::MissingAuditHash,
            RelayerError::NotExecuteHedge {
                action: "HOLD".to_string(),
            },
            RelayerError::HttpBody("e".to_string()),
            RelayerError::KeypairLoad("e".to_string()),
            RelayerError::Config("e".to_string()),
            RelayerError::InstructionBuild("e".to_string()),
            RelayerError::Sign("e".to_string()),
            RelayerError::Submit("e".to_string()),
        ];
        for err in variants {
            let msg = format!("{err}");
            assert!(
                !msg.is_empty(),
                "Display produced empty message for {err:?}"
            );
        }
    }
}
