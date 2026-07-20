//! Phase 2 — Solana legacy message wire format for the worker-resident signer.
//!
//! Hand-rolls the exact byte layout `solana_sdk::message::Message::serialize`
//! produces for the `execute_hedge` instruction (Plan 002 §2 D2 — no
//! `solana-program` in wasm). The format is small and stable:
//!
//! ```text
//! header (3 bytes)
//!   num_required_signers        : u8
//!   num_readonly_signers        : u8
//!   num_readonly_unsigned       : u8
//! compact-array of account keys : compact-u16(count) ++ pubkey0 ++ ... ++ pubkeyN
//! recent blockhash              : [u8; 32]
//! compact-array of instructions : compact-u16(count) ++ instruction0 ++ ...
//!   instruction                 : program_id_index (u8)
//!                               ++ compact-array of account indices
//!                               ++ compact-array of data bytes
//! ```
//!
//! `compact-u16` is Solana's `short_vec`: 7 bits of payload per byte, high bit
//! set on every byte except the last (1 byte for 0..=127, up to 3 for u16 max).
//!
//! # Byte-parity contract
//!
//! [`serialize_message`] MUST return byte-identical output to
//! `solana_sdk::Message::new_with_blockhash(&[ix], Some(&payer), &blockhash).serialize()`
//! for the hedge instruction. The fixture (captured once via the relayer's
//! solana-sdk oracle) is pinned in the test module; it pins both the layout
//! and the `compact-u16` encoding. The async signing surface in [`super::tx`]
//! signs exactly these bytes.
//!
//! # Account layout (fixed by the on-chain `ExecuteHedge` accounts struct)
//!
//! ```text
//! [0] relayer / worker  — signer, writable  (pays rent for the PDA `init`)
//! [1] hedge_position    — writable, non-signer (the account being initialised)
//! [2] system_program    — readonly, non-signer (`init` rent transfer)
//! [3] hedge_program     — readonly, non-signer (the invoked program)
//! ```
//! Header is therefore `1 / 0 / 2`; `program_id_index = 3`; instruction
//! account indices = `[0, 1, 2]`. [`serialize_hedge_message`] encodes this
//! shape so callers don't repeat the magic numbers.

/// The Solana system program id: base58 `1111...1111` (32 zero bytes).
///
/// Required by the on-chain `init` constraint for the rent transfer. Verbatim
/// from `solana_program::system_program::ID`. Used as account `[2]` in the
/// hedge message.
pub const SYSTEM_PROGRAM_ID: [u8; 32] = [0u8; 32];

/// Solana message header: the three counts that partition the account-key
/// table into its four roles.
///
/// Verbatim semantics from `solana_sdk::message::MessageHeader`. The account
/// table is ordered `[writable signers, readonly signers, writable
/// non-signers, readonly non-signers]`; the header counts delimit the slices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageHeader {
    /// Number of signer keys at the front of the account table (writable +
    /// readonly signers combined). Equals `num_readonly_signers` plus the
    /// writable-signer count.
    pub num_required_signers: u8,
    /// Trailing signers that are readonly (subset of `num_required_signers`).
    pub num_readonly_signers: u8,
    /// Trailing non-signer accounts that are readonly.
    pub num_readonly_unsigned: u8,
}

/// Solana legacy message header for the hedge instruction.
///
/// `1` signer (the relayer/worker, writable) + `0` readonly signers + `2`
/// readonly non-signers (`system_program` + `hedge_program`).
pub const HEDGE_HEADER: MessageHeader = MessageHeader {
    num_required_signers: 1,
    num_readonly_signers: 0,
    num_readonly_unsigned: 2,
};

/// Append `n` as a Solana `short_vec` (compact-u16) to `buf`.
///
/// 7 payload bits per byte; the high bit is set on every byte except the last.
/// Encodes `0..=127` in one byte, `128..=16383` in two, up to `u16::MAX` in
/// three. Mirrors `solana_sdk::short_vec::serialize_len` exactly — the
/// byte-parity fixture pins a handful of boundary values.
fn write_compact_u16(buf: &mut Vec<u8>, n: u16) {
    let mut rem = n;
    loop {
        // Lowest 7 bits of the remaining value. If anything remains above
        // them, set the continuation bit.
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

/// Serialize a single-instruction Solana legacy message.
///
/// Returns the exact byte stream `solana_sdk::Message::serialize` produces for
/// the same inputs — what the worker signs (Ed25519 over these bytes) and what
/// `sendTransaction` ultimately broadcasts (preceded by the signature compact-
/// array, see [`super::tx`]).
///
/// # Arguments
/// - `header`: the three account-table partition counts.
/// - `account_keys`: the ordered account table (raw 32-byte pubkeys). The
///   caller is responsible for the `[writable signers, readonly signers,
///   writable non-signers, readonly non-signers]` ordering Solana expects.
/// - `program_id_index`: position of the invoked program within
///   `account_keys`.
/// - `instruction_account_indices`: the indices the instruction references
///   (e.g. `[0, 1, 2]` for `[relayer, hedge_position, system_program]`).
/// - `instruction_data`: the program's input bytes (discriminator + Borsh
///   args, see [`super::instruction::build_instruction_data`]).
/// - `blockhash`: the raw 32-byte recent blockhash.
///
/// # Panics
/// Only on internal arithmetic bugs (none expected). Does NOT validate
/// `program_id_index` against `account_keys.len()` — the
/// [`serialize_hedge_message`] wrapper encodes the validated hedge shape.
#[must_use]
pub fn serialize_message(
    header: MessageHeader,
    account_keys: &[&[u8; 32]],
    program_id_index: u8,
    instruction_account_indices: &[u8],
    instruction_data: &[u8],
    blockhash: [u8; 32],
) -> Vec<u8> {
    // Header.
    let mut buf =
        Vec::with_capacity(3 + 3 + account_keys.len() * 32 + 32 + 8 + instruction_data.len());
    buf.push(header.num_required_signers);
    buf.push(header.num_readonly_signers);
    buf.push(header.num_readonly_unsigned);

    // Account keys table.
    write_compact_u16(&mut buf, account_keys.len() as u16);
    for key in account_keys {
        // `account_keys: &[&[u8; 32]]`, so each `key` is `&&[u8; 32]`; deref to
        // `&[u8; 32]` which coerces to `&[u8]` for `extend_from_slice`.
        buf.extend_from_slice(*key);
    }

    // Recent blockhash.
    buf.extend_from_slice(&blockhash);

    // Single instruction: program id index, compact-array of account indices,
    // compact-array of data. (The hedge message carries exactly one
    // instruction; the leading compact-u16 count is therefore `1`.)
    write_compact_u16(&mut buf, 1u16);
    buf.push(program_id_index);
    write_compact_u16(&mut buf, instruction_account_indices.len() as u16);
    buf.extend_from_slice(instruction_account_indices);
    write_compact_u16(&mut buf, instruction_data.len() as u16);
    buf.extend_from_slice(instruction_data);

    buf
}

/// Serialize the hedge instruction's message in the fixed account layout the
/// on-chain `ExecuteHedge` accounts struct requires.
///
/// Convenience wrapper around [`serialize_message`] that encodes the validated
/// hedge shape: header `1 / 0 / 2`, account table
/// `[signer, hedge_position_pda, system_program, hedge_program]`,
/// `program_id_index = 3`, instruction account indices `[0, 1, 2]`.
///
/// # Arguments
/// - `signer`: the relayer/worker pubkey (raw 32 bytes) — account `[0]`.
/// - `hedge_position_pda`: the PDA derived via [`super::pda::find_program_address`]
///   — account `[1]`.
/// - `system_program`: virtually always [`SYSTEM_PROGRAM_ID`]; parameterised so
///   tests can substitute a fixture value — account `[2]`.
/// - `program_id`: the hedge program id (raw 32 bytes) — account `[3]` and the
///   invoked program.
/// - `instruction_data`: the bytes from
///   [`super::instruction::build_instruction_data`].
/// - `blockhash`: the raw 32-byte recent blockhash.
#[must_use]
pub fn serialize_hedge_message(
    signer: &[u8; 32],
    hedge_position_pda: &[u8; 32],
    system_program: &[u8; 32],
    program_id: &[u8; 32],
    instruction_data: &[u8],
    blockhash: [u8; 32],
) -> Vec<u8> {
    let account_keys: [&[u8; 32]; 4] = [signer, hedge_position_pda, system_program, program_id];
    serialize_message(
        HEDGE_HEADER,
        &account_keys,
        3u8,
        &[0u8, 1u8, 2u8],
        instruction_data,
        blockhash,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex_32(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
            out[i] =
                u8::from_str_radix(std::str::from_utf8(chunk).expect("hex chunk is utf-8"), 16)
                    .expect("valid hex byte");
        }
        out
    }

    fn decode_hex_vec(s: &str) -> Vec<u8> {
        s.as_bytes()
            .chunks(2)
            .map(|c| {
                u8::from_str_radix(std::str::from_utf8(c).expect("hex chunk is utf-8"), 16)
                    .expect("valid hex byte")
            })
            .collect()
    }

    // --- compact-u16 (short_vec) ------------------------------------------------

    #[test]
    fn compact_u16_single_byte_boundary_values() {
        // 0..=127 encode in one byte (high bit clear). Solana's short_vec pins
        // these exactly; a wrong boundary would desync account-table lengths.
        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 0);
        assert_eq!(buf, vec![0x00]);

        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 1);
        assert_eq!(buf, vec![0x01]);

        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 4);
        assert_eq!(buf, vec![0x04]);

        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 0x70); // 112 — the fixture's data length
        assert_eq!(buf, vec![0x70]);

        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 127);
        assert_eq!(buf, vec![0x7f]);
    }

    #[test]
    fn compact_u16_two_byte_values_set_continuation_bit() {
        // 128..=16383 take two bytes: low 7 bits with continuation, then high bits.
        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 128);
        assert_eq!(buf, vec![0x80, 0x01]);

        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 255);
        assert_eq!(buf, vec![0xff, 0x01]);

        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 16_383);
        assert_eq!(buf, vec![0xff, 0x7f]);
    }

    #[test]
    fn compact_u16_three_byte_value_at_u16_max() {
        // 16384 and u16::MAX take three bytes — the wire format's ceiling.
        let mut buf = Vec::new();
        write_compact_u16(&mut buf, 16_384);
        assert_eq!(buf, vec![0x80, 0x80, 0x01]);

        let mut buf = Vec::new();
        write_compact_u16(&mut buf, u16::MAX);
        assert_eq!(buf, vec![0xff, 0xff, 0x03]);
    }

    // --- byte-parity fixture (captured from solana-sdk via the relayer) --------
    //
    // Inputs: intent_id = "eit_abc" (relayer `valid_intent`), payer derived from
    // the RFC 8032 §7.1 Test 1 seed (also pinned in `edge-worker/src/subtle.rs`,
    // so the worker can sign the same bytes), program id `FjNg9Jt...4osh`,
    // blockhash 0x42 × 32. The expected bytes are `solana_sdk::Message::serialize`
    // output for that exact (intent, payer, blockhash).

    const FIXTURE_SIGNER_HEX: &str =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const FIXTURE_PDA_HEX: &str =
        "815f7784596316a666789eed4f1f5bcebacd89d7bd3775de0b30230ac7d28b96";
    const FIXTURE_PROGRAM_ID_HEX: &str =
        "dade84d154b2f23c919af8e1d61b7ede3b602a746b14921e2619fbcae696766c";
    const FIXTURE_BLOCKHASH_HEX: &str =
        "4242424242424242424242424242424242424242424242424242424242424242";
    // The instruction data: discriminator ++ borsh(ExecuteHedgeArgs) for
    // intent_id="eit_abc", market_id="market-1", side=Short=1, size=175.0,
    // spread_delta=0.31, threshold=0.12, gate=0.88, nonce=42, ts_ms=1_700_000_420_000.
    const FIXTURE_INSTRUCTION_DATA_HEX: &str =
        "364769e92a979a6e070000006569745f616263080000006d61726b65742d31010000000000e06540d7a3703d0ad7d33fb81e85eb51b8be3f295c8fc2f528ec3f2a00000000000000a0d0ebcf8b0100004836389a0c5bf7be54e404ade57ccfd429209122ec60a09a0cf8709b2966fb40";
    // The full message bytes from `solana_sdk::Message::serialize` — the
    // worker-resident signer's oracle for this layout.
    const FIXTURE_MESSAGE_HEX: &str = "01000204d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a815f7784596316a666789eed4f1f5bcebacd89d7bd3775de0b30230ac7d28b960000000000000000000000000000000000000000000000000000000000000000dade84d154b2f23c919af8e1d61b7ede3b602a746b14921e2619fbcae696766c424242424242424242424242424242424242424242424242424242424242424201030300010270364769e92a979a6e070000006569745f616263080000006d61726b65742d31010000000000e06540d7a3703d0ad7d33fb81e85eb51b8be3f295c8fc2f528ec3f2a00000000000000a0d0ebcf8b0100004836389a0c5bf7be54e404ade57ccfd429209122ec60a09a0cf8709b2966fb40";

    #[test]
    fn system_program_id_is_thirty_two_zero_bytes() {
        // base58 `1111...1111` = 32 zero bytes. Drift here silently breaks
        // account [2] of every hedge message.
        assert_eq!(SYSTEM_PROGRAM_ID, [0u8; 32]);
    }

    #[test]
    fn hedge_header_is_one_zero_two() {
        // Pin the header counts the on-chain accounts struct dictates.
        assert_eq!(HEDGE_HEADER.num_required_signers, 1);
        assert_eq!(HEDGE_HEADER.num_readonly_signers, 0);
        assert_eq!(HEDGE_HEADER.num_readonly_unsigned, 2);
    }

    #[test]
    fn serialize_message_byte_matches_solana_sdk_fixture() {
        // THE core parity assertion: feeding the fixture inputs to the generic
        // serializer reproduces solana-sdk's `Message::serialize` byte-for-byte.
        let signer = decode_hex_32(FIXTURE_SIGNER_HEX);
        let pda = decode_hex_32(FIXTURE_PDA_HEX);
        let program_id = decode_hex_32(FIXTURE_PROGRAM_ID_HEX);
        let blockhash = decode_hex_32(FIXTURE_BLOCKHASH_HEX);
        let data = decode_hex_vec(FIXTURE_INSTRUCTION_DATA_HEX);

        let account_keys: [&[u8; 32]; 4] = [&signer, &pda, &SYSTEM_PROGRAM_ID, &program_id];

        let bytes = serialize_message(
            HEDGE_HEADER,
            &account_keys,
            3u8,
            &[0u8, 1u8, 2u8],
            &data,
            blockhash,
        );

        let expected = decode_hex_vec(FIXTURE_MESSAGE_HEX);
        assert_eq!(
            bytes, expected,
            "worker message bytes must byte-match solana-sdk's Message::serialize"
        );
    }

    #[test]
    fn serialize_hedge_message_matches_generic_path() {
        // The convenience wrapper is a thin alias over serialize_message with
        // the hedge layout baked in — they MUST agree byte-for-byte.
        let signer = decode_hex_32(FIXTURE_SIGNER_HEX);
        let pda = decode_hex_32(FIXTURE_PDA_HEX);
        let program_id = decode_hex_32(FIXTURE_PROGRAM_ID_HEX);
        let blockhash = decode_hex_32(FIXTURE_BLOCKHASH_HEX);
        let data = decode_hex_vec(FIXTURE_INSTRUCTION_DATA_HEX);

        let via_convenience = serialize_hedge_message(
            &signer,
            &pda,
            &SYSTEM_PROGRAM_ID,
            &program_id,
            &data,
            blockhash,
        );

        let account_keys: [&[u8; 32]; 4] = [&signer, &pda, &SYSTEM_PROGRAM_ID, &program_id];
        let via_generic = serialize_message(
            HEDGE_HEADER,
            &account_keys,
            3u8,
            &[0u8, 1u8, 2u8],
            &data,
            blockhash,
        );

        assert_eq!(via_convenience, via_generic);
        assert_eq!(via_convenience, decode_hex_vec(FIXTURE_MESSAGE_HEX));
    }

    #[test]
    fn serialize_message_is_pure_over_blockhash() {
        // A different blockhash yields a different message — sanity for the
        // determinism claim and a guard against a "ignore blockhash" bug.
        let signer = decode_hex_32(FIXTURE_SIGNER_HEX);
        let pda = decode_hex_32(FIXTURE_PDA_HEX);
        let program_id = decode_hex_32(FIXTURE_PROGRAM_ID_HEX);
        let data = decode_hex_vec(FIXTURE_INSTRUCTION_DATA_HEX);
        let bh_a = decode_hex_32(FIXTURE_BLOCKHASH_HEX);
        let bh_b = [0x99u8; 32];

        let a =
            serialize_hedge_message(&signer, &pda, &SYSTEM_PROGRAM_ID, &program_id, &data, bh_a);
        let b =
            serialize_hedge_message(&signer, &pda, &SYSTEM_PROGRAM_ID, &program_id, &data, bh_b);
        assert_ne!(a, b, "different blockhash ⇒ different message bytes");
    }

    #[test]
    fn serialize_message_header_partition_is_self_consistent() {
        // The fixture encodes header `01 00 02`; the generic serializer must
        // emit exactly those three leading bytes for the hedge layout.
        let bytes = decode_hex_vec(FIXTURE_MESSAGE_HEX);
        assert_eq!(&bytes[..3], &[0x01, 0x00, 0x02], "header partition");
        // Account-key count compact-u16 follows: a single 0x04 (4 accounts).
        assert_eq!(bytes[3], 0x04, "four accounts");
        // Blockhash starts after header(3) + count(1) + 4*32 = 132.
        assert_eq!(
            &bytes[132..164],
            decode_hex_vec(FIXTURE_BLOCKHASH_HEX).as_slice(),
            "blockhash lands at the expected offset"
        );
    }
}
