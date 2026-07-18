//! Map a verified [`HedgeIntent`] onto a Solana [`Instruction`].
//!
//! The on-chain hedge program is not deployed yet (no IDL, no address), so the
//! **program address** and **account layout** defined here are a documented
//! placeholder — reversible without touching any other relayer module. The
//! **instruction discriminator**, however, is now the real Anchor convention
//! for the `execute_hedge` method (see [`HEDGE_DISCRIMINATOR`]), so the relayer
//! is wire-compatible with a future Anchor program the moment one is deployed.
//! The contract this module *does* commit to, and which the rest of the crate
//! depends on, is narrower:
//!
//! 1. [`build_instruction`] is pure: same intent + relayer pubkey ⇒ identical
//!    instruction bytes. This lets the relayer unit-test the signing path
//!    against a fixture program id without a live RPC.
//! 2. The target program id is taken from `intent.target_program_id` (parsed
//!    from base58), so the edge node — not the relayer — selects which on-chain
//!    program a given market routes to.
//! 3. The relayer's own pubkey is the only signer in the account list; the
//!    relayer never signs on behalf of any other identity.
//!
//! ## Instruction discriminator
//!
//! Anchor prefixes instruction data with the first 8 bytes of
//! `sha256("global:<ix-name>")`. [`HEDGE_DISCRIMINATOR`] holds exactly that for
//! the `execute_hedge` method, so:
//!
//! - it is greppable in transaction inspectors;
//! - it matches the bytes a real Anchor `execute_hedge` handler will expect,
//!   so deploying that program needs no relayer change beyond the program id;
//! - a unit test recomputes it from the method name, so the literal cannot
//!   silently drift from the convention.
//!
//! ## Placeholder accounts
//!
//! A real hedge program will almost certainly need a hedge-position PDA, the
//! market account, and possibly a vault. Those accounts are program-specific
//! and cannot be guessed. We include only the two accounts we *can* name
//! correctly without the program: the relayer (signer + fee payer) and the
//! target program itself (executable). The on-chain program receives the rest
//! of its context via the instruction args.

#![forbid(unsafe_code)]

use borsh::BorshSerialize;
use katgpt_core::{Action, HedgeIntent, HedgeSide};
// solana-program 2.x exposes `Instruction` under `instruction::`, not at the
// crate root; `account_meta` builder is replaced by `AccountMeta::new` /
// `new_readonly`, which are the portable constructors across versions.
use solana_program::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
};

use crate::types::{RelayerError, RelayerResult};

/// Anchor instruction discriminator for the `execute_hedge` method.
///
/// The first 8 bytes of `sha256("global:execute_hedge")` — the exact prefix a
/// real Anchor program's `execute_hedge` handler will dispatch on, so the
/// relayer is wire-compatible with such a program the moment it is deployed.
/// Only `intent.target_program_id` still needs to point at the real address.
/// The value is recomputed from the method name by
/// `discriminator_matches_anchor_convention` so it cannot silently drift.
pub const HEDGE_DISCRIMINATOR: [u8; 8] = [0x36, 0x47, 0x69, 0xe9, 0x2a, 0x97, 0x9a, 0x6e];

/// Serialize an intent into the placeholder on-chain args layout.
///
/// Field order here is the wire order the on-chain program's
/// `#[derive(BorshDeserialize)]` struct must match. Every field that the
/// program needs to *act* on the hedge is included; `intent_id` / `audit_hash`
/// are passed through as opaque references so the on-chain handler can emit
/// them in its own logs for cross-referencing with the edge audit trail.
///
/// On-chain programs cannot use `f64` cheaply; the real program will likely
/// redefine `size` as a `u64` quantum count. Until that decision is made we
/// preserve the brain layer's native `f64` shape so the scaffold compiles and
/// the conversion lives in exactly one place when it is needed.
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
}

/// Build the Solana instruction for one verified intent.
///
/// # Purity
/// Same `(intent, relayer_pubkey)` ⇒ identical `Instruction`. No I/O, no
/// randomness, no clock. This is what lets the relayer sign and submit
/// deterministically, and what lets unit tests assert byte-stability.
///
/// # Errors
/// Returns [`RelayerError::BadProgramId`] if `intent.target_program_id` is not
/// valid base58, and [`RelayerError::InstructionBuild`] for any field-level
/// sanity failure (non-finite size, negative notional, etc.). These are
/// request errors (4xx): resending the same body fails identically.
///
/// # Panics
/// None. All fallible parsing goes through typed error variants.
// Note: no `#[must_use]` here — the return type `RelayerResult<Instruction>` is
// already `#[must_use]` (via `Result`), and adding the attribute would trip
// clippy::double_must_use.
pub fn build_instruction(
    intent: &HedgeIntent,
    relayer_pubkey: &Pubkey,
) -> RelayerResult<Instruction> {
    // The action gate also runs in `verify::verify_intent`, but we re-check
    // here so `build_instruction` is correct in isolation — a caller that
    // skips verification (e.g. a future dry-run path) cannot accidentally
    // build an instruction for a HOLD tick.
    if intent.action != Action::ExecuteHedge {
        return Err(RelayerError::NotExecuteHedge {
            action: intent.action.as_str().to_string(),
        });
    }

    validate_intent_fields(intent)?;

    let program_id = intent
        .target_program_id
        .parse::<Pubkey>()
        .map_err(RelayerError::BadProgramId)?;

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
    };

    // Discriminator first, then Borsh-serialized args — the layout the
    // placeholder on-line handler must deserialize against.
    let mut data = Vec::with_capacity(HEDGE_DISCRIMINATOR.len() + 128);
    data.extend_from_slice(&HEDGE_DISCRIMINATOR);
    args.serialize(&mut data)
        .map_err(|e| RelayerError::InstructionBuild(format!("borsh serialize failed: {e}")))?;

    // Placeholder account set: the only two accounts we can name correctly
    // without the real program's account layout. See module docs.
    //
    // `AccountMeta::new(pubkey, is_signer)` creates a *writable* meta (the
    // relayer both signs and pays rent); `new_readonly(pubkey, is_signer)`
    // marks the target program as a non-writable, non-signing executable
    // entry that a future cross-program dispatch path can resolve.
    let accounts: Vec<AccountMeta> = vec![
        AccountMeta::new(*relayer_pubkey, true),
        AccountMeta::new_readonly(program_id, false),
    ];

    Ok(Instruction {
        program_id,
        accounts,
        data,
    })
}

/// Sanity-check the numeric fields of an intent before building an instruction.
///
/// These checks are not the security boundary (that is the audit-hash
/// re-derivation in [`crate::verify`]); they are a defense against degenerate
/// inputs slipping through a misconfigured edge node — e.g. a `NaN` size that
/// would round-trip through Borsh but explode the on-line arithmetic.
fn validate_intent_fields(intent: &HedgeIntent) -> RelayerResult<()> {
    if !intent.size.is_finite() {
        return Err(RelayerError::InstructionBuild(format!(
            "size is not finite: {}",
            intent.size
        )));
    }
    if intent.size < 0.0 {
        return Err(RelayerError::InstructionBuild(format!(
            "size is negative: {}",
            intent.size
        )));
    }
    if !intent.spread_delta.is_finite() {
        return Err(RelayerError::InstructionBuild(format!(
            "spread_delta is not finite: {}",
            intent.spread_delta
        )));
    }
    if !intent.threshold.is_finite() {
        return Err(RelayerError::InstructionBuild(format!(
            "threshold is not finite: {}",
            intent.threshold
        )));
    }
    if !intent.gate.is_finite() || !(0.0..=1.0).contains(&intent.gate) {
        return Err(RelayerError::InstructionBuild(format!(
            "gate out of [0,1]: {}",
            intent.gate
        )));
    }
    Ok(())
}

/// Encode a [`HedgeSide`] as a stable on-chain `u8` enum tag.
///
/// Borsh does not derive for foreign types, so we map manually. The tag values
/// are part of the placeholder wire contract — flipping them is a breaking
/// change to the (future) on-line program.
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
    use katgpt_core::{Action, HedgeSide};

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
            // A real Solana program id (the system program) so parsing succeeds.
            target_program_id: "11111111111111111111111111111111".to_string(),
            nonce: 42,
            ts_ms: 1_700_000_420_000,
            audit_hash: Some("0".repeat(64)),
        }
    }

    fn relayer_pk() -> Pubkey {
        // A deterministic, well-known pubkey (system program) for fixture
        // stability — this is *not* the relayer's real key, only a stand-in so
        // the instruction's account list is reproducible in tests.
        "11111111111111111111111111111111"
            .parse()
            .expect("system program id parses")
    }

    #[test]
    fn build_instruction_is_pure() {
        // Same input ⇒ same instruction bytes. This is the contract the signer
        // and the submitter rely on, and the contract unit tests assert against.
        let intent = valid_intent();
        let pk = relayer_pk();
        let a = build_instruction(&intent, &pk).expect("build a");
        let b = build_instruction(&intent, &pk).expect("build b");
        assert_eq!(a.program_id, b.program_id);
        assert_eq!(a.accounts, b.accounts);
        assert_eq!(a.data, b.data);
    }

    #[test]
    fn data_starts_with_the_discriminator() {
        // The on-chain program dispatches on the first 8 bytes; this locks the
        // prefix so a future swap is a visible change.
        let ix = build_instruction(&valid_intent(), &relayer_pk()).expect("build");
        assert_eq!(&ix.data[..HEDGE_DISCRIMINATOR.len()], &HEDGE_DISCRIMINATOR);
    }

    #[test]
    fn discriminator_matches_anchor_convention() {
        // Anchor derives an instruction discriminator as the first 8 bytes of
        // sha256("global:<ix_name>"). Recompute it from the method name so the
        // literal above can never silently drift from the convention — and so a
        // reviewer can verify it against an IDL by running this test.
        use solana_program::hash::hash;
        let derived: [u8; 8] = hash(b"global:execute_hedge").to_bytes()[..8]
            .try_into()
            .expect("first 8 bytes");
        assert_eq!(HEDGE_DISCRIMINATOR, derived);
    }

    #[test]
    fn program_id_is_taken_from_the_intent() {
        // The edge node, not the relayer, picks the target program. Confirm by
        // using a non-trivial (non-system) program id.
        let mut intent = valid_intent();
        // Token program id — a real, distinct, parseable pubkey.
        intent.target_program_id = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_string();
        let ix = build_instruction(&intent, &relayer_pk()).expect("build");
        let expected: Pubkey = intent.target_program_id.parse().unwrap();
        assert_eq!(ix.program_id, expected);
    }

    #[test]
    fn relayer_pubkey_appears_as_the_only_signer() {
        let pk = relayer_pk();
        let ix = build_instruction(&valid_intent(), &pk).expect("build");
        let signers: Vec<&Pubkey> = ix
            .accounts
            .iter()
            .filter(|m| m.is_signer)
            .map(|m| &m.pubkey)
            .collect();
        assert_eq!(signers, vec![&pk], "relayer must be the sole signer");
        // The relayer meta is also the writable fee-payer slot.
        let relayer_meta = &ix.accounts[0];
        assert!(relayer_meta.is_writable, "relayer meta must be writable");
    }

    #[test]
    fn target_program_is_listed_as_executable_non_signer() {
        let ix = build_instruction(&valid_intent(), &relayer_pk()).expect("build");
        // The second account in the placeholder layout is the target program.
        let prog_meta = ix.accounts.get(1).expect("target program account present");
        assert!(!prog_meta.is_signer);
        assert!(
            !prog_meta.is_writable,
            "program must be readonly, not writable"
        );
    }

    #[test]
    fn a_hold_action_is_rejected_at_build_time() {
        // build_instruction must be correct in isolation, not assume verify ran.
        let mut intent = valid_intent();
        intent.action = Action::Hold;
        let err = build_instruction(&intent, &relayer_pk()).expect_err("HOLD rejected");
        assert!(matches!(err, RelayerError::NotExecuteHedge { .. }));
        assert_eq!(err.http_status(), 400);
    }

    #[test]
    fn an_invalid_program_id_is_rejected() {
        let mut intent = valid_intent();
        intent.target_program_id = "not-a-pubkey".to_string();
        let err = build_instruction(&intent, &relayer_pk()).expect_err("bad program id");
        assert!(matches!(err, RelayerError::BadProgramId(_)));
        assert_eq!(err.http_status(), 400);
    }

    #[test]
    fn a_nan_size_is_rejected() {
        let mut intent = valid_intent();
        intent.size = f64::NAN;
        let err = build_instruction(&intent, &relayer_pk()).expect_err("NaN size rejected");
        assert!(matches!(err, RelayerError::InstructionBuild(_)));
    }

    #[test]
    fn an_infinite_spread_delta_is_rejected() {
        let mut intent = valid_intent();
        intent.spread_delta = f64::INFINITY;
        let err = build_instruction(&intent, &relayer_pk()).expect_err("infinite delta rejected");
        assert!(matches!(err, RelayerError::InstructionBuild(_)));
    }

    #[test]
    fn a_negative_size_is_rejected() {
        let mut intent = valid_intent();
        intent.size = -1.0;
        let err = build_instruction(&intent, &relayer_pk()).expect_err("negative size rejected");
        assert!(matches!(err, RelayerError::InstructionBuild(_)));
    }

    #[test]
    fn an_out_of_range_gate_is_rejected() {
        let mut intent = valid_intent();
        intent.gate = 1.5;
        let err = build_instruction(&intent, &relayer_pk()).expect_err("gate > 1 rejected");
        assert!(matches!(err, RelayerError::InstructionBuild(_)));

        let mut intent = valid_intent();
        intent.gate = -0.1;
        let err = build_instruction(&intent, &relayer_pk()).expect_err("gate < 0 rejected");
        assert!(matches!(err, RelayerError::InstructionBuild(_)));
    }

    #[test]
    fn side_tag_is_stable() {
        // Locking these values is part of the placeholder wire contract.
        assert_eq!(side_tag(HedgeSide::LongOnchain), 0);
        assert_eq!(side_tag(HedgeSide::ShortOnchain), 1);
    }

    #[test]
    fn instruction_data_round_trips_through_borsh_args() {
        // Defense against a future field reorder: deserialize the data tail
        // back into the args struct and check the round trip.
        let intent = valid_intent();
        let ix = build_instruction(&intent, &relayer_pk()).expect("build");
        let tail = &ix.data[HEDGE_DISCRIMINATOR.len()..];

        // Manual deserialization matches the field order in ExecuteHedgeArgs.
        let mut reader = tail;
        let intent_id = read_borsh_string(&mut reader);
        let market_id = read_borsh_string(&mut reader);
        let side = reader[0];
        let reader = &reader[1..];
        let size = f64::from_le_bytes(reader[..8].try_into().unwrap());
        let reader = &reader[8..];
        let spread_delta = f64::from_le_bytes(reader[..8].try_into().unwrap());
        let reader = &reader[8..];
        let threshold = f64::from_le_bytes(reader[..8].try_into().unwrap());
        let reader = &reader[8..];
        let gate = f64::from_le_bytes(reader[..8].try_into().unwrap());
        let reader = &reader[8..];
        let nonce = u64::from_le_bytes(reader[..8].try_into().unwrap());
        let reader = &reader[8..];
        let ts_ms = u64::from_le_bytes(reader[..8].try_into().unwrap());

        assert_eq!(intent_id, intent.intent_id);
        assert_eq!(market_id, intent.market_id);
        assert_eq!(side, side_tag(intent.side));
        assert!((size - intent.size).abs() < 1e-12);
        assert!((spread_delta - intent.spread_delta).abs() < 1e-12);
        assert!((threshold - intent.threshold).abs() < 1e-12);
        assert!((gate - intent.gate).abs() < 1e-12);
        assert_eq!(nonce, intent.nonce);
        assert_eq!(ts_ms, intent.ts_ms);
        // No trailing bytes — locks the wire length.
        assert!(reader[8..].is_empty());
    }

    /// Read a Borsh-prefixed UTF-8 string from the front of `buf`, advancing
    /// past it. Borsh encodes strings as `u32` little-endian length + bytes.
    fn read_borsh_string(buf: &mut &[u8]) -> String {
        let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        let s = String::from_utf8(buf[4..4 + len].to_vec()).expect("valid utf-8");
        *buf = &buf[4 + len..];
        s
    }
}
