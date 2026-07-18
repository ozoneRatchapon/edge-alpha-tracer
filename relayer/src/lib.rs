//! # relayer
//!
//! Off-chain signer / submitter for the Edge-Alpha Tracer.
//!
//! The edge worker is *view-only* with respect to the chain: it content-addresses
//! a [`HedgeIntent`] with blake3 and POSTs it to this relayer, but never holds a
//! Solana keypair. This crate is the other half of that contract — it receives
//! the intent over HTTP, **re-derives the audit hash** to prove the intent was
//! not tampered with in transit, then signs and broadcasts the on-chain hedge.
//!
//! ## Layout
//!
//! | Module         | Responsibility                                                |
//! |----------------|---------------------------------------------------------------|
//! | [`types`]      | `RelayerError` / `RelayerResult` (the crate's typed error surface). |
//! | [`verify`]     | blake3 audit-hash re-derivation — the security boundary.     |
//! | [`instruction`]| Map a verified intent onto a pure Solana `Instruction`.      |
//! | [`signer`]     | Load the relayer keypair from the environment (never embedded). |
//! | [`submit`]     | Orchestrate verify → build → sign → broadcast for one intent. |
//! | [`config`]     | Typed env bindings (`RELAYER_RPC_URL`, `RELAYER_BIND`, ...). |
//! | [`server`]     | axum HTTP intake: `POST /intent`, `GET /healthz`, `GET /readyz`. |
//!
//! ## Security boundary
//!
//! [`verify::verify_intent`] is the single point that decides whether a remote
//! intent reaches the signer. It re-derives the blake3 digest over the canonical
//! byte encoding shared via `katgpt_core::canonical_intent_bytes` and refuses
//! anything whose claimed `audit_hash` does not match. The relayer never trusts
//! the edge node's transport — it trusts only the math it can reproduce itself.
//!
//! This file is index-only: module declarations and re-exports.

#![cfg_attr(not(test), deny(missing_debug_implementations))]
#![forbid(unsafe_code)]

pub mod config;
pub mod instruction;
pub mod server;
pub mod signer;
pub mod submit;
pub mod types;
pub mod verify;

// Primary public surface — flat re-exports so callers write `relayer::submit`
// rather than digging through module paths.
pub use config::RelayerConfig;
pub use instruction::{build_instruction, ExecuteHedgeArgs, HEDGE_DISCRIMINATOR};
pub use server::{build_router, build_state, ServerState};
pub use signer::{load_keypair, load_signer};
pub use submit::{submit, submit_with_client, SubmitOutcome};
pub use types::{RelayerError, RelayerResult};
pub use verify::{rederive_audit_hash, verify_intent};
