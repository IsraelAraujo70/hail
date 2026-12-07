# Settings Panes

## Sub-features

- All 10 Settings panes (General, Appearance, Voice, Assistant, Memory, Personas, Passwords, Websites, Import, Updates).
- Vertically centered text in all single-line inputs (`field`, `search_field`, `hist-search`) with consistent control heights (`28px` text inputs, `26px` buttons/popups, `30px` search bars).
- Scrollable panes preserve full `24px` bottom padding inside `pane-inner` so the last card never clips against the bottom window edge.

## How to get to it (user POV)

Open Settings (`⌘,`) and switch through all 10 tabs, scrolling tall panes like Passwords, Voice, and Assistant all the way to the bottom.

## Driving it with Rune headless runtime

- All-panes layout, padding, and overflow audit: `rustup run 1.99.1 cargo test --bin voice-browser every_settings_pane_keeps_controls_in_bounds_and_preserves_bottom_padding`
- Portuguese translation audit: `rustup run 1.99.1 cargo test --bin voice-browser every_pane_is_drawn_in_portuguese`

## Gotchas

- Never put bottom padding (`pb`) directly on a `.scroll(...)` container — place padding on an inner child (`pane-inner`), otherwise scrolling to the end clips right against the last child.
- Every single-line `text_input` with an explicit height MUST set `.align_y(Align::Center)` and `.min_w(0.0)`.
