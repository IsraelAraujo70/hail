//! Replayable UI actions (`Step`), custom domain actions, and autonomous action discovery
//! from a live Rune `Snapshot`.

use std::fmt;

use rune::{Key, KeyEvent, Runtime};

use crate::rng::Rng;
use crate::snapshot::{Snapshot, is_interactable_rect, visible_center};

/// One concrete, deterministic, replayable UI step in a Bombadil trace.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Click { target: String },
    SecondaryClick { target: String },
    DoubleClick { target: String },
    ResolvePopup { item_id: Option<String> },
    DragHorizontal { key: String, dx: f32, frames: usize },
    TypeText { text: String },
    PressKey { key: SpecialKey },
    Wheel { target: String, dy: f32 },
    ResizeViewport { width: f32, height: f32 },
    SetDarkMode { dark: bool },
    Custom { id: usize, name: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialKey {
    Enter,
    Escape,
    Backspace,
    Tab,
}

impl SpecialKey {
    pub fn to_rune(self) -> Key {
        match self {
            SpecialKey::Enter => Key::Enter,
            SpecialKey::Escape => Key::Escape,
            SpecialKey::Backspace => Key::Backspace,
            SpecialKey::Tab => Key::Tab,
        }
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Click { target } => write!(f, "click({target:?})"),
            Step::SecondaryClick { target } => write!(f, "right_click({target:?})"),
            Step::DoubleClick { target } => write!(f, "double_click({target:?})"),
            Step::ResolvePopup { item_id: Some(id) } => write!(f, "popup_pick({id:?})"),
            Step::ResolvePopup { item_id: None } => write!(f, "popup_dismiss()"),
            Step::DragHorizontal { key, dx, frames } => write!(f, "drag_x({key:?}, dx={dx:.1}, frames={frames})"),
            Step::TypeText { text } => {
                if text.len() > 36 {
                    write!(f, "type({:?}… [{} chars])", &text[..36], text.len())
                } else {
                    write!(f, "type({text:?})")
                }
            }
            Step::PressKey { key } => write!(f, "key({key:?})"),
            Step::Wheel { target, dy } => write!(f, "wheel({target:?}, dy={dy:.0})"),
            Step::ResizeViewport { width, height } => write!(f, "resize_window({width:.0}x{height:.0})"),
            Step::SetDarkMode { dark } => write!(f, "set_dark({dark})"),
            Step::Custom { name, .. } => write!(f, "custom({name})"),
        }
    }
}

pub type ActionGuard<S> = Box<dyn Fn(&S, &Snapshot) -> bool>;
pub type ActionRunner<S> = Box<dyn Fn(&mut Runtime<S>)>;

/// An app-specific action registered on `Bombadil`.
pub struct CustomAction<S: 'static> {
    pub name: String,
    pub guard: ActionGuard<S>,
    pub run: ActionRunner<S>,
}

/// Configuration for autonomous action discovery.
#[derive(Clone, Debug)]
pub struct AutoConfig {
    /// Element keys that Bombadil must never click or right-click (e.g. Quit / destructive OS dialogs).
    pub ignore_keys: Vec<String>,
    /// Key prefixes that Bombadil must ignore.
    pub ignore_prefixes: Vec<String>,
    /// Allowed viewport resize bounds `((min_w, max_w), (min_h, max_h))`, or `None` to keep fixed.
    pub viewport_bounds: Option<((f32, f32), (f32, f32))>,
    /// Whether to flip dark/light mode during exploration.
    pub flip_theme: bool,
    /// Whether to right-click elements to explore context menus.
    pub explore_context_menus: bool,
    /// Corpus of sample strings typed into focused inputs (includes long URLs & Unicode to stress overflow).
    pub text_corpus: Vec<String>,
}

impl Default for AutoConfig {
    fn default() -> Self {
        Self {
            ignore_keys: Vec::new(),
            ignore_prefixes: Vec::new(),
            viewport_bounds: Some(((760.0, 1440.0), (540.0, 900.0))),
            flip_theme: true,
            explore_context_menus: true,
            text_corpus: vec![
                "Research".into(),
                "Monéria & Trabalho".into(),
                "https://gemini.google.com/share/a07619f6a3dbbd3a36dd7e72bbef3af2?skid=4e31f98b-791a-4182-b35b-363338c47d82&long=overflow-probe".into(),
                "very-long-group-or-search-query-with-many-characters-1234567890".into(),
                "   ".into(),
            ],
        }
    }
}

impl AutoConfig {
    pub fn is_ignored(&self, key: &str) -> bool {
        self.ignore_keys.iter().any(|k| k == key)
            || self.ignore_prefixes.iter().any(|p| key.starts_with(p))
    }
}

/// Picks the next autonomous `Step` given the current state, snapshot, and registered custom actions.
pub(crate) fn choose_step<S: 'static>(
    rng: &mut Rng,
    state: &S,
    snap: &Snapshot,
    cfg: &AutoConfig,
    custom: &[CustomAction<S>],
) -> Option<Step> {
    // If a popup menu is open, always resolve it before doing anything else (mirrors real OS behavior).
    if snap.popup_open {
        if !snap.popup_items.is_empty() && rng.bool(4, 5) {
            let id = rng.pick(&snap.popup_items).cloned();
            return Some(Step::ResolvePopup { item_id: id });
        }
        return Some(Step::ResolvePopup { item_id: None });
    }

    let mut candidates: Vec<(u32, Step)> = Vec::new();

    // 1. Custom domain actions (weighted strongly so app-specific state transitions get good coverage).
    let enabled_custom: Vec<(usize, &str)> = custom
        .iter()
        .enumerate()
        .filter(|(_, a)| (a.guard)(state, snap))
        .map(|(i, a)| (i, a.name.as_str()))
        .collect();
    if let Some(&(id, name)) = rng.pick(&enabled_custom) {
        candidates.push((22, Step::Custom { id, name: name.to_owned() }));
    }

    // 2. Clickable interactive controls (buttons, tabs, switches, radios, textboxes, searchboxes).
    let clickables: Vec<String> = snap
        .visible_elements()
        .filter(|e| matches!(e.role, "button" | "tab" | "switch" | "radio" | "textbox" | "searchbox"))
        .filter_map(|e| e.key.as_ref().filter(|k| !cfg.is_ignored(k)).cloned())
        .collect();
    if let Some(target) = rng.pick(&clickables) {
        candidates.push((26, Step::Click { target: target.clone() }));
    }

    // 3. Secondary click (right-click) on tabs / buttons to discover & exercise context menus.
    if cfg.explore_context_menus {
        let context_targets: Vec<String> = snap
            .visible_elements()
            .filter(|e| matches!(e.role, "tab" | "button"))
            .filter_map(|e| e.key.as_ref().filter(|k| !cfg.is_ignored(k)).cloned())
            .collect();
        if let Some(target) = rng.pick(&context_targets) {
            candidates.push((14, Step::SecondaryClick { target: target.clone() }));
        }
    }

    // 4. Draggable split separators (sidebar edge, assistant panel edge, etc.).
    let separators: Vec<String> = snap
        .visible_elements()
        .filter(|e| e.role == "separator")
        .filter_map(|e| e.key.as_ref().filter(|k| !cfg.is_ignored(k)).cloned())
        .collect();
    if let Some(key) = rng.pick(&separators) {
        let dx = rng.range_i32(-140, 140) as f32;
        if dx.abs() >= 10.0 {
            candidates.push((16, Step::DragHorizontal { key: key.clone(), dx, frames: 6 }));
        }
        candidates.push((4, Step::DoubleClick { target: key.clone() }));
    }

    // 5. Focused text input: type strings from corpus or press Enter/Escape/Backspace.
    if snap.focused_key.is_some() {
        if let Some(text) = rng.pick(&cfg.text_corpus) {
            candidates.push((18, Step::TypeText { text: text.clone() }));
        }
        let keys = [SpecialKey::Enter, SpecialKey::Escape, SpecialKey::Backspace];
        if let Some(&key) = rng.pick(&keys) {
            candidates.push((10, Step::PressKey { key }));
        }
    }

    // 6. Scrollable containers: scroll up/down.
    let scrollers: Vec<String> = snap
        .elements
        .iter()
        .filter(|e| !e.exiting && e.scroll_axes[1] && is_interactable_rect(e))
        .filter_map(|e| e.key.as_ref().filter(|k| !cfg.is_ignored(k)).cloned())
        .collect();
    if let Some(target) = rng.pick(&scrollers) {
        let dy = if rng.bool(2, 3) { -220.0 } else { 220.0 };
        candidates.push((8, Step::Wheel { target: target.clone(), dy }));
    }

    // 7. Viewport resize.
    if let Some(((min_w, max_w), (min_h, max_h))) = cfg.viewport_bounds {
        let width = rng.range_i32(min_w as i32, max_w as i32) as f32;
        let height = rng.range_i32(min_h as i32, max_h as i32) as f32;
        candidates.push((8, Step::ResizeViewport { width, height }));
    }

    // 8. Theme flip.
    if cfg.flip_theme {
        candidates.push((3, Step::SetDarkMode { dark: rng.bool(1, 2) }));
    }

    let total: u32 = candidates.iter().map(|(w, _)| *w).sum();
    if total == 0 {
        return None;
    }
    let mut pick = rng.usize(total as usize) as u32;
    for (w, step) in candidates {
        if pick < w {
            return Some(step);
        }
        pick -= w;
    }
    None
}

/// Frame-by-frame geometric trace recorded during a multi-frame drag, used to detect jitter.
#[derive(Clone, Debug, Default)]
pub struct DragTrace {
    pub key: String,
    pub dx: f32,
    pub frames: Vec<Snapshot>,
}

/// Executes a concrete `Step` on `rt` and returns an optional `DragTrace` for jitter checking.
pub(crate) fn execute_step<S: 'static>(
    rt: &mut Runtime<S>,
    step: &Step,
    snap: &Snapshot,
    custom: &[CustomAction<S>],
    step_index: usize,
) -> Option<DragTrace> {
    const DT: f64 = 1.0 / 60.0;
    match step {
        Step::Click { target } => {
            if let Some(el) = snap.by_key(target).filter(|e| is_interactable_rect(e)) {
                let (x, y) = visible_center(el);
                rt.pointer_move(x, y);
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
                rt.frame(DT);
            }
            None
        }
        Step::SecondaryClick { target } => {
            if let Some(el) = snap.by_key(target).filter(|e| is_interactable_rect(e)) {
                let (x, y) = visible_center(el);
                rt.secondary_down(x, y);
                rt.secondary_up(x, y);
                rt.frame(DT);
            }
            None
        }
        Step::DoubleClick { target } => {
            if let Some(el) = snap.by_key(target).filter(|e| is_interactable_rect(e)) {
                let (x, y) = visible_center(el);
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
                rt.frame(0.05);
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
                rt.frame(0.05);
            }
            None
        }
        Step::ResolvePopup { item_id } => {
            if rt.popup_menu().is_some() {
                let _ = rt.resolve_popup(item_id.as_deref());
                rt.frame(DT);
            }
            None
        }
        Step::DragHorizontal { key, dx, frames } => {
            let el = snap.by_key(key).filter(|e| is_interactable_rect(e))?;
            let (x0, y) = visible_center(el);
            let steps = (*frames).max(2);
            let mut trace = DragTrace { key: key.clone(), dx: *dx, frames: Vec::with_capacity(steps + 1) };
            rt.pointer_down(x0, y);
            rt.frame(DT);
            trace.frames.push(Snapshot::capture(rt, step_index));
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                rt.pointer_move(x0 + dx * t, y);
                rt.frame(DT);
                trace.frames.push(Snapshot::capture(rt, step_index));
            }
            rt.pointer_up(x0 + dx, y);
            rt.frame(DT);
            Some(trace)
        }
        Step::TypeText { text } => {
            for ch in text.chars() {
                rt.key(KeyEvent { key: Key::Text(ch.to_string()), mods: Default::default() });
            }
            rt.frame(DT);
            None
        }
        Step::PressKey { key } => {
            rt.key(KeyEvent { key: key.to_rune(), mods: Default::default() });
            rt.frame(DT);
            None
        }
        Step::Wheel { target, dy } => {
            if let Some(el) = snap.by_key(target).filter(|e| is_interactable_rect(e)) {
                let (x, y) = visible_center(el);
                rt.wheel(x, y, *dy);
                rt.frame(DT);
            }
            None
        }
        Step::ResizeViewport { width, height } => {
            let scale = rt.window_scale();
            rt.set_viewport((*width, *height), scale);
            rt.frame(DT);
            // Second frame lets layout-feedback clamps (like `on_layout(|ui, r| ui.window_width = r[2])`) settle.
            rt.frame(DT);
            None
        }
        Step::SetDarkMode { dark } => {
            rt.set_system_dark(*dark);
            rt.frame(DT);
            None
        }
        Step::Custom { id, .. } => {
            if let Some(a) = custom.get(*id) {
                (a.run)(rt);
                rt.frame(DT);
            }
            None
        }
    }
}
