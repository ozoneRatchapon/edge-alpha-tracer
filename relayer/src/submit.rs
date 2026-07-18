//! Orchestrate the full submit lifecycle for one verified intent.
//!
//! This module is the single place that ties the four stateless building blocks
//! together into the relayer's actual job:
//!
//! 1. **Verify** ([`crate::verify`]) — re-derive the blake3 audit hash and
//!    refuse anything that does not match. This is the security boundary; the
//!    relayer never signs an intent whose canonical bytes it cannot reproduce.
//! 2. **Build** ([`crate::instruction`]) — map the verified intent onto a pure,
//!    deterministic Solana [`Instruction`] for the target program.
//! 3. **Sign** — assemble a [`Transaction`] from the instruction, the relayer's
//!    pubkey as fee payer / sole signer, and a fresh recent blockhash queried
//!    from the RPC.
//! 4. **Submit** — broadcast the signed transaction via [`RpcClient`] and return
//!    the on-chain [`Signature`].
//!
//! ## Why a separate module
//!
//! Keeping the orchestration here (rather than inlining it into the HTTP
//! handler) lets the same path be driven by the binary in `bin/relayerd.rs`,
//! by integration tests against an in-process mock RPC, and — eventually — by
//! a retry queue that re-submits intents whose first attempt returned a
//! [`RelayerError::Submit`] (the only retriable variant).
//!
//! ## Side effects
//!
//! The verify + build + sign portion is pure with respect to the network; only
//! [`submit`] and [`submit_with_client`] perform I/O (blockhash fetch +
//! broadcast). The split lets unit tests exercise the deterministic assembly
//! path without spinning up a mock RPC.

#![forbid(unsafe_code)]

use katgpt_core::HedgeIntent;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{hash::Hash, signature::Signature, signer::Signer, transaction::Transaction};
use tracing::{debug, info, instrument, warn};

use crate::instruction::{build_instruction, HEDGE_DISCRIMINATOR};
use crate::types::{RelayerError, RelayerResult};
use crate::verify::verify_intent;

/// The outcome of a successful submit. The relayer hands this back to the HTTP
/// layer, which surfaces it to the edge node as the JSON body of the 2xx
/// response.
///
/// All fields are safe to log and to return over HTTP — there are no secrets
/// here. `audit_hash` is a content address (not a MAC); `signature` is a public
/// attestation on-chain.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SubmitOutcome {
    /// The edge node's content-addressed intent id, echoed back so the caller
    /// can correlate the relayer's response with its own audit trail.
    pub intent_id: String,
    /// blake3 audit hash the relayer independently re-derived and matched.
    pub audit_hash: String,
    /// Market the hedge settled for.
    pub market_id: String,
    /// Relayer's signer pubkey (so the edge node can audit who signed).
    pub relayer_pubkey: String,
    /// On-chain signature of the broadcast transaction.
    pub signature: String,
}

// Commitment for the broadcast is intentionally **not** wired here yet: the
// relayer uses `RpcClient::send_transaction`, which broadcasts without waiting
// for a specific commitment level so the HTTP response stays sub-second. The
// edge node can poll the returned signature for finalization on its own
// schedule. When a configurable commitment becomes a product requirement, it
// should land as a `RelayerConfig` field (e.g. `broadcast_commitment`) and be
// threaded through `RpcClient::new_with_commitment` rather than a free const
// in this module — that keeps the choice operator-driven instead of
// hard-coded. (Plain comment, not a doc comment, because there is no item
// here to attach it to.)

/// Full lifecycle for one intent, using the relayer's configured RPC client.
///
/// Equivalent to [`submit_with_client`] with the client constructed inside the
/// call — kept as a convenience entry point for the binary and for callers that
/// do not need to inject a mock RPC.
///
/// # Errors
/// Every fallible stage surfaces a typed [`RelayerError`]. The HTTP layer maps
/// these onto status codes via [`RelayerError::http_status`].
pub async fn submit(
    intent: HedgeIntent,
    rpc_url: &str,
    // `Send + Sync` bound is required so the future produced by this function
    // (and by `submit_with_client`) is itself `Send` — which axum demands of
    // any handler that `await`s it inside a request.
    signer: &(impl Signer + Send + Sync),
) -> RelayerResult<SubmitOutcome> {
    let client = RpcClient::new(rpc_url.to_string());
    submit_with_client(intent, &client, signer).await
}

/// Full lifecycle for one intent, with an injectable RPC client.
///
/// This is the function integration tests call against an in-process mock RPC.
/// Production code goes through [`submit`].
///
/// # Pipeline order
/// 1. [`verify_intent`] — pure, no I/O. The cheapest decisive check fires
///    before any RPC round-trip.
/// 2. [`build_instruction`] — pure, no I/O.
/// 3. Fetch a recent blockhash from the RPC (the only network call before
///    signing).
/// 4. Assemble + sign the [`Transaction`] with the relayer as sole signer.
/// 5. Broadcast with confirmed commitment; map any RPC failure onto
///    [`RelayerError::Submit`].
///
/// # Errors
/// See the module docs and [`RelayerError`].
#[instrument(skip_all, fields(intent_id = %intent.intent_id, market_id = %intent.market_id))]
pub async fn submit_with_client(
    intent: HedgeIntent,
    client: &RpcClient,
    // `&(dyn Signer + Send + Sync)` (not bare `&dyn Signer`) so the future held
    // across the `await` is `Send`: a `&dyn Signer` without the auto traits is
    // *not* `Sync`, which would make the handler future non-`Send` and axum
    // would refuse the route. The `Send + Sync` bound preserves Send-ability
    // of the reference held while the RPC call is in flight.
    signer: &(dyn Signer + Send + Sync),
) -> RelayerResult<SubmitOutcome> {
    // 1. Verify before any I/O. Cheap, decisive, and the security boundary.
    verify_intent(&intent)?;
    debug!(target: "relayer::submit", "intent verified");

    // 2. Build the (pure, deterministic) instruction for this signer.
    let relayer_pubkey = signer.pubkey();
    let instruction = build_instruction(&intent, &relayer_pubkey)?;
    debug!(
        target: "relayer::submit",
        program = %instruction.program_id,
        discriminator = ?HEDGE_DISCRIMINATOR,
        data_len = instruction.data.len(),
        "instruction built"
    );

    // 3. Fetch a recent blockhash. A failure here is transient (RPC outage),
    //    so it maps onto the retriable Submit variant.
    let blockhash = fetch_recent_blockhash(client).await?;

    // 4. Assemble + sign. The relayer is the sole signer and the fee payer.
    let tx = Transaction::new_signed_with_payer(
        &[instruction],
        Some(&relayer_pubkey),
        &[signer],
        blockhash,
    );

    // 5. Broadcast. Confirmed commitment keeps the HTTP response sub-second.
    let signature = broadcast(client, &tx).await?;

    info!(
        target: "relayer::submit",
        signature = %signature,
        relayer_pubkey = %relayer_pubkey,
        "EXECUTE_HEDGE submitted on-chain"
    );

    Ok(SubmitOutcome {
        intent_id: intent.intent_id.clone(),
        audit_hash: intent.audit_hash.clone().unwrap_or_default(),
        market_id: intent.market_id.clone(),
        relayer_pubkey: relayer_pubkey.to_string(),
        signature: signature.to_string(),
    })
}

/// Fetch a recent blockhash from the RPC, mapped onto a typed error.
///
/// Solana's `get_latest_blockhash` is the right call here (rather than the
/// long-term blockhash fetch) because the relayer broadcasts within the same
/// request: we want the freshest hash, not the longest-valid one.
async fn fetch_recent_blockhash(client: &RpcClient) -> RelayerResult<Hash> {
    client
        .get_latest_blockhash()
        .await
        .map_err(|e| RelayerError::Submit(format!("get_latest_blockhash failed: {e}")))
}

/// Broadcast a signed transaction with the relayer's default commitment.
///
/// Wrapping the SDK call here does two things:
/// - applies the confirmed commitment consistently across the crate;
/// - centralizes the error mapping so all RPC submit failures land on the
///   retriable [`RelayerError::Submit`] variant.
async fn broadcast(client: &RpcClient, tx: &Transaction) -> RelayerResult<Signature> {
    match client.send_transaction(tx).await {
        Ok(sig) => Ok(sig),
        Err(e) => {
            // Don't dump the serialized transaction — it carries the relayer's
            // signature (public) but also exposes the instruction args, which
            // are fine to log but not worth the line noise. Log the SDK error.
            warn!(
                target: "relayer::submit",
                error = %e,
                "rpc send_transaction failed"
            );
            Err(RelayerError::Submit(format!(
                "send_transaction failed: {e}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use katgpt_core::{Action, HedgeSide};
    use solana_sdk::signer::keypair::Keypair;

    /// A finalized, verifiable intent whose `audit_hash` matches its canonical
    /// encoding. Tests clone this and mutate it to produce specific failure
    /// modes.
    fn finalized_intent() -> HedgeIntent {
        let mut intent = base_intent();
        let h = crate::verify::rederive_audit_hash(&intent);
        intent.intent_id = format!("eit_{h}");
        intent.audit_hash = Some(h);
        intent
    }

    fn base_intent() -> HedgeIntent {
        HedgeIntent {
            intent_id: String::new(),
            market_id: "market-relayer-1".to_string(),
            action: Action::ExecuteHedge,
            spread_delta: 0.31,
            threshold: 0.12,
            gate: 0.88,
            side: HedgeSide::ShortOnchain,
            size: 175.0,
            // The real hedge_program id (deployed on devnet). Using the system
            // program here would make `find_program_address` (now called in
            // `build_instruction` to derive the hedge_position PDA) hit its
            // "no viable bump" edge case for some intent_id seeds; a real
            // program id derives a PDA reliably for all seeds.
            target_program_id: "FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh".to_string(),
            nonce: 42,
            ts_ms: 1_700_000_420_000,
            audit_hash: None,
        }
    }

    /// Pure-path helper: verify + build + sign-without-broadcast.
    ///
    /// Confirms the deterministic portion of the pipeline succeeds for a
    /// well-formed intent + signer, without requiring an RPC round-trip.
    /// Anything past this point is the networked submit path, which needs a
    /// mock RPC and is exercised separately.
    fn assemble_signed_tx(
        intent: &HedgeIntent,
        signer: &(dyn Signer + Send + Sync),
    ) -> RelayerResult<Transaction> {
        verify_intent(intent)?;
        let pubkey = signer.pubkey();
        let instruction = build_instruction(intent, &pubkey)?;
        // Use a deterministic all-zero blockhash — purely a test fixture so the
        // transaction serializes without an RPC round-trip. The signature will
        // not be valid on-chain, but the *assembly* is what we are asserting.
        let blockhash = Hash::default();
        Ok(Transaction::new_signed_with_payer(
            &[instruction],
            Some(&pubkey),
            // `signer` is already `&dyn Signer`; `&[signer]` is therefore a
            // `&[&dyn Signer; 1]` which coerces cleanly to `&[&dyn Signer]`.
            &[signer],
            blockhash,
        ))
    }

    #[test]
    fn deterministic_assembly_succeeds_for_a_finalized_intent() {
        let intent = finalized_intent();
        let signer = Keypair::new();
        let tx = assemble_signed_tx(&intent, &signer).expect("signed assembly");
        assert_eq!(tx.message.instructions.len(), 1, "exactly one instruction");
        // Four account keys — the real `execute_hedge` account layout, not the
        // old 2-key placeholder. `build_instruction` now emits three account
        // metas (relayer, hedge_position PDA, system_program) and the Solana
        // message builder appends the instruction's program_id (hedge_program)
        // automatically. Solana orders keys writable-signers → readonly-signers
        // → writable-non-signers → readonly-non-signers, so the relayer is first:
        //   relayer (writable signer + fee payer), hedge_position PDA (writable
        //   non-signer), then the two readonly non-signers (program_id +
        //   system_program).
        assert_eq!(
            tx.message.account_keys.len(),
            4,
            "relayer + hedge_position PDA + program_id + system_program"
        );
        // The relayer is the first account key (fee payer + sole signer).
        assert_eq!(tx.message.account_keys[0], signer.pubkey());
        // The system program must be present — the on-chain `init` constraint
        // needs it for the rent transfer into the hedge_position PDA. Checked
        // by string equality to avoid pulling a system-program-id import into
        // this module.
        assert!(
            tx.message
                .account_keys
                .iter()
                .any(|k| k.to_string() == "11111111111111111111111111111111"),
            "system program must be an account key (init needs it)"
        );
    }

    #[test]
    fn a_tampered_intent_is_rejected_before_signing() {
        // The security boundary fires inside assemble, before any signing.
        let mut intent = finalized_intent();
        intent.size = 999.0;
        let signer = Keypair::new();
        let err = assemble_signed_tx(&intent, &signer).expect_err("tampered intent rejected");
        assert!(matches!(err, RelayerError::AuditHashMismatch { .. }));
        assert_eq!(err.http_status(), 400);
        assert!(!err.is_retriable());
    }

    #[test]
    fn a_hold_intent_is_rejected_before_signing() {
        let mut intent = finalized_intent();
        intent.action = Action::Hold;
        let signer = Keypair::new();
        let err = assemble_signed_tx(&intent, &signer).expect_err("HOLD rejected");
        assert!(matches!(err, RelayerError::NotExecuteHedge { .. }));
    }

    #[test]
    fn assembly_is_deterministic_for_same_intent_and_signer() {
        // Same (intent, signer) must produce identical signed bytes — this is
        // what makes the relayer's behavior reproducible in audits.
        let intent = finalized_intent();
        let signer = Keypair::new();

        let tx_a = assemble_signed_tx(&intent, &signer).expect("assemble a");
        let tx_b = assemble_signed_tx(&intent, &signer).expect("assemble b");

        let sig_a = tx_a.signatures[0];
        let sig_b = tx_b.signatures[0];
        assert_eq!(
            sig_a, sig_b,
            "deterministic blockhash + same intent + same signer ⇒ same signature"
        );
        assert_eq!(tx_a.message.instructions, tx_b.message.instructions);
    }

    #[test]
    fn different_signers_produce_different_signatures() {
        // The same intent signed by two different relayers must yield two
        // distinct signatures — the on-chain authority is per-relayer.
        let intent = finalized_intent();
        let signer_a = Keypair::new();
        let signer_b = Keypair::new();

        let tx_a = assemble_signed_tx(&intent, &signer_a).expect("assemble a");
        let tx_b = assemble_signed_tx(&intent, &signer_b).expect("assemble b");

        assert_ne!(
            tx_a.signatures[0], tx_b.signatures[0],
            "different signers must produce different signatures"
        );
        assert_eq!(
            tx_a.message.instructions, tx_b.message.instructions,
            "but the instruction data is signer-independent"
        );
    }

    #[test]
    fn submit_outcome_serializes_to_json() {
        // The HTTP layer returns this as the 2xx body — confirm the field
        // names are the wire names the edge node expects.
        let outcome = SubmitOutcome {
            intent_id: "eit_abc".to_string(),
            audit_hash: "0".repeat(64),
            market_id: "m1".to_string(),
            relayer_pubkey: "11111111111111111111111111111111".to_string(),
            signature: "1".repeat(64),
        };
        let json = serde_json::to_string(&outcome).expect("serialize");
        assert!(json.contains("\"intent_id\":\"eit_abc\""));
        assert!(json.contains("\"market_id\":\"m1\""));
        assert!(json.contains("\"signature\":"));
        assert!(json.contains("\"relayer_pubkey\":"));
    }

    #[test]
    fn submit_with_client_surfaces_a_verify_error_without_calling_rpc() {
        // A tampered intent must be rejected before the RPC is touched. We
        // confirm by passing an intent that fails verification and a client
        // that, if it were called, would have no way to succeed (we just pass
        // a real client pointed at an unreachable URL — but we never hit it).
        let mut intent = finalized_intent();
        intent.size = 999.0;
        let signer = Keypair::new();
        // Point at a URL that nothing is listening on; the test asserts the
        // function returns *before* any HTTP attempt.
        let client = RpcClient::new("http://127.0.0.1:1".to_string());

        // Use a small runtime so the test does not require a #[tokio::test].
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let err = rt
            .block_on(submit_with_client(intent, &client, &signer))
            .expect_err("verify must reject before RPC");
        assert!(matches!(err, RelayerError::AuditHashMismatch { .. }));
    }
}
