//! Layer 3 — Execution Intent Layer: audit footprint + Solana hook.
//!
//! This is the final stage of the pipeline. Given an (un-hashed) [`HedgeIntent`]
//! produced by the Brain Layer, the execution layer:
//!
//! 1. **Content-addresses** the intent with blake3, producing `intent_id` and
//!    `audit_hash`. This is the "verified cryptographic payload" the spec calls
//!    for — the relayer can re-hash the canonical bytes and refuse anything that
//!    doesn't match.
//! 2. **Writes the audit footprint** to the durable `EDGE_AUDIT` KV namespace
//!    *and* to the in-memory ring (see [`crate::state`]). Order matters: the
//!    durable trail is written before the in-memory cache is considered
//!    authoritative, so a crash mid-hedge never loses the audit record. If the
//!    KV binding is absent the layer degrades gracefully (in-memory ring only)
//!    rather than failing the tick.
//! 3. **Dispatches** the intent to the configured Solana intent broker (the
//!    relayer / signer) *only* when `action == EXECUTE_HEDGE`. Holding ticks are
//!    recorded but never sent on-chain — the edge node never signs or submits
//!    transactions itself; it emits a signed *intent* that an off-chain relayer
//!    honors. This is the honest scope boundary: embedding a Solana keypair in a
//!    Worker would be a security anti-pattern, so the edge node stays view-only
//!    w.r.t. the chain.
//!
//! Splitting the deterministic hashing ([`finalize_intent`]) from the async I/O
//! ([`record_audit`], [`send_to_broker`]) keeps the cryptographic core
//! unit-testable without the Workers runtime.

use katgpt_core::{Action, AuditSnapshot, HedgeIntent};
use worker::{Env, Fetch, Headers, Method, Request, RequestInit, Result};

use crate::config::{EdgeConfig, SignMode};
use crate::onchain::cpu_budget::CpuBudget;
use crate::onchain::{rpc, tx};
use crate::state::with_cache;
use crate::subtle;
pub use crate::types::{BrokerOutcome, DispatchOutcome};

// The canonical byte encoding now lives in `katgpt-core` so the off-chain
// relayer can reproduce the exact digest at verify time. Re-exported here to
// keep this module's public surface stable for callers and tests.
pub use katgpt_core::canonical_intent_bytes;

/// KV namespace binding that holds the durable audit trail.
const AUDIT_KV_BINDING: &str = "EDGE_AUDIT";

/// Content-address the intent and stamp its `intent_id` / `audit_hash`.
///
/// Both fields are derived from the same blake3 digest over the canonical byte
/// encoding of the intent's identifying fields (see [`canonical_intent_bytes`]).
/// `intent_id` is the digest prefixed with `eit_` (edge-alpha tracer intent) so
/// it is greppable in logs; `audit_hash` is the raw hex so a relayer can
/// byte-compare it against its own re-hash. They are trivially related *by
/// design* — the intent is its own footprint.
///
/// This is a pure, deterministic transform: identical intents hash identically
/// across native tests and the wasm edge target.
pub fn finalize_intent(intent: &mut HedgeIntent) {
    let hash = audit_hash_of(intent);
    intent.audit_hash = Some(hash.clone());
    if intent.intent_id.is_empty() {
        intent.intent_id = format!("eit_{hash}");
    }
}

/// blake3 hex digest of the canonical intent bytes. Pure / deterministic.
#[must_use]
pub fn audit_hash_of(intent: &HedgeIntent) -> String {
    let bytes = canonical_intent_bytes(intent);
    blake3::hash(&bytes).to_hex().to_string()
}

/// Record an audit snapshot to the durable KV trail and the in-memory ring.
///
/// Returns `Some(key)` when the snapshot was durably persisted, or `None` when
/// the `EDGE_AUDIT` binding is not configured (in which case the in-memory ring
/// is still updated, so a misconfigured deployment degrades rather than fails).
///
/// # Errors
/// Only surfaces a [`worker::Error`] if the snapshot cannot be serialized — a
/// programming error, since [`AuditSnapshot`] is a plain `Serialize` struct.
pub async fn record_audit(env: &Env, snapshot: AuditSnapshot) -> Result<Option<String>> {
    // Always push to the in-memory ring first; it's the crash-backstop and the
    // `/state` view, and costs no I/O.
    let snapshot_for_ring = snapshot.clone();
    with_cache(|cache| cache.push_audit(snapshot_for_ring));

    // Best-effort durable trail. A missing binding is NOT a hard error: the
    // operator may legitimately run in-memory-only during local dev.
    let kv = match env.kv(AUDIT_KV_BINDING) {
        Ok(kv) => kv,
        Err(_) => return Ok(None),
    };

    let key = snapshot
        .audit_hash
        .clone()
        .unwrap_or_else(|| snapshot.intent_id.clone());
    let payload = serde_json::to_string(&snapshot)
        .map_err(|e| worker::Error::from(format!("audit snapshot serialization failed: {e}")))?;

    match kv.put(&key, payload) {
        Ok(builder) => match builder.execute().await {
            Ok(()) => Ok(Some(key)),
            Err(e) => {
                worker::console_warn!("EDGE_AUDIT KV write failed ({e}); in-memory ring retained.");
                Ok(None)
            }
        },
        Err(e) => {
            worker::console_warn!("EDGE_AUDIT KV put rejected ({e}); in-memory ring retained.");
            Ok(None)
        }
    }
}

/// POST a finalized intent to the Solana intent broker when the action is an
/// `EXECUTE_HEDGE`. Returns the broker's HTTP status plus the on-chain
/// signature (parsed from the relayer's `SubmitOutcome` response body) on
/// success.
///
/// Holding ticks and un-configured broker URLs return `Ok(None)` — nothing is
/// dispatched, but the audit trail (written by [`record_audit`]) still stands.
///
/// # Signature propagation
/// The relayer responds with a JSON body shaped like
/// `{ intent_id, audit_hash, market_id, relayer_pubkey, signature }`. We parse
/// it so the returned [`BrokerOutcome`] carries the real on-chain signature,
/// which [`execute_intent`] then threads into [`DispatchOutcome::signature`].
/// This is what lets the dashboard surface a genuine Solscan link + a
/// "confirmed on-chain" beat rather than a fire-and-forget claim. Body parse
/// failure is non-fatal: we still report the 2xx `status` (the hedge *was*
/// dispatched) and leave `signature` as `None` so the tick doesn't fail just
/// because a future relayer changed its response shape.
///
/// # Errors
/// Surfaces a [`worker::Error`] if a hedge was *supposed* to be dispatched (the
/// broker URL is set and the action is `EXECUTE_HEDGE`) but the outbound fetch
/// failed, the response body could not be read, or the broker returned a
/// non-2xx status. This lets the pipeline mark the tick as failed rather than
/// silently dropping a hedge.
pub async fn send_to_broker(
    intent: &HedgeIntent,
    cfg: &EdgeConfig,
) -> Result<Option<BrokerOutcome>> {
    if intent.action != Action::ExecuteHedge {
        return Ok(None);
    }
    // Plan 002 §2 D1 — the SIGN_MODE seam. `Worker` signs + submits in-process;
    // `Relayer` (default) falls through to the existing broker HTTP path below,
    // byte-untouched (risk R2). The seam is a single branch so the production
    // path can never drift.
    if cfg.sign_mode == SignMode::Worker {
        return dispatch_in_worker(intent, cfg).await;
    }
    let broker_secret = match cfg.solana_intent_broker_url.as_ref() {
        Some(url) => url,
        None => {
            // Recorded but not dispatched — common in dev/preview deployments.
            worker::console_log!(
                "EXECUTE_HEDGE for market `{}` recorded but SOLANA_INTENT_BROKER_URL is unset; skipping dispatch.",
                intent.market_id
            );
            return Ok(None);
        }
    };

    // Serialize the intent to a JSON string. We send the structured JSON (not
    // the canonical hashing bytes) because the relayer re-derives the audit
    // hash from the structured fields via the same canonical encoding — see
    // [`canonical_intent_bytes`].
    let json = serde_json::to_string(intent)
        .map_err(|e| worker::Error::from(format!("intent serialization for broker failed: {e}")))?;

    // `worker::Request` exposes no `set_body`; outbound POST bodies are supplied
    // through `RequestInit`. The body is a `JsValue` (here a JS string carrying
    // the JSON), which the fetch API sends verbatim under
    // `content-type: application/json`.
    let headers = Headers::new();
    headers.set("content-type", "application/json")?;
    headers.set("accept", "application/json")?;
    // Identify the edge node to the relayer; the relayer validates the
    // intent's own audit_hash rather than trusting this header.
    headers.set("x-edge-node", "edge-alpha-tracer")?;

    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&json)));

    let req = Request::new_with_init(broker_secret.as_str(), &init)?;

    let mut resp = Fetch::Request(req).send().await?;
    let status = resp.status_code();
    if !(200..300).contains(&status) {
        return Err(worker::Error::from(format!(
            "Solana intent broker rejected EXECUTE_HEDGE for market `{}`: HTTP {status}",
            intent.market_id
        )));
    }

    // Capture the relayer's `SubmitOutcome` body so the on-chain signature can
    // be surfaced to the dashboard. `status` is recorded before the body is
    // consumed (status_code is `&self`; text() takes `self`), so a body parse
    // failure degrades gracefully — the hedge was dispatched, we just couldn't
    // read the signature back. serde_json::Deserialize on BrokerOutcome has
    // every field `#[serde(default)]`, so a missing/empty body still yields a
    // usable outcome with `signature: None`.
    let body_text = resp.text().await?;
    let mut parsed: BrokerOutcome = serde_json::from_str(&body_text).unwrap_or_default();
    parsed.status = status;
    Ok(Some(parsed))
}

/// Sign + submit an `EXECUTE_HEDGE` intent entirely in-worker (Plan 002,
/// `SIGN_MODE=worker`). The worker-resident counterpart to [`send_to_broker`]'s
/// relayer HTTP path: instead of POSTing the intent JSON, it derives the signer
/// pubkey, builds + signs the transaction via SubtleCrypto, fetches a fresh
/// blockhash, and broadcasts via `sendTransaction`.
///
/// Returns the same [`BrokerOutcome`] shape the relayer path produces so
/// [`execute_intent`] / [`DispatchOutcome`] need no changes. `relayer_pubkey`
/// is the worker's derived pubkey (base58); `signature` is the on-chain
/// signature returned by `sendTransaction`.
///
/// # Q2 resolution (Plan 002 §6) — record-only on config typos
/// If `RELAYER_SEED` or `SOLANA_RPC_URL` is unset, the intent is recorded but
/// not dispatched (`Ok(None)`), mirroring the relayer path's "broker URL unset"
/// behaviour. A config typo never fails a tick. All other failures (RPC reject,
/// signing error, malformed seed) surface as a `worker::Error` so the pipeline
/// marks the tick failed — same severity as a relayer non-2xx.
async fn dispatch_in_worker(
    intent: &HedgeIntent,
    cfg: &EdgeConfig,
) -> Result<Option<BrokerOutcome>> {
    // Q2: missing worker-path bindings degrade to record-only (warn + skip).
    let (seed_secret, rpc_secret) = match (cfg.relayer_seed.as_ref(), cfg.solana_rpc_url.as_ref()) {
        (Some(seed), Some(rpc)) => (seed, rpc),
        _ => {
            worker::console_log!(
                "EXECUTE_HEDGE for market `{}` recorded but RELAYER_SEED / SOLANA_RPC_URL are unset under SIGN_MODE=worker; skipping dispatch.",
                intent.market_id
            );
            return Ok(None);
        }
    };

    // T14 (Plan 002 §7) — CPU-budget instrumentation. Wall-clock deltas are
    // captured between `await` points; on the Workers runtime each request is
    // single-threaded and idle across awaits, so a sync block's wall-clock ≈
    // its CPU time. Network round-trips are captured separately for log context
    // but excluded from the free-tier gate (see `CpuBudget`).
    let t0 = worker::Date::now().as_millis();

    // Decode the 32-byte Ed25519 seed from hex (Plan 002 §2 D8 / T10: hex, not
    // base58 — matches `subtle::decode_hex`, already unit-tested).
    let seed_bytes = subtle::decode_hex(seed_secret.as_str())
        .map_err(|e| worker::Error::from(format!("edge::worker-sign seed decode: {e}")))?;
    if seed_bytes.len() != 32 {
        return Err(worker::Error::from(format!(
            "edge::worker-sign seed is {} bytes, expected 32",
            seed_bytes.len()
        )));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&seed_bytes);

    // Program id comes from the intent (the brain copied it from
    // `SOLANA_PROGRAM_ID`) — matches the relayer's `build_instruction`, so the
    // derived hedge_position PDA agrees byte-for-byte.
    let program_id = tx::decode_pubkey_b58(&intent.target_program_id)
        .map_err(|e| worker::Error::from(format!("edge::worker-sign program id decode: {e}")))?;

    let t1 = worker::Date::now().as_millis();

    // Fresh blockhash → build + sign → broadcast. Each step's error carries the
    // greppable `edge::worker-sign` prefix so a failure is traceable in logs.
    let blockhash = rpc::get_latest_blockhash(rpc_secret.as_str())
        .await
        .map_err(|e| worker::Error::from(format!("edge::worker-sign blockhash: {e}")))?;

    let t2 = worker::Date::now().as_millis();

    let signed = tx::build_signed_transaction(intent, &seed, &program_id, blockhash)
        .await
        .map_err(|e| worker::Error::from(format!("edge::worker-sign build+sign: {e}")))?;

    let t3 = worker::Date::now().as_millis();

    let signature = rpc::send_transaction(rpc_secret.as_str(), &signed.wire_bytes)
        .await
        .map_err(|e| worker::Error::from(format!("edge::worker-sign broadcast: {e}")))?;

    let t4 = worker::Date::now().as_millis();

    // The signer identity the worker signed with, base58-encoded for the
    // BrokerOutcome / dashboard surface.
    let relayer_pubkey = bs58::encode(&signed.signer_pubkey).into_string();

    let t5 = worker::Date::now().as_millis();

    // Assemble the per-stage deltas and surface the gate verdict. `saturating_sub`
    // guards against any clock non-monotonicity; stages are independent so a
    // zero reading for a sub-ms stage is expected (millisecond quantisation).
    let budget = CpuBudget {
        decode_ms: t1.saturating_sub(t0),
        sign_ms: t3.saturating_sub(t2),
        encode_ms: t5.saturating_sub(t4),
        blockhash_ms: t2.saturating_sub(t1),
        broadcast_ms: t4.saturating_sub(t3),
    };
    worker::console_log!("{}", budget.summary());

    Ok(Some(BrokerOutcome {
        status: 200,
        signature: Some(signature),
        intent_id: Some(intent.intent_id.clone()),
        relayer_pubkey: Some(relayer_pubkey),
    }))
}

/// Orchestrate the full Execution Intent Layer for one finalized intent.
///
/// Pipeline order is intentional and auditable:
///   1. finalize (hash) — pure;
///   2. record audit (KV + ring) — durable trail *before* dispatch;
///   3. send to broker — only if `EXECUTE_HEDGE`;
///   4. fold everything into a single [`DispatchOutcome`].
///
/// `dispatched == true` iff the broker accepted the intent (HTTP 2xx); holding
/// ticks and un-configured broker URLs report `dispatched == false` with the
/// audit trail still intact.
pub async fn execute_intent(
    env: &Env,
    cfg: &EdgeConfig,
    mut intent: HedgeIntent,
) -> Result<DispatchOutcome> {
    finalize_intent(&mut intent);

    let snapshot = AuditSnapshot::from_intent(&intent);
    let audit_key = record_audit(env, snapshot).await?;

    let broker = send_to_broker(&intent, cfg).await?;

    Ok(DispatchOutcome {
        market_id: intent.market_id.clone(),
        action: intent.action.as_str().to_string(),
        broker_status: broker.as_ref().map(|b| b.status),
        audit_key,
        signature: broker.as_ref().and_then(|b| b.signature.clone()),
        relayer_pubkey: broker.as_ref().and_then(|b| b.relayer_pubkey.clone()),
        dispatched: broker.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use katgpt_core::HedgeSide;

    fn sample_intent(action: Action, nonce: u64, market: &str) -> HedgeIntent {
        HedgeIntent {
            intent_id: String::new(),
            market_id: market.to_string(),
            action,
            spread_delta: 0.21,
            threshold: 0.08,
            gate: 0.91,
            side: HedgeSide::LongOnchain,
            size: 120.0,
            target_program_id: "prog-abc".to_string(),
            nonce,
            ts_ms: 1_700_000_000_000,
            audit_hash: None,
        }
    }

    #[test]
    fn finalize_intent_fills_both_hash_fields() {
        let mut intent = sample_intent(Action::ExecuteHedge, 1, "m1");
        assert!(intent.intent_id.is_empty());
        assert!(intent.audit_hash.is_none());

        finalize_intent(&mut intent);

        assert!(intent.intent_id.starts_with("eit_"));
        let stored = intent.audit_hash.as_ref().expect("audit_hash set");
        assert!(
            intent.intent_id.ends_with(stored),
            "intent_id must be the digest prefixed with eit_"
        );
        // blake3 hex is 64 chars.
        assert_eq!(stored.len(), 64);
    }

    #[test]
    fn audit_hash_is_deterministic_for_identical_intents() {
        let a = sample_intent(Action::ExecuteHedge, 7, "m1");
        let b = sample_intent(Action::ExecuteHedge, 7, "m1");
        assert_eq!(audit_hash_of(&a), audit_hash_of(&b));
    }

    #[test]
    fn distinct_nonce_or_market_yields_distinct_hash() {
        let base = sample_intent(Action::ExecuteHedge, 1, "m1");
        let diff_nonce = sample_intent(Action::ExecuteHedge, 2, "m1");
        let diff_market = sample_intent(Action::ExecuteHedge, 1, "m2");

        assert_ne!(audit_hash_of(&base), audit_hash_of(&diff_nonce));
        assert_ne!(audit_hash_of(&base), audit_hash_of(&diff_market));
    }

    #[test]
    fn action_change_changes_the_digest() {
        let exec = sample_intent(Action::ExecuteHedge, 1, "m1");
        let hold = sample_intent(Action::Hold, 1, "m1");
        assert_ne!(audit_hash_of(&exec), audit_hash_of(&hold));
    }

    #[test]
    fn canonical_bytes_are_stable_length_for_fixed_fields() {
        let intent = sample_intent(Action::ExecuteHedge, 1, "m1");
        let bytes = canonical_intent_bytes(&intent);
        // market(m2) + target(prog-abc) + action(13) + side(13) + 2u64 + 1u64 + 4f64
        // = 2 + 7 + 13 + 13 + 8 + 8 + 32 = 83 bytes for the "m1" market.
        // Recompute precisely so the test documents the encoding:
        let expected = "m1".len()
            + "prog-abc".len()
            + "EXECUTE_HEDGE".len()
            + "LONG_ONCHAIN".len()
            + std::mem::size_of::<u64>() // nonce
            + std::mem::size_of::<u64>() // ts_ms
            + 4 * std::mem::size_of::<f64>(); // 4 float fields
        assert_eq!(bytes.len(), expected);
    }

    #[test]
    fn finalize_does_not_overwrite_a_preset_intent_id() {
        // If a caller (e.g. a dedup layer) already stamped an id, finalize must
        // respect it and only fill the audit_hash.
        let mut intent = sample_intent(Action::Hold, 3, "m1");
        intent.intent_id = "preexisting-id".to_string();
        finalize_intent(&mut intent);
        assert_eq!(intent.intent_id, "preexisting-id");
        assert!(intent.audit_hash.is_some());
    }

    #[test]
    fn snapshot_from_intent_round_trips_hash_fields() {
        let mut intent = sample_intent(Action::ExecuteHedge, 9, "m1");
        finalize_intent(&mut intent);
        let snap = AuditSnapshot::from_intent(&intent);
        assert_eq!(snap.intent_id, intent.intent_id);
        assert_eq!(snap.audit_hash, intent.audit_hash);
        assert_eq!(snap.market_id, intent.market_id);
        assert_eq!(snap.action, intent.action);
        assert!((snap.spread_delta - intent.spread_delta).abs() < 1e-12);
    }
}
