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

use crate::types::{MarketStateView, StateResponse};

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

    /// Drop a market from the cache (used by tests and an explicit `/reset`).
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

        StateResponse {
            markets: views,
            audit_buffered: self.audit_ring.len(),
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

/// Convenience: wipe the cache. Used by `/reset` and by tests.
pub fn reset_cache() {
    with_cache(MemoryCache::reset);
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
}
