//! T14 (Plan 002 §7) — CPU-budget accounting for the worker-resident signer path.
//!
//! Cloudflare Workers free tier caps CPU at ~10 ms / invocation (Plan 002 §5 R3).
//! The signer path's synchronous CPU work — seed/program decode, PDA derivation
//! (one SubtleCrypto SHA-256 at bump 255, since the Q1 curve-check skip means no
//! 256-iteration loop), the message wire format, and the Ed25519 sign — is
//! expected to stay well under the budget. The two RPC round-trips
//! (`getLatestBlockhash` + `sendTransaction`) are network waits and do NOT count
//! toward the CPU gate.
//!
//! # Separation of concerns
//!
//! This module holds the pure accounting (stage deltas + threshold gate + log
//! summary) so it is unit-testable under native `cargo test` — mirroring the
//! codebase's established pattern of extracting pure logic from wasm-only
//! entry points. The timestamp capture (`worker::Date::now().as_millis()`) lives
//! in [`crate::execution::dispatch_in_worker`] because `worker::Date` is only
//! available under the wasm target, not in native tests (no `crypto.subtle`
//! analogue; see the spike testing model in `.issues/003_*`).
//!
//! # Gate semantics
//!
//! The free-tier gate is "total CPU strictly greater than 5 ms" (`>`). A
//! measurement of exactly 5 ms is treated as within budget — the threshold is a
//! soft signal to flag the deployment for the paid-tier note, not a hard wall.
//! False negatives (a real overrun reading as 5 ms due to millisecond
//! quantisation) are acceptable because PDA derivation + Ed25519 sign is
//! expected to measure 0–2 ms in practice.
//!
//! [Plan 002 §5 R3]: ../../../../.plans/002_worker_resident_signer_port.md
//! [Plan 002 §7 T14]: ../../../../.plans/002_worker_resident_signer_port.md

/// Free-tier CPU budget per Worker invocation (Plan 002 §5 R3). The signer
/// path is expected to stay well under this; exceeding it flags the deployment
/// for the paid-tier note (the gate is advisory, not a hard wall).
pub const FREE_TIER_CPU_BUDGET_MS: u64 = 5;

/// Wall-clock deltas for each stage of [`crate::execution::dispatch_in_worker`],
/// captured via `worker::Date::now().as_millis()` between `await` points. On
/// the Workers runtime each request runs single-threaded and is idle across
/// `await`s, so the wall-clock delta of a synchronous block approximates its
/// CPU time. Network round-trips are tracked separately for log context but
/// excluded from the free-tier gate.
///
/// All fields are in milliseconds (u64 matches `worker::Date::as_millis`).
/// Millisecond quantisation means sub-ms stages frequently read as 0 — the
/// expected steady state for the signer path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuBudget {
    // --- CPU stages (counted toward the free-tier gate) ---
    /// Seed hex decode + 32-byte length check + program-id base58 decode.
    /// Runs before the first `await`; pure CPU.
    pub decode_ms: u64,

    /// `build_signed_transaction`: instruction validation + PDA derivation
    /// (one SHA-256 at bump 255) + message wire format + Ed25519 sign. The
    /// expected CPU hotspot of the worker path.
    pub sign_ms: u64,

    /// Signer pubkey base58 encode for the `BrokerOutcome` surface.
    /// Negligible; tracked for completeness.
    pub encode_ms: u64,

    // --- Network stages (logged for context, excluded from the gate) ---
    /// `getLatestBlockhash` JSON-RPC round-trip. Network wait, not CPU.
    pub blockhash_ms: u64,

    /// `sendTransaction` JSON-RPC round-trip. Network wait, not CPU.
    pub broadcast_ms: u64,
}

impl CpuBudget {
    /// Total synchronous CPU time, excluding the two network round-trips.
    /// This is the number the free-tier gate (Plan 002 §5 R3) compares against
    /// [`FREE_TIER_CPU_BUDGET_MS`].
    pub fn total_cpu_ms(&self) -> u64 {
        self.decode_ms + self.sign_ms + self.encode_ms
    }

    /// Total wall-clock of `dispatch_in_worker` (CPU + network). Useful as a
    /// sanity check that `total_cpu_ms` is not accidentally counting network.
    pub fn total_wall_ms(&self) -> u64 {
        self.total_cpu_ms() + self.blockhash_ms + self.broadcast_ms
    }

    /// `true` if the worker-path CPU strictly exceeds the free-tier budget
    /// (Plan 002 §5 R3). A `true` result is advisory — it flags the deployment
    /// for the paid-tier note in the plan's known caveats. See the module-level
    /// docs for the `>` vs `>=` rationale.
    pub fn exceeds_free_tier(&self) -> bool {
        self.total_cpu_ms() > FREE_TIER_CPU_BUDGET_MS
    }

    /// One-line summary for `worker::console_log!`. Carries the greppable
    /// `edge::worker-sign` prefix so the line is discoverable in tail logs and
    /// marks the gate verdict (`within budget` / `OVER-BUDGET — flag for paid
    /// tier`) alongside the per-stage deltas.
    pub fn summary(&self) -> String {
        let verdict = if self.exceeds_free_tier() {
            "OVER-BUDGET — flag for paid tier"
        } else {
            "within budget"
        };
        format!(
            "edge::worker-sign cpu-budget decode={decode_ms}ms sign={sign_ms}ms encode={encode_ms}ms | net blockhash={blockhash_ms}ms broadcast={broadcast_ms}ms | cpu_total={cpu_total}ms (free-tier cap {cap}ms): {verdict}",
            decode_ms = self.decode_ms,
            sign_ms = self.sign_ms,
            encode_ms = self.encode_ms,
            blockhash_ms = self.blockhash_ms,
            broadcast_ms = self.broadcast_ms,
            cpu_total = self.total_cpu_ms(),
            cap = FREE_TIER_CPU_BUDGET_MS,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: build a budget with only the CPU fields set (network = 0).
    fn cpu_only(decode_ms: u64, sign_ms: u64, encode_ms: u64) -> CpuBudget {
        CpuBudget {
            decode_ms,
            sign_ms,
            encode_ms,
            blockhash_ms: 0,
            broadcast_ms: 0,
        }
    }

    #[test]
    fn total_cpu_sums_only_cpu_stages() {
        let b = CpuBudget {
            decode_ms: 1,
            sign_ms: 2,
            encode_ms: 1,
            blockhash_ms: 50,
            broadcast_ms: 120,
        };
        // Network round-trips must NOT bleed into the CPU total.
        assert_eq!(b.total_cpu_ms(), 4);
    }

    #[test]
    fn total_wall_includes_network() {
        let b = CpuBudget {
            decode_ms: 1,
            sign_ms: 2,
            encode_ms: 1,
            blockhash_ms: 50,
            broadcast_ms: 120,
        };
        assert_eq!(b.total_wall_ms(), 174);
    }

    #[test]
    fn exactly_at_cap_is_within_budget() {
        // The gate is strictly `>`, so a measurement of exactly 5 ms is NOT
        // over. This is the documented semantics — the cap is a soft signal.
        let b = cpu_only(2, 2, 1);
        assert_eq!(b.total_cpu_ms(), FREE_TIER_CPU_BUDGET_MS);
        assert!(!b.exceeds_free_tier());
    }

    #[test]
    fn one_ms_over_cap_flags_over_budget() {
        let b = cpu_only(2, 3, 1);
        assert_eq!(b.total_cpu_ms(), 6);
        assert!(b.exceeds_free_tier());
    }

    #[test]
    fn zero_budget_is_within_budget() {
        // Millisecond quantisation: a fast path reads as 0/0/0. That's the
        // expected steady state and must read as within budget.
        let b = CpuBudget::default();
        assert_eq!(b.total_cpu_ms(), 0);
        assert!(!b.exceeds_free_tier());
    }

    #[test]
    fn network_only_does_not_trip_the_gate() {
        // Even pathological network latency (e.g. 30s combined) must not trip
        // the CPU gate — it's billed as wall-clock, not Worker CPU.
        let b = CpuBudget {
            decode_ms: 0,
            sign_ms: 0,
            encode_ms: 0,
            blockhash_ms: 5_000,
            broadcast_ms: 25_000,
        };
        assert_eq!(b.total_cpu_ms(), 0);
        assert!(!b.exceeds_free_tier());
    }

    #[test]
    fn summary_marks_within_budget_correctly() {
        let b = cpu_only(0, 1, 0);
        let s = b.summary();
        assert!(
            s.contains("within budget"),
            "summary should mark under-budget as within budget: {s}"
        );
        assert!(
            s.contains("edge::worker-sign cpu-budget"),
            "summary must carry the greppable prefix: {s}"
        );
        assert!(
            s.contains("cpu_total=1ms"),
            "summary must show cpu_total: {s}"
        );
    }

    #[test]
    fn summary_marks_over_budget_correctly() {
        let b = cpu_only(3, 3, 0);
        let s = b.summary();
        assert!(
            s.contains("OVER-BUDGET"),
            "summary should flag over-budget: {s}"
        );
        assert!(s.contains("cpu_total=6ms"));
    }

    #[test]
    fn summary_includes_network_deltas_for_context() {
        // Network deltas must appear in the log line so an operator eyeballing
        // tail logs can distinguish a slow RPC from a slow signer.
        let b = CpuBudget {
            decode_ms: 0,
            sign_ms: 1,
            encode_ms: 0,
            blockhash_ms: 80,
            broadcast_ms: 200,
        };
        let s = b.summary();
        assert!(s.contains("blockhash=80ms"), "missing blockhash delta: {s}");
        assert!(
            s.contains("broadcast=200ms"),
            "missing broadcast delta: {s}"
        );
    }

    #[test]
    fn free_tier_constant_matches_plan() {
        // Plan 002 §5 R3 documents ~5 ms as the soft cap (well under the 10 ms
        // free-tier hard limit). Pin the constant so a drift in the plan or
        // the code is caught here.
        assert_eq!(FREE_TIER_CPU_BUDGET_MS, 5);
    }
}
