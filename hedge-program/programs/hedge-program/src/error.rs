//! Program error codes.
//!
//! Defined even where the current `execute_hedge` path does not yet return
//! them, so that future authority / validation gates (e.g. an allow-list of
//! relayer pubkeys, or on-chain range checks mirroring the relayer's
//! `validate_intent_fields`) have stable error codes to land in. Keeping the
//! enum non-empty from day one also avoids a churny `EmptyEnum` / future-rename
//! diff when the first real check is added.

use anchor_lang::prelude::*;

/// Hedge program error codes.
///
/// Codes start at the Anchor-defined `ERROR_CODE_OFFSET` (300) so they never
/// collide with the built-in `ErrorCode` range a caller may already handle.
#[error_code]
pub enum HedgeError {
    /// `side` field was neither 0 (LongOnchain) nor 1 (ShortOnchain).
    #[msg("side tag must be 0 (LongOnchain) or 1 (ShortOnchain)")]
    InvalidSide,
    /// `gate` field was outside the expected `[0.0, 1.0]` range.
    #[msg("gate must be within [0.0, 1.0]")]
    GateOutOfRange,
    /// `size` field was not a finite, non-negative value.
    #[msg("size must be finite and non-negative")]
    InvalidSize,
}
