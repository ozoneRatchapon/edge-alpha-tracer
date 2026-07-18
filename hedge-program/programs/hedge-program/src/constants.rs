//! Program-wide constants.
//!
//! Centralised so the seed scheme has exactly one definition in the crate.
//! Any change here MUST be mirrored by the off-chain relayer's PDA derivation
//! (`Pubkey::find_program_address` in `relayer::instruction`), otherwise the
//! relayer and the program will derive different addresses and `execute_hedge`
//! will fail at account resolution.

/// PDA seed prefix for [`crate::state::HedgePosition`].
///
/// The full seed vector is `[HEDGE_SEED, intent_id.as_bytes(), nonce.to_le_bytes()]`.
/// Using a constant (rather than the inline `b"hedge"` literal in the
/// `#[account(seeds = ...)]` attribute) keeps the relayer ↔ program seed
/// contract greppable and auditable in one place.
pub const HEDGE_SEED: &[u8] = b"hedge";
