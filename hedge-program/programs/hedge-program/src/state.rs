//! On-chain state for the Edge-Alpha Tracer hedge program.
//!
//! # Wire contract with the off-chain relayer
//!
//! `ExecuteHedgeArgs` below is the **byte-for-byte Borsh mirror** of
//! `relayer::instruction::ExecuteHedgeArgs`. The relayer serializes its struct
//! verbatim (after the 8-byte Anchor discriminator) as the instruction data;
//! Anchor deserializes the same bytes into this struct here. Field order, field
//! types, and the lack of any padding MUST stay identical on both sides, or
//! `execute_hedge` will fail to deserialize. There is no version tag on the
//! wire — a silent mismatch just corrupts the read.

use anchor_lang::prelude::*;

/// Persistent record of one executed hedge intent.
///
/// Stored at a PDA seeded `[HEDGE_SEED, hash]` (see `constants::HEDGE_SEED`),
/// where `hash = blake3(intent_id)` is the 32-byte digest carried in
/// [`ExecuteHedgeArgs::hash`]. The raw `intent_id` string is 68 bytes
/// (`eit_` + 64-char blake3 hex), which exceeds Solana's 32-byte-per-seed cap
/// (`Pubkey::find_program_address` finds no viable bump for any over-length
/// seed), so the relayer and the program both seed on its 32-byte blake3
/// digest instead. This makes `execute_hedge` idempotent across replays: a
/// second submission of the same intent fails at `init` because the PDA already
/// exists — the on-chain half of the replay-protection the relayer also enforces
/// with its monotonic nonce.
#[account]
#[derive(InitSpace)]
pub struct HedgePosition {
    /// Content-addressed intent id (`eit_<blake3>`, 68 chars: `eit_` + 64-char
    /// hex digest). Mirrors the relayer arg; stored so the on-chain record can
    /// be cross-referenced with the edge audit trail by the same greppable key.
    #[max_len(96)]
    pub intent_id: String,
    /// Market this hedge settles (e.g. `fifa-wc-br-arg`). Mirrors the relayer
    /// arg; stored for on-chain per-market indexing.
    #[max_len(128)]
    pub market_id: String,
    /// Hedge direction enum tag: `0 = LongOnchain`, `1 = ShortOnchain`. MUST
    /// match `relayer::instruction::side_tag` exactly.
    pub side: u8,
    /// Notional hedge size, in the brain layer's native units. Kept as `f64`
    /// here to match the relayer wire format today. A future revision may
    /// redefine this as `u64` quanta (the relayer module docs already call this
    /// out); that change MUST be applied on both sides simultaneously since the
    /// raw bytes are shared.
    pub size: f64,
    /// Spread delta that triggered the hedge (on-chain telemetry).
    pub spread_delta: f64,
    /// Gated threshold that fired (on-chain telemetry).
    pub threshold: f64,
    /// Confidence gate at firing time, expected in `[0.0, 1.0]` (on-chain
    /// telemetry). The relayer validates this range before sending.
    pub gate: f64,
    /// Monotonic per-brain nonce (relayer-layer replay protection). No longer a
    /// PDA seed — the PDA is seeded on `hash` (blake3 of `intent_id`) instead.
    pub nonce: u64,
    /// Wall-clock milliseconds from the edge node at firing time.
    pub ts_ms: u64,
    /// blake3(`intent_id`) — the 32-byte PDA seed material. Cached on the
    /// account so a later instruction can re-derive this PDA without re-hashing
    /// the (68-byte, over-the-seed-cap) `intent_id` string.
    pub hash: [u8; 32],
    /// Relayer that signed and submitted this hedge. Recorded so the on-chain
    /// history is self-describing (which keeper executed it) and so a future
    /// authority gate can assert `relayer == ctx.accounts.relayer.key()`.
    pub relayer: Pubkey,
    /// Canonical bump seed for the account's PDA, cached so later instructions
    /// (e.g. a future `settle_position`) can re-derive the address without
    /// re-running `find_program_address`.
    pub bump: u8,
}

/// Instruction arguments for `execute_hedge`.
///
/// **Wire invariant:** this is the Borsh mirror of
/// `relayer::instruction::ExecuteHedgeArgs`. Same fields, same order, same
/// types. Do not reorder, add, remove, or retype a field here without making
/// the identical change in the relayer — the two structs are serialized over
/// the wire as raw Borsh with no version tag, so any drift silently breaks
/// deserialization.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq)]
pub struct ExecuteHedgeArgs {
    /// `eit_<blake3>` — content-addressed intent id.
    pub intent_id: String,
    /// Market this hedge settles (e.g. `fifa-wc-br-arg`).
    pub market_id: String,
    /// Hedge direction tag: `0 = LongOnchain`, `1 = ShortOnchain`.
    pub side: u8,
    /// Notional hedge size (brain-layer native units).
    pub size: f64,
    /// Spread delta that triggered the hedge.
    pub spread_delta: f64,
    /// Gated threshold that fired.
    pub threshold: f64,
    /// Confidence gate at firing time, in `[0.0, 1.0]`.
    pub gate: f64,
    /// Monotonic per-brain nonce (replay protection + PDA seed).
    pub nonce: u64,
    /// Wall-clock milliseconds from the edge node.
    pub ts_ms: u64,
    /// blake3(`intent_id`) — the 32-byte PDA seed material. The raw `intent_id`
    /// (68 bytes) exceeds Solana's 32-byte-per-seed cap, so both the relayer
    /// and this program seed on its 32-byte blake3 digest instead. MUST be the
    /// final field and match the relayer's `ExecuteHedgeArgs::hash` byte-for-byte
    /// (raw Borsh wire, no version tag).
    pub hash: [u8; 32],
}
