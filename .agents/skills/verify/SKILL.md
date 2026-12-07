---
name: verify
description: Drive and verify Hail (voice-controled-browser) UI, Settings panes, tab groups, favicons, address bar, and sidebar/assistant panel resize using Rune headless scenes, Rust layout/jitter invariants, and macOS live checks. Use whenever changing UI layout, controls, styling, resize behavior, or user-facing browser features.
---

# Verify Hail UI and Browser Behavior

## Surface

Hail is a native macOS/Linux desktop browser written in Rust (`voice-browser`), using Rune for all native chrome (toolbar, address bar, tab strip, sidebar, rail, assistant chat panel, Settings window) and `wry`/WKWebView for web pages.

## Launch

- **Toolchain:** Always use `rustup run 1.99.1 cargo ...` (matching `rust-toolchain.toml`, required by Rune). Plain `cargo` may pick a different shim and fail to compile `rune`.
- **Bombadil autonomous UI explorer:**
  ```bash
  ./scripts/bombadil.sh           # self-tests + main window + all 10 Settings panes
  ./scripts/bombadil.sh --stress  # 25 seeds x 80 steps
  ./scripts/bombadil.sh --seed 1  # replay one counterexample seed
  ```
- **Headless UI verification (safe, isolated, never touches user `tabs.json` or `config.json`):**
  ```bash
  ./scripts/ui-audit.sh /tmp/hail-ui-audit
  ```
- **Interactive macOS smoke run (isolated from user data via `VOICE_BROWSER_BACKGROUND=1` or `--simulate`):**
  ```bash
  VOICE_BROWSER_BACKGROUND=1 rustup run 1.99.1 cargo run --bin voice-browser -- --simulate tests/fixtures/groups
  ```
  Refuse to double-drive `/Applications/Hail.app` against the live user profile unless explicitly asked.

## Doctor

Before trusting any UI test or snapshot:
1. Confirm the pinned Rust toolchain is active: `rustup run 1.99.1 rustc --version` (expects `1.99.1`).
2. Confirm i18n keys match across EN and PT: `python3 scripts/i18n-audit.py` (expects `0 string(s) not in the catalog`).
3. Confirm no stray `voice-browser` process spawned by an earlier verification run is still alive (`ps aux | grep target/debug/voice-browser`).

## Drive

1. **Automated layout, interaction, and jitter invariants** (headless `rune::Runtime<Ui>`, deterministic, fast):
   - Full suite: `rustup run 1.99.1 cargo test --bin voice-browser`
   - Targeted checks:
     - Settings panes & padding: `rustup run 1.99.1 cargo test --bin voice-browser every_settings_pane_keeps_controls_in_bounds_and_preserves_bottom_padding`
     - Assistant panel & sidebar resize + jitter: `rustup run 1.99.1 cargo test --bin voice-browser dragging_the_assistant_panel_edge`
     - Narrow window bounds: `rustup run 1.99.1 cargo test --bin voice-browser narrow_window_with_sidebar_and_panel`
     - Tab grouping context menu & inline rename: `rustup run 1.99.1 cargo test --bin voice-browser context_menu_creates_new_group`
     - Favicons lifecycle: `rustup run 1.99.1 cargo test --bin voice-browser favicons_update_on_origin_change`
     - Address bar overflow: `rustup run 1.99.1 cargo test --bin voice-browser a_long_url_stays_inside_the_address_field`
     - Bombadil autonomous UI exploration (main window + all 10 Settings panes): `rustup run 1.99.1 cargo test --bin voice-browser bombadil` (replay a seed with `BOMBADIL_SEED=<seed>`, scale up with `BOMBADIL_SEEDS=30 BOMBADIL_STEPS=120`)
     - `rune-bombadil` library self-tests: `rustup run 1.99.1 cargo test -p rune-bombadil`
2. **Headless visual snapshots** (exact Rune Metal GPU render, zero mocks of layout/painting):
   ```bash
   ./target/debug/voice-browser --rune --snap /tmp/hail-ui-audit/<scene>.png --scene <scene>
   ```
   Open every generated PNG and visually inspect alignment, padding, clipping, contrast, and text truncation.
3. **Full macOS end-to-end live check** (GitHub macOS runner with real WebKit + Accessibility):
   ```bash
   ./scripts/live-check.sh <smoke|sidebar|settings|assistant|url>
   ```

## Evidence

- Test output (`cargo test --bin voice-browser`, `scripts/i18n-audit.py`) with pass/fail counts.
- Rendered PNG snapshots in `/tmp/hail-ui-audit/*.png` (or a caller-supplied directory), visually inspected after every UI change.
- For resize changes: verify both monotonic frame-by-frame width updates (zero backward bounce / subpixel jitter) and persisted `config.json` state after release.

## Cleanup

Headless `cargo test` and `--rune --snap` runs exit on their own and write config/session fixtures only to `/tmp/voice-browser-test-<pid>`. If you started a background `target/debug/voice-browser` process, stop only that PID (`kill "$PID"`). Never delete the evidence directory (`/tmp/hail-ui-audit`) during cleanup.

## Helpers

- `scripts/ui-audit.sh [output-dir]` — runs i18n audit, full unit + UI invariant test suite, builds debug binary, and renders headless PNG snapshots of all key scenes into `output-dir` (defaults to `/tmp/hail-ui-audit`).
- Feature map: see `features/README.md` in this skill directory.
