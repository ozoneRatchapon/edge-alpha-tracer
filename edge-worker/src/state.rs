//! Worker memory cache — the single-threaded, in-isolate state layer.
//!
//! Cloudflare Workers are single-threaded inside a V8 isolate, so the idiomatic
//! Rust state primitive here is a `thread_local!` `RefCell`, **not** a
//! `std::sync::Mutex` (and never `std::thread` — that is banned by the stack
//! constraints). This module owns three things:
//!
//! 1. The shared base [`HeptaLayerComposition`] (built once, seeded, then
//!    reused so every per-market brain shares the same decision geometry).
//! 2. One [`MarketBrain`] per `market_id`, kept warm between ticks so the
//!    recurrent EMA context and adapted threshold bias survive across
//!    pushes — this is what makes the node "stateful" without a DB round-trip.
//! 3. A capped audit ring buffer — the in-memory segment of the
//!    "secure state tracking" trail. The durable segment is KV, written by the
//!    execution layer; the ring is the crash-backstop and the `/state` view.
//!
//! Concurrency rule this module enforces: `RefCell` borrows are **never** held
//! across `.await` points. The pipeline does all synchronous brain work inside
//! one [`with_cache`] closure, collects the intents/snapshots to dispatch, and
//! only then performs the async KV/relayer calls. This is deliberate — holding
//! a `borrow_mut` across an await would risk a re-entrant borrow panic and is
//! the classic footgun with this pattern.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use katgpt_core::{
    Action, AuditSnapshot, Decision, HeptaLayerComposition, MarketBrain, RiskPersona,
};

use crate::brain::hedge_side_label;
use crate::types::{AuditEntry, AuditResponse, MarketDetailView, MarketStateView, StateResponse};

/// Maximum number of audit snapshots retained in the in-memory ring. The
/// durable copy lives in the `EDGE_AUDIT` KV namespace; the ring exists so a
/// rapid burst of hedges can be inspected via `/state` without a KV read and so
/// the trail survives a transient KV failure.
pub const AUDIT_RING_CAPACITY: usize = 256;

/// One per-market runtime entry: the warm brain plus its most recent verdict.
#[derive(Debug, Clone)]
pub struct MarketEntry {
    pub brain: MarketBrain,
    pub last_decision: Option<Decision>,
}

impl MarketEntry {
    #[inline]
    #[must_use]
    pub fn new(brain: MarketBrain) -> Self {
        Self {
            brain,
            last_decision: None,
        }
    }

    /// Human-readable action label for the cached decision (`HOLD` if none).
    #[must_use]
    pub fn action_label(&self) -> &'static str {
        match self.last_decision.as_ref() {
            Some(d) if d.execute => Action::ExecuteHedge.as_str(),
            _ => Action::Hold.as_str(),
        }
    }
}

/// The full in-isolate cache. Held behind a single `thread_local` `RefCell`.
#[derive(Debug, Default)]
pub struct MemoryCache {
    /// Lazily-initialised shared architecture. `None` until the first market
    /// is created; then pinned for the lifetime of the isolate.
    base: Option<HeptaLayerComposition>,
    /// Per-market warm brains + last verdict.
    markets: HashMap<String, MarketEntry>,
    /// Capped audit ring (most recent at the back).
    audit_ring: VecDeque<AuditSnapshot>,
}

impl MemoryCache {
    /// Empty cache; used by the `thread_local!` initialiser and by tests.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of markets currently tracked in memory.
    #[inline]
    #[must_use]
    pub fn market_count(&self) -> usize {
        self.markets.len()
    }

    /// Number of audit snapshots currently buffered in the ring.
    #[inline]
    #[must_use]
    pub fn audit_buffered(&self) -> usize {
        self.audit_ring.len()
    }

    /// Return the warm entry for `market_id`, creating a persona-tuned brain on
    /// first contact. The returned reference is valid until the cache is next
    /// mutated structurally (insert/remove), which the pipeline never does
    /// concurrently with reading the entry.
    pub fn market_or_create(&mut self, market_id: &str, persona: RiskPersona) -> &mut MarketEntry {
        // Ensure the base exists first; we need it to construct a new brain.
        // We clone out of the `&mut Self` borrow to avoid a self-borrow tangle
        // when the HashMap entry closure runs.
        if self.base.is_none() {
            self.base = Some(HeptaLayerComposition::default_composition());
        }
        let base = self
            .base
            .as_ref()
            .expect("base composition was just initialised");

        let entry = self
            .markets
            .entry(market_id.to_string())
            .or_insert_with(|| MarketEntry::new(MarketBrain::with_persona(base, persona)));
        entry
    }

    /// Borrow a market entry read-only (e.g. for `/state` without mutation).
    #[must_use]
    pub fn market(&self, market_id: &str) -> Option<&MarketEntry> {
        self.markets.get(market_id)
    }

    /// Build a single-market detail view for `GET /state/:market_id`. Richer
    /// than a [`state_view`](Self::state_view) list row: it expands the cached
    /// [`Decision`] into its full side / size / spread-delta fields.
    ///
    /// Returns `None` when the market has never been touched in this isolate.
    /// When the brain is warm but no verdict has been cached yet (possible only
    /// via direct mutation in tests), the numeric decision fields surface as
    /// `0.0` and `last_side` as `"NONE"` so an operator can distinguish a cold
    /// brain from an explicit `HOLD`.
    #[must_use]
    pub fn market_detail(&self, market_id: &str) -> Option<MarketDetailView> {
        let entry = self.markets.get(market_id)?;
        let state = entry.brain.state();

        // Fold the optional cached decision into the detail view fields. The
        // tuple destructuring keeps the `MarketDetailView` construction flat
        // rather than branching the whole struct literal.
        let (spread_delta, threshold, gate, side, size, execute) =
            match entry.last_decision.as_ref() {
                Some(d) => (
                    d.spread_delta,
                    d.threshold,
                    d.gate,
                    hedge_side_label(d.side),
                    d.size,
                    d.execute,
                ),
                None => (0.0, 0.0, 0.0, "NONE", 0.0, false),
            };

        Some(MarketDetailView {
            market_id: market_id.to_string(),
            tick_count: state.tick_count,
            ema_delta: state.ema_delta,
            last_action: entry.action_label().to_string(),
            last_spread_delta: spread_delta,
            last_threshold: threshold,
            last_gate: gate,
            last_side: side.to_string(),
            last_size: size,
            execute,
        })
    }

    /// Drop a market from the cache. Returns `true` when it existed, `false`
    /// otherwise. Used by `DELETE /state/:market_id` (via [`forget_market`])
    /// and by tests. The durable `EDGE_AUDIT` KV trail is NOT touched.
    pub fn forget(&mut self, market_id: &str) -> bool {
        self.markets.remove(market_id).is_some()
    }

    /// Reset the entire cache (base, markets, audit ring). Test/admin only.
    pub fn reset(&mut self) {
        self.base = None;
        self.markets.clear();
        self.audit_ring.clear();
    }

    /// Push an audit snapshot onto the ring, evicting the oldest once the
    /// capacity is reached. O(1) amortised.
    pub fn push_audit(&mut self, snapshot: AuditSnapshot) {
        if self.audit_ring.len() >= AUDIT_RING_CAPACITY {
            self.audit_ring.pop_front();
        }
        self.audit_ring.push_back(snapshot);
    }

    /// Return up to `n` most-recent audit snapshots (cloned, newest last).
    #[must_use]
    pub fn audit_recent(&self, n: usize) -> Vec<AuditSnapshot> {
        let take = n.min(self.audit_ring.len());
        self.audit_ring
            .iter()
            .rev()
            .take(take)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }

    /// Return up to `n` most-recent audit snapshots, optionally restricted to a
    /// single `market_id`. Newest last. The second element of the tuple is the
    /// total number of ring entries matching `market` *before* the `n` cap was
    /// applied, so a caller can distinguish a short page from a small ring.
    ///
    /// When `market` is `None` the result is identical to
    /// [`audit_recent`](Self::audit_recent) (with the `available` count equal
    /// to the full ring length).
    #[must_use]
    pub fn audit_recent_filtered(
        &self,
        n: usize,
        market: Option<&str>,
    ) -> (Vec<AuditSnapshot>, usize) {
        // Walk newest→oldest so the filter can short-circuit at the cap, then
        // reverse to restore the oldest→newest ordering the rest of the crate
        // (and `/audit`) expects.
        let mut matched: Vec<AuditSnapshot> = self
            .audit_ring
            .iter()
            .rev()
            .filter(|s| market.map_or(true, |m| s.market_id == m))
            .take(n)
            .cloned()
            .collect();
        matched.reverse();

        let available = match market {
            Some(m) => self.audit_ring.iter().filter(|s| s.market_id == m).count(),
            None => self.audit_ring.len(),
        };

        (matched, available)
    }

    /// Build the `/state` response view from the current cache. Markets are
    /// sorted by `market_id` so the payload is deterministic for snapshot tests.
    #[must_use]
    pub fn state_view(&self) -> StateResponse {
        let mut views: Vec<MarketStateView> = self
            .markets
            .iter()
            .map(|(id, entry)| MarketStateView {
                market_id: id.clone(),
                tick_count: entry.brain.state().tick_count,
                ema_delta: entry.brain.state().ema_delta,
                last_threshold: entry
                    .last_decision
                    .as_ref()
                    .map(|d| d.threshold)
                    .unwrap_or_default(),
                last_gate: entry
                    .last_decision
                    .as_ref()
                    .map(|d| d.gate)
                    .unwrap_or_default(),
                last_action: entry.action_label().to_string(),
            })
            .collect();
        views.sort_by(|a, b| a.market_id.cmp(&b.market_id));

        // `gate_floor` and `program_id` are config-derived, not cache-derived.
        // Left at their zero/empty defaults here; the `/state` route layer in
        // `lib.rs` overwrites them from the active `EdgeConfig` before
        // serializing. This keeps the cache layer config-free (see the doc on
        // `StateResponse` in `types.rs`).
        StateResponse {
            markets: views,
            audit_buffered: self.audit_ring.len(),
            gate_floor: 0.0,
            program_id: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// thread_local accessor — the ONLY public entry point into the cache.
// ---------------------------------------------------------------------------

thread_local! {
    /// The single, isolate-local cache instance. `RefCell` because Workers are
    /// single-threaded and we want zero-overhead borrow checking with no locks.
    static CACHE: RefCell<MemoryCache> = RefCell::new(MemoryCache::new());
}

/// Run `f` against the cache. This is the sole public way to touch the cache;
/// it guarantees the `RefCell` borrow starts and ends within a synchronous
/// frame (never across an `.await`).
///
/// # Panics
/// Panics if `f` re-enters [`with_cache`] re-entrantly on the same thread
/// (a programming error — the pipeline is structured to avoid this).
pub fn with_cache<R>(f: impl FnOnce(&mut MemoryCache) -> R) -> R {
    CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        f(&mut cache)
    })
}

/// Convenience: build the `/state` response without the caller having to enter
/// the cache closure by hand.
#[must_use]
pub fn snapshot_state() -> StateResponse {
    // `MemoryCache::state_view` takes `&self`, but `with_cache` hands out
    // `&mut`; a thin closure bridges the two so the fn-pointer receiver
    // types line up.
    with_cache(|cache| cache.state_view())
}

/// Convenience: single-market detail view for `GET /state/:market_id`. Returns
/// `None` when the market has never been touched in this isolate; the route
/// layer maps that to a 404 envelope.
#[must_use]
pub fn market_detail(market_id: &str) -> Option<MarketDetailView> {
    with_cache(|cache| cache.market_detail(market_id))
}

/// Convenience: build the `GET /audit` response with an optional per-market
/// filter. `limit` is clamped by the caller (the route); this accessor trusts
/// the value it is given.
#[must_use]
pub fn audit_view(limit: usize, market: Option<&str>) -> AuditResponse {
    let (snapshots, available) = with_cache(|cache| cache.audit_recent_filtered(limit, market));
    let returned = snapshots.len();
    // Flatten domain `AuditSnapshot` → transport `AuditEntry` so the HTTP layer
    // carries only string-typed action labels, consistent with `DispatchOutcome`.
    let entries = snapshots
        .into_iter()
        .map(|s| AuditEntry {
            intent_id: s.intent_id,
            market_id: s.market_id,
            action: s.action.as_str().to_string(),
            spread_delta: s.spread_delta,
            threshold: s.threshold,
            gate: s.gate,
            ts_ms: s.ts_ms,
            audit_hash: s.audit_hash,
        })
        .collect();
    AuditResponse {
        entries,
        returned,
        available,
        limit,
        market: market.map(str::to_string),
    }
}

/// Convenience: wipe the cache. Used by `/reset` and by tests.
pub fn reset_cache() {
    with_cache(MemoryCache::reset);
}

/// Convenience: drop a single market from the cache for
/// `DELETE /state/:market_id`. Returns `true` when the market was cached
/// (→ 200), `false` when it was not (→ 404). The durable `EDGE_AUDIT` KV
/// trail is NOT touched — this is an operator-only in-isolate eviction.
#[must_use]
pub fn forget_market(market_id: &str) -> bool {
    with_cache(|cache| cache.forget(market_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use katgpt_core::{HedgeSide, MarketPacket};

    fn packet(tx: f64, on: f64) -> MarketPacket {
        MarketPacket {
            market_id: "m1".into(),
            txodds_line: tx,
            onchain_line: on,
            ts_ms: Some(1),
        }
    }

    fn fresh_cache() -> MemoryCache {
        MemoryCache::new()
    }

    #[test]
    fn market_or_create_is_idempotent_for_same_id() {
        let mut cache = fresh_cache();
        let persona = RiskPersona::Balanced;
        // First touch creates the entry.
        let ticks_a = {
            let e = cache.market_or_create("m1", persona);
            e.brain.state().tick_count
        };
        // Second touch returns the SAME entry (same brain identity ⇒ same tick count).
        let ticks_b = {
            let e = cache.market_or_create("m1", persona);
            e.brain.state().tick_count
        };
        assert_eq!(ticks_a, ticks_b);
        assert_eq!(cache.market_count(), 1);
    }

    #[test]
    fn distinct_markets_get_independent_brains() {
        let mut cache = fresh_cache();
        let persona = RiskPersona::Balanced;
        let params = persona.params();

        let d1 = {
            let e = cache.market_or_create("m1", persona);
            e.brain.evaluate(&packet(2.0, 2.3), &params)
        };
        let d2_none = {
            let e = cache.market_or_create("m2", persona);
            e.last_decision.is_none()
        };

        assert!(d1.spread_delta > 0.0);
        assert!(d2_none, "m2 must be untouched by m1's evaluation");
    }

    #[test]
    fn audit_ring_evicts_oldest_at_capacity() {
        let mut cache = fresh_cache();
        for i in 0..(AUDIT_RING_CAPACITY + 50) as u64 {
            cache.push_audit(AuditSnapshot {
                intent_id: format!("i-{i}"),
                market_id: format!("m-{i}"),
                action: Action::Hold,
                spread_delta: 0.0,
                threshold: 0.0,
                gate: 0.0,
                ts_ms: i,
                audit_hash: None,
            });
        }
        assert_eq!(cache.audit_buffered(), AUDIT_RING_CAPACITY);
        // The newest is retained; the oldest were evicted.
        let recent = cache.audit_recent(1);
        assert_eq!(recent.last().unwrap().intent_id, "i-305");
    }

    #[test]
    fn audit_recent_returns_newest_last_and_caps_at_available() {
        let mut cache = fresh_cache();
        for i in 0..5u64 {
            cache.push_audit(AuditSnapshot {
                intent_id: format!("i-{i}"),
                market_id: "m".into(),
                action: Action::Hold,
                spread_delta: 0.0,
                threshold: 0.0,
                gate: 0.0,
                ts_ms: i,
                audit_hash: None,
            });
        }
        let got = cache.audit_recent(3);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].intent_id, "i-2");
        assert_eq!(got[2].intent_id, "i-4");

        // Asking for more than available yields all, newest last.
        let all = cache.audit_recent(100);
        assert_eq!(all.len(), 5);
        assert_eq!(all.first().unwrap().intent_id, "i-0");
        assert_eq!(all.last().unwrap().intent_id, "i-4");
    }

    #[test]
    fn state_view_reports_cached_decisions_and_tick_counts() {
        let mut cache = fresh_cache();
        let persona = RiskPersona::Aggressive;
        let params = persona.params();

        // First tick — warm the brain. Its threshold is NOT what `/state`
        // reports, because `last_decision` is overwritten by the second tick.
        {
            let e = cache.market_or_create("br-arg", persona);
            let d = e.brain.evaluate(&packet(2.0, 2.0), &params);
            e.last_decision = Some(d);
        }
        // Second tick — this is the verdict `/state` should mirror. The brain's
        // adapted bias means its threshold differs from the first tick's, so we
        // must compare against THIS decision, not the first one.
        let latest_decision = {
            let e = cache.market_or_create("br-arg", persona);
            let d = e.brain.evaluate(&packet(2.0, 2.0), &params);
            // Clone before storing: `d` is returned from this block, so moving
            // it into `last_decision` would use a moved value.
            e.last_decision = Some(d.clone());
            d
        };

        let view = cache.state_view();
        assert_eq!(view.markets.len(), 1);
        let m = &view.markets[0];
        assert_eq!(m.market_id, "br-arg");
        assert_eq!(m.tick_count, 2);
        assert!(
            (m.last_threshold - latest_decision.threshold).abs() < 1e-12,
            "state_view must mirror the most recent (second) tick's threshold"
        );
        assert!(
            (m.last_gate - latest_decision.gate).abs() < 1e-12,
            "state_view must mirror the most recent (second) tick's gate"
        );
        assert_eq!(m.last_action, "HOLD");
        assert_eq!(view.audit_buffered, 0);
    }

    #[test]
    fn forget_removes_only_the_named_market() {
        let mut cache = fresh_cache();
        let persona = RiskPersona::Balanced;
        let _ = cache.market_or_create("a", persona);
        let _ = cache.market_or_create("b", persona);
        assert_eq!(cache.market_count(), 2);

        assert!(cache.forget("a"));
        assert!(!cache.forget("a"));
        assert_eq!(cache.market_count(), 1);
        assert!(cache.market("b").is_some());
    }

    #[test]
    fn reset_clears_everything() {
        let mut cache = fresh_cache();
        let persona = RiskPersona::Balanced;
        let _ = cache.market_or_create("a", persona);
        cache.push_audit(AuditSnapshot {
            intent_id: "x".into(),
            market_id: "a".into(),
            action: Action::Hold,
            spread_delta: 0.0,
            threshold: 0.0,
            gate: 0.0,
            ts_ms: 0,
            audit_hash: None,
        });
        cache.reset();
        assert_eq!(cache.market_count(), 0);
        assert_eq!(cache.audit_buffered(), 0);
        assert!(cache.market("a").is_none());
    }

    #[test]
    fn entry_action_label_reflects_execute_flag() {
        let mut entry = MarketEntry::new(MarketBrain::default_brain());
        assert_eq!(entry.action_label(), "HOLD");
        entry.last_decision = Some(Decision {
            spread_delta: 0.2,
            threshold: 0.05,
            gate: 0.9,
            execute: true,
            side: HedgeSide::LongOnchain,
            size: 10.0,
        });
        assert_eq!(entry.action_label(), "EXECUTE_HEDGE");
    }

    #[test]
    fn with_cache_runs_closure_and_releases_borrow() {
        // Re-entering with_cache sequentially must work (no dangling borrow).
        reset_cache();
        with_cache(|c| {
            let _ = c.market_or_create("seq", RiskPersona::Balanced);
        });
        let count = with_cache(|c| c.market_count());
        assert_eq!(count, 1);
        reset_cache();
    }

    #[test]
    fn market_detail_returns_none_for_unknown_market() {
        let cache = fresh_cache();
        assert!(cache.market_detail("never-seen").is_none());
    }

    #[test]
    fn market_detail_reports_brain_state_and_last_decision() {
        let mut cache = fresh_cache();
        let persona = RiskPersona::Aggressive;
        let params = persona.params();

        // Warm the brain and cache the resulting decision so `market_detail`
        // has something richer than defaults to surface.
        let decision = {
            let e = cache.market_or_create("br-arg", persona);
            let d = e.brain.evaluate(&packet(2.0, 2.3), &params);
            e.last_decision = Some(d.clone());
            d
        };

        let view = cache.market_detail("br-arg").expect("market exists");
        assert_eq!(view.market_id, "br-arg");
        assert_eq!(view.tick_count, 1);
        assert!((view.ema_delta - 0.0).abs() >= 0.0); // sanity: field present
        assert!((view.last_spread_delta - decision.spread_delta).abs() < 1e-12);
        assert!((view.last_threshold - decision.threshold).abs() < 1e-12);
        assert!((view.last_gate - decision.gate).abs() < 1e-12);
        assert_eq!(view.last_side, hedge_side_label(decision.side));
        assert!((view.last_size - decision.size).abs() < 1e-12);
        assert_eq!(view.execute, decision.execute);
        assert_eq!(
            view.last_action,
            if decision.execute {
                "EXECUTE_HEDGE"
            } else {
                "HOLD"
            }
        );
    }

    #[test]
    fn market_detail_without_cached_decision_reports_defaults() {
        let mut cache = fresh_cache();
        // Touch the market (warm the brain) but never set last_decision.
        {
            let _ = cache.market_or_create("cold", RiskPersona::Balanced);
        }
        let view = cache.market_detail("cold").expect("market exists");
        assert_eq!(view.tick_count, 0);
        assert_eq!(view.last_action, "HOLD");
        assert_eq!(view.last_side, "NONE");
        assert!(view.last_spread_delta.abs() < f64::EPSILON);
        assert!(view.last_size.abs() < f64::EPSILON);
        assert!(!view.execute);
    }

    #[test]
    fn audit_recent_filtered_respects_limit_and_market_filter() {
        let mut cache = fresh_cache();
        // Interleave two markets across 5 ordered entries.
        for (i, m) in [(0u64, "m1"), (1, "m2"), (2, "m1"), (3, "m2"), (4, "m1")] {
            cache.push_audit(AuditSnapshot {
                intent_id: format!("i-{i}"),
                market_id: m.to_string(),
                action: Action::Hold,
                spread_delta: 0.0,
                threshold: 0.0,
                gate: 0.0,
                ts_ms: i,
                audit_hash: None,
            });
        }

        // No filter, limit large → all 5, newest last.
        let (all, all_avail) = cache.audit_recent_filtered(100, None);
        assert_eq!(all.len(), 5);
        assert_eq!(all_avail, 5);
        assert_eq!(all.last().unwrap().intent_id, "i-4");

        // Filter by m2 → only the 2 m2 entries, newest last.
        let (m2, m2_avail) = cache.audit_recent_filtered(100, Some("m2"));
        assert_eq!(m2.len(), 2);
        assert_eq!(m2_avail, 2);
        assert_eq!(m2[0].intent_id, "i-1");
        assert_eq!(m2[1].intent_id, "i-3");

        // Limit caps the returned count, but `available` still reports the
        // total matches before the cap (3 m1 entries, only newest 2 returned).
        let (capped, capped_avail) = cache.audit_recent_filtered(2, Some("m1"));
        assert_eq!(capped.len(), 2);
        assert_eq!(capped_avail, 3);
        assert_eq!(capped[0].intent_id, "i-2");
        assert_eq!(capped[1].intent_id, "i-4");
    }

    #[test]
    fn audit_view_accessor_round_trips_through_thread_local() {
        reset_cache();
        with_cache(|c| {
            c.push_audit(AuditSnapshot {
                intent_id: "a".into(),
                market_id: "m1".into(),
                action: Action::Hold,
                spread_delta: 0.0,
                threshold: 0.0,
                gate: 0.0,
                ts_ms: 1,
                audit_hash: None,
            });
            c.push_audit(AuditSnapshot {
                intent_id: "b".into(),
                market_id: "m2".into(),
                action: Action::ExecuteHedge,
                spread_delta: 0.2,
                threshold: 0.08,
                gate: 0.9,
                ts_ms: 2,
                audit_hash: Some("h".into()),
            });
        });

        let resp = audit_view(50, None);
        assert_eq!(resp.returned, 2);
        assert_eq!(resp.available, 2);
        assert_eq!(resp.limit, 50);
        assert!(resp.market.is_none());
        assert_eq!(resp.entries.len(), 2);
        assert_eq!(resp.entries[0].intent_id, "a");
        assert_eq!(resp.entries[0].action, "HOLD");
        assert!(
            resp.entries[0].audit_hash.is_none(),
            "audit_hash must not appear when source had None"
        );
        assert_eq!(resp.entries[1].intent_id, "b");
        assert_eq!(resp.entries[1].action, "EXECUTE_HEDGE");
        assert_eq!(resp.entries[1].audit_hash.as_deref(), Some("h"));

        // Market filter narrows the page and reports the filtered total.
        let m1 = audit_view(50, Some("m1"));
        assert_eq!(m1.returned, 1);
        assert_eq!(m1.available, 1);
        assert_eq!(m1.market.as_deref(), Some("m1"));
        assert_eq!(m1.entries[0].intent_id, "a");

        reset_cache();
    }
}
