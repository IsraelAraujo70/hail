# Tabs and Tab Groups

## Sub-features

- Pin/unpin tabs and return a pinned tab to its home URL.
- Create a new group from any unpinned tab's right-click menu ("Add to New Group" when 0 groups exist, or "Add to Group → New Group" when groups exist) with immediate inline name editing.
- Add tabs to existing groups, remove tabs from groups, open a new tab inside a group, rename groups inline, collapse/expand, close (preserving saved tabs), reopen, and delete groups.

## How to get to it (user POV)

Right-click any unpinned tab in the top tab strip, expanded sidebar, or collapsed rail. Right-click any group capsule or group header row for group actions.

## Driving it with Rune headless runtime

- Unit & interaction test: `rustup run 1.99.1 cargo test --bin voice-browser context_menu_creates_new_group` and `group_scenes_render_in_side_rail_and_top_layouts`.
- Visual scenes: `groups-top`, `groups-side`, `groups-rail`, `pins`, `pins-sidebar`.

## Gotchas

- In collapsed rail mode there is no room for an inline rename text field; `start_rename_group` expands the sidebar so the input is visible.
- Stale `on_focus_change(false)` callbacks when unmounting a previous rename input must not cancel a newly opened rename session (`group_rename_seq` guards this).
