//! Phase 4 — Solana JSON-RPC client for the worker-resident signer.
//!
//! Two calls, both fire-and-forget over `worker::Fetch`:
//! - [`get_latest_blockhash`] — `getLatestBlockhash`, base58-decoded to 32 raw
//!   bytes for the message wire format ([`super::wire`]).
//! - [`send_transaction`] — `sendTransaction` with a base64-encoded wire
//!   transaction (Plan 002 §2 D7 / risk R7), returning the base58 signature.
//!
//! No commitment polling (mirrors the relayer's `submit_with_client`, which
//! broadcasts via `send_transaction` without `send_and_confirm`). The edge node
//! can poll the signature on its own schedule; confirmation config is out of
//! scope (Plan 002 §3).
//!
//! # Testability split
//!
//! The JSON *parsing* — the part most likely to silently break when an RPC
//! changes its response shape — is factored into pure helpers
//! ([`build_request`], [`parse_blockhash_b58`], [`parse_signature_b58`]) that
//! are unit-pinned against recorded fixtures in native `cargo test`. The async
//! [`get_latest_blockhash`] / [`send_transaction`] wrappers are thin shells
//! around `worker::Fetch`; their live behaviour is exercised in the devnet
//! round-trip (Plan 002 T13), not in unit tests (no `worker::Fetch` outside a
//! Workers runtime).

use serde_json::Value;
use worker::{Fetch, Headers, Method, Request, RequestInit};

/// JSON-RPC request id. The worker carries one in-flight RPC at a time per
/// dispatch, so a fixed id is sufficient and keeps the request body stable
/// (useful for fixture byte-comparisons).
const JSONRPC_ID: u64 = 1;

/// Worker-side typed errors for the Solana RPC surface.
///
/// Distinct variants let the dispatch layer log the failure mode precisely: a
/// [`RpcError::BadResponse`] is a parse / shape surprise (record-only), while a
/// [`RpcError::ServerError`] is the RPC rejecting the request (e.g. an
/// already-expired blockhash) — the operator should see the server's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// The response body was not valid JSON or did not match the expected
    /// JSON-RPC result shape for this method.
    BadResponse(String),
    /// The RPC returned a JSON-RPC `error` object (non-zero code). Carries the
    /// server's `message` verbatim for the dispatch log.
    ServerError(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadResponse(msg) => write!(f, "bad rpc response: {msg}"),
            Self::ServerError(msg) => write!(f, "rpc server error: {msg}"),
        }
    }
}

impl std::error::Error for RpcError {}

/// Build a JSON-RPC 2.0 request body for `method` with the supplied `params`.
///
/// Pure / deterministic. `params` is a [`serde_json::Value`] so the caller can
/// pass an empty array (`Value::Array(vec![])`) for `getLatestBlockhash` or a
/// mixed `[string, object]` array for `sendTransaction`. Hardcodes `jsonrpc:"2.0"`
/// and the fixed [`JSONRPC_ID`] — both are part of the wire contract the unit
/// fixtures pin.
fn build_request(method: &str, params: Value) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": JSONRPC_ID,
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Extract the server-side `error.message` from a JSON-RPC response, if any.
///
/// Returns `None` when the response carries a `result` (no error). Used by both
/// parsers to surface RPC-level rejections before the result-shape check, so an
/// "blockhash not found" surfaces as [`RpcError::ServerError`] rather than a
/// misleading "missing result.value.blockhash".
fn json_error_msg(err_value: &Value) -> String {
    err_value
        .get("message")
        .and_then(|m| m.as_str())
        .map(|m| m.to_string())
        .unwrap_or_else(|| format!("{err_value}"))
}

/// Parse a `getLatestBlockhash` JSON-RPC response, returning the base58
/// blockhash string.
///
/// Expected success shape:
/// ```json
/// {"jsonrpc":"2.0","result":{"context":{"slot":N},"value":{"blockhash":"<b58>","lastValidBlockHeight":N}},"id":1}
/// ```
/// Pure — the async [`get_latest_blockhash`] wrapper base58-decodes the
/// returned string into the 32 raw bytes the wire format needs.
fn parse_blockhash_b58(body: &str) -> Result<String, RpcError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| RpcError::BadResponse(format!("invalid JSON: {e}")))?;
    if let Some(err) = v.get("error") {
        return Err(RpcError::ServerError(json_error_msg(err)));
    }
    let blockhash = v
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|value| value.get("blockhash"))
        .and_then(|b| b.as_str())
        .ok_or_else(|| RpcError::BadResponse("missing result.value.blockhash".to_string()))?;
    Ok(blockhash.to_string())
}

/// Parse a `sendTransaction` JSON-RPC response, returning the base58 signature.
///
/// Expected success shape:
/// ```json
/// {"jsonrpc":"2.0","result":"<b58-signature>","id":1}
/// ```
/// Pure — the signature is returned verbatim (base58); the dispatch layer does
/// not decode it.
fn parse_signature_b58(body: &str) -> Result<String, RpcError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| RpcError::BadResponse(format!("invalid JSON: {e}")))?;
    if let Some(err) = v.get("error") {
        return Err(RpcError::ServerError(json_error_msg(err)));
    }
    let signature = v
        .get("result")
        .and_then(|r| r.as_str())
        .ok_or_else(|| RpcError::BadResponse("missing result (signature string)".to_string()))?;
    Ok(signature.to_string())
}

/// POST a JSON-RPC request body to `rpc_url` and return the response text.
///
/// Shared by [`get_latest_blockhash`] and [`send_transaction`]. Mirrors the
/// `worker::Fetch` pattern in `crate::execution::send_to_broker`. Non-2xx
/// statuses surface as a `worker::Error` with the `edge::rpc` greppable prefix
/// and a truncated body excerpt (so a 500 with a useful message is visible in
/// the dispatch log without dumping megabytes).
async fn post_jsonrpc(rpc_url: &str, body: &str) -> worker::Result<String> {
    let headers = Headers::new();
    headers.set("content-type", "application/json")?;
    headers.set("accept", "application/json")?;

    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(worker::wasm_bindgen::JsValue::from_str(body)));

    let req = Request::new_with_init(rpc_url, &init)?;
    let mut resp = Fetch::Request(req).send().await?;
    let status = resp.status_code();
    // Read the body before any branching — `text()` takes `self`, so capture
    // status first (it is `&self`). A non-2xx still wants the body for the
    // error message.
    let text = resp.text().await?;
    if !(200..300).contains(&status) {
        let excerpt: String = text.chars().take(256).collect();
        return Err(worker::Error::from(format!(
            "edge::rpc HTTP {status}: {excerpt}"
        )));
    }
    Ok(text)
}

/// Fetch the latest blockhash from the cluster at `rpc_url`.
///
/// Returns the 32 raw bytes (the wire format keys off raw bytes, not base58).
/// The base58 decode of the RPC's `blockhash` field is the only fallible step
/// beyond the network call; a malformed value surfaces as a `worker::Error`
/// with the `edge::rpc` prefix.
///
/// # Errors
/// - Network / non-2xx → `worker::Error("edge::rpc HTTP ...")`.
/// - Unparseable response → `worker::Error("edge::rpc getLatestBlockhash: ...")`.
/// - Non-32-byte blockhash → `worker::Error("edge::rpc blockhash decoded to N bytes, expected 32")`.
pub async fn get_latest_blockhash(rpc_url: &str) -> worker::Result<[u8; 32]> {
    let req = build_request("getLatestBlockhash", Value::Array(vec![]));
    let body = post_jsonrpc(rpc_url, &req).await?;

    let blockhash_b58 = parse_blockhash_b58(&body)
        .map_err(|e| worker::Error::from(format!("edge::rpc getLatestBlockhash: {e}")))?;

    let bytes = bs58::decode(&blockhash_b58)
        .into_vec()
        .map_err(|e| worker::Error::from(format!("edge::rpc blockhash base58 decode: {e}")))?;
    if bytes.len() != 32 {
        return Err(worker::Error::from(format!(
            "edge::rpc blockhash decoded to {} bytes, expected 32",
            bytes.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Broadcast a signed wire transaction to the cluster at `rpc_url`.
///
/// Encodes `wire_tx` (signature compact-array ++ message, see
/// [`super::tx::assemble_transaction`]) as standard base64 with
/// `{encoding:"base64"}` per risk R7 — NOT base58, NOT JSON. Returns the
/// base58 signature the RPC echoes back.
///
/// # Errors
/// - Network / non-2xx → `worker::Error("edge::rpc HTTP ...")`.
/// - Unparseable response → `worker::Error("edge::rpc sendTransaction: ...")`.
pub async fn send_transaction(rpc_url: &str, wire_tx: &[u8]) -> worker::Result<String> {
    let b64 = crate::subtle::encode_base64_standard(wire_tx);
    let params = Value::Array(vec![
        Value::String(b64),
        serde_json::json!({"encoding": "base64"}),
    ]);
    let req = build_request("sendTransaction", params);
    let body = post_jsonrpc(rpc_url, &req).await?;

    parse_signature_b58(&body)
        .map_err(|e| worker::Error::from(format!("edge::rpc sendTransaction: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- request builder ------------------------------------------------------

    #[test]
    fn build_request_get_latest_blockhash_has_empty_params() {
        let body = build_request("getLatestBlockhash", Value::Array(vec![]));
        let v: Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], JSONRPC_ID);
        assert_eq!(v["method"], "getLatestBlockhash");
        assert!(v["params"].is_array(), "params is an array");
        assert_eq!(v["params"].as_array().unwrap().len(), 0, "empty params");
    }

    #[test]
    fn build_request_send_transaction_carries_b64_and_encoding_object() {
        // The wire-tx base64 is opaque to the builder; the test pins the
        // params *shape* (string + {encoding:"base64"}) — risk R7's exact
        // contract. A wrong encoding here produces a confusing RPC rejection.
        let b64 = "AAABsignatureandmessage==".to_string();
        let params = Value::Array(vec![
            Value::String(b64.clone()),
            serde_json::json!({"encoding": "base64"}),
        ]);
        let body = build_request("sendTransaction", params);
        let v: Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(v["method"], "sendTransaction");
        assert_eq!(v["params"][0], b64, "first param is the base64 tx");
        assert_eq!(v["params"][1]["encoding"], "base64", "encoding object");
    }

    // --- getLatestBlockhash parser -------------------------------------------

    // Realistic success body. The blockhash is a known 32-byte base58 value
    // (the fixture program id reused here) so the bs58 decode below is
    // well-defined and byte-pinnable.
    const BLOCKHASH_B58: &str = "FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh";
    // Raw string (`r#"..."#`) so the JSON's double-quotes need no backslash
    // escaping — the escaped form confused the formatter and risked a silent
    // quote-mismatch. The body is a realistic getLatestBlockhash success.
    const BLOCKHASH_SUCCESS_BODY: &str = r#"{"jsonrpc":"2.0","result":{"context":{"slot":295000000,"apiVersion":"2.0"},"value":{"blockhash":"FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh","lastValidBlockHeight":310000000}},"id":1}"#;

    #[test]
    fn parse_blockhash_extracts_value_blockhash() {
        let b58 = parse_blockhash_b58(BLOCKHASH_SUCCESS_BODY).expect("parses");
        assert_eq!(b58, BLOCKHASH_B58);
    }

    #[test]
    fn parse_blockhash_then_bs58_decode_is_thirty_two_bytes() {
        // Mirror the decode step `get_latest_blockhash` performs after parsing,
        // so the full (parse → decode) path is covered natively against a known
        // 32-byte value (the same program id pinned across the wire/pda/tx
        // fixtures).
        let b58 = parse_blockhash_b58(BLOCKHASH_SUCCESS_BODY).expect("parses");
        let bytes = bs58::decode(&b58).into_vec().expect("decodes");
        assert_eq!(bytes.len(), 32);
        // Cross-check against the raw bytes pinned in `pda::tests` / `wire::tests`.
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
    fn parse_blockhash_surfaces_server_error_message() {
        // An expired / not-found blockhash comes back as a JSON-RPC error
        // object; surfacing its message verbatim beats a misleading shape error.
        let body =
            r#"{"jsonrpc":"2.0","error":{"code":-32001,"message":"Blockhash not found"},"id":1}"#;
        let err = parse_blockhash_b58(body).unwrap_err();
        match err {
            RpcError::ServerError(msg) => assert!(msg.contains("Blockhash not found")),
            other => panic!("expected ServerError, got {other:?}"),
        }
    }

    #[test]
    fn parse_blockhash_rejects_malformed_json() {
        let err = parse_blockhash_b58("{not json").unwrap_err();
        assert!(matches!(err, RpcError::BadResponse(_)));
    }

    #[test]
    fn parse_blockhash_rejects_missing_result_value() {
        // A result without the nested value.blockhash is a shape surprise.
        let body = r#"{"jsonrpc":"2.0","result":{},"id":1}"#;
        let err = parse_blockhash_b58(body).unwrap_err();
        assert!(matches!(err, RpcError::BadResponse(_)));
    }

    // --- sendTransaction parser ----------------------------------------------

    // The signature string the codebase already uses in `types::tests` fixtures
    // — reusing it keeps the corpus coherent. The parser does not decode it
    // (send_transaction returns base58 verbatim), so any base58 string works.
    const SIGNATURE_B58: &str =
        "3qR1YzAeyvYUdyiudx9Z7V4nCFQJ8AZbWixWBxTsEbjsA7kT7uy96SEWwBHZknHXt8epmot38TQ2B5yZLavQKueq";
    const SEND_SUCCESS_BODY: &str = r#"{"jsonrpc":"2.0","result":"3qR1YzAeyvYUdyiudx9Z7V4nCFQJ8AZbWixWBxTsEbjsA7kT7uy96SEWwBHZknHXt8epmot38TQ2B5yZLavQKueq","id":1}"#;

    #[test]
    fn parse_signature_extracts_result_string() {
        let sig = parse_signature_b58(SEND_SUCCESS_BODY).expect("parses");
        assert_eq!(sig, SIGNATURE_B58);
    }

    #[test]
    fn parse_signature_surfaces_server_error_message() {
        // A common sendTransaction rejection: blockhash expired. The server's
        // message must reach the dispatch log, not be swallowed.
        let body =
            r#"{"jsonrpc":"2.0","error":{"code":-32003,"message":"Blockhash not found"},"id":1}"#;
        let err = parse_signature_b58(body).unwrap_err();
        match err {
            RpcError::ServerError(msg) => assert!(msg.contains("Blockhash not found")),
            other => panic!("expected ServerError, got {other:?}"),
        }
    }

    #[test]
    fn parse_signature_rejects_non_string_result() {
        // A numeric / object result is a shape surprise (the spec says string).
        let body = r#"{"jsonrpc":"2.0","result":42,"id":1}"#;
        assert!(matches!(
            parse_signature_b58(body).unwrap_err(),
            RpcError::BadResponse(_)
        ));
    }

    // --- round-trip: send_transaction's base64 encode step --------------------
    //
    // `send_transaction` base64-encodes the wire tx before building the request.
    // The encoder itself is pinned in `subtle::tests`; this asserts the encoded
    // value lands in the request body at params[0], which is the only RPC-side
    // transformation the wire tx undergoes.

    #[test]
    fn send_transaction_request_carries_base64_of_wire_tx() {
        // A representative wire-tx prefix: 1-signer compact count ++ 64-byte
        // signature ++ message header. Only the encode→params[0] wiring matters.
        let wire_tx: Vec<u8> = std::iter::once(0x01u8)
            .chain(std::iter::repeat(0xab).take(64))
            .chain([0x01, 0x00, 0x02])
            .collect();
        let b64 = crate::subtle::encode_base64_standard(&wire_tx);
        let params = Value::Array(vec![
            Value::String(b64.clone()),
            serde_json::json!({"encoding": "base64"}),
        ]);
        let req = build_request("sendTransaction", params);
        let v: Value = serde_json::from_str(&req).expect("valid json");
        assert_eq!(
            v["params"][0], b64,
            "wire tx is base64-encoded at params[0]"
        );
        // The encoder/decoder round-trip is pinned in `subtle::tests`
        // (`encode_base64_standard_round_trips_with_decode_base64_standard`),
        // and `decode_base64_standard` is private to `subtle`. This test's
        // concern is purely that the encoded value lands at params[0] — no
        // decode needed here.
        assert!(!b64.is_empty(), "encoded wire tx is non-empty");
    }
}
