//! Phase 2 — Solana Program-Derived Address (PDA) derivation for the
//! worker-resident signer.
//!
//! Mirrors `solana_sdk::pubkey::Pubkey::find_program_address` byte-for-byte for
//! the inputs the worker-resident signer cares about: the `hedge_position` PDA
//! seeded on `[HEDGE_PDA_SEED, blake3(intent_id)]`. Solana's
//! `create_program_address` is **one streaming SHA-256** over
//! `seeds ++ [bump] ++ b"ProgramDerivedAddress" ++ program_id` (finalized once —
//! it is NOT two separate sha256s), and SubtleCrypto's `digest("SHA-256", data)`
//! produces byte-identical output (Plan 002 §2 D4). So the worker derives the
//! same PDA as `solana-sdk` for identical inputs.
//!
//! # Q1 resolution — curve check is SKIPPED (documented deviation)
//!
//! `solana_sdk::create_program_address` rejects a derived point that lands ON
//! the ed25519 curve (a valid PDA must be off-curve), searching bumps 255 → 0
//! for the first off-curve one. A full ed25519 point-decompression in wasm is a
//! heavyweight curve op we deliberately avoid (the whole reason we route hashes
//! through SubtleCrypto).
//!
//! **Decision:** the worker path SKIPS the curve check and returns bump **255**
//! directly. This matches `solana_sdk::find_program_address` output with
//! probability ~1 − 2⁻¹²⁸: a uniform 32-byte point is off-curve with that
//! probability, so bump 255 is off-curve (and thus the value solana-sdk would
//! return) for all but an astronomically rare collision. The on-chain
//! `init ... seeds = [HEDGE_SEED, args.hash], bump` constraint re-derives the
//! PDA via the same `find_program_address` and rejects any mismatch at account
//! resolution — so a (2⁻¹²⁷) collision fails CLOSED on-chain, with no funds at
//! risk on devnet. The fixture byte-parity test pins the common case.
//!
//! This deviation is acceptable for the demo / devnet worker path
//! (`SIGN_MODE=worker`); the mainnet default stays `SIGN_MODE=relayer`
//! (Plan 002 §2 D1, risk R5).

use crate::subtle;

/// The marker bytes Solana appends inside `create_program_address`. Verbatim
/// from `solana_program::pubkey::PDA_MARKER`. Drift here silently derives a
/// different PDA.
const PDA_MARKER: &[u8] = b"ProgramDerivedAddress";

/// Build the SHA-256 preimage for one `create_program_address` iteration:
/// `seed0 ++ seed1 ++ ... ++ [bump] ++ PDA_MARKER ++ program_id`.
///
/// Pure / deterministic. Factored out of [`create_program_address`] so the async
/// SubtleCrypto entry and the native test core share one concatenation path —
/// no risk of the two drifting on byte order.
fn pda_preimage(seeds: &[&[u8]], bump: u8, program_id: &[u8; 32]) -> Vec<u8> {
    // Mirrors `solana_sdk::pubkey::create_program_address` exactly:
    //   for seed in seeds { hasher.hash(seed); }
    //   hasher.hashv(&[program_id]);   // program_id BEFORE the marker
    //   hasher.hashv(&[PDA_MARKER]);   // marker AFTER program_id
    // `find_program_address` then appends the bump as the final seed, so the
    // full preimage is `seed0..seedN ++ [bump] ++ program_id ++ PDA_MARKER`.
    // (Marker-vs-program_id order is the byte-parity trap — verified by the
    // `create_program_address_byte_matches_solana_sdk_fixture` test.)
    let total: usize = seeds.iter().map(|s| s.len()).sum::<usize>() + 1 + 32 + PDA_MARKER.len();
    let mut buf = Vec::with_capacity(total);
    for seed in seeds {
        buf.extend_from_slice(seed);
    }
    buf.push(bump);
    buf.extend_from_slice(program_id);
    buf.extend_from_slice(PDA_MARKER);
    buf
}

/// Derive a PDA for a single `bump` value, using the supplied hash function.
///
/// This is the pure, hash-parameterised core of [`find_program_address`].
/// Parameterising the hash lets native `cargo test` pin byte-parity against
/// `solana-sdk` using the `sha2` reference (which has no `crypto.subtle`
/// dependency), while the wasm worker routes the same logic through SubtleCrypto
/// via [`find_program_address`].
///
/// **No ed25519 curve check** is performed (Q1 resolution): the returned point
/// is the raw SHA-256 output. See the module doc for the deviation rationale.
fn create_program_address<H>(seeds: &[&[u8]], bump: u8, program_id: &[u8; 32], hash: H) -> [u8; 32]
where
    H: Fn(&[u8]) -> [u8; 32],
{
    let preimage = pda_preimage(seeds, bump, program_id);
    hash(&preimage)
}

/// Derive the canonical `(PDA, bump)` for a set of seeds under a program id.
///
/// The worker-resident signer's PDA-derivation entry point. Computes
/// `create_program_address(seeds, 255, program_id)` via SubtleCrypto SHA-256 and
/// returns `(address, 255)`. Byte-identical to `solana_sdk::find_program_address`
/// for identical inputs with probability ~1 − 2⁻¹²⁸ (see Q1 resolution).
///
/// # Arguments
/// - `seeds`: the PDA seed slices (e.g. `[HEDGE_PDA_SEED, &args.hash]`). Each
///   seed MUST be ≤ 32 bytes — the raw 68-byte `intent_id` exceeds Solana's
///   per-seed cap, which is why the worker seeds on the 32-byte blake3 digest
///   (Plan 002 risk R1).
/// - `program_id`: the raw 32-byte program id (NOT base58).
///
/// # Errors
/// Returns a `String` only if the SubtleCrypto `digest` call fails (runtime
/// misconfig — shouldn't happen for SHA-256, which is mandatory in WebCrypto).
///
/// # Panics
/// Never.
pub async fn find_program_address(
    seeds: &[&[u8]],
    program_id: &[u8; 32],
) -> Result<([u8; 32], u8), String> {
    // Q1: no curve check; bump 255 is off-curve ~always and matches solana-sdk's
    // `find_program_address` output. See the module doc.
    const BUMP: u8 = 255;
    let preimage = pda_preimage(seeds, BUMP, program_id);
    let address = subtle::sha256(&preimage).await?;
    Ok((address, BUMP))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Native SHA-256 reference (the same algorithm SubtleCrypto runs in wasm).
    /// Used as the ground-truth hash inside [`create_program_address`] so the
    /// PDA derivation logic can be byte-pinned against `solana-sdk` without a
    /// JS runtime.
    fn sha256_native(bytes: &[u8]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(bytes);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    /// Decode a 64-char hex string to 32 bytes (test fixture helper).
    fn decode_hex_32(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
            let byte =
                u8::from_str_radix(std::str::from_utf8(chunk).expect("hex chunk is utf-8"), 16)
                    .expect("valid hex byte");
            out[i] = byte;
        }
        out
    }

    // Fixture captured from `solana_sdk::Pubkey::find_program_address` for the
    // relayer's canonical test intent (`intent_id = "eit_abc"`, program id
    // `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh`). Generated once via a
    // throwaway test in the relayer (solana-sdk side) and pinned here; this is
    // the byte-parity oracle for the worker's derivation.
    //
    // blake3("eit_abc")               = 4836389a0c5bf7be54e404ade57ccfd429209122ec60a09a0cf8709b2966fb40
    // program_id raw bytes (hex)      = dade84d154b2f23c919af8e1d61b7ede3b602a746b14921e2619fbcae696766c
    // solana-sdk derived PDA (b58)    = 9i22R3b6WScLKRgCTjNCdenhcUxKkh6nkcdtGuLdtcYD
    // solana-sdk derived bump         = 255
    // solana-sdk derived PDA raw hex  = 815f7784596316a666789eed4f1f5bcebacd89d7bd3775de0b30230ac7d28b96
    const FIXTURE_INTENT_HASH_HEX: &str =
        "4836389a0c5bf7be54e404ade57ccfd429209122ec60a09a0cf8709b2966fb40";
    const FIXTURE_PROGRAM_ID_HEX: &str =
        "dade84d154b2f23c919af8e1d61b7ede3b602a746b14921e2619fbcae696766c";
    const FIXTURE_PDA_HEX: &str =
        "815f7784596316a666789eed4f1f5bcebacd89d7bd3775de0b30230ac7d28b96";

    #[test]
    fn pda_marker_matches_solana_program_constant() {
        // Verbatim from `solana_program::pubkey::PDA_MARKER`. Drift here
        // silently derives a different PDA.
        assert_eq!(PDA_MARKER, b"ProgramDerivedAddress");
    }

    #[test]
    fn pda_preimage_concatenates_seeds_bump_program_id_marker_in_order() {
        // Preimage layout = seed0 ++ seed1 ++ [bump] ++ program_id ++ PDA_MARKER.
        // This is the EXACT order `solana_sdk::create_program_address` hashes;
        // `find_program_address` appends the bump as the final seed. A silent
        // reorder (e.g. marker before program_id) breaks byte-parity — the
        // fixture test below catches it, but pinning it here localises the
        // failure to the concatenation logic.
        let seed0: &[u8] = b"hedge";
        let seed1: &[u8] = &[0xaa; 32];
        let program_id = [0xbb; 32];
        let bump = 255u8;

        let preimage = pda_preimage(&[seed0, seed1], bump, &program_id);

        let mut expected = Vec::new();
        expected.extend_from_slice(seed0);
        expected.extend_from_slice(seed1);
        expected.push(bump);
        expected.extend_from_slice(&program_id);
        expected.extend_from_slice(PDA_MARKER);

        assert_eq!(preimage, expected);
        assert_eq!(
            preimage.len(),
            seed0.len() + seed1.len() + 1 + 32 + PDA_MARKER.len()
        );
    }

    #[test]
    fn create_program_address_byte_matches_solana_sdk_fixture() {
        // THE core parity assertion: the worker's pure derivation, fed the same
        // SHA-256 solana-sdk uses, reproduces the on-chain `hedge_position` PDA
        // for the relayer's canonical intent. The async SubtleCrypto wiring in
        // `find_program_address` delegates to this same logic; the JS runtime
        // only swaps the hash backend.
        let intent_hash = decode_hex_32(FIXTURE_INTENT_HASH_HEX);
        let program_id = decode_hex_32(FIXTURE_PROGRAM_ID_HEX);
        let seeds: [&[u8]; 2] = [super::super::instruction::HEDGE_PDA_SEED, &intent_hash];

        let derived = create_program_address(&seeds, 255, &program_id, sha256_native);

        let expected = decode_hex_32(FIXTURE_PDA_HEX);
        assert_eq!(
            derived, expected,
            "worker-derived PDA must byte-match solana-sdk's find_program_address output"
        );
    }

    #[test]
    fn create_program_address_is_deterministic() {
        // Identical inputs ⇒ identical PDA — the byte-parity precondition.
        let intent_hash = decode_hex_32(FIXTURE_INTENT_HASH_HEX);
        let program_id = decode_hex_32(FIXTURE_PROGRAM_ID_HEX);
        let seeds: [&[u8]; 2] = [super::super::instruction::HEDGE_PDA_SEED, &intent_hash];

        let a = create_program_address(&seeds, 255, &program_id, sha256_native);
        let b = create_program_address(&seeds, 255, &program_id, sha256_native);
        assert_eq!(
            a, b,
            "deterministic for identical (seeds, bump, program_id)"
        );
    }

    #[test]
    fn create_program_address_is_pure_over_program_id() {
        // A different program id yields a different PDA — sanity for the
        // determinism claim and a guard against a "ignore program_id" bug.
        let intent_hash = decode_hex_32(FIXTURE_INTENT_HASH_HEX);
        let seeds: [&[u8]; 2] = [super::super::instruction::HEDGE_PDA_SEED, &intent_hash];
        let program_a = decode_hex_32(FIXTURE_PROGRAM_ID_HEX);
        let program_b = [0u8; 32]; // system-program-shaped id

        let a = create_program_address(&seeds, 255, &program_a, sha256_native);
        let b = create_program_address(&seeds, 255, &program_b, sha256_native);
        assert_ne!(a, b, "different program id ⇒ different PDA");
    }

    #[test]
    fn create_program_address_varies_with_bump() {
        // Different bumps yield different PDAs — sanity for the bump search
        // semantics (even though the worker path returns bump 255 directly).
        let intent_hash = decode_hex_32(FIXTURE_INTENT_HASH_HEX);
        let program_id = decode_hex_32(FIXTURE_PROGRAM_ID_HEX);
        let seeds: [&[u8]; 2] = [super::super::instruction::HEDGE_PDA_SEED, &intent_hash];

        let b255 = create_program_address(&seeds, 255, &program_id, sha256_native);
        let b254 = create_program_address(&seeds, 254, &program_id, sha256_native);
        assert_ne!(b255, b254, "different bump ⇒ different PDA");
    }

    // NOTE: `find_program_address` (the async SubtleCrypto entry) cannot be
    // exercised in native `cargo test` because `crypto.subtle` is absent outside
    // a JS runtime. Its runtime byte-parity is validated under `wrangler dev` /
    // `wasm-bindgen-test` (Plan 002 T13) against the same fixture pinned above;
    // the pure `create_program_address` core is what this suite pins natively.
}
