//! Phase 3 — transaction assembly + signing for the worker-resident signer.
//!
//! Stitches the Phase 1/2 pure pieces into a signed wire transaction:
//!
//! 1. build the instruction `data` ([`super::instruction`]) — and validate the
//!    intent FIRST so a degenerate input rejects before any SubtleCrypto op;
//! 2. derive the signer pubkey from the worker-resident seed (`subtle`);
//! 3. derive the `hedge_position` PDA ([`super::pda`]);
//! 4. serialize the legacy message ([`super::wire`]);
//! 5. sign the message bytes with Ed25519 (`subtle`);
//! 6. prepend the signature compact-array → the full transaction.
//!
//! # Testability split
//!
//! [`assemble_transaction`] is pure and byte-pinned against a solana-sdk
//! fixture natively. [`build_signed_transaction`] delegates the two
//! SubtleCrypto ops (pubkey derive + Ed25519 sign) to `crate::subtle`, which is
//! a V8-only surface — so its end-to-end byte-parity is asserted under
//! `wrangler dev` / `wasm-bindgen-test` (Plan 002 T13), not native `cargo test`.
//! The Phase 0 spike already proved V8 SubtleCrypto produces byte-identical
//! Ed25519 signatures to `ed25519-dalek` (3/3 RFC 8032 vectors), so the signed
//! output is deterministic for the same `(seed, message)` and matches
//! `solana_sdk::Transaction::new_signed_with_payer` byte-for-byte.

use katgpt_core::HedgeIntent;

use crate::onchain::{instruction, pda, wire};
use crate::subtle;

/// Required Ed25519 signature length (R ‖ S, 32 + 32 bytes).
const ED25519_SIG_LEN: usize = 64;

/// Worker-side typed errors for transaction assembly + signing.
///
/// Distinct variants keep the Phase 5 dispatch path's failure logging precise:
/// an [`TxError::Instruction`] is a degenerate brain output (record-only), while
/// [`TxError::Signer`] / [`TxError::Sign`] / [`TxError::Pda`] are runtime
/// misconfigs the operator should see.
#[derive(Debug)]
pub enum TxError {
    /// The intent failed instruction validation (HOLD action, NaN field, ...).
    Instruction(instruction::InstructionError),
    /// `subtle::derive_public_key` failed (SubtleCrypto unavailable / bad seed).
    Signer(String),
    /// `subtle::sign_ed25519` failed.
    Sign(String),
    /// `pda::find_program_address` failed.
    Pda(String),
}

impl std::fmt::Display for TxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instruction(e) => write!(f, "instruction build failed: {e}"),
            Self::Signer(msg) => write!(f, "derive signer pubkey failed: {msg}"),
            Self::Sign(msg) => write!(f, "sign message failed: {msg}"),
            Self::Pda(msg) => write!(f, "derive hedge_position PDA failed: {msg}"),
        }
    }
}

impl std::error::Error for TxError {}

impl From<instruction::InstructionError> for TxError {
    fn from(e: instruction::InstructionError) -> Self {
        Self::Instruction(e)
    }
}

/// A signed transaction ready for `sendTransaction`.
///
/// `wire_bytes` is the full legacy transaction (signature compact-array ++
/// message) — the exact payload base64-encoded into the JSON-RPC
/// `sendTransaction` call (Plan 002 §2 D7). `signature` and `signer_pubkey`
/// are exposed raw so the dispatch layer can populate the `BrokerOutcome`'s
/// `signature` / `relayer_pubkey` fields (base58-encoded there).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedTransaction {
    /// Full wire transaction: compact-array of signatures ++ message.
    pub wire_bytes: Vec<u8>,
    /// The 64-byte Ed25519 signature over `message` (R ‖ S).
    pub signature: [u8; ED25519_SIG_LEN],
    /// The signer's 32-byte Ed25519 public key (the relayer/worker identity).
    pub signer_pubkey: [u8; 32],
}

/// Append `n` as a Solana `short_vec` (compact-u16) to `buf`.
///
/// Mirrors `wire::write_compact_u16` verbatim — the transaction wire format
/// reuses the same compact-array encoding for the signature list that the
/// message uses for account keys and instructions. Kept local so `tx.rs` is
/// self-contained; if a third caller appears, promote this to a shared
/// `wire::compact` helper.
fn write_compact_u16(buf: &mut Vec<u8>, n: u16) {
    let mut rem = n;
    loop {
        let mut byte = (rem & 0x7f) as u8;
        rem >>= 7;
        if rem == 0 {
            buf.push(byte);
            return;
        }
        byte |= 0x80;
        buf.push(byte);
    }
}

/// Assemble the full wire transaction from its signature(s) and message.
///
/// Layout: `compact-array(signatures) ++ message`, where each signature is a
/// fixed 64-byte Ed25519 value. For the single-signer hedge transaction this is
/// `[0x01] ++ sig ++ message`. Pure / deterministic — byte-pinned against a
/// `solana_sdk::Transaction::serialize` fixture in the test module.
///
/// # Panics
/// Never. Does not validate signature lengths (the on-chain verifier does);
/// callers pass 64-byte Ed25519 signatures from [`subtle::sign_ed25519`].
#[must_use]
pub fn assemble_transaction(signatures: &[&[u8]], message: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(3 + signatures.len() * ED25519_SIG_LEN + message.len());
    write_compact_u16(&mut buf, signatures.len() as u16);
    for sig in signatures {
        buf.extend_from_slice(sig);
    }
    buf.extend_from_slice(message);
    buf
}

/// Decode a base58 Solana pubkey string to its raw 32 bytes.
///
/// The wire format keys off raw bytes; config supplies pubkeys as base58
/// strings (`solana_program_id`, the relayer identity). Centralising the decode
/// here keeps the `bs58` dependency's surface in one place and gives one error
/// path for malformed operator input.
///
/// # Errors
/// Returns a `String` if `b58` is not valid base58 or does not decode to
/// exactly 32 bytes.
pub fn decode_pubkey_b58(b58: &str) -> Result<[u8; 32], String> {
    let bytes = bs58::decode(b58)
        .into_vec()
        .map_err(|e| format!("base58 decode failed: {e}"))?;
    if bytes.len() != 32 {
        return Err(format!(
            "pubkey decoded to {} bytes, expected 32",
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Build and sign the full hedge transaction in-worker.
///
/// The complete `(intent, seed, program_id, blockhash) → SignedTransaction`
/// pipeline. Each step delegates to a Phase 1/2 module that is itself
/// byte-pinned, so the composed output is deterministic for identical inputs.
///
/// # Arguments
/// - `intent`: the verified hedge intent (action MUST be `EXECUTE_HEDGE`).
/// - `seed`: the 32-byte worker-resident Ed25519 seed (decoded from the
///   `RELAYER_SEED` hex secret by the caller).
/// - `program_id`: the raw 32-byte hedge program id (decoded from base58).
/// - `blockhash`: the raw 32-byte recent blockhash (from `getLatestBlockhash`).
///
/// # Errors
/// - [`TxError::Instruction`] if the intent fails validation.
/// - [`TxError::Signer`] / [`TxError::Sign`] / [`TxError::Pda`] if a
///   SubtleCrypto op fails (runtime misconfig; shouldn't happen for SHA-256 /
///   Ed25519, both mandatory in WebCrypto).
///
/// # Panics
/// Never. SubtleCrypto length mismatches are mapped to typed errors.
pub async fn build_signed_transaction(
    intent: &HedgeIntent,
    seed: &[u8; 32],
    program_id: &[u8; 32],
    blockhash: [u8; 32],
) -> Result<SignedTransaction, TxError> {
    // 1. Instruction data (discriminator ++ borsh args). Validated FIRST so a
    //    degenerate intent (HOLD action, NaN field, ...) rejects BEFORE any
    //    SubtleCrypto op — the rejection is therefore observable in native
    //    `cargo test` with no `crypto.subtle` present (see the HOLD-rejection
    //    test). Pure / sync; no awaits.
    let data = instruction::build_instruction_data(intent)?;

    // 2. Signer identity from the seed. `derive_public_key` returns a Vec; pin
    //    to 32 bytes so the wire format's account table is well-formed.
    let signer_pubkey_vec = subtle::derive_public_key(seed)
        .await
        .map_err(TxError::Signer)?;
    if signer_pubkey_vec.len() != 32 {
        return Err(TxError::Signer(format!(
            "derived pubkey is {} bytes, expected 32",
            signer_pubkey_vec.len()
        )));
    }
    let mut signer_pubkey = [0u8; 32];
    signer_pubkey.copy_from_slice(&signer_pubkey_vec);

    // 3. hedge_position PDA. Seed material is blake3(intent_id) — NOT the raw
    //    68-byte intent_id string (Plan 002 risk R1). `build_instruction_data`
    //    computes the same digest internally; recompute here for the PDA seed.
    let args_hash = blake3::hash(intent.intent_id.as_bytes());
    let (pda, _bump) = pda::find_program_address(
        &[instruction::HEDGE_PDA_SEED, args_hash.as_bytes()],
        program_id,
    )
    .await
    .map_err(TxError::Pda)?;

    // 4. Legacy message wire bytes (what Ed25519 signs).
    let message = wire::serialize_hedge_message(
        &signer_pubkey,
        &pda,
        &wire::SYSTEM_PROGRAM_ID,
        program_id,
        &data,
        blockhash,
    );

    // 5. Ed25519 signature over the message. Deterministic; the Phase 0 spike
    //    proved V8 SubtleCrypto byte-matches `ed25519-dalek` here.
    let sig_vec = subtle::sign_ed25519(seed, &message)
        .await
        .map_err(TxError::Sign)?;
    if sig_vec.len() != ED25519_SIG_LEN {
        return Err(TxError::Sign(format!(
            "signature is {} bytes, expected {ED25519_SIG_LEN}",
            sig_vec.len()
        )));
    }
    let mut signature = [0u8; ED25519_SIG_LEN];
    signature.copy_from_slice(&sig_vec);

    // 6. Prepend the signature compact-array. For one signer: [0x01] ++ sig.
    // `assemble_transaction` takes `&[&[u8]]`; build the single-element slice
    // explicitly to avoid `from_ref` DST-coercion ambiguity.
    let signatures: [&[u8]; 1] = [&signature[..]];
    let wire_bytes = assemble_transaction(&signatures, &message);

    Ok(SignedTransaction {
        wire_bytes,
        signature,
        signer_pubkey,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use katgpt_core::{Action, HedgeSide};

    fn decode_hex_vec(s: &str) -> Vec<u8> {
        s.as_bytes()
            .chunks(2)
            .map(|c| {
                u8::from_str_radix(std::str::from_utf8(c).expect("hex chunk is utf-8"), 16)
                    .expect("valid hex byte")
            })
            .collect()
    }

    fn decode_hex_32(s: &str) -> [u8; 32] {
        let v = decode_hex_vec(s);
        let mut out = [0u8; 32];
        out.copy_from_slice(&v);
        out
    }

    fn decode_hex_64(s: &str) -> [u8; 64] {
        let v = decode_hex_vec(s);
        let mut out = [0u8; 64];
        out.copy_from_slice(&v);
        out
    }

    // --- assemble_transaction (pure, natively byte-pinned) --------------------
    //
    // Fixture captured from `solana_sdk::Transaction::new_signed_with_payer` for
    // intent_id="eit_abc", payer = RFC 8032 §7.1 Test 1 seed pubkey, program
    // FjNg9Jt...4osh, blockhash 0x42 × 32. The signature is the Ed25519 sign of
    // the message under that seed — the same bytes `subtle::sign_ed25519`
    // produces in wasm (spike-proven), so assembling fixture-sig ++ fixture-msg
    // must equal the captured full transaction.

    // Same message fixture pinned in `wire::tests` (solana-sdk Message::serialize).
    const FIXTURE_MESSAGE_HEX: &str = "01000204d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a815f7784596316a666789eed4f1f5bcebacd89d7bd3775de0b30230ac7d28b960000000000000000000000000000000000000000000000000000000000000000dade84d154b2f23c919af8e1d61b7ede3b602a746b14921e2619fbcae696766c424242424242424242424242424242424242424242424242424242424242424201030300010270364769e92a979a6e070000006569745f616263080000006d61726b65742d31010000000000e06540d7a3703d0ad7d33fb81e85eb51b8be3f295c8fc2f528ec3f2a00000000000000a0d0ebcf8b0100004836389a0c5bf7be54e404ade57ccfd429209122ec60a09a0cf8709b2966fb40";
    // Ed25519 signature over FIXTURE_MESSAGE_HEX under the RFC 8032 §7.1 Test 1
    // seed (solana-sdk / ed25519-dalek reference; V8 SubtleCrypto matches).
    const FIXTURE_SIGNATURE_HEX: &str = "194ca98c3c54b95a6f647f3e47ecc94de43c99b03a7bd3a31062ef823b9509dc30e969967addd7e0e45ab511cbfb3806cf327084f1f53a57dda1cdcadbbcc108";
    // The full wire transaction: [0x01] ++ signature ++ message (348 bytes).
    const FIXTURE_FULL_TX_HEX: &str = "01194ca98c3c54b95a6f647f3e47ecc94de43c99b03a7bd3a31062ef823b9509dc30e969967addd7e0e45ab511cbfb3806cf327084f1f53a57dda1cdcadbbcc10801000204d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a815f7784596316a666789eed4f1f5bcebacd89d7bd3775de0b30230ac7d28b960000000000000000000000000000000000000000000000000000000000000000dade84d154b2f23c919af8e1d61b7ede3b602a746b14921e2619fbcae696766c424242424242424242424242424242424242424242424242424242424242424201030300010270364769e92a979a6e070000006569745f616263080000006d61726b65742d31010000000000e06540d7a3703d0ad7d33fb81e85eb51b8be3f295c8fc2f528ec3f2a00000000000000a0d0ebcf8b0100004836389a0c5bf7be54e404ade57ccfd429209122ec60a09a0cf8709b2966fb40";

    // Fixture inputs shared with the end-to-end `#[ignore]` test below.
    const FIXTURE_SEED_HEX: &str =
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
    const FIXTURE_SIGNER_HEX: &str =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const FIXTURE_PROGRAM_ID_B58: &str = "FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh";
    const FIXTURE_BLOCKHASH_HEX: &str =
        "4242424242424242424242424242424242424242424242424242424242424242";

    #[test]
    fn assemble_transaction_byte_matches_solana_sdk_fixture() {
        // THE pure-parity assertion: sig ++ message layout reproduces
        // solana-sdk's full transaction wire format byte-for-byte. The
        // signature itself comes from SubtleCrypto at runtime (spike-proven to
        // equal ed25519-dalek's); this test pins the *assembly*.
        let message = decode_hex_vec(FIXTURE_MESSAGE_HEX);
        let signature = decode_hex_vec(FIXTURE_SIGNATURE_HEX);
        let expected = decode_hex_vec(FIXTURE_FULL_TX_HEX);

        let assembled = assemble_transaction(&[&signature], &message);
        assert_eq!(
            assembled, expected,
            "assembled transaction must byte-match solana-sdk's wire format"
        );
        assert_eq!(
            assembled.len(),
            1 + signature.len() + message.len(),
            "length = compact-count(1) + sig + message"
        );
    }

    #[test]
    fn assemble_transaction_leads_with_signature_compact_count() {
        // The first byte is the compact-u16 signature count. For one signer
        // that's a single 0x01. A wrong count desyncs every downstream parser.
        let msg = b"message-bytes";
        let sig = [0u8; ED25519_SIG_LEN];
        let tx = assemble_transaction(&[&sig], msg);
        assert_eq!(tx[0], 0x01, "single-signer compact count");
        assert_eq!(&tx[1..1 + ED25519_SIG_LEN], &sig[..], "signature follows");
        assert_eq!(&tx[1 + ED25519_SIG_LEN..], msg, "message trails");
    }

    #[test]
    fn assemble_transaction_is_deterministic() {
        let message = decode_hex_vec(FIXTURE_MESSAGE_HEX);
        let signature = decode_hex_vec(FIXTURE_SIGNATURE_HEX);
        let a = assemble_transaction(&[&signature], &message);
        let b = assemble_transaction(&[&signature], &message);
        assert_eq!(a, b, "deterministic for identical inputs");
    }

    // --- decode_pubkey_b58 -----------------------------------------------------

    #[test]
    fn decode_pubkey_b58_decodes_the_fixture_program_id() {
        // The hedge program id used across all byte-parity fixtures. Round-trip
        // matches the raw bytes pinned in `wire::tests` and `pda::tests`.
        let bytes = decode_pubkey_b58(FIXTURE_PROGRAM_ID_B58).expect("decodes");
        assert_eq!(
            bytes,
            [
                0xda, 0xde, 0x84, 0xd1, 0x54, 0xb2, 0xf2, 0x3c, 0x91, 0x9a, 0xf8, 0xe1, 0xd6, 0x1b,
                0x7e, 0xde, 0x3b, 0x60, 0x2a, 0x74, 0x6b, 0x14, 0x92, 0x1e, 0x26, 0x19, 0xfb, 0xca,
                0xe6, 0x96, 0x76, 0x6c
            ]
        );
    }

    #[test]
    fn decode_pubkey_b58_decodes_system_program_all_ones() {
        // The Solana system program id is base58 `1111...1111` (32 zero bytes).
        let bytes =
            decode_pubkey_b58("11111111111111111111111111111111").expect("system program decodes");
        assert_eq!(bytes, [0u8; 32]);
    }

    #[test]
    fn decode_pubkey_b58_rejects_non_base58() {
        assert!(decode_pubkey_b58("not-base58!@#").is_err());
    }

    #[test]
    fn decode_pubkey_b58_rejects_wrong_length() {
        // A valid base58 string that is too short to be a 32-byte pubkey.
        assert!(decode_pubkey_b58("1").is_err());
    }

    // --- build_signed_transaction (end-to-end; JS-runtime only) ---------------

    fn fixture_intent() -> HedgeIntent {
        HedgeIntent {
            intent_id: "eit_abc".to_string(),
            market_id: "market-1".to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.31,
            threshold: 0.12,
            gate: 0.88,
            side: HedgeSide::ShortOnchain,
            size: 175.0,
            target_program_id: FIXTURE_PROGRAM_ID_B58.to_string(),
            nonce: 42,
            ts_ms: 1_700_000_420_000,
            audit_hash: None,
        }
    }

    #[tokio::test]
    #[ignore = "crypto.subtle is absent from native cargo test; run under \
                wrangler dev or wasm-bindgen-test to exercise the V8 path"]
    async fn build_signed_transaction_byte_matches_solana_sdk_fixture() {
        // End-to-end parity: the worker's full pipeline (derive pubkey → build
        // data → derive PDA → serialize message → sign → assemble) reproduces
        // the solana-sdk fixture transaction byte-for-byte. The signature step
        // is the only V8-dependent piece; the spike proved it byte-matches
        // ed25519-dalek, so this assertion holds under a JS runtime.
        let intent = fixture_intent();
        let seed = decode_hex_32(FIXTURE_SEED_HEX);
        let program_id = decode_pubkey_b58(FIXTURE_PROGRAM_ID_B58).expect("program id");
        let blockhash = decode_hex_32(FIXTURE_BLOCKHASH_HEX);

        let signed = build_signed_transaction(&intent, &seed, &program_id, blockhash)
            .await
            .expect("signs");

        let expected_tx = decode_hex_vec(FIXTURE_FULL_TX_HEX);
        assert_eq!(
            signed.wire_bytes, expected_tx,
            "full transaction must byte-match solana-sdk's wire format"
        );
        let expected_sig = decode_hex_64(FIXTURE_SIGNATURE_HEX);
        assert_eq!(signed.signature, expected_sig, "signature matches");
        let expected_pk = decode_hex_32(FIXTURE_SIGNER_HEX);
        assert_eq!(signed.signer_pubkey, expected_pk, "signer pubkey matches");
    }

    #[tokio::test]
    async fn build_signed_transaction_rejects_hold_intent_without_subtle() {
        // With instruction validation FIRST in build_signed_transaction, a HOLD
        // intent returns `Ready(Err)` on the first poll — BEFORE
        // `derive_public_key` is ever awaited. So the rejection is observable
        // in native `cargo test` with no `crypto.subtle` present (a valid intent
        // WOULD proceed to the SubtleCrypto ops; that path is `#[ignore]`-gated
        // above). The `#[tokio::test]` runtime just polls the immediately-ready
        // future; no reactor scheduling is needed.
        let mut intent = fixture_intent();
        intent.action = Action::Hold;
        // seed/program_id/blockhash are never read on this error path; zeroes
        // suffice and keep the test SubtleCrypto-free.
        let seed = [0u8; 32];
        let program_id = [0u8; 32];
        let blockhash = [0u8; 32];

        let err = build_signed_transaction(&intent, &seed, &program_id, blockhash)
            .await
            .expect_err("HOLD intent rejects before any SubtleCrypto op");
        assert!(
            matches!(err, TxError::Instruction(_)),
            "HOLD intent must surface as TxError::Instruction, got {err:?}"
        );
    }
}
