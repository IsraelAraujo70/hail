//! Reusable geometric and layout invariants for any Rune UI.
//!
//! Rune exposes both `target` (the exact laid-out Taffy rect) and `rect` (the visually animated
//! spring frame while `moving == true`). Layout invariants below check `target` unconditionally
//! and `rect` whenever elements are at rest (`!moving`), so intentional spring transitions do not
//! trigger false positives while real layout bugs fail immediately. For strict frame-by-frame
//! motion invariants during drags or animations, use `no_visual_overlap` and
//! `Bombadil::watch_drag_jitter`.

use rune::ElementInfo;

use crate::ltl::Property;
use crate::snapshot::Snapshot;

/// Every non-exiting, unclipped element stays within `[0, viewport.0]` horizontally.
/// Elements inside a clipping container (like a scroll viewport) are skipped here because they
/// intentionally scroll beyond the window edge.
pub fn no_window_overflow<S: 'static>(tolerance: f32) -> Property<S> {
    Property::always("no_window_overflow", move |_, snap: &Snapshot| {
        let win_w = snap.viewport.0;
        for e in &snap.elements {
            if e.exiting || e.target[2] <= 0.0 || e.target[3] <= 0.0 {
                continue;
            }
            if snap.has_clipping_ancestor(e) {
                continue;
            }
            let check = |kind: &str, r: [f32; 4]| -> Result<(), String> {
                let left = r[0];
                let right = r[0] + r[2];
                if left < -tolerance || right > win_w + tolerance {
                    return Err(format!(
                        "element `{}` (key={:?}, role={}) {kind} {r:?} overflows window width {win_w}",
                        e.path, e.key, e.role
                    ));
                }
                Ok(())
            };
            check("target", e.target)?;
            if !e.moving {
                check("rect", e.rect)?;
            }
        }
        Ok(())
    })
}

/// Every non-exiting descendant inside `parent_key` (matching `filter`) stays within `parent_key`'s
/// horizontal bounds (within `tolerance` points).
pub fn contained_within<S: 'static>(
    name: impl Into<String>,
    parent_key: impl Into<String>,
    filter: impl Fn(&ElementInfo) -> bool + 'static,
    tolerance: f32,
) -> Property<S> {
    let parent_key = parent_key.into();
    Property::always(name, move |_, snap: &Snapshot| {
        let Some(parent) = snap.by_key(&parent_key) else {
            return Ok(());
        };
        for e in snap.descendants_of(&parent_key) {
            if e.target[2] <= 0.0 || e.target[3] <= 0.0 || !filter(e) {
                continue;
            }
            let check = |kind: &str, er: [f32; 4], pr: [f32; 4]| -> Result<(), String> {
                let p_left = pr[0];
                let p_right = pr[0] + pr[2];
                let left = er[0];
                let right = er[0] + er[2];
                if left < p_left - tolerance || right > p_right + tolerance {
                    return Err(format!(
                        "element `{}` (key={:?}) {kind} {er:?} overflows `{parent_key}` {pr:?}",
                        e.path, e.key
                    ));
                }
                Ok(())
            };
            check("target", e.target, parent.target)?;
            if !e.moving && !parent.moving {
                check("rect", e.rect, parent.rect)?;
            }
        }
        Ok(())
    })
}

/// Every live `textbox` or `searchbox` stays inside its direct parent's horizontal bounds
/// (catches single-line inputs missing `.min_w(0.0)` when long text is typed).
pub fn text_inputs_in_parent_bounds<S: 'static>(tolerance: f32) -> Property<S> {
    Property::always("text_inputs_in_parent_bounds", move |_, snap: &Snapshot| {
        for e in &snap.elements {
            if e.exiting || !matches!(e.role, "textbox" | "searchbox") {
                continue;
            }
            let Some(parent) = snap.parent_of(e) else { continue };
            let check = |kind: &str, er: [f32; 4], pr: [f32; 4]| -> Result<(), String> {
                let p_left = pr[0];
                let p_right = pr[0] + pr[2];
                let left = er[0];
                let right = er[0] + er[2];
                if left < p_left - tolerance || right > p_right + tolerance {
                    return Err(format!(
                        "input `{}` (key={:?}) {kind} {er:?} overflows parent `{}` {pr:?}",
                        e.path, e.key, parent.path
                    ));
                }
                Ok(())
            };
            check("target", e.target, parent.target)?;
            if !e.moving && !parent.moving {
                check("rect", e.rect, parent.rect)?;
            }
        }
        Ok(())
    })
}

/// Two named regions (`key_a` and `key_b`) never overlap in laid-out `target` geometry, nor in
/// presented `rect` geometry once settled (`!moving`).
pub fn no_overlap<S: 'static>(key_a: impl Into<String>, key_b: impl Into<String>, tolerance: f32) -> Property<S> {
    let key_a = key_a.into();
    let key_b = key_b.into();
    let name = format!("no_overlap({key_a}, {key_b})");
    Property::always(name, move |_, snap: &Snapshot| {
        let (Some(ea), Some(eb)) = (snap.by_key(&key_a), snap.by_key(&key_b)) else {
            return Ok(());
        };
        let check = |kind: &str, a: [f32; 4], b: [f32; 4]| -> Result<(), String> {
            let overlap_x = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
            let overlap_y = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
            if overlap_x > tolerance && overlap_y > tolerance {
                return Err(format!(
                    "`{key_a}` ({kind}) {a:?} overlaps `{key_b}` {b:?} by ({overlap_x:.2}, {overlap_y:.2})"
                ));
            }
            Ok(())
        };
        check("target", ea.target, eb.target)?;
        if !ea.moving && !eb.moving {
            check("rect", ea.rect, eb.rect)?;
        }
        Ok(())
    })
}

/// Stricter variant of `no_overlap` that rejects even transient mid-animation visual overlap.
pub fn no_visual_overlap<S: 'static>(key_a: impl Into<String>, key_b: impl Into<String>, tolerance: f32) -> Property<S> {
    let key_a = key_a.into();
    let key_b = key_b.into();
    let name = format!("no_visual_overlap({key_a}, {key_b})");
    Property::always(name, move |_, snap: &Snapshot| {
        let (Some(a), Some(b)) = (snap.rect(&key_a), snap.rect(&key_b)) else {
            return Ok(());
        };
        let overlap_x = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
        let overlap_y = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
        if overlap_x > tolerance && overlap_y > tolerance {
            return Err(format!(
                "`{key_a}` {a:?} visually overlaps `{key_b}` {b:?} by ({overlap_x:.2}, {overlap_y:.2})"
            ));
        }
        Ok(())
    })
}

/// Named element `key`, when present, keeps at least `min_w` points of laid-out width.
pub fn min_width<S: 'static>(key: impl Into<String>, min_w: f32) -> Property<S> {
    let key = key.into();
    let name = format!("min_width({key} >= {min_w})");
    Property::always(name, move |_, snap: &Snapshot| {
        if let Some(e) = snap.by_key(&key) {
            if e.target[2] + 0.5 < min_w {
                return Err(format!("`{key}` target width {:.2} fell below minimum {min_w} (target={:?})", e.target[2], e.target));
            }
            if !e.moving && e.rect[2] + 0.5 < min_w {
                return Err(format!("`{key}` width {:.2} fell below minimum {min_w} (rect={:?})", e.rect[2], e.rect));
            }
        }
        Ok(())
    })
}

/// Scrollable content container `inner_key` keeps at least `min_pad` points of bottom breathing
/// room below its content wrapper `body_key_prefix*` (catches `pb(...)` placed on the `.scroll()`
/// viewport instead of an inner content wrapper).
pub fn scroll_bottom_padding<S: 'static>(
    inner_key: impl Into<String>,
    body_key_prefix: impl Into<String>,
    min_pad: f32,
) -> Property<S> {
    let inner_key = inner_key.into();
    let body_key_prefix = body_key_prefix.into();
    let name = format!("scroll_bottom_padding({inner_key} >= {min_pad})");
    Property::always(name, move |_, snap: &Snapshot| {
        let Some(inner) = snap.by_key(&inner_key).map(|e| e.target) else {
            return Ok(());
        };
        let Some(body) = snap
            .elements
            .iter()
            .find(|e| !e.exiting && e.key.as_deref().is_some_and(|k| k.starts_with(&body_key_prefix)))
            .map(|e| e.target)
        else {
            return Ok(());
        };
        let pad = (inner[1] + inner[3]) - (body[1] + body[3]);
        if pad < min_pad {
            return Err(format!(
                "bottom padding under `{body_key_prefix}*` inside `{inner_key}` is {pad:.2}pt (< {min_pad}pt); inner={inner:?}, body={body:?}"
            ));
        }
        Ok(())
    })
}

/// Rejects bottom padding (`inset[3] > 1.0`) placed directly on a vertically scrollable viewport
/// (`scroll_axes[1] == true`), which clips scrollable content at the bottom instead of adding
/// breathing room after the last scrolled item.
pub fn no_bottom_padding_on_scroller<S: 'static>(scroller_key: impl Into<String>) -> Property<S> {
    let scroller_key = scroller_key.into();
    let name = format!("no_bottom_padding_on_scroller({scroller_key})");
    Property::always(name, move |_, snap: &Snapshot| {
        if let Some(e) = snap.by_key(&scroller_key)
            && e.scroll_axes[1]
            && e.inset[3] > 1.0
        {
            return Err(format!(
                "scroll viewport `{scroller_key}` has bottom inset {:.1}pt on the `.scroll()` element itself; move `.pb(...)` onto an inner child wrapper so scrolled content keeps bottom breathing room",
                e.inset[3]
            ));
        }
        Ok(())
    })
}

/// Named element's layout target stays snapped to whole logical points, and its presented rect
/// stays snapped whenever it is not playing an intentional spring transition (`!e.moving`).
/// For frame-by-frame snapping *during* drags (where springs must be disabled), pair with
/// `Bombadil::watch_drag_jitter`.
pub fn snapped_to_points<S: 'static>(key: impl Into<String>, eps: f32) -> Property<S> {
    let key = key.into();
    let name = format!("snapped_to_points({key})");
    Property::always(name, move |_, snap: &Snapshot| {
        if let Some(e) = snap.by_key(&key) {
            for (axis, v) in ["x", "y", "w", "h"].into_iter().zip(e.target) {
                if (v - v.round()).abs() > eps {
                    return Err(format!(
                        "`{key}`.target.{axis} = {v:.4} is not snapped to whole points (target={:?})",
                        e.target
                    ));
                }
            }
            if !e.moving {
                for (axis, v) in ["x", "y", "w", "h"].into_iter().zip(e.rect) {
                    if (v - v.round()).abs() > eps {
                        return Err(format!(
                            "`{key}`.rect.{axis} = {v:.4} is not snapped at rest (rect={:?})",
                            e.rect
                        ));
                    }
                }
            }
        }
        Ok(())
    })
}

/// Every focused `textbox` or `searchbox` keeps its caret inside its own bounds.
///
/// Rune reports `caret` in window points (already offset by ancestor scroll viewports), while
/// `target` is unscrolled layout geometry, so we subtract `e.scrolled` when checking `target`.
pub fn caret_in_input_bounds<S: 'static>(tolerance: f32) -> Property<S> {
    Property::always("caret_in_input_bounds", move |_, snap: &Snapshot| {
        for e in &snap.elements {
            if e.exiting || !e.focused || !matches!(e.role, "textbox" | "searchbox") {
                continue;
            }
            let Some(c) = e.caret else { continue };
            let check = |kind: &str, r: [f32; 4]| -> Result<(), String> {
                if c[0] < r[0] - tolerance
                    || c[0] + c[2] > r[0] + r[2] + tolerance
                    || c[1] < r[1] - tolerance
                    || c[1] + c[3] > r[1] + r[3] + tolerance
                {
                    return Err(format!(
                        "caret {c:?} escaped focused input `{}` (key={:?}) {kind} {r:?}",
                        e.path, e.key
                    ));
                }
                Ok(())
            };
            let target_in_window = [e.target[0] - e.scrolled[0], e.target[1] - e.scrolled[1], e.target[2], e.target[3]];
            check("target", target_in_window)?;
            if !e.moving {
                check("rect", e.rect)?;
            }
        }
        Ok(())
    })
}
