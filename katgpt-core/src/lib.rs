//! # katgpt-core
//!
//! Local neuro-symbolic HeptaLayer micro-evaluator for the Edge-Alpha Tracer.
//!
//! This crate is the Brain Layer: a tiny seven-layer gated MLP that scores the
//! cross-market spread between a TxOdds reference line and an on-chain price,
//! and emits an [`heptalayer::Action::ExecuteHedge`] intent when the spread
//! delta breaches a learned, EMA-adaptive threshold.
//!
//! It is intentionally dependency-light (only `serde`) so it compiles cleanly
//! to both native and `wasm32-unknown-unknown`, and so its entire decision
//! surface is unit-testable without a Workers runtime.
//!
//! ## Layout
//!
//! | Module      | Responsibility                                                    |
//! |-------------|-------------------------------------------------------------------|
//! | [`math`]    | Deterministic PRNG, sigmoid gate, EMA, helpers.                   |
//! | [`heptalayer`] | Architecture, per-market brain, domain types, decision logic.  |
//! | [`encoding`] | Canonical byte encoding for cross-crate audit hashing.          |
//! | [`personality`] | (`personality_composition` feature) Risk-persona composition. |
//!
//! This file is index-only: module declarations and re-exports.

#![cfg_attr(not(test), deny(missing_debug_implementations))]
#![forbid(unsafe_code)]

pub mod encoding;
pub mod heptalayer;
pub mod math;

#[cfg(feature = "personality_composition")]
pub mod personality;

// Primary public surface — flat re-exports so callers write `katgpt_core::MarketBrain`
// rather than digging through module paths.
pub use encoding::canonical_intent_bytes;
pub use heptalayer::{
    Action, AuditSnapshot, BrainState, Decision, HedgeIntent, HedgeSide, HeptaLayerComposition,
    MarketBrain, MarketPacket, RiskParams, DEFAULT_SEED, HIDDEN_DIM, HISTORY_LEN, INPUT_DIM,
    LAYERS, LAYER_DIMS, OUTPUT_DIM,
};

#[cfg(feature = "personality_composition")]
pub use personality::{persona_composition, RiskPersona};
