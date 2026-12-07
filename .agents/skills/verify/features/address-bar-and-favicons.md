# Address Bar and Favicons

## Sub-features

- Focused address bar keeps long URLs strictly inside the rounded pill with horizontal scrolling instead of overflowing past the right border.
- Site favicons update immediately on cross-origin navigation, reject stale async callbacks from earlier pages, support raster `data:` URIs while ignoring inline SVG `data:` URIs, fall back to `apple-touch-icon` / `/favicon.ico`, and restore from per-persona `library` cache on launch.

## How to get to it (user POV)

Click the address bar (or press `⌘L`) on a page with a long URL; navigate between sites, use Back/Forward, or relaunch Hail with saved tabs and pins.

## Driving it with Rune headless runtime

- Address bar containment: `rustup run 1.99.1 cargo test --bin voice-browser a_long_url_stays_inside_the_address_field`
- Favicon lifecycle: `rustup run 1.99.1 cargo test --bin voice-browser favicons_update_on_origin_change`

## Gotchas

- Single-line `text_input` elements inside a flex `row()` MUST set `.min_w(0.0)` alongside `.grow(1.0)`; otherwise Taffy uses unwrapped text width as min-content width and overflows the container.
- WebKit's BFCache restores may not re-fire `didFinishNavigation`; `back()`, `forward()`, `page_load(finished=false)`, and `page_title()` all cooperate to keep `t.url` and `t.icon` current.
