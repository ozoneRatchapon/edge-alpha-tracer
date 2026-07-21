//! Phase 1 — Solana instruction data builder for the worker-resident signer port.
//!
//! This module mirrors the *data* portion of `relayer::instruction::build_instruction`
//! (`relayer/src/instruction.rs`) — i.e. the bytes that become an on-chain
//! `Instruction`'s `data` field. It is pure and deterministic: identical `intent`
//! yields identical bytes, native and wasm. The account-key table, PDA derivation,
//! and message wire format land in Phase 2 ([`super::pda`], [`super::wire`]); the
//! signer does not enter until Phase 3 ([`super::tx`]).
//!
//! # Byte-parity contract
//!
//! For any fixed `HedgeIntent`, [`build_instruction_data`] MUST return the same
//! bytes as `relayer::instruction::build_instruction(intent, pubkey)?.data`.
//! The pubkey is *not* a parameter here because Solana instruction `data` is
//! opaque to the signer — the relayer pubkey only affects the account metas and
//! the message header, which the worker assembles in Phase 2. The cross-crate
//! byte-parity test lives in `tests/onchain_byteparity.rs` (Plan 002 T11).
//!
//! # Discriminator
//!
//! [`HEDGE_DISCRIMINATOR`] is the first 8 bytes of `sha256("global:execute_hedge")`,
//! verbatim from the relayer and the on-chain Anchor program. Renaming the
//! on-chain method breaks the wire contract. The three-way pin (constant ==
//! `sha2` digest == relayer == on-chain) is asserted in T11.

use borsh::BorshSerialize;
use katgpt_core::{Action, HedgeIntent, HedgeSide};

/// The first 8 bytes of `sha256("global:execute_hedge")` — the Anchor method
/// discriminator the on-chain `execute_hedge` handler dispatches on.
///
/// Verbatim copy of `relayer::instruction::HEDGE_DISCRIMINATOR` (and the
/// on-chain program's constant). Renaming the on-chain method breaks this
/// contract: the program would no longer route the instruction to `execute_hedge`.
/// Pinned three ways in `tests/onchain_byteparity.rs` (Plan 002 T11): this
/// constant == native `sha2::digest("global:execute_hedge")[..8]` == relayer's
/// constant == the on-chain program's.
pub const HEDGE_DISCRIMINATOR: [u8; 8] = [0x36, 0x47, 0x69, 0xe9, 0x2a, 0x97, 0x9a, 0x6e];

/// PDA seed prefix for the on-chain `HedgePosition` account.
///
/// Verbatim copy of `relayer::instruction::HEDGE_PDA_SEED` AND the on-chain
/// `HEDGE_SEED` constant. The full seed vector is `[HEDGE_PDA_SEED, args.hash]`
/// where `args.hash = blake3(intent_id)` (see risk R1 in Plan 002) — the raw
/// `intent_id` string is 68 bytes and exceeds Solana's 32-byte-per-seed cap.
/// All three (worker, relayer, on-chain) MUST agree; the byte-parity suite pins
/// this in T11.
pub const HEDGE_PDA_SEED: &[u8] = b"hedge";

/// Worker-side typed errors for instruction construction.
///
/// Mirrors the relevant variants of `relayer::error::RelayerError` without
/// pulling the relayer crate into the wasm payload. Distinct variants let the
/// byte-parity suite and the Phase 5 dispatch path log the failure mode
/// precisely (e.g. a HOLD tick reaching the builder is a logic bug; a NaN size
/// is a degenerate brain output).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionError {
    /// The intent's `action` is not `EXECUTE_HEDGE`. The builder never emits a
    /// hedge instruction for a HOLD tick (defense-in-depth alongside the
    /// brain's own action gate).
    NotExecuteHedge { action: String },
    /// A numeric field failed a sanity check (non-finite, negative, out of
    /// range). These are degenerate brain outputs that would round-trip through
    /// Borsh but explode on-chain arithmetic.
    InvalidField(String),
    /// Borsh serialization of [`ExecuteHedgeArgs`] failed. In practice this is
    /// infallible on a `Vec<u8>` writer, but the variant exists for completeness.
    Serialize(String),
}

impl std::fmt::Display for InstructionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotExecuteHedge { action } => {
                write!(f, "expected action EXECUTE_HEDGE, got {action}")
            }
            Self::InvalidField(msg) => write!(f, "invalid intent field: {msg}"),
            Self::Serialize(msg) => write!(f, "borsh serialize failed: {msg}"),
        }
    }
}

impl std::error::Error for InstructionError {}

/// Borsh mirror of `hedge_program::ExecuteHedgeArgs`.
///
/// Same fields, same order, same types as `relayer::instruction::ExecuteHedgeArgs`
/// and the on-chain Anchor struct — the wire layout the on-chain
/// `#[derive(BorshDeserialize)]` deserializes. Field order is the contract;
/// reordering here silently breaks parity with the program.
#[derive(Debug, Clone, PartialEq, BorshSerialize)]
pub struct ExecuteHedgeArgs {
    /// Opaque content-addressed intent id (`eit_<blake3>`), for on-chain logs.
    pub intent_id: String,
    /// Market this hedge settles (`intent.market_id`), for on-chain indexing.
    pub market_id: String,
    /// Hedge direction as a `u8` enum tag (see [`side_tag`]).
    pub side: u8,
    /// Notional hedge size, in the brain layer's native units.
    pub size: f64,
    /// Spread delta that triggered the hedge, for on-chain telemetry.
    pub spread_delta: f64,
    /// Gated threshold that fired, for on-chain telemetry.
    pub threshold: f64,
    /// Confidence gate at firing time, for on-chain telemetry.
    pub gate: f64,
    /// Monotonic per-brain nonce (replay protection at the relayer layer).
    pub nonce: u64,
    /// Wall-clock milliseconds from the edge node.
    pub ts_ms: u64,
    /// blake3(`intent_id`) — the 32-byte PDA seed material for `hedge_position`.
    ///
    /// The raw `intent_id` string is 68 bytes (`eit_` + 64-char blake3 hex),
    /// which exceeds Solana's 32-byte-per-seed cap: `find_program_address` finds
    /// no viable bump for any over-length seed. Re-hashing to 32 bytes stays
    /// unique (blake3 is collision-resistant) and within the limit. The on-chain
    /// program seeds on this same field (`args.hash`), so both sides derive the
    /// identical PDA. See Plan 002 risk R1.
    pub hash: [u8; 32],
}

/// Build the on-chain `Instruction::data` for one verified intent.
///
/// Returns [`HEDGE_DISCRIMINATOR`] followed by the Borsh-serialized
/// [`ExecuteHedgeArgs`] — the exact layout the on-chain `execute_hedge` handler
/// deserializes. Pure and deterministic: identical `intent` ⇒ identical bytes,
/// byte-for-byte with `relayer::instruction::build_instruction(intent, _).data`.
///
/// # Why no `relayer_pubkey` parameter
///
/// Solana instruction `data` is opaque to the signer — the relayer pubkey only
/// enters the message at the account-key table + PDA derivation stage (Phase 2,
/// [`super::pda`] and [`super::wire`]). The plan's draft signature included a
/// `relayer_pubkey_bytes` param; it was dropped here because it would be dead
/// weight (and trip `clippy::needless_pass_by_value` / unused-argument lints).
///
/// # Errors
/// - [`InstructionError::NotExecuteHedge`] if `intent.action != EXECUTE_HEDGE`.
/// - [`InstructionError::InvalidField`] if any numeric field fails the sanity
///   check (non-finite size, negative notional, gate out of `[0,1]`, etc.).
/// - [`InstructionError::Serialize`] if Borsh serialization fails (infallible
///   in practice on a `Vec<u8>` writer).
///
/// # Panics
/// Never.
pub fn build_instruction_data(intent: &HedgeIntent) -> Result<Vec<u8>, InstructionError> {
    // Defense-in-depth alongside the brain's action gate: a caller that skips
    // verification (e.g. a future dry-run path) cannot accidentally build a
    // hedge instruction for a HOLD tick.
    if intent.action != Action::ExecuteHedge {
        return Err(InstructionError::NotExecuteHedge {
            action: intent.action.as_str().to_string(),
        });
    }

    validate_intent_fields(intent)?;

    // PDA seed material: the 32-byte blake3 digest, NOT the raw 68-byte
    // intent_id string (Plan 002 risk R1). The on-chain program's
    // `seeds = [HEDGE_SEED, args.hash]` constraint uses this same value.
    let hash = *blake3::hash(intent.intent_id.as_bytes()).as_bytes();

    let args = ExecuteHedgeArgs {
        intent_id: intent.intent_id.clone(),
        market_id: intent.market_id.clone(),
        side: side_tag(intent.side),
        size: intent.size,
        spread_delta: intent.spread_delta,
        threshold: intent.threshold,
        gate: intent.gate,
        nonce: intent.nonce,
        ts_ms: intent.ts_ms,
        hash,
    };

    // Discriminator first, then Borsh-serialized args — the layout the
    // on-chain `execute_hedge` handler deserializes.
    let mut data = Vec::with_capacity(HEDGE_DISCRIMINATOR.len() + 128);
    data.extend_from_slice(&HEDGE_DISCRIMINATOR);
    args.serialize(&mut data)
        .map_err(|e| InstructionError::Serialize(format!("{e}")))?;

    Ok(data)
}

/// Sanity-check the numeric fields of an intent before building an instruction.
///
/// These checks are not the security boundary (that is the audit-hash
/// re-derivation in the relayer's `verify` layer); they are a defense against
/// degenerate brain outputs slipping through — e.g. a `NaN` size that would
/// round-trip through Borsh but explode the on-chain arithmetic. Ported
/// verbatim from `relayer::instruction::validate_intent_fields`.
fn validate_intent_fields(intent: &HedgeIntent) -> Result<(), InstructionError> {
    if !intent.size.is_finite() {
        return Err(InstructionError::InvalidField(format!(
            "size is not finite: {}",
            intent.size
        )));
    }
    if intent.size < 0.0 {
        return Err(InstructionError::InvalidField(format!(
            "size is negative: {}",
            intent.size
        )));
    }
    if !intent.spread_delta.is_finite() {
        return Err(InstructionError::InvalidField(format!(
            "spread_delta is not finite: {}",
            intent.spread_delta
        )));
    }
    if !intent.threshold.is_finite() {
        return Err(InstructionError::InvalidField(format!(
            "threshold is not finite: {}",
            intent.threshold
        )));
    }
    if !intent.gate.is_finite() || !(0.0..=1.0).contains(&intent.gate) {
        return Err(InstructionError::InvalidField(format!(
            "gate out of [0,1]: {}",
            intent.gate
        )));
    }
    Ok(())
}

/// Encode a [`HedgeSide`] as a stable on-chain `u8` enum tag.
///
/// Borsh does not derive for foreign types, so we map manually. The tag values
/// are part of the wire contract with the on-chain program — flipping them is a
/// breaking change to the deployed `hedge_program`. Verbatim port of
/// `relayer::instruction::side_tag`.
#[inline]
#[must_use]
pub fn side_tag(side: HedgeSide) -> u8 {
    match side {
        HedgeSide::LongOnchain => 0,
        HedgeSide::ShortOnchain => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_intent() -> HedgeIntent {
        HedgeIntent {
            intent_id: "eit_abc".to_string(),
            market_id: "market-1".to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.31,
            threshold: 0.12,
            gate: 0.88,
            side: HedgeSide::ShortOnchain,
            size: 175.0,
            // `target_program_id` does not affect `data` — only the account-key
            // table built in Phase 2. Any base58-shaped placeholder is fine here;
            // T11's byte-parity fixtures carry the real devnet program id.
            target_program_id: "TestProgram111111111111111111111111111111111".to_string(),
            nonce: 42,
            ts_ms: 1_700_000_000_000,
            audit_hash: None,
        }
    }

    #[test]
    fn build_instruction_data_starts_with_discriminator() {
        let intent = valid_intent();
        let data = build_instruction_data(&intent).expect("valid intent builds");
        assert_eq!(
            &data[..HEDGE_DISCRIMINATOR.len()],
            &HEDGE_DISCRIMINATOR,
            "instruction data must lead with the discriminator"
        );
    }

    #[test]
    fn build_instruction_data_is_pure() {
        // Identical inputs ⇒ identical bytes — the byte-parity precondition.
        let mut a = valid_intent();
        let b = valid_intent();
        let d1 = build_instruction_data(&a).expect("valid");
        let d2 = build_instruction_data(&b).expect("valid");
        assert_eq!(d1, d2, "deterministic for identical intents");

        // Mutating a field changes the bytes (sanity for the determinism claim).
        a.size = 200.0;
        let d3 = build_instruction_data(&a).expect("valid");
        assert_ne!(d1, d3, "different intent yields different data");
    }

    #[test]
    fn build_instruction_data_rejects_hold_action() {
        let mut intent = valid_intent();
        intent.action = Action::Hold;
        let err = build_instruction_data(&intent).unwrap_err();
        assert_eq!(
            err,
            InstructionError::NotExecuteHedge {
                action: "HOLD".to_string()
            }
        );
    }

    #[test]
    fn build_instruction_data_rejects_nan_size() {
        let mut intent = valid_intent();
        intent.size = f64::NAN;
        assert!(matches!(
            build_instruction_data(&intent).unwrap_err(),
            InstructionError::InvalidField(_)
        ));
    }

    #[test]
    fn build_instruction_data_rejects_negative_size() {
        let mut intent = valid_intent();
        intent.size = -1.0;
        assert!(matches!(
            build_instruction_data(&intent).unwrap_err(),
            InstructionError::InvalidField(_)
        ));
    }

    #[test]
    fn build_instruction_data_rejects_infinite_spread_delta() {
        let mut intent = valid_intent();
        intent.spread_delta = f64::INFINITY;
        assert!(matches!(
            build_instruction_data(&intent).unwrap_err(),
            InstructionError::InvalidField(_)
        ));
    }

    #[test]
    fn build_instruction_data_rejects_out_of_range_gate() {
        let mut intent = valid_intent();
        intent.gate = 1.5;
        assert!(matches!(
            build_instruction_data(&intent).unwrap_err(),
            InstructionError::InvalidField(_)
        ));
    }

    #[test]
    fn side_tag_is_stable() {
        assert_eq!(side_tag(HedgeSide::LongOnchain), 0);
        assert_eq!(side_tag(HedgeSide::ShortOnchain), 1);
    }

    #[test]
    fn hedge_discriminator_is_the_known_anchor_value() {
        // Self-contained regression guard against an accidental edit of the
        // constant (the literal form a typo would corrupt).
        assert_eq!(
            HEDGE_DISCRIMINATOR,
            [0x36, 0x47, 0x69, 0xe9, 0x2a, 0x97, 0x9a, 0x6e]
        );
    }

    #[test]
    fn hedge_discriminator_matches_sha256_of_anchor_method_name() {
        // Three-way pin (Plan 002 T11): HEDGE_DISCRIMINATOR MUST equal the first
        // 8 bytes of `sha256("global:execute_hedge")` — the Anchor method
        // discriminator the on-chain `execute_hedge` handler dispatches on. The
        // constant is also byte-identical to `relayer::instruction::HEDGE_DISCRIMINATOR`
        // (verbatim copy) and the on-chain program's; this native `sha2` digest
        // closes the third leg. Renaming the on-chain method breaks the wire
        // contract, and this test is what surfaces a stale constant at `cargo
        // test` time rather than at on-chain rejection time.
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(b"global:execute_hedge");
        let digest = hasher.finalize();
        assert_eq!(
            &HEDGE_DISCRIMINATOR[..],
            &digest[..8],
            "discriminator must equal sha256(\"global:execute_hedge\")[..8]"
        );
    }

    #[test]
    fn hedge_pda_seed_matches_the_relayer_and_on_chain_constant() {
        // Verbatim from `relayer::instruction::HEDGE_PDA_SEED` and the on-chain
        // `HEDGE_SEED`. Drift here silently derives a different PDA.
        assert_eq!(HEDGE_PDA_SEED, b"hedge");
    }

    #[test]
    fn args_hash_is_the_blake3_digest_not_the_raw_intent_id() {
        // Plan 002 risk R1: the PDA seed material must be blake3(intent_id),
        // not the raw 68-byte string. Assert the builder embeds the digest.
        let intent = valid_intent();
        let data = build_instruction_data(&intent).expect("valid");

        let expected_hash = blake3::hash(intent.intent_id.as_bytes());
        // The data layout is `8 (discriminator) ++ borsh(args)`, and `hash` is
        // the FINAL field of `ExecuteHedgeArgs`, so it is the trailing 32 bytes.
        let args_tail = &data[HEDGE_DISCRIMINATOR.len()..];
        let embedded_hash = &args_tail[args_tail.len() - 32..];
        assert_eq!(embedded_hash, expected_hash.as_bytes());
    }

    fn read_borsh_u32(buf: &mut &[u8]) -> u32 {
        let (head, tail) = buf.split_at(4);
        *buf = tail;
        u32::from_le_bytes(head.try_into().expect("4 bytes"))
    }

    fn read_borsh_string(buf: &mut &[u8]) -> String {
        let len = read_borsh_u32(buf) as usize;
        let (head, tail) = buf.split_at(len);
        let s = String::from_utf8(head.to_vec()).expect("valid utf-8");
        *buf = tail;
        s
    }

    fn read_borsh_u8(buf: &mut &[u8]) -> u8 {
        let (head, tail) = buf.split_at(1);
        *buf = tail;
        head[0]
    }

    fn read_borsh_f64(buf: &mut &[u8]) -> f64 {
        let (head, tail) = buf.split_at(8);
        *buf = tail;
        f64::from_le_bytes(head.try_into().expect("8 bytes"))
    }

    fn read_borsh_u64(buf: &mut &[u8]) -> u64 {
        let (head, tail) = buf.split_at(8);
        *buf = tail;
        u64::from_le_bytes(head.try_into().expect("8 bytes"))
    }

    #[test]
    fn instruction_data_round_trips_through_borsh_args() {
        // Walk the data buffer field-by-field to lock the wire layout against
        // the relayer/oracle order. A field-order drift here would fail on the
        // first byte-parity fixture (T11) — but catching it as a unit test is
        // cheaper and more localised.
        let intent = valid_intent();
        let data = build_instruction_data(&intent).expect("valid intent builds");

        let mut reader = &data[..];
        // discriminator
        assert_eq!(&reader[..HEDGE_DISCRIMINATOR.len()], HEDGE_DISCRIMINATOR);
        reader = &reader[HEDGE_DISCRIMINATOR.len()..];

        // args, in declared (wire) order
        assert_eq!(read_borsh_string(&mut reader), intent.intent_id);
        assert_eq!(read_borsh_string(&mut reader), intent.market_id);
        assert_eq!(read_borsh_u8(&mut reader), side_tag(intent.side));
        assert_eq!(read_borsh_f64(&mut reader), intent.size);
        assert_eq!(read_borsh_f64(&mut reader), intent.spread_delta);
        assert_eq!(read_borsh_f64(&mut reader), intent.threshold);
        assert_eq!(read_borsh_f64(&mut reader), intent.gate);
        assert_eq!(read_borsh_u64(&mut reader), intent.nonce);
        assert_eq!(read_borsh_u64(&mut reader), intent.ts_ms);

        // trailing 32-byte hash (final field)
        assert_eq!(reader.len(), 32, "hash is the final field");
        let expected_hash = blake3::hash(intent.intent_id.as_bytes());
        assert_eq!(&reader[..32], expected_hash.as_bytes());

        reader = &reader[32..];
        assert!(reader.is_empty(), "no trailing bytes after args");
    }
}
