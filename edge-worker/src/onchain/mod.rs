//! Worker-resident Solana signer port — the in-worker hedge execution path.
//!
//! This module implements the "sign + submit inside the Cloudflare Worker"
//! path laid out in Plan 002 (`.plans/002_worker_resident_signer_port.md`),
//! the green-lit follow-up to issue `.issues/003_worker_resident_signer_spike.md`
//! (Phase 0 ✅ COMPLETE — `crate::subtle` proved V8 SubtleCrypto produces
//! byte-identical RFC 8032 / Solana Ed25519 signatures).
//!
//! # What lives here
//!
//! The module is split into pure, phase-by-phase submodules so each one can be
//! byte-parity tested against the native `relayer` oracle (`relayer/src/{instruction,
//! submit}.rs`) and `solana-sdk` fixtures. The phase ordering matches Plan 002:
//!
//! - [`instruction`] (Phase 1): `HEDGE_DISCRIMINATOR`, `HEDGE_PDA_SEED`,
//!   the `ExecuteHedgeArgs` Borsh mirror, and `build_instruction_data` — the
//!   pure `(intent, relayer_pubkey_bytes) → instruction.data` builder.
//! - [`pda`] (Phase 2): `find_program_address` via SubtleCrypto `SHA-256`.
//! - [`wire`] (Phase 2): hand-rolled Solana v0-legacy message serialization
//!   (compact arrays + header + account key table + blockhash).
//! - [`tx`] (Phase 3): assemble + sign a full transaction in-worker.
//! - [`rpc`] (Phase 4): JSON-RPC `getLatestBlockhash` + `sendTransaction`
//!   over `worker::Fetch`, fire-and-forget broadcast.
//!
//! # Design boundaries (Plan 002 §2)
//!
//! - **No `solana-program` in wasm.** The wire format is hand-rolled (D2); only
//!   `ExecuteHedgeArgs` uses the `borsh` crate (D3), to avoid a silent byte
//!   mismatch with the on-chain Anchor deserializer on the two `String` fields.
//! - **PDA derivation uses SubtleCrypto `SHA-256`** (D4), surfaced as
//!   `crate::subtle::sha256`. One streaming sha256 per bump iteration, worst
//!   case 256 iterations (bump 255 → 0).
//! - **`HEDGE_DISCRIMINATOR` is hardcoded** (D5) — it equals
//!   `sha256("global:execute_hedge")[..8]`; renaming the on-chain method breaks
//!   the wire contract. The byte-parity test pins it three ways (constant ==
//!   native `sha2` digest == relayer's constant == on-chain's).
//! - **Fire-and-forget broadcast** (D7): no commitment polling, mirroring the
//!   relayer's `submit_with_client` behaviour.
//!
//! # Production boundary (honest)
//!
//! This path is the **free-tier / dev / demo** mode (`SIGN_MODE=worker`). The
//! native `relayer` on Fly.io remains the mainnet default (`SIGN_MODE=relayer`,
//! D1) because a Worker secret has no process boundary between the brain and
//! the signer (D8 / risk R5). The seam is one `match` in
//! `crate::execution::send_to_broker`; the relayer HTTP path stays byte-untouched.
//!
//! Submodules are added per Plan 002's phase ordering. The index below grows as
//! each phase lands — see the plan's task list (T1–T15) for the build order.

// --- Phase index ----------------------------------------------------------
// Submodules register here as each phase of Plan 002 lands.

/// Phase 1 — pure instruction `data` builder (discriminator + `ExecuteHedgeArgs`
/// Borsh mirror). Byte-parity tested against `relayer::instruction`.
pub mod instruction;

/// Phase 2 — Solana PDA derivation via SubtleCrypto `SHA-256`. Byte-parity
/// pinned against a `solana-sdk` fixture (bump 255; Q1 curve-check deviation
/// documented in the module).
pub mod pda;

/// Phase 2 — hand-rolled Solana legacy message wire format (compact-u16
/// arrays + header + account keys + blockhash + instruction). Byte-parity
/// pinned against a `solana-sdk` `Message::serialize` fixture.
pub mod wire;

/// Phase 3 — assemble + sign the full wire transaction (signature compact-array
/// ++ message). Pure `assemble_transaction` byte-pinned natively; the async
/// `build_signed_transaction` signs via `crate::subtle` (spike-proven parity).
pub mod tx;

/// Phase 4 — Solana JSON-RPC client (`getLatestBlockhash` + `sendTransaction`)
/// over `worker::Fetch`, fire-and-forget broadcast. Pure response parsers
/// fixture-tested natively; the async fetch wrappers run under a JS runtime.
pub mod rpc;

/// T14 (Plan 002 §7) — CPU-budget accounting for the worker-resident signer
/// path. Pure stage-delta + threshold-gate logic, unit-testable natively; the
/// `worker::Date::now()` capture lives in `crate::execution::dispatch_in_worker`.
pub mod cpu_budget;
