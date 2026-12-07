//! Live UI state snapshot captured from `rune::Runtime<S>` after every step or frame.

use rune::{ElementInfo, PopupEntry, PopupMenu, Runtime};

/// An immutable snapshot of a Rune UI frame: viewport size, element tree, open popup menu items,
/// and focus state.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub step: usize,
    pub viewport: (f32, f32),
    pub elements: Vec<ElementInfo>,
    pub popup_open: bool,
    pub popup_items: Vec<String>,
    pub focused_key: Option<String>,
}

impl Snapshot {
    pub fn capture<S: 'static>(rt: &Runtime<S>, step: usize) -> Self {
        let viewport = rt.window_viewport();
        let elements = rt.elements();
        let (popup_open, popup_items) = match rt.popup_menu() {
            Some(menu) => {
                let mut ids = Vec::new();
                collect_enabled_popup_ids(menu, &mut ids);
                (true, ids)
            }
            None => (false, Vec::new()),
        };
        let focused_key = rt.presented_focus_key().map(str::to_owned);
        Self { step, viewport, elements, popup_open, popup_items, focused_key }
    }

    /// First non-exiting element with the exact authored `key`.
    pub fn by_key(&self, key: &str) -> Option<&ElementInfo> {
        self.elements.iter().find(|e| !e.exiting && e.key.as_deref() == Some(key))
    }

    /// Presented rect `[x, y, w, h]` of the first non-exiting element with `key`.
    pub fn rect(&self, key: &str) -> Option<[f32; 4]> {
        self.by_key(key).map(|e| e.rect)
    }

    /// All live, visible (non-exiting, non-inert, non-zero visible area, non-zero opacity) elements.
    pub fn visible_elements(&self) -> impl Iterator<Item = &ElementInfo> {
        self.elements.iter().filter(|e| is_interactable_rect(e))
    }

    /// All live elements whose `path` is inside the subtree rooted at `ancestor_key`.
    pub fn descendants_of<'a>(&'a self, ancestor_key: &'a str) -> impl Iterator<Item = &'a ElementInfo> {
        let prefix = self.by_key(ancestor_key).map(|e| format!("{}/", e.path));
        self.elements.iter().filter(move |e| {
            !e.exiting
                && prefix.as_ref().is_some_and(|p| e.path.starts_with(p))
        })
    }

    /// Direct parent of element at index `idx`, if any.
    pub fn parent_of(&self, e: &ElementInfo) -> Option<&ElementInfo> {
        e.parent.and_then(|i| self.elements.get(i))
    }

    /// True if `e` has any ancestor that clips its descendants (e.g. a scroll viewport).
    pub fn has_clipping_ancestor<'a>(&'a self, mut e: &'a ElementInfo) -> bool {
        while let Some(p) = self.parent_of(e) {
            if p.clips {
                return true;
            }
            e = p;
        }
        false
    }

    /// Nearest clipping ancestor of `e`, if any.
    pub fn clipping_ancestor<'a>(&'a self, mut e: &'a ElementInfo) -> Option<&'a ElementInfo> {
        while let Some(p) = self.parent_of(e) {
            if p.clips {
                return Some(p);
            }
            e = p;
        }
        None
    }
}

pub fn is_interactable_rect(e: &ElementInfo) -> bool {
    !e.exiting
        && !e.inert
        && e.opacity > 0.05
        && e.visible[2] >= 2.0
        && e.visible[3] >= 2.0
}

pub fn visible_center(e: &ElementInfo) -> (f32, f32) {
    (e.visible[0] + e.visible[2] * 0.5, e.visible[1] + e.visible[3] * 0.5)
}

fn collect_enabled_popup_ids(menu: &PopupMenu, out: &mut Vec<String>) {
    for entry in menu.entries() {
        match entry {
            PopupEntry::Item(item) if item.is_enabled() => out.push(item.id().to_owned()),
            PopupEntry::Submenu { menu, enabled: true, .. } => collect_enabled_popup_ids(menu, out),
            _ => {}
        }
    }
}
