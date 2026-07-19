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
/// Exposes `execute_hedge` (record) and `close_position` (reclaim rent); the
/// module form keeps room to add a future `settle_position` or `pause` without
/// touching the dispatch shape Anchor generates.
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

    /// Close a settled or stale hedge position and return its rent lamports to
    /// the relayer that originally recorded it.
    ///
    /// Authority is enforced by `has_one = relayer` on [`ClosePosition`]: only
    /// the keeper whose pubkey is stored on the position (set by
    /// [`execute_hedge`](hedge_program::execute_hedge)) can close it. This
    /// matches the intent documented on the `relayer` field of
    /// [`HedgePosition`] ("so a future authority gate can assert
    /// `relayer == ctx.accounts.relayer.key()`"). The `close = relayer`
    /// constraint zeros the account and transfers its full lamport balance back
    /// to the relayer signer.
    ///
    /// No args are needed: the PDA is re-derived from the cached `hash` and
    /// `bump` fields on the position (those fields exist precisely so this
    /// instruction does not have to re-hash the over-the-seed-cap `intent_id`).
    pub fn close_position(ctx: Context<ClosePosition>) -> Result<()> {
        let position = &ctx.accounts.hedge_position;
        emit!(PositionClosed {
            intent_id: position.intent_id.clone(),
            market_id: position.market_id.clone(),
            relayer: position.relayer,
            ts_ms: position.ts_ms,
        });
        Ok(())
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

/// Accounts for [`close_position`](hedge_program::close_position).
///
/// # Account layout
///
/// | # | account          | signer | writable | role                                   |
/// |---|------------------|:------:|:--------:|----------------------------------------|
/// | 0 | `relayer`        |   ✓    |    ✓     | authority (must match recorded) + rent sink |
/// | 1 | `hedge_position` |        |    ✓     | PDA being closed (lamports → relayer)  |
///
/// # Authority
///
/// `has_one = relayer` rejects any signer whose pubkey does not match the
/// `relayer` field stored on the position when it was created by
/// [`execute_hedge`](hedge_program::execute_hedge). Combined with `Signer`,
/// this means only the original keeper can reclaim the rent — a different
/// client cannot grief-close another relayer's positions.
///
/// # PDA re-derivation
///
/// `seeds = [HEDGE_SEED, hedge_position.hash.as_ref()]` mirrors the `init`
/// seed scheme on [`ExecuteHedge`], but sources the seed material from the
/// cached `hash` field rather than from instruction args. `bump =
/// hedge_position.bump` reuses the canonical bump that `execute_hedge`
/// captured via `ctx.bumps.hedge_position` and persisted — so this instruction
/// does not have to re-run `find_program_address` and does not need the
/// over-the-seed-cap `intent_id` string.
///
/// # Rent reclaim
///
/// `close = relayer` is Anchor's canonical close: it sets the account
/// discriminator to `CLOSED_ACCOUNT_DISCRIMINATOR`, transfers the full lamport
/// balance to `relayer`, and reassigns the account owner to the system
/// program. The account is thereafter garbage-collected by the runtime.
#[derive(Accounts)]
pub struct ClosePosition<'info> {
    /// The relayer that originally recorded this hedge. Must be the signer and
    /// must match `hedge_position.relayer` (enforced by `has_one`). Receives
    /// the reclaimed rent lamports.
    #[account(mut)]
    pub relayer: Signer<'info>,

    /// The hedge position to close. `mut` for the lamport transfer and
    /// discriminator wipe; `close = relayer` returns the rent.
    #[account(
        mut,
        seeds = [HEDGE_SEED, hedge_position.hash.as_ref()],
        bump = hedge_position.bump,
        has_one = relayer,
        close = relayer,
    )]
    pub hedge_position: Account<'info, HedgePosition>,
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

/// Emitted on every successful `close_position`. Mirrors [`HedgeExecuted`] so
/// an indexer or explorer can pair the open and close of a hedge by
/// `intent_id` without reading the account back. Emitted *before* Anchor's
/// close machinery wipes the account, so the cloned string fields are still
/// valid borrows of the in-memory `HedgePosition`.
#[event]
pub struct PositionClosed {
    pub intent_id: String,
    pub market_id: String,
    pub relayer: Pubkey,
    /// Original wall-clock ms from when the hedge was *recorded* (not closed).
    /// Kept so the close event is self-describing about which tick it refers
    /// to, even after the on-chain account is gone.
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
