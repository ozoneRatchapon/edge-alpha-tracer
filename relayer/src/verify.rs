//! Audit-hash re-derivation: the relayer's security boundary.
//!
//! The edge worker content-addresses every [`HedgeIntent`] with a blake3 digest
//! over the canonical byte encoding (shared via
//! [`katgpt_core::canonical_intent_bytes`]) *before* it POSTs the intent to the
//! relayer. The relayer must reproduce that exact digest from the structured
//! fields it received over HTTP and refuse to sign anything whose claimed
//! `audit_hash` does not match its own re-derivation.
//!
//! This is the single point that prevents a tampered intent from reaching the
//! signer:
//!
//! 1. An attacker (or a buggy edge node) cannot flip `size`, `side`, or
//!    `market_id` in transit — the re-derived hash would diverge from the
//!    claimed one.
//! 2. The relayer never has to trust the edge node's transport; it trusts only
//!    the math it can reproduce itself.
//! 3. The check is pure and deterministic: identical intents verify identically
//!    across the wasm edge target and the native relayer.
//!
//! The blake3 step itself is duplicated from the edge worker's
//! `audit_hash_of` — by design, so each consumer owns its own hashing call
//! while sharing the *encoding* (the part that must agree bit-for-bit) via
//! `katgpt_core`.

#![forbid(unsafe_code)]

use blake3::Hasher;
use katgpt_core::{canonical_intent_bytes, Action, HedgeIntent};

use crate::types::{RelayerError, RelayerResult};

/// Re-derive the blake3 audit hash over the canonical byte encoding of an
/// intent.
///
/// This is the relayer-side mirror of the edge worker's
/// `edge_worker::execution::audit_hash_of`. Both call
/// [`katgpt_core::canonical_intent_bytes`] for the encoding and blake3 for the
/// digest, so the two sides agree bit-for-bit as long as the blake3 crate
/// versions are compatible (they are pinned per-crate and produce identical
/// hex digests across versions on the same input).
///
/// # Pure / deterministic
/// Identical intents hash identically regardless of host or target. There is
/// no I/O and no allocation beyond the encoding buffer and the hex string.
#[must_use]
pub fn rederive_audit_hash(intent: &HedgeIntent) -> String {
    // Use the streaming Hasher rather than `blake3::hash` so the encoding buffer
    // can be fed without an extra copy when the function is later extended to
    // hash additional context (e.g. a relayer-assigned sequence number).
    let bytes = canonical_intent_bytes(intent);
    let mut hasher = Hasher::new();
    hasher.update(&bytes);
    hasher.finalize().to_hex().to_string()
}

/// Validate an intent before the relayer will sign it.
///
/// Run order is intentional: the cheapest, most decisive checks fire first.
///
/// 1. **Action gate** — the relayer only ever signs `EXECUTE_HEDGE`. A `HOLD`
///    tick reaching this endpoint is a pipeline bug (or a misconfigured
///    broker URL), and we refuse it before doing any hashing work.
/// 2. **Presence** — the intent must carry an `audit_hash`. Its absence means
///    the edge node forgot to run `finalize_intent` before dispatch; we treat
///    that as a hard request error rather than silently hashing on behalf of
///    the producer.
/// 3. **Integrity** — re-derive the blake3 digest from the canonical byte
///    encoding and compare it byte-for-byte against the claimed `audit_hash`.
///    Any divergence is the security boundary firing.
///
/// # Errors
/// Returns a typed [`RelayerError`] variant for every rejection path. None of
/// these variants is retriable — resending the same body will fail identically.
///
/// # Idempotence
/// Verification is pure: calling it twice on the same intent produces the same
/// result with no side effects. It is safe to call before *and* after signing
/// if a caller wants a defense-in-depth check.
pub fn verify_intent(intent: &HedgeIntent) -> RelayerResult<()> {
    // 1. Action gate. Cheap comparison first.
    if intent.action != Action::ExecuteHedge {
        return Err(RelayerError::NotExecuteHedge {
            action: intent.action.as_str().to_string(),
        });
    }

    // 2. Presence. An un-finalized intent never reaches the signer.
    let claimed = intent
        .audit_hash
        .as_ref()
        .ok_or(RelayerError::MissingAuditHash)?;

    // 3. Integrity. Re-derive and compare.
    let derived = rederive_audit_hash(intent);
    if !hashes_match(claimed, &derived) {
        return Err(RelayerError::AuditHashMismatch {
            claimed: claimed.clone(),
            derived,
        });
    }

    Ok(())
}

/// Constant-time-ish comparison of two hex digests.
///
/// blake3 hex digests are fixed-length 64-char lowercase ASCII strings, so a
/// plain `==` on `&str` short-circuits on the first mismatched byte. We do not
/// need cryptographic constant-time comparison here because the secret being
/// protected is *not* the hash itself (it is a content address, not a MAC) —
/// but we still do a length pre-check so a wildly malformed `claimed` value
/// (e.g. an attacker probing with empty or oversized strings) cannot influence
/// the comparison's timing in a meaningful way.
///
/// Returns `false` for any length mismatch rather than panicking.
#[inline]
#[must_use]
fn hashes_match(claimed: &str, derived: &str) -> bool {
    if claimed.len() != derived.len() {
        return false;
    }
    claimed == derived
}

#[cfg(test)]
mod tests {
    use super::*;
    use katgpt_core::{Action, HedgeSide};

    /// Build a finalized intent whose `audit_hash` is *correct* by construction.
    /// Tests mutate fields after construction to produce specific failure modes.
    fn finalized_intent() -> HedgeIntent {
        let mut intent = base_intent();
        let h = rederive_audit_hash(&intent);
        // Set `intent_id` BEFORE moving `h` into `audit_hash` — both fields
        // reference the same digest, so the borrow must precede the move.
        intent.intent_id = format!("eit_{h}");
        intent.audit_hash = Some(h);
        intent
    }

    fn base_intent() -> HedgeIntent {
        HedgeIntent {
            intent_id: String::new(),
            market_id: "market-xyz".to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.31,
            threshold: 0.12,
            gate: 0.88,
            side: HedgeSide::ShortOnchain,
            size: 175.0,
            target_program_id: "prog-target".to_string(),
            nonce: 42,
            ts_ms: 1_700_000_420_000,
            audit_hash: None,
        }
    }

    #[test]
    fn rederive_is_pure_and_stable() {
        // Foundational contract: the relayer and the edge worker must derive
        // byte-identical digests for the same intent.
        let a = rederive_audit_hash(&base_intent());
        let b = rederive_audit_hash(&base_intent());
        assert_eq!(a, b, "re-derivation must be deterministic");
        assert_eq!(a.len(), 64, "blake3 hex digest is 64 chars");
    }

    #[test]
    fn a_correctly_finalized_intent_passes_verification() {
        let intent = finalized_intent();
        verify_intent(&intent).expect("a correctly finalized intent must pass");
    }

    #[test]
    fn a_non_execute_hedge_intent_is_rejected_before_hashing() {
        let mut intent = finalized_intent();
        intent.action = Action::Hold;
        let err = verify_intent(&intent).expect_err("HOLD must be rejected");
        assert!(matches!(err, RelayerError::NotExecuteHedge { .. }));
        assert_eq!(err.http_status(), 400);
        assert!(!err.is_retriable());
    }

    #[test]
    fn an_intent_missing_audit_hash_is_rejected() {
        let mut intent = finalized_intent();
        intent.audit_hash = None;
        let err = verify_intent(&intent).expect_err("missing audit_hash must be rejected");
        assert!(matches!(err, RelayerError::MissingAuditHash));
        assert_eq!(err.http_status(), 400);
    }

    #[test]
    fn a_tampered_size_is_rejected_with_hash_mismatch() {
        let mut intent = finalized_intent();
        // Tamper with a field after finalization. The claimed audit_hash no
        // longer matches the canonical encoding of the modified intent.
        intent.size = 999.0;
        let err = verify_intent(&intent).expect_err("tampered size must be rejected");
        match &err {
            // Borrow `err` (don't partially move it) so the `http_status` call
            // below still has access to the full error value.
            RelayerError::AuditHashMismatch { claimed, derived } => {
                assert_ne!(claimed, derived, "tamper must produce divergent hashes");
                assert!(
                    claimed.starts_with("eit_") || claimed.len() == 64,
                    "claimed hash shape unexpected: {claimed}"
                );
            }
            other => panic!("expected AuditHashMismatch, got {other:?}"),
        }
        assert_eq!(err.http_status(), 400);
        assert!(!err.is_retriable());
    }

    #[test]
    fn a_tampered_side_is_rejected_with_hash_mismatch() {
        let mut intent = finalized_intent();
        // Flip the hedge direction after finalization.
        intent.side = match intent.side {
            HedgeSide::LongOnchain => HedgeSide::ShortOnchain,
            HedgeSide::ShortOnchain => HedgeSide::LongOnchain,
        };
        let err = verify_intent(&intent).expect_err("tampered side must be rejected");
        assert!(matches!(err, RelayerError::AuditHashMismatch { .. }));
    }

    #[test]
    fn a_tampered_market_id_is_rejected_with_hash_mismatch() {
        let mut intent = finalized_intent();
        intent.market_id = "market-attacker".to_string();
        let err = verify_intent(&intent).expect_err("tampered market_id must be rejected");
        assert!(matches!(err, RelayerError::AuditHashMismatch { .. }));
    }

    #[test]
    fn a_tampered_nonce_is_rejected_with_hash_mismatch() {
        // Nonce is the replay-protection field — a replay attack would reuse a
        // valid (market_id, intent_id) but bump the nonce. The hash check
        // catches that too.
        let mut intent = finalized_intent();
        intent.nonce = intent.nonce.wrapping_add(1);
        let err = verify_intent(&intent).expect_err("tampered nonce must be rejected");
        assert!(matches!(err, RelayerError::AuditHashMismatch { .. }));
    }

    #[test]
    fn a_wrong_length_claimed_hash_is_rejected_without_panic() {
        // Defense against a malformed probe: empty, oversized, or wrong-length
        // claimed hashes must not panic and must fall into the mismatch branch.
        let mut intent = finalized_intent();
        intent.audit_hash = Some(String::new());
        assert!(matches!(
            verify_intent(&intent).unwrap_err(),
            RelayerError::AuditHashMismatch { .. }
        ));

        intent.audit_hash = Some("deadbeef".to_string());
        assert!(matches!(
            verify_intent(&intent).unwrap_err(),
            RelayerError::AuditHashMismatch { .. }
        ));

        let oversized = "a".repeat(128);
        intent.audit_hash = Some(oversized);
        assert!(matches!(
            verify_intent(&intent).unwrap_err(),
            RelayerError::AuditHashMismatch { .. }
        ));
    }

    #[test]
    fn hashes_match_handles_length_and_equality() {
        assert!(hashes_match("abc", "abc"));
        assert!(!hashes_match("abc", "abcd"));
        assert!(!hashes_match("abcd", "abc"));
        assert!(!hashes_match("abc", "abd"));
        assert!(!hashes_match("", "a"));
        assert!(hashes_match("", ""));
    }

    #[test]
    fn verify_intent_is_idempotent() {
        // Calling verify twice on the same intent must produce the same result
        // with no side effects (callers may use it as a defense-in-depth check
        // after signing).
        let intent = finalized_intent();
        let first = verify_intent(&intent);
        let second = verify_intent(&intent);
        assert!(first.is_ok(), "first call should pass: {first:?}");
        assert!(second.is_ok(), "second call should pass: {second:?}");
    }
}
