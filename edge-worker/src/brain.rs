//! Layer 2 — Brain adapter: wires the Worker's transport layer (config + cache)
//! onto `katgpt-core`'s pure neuro-symbolic evaluator.
//!
//! This module contains **no** network and **no** async. It is the synchronous
//! hinge of the pipeline: given a [`MarketPacket`] and an [`EdgeConfig`], it
//! touches the in-isolate memory cache exactly once (see [`crate::state`]),
//! runs one HeptaLayer forward pass, applies the symbolic decision rule, and
//! returns the [`Decision`] plus an un-hashed [`HedgeIntent`] payload.
//!
//! The split of responsibilities between the persona and the runtime risk knobs
//! is deliberate and worth calling out honestly:
//!
//! * **`cfg.persona`** biases the *neural architecture* — it is what
//!   [`MemoryCache::market_or_create`] feeds into `MarketBrain::with_persona`,
//!   offsetting the output-layer biases so an aggressive persona lowers the
//!   learned threshold and a defensive persona raises it.
//! * **`cfg.risk`** (loaded from env vars) configures the *symbolic decision
//!   rule* that runs on top of the network — gate floor, safety margin, EMA
//!   feedback rate, size cap.
//!
//! So a deployment can swap the neural sensitivity class via `PERSONA` *and*
//! fine-tune the decision rule via `TAU_MIN` / `GATE_FLOOR` / … independently.
//! Neither axis is ignored; they govern different layers of the neuro-symbolic
//! stack.

use katgpt_core::{Decision, HedgeIntent, HedgeSide, MarketPacket};
use worker::Result;

use crate::config::EdgeConfig;
use crate::state::with_cache;
use crate::types::{EvaluateRequest, EvaluateResponse};

// ---------------------------------------------------------------------------
// Input normalisation
// ---------------------------------------------------------------------------

/// Convert an inbound [`EvaluateRequest`] into the domain [`MarketPacket`] the
/// brain consumes.
///
/// `default_ts_ms` is the edge-side wall clock (`worker::Date::now()`); it is
/// only used when the caller did not supply a feeder timestamp, so the brain
/// always sees a concrete `ts_ms` for audit ordering and replay protection.
#[inline]
#[must_use]
pub fn request_to_packet(req: &EvaluateRequest, default_ts_ms: u64) -> MarketPacket {
    MarketPacket {
        market_id: req.market_id.clone(),
        txodds_line: req.txodds_line,
        onchain_line: req.onchain_line,
        ts_ms: Some(req.ts_ms.unwrap_or(default_ts_ms)),
    }
}

// ---------------------------------------------------------------------------
// Core evaluation entry points
// ---------------------------------------------------------------------------

/// Evaluate one packet and build its (un-hashed) intent in a single cache
/// closure.
///
/// This is the primary Brain-Layer entry point used by the pipeline. Doing the
/// evaluate + build-intent in one synchronous cache closure guarantees:
///
/// 1. The `RefCell` borrow never crosses an `.await` (the cache rule).
/// 2. The intent's `nonce` is exactly the brain's post-evaluation `tick_count`,
///    which matches the replay-protection contract documented in
///    [`katgpt_core::HedgeIntent`].
///
/// The returned intent has empty `intent_id` and `None` audit_hash — the
/// Execution Intent Layer (blake3 + KV + relayer) fills those, so the core
/// stays free of hashing/networking concerns.
pub fn evaluate_and_build_intent(
    packet: &MarketPacket,
    cfg: &EdgeConfig,
) -> Result<(Decision, HedgeIntent)> {
    with_cache(|cache| {
        // Get-or-create the warm brain for this market. The persona biases the
        // architecture; the runtime risk knobs come from `cfg.risk`.
        let entry = cache.market_or_create(&packet.market_id, cfg.persona);

        // Forward pass + symbolic rule + EMA/adapt feedback for the next tick.
        let decision = entry.brain.evaluate(packet, &cfg.risk);
        entry.last_decision = Some(decision.clone());

        // Build the on-chain intent payload (nonce == post-eval tick_count).
        let intent = entry
            .brain
            .build_intent(&decision, packet, &cfg.solana_program_id);

        Ok((decision, intent))
    })
}

/// Evaluate one packet and return only the [`Decision`].
///
/// Thin wrapper over [`evaluate_and_build_intent`] for callers (e.g. the
/// `/evaluate` endpoint) that don't need the intent payload. The evaluation
/// still updates the cache (warm brain, adapted bias, last_decision), so this
/// is **not** a side-effect-free read.
pub fn evaluate_packet(packet: &MarketPacket, cfg: &EdgeConfig) -> Result<Decision> {
    let (decision, _intent) = evaluate_and_build_intent(packet, cfg)?;
    Ok(decision)
}

// ---------------------------------------------------------------------------
// Transport mapping
// ---------------------------------------------------------------------------

/// Project a [`Decision`] into the JSON [`EvaluateResponse`] the HTTP layer
/// returns. Pure / allocation-free apart from the two cloned strings.
#[inline]
#[must_use]
pub fn decision_to_response(market_id: &str, decision: &Decision) -> EvaluateResponse {
    EvaluateResponse {
        market_id: market_id.to_string(),
        spread_delta: decision.spread_delta,
        threshold: decision.threshold,
        gate: decision.gate,
        action: if decision.execute {
            "EXECUTE_HEDGE"
        } else {
            "HOLD"
        }
        .to_string(),
        side: hedge_side_label(decision.side).to_string(),
        size: decision.size,
    }
}

/// Stable wire label for a [`HedgeSide`]. Kept here (rather than on the variant
/// in the core crate) so the core has no opinion about transport casing.
#[inline]
#[must_use]
pub fn hedge_side_label(side: HedgeSide) -> &'static str {
    // Delegate to the canonical core encoding so there is a single source of
    // truth for the wire label (the relayer re-derives audit hashes from it).
    side.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EdgeConfig;
    use katgpt_core::{RiskParams, RiskPersona};

    // A minimal `EdgeConfig` built without touching the Workers `Env`. We only
    // need the fields the brain reads (persona + risk + program id), so the
    // secret/URL fields are filled with harmless placeholders.
    fn test_cfg(persona: RiskPersona) -> EdgeConfig {
        EdgeConfig {
            txline_stream_url: "https://example.invalid/sse".to_string(),
            txline_token: None,
            txline_api_token: None,
            // The auth URL is derived from the stream URL at config build time;
            // mirror that derivation here so the test cfg stays realistic.
            txline_auth_url: crate::config::derive_txline_auth_url("https://example.invalid/sse"),
            // Tests don't exercise the network path; use the default timeout so
            // the field's presence doesn't bias any brain-level assertion.
            txline_poll_timeout_ms: crate::config::DEFAULT_TXLINE_POLL_TIMEOUT_MS,
            solana_intent_broker_url: None,
            solana_program_id: "prog-test".to_string(),
            // Plan 002: default to the relayer path; brain tests never exercise
            // the signer, so the worker-path bindings stay unset (record-only).
            sign_mode: crate::config::SignMode::Relayer,
            solana_rpc_url: None,
            relayer_seed: None,
            persona,
            risk: RiskParams::default(),
        }
    }

    fn packet(tx: f64, on: f64) -> MarketPacket {
        MarketPacket {
            market_id: "test-br-arg".to_string(),
            txodds_line: tx,
            onchain_line: on,
            ts_ms: Some(1234),
        }
    }

    // Reset the global cache between tests so they don't observe each other's
    // warm brains / adapted biases. (`reset_cache` is cheap and isolate-local.)
    fn reset() {
        crate::state::reset_cache();
    }

    #[test]
    fn request_to_packet_defaults_missing_timestamp() {
        let req = EvaluateRequest {
            market_id: "m1".into(),
            txodds_line: 2.0,
            onchain_line: 2.1,
            ts_ms: None,
        };
        let p = request_to_packet(&req, 9999);
        assert_eq!(p.ts_ms, Some(9999));
    }

    #[test]
    fn request_to_packet_preserves_feeder_timestamp() {
        let req = EvaluateRequest {
            market_id: "m1".into(),
            txodds_line: 2.0,
            onchain_line: 2.1,
            ts_ms: Some(42),
        };
        let p = request_to_packet(&req, 9999);
        assert_eq!(p.ts_ms, Some(42));
    }

    #[test]
    fn evaluate_packet_returns_finite_decision_and_updates_cache() {
        reset();
        let cfg = test_cfg(RiskPersona::Balanced);
        let d = evaluate_packet(&packet(2.0, 2.1), &cfg).expect("evaluate");
        assert!(d.spread_delta.is_finite());
        assert!(d.threshold.is_finite());
        assert!(d.gate.is_finite());
        // The cache must now hold a warm entry for this market.
        let view = crate::state::snapshot_state();
        assert_eq!(view.markets.len(), 1);
        assert_eq!(view.markets[0].market_id, "test-br-arg");
        assert!(view.markets[0].tick_count >= 1);
        reset();
    }

    #[test]
    fn evaluate_is_deterministic_for_fresh_isolate() {
        reset();
        let cfg = test_cfg(RiskPersona::Balanced);
        let d1 = evaluate_packet(&packet(2.0, 2.05), &cfg).expect("evaluate");
        reset();
        let d2 = evaluate_packet(&packet(2.0, 2.05), &cfg).expect("evaluate");
        // Two fresh brains on identical input ⇒ identical verdict.
        assert_eq!(d1, d2);
        reset();
    }

    #[test]
    fn evaluate_and_build_intent_carries_decision_fields() {
        reset();
        let cfg = test_cfg(RiskPersona::Aggressive);
        let p = packet(2.0, 2.4);
        let (decision, intent) = evaluate_and_build_intent(&p, &cfg).expect("evaluate+intent");

        assert!((intent.spread_delta - decision.spread_delta).abs() < 1e-12);
        assert!((intent.threshold - decision.threshold).abs() < 1e-12);
        assert!((intent.gate - decision.gate).abs() < 1e-12);
        assert_eq!(intent.market_id, p.market_id);
        assert_eq!(intent.target_program_id, "prog-test");
        assert_eq!(intent.ts_ms, 1234);
        // intent_id / audit_hash are filled by the execution layer, not here.
        assert!(intent.intent_id.is_empty());
        assert!(intent.audit_hash.is_none());
        // After exactly one evaluate, nonce == tick_count == 1.
        assert_eq!(intent.nonce, 1);
        reset();
    }

    #[test]
    fn nonce_advances_monotonically_across_ticks() {
        reset();
        let cfg = test_cfg(RiskPersona::Balanced);
        let p = packet(2.0, 2.1);

        let (_, i1) = evaluate_and_build_intent(&p, &cfg).expect("tick1");
        let (_, i2) = evaluate_and_build_intent(&p, &cfg).expect("tick2");
        let (_, i3) = evaluate_and_build_intent(&p, &cfg).expect("tick3");

        assert_eq!(i1.nonce, 1);
        assert_eq!(i2.nonce, 2);
        assert_eq!(i3.nonce, 3);
        reset();
    }

    #[test]
    fn execute_hedge_fires_and_finalizes_through_execution_layer() {
        // Closes the "brain never produced EXECUTE_HEDGE" gap (the original
        // smoke test HOLDed at spread 0.2 vs threshold ~0.2144). This test
        // exercises the full brain → intent → finalize_intent chain at the
        // edge-worker layer (everything verifiable without the Workers Env;
        // the KV/broker dispatch in `execute_intent` remains a wrangler-only
        // concern by design).
        reset();
        // Mirror the proven katgpt-core fixture: gate_floor=0 collapses the
        // symbolic rule to a pure threshold test, tau_max=0.05 makes the
        // network very sensitive, and the Aggressive persona further biases
        // the output layer toward a lower learned threshold.
        let cfg = EdgeConfig {
            persona: RiskPersona::Aggressive,
            risk: RiskParams {
                gate_floor: 0.0,
                tau_max: 0.05,
                ..RiskParams::default()
            },
            ..test_cfg(RiskPersona::Aggressive)
        };
        // Warm the brain on calm data so the EMA / delta history settle — a
        // cold brain on a single spike can produce a noisy gate.
        for _ in 0..32 {
            let calm = MarketPacket {
                market_id: "m-spike".into(),
                txodds_line: 2.00,
                onchain_line: 2.00,
                ts_ms: Some(1),
            };
            let _ = evaluate_and_build_intent(&calm, &cfg).expect("warmup");
        }
        // Now a large mispricing: |2.00 − 2.50| = 0.5, far past any threshold
        // the sensitive band can produce.
        let spike = MarketPacket {
            market_id: "m-spike".into(),
            txodds_line: 2.00,
            onchain_line: 2.50,
            ts_ms: Some(2),
        };
        let (decision, mut intent) =
            evaluate_and_build_intent(&spike, &cfg).expect("spike evaluate");

        // Brain verdict: EXECUTE_HEDGE with a non-zero, capped size.
        assert!(
            decision.execute,
            "expected EXECUTE_HEDGE on spread 0.5, got HOLD (threshold={:.4}, gate={:.4})",
            decision.threshold, decision.gate
        );
        assert!(decision.spread_delta > 0.4);
        assert!(
            decision.size > 0.0,
            "EXECUTE_HEDGE must carry a non-zero size"
        );
        // txodds (2.00) < onchain (2.50) ⇒ on-chain outcome is expensive ⇒
        // hedge sells it: ShortOnchain.
        assert_eq!(decision.side, katgpt_core::HedgeSide::ShortOnchain);

        // The raw brain-layer intent has no audit_hash yet (the execution
        // layer fills it). finalize_intent is the pure blake3 step that
        // `execute_intent` runs before any KV / broker I/O.
        assert!(intent.intent_id.is_empty());
        assert!(intent.audit_hash.is_none());
        assert_eq!(intent.action, katgpt_core::Action::ExecuteHedge);

        crate::execution::finalize_intent(&mut intent);

        // Content-addressing is now complete: eit_-prefixed id, 64-char hex
        // blake3 digest, and the hash is the suffix of the id (by design).
        assert!(intent.intent_id.starts_with("eit_"));
        let hash = intent.audit_hash.as_ref().expect("audit_hash set");
        assert_eq!(hash.len(), 64, "blake3 hex digest is 64 chars");
        assert!(
            intent.intent_id.ends_with(hash),
            "intent_id must be the digest prefixed with eit_"
        );
        reset();
    }

    #[test]
    fn distinct_markets_get_independent_warm_brains() {
        reset();
        let cfg = test_cfg(RiskPersona::Balanced);

        let pa = MarketPacket {
            market_id: "m-a".into(),
            txodds_line: 2.0,
            onchain_line: 2.3,
            ts_ms: Some(1),
        };
        let pb = MarketPacket {
            market_id: "m-b".into(),
            txodds_line: 2.0,
            onchain_line: 2.0,
            ts_ms: Some(1),
        };

        // Evaluate each market exactly once. Each must get its own warm brain
        // with tick_count == 1 — proving per-market brains are independent, not
        // sharing a single evaluator that double-counts across markets.
        let _ = evaluate_packet(&pa, &cfg).expect("evaluate a");
        let _ = evaluate_packet(&pb, &cfg).expect("evaluate b");

        let view = crate::state::snapshot_state();
        assert_eq!(view.markets.len(), 2, "both markets should be cached");

        let a = view
            .markets
            .iter()
            .find(|m| m.market_id == "m-a")
            .expect("m-a cached");
        let b = view
            .markets
            .iter()
            .find(|m| m.market_id == "m-b")
            .expect("m-b cached");

        assert_eq!(a.tick_count, 1, "m-a evaluated once");
        assert_eq!(b.tick_count, 1, "m-b evaluated once");
        // m-b saw an even market (tx == on) ⇒ no execute ⇒ HOLD label.
        assert_eq!(b.last_action, "HOLD");
        reset();
    }

    #[test]
    fn decision_to_response_maps_execute_and_side() {
        let decision = Decision {
            spread_delta: 0.25,
            threshold: 0.1,
            gate: 0.9,
            execute: true,
            side: HedgeSide::LongOnchain,
            size: 42.0,
        };
        let resp = decision_to_response("m1", &decision);
        assert_eq!(resp.market_id, "m1");
        assert!((resp.spread_delta - 0.25).abs() < 1e-12);
        assert_eq!(resp.action, "EXECUTE_HEDGE");
        assert_eq!(resp.side, "LONG_ONCHAIN");
        assert!((resp.size - 42.0).abs() < 1e-12);

        let hold = Decision {
            execute: false,
            side: HedgeSide::ShortOnchain,
            ..decision
        };
        let resp2 = decision_to_response("m1", &hold);
        assert_eq!(resp2.action, "HOLD");
        assert_eq!(resp2.side, "SHORT_ONCHAIN");
    }

    #[test]
    fn hedge_side_label_is_stable() {
        assert_eq!(hedge_side_label(HedgeSide::LongOnchain), "LONG_ONCHAIN");
        assert_eq!(hedge_side_label(HedgeSide::ShortOnchain), "SHORT_ONCHAIN");
    }
}
