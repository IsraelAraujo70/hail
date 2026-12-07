# `rune-bombadil`

Autonomous property-based UI explorer and temporal-logic (LTL) invariant checker built on top of [`rune::Runtime<S>`](https://github.com/anomalyco/rune), inspired by Antithesis's [Bombadil](https://github.com/antithesishq/bombadil).

Instead of writing only hand-crafted happy-path UI tests, `Bombadil` autonomously discovers and executes sequences of clicks, right-clicks, popup menu selections, multi-frame horizontal drags, text input (including long overflow probes), keyboard keys, scroll wheel events, viewport resizes, dark/light flips, and custom domain actions while checking invariants on every step and drag frame. When a property breaks, it automatically delta-debug shrinks the failing trace to a minimal reproducible counterexample.

## Quick start

```rust
use rune_bombadil::{AutoConfig, Bombadil, Property, invariants};

let report = Bombadil::new(init_state, app::view)
    .viewport(1280.0, 820.0)
    .seeds(8)
    .steps(50)
    .with_env_overrides()
    .auto_config(AutoConfig::default())
    .watch_drag_jitter("sb-edge", "sheet", 1.0)
    .property(invariants::text_inputs_in_parent_bounds(0.5))
    .property(invariants::no_overlap("sheet", "content", 0.5))
    .property(invariants::min_width("content", 180.0))
    .property(invariants::snapped_to_points("sheet", 0.05))
    .property(Property::always("active_tab_in_bounds", |s, _| {
        if s.tabs.is_empty() || s.active >= s.tabs.len() {
            Err("active index out of bounds".into())
        } else {
            Ok(())
        }
    }))
    .assert_holds();
```

## Built-in LTL operators (`Property`)

- `Property::always(name, pred)` — `G φ`: safety invariant checked at step 0 and after every step.
- `Property::eventually(name, pred)` — `F φ`: liveness property that must become true at least once during the trace.
- `Property::always_implies(name, trigger, response)` — `G (trigger → response)`.
- `Property::always_leads_to(name, trigger, within_steps, response)` — `G (trigger → F_{≤k} response)`.
- `Property::always_transition(name, pred)` — relational invariant across `(prev_snap, step, curr_state, curr_snap)`.

## Built-in Rune invariants (`invariants::*`)

All layout invariants check Rune's exact laid-out `ElementInfo::target` unconditionally and `ElementInfo::rect` whenever the element is at rest (`!moving`), avoiding false positives on intentional spring transitions while catching real layout bugs immediately:

- `no_window_overflow(tol)` — unclipped elements stay within `[0, viewport.0]`.
- `contained_within(name, parent_key, filter, tol)` — descendants stay inside `parent_key`'s horizontal bounds.
- `text_inputs_in_parent_bounds(tol)` — catches single-line `textbox`/`searchbox` missing `.min_w(0.0)`.
- `caret_in_input_bounds(tol)` — focused text input caret stays inside its own rect.
- `no_overlap(a, b, tol)` / `no_visual_overlap(a, b, tol)` — laid-out vs frame-by-frame visual non-overlap.
- `min_width(key, min_w)` — named region never collapses below `min_w`.
- `scroll_bottom_padding(inner_key, body_prefix, min_pad)` — verifies scrollable bottom breathing room.
- `no_bottom_padding_on_scroller(scroller_key)` — flags `.pb(...)` placed directly on a `.scroll()` viewport.
- `snapped_to_points(key, eps)` — whole-point snapping for layout targets and settled rects.
- `Bombadil::watch_drag_jitter(separator_key, watched_key, direction)` — frame-by-frame monotonic width & whole-point snapping during multi-frame drags (catches spring jitter).

## Replaying and scaling from the CLI

Call `.with_env_overrides()` on `Bombadil` to control runs without editing code:

```bash
# Quick repo runner (handles the pinned Rust toolchain automatically)
./scripts/bombadil.sh
./scripts/bombadil.sh --stress
./scripts/bombadil.sh --seed 1

# Or invoke cargo directly with env overrides:
BOMBADIL_SEED=1 rustup run 1.99.1 cargo test --bin voice-browser bombadil -- --nocapture
BOMBADIL_SEEDS=30 BOMBADIL_STEPS=120 rustup run 1.99.1 cargo test --bin voice-browser bombadil_explores

# Run rune-bombadil's own self-tests (proving every invariant catches broken UIs)
./scripts/bombadil.sh --self-test
```
