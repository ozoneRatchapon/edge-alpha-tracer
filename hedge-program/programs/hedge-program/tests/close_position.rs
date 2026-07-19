//! Integration tests for `close_position` — the devnet rent-reclaim instruction.
//!
//! These run the *real* compiled BPF binary inside [`litesvm`], so they
//! exercise Anchor's `has_one = relayer`, `close = relayer`, and PDA
//! re-derivation constraints exactly as they behave on-chain.
//!
//! # Pre-req
//!
//! The BPF `.so` must exist before `cargo test`. Build it once with either:
//!
//! ```text
//! cargo build-sbf --sbf-out-dir target/deploy
//! # or
//! anchor build
//! ```
//!
//! The loader probes the two conventional output paths below at runtime and
//! panics with a clear message if neither is present (rather than failing at
//! compile time via `include_bytes!`), so `cargo test` compiles cleanly even
//! before the binary is built.
//!
//! # Dev-deps required (in `Cargo.toml [dev-dependencies]`)
//!
//! ```toml
//! borsh = "1"
//! solana-hash = "3"
//! solana-instruction = "3"
//! solana-pubkey = "3"
//! ```
//! alongside the already-present `litesvm`, `solana-message`,
//! `solana-transaction`, `solana-signer`, `solana-keypair`.

use std::fs;
use std::str::FromStr;

use borsh::BorshSerialize;
use litesvm::LiteSVM;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;
use solana_transaction::Transaction;

use hedge_program::ExecuteHedgeArgs;

// ---------------------------------------------------------------------------
// Constants — mirror the on-chain program / relayer wire contract verbatim.
// ---------------------------------------------------------------------------

/// The program's `declare_id!`. MUST match
/// `hedge_program::declare_id!("...")` exactly, otherwise the deployed BPF
/// rejects every instruction at the program-id gate.
const PROGRAM_ID: &str = "FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh";

/// Mirrors `hedge_program::constants::HEDGE_SEED` and the relayer's
/// `HEDGE_PDA_SEED` byte-for-byte. Drift here silently desyncs the PDA.
const HEDGE_SEED: &[u8] = b"hedge";

/// `sha256("global:execute_hedge")[..8]`. Anchor's per-method discriminator.
/// Verified live on devnet against the deployed binary.
const EXECUTE_HEDGE_DISC: [u8; 8] = [54, 71, 105, 233, 42, 151, 154, 110];

/// `sha256("global:close_position")[..8]` — the instruction under test.
const CLOSE_POSITION_DISC: [u8; 8] = [123, 134, 81, 0, 49, 68, 98, 98];

/// `SystemProgram::id()` — the third account of `execute_hedge` (required by
/// Anchor's `init` for the rent CPI). Hardcoded to avoid pulling the whole
/// `solana-system-program` / `solana-program` crate into dev-deps.
const SYSTEM_PROGRAM: &str = "11111111111111111111111111111111";

const ONE_SOL: u64 = 1_000_000_000;

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn program_id() -> Pubkey {
    Pubkey::from_str(PROGRAM_ID).expect("valid program id")
}

fn system_program() -> Pubkey {
    Pubkey::from_str(SYSTEM_PROGRAM).expect("valid system program id")
}

/// Re-derive the hedge-position PDA exactly as the relayer and the on-chain
/// `init`/`close` constraints do: `[HEDGE_SEED, hash]`, program = our id.
fn pda_for(hash: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[HEDGE_SEED, hash], &program_id()).0
}

/// Load the compiled BPF binary. Probes both the `cargo build-sbf` and
/// `anchor build` output paths (CWD-relative to the crate root at test time).
fn load_program_bytes() -> Vec<u8> {
    const CANDIDATES: &[&str] = &[
        "target/deploy/hedge_program.so",
        "target/sbf-solana-solana/release/hedge_program.so",
    ];
    for path in CANDIDATES {
        if let Ok(bytes) = fs::read(path) {
            return bytes;
        }
    }
    panic!(
        "hedge_program.so not found in {}; run `cargo build-sbf \
         --sbf-out-dir target/deploy` (or `anchor build`) before `cargo test`",
        CANDIDATES.join(" or ")
    );
}

/// Build a fresh LiteSVM with the hedge program deployed and ready to receive
/// instructions at [`PROGRAM_ID`].
fn setup_svm() -> LiteSVM {
    let mut svm = LiteSVM::new();
    svm.add_program(program_id(), &load_program_bytes())
        .expect("add_program deploys the BPF binary at our program id");
    svm
}

/// Construct a minimal but valid `ExecuteHedgeArgs`. The on-chain handler
/// validates `side ∈ {0,1}`, `gate ∈ [0,1]`, and `size` finite & non-negative;
/// the values below satisfy all three. The 32-byte `hash` is the PDA seed
/// material — callers control it so they can re-derive the same PDA.
fn valid_args(hash: [u8; 32]) -> ExecuteHedgeArgs {
    ExecuteHedgeArgs {
        intent_id: "eit_test_intent_for_close_position_unit_test".to_string(),
        market_id: "test-market".to_string(),
        side: 0,
        size: 2.5,
        spread_delta: 0.10,
        threshold: 0.08,
        gate: 0.75,
        nonce: 1,
        ts_ms: 1_700_000_000_000,
        hash,
    }
}

/// Build the `execute_hedge` instruction: discriminator + Borsh args, and the
/// three accounts Anchor expects (relayer signer+ writable, PDA writable,
/// system program readonly).
fn build_execute_ix(args: &ExecuteHedgeArgs, relayer: &Keypair, pda: Pubkey) -> Instruction {
    let mut data = Vec::with_capacity(8 + 256);
    data.extend_from_slice(&EXECUTE_HEDGE_DISC);
    args.serialize(&mut data)
        .expect("borsh-serialize ExecuteHedgeArgs");
    Instruction {
        program_id: program_id(),
        accounts: vec![
            AccountMeta::new(relayer.pubkey(), true),
            AccountMeta::new(pda, false),
            AccountMeta::new_readonly(system_program(), false),
        ],
        data,
    }
}

/// Build the `close_position` instruction: discriminator only (no args), with
/// the relayer signer (also the rent sink) and the PDA being closed.
fn build_close_ix(relayer: &Keypair, pda: Pubkey) -> Instruction {
    Instruction {
        program_id: program_id(),
        accounts: vec![
            AccountMeta::new(relayer.pubkey(), true),
            AccountMeta::new(pda, false),
        ],
        data: CLOSE_POSITION_DISC.to_vec(),
    }
}

/// Fund a keypair via `svm.airdrop`, asserting the airdrop landed. litesvm's
/// `airdrop` returns a `TransactionResult` that must not be silently dropped
/// (the `must_use` lint fires), and a failed airdrop would make every later
/// assertion misleading — so centralise the assert here and keep call sites
/// one-liners.
fn fund(svm: &mut LiteSVM, pubkey: &Pubkey, lamports: u64) {
    svm.airdrop(pubkey, lamports)
        .expect("litesvm airdrop is unconditional and never rate-limited");
}

/// Sign + dispatch a single-instruction transaction through `svm`. Pulls the
/// blockhash from `svm` itself: litesvm 0.10 *does* verify blockhash freshness
/// (despite some older docs implying otherwise), so a synthetic `Hash` fails
/// with `BlockhashNotFound` before the program ever runs.
//
// `litesvm::types::TransactionResult` carries a >200-byte
// `FailedTransactionMetadata` in its `Err` variant, which trips
// `clippy::result_large_err`. The shape is fixed by litesvm's public API and
// is not something this helper can shrink, so allow the lint locally rather
// than distorting the return type.
#[allow(clippy::result_large_err)]
fn send(svm: &mut LiteSVM, ix: Instruction, signer: &Keypair) -> litesvm::types::TransactionResult {
    let tx = Transaction::new_signed_with_payer(
        &[ix],
        Some(&signer.pubkey()),
        &[signer],
        svm.latest_blockhash(),
    );
    svm.send_transaction(tx)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn close_position_returns_rent_to_the_relayer_that_recorded_it() {
    let mut svm = setup_svm();
    let relayer = Keypair::new();
    fund(&mut svm, &relayer.pubkey(), 5 * ONE_SOL);

    let hash = [0xAA_u8; 32];
    let pda = pda_for(&hash);
    let args = valid_args(hash);

    let balance_before_open = svm
        .get_account(&relayer.pubkey())
        .expect("relayer funded")
        .lamports;

    // 1. Open the position — relayer pays rent into the freshly-init'd PDA.
    let open = send(&mut svm, build_execute_ix(&args, &relayer, pda), &relayer);
    assert!(open.is_ok(), "execute_hedge must succeed: {:?}", open.err());

    let balance_after_open = svm
        .get_account(&relayer.pubkey())
        .expect("relayer still exists")
        .lamports;
    assert!(
        balance_after_open < balance_before_open,
        "relayer paid rent to fund the PDA ({balance_after_open} >= {balance_before_open})"
    );
    let pda_account = svm
        .get_account(&pda)
        .expect("PDA allocated by execute_hedge");
    assert!(
        pda_account.lamports > 0,
        "PDA holds the rent lamports after init"
    );
    let rent_paid = pda_account.lamports;
    // Relayer outflow on `execute_hedge` = rent (transferred into the PDA) + the
    // tx fee litesvm charges the payer. So the wallet drop is strictly greater
    // than the rent by exactly one fee. Use `>=` (with a tight sanity upper
    // bound) rather than strict equality.
    let outflow = balance_before_open - balance_after_open;
    let fee = 5_000;
    assert!(
        outflow >= rent_paid && outflow <= rent_paid + fee,
        "relayer outflow ({outflow}) should be rent ({rent_paid}) + at most one tx fee ({fee})"
    );

    // 2. Close the position — Anchor zeroes the account and refunds relayer.
    let close = send(&mut svm, build_close_ix(&relayer, pda), &relayer);
    assert!(
        close.is_ok(),
        "close_position must succeed for the recorded relayer: {:?}",
        close.err()
    );

    // 3. PDA is drained (closed accounts read back as zero-lamport or absent).
    let pda_after = svm.get_account(&pda);
    let pda_lamports_after = pda_after.map(|a| a.lamports).unwrap_or(0);
    assert_eq!(
        pda_lamports_after, 0,
        "PDA fully drained by close (got {pda_lamports_after})"
    );

    // 4. Relayer's wallet is made whole for the rent (minus a tiny tx fee).
    let balance_after_close = svm
        .get_account(&relayer.pubkey())
        .expect("relayer still exists")
        .lamports;
    // `close_position` refunds the rent but also charges its own tx fee, so the
    // relayer's net rise is `rent_paid - close_fee`. The strongest invariant is
    // over the full open→close cycle: the relayer has paid exactly two tx fees
    // (open + close) and the rent is fully returned. Assert that net shape.
    let net_drop = balance_before_open
        .checked_sub(balance_after_close)
        .expect("balance after close is below balance before open");
    let two_fees = 2 * 5_000;
    assert_eq!(
        net_drop, two_fees,
        "after open+close, relayer paid exactly two tx fees ({two_fees}); \
         rent ({rent_paid}) was fully refunded. got net_drop={net_drop}"
    );
}

#[test]
fn a_non_relayer_signer_cannot_close_someone_elses_position() {
    let mut svm = setup_svm();
    let relayer_a = Keypair::new();
    let relayer_b = Keypair::new();
    fund(&mut svm, &relayer_a.pubkey(), 5 * ONE_SOL);
    fund(&mut svm, &relayer_b.pubkey(), ONE_SOL);

    let hash = [0xBB_u8; 32];
    let pda = pda_for(&hash);
    let args = valid_args(hash);

    // Open the position as relayer A (so `hedge_position.relayer = A`).
    let open = send(
        &mut svm,
        build_execute_ix(&args, &relayer_a, pda),
        &relayer_a,
    );
    assert!(open.is_ok(), "open by relayer_a: {:?}", open.err());
    let rent_locked = svm.get_account(&pda).expect("PDA allocated").lamports;
    assert!(rent_locked > 0);

    // Attempt to close as relayer B. `has_one = relayer` must reject: the
    // stored `relayer` (A) != the signer (B). The PDA re-derivation itself
    // still succeeds (it depends only on the cached `hash`, not on identity),
    // so the failure is specifically the authority gate — exactly what we want.
    let close = send(&mut svm, build_close_ix(&relayer_b, pda), &relayer_b);
    assert!(
        close.is_err(),
        "non-relayer close must be rejected by `has_one = relayer`; \
         instead it unexpectedly succeeded: {close:?}"
    );

    // The failed close must NOT have drained the PDA or moved any lamports.
    let pda_still = svm
        .get_account(&pda)
        .expect("PDA still exists after rejected close");
    assert_eq!(
        pda_still.lamports, rent_locked,
        "rejected close left the rent in place"
    );
}

#[test]
fn close_position_is_idempotent_rejection_after_close() {
    // Closing the same PDA twice: the second close must fail because the
    // account no longer exists (Anchor's account-loader raises
    // AccountNotInitialized / AccountDiscriminatorMismatch before the handler
    // can run). Guards against a naive drain script that double-submits.
    let mut svm = setup_svm();
    let relayer = Keypair::new();
    fund(&mut svm, &relayer.pubkey(), 5 * ONE_SOL);

    let hash = [0xCC_u8; 32];
    let pda = pda_for(&hash);
    let args = valid_args(hash);

    let open = send(&mut svm, build_execute_ix(&args, &relayer, pda), &relayer);
    assert!(open.is_ok(), "open: {:?}", open.err());

    let first = send(&mut svm, build_close_ix(&relayer, pda), &relayer);
    assert!(first.is_ok(), "first close: {:?}", first.err());

    let second = send(&mut svm, build_close_ix(&relayer, pda), &relayer);
    assert!(
        second.is_err(),
        "second close of the same PDA must fail (account gone): {second:?}"
    );
}
