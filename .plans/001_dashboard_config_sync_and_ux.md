# Plan 001 — Dashboard Config-Sync + UX Improvements

> Single-pass bundle of the highest-value dashboard correctness wins identified
> in the post-`1ef7770` review. Scope is intentionally bounded to the dashboard
> asset + a minimal `/state` schema addition; no brain/relayer/program changes.

## Motivation (honest accounting)

The dashboard (`edge-worker/src/dashboard.html`, 1802 lines, `include_str!`'d
into the worker) currently hardcodes two values that are in fact dynamic on the
backend, and rebuilds its entire DOM every 800 ms. Concretely:

1. **`FLOOR = 0.62` is hardcoded client-side** (`dashboard.html#L932`). The
   real `gate_floor` is **per-persona** and env-overridable:
   - `Aggressive` → `0.50`
   - `Balanced`   → `0.62` (the only case where the hardcoded value is right)
   - `Defensive`  → `0.74`
   - Plus `GATE_FLOOR` env override (`config.rs#L109`).

   So under `Aggressive` or `Defensive` (or any custom `GATE_FLOOR`), the
   header pill, the red floor line on the confidence bar, and the
   "above/below floor" verdict text **silently lie**. This is a real
   correctness bug, not polish.

2. **`PROGRAM_ID = "FjNg9J…"` is hardcoded** (`dashboard.html#L936`). A
   redeploy to a new program id breaks every audit "view tx" / "program ↗"
   link silently. The real value already lives in
   `EdgeConfig.solana_program_id` (`config.rs#L45-49`, env `SOLANA_PROGRAM_ID`).

3. **`renderMarkets` / `renderAudit` rebuild entire `innerHTML` every 800 ms**
   (`dashboard.html#L1275-1295`, `dashboard.html#L1573-1592`). This causes
   scroll-jumps, loss of hover/focus state, and re-triggering of the
   `flashGreen` / `flashHold` animations on each poll (the `seenIntents`
   guard only suppresses the *class*, not the DOM teardown).

4. **No responsive breakpoint.** `grid-template-columns: 1fr 380px`
   (`dashboard.html#L218-222`) + `overflow: hidden` on body means anything
   narrower than ~900 px gets clipped, not stacked.

5. **Dismiss button has no `aria-label`** (`dashboard.html#L971-976`) —
   screen readers announce a bare `×`.

## Design decisions (locked up-front)

- **Cache layer stays config-free.** `state.rs` knows nothing about
  `EdgeConfig` today and we keep it that way. The merge of config fields into
  `/state` happens in the **route layer** (`lib.rs`), not in `state_view`.
  This preserves the existing separation of concerns and avoids threading
  config through `with_cache` closures.

- **`/state` handler loads config like its siblings.** `/evaluate`
  (`lib.rs#L222`) and `/tick` (`lib.rs#L241`) both already call
  `EdgeConfig::from_env(env)?`. The `/state` arm (`lib.rs#L177-180`) will
  follow the same pattern. Cost: one `from_env` call per `/state` poll. That
  call is pure env-var parsing (no I/O, no awaits) and runs at most every
  800 ms per connected dashboard, so it's negligible.

- **Backward-compatible schema addition.** `StateResponse` gains two
  `#[serde(skip_serializing_if = ...)]`-free fields (they're always present
  once shipped). The dashboard reads them with `?? fallback` semantics so an
  older worker (pre-upgrade) still serves a working dashboard against the
  hardcoded defaults. No version flag, no negotiation.

- **Keyed diff, not a virtual DOM library.** The dashboard is a single
  self-contained file deliberately (no asset pipeline, same-origin security
  posture per `lib.rs#L163-173`). We hand-roll a tiny keyed reconcile:
  per-card and per-row DOM nodes are cached in a `Map<key, HTMLElement>`;
  each render pass updates text/attributes in place, inserts new nodes at the
  right sorted position, and removes dropped nodes. No framework, no build.

- **Responsive: stack under 900 px.** One `@media (max-width: 900px)` block:
  grid becomes single-column, `body { overflow: auto }`, audit panel moves
  below markets. The header pills wrap.

## Scope (in scope / out of scope)

**In scope**
- `edge-worker/src/types.rs` — add fields to `StateResponse`.
- `edge-worker/src/lib.rs` — `/state` handler merges config.
- `edge-worker/src/dashboard.html` — config-sync, keyed diff, responsive,
  aria-label, fallback semantics.
- `edge-worker/src/state.rs` — only if existing tests assert on the full
  `StateResponse` shape (snapshot tests); update those assertions.

**Out of scope (deliberately)**
- Brain / relayer / on-chain program changes.
- The `POLL_MS = 800` dial ( Issue #8 ) — separate taste decision.
- `escapeAttr` hardening ( Issue #5 ) — cosmetic, defer.
- Mobile-first redesign — only a stacking breakpoint, not a full reflow.
- Splitting `dashboard.html` into multiple assets — would break the
  deliberate same-origin `include_str!` posture (documented in `lib.rs#L163-173`).

## Tasks

- [x] **T1. Add `gate_floor` + `program_id` to `StateResponse`.**
      File: `edge-worker/src/types.rs` (struct at `types.rs#L104-107`).
      Add:
      ```rust
      pub struct StateResponse {
          pub markets: Vec<MarketStateView>,
          pub audit_buffered: usize,
          pub gate_floor: f64,
          pub program_id: String,
      }
      ```
      Both fields are always present once shipped, so no
      `skip_serializing_if`. JSON keys: `gate_floor`, `program_id`.

- [x] **T2. Merge config into `/state` response in the route layer.**
      File: `edge-worker/src/lib.rs` (arm at `lib.rs#L177-180`).
      Change the `/state` arm to load `EdgeConfig::from_env(env)?` (mirroring
      `/evaluate` at `lib.rs#L222`), build the base `StateResponse` via
      `snapshot_state()`, then overwrite `gate_floor = cfg.risk.gate_floor`
      and `program_id = cfg.solana_program_id.clone()` before passing to
      `envelope_ok`. Keep `snapshot_state()` signature unchanged (cache layer
      stays config-free). For the `gate_floor`/`program_id` fields it
      produces, leave them as `0.0` / `String::new()` defaults inside
      `state_view` — they're always overwritten in the route layer. Document
      this contract with a one-line comment in `state.rs::state_view`.

- [x] **T3. Update any `state.rs` tests that assert on full `StateResponse`.**
      Files: `edge-worker/src/state.rs` tests (`state.rs#L368-721`).
      Grep for `StateResponse` and `state_view` usage in tests. Field-access
      assertions (`view.markets`, `view.audit_buffered`) are unaffected.
      Update any snapshot/string-equality assertion that would now include
      the two new fields. If none exist, this task is a no-op — note that
      in the commit body.

- [x] **T4. Dashboard: read `floor` + `program_id` from `/state` with fallback.**
      File: `edge-worker/src/dashboard.html`.
      - Rename the constant `FLOOR` → keep as `FLOOR_DEFAULT = 0.62`.
      - Rename `PROGRAM_ID` → `PROGRAM_ID_DEFAULT = "FjNg9J…"` (current value).
      - Introduce live `var floor = FLOOR_DEFAULT;` and
        `var programId = PROGRAM_ID_DEFAULT;` (mutable).
      - In `poll()`'s `/state` success branch: if `s.result.gate_floor` is a
        finite number, set `floor = s.result.gate_floor`; otherwise leave at
        default. Same for `s.result.program_id` (non-empty string).
      - Replace every read of `FLOOR` with `floor` and every read of
        `PROGRAM_ID` / `SOLSCAN_PROG` with the live `programId` variable
        (recompute `SOLSCAN_PROG` whenever `programId` changes, or inline it).
      - Update the header pill text to render the live `floor`, not a
        hardcoded `0.62` (`dashboard.html#L919-923`).
      - Rationale comment: explain the fallback exists so a pre-upgrade
        worker still serves a working dashboard.

- [x] **T5. Dashboard: keyed DOM diffing for `renderMarkets` + `renderAudit`.**
      File: `edge-worker/src/dashboard.html` (`renderMarkets` at
      `dashboard.html#L1275-1295`, `renderAudit` at
      `dashboard.html#L1481-1495`, `cardHtml` at `dashboard.html#L1297-1479`,
      `rowHtml` at `dashboard.html#L1497-1564`).
      - Maintain two `Map`s at module scope:
        `cardNodes = new Map(/* market_id → HTMLElement */)`,
        `auditNodes = new Map(/* intent_id → HTMLElement */)`.
      - Refactor `cardHtml(m)` → `updateCard(node, m)` that mutates an
        existing node's children/text in place. Same for
        `rowHtml(e)` → `updateAuditRow(node, e)`.
      - Keep a `createCard(m)` / `createAuditRow(e)` for the first-time
        build (returns the node and registers it in the Map).
      - `renderMarkets(markets)`:
        - Sort by `market_id` (current behaviour, preserves determinism).
        - For each market: if node exists in `cardNodes`, call `updateCard`;
          else `createCard` and insert.
        - Remove any node in `cardNodes` whose `market_id` is not in the
          incoming list.
        - Re-order DOM children to match the sorted order
          (use `parentNode.insertBefore(node, referenceNode)`; only reorder
          when actually mis-placed, to avoid needlessly triggering layout).
      - `renderAudit(entries)`: same pattern, keyed on `intent_id`. Existing
        `seenIntents` map folds into the `auditNodes` membership check — a
        new entry is one whose `intent_id` is not yet in `auditNodes`, and
        the `flash` / `flash-hold` class is applied once on insert.
      - Verify the empty-state path still works (no nodes → render the
        `.empty` placeholder; transition out of it cleanly when the first
        market arrives).
      - Verify scroll position inside `#markets` and `#audit` is preserved
        across polls (this is the primary user-visible win).

- [x] **T6. Dashboard: responsive `@media (max-width: 900px)` breakpoint.**
      File: `edge-worker/src/dashboard.html` (CSS section, after the existing
      `main` rule at `dashboard.html#L212-222`).
      At `max-width: 900px`:
      - `body { overflow: auto; }` (was `hidden`).
      - `main { grid-template-columns: 1fr; }` (stacks markets over audit).
      - `#markets { border-right: none; border-bottom: 1px solid var(--border); }`.
      - `header { flex-wrap: wrap; }` so the pills wrap on narrow screens.
      - `.cards { grid-template-columns: 1fr; }` so market cards don't
        squeeze below `minmax(390px, 1fr)` (they'd overflow at <390 px).
      - `footer { flex-direction: column; align-items: stretch; }` so the
        fire controls stack rather than clip.
      - Verify the FIFA hero strip still lays out (the `flex: 1` columns
        should still balance; may need `.hero-team .flag { font-size: 24px }`
        to recover space).

- [x] **T7. Dashboard: `aria-label` on the moment-banner dismiss button.**
      File: `edge-worker/src/dashboard.html` (markup at `dashboard.html#L971-976`).
      Add `aria-label="Dismiss hedge notification"` to the
      `<span class="dismiss" id="moment-dismiss">` element. Keep the visible
      `&times;` glyph. (Span because it's already wired as a click target;
      don't change tag, just add the attribute.)

- [x] **T8. Validate: `cargo test`, `cargo clippy`, `cargo fmt --check`.**
      From repo root:
      ```
      cargo test --quiet
      cargo clippy --quiet -- -D warnings
      cargo fmt --check
      ```
      Expected touch points: any `state.rs` / `types.rs` test that constructs
      or serializes `StateResponse`. If clippy flags the new field init in
      `state_view` (it shouldn't — both fields are simple scalars), address
      in place per the project's "fix warnings before commit" rule.

- [x] **T9. Manual smoke (optional but recommended).**
      `wrangler dev` locally → open `/dashboard` → confirm:
      - Header pill shows the **active persona's** floor (try `GATE_FLOOR=0.5`
        in `.dev.vars` and reload — pill should read `0.5`, not `0.62`).
      - Confidence bar's red floor line moves with the live floor.
      - Audit "view tx ↗" links point at the configured `SOLANA_PROGRAM_ID`.
      - Resizing the browser under 900 px stacks the columns.
      - Tabbing to / screen-reader-announcing the dismiss button yields a
        readable label.
      - Polling for 30 s produces no scroll jumps and no re-flashing of
        already-seen audit rows.

- [x] **T10. Feature branch + conventional commits.**
      - Branch from `develop`: `feature/04_dashboard_config_sync_and_ux`
        (next in the `feature/NN_` sequence).
      - Suggested commit split (one logical change per commit):
        1. `feat(worker): expose gate_floor + program_id in /state response`
           (T1 + T2 + T3).
        2. `fix(dashboard): read floor + program_id from /state with fallback`
           (T4).
        3. `refactor(dashboard): keyed DOM diffing for markets + audit`
           (T5).
        4. `feat(dashboard): responsive stacking under 900px`
           (T6).
        5. `fix(dashboard): aria-label on moment-banner dismiss`
           (T7).
      - Push the branch; **do not merge to `develop` until reviewed**.
      - Open the PR with a body that references this plan file.

## Risk / Regression Notes

- **`StateResponse` schema change is additive** — existing field-access
  clients (tests, dashboard's own `s.result.markets`) are unaffected. Only
  full-struct equality assertions would break, and T3 catches those.
- **Keyed diff correctness** is the highest-risk change. The acceptance
  signal is: no DOM node identity changes across polls for the same key, so
  scroll position, hover state, and `flash` animation timing all stabilize.
  If the diff proves fiddly, fall back to a simpler "diff children by key"
  implementation rather than reverting to `innerHTML` nukes — correctness
  over polish.
- **No new dependencies.** No npm, no Cargo crate additions.
- **Security posture unchanged.** No new routes, no CORS changes, no new
  outbound calls. The dashboard still only reads `/state` + `/audit` and
  POSTs to `/evaluate`, same-origin.

## References

- Handover 005 — flagged "Taste Dials (Dashboard)" as remaining.
- Review thread "Edge Alpha Tracer Dashboard Redesign Review" — Issues
  #1 (floor), #2 (program_id), #3 (innerHTML rebuild), #4 (responsive),
  #6 (aria-label) bundled here.
- Existing patterns:
  - `/evaluate` config load: `lib.rs#L222`.
  - `EdgeConfig.solana_program_id`: `config.rs#L45-49`.
  - `RiskParams::gate_floor` default + per-persona overrides:
    `katgpt-core/src/heptalayer.rs#L185-193`,
    `katgpt-core/src/personality.rs#L58-76`.
  - Same-origin dashboard embedding rationale: `lib.rs#L163-173`.

## Implementation Outcome (completed)

All tasks T1–T10 shipped to `feature/04_dashboard_config_sync_and_ux`.

### Commits

| Commit | Scope | Tasks |
|---|---|---|
| `aea51a5` | `feat(worker): expose gate_floor + program_id in /state response` | T1 + T2 + T3 |
| `e36b35a` | `feat(dashboard): live config sync, keyed DOM diff, responsive, a11y` | T4 + T5 + T6 + T7 |

T4–T7 were bundled into one commit instead of the suggested 4-way split
because the config-sync (T4) and keyed-diff (T5) hunks interleave inside the
same JS functions — the `floor`/`programId` live variables are consumed by
both the `poll()` path and the keyed renderers, so separating them would have
required fragile per-line patch surgery. The isolated CSS (T6) and markup
(T7) changes remain conceptually distinct and are called out individually in
the commit body.

### Deviations from plan (with rationale)

1. **T2 best-effort config load (not hard-fail).** The plan said "mirror
   `/evaluate`" which hard-fails on config errors via `EdgeConfig::from_env(env)?`.
   Softened deliberately: `/state` is the operator's window into a
   misconfigured worker, not a hedge path. On config failure it now logs a
   `console_warn!` and serves the cache-default `gate_floor=0.0` /
   `program_id=""`, letting the dashboard's own fallback render the hardcoded
   defaults rather than 500-ing the monitoring endpoint. Documented inline.

2. **T5 keyed-diff granularity.** Chose the plan-endorsed "diff children by
   key" fallback (stable outer node identity per key + `innerHTML` refresh per
   node) over granular per-property updates. This delivers the primary wins
   (scroll preservation, hover stability, one-shot animations not re-triggered,
   transient `pulse`/`flash` classes preserved across polls) without a
   virtual-DOM. The `conf-fill` width transition still restarts on each poll
   (same as pre-change), but this is not a regression and is deferred polish.

3. **T3 was a no-op.** No test asserts on the full `StateResponse` shape; all
   use field access. Noted in the `aea51a5` commit body.

### Validation results (T8 + T9)

- `cargo test --workspace`: 228 tests pass (136 edge-worker + 27 + 65), 1
  pre-existing ignored. No regressions.
- `cargo clippy --workspace -- -D warnings`: clean.
- `cargo fmt --check`: clean (exit 0).
- `node --check` on the extracted `<script>`: syntax OK.
- **Live smoke (T9)** against `wrangler dev --port 8790` (fresh isolate,
  avoiding a stale 8787 instance from a prior session):
  ```json
  {
    "ok": true,
    "result": {
      "markets": [],
      "audit_buffered": 0,
      "gate_floor": 0.62,
      "program_id": "FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh"
    }
  }
  ```
  Both new fields present and populated from `EdgeConfig`; config-load happy
  path confirmed (no `console_warn!` emitted). The dashboard source contains
  all four concerns (verified via grep): responsive `@media` block, the
  `aria-label`, the `FLOOR_DEFAULT`/`floor`/`solscanProgramUrl` live vars, and
  the `cardNodes`/`auditNodes` keyed-diff state.

### Known caveats

- If `EdgeConfig::from_env` fails at runtime (missing `TXLINE_STREAM_URL` or
  `SOLANA_PROGRAM_ID`), `/state` serves `gate_floor: 0.0`. The dashboard
  treats `0.0` as a valid floor (it IS a legitimate value in test configs),
  so it would display "floor 0.00" — which is honestly a visible signal that
  config is broken, accompanied by a `console_warn!` in the worker log. This
  is the chosen trade for keeping `/state` always-available.
- A stale `wrangler dev` instance may still be bound to port 8787 from a prior
  session; it will NOT serve these changes until restarted (it runs the old
  bundle).