//! Risk-personality composition — the `personality_composition` feature.
//!
//! When this feature is enabled, a [`RiskPersona`] can be *composed onto* a
//! shared [`HeptaLayerComposition`] to pre-tune it for a named trading stance,
//! instead of every caller hand-rolling [`RiskParams`] and bias offsets.
//!
//! "Composition" here is literal: [`persona_composition`] clones the base
//! architecture and offsets the two output-layer biases (`z_tau`, `z_gate`) by a
//! persona-specific amount. A more *aggressive* persona pushes `z_tau` down
//! (more sensitive threshold) and `z_gate` up (more confident); a *defensive*
//! persona does the reverse. [`RiskPersona::params`] additionally returns the
//! matching runtime knobs (gate floor, safety margin, EMA/adapt rates, size
//! cap) so the persona governs both the network's start-of-life bias and the
//! symbolic decision rule that runs on top of it.
//!
//! This keeps the core honest: the personality is a deterministic, auditable
//! transform of the architecture + params, not a opaque "AI mood".

use serde::{Deserialize, Serialize};

use crate::heptalayer::{HeptaLayerComposition, MarketBrain, RiskParams, LAYERS};

/// Named risk stances that can be composed onto a HeptaLayer architecture.
///
/// Order is intentional (most → least aggressive) so casting from a `u8` index,
/// telemetry bucketing, etc. behave sensibly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RiskPersona {
    /// Tight threshold, high confidence floor, larger size cap. Fires often.
    Aggressive,
    /// The conservative default; mirrors [`RiskParams::default`].
    Balanced,
    /// Wide threshold, low confidence, small size cap. Fires rarely.
    Defensive,
}

impl RiskPersona {
    /// Stable, human-readable persona name (matches the serde variant).
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            RiskPersona::Aggressive => "AGGRESSIVE",
            RiskPersona::Balanced => "BALANCED",
            RiskPersona::Defensive => "DEFENSIVE",
        }
    }

    /// Runtime risk knobs for this persona.
    ///
    /// These are the values the caller should pass into
    /// [`MarketBrain::evaluate`] alongside a brain built with
    /// [`MarketBrain::with_persona`].
    #[must_use]
    pub fn params(self) -> RiskParams {
        match self {
            RiskPersona::Aggressive => RiskParams {
                tau_min: 0.02,
                tau_max: 0.28,
                gate_floor: 0.50,
                safety_margin: 0.02,
                ema_alpha: 0.28,
                adapt_lr: 0.08,
                max_hedge_size: 400.0,
            },
            RiskPersona::Balanced => RiskParams::default(),
            RiskPersona::Defensive => RiskParams {
                tau_min: 0.05,
                tau_max: 0.45,
                gate_floor: 0.74,
                safety_margin: 0.08,
                ema_alpha: 0.12,
                adapt_lr: 0.03,
                max_hedge_size: 120.0,
            },
        }
    }

    /// Pre-sigmoid bias offset applied to the `z_tau` output neuron.
    ///
    /// Negative ⇒ lower effective threshold ⇒ more sensitive (aggressive).
    /// Positive ⇒ higher effective threshold ⇒ less sensitive (defensive).
    #[inline]
    #[must_use]
    const fn tau_bias_offset(self) -> f64 {
        match self {
            RiskPersona::Aggressive => -0.8,
            RiskPersona::Balanced => 0.0,
            RiskPersona::Defensive => 0.9,
        }
    }

    /// Pre-sigmoid bias offset applied to the `z_gate` output neuron.
    ///
    /// Positive ⇒ higher baseline confidence (aggressive).
    /// Negative ⇒ lower baseline confidence (defensive).
    #[inline]
    #[must_use]
    const fn gate_bias_offset(self) -> f64 {
        match self {
            RiskPersona::Aggressive => 0.5,
            RiskPersona::Balanced => 0.0,
            RiskPersona::Defensive => -0.6,
        }
    }
}

impl Default for RiskPersona {
    /// The default persona is the conservative [`RiskPersona::Balanced`], so
    /// opting into personality composition never silently raises risk.
    #[inline]
    fn default() -> Self {
        RiskPersona::Balanced
    }
}

/// Compose a [`RiskPersona`] onto a base architecture.
///
/// Returns a *new* [`HeptaLayerComposition`] (the input is untouched) whose
/// output-layer biases are offset by the persona. Weights, residual gain and
/// seed are preserved, so two brains built from the same base + different
/// personas still share the same underlying decision geometry — only their
/// start-of-life sensitivity differs.
///
/// This is the operation referenced by the spec's
/// `personality_composition` feature flag.
#[must_use]
pub fn persona_composition(
    base: &HeptaLayerComposition,
    persona: RiskPersona,
) -> HeptaLayerComposition {
    let mut tuned = base.clone();
    // The output layer is the last of the seven; row 0 is tau, row 1 is gate.
    let last = LAYERS - 1;
    if tuned.biases[last].len() >= 2 {
        tuned.biases[last][0] += persona.tau_bias_offset();
        tuned.biases[last][1] += persona.gate_bias_offset();
    }
    tuned
}

/// Persona-aware construction for [`MarketBrain`].
///
/// This is an inherent `impl` (permitted in any module within the crate). It
/// exists *only* under the `personality_composition` feature so callers that
/// don't opt in are not tempted to reach for it.
impl MarketBrain {
    /// Build a per-market brain whose architecture has been pre-tuned for
    /// `persona`. Pair the result with [`RiskPersona::params`] at evaluation
    /// time for a fully persona-consistent brain.
    #[must_use]
    pub fn with_persona(base: &HeptaLayerComposition, persona: RiskPersona) -> Self {
        let tuned = persona_composition(base, persona);
        Self::from_composition(&tuned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heptalayer::{HedgeSide, MarketPacket};

    fn packet(tx: f64, on: f64) -> MarketPacket {
        MarketPacket {
            market_id: "fifa-wc-br-arg".into(),
            txodds_line: tx,
            onchain_line: on,
            ts_ms: Some(1),
        }
    }

    #[test]
    fn personas_have_distinct_params() {
        let a = RiskPersona::Aggressive.params();
        let b = RiskPersona::Balanced.params();
        let d = RiskPersona::Defensive.params();
        assert_ne!(a, b);
        assert_ne!(b, d);
        assert_ne!(a, d);
        // Monotonic risk sizing: aggressive cap > balanced > defensive.
        assert!(a.max_hedge_size > b.max_hedge_size);
        assert!(b.max_hedge_size > d.max_hedge_size);
    }

    #[test]
    fn persona_composition_offsets_only_output_biases() {
        let base = HeptaLayerComposition::default_composition();
        let tuned = persona_composition(&base, RiskPersona::Aggressive);
        // Weights unchanged.
        assert_eq!(tuned.weights, base.weights);
        assert_eq!(tuned.residual_gain, base.residual_gain);
        assert_eq!(tuned.seed, base.seed);
        // Interior biases unchanged.
        for layer in 0..LAYERS - 1 {
            assert_eq!(tuned.biases[layer], base.biases[layer]);
        }
        // Output biases shifted by the persona offsets.
        let last = LAYERS - 1;
        let tau_diff = tuned.biases[last][0] - base.biases[last][0];
        let gate_diff = tuned.biases[last][1] - base.biases[last][1];
        assert!((tau_diff - RiskPersona::Aggressive.tau_bias_offset()).abs() < 1e-12);
        assert!((gate_diff - RiskPersona::Aggressive.gate_bias_offset()).abs() < 1e-12);
    }

    #[test]
    fn balanced_persona_is_identity_composition() {
        let base = HeptaLayerComposition::default_composition();
        let tuned = persona_composition(&base, RiskPersona::Balanced);
        assert_eq!(base, tuned);
    }

    #[test]
    fn aggressive_persona_fires_more_easily_than_defensive() {
        let base = HeptaLayerComposition::default_composition();

        let mut aggressive = MarketBrain::with_persona(&base, RiskPersona::Aggressive);
        let mut defensive = MarketBrain::with_persona(&base, RiskPersona::Defensive);

        let ap = RiskPersona::Aggressive.params();
        let dp = RiskPersona::Defensive.params();

        // Warm both brains on calm data so recurrent state settles comparably.
        for _ in 0..32 {
            aggressive.evaluate(&packet(2.00, 2.00), &ap);
            defensive.evaluate(&packet(2.00, 2.00), &dp);
        }

        // A moderate mispricing: should be more likely to trip the aggressive brain.
        let mut agg_fires = 0u32;
        let mut def_fires = 0u32;
        for _ in 0..16 {
            let da = aggressive.evaluate(&packet(2.00, 2.18), &ap);
            let dd = defensive.evaluate(&packet(2.00, 2.18), &dp);
            agg_fires += u32::from(da.execute);
            def_fires += u32::from(dd.execute);
        }
        assert!(
            agg_fires >= def_fires,
            "aggressive ({agg_fires}) should fire at least as often as defensive ({def_fires})"
        );
    }

    #[test]
    fn with_persona_preserves_independent_adaptation() {
        // Two brains with the same persona but different markets must adapt
        // independently — per-market bias drift must not bleed across them.
        let base = HeptaLayerComposition::default_composition();
        let params = RiskPersona::Balanced.params();

        let mut a = MarketBrain::with_persona(&base, RiskPersona::Balanced);
        let b = MarketBrain::with_persona(&base, RiskPersona::Balanced);

        let a_start = a.composition().biases[LAYERS - 1][0];
        let b_start = b.composition().biases[LAYERS - 1][0];

        for _ in 0..32 {
            a.evaluate(&packet(2.0, 2.4), &params);
        }
        // b sees no traffic.
        let a_end = a.composition().biases[LAYERS - 1][0];
        let b_end = b.composition().biases[LAYERS - 1][0];

        assert!((a_end - a_start).abs() > 1e-6, "a should have adapted");
        assert!(
            (b_end - b_start).abs() < 1e-12,
            "b must be untouched by a's adaptation"
        );
    }

    #[test]
    fn persona_name_matches_serde_variant() {
        let json = serde_json::to_string(&RiskPersona::Aggressive).expect("serialize");
        assert_eq!(json, "\"AGGRESSIVE\"");
        assert_eq!(RiskPersona::Aggressive.name(), "AGGRESSIVE");
    }

    #[test]
    fn persona_ordering_is_aggressive_first() {
        assert!(RiskPersona::Aggressive < RiskPersona::Balanced);
        assert!(RiskPersona::Balanced < RiskPersona::Defensive);
    }

    #[test]
    fn build_intent_through_persona_brain_uses_decision_side() {
        let base = HeptaLayerComposition::default_composition();
        let mut brain = MarketBrain::with_persona(&base, RiskPersona::Defensive);
        let params = RiskPersona::Defensive.params();
        let decision = brain.evaluate(&packet(2.5, 2.0), &params);
        let intent = brain.build_intent(&decision, &packet(2.5, 2.0), "prog");
        // txodds >= onchain ⇒ LongOnchain regardless of persona.
        assert_eq!(intent.side, HedgeSide::LongOnchain);
    }
}
