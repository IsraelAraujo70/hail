# Split Resize and Jitter

## Sub-features

- Dragging `sb-edge` resizes the tab sidebar (and folds into rail in `side` layout); double-click resets to `SIDEBAR_WIDTH`.
- Dragging `p-edge` resizes the AI assistant panel (`PANEL_MIN..=PANEL_MAX`); double-click resets to `PANEL_WIDTH`.
- Narrow windows clamp both split widths so the page and toolbar keep usable space (`MIN_PAGE_W`).
- Zero-jitter drags: `resizing_split` forces `Anim::INSTANT` on split containers during drags even if concurrent animations tick, and `web::layout` rounds rects to whole points and updates only the active WebView live.

## How to get to it (user POV)

Hover the 8pt gap between the page and the tab sidebar (left) or the AI assistant chat panel (right); the cursor switches to resize-column. Drag to resize or double-click to reset.

## Driving it with Rune headless runtime

- Assistant panel resize + jitter check: `rustup run 1.99.1 cargo test --bin voice-browser dragging_the_assistant_panel_edge`
- Sidebar resize: `rustup run 1.99.1 cargo test --bin voice-browser dragging_the_sidebar_edge`
- Narrow window bounds: `rustup run 1.99.1 cargo test --bin voice-browser narrow_window_with_sidebar_and_panel`
- Visual scenes: `side-panel`, `sidebar-resized`, `panel-resized`.

## Gotchas

- Never put `.padding(GAP)` on all four sides of `panel` when `p-edge` already provides the left `GAP`; otherwise the inner sheet shrinks by an extra `8pt` and breaks symmetry with the sidebar.
