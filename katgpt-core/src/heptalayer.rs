//! HeptaLayer neuro-symbolic micro-evaluator — the "katgpt-rs" Brain Layer.
//!
//! This module is the entire reason the project exists: instead of a 2–3 second
//! round-trip to a centralised AI service, the edge node runs a tiny 7-layer
//! gated MLP *locally* to score the cross-market spread and emit an
//! [`Action::ExecuteHedge`] intent when the spread delta exceeds a learned,
//! EMA-adaptive threshold.
//!
//! Design notes (kept honest, not oversold):
//!
//! * **"HeptaLayer"** = exactly seven dense layers with widths
//!   `[5, 8, 8, 8, 8, 8, 8, 2]` (seven weight tensors between eight activation
//!   vectors). Every layer's activation is the logistic sigmoid — the
//!   "sigmoid-gated" non-linearity from the spec.
//! * **"Neuro-symbolic"** = the seven-layer stack produces two scalars
//!   (an adaptive threshold `τ` and a confidence `gate`); a crisp symbolic rule
//!   (`delta > τ·(1+safety) ∧ gate ≥ gate_floor`) then flips the
//!   [`Action::ExecuteHedge`] intent. The neural part adapts the threshold; the
//!   symbolic part makes the decision auditable.
//! * **"Micro-transformer layout"** = one residual skip connection carries the
//!   raw spread-delta feature from the input around the penultimate hidden
//!   layer into the output layer's input, plus a recurrent EMA context vector
//!   is fed back as an input feature. There is no multi-head attention here —
//!   calling it a transformer would be an overclaim; it is a *residual, gated,
//!   recurrent micro-MLP*. The naming in the spec is honoured, the capability
//!   is not.
//! * **"EMA learning feedback rate"** = each tick performs one online gradient
//!   step on the threshold-producing output bias, scaled by `adapt_lr`, so the
//!   gate tracks the local delta regime without any batch training.
//!
//! The only dependency is `serde` (for serialising intents/snapshots over the
//! wire). All maths is deterministic and reproducible across native and
//! `wasm32-unknown-unknown`.

use serde::{Deserialize, Serialize};

use crate::math::{clamp_unit, ema, lerp, sigmoid, sigmoid_deriv_from_z, variance, SplitMix64};

// ---------------------------------------------------------------------------
// Architecture constants
// ---------------------------------------------------------------------------

/// Number of input features:
/// `[txodds_norm, onchain_norm, delta_norm, ema_delta_norm, volatility_norm]`.
pub const INPUT_DIM: usize = 5;

/// Hidden-vector width for every interior layer.
pub const HIDDEN_DIM: usize = 8;

/// Output width: `[z_tau, z_gate]` (pre-sigmoid pre-activations).
pub const OUTPUT_DIM: usize = 2;

/// The "Hepta" in HeptaLayer: exactly seven dense layers.
pub const LAYERS: usize = 7;

/// Width of every activation vector in order, layer transitions included.
/// `LAYERS + 1` nodes => `LAYERS` edges => seven weight tensors.
pub const LAYER_DIMS: [usize; LAYERS + 1] = [
    INPUT_DIM, HIDDEN_DIM, HIDDEN_DIM, HIDDEN_DIM, HIDDEN_DIM, HIDDEN_DIM, HIDDEN_DIM, OUTPUT_DIM,
];

/// Deterministic seed for the default composition. Weights are reproducible
/// across targets (hex chars only so the literal is valid).
pub const DEFAULT_SEED: u64 = 0xED9E_A1FA_7ACE;

/// Rolling window of recent spread deltas used for the volatility proxy.
pub const HISTORY_LEN: usize = 16;

// Feature-normalisation scales. Decimal odds typically live in ~[1.0, 11.0];
// cross-market deltas in ~[0.0, 0.5]; volatility (variance of deltas) smaller.
const ODDS_SCALE: f64 = 10.0;
const DELTA_SCALE: f64 = 0.5;
const VOL_SCALE: f64 = 0.25;

// ---------------------------------------------------------------------------
// Domain types (pure — no worker / transport concerns live here)
// ---------------------------------------------------------------------------

/// One TxLINE → on-chain observation pair for a single match loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketPacket {
    /// Unique tracking identifier for the active match loop.
    pub market_id: String,
    /// Premium ultra-low-latency reference baseline odds from TxOdds.
    pub txodds_line: f64,
    /// Current price aggregate pulled from active Solana prediction layers.
    pub onchain_line: f64,
    /// Wall-clock milliseconds from the feeder (worker fills this from
    /// `worker::Date::now()`; `None` is tolerated for unit tests).
    #[serde(default)]
    pub ts_ms: Option<u64>,
}

/// The only two action intents the Brain Layer can flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Action {
    /// Spread delta breached the gated threshold: dispatch a defensive hedge.
    ExecuteHedge,
    /// Within tolerance: hold position, only refresh audit/cache state.
    Hold,
}

impl Action {
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Action::ExecuteHedge => "EXECUTE_HEDGE",
            Action::Hold => "HOLD",
        }
    }
}

/// Direction of the hedge on the on-chain leg, derived from the sign of
/// `txodds_line - onchain_line`. If TxOdds is richer than on-chain, the
/// on-chain outcome is cheap → go long it, and vice-versa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HedgeSide {
    /// `txodds_line >= onchain_line` — buy the on-chain outcome.
    LongOnchain,
    /// `txodds_line < onchain_line` — sell the on-chain outcome.
    ShortOnchain,
}

impl HedgeSide {
    /// Stable uppercase wire label for the hedge direction.
    ///
    /// This is the canonical encoding used by [`canonical_intent_bytes`] and
    /// must remain byte-identical across crates and targets: any consumer that
    /// re-derives an audit hash (the edge worker at finalize time, the relayer
    /// at verify time) reads this exact string.
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            HedgeSide::LongOnchain => "LONG_ONCHAIN",
            HedgeSide::ShortOnchain => "SHORT_ONCHAIN",
        }
    }
}

/// The brain's verdict for one packet. Fully deterministic given the brain's
/// internal state and the supplied [`RiskParams`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    /// `|txodds_line - onchain_line|` — the raw mispricing magnitude.
    pub spread_delta: f64,
    /// Gated, EMA-adaptive threshold `τ` produced by the HeptaLayer stack.
    pub threshold: f64,
    /// Confidence gate `∈ (0,1)` produced by the HeptaLayer stack.
    pub gate: f64,
    /// `true` iff the symbolic rule fired → [`Action::ExecuteHedge`].
    pub execute: bool,
    /// Direction the hedge would take (populated even on `Hold` for telemetry).
    pub side: HedgeSide,
    /// Notional size, `0.0` when `execute == false`.
    pub size: f64,
}

/// Tunable risk knobs. Defaults encode a conservative hedge persona; the
/// `personality_composition` feature layer above can swap these wholesale.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskParams {
    /// Lower bound the learned threshold is mapped into.
    pub tau_min: f64,
    /// Upper bound the learned threshold is mapped into.
    pub tau_max: f64,
    /// Minimum confidence gate required to fire [`Action::ExecuteHedge`].
    pub gate_floor: f64,
    /// Extra dead-band above `τ` (fractional) to avoid flicker around the edge.
    pub safety_margin: f64,
    /// Exponential moving average feedback rate for the recurrent delta
    /// context `∈ (0,1]`.
    pub ema_alpha: f64,
    /// Online learning rate for the threshold-bias adaptation step.
    pub adapt_lr: f64,
    /// Hard cap on notional hedge size per intent.
    pub max_hedge_size: f64,
}

impl Default for RiskParams {
    fn default() -> Self {
        Self {
            tau_min: 0.03,
            tau_max: 0.35,
            gate_floor: 0.62,
            safety_margin: 0.04,
            ema_alpha: 0.18,
            adapt_lr: 0.05,
            max_hedge_size: 250.0,
        }
    }
}

/// Per-market recurrent state carried between ticks. The worker caches one of
/// these per `market_id` in its memory layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainState {
    /// EMA of recent spread deltas — the recurrent context feature.
    pub ema_delta: f64,
    /// Rolling window of deltas feeding the volatility proxy.
    #[serde(default)]
    pub delta_history: Vec<f64>,
    /// Last pre-activation of the threshold output neuron (for the gradient
    /// step in [`MarketBrain::adapt`]).
    #[serde(default)]
    pub last_z_tau: f64,
    /// Number of ticks this brain has observed.
    #[serde(default)]
    pub tick_count: u64,
}

impl Default for BrainState {
    fn default() -> Self {
        Self {
            ema_delta: 0.0,
            delta_history: Vec::with_capacity(HISTORY_LEN),
            last_z_tau: 0.0,
            tick_count: 0,
        }
    }
}

/// Cryptographic intent payload emitted by the Execution Intent Layer. The
/// `intent_id` / `audit_hash` are filled by the worker (blake3) after the brain
/// produces the verdict, so the core stays free of hashing dependencies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeIntent {
    /// Content-addressed id (blake3 hex), filled by the worker.
    #[serde(default)]
    pub intent_id: String,
    pub market_id: String,
    pub action: Action,
    pub spread_delta: f64,
    pub threshold: f64,
    pub gate: f64,
    pub side: HedgeSide,
    pub size: f64,
    /// Target Solana program id the relayer should hand the intent to.
    pub target_program_id: String,
    /// Monotonic per-brain nonce (replay protection for the relayer).
    pub nonce: u64,
    pub ts_ms: u64,
    /// blake3 hex of the canonical audit snapshot, filled by the worker.
    #[serde(default)]
    pub audit_hash: Option<String>,
}

/// Immutable audit footprint snapshot, written before the memory cache is
/// updated so the trail survives a crash mid-hedge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditSnapshot {
    #[serde(default)]
    pub intent_id: String,
    pub market_id: String,
    pub action: Action,
    pub spread_delta: f64,
    pub threshold: f64,
    pub gate: f64,
    pub ts_ms: u64,
    #[serde(default)]
    pub audit_hash: Option<String>,
}

impl AuditSnapshot {
    /// Build the audit view of an intent (used when persisting the trail).
    #[must_use]
    pub fn from_intent(intent: &HedgeIntent) -> Self {
        Self {
            intent_id: intent.intent_id.clone(),
            market_id: intent.market_id.clone(),
            action: intent.action,
            spread_delta: intent.spread_delta,
            threshold: intent.threshold,
            gate: intent.gate,
            ts_ms: intent.ts_ms,
            audit_hash: intent.audit_hash.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// HeptaLayer composition — the architecture (weights + biases)
// ---------------------------------------------------------------------------

/// The seven-layer gated-MLP architecture. Weights are initialised deterministically
/// from a seed; biases start at zero and the threshold-producing bias is then
/// adapted online by [`MarketBrain::adapt`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeptaLayerComposition {
    /// `weights[layer][out_row][in_col]`.
    pub weights: Vec<Vec<Vec<f64>>>,
    /// `biases[layer][out_row]`.
    pub biases: Vec<Vec<f64>>,
    /// Gain on the residual skip from the raw delta feature into the output
    /// layer's input — the "micro-transformer" residual connection.
    pub residual_gain: f64,
    /// Seed this composition was initialised from.
    pub seed: u64,
}

impl HeptaLayerComposition {
    /// Build a fresh composition from `seed` using Xavier-scaled Gaussian
    /// initialisation. Identical seed ⇒ bit-identical weights on every target.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed);
        let mut weights = Vec::with_capacity(LAYERS);
        let mut biases = Vec::with_capacity(LAYERS);

        for layer in 0..LAYERS {
            let in_dim = LAYER_DIMS[layer];
            let out_dim = LAYER_DIMS[layer + 1];
            // Xavier/Glorot-style std keeps early-life activations out of
            // sigmoid saturation so the online gradient step has signal.
            let std = (1.0 / in_dim as f64).sqrt();

            let mut w = Vec::with_capacity(out_dim);
            let mut b = Vec::with_capacity(out_dim);
            for _ in 0..out_dim {
                let mut row = vec![0.0; in_dim];
                rng.fill_normal(&mut row, 0.0, std);
                w.push(row);
                b.push(0.0);
            }
            weights.push(w);
            biases.push(b);
        }

        // Small, bounded residual gain so the skip is informative but cannot
        // dominate the penultimate hidden representation.
        let residual_gain = rng.next_normal(0.0, 0.05).clamp(-0.2, 0.2);

        Self {
            weights,
            biases,
            residual_gain,
            seed,
        }
    }

    /// Convenience: the default seed composition.
    #[must_use]
    pub fn default_composition() -> Self {
        Self::new(DEFAULT_SEED)
    }

    /// Total parameter count (weights + biases), useful for tests/telemetry.
    #[must_use]
    pub fn param_count(&self) -> usize {
        let w: usize = self
            .weights
            .iter()
            .map(|layer| layer.iter().map(|row| row.len()).sum::<usize>())
            .sum();
        let b: usize = self.biases.iter().map(|layer| layer.len()).sum::<usize>();
        w + b
    }

    /// Forward one layer: returns `(pre_activation z, post_activation sigmoid(z))`.
    fn forward_layer(&self, layer: usize, input: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let weights = &self.weights[layer];
        let biases = &self.biases[layer];
        debug_assert_eq!(
            weights.first().map(|r| r.len()).unwrap_or(0),
            input.len(),
            "layer {layer} input width mismatch"
        );

        let out_dim = weights.len();
        let mut z = Vec::with_capacity(out_dim);
        for (i, row) in weights.iter().enumerate() {
            let mut acc = biases[i];
            for (j, &xj) in input.iter().enumerate() {
                acc += row[j] * xj;
            }
            z.push(acc);
        }
        let post: Vec<f64> = z.iter().map(|&v| sigmoid(v)).collect();
        (z, post)
    }

    /// Run the full seven-layer forward pass and return the two output
    /// pre-activations `(z_tau, z_gate)`.
    pub fn forward(&self, input: &[f64]) -> (f64, f64) {
        debug_assert_eq!(input.len(), INPUT_DIM);
        let mut x: Vec<f64> = input.to_vec();
        // The raw delta feature, used for the residual skip.
        let delta_feature = input.get(2).copied().unwrap_or(0.0);

        // Layers 0..LAYERS-1 (six interior layers).
        for layer in 0..LAYERS - 1 {
            let (_, post) = self.forward_layer(layer, &x);
            x = post;
        }

        // Residual skip: carry the raw delta signal around the penultimate
        // hidden layer straight into the output layer's input. This is the
        // "micro-transformer" residual connection.
        if let Some(first) = x.first_mut() {
            *first += self.residual_gain * delta_feature;
        }

        let (z_out, _post_out) = self.forward_layer(LAYERS - 1, &x);
        (z_out[0], z_out[1])
    }
}

impl Default for HeptaLayerComposition {
    fn default() -> Self {
        Self::default_composition()
    }
}

// ---------------------------------------------------------------------------
// MarketBrain — composition + recurrent state, the per-match evaluator
// ---------------------------------------------------------------------------

/// One HeptaLayer evaluator per `market_id`. Owns its own (mutable) composition
/// copy so per-market online adaptation does not bleed across markets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketBrain {
    composition: HeptaLayerComposition,
    state: BrainState,
}

impl MarketBrain {
    /// Spawn a brain from a shared composition (clones the architecture so this
    /// brain can adapt its biases independently).
    #[must_use]
    pub fn from_composition(composition: &HeptaLayerComposition) -> Self {
        Self {
            composition: composition.clone(),
            state: BrainState::default(),
        }
    }

    /// Spawn a brain from the default composition.
    #[must_use]
    pub fn default_brain() -> Self {
        Self::from_composition(&HeptaLayerComposition::default_composition())
    }

    /// Borrow the recurrent state (read-only).
    #[must_use]
    pub fn state(&self) -> &BrainState {
        &self.state
    }

    /// Borrow the underlying composition (read-only).
    #[must_use]
    pub fn composition(&self) -> &HeptaLayerComposition {
        &self.composition
    }

    /// Build the normalised five-feature input vector.
    fn build_features(&self, packet: &MarketPacket, delta: f64) -> Vec<f64> {
        let txodds_n = (packet.txodds_line - 1.0) / ODDS_SCALE;
        let onchain_n = (packet.onchain_line - 1.0) / ODDS_SCALE;
        let delta_n = clamp_unit(delta / DELTA_SCALE);
        let ema_n = clamp_unit(self.state.ema_delta / DELTA_SCALE);
        let vol = variance(&self.state.delta_history);
        let vol_n = clamp_unit(vol / VOL_SCALE);
        vec![txodds_n, onchain_n, delta_n, ema_n, vol_n]
    }

    fn push_delta(&mut self, delta: f64) {
        self.state.delta_history.push(delta);
        let len = self.state.delta_history.len();
        if len > HISTORY_LEN {
            self.state.delta_history.drain(0..len - HISTORY_LEN);
        }
    }

    /// Online EMA-feedback adaptation of the threshold-producing output bias.
    ///
    /// Takes one gradient step that nudges `τ` toward the observed delta,
    /// correctly chain-ruled through the output sigmoid. This is the
    /// "Exponential Moving Average learning feedback rate" from the spec
    /// (`adapt_lr` is the step size; the EMA itself lives in the recurrent
    /// context feature).
    fn adapt(&mut self, observed_delta: f64, params: &RiskParams) {
        let z_tau = self.state.last_z_tau;
        let tau = lerp(params.tau_min, params.tau_max, sigmoid(z_tau));
        let error = observed_delta - tau;
        // d_tau / d_bias = (tau_max - tau_min) * sigmoid'(z_tau)
        let grad = (params.tau_max - params.tau_min) * sigmoid_deriv_from_z(z_tau);
        if grad.abs() > 1e-9 {
            // Loss = 0.5 * error^2; gradient w.r.t. bias = -error * grad;
            // gradient *descent* steps the bias opposite the gradient, which
            // here means bias += lr * error * grad (reduces |error|).
            let step = params.adapt_lr * error * grad;
            // Output layer is the last one; row 0 is tau, row 1 is gate.
            self.composition.biases[LAYERS - 1][0] += step;
        }
    }

    /// Evaluate one packet: run the HeptaLayer forward pass, apply the symbolic
    /// rule, then run the EMA/adaptation feedback for the next tick.
    ///
    /// Returns the [`Decision`] for *this* tick (computed from pre-adaptation
    /// state, so the verdict reflects what the brain knew at observation time).
    pub fn evaluate(&mut self, packet: &MarketPacket, params: &RiskParams) -> Decision {
        let delta = (packet.txodds_line - packet.onchain_line).abs();

        let features = self.build_features(packet, delta);
        let (z_tau, z_gate) = self.composition.forward(&features);
        self.state.last_z_tau = z_tau;

        let tau = lerp(params.tau_min, params.tau_max, sigmoid(z_tau));
        let gate = sigmoid(z_gate);

        // Symbolic decision rule.
        let effective_threshold = tau * (1.0 + params.safety_margin);
        let execute = delta > effective_threshold && gate >= params.gate_floor;
        let side = if packet.txodds_line >= packet.onchain_line {
            HedgeSide::LongOnchain
        } else {
            HedgeSide::ShortOnchain
        };

        let size = if execute {
            // Size scales with confidence and with how far past the threshold
            // the delta sits, hard-capped at the configured max.
            let intensity = clamp_unit(delta / tau.max(f64::MIN_POSITIVE));
            let raw = params.max_hedge_size * gate * intensity;
            raw.clamp(0.0, params.max_hedge_size)
        } else {
            0.0
        };

        // Recurrent feedback for the NEXT tick: adapt the threshold bias, then
        // roll the EMA context and delta history forward.
        self.adapt(delta, params);
        self.state.ema_delta = ema(self.state.ema_delta, delta, params.ema_alpha);
        self.push_delta(delta);
        self.state.tick_count = self.state.tick_count.saturating_add(1);

        Decision {
            spread_delta: delta,
            threshold: tau,
            gate,
            execute,
            side,
            size,
        }
    }

    /// Materialise the on-chain intent payload for a decision. The worker
    /// subsequently fills `intent_id` and `audit_hash` (blake3) and dispatches
    /// to the relayer only when `action == ExecuteHedge`.
    #[must_use]
    pub fn build_intent(
        &self,
        decision: &Decision,
        packet: &MarketPacket,
        program_id: &str,
    ) -> HedgeIntent {
        HedgeIntent {
            intent_id: String::new(),
            market_id: packet.market_id.clone(),
            action: if decision.execute {
                Action::ExecuteHedge
            } else {
                Action::Hold
            },
            spread_delta: decision.spread_delta,
            threshold: decision.threshold,
            gate: decision.gate,
            side: decision.side,
            size: decision.size,
            target_program_id: program_id.to_string(),
            nonce: self.state.tick_count,
            ts_ms: packet.ts_ms.unwrap_or(0),
            audit_hash: None,
        }
    }
}

impl Default for MarketBrain {
    fn default() -> Self {
        Self::default_brain()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(tx: f64, on: f64) -> MarketPacket {
        MarketPacket {
            market_id: "fifa-wc-br-arg".into(),
            txodds_line: tx,
            onchain_line: on,
            ts_ms: Some(1),
        }
    }

    #[test]
    fn composition_has_exactly_seven_layers_and_expected_widths() {
        let c = HeptaLayerComposition::default_composition();
        assert_eq!(c.weights.len(), LAYERS);
        assert_eq!(c.biases.len(), LAYERS);
        for layer in 0..LAYERS {
            assert_eq!(
                c.weights[layer].len(),
                LAYER_DIMS[layer + 1],
                "layer {layer} out-width"
            );
            assert_eq!(
                c.weights[layer][0].len(),
                LAYER_DIMS[layer],
                "layer {layer} in-width"
            );
        }
    }

    #[test]
    fn composition_is_deterministic_for_same_seed() {
        let a = HeptaLayerComposition::new(42);
        let b = HeptaLayerComposition::new(42);
        assert_eq!(a, b);
    }

    #[test]
    fn forward_returns_finite_pair() {
        let c = HeptaLayerComposition::default_composition();
        let (z_tau, z_gate) = c.forward(&[0.2, 0.15, 0.05, 0.0, 0.0]);
        assert!(z_tau.is_finite());
        assert!(z_gate.is_finite());
    }

    #[test]
    fn evaluate_is_deterministic_for_fresh_brain() {
        let params = RiskParams::default();
        let mut a = MarketBrain::default_brain();
        let mut b = MarketBrain::default_brain();
        let p = packet(2.10, 2.02);
        let d1 = a.evaluate(&p, &params);
        let d2 = b.evaluate(&p, &params);
        assert_eq!(d1, d2);
    }

    #[test]
    fn large_delta_fires_execute_hedge_when_gate_allows() {
        // Force a gate floor of zero so the symbolic rule reduces to a pure
        // threshold test, then feed a clearly mispriced packet.
        let params = RiskParams {
            gate_floor: 0.0,
            tau_max: 0.05, // very sensitive threshold band
            ..RiskParams::default()
        };

        let mut brain = MarketBrain::default_brain();
        // Warm the brain up on calm data so the EMA settles.
        for _ in 0..32 {
            brain.evaluate(&packet(2.00, 2.00), &params);
        }
        // Now a large spike.
        let d = brain.evaluate(&packet(2.00, 2.50), &params);
        assert!(d.spread_delta > 0.4);
        assert!(d.execute, "expected EXECUTE_HEDGE on large delta: {d:?}");
        assert!(d.size > 0.0);
        // txodds (2.00) < onchain (2.50) ⇒ the on-chain outcome is expensive,
        // so the hedge sells it: ShortOnchain.
        assert_eq!(d.side, HedgeSide::ShortOnchain);
    }

    #[test]
    fn hold_does_not_produce_size() {
        let params = RiskParams::default();
        let mut brain = MarketBrain::default_brain();
        let d = brain.evaluate(&packet(2.00, 2.005), &params);
        // Tiny delta — should not fire with default conservative params.
        if !d.execute {
            assert_eq!(d.size, 0.0);
        }
    }

    #[test]
    fn adapt_nudges_threshold_toward_observed_regime() {
        let params = RiskParams::default();
        let mut brain = MarketBrain::default_brain();
        let start_bias = brain.composition.biases[LAYERS - 1][0];
        // Feed a sustained high-delta regime; the bias should drift to push τ up.
        for _ in 0..64 {
            brain.evaluate(&packet(2.0, 2.4), &params);
        }
        let end_bias = brain.composition.biases[LAYERS - 1][0];
        assert!(
            (end_bias - start_bias).abs() > 1e-6,
            "bias should have moved"
        );
    }

    #[test]
    fn build_intent_carries_decision_and_nonce() {
        let params = RiskParams::default();
        let mut brain = MarketBrain::default_brain();
        let _ = brain.evaluate(&packet(2.0, 2.0), &params);
        let decision = brain.evaluate(&packet(2.0, 2.0), &params);
        let intent = brain.build_intent(&decision, &packet(2.0, 2.0), "prog123");
        assert_eq!(intent.market_id, "fifa-wc-br-arg");
        assert_eq!(intent.target_program_id, "prog123");
        assert!(intent.intent_id.is_empty());
        assert!(intent.audit_hash.is_none());
        // After two evaluates, tick_count is 2 → nonce is the count at build time.
        assert_eq!(intent.nonce, 2);
        assert_eq!(intent.action.as_str(), "HOLD");
    }

    #[test]
    fn history_window_is_capped() {
        let params = RiskParams::default();
        let mut brain = MarketBrain::default_brain();
        for _ in 0..(HISTORY_LEN * 4) {
            brain.evaluate(&packet(2.0, 2.1), &params);
        }
        assert!(brain.state().delta_history.len() <= HISTORY_LEN);
    }
}
