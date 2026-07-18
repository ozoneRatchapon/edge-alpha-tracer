//! Canonical byte encoding for cross-crate audit hashing.
//!
//! The Execution Intent Layer (edge worker) content-addresses every
//! [`HedgeIntent`] with a blake3 digest over a *canonical* byte encoding, and
//! the off-chain relayer must reproduce that exact digest to verify an intent
//! it receives over HTTP has not been tampered with. For the two sides to agree
//! bit-for-bit they must share the *same* encoding function — hence it lives
//! here in the dependency-light core rather than being duplicated in each
//! consumer.
//!
//! ## Encoding rules
//!
//! Every multi-byte field is written **little-endian** over its fixed-width
//! representation (`u64::to_le_bytes`, `f64::to_bits().to_le_bytes()`), and
//! string fields are written as raw UTF-8 with **no length prefix**. This is
//! deliberately *not* JSON: we avoid any dependency on float-formatting
//! stability or map key ordering, so the digest is reproducible across crate
//! versions, hosts, and the `wasm32` / native targets.
//!
//! The blake3 hashing step itself is intentionally **not** in this module — it
//! stays in each consumer so the core remains free of hashing dependencies
//! (the brain layer must compile cleanly to both native and wasm with only
//! `serde`).

#![forbid(unsafe_code)]

use crate::HedgeIntent;

/// Build the canonical, platform-independent byte encoding of an intent used
/// for audit hashing.
///
/// Field order is fixed and documented; changing it is a breaking change to the
/// audit contract and will invalidate every previously recorded `audit_hash`.
/// The encoding covers every field that identifies *what* the intent is and
/// *what* it would do on-chain:
///
/// | Field                | Encoding                          |
/// |----------------------|-----------------------------------|
/// | `market_id`          | raw UTF-8                         |
/// | `target_program_id`  | raw UTF-8                         |
/// | `action`             | [`Action::as_str`] UTF-8          |
/// | `side`               | [`HedgeSide::as_str`] UTF-8       |
/// | `nonce`              | `u64` little-endian               |
/// | `ts_ms`              | `u64` little-endian               |
/// | `spread_delta`       | `f64` bits, little-endian         |
/// | `threshold`          | `f64` bits, little-endian         |
/// | `gate`               | `f64` bits, little-endian         |
/// | `size`               | `f64` bits, little-endian         |
///
/// Note that `intent_id` and `audit_hash` are deliberately *not* encoded —
/// they are derived *from* these bytes, so including them would be circular.
#[must_use]
pub fn canonical_intent_bytes(intent: &HedgeIntent) -> Vec<u8> {
    // Capacity hint covers the fixed-width tail (2×u64 + 4×f64 = 48 bytes) plus
    // a typical small market/program id pair; the Vec grows if strings exceed.
    let mut buf = Vec::with_capacity(160);
    buf.extend_from_slice(intent.market_id.as_bytes());
    buf.extend_from_slice(intent.target_program_id.as_bytes());
    buf.extend_from_slice(intent.action.as_str().as_bytes());
    buf.extend_from_slice(intent.side.as_str().as_bytes());
    buf.extend_from_slice(&intent.nonce.to_le_bytes());
    buf.extend_from_slice(&intent.ts_ms.to_le_bytes());
    buf.extend_from_slice(&intent.spread_delta.to_bits().to_le_bytes());
    buf.extend_from_slice(&intent.threshold.to_bits().to_le_bytes());
    buf.extend_from_slice(&intent.gate.to_bits().to_le_bytes());
    buf.extend_from_slice(&intent.size.to_bits().to_le_bytes());
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, HedgeSide};

    fn sample(market: &str, nonce: u64, side: HedgeSide) -> HedgeIntent {
        HedgeIntent {
            intent_id: String::new(),
            market_id: market.to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.21,
            threshold: 0.08,
            gate: 0.91,
            side,
            size: 120.0,
            target_program_id: "prog-abc".to_string(),
            nonce,
            ts_ms: 1_700_000_000_000,
            audit_hash: None,
        }
    }

    #[test]
    fn identical_intents_encode_identically() {
        // The foundational contract: the relayer and the edge worker must
        // produce byte-identical encodings for byte-identical intents.
        let a = sample("m1", 7, HedgeSide::LongOnchain);
        let b = sample("m1", 7, HedgeSide::LongOnchain);
        assert_eq!(canonical_intent_bytes(&a), canonical_intent_bytes(&b));
    }

    #[test]
    fn any_identifying_field_change_alters_the_encoding() {
        let base = sample("m1", 1, HedgeSide::LongOnchain);
        assert_ne!(
            canonical_intent_bytes(&base),
            canonical_intent_bytes(&sample("m2", 1, HedgeSide::LongOnchain)),
            "market_id change must alter encoding"
        );
        assert_ne!(
            canonical_intent_bytes(&base),
            canonical_intent_bytes(&sample("m1", 2, HedgeSide::LongOnchain)),
            "nonce change must alter encoding"
        );
        assert_ne!(
            canonical_intent_bytes(&base),
            canonical_intent_bytes(&sample("m1", 1, HedgeSide::ShortOnchain)),
            "side change must alter encoding"
        );
    }

    #[test]
    fn fixed_width_tail_is_48_bytes() {
        // Locks the little-endian tail layout: 2×u64 + 4×f64 = 48 bytes after
        // the variable-length string/enum-label prefix. Changing this is a
        // breaking change to the audit contract.
        let intent = sample("m1", 1, HedgeSide::LongOnchain);
        let bytes = canonical_intent_bytes(&intent);
        let prefix_len =
            "m1".len() + "prog-abc".len() + "EXECUTE_HEDGE".len() + "LONG_ONCHAIN".len();
        assert_eq!(
            bytes.len(),
            prefix_len + 2 * std::mem::size_of::<u64>() + 4 * std::mem::size_of::<f64>(),
            "fixed-width tail must be exactly 2×u64 + 4×f64"
        );
    }

    #[test]
    fn audit_hash_fields_are_not_encoded() {
        // intent_id / audit_hash are derived FROM these bytes, so they must
        // never feed back into the encoding (circularity would make the hash
        // non-reproducible by the relayer).
        let mut a = sample("m1", 1, HedgeSide::LongOnchain);
        let b = sample("m1", 1, HedgeSide::LongOnchain);
        a.intent_id = "eit_pretend".to_string();
        a.audit_hash = Some("deadbeef".to_string());
        assert_eq!(canonical_intent_bytes(&a), canonical_intent_bytes(&b));
    }
}
