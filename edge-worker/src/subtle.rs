//! # SubtleCrypto Ed25519 signing bridge for the worker-resident signer.
//!
//! This module is the **Phase 0 spike** for issue 003 (`develop/feature/03_worker_signer_spike`).
//! It exists to answer one empirical question before committing to the full
//! worker-resident signer port:
//!
//! > Does V8 `SubtleCrypto` (`crypto.subtle`) in the workerd runtime produce
//! > byte-identical Ed25519 signatures to Solana's `ed25519-dalek` for the
//! > same 32-byte seed + message?
//!
//! If yes, the relayer's signing surface can move into the worker and the
//! whole pipeline runs on Cloudflare Workers free tier. If no, the relayer
//! stays native (Fly.io path documented in `.docs/04`).
//!
//! ## Why SubtleCrypto, not a wasm ed25519 crate
//!
//! Two reasons:
//! 1. `ed25519-dalek` (what `solana-sdk` uses) pulls in `getrandom`, which
//!    does not compile cleanly to `wasm32-unknown-unknown` without extra
//!    `wasm-bindgen` glue — and even then, its panic paths in no_std wasm
//!    are a known source of subtle bugs.
//! 2. SubtleCrypto is V8-native (no wasm code, no `getrandom`), and the same
//!    pattern is already proven in this codebase's sibling project BeThere
//!    (`worker/src/crypto.rs`), which signs RSA-SHA256 and HMAC-SHA256 via
//!    `subtle.{importKey,sign}`. We extend that pattern to Ed25519.
//!
//! ## Solana compatibility
//!
//! Solana's `Keypair::sign` is RFC 8032 Ed25519 over a 32-byte seed. WebCrypto's
//! Ed25519 spec accepts the same seed, but V8's SubtleCrypto treats
//! `importKey("raw", 32_bytes, "Ed25519", ...)` as a **public** key import
//! (Ed25519 public keys are also 32 bytes — ambiguous!) and rejects `["sign"]`
//! usage with `"Attempt to import public Ed25519 key with invalid usage 'sign'"`.
//! The fix is to wrap the seed in PKCS#8 (`OneAsymmetricKey`) format; see
//! [`ED25519_PKCS8_PREFIX`] and [`wrap_ed25519_seed_in_pkcs8`]. Both paths
//! produce deterministic 64-byte signatures identical to Solana's
//! `ed25519-dalek` output. Confirmed empirically by the Phase 0 spike against
//! workerd 4.112.0.
//!
//! ## What this module deliberately does NOT do
//!
//! - **No transaction wire-format logic.** That belongs in a later phase
//!   (Phase 3 of the port plan), mirroring BeThere's `solana_escrow/wire.rs`.
//! - **No keypair generation.** Signing is deterministic; generation would
//!   need a CSPRNG that does not exist in `wasm32-unknown-unknown` without
//!   extra glue.
//! - **No Solana SDK dependency.** This crate must compile to wasm; pulling
//!   in `solana-sdk` would reintroduce the `getrandom` problem.

use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

/// The WebCrypto algorithm name for Ed25519.
///
/// Per the W3C Web Crypto API spec ("Algorithm Identifiers for the WebCrypto
/// API" — Ed25519 / Ed448), the canonical `AlgorithmIdentifier.name` is the
/// literal string `"Ed25519"`. Workerd inherits this from V8.
const ALG_ED25519: &str = "Ed25519";

/// The WebCrypto algorithm name for SHA-256 (used by [`sha256`]).
///
/// Per the W3C Web Crypto API, `SubtleCrypto.digest` accepts the algorithm
/// name `"SHA-256"` (hyphenated). `crypto.subtle.digest("SHA-256", data)` is
/// V8-native and is the hash the worker-resident signer uses for Solana PDA
/// derivation (Plan 002 §2 D4 — `create_program_address` is one streaming
/// SHA-256 over `seeds ++ [bump] ++ b"ProgramDerivedAddress" ++ program_id`).
/// Solana's on-chain derivation uses the same SHA-256, so byte-parity holds.
const ALG_SHA256: &str = "SHA-256";

/// Required seed length for Ed25519 (per RFC 8032 — the secret scalar input).
pub const ED25519_SEED_LEN: usize = 32;

/// Required signature length for Ed25519 (per RFC 8032 — R ‖ S, 32 + 32 bytes).
pub const ED25519_SIG_LEN: usize = 64;

/// The PKCS#8 `PrivateKeyInfo` prefix for an Ed25519 private key.
///
/// V8's SubtleCrypto implementation treats `importKey("raw", 32_bytes, "Ed25519", ...)`
/// as a **public** key import (because Ed25519 public keys are also 32 bytes —
/// ambiguous!), and rejects `["sign"]` usage on a public key with
/// `"Attempt to import public Ed25519 key with invalid usage 'sign'"`.
///
/// The fix is to wrap the 32-byte seed in a PKCS#8 `OneAsymmetricKey` structure.
/// For Ed25519 (OID `1.3.101.112`) the DER encoding is a fixed 16-byte prefix
/// immediately followed by the 32-byte seed (48 bytes total):
///
/// ```text
/// SEQUENCE {                          30 2e
///   INTEGER 0 (version)                 02 01 00
///   SEQUENCE {                          30 05
///     OID 1.3.101.112 (Ed25519)           06 03 2b 65 70
///   }
///   OCTET STRING {                      04 22
///     OCTET STRING (32 bytes seed)        04 20 <seed...>
///   }
/// }
/// ```
///
/// Discovered empirically by the Phase 0 spike (issue 003) against
/// workerd 4.112.0 / V8 2025-10-01 compatibility date.
pub const ED25519_PKCS8_PREFIX: &[u8] = &[
    0x30, 0x2e, // SEQUENCE, length 46
    0x02, 0x01, 0x00, // INTEGER 0 (version)
    0x30, 0x05, // SEQUENCE, length 5 (algorithm identifier)
    0x06, 0x03, 0x2b, 0x65, 0x70, // OID 1.3.101.112 (Ed25519)
    0x04, 0x22, // OCTET STRING, length 34 (private key wrapper)
    0x04, 0x20, // OCTET STRING, length 32 (the actual seed)
];

/// RFC 8032 test vector 1 (empty message), the canonical "does my Ed25519 work?"
/// check. Inputs and expected output from RFC 8032 §7.1.
///
/// Used by the live spike endpoint and by the wasm-runtime test (when run
/// under `wrangler dev` / `wasm-bindgen-test`). Not asserted at native
/// `cargo test` time because `crypto.subtle` is not present outside a JS
/// runtime — that's a feature, not a bug: the spike endpoint is the test.
pub const RFC8032_TEST_1: TestVector = TestVector {
    name: "RFC 8032 §7.1 Test 1 (empty message)",
    // Real RFC 8032 §7.1 Test 1 SECRET KEY (verbatim from the RFC). An earlier
    // draft of this file fabricated the seed's tail bytes — the live spike
    // surfaced the mismatch by producing a divergent signature, which is
    // exactly what the spike endpoint was designed to catch.
    seed_hex: "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
    msg_hex: "",
    expected_pub_hex: "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
    expected_sig_hex: "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
};

/// RFC 8032 test vector 2 (1-byte message), to confirm non-empty messages
/// also round-trip through SubtleCrypto.
pub const RFC8032_TEST_2: TestVector = TestVector {
    name: "RFC 8032 §7.1 Test 2 (1-byte message)",
    seed_hex: "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
    msg_hex: "72",
    expected_pub_hex: "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
    expected_sig_hex: "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
};

/// An RFC 8032 known-answer test vector.
///
/// Kept as plain `&str` (not parsed `Vec<u8>`) so the constants above can
/// live in `const` context — they document themselves without runtime cost.
#[derive(Debug, Clone, Copy)]
pub struct TestVector {
    /// Human-readable name for log output.
    pub name: &'static str,
    /// 32-byte secret seed, hex-encoded.
    pub seed_hex: &'static str,
    /// Message bytes, hex-encoded (may be empty).
    pub msg_hex: &'static str,
    /// Expected public key (32 bytes), hex-encoded. Used to verify `derive_public_key`.
    pub expected_pub_hex: &'static str,
    /// Expected signature (64 bytes), hex-encoded. Used to verify `sign_ed25519`.
    pub expected_sig_hex: &'static str,
}

// ---------------------------------------------------------------------------
// Public signing API
// ---------------------------------------------------------------------------

/// Sign `msg` with an Ed25519 `seed` via V8 SubtleCrypto.
///
/// `seed` MUST be exactly 32 bytes (RFC 8032 secret scalar input). Returns the
/// 64-byte signature (`R ‖ S`). Identical `(seed, msg)` always produces
/// identical output (Ed25519 is deterministic — pure function of the inputs).
///
/// # Errors
/// Returns a `String` describing the failure at the first step that broke:
/// - `"seed must be exactly 32 bytes"` — caller bug, never retriable.
/// - `"failed to get crypto.subtle: ..."` — runtime misconfig, retriable.
/// - `"importKey rejected: ..."` — **the spike failure signal**. If this
///   fires with a `NotSupportedError`, workerd's V8 does not accept PKCS#8
///   Ed25519 keys and the worker-resident signer port cannot proceed via
///   SubtleCrypto (fall back to a wasm ed25519 crate or to the native relayer).
/// - `"sign rejected: ..."` — same severity as above.
///
/// # Panics
/// Never. All panics are caught upstream and turned into `Err`.
pub async fn sign_ed25519(seed: &[u8], msg: &[u8]) -> Result<Vec<u8>, String> {
    if seed.len() != ED25519_SEED_LEN {
        return Err(format!(
            "seed must be exactly {ED25519_SEED_LEN} bytes, got {}",
            seed.len()
        ));
    }

    // `extractable=false` is the security best practice for a signing key: the
    // CryptoKey cannot be exported back out via `exportKey`, so a downstream
    // bug cannot exfiltrate the seed via the SubtleCrypto surface.
    let key = import_ed25519_seed(seed, false).await?;

    let data = Uint8Array::new_with_length(msg.len() as u32);
    data.copy_from(msg);

    let algorithm = Object::new();
    Reflect::set(
        &algorithm,
        &JsValue::from_str("name"),
        &JsValue::from_str(ALG_ED25519),
    )
    .map_err(|e| format!("sign: failed to set algorithm.name: {e:?}"))?;

    let sig_js = subtle_call("sign", &[algorithm.into(), key, data.into()]).await?;

    js_buffer_to_vec(&sig_js)
}

/// Derive the 32-byte Ed25519 public key from a 32-byte `seed` via SubtleCrypto.
///
/// Useful for the live spike endpoint so the caller can compare both signature
/// AND pubkey against RFC 8032 vectors. Also useful at worker boot to log the
/// relayer's pubkey without ever exposing the seed.
///
/// **Implementation note:** Ed25519 CryptoKeys in WebCrypto do NOT support the
/// `deriveBits` operation (only ECDH/X25519 keys do). The only way to obtain
/// the public key is to import the seed with `extractable=true` and call
/// `exportKey("jwk", key)` — the resulting JWK's `x` field is the base64url-
/// encoded 32-byte public key. We import separately from [`sign_ed25519`] so
/// the signing key stays non-extractable.
///
/// # Errors
/// Same shape as [`sign_ed25519`]; additionally surfaces `"exportKey rejected:
/// ..."` if V8 refuses the JWK export (shouldn't happen for a key imported
/// `extractable=true`, but the spike endpoint reports it explicitly).
pub async fn derive_public_key(seed: &[u8]) -> Result<Vec<u8>, String> {
    if seed.len() != ED25519_SEED_LEN {
        return Err(format!(
            "seed must be exactly {ED25519_SEED_LEN} bytes, got {}",
            seed.len()
        ));
    }

    // Must be extractable=true so exportKey succeeds. The returned CryptoKey
    // is dropped at the end of this function; the signing path keeps using
    // a separate non-extractable import.
    let key = import_ed25519_seed(seed, true).await?;

    // subtle.exportKey("jwk", key) → { kty:"OKP", crv:"Ed25519", x:"<b64url>", d:"<b64url>" }
    let jwk = subtle_call("exportKey", &[JsValue::from_str("jwk"), key]).await?;

    let jwk_obj = Object::try_from(&jwk)
        .cloned()
        .ok_or_else(|| "exportKey did not return an object".to_string())?;

    let x_val = Reflect::get(&jwk_obj, &JsValue::from_str("x"))
        .map_err(|e| format!("JWK has no `x` field: {e:?}"))?;
    let x_str = x_val
        .as_string()
        .ok_or_else(|| "JWK `x` is not a string".to_string())?;

    // JWK base64url (no padding) → 32 raw bytes.
    let bytes = decode_base64url(&x_str)?;
    if bytes.len() != ED25519_SEED_LEN {
        return Err(format!(
            "JWK `x` decoded to {} bytes, expected {ED25519_SEED_LEN}",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Hash `bytes` with SHA-256 via SubtleCrypto, returning the 32-byte digest.
///
/// This is the worker-resident signer's PDA-derivation hash (Plan 002 §2 D4).
/// Solana's `create_program_address` is one streaming SHA-256 over
/// `seeds ++ [bump] ++ b"ProgramDerivedAddress" ++ program_id`; SubtleCrypto's
/// `digest("SHA-256", data)` produces byte-identical output to `sha2::Sha256`
/// (and to `solana_program::hash::hash`), so the worker derives the same PDAs
/// as `solana-sdk` for identical inputs. Confirmed against known vectors under
/// a JS runtime (see `sha256_of_empty_matches_known_vector`, `#[ignore]`-gated
/// because `crypto.subtle` is absent from native `cargo test`).
///
/// # Errors
/// - `"failed to get crypto.subtle: ..."` — runtime misconfig, retriable.
/// - `"digest rejected: ..."` — V8 refused the call (shouldn't happen for
///   SHA-256, which is mandatory in the WebCrypto spec).
/// - `"digest returned N bytes, expected 32"` — V8 bug; SHA-256 is always 32.
///
/// # Panics
/// Never.
pub async fn sha256(bytes: &[u8]) -> Result<[u8; 32], String> {
    let data = Uint8Array::new_with_length(bytes.len() as u32);
    data.copy_from(bytes);

    let digest = subtle_call("digest", &[JsValue::from_str(ALG_SHA256), data.into()]).await?;

    let out = js_buffer_to_vec(&digest)?;
    if out.len() != 32 {
        return Err(format!("digest returned {} bytes, expected 32", out.len()));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    Ok(arr)
}

// ---------------------------------------------------------------------------
// Internal helpers (mirror BeThere's `worker/src/crypto.rs`)
// ---------------------------------------------------------------------------

/// Get the global `crypto.subtle` object from the workerd runtime.
///
/// Mirrors BeThere's `get_subtle_crypto`. Workerd exposes `crypto` as a global
/// (per the WebCrypto API); `subtle` is its sub-namespace.
fn get_subtle_crypto() -> Result<Object, String> {
    let global = js_sys::global();

    let crypto_val = Reflect::get(&global, &JsValue::from_str("crypto"))
        .map_err(|e| format!("failed to get global crypto: {e:?}"))?;

    let subtle_val = Reflect::get(&crypto_val, &JsValue::from_str("subtle"))
        .map_err(|e| format!("failed to get crypto.subtle: {e:?}"))?;

    Object::try_from(&subtle_val)
        .cloned()
        .ok_or_else(|| "crypto.subtle is not an object".to_string())
}

/// Wrap a 32-byte Ed25519 seed in the PKCS#8 `OneAsymmetricKey` structure that
/// V8 SubtleCrypto expects for private key imports.
///
/// Returns a 48-byte vector: [`ED25519_PKCS8_PREFIX`] (16 bytes) followed by
/// the 32-byte seed. Pure / deterministic / allocation-only.
fn wrap_ed25519_seed_in_pkcs8(seed: &[u8]) -> Result<Vec<u8>, String> {
    if seed.len() != ED25519_SEED_LEN {
        return Err(format!(
            "seed must be exactly {ED25519_SEED_LEN} bytes, got {}",
            seed.len()
        ));
    }
    let mut out = Vec::with_capacity(ED25519_PKCS8_PREFIX.len() + ED25519_SEED_LEN);
    out.extend_from_slice(ED25519_PKCS8_PREFIX);
    out.extend_from_slice(seed);
    Ok(out)
}

/// Import a 32-byte Ed25519 seed as a SubtleCrypto signing key.
///
/// Uses `importKey("pkcs8", wrapped_seed, {name:"Ed25519"}, extractable, ["sign"])`.
///
/// **Why PKCS#8, not `"raw"`:** V8's SubtleCrypto treats `"raw"` Ed25519 imports
/// as **public** key imports (Ed25519 public keys are also 32 bytes — the
/// format is ambiguous). It then rejects `["sign"]` usage with
/// `"Attempt to import public Ed25519 key with invalid usage 'sign'"`.
/// Wrapping the seed in PKCS#8 (`OneAsymmetricKey`) makes the private-key
/// intent unambiguous. See [`ED25519_PKCS8_PREFIX`] for the exact DER layout.
///
/// **Why `extractable` is a parameter:** signing keys should be `false` (a
/// signing CryptoKey cannot be exfiltrated via `exportKey`). Pubkey
/// derivation needs `true` so `exportKey("jwk")` succeeds (Ed25519 has no
/// `deriveBits` operation in WebCrypto — see [`derive_public_key`]).
async fn import_ed25519_seed(seed: &[u8], extractable: bool) -> Result<JsValue, String> {
    let pkcs8 = wrap_ed25519_seed_in_pkcs8(seed)?;

    let key_data = Uint8Array::new_with_length(pkcs8.len() as u32);
    key_data.copy_from(&pkcs8);

    let algorithm = Object::new();
    Reflect::set(
        &algorithm,
        &JsValue::from_str("name"),
        &JsValue::from_str(ALG_ED25519),
    )
    .map_err(|e| format!("importKey: failed to set algorithm.name: {e:?}"))?;

    let usages = Array::new();
    usages.push(&JsValue::from_str("sign"));

    subtle_call(
        "importKey",
        &[
            JsValue::from_str("pkcs8"),
            key_data.into(),
            algorithm.into(),
            JsValue::from_bool(extractable),
            usages.into(),
        ],
    )
    .await
}

/// Call a SubtleCrypto method by name with positional args and await the
/// resulting Promise.
///
/// Mirrors BeThere's `subtle_call` verbatim — the same pattern that already
/// works in production for RSA-SHA256 and HMAC-SHA256 there. We carry it
/// unchanged so the only variable in the spike is the algorithm identifier,
/// not the calling convention.
async fn subtle_call(method: &str, args: &[JsValue]) -> Result<JsValue, String> {
    let subtle = get_subtle_crypto()?;

    let fn_val = Reflect::get(&subtle, &JsValue::from_str(method))
        .map_err(|e| format!("subtle.{method} not found: {e:?}"))?;

    let fn_js = js_sys::Function::from(fn_val);

    // `call0`..`call5` cover every SubtleCrypto method we use (importKey=5,
    // sign=3, deriveBits=3). The match is exhaustive on arity; longer arg
    // lists would need `Function::call` with a spread, which we don't need.
    let result = match args.len() {
        0 => fn_js.call0(&subtle),
        1 => fn_js.call1(&subtle, &args[0]),
        2 => fn_js.call2(&subtle, &args[0], &args[1]),
        3 => fn_js.call3(&subtle, &args[0], &args[1], &args[2]),
        4 => fn_js.call4(&subtle, &args[0], &args[1], &args[2], &args[3]),
        5 => fn_js.call5(&subtle, &args[0], &args[1], &args[2], &args[3], &args[4]),
        _ => return Err(format!("subtle_call: too many args ({})", args.len())),
    }
    .map_err(|e| format!("subtle.{method}() call failed: {e:?}"))?;

    JsFuture::from(Promise::from(result))
        .await
        .map_err(|e| format!("subtle.{method}() promise rejected: {e:?}"))
}

/// Convert a JS `ArrayBuffer` or `Uint8Array` into a Rust `Vec<u8>`.
///
/// SubtleCrypto methods return one or the other depending on the method
/// (`sign` returns `ArrayBuffer`, `deriveBits` returns `ArrayBuffer`); both
/// carry the raw bytes we need.
fn js_buffer_to_vec(val: &JsValue) -> Result<Vec<u8>, String> {
    // Mirror BeThere's `worker/src/crypto.rs::js_buffer_to_vec`:
    // `Uint8Array::try_from(&JsValue)` does not compile (the `From` impl is
    // for owned `JsValue`, not `&JsValue`), so we check via `is_instance_of`
    // and clone the JsValue into the typed wrapper. Both branches are
    // infallible after the instanceof check passes.
    if val.is_instance_of::<js_sys::ArrayBuffer>() {
        let arr = js_sys::ArrayBuffer::from(val.clone());
        let view = Uint8Array::new(&arr);
        let mut buf = vec![0u8; view.length() as usize];
        view.copy_to(&mut buf);
        return Ok(buf);
    }

    if val.is_instance_of::<Uint8Array>() {
        let view = Uint8Array::from(val.clone());
        let mut buf = vec![0u8; view.length() as usize];
        view.copy_to(&mut buf);
        return Ok(buf);
    }

    Err("expected ArrayBuffer or Uint8Array".to_string())
}

// ---------------------------------------------------------------------------
// Pure parsing helpers (unit-testable natively)
// ---------------------------------------------------------------------------

/// Decode a hex string into bytes. Accepts upper- or lower-case; rejects
/// odd-length input and non-hex characters with a descriptive error.
///
/// Used by the live spike endpoint to parse `seed_hex` / `msg_hex` from the
/// HTTP body. Pure — no runtime dependency — so we can unit-test it at native
/// `cargo test` time.
pub(crate) fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err(format!("hex string must have even length, got {}", s.len()));
    }

    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_nibble(bytes[i])?;
        let lo = hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

/// Encode bytes as a lowercase hex string (no `0x` prefix).
///
/// Symmetric inverse of [`decode_hex`]. Used by the spike endpoint to format
/// the response payload.
pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode one hex character to its 0–15 nibble value.
fn hex_nibble(c: u8) -> Result<u8, String> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(format!("invalid hex character: {c:?}")),
    }
}

/// Encode bytes as standard base64 (RFC 4648 §4) with mandatory `=` padding.
///
/// Companion to [`decode_base64_standard`]; used by the worker-resident signer's
/// `sendTransaction` path, which carries the wire transaction as a base64-encoded
/// string with `{encoding:"base64"}` (Plan 002 §2 D7 / risk R7). Pure / no I/O,
/// so it is unit-testable at native `cargo test` time. Kept local to this module
/// alongside the existing base64 *decoders* so the whole base64 surface lives in
/// one place and we avoid pulling the `base64` crate into the wasm binary.
pub(crate) fn encode_base64_standard(bytes: &[u8]) -> String {
    const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    // `div_ceil(3)` is the number of 3-byte groups (ceil handles the 1- or 2-byte
    // tail); each group emits 4 base64 chars. MSRV ≥ 1.73 so `div_ceil` is stable.
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        // Pad short tail chunks with zeros so the 24-bit group is well-formed;
        // the `chunk.len()` checks below emit `=` instead of the zero-derived
        // trailing chars, matching RFC 4648.
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_STD[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_STD[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_STD[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_STD[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode an unpadded base64url string into bytes (RFC 7515 §2 / JWK encoding).
///
/// JWK field values (`x`, `d`, etc.) are base64url with no `=` padding. Pure —
/// no runtime dependency — so we can unit-test it at native `cargo test` time.
///
/// Behaviour:
/// - accepts upper- or lower-case, with or without trailing `=` padding
/// - rejects input whose pre-padding length is not a multiple of 4
/// - rejects non-base64 characters
pub(crate) fn decode_base64url(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    // Map URL-safe alphabet to canonical base64, then re-use the standard
    // decoder logic. Cheaper than writing a second table-driven decoder.
    let canonical: String = s
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            _ => c,
        })
        .collect();
    let padded = match canonical.len() % 4 {
        0 => canonical,
        2 => format!("{canonical}=="),
        3 => format!("{canonical}="),
        n => return Err(format!("invalid base64 length (mod 4 = {n}): {s}")),
    };
    decode_base64_standard(&padded)
}

/// Standard base64 decoder (RFC 4648 §4) with mandatory padding.
///
/// Used internally by [`decode_base64url`] after the URL→standard alphabet
/// remap so we don't duplicate the bit-packing logic. Pure / no I/O.
fn decode_base64_standard(s: &str) -> Result<Vec<u8>, String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err(format!(
            "base64 input must be a multiple of 4 bytes, got {}",
            bytes.len()
        ));
    }

    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        let a = b64_char(bytes[i])?;
        let b = b64_char(bytes[i + 1])?;
        // c and d may be '=' (padding), treated as 0 for packing purposes.
        let c = if bytes[i + 2] == b'=' {
            // If c is padding, d MUST also be padding (else input is malformed).
            if bytes[i + 3] != b'=' {
                return Err("base64 malformed: padding only on third char".to_string());
            }
            0
        } else {
            b64_char(bytes[i + 2])?
        };
        let d = if bytes[i + 3] == b'=' {
            0
        } else {
            b64_char(bytes[i + 3])?
        };

        out.push((a << 2) | (b >> 4));
        if bytes[i + 2] != b'=' {
            out.push((b << 4) | (c >> 2));
        }
        if bytes[i + 3] != b'=' {
            out.push((c << 6) | d);
        }
        i += 4;
    }
    Ok(out)
}

/// Decode one standard-base64 character to its 0–63 index.
fn b64_char(c: u8) -> Result<u8, String> {
    match c {
        b'A'..=b'Z' => Ok(c - b'A'),
        b'a'..=b'z' => Ok(c - b'a' + 26),
        b'0'..=b'9' => Ok(c - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(format!("invalid base64 character: {c:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ----- hex round-trip ---------------------------------------------------

    #[test]
    fn decode_hex_accepts_lowercase() {
        assert_eq!(
            decode_hex("deadbeef").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
    }

    #[test]
    fn decode_hex_accepts_uppercase() {
        assert_eq!(
            decode_hex("DEADBEEF").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
    }

    #[test]
    fn decode_hex_accepts_mixed_case() {
        assert_eq!(
            decode_hex("DeAdBeEf").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
    }

    #[test]
    fn decode_hex_trims_whitespace() {
        assert_eq!(
            decode_hex("  deadbeef\n").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
    }

    #[test]
    fn decode_hex_empty_string_returns_empty_vec() {
        assert!(decode_hex("").unwrap().is_empty());
    }

    #[test]
    fn decode_hex_rejects_odd_length() {
        let err = decode_hex("abc").unwrap_err();
        assert!(err.contains("even length"), "got: {err}");
    }

    #[test]
    fn decode_hex_rejects_non_hex() {
        let err = decode_hex("xy").unwrap_err();
        assert!(err.contains("invalid hex"), "got: {err}");
    }

    #[test]
    fn encode_hex_is_lowercase_and_unprefixed() {
        assert_eq!(encode_hex(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
    }

    #[test]
    fn encode_hex_empty_is_empty_string() {
        assert_eq!(encode_hex(&[]), "");
    }

    #[test]
    fn hex_roundtrip_preserves_bytes() {
        let original: Vec<u8> = (0..=255).collect();
        let encoded = encode_hex(&original);
        let decoded = decode_hex(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    // ----- RFC 8032 vectors are well-formed ---------------------------------

    #[test]
    fn rfc8032_test_1_seed_is_32_bytes() {
        let seed = decode_hex(RFC8032_TEST_1.seed_hex).unwrap();
        assert_eq!(seed.len(), ED25519_SEED_LEN);
    }

    #[test]
    fn rfc8032_test_1_msg_is_empty() {
        let msg = decode_hex(RFC8032_TEST_1.msg_hex).unwrap();
        assert!(msg.is_empty(), "RFC 8032 Test 1 must have an empty message");
    }

    #[test]
    fn rfc8032_test_1_pubkey_is_32_bytes() {
        let pk = decode_hex(RFC8032_TEST_1.expected_pub_hex).unwrap();
        assert_eq!(pk.len(), ED25519_SEED_LEN);
    }

    #[test]
    fn rfc8032_test_1_signature_is_64_bytes() {
        let sig = decode_hex(RFC8032_TEST_1.expected_sig_hex).unwrap();
        assert_eq!(sig.len(), ED25519_SIG_LEN);
    }

    #[test]
    fn rfc8032_test_2_seed_is_32_bytes() {
        let seed = decode_hex(RFC8032_TEST_2.seed_hex).unwrap();
        assert_eq!(seed.len(), ED25519_SEED_LEN);
    }

    #[test]
    fn rfc8032_test_2_msg_is_single_byte() {
        let msg = decode_hex(RFC8032_TEST_2.msg_hex).unwrap();
        assert_eq!(msg, vec![0x72]);
    }

    #[test]
    fn rfc8032_test_2_signature_is_64_bytes() {
        let sig = decode_hex(RFC8032_TEST_2.expected_sig_hex).unwrap();
        assert_eq!(sig.len(), ED25519_SIG_LEN);
    }

    // ----- constants are consistent -----------------------------------------

    #[test]
    fn alg_ed25519_string_is_canonical_w3c_identifier() {
        // The W3C WebCrypto spec mandates the literal "Ed25519"; workerd's V8
        // rejects anything else (e.g. "ED25519", "ed25519") with a
        // NotSupportedError. Pinning this here catches typo regressions.
        assert_eq!(ALG_ED25519, "Ed25519");
    }

    #[test]
    fn alg_sha256_string_is_canonical_w3c_identifier() {
        // WebCrypto's `digest` accepts the hyphenated "SHA-256" only; V8 rejects
        // "SHA256" / "sha-256" with a NotSupportedError. Pinning here catches a
        // typo regression that would surface only at PDA-derivation time.
        assert_eq!(ALG_SHA256, "SHA-256");
    }

    // ----- base64 standard encoder (sendTransaction wire-tx encoding) --------

    #[test]
    fn encode_base64_standard_handles_empty_input() {
        assert_eq!(encode_base64_standard(b""), "");
    }

    #[test]
    fn encode_base64_standard_matches_rfc_4648_test_vectors() {
        // RFC 4648 §10 canonical vectors — the same fixtures every base64
        // implementation is graded against. The sendTransaction wire tx is
        // 348 bytes (a non-multiple-of-3 tail), so the two-byte / one-byte
        // padded tails below are the cases that actually occur in production.
        assert_eq!(encode_base64_standard(b"f"), "Zg==");
        assert_eq!(encode_base64_standard(b"fo"), "Zm8=");
        assert_eq!(encode_base64_standard(b"foo"), "Zm9v");
        assert_eq!(encode_base64_standard(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64_standard(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64_standard(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn encode_base64_standard_round_trips_with_decode_base64_standard() {
        // The encoder must produce output the sibling decoder accepts and
        // reproduces — the sendTransaction path encodes and any future
        // fixture-based parser would decode.
        use super::{decode_base64_standard, encode_base64_standard};
        for case in [
            &b""[..],
            &b"\x00"[..],
            &b"abc"[..],
            &b"execute_hedge wire payload"[..],
            &(0u8..=255).collect::<Vec<u8>>(),
        ] {
            let encoded = encode_base64_standard(case);
            let decoded = decode_base64_standard(&encoded).expect("round-trip decodes");
            assert_eq!(decoded, case, "round-trip mismatch for {encoded}");
        }
    }

    // ----- sha256 runtime behaviour (JS-runtime only) ----------------------

    #[tokio::test]
    #[ignore = "crypto.subtle is absent from native cargo test; run under \
                wrangler dev or wasm-bindgen-test to exercise the V8 path"]
    async fn sha256_of_empty_matches_known_vector() {
        // NIST FIPS 180-4 / RFC 6234 canonical empty-input SHA-256 digest.
        // PDA derivation byte-parity with solana-sdk depends on V8 producing
        // exactly this value. Mirrors the spike's runtime-verification model
        // for Ed25519 (issue 003): the native test pins the expected vector;
        // the JS runtime proves the bridge produces it.
        let digest = super::sha256(b"").await.expect("sha256 of empty succeeds");
        let expected =
            decode_hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
                .expect("hex decodes");
        assert_eq!(digest.as_slice(), expected.as_slice());
    }

    #[tokio::test]
    #[ignore = "crypto.subtle is absent from native cargo test; run under \
                wrangler dev or wasm-bindgen-test to exercise the V8 path"]
    async fn sha256_of_abc_matches_known_vector() {
        // NIST FIPS 180-4 test vector: sha256("abc"). A second, non-empty
        // vector guards against a degenerate "always return empty-input hash"
        // bug and confirms multi-byte inputs hash correctly.
        let digest = super::sha256(b"abc").await.expect("sha256 of abc succeeds");
        let expected =
            decode_hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                .expect("hex decodes");
        assert_eq!(digest.as_slice(), expected.as_slice());
    }

    // ----- PKCS#8 wrapping (the V8 "raw" ambiguity fix) --------------------

    #[test]
    fn pkcs8_prefix_is_exactly_16_bytes() {
        assert_eq!(ED25519_PKCS8_PREFIX.len(), 16);
    }

    #[test]
    fn pkcs8_prefix_starts_with_sequence_header() {
        // SEQUENCE tag (0x30) + length 46 (0x2e). Hardcoded so a byte-swap
        // typo in the constant is caught immediately.
        assert_eq!(&ED25519_PKCS8_PREFIX[0..2], &[0x30, 0x2e]);
    }

    #[test]
    fn pkcs8_prefix_contains_ed25519_oid() {
        // OID 1.3.101.112 = 0x2b 0x65 0x70. Appears at bytes 9..12 of the prefix.
        assert_eq!(&ED25519_PKCS8_PREFIX[9..12], &[0x2b, 0x65, 0x70]);
    }

    #[test]
    fn pkcs8_prefix_inner_octet_string_declares_32_byte_seed() {
        // The last two bytes of the prefix declare the inner OCTET STRING
        // length as 32 (0x20) — the seed length. A wrong value here would
        // cause V8 to reject every key import with a length mismatch.
        assert_eq!(&ED25519_PKCS8_PREFIX[14..16], &[0x04, 0x20]);
    }

    #[test]
    fn wrap_seed_produces_48_byte_pkcs8_for_32_byte_seed() {
        let seed = decode_hex(RFC8032_TEST_1.seed_hex).unwrap();
        let pkcs8 = wrap_ed25519_seed_in_pkcs8(&seed).unwrap();
        assert_eq!(pkcs8.len(), 48);
    }

    #[test]
    fn wrap_seed_prepends_prefix_verbatim() {
        let seed = decode_hex(RFC8032_TEST_1.seed_hex).unwrap();
        let pkcs8 = wrap_ed25519_seed_in_pkcs8(&seed).unwrap();
        assert_eq!(&pkcs8[..ED25519_PKCS8_PREFIX.len()], ED25519_PKCS8_PREFIX);
    }

    #[test]
    fn wrap_seed_appends_seed_after_prefix() {
        let seed = decode_hex(RFC8032_TEST_1.seed_hex).unwrap();
        let pkcs8 = wrap_ed25519_seed_in_pkcs8(&seed).unwrap();
        assert_eq!(&pkcs8[ED25519_PKCS8_PREFIX.len()..], &seed[..]);
    }

    #[test]
    fn wrap_seed_rejects_wrong_length() {
        assert!(wrap_ed25519_seed_in_pkcs8(&[]).is_err());
        assert!(wrap_ed25519_seed_in_pkcs8(&[0u8; 31]).is_err());
        assert!(wrap_ed25519_seed_in_pkcs8(&[0u8; 33]).is_err());
    }

    // ----- base64url decoding (JWK `x` extraction) -------------------------
    //
    // JWK field values are base64url without padding. We test against small
    // hand-verifiable vectors rather than a 32-byte value because:
    //   1. the decoder is generic — it doesn't care about input length;
    //   2. hand-encoding 32 bytes is brittle and the wrong place to invest
    //      trust (the live spike endpoint validates the real 32-byte path
    //      against workerd's V8, which is the authoritative encoder).
    //
    // Vectors (manually verified against `base64url(0x41..)`):
    //   ""        → []
    //   "QQ"      → [0x41]                  (1 byte; 1 char before padding)
    //   "TWE"     → [0x41, 0x61]            (2 bytes; "Aa" in ASCII)
    //   "QUJD"    → [0x41, 0x42, 0x43]      (3 bytes; "ABC" in ASCII)
    //   "QUJDRA"  → [0x41, 0x42, 0x43, 0x44] (4 bytes; "ABCD" — multiple of 3+1)
    //
    // The same decoder accepts padded input ("QQ==") too, since some V8
    // versions historically emitted padding despite the JWK spec forbidding it.

    #[test]
    fn b64url_decodes_empty_string_to_empty_vec() {
        assert_eq!(decode_base64url("").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn b64url_decodes_single_byte_without_padding() {
        // 0x41 ('A') → base64url "QQ" (no padding per JWK spec).
        assert_eq!(decode_base64url("QQ").unwrap(), vec![0x41]);
    }

    #[test]
    fn b64url_decodes_single_byte_with_padding() {
        // Same input, padded form. We accept both for forward-compat with
        // encoders that ignore the JWK "no padding" rule.
        assert_eq!(decode_base64url("QQ==").unwrap(), vec![0x41]);
    }

    #[test]
    fn b64url_decodes_two_bytes_without_padding() {
        // 0x4D 0x61 ("Ma") → 6-bit groups 010011 010110 000100 → "TWE".
        // Verified by manual bit-packing (T=19, W=22, E=4).
        assert_eq!(decode_base64url("TWE").unwrap(), vec![0x4D, 0x61]);
    }

    #[test]
    fn b64url_decodes_two_bytes_with_padding() {
        // Same input, padded form. We accept both for forward-compat with
        // encoders that ignore the JWK "no padding" rule.
        assert_eq!(decode_base64url("TWE=").unwrap(), vec![0x4D, 0x61]);
    }

    #[test]
    fn b64url_decodes_three_bytes_no_padding_needed() {
        // 3 bytes is the natural base64 block size — no padding, 4 chars out.
        assert_eq!(decode_base64url("QUJD").unwrap(), vec![0x41, 0x42, 0x43]);
    }

    #[test]
    fn b64url_decodes_four_bytes_across_block_boundary() {
        // 4 bytes = 1 full block + 1 byte remainder → "QUJDRA" (6 chars).
        assert_eq!(
            decode_base64url("QUJDRA").unwrap(),
            vec![0x41, 0x42, 0x43, 0x44]
        );
    }

    #[test]
    fn b64url_decodes_url_safe_alphabet() {
        // Standard base64 uses '+' and '/'; URL-safe uses '-' and '_'.
        // 0xfb 0xff 0xbf → standard "+/+/=" → URL-safe "-_-_" (no padding).
        assert_eq!(decode_base64url("-_-_").unwrap(), vec![0xfb, 0xff, 0xbf]);
    }

    #[test]
    fn b64url_rejects_invalid_length_mod_one() {
        // Length 5 (mod 4 = 1) is never valid base64 — even with padding
        // it would imply a malformed final block.
        assert!(decode_base64url("AAAAA").is_err());
    }

    #[test]
    fn b64url_rejects_invalid_chars() {
        assert!(decode_base64url("AB!C").is_err());
    }

    #[test]
    fn b64url_rejects_malformed_padding() {
        // "=" on third char but not fourth is malformed.
        assert!(decode_base64url("AB=C").is_err());
    }

    // Note: the actual `sign_ed25519` / `derive_public_key` functions are
    // exercised by the live spike endpoint (`POST /spike/ed25519`) under
    // `wrangler dev`. They cannot be tested at native `cargo test` time
    // because they require the V8 SubtleCrypto runtime, which is not present
    // outside workerd. That separation is intentional — the spike endpoint
    // IS the test.
}
