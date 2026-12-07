//! The Settings window: a second Rune window over the main window's state, laid out like Safari's
//! Settings (a centered title, a row of pane icons, grouped rows with macOS control metrics) and
//! sized to the pane it shows.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use rune::{Align, Color, Cx, El, FileDialogOptions, Icon, KeyEvent, Pixels, PopupMenu, ScrollSpec, SharedWindowSpec, Spring, TextEdit, Titlebar, Tx, WindowOptions, col, el, row, text, text_input};
use serde_json::json;

use crate::bitwarden::{self, BwError, ConnectRequest, LockState, PersonaBitwarden, Scope, TwoStepMethod};

use crate::theme::{ACCENTS, Theme, WindowFill, icons, size};
use crate::ui::{UpdateState, Ui, font, glyph, label};
use crate::config::Config;
use crate::i18n::{tr, tr_n, tr_with};
use crate::memory::Skill;
use crate::providers::{self, Provider};
use crate::{chrome, library, vault};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    General,
    Appearance,
    Voice,
    Assistant,
    Memory,
    Personas,
    Passwords,
    Websites,
    Import,
    Updates,
}

const PANES: [(Pane, &Icon); 10] = [
    (Pane::General, &icons::GEAR),
    (Pane::Appearance, &icons::APPEARANCE),
    (Pane::Voice, &icons::MIC),
    (Pane::Assistant, &icons::SPARKLES),
    (Pane::Memory, &icons::BOOK),
    (Pane::Personas, &icons::PERSON),
    (Pane::Passwords, &icons::KEY),
    (Pane::Websites, &icons::GLOBE),
    (Pane::Import, &icons::IMPORT),
    (Pane::Updates, &icons::RELOAD),
];

impl Pane {
    /// Names the pane's elements, whatever language its title is in.
    fn id(self) -> &'static str {
        match self {
            Pane::General => "general",
            Pane::Appearance => "appearance",
            Pane::Voice => "voice",
            Pane::Assistant => "assistant",
            Pane::Memory => "memory",
            Pane::Personas => "personas",
            Pane::Passwords => "passwords",
            Pane::Websites => "websites",
            Pane::Import => "import",
            Pane::Updates => "updates",
        }
    }

    /// The pane's title and the label of its icon, in the interface language.
    fn name(self) -> &'static str {
        match self {
            Pane::General => tr("pane.general"),
            Pane::Appearance => tr("pane.appearance"),
            Pane::Voice => tr("pane.voice"),
            Pane::Assistant => tr("pane.assistant"),
            Pane::Memory => tr("pane.memory"),
            Pane::Personas => tr("pane.personas"),
            Pane::Passwords => tr("pane.passwords"),
            Pane::Websites => tr("pane.websites"),
            Pane::Import => tr("pane.import"),
            Pane::Updates => tr("pane.updates"),
        }
    }
}

/// Non-empty sentinel IDs for special popup items (Rune's `PopupMenu::validate` rejects empty IDs).
const MODEL_OTHER_ID: &str = "__other__";
const ALL_PERSONAS_ID: &str = "__all__";
const IMPORT_NEW_PERSONA_ID: &str = "__new__";

/// The two things a provider can do for the app: drive the browser (chat with tools) or turn
/// speech into text. Each has its own provider, model and Settings group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Chat,
    Speech,
}

impl Backend {
    fn index(self) -> usize {
        self as usize
    }
    fn provider_pref(self) -> &'static str {
        match self {
            Backend::Chat => "agent_provider",
            Backend::Speech => "voice_provider",
        }
    }
    fn model_pref(self) -> &'static str {
        match self {
            Backend::Chat => "model",
            Backend::Speech => "voice_model",
        }
    }
    /// The provider and model the config picks for this side.
    fn current(self, c: &Config) -> (&str, &str) {
        match self {
            Backend::Chat => (&c.agent_provider, &c.model),
            Backend::Speech => (&c.voice_provider, &c.voice_model),
        }
    }
    fn models(self, p: &Provider) -> Option<&'static [providers::Model]> {
        match self {
            Backend::Chat => p.chat.as_ref().map(|c| c.models),
            Backend::Speech => p.speech.as_ref().map(|c| c.models),
        }
    }
    fn custom_help(self) -> &'static str {
        match self {
            Backend::Chat => tr("settings.model_help_chat"),
            Backend::Speech => tr("settings.model_help_speech"),
        }
    }
}

/// What Settings → Import can bring over, in the order of `SettingsUi::import`.
fn import_titles() -> [&'static str; 4] {
    [tr("import.bookmarks"), tr("import.history"), tr("import.passwords"), tr("import.cookies")]
}

/// A saved login as Settings lists it: no password.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedLogin {
    pub origin: String,
    pub username: String,
    /// The persona it belongs to.
    pub persona: String,
}

/// Where Settings → Import writes a Chrome profile: a new persona named after the profile, or
/// an existing persona (by id).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ImportInto {
    #[default]
    New,
    Existing(String),
}

/// The Settings window's own state, inside `Ui`.
#[derive(Default)]
pub struct SettingsUi {
    pub open: bool,
    /// Settings is the key window (menu actions can't tell which window is in front).
    pub focused: bool,
    pub window: Option<rune::WindowHandle>,
    pub pane: Pane,
    /// Saved logins, once read from the Keychain.
    pub logins: Option<Vec<SavedLogin>>,
    pub search: TextEdit,
    /// Which Settings search field currently has focus (for its accent border).
    pub focused_search: Option<String>,
    /// Passwords shows only this persona's logins (None: every persona's).
    pub login_persona: Option<String>,
    /// Personas pane: the names being typed, by persona id.
    pub persona_names: HashMap<String, TextEdit>,
    /// Personas pane: pre-filled draft when the assistant opens Settings for "create a … persona".
    pub new_persona_name: Option<TextEdit>,
    pub profiles: Vec<chrome::Profile>,
    pub profile: usize,
    pub import_into: ImportInto,
    pub import: [bool; 4],
    pub importing: bool,
    pub import_status: Option<(bool, String)>,
    pub recording: bool,
    pub hotkey_error: Option<String>,
    /// Per backend: "Other…" picked, and the typed model ID.
    pub custom: [bool; 2],
    pub model_ids: [TextEdit; 2],
    /// Provider settings being typed ("provider.setting" → field), and which saved ones the user
    /// chose to change.
    pub creds: HashMap<String, TextEdit>,
    pub changing: HashSet<String>,
    pub notes: TextEdit,
    pub icon: Option<Pixels>,
    /// Sites with a camera or microphone answer (site key, summary), as of the last read.
    pub sites: Vec<(String, String)>,
    /// Memory pane: the memory being edited, the skill being edited, why the last save failed,
    /// and "Clear All" pressed once.
    pub memory_edit: Option<u64>,
    pub memory_text: TextEdit,
    pub skill_edit: Option<String>,
    pub skill: SkillForm,
    pub edit_error: Option<String>,
    pub clearing: bool,
    /// Bitwarden connect & unlock state (Passwords pane).
    pub bw_connecting: bool,
    pub bw_for_persona: Option<String>,
    pub bw_email: TextEdit,
    pub bw_password: TextEdit,
    pub bw_use_api_key: bool,
    pub bw_client_id: TextEdit,
    pub bw_client_secret: TextEdit,
    pub bw_self_hosted: bool,
    pub bw_server: TextEdit,
    pub bw_verification: Option<BwVerification>,
    pub bw_2fa_method: TwoStepMethod,
    pub bw_2fa_code: TextEdit,
    pub bw_pending_id: Option<String>,
    pub bw_busy: bool,
    pub bw_error: Option<String>,
    pub bw_unlock_id: Option<String>,
    pub bw_unlock_password: TextEdit,
    pub bw_unlock_error: Option<String>,
    /// Voice pane (Local provider): model browser filter/sort, "Use existing" path, cached install
    /// state, active downloads (id -> 0..100%), active test, and status feedback.
    pub local_search: TextEdit,
    pub local_lang: String,
    pub local_sort: providers::local_speech::ModelSort,
    pub local_existing: TextEdit,
    pub local_installed: HashSet<String>,
    pub local_downloading: HashMap<String, u8>,
    pub local_testing: Option<String>,
    pub local_status: Option<(bool, String)>,
}

/// Active verification challenge while connecting a Bitwarden account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BwVerification {
    /// Bitwarden sent a verification code to the user's email (new-device OTP or Email 2FA).
    EmailCode,
    /// Single-provider two-step code (`bw` already selected the provider and is waiting for the code).
    TwoStepCode,
    /// Multi-provider two-step login (show method picker + code field).
    TwoStepWithMethod,
}

/// A skill's fields while you edit it in Settings (`SettingsUi::skill_edit` names the skill).
#[derive(Default)]
pub struct SkillForm {
    pub name: TextEdit,
    pub when: TextEdit,
    pub site: TextEdit,
    pub steps: TextEdit,
    pub enabled: bool,
}

impl SettingsUi {
    /// Fills the fields from the saved settings when the window opens.
    pub fn prepare(&mut self, prefs: &crate::config::Config, empty_hail: bool) {
        self.profiles = chrome::profiles();
        self.profile = 0;
        self.import_into = default_import_into(&self.profiles, self.profile, &prefs.personas, empty_hail);
        self.import = [true; 4];
        self.import_status = None;
        for b in [Backend::Chat, Backend::Speech] {
            let (provider, model) = b.current(prefs);
            let listed = providers::get(provider).and_then(|p| b.models(p)).is_some_and(|ms| ms.iter().any(|m| m.id == model));
            self.custom[b.index()] = !listed;
            self.model_ids[b.index()] = TextEdit::new(model);
        }
        self.creds.clear();
        self.changing.clear();
        self.notes = TextEdit::new(prefs.instructions.clone());
        self.search = TextEdit::new("");
        self.focused_search = None;
        self.login_persona = None;
        // Only names someone types: an untouched "Personal" keeps following the language.
        self.persona_names.clear();
        self.new_persona_name = None;
        self.sites = crate::media::sites();
        self.memory_edit = None;
        self.skill_edit = None;
        self.edit_error = None;
        self.clearing = false;
        self.clear_bw_secrets();
        self.local_search = TextEdit::new("");
        self.local_lang = "all".into();
        self.local_sort = providers::local_speech::ModelSort::Recommended;
        self.local_existing = if prefs.voice_provider == providers::local_speech::PROVIDER.id && providers::local_speech::catalog_entry(&prefs.voice_model).is_none() {
            TextEdit::new(prefs.voice_model.clone())
        } else {
            TextEdit::new("")
        };
        self.local_installed = providers::local_speech::installed_model_ids();
        self.local_status = None;
        if self.icon.is_none() {
            self.icon = image::load_from_memory(include_bytes!("../packaging/AppIcon.png")).ok().map(|i| {
                let i = image::imageops::resize(&i.into_rgba8(), 128, 128, image::imageops::FilterType::Lanczos3);
                Pixels::from_rgba(128, 128, i.into_raw())
            });
        }
    }

    pub fn clear_bw_secrets(&mut self) {
        self.bw_password = TextEdit::new("");
        self.bw_client_secret = TextEdit::new("");
        self.bw_2fa_code = TextEdit::new("");
        self.bw_unlock_password = TextEdit::new("");
    }
}

pub fn window(ui: &Ui) -> SharedWindowSpec<Ui> {
    SharedWindowSpec::new("settings", ui.settings.pane.name(), (700.0, 560.0), view)
        .titlebar(Titlebar::new(28.0))
        .options(WindowOptions { transparent: cfg!(target_os = "macos"), resizable: false, ..Default::default() })
        .color_scheme(crate::color_scheme(&ui.prefs.theme))
        .fit_content_height()
        .on_key_capture(record_key)
        .on_focus(|ui, focused, tx| {
            ui.settings.focused = focused;
            if !focused {
                ui.set_secret_typing(false);
                commit_pending(ui, tx);
            }
        })
        .on_close(|ui, tx| {
            commit_pending(ui, tx);
            ui.set_secret_typing(false);
            if let Some(pending) = ui.settings.bw_pending_id.take() {
                bitwarden::manager().cleanup_pending(&pending);
            }
            ui.settings.bw_connecting = false;
            ui.settings.bw_verification = None;
            ui.settings.clear_bw_secrets();
            ui.settings.focused = false;
            ui.settings.focused_search = None;
            ui.settings.open = false;
            ui.settings.window = None;
            if ui.settings.recording {
                ui.settings.recording = false;
                ui.register_hotkey();
            }
        })
}

/// Shortcut recorder: the next key combination with at least one modifier (or an F key) becomes
/// the global shortcut, in the saved `alt+Space` form.
fn record_key(ui: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !ui.settings.recording {
        return false;
    }
    if ev.key == rune::Key::Escape {
        stop_recording(ui);
        return true;
    }
    if matches!(ev.key, rune::Key::Modifier { .. }) {
        return true;
    }
    let Some(code) = tx.physical_key() else { return true };
    let code = format!("{code:?}");
    let m = ev.mods;
    let mods: Vec<&str> = [(m.ctrl, "ctrl"), (m.alt, "alt"), (m.shift, "shift"), (m.cmd || m.logo, "super")].into_iter().filter(|x| x.0).map(|x| x.1).collect();
    let fkey = code.starts_with('F') && code[1..].parse::<u8>().is_ok();
    if mods.is_empty() && !fkey {
        ui.settings.hotkey_error = Some(tr("settings.shortcut_need_modifier").into());
        return true;
    }
    ui.settings.recording = false;
    let spec = [mods.join("+"), code].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("+");
    ui.set_pref("hotkey", json!(spec), tx);
    true
}

fn stop_recording(ui: &mut Ui) {
    ui.settings.recording = false;
    ui.register_hotkey();
}

// ── Controls, at macOS metrics ───────────────────────────────────────────────

fn group(t: &Theme, key: &str, rows: Vec<El>) -> El {
    let n = rows.len();
    let mut g = col().key(key).w_full().radius(10.0).fill(t.group).border(0.5, t.glass_edge);
    for (i, r) in rows.into_iter().enumerate() {
        g = g.child(r);
        if i + 1 < n {
            g = g.child(el().key(format!("{key}-sep{i}")).h(0.5).mx(12.0).fill(t.sep));
        }
    }
    g
}

fn heading(t: &Theme, s: &str) -> El {
    el().key(format!("h-{s}")).pt(18.0).pb(7.0).px(4.0).child(text(s).font(font(size::BODY, 600.0)).color(t.text))
}

fn note(t: &Theme, s: &str) -> El {
    label(s, size::CAPTION, t.text2).key(format!("note-{}", s.len())).wrap().w_full().px(4.0).pt(7.0)
}

/// A row: a label (with an optional caption under it) on the left, a control on the right.
fn setting(t: &Theme, key: &str, title: &str, caption: Option<&str>, control: El) -> El {
    let mut lbl = col().grow(1.0).min_w(0.0).gap(2.0).child(text(title).font(font(size::BODY, 400.0)).color(t.text));
    if let Some(c) = caption {
        lbl = lbl.child(label(c, size::CAPTION, t.text2).wrap());
    }
    row().key(key).w_full().min_h(40.0).px(12.0).py(8.0).gap(14.0).center_y().child(lbl).child(control)
}

fn push_button(t: &Theme, key: &str, title: &str, primary: bool, f: impl Fn(&mut Ui, &mut Tx) + 'static) -> El {
    el().key(key)
        .role("button")
        .label(title)
        .h(26.0)
        .px(12.0)
        .radius(6.0)
        .center()
        .fill(if primary { t.accent } else { t.button() })
        .border(0.5, if primary { Color::TRANSPARENT } else { t.glass_edge })
        .shadow(0.5, 1.0, t.shadow.alpha(0.08))
        .hover_brightness(1.06)
        .press(t.press)
        .on_press_tx(f)
        .child(text(title).font(font(size::BODY, 400.0)).color(if primary { t.on_accent } else { t.text }))
}

/// A pop-up button: the current choice with up/down chevrons; opens a native menu.
fn popup(t: &Theme, key: &str, current: &str, f: impl Fn(&mut Ui, &mut Tx) + 'static) -> El {
    row()
        .key(key)
        .role("button")
        .label(current)
        .h(26.0)
        .pl(10.0)
        .pr(5.0)
        .gap(6.0)
        .radius(6.0)
        .center_y()
        .fill(t.button())
        .border(0.5, t.glass_edge)
        .shadow(0.5, 1.0, t.shadow.alpha(0.08))
        .hover_brightness(1.06)
        .on_press_tx(f)
        .child(text(current).font(font(size::BODY, 400.0)).color(t.text))
        .child(el().size(16.0, 16.0).radius(4.0).center().fill(t.accent).child(glyph(&icons::CHEVRONS, 11.0, t.on_accent)))
}

fn switch(t: &Theme, key: &str, label: &str, on: bool, f: impl Fn(&mut Ui, &mut Tx) + 'static) -> El {
    let (w, h, k) = (32.0, 19.0, 15.0);
    let inset = (h - k) / 2.0;
    el().key(key)
        .role("switch")
        .label(label)
        .checked(on)
        .focusable(true)
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { t.accent } else { t.ctl })
        .motion(Spring::new(0.25, 0.1))
        .on_press_tx(f)
        .child(el().key("knob").size(k, k).absolute(if on { w - k - inset } else { inset }, inset).radius(k / 2.0).fill(Color::WHITE).shadow(0.5, 2.0, Color::BLACK.alpha(0.3)))
}

fn radio(t: &Theme, on: bool) -> El {
    let r = el().size(14.0, 14.0).radius(7.0).center();
    if on { r.fill(t.accent).child(el().size(5.0, 5.0).radius(2.5).fill(Color::WHITE)) } else { r.fill(t.field).border(1.0, t.text3) }
}

fn checkbox(t: &Theme, on: bool) -> El {
    let b = el().size(14.0, 14.0).radius(3.5).center();
    if on { b.fill(t.accent).child(glyph(&icons::TICK, 11.0, Color::WHITE)) } else { b.fill(t.field).border(1.0, t.text3) }
}

fn field(t: &Theme, edit: &TextEdit, key: &str, placeholder: &str, w: f32) -> El {
    text_input(edit, font(size::BODY, 400.0))
        .key(key)
        .label(placeholder)
        .single_line()
        .align_y(Align::Center)
        .w(w)
        .min_w(0.0)
        .h(28.0)
        .px(8.0)
        .radius(6.0)
        .fill(t.field)
        .border(0.5, t.glass_edge)
        .focus_ring(3.0, 0.0, t.accent.alpha(0.4))
        .color(t.text)
        .placeholder(placeholder, t.text3)
}

/// Native macOS-style search field: leading magnifying glass, clear contrast in light and dark
/// modes, accent focus ring, trailing clear button when non-empty, and Escape-to-clear.
fn search_field(t: &Theme, focused_key: Option<&str>, edit: &TextEdit, key: &str, placeholder: &str, access: fn(&mut Ui) -> &mut TextEdit) -> El {
    let focused = focused_key == Some(key);
    let non_empty = !edit.text.is_empty();
    let bg = if t.dark { Color::WHITE.alpha(0.11) } else { Color::WHITE };
    let border_color = if focused {
        t.accent
    } else if t.dark {
        Color::WHITE.alpha(0.16)
    } else {
        Color::BLACK.alpha(0.15)
    };
    let focus_key_icon = key.to_owned();
    let focus_key_change = key.to_owned();
    let focus_key_clear = key.to_owned();

    let input = text_input(edit, font(size::BODY, 400.0))
        .key(key)
        .role("searchbox")
        .label(placeholder)
        .single_line()
        .align_y(Align::Center)
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .pr(if non_empty { 4.0 } else { 10.0 })
        .color(t.text)
        .placeholder(placeholder, t.text3)
        .on_edit(move |ui: &mut Ui| access(ui))
        .on_input_key(move |ui: &mut Ui, ev: &KeyEvent, _| {
            let plain = !(ev.mods.ctrl || ev.mods.alt || ev.mods.cmd || ev.mods.logo || ev.mods.shift);
            if ev.key == rune::Key::Escape && plain && !access(ui).text.is_empty() {
                access(ui).clear();
                return true;
            }
            false
        })
        .on_focus_change(move |ui: &mut Ui, is_focused, _| {
            if is_focused {
                ui.settings.focused_search = Some(focus_key_change.clone());
            } else if ui.settings.focused_search.as_deref() == Some(focus_key_change.as_str()) {
                ui.settings.focused_search = None;
            }
        });

    let mut box_el = row()
        .key(format!("{key}-box"))
        .w_full()
        .h(30.0)
        .radius(8.0)
        .center_y()
        .fill(bg)
        .border(1.0, border_color)
        .shadow(0.5, 1.5, t.shadow.alpha(if t.dark { 0.16 } else { 0.08 }))
        .focus_within_ring(3.0, 0.0, t.accent.alpha(0.42))
        .child(
            el().key(format!("{key}-icon"))
                .w(30.0)
                .h_full()
                .center()
                .preserve_focus_on_press(true)
                .on_press_tx(move |_: &mut Ui, tx| tx.focus(focus_key_icon.clone(), false))
                .child(glyph(&icons::SEARCH, 14.0, t.text2)),
        )
        .child(input);

    if non_empty {
        let badge_bg = if t.dark { Color::WHITE.alpha(0.36) } else { Color::BLACK.alpha(0.38) };
        let badge_fg = if t.dark { rgb(28, 28, 30) } else { Color::WHITE };
        box_el = box_el.child(
            el().key(format!("{key}-clear"))
                .role("button")
                .label(tr("settings.search.clear"))
                .help(tr("settings.search.clear"))
                .size(24.0, 24.0)
                .mr(3.0)
                .radius(12.0)
                .center()
                .hover_group()
                .preserve_focus_on_press(true)
                .on_press_tx(move |ui: &mut Ui, tx| {
                    access(ui).clear();
                    tx.focus(focus_key_clear.clone(), false);
                })
                .child(
                    el().size(16.0, 16.0)
                        .radius(8.0)
                        .center()
                        .fill(badge_bg)
                        .group_opacity(0.72, 1.0)
                        .child(glyph(&icons::CLOSE, 11.0, badge_fg)),
                ),
        );
    }

    box_el
}

/// A pictured choice (layout, theme), with the accent ring around the chosen one.
fn choice(t: &Theme, key: &str, title: &str, on: bool, pic: El, f: impl Fn(&mut Ui, &mut Tx) + 'static) -> El {
    col()
        .key(key)
        .role("radio")
        .label(title)
        .checked(on)
        .gap(7.0)
        .items_center()
        .w(136.0)
        .on_press_tx(f)
        .child(
            el().size(132.0, 87.0).radius(11.0).padding(6.0).border(3.0, if on { t.accent } else { Color::TRANSPARENT }).child(
                el().size(120.0, 75.0)
                    .radius(8.0)
                    .clip_rounded(8.0)
                    .child(pic)
                    // The hairline goes over the art so the thumbnail's edge shows on a light group.
                    .child(el().absolute(0.0, 0.0).size(120.0, 75.0).radius(8.0).border(1.0, t.glass_edge)),
            ),
        )
        .child(text(title).font(font(size::SMALL, if on { 600.0 } else { 400.0 })).color(t.text))
}

fn swatch(t: &Theme, name: &str, color: Option<Color>, on: bool) -> El {
    let title = accent_name(name);
    let name = name.to_owned();
    let s = el()
        .key(format!("sw-{name}"))
        .role("radio")
        .label(title)
        .help(title)
        .checked(on)
        .size(16.0, 16.0)
        .radius(8.0)
        .center()
        .border(0.5, Color::BLACK.alpha(0.15))
        .on_press_tx(move |ui: &mut Ui, tx| ui.set_pref("accent", json!(name), tx));
    let s = match color {
        Some(c) => s.fill(c),
        None => s.conic_gradient(
            [0.5, 0.5],
            0.0,
            [(0.0, rgb(255, 82, 87)), (0.15, rgb(247, 130, 27)), (0.3, rgb(255, 198, 0)), (0.45, rgb(98, 186, 70)), (0.6, rgb(10, 122, 255)), (0.75, rgb(165, 80, 167)), (0.9, rgb(247, 79, 158)), (1.0, rgb(255, 82, 87))],
        ),
    };
    let _ = t;
    if on { s.child(el().size(6.0, 6.0).radius(3.0).fill(Color::WHITE)) } else { s }
}

/// An accent color's name, as macOS calls it.
fn accent_name(name: &str) -> &'static str {
    match name {
        "multicolor" => tr("accent.multicolor"),
        "blue" => tr("accent.blue"),
        "purple" => tr("accent.purple"),
        "pink" => tr("accent.pink"),
        "red" => tr("accent.red"),
        "orange" => tr("accent.orange"),
        "yellow" => tr("accent.yellow"),
        "green" => tr("accent.green"),
        "graphite" => tr("accent.graphite"),
        _ => "",
    }
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    crate::theme::Rgba(r, g, b, 1.0).color()
}

/// A little window drawn with rectangles, for the layout and theme pictures.
fn mini_window(bg: Color, bar: Color, page: Color, line: Color, accent: Color, side: bool) -> El {
    let dots = row().gap(3.0).child(el().size(5.0, 5.0).radius(2.5).fill(rgb(255, 95, 87))).child(el().size(5.0, 5.0).radius(2.5).fill(rgb(254, 188, 46))).child(el().size(5.0, 5.0).radius(2.5).fill(rgb(40, 200, 64)));
    let toolbar = row().h(16.0).w_full().px(6.0).gap(10.0).center_y().fill(bar).child(dots).child(el().h(7.0).grow(1.0).mr(20.0).radius(3.5).fill(page));
    let lines = col().grow(1.0).padding(12.0).gap(6.0).fill(page).child(el().h(5.0).w(44.0).radius(2.5).fill(accent)).child(el().h(4.0).w(60.0).radius(2.0).fill(line)).child(el().h(4.0).w(40.0).radius(2.0).fill(line));
    let body = if side {
        row().grow(1.0).w_full().child(col().w(30.0).h_full().padding(4.0).gap(4.0).fill(bar.mix(line, 0.3)).child(el().h(5.0).w_full().radius(2.0).fill(page)).child(el().h(5.0).w_full().radius(2.0).fill(line)).child(el().h(5.0).w_full().radius(2.0).fill(line))).child(lines)
    } else {
        col()
            .grow(1.0)
            .w_full()
            .child(row().h(7.0).w_full().px(6.0).gap(3.0).fill(bar).child(el().h(5.0).grow(1.0).radius(1.5).fill(page)).child(el().h(5.0).grow(1.0).radius(1.5).fill(line)).child(el().h(5.0).grow(1.0).radius(1.5).fill(line)))
            .child(lines)
    };
    col().w_full().h_full().fill(bg).child(toolbar).child(body)
}

// ── The window ───────────────────────────────────────────────────────────────

pub(crate) fn view(ui: &Ui, cx: &mut Cx<Ui>) -> El {
    let mut t = Theme::new(ui.forced_dark().unwrap_or(cx.system_dark()), ui.effective_accent(), cx.accent());
    if t.dark {
        // A deeper tint than the browser's, so the grouped rows stand off the window in dark mode.
        t.tint = rgb(18, 18, 20).alpha(0.75);
    }
    let s = &ui.settings;
    let mut bar = row().key("bar").w_full().h(56.0).center().gap(2.0).window_drag();
    for (p, ic) in PANES {
        let (id, name) = (p.id(), p.name());
        let on = s.pane == p;
        bar = bar.child(
            col()
                .key(format!("pane-{id}"))
                .role("tab")
                .label(name)
                .checked(on)
                .w(66.0)
                .h(50.0)
                .radius(9.0)
                .center()
                .gap(3.0)
                .fill(if on { t.ctl } else { Color::TRANSPARENT })
                .hover(if on { t.ctl } else { t.hover })
                .on_press_tx(move |ui: &mut Ui, tx| {
                    if ui.settings.pane != p {
                        ui.settings.focused_search = None;
                    }
                    ui.set_secret_typing(false);
                    ui.settings.pane = p;
                    tx.set_title(name);
                })
                .child(glyph(ic, 22.0, if on { t.accent } else { t.text2 }))
                .child(text(name).font(font(size::CAPTION, 400.0)).color(if on { t.text } else { t.text2 })),
        );
    }
    let body = match s.pane {
        Pane::General => general(ui, &t),
        Pane::Appearance => appearance(ui, &t),
        Pane::Voice => voice(ui, &t),
        Pane::Assistant => assistant(ui, &t),
        Pane::Memory => memory_pane(ui, &t),
        Pane::Personas => personas(ui, &t),
        Pane::Passwords => passwords(ui, &t),
        Pane::Websites => websites(ui, &t),
        Pane::Import => import(ui, &t),
        Pane::Updates => updates(ui, &t),
    };
    col()
        .key("settings")
        .w_full()
        .window_fill(&t, cx.system_reduced_transparency())
        .child(row().key("title").h(28.0).w_full().center().window_drag().child(text(s.pane.name()).font(font(size::BODY, 600.0)).color(t.text)))
        .child(bar)
        .child(el().key("bar-sep").h(0.5).w_full().fill(t.sep))
        .child(
            col()
                .key("pane")
                .w_full()
                .max_h(580.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("pane-inner")
                        .w_full()
                        .px(28.0)
                        .pt(4.0)
                        .pb(24.0)
                        .items_center()
                        .child(col().key(format!("pane-body-{}", s.pane.id())).w_full().max_w(600.0).child(body)),
                ),
        )
}

fn general(ui: &Ui, t: &Theme) -> El {
    let layout = ui.prefs.layout.as_str();
    let (bg, bar, page, line) = if t.dark { (rgb(28, 28, 30), rgb(58, 58, 60), rgb(44, 44, 46), rgb(72, 72, 74)) } else { (rgb(142, 155, 176), rgb(233, 235, 239), rgb(246, 247, 249), rgb(223, 226, 231)) };
    let pics = row()
        .key("layout")
        .w_full()
        .center()
        .gap(22.0)
        .pt(16.0)
        .pb(14.0)
        .child(choice(t, "top", tr("settings.tabs.top"), layout == "top", mini_window(bg, bar, page, line, t.accent, false), |ui, tx| ui.set_pref("layout", json!("top"), tx)))
        .child(choice(t, "side", tr("settings.tabs.side"), layout == "side", mini_window(bg, bar, page, line, t.accent, true), |ui, tx| ui.set_pref("layout", json!("side"), tx)));
    let restore = setting(
        t,
        "restore-tabs-row",
        tr("settings.tabs.restore"),
        Some(tr("settings.tabs.restore_caption")),
        switch(t, "restore-tabs-switch", tr("settings.tabs.restore"), ui.prefs.restore_tabs, |ui, tx| {
            let v = !ui.prefs.restore_tabs;
            ui.set_pref("restore_tabs", json!(v), tx);
        }),
    );
    col()
        .child(heading(t, tr("settings.tabs.heading")))
        .child(group(t, "g-tabs", vec![pics, restore]))
        .child(note(t, tr("settings.tabs.note")))
        .child(heading(t, tr("settings.language.heading")))
        .child(group(t, "g-language", vec![language_row(ui, t)]))
}

/// The interface language: Automatic (the macOS language) or one of the two Hail has. Picking one
/// changes the window, the menu bar and the Start Page at once.
fn language_row(ui: &Ui, t: &Theme) -> El {
    let options = [("auto", tr("settings.automatic")), ("en", tr("settings.language.en")), ("pt", tr("settings.language.pt"))];
    let current = options.iter().find(|(value, _)| *value == ui.prefs.language).map_or(options[0].1, |(_, name)| *name);
    let picker = popup(t, "language", current, move |ui, tx| {
        let items: Vec<(String, String)> = options.iter().map(|(value, name)| (value.to_string(), name.to_string())).collect();
        let menu = PopupMenu::picker(items, &ui.prefs.language);
        tx.popup_menu(menu, "language", |ui: &mut Ui, picked, tx| {
            if let Some(value) = picked {
                ui.set_pref("language", json!(value), tx);
                // The window's title is part of the window, not of its view.
                tx.set_title(ui.settings.pane.name());
            }
        });
    });
    setting(t, "language-row", tr("settings.language.title"), Some(tr("settings.language.caption")), picker)
}

fn appearance(ui: &Ui, t: &Theme) -> El {
    let theme = ui.prefs.theme.as_str();
    let light = mini_window(rgb(242, 242, 247), rgb(255, 255, 255), rgb(255, 255, 255), rgb(229, 229, 234), t.accent, false);
    let dark = mini_window(rgb(28, 28, 30), rgb(58, 58, 60), rgb(44, 44, 46), rgb(72, 72, 74), t.accent, false);
    let auto = row().w_full().h_full().child(el().w(60.0).h_full().clip_rounded(0.0).child(mini_window(rgb(242, 242, 247), rgb(255, 255, 255), rgb(255, 255, 255), rgb(229, 229, 234), t.accent, false).w(120.0))).child(el().w(60.0).h_full().clip_rounded(0.0).child(mini_window(rgb(28, 28, 30), rgb(58, 58, 60), rgb(44, 44, 46), rgb(72, 72, 74), t.accent, false).w(120.0).ml(-60.0)));
    let pics = row()
        .key("theme")
        .w_full()
        .center()
        .gap(22.0)
        .pt(16.0)
        .pb(14.0)
        .child(choice(t, "system", tr("settings.automatic"), theme == "system", auto, |ui, tx| ui.set_pref("theme", json!("system"), tx)))
        .child(choice(t, "light", tr("settings.theme.light"), theme == "light", light, |ui, tx| ui.set_pref("theme", json!("light"), tx)))
        .child(choice(t, "dark", tr("settings.theme.dark"), theme == "dark", dark, |ui, tx| ui.set_pref("theme", json!("dark"), tx)));
    let mut swatches = row().key("accent").gap(8.0).center_y().child(swatch(t, "multicolor", None, ui.prefs.accent == "multicolor"));
    for (name, c) in ACCENTS {
        swatches = swatches.child(swatch(t, name, Some(c.color()), ui.prefs.accent == name));
    }
    let several = ui.several_personas();
    let accent_caption = several.then(|| tr("settings.accent.personas_in_use"));
    let swatches = if several { swatches.dim(0.45) } else { swatches };
    col()
        .child(heading(t, tr("settings.theme.heading")))
        .child(group(t, "g-theme", vec![pics, setting(t, "accent-row", tr("settings.accent"), accent_caption, swatches)]))
        .child(note(t, tr("settings.theme.note")))
}

fn voice(ui: &Ui, t: &Theme) -> El {
    let modes = [
        ("always", tr("settings.mode.always"), tr("settings.mode.always_caption")),
        ("toggle", tr("settings.mode.toggle"), tr("settings.mode.toggle_caption")),
        ("push", tr("settings.mode.push"), tr("settings.mode.push_caption")),
    ];
    let rows = modes
        .into_iter()
        .map(|(v, title, caption)| {
            let on = ui.prefs.mic_mode == v;
            row()
                .key(format!("mode-{v}"))
                .role("radio")
                .label(title)
                .checked(on)
                .w_full()
                .px(12.0)
                .py(10.0)
                .gap(10.0)
                .on_press_tx(move |ui: &mut Ui, tx| ui.set_pref("mic_mode", json!(v), tx))
                .child(el().pt(1.0).child(radio(t, on)))
                .child(col().gap(2.0).child(text(title).font(font(size::BODY, 400.0)).color(t.text)).child(label(caption, size::CAPTION, t.text2)))
        })
        .collect();
    let s = &ui.settings;
    let help = s.hotkey_error.clone().unwrap_or_else(|| tr("settings.shortcut_help").into());
    let shortcut_row = row()
        .key("shortcut-row")
        .w_full()
        .min_h(40.0)
        .px(12.0)
        .py(8.0)
        .gap(14.0)
        .center_y()
        .child(col().grow(1.0).min_w(0.0).gap(2.0).child(text(tr("settings.shortcut")).font(font(size::BODY, 400.0)).color(t.text)).child(label(help, size::CAPTION, if s.hotkey_error.is_some() { t.red } else { t.text2 }).wrap()))
        .child(el().key("rec-wrap").child(
            el().key("rec")
                .role("button")
                .label(tr("settings.shortcut"))
                .w(120.0)
                .h(26.0)
                .radius(6.0)
                .center()
                .fill(t.field)
                .border(if s.recording { 1.0 } else { 0.5 }, if s.recording { t.accent } else { t.glass_edge })
                .on_press(|ui: &mut Ui| {
                    if ui.settings.recording {
                        stop_recording(ui);
                    } else {
                        ui.settings.recording = true;
                        ui.settings.hotkey_error = None;
                        ui.pause_hotkey();
                    }
                })
                .child(text(if s.recording { tr("settings.shortcut_recording").to_owned() } else { crate::hotkey_label(&ui.prefs.hotkey) }).font(font(size::BODY, 500.0)).color(if s.recording { t.accent } else { t.text })),
        ));
    let cleanup_rows = vec![
        setting(
            t,
            "silence-filter-row",
            tr("settings.voice.silence_filter"),
            Some(tr("settings.voice.silence_filter_caption")),
            switch(t, "silence-filter-switch", tr("settings.voice.silence_filter"), ui.prefs.voice_silence_filter, |ui, tx| {
                let v = !ui.prefs.voice_silence_filter;
                ui.set_pref("voice_silence_filter", json!(v), tx);
            }),
        ),
        setting(
            t,
            "filler-words-row",
            tr("settings.voice.remove_fillers"),
            Some(tr("settings.voice.remove_fillers_caption")),
            switch(t, "filler-words-switch", tr("settings.voice.remove_fillers"), ui.prefs.voice_remove_fillers, |ui, tx| {
                let v = !ui.prefs.voice_remove_fillers;
                ui.set_pref("voice_remove_fillers", json!(v), tx);
            }),
        ),
        setting(
            t,
            "ai-polish-row",
            tr("settings.voice.ai_cleanup"),
            Some(tr("settings.voice.ai_cleanup_caption")),
            switch(t, "ai-polish-switch", tr("settings.voice.ai_cleanup"), ui.prefs.voice_ai_cleanup, |ui, tx| {
                let v = !ui.prefs.voice_ai_cleanup;
                ui.set_pref("voice_ai_cleanup", json!(v), tx);
            }),
        ),
    ];
    let mut out = col()
        .child(heading(t, tr("settings.mic.heading")))
        .child(group(t, "g-mic", rows))
        .child(el().h(12.0))
        .child(group(t, "g-shortcut", vec![shortcut_row]))
        .child(heading(t, tr("settings.speech.heading")));
    if ui.prefs.voice_provider == providers::local_speech::PROVIDER.id {
        out = out.child(local_speech_section(ui, t));
    } else {
        out = out.child(group(t, "g-speech", backend_rows(ui, t, Backend::Speech)));
    }
    out.child(heading(t, tr("settings.voice.cleanup_heading")))
        .child(group(t, "g-voice-cleanup", cleanup_rows))
}

fn model_slug(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

fn pill_badge(t: &Theme, key: String, title: &str, primary: bool) -> El {
    el().key(key)
        .h(17.0)
        .px(6.0)
        .radius(4.0)
        .center()
        .fill(if primary { t.accent } else { t.ctl })
        .child(text(title).font(font(10.0, 500.0)).color(if primary { t.on_accent } else { t.text2 }))
}

/// Speech-to-text controls when the standalone Local (on-device) provider is selected:
/// provider picker, T3 Code-style local model browser (search, language filter, sort, badges,
/// Download / Use model / Test / Delete), and "Use existing" path input for `.gguf` files/folders.
fn local_speech_section(ui: &Ui, t: &Theme) -> El {
    use providers::local_speech::{self, ModelSort};

    let s = &ui.settings;
    let provider_row = provider_picker_row(ui, t, Backend::Speech);

    let lang_options = [
        ("all", tr("settings.local.lang_all")),
        ("pt", tr("settings.local.lang_pt")),
        ("en", tr("settings.local.lang_en")),
        ("es", tr("settings.local.lang_es")),
        ("fr", tr("settings.local.lang_fr")),
        ("de", tr("settings.local.lang_de")),
    ];
    let current_lang_id = if s.local_lang.is_empty() { "all" } else { s.local_lang.as_str() };
    let current_lang_label = lang_options.iter().find(|(id, _)| *id == current_lang_id).map_or(lang_options[0].1, |(_, l)| *l);
    let lang_picker = popup(t, "local-lang", current_lang_label, move |ui, tx| {
        let items: Vec<(String, String)> = lang_options.iter().map(|(id, name)| ((*id).to_owned(), (*name).to_owned())).collect();
        let selected = if ui.settings.local_lang.is_empty() { "all" } else { ui.settings.local_lang.as_str() };
        tx.popup_menu(PopupMenu::picker(items, selected), "local-lang", |ui: &mut Ui, picked, _| {
            if let Some(id) = picked {
                ui.settings.local_lang = id.to_owned();
            }
        });
    });

    let sort_options = [
        (ModelSort::Recommended.id(), tr("settings.local.sort_recommended")),
        (ModelSort::Speed.id(), tr("settings.local.sort_speed")),
        (ModelSort::Size.id(), tr("settings.local.sort_size")),
    ];
    let current_sort_label = sort_options.iter().find(|(id, _)| *id == s.local_sort.id()).map_or(sort_options[0].1, |(_, l)| *l);
    let sort_picker = popup(t, "local-sort", current_sort_label, move |ui, tx| {
        let items: Vec<(String, String)> = sort_options.iter().map(|(id, name)| ((*id).to_owned(), (*name).to_owned())).collect();
        tx.popup_menu(PopupMenu::picker(items, ui.settings.local_sort.id()), "local-sort", |ui: &mut Ui, picked, _| {
            if let Some(id) = picked {
                ui.settings.local_sort = ModelSort::from_id(id);
            }
        });
    });

    let filter_bar = row()
        .key("local-filters")
        .w_full()
        .gap(8.0)
        .pt(10.0)
        .pb(8.0)
        .center_y()
        .child(
            field(t, &s.local_search, "local-search", tr("settings.local.search"), 220.0)
                .grow(1.0)
                .min_w(140.0)
                .on_edit(|ui: &mut Ui| &mut ui.settings.local_search),
        )
        .child(lang_picker)
        .child(sort_picker);

    let models = local_speech::filter_and_sort(&s.local_search.text, current_lang_id, s.local_sort);
    let model_rows: Vec<El> = if models.is_empty() {
        vec![col().key("local-models-empty").w_full().padding(18.0).center().child(label(tr("settings.local.no_models"), size::BODY, t.text2))]
    } else {
        models
            .into_iter()
            .map(|m| {
                let slug = model_slug(m.id);
                let active = ui.prefs.voice_model == m.id;
                let installed = s.local_installed.contains(m.id);
                let downloading = s.local_downloading.get(m.id).copied();
                let testing = s.local_testing.as_deref() == Some(m.id);

                let mut title_row = row()
                    .key(format!("local-title-{slug}"))
                    .gap(6.0)
                    .center_y()
                    .child(text(m.name).font(font(size::BODY, 500.0)).color(t.text));
                if active {
                    title_row = title_row.child(pill_badge(t, format!("local-b-act-{slug}"), tr("settings.local.badge_active"), true));
                }
                if m.recommended {
                    title_row = title_row.child(pill_badge(t, format!("local-b-rec-{slug}"), tr("settings.local.badge_recommended"), false));
                }
                if m.faster_badge {
                    title_row = title_row.child(pill_badge(t, format!("local-b-fast-{slug}"), tr("settings.local.badge_faster"), false));
                }
                if m.streaming {
                    title_row = title_row.child(pill_badge(t, format!("local-b-stream-{slug}"), tr("settings.local.badge_streaming"), false));
                }

                let meta = format!("{} · {} · {}", local_speech::format_size(m.size), tr(m.speed.label_key()), tr(m.languages_summary));
                let info = col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(title_row)
                    .child(label(meta, size::CAPTION, t.text2).wrap())
                    .child(label(tr(m.note), size::CAPTION, t.text3).wrap());

                let mut actions = row().key(format!("local-act-{slug}")).gap(6.0).center_y();
                if let Some(pct) = downloading {
                    actions = actions.child(label(tr_with("settings.local.downloading", &[("pct", &pct)]), size::CAPTION, t.text2));
                } else if installed {
                    if !active {
                        let id = m.id.to_owned();
                        actions = actions.child(push_button(t, &format!("local-use-{slug}"), tr("settings.local.use_model"), true, move |ui, tx| {
                            ui.set_pref("voice_model", json!(id), tx);
                            ui.settings.local_status = None;
                        }));
                    }
                    let (id_t, name_t) = (m.id.to_owned(), m.name.to_owned());
                    actions = actions.child(
                        push_button(
                            t,
                            &format!("local-test-{slug}"),
                            if testing { tr("settings.local.testing") } else { tr("settings.local.test_model") },
                            false,
                            move |ui, _| start_local_test(ui, id_t.clone(), name_t.clone()),
                        )
                        .dim(if s.local_testing.is_some() { 0.5 } else { 1.0 }),
                    );
                    let (id_d, name_d) = (m.id.to_owned(), m.name.to_owned());
                    actions = actions.child(
                        el().key(format!("local-del-{slug}"))
                            .role("button")
                            .label(tr("settings.local.delete_model"))
                            .help(tr("settings.local.delete_model"))
                            .size(26.0, 26.0)
                            .radius(6.0)
                            .center()
                            .hover(t.hover)
                            .dim(if s.local_testing.is_some() { 0.5 } else { 1.0 })
                            .on_press(move |ui: &mut Ui| delete_local_model(ui, &id_d, &name_d))
                            .child(glyph(&icons::TRASH, 15.0, t.text2)),
                    );
                } else {
                    let (id_dl, name_dl) = (m.id.to_owned(), m.name.to_owned());
                    actions = actions.child(push_button(t, &format!("local-dl-{slug}"), tr("settings.local.download"), active, move |ui, _| {
                        start_local_download(ui, id_dl.clone(), name_dl.clone());
                    }));
                }

                row()
                    .key(format!("local-model-{slug}"))
                    .w_full()
                    .px(12.0)
                    .py(9.0)
                    .gap(12.0)
                    .center_y()
                    .child(info)
                    .child(actions)
            })
            .collect()
    };

    let custom_active = local_speech::catalog_entry(&ui.prefs.voice_model).is_none();
    let mut existing_controls = row()
        .key("local-existing-controls")
        .gap(6.0)
        .center_y()
        .child(
            field(t, &s.local_existing, "local-existing-path", tr("settings.local.existing_placeholder"), 210.0)
                .on_edit(|ui: &mut Ui| &mut ui.settings.local_existing)
                .on_submit(|ui: &mut Ui, tx| apply_existing_local_path(ui, tx)),
        )
        .child(push_button(t, "local-existing-apply", tr("settings.local.existing_apply"), false, |ui, tx| {
            apply_existing_local_path(ui, tx);
        }));
    if custom_active {
        let spec = ui.prefs.voice_model.clone();
        let testing = s.local_testing.as_deref() == Some(spec.as_str());
        existing_controls = existing_controls.child(
            push_button(
                t,
                "local-existing-test",
                if testing { tr("settings.local.testing") } else { tr("settings.local.test_model") },
                false,
                move |ui, _| start_local_test(ui, spec.clone(), spec.clone()),
            )
            .dim(if s.local_testing.is_some() { 0.5 } else { 1.0 }),
        );
    }
    let existing_row = setting(t, "local-existing-row", tr("settings.local.existing_title"), Some(tr("settings.local.existing_caption")), existing_controls);

    let mut section = col()
        .key("local-speech-section")
        .w_full()
        .child(group(t, "g-speech", vec![provider_row]))
        .child(filter_bar)
        .child(list_group(t, "g-local-models", model_rows, 230.0));
    if let Some((ok, msg)) = &s.local_status {
        section = section.child(label(msg.clone(), size::CAPTION, if *ok { t.green } else { t.red }).key("local-status").wrap().w_full().px(4.0).pt(6.0));
    }
    section.child(el().h(10.0)).child(group(t, "g-local-existing", vec![existing_row]))
}

fn start_local_download(ui: &mut Ui, id: String, name: String) {
    if ui.settings.local_downloading.contains_key(&id) {
        return;
    }
    ui.settings.local_downloading.insert(id.clone(), 0);
    ui.settings.local_status = None;
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        let mut last_pct = 0u8;
        let res = providers::local_speech::download_model_with_progress(&id, |done, total| {
            let pct = if total > 0 { ((done.saturating_mul(100)) / total).min(100) as u8 } else { 0 };
            if pct != last_pct {
                last_pct = pct;
                let id_p = id.clone();
                shared.ui(move |ui, _| {
                    ui.settings.local_downloading.insert(id_p, pct);
                });
            }
        });
        shared.ui(move |ui, _| {
            ui.settings.local_downloading.remove(&id);
            ui.settings.local_installed = providers::local_speech::installed_model_ids();
            ui.settings.local_status = Some(match res {
                Ok(_) => (true, tr_with("settings.local.status_downloaded", &[("name", &name)])),
                Err(e) => (false, e),
            });
        });
    });
}

fn start_local_test(ui: &mut Ui, spec: String, name: String) {
    if ui.settings.local_testing.is_some() {
        return;
    }
    ui.settings.local_testing = Some(spec.clone());
    ui.settings.local_status = None;
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        let res = providers::local_speech::test_model(&spec);
        shared.ui(move |ui, _| {
            ui.settings.local_testing = None;
            ui.settings.local_status = Some(match res {
                Ok(dur) => (true, tr_with("settings.local.status_tested", &[("name", &name), ("secs", &format!("{:.2}", dur.as_secs_f32()))])),
                Err(e) => (false, e),
            });
        });
    });
}

fn delete_local_model(ui: &mut Ui, id: &str, name: &str) {
    if ui.settings.local_testing.is_some() {
        return;
    }
    let res = providers::local_speech::delete_model(id);
    ui.settings.local_installed = providers::local_speech::installed_model_ids();
    ui.settings.local_status = Some(match res {
        Ok(()) => (true, tr_with("settings.local.status_deleted", &[("name", &name)])),
        Err(e) => (false, e),
    });
}

fn apply_existing_local_path(ui: &mut Ui, tx: &mut Tx) {
    let raw = ui.settings.local_existing.text.trim().to_owned();
    match providers::local_speech::resolve_existing_path(&raw) {
        Ok(resolved) => {
            let path_str = resolved.to_string_lossy().into_owned();
            ui.settings.local_existing = TextEdit::new(path_str.clone());
            ui.set_pref("voice_model", json!(path_str), tx);
            ui.settings.local_status = Some((true, tr_with("settings.local.status_existing_set", &[("path", &path_str)])));
        }
        Err(e) => {
            ui.settings.local_status = Some((false, e));
        }
    }
}

fn assistant(ui: &Ui, t: &Theme) -> El {
    let panel = ui.prefs.panel;
    let seg = |v: bool, id: &'static str, title: &'static str| {
        let on = panel == v;
        el().key(format!("seg-{id}"))
            .role("radio")
            .label(title)
            .checked(on)
            .h(20.0)
            .px(10.0)
            .radius(5.0)
            .center()
            .fill(if on { if t.dark { rgb(108, 108, 112) } else { Color::WHITE } } else { Color::TRANSPARENT })
            .shadow(if on { 0.5 } else { 0.0 }, if on { 2.0 } else { 0.0 }, Color::BLACK.alpha(if on { 0.25 } else { 0.0 }))
            .on_press_tx(move |ui: &mut Ui, tx| ui.set_pref("panel", json!(v), tx))
            .child(text(title).font(font(size::BODY, 400.0)).color(t.text))
    };
    let segmented = row().key("panel-seg").padding(2.0).radius(7.0).fill(t.ctl).child(seg(false, "floating", tr("settings.panel.floating"))).child(seg(true, "side", tr("settings.panel.side")));
    let display = vec![
        setting(t, "show-as", tr("settings.show_as"), Some(tr("settings.show_as_caption")), segmented),
        setting(t, "speak", tr("settings.speak"), None, switch(t, "speak-switch", tr("settings.speak"), ui.prefs.speak, |ui, tx| {
            let v = !ui.prefs.speak;
            ui.set_pref("speak", json!(v), tx);
        })),
        setting(
            t,
            "show-cursor",
            tr("settings.show_cursor"),
            Some(tr("settings.show_cursor_caption")),
            switch(t, "show-cursor-switch", tr("settings.show_cursor"), ui.prefs.show_cursor, |ui, tx| {
                let v = !ui.prefs.show_cursor;
                ui.set_pref("show_cursor", json!(v), tx);
            }),
        ),
    ];
    let notes = text_input(&ui.settings.notes, font(size::BODY, 400.0).lh(18.0))
        .key("notes")
        .label(tr("settings.notes.heading"))
        .w_full()
        .min_h(96.0)
        .px(12.0)
        .py(10.0)
        .radius(10.0)
        .fill(t.group)
        .border(0.5, t.glass_edge)
        .focus_ring(3.0, 0.0, t.accent.alpha(0.4))
        .color(t.text)
        .placeholder(tr("settings.notes.placeholder"), t.text3)
        .on_edit(|ui: &mut Ui| &mut ui.settings.notes)
        .on_focus_change(|ui: &mut Ui, focused, tx| {
            if !focused && ui.settings.notes.text != ui.prefs.instructions {
                let v = ui.settings.notes.text.clone();
                ui.set_pref("instructions", json!(v), tx);
            }
        });
    col()
        .child(heading(t, tr("settings.display.heading")))
        .child(group(t, "g-display", display))
        .child(heading(t, tr("settings.intelligence.heading")))
        .child(group(t, "g-intel", backend_rows(ui, t, Backend::Chat)))
        .child(heading(t, tr("settings.notes.heading")))
        .child(notes)
        .child(note(t, tr("settings.notes.note")))
}

/// Memory: what the assistant remembers, its skills and the saved conversations, to read, change
/// or delete. Your own Notes stay in the Assistant pane: you write those, it never does.
fn memory_pane(ui: &Ui, t: &Theme) -> El {
    let s = &ui.settings;
    let m = ui.shared.memory.lock().unwrap();
    let icon_button = |key: String, i: &'static Icon, help: &'static str, f: Box<dyn Fn(&mut Ui, &mut Tx)>| {
        el().key(key).role("button").label(help).help(help).size(26.0, 26.0).radius(6.0).center().hover(t.hover).on_press_tx(move |ui: &mut Ui, tx: &mut Tx| f(ui, tx)).child(glyph(i, 15.0, t.text2))
    };
    let error = s.edit_error.as_ref().map(|e| label(e.trim_start_matches("error: "), size::CAPTION, t.red).key("mem-error").wrap().w_full().px(4.0).pt(6.0));

    // What it remembers.
    let mut memories: Vec<El> = Vec::new();
    for mem in &m.memories {
        let id = mem.id;
        memories.push(if s.memory_edit == Some(id) {
            row()
                .key(format!("mem{id}"))
                .w_full()
                .px(12.0)
                .py(8.0)
                .gap(8.0)
                .center_y()
                .child(field(t, &s.memory_text, "mem-field", tr("settings.memory.memories.heading"), 380.0).grow(1.0).on_edit(|ui: &mut Ui| &mut ui.settings.memory_text).on_submit(|ui: &mut Ui, _| save_memory(ui)))
                .child(push_button(t, "mem-cancel", tr("fill.cancel"), false, |ui, _| {
                    ui.settings.memory_edit = None;
                    ui.settings.edit_error = None;
                }))
                .child(push_button(t, "mem-save", tr("settings.memory.save"), true, |ui, _| save_memory(ui)))
        } else {
            {
                let text = mem.text.clone();
                row()
                    .key(format!("mem{id}"))
                    .w_full()
                    .px(12.0)
                    .py(8.0)
                    .gap(6.0)
                    .center_y()
                    .child(label(mem.text.clone(), size::BODY, t.text).wrap().grow(1.0).min_w(0.0))
                    .child(icon_button(format!("mem-edit{id}"), &icons::COMPOSE, tr("settings.memory.edit"), Box::new(move |ui, tx| {
                        ui.settings.memory_edit = Some(id);
                        ui.settings.memory_text = TextEdit::new(text.clone());
                        ui.settings.edit_error = None;
                        tx.focus_when_shown("mem-field", true);
                    })))
                    .child(icon_button(format!("mem-del{id}"), &icons::TRASH, tr("settings.passwords.delete"), Box::new(move |ui, _| {
                        let _ = ui.shared.memory.lock().unwrap().forget(id);
                    })))
            }
        });
    }
    if memories.is_empty() {
        memories.push(col().key("mem-empty").w_full().padding(18.0).center().child(label(tr("settings.memory.memories.empty"), size::BODY, t.text2)));
    }

    // Skills, or the one being edited.
    let skills: El = match &s.skill_edit {
        Some(_) => {
            let e = &s.skill;
            let steps = text_input(&e.steps, font(size::BODY, 400.0).lh(18.0))
                .key("skill-steps")
                .label(tr("settings.memory.skill.steps"))
                .w_full()
                .min_h(90.0)
                .px(8.0)
                .py(6.0)
                .radius(6.0)
                .fill(t.field)
                .border(0.5, t.glass_edge)
                .focus_ring(3.0, 0.0, t.accent.alpha(0.4))
                .color(t.text)
                .placeholder("1. …\n2. …", t.text3)
                .on_edit(|ui: &mut Ui| &mut ui.settings.skill.steps);
            group(t, "g-skill-edit", vec![
                setting(t, "skill-name-row", tr("settings.memory.skill.name"), None, field(t, &e.name, "skill-name", tr("settings.memory.skill.name_placeholder"), 300.0).on_edit(|ui: &mut Ui| &mut ui.settings.skill.name)),
                setting(t, "skill-when-row", tr("settings.memory.skill.when"), None, field(t, &e.when, "skill-when", tr("settings.memory.skill.when_placeholder"), 300.0).on_edit(|ui: &mut Ui| &mut ui.settings.skill.when)),
                setting(t, "skill-site-row", tr("settings.memory.skill.site"), Some(tr("settings.memory.skill.site_caption")), field(t, &e.site, "skill-site", tr("settings.memory.skill.site_placeholder"), 300.0).on_edit(|ui: &mut Ui| &mut ui.settings.skill.site)),
                col().key("skill-steps-row").w_full().px(12.0).py(8.0).gap(6.0).child(text(tr("settings.memory.skill.steps")).font(font(size::BODY, 400.0)).color(t.text)).child(steps),
                row().key("skill-actions").w_full().px(12.0).py(8.0).gap(8.0).child(el().grow(1.0)).child(push_button(t, "skill-cancel", tr("fill.cancel"), false, |ui, _| {
                    ui.settings.skill_edit = None;
                    ui.settings.edit_error = None;
                })).child(push_button(t, "skill-save", tr("settings.memory.save"), true, |ui, _| save_skill(ui))),
            ])
        }
        None => {
            let mut rows: Vec<El> = Vec::new();
            for (i, sk) in m.skills.iter().enumerate() {
                let where_ = if sk.site.is_empty() { sk.when.clone() } else { format!("{} · {}", sk.when, sk.site) };
                let (n1, n2, n3, on) = (sk.name.clone(), sk.name.clone(), sk.clone(), sk.enabled);
                rows.push(
                    row()
                        .key(format!("skill{i}"))
                        .w_full()
                        .px(12.0)
                        .py(8.0)
                        .gap(8.0)
                        .center_y()
                        .child(col().grow(1.0).min_w(0.0).gap(1.0).child(text(sk.name.clone()).font(font(size::BODY, 500.0)).color(if on { t.text } else { t.text2 }).truncate()).child(label(where_, size::CAPTION, t.text2).truncate()))
                        .child(switch(t, &format!("skill-on{i}"), &sk.name, on, move |ui, _| ui.shared.memory.lock().unwrap().set_skill_enabled(&n1, !on)))
                        .child(icon_button(format!("skill-edit{i}"), &icons::COMPOSE, tr("settings.memory.edit"), Box::new(move |ui, _| {
                            ui.settings.skill_edit = Some(n3.name.clone());
                            ui.settings.skill = SkillForm {
                                name: TextEdit::new(n3.name.clone()),
                                when: TextEdit::new(n3.when.clone()),
                                site: TextEdit::new(n3.site.clone()),
                                steps: TextEdit::new(n3.steps.clone()),
                                enabled: n3.enabled,
                            };
                            ui.settings.edit_error = None;
                        })))
                        .child(icon_button(format!("skill-del{i}"), &icons::TRASH, tr("settings.passwords.delete"), Box::new(move |ui, _| ui.shared.memory.lock().unwrap().delete_skill(&n2)))),
                );
            }
            if rows.is_empty() {
                rows.push(col().key("skill-empty").w_full().padding(18.0).center().child(label(tr("settings.memory.skills.empty"), size::BODY, t.text2)));
            }
            list_group(t, "g-skills", rows, 200.0)
        }
    };

    // Conversations.
    let n = m.sessions.len();
    let count = if n == 0 {
        tr("settings.memory.conversations.none").to_owned()
    } else {
        tr_n("settings.memory.conversations.one", "settings.memory.conversations.other", n)
    };
    let clear = if n == 0 {
        row().key("conv-actions")
    } else if s.clearing {
        row().key("conv-actions").gap(8.0).child(push_button(t, "conv-cancel", tr("fill.cancel"), false, |ui, _| ui.settings.clearing = false)).child(push_button(t, "conv-clear-yes", tr("settings.memory.delete_all"), true, |ui, _| {
            ui.clear_sessions();
            ui.settings.clearing = false;
        }))
    } else {
        row().key("conv-actions").child(push_button(t, "conv-clear", tr("settings.memory.clear_all"), false, |ui, _| ui.settings.clearing = true))
    };
    let folder = m.dir().map(|d| d.join("skills"));
    drop(m);

    let mut out = col().child(heading(t, tr("settings.memory.memories.heading"))).child(list_group(t, "g-memories", memories, 170.0));
    if s.skill_edit.is_none() {
        out = out.children(error.clone());
    }
    out = out.child(note(t, tr("settings.memory.memories.note")));
    let mut skills_head = row().key("skills-head").w_full().center_y().child(heading(t, tr("settings.memory.skills.heading"))).child(el().grow(1.0));
    if let Some(dir) = folder {
        skills_head = skills_head.child(push_button(t, "skills-folder", tr("settings.memory.skills.show_in_finder"), false, move |_, _| {
            let _ = crate::memory::private_dir(&dir);
            let _ = std::process::Command::new("open").arg(&dir).spawn();
        }));
    }
    out = out.child(skills_head).child(skills);
    if s.skill_edit.is_some() {
        out = out.children(error);
    }
    out.child(note(t, tr("settings.memory.skills.note")))
        .child(heading(t, tr("settings.memory.conversations.heading")))
        .child(group(t, "g-conv", vec![setting(t, "conv-row", &count, Some(tr("settings.memory.conversations.caption")), clear)]))
        .child(note(t, tr("settings.memory.conversations.note")))
}

/// A group whose rows scroll past `max_h`.
fn list_group(t: &Theme, key: &str, rows: Vec<El>, max_h: f32) -> El {
    let n = rows.len();
    let mut g = col().key(format!("{key}-rows")).w_full();
    for (i, r) in rows.into_iter().enumerate() {
        g = g.child(r);
        if i + 1 < n {
            g = g.child(el().h(0.5).mx(12.0).fill(t.sep));
        }
    }
    col().key(key).w_full().max_h(max_h).radius(10.0).fill(t.group).border(0.5, t.glass_edge).clip_rounded(10.0).scroll(ScrollSpec::default()).child(g)
}

/// Saves the memory being edited (empty deletes it); on a refusal the field stays, with why.
fn save_memory(ui: &mut Ui) {
    let Some(id) = ui.settings.memory_edit else { return };
    let saved = ui.shared.memory.lock().unwrap().edit_memory(id, &ui.settings.memory_text.text);
    match saved {
        Ok(()) => {
            ui.settings.memory_edit = None;
            ui.settings.edit_error = None;
        }
        Err(e) => ui.settings.edit_error = Some(e),
    }
}

fn save_skill(ui: &mut Ui) {
    let Some(old) = ui.settings.skill_edit.clone() else { return };
    let f = &ui.settings.skill;
    let skill = Skill { name: f.name.text.clone(), when: f.when.text.clone(), site: f.site.text.clone(), steps: f.steps.text.clone(), enabled: f.enabled };
    let saved = ui.shared.memory.lock().unwrap().edit_skill(&old, skill);
    match saved {
        Ok(()) => {
            ui.settings.skill_edit = None;
            ui.settings.edit_error = None;
        }
        Err(e) => ui.settings.edit_error = Some(e),
    }
}

/// The provider pop-up row shared by standard backends and the standalone Local speech section.
fn provider_picker_row(ui: &Ui, t: &Theme, b: Backend) -> El {
    let i = b.index();
    let (provider_id, _) = b.current(&ui.prefs);
    let Some(provider) = providers::get(provider_id) else { return el() };
    let prefix = ["a", "v"][i];
    let pick_provider = popup(t, &format!("{prefix}-prov"), provider.name, move |ui, tx| {
        let items: Vec<(String, String)> = providers::REGISTRY.iter().filter(|p| b.models(p).is_some()).map(|p| (p.id.to_owned(), p.name.to_owned())).collect();
        let menu = PopupMenu::picker(items, b.current(&ui.prefs).0);
        tx.popup_menu(menu, format!("{prefix}-prov"), move |ui: &mut Ui, picked, tx| {
            if let Some(id) = picked {
                ui.settings.custom[b.index()] = false;
                ui.set_pref(b.provider_pref(), json!(id), tx);
                ui.settings.model_ids[b.index()] = TextEdit::new(b.current(&ui.prefs).1);
                if b == Backend::Speech && id == providers::local_speech::PROVIDER.id {
                    ui.settings.local_installed = providers::local_speech::installed_model_ids();
                    ui.settings.local_existing = TextEdit::new("");
                    ui.settings.local_status = None;
                }
            }
        });
    });
    setting(t, &format!("{prefix}-prov-row"), tr("settings.provider"), None, pick_provider)
}

/// A backend's rows, drawn from the provider registry: the provider, its model (curated list plus
/// "Other…" for any ID) and what the provider needs from the user (a key, saved or to type).
fn backend_rows(ui: &Ui, t: &Theme, b: Backend) -> Vec<El> {
    let s = &ui.settings;
    let i = b.index();
    let (provider_id, model) = b.current(&ui.prefs);
    let Some(provider) = providers::get(provider_id) else { return Vec::new() };
    let prefix = ["a", "v"][i];
    let mut rows = vec![provider_picker_row(ui, t, b)];
    let models = b.models(provider).unwrap_or(&[]);
    let known = models.iter().find(|m| m.id == model && !s.custom[i]);
    let pick_model = popup(t, &format!("{prefix}-pick"), known.map_or(tr("settings.model_other"), |m| m.name), move |ui, tx| {
        let (pid, model) = b.current(&ui.prefs);
        let models = providers::get(pid).and_then(|p| b.models(p)).unwrap_or(&[]);
        let mut items: Vec<(String, String)> = models.iter().map(|m| (m.id.to_owned(), m.name.to_owned())).collect();
        items.push((MODEL_OTHER_ID.to_owned(), tr("settings.model_other").into()));
        let is_other = ui.settings.custom[b.index()] || !models.iter().any(|m| m.id == model);
        let selected = if is_other { MODEL_OTHER_ID } else { model };
        tx.popup_menu(PopupMenu::picker(items, selected), format!("{prefix}-pick"), move |ui: &mut Ui, picked, tx| match picked {
            Some(MODEL_OTHER_ID) => {
                ui.settings.custom[b.index()] = true;
                tx.focus_when_shown(format!("{prefix}-model"), true);
            }
            Some(id) => {
                ui.settings.custom[b.index()] = false;
                ui.settings.model_ids[b.index()] = TextEdit::new(id);
                ui.set_pref(b.model_pref(), json!(id), tx);
            }
            None => {}
        });
    });
    rows.push(setting(t, &format!("{prefix}-model-row"), tr("settings.model"), Some(known.map_or(tr("settings.model_not_listed"), |m| tr(m.note))), pick_model));
    if known.is_none() {
        rows.push(setting(
            t,
            &format!("{prefix}-custom-row"),
            tr("settings.model_id"),
            Some(b.custom_help()),
            field(t, &s.model_ids[i], &format!("{prefix}-model"), tr("settings.model_id_placeholder"), 260.0)
                .on_edit(move |ui: &mut Ui| &mut ui.settings.model_ids[b.index()])
                .on_submit(move |ui: &mut Ui, tx| commit_model(ui, b, tx))
                .on_focus_change(move |ui: &mut Ui, focused, tx| {
                    if !focused {
                        commit_model(ui, b, tx);
                    }
                }),
        ));
    }
    for setting_def in provider.settings {
        let id = format!("{}.{}", provider.id, setting_def.name);
        let filled = !ui.prefs.setting(provider.id, setting_def.name).is_empty();
        let key = format!("{prefix}-cred-{}", setting_def.name);
        let control = if filled && !s.changing.contains(&id) {
            let id2 = id.clone();
            let key2 = key.clone();
            row().key(format!("{key}-saved")).gap(10.0).center_y().child(label(tr("settings.cred_saved"), size::BODY, t.text2)).child(push_button(t, &format!("{key}-change"), tr("settings.cred_change"), false, move |ui, tx| {
                ui.settings.changing.insert(id2.clone());
                tx.focus_when_shown(key2.clone(), true);
            }))
        } else {
            let empty = TextEdit::new("");
            let edit = s.creds.get(&id).unwrap_or(&empty);
            let (id_edit, id_submit, id_blur) = (id.clone(), id.clone(), id.clone());
            field(t, edit, &key, setting_def.placeholder, 260.0)
                .secure()
                .on_edit(move |ui: &mut Ui| ui.settings.creds.entry(id_edit.clone()).or_insert_with(|| TextEdit::new("")))
                .on_submit(move |ui: &mut Ui, tx| commit_cred(ui, &id_submit, tx))
                .on_focus_change(move |ui: &mut Ui, focused, tx| {
                    if !focused {
                        commit_cred(ui, &id_blur, tx);
                    }
                })
        };
        rows.push(setting(t, &format!("{key}-row"), tr(setting_def.label), Some(if filled { tr("settings.cred_stored") } else { tr(setting_def.help) }), control));
    }
    rows
}

/// Saves what's typed in Settings but not committed yet: a focused field gets no blur when the
/// window closes or loses focus.
fn commit_pending(ui: &mut Ui, tx: &mut Tx) {
    if ui.settings.notes.text != ui.prefs.instructions {
        let v = ui.settings.notes.text.clone();
        ui.set_pref("instructions", json!(v), tx);
    }
    for b in [Backend::Chat, Backend::Speech] {
        if ui.settings.custom[b.index()] {
            commit_model(ui, b, tx);
        }
    }
    let named: Vec<String> = ui.settings.persona_names.keys().cloned().collect();
    for id in named {
        commit_persona_name(ui, &id, tx);
    }
    let ids: Vec<String> = ui.settings.creds.keys().cloned().collect();
    for id in ids {
        commit_cred(ui, &id, tx);
    }
}

fn commit_model(ui: &mut Ui, b: Backend, tx: &mut Tx) {
    let v = ui.settings.model_ids[b.index()].text.trim().to_owned();
    if v != b.current(&ui.prefs).1 {
        ui.set_pref(b.model_pref(), json!(v), tx);
    }
}

/// Saves a typed provider setting ("provider.setting"); an empty field changes nothing.
fn commit_cred(ui: &mut Ui, id: &str, tx: &mut Tx) {
    let Some((provider, name)) = id.split_once('.') else { return };
    let v = ui.settings.creds.get(id).map(|e| e.text.trim().to_owned()).unwrap_or_default();
    if v.is_empty() {
        return;
    }
    ui.settings.creds.remove(id);
    ui.settings.changing.remove(id);
    ui.set_pref("provider_setting", json!({"provider": provider, "name": name, "value": v}), tx);
}

fn passwords(ui: &Ui, t: &Theme) -> El {
    let s = &ui.settings;
    let several = ui.several_personas();
    // With several personas a filter picks whose logins show. A filter on a persona deleted since
    // (or with one persona left, and no menu to change it) is no filter.
    let filter = s.login_persona.as_ref().filter(|p| several && ui.prefs.persona(p).is_some());
    // A deleted persona's logins, until they're out of the Keychain, belong to nobody.
    let all: Vec<SavedLogin> = s.logins.clone().unwrap_or_default().into_iter().filter(|l| ui.prefs.persona(&l.persona).is_some() && filter.is_none_or(|p| *p == l.persona)).collect();
    let count = if all.is_empty() { String::new() } else { format!("({})", all.len()) };
    let mut head = row().key("pw-head").w_full().pt(18.0).pb(7.0).px(4.0).gap(5.0).center_y().child(text(tr("settings.passwords.heading")).font(font(size::BODY, 600.0)).color(t.text)).child(label(count, size::BODY, t.text2));
    if several {
        let current = filter.map_or(tr("settings.passwords.all_personas").to_owned(), |p| ui.persona(p).label());
        head = head.child(el().grow(1.0)).child(popup(t, "pw-persona", &current, |ui, tx| {
            let mut items = vec![(ALL_PERSONAS_ID.to_owned(), tr("settings.passwords.all_personas").to_owned())];
            items.extend(ui.prefs.personas.iter().map(|p| (p.id.clone(), p.label())));
            let menu = PopupMenu::picker(items, ui.settings.login_persona.as_deref().unwrap_or(ALL_PERSONAS_ID));
            tx.popup_menu(menu, "pw-persona", |ui: &mut Ui, picked, _| {
                if let Some(id) = picked {
                    ui.settings.login_persona = (id != ALL_PERSONAS_ID).then(|| id.to_owned());
                }
            });
        }));
    }
    let mut out = col().child(head);
    let bare = |o: &str| o.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.").to_owned();
    let list: El = if s.logins.is_none() {
        col().key("pw-loading").w_full().padding(26.0).center().child(label(tr("settings.passwords.loading"), size::BODY, t.text2))
    } else if all.is_empty() {
        col()
            .key("pw-empty")
            .w_full()
            .padding(26.0)
            .gap(14.0)
            .center()
            .child(label(tr("settings.passwords.empty"), size::BODY, t.text2))
            .child(push_button(t, "to-import", tr("settings.passwords.import"), false, |ui, tx| {
                ui.settings.pane = Pane::Import;
                tx.set_title(Pane::Import.name());
            }))
    } else {
        out = out.child(search_field(t, s.focused_search.as_deref(), &s.search, "loginsearch", tr("settings.passwords.search"), |ui| &mut ui.settings.search).mt(2.0).mb(12.0));
        let q = s.search.text.trim().to_lowercase();
        let mut shown: Vec<SavedLogin> = all.iter().filter(|l| q.is_empty() || l.origin.to_lowercase().contains(&q) || l.username.to_lowercase().contains(&q)).cloned().collect();
        shown.sort_by_key(|l| bare(&l.origin));
        if shown.is_empty() {
            col().key("pw-nomatch").w_full().padding(26.0).center().child(label(tr("settings.passwords.no_match"), size::BODY, t.text2))
        } else {
            let rows: Vec<El> = shown
                .into_iter()
                .enumerate()
                .map(|(i, login)| {
                    let host = bare(&login.origin);
                    let letter = host.chars().next().unwrap_or('?').to_uppercase().to_string();
                    let hue = host.chars().fold(7u32, |a, c| (a * 31 + c as u32) % 360);
                    let user = if login.username.is_empty() { tr("settings.passwords.no_username").to_owned() } else { login.username.clone() };
                    let mut caption = row().w_full().min_w(0.0).gap(5.0).center_y();
                    if several {
                        let p = ui.persona(&login.persona);
                        let ink = crate::theme::persona_ink(&p.color, t.dark).color();
                        caption = caption.child(glyph(crate::ui::persona_icon(p), 11.0, ink)).child(label(format!("{user} · {}", p.label()), size::CAPTION, t.text2).truncate());
                    } else {
                        caption = caption.child(label(user, size::CAPTION, t.text2).truncate());
                    }
                    let mut r = row()
                        .key(format!("login{i}"))
                        .w_full()
                        .px(12.0)
                        .py(8.0)
                        .gap(12.0)
                        .center_y()
                        .hover_group()
                        .child(el().size(28.0, 28.0).radius(7.0).center().fill(letter_tile(hue)).child(text(letter).font(font(13.0, 600.0)).color(Color::WHITE)))
                        .child(col().grow(1.0).min_w(0.0).child(text(host).font(font(size::BODY, 500.0)).color(t.text).truncate()).child(caption));
                    if several {
                        let moving = login.clone();
                        r = r.child(
                            el().key(format!("move{i}"))
                                .role("button")
                                .label(tr("settings.passwords.move"))
                                .help(tr("settings.passwords.move"))
                                .size(26.0, 26.0)
                                .radius(6.0)
                                .center()
                                .hover(t.hover)
                                .on_press_tx(move |ui: &mut Ui, tx| move_menu(ui, moving.clone(), i, tx))
                                .child(glyph(&icons::PERSON, 15.0, t.text2)),
                        );
                    }
                    let gone = login.clone();
                    r.child(
                        el().key("del")
                            .role("button")
                            .label(tr("settings.passwords.delete"))
                            .help(tr("settings.passwords.delete"))
                            .size(26.0, 26.0)
                            .radius(6.0)
                            .center()
                            .hover(t.hover)
                            .on_press(move |ui: &mut Ui| remove_login(ui, gone.clone()))
                            .child(glyph(&icons::TRASH, 15.0, t.text2)),
                    )
                })
                .collect();
            let mut g = col().key("logins").w_full();
            let n = rows.len();
            for (i, r) in rows.into_iter().enumerate() {
                g = g.child(r);
                if i + 1 < n {
                    g = g.child(el().h(0.5).ml(52.0).mr(12.0).fill(t.sep));
                }
            }
            g
        }
    };
    let mut out = out
        .child(col().key("g-logins").w_full().max_h(320.0).radius(10.0).fill(t.group).border(0.5, t.glass_edge).clip_rounded(10.0).scroll(ScrollSpec::default()).child(list))
        .child(note(t, tr("settings.passwords.note")))
        .child(bitwarden_section(ui, t));

    // "Save new logins to": per-persona default store offered by the save-password banner.
    // Shown only for personas that have at least one ready writable store (e.g. macOS Keychain
    // or a connected Bitwarden account).
    let target_personas: Vec<&crate::persona::Persona> = match filter {
        Some(id) => ui.prefs.personas.iter().filter(|p| p.id == *id).collect(),
        None => ui.prefs.personas.iter().collect(),
    };
    let save_rows: Vec<El> = target_personas
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let current_id = vault::default_save_destination(p)?;
            let pid = p.id.clone();
            let current_name = vault::source_name(current_id);
            let key = format!("pw-saveto{i}");
            let key_menu = key.clone();
            let title = if several && filter.is_none() { p.label() } else { tr("settings.passwords.save_to").to_owned() };
            let cap = if several && filter.is_none() { None } else { Some(tr("settings.passwords.save_to_caption")) };
            let picker = popup(t, &key, current_name, move |ui, tx| {
                let items: Vec<(String, String)> = vault::save_destinations(&pid).into_iter().map(|(id, name)| (id.to_owned(), name.to_owned())).collect();
                let Some(current) = ui.prefs.persona(&pid).and_then(vault::default_save_destination) else { return };
                let menu = PopupMenu::picker(items, current);
                let pid2 = pid.clone();
                tx.popup_menu(menu, key_menu.clone(), move |ui: &mut Ui, picked, tx| {
                    if let Some(chosen) = picked.map(str::to_owned) {
                        ui.edit_personas(
                            move |list| {
                                if let Some(p) = list.iter_mut().find(|p| p.id == pid2) {
                                    p.save_to = if chosen == vault::KEYCHAIN_ID { String::new() } else { chosen.clone() };
                                }
                            },
                            tx,
                        );
                    }
                });
            });
            Some(if several && filter.is_none() {
                row()
                    .key(format!("saveto-row{i}"))
                    .w_full()
                    .min_h(40.0)
                    .px(12.0)
                    .py(8.0)
                    .gap(10.0)
                    .center_y()
                    .child(el().size(8.0, 8.0).radius(4.0).fill(crate::ui::persona_color(p)))
                    .child(label(title, size::BODY, t.text).grow(1.0))
                    .child(picker)
            } else {
                setting(t, &format!("saveto-row{i}"), &title, cap, picker)
            })
        })
        .collect();
    if !save_rows.is_empty() {
        if several && filter.is_none() {
            out = out.child(heading(t, tr("settings.passwords.save_to"))).child(group(t, "g-saveto", save_rows)).child(note(t, tr("settings.passwords.save_to_caption")));
        } else {
            out = out.child(col().pt(14.0).child(group(t, "g-saveto", save_rows)));
        }
    }

    // Sites where "Never for this site" was chosen, so the user can undo it.
    let never_entries: Vec<(String, String)> = target_personas
        .iter()
        .flat_map(|p| p.never_save.iter().map(move |o| (p.id.clone(), o.clone())))
        .collect();
    if !never_entries.is_empty() {
        let never_rows: Vec<El> = never_entries
            .into_iter()
            .enumerate()
            .map(|(i, (pid, origin))| {
                let host = bare(&origin);
                let mut left = col().grow(1.0).min_w(0.0).child(text(host).font(font(size::BODY, 500.0)).color(t.text).truncate());
                if several {
                    let p = ui.persona(&pid);
                    left = left.child(
                        row()
                            .gap(5.0)
                            .center_y()
                            .child(el().size(7.0, 7.0).radius(3.5).fill(crate::ui::persona_color(p)))
                            .child(label(p.label(), size::CAPTION, t.text2)),
                    );
                }
                row()
                    .key(format!("never{i}"))
                    .w_full()
                    .px(12.0)
                    .py(8.0)
                    .gap(12.0)
                    .center_y()
                    .child(left)
                    .child(
                        el().key(format!("never-del{i}"))
                            .role("button")
                            .label(tr("settings.websites.remove"))
                            .help(tr("settings.websites.remove"))
                            .size(26.0, 26.0)
                            .radius(6.0)
                            .center()
                            .hover(t.hover)
                            .on_press_tx(move |ui: &mut Ui, tx| {
                                let (pid, origin) = (pid.clone(), origin.clone());
                                ui.edit_personas(
                                    move |list| {
                                        if let Some(p) = list.iter_mut().find(|p| p.id == pid) {
                                            p.never_save.retain(|o| o != &origin);
                                        }
                                    },
                                    tx,
                                );
                            })
                            .child(glyph(&icons::TRASH, 15.0, t.text2)),
                    )
            })
            .collect();
        out = out.child(heading(t, tr("settings.passwords.never_heading"))).child(group(t, "g-never", never_rows));
    }
    out
}

// ── Bitwarden (Settings → Passwords) ─────────────────────────────────────────

fn bitwarden_section(ui: &Ui, t: &Theme) -> El {
    let s = &ui.settings;
    let mgr = bitwarden::manager();
    let bw_found = bitwarden::find_bw(&ui.prefs.bw_path).is_some();
    let accounts = &ui.prefs.bitwarden_accounts;

    let out = col().key("bw-section").w_full().child(heading(t, tr("bw.heading")));

    if s.bw_connecting {
        if !bw_found {
            let install_rows = vec![
                col()
                    .key("bw-install")
                    .w_full()
                    .px(12.0)
                    .py(12.0)
                    .gap(8.0)
                    .child(text(tr("bw.err.not_installed")).font(font(size::BODY, 600.0)).color(t.text))
                    .child(label(tr("bw.install.steps"), size::CAPTION, t.text2).wrap())
                    .child(
                        row()
                            .gap(8.0)
                            .pt(4.0)
                            .child(push_button(t, "bw-choose-bin", tr("bw.install.choose"), true, choose_bw_binary))
                            .child(push_button(t, "bw-recheck", tr("bw.install.recheck"), false, |ui, _| {
                                bitwarden::sync_config(&ui.prefs);
                            }))
                            .child(el().grow(1.0))
                            .child(push_button(t, "bw-cancel", tr("fill.cancel"), false, cancel_bw_connect)),
                    ),
            ];
            return out.child(group(t, "g-bw-install", install_rows));
        }
        return out.child(bitwarden_connect_form(ui, t));
    }

    if accounts.is_empty() {
        let rows = vec![setting(
            t,
            "bw-connect-row",
            tr("bw.connect.title"),
            Some(tr("bw.connect.caption")),
            push_button(t, "bw-connect", tr("bw.connect.button"), false, |ui, tx| {
                ui.settings.bw_connecting = true;
                ui.settings.bw_error = None;
                ui.settings.bw_verification = None;
                if let Some(pending) = ui.settings.bw_pending_id.take() {
                    bitwarden::manager().cleanup_pending(&pending);
                }
                if ui.settings.bw_for_persona.is_none() {
                    ui.settings.bw_for_persona = ui.settings.login_persona.clone().or_else(|| Some(ui.active_persona()));
                }
                if bitwarden::find_bw(&ui.prefs.bw_path).is_some() {
                    tx.focus_when_shown("bw-email", true);
                }
            }),
        )];
        return out.child(group(t, "g-bw-empty", rows));
    }

    // Connected Bitwarden account(s).
    let shake = ui.bw_shake_offset();
    let mut rows: Vec<El> = Vec::new();
    for (idx, acct) in accounts.iter().enumerate() {
        let lock = mgr.lock_state(&acct.id);
        let status_text = match lock {
            LockState::Unlocked => tr("bw.state.unlocked"),
            LockState::Locked => tr("bw.state.locked"),
            LockState::NeedsMasterPassword => tr("bw.err.session_expired"),
        };
        let status_color = match lock {
            LockState::Unlocked => t.green,
            LockState::Locked => t.text2,
            LockState::NeedsMasterPassword => t.orange,
        };
        let sub = if acct.server.is_empty() {
            status_text.to_owned()
        } else {
            format!("{} · {status_text}", acct.server)
        };
        let (id_unlock, id_sync, id_disc) = (acct.id.clone(), acct.id.clone(), acct.id.clone());
        let mut actions = row().gap(8.0).center_y();
        match lock {
            LockState::Unlocked => {
                actions = actions
                    .child(push_button(t, &format!("bw-sync-{idx}"), tr("bw.action.sync"), false, move |ui, _| sync_bw_account(ui, id_sync.clone())))
                    .child(push_button(t, &format!("bw-lock-{idx}"), tr("bw.action.lock"), false, |ui, tx| ui.lock_passwords(tx)));
            }
            LockState::Locked => {
                actions = actions.child(push_button(t, &format!("bw-unlock-{idx}"), tr("bw.action.unlock"), true, move |ui, _| unlock_bw_touch_id(ui, id_unlock.clone())));
            }
            LockState::NeedsMasterPassword => {
                actions = actions.child(push_button(t, &format!("bw-reauth-{idx}"), tr("bw.action.unlock"), true, move |ui, tx| {
                    ui.settings.bw_unlock_id = Some(id_unlock.clone());
                    ui.settings.bw_unlock_error = None;
                    tx.focus_when_shown("bw-unlock-pw", true);
                }));
            }
        }
        actions = actions.child(push_button(t, &format!("bw-disconnect-{idx}"), tr("bw.action.disconnect"), false, move |ui, tx| disconnect_bw_account(ui, &id_disc, tx)));
        rows.push(
            row()
                .key(format!("bw-acct-{idx}"))
                .w_full()
                .min_h(44.0)
                .px(12.0)
                .py(8.0)
                .gap(12.0)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text(acct.email.clone()).font(font(size::BODY, 500.0)).color(t.text).truncate())
                        .child(label(sub, size::CAPTION, status_color).truncate()),
                )
                .child(actions),
        );

        // Inline master password re-unlock row when session ended elsewhere.
        if lock == LockState::NeedsMasterPassword || s.bw_unlock_id.as_deref() == Some(acct.id.as_str()) {
            let aid = acct.id.clone();
            let aid_btn = acct.id.clone();
            let pw_field = field(t, &s.bw_unlock_password, "bw-unlock-pw", tr("bw.field.master_password"), 240.0)
                .secure()
                .offset(shake, 0.0)
                .on_edit(|ui: &mut Ui| &mut ui.settings.bw_unlock_password)
                .on_focus_change(|ui: &mut Ui, focused, _| ui.set_secret_typing(focused))
                .on_submit(move |ui: &mut Ui, _| submit_bw_master_unlock(ui, aid.clone()));
            let mut unlock_col = col().key(format!("bw-unlock-row-{idx}")).w_full().px(12.0).py(8.0).gap(6.0).child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(pw_field.grow(1.0))
                    .child(push_button(t, "bw-unlock-go", tr("bw.action.unlock"), true, move |ui, _| submit_bw_master_unlock(ui, aid_btn.clone())).dim(if s.bw_busy { 0.4 } else { 1.0 })),
            );
            if let Some(ref err) = s.bw_unlock_error {
                unlock_col = unlock_col.child(label(err.clone(), size::CAPTION, t.red).wrap());
            }
            rows.push(unlock_col);
        }
    }

    // Per-persona scope assignment ("Use for this persona: Entire vault, My vault only, an organization, or a collection").
    for (pidx, persona) in ui.prefs.personas.iter().enumerate() {
        let current = match &persona.bitwarden {
            None => tr("bw.scope.none").to_owned(),
            Some(b) => b.scope.label(),
        };
        let pid = persona.id.clone();
        let row_title = if ui.several_personas() {
            tr_with("bw.use_for_persona", &[("persona", &persona.label())])
        } else {
            tr("bw.use_for_this_persona").into()
        };
        let key = format!("bw-scope-{pidx}");
        let key2 = key.clone();
        let picker = popup(t, &key, &current, move |ui, tx| {
            let mut items: Vec<(String, String)> = vec![(String::new(), tr("bw.scope.none").to_owned())];
            for acct in &ui.prefs.bitwarden_accounts {
                let prefix = if ui.prefs.bitwarden_accounts.len() > 1 { format!("{} · ", acct.email) } else { String::new() };
                items.push((format!("all:{}", acct.id), format!("{prefix}{}", tr("bw.scope.all"))));
                items.push((format!("personal:{}", acct.id), format!("{prefix}{}", tr("bw.scope.personal"))));
                for org in &acct.organizations {
                    items.push((format!("org:{}:{}", acct.id, org.id), format!("{prefix}{}", tr_with("bw.scope.org", &[("name", &org.name)]))));
                }
                for col_info in &acct.collections {
                    items.push((format!("col:{}:{}", acct.id, col_info.id), format!("{prefix}{}", tr_with("bw.scope.collection", &[("name", &col_info.name)]))));
                }
            }
            let selected = ui
                .persona(&pid)
                .bitwarden
                .as_ref()
                .map(|b| match &b.scope {
                    Scope::All => format!("all:{}", b.account_id),
                    Scope::Personal => format!("personal:{}", b.account_id),
                    Scope::Organization { id, .. } => format!("org:{}:{}", b.account_id, id),
                    Scope::Collection { id, .. } => format!("col:{}:{}", b.account_id, id),
                })
                .unwrap_or_default();
            let pid2 = pid.clone();
            tx.popup_menu(PopupMenu::picker(items, &selected), key2.clone(), move |ui: &mut Ui, picked, tx| {
                let Some(choice) = picked else { return };
                let binding = parse_scope_choice(choice, &ui.prefs.bitwarden_accounts);
                ui.edit_bitwarden_config(
                    |c| {
                        if let Some(p) = c.personas.iter_mut().find(|p| p.id == pid2) {
                            p.bitwarden = binding.clone();
                        }
                    },
                    tx,
                );
            });
        });
        rows.push(setting(t, &format!("bw-scope-row-{pidx}"), &row_title, None, picker));
    }

    // Auto-lock timeout selector (default 15 minutes idle, plus sleep & screen lock).
    let timeout_options: [(u32, &'static str); 5] = [
        (5, tr("bw.timeout.5")),
        (15, tr("bw.timeout.15")),
        (30, tr("bw.timeout.30")),
        (60, tr("bw.timeout.60")),
        (0, tr("bw.timeout.never")),
    ];
    let current_timeout = timeout_options.iter().find(|(m, _)| *m == ui.prefs.lock_timeout_mins).map_or(timeout_options[1].1, |(_, l)| *l);
    let timeout_picker = popup(t, "bw-timeout", current_timeout, move |ui, tx| {
        let items: Vec<(String, String)> = timeout_options.iter().map(|(m, l)| (m.to_string(), (*l).to_owned())).collect();
        let selected = ui.prefs.lock_timeout_mins.to_string();
        tx.popup_menu(PopupMenu::picker(items, &selected), "bw-timeout", |ui: &mut Ui, picked, tx| {
            if let Some(mins) = picked.and_then(|v| v.parse::<u32>().ok()) {
                ui.set_pref("lock_timeout_mins", json!(mins), tx);
            }
        });
    });
    rows.push(setting(t, "bw-timeout-row", tr("bw.timeout.title"), Some(tr("bw.timeout.caption")), timeout_picker));

    // If `bw` disappeared since connecting, remind how to locate it.
    if !bw_found {
        rows.push(setting(
            t,
            "bw-missing-row",
            tr("bw.err.not_installed"),
            Some(tr("bw.install.steps")),
            push_button(t, "bw-choose-bin", tr("bw.install.choose"), false, choose_bw_binary),
        ));
    }

    // Allow connecting an additional Bitwarden account (each gets its own isolated appdata dir).
    rows.push(setting(
        t,
        "bw-add-another-row",
        tr("bw.connect.title"),
        Some(tr("bw.connect.caption")),
        push_button(t, "bw-connect-another", tr("bw.connect.button"), false, |ui, tx| {
            ui.settings.bw_connecting = true;
            ui.settings.bw_error = None;
            ui.settings.bw_verification = None;
            if let Some(pending) = ui.settings.bw_pending_id.take() {
                bitwarden::manager().cleanup_pending(&pending);
            }
            ui.settings.bw_email = TextEdit::new("");
            ui.settings.bw_client_id = TextEdit::new("");
            ui.settings.bw_server = TextEdit::new("");
            ui.settings.clear_bw_secrets();
            if bitwarden::find_bw(&ui.prefs.bw_path).is_some() {
                tx.focus_when_shown("bw-email", true);
            }
        }),
    ));

    out.child(group(t, "g-bw", rows)).child(note(t, tr("bw.note")))
}

fn bitwarden_connect_form(ui: &Ui, t: &Theme) -> El {
    let s = &ui.settings;
    let shake = ui.bw_shake_offset();
    let mut rows: Vec<El> = Vec::new();

    if s.bw_use_api_key {
        rows.push(setting(
            t,
            "bw-client-id-row",
            tr("bw.field.client_id"),
            None,
            field(t, &s.bw_client_id, "bw-client-id", "user.xxxxxxxx-xxxx-...", 280.0).on_edit(|ui: &mut Ui| &mut ui.settings.bw_client_id),
        ));
        rows.push(setting(
            t,
            "bw-client-secret-row",
            tr("bw.field.client_secret"),
            None,
            field(t, &s.bw_client_secret, "bw-client-secret", tr("bw.field.client_secret"), 280.0)
                .secure()
                .offset(shake, 0.0)
                .on_edit(|ui: &mut Ui| &mut ui.settings.bw_client_secret)
                .on_focus_change(|ui: &mut Ui, focused, _| ui.set_secret_typing(focused)),
        ));
    } else {
        rows.push(setting(
            t,
            "bw-email-row",
            tr("bw.field.email"),
            None,
            field(t, &s.bw_email, "bw-email", tr("bw.placeholder.email"), 280.0).on_edit(|ui: &mut Ui| &mut ui.settings.bw_email),
        ));
    }

    rows.push(setting(
        t,
        "bw-password-row",
        tr("bw.field.master_password"),
        Some(tr("bw.field.mic_paused_note")),
        field(t, &s.bw_password, "bw-password", tr("bw.field.master_password"), 280.0)
            .secure()
            .offset(shake, 0.0)
            .on_edit(|ui: &mut Ui| &mut ui.settings.bw_password)
            .on_focus_change(|ui: &mut Ui, focused, _| ui.set_secret_typing(focused))
            .on_submit(|ui: &mut Ui, _| submit_bw_connect(ui)),
    ));

    if let Some(kind) = s.bw_verification
        && !s.bw_use_api_key
    {
        if kind == BwVerification::TwoStepWithMethod {
            let method_picker = popup(t, "bw-2fa-method", s.bw_2fa_method.label(), |ui, tx| {
                let items: Vec<(String, String)> = TwoStepMethod::ALL.iter().map(|m| (m.code().to_owned(), m.label().to_owned())).collect();
                let selected = ui.settings.bw_2fa_method.code().to_owned();
                tx.popup_menu(PopupMenu::picker(items, &selected), "bw-2fa-method", |ui: &mut Ui, picked, _| {
                    if let Some(m) = picked.and_then(TwoStepMethod::from_code) {
                        ui.settings.bw_2fa_method = m;
                    }
                });
            });
            rows.push(setting(t, "bw-2fa-method-row", tr("bw.field.2fa_method"), None, method_picker));
        }
        let code_help = match kind {
            BwVerification::EmailCode => Some(tr("bw.field.email_code_help")),
            BwVerification::TwoStepCode => Some(tr("bw.err.two_step")),
            BwVerification::TwoStepWithMethod if s.bw_2fa_method == TwoStepMethod::Email => Some(tr("bw.field.email_2fa_help")),
            BwVerification::TwoStepWithMethod => None,
        };
        rows.push(setting(
            t,
            "bw-2fa-code-row",
            tr("bw.field.2fa_code"),
            code_help,
            field(t, &s.bw_2fa_code, "bw-code", "123456", 200.0)
                .offset(shake, 0.0)
                .on_edit(|ui: &mut Ui| &mut ui.settings.bw_2fa_code)
                .on_focus_change(|ui: &mut Ui, focused, _| ui.set_secret_typing(focused))
                .on_submit(|ui: &mut Ui, _| submit_bw_connect(ui)),
        ));
    }

    // "My account uses SSO, a passkey or Duo" toggle -> switches to API key fields.
    rows.push(
        row()
            .key("bw-use-apikey")
            .role("checkbox")
            .label(tr("bw.toggle.sso_apikey"))
            .checked(s.bw_use_api_key)
            .w_full()
            .min_h(36.0)
            .px(12.0)
            .gap(9.0)
            .center_y()
            .on_press(|ui: &mut Ui| {
                ui.settings.bw_use_api_key = !ui.settings.bw_use_api_key;
                if let Some(ref pending) = ui.settings.bw_pending_id {
                    bitwarden::manager().cancel_pending_login(pending);
                }
                ui.settings.bw_verification = None;
                ui.settings.bw_error = None;
            })
            .child(checkbox(t, s.bw_use_api_key))
            .child(text(tr("bw.toggle.sso_apikey")).font(font(size::BODY, 400.0)).color(t.text)),
    );

    // "Self-hosted or EU" toggle -> reveals Server URL field.
    rows.push(
        row()
            .key("bw-self-hosted")
            .role("checkbox")
            .label(tr("bw.toggle.self_hosted"))
            .checked(s.bw_self_hosted)
            .w_full()
            .min_h(36.0)
            .px(12.0)
            .gap(9.0)
            .center_y()
            .on_press(|ui: &mut Ui| {
                ui.settings.bw_self_hosted = !ui.settings.bw_self_hosted;
                ui.settings.bw_error = None;
            })
            .child(checkbox(t, s.bw_self_hosted))
            .child(text(tr("bw.toggle.self_hosted")).font(font(size::BODY, 400.0)).color(t.text)),
    );

    if s.bw_self_hosted {
        rows.push(setting(
            t,
            "bw-server-row",
            tr("bw.field.server"),
            Some(tr("bw.field.server_help")),
            field(t, &s.bw_server, "bw-server", tr("bw.placeholder.server"), 280.0).on_edit(|ui: &mut Ui| &mut ui.settings.bw_server),
        ));
    }

    let status_el = if s.bw_busy {
        label(tr("bw.connect.working"), size::CAPTION, t.text2)
    } else if let Some(ref err) = s.bw_error {
        label(err.clone(), size::CAPTION, t.red).wrap()
    } else {
        el()
    };
    rows.push(
        row()
            .key("bw-connect-actions")
            .w_full()
            .min_h(40.0)
            .px(12.0)
            .py(8.0)
            .gap(8.0)
            .center_y()
            .child(col().grow(1.0).min_w(0.0).child(status_el))
            .child(push_button(t, "bw-cancel", tr("fill.cancel"), false, cancel_bw_connect))
            .child(push_button(t, "bw-submit", tr("bw.connect.submit"), true, |ui, _| submit_bw_connect(ui)).dim(if s.bw_busy { 0.4 } else { 1.0 })),
    );

    group(t, "g-bw-connect", rows)
}

fn parse_scope_choice(choice: &str, accounts: &[bitwarden::BitwardenAccount]) -> Option<PersonaBitwarden> {
    if choice.is_empty() {
        return None;
    }
    let parts: Vec<&str> = choice.splitn(3, ':').collect();
    match parts.as_slice() {
        ["all", aid] => Some(PersonaBitwarden { account_id: (*aid).to_owned(), scope: Scope::All }),
        ["personal", aid] => Some(PersonaBitwarden { account_id: (*aid).to_owned(), scope: Scope::Personal }),
        ["org", aid, oid] => {
            let name = accounts.iter().find(|a| a.id == *aid).and_then(|a| a.organizations.iter().find(|o| o.id == *oid)).map(|o| o.name.clone()).unwrap_or_default();
            Some(PersonaBitwarden { account_id: (*aid).to_owned(), scope: Scope::Organization { id: (*oid).to_owned(), name } })
        }
        ["col", aid, cid] => {
            let col_info = accounts.iter().find(|a| a.id == *aid).and_then(|a| a.collections.iter().find(|c| c.id == *cid));
            let (name, org_id) = col_info.map(|c| (c.name.clone(), c.organization_id.clone())).unwrap_or_default();
            Some(PersonaBitwarden { account_id: (*aid).to_owned(), scope: Scope::Collection { id: (*cid).to_owned(), name, organization_id: org_id } })
        }
        _ => None,
    }
}

fn cancel_bw_connect(ui: &mut Ui, _tx: &mut Tx) {
    ui.set_secret_typing(false);
    if let Some(pending) = ui.settings.bw_pending_id.take() {
        bitwarden::manager().cleanup_pending(&pending);
    }
    ui.settings.bw_connecting = false;
    ui.settings.bw_busy = false;
    ui.settings.bw_error = None;
    ui.settings.bw_verification = None;
    ui.settings.clear_bw_secrets();
}

fn choose_bw_binary(_ui: &mut Ui, tx: &mut Tx) {
    let options = FileDialogOptions { title: tr("bw.install.choose_title").into(), ..Default::default() };
    tx.open_file(options, |ui: &mut Ui, result, tx| match result {
        Ok(Some(path)) => {
            let s = path.display().to_string();
            if bitwarden::find_bw(&s).is_some() {
                ui.settings.bw_error = None;
                ui.set_pref("bw_path", json!(s), tx);
            } else {
                ui.set_status(tr("bw.err.not_executable").into(), crate::ui::Kind::Error, tx);
            }
        }
        Ok(None) => {}
        Err(e) => {
            ui.set_status(e.to_string(), crate::ui::Kind::Error, tx);
        }
    });
}

fn submit_bw_connect(ui: &mut Ui) {
    if ui.settings.bw_busy {
        return;
    }
    let for_persona = ui.settings.bw_for_persona.clone().unwrap_or_else(|| ui.active_persona());
    let pending_id = ui.settings.bw_pending_id.get_or_insert_with(crate::persona::new_id).clone();
    let s = &mut ui.settings;
    let req = ConnectRequest {
        email: s.bw_email.text.clone(),
        master_password: s.bw_password.text.clone(),
        use_api_key: s.bw_use_api_key,
        client_id: s.bw_client_id.text.clone(),
        client_secret: s.bw_client_secret.text.clone(),
        server: if s.bw_self_hosted { s.bw_server.text.clone() } else { String::new() },
        two_step_method: (s.bw_verification == Some(BwVerification::TwoStepWithMethod)).then_some(s.bw_2fa_method),
        two_step_code: s.bw_2fa_code.text.clone(),
        existing_id: Some(pending_id),
    };
    let requested_email_2fa = s.bw_verification == Some(BwVerification::TwoStepWithMethod) && s.bw_2fa_method == TwoStepMethod::Email;
    s.bw_busy = true;
    s.bw_error = None;
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        let res = bitwarden::manager().connect(req);
        shared.ui(move |ui, tx| {
            ui.settings.bw_busy = false;
            match res {
                Ok(acct) => {
                    ui.set_secret_typing(false);
                    ui.settings.clear_bw_secrets();
                    ui.settings.bw_connecting = false;
                    ui.settings.bw_verification = None;
                    ui.settings.bw_pending_id = None;
                    ui.settings.bw_error = None;
                    let aid = acct.id.clone();
                    ui.edit_bitwarden_config(
                        move |c| {
                            if let Some(existing) = c.bitwarden_accounts.iter_mut().find(|a| a.id == acct.id) {
                                *existing = acct;
                            } else {
                                c.bitwarden_accounts.push(acct);
                            }
                            if let Some(p) = c.personas.iter_mut().find(|p| p.id == for_persona)
                                && p.bitwarden.is_none()
                            {
                                p.bitwarden = Some(PersonaBitwarden { account_id: aid, scope: Scope::All });
                            }
                        },
                        tx,
                    );
                }
                Err(BwError::DeviceVerificationRequired) => {
                    ui.settings.bw_verification = Some(BwVerification::EmailCode);
                    ui.settings.bw_error = None;
                    tx.focus_when_shown("bw-code", true);
                }
                Err(BwError::TwoStepRequired { needs_method, .. }) => {
                    ui.settings.bw_verification = Some(if needs_method {
                        BwVerification::TwoStepWithMethod
                    } else if requested_email_2fa {
                        BwVerification::EmailCode
                    } else {
                        BwVerification::TwoStepCode
                    });
                    ui.settings.bw_error = None;
                    tx.focus_when_shown("bw-code", true);
                }
                Err(err) => {
                    let shakes = err.shakes_field();
                    ui.settings.bw_error = Some(err.user_message());
                    if shakes {
                        ui.shake_bw_field(tx);
                    }
                }
            }
        });
    });
}

fn unlock_bw_touch_id(ui: &mut Ui, account_id: String) {
    if ui.settings.bw_busy {
        return;
    }
    ui.settings.bw_busy = true;
    ui.settings.bw_unlock_error = None;
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        let res = bitwarden::manager().unlock_with_touch_id(&account_id);
        shared.ui(move |ui, tx| {
            ui.settings.bw_busy = false;
            match res {
                Ok(acct) => {
                    ui.settings.bw_unlock_id = None;
                    ui.settings.bw_unlock_error = None;
                    ui.edit_bitwarden_config(
                        move |c| {
                            if let Some(existing) = c.bitwarden_accounts.iter_mut().find(|a| a.id == acct.id) {
                                *existing = acct;
                            }
                        },
                        tx,
                    );
                }
                Err(BwError::SessionExpired) => {
                    ui.settings.bw_unlock_id = Some(account_id);
                    ui.settings.bw_unlock_error = Some(tr("bw.err.session_expired").into());
                    tx.focus_when_shown("bw-unlock-pw", true);
                }
                Err(err) => {
                    ui.settings.bw_unlock_error = Some(err.user_message());
                }
            }
        });
    });
}

fn submit_bw_master_unlock(ui: &mut Ui, account_id: String) {
    if ui.settings.bw_busy {
        return;
    }
    let pw = ui.settings.bw_unlock_password.text.clone();
    ui.settings.bw_busy = true;
    ui.settings.bw_unlock_error = None;
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        let res = bitwarden::manager().unlock_with_master_password(&account_id, &pw);
        shared.ui(move |ui, tx| {
            ui.settings.bw_busy = false;
            match res {
                Ok(acct) => {
                    ui.set_secret_typing(false);
                    ui.settings.bw_unlock_password = TextEdit::new("");
                    ui.settings.bw_unlock_id = None;
                    ui.settings.bw_unlock_error = None;
                    ui.edit_bitwarden_config(
                        move |c| {
                            if let Some(existing) = c.bitwarden_accounts.iter_mut().find(|a| a.id == acct.id) {
                                *existing = acct;
                            }
                        },
                        tx,
                    );
                }
                Err(err) => {
                    let shakes = err.shakes_field();
                    ui.settings.bw_unlock_error = Some(err.user_message());
                    if shakes {
                        ui.shake_bw_field(tx);
                    }
                }
            }
        });
    });
}

fn sync_bw_account(ui: &mut Ui, account_id: String) {
    if ui.settings.bw_busy {
        return;
    }
    ui.settings.bw_busy = true;
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        let res = bitwarden::manager().sync_account(&account_id);
        shared.ui(move |ui, tx| {
            ui.settings.bw_busy = false;
            match res {
                Ok(acct) => {
                    ui.edit_bitwarden_config(
                        move |c| {
                            if let Some(existing) = c.bitwarden_accounts.iter_mut().find(|a| a.id == acct.id) {
                                *existing = acct;
                            }
                        },
                        tx,
                    );
                    ui.set_status(tr("bw.status.synced").into(), crate::ui::Kind::Done, tx);
                }
                Err(err) => {
                    ui.set_status(err.user_message(), crate::ui::Kind::Error, tx);
                }
            }
        });
    });
}

fn disconnect_bw_account(ui: &mut Ui, account_id: &str, tx: &mut Tx) {
    let id = account_id.to_owned();
    let id_bg = id.clone();
    std::thread::spawn(move || bitwarden::manager().disconnect(&id_bg));
    ui.settings.bw_unlock_id = None;
    ui.settings.bw_unlock_error = None;
    ui.edit_bitwarden_config(
        move |c| {
            c.bitwarden_accounts.retain(|a| a.id != id);
            for p in &mut c.personas {
                if p.bitwarden.as_ref().is_some_and(|b| b.account_id == id) {
                    p.bitwarden = None;
                }
            }
        },
        tx,
    );
}

/// "Move to…": the other personas a login can go to.
fn move_menu(ui: &mut Ui, login: SavedLogin, row: usize, tx: &mut Tx) {
    let items: Vec<(String, String)> = ui.prefs.personas.iter().filter(|p| p.id != login.persona).map(|p| (p.id.clone(), tr_with("settings.passwords.move_to", &[("persona", &p.label())]))).collect();
    let menu = PopupMenu::new().items(items.into_iter().map(|(id, title)| rune::PopupItem::new(id, title)));
    tx.popup_menu(menu, format!("move{row}"), move |ui: &mut Ui, picked, _| {
        if let Some(to) = picked {
            move_login(ui, login, to.to_owned());
        }
    });
}

fn move_login(ui: &mut Ui, login: SavedLogin, to: String) {
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        if let Err(e) = vault::move_login(&login.origin, &login.username, &login.persona, &to) {
            eprintln!("[vault] {e}");
        }
        crate::refresh_logins(&shared);
    });
}

fn letter_tile(hue: u32) -> Color {
    // Same hue rule as the tab icons' letter tiles.
    let h = hue as f32;
    let (s, l) = (0.45f32, 0.52f32);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let e = |v: f32| ((v + m) * 255.0).round() as u8;
    rgb(e(r), e(g), e(b))
}

fn remove_login(ui: &mut Ui, login: SavedLogin) {
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        if let Err(e) = vault::remove(&login.origin, &login.username, &login.persona) {
            eprintln!("[vault] {e}");
        }
        crate::refresh_logins(&shared);
    });
}

// ── Personas ─────────────────────────────────────────────────────────────────

fn personas(ui: &Ui, t: &Theme) -> El {
    let several = ui.several_personas();
    let rows: Vec<El> = ui
        .prefs
        .personas
        .iter()
        .enumerate()
        .map(|(n, p)| {
            let color = crate::ui::persona_color(p);
            let id = p.id.clone();
            let (id_edit, id_submit, id_blur, id_icon, id_pw, id_del) = (id.clone(), id.clone(), id.clone(), id.clone(), id.clone(), id.clone());
            let name = ui.settings.persona_names.get(&id).cloned().unwrap_or_else(|| TextEdit::new(p.label()));
            let mut swatches = row().key(format!("persona-colors{n}")).gap(6.0).center_y();
            for (c, rgba) in ACCENTS {
                let (pid, cname) = (id.clone(), c.to_owned());
                let on = p.color == c;
                let mut sw = el()
                    .key(format!("persona{n}-color-{c}"))
                    .role("radio")
                    .label(accent_name(c))
                    .help(accent_name(c))
                    .checked(on)
                    .size(14.0, 14.0)
                    .radius(7.0)
                    .center()
                    .fill(rgba.color())
                    .border(0.5, Color::BLACK.alpha(0.15))
                    .on_press_tx(move |ui: &mut Ui, tx| {
                        let (pid, cname) = (pid.clone(), cname.clone());
                        ui.edit_personas(move |list| list.iter_mut().filter(|p| p.id == pid).for_each(|p| p.color = cname.clone()), tx);
                    });
                if on {
                    sw = sw.child(el().size(5.0, 5.0).radius(2.5).fill(Color::WHITE));
                }
                swatches = swatches.child(sw);
            }
            let icon_key = format!("persona{n}-icon");
            let icon_button = el()
                .key(icon_key.clone())
                .role("button")
                .label(tr("settings.personas.icon"))
                .help(tr("settings.personas.icon"))
                .size(28.0, 28.0)
                .radius(7.0)
                .center()
                .fill(color.alpha(0.16))
                .hover(color.alpha(0.26))
                .on_press_tx(move |ui: &mut Ui, tx| {
                    let current = ui.persona(&id_icon).icon.clone();
                    let menu = PopupMenu::picker(crate::persona::ICONS.map(|i| (i, icon_name(i))), &current);
                    let pid = id_icon.clone();
                    tx.popup_menu(menu, icon_key.clone(), move |ui: &mut Ui, picked, tx| {
                        if let Some(icon) = picked.map(str::to_owned) {
                            ui.edit_personas(|list| list.iter_mut().filter(|p| p.id == pid).for_each(|p| p.icon = icon.clone()), tx);
                        }
                    });
                })
                .child(glyph(crate::ui::persona_icon(p), 16.0, color));
            let pw_btn = el()
                .key(format!("persona{n}-passwords"))
                .role("button")
                .label(tr("settings.personas.passwords"))
                .help(p.bitwarden.as_ref().map_or_else(|| tr("settings.personas.passwords").to_owned(), |b| format!("Bitwarden · {}", b.scope.label())))
                .size(26.0, 26.0)
                .radius(6.0)
                .center()
                .hover(t.hover)
                .on_press_tx(move |ui: &mut Ui, tx| {
                    ui.settings.login_persona = Some(id_pw.clone());
                    ui.settings.bw_for_persona = Some(id_pw.clone());
                    ui.settings.pane = Pane::Passwords;
                    tx.set_title(Pane::Passwords.name());
                })
                .child(glyph(&icons::KEY, 15.0, if p.bitwarden.is_some() { t.accent } else { t.text2 }));
            let delete = el()
                .key(format!("persona{n}-delete"))
                .role("button")
                .label(tr("settings.personas.delete"))
                .help(if several { tr("settings.personas.delete") } else { tr("settings.personas.last") })
                .size(26.0, 26.0)
                .radius(6.0)
                .center()
                .hover(t.hover)
                .dim(if several { 1.0 } else { 0.35 })
                .on_press_tx(move |ui: &mut Ui, tx| confirm_delete_persona(ui, &id_del, tx))
                .child(glyph(&icons::TRASH, 15.0, t.text2));
            row()
                .key(format!("persona{n}"))
                .w_full()
                .px(12.0)
                .py(8.0)
                .gap(12.0)
                .center_y()
                .child(icon_button)
                .child(
                    field(t, &name, &format!("persona{n}-name"), tr("settings.personas.name"), 170.0)
                        .on_edit(move |ui: &mut Ui| {
                            let label = ui.persona(&id_edit).label();
                            ui.settings.persona_names.entry(id_edit.clone()).or_insert_with(|| TextEdit::new(label))
                        })
                        .on_submit(move |ui: &mut Ui, tx| commit_persona_name(ui, &id_submit, tx))
                        .on_focus_change(move |ui: &mut Ui, focused, tx| {
                            if !focused {
                                commit_persona_name(ui, &id_blur, tx);
                            }
                        }),
                )
                .child(el().grow(1.0))
                .child(swatches)
                .child(pw_btn)
                .child(delete)
        })
        .collect();
    let mut out = col().child(heading(t, tr("settings.personas.heading"))).child(group(t, "g-personas", rows));
    if let Some(draft) = &ui.settings.new_persona_name {
        let draft_row = row()
            .key("persona-draft")
            .w_full()
            .px(12.0)
            .py(8.0)
            .gap(8.0)
            .center_y()
            .child(
                field(t, draft, "persona-new-name", tr("settings.personas.name"), 220.0)
                    .grow(1.0)
                    .on_edit(|ui: &mut Ui| ui.settings.new_persona_name.get_or_insert_with(|| TextEdit::new("")))
                    .on_submit(|ui: &mut Ui, tx| create_draft_persona(ui, tx)),
            )
            .child(push_button(t, "persona-cancel", tr("fill.cancel"), false, |ui, _| ui.settings.new_persona_name = None))
            .child(push_button(t, "persona-create", tr("persona.create"), true, |ui, tx| create_draft_persona(ui, tx)));
        out = out.child(el().h(10.0)).child(group(t, "g-persona-new", vec![draft_row]));
    }
    out.child(row().key("persona-actions").w_full().pt(10.0).child(el().grow(1.0)).child(push_button(t, "persona-new", tr("settings.personas.new"), false, |ui, tx| {
            ui.add_persona(tx);
        })))
        .child(note(t, tr("settings.personas.note")))
}

/// Creates the persona the user reviewed in the pre-filled draft row.
fn create_draft_persona(ui: &mut Ui, tx: &mut Tx) {
    let Some(edit) = ui.settings.new_persona_name.take() else { return };
    ui.add_persona_named(edit.text.clone(), tx);
}

/// A persona icon's name, for its menu.
fn icon_name(icon: &str) -> &'static str {
    match icon {
        "briefcase" => tr("settings.personas.icon_briefcase"),
        "home" => tr("settings.personas.icon_home"),
        "star" => tr("settings.personas.icon_star"),
        "heart" => tr("settings.personas.icon_heart"),
        "book" => tr("settings.personas.icon_book"),
        _ => tr("settings.personas.icon_person"),
    }
}

/// Saves a typed persona name; an empty one changes nothing.
fn commit_persona_name(ui: &mut Ui, id: &str, tx: &mut Tx) {
    let Some(typed) = ui.settings.persona_names.get(id).map(|e| e.text.trim().to_owned()) else { return };
    let Some(p) = ui.prefs.persona(id) else {
        ui.settings.persona_names.remove(id);
        return;
    };
    if typed.is_empty() || typed == p.label() {
        // Nothing to save: the field shows the saved name again, and an untouched "Personal"
        // keeps following the language.
        ui.settings.persona_names.remove(id);
        return;
    }
    let pid = id.to_owned();
    ui.edit_personas(move |list| list.iter_mut().filter(|p| p.id == pid).for_each(|p| p.name = typed.clone()), tx);
}

/// What deleting a persona takes with it, for its alert: its open tabs, sign-ins and saved logins.
pub fn delete_detail(ui: &Ui, id: &str) -> String {
    let tabs = ui.tabs.iter().filter(|t| t.persona == id).count();
    let logins = ui.settings.logins.as_ref().map_or(0, |l| l.iter().filter(|l| l.persona == id).count());
    tr_with("settings.personas.delete_detail", &[("tabs", &tr_n("settings.personas.tabs.one", "settings.personas.tabs.other", tabs)), ("logins", &tr_n("settings.personas.logins.one", "settings.personas.logins.other", logins))])
}

/// Deleting is destructive: a native alert lists what goes, and Delete must be chosen.
fn confirm_delete_persona(ui: &mut Ui, id: &str, tx: &mut Tx) {
    if !ui.several_personas() {
        return;
    }
    let name = ui.persona(id).label();
    let answer = rune::MessageDialog::warning(tr_with("settings.personas.delete_title", &[("persona", &name)]))
        .detail(delete_detail(ui, id))
        .button(rune::MessageButton::destructive(tr("settings.personas.delete")))
        .button(rune::MessageButton::cancel(tr("fill.cancel")))
        .show();
    if answer == Some(0) {
        ui.delete_persona(id, tx);
        ui.settings.persona_names.remove(id);
    }
}

fn websites(ui: &Ui, t: &Theme) -> El {
    let sites = &ui.settings.sites;
    let list: El = if sites.is_empty() {
        col().key("sites-empty").w_full().padding(26.0).center().child(label(tr("settings.websites.empty"), size::BODY, t.text2))
    } else {
        let mut g = col().key("sites").w_full();
        for (i, (site, summary)) in sites.iter().enumerate() {
            if i > 0 {
                g = g.child(el().h(0.5).mx(12.0).fill(t.sep));
            }
            let key = site.clone();
            g = g.child(
                row()
                    .key(format!("site{i}"))
                    .w_full()
                    .px(12.0)
                    .py(8.0)
                    .gap(12.0)
                    .center_y()
                    .child(col().grow(1.0).min_w(0.0).child(text(crate::media::display(site)).font(font(size::BODY, 500.0)).color(t.text).truncate()).child(label(summary.clone(), size::CAPTION, t.text2)))
                    .child(push_button(t, &format!("forget{i}"), tr("settings.websites.remove"), false, move |ui, _| forget_site(ui, &key))),
            );
        }
        g
    };
    col()
        .child(heading(t, tr("settings.websites.heading")))
        .child(col().key("g-sites").w_full().max_h(380.0).radius(10.0).fill(t.group).border(0.5, t.glass_edge).clip_rounded(10.0).scroll(ScrollSpec::default()).child(list))
        .child(note(t, tr("settings.websites.note")))
}

fn forget_site(ui: &mut Ui, site: &str) {
    crate::media::forget(site);
    crate::web::stop_capture(crate::media::page_of(site));
    ui.settings.sites = crate::media::sites();
}

/// Whether Hail has no personal browsing data yet: one untouched default persona and an empty
/// library. Used on first launch (and before anything is imported) so the first Chrome profile
/// defaults into Personal and each profile after it defaults to a new persona.
pub fn is_empty_hail(prefs: &Config, library: &Arc<Mutex<library::Libraries>>) -> bool {
    let one_untouched = prefs.personas.len() == 1
        && prefs.personas[0].id == crate::persona::DEFAULT_ID
        && prefs.personas[0].chrome_profile.is_none();
    if !one_untouched {
        return false;
    }
    let mut libs = library.lock().unwrap();
    let lib = libs.get(crate::persona::DEFAULT_ID);
    lib.favorites.is_empty() && lib.history.is_empty()
}

/// The default destination persona for `profiles[index]`:
/// - if this Chrome profile was already imported into a persona, update that persona;
/// - on an empty Hail, the first Chrome profile goes into Personal and each profile after it
///   defaults to a new persona;
/// - otherwise, match an existing persona with the same name, or default to a new persona.
pub fn default_import_into(profiles: &[chrome::Profile], index: usize, personas: &[crate::persona::Persona], empty_hail: bool) -> ImportInto {
    let first_id = || personas.first().map_or(crate::persona::DEFAULT_ID, |p| p.id.as_str()).to_owned();
    let Some(profile) = profiles.get(index) else {
        return ImportInto::Existing(first_id());
    };
    if let Some(p) = personas.iter().find(|p| p.chrome_profile.as_deref() == Some(profile.dir.as_str())) {
        return ImportInto::Existing(p.id.clone());
    }
    if empty_hail {
        return if index == 0 { ImportInto::Existing(first_id()) } else { ImportInto::New };
    }
    let trimmed = profile.name.trim();
    if !trimmed.is_empty() {
        if let Some(p) = personas.iter().find(|p| p.label().eq_ignore_ascii_case(trimmed)) {
            return ImportInto::Existing(p.id.clone());
        }
    }
    ImportInto::New
}

fn effective_import_into(ui: &Ui) -> ImportInto {
    match &ui.settings.import_into {
        ImportInto::Existing(id) if ui.prefs.persona(id).is_some() => ImportInto::Existing(id.clone()),
        ImportInto::New if ui.settings.profiles.get(ui.settings.profile).is_some() => ImportInto::New,
        _ => {
            let empty = is_empty_hail(&ui.prefs, &ui.shared.library);
            default_import_into(&ui.settings.profiles, ui.settings.profile, &ui.prefs.personas, empty)
        }
    }
}

fn import(ui: &Ui, t: &Theme) -> El {
    let s = &ui.settings;
    let current_profile = s.profiles.get(s.profile);
    let current = current_profile.map_or(tr("settings.import.no_chrome").to_owned(), |p| p.name.clone());
    let picker = popup(t, "profile", &current, |ui, tx| {
        let items: Vec<(String, String)> = ui.settings.profiles.iter().enumerate().map(|(i, p)| (i.to_string(), p.name.clone())).collect();
        let menu = PopupMenu::picker(items, &ui.settings.profile.to_string());
        tx.popup_menu(menu, "profile", |ui: &mut Ui, picked, _| {
            if let Some(i) = picked.and_then(|p| p.parse().ok()) {
                ui.settings.profile = i;
                let empty = is_empty_hail(&ui.prefs, &ui.shared.library);
                ui.settings.import_into = default_import_into(&ui.settings.profiles, i, &ui.prefs.personas, empty);
            }
        });
    });
    let into = effective_import_into(ui);
    let into_label = match (&into, current_profile) {
        (ImportInto::New, Some(p)) => tr_with("settings.import.new_persona", &[("name", &p.name)]),
        (ImportInto::Existing(id), _) => ui.persona(id).label(),
        _ => ui.prefs.first_persona().label(),
    };
    let into_picker = popup(t, "into", &into_label, |ui, tx| {
        let mut items: Vec<(String, String)> = Vec::new();
        if let Some(p) = ui.settings.profiles.get(ui.settings.profile) {
            items.push((IMPORT_NEW_PERSONA_ID.to_owned(), tr_with("settings.import.new_persona", &[("name", &p.name)])));
        }
        items.extend(ui.prefs.personas.iter().map(|p| (p.id.clone(), p.label())));
        let selected = match effective_import_into(ui) {
            ImportInto::New => IMPORT_NEW_PERSONA_ID.to_owned(),
            ImportInto::Existing(id) => id,
        };
        tx.popup_menu(PopupMenu::picker(items, &selected), "into", |ui: &mut Ui, picked, _| {
            if let Some(id) = picked {
                ui.settings.import_into = if id == IMPORT_NEW_PERSONA_ID { ImportInto::New } else { ImportInto::Existing(id.to_owned()) };
            }
        });
    });
    let mut rows = vec![
        setting(t, "profile-row", tr("settings.import.profile"), None, picker),
        setting(t, "into-row", tr("settings.import.into_label"), None, into_picker),
    ];
    for (i, title) in import_titles().into_iter().enumerate() {
        let on = s.import[i];
        rows.push(
            row()
                .key(format!("check-{i}"))
                .role("checkbox")
                .label(title)
                .checked(on)
                .w_full()
                .min_h(36.0)
                .px(12.0)
                .gap(9.0)
                .center_y()
                .on_press(move |ui: &mut Ui| ui.settings.import[i] = !ui.settings.import[i])
                .child(checkbox(t, on))
                .child(text(title).font(font(size::BODY, 400.0)).color(t.text)),
        );
    }
    let status = match (&s.import_status, s.importing) {
        (_, true) if s.import[2] || s.import[3] => label(tr("settings.import.waiting"), size::CAPTION, t.text2),
        (_, true) => label(tr("settings.import.importing"), size::CAPTION, t.text2),
        (Some((ok, msg)), _) => label(msg.clone(), size::CAPTION, if *ok { t.green } else { t.red }).wrap(),
        _ => el(),
    };
    let can = !s.importing && !s.profiles.is_empty() && s.import.iter().any(|x| *x);
    rows.push(
        row()
            .key("import-row")
            .w_full()
            .min_h(40.0)
            .px(12.0)
            .py(8.0)
            .gap(14.0)
            .center_y()
            .child(col().grow(1.0).min_w(0.0).child(status))
            .child(push_button(t, "impbtn", tr("pane.import"), true, start_import).dim(if can { 1.0 } else { 0.4 })),
    );
    col().child(heading(t, tr("settings.import.heading"))).child(group(t, "g-import", rows)).child(note(t, tr("settings.import.note")))
}

/// Resolves the destination persona for an import (creating it with the first unused color when
/// `New`, or recording `chrome_profile` on an existing one) and saves `config.json`. Returns
/// `None` if `Existing` names a persona that was deleted while the import was running.
fn resolve_import_persona(config: &Mutex<Config>, profile: &chrome::Profile, into: &ImportInto) -> Option<crate::persona::Persona> {
    let mut c = config.lock().unwrap();
    let persona = match into {
        ImportInto::Existing(id) => {
            let p = c.personas.iter_mut().find(|p| p.id == *id)?;
            if p.chrome_profile.is_none() {
                p.chrome_profile = Some(profile.dir.clone());
            }
            p.clone()
        }
        ImportInto::New => {
            let name = match profile.name.trim() {
                "" => profile.dir.clone(),
                n => n.to_owned(),
            };
            let mut p = crate::persona::next(&c.personas, name);
            p.chrome_profile = Some(profile.dir.clone());
            c.personas.push(p.clone());
            crate::persona::normalize(&mut c.personas);
            p
        }
    };
    if let Err(e) = c.save() {
        eprintln!("[config] couldn't save personas after import: {e}");
    }
    Some(persona)
}

/// What was read from a Chrome profile before touching Hail's own state.
struct ReadImport {
    bookmarks: Option<Vec<chrome::Bookmark>>,
    history: Option<Vec<chrome::Visit>>,
    passwords: Option<Vec<chrome::Login>>,
    cookies: Option<Vec<cookie::Cookie<'static>>>,
    failed: Vec<String>,
}

impl ReadImport {
    fn has_any(&self) -> bool {
        self.bookmarks.is_some() || self.history.is_some() || self.passwords.is_some() || self.cookies.is_some()
    }
}

/// Outcome of applying a Chrome profile import into its destination persona.
struct AppliedImport {
    persona: Option<crate::persona::Persona>,
    done: Vec<String>,
    failed: Vec<String>,
    aborted: Option<String>,
    pending_cookies: Option<Vec<cookie::Cookie<'static>>>,
}

/// Applies everything read from `profile` into the destination persona (creating it if `New` and
/// at least one item was read), keeping bookmarks, history, favicons and passwords scoped to that
/// persona. Cookies are returned to be written on the UI thread against that persona's data store.
fn apply_import(
    config: &Mutex<Config>,
    library: &Mutex<library::Libraries>,
    profile: &chrome::Profile,
    into: &ImportInto,
    read: ReadImport,
    load_favicons: impl FnOnce(&[String]) -> Result<HashMap<String, String>, String>,
    merge_passwords: impl FnOnce(Vec<chrome::Login>, &str) -> Result<(usize, usize), String>,
) -> AppliedImport {
    let mut done = Vec::new();
    let has_any = read.has_any();
    let mut failed = read.failed;
    if !has_any {
        return AppliedImport { persona: None, done, failed, aborted: None, pending_cookies: None };
    }
    let Some(persona) = resolve_import_persona(config, profile, into) else {
        return AppliedImport { persona: None, done, failed, aborted: Some(tr("import.persona_gone").into()), pending_cookies: None };
    };
    if let Some(b) = read.bookmarks {
        let n = library.lock().unwrap().get(&persona.id).import_favorites(b.into_iter().map(|b| library::Favorite { title: b.title, url: b.url }).collect());
        done.push(tr_n("import.favorites.one", "import.favorites.other", n));
    }
    if let Some(h) = read.history {
        let visits = h.into_iter().map(|v| library::Visit { url: v.url, title: v.title, visits: v.visit_count.max(1) as u32, last: v.last_visit_unix }).collect();
        let n = library.lock().unwrap().get(&persona.id).import_history(visits);
        done.push(tr_n("import.history_items.one", "import.history_items.other", n));
        // Chrome's cached icons for the sites the start page will show.
        let hosts = library.lock().unwrap().get(&persona.id).frequent_hosts(40);
        if let Ok(icons) = load_favicons(&hosts) {
            library.lock().unwrap().get(&persona.id).import_icons(icons);
        }
    }
    library.lock().unwrap().save();
    if let Some(logins) = read.passwords {
        match merge_passwords(logins, &persona.id) {
            Ok((added, updated)) => done.push(tr_n("import.passwords_n.one", "import.passwords_n.other", added + updated)),
            Err(e) => failed.push(tr_with("import.fail_passwords", &[("error", &e)])),
        }
    }
    AppliedImport { persona: Some(persona), done, failed, aborted: None, pending_cookies: read.cookies }
}

/// Imports in the background (reading Chrome's key waits on a Keychain prompt); cookies come back
/// to the UI thread because WebKit's cookie store lives there.
fn start_import(ui: &mut Ui, _tx: &mut Tx) {
    if ui.settings.importing || !ui.settings.import.iter().any(|x| *x) {
        return;
    }
    let Some(profile) = ui.settings.profiles.get(ui.settings.profile).cloned() else { return };
    let into = effective_import_into(ui);
    let [bookmarks, history, passwords, cookies] = ui.settings.import;
    ui.settings.importing = true;
    ui.settings.import_status = None;
    let shared = ui.shared.clone();
    std::thread::spawn(move || {
        let mut read = ReadImport { bookmarks: None, history: None, passwords: None, cookies: None, failed: Vec::new() };
        if bookmarks {
            match chrome::bookmarks(&profile) {
                Ok(b) => read.bookmarks = Some(b),
                Err(e) => read.failed.push(tr_with("import.fail_bookmarks", &[("error", &e)])),
            }
        }
        if history {
            match chrome::history(&profile, 5000) {
                Ok(h) => read.history = Some(h),
                Err(e) => read.failed.push(tr_with("import.fail_history", &[("error", &e)])),
            }
        }
        if passwords || cookies {
            match chrome::safe_storage_key() {
                Err(e) => read.failed.push(tr_with("import.fail_storage", &[("error", &e)])),
                Ok(key) => {
                    if passwords {
                        match chrome::passwords(&profile, &key) {
                            Ok(l) => read.passwords = Some(l),
                            Err(e) => read.failed.push(tr_with("import.fail_passwords", &[("error", &e)])),
                        }
                    }
                    if cookies {
                        match chrome::cookies(&profile, &key) {
                            Ok(c) => read.cookies = Some(c.iter().map(chrome::CookieRecord::to_cookie).collect()),
                            Err(e) => read.failed.push(tr_with("import.fail_signins", &[("error", &e)])),
                        }
                    }
                }
            }
        }
        let mut applied = apply_import(
            &shared.config,
            &shared.library,
            &profile,
            &into,
            read,
            |hosts| chrome::favicons(&profile, hosts),
            vault::merge,
        );
        let inner = Arc::clone(&shared);
        shared.ui(move |ui, _| {
            ui.prefs = inner.config();
            let persona_name = match &applied.persona {
                Some(persona) => {
                    if let Some(c) = applied.pending_cookies.take() {
                        let set = crate::web::set_cookies(&c, persona);
                        applied.done.push(tr_n("import.signins_n.one", "import.signins_n.other", set));
                    }
                    if ui.settings.profiles.get(ui.settings.profile).is_some_and(|p| p.dir == profile.dir) {
                        ui.settings.import_into = ImportInto::Existing(persona.id.clone());
                    }
                    persona.label()
                }
                None => String::new(),
            };
            let (ok, msg) = match applied.aborted {
                Some(msg) => (false, msg),
                None => (applied.failed.is_empty(), import_summary(&applied.done, &applied.failed, &persona_name)),
            };
            ui.settings.importing = false;
            ui.settings.import_status = Some((ok, msg));
            ui.refresh_favorites();
            crate::refresh_logins(&inner);
        });
    });
}

/// What an import tells the user: what came over (and into which persona), then what didn't and why.
fn import_summary(done: &[String], failed: &[String], persona: &str) -> String {
    let mut sentences = Vec::new();
    if !done.is_empty() {
        sentences.push(tr_with("import.done", &[("list", &done.join(", ")), ("persona", &persona)]));
    }
    if !failed.is_empty() {
        sentences.push(tr_with("import.failed", &[("list", &failed.join("; "))]));
    }
    if sentences.is_empty() {
        return tr("import.nothing").into();
    }
    sentences.join(" ")
}

fn updates(ui: &Ui, t: &Theme) -> El {
    let mut app = row().key("app").w_full().px(14.0).py(16.0).gap(14.0).center_y();
    if let Some(p) = &ui.settings.icon {
        app = app.child(el().size(56.0, 56.0).pixels(p));
    }
    app = app.child(col().gap(2.0).child(text("Hail").font(font(size::TITLE, 600.0)).color(t.text)).child(label(tr_with("settings.updates.version", &[("version", &crate::VERSION)]), size::SMALL, t.text2)));
    let status = if ui.update_text.is_empty() { tr("settings.updates.not_checked").to_owned() } else { ui.update_text.clone() };
    let color = match ui.update_state {
        UpdateState::Error => t.red,
        UpdateState::Ready => t.green,
        _ => t.text2,
    };
    let mut actions = row().gap(8.0).center_y().child(push_button(t, "upcheck", tr("settings.updates.check_now"), false, |ui, _| ui.check_updates(true)));
    if ui.update_state == UpdateState::Ready {
        actions = actions.child(push_button(t, "upinstall", tr("update.restart"), true, |ui, tx| ui.install_update(tx)));
    }
    let rows = vec![
        app,
        setting(t, "auto", tr("settings.updates.auto"), Some(tr("settings.updates.auto_caption")), switch(t, "auto-switch", tr("settings.updates.auto"), ui.prefs.auto_update, |ui, tx| {
            let v = !ui.prefs.auto_update;
            ui.set_pref("auto_update", json!(v), tx);
        })),
        row().key("up-row").w_full().min_h(40.0).px(12.0).py(8.0).gap(14.0).center_y().child(col().grow(1.0).min_w(0.0).child(label(status, size::CAPTION, color).wrap())).child(actions),
    ];
    col().pt(18.0).child(group(t, "g-updates", rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(pane: Pane) -> rune::Runtime<Ui> {
        let mut ui = Ui::headless();
        ui.settings.pane = pane;
        let empty = is_empty_hail(&ui.prefs, &ui.shared.library);
        ui.settings.prepare(&ui.prefs.clone(), empty);
        let mut rt = rune::Runtime::new(ui, view, (700.0, 680.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn label_of(r: &rune::Runtime<Ui>, key: &str) -> String {
        r.elements().into_iter().find(|e| e.key.as_deref() == Some(key)).unwrap_or_else(|| panic!("no {key}")).label.unwrap_or_default()
    }

    #[test]
    fn personas_are_made_named_colored_and_the_last_cant_go() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::Personas);
        assert_eq!(r.state.prefs.personas.len(), 1);
        assert!(r.find("persona0").is_some() && r.find("persona1").is_none());
        r.click("persona0-delete");
        r.frame(0.1);
        assert_eq!(r.state.prefs.personas.len(), 1, "the last persona stays");
        r.click("persona-new");
        r.frame(0.2);
        let work = r.state.prefs.personas[1].clone();
        assert_eq!((work.label().as_str(), work.color.as_str()), ("Work", "purple"));
        assert!(work.store().is_some(), "with its own data store");
        assert_eq!(r.state.shared.config().personas.len(), 2, "saved to config.json");
        r.click("persona1-color-green");
        r.frame(0.3);
        assert_eq!(r.state.prefs.personas[1].color, "green");
        r.state.settings.persona_names.insert(work.id.clone(), TextEdit::new("Acme"));
        r.update(|ui, tx| commit_pending(ui, tx));
        assert_eq!(r.state.prefs.personas[1].name, "Acme");
        r.state.settings.persona_names.insert(work.id.clone(), TextEdit::new("  "));
        r.update(|ui, tx| commit_pending(ui, tx));
        assert_eq!(r.state.prefs.personas[1].name, "Acme", "an empty name changes nothing");
        r.click("persona-new");
        r.frame(0.4);
        assert_eq!(r.state.prefs.personas[2].label(), "Work", "Work was renamed, so the name is free again");
        r.click("persona-new");
        r.frame(0.5);
        assert_eq!(r.state.prefs.personas[3].label(), "Persona 4");
    }

    #[test]
    fn an_untouched_personal_keeps_following_the_language() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::Personas);
        r.update(|ui, tx| {
            ui.set_pref("language", json!("pt"), tx);
            commit_pending(ui, tx);
        });
        assert_eq!(r.state.prefs.personas[0].name, "", "nothing was typed, so nothing is saved");
        assert_eq!(r.state.prefs.personas[0].label(), "Pessoal");
        crate::i18n::apply("en");
    }

    #[test]
    fn focusing_personals_name_without_typing_saves_nothing() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::Personas);
        r.update(|ui, tx| {
            ui.settings.persona_names.insert(crate::persona::DEFAULT_ID.into(), TextEdit::new("Personal"));
            commit_pending(ui, tx);
            ui.set_pref("language", json!("pt"), tx);
            commit_pending(ui, tx);
        });
        assert_eq!(r.state.prefs.personas[0].name, "");
        crate::i18n::apply("en");
    }

    #[test]
    fn a_deleted_personas_logins_leave_the_list_at_once() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.settings.pane = Pane::Passwords;
        ui.settings.logins = Some(vec![SavedLogin { origin: "https://mail.google.com".into(), username: "gone@acme.com".into(), persona: "0123456789abcdef4123456789abcdef".into() }]);
        let mut r = rune::Runtime::new(ui, view, (700.0, 640.0), rune::Env::new(true, 1.0));
        r.frame(0.0);
        assert!(r.find("login0").is_none() && r.find("pw-empty").is_some());
    }

    #[test]
    fn passwords_pane_shows_save_to_and_removes_never_saved_sites() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.settings.pane = Pane::Passwords;
        ui.settings.logins = Some(Vec::new());
        ui.prefs.personas[0].never_save.push("https://github.com".into());
        *ui.shared.config.lock().unwrap() = ui.prefs.clone();
        let mut r = rune::Runtime::new(ui, view, (700.0, 640.0), rune::Env::new(true, 1.0));
        r.frame(0.0);
        assert_eq!(r.find("pw-saveto0").is_some(), !vault::save_destinations(&r.state.prefs.personas[0].id).is_empty(), "Save new logins to picker shows iff a writable store is ready");
        assert!(r.find("never0").is_some(), "Never saved site shows");
        r.click("never-del0");
        r.frame(0.1);
        assert!(r.find("never0").is_none(), "removing it clears the Never saved section");
        assert!(r.state.prefs.personas[0].never_save.is_empty());
    }

    #[test]
    fn a_filter_on_a_deleted_persona_shows_every_login() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.settings.pane = Pane::Passwords;
        ui.settings.logins = Some(vec![SavedLogin { origin: "https://mail.google.com".into(), username: "you@gmail.com".into(), persona: crate::persona::DEFAULT_ID.into() }]);
        ui.settings.login_persona = Some("0123456789abcdef4123456789abcdef".into());
        let mut r = rune::Runtime::new(ui, view, (700.0, 640.0), rune::Env::new(true, 1.0));
        r.frame(0.0);
        assert!(r.find("login0").is_some() && r.find("pw-empty").is_none(), "one persona left, no menu to change the filter: it doesn't apply");
    }

    #[test]
    fn deleting_a_persona_says_what_goes() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        crate::ui::demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();
        ui.settings.logins = Some(vec![
            SavedLogin { origin: "https://mail.google.com".into(), username: "ana@acme.com".into(), persona: work.clone() },
            SavedLogin { origin: "https://mail.google.com".into(), username: "you@gmail.com".into(), persona: crate::persona::DEFAULT_ID.into() },
        ]);
        assert_eq!(delete_detail(&ui, &work), "Its 2 open tabs, its sign-ins and website data, its history and favorites, and 1 saved password go with it. This can't be undone.");
    }

    #[test]
    fn passwords_show_each_logins_persona_and_filter_by_one() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        crate::ui::demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();
        ui.settings.pane = Pane::Passwords;
        let empty = is_empty_hail(&ui.prefs, &ui.shared.library);
        ui.settings.prepare(&ui.prefs.clone(), empty);
        ui.settings.logins = Some(vec![
            SavedLogin { origin: "https://mail.google.com".into(), username: "ana@acme.com".into(), persona: work.clone() },
            SavedLogin { origin: "https://mail.google.com".into(), username: "you@gmail.com".into(), persona: crate::persona::DEFAULT_ID.into() },
        ]);
        let mut r = rune::Runtime::new(ui, view, (700.0, 640.0), rune::Env::new(true, 1.0));
        r.frame(0.0);
        let texts = |r: &rune::Runtime<Ui>| r.elements().iter().filter_map(|e| e.text.clone()).collect::<Vec<_>>();
        assert!(texts(&r).iter().any(|t| t == "ana@acme.com · Work") && texts(&r).iter().any(|t| t == "you@gmail.com · Personal"), "{:?}", texts(&r));
        assert!(r.find("move0").is_some() && r.find("pw-persona").is_some());
        r.update(|ui, _| ui.settings.login_persona = Some(work));
        // The row that goes fades out first.
        r.frame(0.1);
        r.frame(2.0);
        assert!(texts(&r).iter().any(|t| t == "ana@acme.com · Work") && !texts(&r).iter().any(|t| t.starts_with("you@gmail.com")), "{:?} {:?}", texts(&r), r.state.settings.login_persona);

        let r = rt(Pane::Passwords);
        assert!(r.find("pw-persona").is_none(), "with one persona the pane is as it was");
    }

    #[test]
    fn passwords_search_filters_and_clears_from_button_and_escape() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.settings.pane = Pane::Passwords;
        ui.settings.prepare(&ui.prefs.clone(), false);
        ui.settings.logins = Some(vec![
            SavedLogin { origin: "https://github.com".into(), username: "octocat".into(), persona: crate::persona::DEFAULT_ID.into() },
            SavedLogin { origin: "https://mail.google.com".into(), username: "you@gmail.com".into(), persona: crate::persona::DEFAULT_ID.into() },
            SavedLogin { origin: "https://news.ycombinator.com".into(), username: "pg".into(), persona: crate::persona::DEFAULT_ID.into() },
        ]);
        let mut r = rune::Runtime::new(ui, view, (700.0, 640.0), rune::Env::new(true, 1.0));
        r.frame(0.0);
        let texts = |r: &rune::Runtime<Ui>| r.elements().iter().filter_map(|e| e.text.clone()).collect::<Vec<_>>();
        let type_str = |r: &mut rune::Runtime<Ui>, s: &str| {
            for ch in s.chars() {
                r.key(KeyEvent { key: rune::Key::Text(ch.to_string()), mods: Default::default() });
            }
        };

        assert!(r.find("loginsearch-box").is_some());
        assert!(r.find("loginsearch-icon").is_some());
        assert!(r.find("loginsearch").is_some());
        assert!(r.find("loginsearch-clear").is_none(), "clear button hides while query is empty");

        // Clicking the leading magnifying glass focuses the search field.
        r.click("loginsearch-icon");
        r.frame(0.1);
        assert_eq!(r.state.settings.focused_search.as_deref(), Some("loginsearch"));

        // Typing filters the list and reveals the clear button.
        type_str(&mut r, "github");
        r.frame(0.2);
        r.frame(2.0);
        assert_eq!(r.state.settings.search.text, "github");
        assert!(r.find("loginsearch-clear").is_some(), "clear button appears when non-empty");
        assert_eq!(label_of(&r, "loginsearch-clear"), "Clear search");
        assert!(texts(&r).iter().any(|t| t == "github.com") && !texts(&r).iter().any(|t| t == "mail.google.com"), "{:?}", texts(&r));

        // Clicking clear resets the query, restores all rows, and keeps focus in the input.
        r.click("loginsearch-clear");
        r.frame(0.3);
        r.frame(2.0);
        assert!(r.state.settings.search.text.is_empty());
        assert!(r.find("loginsearch-clear").is_none());
        assert_eq!(r.state.settings.focused_search.as_deref(), Some("loginsearch"));
        assert!(r.find("login0").is_some() && r.find("login1").is_some() && r.find("login2").is_some());

        // Focus stayed on the search field, so typing immediately searches again.
        type_str(&mut r, "zzz");
        r.frame(0.4);
        r.frame(2.0);
        assert_eq!(r.state.settings.search.text, "zzz");
        assert!(r.find("pw-nomatch").is_some());
        assert!(r.find("loginsearch-clear").is_some());

        // Portuguese translation applies to the clear button label.
        crate::i18n::apply("pt");
        r.invalidate();
        r.frame(0.5);
        assert_eq!(label_of(&r, "loginsearch-clear"), "Limpar busca");
        crate::i18n::apply("en");

        // Escape clears the query and keeps focus so typing immediately searches again.
        r.key(KeyEvent { key: rune::Key::Escape, mods: Default::default() });
        r.frame(0.6);
        r.frame(2.0);
        assert!(r.state.settings.search.text.is_empty());
        assert!(r.find("pw-nomatch").is_none());
        assert!(r.find("loginsearch-clear").is_none());
        assert!(r.find("login0").is_some() && r.find("login2").is_some());
        assert_eq!(r.state.settings.focused_search.as_deref(), Some("loginsearch"));

        type_str(&mut r, "pg");
        r.frame(0.65);
        r.frame(2.0);
        assert_eq!(r.state.settings.search.text, "pg");
        assert!(texts(&r).iter().any(|t| t == "news.ycombinator.com") && !texts(&r).iter().any(|t| t == "github.com"));

        // Clear again with Escape, then a second Escape on an empty query blurs the input.
        r.key(KeyEvent { key: rune::Key::Escape, mods: Default::default() });
        r.frame(0.7);
        assert!(r.state.settings.search.text.is_empty());
        assert_eq!(r.state.settings.focused_search.as_deref(), Some("loginsearch"));

        r.key(KeyEvent { key: rune::Key::Escape, mods: Default::default() });
        r.frame(0.75);
        assert!(r.state.settings.search.text.is_empty());
        assert_eq!(r.state.settings.focused_search, None);

        // Switching to another pane clears the focused search state.
        r.click("loginsearch-icon");
        r.frame(0.8);
        assert_eq!(r.state.settings.focused_search.as_deref(), Some("loginsearch"));
        r.click("pane-general");
        r.frame(0.85);
        assert_eq!(r.state.settings.focused_search, None);
    }

    #[test]
    fn appearance_says_personas_colors_are_in_use_only_with_several_personas() {
        crate::i18n::apply("en");
        let texts = |r: &rune::Runtime<Ui>| r.elements().iter().filter_map(|e| e.text.clone()).collect::<Vec<_>>();
        let single = rt(Pane::Appearance);
        assert!(!texts(&single).iter().any(|t| t.contains("personas' colors")), "one persona keeps the row clean");

        let mut ui = Ui::headless();
        crate::ui::demo_personas(&mut ui);
        ui.settings.pane = Pane::Appearance;
        ui.settings.prepare(&ui.prefs.clone(), false);
        let mut multi = rune::Runtime::new(ui, view, (700.0, 640.0), rune::Env::new(true, 1.0));
        multi.frame(0.0);
        assert!(texts(&multi).iter().any(|t| t == "Your personas' colors are in use. Change them in Personas."), "{:?}", texts(&multi));
    }

    #[test]
    fn the_language_menu_in_general_changes_every_pane_name_at_once() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::General);
        assert_eq!((label_of(&r, "pane-general").as_str(), label_of(&r, "pane-updates").as_str()), ("General", "Updates"));
        assert_eq!(label_of(&r, "language"), "Automatic", "a new install follows macOS");
        r.click("language");
        r.frame(0.1);
        assert!(r.popup_menu().is_some(), "the language menu opens");
        r.resolve_popup(Some("pt")).unwrap();
        r.frame(0.2);
        assert_eq!(r.state.prefs.language, "pt");
        assert_eq!((label_of(&r, "pane-general").as_str(), label_of(&r, "pane-updates").as_str(), label_of(&r, "language").as_str()), ("Geral", "Atualizações", "Português (Brasil)"));
        assert_eq!(Pane::Voice.name(), "Voz");
        crate::i18n::apply("en");
    }

    #[test]
    fn general_toggles_restore_tabs_setting() {
        let mut r = rt(Pane::General);
        assert!(r.state.prefs.restore_tabs, "remembering open tabs starts enabled");
        assert!(r.find("restore-tabs-switch").is_some());
        r.click("restore-tabs-switch");
        r.frame(0.1);
        assert!(!r.state.prefs.restore_tabs);
        assert!(!r.state.shared.config().restore_tabs);
        r.click("restore-tabs-switch");
        r.frame(0.2);
        assert!(r.state.prefs.restore_tabs);
        assert!(r.state.shared.config().restore_tabs);
    }

    #[test]
    fn every_pane_is_drawn_in_portuguese_without_a_word_of_english_left_in_its_labels() {
        crate::i18n::apply("pt");
        for pane in PANES.map(|(p, _)| p) {
            let r = rt(pane);
            let strings: Vec<String> = r.elements().into_iter().flat_map(|e| e.label.into_iter().chain(e.text)).collect();
            for english in [
                "Settings", "Save", "Show", "Show in Finder", "Speak", "Search", "Delete", "Delete All", "Clear All…",
                "Cancel", "Edit", "Change…", "Check Now", "Import from", "Provider", "Model ID", "Notes for the assistant",
                "Keyboard shortcut", "Microphone", "Accent color", "What it remembers", "Skills", "Conversations",
                "No saved conversations", "Use it for", "Steps", "Empty for any site.",
            ] {
                assert!(!strings.iter().any(|s| s == english), "{pane:?} still says {english:?}: {strings:?}");
            }
        }
        crate::i18n::apply("en");
    }

    #[test]
    fn memory_pane_is_drawn_in_portuguese_across_all_states() {
        let strings = |r: &rune::Runtime<Ui>| -> Vec<String> {
            r.elements().into_iter().flat_map(|e| e.label.into_iter().chain(e.text)).collect()
        };
        let assert_no_english = |all: &[String], state: &str| {
            for english in [
                "What it remembers", "Skills", "Show in Finder", "Use it for", "Empty for any site.", "Steps",
                "Cancel", "Save", "Edit", "Delete", "Conversations", "No saved conversations", "Clear All…", "Delete All",
            ] {
                assert!(!all.iter().any(|s| s == english), "Memory pane ({state}) still says {english:?}: {all:?}");
            }
            for english in [
                "Nothing yet.", "No skills yet.", "saved conversation", "not saved, it looks like",
                "Everything stays in files on this Mac",
            ] {
                assert!(!all.iter().any(|s| s.contains(english)), "Memory pane ({state}) still has {english:?}: {all:?}");
            }
        };

        crate::i18n::apply("pt");
        // Empty state.
        let r = rt(Pane::Memory);
        let all = strings(&r);
        for want in ["O que ele lembra", "Habilidades", "Conversas", "Nenhuma conversa salva"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        assert!(all.iter().any(|s| s.contains("lembre que")), "{all:?}");
        assert!(all.iter().any(|s| s.contains("salve isso como uma habilidade")), "{all:?}");
        assert_no_english(&all, "empty");

        // Populated state + conversation counts + clear confirmation.
        let mut r = memory_rt();
        r.update(|ui, _| ui.add_log(crate::ui::Role::User, "abrir hacker news".into(), false));
        r.frame(0.2);
        let all = strings(&r);
        for want in ["1 conversa salva", "Limpar Tudo…", "Editar", "Excluir"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        assert_no_english(&all, "populated-1");

        r.update(|ui, _| {
            ui.new_conversation();
            ui.add_log(crate::ui::Role::User, "resumir página".into(), false);
        });
        r.frame(0.3);
        let all = strings(&r);
        assert!(all.iter().any(|s| s == "2 conversas salvas"), "{all:?}");
        assert_no_english(&all, "populated-2");

        r.click("conv-clear");
        r.frame(0.4);
        let all = strings(&r);
        for want in ["Cancelar", "Excluir Tudo"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        assert_no_english(&all, "clearing");

        // Memory edit + secret refusal error.
        r.click("mem-edit1");
        r.frame(0.5);
        r.state.settings.memory_text = TextEdit::new("my PIN is 4921");
        r.click("mem-save");
        r.frame(0.6);
        let all = strings(&r);
        for want in ["Cancelar", "Salvar"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        assert!(all.iter().any(|s| s.contains("não salvo") && s.contains("um código de uso único")), "{all:?}");
        assert_no_english(&all, "memory-edit");

        // Skill editor.
        r.click("mem-cancel");
        r.frame(0.7);
        r.click("skill-edit0");
        r.frame(0.8);
        let all = strings(&r);
        for want in ["Nome", "Usar para", "Site", "Vazio para qualquer site.", "Passos", "Cancelar", "Salvar"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        assert_no_english(&all, "skill-edit");

        crate::i18n::apply("en");
    }

    #[test]
    fn an_import_says_what_came_over_and_what_did_not_in_each_language() {
        use crate::i18n::apply;
        apply("en");
        let (done, failed) = (vec![tr_n("import.favorites.one", "import.favorites.other", 1), tr_n("import.history_items.one", "import.history_items.other", 1200)], vec![tr_with("import.fail_passwords", &[("error", &"denied")])]);
        assert_eq!(import_summary(&done, &[], "Work"), "Imported 1 favorite, 1,200 history items into Work.");
        assert_eq!(import_summary(&[], &[], "Work"), "Nothing to import.");
        assert_eq!(import_summary(&done, &failed, "Work"), "Imported 1 favorite, 1,200 history items into Work. Couldn't import passwords (denied).");
        apply("pt");
        let (done, failed) = (vec![tr_n("import.favorites.one", "import.favorites.other", 1), tr_n("import.history_items.one", "import.history_items.other", 1200)], vec![tr_with("import.fail_passwords", &[("error", &"denied")])]);
        assert_eq!(import_summary(&done, &failed, "Trabalho"), "Importado para Trabalho: 1 favorito, 1.200 itens do histórico. Não foi possível importar: senhas (denied).");
    }

    #[test]
    fn websites_lists_each_answer_and_remove_asks_again() {
        let mut store = crate::media::Store::new();
        crate::media::remember(&mut store, "https://meet.google.com", &[crate::media::Device::Camera, crate::media::Device::Microphone], true);
        crate::media::remember(&mut store, "https://zoom.us in https://evil.example", &[crate::media::Device::Microphone], false);
        crate::media::save(&store);
        let mut r = rt(Pane::Websites);
        let labels: Vec<String> = r.elements().iter().filter_map(|e| e.text.clone()).collect();
        for want in ["meet.google.com", "Camera: Allowed · Microphone: Allowed", "zoom.us (on evil.example)", "Microphone: Not allowed"] {
            assert!(labels.iter().any(|l| l == want), "{want} in {labels:?}");
        }
        r.click("forget0");
        r.frame(0.1);
        assert!(!crate::media::load().contains_key("https://meet.google.com"), "removed, so Meet is asked again");
        assert_eq!(r.state.settings.sites.len(), 1);
        crate::media::forget("https://zoom.us in https://evil.example");
        assert!(rt(Pane::Websites).find("sites-empty").is_some());
    }

    #[test]
    fn typed_notes_are_saved_when_settings_loses_focus_without_a_blur() {
        let mut r = rt(Pane::Assistant);
        r.state.settings.notes = TextEdit::new("On the stock form, next means Save & next.");
        r.update(|ui, tx| commit_pending(ui, tx));
        assert_eq!(r.state.prefs.instructions, "On the stock form, next means Save & next.");
    }

    #[test]
    fn the_model_menu_picks_a_listed_model_or_takes_any_id() {
        let mut r = rt(Pane::Assistant);
        r.click("a-pick");
        r.frame(0.1);
        assert!(r.popup_menu().is_some(), "the model menu opens");
        r.resolve_popup(Some("anthropic/claude-haiku-5.5")).unwrap();
        r.frame(0.2);
        assert_eq!(r.state.prefs.model, "anthropic/claude-haiku-5.5");
        assert!(r.find("a-model").is_none(), "a listed model needs no ID field");

        r.click("a-pick");
        r.frame(0.3);
        r.resolve_popup(Some(MODEL_OTHER_ID)).unwrap();
        r.frame(0.4);
        assert!(r.find("a-model").is_some(), "Other… shows the model ID field");
    }

    #[test]
    fn both_panes_show_their_provider_and_the_providers_key() {
        let r = rt(Pane::Assistant);
        assert!(r.find("a-prov").is_some() && r.find("a-cred-key").is_some());
        let r = rt(Pane::Voice);
        assert!(r.find("v-prov").is_some() && r.find("v-pick").is_some() && r.find("v-cred-key").is_some());
    }

    #[test]
    fn a_typed_key_is_saved_under_its_provider_and_the_field_empties() {
        let mut r = rt(Pane::Assistant);
        r.update(|ui, tx| {
            ui.settings.creds.insert("openrouter.key".into(), TextEdit::new(" sk-or-test "));
            commit_cred(ui, "openrouter.key", tx);
        });
        r.frame(0.1);
        assert_eq!(r.state.prefs.setting("openrouter", "key"), "sk-or-test");
        assert!(r.state.settings.creds.is_empty());
        assert!(r.find("a-cred-key-change").is_some(), "the saved key shows as Saved with Change…");
    }

    fn memory_rt() -> rune::Runtime<Ui> {
        let mut r = rt(Pane::Memory);
        r.update(|ui, _| {
            let mut m = ui.shared.memory.lock().unwrap();
            m.remember("I prefer results in Portuguese").unwrap();
            m.remember("my work email is me@example.com").unwrap();
            m.propose_save(Skill { name: "register comic".into(), when: "adding a comic".into(), site: "stock.example.com".into(), steps: "1. Fill it.".into(), enabled: true }).unwrap();
            m.answer(true);
        });
        r.frame(0.1);
        r
    }

    #[test]
    fn memory_shows_every_memory_to_edit_or_delete_and_refuses_a_secret() {
        let mut r = memory_rt();
        assert!(r.find("mem1").is_some() && r.find("mem2").is_some());
        r.click("mem-del2");
        r.frame(0.2);
        assert_eq!(r.state.shared.memory.lock().unwrap().memories.len(), 1);
        r.click("mem-edit1");
        r.frame(0.3);
        r.state.settings.memory_text = TextEdit::new("my PIN is 4921");
        r.click("mem-save");
        r.frame(0.4);
        assert!(r.find("mem-error").is_some(), "says why");
        assert_eq!(r.state.shared.memory.lock().unwrap().memories[0].text, "I prefer results in Portuguese");
        r.state.settings.memory_text = TextEdit::new("I prefer results in English");
        r.click("mem-save");
        r.frame(0.5);
        assert_eq!(r.state.shared.memory.lock().unwrap().memories[0].text, "I prefer results in English");
        assert!(r.find("mem-field").is_none() && r.find("mem-error").is_none());
    }

    #[test]
    fn memory_lists_skills_to_turn_off_edit_or_delete() {
        let mut r = memory_rt();
        r.click("skill-on0");
        r.frame(0.2);
        assert!(!r.state.shared.memory.lock().unwrap().skills[0].enabled);
        r.click("skill-edit0");
        r.frame(0.3);
        assert!(r.find("skill-steps").is_some());
        r.state.settings.skill.steps = TextEdit::new("1. Fill it.
2. Click Save & next.");
        r.click("skill-save");
        r.frame(0.4);
        let skills = r.state.shared.memory.lock().unwrap().skills.clone();
        assert_eq!((skills.len(), skills[0].steps.as_str(), skills[0].enabled), (1, "1. Fill it.
2. Click Save & next.", false), "editing keeps it off");
        r.click("skill-del0");
        r.frame(0.5);
        assert!(r.state.shared.memory.lock().unwrap().skills.is_empty());
        assert!(r.find("skill-empty").is_some());
    }

    #[test]
    fn memory_clears_all_conversations_after_a_second_press() {
        let mut r = memory_rt();
        r.update(|ui, _| ui.add_log(crate::ui::Role::User, "open hacker news".into(), false));
        r.frame(0.2);
        r.click("conv-clear");
        r.frame(0.3);
        assert_eq!(r.state.shared.memory.lock().unwrap().sessions.len(), 1);
        r.click("conv-clear-yes");
        r.frame(0.4);
        assert!(r.state.shared.memory.lock().unwrap().sessions.is_empty() && r.state.log.is_empty());
    }

    #[test]
    fn switching_to_google_selects_its_default_models_and_key_field() {
        let mut r = rt(Pane::Assistant);
        r.click("a-prov");
        r.frame(0.1);
        r.resolve_popup(Some("google")).unwrap();
        r.frame(0.2);
        assert_eq!(r.state.prefs.agent_provider, "google");
        assert_eq!(r.state.prefs.model, "gemini-3.5-flash-lite");
        assert!(r.find("a-cred-key").is_some(), "the Gemini API key input is shown");

        r.state.settings.pane = Pane::Voice;
        r.frame(0.3);
        r.click("v-prov");
        r.frame(0.4);
        r.resolve_popup(Some("google")).unwrap();
        r.frame(0.5);
        assert_eq!(r.state.prefs.voice_provider, "google");
        assert_eq!(r.state.prefs.voice_model, "gemini-4-live");
    }

    #[test]
    fn switching_to_antigravity_is_chat_only_and_local_is_standalone_speech_provider() {
        let mut r = rt(Pane::Assistant);
        r.click("a-prov");
        r.frame(0.1);
        r.resolve_popup(Some("antigravity")).unwrap();
        r.frame(0.2);
        assert_eq!(r.state.prefs.agent_provider, "antigravity");
        assert_eq!(r.state.prefs.model, "gemini-4-hydrogen-low");
        assert!(r.find("a-cred-key").is_none(), "Antigravity uses agy CLI login, not an API key");

        r.state.settings.pane = Pane::Voice;
        r.frame(0.3);
        r.click("v-prov");
        r.frame(0.4);
        assert!(r.resolve_popup(Some("antigravity")).is_err(), "Antigravity must not be offered as a speech provider");
        r.resolve_popup(Some("local")).unwrap();
        r.frame(0.5);
        assert_eq!(r.state.prefs.voice_provider, "local");
        assert_eq!(r.state.prefs.voice_model, providers::local_speech::DEFAULT_MODEL);
        assert!(r.find("v-cred-key").is_none(), "Local speech needs no API key");
        assert!(r.find("local-search").is_some());
        assert!(r.find("local-lang").is_some());
        assert!(r.find("local-sort").is_some());
        assert!(r.find("local-existing-path").is_some());
    }

    #[test]
    fn local_model_browser_filters_sorts_selects_and_applies_existing_path() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::Voice);
        r.update(|ui, tx| ui.set_pref("voice_provider", json!("local"), tx));
        r.frame(0.1);
        assert!(r.find("local-model-parakeet-ultra-gguf").is_some());
        assert!(r.find("local-model-orukeet-gguf").is_some());
        assert!(r.find("local-model-cohere-transcribe-03-2026-gguf").is_some());
        assert!(r.find("local-model-parakeet-unified-en-0.6b-gguf").is_some());

        // Filter to Portuguese: English-only Parakeet Unified and Canary 180M Flash disappear.
        r.click("local-lang");
        r.frame(0.2);
        r.resolve_popup(Some("pt")).unwrap();
        r.frame(0.3);
        assert!(r.find("local-model-parakeet-ultra-gguf").is_some());
        assert!(r.find("local-model-orukeet-gguf").is_some());
        assert!(r.find("local-model-parakeet-unified-en-0.6b-gguf").is_none());
        assert!(r.find("local-model-canary-180m-flash-gguf").is_none());

        // Search narrows to Orukeet.
        r.update(|ui, _| ui.settings.local_search = TextEdit::new("orukeet"));
        r.frame(0.4);
        assert!(r.find("local-model-orukeet-gguf").is_some());
        assert!(r.find("local-model-parakeet-ultra-gguf").is_none());

        // When installed, Use model / Test / Delete controls appear and Use model selects it.
        r.update(|ui, _| {
            ui.settings.local_installed.insert("handy-computer/orukeet-gguf".into());
        });
        r.frame(0.5);
        assert!(r.find("local-use-orukeet-gguf").is_some());
        assert!(r.find("local-test-orukeet-gguf").is_some());
        assert!(r.find("local-del-orukeet-gguf").is_some());
        r.click("local-use-orukeet-gguf");
        r.frame(0.6);
        assert_eq!(r.state.prefs.voice_model, "handy-computer/orukeet-gguf");

        // Sort popup switches to Size cleanly.
        r.update(|ui, _| ui.settings.local_search = TextEdit::new(""));
        r.frame(0.7);
        r.click("local-sort");
        r.frame(0.8);
        r.resolve_popup(Some("size")).unwrap();
        r.frame(0.9);
        assert_eq!(r.state.settings.local_sort, providers::local_speech::ModelSort::Size);

        // "Use existing" accepts a folder containing a .gguf file and rejects missing paths.
        let dir = std::env::temp_dir().join(format!("voice-browser-settings-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gguf = dir.join("my-local.gguf");
        std::fs::write(&gguf, b"gguf").unwrap();

        r.update(|ui, tx| {
            ui.settings.local_existing = TextEdit::new(dir.to_string_lossy().into_owned());
            tx.scroll_to_bottom_instant("pane");
        });
        r.frame(0.95);
        r.click("local-existing-apply");
        r.frame(1.0);
        assert_eq!(r.state.prefs.voice_model, gguf.to_string_lossy());
        assert!(r.find("local-status").is_some());
        assert!(r.find("local-existing-test").is_some());

        r.update(|ui, _| ui.settings.local_existing = TextEdit::new("/nonexistent/path/model.gguf"));
        r.frame(1.05);
        r.click("local-existing-apply");
        r.frame(1.1);
        assert_eq!(r.state.prefs.voice_model, gguf.to_string_lossy(), "invalid path keeps previous model");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn voice_cleanup_toggles_persist_and_local_voice_pane_renders_in_pt_and_en() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::Voice);
        assert!(r.state.prefs.voice_silence_filter);
        assert!(r.state.prefs.voice_remove_fillers);
        assert!(!r.state.prefs.voice_ai_cleanup);

        r.update(|_, tx| tx.scroll_to_bottom_instant("pane"));
        r.frame(0.05);
        r.click("silence-filter-switch");
        r.click("filler-words-switch");
        r.click("ai-polish-switch");
        r.frame(0.1);
        assert!(!r.state.prefs.voice_silence_filter);
        assert!(!r.state.prefs.voice_remove_fillers);
        assert!(r.state.prefs.voice_ai_cleanup);
        let saved = r.state.shared.config();
        assert!((saved.voice_silence_filter, saved.voice_remove_fillers, saved.voice_ai_cleanup) == (false, false, true));

        // Verify Local voice UI renders cleanly in PT-BR without leftover English button/filter labels.
        r.update(|ui, tx| {
            ui.set_pref("voice_provider", json!("local"), tx);
            ui.set_pref("language", json!("pt"), tx);
            ui.settings.local_installed.insert("handy-computer/orukeet-gguf".into());
        });
        r.frame(0.2);
        let labels: Vec<String> = r.elements().into_iter().filter_map(|e| e.label).collect();
        let texts: Vec<String> = r.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(labels.iter().any(|l| l == "Todos os idiomas"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Recomendados"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Baixar"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Usar modelo"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Testar"), "{labels:?}");
        assert!(texts.iter().any(|t| t == "Filtrar silêncio"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Remover palavras de preenchimento"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Limpeza de transcrição com IA"), "{texts:?}");
        for english in ["All languages", "Recommended", "Download", "Use model", "Use path", "Filter silence", "Remove filler words"] {
            assert!(!labels.iter().any(|l| l == english), "PT-BR Voice pane leaked {english:?}");
        }
        crate::i18n::apply("en");
    }

    #[test]
    fn import_pane_shows_into_picker_and_defaults_new_persona_for_profiles_after_the_first() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::Import);
        let profiles = vec![
            chrome::Profile { dir: "Default".into(), name: "Israel".into() },
            chrome::Profile { dir: "Profile 1".into(), name: "Acme".into() },
        ];
        r.update(|ui, _| {
            ui.settings.profiles = profiles.clone();
            ui.settings.profile = 0;
            let empty = is_empty_hail(&ui.prefs, &ui.shared.library);
            ui.settings.import_into = default_import_into(&ui.settings.profiles, 0, &ui.prefs.personas, empty);
        });
        r.frame(0.1);
        assert_eq!(label_of(&r, "profile"), "Israel");
        assert_eq!(label_of(&r, "into"), "Personal", "first profile in an empty Hail defaults into Personal");

        // Switching to the second Chrome profile picks New persona "Acme".
        r.click("profile");
        r.frame(0.2);
        assert!(r.popup_menu().is_some());
        r.resolve_popup(Some("1")).unwrap();
        r.frame(0.3);
        assert_eq!(label_of(&r, "profile"), "Acme");
        assert_eq!(label_of(&r, "into"), "New persona “Acme”");

        // User can also choose an existing persona explicitly from the Into menu.
        r.click("into");
        r.frame(0.4);
        r.resolve_popup(Some(crate::persona::DEFAULT_ID)).unwrap();
        r.frame(0.5);
        assert_eq!(label_of(&r, "into"), "Personal");

        // And switch back to New persona.
        r.click("into");
        r.frame(0.6);
        r.resolve_popup(Some(IMPORT_NEW_PERSONA_ID)).unwrap();
        r.frame(0.7);
        assert_eq!(label_of(&r, "into"), "New persona “Acme”");

        // In Portuguese the row and choice are localized too.
        r.update(|ui, tx| ui.set_pref("language", json!("pt"), tx));
        r.frame(0.8);
        assert_eq!(label_of(&r, "into"), "Nova persona “Acme”");
        let texts: Vec<String> = r.elements().iter().filter_map(|e| e.text.clone()).collect();
        assert!(texts.iter().any(|t| t == "Importar para"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("aba ativa")), "old active-tab footer is gone: {texts:?}");
        r.update(|ui, tx| ui.set_pref("language", json!("en"), tx));
        crate::i18n::apply("en");
    }

    #[test]
    fn importing_two_chrome_profiles_in_a_row_isolates_personas_and_reimport_adds_nothing() {
        use aes::Aes128;
        use aes::cipher::block_padding::Pkcs7;
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        use sha2::{Digest, Sha256};

        crate::i18n::apply("en");
        let root = std::env::temp_dir().join(format!("hail-import-two-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let p0_dir = root.join("Default");
        let p1_dir = root.join("Profile 1");
        std::fs::create_dir_all(p0_dir.join("Network")).unwrap();
        std::fs::create_dir_all(p1_dir.join("Network")).unwrap();
        std::fs::write(
            root.join("Local State"),
            r#"{"profile":{"info_cache":{"Default":{"name":"Israel"},"Profile 1":{"name":"Acme"}}}}"#,
        )
        .unwrap();

        let key: [u8; 16] = *b"0123456789abcdef";
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let enc_pw = |s: &str| {
            let ct = cbc::Encryptor::<Aes128>::new((&key).into(), (&[b' '; 16]).into()).encrypt_padded_vec_mut::<Pkcs7>(s.as_bytes());
            hex(&[b"v10".as_slice(), &ct].concat())
        };
        let enc_cookie = |host: &str, v: &str| {
            let mut plain = Sha256::digest(host.as_bytes()).to_vec();
            plain.extend_from_slice(v.as_bytes());
            let ct = cbc::Encryptor::<Aes128>::new((&key).into(), (&[b' '; 16]).into()).encrypt_padded_vec_mut::<Pkcs7>(&plain);
            hex(&[b"v10".as_slice(), &ct].concat())
        };
        let run_sql = |path: &std::path::Path, sql: &str| {
            let st = std::process::Command::new("/usr/bin/sqlite3").arg(path).arg(sql).status().unwrap();
            assert!(st.success(), "sqlite3 failed for {}", path.display());
        };
        let future = (4_000_000_000i64 + 11_644_473_600) * 1_000_000;
        let visit_time = (1_704_067_200i64 + 11_644_473_600) * 1_000_000;

        let make_profile = |dir: &std::path::Path, fav_url: &str, fav_title: &str, hist_url: &str, user: &str, pw: &str, sid: &str| {
            std::fs::write(
                dir.join("Bookmarks"),
                format!(r#"{{"roots":{{"bookmark_bar":{{"name":"Bookmarks bar","type":"folder","children":[{{"name":"{fav_title}","type":"url","url":"{fav_url}"}}]}}}}}}"#),
            )
            .unwrap();
            run_sql(
                &dir.join("History"),
                &format!(
                    "CREATE TABLE urls(id INTEGER PRIMARY KEY, url TEXT, title TEXT, visit_count INTEGER, last_visit_time INTEGER);
                     INSERT INTO urls(url,title,visit_count,last_visit_time) VALUES ('{hist_url}','Site',4,{visit_time});"
                ),
            );
            let pw_hex = enc_pw(pw);
            run_sql(
                &dir.join("Login Data"),
                &format!(
                    "CREATE TABLE logins(origin_url TEXT, signon_realm TEXT, username_value TEXT, password_value BLOB, blacklisted_by_user INTEGER);
                     INSERT INTO logins VALUES ('https://mail.google.com/','https://mail.google.com/','{user}',X'{pw_hex}',0);"
                ),
            );
            let sid_hex = enc_cookie(".google.com", sid);
            let bad_nl = enc_cookie(".bad.test", "line\nbreak");
            let bad_long = enc_cookie(".bad.test", &"x".repeat(4096));
            run_sql(
                &dir.join("Network").join("Cookies"),
                &format!(
                    "CREATE TABLE meta(key TEXT, value TEXT); INSERT INTO meta VALUES('version','24');
                     CREATE TABLE cookies(host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB, path TEXT, expires_utc INTEGER, is_secure INTEGER, is_httponly INTEGER, samesite INTEGER, has_expires INTEGER);
                     INSERT INTO cookies VALUES
                      ('.google.com','SID','',X'{sid_hex}','/',{future},1,1,1,1),
                      ('.bad.test','','nameless',X'','/',{future},0,0,1,1),
                      ('.bad.test','nl','',X'{bad_nl}','/',{future},0,0,1,1),
                      ('.bad.test','big','',X'{bad_long}','/',{future},0,0,1,1);"
                ),
            );
        };

        make_profile(&p0_dir, "https://personal.test/", "Home", "https://news.personal.test/", "me@gmail.com", "pw-personal", "personal-sid");
        make_profile(&p1_dir, "https://acme.test/", "Acme", "https://jira.acme.test/", "ana@acme.com", "pw-acme", "acme-sid");

        let profiles = chrome::profiles_at(&root);
        assert_eq!(profiles.len(), 2);
        assert_eq!((profiles[0].dir.as_str(), profiles[0].name.as_str()), ("Default", "Israel"));
        assert_eq!((profiles[1].dir.as_str(), profiles[1].name.as_str()), ("Profile 1", "Acme"));

        let ui = Ui::headless();
        let vault_store: Mutex<Vec<chrome::Login>> = Mutex::new(Vec::new());
        let read_from = |p: &chrome::Profile| -> ReadImport {
            let dir = root.join(&p.dir);
            ReadImport {
                bookmarks: Some(chrome::bookmarks_in(&dir).unwrap()),
                history: Some(chrome::history_at(&dir.join("History"), 5000).unwrap()),
                passwords: Some(chrome::passwords_in(&dir, &key).unwrap().0),
                cookies: Some(chrome::cookies_in(&dir, &key).unwrap().0.iter().map(chrome::CookieRecord::to_cookie).collect()),
                failed: Vec::new(),
            }
        };

        // 1. First profile into empty Hail -> Personal (DEFAULT_ID).
        assert!(is_empty_hail(&ui.prefs, &ui.shared.library));
        let into0 = default_import_into(&profiles, 0, &ui.prefs.personas, true);
        assert_eq!(into0, ImportInto::Existing(crate::persona::DEFAULT_ID.into()));
        let r0 = apply_import(
            &ui.shared.config,
            &ui.shared.library,
            &profiles[0],
            &into0,
            read_from(&profiles[0]),
            |_| Ok(HashMap::new()),
            |logins, pid| Ok(vault::merge_into(&mut vault_store.lock().unwrap(), logins, pid)),
        );
        let p0 = r0.persona.unwrap();
        assert_eq!(p0.id, crate::persona::DEFAULT_ID);
        assert_eq!(p0.chrome_profile.as_deref(), Some("Default"));
        assert!(r0.failed.is_empty() && r0.aborted.is_none());
        let p0_valid_cookies: Vec<_> = r0.pending_cookies.unwrap().into_iter().filter(|c| crate::web::webkit_can_store(c)).collect();
        assert_eq!(p0_valid_cookies.len(), 1, "#27 malformed cookies are filtered out");
        assert_eq!((p0_valid_cookies[0].name(), p0_valid_cookies[0].value()), ("SID", "personal-sid"));
        assert_eq!(import_summary(&r0.done, &r0.failed, &p0.label()), "Imported 1 favorite, 1 history item, 1 password into Personal.");

        // 2. Second profile immediately in a row -> creates a new persona "Acme" with first unused color.
        let cfg_after_0 = ui.shared.config();
        let empty_after_0 = is_empty_hail(&cfg_after_0, &ui.shared.library);
        assert!(!empty_after_0);
        let into1 = default_import_into(&profiles, 1, &cfg_after_0.personas, empty_after_0);
        assert_eq!(into1, ImportInto::New);
        let r1 = apply_import(
            &ui.shared.config,
            &ui.shared.library,
            &profiles[1],
            &into1,
            read_from(&profiles[1]),
            |_| Ok(HashMap::new()),
            |logins, pid| Ok(vault::merge_into(&mut vault_store.lock().unwrap(), logins, pid)),
        );
        let p1 = r1.persona.unwrap();
        assert_eq!((p1.label().as_str(), p1.color.as_str(), p1.chrome_profile.as_deref()), ("Acme", "purple", Some("Profile 1")));
        assert!(p1.store().is_some(), "Acme gets its own WebKit data store");
        let p1_valid_cookies: Vec<_> = r1.pending_cookies.unwrap().into_iter().filter(|c| crate::web::webkit_can_store(c)).collect();
        assert_eq!(p1_valid_cookies.len(), 1);
        assert_eq!((p1_valid_cookies[0].name(), p1_valid_cookies[0].value()), ("SID", "acme-sid"));
        assert_eq!(import_summary(&r1.done, &r1.failed, &p1.label()), "Imported 1 favorite, 1 history item, 1 password into Acme.");

        // Libraries are completely isolated per persona.
        {
            let mut libs = ui.shared.library.lock().unwrap();
            assert_eq!(libs.get(&p0.id).favorites.iter().map(|f| f.url.as_str()).collect::<Vec<_>>(), ["https://personal.test/"]);
            assert_eq!(libs.get(&p1.id).favorites.iter().map(|f| f.url.as_str()).collect::<Vec<_>>(), ["https://acme.test/"]);
            assert_eq!(libs.get(&p0.id).history.iter().map(|v| v.url.as_str()).collect::<Vec<_>>(), ["https://news.personal.test/"]);
            assert_eq!(libs.get(&p1.id).history.iter().map(|v| v.url.as_str()).collect::<Vec<_>>(), ["https://jira.acme.test/"]);
        }

        // Settings → Passwords filter shows only each persona's own logins.
        let cfg_after_1 = ui.shared.config();
        assert_eq!(cfg_after_1.personas.len(), 2);
        let persona_ids: Vec<String> = cfg_after_1.personas.iter().map(|p| p.id.clone()).collect();
        let (_, saved_logins) = crate::index_logins(&vault_store.lock().unwrap(), &persona_ids);
        let mut pw_ui = Ui::headless();
        pw_ui.prefs = cfg_after_1.clone();
        pw_ui.settings.pane = Pane::Passwords;
        pw_ui.settings.logins = Some(saved_logins);
        let mut pw_rt = rune::Runtime::new(pw_ui, view, (700.0, 640.0), rune::Env::new(true, 1.0));
        pw_rt.frame(0.0);
        let texts = |r: &rune::Runtime<Ui>| r.elements().iter().filter_map(|e| e.text.clone()).collect::<Vec<_>>();
        pw_rt.update(|ui, _| ui.settings.login_persona = Some(p0.id.clone()));
        pw_rt.frame(0.1);
        pw_rt.frame(2.0);
        assert!(texts(&pw_rt).iter().any(|t| t == "me@gmail.com · Personal") && !texts(&pw_rt).iter().any(|t| t.starts_with("ana@acme.com")));
        pw_rt.update(|ui, _| ui.settings.login_persona = Some(p1.id.clone()));
        pw_rt.frame(2.1);
        pw_rt.frame(4.0);
        assert!(texts(&pw_rt).iter().any(|t| t == "ana@acme.com · Acme") && !texts(&pw_rt).iter().any(|t| t.starts_with("me@gmail.com")));

        // 3. Re-importing Profile 1 (even after renaming Acme -> Work) updates Work and adds nothing.
        {
            let mut c = ui.shared.config.lock().unwrap();
            c.personas.iter_mut().find(|p| p.id == p1.id).unwrap().name = "Work".into();
        }
        let cfg_renamed = ui.shared.config();
        let into1_again = default_import_into(&profiles, 1, &cfg_renamed.personas, false);
        assert_eq!(into1_again, ImportInto::Existing(p1.id.clone()), "re-importing finds the renamed persona by chrome_profile");
        let r1_again = apply_import(
            &ui.shared.config,
            &ui.shared.library,
            &profiles[1],
            &into1_again,
            read_from(&profiles[1]),
            |_| Ok(HashMap::new()),
            |logins, pid| Ok(vault::merge_into(&mut vault_store.lock().unwrap(), logins, pid)),
        );
        assert_eq!(ui.shared.config().personas.len(), 2, "no duplicate persona");
        assert_eq!(import_summary(&r1_again.done, &r1_again.failed, &r1_again.persona.unwrap().label()), "Imported 0 favorites, 0 history items, 0 passwords into Work.");
        assert_eq!(vault_store.lock().unwrap().len(), 2, "no duplicate logins");
        assert_eq!(ui.shared.library.lock().unwrap().get(&p1.id).favorites.len(), 1);
        assert_eq!(ui.shared.library.lock().unwrap().get(&p1.id).history.len(), 1);

        // 4. A completely failed import into New creates no empty persona.
        let p2 = chrome::Profile { dir: "Profile 2".into(), name: "Denied".into() };
        let denied = apply_import(
            &ui.shared.config,
            &ui.shared.library,
            &p2,
            &ImportInto::New,
            ReadImport { bookmarks: None, history: None, passwords: None, cookies: None, failed: vec!["passwords and sign-ins (denied)".into()] },
            |_| Ok(HashMap::new()),
            |_, _| unreachable!(),
        );
        assert!(denied.persona.is_none());
        assert_eq!(ui.shared.config().personas.len(), 2, "no empty persona on failure");

        // 5. Deleting a target persona mid-import aborts cleanly without writing orphaned data.
        let gone = apply_import(
            &ui.shared.config,
            &ui.shared.library,
            &profiles[1],
            &ImportInto::Existing("0123456789abcdef4123456789abcdef".into()),
            read_from(&profiles[1]),
            |_| Ok(HashMap::new()),
            |_, _| unreachable!(),
        );
        assert!(gone.persona.is_none());
        assert_eq!(gone.aborted.as_deref(), Some("That persona was deleted before the import finished."));
        assert_eq!(vault_store.lock().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    fn validated_rt(init: impl FnOnce() -> Ui + Send + 'static) -> rune::Runtime<Ui> {
        let mut r = rune::App::new(rune::AppSpec::new("settings", (700.0, 640.0), Ui::headless, view))
            .init(init)
            .in_window_popup_menus(true)
            .on_popup_menu(|_ui: &mut Ui, _req: rune::PopupMenuRequest, _| {})
            .headless_runtime((700.0, 640.0), rune::Env::new(true, 1.0));
        r.frame(0.0);
        r
    }

    #[test]
    fn switching_antigravity_model_passes_popup_validation_and_persists() {
        crate::i18n::apply("en");
        let mut r = validated_rt(|| {
            let mut ui = Ui::headless();
            ui.settings.pane = Pane::Assistant;
            ui.settings.prepare(&ui.prefs.clone(), true);
            ui
        });

        r.click("a-prov");
        r.frame(0.1);
        assert!(r.popup_menu().is_some(), "provider popup opens after validation");
        r.update(|_, tx| tx.resolve_popup_menu(Some("antigravity")));
        r.frame(0.2);
        assert_eq!(r.state.prefs.agent_provider, "antigravity");
        assert_eq!(r.state.prefs.model, "gemini-4-hydrogen-low");
        assert_eq!(label_of(&r, "a-pick"), "Gemini 4 Hydrogen (Low)");

        r.click("a-pick");
        r.frame(0.3);
        let menu = r.popup_menu().expect("Antigravity model popup must pass validation and open");
        assert_eq!(menu.selected_id(), Some("gemini-4-hydrogen-low"));
        r.update(|_, tx| tx.resolve_popup_menu(Some("gemini-4-neon-high")));
        r.frame(0.4);
        assert_eq!(r.state.prefs.model, "gemini-4-neon-high");
        assert_eq!(label_of(&r, "a-pick"), "Gemini 4 Neon (High)");
        assert_eq!(r.state.shared.config().model, "gemini-4-neon-high");
        assert!(r.state.flash.is_none(), "saving the selected model to config.json succeeded");

        // Reopening Settings / relaunching from saved config.json JSON keeps the chosen Antigravity model.
        let saved_json = serde_json::to_string(&r.state.shared.config()).unwrap();
        let reloaded: Config = serde_json::from_str(&saved_json).unwrap();
        assert_eq!((reloaded.agent_provider.as_str(), reloaded.model.as_str()), ("antigravity", "gemini-4-neon-high"));
        let mut r2 = validated_rt(move || {
            let mut ui = Ui::headless();
            *ui.shared.config.lock().unwrap() = reloaded.clone();
            ui.prefs = reloaded;
            ui.settings.pane = Pane::Assistant;
            ui.settings.prepare(&ui.prefs.clone(), true);
            ui
        });
        assert_eq!(label_of(&r2, "a-pick"), "Gemini 4 Neon (High)");
        assert!(r2.find("a-model").is_none(), "a listed Antigravity model needs no custom ID field");

        // Choosing "Other…" also passes validation, lets the user enter a custom ID, and persists it.
        r2.click("a-pick");
        r2.frame(0.1);
        assert!(r2.popup_menu().is_some(), "model popup opens again");
        r2.update(|_, tx| tx.resolve_popup_menu(Some(MODEL_OTHER_ID)));
        r2.frame(0.2);
        assert!(r2.find("a-model").is_some(), "Other… reveals the custom model ID field");
        r2.state.settings.model_ids[Backend::Chat.index()] = TextEdit::new("claude-opus-4-6-thinking");
        r2.update(|ui, tx| commit_model(ui, Backend::Chat, tx));
        r2.frame(0.3);
        assert_eq!(r2.state.prefs.model, "claude-opus-4-6-thinking");
        assert_eq!(r2.state.shared.config().model, "claude-opus-4-6-thinking");

        // Switching back from a custom ID to a listed Antigravity model works and persists.
        r2.click("a-pick");
        r2.frame(0.4);
        assert_eq!(r2.popup_menu().and_then(|m| m.selected_id()), Some(MODEL_OTHER_ID));
        r2.update(|_, tx| tx.resolve_popup_menu(Some("claude-sonnet-5-5-low")));
        r2.frame(0.5);
        assert_eq!(r2.state.prefs.model, "claude-sonnet-5-5-low");
        assert_eq!(label_of(&r2, "a-pick"), "Claude Sonnet 5.5 (Low)");
        assert!(r2.find("a-model").is_none());
        assert_eq!(r2.state.shared.config().model, "claude-sonnet-5-5-low");
    }

    #[test]
    fn passwords_persona_filter_popup_passes_validation() {
        crate::i18n::apply("en");
        let mut r = validated_rt(|| {
            let mut ui = Ui::headless();
            crate::ui::demo_personas(&mut ui);
            ui.settings.pane = Pane::Passwords;
            ui.settings.prepare(&ui.prefs.clone(), true);
            ui.settings.logins = Some(vec![SavedLogin { origin: "https://mail.google.com".into(), username: "you@gmail.com".into(), persona: crate::persona::DEFAULT_ID.into() }]);
            ui
        });
        let work = r.state.prefs.personas[1].id.clone();

        r.click("pw-persona");
        r.frame(0.1);
        assert_eq!(r.popup_menu().and_then(|m| m.selected_id()), Some(ALL_PERSONAS_ID), "persona filter popup must pass validation and open");
        r.update(move |_, tx| tx.resolve_popup_menu(Some(&work)));
        r.frame(0.2);
        assert!(r.state.settings.login_persona.is_some());

        r.click("pw-persona");
        r.frame(0.3);
        assert!(r.popup_menu().is_some());
        r.update(|_, tx| tx.resolve_popup_menu(Some(ALL_PERSONAS_ID)));
        r.frame(0.4);
        assert_eq!(r.state.settings.login_persona, None);
    }

    #[test]
    fn switching_to_claude_code_uses_local_cli_without_api_key_and_is_chat_only() {
        let mut r = rt(Pane::Assistant);
        r.click("a-prov");
        r.frame(0.1);
        r.resolve_popup(Some("claude_code")).unwrap();
        r.frame(0.2);
        assert_eq!(r.state.prefs.agent_provider, "claude_code");
        assert_eq!(r.state.prefs.model, "haiku");
        assert!(r.find("a-cred-key").is_none(), "Claude Code uses local claude CLI login, not an API key");

        // Claude Code is chat-only (`speech: None`), so trying to assign it as voice_provider is ignored.
        r.state.prefs.set("voice_provider", &json!("claude_code"));
        assert_ne!(r.state.prefs.voice_provider, "claude_code");
    }

    #[test]
    fn create_persona_from_assistant_prefills_settings_without_creating_until_confirmed() {
        crate::i18n::apply("en");
        let mut r = rt(Pane::General);
        assert_eq!(r.state.prefs.personas.len(), 1);
        let mut msg = String::new();
        r.update(|ui, tx| msg = ui.open_new_persona_settings(Some("Work".into()), tx));
        r.frame(0.1);
        assert!(msg.contains("Work"), "{msg}");
        assert_eq!(r.state.settings.pane, Pane::Personas);
        assert_eq!(r.state.prefs.personas.len(), 1, "assistant never creates a persona on its own");
        assert_eq!(r.state.settings.new_persona_name.as_ref().map(|e| e.text.as_str()), Some("Work"));
        assert!(r.find("persona-new-name").is_some() && r.find("persona-create").is_some() && r.find("persona-cancel").is_some());

        r.click("persona-cancel");
        r.frame(0.2);
        assert!(r.state.settings.new_persona_name.is_none());
        assert_eq!(r.state.prefs.personas.len(), 1, "cancel leaves personas unchanged");

        r.update(|ui, tx| {
            ui.open_new_persona_settings(Some("Work".into()), tx);
        });
        r.frame(0.3);
        r.click("persona-create");
        r.frame(0.4);
        assert!(r.state.settings.new_persona_name.is_none());
        assert_eq!(r.state.prefs.personas.len(), 2);
        assert_eq!(r.state.prefs.personas[1].label(), "Work");
    }

    #[test]
    fn every_settings_pane_keeps_controls_in_bounds_and_preserves_bottom_padding() {
        crate::i18n::apply("en");
        for (pane, _) in PANES {
            let mut ui = Ui::headless();
            crate::ui::demo_personas(&mut ui);
            *ui.shared.config.lock().unwrap() = ui.prefs.clone();
            ui.settings.pane = pane;
            if pane == Pane::Passwords {
                ui.settings.logins = Some(
                    (0..15)
                        .map(|i| SavedLogin {
                            origin: format!("https://service-{i:02}.example.com"),
                            username: format!("very.long.user.name.{i}@subdomain.example.com"),
                            persona: ui.prefs.personas[i % 2].id.clone(),
                        })
                        .collect(),
                );
            }
            let mut r = rune::Runtime::new(ui, view, (700.0, 720.0), rune::Env::new(true, 1.0));
            r.frame(0.0);
            let els = r.elements();
            let inner = els.iter().find(|e| e.key.as_deref() == Some("pane-inner")).expect("pane-inner exists").rect;
            let body_key = format!("pane-body-{}", pane.id());
            let body = els.iter().find(|e| e.key.as_deref() == Some(body_key.as_str())).expect("pane-body exists").rect;
            let bottom_pad = (inner[1] + inner[3]) - (body[1] + body[3]);
            assert!(
                bottom_pad >= 23.5,
                "{pane:?}: scroll content lost its bottom padding (inner={inner:?}, body={body:?}, pad={bottom_pad})"
            );
            for e in els.iter().filter(|e| e.path.contains(&body_key)) {
                assert!(
                    e.rect[0] + e.rect[2] <= body[0] + body[2] + 1.0,
                    "{pane:?}: {} ({:?}) overflows pane-body ({body:?})",
                    e.path,
                    e.rect
                );
            }
            if pane == Pane::Personas {
                let p0 = els.iter().find(|e| e.key.as_deref() == Some("persona0-name")).expect("persona0-name").rect;
                let icon0 = els.iter().find(|e| e.key.as_deref() == Some("persona0-icon")).expect("persona0-icon").rect;
                assert_eq!(p0[3], 28.0, "persona name input matches the 28px persona icon height");
                assert!((p0[1] - icon0[1]).abs() <= 0.5, "persona name input aligns vertically with its icon");
            }
        }
    }
}
