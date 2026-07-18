//! Edge-Alpha Tracer hedge program.
//!
//! Single-instruction Anchor program that the off-chain relayer calls the
//! moment the edge worker's brain flags a cross-market mispricing. It records
//! one hedge intent at a content-addressed PDA and emits an event, giving the
//! autonomous agent a real, inspectable on-chain footprint.
//!
//! # Wire compatibility with the relayer
//!
//! The instruction is wire-compatible with `relayer::instruction::build_instruction`:
//!
//! - **Discriminator:** Anchor derives it automatically from the method name as
//!   `sha256("global:execute_hedge")[..8]`, which is exactly the literal held in
//!   `relayer::instruction::HEDGE_DISCRIMINATOR` (and asserted by the relayer's
//!   `discriminator_matches_anchor_convention` test). Renaming this method would
//!   silently break that contract — the relayer and the program must agree on
//!   the name `execute_hedge`.
//! - **Args layout:** [`ExecuteHedgeArgs`] is the Borsh mirror of
//!   `relayer::instruction::ExecuteHedgeArgs` (same fields, same order, same types).
//! - **Account layout:** see [`ExecuteHedge`] below.
//!
//! # Layout note
//!
//! The accounts struct, event, and handler live at the crate root alongside the
//! `#[program]` mod rather than in an `instructions/` submodule. This is the
//! canonical Anchor pattern (see the Anchor docs' program-structure examples)
//! and is required for an arg-bearing instruction: the `#[program]` macro's
//! client-accounts codegen resolves `__client_accounts_execute_hedge` relative
//! to the crate root, and a submodule placement produced an opaque
//! `unresolved import crate` error. Keeping a single instruction flat at the
//! root is idiomatic for a one-instruction program and avoids that codegen path.

pub mod constants;
pub mod error;
pub mod state;

use anchor_lang::prelude::*;

pub use constants::*;
pub use error::*;
pub use state::*;

declare_id!("FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh");

/// Edge-Alpha Tracer hedge program instruction surface.
///
/// Exposes a single instruction today; the module form keeps room to add a
/// future `settle_position` or `pause` without touching the dispatch shape
/// Anchor generates.
#[program]
pub mod hedge_program {
    use super::*;

    /// Record one executed hedge intent on-chain at a content-addressed PDA.
    ///
    /// Called by the relayer with the brain layer's verdict. Validates the
    /// payload, initialises the [`HedgePosition`] PDA, and emits
    /// [`HedgeExecuted`]. See [`ExecuteHedge`] for the account layout and the
    /// replay-protection property of the PDA seeds.
    pub fn execute_hedge(ctx: Context<ExecuteHedge>, args: ExecuteHedgeArgs) -> Result<()> {
        handler(ctx, args)
    }
}

/// Accounts for [`execute_hedge`](hedge_program::execute_hedge).
///
/// # Account layout (MUST match `relayer::instruction::build_instruction`)
///
/// | # | account          | signer | writable | role                                   |
/// |---|------------------|:------:|:--------:|----------------------------------------|
/// | 0 | `relayer`        |   ✓    |    ✓     | fee payer + authority (recorded)       |
/// | 1 | `hedge_position` |        |    ✓     | PDA being initialised (rent-funded)    |
/// | 2 | `system_program` |        |          | required by `init` for rent transfer   |
///
/// # PDA seeds
///
/// `seeds = [HEDGE_SEED, intent_id.as_bytes()]`, mirroring the relayer's
/// `Pubkey::find_program_address` call exactly. Because each `intent_id` is
/// content-addressed (`eit_<blake3>`), the PDA is already unique per intent, so
/// `nonce` is intentionally NOT a seed. A replayed submission still fails at
/// `init` (account already exists) — the on-chain half of the replay protection
/// the relayer enforces with its monotonic nonce.
///
/// `#[instruction(args: ExecuteHedgeArgs)]` exposes the deserialized args to
/// the seed expression, so the PDA can be derived from `intent_id` before the
/// handler runs. The bump is captured via `ctx.bumps` after Anchor resolves the
/// canonical seed.
#[derive(Accounts)]
#[instruction(args: ExecuteHedgeArgs)]
pub struct ExecuteHedge<'info> {
    /// The relayer / keeper that signed and is paying for the account. Recorded
    /// on the position so the on-chain history is self-describing, and so a
    /// future authority gate can assert against this key.
    #[account(mut)]
    pub relayer: Signer<'info>,

    /// The hedge position being created. `init` funds the account from
    /// `relayer`; the seed scheme makes a replay collide here rather than
    /// silently overwrite.
    #[account(
        init,
        payer = relayer,
        space = 8 + HedgePosition::INIT_SPACE,
        seeds = [HEDGE_SEED, args.hash.as_ref()],
        bump,
    )]
    pub hedge_position: Account<'info, HedgePosition>,

    /// Required by `init` to perform the rent-transfer into the new account.
    pub system_program: Program<'info, System>,
}

/// Emitted on every successful `execute_hedge`. Anchor writes this into the
/// transaction's return data / event log, so a relayer or explorer can confirm
/// the hedge landed without reading the account back.
#[event]
pub struct HedgeExecuted {
    pub intent_id: String,
    pub market_id: String,
    /// `0 = LongOnchain`, `1 = ShortOnchain`.
    pub side: u8,
    pub nonce: u64,
    pub relayer: Pubkey,
    pub ts_ms: u64,
}

/// Handler body for [`ExecuteHedge`].
///
/// Runs a small set of defensive checks (mirroring the relayer's
/// `validate_intent_fields`) so the program is safe even if a misconfigured or
/// compromised relayer submits a degenerate intent, then persists the args onto
/// the PDA and emits [`HedgeExecuted`]. No I/O beyond the account write and no
/// CPI — this is the minimal, trustless execution footprint.
pub fn handler(ctx: Context<ExecuteHedge>, args: ExecuteHedgeArgs) -> Result<()> {
    // --- Defensive validation (mirrors relayer::instruction::validate_intent_fields).
    // The relayer already enforces these, but the program is the security
    // boundary of record: a value that slips through a buggy relayer must still
    // be rejected on-chain.
    require!(args.side <= 1, HedgeError::InvalidSide);
    require!(
        args.gate.is_finite() && (0.0..=1.0).contains(&args.gate),
        HedgeError::GateOutOfRange
    );
    require!(
        args.size.is_finite() && args.size >= 0.0,
        HedgeError::InvalidSize
    );

    // --- Persist the intent onto the PDA.
    let position = &mut ctx.accounts.hedge_position;
    position.intent_id = args.intent_id.clone();
    position.market_id = args.market_id.clone();
    position.side = args.side;
    position.size = args.size;
    position.spread_delta = args.spread_delta;
    position.threshold = args.threshold;
    position.gate = args.gate;
    position.nonce = args.nonce;
    position.ts_ms = args.ts_ms;
    position.hash = args.hash;
    position.relayer = ctx.accounts.relayer.key();
    // `ctx.bumps.hedge_position` is the canonical bump Anchor just resolved; we
    // cache it so a future instruction can re-derive the address in O(1).
    position.bump = ctx.bumps.hedge_position;

    // --- Notify subscribers / explorers. Clone the two strings: the event
    // borrows from `position`, which is borrowed from `ctx`, so we hand the
    // macro owned data to avoid a borrow-order clash.
    emit!(HedgeExecuted {
        intent_id: position.intent_id.clone(),
        market_id: position.market_id.clone(),
        side: position.side,
        nonce: position.nonce,
        relayer: position.relayer,
        ts_ms: position.ts_ms,
    });

    Ok(())
}
