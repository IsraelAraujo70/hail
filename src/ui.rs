//! The main window: its state (`Ui`), what changes it, and the Rune view that draws it.
//!
//! Layout, like Safari 26: a toolbar (sidebar button, back/forward, the address field, mic and
//! assistant, new tab), Safari's tab row under it, or a sidebar of tabs that folds into a rail of
//! site icons, and the assistant panel on the right at full height. The page itself is a WKWebView
//! (`web`) laid over the "content" hole. While the assistant isn't in panel mode, a one-line voice
//! HUD takes the address field's place while you talk and it works.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use rune::tok::TextStyle;
use rune::{
    Align, Anim, AppHandle, Color, ConfiguredOverlay, Cursor, Cx, Drag, El, Icon, InlineIcon, Key, KeyEvent, LoopSpec, OverlayHandle, OverlayOptions, OverlayPlacement,
    OverlaySpec, Phase, Pixels, ScreenEdge, ScrollSpec, Span, Spring, TextEdit, Tx, col, el, icon, rich, row, spacer, text, text_input,
};
use serde_json::{Value, json};

use crate::audio::Flush;
use crate::config::{Config, PANEL_MAX, PANEL_MIN, PANEL_WIDTH, SIDEBAR_MAX, SIDEBAR_MIN, SIDEBAR_WIDTH};
use crate::i18n::{tr, tr_n, tr_with};
use crate::history::History;
use crate::mascot::{self, Mood};
use crate::media::Capture;
use crate::settings::{self, Pane, SettingsUi};
use crate::theme::{Rgba, Theme, WindowFill, icons, size};
use crate::persona::Persona;
use crate::{DOWNLOADS, HISTORY, ResumableRun, START, Shared, SpeechPlayer, agent, downloads, fill, groups, library, load, save_login, session, updater, vault, web};

pub const TOOLBAR_H: f32 = 52.0;
const TABSTRIP_H: f32 = 36.0;
const RAIL_W: f32 = 60.0;
const GAP: f32 = 8.0;
/// Minimum width reserved for the browser page + toolbar when resizing sidebar or assistant panel.
const MIN_PAGE_W: f32 = 360.0;
/// Favorites the sidebar lists (and fetches icons for).
const MAX_FAVORITES: usize = 40;

/// What a status line means, for the HUD's icon and how long it stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Busy,
    Done,
    Said,
    Ask,
    Error,
}

impl Kind {
    pub fn parse(kind: &str, _text: &str) -> Kind {
        match kind {
            "busy" => Kind::Busy,
            "said" => Kind::Said,
            "ask" => Kind::Ask,
            "error" => Kind::Error,
            _ => Kind::Done,
        }
    }
}

/// A line in the assistant conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Step,
    Done,
    Said,
    Ask,
    Error,
    Note,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Step => "step",
            Role::Done => "done",
            Role::Said => "said",
            Role::Ask => "ask",
            Role::Error => "error",
            Role::Note => "note",
        }
    }

    pub fn parse(role: &str) -> Role {
        match role {
            "user" => Role::User,
            "done" => Role::Done,
            "said" => Role::Said,
            "ask" => Role::Ask,
            "error" => Role::Error,
            "note" => Role::Note,
            _ => Role::Step,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub role: Role,
    pub text: String,
    pub voice: bool,
    pub steered: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Tab {
    pub id: u64,
    /// The persona the tab belongs to, for its whole life (`Persona::id`).
    pub persona: String,
    /// The tab group this tab belongs to (within `persona`), if any.
    pub group: Option<String>,
    pub url: String,
    /// For pinned tabs: the URL it was pinned at (restored on ⌘W / "Return to Pinned URL").
    pub home_url: String,
    pub title: String,
    /// Whether this tab is pinned in its persona.
    pub pinned: bool,
    /// Whether this tab's webview has been created (lazy tabs start false until first shown).
    pub loaded: bool,
    /// The load line under the address field, which also knows whether the page is loading.
    pub line: load::Line,
    /// The page's icon URL, once it has loaded.
    pub icon: String,
    /// The page has a login form.
    pub login: bool,
    pub zoom: f64,
    /// The camera and microphone the page holds right now.
    pub capture: Capture,
    /// A login submitted on this tab, waiting to see if the page leaves the login form.
    pub pending_login: Option<save_login::PendingLogin>,
    /// A save-password banner offering to save or update a login in this tab's persona.
    pub save_offer: Option<save_login::SaveOffer>,
}

/// An in-progress drag reordering a tab in the top strip or sidebar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TabDrag {
    pub id: u64,
    pub origin: usize,
    pub horizontal: bool,
    /// True once pointer travel clears the drag threshold (so ordinary clicks don't lift the tab).
    pub active: bool,
    /// Visual offset along the drag axis relative to the tab's current layout slot.
    pub offset: f32,
    /// Slot-to-slot step in points (tab width in the top strip; row height + gap in the sidebar).
    pub pitch: f32,
}

impl Tab {
    pub fn loading(&self) -> bool {
        self.line.loading()
    }
}

/// The voice HUD over the address field (status line mode).
#[derive(Clone, Debug, PartialEq)]
pub enum Hud {
    Hidden,
    Listening,
    Working(String),
    /// An answer or a result; hides itself at `until` (seconds on the frame clock) unless None.
    /// When an action touches identity (a fill, opening in another persona), `persona` carries
    /// that persona's id so the status line starts with its icon.
    Answer { kind: Kind, text: String, until: Option<f64>, persona: Option<String> },
}

/// What the mic button shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicLook {
    /// Always-listening mode, paused.
    Off,
    /// Toggle or push-to-talk mode, waiting for the shortcut.
    Idle,
    Live,
    Speaking,
    Error,
}

/// The composer's dictation. Its words land in the box to review; they never reach the agent alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dictation {
    Off,
    Recording,
    /// Stopped; the words are on their way to the box.
    Transcribing,
}

/// A favicon download: waiting, decoded, or not available (draw a letter tile).
#[derive(Clone)]
pub enum Favicon {
    Pending,
    Ready(Pixels),
    Failed,
}

/// A row of the address suggestions.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub title: String,
    pub url: String,
    pub favorite: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Working,
    Current,
    Ready,
    Error,
}

pub struct Ui {
    pub shared: Arc<Shared>,
    /// Config as of the last change (the key never leaves this struct).
    pub prefs: Config,
    pub tabs: Vec<Tab>,
    pub active: usize,
    /// Last active tab id per persona id, so "switch to Work" returns to where you left off.
    pub last_tab: HashMap<String, u64>,
    /// Named tab groups across personas (open and closed).
    pub groups: Vec<groups::TabGroup>,
    /// Active inline group rename: `(seq, persona_id, original_group_name)`.
    pub group_rename: Option<(u64, String, String)>,
    group_rename_seq: u64,
    pub group_rename_edit: TextEdit,
    next_id: u64,
    pub tab_drag: Option<TabDrag>,
    /// True once startup tabs have finished opening, so saving never overwrites a session mid-restore.
    pub session_ready: bool,
    #[cfg(test)]
    pub(crate) allow_headless_tabs: bool,
    /// Links the system opened Hail with before its first tabs opened.
    pub launch_urls: Vec<String>,
    /// The active tab's persona's favorites, and which persona that is.
    pub favorites: Vec<library::Favorite>,
    favorites_of: String,
    // Address field.
    pub addr: TextEdit,
    pub addr_focus: bool,
    pub suggestions: Vec<Suggestion>,
    /// Highlighted suggestion row; 0 is what was typed.
    pub sel: usize,
    addr_screen: [f32; 4],
    suggest: Option<OverlayHandle<Suggest>>,
    // Voice.
    pub vad_speaking: bool,
    pub holding: bool,
    pub dictation: Dictation,
    /// Counts captures (holds and dictations), so the late end of an earlier one is ignored.
    pub capture: u64,
    pub level: f32,
    pub mic_error: Option<String>,
    pub simulating: bool,
    /// Launched with `VOICE_BROWSER_BACKGROUND`: must not read or write the real `tabs.json`.
    pub background: bool,
    pub heard: String,
    pub hud: Hud,
    hotkey: Option<rune::ShortcutId>,
    /// A page holds the microphone, and listening paused for it (to resume when it lets go).
    page_mic: bool,
    paused_for_page: bool,
    /// Typing a Bitwarden master password or secret pauses the mic until focus leaves.
    secret_typing: bool,
    paused_for_secret: bool,
    /// Horizontal shake start time on wrong Bitwarden master password or 2FA code.
    pub bw_shake: Option<Instant>,
    // Assistant.
    pub log: Vec<Entry>,
    next_entry: u64,
    pub busy: bool,
    /// The agent is acting on the page rather than thinking about its next step.
    pub acting: bool,
    /// True after the user clicks Stop until the agent loop exits cleanly.
    pub stopping: bool,
    /// When the active agent run started (drives the T3-style live elapsed timer).
    pub working_started: Option<Instant>,
    /// Live status text while the agent works (e.g. "Thinking…", "Opening logiforms.com").
    pub live_status: String,
    /// Whether the assistant is currently speaking aloud via TTS.
    pub tts_speaking: bool,
    /// Whether active TTS playback is paused.
    pub tts_paused: bool,
    /// Current TTS playback speed as percentage (100 = 1×, 125 = 1.25×, 150 = 1.5×, 200 = 2×).
    pub tts_speed_pct: u32,
    /// Text currently being spoken aloud (shown in the Read-Aloud bar above the composer).
    pub tts_text: String,
    /// UTF-8 byte range of the sentence currently being read aloud inside `tts_text`.
    pub tts_active_range: Option<(usize, usize)>,
    /// Unfinished run that can be resumed from the composer or resume banner.
    pub resumable: Option<ResumableRun>,
    /// Trailing `Role::Error` entry id explicitly dismissed from the tucked composer error banner.
    pub dismissed_error_id: Option<u64>,
    /// Work-log groups explicitly toggled open by the user (keyed by first entry id).
    pub expanded_groups: HashSet<u64>,
    /// Entry id briefly showing "Copied" feedback until the given frame clock time.
    pub copied_entry: Option<(u64, f64)>,
    /// How the last request ended, on Skipper's face until the time on the frame clock.
    pub flash: Option<(Mood, f64)>,
    pub composer: TextEdit,
    composer_focus: bool,
    /// Past conversations, in the panel.
    pub history: History,
    // Page and app.
    pub icons: HashMap<String, Favicon>,
    /// True while dragging either split edge (sidebar or assistant panel) so concurrent animations
    /// cannot spring-interpolate the panels and cause resize jitter.
    resizing_split: bool,
    /// Last measured main window width in points (for clamping split widths on narrow windows).
    window_width: f32,
    pub update: Option<updater::Release>,
    pub update_state: UpdateState,
    pub update_text: String,
    pub settings: SettingsUi,
}

impl Ui {
    pub fn new(shared: Arc<Shared>, simulating: bool, background: bool, suggest: OverlayHandle<Suggest>) -> Self {
        let mut ui = Ui { simulating, background, suggest: Some(suggest), tabs: Vec::new(), next_id: 1, ..Ui::with_shared(shared) };
        ui.refresh_favorites();
        ui
    }

    /// True for `--simulate` and `VOICE_BROWSER_BACKGROUND` runs, which must not read or write `tabs.json`.
    pub fn ephemeral(&self) -> bool {
        self.simulating || self.background
    }

    fn with_shared(shared: Arc<Shared>) -> Self {
        let prefs = shared.config();
        let first = prefs.first_persona().id.clone();
        let favorites = shared.library.lock().unwrap().get(&first).favorites.clone();
        Ui {
            shared,
            tabs: vec![Tab { id: 1, persona: first.clone(), url: START.into(), zoom: 1.0, ..Tab::default() }],
            prefs,
            active: 0,
            last_tab: HashMap::from([(first.clone(), 1)]),
            groups: Vec::new(),
            group_rename: None,
            group_rename_seq: 0,
            group_rename_edit: TextEdit::new(""),
            next_id: 2,
            tab_drag: None,
            session_ready: false,
            #[cfg(test)]
            allow_headless_tabs: false,
            launch_urls: Vec::new(),
            favorites,
            favorites_of: first,
            addr: TextEdit::new(""),
            addr_focus: false,
            suggestions: Vec::new(),
            sel: 0,
            addr_screen: [0.0; 4],
            suggest: None,
            vad_speaking: false,
            holding: false,
            dictation: Dictation::Off,
            capture: 0,
            level: 0.0,
            mic_error: None,
            simulating: true,
            background: false,
            heard: String::new(),
            hud: Hud::Hidden,
            hotkey: None,
            page_mic: false,
            paused_for_page: false,
            secret_typing: false,
            paused_for_secret: false,
            bw_shake: None,
            log: Vec::new(),
            next_entry: 1,
            busy: false,
            acting: false,
            stopping: false,
            working_started: None,
            live_status: String::new(),
            tts_speaking: false,
            tts_paused: false,
            tts_speed_pct: 100,
            tts_text: String::new(),
            tts_active_range: None,
            resumable: None,
            dismissed_error_id: None,
            expanded_groups: HashSet::new(),
            copied_entry: None,
            flash: None,
            composer: TextEdit::new(""),
            composer_focus: false,
            history: History::default(),
            icons: HashMap::new(),
            resizing_split: false,
            window_width: 0.0,
            update: None,
            update_state: UpdateState::Idle,
            update_text: String::new(),
            settings: SettingsUi::default(),
        }
    }

    /// A Ui with no app behind it, for tests and headless scenes.
    pub fn headless() -> Self {
        let (commands, _) = std::sync::mpsc::channel();
        Ui::with_shared(Arc::new(Shared {
            config: Default::default(),
            library: Default::default(),
            listening: true.into(),
            mic: Default::default(),
            cancel: Default::default(),
            working: false.into(),
            loading: false.into(),
            speech: Default::default(),
            steer: Default::default(),
            resumable: Default::default(),
            tabs: Default::default(),
            closed_groups: Default::default(),
            login_origins: Default::default(),
            pending_fill: Default::default(),
            memory: Default::default(),
            downloads: Default::default(),
            commands,
            app: Default::default(),
        }))
    }

    pub fn active_id(&self) -> u64 {
        self.tabs.get(self.active).map_or(0, |t| t.id)
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    // ── Personas ──────────────────────────────────────────

    /// The persona `id`, or the first one if it's gone.
    pub fn persona(&self, id: &str) -> &Persona {
        self.prefs.persona(id).unwrap_or_else(|| self.prefs.first_persona())
    }

    /// Strict lookup by persona display name (case-insensitive); never falls back or invents one.
    pub fn persona_by_name(&self, name: &str) -> Option<&Persona> {
        let want = name.trim();
        self.prefs.personas.iter().find(|p| p.label().eq_ignore_ascii_case(want))
    }

    /// The active tab's persona id: where ⌘T, the assistant's new tabs and links from other apps open.
    pub fn active_persona(&self) -> String {
        self.persona(self.active_tab().map_or("", |t| t.persona.as_str())).id.clone()
    }

    /// Whether there's more than one persona. With one, nothing about personas is drawn.
    pub fn several_personas(&self) -> bool {
        self.prefs.personas.len() > 1
    }

    /// The accent color name for this window: the active tab's persona's color while several
    /// personas exist, else the configured accent from Settings → Appearance.
    pub fn effective_accent(&self) -> &str {
        if self.several_personas() { &self.persona(&self.active_persona()).color } else { &self.prefs.accent }
    }

    /// The active tab's persona `(id, label, hex)` while several personas exist; None with one.
    pub fn active_persona_info(&self) -> Option<(String, String, String)> {
        self.several_personas().then(|| {
            let p = self.persona(&self.active_persona());
            (p.id.clone(), p.label(), crate::theme::accent_hex(&p.color).unwrap_or_default())
        })
    }

    /// Tab indices currently shown in the tab list: only the active persona's tabs in the top-tab
    /// layout (when the sidebar is closed) with several personas, else every tab.
    pub fn visible_tab_indices(&self) -> Vec<usize> {
        if self.several_personas() && self.prefs.layout != "side" && !self.prefs.sidebar {
            let active = self.active_persona();
            self.tabs.iter().enumerate().filter(|(_, t)| self.persona(&t.persona).id == active).map(|(i, _)| i).collect()
        } else {
            (0..self.tabs.len()).collect()
        }
    }

    /// Selects the 1-based visible tab `n` (`9` selects the last visible tab), matching the top
    /// tab strip when it is filtered to the active persona.
    pub fn select_visible_tab(&mut self, n: usize) {
        let visible = self.visible_tab_indices();
        let target = if n == 9 { visible.last().copied() } else { visible.get(n.saturating_sub(1)).copied() };
        if let Some(idx) = target {
            self.select(idx);
        }
    }

    /// Steps to the next (`delta = 1`) or previous (`delta = -1`) visible tab, staying within the
    /// active persona when the top tab strip is filtered.
    pub fn step_tab(&mut self, delta: isize) {
        let visible = self.visible_tab_indices();
        if visible.is_empty() {
            return;
        }
        let pos = visible.iter().position(|&i| i == self.active).unwrap_or(0);
        let next = (pos as isize + delta).rem_euclid(visible.len() as isize) as usize;
        self.select(visible[next]);
    }

    /// Switches to `persona` (by ID): its last active tab if one is open, else its first open tab,
    /// else a new Start Page tab in that persona.
    pub fn switch_persona_id(&mut self, persona: &str, tx: &mut Tx) {
        let target_id = self.persona(persona).id.clone();
        if self.active_persona() == target_id {
            return;
        }
        let remembered = self
            .last_tab
            .get(&target_id)
            .and_then(|&id| self.tabs.iter().position(|t| t.id == id && self.persona(&t.persona).id == target_id));
        if let Some(idx) = remembered.or_else(|| self.tabs.iter().position(|t| self.persona(&t.persona).id == target_id)) {
            self.select(idx);
        } else {
            self.open_tab_in(None, &target_id, false, tx);
        }
    }

    /// Changes the persona list (Settings → Personas) and saves it.
    pub fn edit_personas(&mut self, f: impl FnOnce(&mut Vec<Persona>), tx: &mut Tx) {
        let saved = {
            let mut c = self.shared.config.lock().unwrap();
            f(&mut c.personas);
            crate::persona::normalize(&mut c.personas);
            let r = c.save();
            self.prefs = c.clone();
            r
        };
        crate::bitwarden::sync_config(&self.prefs);
        self.sync_tabs();
        if let Err(e) = saved {
            self.set_status(tr_with("status.save_failed", &[("error", &e)]), Kind::Error, tx);
        }
    }

    /// Updates Bitwarden accounts or bindings in `config.json`, normalizes, and syncs the manager.
    pub fn edit_bitwarden_config(&mut self, f: impl FnOnce(&mut Config), tx: &mut Tx) {
        let saved = {
            let mut c = self.shared.config.lock().unwrap();
            f(&mut c);
            crate::persona::normalize(&mut c.personas);
            let ids: Vec<String> = c.bitwarden_accounts.iter().map(|a| a.id.clone()).collect();
            for p in &mut c.personas {
                if p.bitwarden.as_ref().is_some_and(|b| !ids.contains(&b.account_id)) {
                    p.bitwarden = None;
                }
            }
            let r = c.save();
            self.prefs = c.clone();
            r
        };
        crate::bitwarden::sync_config(&self.prefs);
        if let Err(e) = saved {
            self.set_status(tr_with("status.save_failed", &[("error", &e)]), Kind::Error, tx);
        }
        // Reload open Start Pages in place so their persona wash, icon and label update without adding history.
        for t in self.tabs.iter().filter(|t| t.url.starts_with(START)) {
            web::with(t.id, |v| v.evaluate_script("location.reload()"));
        }
    }

    /// Adds a persona: "Work" first, then numbered ones. Returns its id.
    pub fn add_persona(&mut self, tx: &mut Tx) -> String {
        let taken = |name: &str| self.prefs.personas.iter().any(|p| p.label() == name);
        let mut name = tr("persona.work").to_owned();
        let mut n = self.prefs.personas.len() + 1;
        while taken(&name) {
            name = tr_with("persona.numbered", &[("n", &n)]);
            n += 1;
        }
        let persona = crate::persona::next(&self.prefs.personas, name);
        let id = persona.id.clone();
        self.edit_personas(|list| list.push(persona), tx);
        id
    }

    /// Adds a persona with the given name (or the next default name when blank). Returns its id.
    pub fn add_persona_named(&mut self, name: String, tx: &mut Tx) -> String {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return self.add_persona(tx);
        }
        let persona = crate::persona::next(&self.prefs.personas, trimmed.to_owned());
        let id = persona.id.clone();
        self.edit_personas(|list| list.push(persona), tx);
        id
    }

    /// Opens Settings → Personas with `name` pre-filled in a draft row so the user can create it.
    /// The assistant never creates identities on its own.
    pub fn open_new_persona_settings(&mut self, name: Option<String>, tx: &mut Tx) -> String {
        self.open_settings(Some(Pane::Personas), tx);
        let filled = name.map(|s| s.trim().to_owned()).unwrap_or_default();
        self.settings.new_persona_name = Some(TextEdit::new(filled.clone()));
        tx.focus_when_shown("persona-new-name", true);
        if filled.is_empty() {
            "opened Settings → Personas".into()
        } else {
            format!("opened Settings → Personas with “{filled}” filled in")
        }
    }

    /// Deletes a persona and everything that is only its: its tabs first, then its history and
    /// favorites, its saved logins, and its cookies and site data. The last persona stays.
    pub fn delete_persona(&mut self, id: &str, tx: &mut Tx) {
        if !self.several_personas() {
            return;
        }
        let Some(persona) = self.prefs.persona(id).cloned() else { return };
        if self.tabs.iter().all(|t| t.persona == id) {
            let other = self.prefs.personas.iter().find(|p| p.id != id).map(|p| p.id.clone()).unwrap_or_default();
            if !self.open_tab_in(None, &other, false, tx) {
                return;
            }
        }
        let had_mic = self.tabs.iter().any(|t| t.persona == id && t.capture.microphone);
        let active_id = self.active_id();
        let doomed: Vec<u64> = self.tabs.iter().filter(|t| t.persona == id).map(|t| t.id).collect();
        for tab_id in doomed {
            if self.tab_drag.is_some_and(|g| g.id == tab_id) {
                self.tab_drag = None;
            }
            web::remove(tab_id);
        }
        self.last_tab.remove(id);
        {
            let mut pending = self.shared.pending_fill.lock().unwrap();
            if pending.as_ref().is_some_and(|p| p.account.persona == id || p.tab_persona == id) {
                *pending = None;
            }
        }
        self.tabs.retain(|t| t.persona != id);
        self.groups.retain(|g| g.persona != id);
        if self.group_rename.as_ref().is_some_and(|(_, p, _)| p == id) {
            self.group_rename = None;
        }
        if had_mic {
            self.shared.ui(|ui, tx| ui.sync_page_mic(tx));
        }
        let next = self
            .tabs
            .iter()
            .position(|t| t.id == active_id)
            .or_else(|| self.tabs.iter().position(|t| !t.pinned))
            .or_else(|| self.tabs.iter().position(|t| t.loaded))
            .unwrap_or(0);
        self.select(next.min(self.tabs.len().saturating_sub(1)));
        self.edit_personas(|list| list.retain(|p| p.id != id), tx);
        self.sync_tabs();
        self.save_session();
        if self.settings.login_persona.as_deref() == Some(id) {
            self.settings.login_persona = None;
        }
        if self.settings.import_into == settings::ImportInto::Existing(id.to_owned()) {
            let empty = settings::is_empty_hail(&self.prefs, &self.shared.library);
            self.settings.import_into = settings::default_import_into(&self.settings.profiles, self.settings.profile, &self.prefs.personas, empty);
        }
        self.shared.library.lock().unwrap().remove(id);
        self.refresh_favorites();
        let shared = self.shared.clone();
        let gone = id.to_owned();
        std::thread::spawn(move || {
            if let Err(e) = vault::remove_persona(&gone) {
                eprintln!("[vault] {e}");
            }
            crate::refresh_logins(&shared);
        });
        let (shared, own_store) = (self.shared.clone(), persona.store());
        web::clear_store(&persona, move |cleared| {
            if !cleared {
                eprintln!("[persona] WebKit didn't empty a deleted persona's data");
            }
            // The default store stays: WebKit's own, emptied. A persona's own store goes.
            if let Some(store) = own_store {
                delete_store(shared, store, 5);
            }
        });
    }

    /// Reopens the active tab's page in `persona` (a tab's persona never changes): a new tab there,
    /// and this one closes unless it's pinned (a pin never moves between personas).
    /// Returns true when a new tab was opened.
    pub fn reopen_in(&mut self, persona: &str, tx: &mut Tx) -> bool {
        let Some(t) = self.active_tab() else { return false };
        if t.persona == persona {
            return false;
        }
        let (old, pinned, url) = (t.id, t.pinned, web::current_url(t.id).unwrap_or_else(|| t.url.clone()));
        if self.open_tab_in(Some(url), persona, false, tx) && !pinned {
            close_id(self, old);
            if self.several_personas() {
                let p = self.persona(persona);
                let (pid, name) = (p.id.clone(), p.label());
                self.set_status_for_persona(tr_with("persona.opened_in", &[("persona", &name)]), Kind::Done, Some(pid), tx);
            }
            return true;
        }
        false
    }

    /// Opens `url` (or the current page when None) in `persona_name`. When `close_current` is true,
    /// closes the previous tab once the new one opens ("move this tab to Personal").
    pub fn open_in_persona(&mut self, persona_name: &str, url: Option<String>, close_current: bool, tx: &mut Tx) -> String {
        let Some(target) = self.persona_by_name(persona_name).cloned() else {
            self.shared.loading.store(self.active_tab().is_some_and(Tab::loading), Ordering::Relaxed);
            return format!("error: there is no persona “{persona_name}”");
        };
        let label = target.label();
        let active = self.active_tab().cloned();
        let explicit_url = url.is_some();
        let target_url = match url {
            Some(u) => u,
            None => match &active {
                Some(t) => web::current_url(t.id).unwrap_or_else(|| t.url.clone()),
                None => START.into(),
            },
        };
        if close_current {
            if active.as_ref().is_some_and(|t| t.persona == target.id) {
                if explicit_url {
                    self.navigate(&target_url);
                    return if is_start(&target_url) { format!("opened Start Page in {label}") } else { format!("opened {} in {label}", host_of(&target_url)) };
                }
                self.shared.loading.store(self.active_tab().is_some_and(Tab::loading), Ordering::Relaxed);
                return format!("already in {label}");
            }
            let old = self.active_id();
            if !self.open_tab_in(Some(target_url), &target.id, false, tx) {
                return "error: couldn't open a tab".into();
            }
            if old != 0 {
                close_id(self, old);
            }
            return tr_with("persona.reopened_sign_in", &[("persona", &label)]);
        }
        if !self.open_tab_in(Some(target_url.clone()), &target.id, false, tx) {
            return "error: couldn't open a tab".into();
        }
        if is_start(&target_url) {
            format!("opened Start Page in {label}")
        } else {
            format!("opened {} in {label}", host_of(&target_url))
        }
    }

    /// Switches to `persona_name`'s most recently active tab (or its last tab, or opens a Start
    /// Page tab there if it currently has none).
    pub fn switch_persona(&mut self, persona_name: &str, tx: &mut Tx) -> String {
        let Some(target) = self.persona_by_name(persona_name).cloned() else {
            return format!("error: there is no persona “{persona_name}”");
        };
        let label = target.label();
        let last = self
            .last_tab
            .get(&target.id)
            .and_then(|&id| self.tabs.iter().position(|t| t.id == id && t.persona == target.id))
            .or_else(|| self.tabs.iter().rposition(|t| t.persona == target.id));
        if let Some(idx) = last {
            self.select(idx);
            let title = tab_title(&self.tabs[idx]);
            return format!("switched to {label} ({title})");
        }
        if self.open_tab_in(None, &target.id, false, tx) {
            format!("switched to {label}")
        } else {
            "error: couldn't open a tab".into()
        }
    }

    pub fn quit(&mut self, tx: &mut Tx) {
        self.save_session();
        self.shared.library.lock().unwrap().save();
        tx.quit();
    }

    /// Snapshot of current pins, open tabs, and tab groups for `tabs.json`.
    pub fn session_snapshot(&self) -> session::TabsState {
        let urls: Vec<String> = self
            .tabs
            .iter()
            .map(|t| match web::current_url(t.id) {
                Some(u) if !u.is_empty() && u != "about:blank" => u,
                _ => t.url.clone(),
            })
            .collect();
        let persona_ids: Vec<String> = self.tabs.iter().map(|t| self.persona(&t.persona).id.clone()).collect();
        let entries: Vec<session::TabEntry<'_>> = self
            .tabs
            .iter()
            .zip(urls.iter())
            .zip(persona_ids.iter())
            .map(|((t, url), pid)| session::TabEntry {
                persona: pid.as_str(),
                pinned: t.pinned,
                group: if t.pinned { None } else { t.group.as_deref() },
                url: url.as_str(),
                home_url: &t.home_url,
                title: &t.title,
                icon: &t.icon,
            })
            .collect();
        let mut state = session::TabsState::from_entries(entries.iter().map(|e| session::TabEntry { ..*e }), self.active, self.prefs.restore_tabs);
        state.attach_groups(&self.prefs.personas, &entries, &self.groups, self.prefs.restore_tabs);
        state
    }

    pub fn save_session(&self) {
        if self.ephemeral() || !self.session_ready {
            return;
        }
        let s = self.session_snapshot();
        if s.is_empty() {
            session::clear();
        } else {
            let _ = s.save();
        }
    }

    /// Loads saved groups from `tabs.json` before startup tabs open.
    pub fn restore_groups_from(&mut self, state: &session::TabsState) {
        self.groups = state.restored_groups(&self.prefs.personas);
    }

    /// Aligns `self.groups` with live `self.tabs` after startup restore.
    pub fn reconcile_groups(&mut self) {
        // Ensure any live unpinned tab's group exists in `self.groups` as open.
        for t in &self.tabs {
            if t.pinned {
                continue;
            }
            let Some(name) = t.group.as_deref() else { continue };
            let persona = self.persona(&t.persona).id.clone();
            if !self.groups.iter().any(|g| g.persona == persona && groups::same_name(&g.name, name)) {
                self.groups.push(groups::TabGroup { persona, name: name.to_owned(), open: true, collapsed: false, tabs: Vec::new() });
            }
        }
        for g in &mut self.groups {
            let has_live = self
                .tabs
                .iter()
                .any(|t| !t.pinned && t.persona == g.persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, &g.name)));
            g.open = has_live;
            if !has_live {
                g.collapsed = false;
            }
        }
        self.groups.retain(|g| g.open || !g.tabs.is_empty());
        self.pack_tabs();
        self.sync_tabs();
    }

    /// Populates startup tabs lazily (without creating webviews yet), then materializes only `active`.
    pub fn restore_tabs(&mut self, plan: Vec<session::RestoredTab>, active: usize) {
        let mut icons_to_fetch = Vec::new();
        let mut active_id = None;
        for (i, item) in plan.into_iter().enumerate() {
            let id = self.next_id;
            self.next_id += 1;
            let persona = self.persona(&item.persona).id.clone();
            let icon = if !item.icon.is_empty() {
                item.icon
            } else {
                self.default_icon_for(&persona, &item.url)
            };
            if !icon.is_empty() {
                icons_to_fetch.push(icon.clone());
            }
            if i == active {
                active_id = Some(id);
            }
            self.tabs.push(Tab {
                id,
                persona,
                group: if item.pinned { None } else { item.group },
                url: item.url,
                home_url: item.home_url,
                title: item.title,
                pinned: item.pinned,
                loaded: false,
                icon,
                zoom: 1.0,
                ..Tab::default()
            });
        }
        if self.tabs.is_empty() {
            let id = self.next_id;
            self.next_id += 1;
            let persona = self.prefs.first_persona().id.clone();
            self.tabs.push(Tab { id, persona, url: START.into(), zoom: 1.0, ..Tab::default() });
        }
        for icon in icons_to_fetch {
            self.want_icon(&icon);
        }
        self.reconcile_groups();
        let at = active_id
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
            .unwrap_or_else(|| active.min(self.tabs.len().saturating_sub(1)));
        self.select(at);
        self.session_ready = true;
        self.save_session();
    }

    // ── Tabs ──────────────────────────────────────────────

    /// Materializes the webview for tab `index` if it hasn't been created yet.
    fn ensure_loaded(&mut self, index: usize) -> bool {
        let Some(t) = self.tabs.get(index) else { return false };
        if t.loaded {
            return true;
        }
        let (id, url, persona) = (t.id, t.url.clone(), self.persona(&t.persona).clone());
        match web::create(id, &url, &persona, &self.shared) {
            Ok(()) => {
                if let Some(t) = self.tabs.get_mut(index) {
                    t.loaded = true;
                    t.line.start(web::progress(id));
                }
                true
            }
            Err(_) => {
                self.shared.loading.store(false, Ordering::Relaxed);
                false
            }
        }
    }

    /// Opens a tab in the active tab's persona.
    pub fn open_tab(&mut self, url: Option<String>, focus_address: bool, tx: &mut Tx) {
        let persona = self.active_persona();
        self.open_tab_in(url, &persona, focus_address, tx);
    }

    /// Opens a tab in `persona`, after that persona's last tab, so each persona's tabs stay together
    /// in the order the personas are listed. False if WebKit couldn't make its page.
    pub fn open_tab_in(&mut self, url: Option<String>, persona: &str, focus_address: bool, tx: &mut Tx) -> bool {
        self.open_tab_with(url, persona, None, None, None, focus_address, tx)
    }

    /// Creates a tab (and its WebView when running) without selecting or saving yet.
    fn spawn_tab(
        &mut self,
        url: Option<String>,
        persona: &str,
        group: Option<String>,
        title: Option<String>,
        icon: Option<String>,
        tx: &mut Tx,
    ) -> Option<u64> {
        let url = url.map(|u| agent::normalize_url(&u)).unwrap_or_else(|| START.into());
        let persona = self.persona(persona).clone();
        let id = self.next_id;
        self.next_id += 1;
        #[cfg(test)]
        let headless = self.allow_headless_tabs && self.shared.app.get().is_none();
        #[cfg(not(test))]
        let headless = false;
        if !headless {
            if let Err(e) = web::create(id, &url, &persona, &self.shared) {
                // The assistant marked the page loading when it asked for this tab.
                self.shared.loading.store(self.active_tab().is_some_and(Tab::loading), Ordering::Relaxed);
                self.set_status(tr_with("status.tab_failed", &[("error", &e)]), Kind::Error, tx);
                return None;
            }
        }
        let group = group.map(|g| g.trim().to_owned()).filter(|g| !g.is_empty()).map(|g| {
            if let Some(existing) = self.groups.iter_mut().find(|e| e.persona == persona.id && groups::same_name(&e.name, &g)) {
                existing.open = true;
                existing.name.clone()
            } else {
                self.groups.push(groups::TabGroup { persona: persona.id.clone(), name: g.clone(), open: true, collapsed: false, tabs: Vec::new() });
                g
            }
        });
        let icon = icon.unwrap_or_default();
        if !icon.is_empty() {
            self.want_icon(&icon);
        }
        let mut tab = Tab {
            id,
            persona: persona.id.clone(),
            group,
            url,
            title: title.unwrap_or_default(),
            loaded: !headless,
            icon,
            zoom: 1.0,
            ..Tab::default()
        };
        if !headless {
            tab.line.start(web::progress(id));
        }
        let at = self.insert_index(&persona.id);
        self.tabs.insert(at, tab);
        Some(id)
    }

    /// Opens a tab in `persona`, optionally inside a tab group and with pre-populated title/icon
    /// (for session and group restore).
    pub fn open_tab_with(
        &mut self,
        url: Option<String>,
        persona: &str,
        group: Option<String>,
        title: Option<String>,
        icon: Option<String>,
        focus_address: bool,
        tx: &mut Tx,
    ) -> bool {
        let Some(id) = self.spawn_tab(url, persona, group, title, icon, tx) else {
            return false;
        };
        self.pack_tabs();
        let at = self.tabs.iter().position(|t| t.id == id).unwrap_or(0);
        self.select(at);
        self.save_session();
        if focus_address {
            self.focus_address(tx);
        }
        true
    }

    /// Keeps `self.tabs` ordered by persona, and within each persona keeps pins first, then each
    /// open group's tabs contiguous (in `self.groups` order), then loose tabs, keeping `self.active`
    /// on the same tab.
    fn pack_tabs(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        let active_id = self.active_id();
        let old = std::mem::take(&mut self.tabs);
        let mut used = vec![false; old.len()];
        let mut ordered = Vec::with_capacity(old.len());
        let persona_ids: Vec<String> = self.prefs.personas.iter().map(|p| p.id.clone()).collect();
        for pid in &persona_ids {
            for (i, t) in old.iter().enumerate() {
                if !used[i] && t.pinned && self.persona(&t.persona).id == *pid {
                    used[i] = true;
                    ordered.push(t.clone());
                }
            }
            for g in self.groups.iter().filter(|g| g.open && g.persona == *pid) {
                for (i, t) in old.iter().enumerate() {
                    if !used[i]
                        && !t.pinned
                        && self.persona(&t.persona).id == *pid
                        && t.group.as_deref().is_some_and(|n| groups::same_name(n, &g.name))
                    {
                        used[i] = true;
                        ordered.push(t.clone());
                    }
                }
            }
            for (i, t) in old.iter().enumerate() {
                if !used[i] && self.persona(&t.persona).id == *pid {
                    used[i] = true;
                    ordered.push(t.clone());
                }
            }
        }
        for (i, t) in old.into_iter().enumerate() {
            if !used[i] {
                ordered.push(t);
            }
        }
        self.tabs = ordered;
        if let Some(i) = self.tabs.iter().position(|t| t.id == active_id) {
            self.active = i;
        }
    }

    /// Drops open groups that no longer have any live tabs (after closing or moving individual tabs).
    fn prune_empty_open_groups(&mut self) {
        self.groups.retain(|g| {
            if !g.open {
                return !g.tabs.is_empty();
            }
            self.tabs
                .iter()
                .any(|t| t.persona == g.persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, &g.name)))
        });
    }

    // ── Tab groups ────────────────────────────────────────

    /// Whether the top tab strip should show even with a single open tab (because there is a group
    /// capsule to display).
    pub fn has_strip_groups(&self) -> bool {
        let active_persona = self.active_persona();
        self.groups.iter().any(|g| g.open || g.persona == active_persona)
    }

    /// Creates or adds tabs to a named group inside their persona. `indices` is 0-based; `None`
    /// groups the active tab.
    pub fn group_tabs(&mut self, name: &str, indices: Option<&[usize]>, tx: &mut Tx) -> String {
        let name = name.trim();
        if name.is_empty() {
            return "error: give the group a name".into();
        }
        let targets: Vec<usize> = match indices {
            Some(list) if !list.is_empty() => {
                let mut seen = Vec::new();
                for &idx in list {
                    if idx >= self.tabs.len() {
                        return format!("error: there is no tab {}", idx + 1);
                    }
                    if !seen.contains(&idx) {
                        seen.push(idx);
                    }
                }
                seen
            }
            _ => {
                if self.tabs.is_empty() {
                    return "error: there are no open tabs".into();
                }
                vec![self.active]
            }
        };
        let persona = self.persona(&self.tabs[targets[0]].persona).id.clone();
        if targets.iter().any(|&i| self.tabs[i].pinned) {
            return "error: pinned tabs can't be added to a group".into();
        }
        if targets.iter().any(|&i| self.persona(&self.tabs[i].persona).id != persona) {
            return "error: a tab group belongs to one persona; those tabs are in different personas".into();
        }
        let target_ids: Vec<u64> = targets.iter().map(|&i| self.tabs[i].id).collect();
        let active_id = self.active_id();

        let (canonical, reopen_saved) = if let Some(g) = self.groups.iter_mut().find(|g| g.persona == persona && groups::same_name(&g.name, name)) {
            let saved = if !g.open { g.tabs.clone() } else { Vec::new() };
            g.open = true;
            g.collapsed = false;
            (g.name.clone(), saved)
        } else {
            self.groups.push(groups::TabGroup { persona: persona.clone(), name: name.to_owned(), open: true, collapsed: false, tabs: Vec::new() });
            (name.to_owned(), Vec::new())
        };

        // If adding to a previously closed group, reopen its saved tabs too so none are lost.
        for saved in reopen_saved {
            let _ = self.spawn_group_tab(&saved, &persona, &canonical, tx);
        }
        for t in &mut self.tabs {
            if target_ids.contains(&t.id) {
                t.group = Some(canonical.clone());
            }
        }
        self.prune_empty_open_groups();
        self.pack_tabs();
        if let Some(i) = self.tabs.iter().position(|t| t.id == active_id) {
            self.select(i);
        } else {
            self.sync_tabs();
        }
        self.save_session();

        if target_ids.len() == 1 {
            let title = self.tabs.iter().find(|t| t.id == target_ids[0]).map(tab_title).unwrap_or_default();
            format!("put \"{title}\" in group \"{canonical}\"")
        } else {
            format!("grouped {} tabs as \"{canonical}\"", target_ids.len())
        }
    }

    /// Adds one tab (by id) to an existing group in the tab's own persona.
    pub fn add_tab_to_group(&mut self, tab_id: u64, group_name: &str, tx: &mut Tx) {
        if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
            self.group_tabs(group_name, Some(&[idx]), tx);
        }
    }

    /// Returns the first unused default group name in `persona` ("Group", "Group 2", …).
    fn next_default_group_name(&self, persona: &str) -> String {
        let base = tr("group.default_name");
        if !self.groups.iter().any(|g| g.persona == persona && groups::same_name(&g.name, base)) {
            return base.to_owned();
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base} {n}");
            if !self.groups.iter().any(|g| g.persona == persona && groups::same_name(&g.name, &candidate)) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Creates a new tab group containing `tab_id` and immediately opens inline rename so the user
    /// can type its name (as in Chrome).
    pub fn create_group_for_tab(&mut self, tab_id: u64, tx: &mut Tx) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        if self.tabs[idx].pinned {
            return;
        }
        let persona = self.persona(&self.tabs[idx].persona).id.clone();
        let name = self.next_default_group_name(&persona);
        let _ = self.group_tabs(&name, Some(&[idx]), tx);
        self.start_rename_group(&persona, &name, tx);
    }

    /// Whether the inline rename editor is currently open for `(persona, name)`.
    pub fn is_renaming_group(&self, persona: &str, name: &str) -> bool {
        self.group_rename.as_ref().is_some_and(|(_, p, n)| p == persona && groups::same_name(n, name))
    }

    /// Opens the inline rename editor for `(persona, name)` with its name selected.
    pub fn start_rename_group(&mut self, persona: &str, name: &str, tx: &mut Tx) {
        let Some(canonical) = self
            .groups
            .iter()
            .find(|g| g.persona == persona && groups::same_name(&g.name, name))
            .map(|g| g.name.clone())
        else {
            return;
        };
        // In collapsed rail mode there is no room for an inline name field; expand the sidebar so
        // the user can type the group's name right in its header row.
        if self.prefs.layout == "side" && !self.prefs.sidebar {
            self.set_pref("sidebar", json!(true), tx);
        }
        self.group_rename_seq += 1;
        let seq = self.group_rename_seq;
        self.group_rename = Some((seq, persona.to_owned(), canonical.clone()));
        self.group_rename_edit = TextEdit::new(&canonical);
        let len = self.group_rename_edit.text.len();
        self.group_rename_edit.set_selection(0, len);
        web::focus_chrome();
        tx.focus_when_shown("group-rename", false);
        tx.select_all_text("group-rename");
    }

    /// Renames a group inside `persona`. Returns false if `new_name` is empty or already taken by
    /// another group in the same persona.
    pub fn rename_group(&mut self, persona: &str, old_name: &str, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.groups.iter().any(|g| g.persona == persona && !groups::same_name(&g.name, old_name) && groups::same_name(&g.name, trimmed)) {
            return false;
        }
        let Some(g) = self.groups.iter_mut().find(|g| g.persona == persona && groups::same_name(&g.name, old_name)) else {
            return false;
        };
        if g.name == trimmed {
            return true;
        }
        g.name = trimmed.to_owned();
        for t in &mut self.tabs {
            if t.persona == persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, old_name)) {
                t.group = Some(trimmed.to_owned());
            }
        }
        self.sync_tabs();
        self.save_session();
        true
    }

    /// Commits the active inline group rename and returns focus to the page.
    pub fn commit_rename_group(&mut self, tx: &mut Tx) {
        let Some((_, persona, old_name)) = self.group_rename.take() else { return };
        let next = self.group_rename_edit.text.clone();
        self.rename_group(&persona, &old_name, &next);
        tx.blur();
        web::focus_page(self.active_id());
    }

    /// Cancels the active inline group rename without changing the group's name.
    pub fn cancel_rename_group(&mut self, tx: &mut Tx) {
        if self.group_rename.take().is_some() {
            tx.blur();
            web::focus_page(self.active_id());
        }
    }

    fn group_rename_key(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        match ev.key {
            Key::Enter => {
                self.commit_rename_group(tx);
                true
            }
            Key::Escape => {
                self.cancel_rename_group(tx);
                true
            }
            _ => false,
        }
    }

    /// Opens a fresh Start Page tab inside an open group and focuses the address bar.
    pub fn new_tab_in_group(&mut self, persona: &str, name: &str, tx: &mut Tx) {
        let Some(canonical) = self
            .groups
            .iter_mut()
            .find(|g| g.persona == persona && groups::same_name(&g.name, name))
            .map(|g| {
                g.collapsed = false;
                g.name.clone()
            })
        else {
            return;
        };
        self.open_tab_with(None, persona, Some(canonical), None, None, true, tx);
    }

    /// Removes one tab (by id) from its group, leaving it open as a loose tab.
    pub fn remove_tab_from_group(&mut self, tab_id: u64) {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab_id) else { return };
        if t.group.take().is_none() {
            return;
        }
        self.prune_empty_open_groups();
        self.pack_tabs();
        self.sync_tabs();
        self.save_session();
    }

    /// Toggles visual collapse/expand on an open group.
    pub fn toggle_group_collapsed(&mut self, persona: &str, name: &str) {
        if let Some(g) = self.groups.iter_mut().find(|g| g.persona == persona && g.open && groups::same_name(&g.name, name)) {
            g.collapsed = !g.collapsed;
            self.save_session();
        }
    }

    /// Deletes a group explicitly: a closed group is removed; an open group is removed and its
    /// live tabs become loose tabs.
    pub fn delete_group(&mut self, persona: &str, name: &str) {
        let before = self.groups.len();
        self.groups.retain(|g| !(g.persona == persona && groups::same_name(&g.name, name)));
        if self.groups.len() == before {
            return;
        }
        if self.is_renaming_group(persona, name) {
            self.group_rename = None;
        }
        for t in &mut self.tabs {
            if t.persona == persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, name)) {
                t.group = None;
            }
        }
        self.pack_tabs();
        self.sync_tabs();
        self.save_session();
    }

    /// Opens a saved group (restoring its tabs and adding them to its persona's open tabs), or
    /// focuses it if already open. Returns `(tab_count, was_already_open)`.
    pub fn open_group(&mut self, persona: &str, name: &str, tx: &mut Tx) -> Result<(usize, bool), String> {
        let Some(gi) = self.groups.iter().position(|g| g.persona == persona && groups::same_name(&g.name, name)) else {
            return Err(format!("error: no tab group named \"{name}\""));
        };
        let canonical = self.groups[gi].name.clone();
        if self.groups[gi].open {
            self.groups[gi].collapsed = false;
            let count = self
                .tabs
                .iter()
                .filter(|t| t.persona == persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, &canonical)))
                .count();
            if let Some(first) = self
                .tabs
                .iter()
                .position(|t| t.persona == persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, &canonical)))
            {
                self.select(first);
            }
            self.save_session();
            return Ok((count, true));
        }

        let saved = self.groups[gi].tabs.clone();
        if saved.is_empty() {
            return Err(format!("error: group \"{canonical}\" has no saved tabs"));
        }
        let mut opened_ids = Vec::new();
        for tab in &saved {
            if let Some(id) = self.spawn_group_tab(tab, persona, &canonical, tx) {
                opened_ids.push(id);
            }
        }
        if opened_ids.is_empty() {
            return Err(format!("error: couldn't open tabs for group \"{canonical}\""));
        }
        if let Some(g) = self.groups.iter_mut().find(|g| g.persona == persona && groups::same_name(&g.name, &canonical)) {
            g.open = true;
            g.collapsed = false;
        }
        self.pack_tabs();
        if let Some(first) = self.tabs.iter().position(|t| t.id == opened_ids[0]) {
            self.select(first);
        } else {
            self.sync_tabs();
        }
        self.save_session();
        Ok((opened_ids.len(), false))
    }

    /// Spawns one restored tab for a group without selecting or saving mid-batch.
    fn spawn_group_tab(&mut self, saved: &groups::SavedTab, persona: &str, group: &str, tx: &mut Tx) -> Option<u64> {
        let url = groups::restorable_url(&saved.url).unwrap_or_else(|| START.into());
        let title = (!saved.title.is_empty()).then(|| saved.title.clone());
        let icon = (!saved.icon.is_empty()).then(|| saved.icon.clone());
        self.spawn_tab(Some(url), persona, Some(group.to_owned()), title, icon, tx)
    }

    /// Closes an open group: snapshots its live tabs into the group, closes those tabs, and keeps
    /// the group as a closed row so it can be reopened later.
    pub fn close_group(&mut self, persona: &str, name: &str, tx: &mut Tx) -> Option<usize> {
        let gi = self.groups.iter().position(|g| g.persona == persona && groups::same_name(&g.name, name))?;
        let canonical = self.groups[gi].name.clone();
        if !self.groups[gi].open {
            return Some(self.groups[gi].tabs.len());
        }
        let members: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.persona == persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, &canonical)))
            .map(|t| t.id)
            .collect();
        if members.is_empty() {
            self.groups[gi].open = false;
            self.groups[gi].collapsed = false;
            self.save_session();
            return Some(self.groups[gi].tabs.len());
        }
        let saved: Vec<groups::SavedTab> = self
            .tabs
            .iter()
            .filter(|t| members.contains(&t.id))
            .filter_map(|t| {
                let url = match web::current_url(t.id) {
                    Some(u) if !u.is_empty() && u != "about:blank" => u,
                    _ => t.url.clone(),
                };
                session::clean_open_tab(&url, &t.title, &t.icon, None)
            })
            .collect();
        let saved_count = saved.len();

        // If every remaining tab would be gone (or only unloaded pins would remain), open a fresh
        // loose Start Page tab first so closing the group never leaves the window tabless or
        // force-loads a sleeping pin.
        let has_other_live = self.tabs.iter().any(|t| !members.contains(&t.id) && (!t.pinned || t.loaded));
        if !has_other_live && self.spawn_tab(None, persona, None, None, None, tx).is_none() {
            return None;
        }

        if let Some(g) = self.groups.iter_mut().find(|g| g.persona == persona && groups::same_name(&g.name, &canonical)) {
            g.tabs = saved;
            g.open = false;
            g.collapsed = false;
        }
        let active_id = self.active_id();
        let active_was_closed = members.contains(&active_id);
        let mut mic_closed = false;
        self.tabs.retain(|t| {
            if members.contains(&t.id) {
                if self.tab_drag.is_some_and(|g| g.id == t.id) {
                    self.tab_drag = None;
                }
                if t.loaded {
                    web::remove(t.id);
                }
                mic_closed |= t.capture.microphone;
                false
            } else {
                true
            }
        });
        if mic_closed {
            self.shared.ui(|ui, tx| ui.sync_page_mic(tx));
        }
        if active_was_closed {
            let next = self
                .tabs
                .iter()
                .position(|t| !t.pinned && t.persona == persona)
                .or_else(|| self.tabs.iter().position(|t| !t.pinned))
                .or_else(|| self.tabs.iter().position(|t| t.loaded))
                .unwrap_or_else(|| self.active.min(self.tabs.len().saturating_sub(1)));
            self.select(next);
        } else if let Some(i) = self.tabs.iter().position(|t| t.id == active_id) {
            self.active = i;
            self.sync_tabs();
        }
        self.save_session();
        Some(saved_count)
    }

    /// Resolves a spoken name for `open_group(name)` (active persona's groups > personas > groups
    /// elsewhere) and reports clearly what it opened.
    pub fn open_group_by_name(&mut self, query: &str, tx: &mut Tx) -> String {
        let active_persona = self.active_persona();
        let several = self.several_personas();
        match groups::resolve_open(query, &active_persona, &self.prefs.personas, &self.groups) {
            groups::OpenTarget::ActivePersonaGroup { persona, name } => {
                let plabel = self.persona(&persona).label();
                match self.open_group(&persona, &name, tx) {
                    Ok((n, already_open)) => {
                        let verb = if already_open { "switched to group" } else { "opened group" };
                        let unit = if n == 1 { "tab" } else { "tabs" };
                        if several {
                            format!("{verb} \"{name}\" ({n} {unit}) in {plabel}")
                        } else {
                            format!("{verb} \"{name}\" ({n} {unit})")
                        }
                    }
                    Err(e) => e,
                }
            }
            groups::OpenTarget::Persona { id, label } => {
                if let Some(i) = self.tabs.iter().position(|t| self.persona(&t.persona).id == id) {
                    self.select(i);
                    format!("opened persona \"{label}\"")
                } else if self.open_tab_in(None, &id, false, tx) {
                    format!("opened persona \"{label}\"")
                } else {
                    format!("error: couldn't open a tab in persona \"{label}\"")
                }
            }
            groups::OpenTarget::OtherPersonaGroup { persona, persona_label, name } => match self.open_group(&persona, &name, tx) {
                Ok((n, already_open)) => {
                    let verb = if already_open { "switched to group" } else { "opened group" };
                    let unit = if n == 1 { "tab" } else { "tabs" };
                    format!("{verb} \"{name}\" ({n} {unit}) in {persona_label}")
                }
                Err(e) => e,
            },
            groups::OpenTarget::Ambiguous { matches } => {
                format!("error: \"{query}\" matches several: {}. Ask the user which one.", matches.join(", "))
            }
            groups::OpenTarget::NotFound => format!("error: no group or persona named \"{query}\""),
        }
    }

    /// Resolves a spoken name for `close_group(name)` and closes that group while keeping it saved.
    pub fn close_group_by_name(&mut self, query: &str, tx: &mut Tx) -> String {
        let active_persona = self.active_persona();
        match groups::resolve_close(query, &active_persona, &self.prefs.personas, &self.groups) {
            groups::CloseTarget::Group { persona, name } => {
                let already_closed = self
                    .groups
                    .iter()
                    .find(|g| g.persona == persona && groups::same_name(&g.name, &name))
                    .is_some_and(|g| !g.open);
                if already_closed {
                    let n = self
                        .groups
                        .iter()
                        .find(|g| g.persona == persona && groups::same_name(&g.name, &name))
                        .map_or(0, |g| g.tabs.len());
                    let unit = if n == 1 { "tab" } else { "tabs" };
                    return format!("group \"{name}\" is already closed ({n} {unit} saved)");
                }
                match self.close_group(&persona, &name, tx) {
                    Some(n) => {
                        let unit = if n == 1 { "tab" } else { "tabs" };
                        format!("closed group \"{name}\" (saved {n} {unit})")
                    }
                    None => format!("error: couldn't close group \"{name}\""),
                }
            }
            groups::CloseTarget::Ambiguous { matches } => {
                format!("error: \"{query}\" matches several groups: {}. Ask the user which one.", matches.join(", "))
            }
            groups::CloseTarget::NotFound => format!("error: no tab group named \"{query}\""),
        }
    }

    /// Where a new tab of `persona` goes: after the last tab of it or of a persona listed before it.
    fn insert_index(&self, persona: &str) -> usize {
        let rank = |id: &str| self.prefs.personas.iter().position(|p| p.id == id).unwrap_or(0);
        let r = rank(persona);
        self.tabs.iter().rposition(|t| rank(&t.persona) <= r).map_or(0, |i| i + 1)
    }

    /// Where a pin (or newly unpinned tab) of `persona` lands: immediately after `persona`'s
    /// remaining pins, and after all tabs of earlier personas.
    fn pin_boundary(&self, persona: &str) -> usize {
        let rank = |id: &str| self.prefs.personas.iter().position(|p| p.id == id).unwrap_or(0);
        let r = rank(persona);
        self.tabs
            .iter()
            .rposition(|t| {
                let tr = rank(&t.persona);
                tr < r || (tr == r && t.pinned)
            })
            .map_or(0, |i| i + 1)
    }

    /// Pins (`on = true`) or unpins (`on = false`) the tab at `index` inside its own persona.
    pub fn pin_tab(&mut self, index: usize, on: bool) -> Result<String, String> {
        let Some(tab) = self.tabs.get(index) else {
            return Err("no such tab".into());
        };
        let active_id = self.active_id();
        let id = tab.id;
        let persona = self.persona(&tab.persona).id.clone();
        if on {
            if tab.pinned {
                return Ok("already pinned".into());
            }
            let url = web::current_url(id).filter(|u| !u.is_empty() && u != "about:blank").unwrap_or_else(|| tab.url.clone());
            let Some(clean_url) = session::pinnable_url(&url) else {
                return Err("only web pages (http or https) can be pinned".into());
            };
            let pin_count = self.tabs.iter().filter(|t| t.pinned && self.persona(&t.persona).id == persona).count();
            if pin_count >= session::MAX_PINS_PER_PERSONA {
                return Err(format!("this persona already has the maximum of {} pinned tabs", session::MAX_PINS_PER_PERSONA));
            }
            let mut t = self.tabs.remove(index);
            let had_group = t.group.take();
            t.pinned = true;
            t.url = clean_url.clone();
            t.home_url = clean_url;
            if t.icon.is_empty() {
                t.icon = favicon_url(&t.url);
                let icon = t.icon.clone();
                self.want_icon(&icon);
            }
            let at = self.pin_boundary(&persona);
            self.tabs.insert(at, t);
            if had_group.is_some() {
                self.prune_empty_open_groups();
            }
            if let Some(i) = self.tabs.iter().position(|t| t.id == active_id) {
                self.active = i;
            }
            self.sync_tabs();
            self.save_session();
            Ok("pinned the tab".into())
        } else {
            if !tab.pinned {
                return Ok("the tab isn't pinned".into());
            }
            let mut t = self.tabs.remove(index);
            t.pinned = false;
            t.home_url.clear();
            let at = self.pin_boundary(&persona);
            self.tabs.insert(at, t);
            if let Some(i) = self.tabs.iter().position(|t| t.id == active_id) {
                self.active = i;
            }
            self.sync_tabs();
            self.save_session();
            Ok("unpinned the tab".into())
        }
    }

    /// Voice/assistant entry point for `pin_tab(on)`.
    pub fn pin_active(&mut self, on: bool) -> String {
        match self.pin_tab(self.active, on) {
            Ok(msg) => msg,
            Err(e) => format!("error: {e}"),
        }
    }

    /// Returns a pinned tab to its home URL.
    pub fn return_pin_home(&mut self, index: usize) {
        let Some(t) = self.tabs.get(index) else { return };
        if !t.pinned || t.home_url.is_empty() {
            return;
        }
        let home = t.home_url.clone();
        let old_url = t.url.clone();
        let persona = t.persona.clone();
        let id = t.id;
        let loaded = t.loaded;
        let origin_changed = vault::origin_of(&old_url) != vault::origin_of(&home);
        let next_icon = origin_changed.then(|| self.default_icon_for(&persona, &home));
        if loaded {
            if index == self.active {
                self.load(&home);
            } else {
                web::with(id, |v| v.load_url(&home));
                if let Some(t) = self.tabs.get_mut(index) {
                    t.url = home;
                    if let Some(icon) = &next_icon {
                        t.icon = icon.clone();
                    }
                    t.line.start(web::progress(id));
                }
            }
        } else if let Some(t) = self.tabs.get_mut(index) {
            t.url = home;
            if let Some(icon) = &next_icon {
                t.icon = icon.clone();
            }
        }
        if let Some(icon) = &next_icon {
            self.want_icon(icon);
        }
        self.sync_tabs();
        self.save_session();
    }

    /// Context menu for any tab or pin (top strip, sidebar, rail).
    fn tab_context_menu(&mut self, id: u64, at: rune::PointerPress, tx: &mut Tx) {
        let Some(index) = self.tabs.iter().position(|t| t.id == id) else { return };
        let t = &self.tabs[index];
        let persona = self.persona(&t.persona).id.clone();
        let url = web::current_url(t.id).filter(|u| !u.is_empty() && u != "about:blank").unwrap_or_else(|| t.url.clone());
        let mut menu = rune::PopupMenu::new();
        let mut group_targets: Vec<String> = Vec::new();
        if t.pinned {
            menu = menu.item(rune::PopupItem::new("unpin", tr("tab.unpin")));
            if !t.home_url.is_empty() && url != t.home_url {
                menu = menu.item(rune::PopupItem::new("home", tr("tab.return_home")));
            }
            if t.loaded {
                menu = menu.separator().item(rune::PopupItem::new("unload", tr("tab.unload")));
            }
        } else {
            let pin_count = self.tabs.iter().filter(|tab| tab.pinned && self.persona(&tab.persona).id == persona).count();
            let can_pin = session::pinnable_url(&url).is_some() && pin_count < session::MAX_PINS_PER_PERSONA;
            menu = menu.item(rune::PopupItem::new("pin", tr("tab.pin")).enabled(can_pin));
            group_targets = self
                .groups
                .iter()
                .filter(|g| g.persona == persona && !t.group.as_deref().is_some_and(|n| groups::same_name(n, &g.name)))
                .map(|g| g.name.clone())
                .collect();
            if group_targets.is_empty() {
                menu = menu.item(rune::PopupItem::new("new-group", tr("group.add_to_new")));
            } else {
                let items: Vec<rune::PopupItem> = group_targets
                    .iter()
                    .enumerate()
                    .map(|(i, name)| rune::PopupItem::new(format!("add:{i}"), name.clone()))
                    .collect();
                let sub = rune::PopupMenu::new().item(rune::PopupItem::new("new-group", tr("group.new"))).separator().items(items);
                menu = menu.submenu(tr("group.add_to"), sub);
            }
            if t.group.is_some() {
                menu = menu.item(rune::PopupItem::new("ungroup", tr("group.remove_tab")));
            }
            menu = menu.separator().item(rune::PopupItem::new("close", tr("menu.close_tab")));
        }
        tx.popup_menu(menu, at, move |ui: &mut Ui, picked, tx| {
            let Some(idx) = ui.tabs.iter().position(|t| t.id == id) else { return };
            match picked {
                Some("pin") => {
                    let _ = ui.pin_tab(idx, true);
                }
                Some("unpin") => {
                    let _ = ui.pin_tab(idx, false);
                }
                Some("home") => ui.return_pin_home(idx),
                Some("new-group") => ui.create_group_for_tab(id, tx),
                Some("ungroup") => ui.remove_tab_from_group(id),
                Some(p) if p.starts_with("add:") => {
                    if let Some(name) = p.strip_prefix("add:").and_then(|i| i.parse::<usize>().ok()).and_then(|i| group_targets.get(i)) {
                        ui.add_tab_to_group(id, name, tx);
                    }
                }
                Some("unload") | Some("close") => ui.close(idx),
                _ => {}
            }
        });
    }

    pub fn select(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let changed = self.active != index;
        self.active = index;
        self.ensure_loaded(index);
        let id = self.tabs[index].id;
        let pid = self.persona(&self.tabs[index].persona).id.clone();
        self.last_tab.insert(pid, id);
        if self.tabs[index].persona != self.favorites_of {
            self.refresh_favorites();
        }
        web::show(id);
        // Like Safari, switching tabs leaves the address field for the new tab's page.
        if self.addr_focus {
            self.end_address();
        }
        web::focus_page(id);
        self.shared.loading.store(self.tabs[index].loading(), Ordering::Relaxed);
        self.sync_tabs();
        if changed {
            self.save_session();
        }
    }

    /// If `tab` was the last live tab in `(persona, group_name)`, transitions the group to closed
    /// with `tab` saved so closing tabs never silently deletes a group (deletion stays explicit).
    fn archive_if_last_in_group(&mut self, persona: &str, group_name: &str, tab: &Tab) {
        let has_other = self
            .tabs
            .iter()
            .any(|t| t.id != tab.id && t.persona == persona && t.group.as_deref().is_some_and(|n| groups::same_name(n, group_name)));
        if has_other {
            return;
        }
        if let Some(g) = self.groups.iter_mut().find(|g| g.persona == persona && g.open && groups::same_name(&g.name, group_name)) {
            let url = match web::current_url(tab.id) {
                Some(u) if !u.is_empty() && u != "about:blank" => u,
                _ => tab.url.clone(),
            };
            if let Some(saved) = session::clean_open_tab(&url, &tab.title, &tab.icon, None) {
                g.tabs = vec![saved];
                g.open = false;
                g.collapsed = false;
            }
        }
        self.prune_empty_open_groups();
    }

    pub fn close(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs[index].pinned {
            // ⌘W on a pin leaves it and unloads its page; the pin stays.
            let id = self.tabs[index].id;
            let persona = self.tabs[index].persona.clone();
            let had_mic = self.tabs[index].capture.microphone;
            if self.tabs[index].loaded {
                web::remove(id);
            }
            let t = &mut self.tabs[index];
            t.loaded = false;
            if !t.home_url.is_empty() && t.url != t.home_url {
                t.url = t.home_url.clone();
                t.title.clear();
                t.icon = favicon_url(&t.home_url);
            }
            t.line = load::Line::default();
            t.login = false;
            t.zoom = 1.0;
            t.capture = Capture::default();
            if had_mic {
                self.shared.ui(|ui, tx| ui.sync_page_mic(tx));
            }
            if index == self.active {
                let next = self
                    .tabs
                    .iter()
                    .enumerate()
                    .find(|(i, t)| *i != index && !t.pinned && t.persona == persona)
                    .or_else(|| self.tabs.iter().enumerate().find(|(i, t)| *i != index && !t.pinned))
                    .or_else(|| self.tabs.iter().enumerate().find(|(i, t)| *i != index && t.loaded))
                    .map(|(i, _)| i);
                if let Some(next) = next {
                    self.select(next);
                } else {
                    let new_id = self.next_id;
                    self.next_id += 1;
                    let at = self.insert_index(&persona);
                    self.tabs.insert(at, Tab { id: new_id, persona, url: START.into(), zoom: 1.0, ..Tab::default() });
                    self.select(at);
                }
            }
            self.sync_tabs();
            self.save_session();
            return;
        }

        let has_other_unpinned = self.tabs.iter().enumerate().any(|(i, t)| i != index && !t.pinned);
        let has_loaded_pin = self.tabs.iter().enumerate().any(|(i, t)| i != index && t.pinned && t.loaded);
        if !has_other_unpinned && !has_loaded_pin {
            let snapshot = self.tabs[index].clone();
            if let Some(gname) = snapshot.group.as_deref() {
                self.archive_if_last_in_group(&snapshot.persona, gname, &snapshot);
            }
            if index == self.active {
                self.load(START);
            }
            if let Some(t) = self.tabs.get_mut(index) {
                t.url = START.into();
                t.title.clear();
                t.icon.clear();
                t.login = false;
                t.group = None;
            }
            if snapshot.group.is_some() {
                self.prune_empty_open_groups();
            }
            self.sync_tabs();
            self.save_session();
            return;
        }
        let closed = self.tabs.remove(index);
        if self.tab_drag.is_some_and(|g| g.id == closed.id) {
            self.tab_drag = None;
        }
        {
            let mut pending = self.shared.pending_fill.lock().unwrap();
            if pending.as_ref().is_some_and(|p| p.tab_id == closed.id) {
                *pending = None;
            }
        }
        if let Some(gname) = closed.group.as_deref() {
            self.archive_if_last_in_group(&closed.persona, gname, &closed);
        }
        if closed.loaded {
            web::remove(closed.id);
        }
        if closed.capture.microphone {
            // Its webview is gone without saying so; resume listening if it was the last holder.
            self.shared.ui(|ui, tx| ui.sync_page_mic(tx));
        }
        let next = if index == self.active {
            let candidate = if self.active >= self.tabs.len() { self.active.saturating_sub(1) } else { self.active };
            if self.tabs.get(candidate).is_some_and(|t| t.pinned && !t.loaded) {
                self.tabs
                    .iter()
                    .enumerate()
                    .find(|(_, t)| !t.pinned)
                    .or_else(|| self.tabs.iter().enumerate().find(|(_, t)| t.loaded))
                    .map(|(i, _)| i)
                    .unwrap_or(candidate)
            } else {
                candidate
            }
        } else if index < self.active {
            self.active.saturating_sub(1)
        } else {
            self.active
        };
        self.select(next.min(self.tabs.len() - 1));
        self.save_session();
    }

    /// Moves the tab at `from` to `to`, keeping `active` on the same tab.
    pub fn move_tab(&mut self, from: usize, to: usize) {
        let n = self.tabs.len();
        if from >= n || to >= n || from == to {
            return;
        }
        let active_id = self.active_id();
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        if let Some(i) = self.tabs.iter().position(|t| t.id == active_id) {
            self.active = i;
        }
        self.sync_tabs();
    }

    /// Handles pointer drag on tab `id`, reordering `self.tabs` live as the pointer crosses
    /// neighboring slots and sliding siblings aside smoothly.
    fn drag_tab(&mut self, id: u64, horizontal: bool, gap: f32, d: &Drag, tx: &mut Tx) {
        const THRESHOLD: f32 = 4.0;
        match d.phase {
            Phase::Down => {
                let Some(origin) = self.tabs.iter().position(|t| t.id == id) else { return };
                if self.active != origin {
                    self.select(origin);
                }
                let pitch = (if horizontal { d.w } else { d.h } + gap).max(1.0);
                self.tab_drag = Some(TabDrag { id, origin, horizontal, active: false, offset: 0.0, pitch });
            }
            Phase::Move => {
                let Some(mut drag) = self.tab_drag.filter(|g| g.id == id) else { return };
                let Some(current) = self.tabs.iter().position(|t| t.id == id) else {
                    self.tab_drag = None;
                    return;
                };
                let n = self.tabs.len();
                if n <= 1 {
                    return;
                }
                let travel = if drag.horizontal { d.dx } else { d.dy };
                if !drag.active {
                    if travel.abs() < THRESHOLD {
                        return;
                    }
                    drag.active = true;
                }
                // A tab stays in its persona's section and its own bucket (pins among pins, a
                // group's tabs within that group, loose tabs among loose tabs).
                let persona = self.tabs[current].persona.clone();
                let pinned = self.tabs[current].pinned;
                let group = self.tabs[current].group.clone();
                let same_bucket = |t: &Tab| t.persona == persona && t.pinned == pinned && t.group == group;
                let lo = self.tabs.iter().position(same_bucket).unwrap_or(0);
                let hi = self.tabs.iter().rposition(same_bucket).unwrap_or(n - 1);
                let span = (hi - lo) as f32 * drag.pitch;
                let pos = ((drag.origin.saturating_sub(lo)) as f32 * drag.pitch + travel).clamp(0.0, span);
                let target = lo + (pos / drag.pitch).round().clamp(0.0, (hi - lo) as f32) as usize;
                if target != current {
                    self.move_tab(current, target);
                    // Animate the neighbor tab sliding into the vacated slot; the dragged tab
                    // itself uses instant frame/offset motion so it stays glued under the pointer.
                    tx.animated();
                } else {
                    tx.instant();
                }
                drag.offset = pos - (target - lo) as f32 * drag.pitch;
                self.tab_drag = Some(drag);
            }
            Phase::Up => {
                let Some(drag) = self.tab_drag.take() else { return };
                if drag.id != id {
                    return;
                }
                let Some(current) = self.tabs.iter().position(|t| t.id == id) else { return };
                if d.cancelled() {
                    let persona = self.tabs[current].persona.clone();
                    let pinned = self.tabs[current].pinned;
                    let lo = self.tabs.iter().position(|t| t.persona == persona && t.pinned == pinned).unwrap_or(0);
                    let hi = self.tabs.iter().rposition(|t| t.persona == persona && t.pinned == pinned).unwrap_or(self.tabs.len().saturating_sub(1));
                    let target = drag.origin.clamp(lo, hi);
                    self.move_tab(current, target);
                    tx.animated();
                } else if drag.active {
                    tx.animated();
                    if current != drag.origin {
                        self.save_session();
                    }
                }
            }
        }
    }

    /// Publishes the tabs and closed groups to the agent.
    pub fn sync_tabs(&mut self) {
        let active_persona_id = self.active_persona();
        let list = self
            .tabs
            .iter()
            .map(|t| agent::TabInfo {
                title: t.title.clone(),
                url: t.url.clone(),
                persona: self.persona(&t.persona).label(),
                pinned: t.pinned,
                group: if t.pinned { None } else { t.group.clone() },
            })
            .collect();
        *self.shared.tabs.lock().unwrap() = (list, self.active);
        let closed_groups = self
            .groups
            .iter()
            .filter(|g| !g.open)
            .map(|g| agent::ClosedGroupSummary {
                name: g.name.clone(),
                persona: self.persona(&g.persona).label(),
                active_persona: g.persona == active_persona_id,
                titles: g
                    .tabs
                    .iter()
                    .map(|t| if !t.title.is_empty() { t.title.clone() } else { host_of(&t.url) })
                    .collect(),
            })
            .collect();
        *self.shared.closed_groups.lock().unwrap() = closed_groups;
    }

    /// Opens `url` in the active tab and gives the page the keys (a choice the user made).
    pub fn load(&mut self, url: &str) {
        self.navigate(url);
        web::focus_page(self.active_id());
    }

    /// Opens `url` in the active tab, leaving the keyboard where it is: the assistant navigating
    /// mustn't pull the keys out of the field the user is typing the next request in.
    pub fn navigate(&mut self, url: &str) {
        self.shared.loading.store(true, Ordering::Relaxed);
        if let Some(t) = self.tabs.get(self.active)
            && !t.loaded
        {
            let origin_changed = vault::origin_of(&t.url) != vault::origin_of(url);
            let next_icon = origin_changed.then(|| self.default_icon_for(&t.persona, url));
            if let Some(t) = self.tabs.get_mut(self.active) {
                t.url = url.to_owned();
                if let Some(icon) = &next_icon {
                    t.icon = icon.clone();
                }
            }
            if let Some(icon) = &next_icon {
                self.want_icon(icon);
            }
            self.ensure_loaded(self.active);
            self.sync_tabs();
            self.save_session();
            return;
        }
        let id = self.active_id();
        web::load(id, url);
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.pending_login = None;
            t.line.start(web::progress(id));
        }
    }

    fn script(&self, js: &str) {
        web::with(self.active_id(), |v| v.evaluate_script(js));
    }

    pub fn back(&mut self) {
        let id = self.active_id();
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.pending_login = None;
        }
        self.script("history.back()");
        self.schedule_history_recheck(id);
    }

    pub fn forward(&mut self) {
        let id = self.active_id();
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.pending_login = None;
        }
        self.script("history.forward()");
        self.schedule_history_recheck(id);
    }

    /// Back/forward restores from WebKit's BFCache don't always re-fire `didFinishNavigation`;
    /// re-sync the live URL and query the page's icon shortly after navigating history.
    fn schedule_history_recheck(&self, id: u64) {
        if self.shared.app.get().is_none() {
            return;
        }
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(450));
            shared.ui(move |ui, _| {
                ui.sync_live_url_for_tab(id);
                ui.query_page_info(id);
            });
        });
    }

    /// Syncs `t.url` and resets `t.icon` if WebKit's live URL already moved to another origin
    /// (e.g. BFCache back/forward swipe or SPA/redirect navigation).
    fn sync_live_url_for_tab(&mut self, id: u64) -> bool {
        let Some(live) = web::current_url(id).filter(|u| !u.is_empty() && u != "about:blank") else {
            return false;
        };
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else { return false };
        let old_url = self.tabs[idx].url.clone();
        if old_url == live {
            return false;
        }
        let origin_changed = vault::origin_of(&old_url) != vault::origin_of(&live);
        let persona = self.tabs[idx].persona.clone();
        let next_icon = origin_changed.then(|| self.default_icon_for(&persona, &live));
        if let Some(t) = self.tabs.get_mut(idx) {
            t.url = live;
            if let Some(icon) = &next_icon {
                t.icon = icon.clone();
            }
        }
        if let Some(icon) = &next_icon {
            self.want_icon(icon);
        }
        if origin_changed {
            self.sync_tabs();
            self.save_session();
        }
        origin_changed
    }

    pub fn reload(&mut self) {
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.pending_login = None;
        }
        self.script("location.reload()");
    }

    pub fn zoom(&mut self, step: i32) {
        let Some(t) = self.tabs.get_mut(self.active) else { return };
        t.zoom = match step {
            1 => (t.zoom * 1.1).min(3.0),
            -1 => (t.zoom / 1.1).max(0.3),
            _ => 1.0,
        };
        let z = t.zoom;
        web::with(t.id, |v| v.zoom(z));
    }

    /// A link was followed in tab `id` (maybe in a frame): show its load the moment WebKit starts
    /// it, rather than when wry reports it (`load`).
    pub fn watch_load(&mut self, id: u64, tx: &mut Tx) {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            t.line.watch(tx.clock());
            tx.request_poll();
        }
    }

    /// Follows each tab's load with WebKit's own progress (`load`), asking for frames while a line
    /// moves.
    fn track_loads(&mut self, tx: &mut Tx) -> bool {
        let (now, active) = (tx.clock(), self.active_id());
        let (mut changed, mut line_moved, mut busy) = (false, false, false);
        for t in &mut self.tabs {
            if !t.line.busy(now) {
                continue;
            }
            let (was_loading, was_shown) = (t.line.loading(), t.line.shown());
            t.line.tick(now, web::progress(t.id));
            let ended_or_began = t.line.loading() != was_loading;
            if t.id == active {
                // Only on a change: the assistant may have just asked for a load this tab hasn't
                // started yet (`PageHandle::navigate`).
                if ended_or_began {
                    self.shared.loading.store(t.line.loading(), Ordering::Relaxed);
                }
                line_moved |= t.line.shown() != was_shown;
            }
            // A background tab's line doesn't show; whether it loads does (its icon pulses).
            changed |= ended_or_began;
            busy |= t.line.busy(now);
        }
        if busy {
            tx.wake_after(Duration::from_millis(33));
        }
        if line_moved {
            // A poll's commit lands at once; the line should glide to its new length and fade out.
            tx.animated();
        }
        changed || line_moved
    }

    /// wry's load events: the page committed (`finished` false) or finished. Whether it is
    /// loading is WebKit's to say (`track_loads`); the events only tell the line to look.
    pub fn page_load(&mut self, id: u64, url: String, finished: bool, tx: &mut Tx) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else { return };
        let old_url = self.tabs[idx].url.clone();
        let persona = self.tabs[idx].persona.clone();
        let origin_changed = vault::origin_of(&old_url) != vault::origin_of(&url) || is_start(&old_url) != is_start(&url);
        let next_icon = origin_changed.then(|| self.default_icon_for(&persona, &url));
        let t = &mut self.tabs[idx];
        if !finished {
            t.line.watch(tx.clock());
        }
        tx.request_poll();
        t.url = url.clone();
        if let Some(icon) = &next_icon {
            t.icon = icon.clone();
        }
        if t.save_offer.as_ref().is_some_and(|o| o.left_site(&url)) {
            t.save_offer = None;
        }
        if let Some(pending) = &mut t.pending_login {
            if !finished {
                pending.saw_load = true;
            } else if !save_login::same_site(&pending.origin, &url) {
                t.pending_login = None;
            }
        }
        if !finished {
            t.login = false;
        }
        let title_snapshot = t.title.clone();
        if let Some(icon) = &next_icon {
            self.want_icon(icon);
        }
        if finished {
            self.shared.library.lock().unwrap().get(&persona).visit(&url, &title_snapshot);
            self.query_page_info(id);
            // Sites that pick their icon by script (GitHub's dark-mode favicon) settle a moment later.
            let shared = self.shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                shared.ui(move |ui, _| ui.query_page_info(id));
            });
        } else if origin_changed && self.shared.app.get().is_some() {
            // If a cross-origin navigation is interrupted/cached before `didFinishNavigation`,
            // still probe the page for its real favicon once the DOM has settled.
            let shared = self.shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1200));
                shared.ui(move |ui, _| ui.query_page_info(id));
            });
        }
        self.sync_tabs();
        self.save_session();
    }

    /// Asks the page for its icon and whether it has a login form we hold a password for.
    fn query_page_info(&self, id: u64) {
        // The page's icon, and whether it has a login form we hold a password for. Icons honor
        // their media query, so a site's dark-mode favicon shows on a dark tab; SVG icons (both
        // `.svg` URLs and inline `data:image/svg+xml`) are skipped for a raster one (this draws
        // PNG, ICO, JPEG, GIF, WebP and BMP).
        let js = agent::wrap(
            "(() => { const ls = [...document.querySelectorAll('link[rel~=\"icon\"], link[rel^=\"apple-touch-icon\"]')].filter(l => l.href && (!l.media || matchMedia(l.media).matches)); const raster = ls.filter(l => !/svg/i.test(l.type) && !/\\.svgz?($|[?#])/i.test(l.href) && !/^data:image\\/svg/i.test(l.href)); const touch = raster.find(l => l.rel.toLowerCase().startsWith('apple-touch')); const icon = raster.find(l => !l.rel.toLowerCase().startsWith('apple-touch')) || touch; const lf = loginForm(); return {url: location.href || '', icon: icon ? icon.href : (location.protocol.startsWith('http') ? location.origin + '/favicon.ico' : ''), touch: touch ? touch.href : '', login: lf.hasPassword, pw_empty: lf.allEmpty, pw_invalid: lf.invalid}; })()",
        );
        let app = self.shared.app.get().cloned();
        web::with(id, move |v| {
            v.evaluate_script_with_callback(&js, move |r| {
                let v: Value = serde_json::from_str(&r).unwrap_or_default();
                let v = match &v {
                    Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
                    _ => v,
                };
                if !v.is_object() || v.get("__error").is_some() {
                    return;
                }
                let page_url = v["url"].as_str().unwrap_or("").to_owned();
                let (icon, touch) = (v["icon"].as_str().unwrap_or("").to_owned(), v["touch"].as_str().unwrap_or("").to_owned());
                let login = v["login"].as_bool().unwrap_or(false);
                let pw_empty = v["pw_empty"].as_bool().unwrap_or(false);
                let pw_invalid = v["pw_invalid"].as_bool().unwrap_or(false);
                if let Some(app) = &app {
                    app.update(move |ui, tx| ui.page_info(id, page_url, icon, touch, login, pw_empty, pw_invalid, tx));
                }
            })
        });
    }

    pub fn page_title(&mut self, id: u64, title: String) {
        let origin_changed = self.sync_live_url_for_tab(id);
        let mut save = origin_changed;
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            self.shared.library.lock().unwrap().get(&t.persona).title(&t.url, &title);
            // Persist immediately while the page is loading or getting its first title; ignore
            // idle title flashes (e.g. unread badges) until navigation, tab switch, or quit.
            save |= t.title != title && (t.title.is_empty() || t.loading());
            t.title = title;
        }
        if origin_changed {
            self.query_page_info(id);
        }
        self.sync_tabs();
        if save {
            self.save_session();
        }
    }

    fn page_info(&mut self, id: u64, page_url: String, icon: String, touch: String, login: bool, pw_empty: bool, pw_invalid: bool, tx: &mut Tx) {
        let live_url = web::current_url(id).filter(|u| !u.is_empty() && u != "about:blank");
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else { return };
        // Ignore a delayed callback from an earlier page after the tab already moved to another site.
        if !page_url.is_empty() {
            let current = live_url.as_deref().unwrap_or(t.url.as_str());
            if vault::origin_of(&page_url) != vault::origin_of(current) {
                return;
            }
            if live_url.is_none() && t.url != page_url {
                t.url = page_url;
            }
        }
        let tab_url = t.url.clone();
        let fallback_ico = favicon_url(&tab_url);
        let effective_icon = if !icon.is_empty() {
            icon.clone()
        } else if !touch.is_empty() {
            touch.clone()
        } else if !is_start(&tab_url) {
            fallback_ico.clone()
        } else {
            String::new()
        };
        let lib_icon = if !touch.is_empty() { touch.as_str() } else { effective_icon.as_str() };
        self.shared.library.lock().unwrap().get(&t.persona).set_icon(&tab_url, lib_icon);
        let icon_changed = t.icon != effective_icon;
        t.icon = effective_icon.clone();
        t.login = login;
        let now = tx.clock();
        // A password-change form commonly reloads the same settings page with empty password inputs
        // after succeeding (e.g. GitHub security settings), whereas a failed sign-in keeps a login form.
        let change_cleared = login && pw_empty && !pw_invalid && t.pending_login.as_ref().is_some_and(|p| p.is_password_change && p.saw_load);
        if !login || change_cleared {
            if let Some(pending) = t.pending_login.take() {
                let url = t.url.clone();
                if now - pending.submitted_at <= save_login::PENDING_TTL_SECS && save_login::same_site(&pending.origin, &url) {
                    self.evaluate_save_offer(id, pending, url);
                }
            }
        } else {
            // The page loaded or re-rendered a login form: a pending sign-in failed, so offer nothing.
            if t.pending_login.as_ref().is_some_and(|p| p.saw_load) {
                t.pending_login = None;
            }
            // If a banner just appeared before JS finished re-rendering a failed login form, dismiss it.
            if let Some(offer) = &t.save_offer
                && !offer.from_password_change
                && offer.expires_at.is_some_and(|u| now - (u - save_login::BANNER_TTL_SECS) < 3.0)
                && save_login::same_site(&offer.origin, &t.url)
            {
                t.save_offer = None;
            }
        }
        let mut fallbacks = Vec::new();
        if !touch.is_empty() && touch != effective_icon {
            fallbacks.push(touch);
        }
        if !fallback_ico.is_empty() && fallback_ico != effective_icon && !fallbacks.contains(&fallback_ico) {
            fallbacks.push(fallback_ico);
        }
        self.want_icon_with_fallbacks(&effective_icon, fallbacks, Some(id));
        if icon_changed {
            self.save_session();
        }
    }

    /// The key button: hidden unless the page has a login form and either the tab's persona uses
    /// Bitwarden (on https) or a password is saved for its site. Shows a lock badge while
    /// Bitwarden is locked, solid when the tab's persona has a source/login, hollow when only
    /// other personas do.
    fn key_button(&self, t: &Tab) -> Option<KeyLook> {
        if !t.login {
            return None;
        }
        let origin = vault::origin_of(&t.url)?;
        let own = self.persona(&t.persona).id.clone();
        if origin.starts_with("https://")
            && let Some(lock) = crate::bitwarden::manager().persona_lock_state(&own)
        {
            return Some(match lock {
                crate::bitwarden::LockState::Locked => KeyLook::Locked,
                crate::bitwarden::LockState::NeedsMasterPassword => KeyLook::NeedsMasterPassword,
                crate::bitwarden::LockState::Unlocked => KeyLook::Own,
            });
        }
        let origins = self.shared.login_origins.lock().unwrap();
        let personas: Vec<String> = origins.get(&origin)?.iter().filter(|p| self.prefs.persona(p).is_some()).cloned().collect();
        if personas.is_empty() {
            return None;
        }
        Some(if personas.contains(&own) { KeyLook::Own } else { KeyLook::Elsewhere(personas) })
    }

    // ── Favicons ──────────────────────────────────────────

    /// Best known icon for `url` before the page itself is queried: the persona's remembered
    /// library icon (if fetchable) or `<origin>/favicon.ico`, empty for non-web pages.
    fn default_icon_for(&self, persona: &str, url: &str) -> String {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return String::new();
        }
        let cached = self
            .shared
            .library
            .lock()
            .unwrap()
            .get(persona)
            .icon(url)
            .filter(|u| is_fetchable_icon(u))
            .map(str::to_owned);
        cached.unwrap_or_else(|| favicon_url(url))
    }

    /// Downloads and decodes an icon once, off the UI thread.
    fn want_icon(&mut self, url: &str) {
        self.want_icon_with_fallbacks(url, Vec::new(), None);
    }

    /// Downloads/decodes `primary` (trying `fallbacks` if `primary` fails) off the UI thread.
    fn want_icon_with_fallbacks(&mut self, primary: &str, fallbacks: Vec<String>, tab_id: Option<u64>) {
        // ponytail: a fixed ceiling instead of eviction; a session never shows 512 distinct icons.
        let fallbacks: Vec<String> = fallbacks.into_iter().filter(|u| u != primary && is_fetchable_icon(u)).collect();
        if !is_fetchable_icon(primary) || self.icons.len() >= 512 || self.shared.app.get().is_none() {
            return;
        }
        match self.icons.get(primary) {
            Some(Favicon::Ready(_)) | Some(Favicon::Pending) => return,
            Some(Favicon::Failed) => {
                // Primary already failed earlier: if a fallback is already ready, adopt it; else
                // try any untried fallback.
                if let Some(ready) = fallbacks.iter().find(|u| matches!(self.icons.get(u.as_str()), Some(Favicon::Ready(_)))) {
                    if let Some(Favicon::Ready(p)) = self.icons.get(ready.as_str()).cloned() {
                        self.icons.insert(primary.to_owned(), Favicon::Ready(p));
                        if let Some(id) = tab_id
                            && let Some(t) = self.tabs.iter_mut().find(|t| t.id == id && t.icon == primary)
                        {
                            t.icon = ready.clone();
                            self.save_session();
                        }
                    }
                    return;
                }
                let untried: Vec<String> = fallbacks.into_iter().filter(|u| !self.icons.contains_key(u)).collect();
                if untried.is_empty() {
                    return;
                }
                let next_primary = untried[0].clone();
                let rest = untried[1..].to_vec();
                self.icons.insert(next_primary.clone(), Favicon::Pending);
                let orig_primary = primary.to_owned();
                let shared = self.shared.clone();
                std::thread::spawn(move || {
                    let mut tried = Vec::with_capacity(1 + rest.len());
                    tried.push(next_primary);
                    tried.extend(rest);
                    let mut resolved = None;
                    for cand in tried {
                        if let Some(pixels) = fetch_icon(&cand) {
                            resolved = Some((cand, pixels));
                            break;
                        }
                    }
                    shared.ui(move |ui, _| {
                        if let Some((used, pixels)) = resolved {
                            ui.icons.insert(used.clone(), Favicon::Ready(pixels.clone()));
                            ui.icons.insert(orig_primary.clone(), Favicon::Ready(pixels));
                            if let Some(id) = tab_id
                                && let Some(t) = ui.tabs.iter_mut().find(|t| t.id == id && t.icon == orig_primary)
                            {
                                t.icon = used;
                                ui.save_session();
                            }
                        }
                    });
                });
                return;
            }
            None => {}
        }
        self.icons.insert(primary.to_owned(), Favicon::Pending);
        let (primary, shared) = (primary.to_owned(), self.shared.clone());
        std::thread::spawn(move || {
            let mut resolved = fetch_icon(&primary).map(|p| (primary.clone(), p));
            if resolved.is_none() {
                for cand in fallbacks {
                    if let Some(p) = fetch_icon(&cand) {
                        resolved = Some((cand, p));
                        break;
                    }
                }
            }
            shared.ui(move |ui, _| match resolved {
                Some((used, pixels)) => {
                    if used != primary {
                        ui.icons.insert(used.clone(), Favicon::Ready(pixels.clone()));
                        if let Some(id) = tab_id
                            && let Some(t) = ui.tabs.iter_mut().find(|t| t.id == id && t.icon == primary)
                        {
                            t.icon = used;
                            ui.save_session();
                        }
                    }
                    ui.icons.insert(primary, Favicon::Ready(pixels));
                }
                None => {
                    ui.icons.insert(primary, Favicon::Failed);
                }
            });
        });
    }

    fn icon_for(&self, url: &str) -> Option<&Pixels> {
        match self.icons.get(url) {
            Some(Favicon::Ready(p)) => Some(p),
            _ => None,
        }
    }

    // ── Address field ─────────────────────────────────────

    pub fn focus_address(&mut self, tx: &mut Tx) {
        web::focus_chrome();
        if !self.addr_focus {
            self.begin_address();
        }
        tx.focus_when_shown("url", false);
        tx.select_all_text("url");
    }

    fn begin_address(&mut self) {
        let url = self.active_tab().map(|t| t.url.clone()).unwrap_or_default();
        self.addr = TextEdit::new(if is_start(&url) { String::new() } else { url });
        let n = self.addr.text.len();
        self.addr.set_selection(0, n);
        self.addr_focus = true;
        self.suggestions.clear();
        self.sel = 0;
    }

    fn end_address(&mut self) {
        self.addr_focus = false;
        self.suggestions.clear();
        self.sel = 0;
        self.show_suggestions();
    }

    fn address_changed(&mut self) {
        self.sel = 0;
        let q = self.addr.text.trim().to_owned();
        self.suggestions = if q.is_empty() {
            Vec::new()
        } else {
            let persona = self.active_persona();
            self.shared
                .library
                .lock()
                .unwrap()
                .get(&persona)
                .suggest(&q, 6)
                .into_iter()
                .map(|v| Suggestion {
                    title: v["title"].as_str().unwrap_or("").to_owned(),
                    url: v["url"].as_str().unwrap_or("").to_owned(),
                    favorite: v["favorite"].as_bool().unwrap_or(false),
                })
                .collect()
        };
        self.show_suggestions();
    }

    /// Shows, refreshes or hides the suggestions panel under the address field.
    fn show_suggestions(&mut self) {
        let Some(overlay) = &self.suggest else { return };
        let query = self.addr.text.trim().to_owned();
        if !self.addr_focus || query.is_empty() {
            overlay.hide();
            return;
        }
        let rows = self.suggestions.clone();
        let (sel, dark, accent) = (self.sel, self.forced_dark(), self.effective_accent().to_owned());
        let [x, y, w, h] = self.addr_screen;
        // Room for the shadow around the list: 12 pt each side and 24 below.
        let height = 6.0 + 12.0 + 36.0 * (1 + rows.len()) as f32 + if rows.is_empty() { 0.0 } else { 9.0 } + 28.0;
        overlay.set_placement(Some(OverlayPlacement::Rect { x: x - 12.0, y: y + h, width: w + 24.0, height }));
        overlay.update(move |s, _| {
            s.query = query;
            s.rows = rows;
            s.sel = sel;
            s.dark = dark;
            s.accent = accent;
        });
        overlay.show();
    }

    /// Goes where the address field says: a highlighted suggestion, or what was typed.
    fn go(&mut self, target: String, tx: &mut Tx) {
        let target = target.trim().to_owned();
        self.end_address();
        tx.blur();
        if !target.is_empty() {
            self.load(&agent::normalize_url(&target));
        } else {
            web::focus_page(self.active_id());
        }
    }

    fn address_key(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        let rows = self.suggestions.len() + 1;
        match ev.key {
            Key::Down if !self.suggestions.is_empty() => {
                self.sel = (self.sel + 1) % rows;
                self.show_suggestions();
                true
            }
            Key::Up if !self.suggestions.is_empty() => {
                self.sel = (self.sel + rows - 1) % rows;
                self.show_suggestions();
                true
            }
            Key::Enter => {
                let target = if self.sel > 0 { self.suggestions[self.sel - 1].url.clone() } else { self.addr.text.clone() };
                self.go(target, tx);
                true
            }
            Key::Escape => {
                self.end_address();
                tx.blur();
                web::focus_page(self.active_id());
                true
            }
            _ => false,
        }
    }

    // ── Microphone ────────────────────────────────────────

    pub fn mic_look(&self) -> MicLook {
        let listening = self.shared.listening.load(Ordering::Relaxed);
        if self.mic_error.is_some() {
            MicLook::Error
        } else if self.holding || (listening && self.vad_speaking && self.stream_should_run()) {
            MicLook::Speaking
        } else if listening && self.stream_should_run() {
            MicLook::Live
        } else if self.prefs.mic_mode == "always" {
            MicLook::Off
        } else {
            MicLook::Idle
        }
    }

    fn stream_should_run(&self) -> bool {
        // A dictation keeps the mic on until its last syllable is held, whatever the mode.
        if self.dictation != Dictation::Off && self.shared.mic.holding.load(Ordering::Relaxed) {
            return true;
        }
        match self.prefs.mic_mode.as_str() {
            "push" => self.holding,
            // Toggle and always: paused means the mic is off, and so is macOS's indicator.
            _ => self.shared.listening.load(Ordering::Relaxed),
        }
    }

    /// Starts or stops the capture to match the mode, so macOS's mic indicator is off when idle.
    pub fn sync_stream(&mut self) {
        web::run_stream(self.stream_should_run());
        self.shared.mic.push.store(self.prefs.mic_mode == "push" || self.dictation != Dictation::Off, Ordering::Relaxed);
        if self.mic_look() != MicLook::Speaking && self.hud == Hud::Listening {
            self.hud = Hud::Hidden;
        }
    }

    pub fn set_mode(&mut self) {
        self.cancel_dictation();
        self.holding = false;
        self.shared.mic.holding.store(false, Ordering::Relaxed);
        let mut listening = match self.prefs.mic_mode.as_str() {
            "toggle" => self.simulating,
            "always" => self.simulating || !self.prefs.mic_paused,
            _ => true,
        };
        // A mode picked mid-call or while typing a master password follows that pause.
        self.paused_for_page = self.page_mic && listening && self.prefs.mic_mode != "push";
        self.paused_for_secret = self.secret_typing && listening && !self.paused_for_page && self.prefs.mic_mode != "push";
        if self.paused_for_page || self.paused_for_secret {
            listening = false;
        }
        self.shared.listening.store(listening, Ordering::Relaxed);
        self.sync_stream();
    }

    fn toggle_listening(&mut self) {
        let on = !self.shared.listening.load(Ordering::Relaxed);
        self.set_listening(on);
    }

    /// Pauses or resumes listening (the mic button, the shortcut, the menu, "stop/start listening").
    /// Paused, the mic is off. In "always" mode the choice is saved, so a relaunch stays muted.
    pub fn set_listening(&mut self, on: bool) {
        // Your choice wins over resuming when a page lets go of the microphone.
        self.paused_for_page = false;
        self.paused_for_secret = false;
        if on {
            self.stop_speaking();
        }
        self.shared.listening.store(on, Ordering::Relaxed);
        if !on {
            self.shared.cancel.store(true, Ordering::Relaxed);
            web::release_all();
        }
        if self.prefs.mic_mode == "always" && self.prefs.mic_paused == on && !self.simulating {
            let mut c = self.shared.config.lock().unwrap();
            c.mic_paused = !on;
            let _ = c.save();
            self.prefs = c.clone();
        }
        self.sync_stream();
    }

    pub fn push(&mut self, down: bool) {
        if down && !self.holding {
            self.stop_speaking();
            self.holding = true;
            self.capture += 1;
            self.heard.clear();
            self.shared.listening.store(true, Ordering::Relaxed);
            self.shared.mic.holding.store(true, Ordering::Relaxed);
            self.sync_stream();
            self.hud_listening();
        } else if !down && self.holding {
            self.release_capture(Flush::Request);
        }
    }

    /// Keeps recording a moment so the last syllable isn't cut, then hands what was held to `flush`.
    fn release_capture(&mut self, flush: Flush) {
        let (capture, shared) = (self.capture, self.shared.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            shared.ui(move |ui, _| ui.end_capture(capture, flush));
        });
    }

    /// The end of a release, on the UI thread so it can't interleave with a discard: skipped when
    /// that capture was discarded or another one started meanwhile.
    fn end_capture(&mut self, capture: u64, flush: Flush) {
        if capture != self.capture {
            return;
        }
        self.shared.mic.holding.store(false, Ordering::Relaxed);
        *self.shared.mic.flush.lock().unwrap() = Some(flush);
        self.holding = false;
        self.sync_stream();
    }

    /// Hears you right now: the shortcut or a dictation capturing, or hands-free speech detected.
    fn hearing(&self) -> bool {
        self.mic_look() == MicLook::Speaking || self.holding || self.dictation == Dictation::Recording
    }

    /// The composer's mic: a click starts a dictation and another stops it, whatever the shortcut's
    /// mode. No pause detection, so stopping to think never cuts it, and the agent keeps quiet
    /// meanwhile (speaking mutes the mic). Hands-free listening is not touched.
    pub fn toggle_dictation(&mut self, tx: &mut Tx) {
        match self.dictation {
            Dictation::Off if !self.holding && self.mic_error.is_none() => {
                // Enter (stop and review) and Esc (discard) must reach the box.
                tx.focus("ask", false);
                self.stop_speaking();
                self.heard.clear();
                self.capture += 1;
                self.dictation = Dictation::Recording;
                self.shared.mic.dictating.store(true, Ordering::Relaxed);
                self.shared.mic.holding.store(true, Ordering::Relaxed);
                self.sync_stream();
            }
            Dictation::Recording => self.finish_dictation(),
            // No mic, the shortcut is held (that capture owns the mic), or the words are on their way.
            _ => {}
        }
    }

    /// Stops a dictation: its words go into the box (`dictated`), never straight to the agent.
    pub fn finish_dictation(&mut self) {
        if self.dictation != Dictation::Recording {
            return;
        }
        self.dictation = Dictation::Transcribing;
        self.release_capture(Flush::Dictation(self.capture));
    }

    /// × or Esc while dictating: the words are dropped; the agent and the box stay as they were.
    pub fn cancel_dictation(&mut self) {
        if self.dictation == Dictation::Off {
            return;
        }
        self.dictation = Dictation::Off;
        self.capture += 1;
        self.shared.mic.dictating.store(false, Ordering::Relaxed);
        self.shared.mic.holding.store(false, Ordering::Relaxed);
        *self.shared.mic.flush.lock().unwrap() = Some(Flush::Discard);
        self.sync_stream();
    }

    /// A finished dictation's words, added after whatever was already typed, ready to review.
    pub fn dictated(&mut self, capture: u64, text: String, tx: &mut Tx) {
        if self.dictation != Dictation::Transcribing || capture != self.capture {
            return; // Discarded meanwhile.
        }
        self.dictation = Dictation::Off;
        self.shared.mic.dictating.store(false, Ordering::Relaxed);
        self.sync_stream();
        if !text.is_empty() {
            let typed = &self.composer.text;
            let sep = if typed.is_empty() || typed.ends_with(char::is_whitespace) { "" } else { " " };
            let end = typed.len();
            self.composer.set_caret(end);
            self.composer.insert(&format!("{sep}{text}"));
        }
        if self.prefs.panel {
            tx.focus("ask", false);
        }
    }

    /// × on the capture capsule: drops what's being said, without stopping the agent.
    fn discard_capture(&mut self) {
        if self.dictation != Dictation::Off {
            self.cancel_dictation();
        } else if self.holding {
            self.holding = false;
            self.capture += 1;
            self.shared.mic.holding.store(false, Ordering::Relaxed);
            *self.shared.mic.flush.lock().unwrap() = Some(Flush::Discard);
            self.sync_stream();
            self.hide_hud();
        }
    }

    /// Voice › Start or Stop Listening: a press with no release, so push-to-talk toggles holding.
    pub fn toggle_from_menu(&mut self) {
        // The shortcut or the menu during a dictation stops it rather than starting a second capture.
        if self.dictation != Dictation::Off {
            self.finish_dictation();
            return;
        }
        if self.prefs.mic_mode == "push" {
            let down = !self.holding;
            self.push(down);
        } else {
            self.toggle_listening();
        }
    }

    pub fn hotkey(&mut self, pressed: bool) {
        if self.dictation != Dictation::Off {
            if pressed {
                self.finish_dictation();
            }
            return;
        }
        match self.prefs.mic_mode.as_str() {
            "push" => self.push(pressed),
            _ if pressed => self.toggle_listening(),
            _ => {}
        }
    }

    // ── Pages using the camera or microphone ──────────────

    /// A page started or stopped holding the camera or microphone (media.rs watches WebKit).
    pub fn page_capture(&mut self, id: u64, capture: Capture, tx: &mut Tx) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { return };
        tab.capture = capture;
        self.sync_page_mic(tx);
    }

    /// While any page holds the microphone, hands-free listening pauses so a meeting isn't taken
    /// for commands (and Hail doesn't hear the call through the speakers); it resumes when the last
    /// one lets go, unless you turned listening on or off yourself meanwhile. Push-to-talk only
    /// listens while you hold the key, a choice made then, so it stays as it is.
    fn sync_page_mic(&mut self, tx: &mut Tx) {
        let holder = self.tabs.iter().find(|t| t.capture.microphone).map(|t| host_of(&t.url));
        if holder.is_some() == self.page_mic {
            return;
        }
        self.page_mic = holder.is_some();
        let listening = self.shared.listening.load(Ordering::Relaxed);
        if let Some(site) = holder {
            if listening && self.prefs.mic_mode != "push" {
                self.paused_for_page = true;
                self.shared.listening.store(false, Ordering::Relaxed);
                self.sync_stream();
                self.set_status(tr_with("status.paused_for_page", &[("site", &site)]), Kind::Done, tx);
            }
        } else if std::mem::take(&mut self.paused_for_page) && !listening && !self.secret_typing {
            self.shared.listening.store(true, Ordering::Relaxed);
            self.sync_stream();
            self.set_status(tr("status.resumed_after_page").into(), Kind::Done, tx);
        }
    }

    /// Pauses the microphone while the user types a Bitwarden master password or API secret,
    /// and resumes listening when focus leaves (if listening wasn't paused for another reason).
    pub fn set_secret_typing(&mut self, typing: bool) {
        if self.secret_typing == typing {
            return;
        }
        self.secret_typing = typing;
        let listening = self.shared.listening.load(Ordering::Relaxed);
        if typing {
            if listening && self.prefs.mic_mode != "push" {
                self.paused_for_secret = true;
                self.shared.listening.store(false, Ordering::Relaxed);
                self.shared.cancel.store(true, Ordering::Relaxed);
                self.sync_stream();
            }
        } else if std::mem::take(&mut self.paused_for_secret) && !listening && !self.page_mic {
            self.shared.listening.store(true, Ordering::Relaxed);
            self.sync_stream();
        }
    }

    /// Locks every external password source (menu bar, voice, or Settings) so the next fill asks
    /// for Touch ID again.
    pub fn lock_passwords(&mut self, tx: &mut Tx) {
        crate::bitwarden::lock_all();
        self.set_status(tr("bw.status.locked").into(), Kind::Done, tx);
        self.add_log(Role::Note, tr("bw.status.locked").into(), false);
    }

    /// Triggers a short horizontal shake on the Bitwarden password / 2FA input in Settings.
    pub fn shake_bw_field(&mut self, tx: &mut Tx) {
        self.bw_shake = Some(Instant::now());
        tx.wake_after(Duration::from_millis(16));
    }

    /// Current horizontal offset in points for the Bitwarden error shake animation.
    pub fn bw_shake_offset(&self) -> f32 {
        let Some(started) = self.bw_shake else { return 0.0 };
        let t = started.elapsed().as_secs_f32() / 0.38;
        if t >= 1.0 {
            return 0.0;
        }
        (t * 6.0 * std::f32::consts::PI).sin() * 8.0 * (1.0 - t)
    }

    /// Opens Settings → Passwords focused on re-unlocking `account_id` with its master password.
    pub fn open_bitwarden_unlock(&mut self, account_id: String, tx: &mut Tx) {
        self.settings.bw_unlock_id = Some(account_id);
        self.settings.bw_unlock_error = Some(tr("bw.err.session_expired").into());
        self.open_settings(Some(Pane::Passwords), tx);
        tx.focus_when_shown("bw-unlock-pw", true);
    }

    /// The tab whose capture the address bar shows: the active one's, else another tab's.
    fn capturing_tab(&self) -> Option<(usize, &Tab)> {
        let active = self.active_tab().filter(|t| t.capture.any()).map(|t| (self.active, t));
        active.or_else(|| self.tabs.iter().enumerate().find(|(_, t)| t.capture.any()))
    }

    /// (Re)registers the global shortcut from Settings; push-to-talk needs its release too.
    pub fn register_hotkey(&mut self) -> Option<String> {
        let app = self.shared.app.get()?.clone();
        if let Some(old) = self.hotkey.take() {
            let _ = app.unregister_shortcut(old);
        }
        let spec = self.prefs.hotkey.clone();
        let err = match spec.parse::<rune::Shortcut>() {
            Err(e) => Some(tr_with("hotkey.invalid", &[("shortcut", &spec), ("error", &e)])),
            Ok(sc) => match app.register_hold_shortcut(sc, |ui: &mut Ui, ev: rune::GlobalShortcutEvent, _: &mut Tx| ui.hotkey(ev.phase == rune::ShortcutPhase::Pressed)) {
                Ok(id) => {
                    self.hotkey = Some(id);
                    None
                }
                Err(e) => Some(tr_with("hotkey.taken", &[("error", &e)])),
            },
        };
        if let Some(e) = &err {
            eprintln!("[hotkey] {e}");
        }
        self.settings.hotkey_error = err.clone();
        err
    }

    pub fn pause_hotkey(&mut self) {
        if let (Some(app), Some(id)) = (self.shared.app.get(), self.hotkey.take()) {
            let _ = app.unregister_shortcut(id);
        }
    }

    pub fn set_level(&mut self, level: f32) {
        self.level = level;
    }

    pub fn set_speaking(&mut self, on: bool, _tx: &mut Tx) {
        self.vad_speaking = on;
        if on && self.shared.listening.load(Ordering::Relaxed) {
            // A new request: what was heard for the last one no longer applies.
            self.heard.clear();
            self.hud_listening();
        } else if self.hud == Hud::Listening {
            self.hide_hud();
        }
    }

    // ── Status and the voice HUD ──────────────────────────

    fn hud_listening(&mut self) {
        if !self.prefs.panel {
            self.hud = Hud::Listening;
        }
    }

    pub fn set_status(&mut self, text: String, kind: Kind, tx: &mut Tx) {
        self.set_status_for_persona(text, kind, None, tx);
    }

    pub fn set_status_for_persona(&mut self, text: String, kind: Kind, persona: Option<String>, tx: &mut Tx) {
        self.busy = kind == Kind::Busy && !text.is_empty();
        if self.busy {
            self.live_status = text.clone();
            if self.working_started.is_none() {
                self.working_started = Some(Instant::now());
            }
            tx.wake_after(Duration::from_millis(500));
        } else {
            self.acting = false;
            self.working_started = None;
            self.live_status.clear();
        }
        match kind {
            Kind::Busy => self.flash = None,
            Kind::Error => self.flash(Mood::Error, tx),
            _ => {}
        }
        if self.prefs.panel {
            return;
        }
        if text.is_empty() {
            if self.hud != Hud::Listening {
                self.hide_hud();
            }
            return;
        }
        if kind == Kind::Busy {
            let line = if self.heard.is_empty() { text } else { self.heard.clone() };
            self.hud = Hud::Working(line);
            return;
        }
        // Answers stay long enough to read; a question stays until the next request.
        let secs = match kind {
            Kind::Ask => None,
            Kind::Said => Some((3.0 + text.chars().count() as f64 * 0.06).min(14.0)),
            Kind::Error => Some(7.0),
            _ => Some(3.5),
        };
        let until = secs.map(|s| tx.clock() + s);
        if let Some(u) = until {
            tx.wake_at(u);
        }
        self.hud = Hud::Answer { kind, text, until, persona };
    }

    /// What Skipper looks like now: hearing you beats working, working beats how the last request
    /// ended.
    pub fn mood(&self) -> Mood {
        if self.mic_look() == MicLook::Speaking {
            Mood::Listening
        } else if self.busy {
            if self.acting { Mood::Acting } else { Mood::Thinking }
        } else if let Some((m, _)) = self.flash {
            m
        } else {
            Mood::Idle
        }
    }

    /// Skipper shows for a moment how a request ended: a hop when it lands, a wince when it fails.
    pub fn flash(&mut self, mood: Mood, tx: &mut Tx) {
        let until = tx.clock() + if mood == Mood::Error { 3.0 } else { 1.8 };
        tx.wake_at(until);
        self.flash = Some((mood, until));
    }

    fn hide_hud(&mut self) {
        self.hud = Hud::Hidden;
        self.heard.clear();
    }

    pub fn stop_speaking(&mut self) -> bool {
        let was = self.tts_speaking | self.shared.stop_speaking();
        self.tts_speaking = false;
        self.tts_paused = false;
        self.tts_text.clear();
        self.tts_active_range = None;
        was
    }

    pub fn toggle_pause_speaking(&mut self) {
        if !self.tts_speaking {
            return;
        }
        if self.shared.speech.speaking.load(Ordering::SeqCst) {
            self.tts_paused = self.shared.toggle_pause_speaking();
        } else {
            self.tts_paused = !self.tts_paused;
        }
    }

    pub fn cycle_tts_speed(&mut self) {
        self.tts_speed_pct = self.shared.cycle_tts_speed();
    }

    pub fn read_aloud(&mut self, text: String) {
        if self.tts_speaking && self.tts_text.trim() == text.trim() {
            self.stop_speaking();
            return;
        }
        SpeechPlayer::speak(&self.shared, &text, true);
    }

    pub fn resume_agent(&mut self) {
        if self.busy || self.resumable.is_none() {
            return;
        }
        self.resumable = None;
        self.shared.resume_agent();
    }

    pub fn dismiss_resumable(&mut self) {
        self.resumable = None;
        self.shared.dismiss_resumable();
    }

    pub fn active_error(&self) -> Option<(u64, &str)> {
        if self.busy || self.resumable.is_some() {
            return None;
        }
        let last = self.log.last()?;
        (last.role == Role::Error && self.dismissed_error_id != Some(last.id)).then_some((last.id, last.text.as_str()))
    }

    pub fn dismiss_active_error(&mut self) -> bool {
        if let Some((id, _)) = self.active_error() {
            self.dismissed_error_id = Some(id);
            return true;
        }
        false
    }

    pub fn retry_last_request(&mut self) {
        if self.busy {
            return;
        }
        self.dismissed_error_id = None;
        // Prefer the last non-steered, non-local user goal (ignoring partial mid-run redirects
        // and "continue" resume commands), falling back to any user entry, and preserve voice flag.
        let target = self
            .log
            .iter()
            .rev()
            .find(|e| e.role == Role::User && !e.steered && !crate::is_local_command(&e.text))
            .or_else(|| self.log.iter().rev().find(|e| e.role == Role::User))
            .map(|e| (e.text.clone(), e.voice));
        if let Some((cmd, voice)) = target {
            crate::retry_request(&self.shared, &cmd, voice);
        }
    }

    pub fn toggle_work_group(&mut self, group_id: u64) {
        if !self.expanded_groups.remove(&group_id) {
            self.expanded_groups.insert(group_id);
        }
    }

    pub fn copy_entry_text(&mut self, entry_id: u64, text: String, tx: &mut Tx) {
        let until = tx.clock() + 1.5;
        self.copied_entry = Some((entry_id, until));
        tx.wake_at(until);
        std::thread::spawn(move || {
            use std::io::Write;
            #[cfg(target_os = "macos")]
            let candidates: &[(&str, &[&str])] = &[("pbcopy", &[])];
            #[cfg(not(target_os = "macos"))]
            let candidates: &[(&str, &[&str])] = &[
                ("wl-copy", &[]),
                ("xclip", &["-selection", "clipboard"]),
                ("xsel", &["--clipboard", "--input"]),
            ];
            for &(bin, args) in candidates {
                if let Ok(mut child) = std::process::Command::new(bin)
                    .args(args)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let _ = child.wait();
                    break;
                }
            }
        });
    }

    fn cancel(&mut self) {
        self.stop_speaking();
        let was_working = self.busy || self.shared.working.load(Ordering::Relaxed);
        self.shared.cancel.store(true, Ordering::Relaxed);
        self.shared.steer.lock().unwrap().take();
        self.shared.pending_fill.lock().unwrap().take();
        // Stop answers a skill waiting for a yes, too.
        let dropped = self.shared.memory.lock().unwrap().answer(false);
        if let Some(d) = dropped {
            self.add_log(Role::Note, d, false);
        }
        web::release_all();
        if was_working {
            self.stopping = true;
            self.live_status = tr("panel.stopping").to_owned();
        } else {
            self.add_log(Role::Note, tr("note.stopped").into(), false);
        }
        self.hide_hud();
    }

    /// Adds a line to the conversation, and to its saved copy (`memory::Store::record`). A request
    /// brings the panel back from the history to the live conversation.
    pub fn add_log(&mut self, role: Role, text: String, voice: bool) {
        self.push_log_entry(role, text, voice, false);
    }

    /// Adds a mid-run user redirection ("steer") entry so the timeline clearly distinguishes it.
    pub fn add_steered_log(&mut self, text: String, voice: bool) {
        self.push_log_entry(Role::User, text, voice, true);
    }

    fn push_log_entry(&mut self, role: Role, text: String, voice: bool, steered: bool) {
        self.dismissed_error_id = None;
        if role == Role::User {
            let site = self.active_tab().filter(|t| !is_start(&t.url)).map(|t| host_of(&t.url)).unwrap_or_default();
            self.shared.memory.lock().unwrap().record(role.name(), &text, voice, &site);
            self.history = History::default();
        } else {
            self.shared.memory.lock().unwrap().record(role.name(), &text, voice, "");
        }
        self.log.push(Entry { id: self.next_entry, role, text, voice, steered });
        self.next_entry += 1;
        if self.log.len() > 200 {
            self.log.remove(0);
        }
    }

    /// Shows these lines as the conversation (a continued one), without saving them again.
    pub fn set_log(&mut self, entries: Vec<Entry>) {
        self.log.clear();
        self.dismissed_error_id = None;
        for mut e in entries.into_iter().rev().take(200).rev() {
            e.id = self.next_entry;
            self.next_entry += 1;
            self.log.push(e);
        }
    }

    fn submit(&mut self, tx: &mut Tx) {
        // Enter or Send while dictating stops it; the words land in the box, a second Enter sends.
        if self.dictation != Dictation::Off {
            self.finish_dictation();
            return;
        }
        let text = self.composer.text.trim().to_owned();
        if text.is_empty() {
            if !self.busy && self.resumable.is_some() {
                self.resume_agent();
            } else if self.active_error().is_some() {
                self.retry_last_request();
            }
            return;
        }
        self.composer.clear();
        crate::request(&self.shared, &text, false);
        tx.focus("ask", false);
    }

    // ── Preferences ───────────────────────────────────────

    /// Light or dark when the theme setting forces one; None follows the system.
    pub fn forced_dark(&self) -> Option<bool> {
        match self.prefs.theme.as_str() {
            "dark" => Some(true),
            "light" => Some(false),
            _ => None,
        }
    }

    pub fn set_pref(&mut self, name: &str, value: Value, tx: &mut Tx) {
        let saved = {
            let mut c = self.shared.config.lock().unwrap();
            c.set(name, &value);
            let r = c.save();
            self.prefs = c.clone();
            r
        };
        if let Err(e) = saved {
            self.set_status(tr_with("status.save_failed", &[("error", &e)]), Kind::Error, tx);
        }
        if matches!(name, "bw_path" | "lock_timeout_mins") {
            crate::bitwarden::sync_config(&self.prefs);
        }
        match name {
            "theme" => {
                let scheme = crate::color_scheme(&self.prefs.theme);
                tx.set_color_scheme(scheme);
                if let Some(app) = self.shared.app.get() {
                    app.set_color_scheme(scheme);
                }
            }
            "mic_mode" => self.set_mode(),
            "language" => {
                crate::apply_language(&self.prefs.language);
                if let Some(app) = self.shared.app.get() {
                    crate::refresh_menu(app);
                }
                // The Start Page is a web page: it takes its words when it loads.
                for t in self.tabs.iter().filter(|t| t.loaded && t.url.starts_with(START)) {
                    web::with(t.id, |v| v.load_url(START));
                }
            }
            "panel" => {
                self.hide_hud();
                // Closing mid-dictation keeps the words in the box for later, not a hidden open mic.
                if !self.prefs.panel {
                    self.finish_dictation();
                }
            }
            "restore_tabs" => {
                self.save_session();
            }
            "hotkey" => {
                self.register_hotkey();
            }
            "provider_setting" => self.set_status(tr("status.saved").into(), Kind::Done, tx),
            _ => {}
        }
    }

    pub fn toggle_sidebar(&mut self, tx: &mut Tx) {
        let v = !self.prefs.sidebar;
        self.set_pref("sidebar", json!(v), tx);
    }

    pub fn toggle_panel(&mut self, tx: &mut Tx) {
        let v = !self.prefs.panel;
        self.set_pref("panel", json!(v), tx);
        if v {
            web::focus_chrome();
            tx.focus_when_shown("ask", false);
        }
    }

    pub fn toggle_favorite(&mut self, tx: &mut Tx) {
        let Some(t) = self.active_tab() else { return };
        let (url, title, persona) = (t.url.clone(), t.title.clone(), self.active_persona());
        if !url.starts_with("http") {
            return;
        }
        let added = {
            let mut libs = self.shared.library.lock().unwrap();
            let added = libs.get(&persona).toggle_favorite(&url, &title);
            libs.save();
            added
        };
        self.refresh_favorites();
        self.set_status(if added { tr("status.fav_added") } else { tr("status.fav_removed") }.into(), Kind::Done, tx);
    }

    /// History or Downloads: the persona's tab that already shows it, or a new one.
    pub fn open_internal(&mut self, page: &str, tx: &mut Tx) {
        let persona = self.active_persona();
        match self.tabs.iter().position(|t| t.persona == persona && t.url.starts_with(page)) {
            Some(i) => self.select(i),
            None => self.open_tab(Some(page.to_owned()), false, tx),
        }
    }

    /// A button on the History or Downloads page in tab `id` (`crate::page_action`).
    pub fn page_action(&mut self, id: u64, action: Vec<(String, String)>, _tx: &mut Tx) {
        let Some(persona) = self.tabs.iter().find(|t| t.id == id).map(|t| t.persona.clone()) else { return };
        let arg = |k: &str| action.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        let download_id = arg("id").and_then(|i| i.parse::<u64>().ok());
        let path = download_id.and_then(|i| self.shared.downloads.lock().unwrap().get(i).map(|d| d.path.clone()));
        match arg("a") {
            Some("forget") => {
                let mut libs = self.shared.library.lock().unwrap();
                libs.get(&persona).forget(arg("url").unwrap_or_default());
                libs.save();
            }
            Some("clear-history") => {
                let mut libs = self.shared.library.lock().unwrap();
                libs.get(&persona).clear_history();
                libs.save();
            }
            Some("open") => path.into_iter().for_each(|p| downloads::open(&p, false)),
            Some("reveal") => path.into_iter().for_each(|p| downloads::open(&p, true)),
            Some("remove") => {
                download_id.into_iter().for_each(|i| self.shared.downloads.lock().unwrap().remove(i));
                self.refresh_downloads();
            }
            Some("clear-downloads") => {
                self.shared.downloads.lock().unwrap().clear();
                self.refresh_downloads();
            }
            _ => {}
        }
    }

    pub fn download_started(&mut self, url: String, path: String, tx: &mut Tx) {
        self.shared.downloads.lock().unwrap().start(&url, &path);
        // A download link that opened a new tab leaves it blank; it goes, as in Chrome.
        if self.tabs.len() > 1 {
            if let Some(i) = self.tabs.iter().position(|t| t.url == url && t.title.is_empty() && !t.pinned) {
                self.close(i);
            }
        }
        self.set_status(tr_with("status.download_started", &[("name", &downloads::name_of(&path))]), Kind::Done, tx);
        self.refresh_downloads();
    }

    pub fn download_finished(&mut self, url: String, ok: bool, tx: &mut Tx) {
        let Some(d) = self.shared.downloads.lock().unwrap().finish(&url, ok) else { return };
        let name = downloads::name_of(&d.path);
        match ok {
            true => self.set_status(tr_with("status.download_done", &[("name", &name)]), Kind::Done, tx),
            false => self.set_status(tr_with("status.download_failed", &[("name", &name)]), Kind::Error, tx),
        }
        self.refresh_downloads();
    }

    /// Open Downloads pages redraw their list in place.
    fn refresh_downloads(&self) {
        for t in self.tabs.iter().filter(|t| t.loaded && t.url.starts_with(DOWNLOADS)) {
            web::with(t.id, |v| v.evaluate_script("window.__refresh && window.__refresh()"));
        }
    }

    pub fn refresh_favorites(&mut self) {
        let persona = self.active_persona();
        self.favorites = self.shared.library.lock().unwrap().get(&persona).favorites.clone();
        self.favorites_of = persona;
        // Only the ones the sidebar shows.
        let favs: Vec<String> = self.favorites.iter().take(MAX_FAVORITES).map(|f| favicon_url(&f.url)).collect();
        for f in favs {
            self.want_icon(&f);
        }
    }

    // ── Logins ────────────────────────────────────────────

    /// The assistant's fill: reads the accounts saved for the active tab's site off the UI thread
    /// (the Keychain or Bitwarden Touch ID may ask the user), then fills the tab's persona's one
    /// (`account` picks among several). Crossing personas (`persona` != tab's) or `require_confirm`
    /// never fills on its own: it stores a `PendingFill` and returns `NeedsConfirmation` so only
    /// the user's next words or click can confirm it.
    pub fn fill_login(&mut self, persona_name: Option<String>, account: Option<String>, require_confirm: bool, reply: Sender<agent::FillOutcome>) {
        let Some(t) = self.active_tab() else { return };
        if t.loading() {
            let _ = reply.send(agent::FillOutcome::Message("error: the page is still loading; try again once it has loaded".into()));
            return;
        }
        let own_id = self.persona(&t.persona).id.clone();
        let target_id = match persona_name.as_deref() {
            Some(name) => match self.persona_by_name(name) {
                Some(p) => p.id.clone(),
                None => {
                    let _ = reply.send(agent::FillOutcome::Message(format!("error: there is no persona “{name}”")));
                    return;
                }
            },
            None => own_id.clone(),
        };
        let (tab, url) = (t.id, t.url.clone());
        let (shared, known, names) = (self.shared.clone(), self.persona_ids(), self.persona_names());
        std::thread::spawn(move || {
            let (accounts, bw_error, persona_uses_bitwarden) =
                if require_confirm && matches!(crate::bitwarden::manager().persona_lock_state(&target_id), Some(crate::bitwarden::LockState::Locked)) {
                    let accounts = vault::find_keychain_only(&url).into_iter().filter(|a| known.contains(&a.persona)).collect();
                    (accounts, None, true)
                } else {
                    let outcome = crate::bitwarden::manager().lookup_for_fill(&url, &target_id, &known);
                    (outcome.accounts, outcome.bw_error, outcome.persona_uses_bitwarden)
                };
            let crossing = target_id != own_id;
            let list_choices = |several: &[vault::Account]| {
                several.iter().map(|a| format!("{} ({})", fill::account_name(a), a.source)).collect::<Vec<_>>().join(", ")
            };
            let own_label = names(&own_id);
            let target_label = names(&target_id);
            let nothing_msg = |label: &str, bw_error: Option<crate::bitwarden::BwError>| -> String {
                if let Some(err) = bw_error {
                    match err {
                        crate::bitwarden::BwError::SessionExpired => {
                            "error: Bitwarden needs your master password again. Tell the user to unlock Bitwarden in Settings → Passwords (never ask for the master password aloud).".to_owned()
                        }
                        other => format!("error: {}", other.user_message()),
                    }
                } else if let Some(acct_name) = account.as_deref() {
                    format!("no saved account named {acct_name} in {label} for this site")
                } else if persona_uses_bitwarden && url.starts_with("https://") {
                    tr_with("bw.fill.none", &[("persona", &label)])
                } else if crossing {
                    format!("no saved login in {label} for {}", library::host(&url))
                } else {
                    tr_with("fill.none", &[("site", &library::host(&url))])
                }
            };
            if crossing {
                match fill::plan(&accounts, &target_id, account.as_deref()) {
                    fill::Plan::Fill(acct) => {
                        let acct_label = fill::account_name(&acct);
                        let question = tr_with("fill.cross_ask", &[("persona", &target_label), ("account", &acct_label), ("here", &own_label)]);
                        *shared.pending_fill.lock().unwrap() = Some(fill::PendingFill {
                            tab_id: tab,
                            tab_persona: own_id,
                            account: acct,
                            their_label: target_label.clone(),
                            here_label: own_label.clone(),
                            crossing: true,
                        });
                        if reply
                            .send(agent::FillOutcome::NeedsConfirmation {
                                question,
                                reply: format!("needs confirmation: asked the user before using the {target_label} login {acct_label} in this {own_label} tab"),
                            })
                            .is_err()
                        {
                            *shared.pending_fill.lock().unwrap() = None;
                        }
                    }
                    fill::Plan::Choose(_) if require_confirm => {
                        let _ = reply.send(agent::FillOutcome::Message("error: the user didn't ask to sign in or fill a password".into()));
                    }
                    fill::Plan::Choose(several) => {
                        let _ = reply.send(agent::FillOutcome::Choose(format!(
                            "several logins match in {target_label}: {}. Ask the user on screen and aloud (ask with speak=true) which one, then call fill_login again with persona and account.",
                            list_choices(&several)
                        )));
                    }
                    fill::Plan::Nothing | fill::Plan::Elsewhere(_) => {
                        let _ = reply.send(agent::FillOutcome::Message(nothing_msg(&target_label, bw_error)));
                    }
                }
                return;
            }
            match fill::plan(&accounts, &own_id, account.as_deref()) {
                fill::Plan::Fill(acct) if require_confirm => {
                    let acct_label = fill::account_name(&acct);
                    let question = tr_with("fill.confirm_ask", &[("persona", &own_label), ("account", &acct_label)]);
                    *shared.pending_fill.lock().unwrap() = Some(fill::PendingFill {
                        tab_id: tab,
                        tab_persona: own_id,
                        account: acct,
                        their_label: own_label.clone(),
                        here_label: own_label,
                        crossing: false,
                    });
                    if reply
                        .send(agent::FillOutcome::NeedsConfirmation {
                            question,
                            reply: format!("needs confirmation: the user didn't ask to fill a password; waiting for their confirmation for {acct_label}"),
                        })
                        .is_err()
                    {
                        *shared.pending_fill.lock().unwrap() = None;
                    }
                }
                fill::Plan::Fill(acct) => {
                    let (tx, rx) = std::sync::mpsc::channel();
                    reveal_and_fill(shared, tab, acct, None, tx);
                    if let Ok(msg) = rx.recv_timeout(Duration::from_secs(30)) {
                        let _ = reply.send(agent::FillOutcome::Message(msg));
                    }
                }
                fill::Plan::Choose(_) if require_confirm => {
                    let _ = reply.send(agent::FillOutcome::Message("error: the user didn't ask to sign in or fill a password".into()));
                }
                fill::Plan::Choose(several) => {
                    let _ = reply.send(agent::FillOutcome::Choose(format!(
                        "several logins match in {own_label}: {}. Ask the user on screen and aloud (ask with speak=true) which one, then call fill_login again with account.",
                        list_choices(&several)
                    )));
                }
                fill::Plan::Elsewhere(others) => {
                    let mut where_: Vec<String> = Vec::new();
                    for name in others.iter().map(|a| names(&a.persona)) {
                        if !where_.contains(&name) {
                            where_.push(name);
                        }
                    }
                    let _ = reply.send(agent::FillOutcome::Message(format!(
                        "no {own_label} login for this site; one is saved in {}. Tell the user where it is saved so they can say “sign me in as …” or “use my … password here”.",
                        where_.join(", ")
                    )));
                }
                fill::Plan::Nothing => {
                    let _ = reply.send(agent::FillOutcome::Message(nothing_msg(&own_label, bw_error)));
                }
            }
        });
    }

    /// Resolves a pending fill confirmation from the user's spoken/typed answer (called by the agent
    /// before invoking the model).
    pub fn answer_pending_fill(&mut self, answer: fill::CrossAnswer, reply: Sender<Option<String>>, tx: &mut Tx) {
        let Some(p) = self.shared.pending_fill.lock().unwrap().take() else {
            let _ = reply.send(None);
            return;
        };
        match answer {
            fill::CrossAnswer::Cancel => {
                let _ = reply.send(Some(tr_with("fill.didnt_fill", &[("account", &fill::account_name(&p.account))])));
            }
            fill::CrossAnswer::Open => {
                if self.active_id() != p.tab_id {
                    let _ = reply.send(Some("error: the tab changed before reopening".into()));
                } else if self.reopen_in(&p.account.persona, tx) {
                    let _ = reply.send(Some(tr_with("persona.reopened_sign_in", &[("persona", &p.their_label)])));
                } else {
                    let _ = reply.send(Some("error: couldn't reopen the tab".into()));
                }
            }
            fill::CrossAnswer::FillHere => {
                if self.active_id() != p.tab_id || self.active_persona() != p.tab_persona {
                    let _ = reply.send(Some("error: the tab changed before the password was filled".into()));
                    return;
                }
                let (str_tx, str_rx) = std::sync::mpsc::channel();
                reveal_and_fill(self.shared.clone(), p.tab_id, p.account, p.crossing.then_some(p.here_label), str_tx);
                std::thread::spawn(move || {
                    let _ = reply.send(str_rx.recv_timeout(Duration::from_secs(30)).ok());
                });
            }
        }
    }

    /// Resolves a pending fill confirmation from a button click in the assistant panel.
    pub fn resolve_pending_fill_ui(&mut self, answer: fill::CrossAnswer, tx: &mut Tx) {
        let Some(p) = self.shared.pending_fill.lock().unwrap().take() else { return };
        match answer {
            fill::CrossAnswer::Cancel => {
                let msg = tr_with("fill.didnt_fill", &[("account", &fill::account_name(&p.account))]);
                self.set_status(msg.clone(), Kind::Done, tx);
                self.add_log(Role::Note, msg, false);
            }
            fill::CrossAnswer::Open => {
                if self.active_id() == p.tab_id && self.reopen_in(&p.account.persona, tx) {
                    let msg = tr_with("persona.reopened_sign_in", &[("persona", &p.their_label)]);
                    self.set_status(msg.clone(), Kind::Done, tx);
                    self.add_log(Role::Done, msg, false);
                }
            }
            fill::CrossAnswer::FillHere => {
                if self.active_id() == p.tab_id && self.active_persona() == p.tab_persona {
                    let persona = Some(p.account.persona.clone());
                    reveal_and_fill(self.shared.clone(), p.tab_id, p.account, p.crossing.then_some(p.here_label), status_reply(&self.shared, persona));
                }
            }
        }
    }

    /// Every persona's id, for threads that can't reach `prefs`.
    fn persona_ids(&self) -> Vec<String> {
        self.prefs.personas.iter().map(|p| p.id.clone()).collect()
    }

    /// A function naming personas by id, for threads that can't reach `prefs`.
    fn persona_names(&self) -> impl Fn(&str) -> String + Send + 'static {
        let list = self.prefs.personas.clone();
        move |id: &str| list.iter().find(|p| p.id == id).unwrap_or(&list[0]).label()
    }

    /// The key button: unlocks Bitwarden via Touch ID if locked, fills when unambiguous, opens a
    /// menu of accounts (account · source) when several or cross-persona, and keeps offering the
    /// Hail Keychain if Bitwarden hangs or fails.
    fn fill_from_key_button(&mut self) {
        let Some(t) = self.active_tab() else { return };
        let (tab, url, persona) = (t.id, t.url.clone(), self.persona(&t.persona).id.clone());
        let bw_account_id = self.persona(&persona).bitwarden.as_ref().map(|b| b.account_id.clone());
        let (shared, known) = (self.shared.clone(), self.persona_ids());
        std::thread::spawn(move || {
            let outcome = crate::bitwarden::manager().lookup_for_fill(&url, &persona, &known);
            shared.clone().ui(move |ui, tx| {
                if ui.active_id() != tab {
                    return;
                }
                let accounts = outcome.accounts;
                // If Bitwarden errored (e.g. 10 s timeout or session ended elsewhere), show its
                // message while STILL offering any Hail Keychain accounts saved for this site.
                if let Some(ref err) = outcome.bw_error {
                    ui.set_status(err.user_message(), Kind::Error, tx);
                    if !accounts.is_empty() {
                        ui.key_menu(tab, accounts, tx);
                        return;
                    }
                    match err {
                        crate::bitwarden::BwError::SessionExpired => {
                            if let Some(id) = bw_account_id {
                                ui.open_bitwarden_unlock(id, tx);
                            }
                        }
                        crate::bitwarden::BwError::NotInstalled => {
                            ui.settings.bw_connecting = true;
                            ui.open_settings(Some(Pane::Passwords), tx);
                        }
                        _ => {}
                    }
                    return;
                }
                match fill::plan(&accounts, &persona, None) {
                    fill::Plan::Fill(account) => {
                        let pid = account.persona.clone();
                        reveal_and_fill(shared, tab, account, None, status_reply(&ui.shared, Some(pid)));
                    }
                    fill::Plan::Nothing => {
                        let msg = if outcome.persona_uses_bitwarden && url.starts_with("https://") {
                            tr_with("bw.fill.none", &[("persona", &ui.persona(&persona).label())])
                        } else {
                            tr_with("fill.none", &[("site", &library::host(&url))])
                        };
                        ui.set_status(msg, Kind::Error, tx);
                    }
                    _ => ui.key_menu(tab, accounts, tx),
                }
            });
        });
    }

    /// The key button's menu of accounts for tab `tab`.
    fn key_menu(&mut self, tab: u64, accounts: Vec<vault::Account>, tx: &mut Tx) {
        let own = self.active_persona();
        let mut menu = rune::PopupMenu::new();
        for (i, a) in accounts.iter().enumerate().filter(|(_, a)| a.persona == own) {
            menu = menu.item(rune::PopupItem::new(i.to_string(), format!("{}  ·  {}", fill::account_name(a), a.source)));
        }
        for p in self.prefs.personas.iter().filter(|p| p.id != own) {
            let theirs: Vec<rune::PopupItem> =
                accounts.iter().enumerate().filter(|(_, a)| a.persona == p.id).map(|(i, a)| rune::PopupItem::new(i.to_string(), format!("{}  ·  {}", fill::account_name(a), a.source))).collect();
            if !theirs.is_empty() {
                if !menu.entries().is_empty() {
                    menu = menu.separator();
                }
                menu = menu.submenu(tr_with("fill.also_saved", &[("persona", &p.label())]), rune::PopupMenu::new().items(theirs));
            }
        }
        tx.popup_menu(menu, "keybtn", move |ui: &mut Ui, picked, tx| {
            let Some(account) = picked.and_then(|i| i.parse::<usize>().ok()).and_then(|i| accounts.get(i)).cloned() else { return };
            if ui.active_id() != tab {
                return;
            }
            if account.persona == ui.active_persona() {
                let pid = account.persona.clone();
                reveal_and_fill(ui.shared.clone(), tab, account, None, status_reply(&ui.shared, Some(pid)));
            } else {
                ui.ask_cross(tab, account, tx);
            }
        });
    }

    /// Another persona's login was chosen in a tab of this one: "Open in Personal" (the default) or
    /// "Fill here anyway", asked in a native alert.
    fn ask_cross(&mut self, tab: u64, account: vault::Account, tx: &mut Tx) {
        let (theirs, here) = (self.persona(&account.persona).label(), self.persona(&self.active_persona()).label());
        let answer = rune::MessageDialog::warning(tr_with("fill.cross_title", &[("persona", &theirs), ("account", &fill::account_name(&account))]))
            .detail(tr_with("fill.cross_detail", &[("persona", &theirs), ("here", &here)]))
            .button(rune::MessageButton::default_action(tr_with("fill.open_in", &[("persona", &theirs)])))
            .button(rune::MessageButton::new(tr("fill.fill_anyway")))
            .button(rune::MessageButton::cancel(tr("fill.cancel")))
            .show();
        match answer {
            Some(0) => self.cross_fill(tab, account, Cross::Open, tx),
            Some(1) => self.cross_fill(tab, account, Cross::FillHere, tx),
            _ => {}
        }
    }

    /// What the user chose for another persona's login: reopen the page in that persona, or fill
    /// this tab anyway (a shared login), which the fill line then says.
    pub fn cross_fill(&mut self, tab: u64, account: vault::Account, choice: Cross, tx: &mut Tx) {
        if self.active_id() != tab {
            return;
        }
        match choice {
            Cross::Open => {
                self.reopen_in(&account.persona, tx);
            }
            Cross::FillHere => {
                let here = self.persona(&self.active_persona()).label();
                let pid = account.persona.clone();
                reveal_and_fill(self.shared.clone(), tab, account, Some(here), status_reply(&self.shared, Some(pid)));
            }
        }
    }

    // ── Saving logins ─────────────────────────────────────

    /// A login, sign-up or password-change form was submitted in tab `id` (from `login_capture.js`
    /// via wry IPC). Waits for the page to leave the login form before offering to save.
    pub fn login_submitted(&mut self, id: u64, origin: String, username: String, password: String, is_password_change: bool, tx: &mut Tx) {
        let Some(persona) = self.tabs.iter().find(|t| t.id == id).map(|t| self.persona(&t.persona).id.clone()) else { return };
        let now = tx.clock();
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            t.pending_login = Some(save_login::PendingLogin::new(origin, username, password, persona, is_password_change, now));
        }
        tx.wake_at(now + save_login::SPA_POLL_STEP_SECS);
    }

    /// The user clicked an ordinary navigation link while a password field was still visible,
    /// abandoning any pending login submission on tab `id`.
    pub fn login_abandoned(&mut self, id: u64) {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            t.pending_login = None;
        }
    }

    /// Lightweight check for SPA sign-ins (or password-change forms that reset to empty) without a
    /// full page load.
    fn query_login_form(&self, id: u64) {
        let js = agent::wrap("loginForm()");
        let app = self.shared.app.get().cloned();
        web::with(id, move |v| {
            v.evaluate_script_with_callback(&js, move |r| {
                let v: Value = serde_json::from_str(&r).unwrap_or_default();
                let v = match &v {
                    Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
                    _ => v,
                };
                let has_pw = v["hasPassword"].as_bool().unwrap_or(true);
                let all_empty = v["allEmpty"].as_bool().unwrap_or(false);
                let invalid = v["invalid"].as_bool().unwrap_or(false);
                if let Some(app) = &app {
                    app.update(move |ui, tx| ui.spa_login_check(id, has_pw, all_empty, invalid, tx));
                }
            })
        });
    }

    fn spa_login_check(&mut self, id: u64, has_password: bool, pw_empty: bool, pw_invalid: bool, tx: &mut Tx) {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else { return };
        t.login = has_password;
        let now = tx.clock();
        // For SPA password-change forms that clear inputs in place, wait at least 1.2 s after
        // submit so a form that wipes fields optimistically before the server responds doesn't fire early.
        let change_cleared = has_password
            && pw_empty
            && !pw_invalid
            && t.pending_login.as_ref().is_some_and(|p| p.is_password_change && now - p.submitted_at >= 1.2);
        if has_password && !change_cleared {
            return;
        }
        if let Some(pending) = t.pending_login.take() {
            let url = web::current_url(id).unwrap_or_else(|| t.url.clone());
            if now - pending.submitted_at <= save_login::PENDING_TTL_SECS && save_login::same_site(&pending.origin, &url) {
                self.evaluate_save_offer(id, pending, url);
            }
        }
    }

    /// Checks saved logins for the tab's persona off the UI thread, then shows the banner if the
    /// login is new or its password changed.
    fn evaluate_save_offer(&self, tab: u64, pending: save_login::PendingLogin, current_url: String) {
        let persona = self.persona(&pending.persona).clone();
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let accounts = vault::find(&pending.origin);
            let writable: Vec<&str> = vault::save_destinations(&persona.id).into_iter().map(|(id, _)| id).collect();
            let decision = save_login::decide_offer(&pending.origin, &pending.username, pending.password(), &persona, &accounts, vault::reveal, &writable);
            if let save_login::OfferDecision::Offer { update, username, default_store } = decision {
                let shown_origin = vault::origin_of(&current_url).unwrap_or_else(|| pending.origin.clone());
                shared.ui(move |ui, tx| ui.show_save_offer(tab, pending, username, shown_origin, default_store, update, tx));
            }
        });
    }

    fn show_save_offer(&mut self, tab: u64, pending: save_login::PendingLogin, username: String, shown_origin: String, store: String, update: bool, tx: &mut Tx) {
        let current_persona = self.tabs.iter().find(|t| t.id == tab).map(|t| self.persona(&t.persona).id.clone());
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) else { return };
        if current_persona.as_deref() != Some(pending.persona.as_str()) || (t.login && !pending.is_password_change) {
            return;
        }
        let until = tx.clock() + save_login::BANNER_TTL_SECS;
        let mut offer = save_login::SaveOffer::new(
            pending.origin.clone(),
            shown_origin,
            username,
            pending.password().to_owned(),
            pending.persona,
            store,
            update,
            Some(until),
        );
        offer.from_password_change = pending.is_password_change;
        if offer.left_site(&t.url) {
            return;
        }
        t.save_offer = Some(offer);
        tx.wake_at(until);
    }

    /// Short, password-free summary of the active tab's visible save banner, for the assistant.
    pub fn save_offer_summary(&self) -> Option<String> {
        let offer = self.active_tab()?.save_offer.as_ref()?;
        let persona = self.persona(&offer.persona).label();
        let store = vault::source_name(&offer.store);
        let site = save_login::display_host(&offer.origin);
        let action = if offer.update { "update" } else { "save" };
        if offer.username.is_empty() {
            Some(format!("Save password banner is showing to {action} the password for {site} in {persona} ({store})."))
        } else {
            Some(format!("Save password banner is showing to {action} the password for {} on {site} in {persona} ({store}).", offer.username))
        }
    }

    /// Selects a destination store on the active tab's save banner.
    pub fn set_save_offer_store(&mut self, store: String) {
        if let Some(offer) = self.tabs.get_mut(self.active).and_then(|t| t.save_offer.as_mut()) {
            offer.store = store;
        }
    }

    /// Dismisses the active tab's save banner ("Not Now") without saving or blacklisting.
    pub fn dismiss_save_offer(&mut self) -> bool {
        self.tabs.get_mut(self.active).and_then(|t| t.save_offer.take()).is_some()
    }

    /// Dismisses the active tab's save banner and adds its site to that persona's `never_save` list.
    /// Returns `Some((site, persona_label))` if a banner was showing.
    pub fn never_save_offer(&mut self, tx: &mut Tx) -> Option<(String, String)> {
        let offer = self.tabs.get_mut(self.active)?.save_offer.take()?;
        let origin = offer.origin.clone();
        let pid = offer.persona.clone();
        let site = save_login::display_host(&origin);
        let persona_name = self.persona(&pid).label();
        self.edit_personas(
            move |list| {
                if let Some(p) = list.iter_mut().find(|p| p.id == pid)
                    && !p.never_save.iter().any(|o| o == &origin)
                {
                    p.never_save.push(origin.clone());
                }
            },
            tx,
        );
        Some((site, persona_name))
    }

    /// Saves the login from the active tab's visible banner into that tab's persona and chosen
    /// store (off the UI thread). Refuses if no banner is showing.
    pub fn accept_save_offer(&mut self, reply: Option<Sender<Result<String, String>>>, _tx: &mut Tx) {
        let Some(t) = self.tabs.get_mut(self.active) else {
            if let Some(r) = reply {
                let _ = r.send(Err("no save-password banner is showing".into()));
            }
            return;
        };
        let Some(offer) = t.save_offer.as_mut() else {
            if let Some(r) = reply {
                let _ = r.send(Err("no save-password banner is showing".into()));
            }
            return;
        };
        if offer.saving {
            if let Some(r) = reply {
                let _ = r.send(Err("already saving this password".into()));
            }
            return;
        }
        offer.saving = true;
        let tab_id = t.id;
        let login = offer.to_login();
        let origin = offer.origin.clone();
        let username = offer.username.clone();
        let persona_id = offer.persona.clone();
        let store = offer.store.clone();
        let persona_name = self.persona(&persona_id).label();
        let shared = self.shared.clone();
        let is_voice = reply.is_some();
        std::thread::spawn(move || {
            let result = vault::save_to(&store, &login, &persona_id);
            match result {
                Ok(outcome) => {
                    let msg = save_login::confirmation_line(&outcome, &persona_name);
                    crate::refresh_logins(&shared);
                    let reply_msg = msg.clone();
                    shared.ui(move |ui, tx| {
                        if let Some(tab) = ui.tabs.iter_mut().find(|t| t.id == tab_id)
                            && tab.save_offer.as_ref().is_some_and(|o| o.origin == origin && o.username == username && o.persona == persona_id && o.saving)
                        {
                            tab.save_offer = None;
                        }
                        if !is_voice {
                            ui.set_status(msg.clone(), Kind::Done, tx);
                            ui.add_log(Role::Done, msg, false);
                        }
                    });
                    if let Some(r) = reply {
                        let _ = r.send(Ok(reply_msg));
                    }
                }
                Err(e) => {
                    let err_for_ui = e.clone();
                    shared.ui(move |ui, tx| {
                        if let Some(offer) = ui.tabs.iter_mut().find(|t| t.id == tab_id).and_then(|t| t.save_offer.as_mut())
                            && offer.origin == origin
                            && offer.username == username
                            && offer.persona == persona_id
                        {
                            offer.saving = false;
                        }
                        if !is_voice {
                            ui.set_status(err_for_ui, Kind::Error, tx);
                        }
                    });
                    if let Some(r) = reply {
                        let _ = r.send(Err(e));
                    }
                }
            }
        });
    }

    /// The banner's store & options menu: every writable source for the tab's persona (current
    /// checked), plus "Never for this site".
    fn save_store_menu(&mut self, tx: &mut Tx) {
        let Some((persona_id, current)) = self.active_tab().and_then(|t| t.save_offer.as_ref()).map(|o| (o.persona.clone(), o.store.clone())) else {
            return;
        };
        let mut menu = rune::PopupMenu::new();
        let destinations = vault::save_destinations(&persona_id);
        for (id, name) in &destinations {
            menu = menu.item(rune::PopupItem::new(format!("store:{id}"), *name).checked(*id == current));
        }
        if !destinations.is_empty() {
            menu = menu.separator();
        }
        menu = menu.item(rune::PopupItem::new("never", tr("save.never_for_site")));
        tx.popup_menu(menu, "save-store", |ui: &mut Ui, picked, tx| match picked {
            Some("never") => {
                ui.never_save_offer(tx);
            }
            Some(s) if let Some(id) = s.strip_prefix("store:") => {
                ui.set_save_offer_store(id.to_owned());
            }
            _ => {}
        });
    }

    // ── Updates ───────────────────────────────────────────

    pub fn check_updates(&mut self, manual: bool) {
        if manual {
            self.update_state = UpdateState::Working;
            self.update_text = tr("update.checking").into();
        }
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let test_tag = std::env::var("VOICE_BROWSER_UPDATE_TAG").ok();
            let result = updater::check(crate::VERSION, test_tag.as_deref()).map(|r| {
                // Never offer again a release that already failed to start here.
                let rejected = updater::rolled_back(&updater::notice_path(), crate::VERSION);
                r.filter(|r| Some(&r.tag_name) != rejected.as_ref())
            });
            shared.ui(move |ui, _| ui.update_checked(result, manual));
        });
    }

    fn update_checked(&mut self, result: Result<Option<updater::Release>, String>, manual: bool) {
        let (state, text) = match result {
            Ok(Some(r)) => {
                let text = tr_with("update.ready", &[("version", &r.tag_name.trim_start_matches('v'))]);
                self.update = Some(r);
                (UpdateState::Ready, text)
            }
            Ok(None) => (UpdateState::Current, tr_with("update.current", &[("version", &crate::VERSION)])),
            // Background checks fail quietly (offline, no token); a click shows why.
            Err(e) if manual => (UpdateState::Error, tr_with("update.check_failed", &[("error", &e)])),
            Err(_) => return,
        };
        self.update_state = state;
        self.update_text = text;
    }

    pub fn install_update(&mut self, tx: &mut Tx) {
        let Some(release) = self.update.clone() else { return };
        self.update_state = UpdateState::Working;
        self.update_text = tr("update.installing").into();
        self.set_status(tr("status.downloading_update").into(), Kind::Busy, tx);
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let target = updater::current_target()?;
                let stage = updater::prepare(&release, &target)?;
                updater::install(&stage, &target, &release.tag_name, &updater::notice_path())
            })();
            match result {
                // The helper swaps the app once this process is gone, then reopens it.
                Ok(()) => shared.ui(|ui, tx| ui.quit(tx)),
                Err(e) => shared.ui(move |ui, tx| {
                    let text = tr_with("update.install_failed", &[("error", &e)]);
                    ui.update_state = UpdateState::Error;
                    ui.update_text = text.clone();
                    ui.set_status(text, Kind::Error, tx);
                }),
            }
        });
    }

    // ── Sidebar & assistant panel widths ─────────────────

    /// The width of the sidebar's sheet now; the rail's when it's folded.
    fn sidebar_extent(&self) -> f32 {
        if self.prefs.layout == "side" && !self.prefs.sidebar { RAIL_W - GAP } else { self.prefs.sidebar_width }
    }

    /// Minimum width reserved for the non-panel toolbar + page area. When the expanded sidebar is
    /// hidden, the toolbar carries macOS traffic-light insets and the sidebar toggle button (~120pt
    /// extra), so it needs more horizontal room to keep the address field and controls in bounds.
    fn min_page_span(&self) -> f32 {
        let sidebar_open = self.prefs.layout == "side" || self.prefs.sidebar;
        let rail = self.prefs.layout == "side" && !self.prefs.sidebar;
        if !sidebar_open {
            MIN_PAGE_W + 120.0
        } else if rail {
            (MIN_PAGE_W + 120.0 - (RAIL_W + GAP)).max(MIN_PAGE_W)
        } else {
            MIN_PAGE_W
        }
    }

    /// Effective `(sidebar_width, panel_width)` clamped to fit `self.window_width` while keeping
    /// at least `min_page_span()` for the browser page and toolbar.
    fn effective_split_widths(&self) -> (f32, f32) {
        let mut sw = self.prefs.sidebar_width.clamp(SIDEBAR_MIN, SIDEBAR_MAX);
        let mut pw = self.prefs.panel_width.clamp(PANEL_MIN, PANEL_MAX);
        if self.window_width <= 0.0 {
            return (sw, pw);
        }
        let sidebar_open = self.prefs.layout == "side" || self.prefs.sidebar;
        let rail = self.prefs.layout == "side" && !self.prefs.sidebar;
        let sb_fixed = if !sidebar_open {
            0.0
        } else if rail {
            RAIL_W + GAP
        } else {
            GAP * 2.0
        };
        let p_fixed = if self.prefs.panel { GAP * 2.0 } else { 0.0 };
        let budget = (self.window_width - self.min_page_span() - sb_fixed - p_fixed).max(0.0);
        match (sidebar_open && !rail, self.prefs.panel) {
            (true, true) => {
                let over = (sw + pw) - budget;
                if over > 0.0 {
                    let trim_p = over.min((pw - PANEL_MIN).max(0.0));
                    pw -= trim_p;
                    let trim_s = (over - trim_p).min((sw - SIDEBAR_MIN).max(0.0));
                    sw -= trim_s;
                    let still_over = (sw + pw) - budget;
                    if still_over > 0.0 {
                        // Window is narrower than SIDEBAR_MIN + PANEL_MIN + MIN_PAGE_W: keep trimming
                        // proportionally down to emergency floors so the page & toolbar never overflow.
                        let extra_p = (still_over * 0.6).min((pw - 180.0).max(0.0));
                        pw -= extra_p;
                        let extra_s = (still_over - extra_p).min((sw - 140.0).max(0.0));
                        sw -= extra_s;
                    }
                }
            }
            (true, false) => sw = sw.min(budget.max(140.0)),
            (false, true) => pw = pw.min(budget.max(180.0)),
            (false, false) => {}
        }
        (sw.round(), pw.round())
    }

    /// Available width for `toolbar` in the current window layout.
    fn toolbar_width(&self, sidebar_shown: bool, panel: bool) -> f32 {
        if self.window_width <= 0.0 {
            return 1280.0;
        }
        let (eff_sw, eff_pw) = self.effective_split_widths();
        let panel_taken = if panel { eff_pw + GAP * 2.0 } else { 0.0 };
        let sb_taken = if sidebar_shown { eff_sw + GAP * 2.0 } else { 0.0 };
        (self.window_width - panel_taken - sb_taken).max(0.0)
    }

    /// Upper bound on sidebar width that keeps the page area usable in the current window.
    fn sidebar_cap(&self) -> f32 {
        if self.window_width <= 0.0 {
            return SIDEBAR_MAX;
        }
        let (_, eff_pw) = self.effective_split_widths();
        let panel_taken = if self.prefs.panel { eff_pw + GAP * 2.0 } else { 0.0 };
        let avail = self.window_width - panel_taken - self.min_page_span() - GAP * 2.0;
        avail.clamp(SIDEBAR_MIN, SIDEBAR_MAX)
    }

    /// Upper bound on assistant panel width that keeps the page area usable in the current window.
    fn panel_cap(&self) -> f32 {
        if self.window_width <= 0.0 {
            return PANEL_MAX;
        }
        let (eff_sw, _) = self.effective_split_widths();
        let sidebar_open = self.prefs.layout == "side" || self.prefs.sidebar;
        let sidebar_taken = if !sidebar_open {
            0.0
        } else if self.prefs.layout == "side" && !self.prefs.sidebar {
            RAIL_W + GAP
        } else {
            eff_sw + GAP * 2.0
        };
        let avail = self.window_width - sidebar_taken - self.min_page_span() - GAP * 2.0;
        avail.clamp(PANEL_MIN, PANEL_MAX)
    }

    /// Follows a drag of the sidebar's edge to `w` without saving. In the side layout it folds into
    /// the rail once `w` is nearer the rail's width than the minimum (like an NSSplitView collapsing),
    /// keeping the width it had for when it opens again; past that point it opens, at least at the
    /// minimum. Tabs on top have no rail, so their sidebar stops at the minimum.
    fn resize_sidebar(&mut self, w: f32) {
        if self.prefs.layout == "side" {
            self.prefs.sidebar = w >= (RAIL_W - GAP + SIDEBAR_MIN) / 2.0;
        }
        let max = self.sidebar_cap();
        self.prefs.sidebar_width = if self.prefs.sidebar { w.clamp(SIDEBAR_MIN, max).round() } else { self.shared.config().sidebar_width };
    }

    /// Saves what a drag of the sidebar's edge left: once, on release, not on every move.
    fn save_sidebar(&mut self, tx: &mut Tx) {
        let (open, width, saved) = (self.prefs.sidebar, self.prefs.sidebar_width, self.shared.config());
        if saved.sidebar_width != width {
            self.set_pref("sidebar_width", json!(width), tx);
        }
        if saved.sidebar != open {
            self.set_pref("sidebar", json!(open), tx);
        }
    }

    /// Follows a drag of the assistant panel's edge to `w` without saving.
    fn resize_panel(&mut self, w: f32) {
        let max = self.panel_cap();
        self.prefs.panel_width = w.clamp(PANEL_MIN, max).round();
    }

    /// Saves the assistant panel width once on release (or double-click reset).
    fn save_panel(&mut self, tx: &mut Tx) {
        let (width, saved) = (self.prefs.panel_width, self.shared.config());
        if saved.panel_width != width {
            self.set_pref("panel_width", json!(width), tx);
        }
    }

    // ── Settings window ───────────────────────────────────

    pub fn open_settings(&mut self, pane: Option<Pane>, tx: &mut Tx) {
        if let Some(p) = pane {
            self.settings.pane = p;
        }
        match (&self.settings.window, self.settings.open) {
            // Already open (perhaps behind the browser): bring it forward.
            (Some(w), true) => w.focus(),
            _ => {
                self.settings.open = true;
                let empty = settings::is_empty_hail(&self.prefs, &self.shared.library);
                self.settings.prepare(&self.prefs, empty);
                crate::refresh_logins(&self.shared);
                self.settings.window = Some(tx.open_shared_window(settings::window(self)));
            }
        }
    }

    /// The window went to the background: the suggestions panel floats above other apps, so it goes.
    pub fn window_focus(&mut self, focused: bool, tx: &mut Tx) {
        if !focused && self.addr_focus {
            self.end_address();
            tx.blur();
        }
    }

    fn set_page_rect(&mut self, r: [f32; 4]) {
        web::layout(r, if self.framed() { 12.0 } else { 0.0 });
    }

    fn framed(&self) -> bool {
        self.prefs.layout == "side" || self.prefs.sidebar || self.prefs.panel
    }
}

/// The key button's look: the tab's persona has a login (or unlocked Bitwarden), its Bitwarden
/// source is locked (or needs the master password again), or only other personas have a login.
#[derive(Clone, Debug, PartialEq)]
pub enum KeyLook {
    Own,
    Locked,
    NeedsMasterPassword,
    Elsewhere(Vec<String>),
}

/// What the user chose for another persona's login.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cross {
    Open,
    FillHere,
}

/// Where a fill from the key button reports: the status line (with the account's persona icon),
/// and the assistant panel when it filled (an assistant fill reaches the panel as the assistant's
/// own step).
fn status_reply(shared: &Arc<Shared>, persona: Option<String>) -> Sender<String> {
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let shared = shared.clone();
    std::thread::spawn(move || {
        if let Ok(r) = rx.recv_timeout(Duration::from_secs(30)) {
            let failed = r.starts_with("error");
            shared.status_for_persona(&r, if failed { Kind::Error } else { Kind::Done }, if failed { None } else { persona.as_deref() });
            if !failed {
                shared.log(Role::Done, &r);
            }
        }
    });
    tx
}

/// Deletes a deleted persona's emptied data store a second from now, when the objects its pages
/// and the emptying left behind are gone (WebKit refuses while one lives); a refusal is tried
/// again a second later, `tries` times in all.
fn delete_store(shared: Arc<Shared>, store: [u8; 16], tries: u32) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        let again = shared.clone();
        shared.ui(move |_, _| {
            web::delete_store(store, move |ok| {
                if !ok && tries > 1 {
                    delete_store(again, store, tries - 1);
                } else if !ok {
                    eprintln!("[persona] WebKit kept the (emptied) data store of a deleted persona");
                }
            });
        });
    });
}

/// Reads the account's password from its source off the UI thread, then fills it into tab `tab`.
/// `crossed` names the tab's persona when the user chose another persona's login for it.
fn reveal_and_fill(shared: Arc<Shared>, tab: u64, account: vault::Account, crossed: Option<String>, reply: Sender<String>) {
    std::thread::spawn(move || {
        match vault::reveal(&account) {
            Ok(password) => {
                shared.ui(move |ui, _| {
                    let line = fill::line(&account, &ui.persona(&account.persona).label(), crossed.as_deref());
                    fill_with(tab, &account, &password, line, reply);
                });
            }
            Err(e) => drop(reply.send(format!("error: {e}"))),
        }
    });
}

/// Fills a saved login into tab `tab` and reports `line` (account · persona · source). The password
/// goes straight into the page; neither the reply nor any log carries it.
fn fill_with(tab: u64, account: &vault::Account, password: &str, line: String, reply: Sender<String>) {
    // The page checks the origin too, but the password shouldn't reach a page that already left.
    if web::current_url(tab).and_then(|u| vault::origin_of(&u)).as_deref() != Some(account.origin.as_str()) {
        let _ = reply.send("error: the page moved to another site before the password was filled".into());
        return;
    }
    let js = agent::wrap(&format!(
        "fillLogin({}, {}, {})",
        Value::String(account.username.clone()),
        Value::String(password.to_owned()),
        Value::String(account.origin.clone())
    ));
    let r2 = reply.clone();
    let found = web::with(tab, move |v| {
        v.evaluate_script_with_callback(&js, move |r| {
            let r: Value = serde_json::from_str(&r).unwrap_or(Value::String(r));
            let r = match &r {
                Value::String(s) if s.starts_with('{') => serde_json::from_str(s).unwrap_or(r),
                _ => r,
            };
            // The page's own text never reaches the model: a hostile script on the site could put
            // the password it was just handed into its error. Only page.js's known errors pass.
            let msg = match r.get("__error").and_then(Value::as_str) {
                Some(e) => format!("error: {}", fill_error(e)),
                None => line.clone(),
            };
            let _ = r2.send(msg);
        })
    });
    if found.is_none() {
        let _ = reply.send("error: the tab was closed".into());
    }
}

/// What a failed fill tells the model: one of `fillLogin`'s own errors (page.js), else a fixed line.
fn fill_error(page_said: &str) -> &'static str {
    const KNOWN: [&str; 2] = ["the page changed site before the password was filled", "no password field on this page"];
    KNOWN.into_iter().find(|k| *k == page_said).unwrap_or("the page refused the login form")
}

/// Frame hook: hides an answer whose time is up, and notices when the page took the keyboard from
/// a Rune field (Rune never sees a click on the page).
pub fn poll(ui: &mut Ui, _t: f64, tx: &mut Tx) -> bool {
    #[cfg(target_os = "linux")]
    if web::pump() {
        tx.wake_after(Duration::from_millis(16));
    }
    let mut changed = ui.track_loads(tx);
    if let Hud::Answer { until: Some(u), .. } = ui.hud
        && tx.clock() >= u
    {
        ui.hide_hud();
        changed = true;
    }
    if let Some((_, u)) = ui.flash
        && tx.clock() >= u
    {
        ui.flash = None;
        changed = true;
    }
    if let Some((_, u)) = ui.copied_entry
        && tx.clock() >= u
    {
        ui.copied_entry = None;
        changed = true;
    }
    if let Some(started) = ui.bw_shake {
        if started.elapsed() >= Duration::from_millis(380) {
            ui.bw_shake = None;
        } else {
            tx.wake_after(Duration::from_millis(16));
        }
        changed = true;
    }
    if crate::bitwarden::check_idle_lock(ui.prefs.lock_timeout_mins) {
        changed = true;
    } else if ui.prefs.lock_timeout_mins > 0 && crate::bitwarden::manager().any_unlocked() {
        tx.wake_after(Duration::from_secs(15));
    }
    let now = tx.clock();
    let mut spa_checks: Vec<u64> = Vec::new();
    for t in &mut ui.tabs {
        if let Some(offer) = &t.save_offer
            && !offer.saving
            && let Some(until) = offer.expires_at
        {
            if now >= until {
                t.save_offer = None;
                changed = true;
            } else {
                tx.wake_at(until);
            }
        }
        let tab_loading = t.loading();
        if let Some(pending) = &mut t.pending_login {
            let age = now - pending.submitted_at;
            if age > save_login::PENDING_TTL_SECS || (!pending.saw_load && age > save_login::SPA_POLL_MAX_SECS) {
                t.pending_login = None;
            } else if !pending.saw_load && !tab_loading {
                if now - pending.last_check >= save_login::SPA_POLL_STEP_SECS {
                    pending.last_check = now;
                    spa_checks.push(t.id);
                }
                tx.wake_at(pending.last_check + save_login::SPA_POLL_STEP_SECS);
            }
        }
    }
    for id in spa_checks {
        ui.query_login_form(id);
    }
    // The page can also take the keys itself (the assistant focusing a link); a Rune field that
    // still looked focused would then lose Space and Return to the page.
    if ui.busy && ui.working_started.is_some() {
        tx.wake_after(Duration::from_secs(1));
        changed = true;
    }
    if ui.addr_focus || ui.composer_focus {
        if web::page_has_focus() {
            if ui.addr_focus {
                ui.end_address();
            }
            ui.composer_focus = false;
            tx.blur();
            changed = true;
        } else {
            tx.wake_after(Duration::from_millis(250));
        }
    }
    changed
}

/// Keys nothing else took: Escape drops a dictation, silences active speech or stops a running agent (in both HUD
/// and panel modes), then dismisses any save-password banner.
pub fn on_key(ui: &mut Ui, ev: &KeyEvent, _: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        if ui.dictation != Dictation::Off {
            ui.cancel_dictation();
            return true;
        }
        if ui.tts_speaking {
            ui.stop_speaking();
            return true;
        }
        if ui.busy || ui.hud != Hud::Hidden {
            ui.cancel();
            return true;
        }
        if ui.prefs.panel && ui.resumable.is_some() {
            ui.dismiss_resumable();
            return true;
        }
        if ui.prefs.panel && ui.dismiss_active_error() {
            return true;
        }
        if ui.dismiss_save_offer() {
            return true;
        }
    }
    false
}

pub fn is_start(url: &str) -> bool {
    url.is_empty() || url.starts_with("vb:") || url == "about:blank"
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            if u.scheme() == "file" {
                return u.to_file_path().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
            }
            u.host_str().map(|h| h.trim_start_matches("www.").to_owned())
        })
        .unwrap_or_else(|| url.to_owned())
}

fn tab_title(t: &Tab) -> String {
    if !t.title.is_empty() {
        t.title.clone()
    } else if t.url.starts_with(HISTORY) {
        tr("browsing.title").into()
    } else if t.url.starts_with(DOWNLOADS) {
        tr("downloads.title").into()
    } else if is_start(&t.url) {
        tr("menu.start_page").into()
    } else {
        let h = host_of(&t.url);
        if h.is_empty() { tr("menu.new_tab").into() } else { h }
    }
}

fn favicon_url(url: &str) -> String {
    vault::origin_of(url).map(|o| format!("{o}/favicon.ico")).unwrap_or_default()
}

/// Whether `url` is an HTTP(S) favicon URL or a raster `data:image/...;base64,...` URL.
fn is_fetchable_icon(url: &str) -> bool {
    if url.starts_with("https://") || url.starts_with("http://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("data:") else { return false };
    let Some((meta, data)) = rest.split_once(',') else { return false };
    let meta = meta.to_ascii_lowercase();
    meta.starts_with("image/") && !meta.starts_with("image/svg") && meta.ends_with(";base64") && !data.is_empty() && data.len() <= (2 << 20)
}

fn decode_icon_bytes(bytes: &[u8]) -> Option<Pixels> {
    // The bytes come from the web: refuse huge images instead of allocating for them.
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(16 << 20);
    reader.limits(limits);
    let img = reader.decode().ok()?.into_rgba8();
    let img = image::imageops::resize(&img, 64, 64, image::imageops::FilterType::Triangle);
    Some(Pixels::from_rgba(64, 64, img.into_raw()))
}

fn decode_data_icon(url: &str) -> Option<Pixels> {
    use base64::Engine;
    if !is_fetchable_icon(url) || !url.starts_with("data:") {
        return None;
    }
    let (_, data) = url.split_once(',')?;
    let clean: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD.decode(clean.as_bytes()).ok()?;
    decode_icon_bytes(&bytes)
}

/// Downloads or decodes an icon (at most 1 MB, 5 s) and scales it to 64 px for the tab and sidebar rows.
fn fetch_icon(url: &str) -> Option<Pixels> {
    if url.starts_with("data:") {
        return decode_data_icon(url);
    }
    let agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(5))).build().new_agent();
    let mut resp = agent.get(url).header("User-Agent", crate::USER_AGENT).call().ok()?;
    let bytes = resp.body_mut().with_config().limit(1 << 20).read_to_vec().ok()?;
    decode_icon_bytes(&bytes)
}

/// The tile color for a site without an icon, from its host (the same for every launch).
fn letter_color(host: &str) -> Color {
    let hue = host.chars().fold(7u32, |a, c| (a * 31 + c as u32) % 360) as f32;
    hsl(hue, 0.45, 0.52)
}

fn hsl(h: f32, s: f32, l: f32) -> Color {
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
    let d = |v: f32| rune::color::srgb_decode(v + m);
    Color { r: d(r), g: d(g), b: d(b), a: 1.0 }
}

// ── View ─────────────────────────────────────────────────────────────────────

pub fn font(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
}

pub fn label(s: impl Into<String>, size: f32, color: Color) -> El {
    text(s).font(font(size, 400.0)).color(color)
}

pub fn glyph(i: &'static Icon, size: f32, color: Color) -> El {
    icon(i, size).color(color)
}

/// A site's icon: its favicon, a letter tile while it has none, or the Start Page's star.
fn site_icon(ui: &Ui, t: &Theme, url: &str, icon_url: &str, title: &str, px: f32) -> El {
    let internal = if url.starts_with(HISTORY) { Some(&icons::CLOCK) } else if url.starts_with(DOWNLOADS) { Some(&icons::DOWNLOAD) } else { None };
    if let Some(i) = internal {
        return el().size(px, px).radius(px * 0.25).fill(t.accent).center().child(glyph(i, px * 0.7, Color::WHITE));
    }
    if is_start(url) {
        return el().size(px, px).radius(px * 0.25).fill(t.accent).center().child(glyph(&icons::STAR_FILL, px * 0.62, Color::WHITE));
    }
    if let Some(p) = ui.icon_for(icon_url) {
        return el().size(px, px).radius(px * 0.2).pixels(p);
    }
    let host = host_of(url);
    let letter = host.chars().next().or(title.chars().next()).unwrap_or('?').to_uppercase().to_string();
    el().size(px, px).radius(px * 0.25).fill(letter_color(&host)).center().child(text(letter).font(font(px * 0.62, 700.0)).color(Color::WHITE))
}

/// A toolbar capsule of buttons, with a glass edge.
fn capsule(t: &Theme, key: &str) -> El {
    row()
        .key(key)
        .h(34.0)
        .px(2.0)
        .center_y()
        .radius(17.0)
        .fill(t.glass)
        .border_gradient(0.5, t.glass_hi, t.glass_edge)
        .shadow(1.0, 2.0, t.shadow.alpha(0.06))
        .shadow(4.0, 14.0, t.shadow.alpha(0.06))
        .no_window_drag()
}

fn tool_button(t: &Theme, key: &str, i: &'static Icon, help: &str, f: impl Fn(&mut Ui, &mut Tx) + 'static) -> El {
    el().key(key)
        .role("button")
        .label(help)
        .help(help)
        .size(30.0, 30.0)
        .radius(15.0)
        .center()
        .hover(t.hover)
        .press(t.press)
        .on_press_tx(f)
        .child(glyph(i, 17.0, t.text))
}

fn divider(t: &Theme) -> El {
    el().w(0.5).h(16.0).fill(t.sep)
}

pub fn view(ui: &Ui, cx: &mut Cx<Ui>) -> El {
    let dark = ui.forced_dark().unwrap_or(cx.system_dark());
    let t = if ui.several_personas() {
        Theme::with_persona_tint(dark, &ui.persona(&ui.active_persona()).color, cx.accent())
    } else {
        Theme::new(dark, &ui.prefs.accent, cx.accent())
    };
    let chrome = cx.chrome_insets();
    let p = &ui.prefs;
    let side = p.layout == "side";
    let rail = side && !p.sidebar;
    let sidebar_open = side || p.sidebar;
    let panel = p.panel;

    let mut middle = col().key("middle").grow(1.0).min_w(0.0).h_full();
    if !rail {
        middle = middle.child(toolbar(ui, &t, sidebar_open, panel, chrome));
    }
    // The sidebar lists the tabs itself, so the strip only shows while it's closed.
    if !sidebar_open && (ui.visible_tab_indices().len() > 1 || ui.tabs.iter().any(|t| t.pinned) || ui.has_strip_groups()) {
        middle = middle.child(tab_strip(ui, &t));
    }
    if let Some(offer) = ui.active_tab().and_then(|tab| tab.save_offer.as_ref()) {
        middle = middle.child(save_banner(ui, &t, offer, sidebar_open, panel));
    }
    // Keep split frames locked to exact layout points with no spring bounce on window resize or
    // edge drag, so the native WebView hole and side sheets never jitter against each other.
    let snap = |e: El| e.frame_motion(Anim::INSTANT);
    let content = snap(el().key("content").grow(1.0).min_h(0.0).w_full().on_layout(|ui: &mut Ui, r| ui.set_page_rect(r)));
    middle = middle.child(if ui.framed() {
        // Beside the sidebar, its edge is the gap on the left.
        let left = if sidebar_open { 0.0 } else { GAP };
        snap(col().key("content-frame").grow(1.0).min_h(0.0).w_full().pl(left).pr(if panel { 0.0 } else { GAP }).pb(GAP).child(content))
    } else {
        content
    });

    let mut pages = snap(row().key("pages").grow(1.0).min_h(0.0).w_full());
    if sidebar_open {
        pages = pages.child(snap(sidebar(ui, &t, rail, chrome))).child(snap(sidebar_edge()));
    }
    pages = pages.child(snap(middle));
    // Rail: the toolbar spans the rail and the page, and the strip of site icons sits under it. The
    // tree keeps one shape either way, so a drag of the sidebar's edge goes on across a fold.
    let mut main = snap(col().key("main").grow(1.0).min_w(0.0).h_full());
    if rail {
        main = main.child(toolbar(ui, &t, false, panel, chrome));
    }
    let main = main.child(pages);
    // The assistant panel runs the window's full height, beside everything else.
    let mut root = row()
        .key("root")
        .w_full()
        .h_full()
        .window_fill(&t, cx.system_reduced_transparency())
        .on_layout(|ui: &mut Ui, r| ui.window_width = r[2])
        .child(main.grow(1.0).min_w(0.0));
    if panel {
        root = root.child(snap(panel_edge())).child(snap(assistant(ui, &t, chrome)));
    }
    root
}

// ── Toolbar ──────────────────────────────────────────────────────────────────

fn toolbar(ui: &Ui, t: &Theme, sidebar_shown: bool, panel: bool, chrome: rune::ChromeInsets) -> El {
    let side = ui.prefs.layout == "side";
    let pl = if sidebar_shown {
        12.0
    } else if cfg!(target_os = "macos") {
        90.0
    } else {
        12.0 + chrome.leading
    };
    let pr = if panel {
        8.0
    } else if cfg!(target_os = "macos") {
        10.0
    } else {
        10.0 + chrome.trailing
    };
    let avail = ui.toolbar_width(sidebar_shown, panel);
    // Reserve space for fixed toolbar capsules (nav + actions + 4-button ntgroup + optional sbtoggle).
    let fixed_caps = pl
        + pr
        + if !sidebar_shown { 34.0 + 8.0 } else { 0.0 }
        + 64.5
        + if panel { 34.0 } else { 64.5 }
        + 125.5
        + 32.0
        + if ui.update.is_some() { 110.0 } else { 0.0 };
    let free_for_addr = avail - fixed_caps;
    let compact = free_for_addr < 220.0;
    let hide_secondary = free_for_addr < 160.0;
    let addr_budget = if hide_secondary { free_for_addr + 65.0 } else { free_for_addr };
    let gap = if hide_secondary { 4.0 } else if compact { 6.0 } else { 8.0 };

    let mut bar = row()
        .key("toolbar")
        .h(TOOLBAR_H)
        .w_full()
        .center_y()
        .gap(gap)
        .pl(pl)
        .pr(pr)
        .window_drag();
    if !sidebar_shown {
        let help = if side { tr("toolbar.expand_sidebar") } else { tr("toolbar.show_sidebar") };
        bar = bar.child(capsule(t, "sbtoggle").child(tool_button(t, "sidebar", &icons::SIDEBAR, help, |ui, tx| ui.toggle_sidebar(tx))));
    }
    bar = bar.child(
        capsule(t, "nav")
            .child(tool_button(t, "back", &icons::BACK, tr("menu.back"), |ui, _| ui.back()))
            .child(divider(t))
            .child(tool_button(t, "forward", &icons::FORWARD, tr("menu.forward"), |ui, _| ui.forward())),
    );
    if !compact {
        bar = bar.child(spacer());
    }
    bar = bar.child(address(ui, t, compact, addr_budget));
    if !compact {
        bar = bar.child(spacer());
    }
    if ui.update.is_some() {
        bar = bar.child(
            el().key("update")
                .role("button")
                .label(tr("update.restart"))
                .h(28.0)
                .px(12.0)
                .radius(14.0)
                .center()
                .fill(t.accent)
                .hover_brightness(1.08)
                .on_press_tx(|ui: &mut Ui, tx| ui.install_update(tx))
                .child(text(tr("update.restart")).font(font(12.0, 600.0)).color(t.on_accent)),
        );
    }
    let mut ntgroup = capsule(t, "ntgroup");
    if !hide_secondary {
        ntgroup = ntgroup
            .child(tool_button(t, "browse-history", &icons::CLOCK, tr("toolbar.history_help"), |ui, tx| ui.open_internal(HISTORY, tx)))
            .child(divider(t))
            .child(downloads_button(ui, t))
            .child(divider(t));
    }
    ntgroup = ntgroup
        .child(tool_button(t, "newtab", &icons::PLUS, tr("toolbar.new_tab_help"), |ui, tx| ui.open_tab(None, true, tx)))
        .child(divider(t))
        .child(tool_button(t, "settings", &icons::GEAR, tr("toolbar.settings_help"), |ui, tx| ui.open_settings(None, tx)));
    // When the Assistant panel is open, its composer owns the single voice Mic CTA so the toolbar
    // hides its duplicate mic button and gives the address bar more breathing room.
    let mut actions = capsule(t, "actions");
    if !panel {
        actions = actions.child(mic_button(ui, t, "mic", 30.0)).child(divider(t));
    }
    actions = actions.child(assist_button(ui, t));
    bar.child(actions).child(ntgroup)
}

/// Downloads: tinted with the accent while a file is on its way.
fn downloads_button(ui: &Ui, t: &Theme) -> El {
    let active = ui.shared.downloads.lock().unwrap().active() > 0;
    let help = tr("toolbar.downloads_help");
    el().key("browse-downloads")
        .role("button")
        .label(help)
        .help(help)
        .size(30.0, 30.0)
        .radius(15.0)
        .center()
        .fill(if active { t.accent.alpha(0.16) } else { Color::TRANSPARENT })
        .hover(t.hover)
        .press(t.press)
        .on_press_tx(|ui: &mut Ui, tx| ui.open_internal(DOWNLOADS, tx))
        .child(glyph(&icons::DOWNLOAD, 17.0, if active { t.accent } else { t.text }))
}

fn mic_help(ui: &Ui) -> String {
    let key = crate::hotkey_label(&ui.prefs.hotkey);
    match ui.mic_look() {
        MicLook::Error => tr_with("mic.unavailable", &[("error", &ui.mic_error.clone().unwrap_or_default())]),
        MicLook::Speaking => tr("mic.hearing").into(),
        MicLook::Live if ui.prefs.mic_mode == "push" => tr_with("mic.hold", &[("key", &key)]),
        MicLook::Live => tr("mic.listening").into(),
        _ => match ui.prefs.mic_mode.as_str() {
            "push" => tr_with("mic.hold", &[("key", &key)]),
            "toggle" => tr_with("mic.press", &[("key", &key)]),
            _ => tr("mic.paused").into(),
        },
    }
}

/// The mic: a slashed mic when paused, the accent while listening, and filled with the accent,
/// glowing with your voice, while it hears you. In push-to-talk a click starts and a click sends.
fn mic_button(ui: &Ui, t: &Theme, key: &str, d: f32) -> El {
    let look = ui.mic_look();
    let (ic, fg, bg): (&'static Icon, Color, Color) = match look {
        MicLook::Off => (&icons::MIC_OFF, t.text, Color::TRANSPARENT),
        MicLook::Idle => (&icons::MIC, t.text, Color::TRANSPARENT),
        MicLook::Live => (&icons::MIC_FILL, t.accent, t.accent.alpha(0.14)),
        MicLook::Speaking => (&icons::MIC_FILL, t.on_accent, t.accent),
        MicLook::Error => (&icons::MIC_OFF, t.red, Color::TRANSPARENT),
    };
    let mut b = el()
        .key(key)
        .role("button")
        .label(tr("mic.label"))
        .help(mic_help(ui))
        .size(d, d)
        .radius(d / 2.0)
        .center()
        .fill(bg)
        .motion(Spring::new(0.25, 0.1))
        .hover(if look == MicLook::Speaking { t.accent } else { t.hover })
        .child(glyph(ic, 16.0, fg));
    if look == MicLook::Speaking {
        // A halo that grows with the voice level.
        let l = (ui.level * 30.0).min(1.0);
        b = b.shadow(0.0, 4.0 + 10.0 * l, t.accent.alpha(0.35 + 0.35 * l));
    }
    // A mic on screen is always a click to start and a click to stop; holding is for the shortcut.
    b.on_press(|ui: &mut Ui| ui.toggle_from_menu())
}

fn assist_button(ui: &Ui, t: &Theme) -> El {
    let on = ui.prefs.panel;
    let mut b = el()
        .key("assist")
        .role("button")
        .label(tr("assistant.label"))
        .help(tr("assistant.help"))
        .checked(on)
        .size(30.0, 30.0)
        .radius(15.0)
        .center()
        .fill(if on { t.accent.alpha(0.22) } else { Color::TRANSPARENT })
        .hover(t.hover)
        .press(t.press)
        .on_press_tx(|ui: &mut Ui, tx| ui.toggle_panel(tx))
        .child(glyph(&icons::SPARKLES, 17.0, if on { t.accent } else { t.text }));
    if on {
        b = b.border(0.75, t.accent.alpha(0.45));
    }
    b
}

/// The address field: the site's domain centered with its lock while idle, the full URL to edit
/// when focused, and the voice HUD in its place while you talk (status line mode).
fn address(ui: &Ui, t: &Theme, compact: bool, addr_budget: f32) -> El {
    let tab = ui.active_tab().cloned().unwrap_or_default();
    let start = is_start(&tab.url);
    let mut field = row()
        .key("addr")
        .h(36.0)
        .min_w(0.0)
        .max_w(680.0)
        .radius(18.0)
        .center_y()
        .fill(t.field)
        .border(0.5, t.glass_edge)
        .shadow(1.0, 2.0, t.shadow.alpha(0.06))
        .shadow(4.0, 14.0, t.shadow.alpha(0.05))
        .no_window_drag()
        .on_screen_layout(|ui: &mut Ui, r| {
            if ui.addr_screen != r {
                ui.addr_screen = r;
                if ui.addr_focus {
                    ui.show_suggestions();
                }
            }
        });
    field = if compact { field.grow(1.0) } else { field.w(680.0).shrink() };
    if !ui.prefs.panel && !ui.addr_focus && ui.hud != Hud::Hidden {
        return field.child(hud(ui, t));
    }
    if ui.addr_focus {
        field = field
            .border(1.0, t.accent)
            .focus_within_ring(3.5, 0.0, t.accent.alpha(0.45))
            .child(el().w(34.0).h_full().center().child(glyph(&icons::SEARCH, 14.0, t.text2)))
            .child(
                text_input(&ui.addr, font(13.5, 400.0))
                    .key("url")
                    .label(tr("address.label"))
                    .single_line()
                    .align_y(Align::Center)
                    .grow(1.0)
                    .min_w(0.0)
                    .h_full()
                    .pr(14.0)
                    .color(t.text)
                    .placeholder(tr("address.placeholder"), t.text2)
                    .on_edit(|ui: &mut Ui| &mut ui.addr)
                    .on_input_change(|ui: &mut Ui, _| ui.address_changed())
                    .on_input_key(|ui: &mut Ui, ev: &KeyEvent, tx: &mut Tx| ui.address_key(ev, tx))
                    .on_focus_change(|ui: &mut Ui, focused, _| {
                        if focused {
                            web::focus_chrome();
                        } else if ui.addr_focus {
                            ui.end_address();
                        }
                    }),
            );
    } else {
        let lead: &'static Icon = if start {
            &icons::SEARCH
        } else if tab.url.starts_with("https:") {
            &icons::LOCK
        } else {
            &icons::GLOBE
        };
        let shown = if start { tr("address.placeholder").to_owned() } else { host_of(&tab.url) };
        let capturing = ui.capturing_tab().map(|(i, c)| (i, host_of(&c.url), c.capture));
        let key_look = ui.key_button(&tab);
        let trail_count = usize::from(capturing.is_some()) + usize::from(key_look.is_some()) + usize::from(!start);
        if ui.several_personas() {
            field = field.child(persona_chip(ui, t, &tab, addr_budget < 240.0));
        } else if trail_count > 0 && addr_budget >= 240.0 {
            // Mirror the trailing buttons so the domain sits centered on wide bars, while shrinking
            // to zero before ever pushing `addr-idle` out of `addr` on narrow windows.
            field = field.child(el().w(trail_count as f32 * 30.0 + 3.0).min_w(0.0).shrink());
        }
        field = field.child(
            row()
                .key("addr-idle")
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .center()
                .gap(6.0)
                .px(8.0)
                .role("button")
                .label(tr("address.label"))
                .on_press_tx(|ui: &mut Ui, tx| ui.focus_address(tx))
                .child(glyph(lead, if start { 14.0 } else { 12.0 }, t.text2))
                .child(text(shown).font(font(13.5, 400.0)).color(if start { t.text2 } else { t.text }).truncate()),
        );
        let mut trail = row().key("trail").mr(3.0).center_y();
        if let Some((index, site, capture)) = capturing {
            // Pages never hold a device unseen: this shows while any tab does. Click: that tab, or
            // for this tab, Settings → Websites to take the permission back.
            let elsewhere = index != ui.active;
            let tip = capture.using(&site, elsewhere);
            let (icon, color): (&'static Icon, Color) = if capture.camera { (&icons::CAMERA_FILL, t.green) } else { (&icons::MIC_FILL, t.orange) };
            trail = trail.child(
                el().key("capture")
                    .role("button")
                    .label(&tip)
                    .help(&tip)
                    .size(30.0, 30.0)
                    .radius(15.0)
                    .center()
                    .hover(t.hover)
                    .on_press_tx(move |ui: &mut Ui, tx| if elsewhere { ui.select(index) } else { ui.open_settings(Some(Pane::Websites), tx) })
                    .child(glyph(icon, 15.0, color)),
            );
        }
        if let Some(look) = key_look {
            // Solid key when ready, key with padlock when Bitwarden is locked, hollow when only
            // another persona has a login here: "No Work login. Saved in Personal."
            let (help, ic, color) = match &look {
                KeyLook::Own => (tr("address.fill_password").to_owned(), &icons::KEY, t.accent),
                KeyLook::Locked => (tr("address.fill_locked").to_owned(), &icons::KEY_LOCKED, t.text2),
                KeyLook::NeedsMasterPassword => (tr("bw.err.session_expired").to_owned(), &icons::KEY_LOCKED, t.orange),
                KeyLook::Elsewhere(others) => {
                    let names = others.iter().map(|p| ui.persona(p).label()).collect::<Vec<_>>().join(", ");
                    (tr_with("address.fill_elsewhere", &[("persona", &ui.persona(&tab.persona).label()), ("others", &names)]), &icons::KEY_HOLLOW, t.text2)
                }
            };
            trail = trail.child(
                el().key("keybtn")
                    .role("button")
                    .label(&help)
                    .help(&help)
                    .size(30.0, 30.0)
                    .radius(15.0)
                    .center()
                    .hover(t.hover)
                    .on_press(|ui: &mut Ui| ui.fill_from_key_button())
                    .child(glyph(ic, 15.0, color)),
            );
        }
        if !start {
            trail = trail.child(
                el().key("reload")
                    .role("button")
                    .label(tr("address.reload"))
                    .help(tr("address.reload_help"))
                    .size(30.0, 30.0)
                    .radius(15.0)
                    .center()
                    .hover(t.hover)
                    .on_press(|ui: &mut Ui| ui.reload())
                    .child(glyph(&icons::RELOAD, 15.0, t.text2)),
            );
        }
        field = field.child(trail);
    }
    // The page's own URL, which WebKit changes as soon as a load starts: `tab.url` still says the
    // start page until the new one answers, and the line must show from the click.
    let leaving_start = || !is_start(&web::current_url(tab.id).unwrap_or_else(|| tab.url.clone()));
    if let Some(p) = tab.line.shown().filter(|_| leaving_start()) {
        // Load progress, as in Safari: an accent line along the field's bottom edge that fills as
        // the page loads, then fades (`load`).
        field = field.child(
            el().key("progress-track")
                .pin(Some(14.0), Some(33.5), Some(14.0), None)
                .h(2.0)
                .clip_rounded(1.0)
                .child(el().key("progress").h(2.0).w_frac(p as f32).radius(1.0).fill(t.accent)),
        );
    }
    field
}

/// A persona's color.
pub fn persona_color(p: &Persona) -> Color {
    crate::theme::ACCENTS.iter().find(|(c, _)| *c == p.color).map_or(Color::WHITE, |(_, rgba)| rgba.color())
}

/// A persona's icon.
pub fn persona_icon(p: &Persona) -> &'static Icon {
    match p.icon.as_str() {
        "briefcase" => &icons::BRIEFCASE,
        "home" => &icons::HOME,
        "star" => &icons::STAR,
        "heart" => &icons::HEART,
        "book" => &icons::BOOK,
        _ => &icons::PERSON,
    }
}

/// The address field's persona chip (only with several personas): the tab's persona's icon and
/// name in its color. Click: switch persona, reopen this page in another persona, or open a new
/// tab in one.
fn persona_chip(ui: &Ui, t: &Theme, tab: &Tab, icon_only: bool) -> El {
    let p = ui.persona(&tab.persona);
    let color = persona_color(p);
    let ink = crate::theme::persona_ink(&p.color, t.dark).color();
    let name = p.label();
    let a11y = tr_with("persona.a11y", &[("persona", &name)]);
    let mut chip = row()
        .key("persona-chip")
        .role("button")
        .label(a11y.clone())
        .help(a11y)
        .ml(4.0)
        .h(28.0)
        .radius(14.0)
        .center()
        .fill(color.alpha(0.14))
        .hover(color.alpha(0.24))
        .on_press_tx(|ui: &mut Ui, tx| persona_menu(ui, tx))
        .child(glyph(persona_icon(p), 13.0, ink));
    if icon_only {
        chip = chip.w(28.0);
    } else {
        chip = chip
            .max_w(116.0)
            .min_w(0.0)
            .shrink()
            .pl(8.0)
            .pr(10.0)
            .gap(5.0)
            .child(text(name).font(font(12.5, 600.0)).color(ink).truncate());
    }
    chip
}

/// A banner under the toolbar offering to save or update a login in the tab's persona, tinted in
/// that persona's color. The persona is never a choice here; the store picker defaults to the
/// persona's `save_to` setting and also holds "Never for this site".
fn save_banner(ui: &Ui, t: &Theme, offer: &save_login::SaveOffer, sidebar_open: bool, panel: bool) -> El {
    let p = ui.persona(&offer.persona);
    let color = persona_color(p);
    let persona_name = p.label();
    let title = save_login::banner_title(offer, &persona_name);
    let subtitle = save_login::banner_subtitle(offer);
    let store_label = vault::source_name(&offer.store);
    let save_label = if offer.update { tr("save.update") } else { tr("save.save") };
    let left = if sidebar_open { 0.0 } else { GAP };
    let right = if panel { 0.0 } else { GAP };

    let badge = el()
        .key("save-persona-badge")
        .size(26.0, 26.0)
        .radius(13.0)
        .fill(color.alpha(if t.dark { 0.24 } else { 0.16 }))
        .border(1.0, color.alpha(0.45))
        .center()
        .child(glyph(persona_icon(p), 14.0, color));

    let store_btn = row()
        .key("save-store")
        .role("button")
        .label(format!("{store_label} — {}", tr("save.store_help")))
        .help(tr("save.store_help"))
        .h(26.0)
        .pl(10.0)
        .pr(7.0)
        .gap(5.0)
        .radius(6.0)
        .center_y()
        .fill(t.button())
        .border(0.5, t.glass_edge)
        .shadow(0.5, 1.0, t.shadow.alpha(0.08))
        .hover(t.hover)
        .press(t.press)
        .on_press_tx(|ui: &mut Ui, tx| ui.save_store_menu(tx))
        .child(text(store_label).font(font(size::SMALL, 500.0)).color(t.text))
        .child(glyph(&icons::CHEVRONS, 12.0, t.text2));

    let not_now = el()
        .key("save-dismiss")
        .role("button")
        .label(tr("save.not_now"))
        .h(26.0)
        .px(11.0)
        .radius(6.0)
        .center()
        .fill(t.button())
        .border(0.5, t.glass_edge)
        .shadow(0.5, 1.0, t.shadow.alpha(0.08))
        .hover(t.hover)
        .press(t.press)
        .on_press(|ui: &mut Ui| {
            ui.dismiss_save_offer();
        })
        .child(text(tr("save.not_now")).font(font(size::SMALL, 500.0)).color(t.text));

    let save_btn = el()
        .key("save-confirm")
        .role("button")
        .label(save_label)
        .h(26.0)
        .px(13.0)
        .radius(6.0)
        .center()
        .fill(t.accent)
        .dim(if offer.saving { 0.55 } else { 1.0 })
        .hover_brightness(1.08)
        .on_press_tx(|ui: &mut Ui, tx| ui.accept_save_offer(None, tx))
        .child(text(save_label).font(font(size::SMALL, 600.0)).color(t.on_accent));

    let card = row()
        .key("save-banner-card")
        .w_full()
        .min_h(44.0)
        .pl(12.0)
        .pr(10.0)
        .py(7.0)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .fill(color.alpha(if t.dark { 0.16 } else { 0.11 }))
        .border(1.0, color.alpha(if t.dark { 0.36 } else { 0.30 }))
        .child(badge)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text(title).font(font(size::BODY, 600.0)).color(t.text).truncate())
                .child(text(subtitle).font(font(size::SMALL, 400.0)).color(t.text2).truncate()),
        )
        .child(row().key("save-actions").gap(7.0).center_y().child(store_btn).child(not_now).child(save_btn));

    el().key("save-banner").w_full().pl(left).pr(right).pb(6.0).child(card)
}

/// The chip's menu: each persona to switch to (this one checked), "Reopen in …" for the active
/// page, then "New Tab in …".
fn persona_menu(ui: &mut Ui, tx: &mut Tx) {
    let current = ui.active_persona();
    let on_start = ui.active_tab().is_none_or(|t| is_start(&t.url));
    let mut menu = rune::PopupMenu::new();
    for p in &ui.prefs.personas {
        menu = menu.item(rune::PopupItem::new(format!("switch:{}", p.id), p.label()).checked(p.id == current));
    }
    if !on_start {
        menu = menu.separator();
        for p in ui.prefs.personas.iter().filter(|p| p.id != current) {
            menu = menu.item(rune::PopupItem::new(format!("reopen:{}", p.id), tr_with("persona.reopen_in", &[("persona", &p.label())])));
        }
    }
    menu = menu.separator();
    for p in &ui.prefs.personas {
        menu = menu.item(rune::PopupItem::new(format!("new:{}", p.id), tr_with("persona.new_tab_in", &[("persona", &p.label())])));
    }
    tx.popup_menu(menu, "persona-chip", |ui: &mut Ui, picked, tx| match picked.and_then(|p| p.split_once(':')) {
        Some(("switch", id)) => ui.switch_persona_id(id, tx),
        Some(("reopen", id)) => {
            ui.reopen_in(id, tx);
        }
        Some(("new", id)) => {
            ui.open_tab_in(None, id, true, tx);
        }
        _ => {}
    });
}

/// The voice HUD, docked in the address field: listening with a live level, what it heard while it
/// works, then the answer on one line (click for the whole conversation).
fn hud(ui: &Ui, t: &Theme) -> El {
    let close = el()
        .key("hud-x")
        .role("button")
        .label(tr("hud.stop"))
        .help(tr("hud.stop"))
        .size(24.0, 24.0)
        .radius(12.0)
        .center()
        .hover(t.hover)
        .on_press(|ui: &mut Ui| ui.cancel())
        .child(glyph(&icons::CLOSE, 13.0, t.text2));
    let mut cap = row().key("hud").grow(1.0).min_w(0.0).h_full().center_y().gap(9.0).pl(14.0).pr(8.0);
    let skipper = mascot::skipper("hud", ui.mood(), ui.level, 24.0);
    match &ui.hud {
        Hud::Listening => {
            let l = (ui.level * 30.0).min(1.0);
            let shape = [0.4, 0.75, 1.0, 0.7, 0.45];
            let mut wave = row().key("wave").center_y().gap(2.5).h(18.0);
            for (i, s) in shape.iter().enumerate() {
                let h = 3.0 + (14.0 * l * s).round();
                wave = wave.child(el().key(format!("bar{i}")).w(3.0).h(h).radius(1.5).fill(t.accent).motion(Spring::new(0.12, 0.0)));
            }
            cap = cap.child(spacer()).child(skipper).child(wave).child(text(tr("hud.listening")).font(font(13.0, 500.0)).color(t.text)).child(spacer()).child(close);
        }
        Hud::Working(line) => {
            cap = cap.child(spacer()).child(skipper).child(text(line.clone()).font(font(13.0, 500.0)).color(t.text).truncate()).child(spacer()).child(close);
        }
        Hud::Answer { kind, text: line, persona, .. } => {
            cap = cap
                .role("button")
                .label(tr("hud.show_conversation"))
                .help(line.clone())
                .on_press_tx(|ui: &mut Ui, tx| {
                    if !ui.prefs.panel {
                        ui.set_pref("panel", json!(true), tx);
                    }
                    ui.hide_hud();
                })
                .child(spacer())
                .child(skipper);
            if let Some(pid) = persona.as_deref().filter(|_| ui.several_personas()) {
                let p = ui.persona(pid);
                let ink = crate::theme::persona_ink(&p.color, t.dark).color();
                cap = cap.child(
                    el().key("hud-persona")
                        .label(tr_with("persona.a11y", &[("persona", &p.label())]))
                        .center()
                        .child(glyph(persona_icon(p), 14.0, ink)),
                );
            }
            // A question or a failure also gets its sign; Skipper's face carries the rest.
            match kind {
                Kind::Error => cap = cap.child(glyph(&icons::WARN, 15.0, t.red)),
                Kind::Ask => cap = cap.child(glyph(&icons::ASK, 15.0, t.orange)),
                _ => {}
            }
            cap = cap
                .child(text(line.clone()).font(font(13.0, 500.0)).color(t.text).truncate())
                // The expand cue: the rest of the answer is in the assistant panel.
                .child(glyph(&icons::EXPAND, 13.0, t.text2))
                .child(spacer())
                .child(close);
        }
        Hud::Hidden => {}
    }
    if let Hud::Answer { kind: Kind::Ask, .. } = ui.hud {
        return row().key("hud-ring").grow(1.0).min_w(0.0).h_full().radius(18.0).border(1.5, t.yellow).child(cap);
    }
    cap
}

// ── Tabs on top ──────────────────────────────────────────────────────────────

fn tab_strip(ui: &Ui, t: &Theme) -> El {
    let several = ui.several_personas();
    let active_persona = ui.active_persona();
    let shown: Vec<(usize, &Tab)> = ui.visible_tab_indices().into_iter().map(|i| (i, &ui.tabs[i])).collect();
    let has_visible_groups = if several {
        ui.groups.iter().any(|g| g.persona == active_persona)
    } else {
        !ui.groups.is_empty()
    };

    if !has_visible_groups {
        let active_slot = shown.iter().position(|(i, _)| *i == ui.active);
        let mut strip = row().key("tabstrip").h(TABSTRIP_H).w_full().px(10.0).pb(6.0).center_y().window_drag();
        for (slot, (i, tab)) in shown.iter().enumerate() {
            let active = *i == ui.active;
            if slot > 0 {
                let prev = shown[slot - 1].1;
                let pins_to_tabs = prev.pinned && !tab.pinned;
                if pins_to_tabs {
                    strip = strip.child(el().key(format!("tsep-pins-{slot}")).w(1.0).h(16.0).mx(4.0).fill(t.sep));
                } else if !tab.pinned && Some(slot) != active_slot && Some(slot) != active_slot.map(|a| a + 1) {
                    strip = strip.child(el().key(format!("tsep{slot}")).w(1.0).h(14.0).fill(t.sep));
                }
            }
            if tab.pinned {
                strip = strip.child(top_pin_cell(ui, t, tab, active));
            } else {
                strip = strip.child(top_tab_cell(ui, t, tab, active, false));
            }
        }
        return strip;
    }

    let mut strip = row().key("tabstrip").h(TABSTRIP_H).w_full().px(10.0).pb(6.0).gap(4.0).center_y().window_drag();
    let mut pin_count = 0usize;
    for (i, tab) in shown.iter().filter(|(_, tab)| tab.pinned) {
        strip = strip.child(top_pin_cell(ui, t, tab, *i == ui.active));
        pin_count += 1;
    }
    if pin_count > 0 {
        strip = strip.child(el().key(format!("tsep-pins-{pin_count}")).w(1.0).h(16.0).mx(2.0).fill(t.sep));
    }

    let visible_personas: Vec<&Persona> = if several {
        ui.prefs.personas.iter().filter(|p| p.id == active_persona).collect()
    } else {
        ui.prefs.personas.iter().collect()
    };
    for p in visible_personas {
        for (gi, g) in ui.groups.iter().enumerate().filter(|(_, g)| g.persona == p.id) {
            if g.open {
                let members: Vec<(usize, &Tab)> = ui
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, tab)| !tab.pinned && ui.persona(&tab.persona).id == p.id && tab.group.as_deref().is_some_and(|n| groups::same_name(n, &g.name)))
                    .collect();
                if members.is_empty() {
                    continue;
                }
                let contains_active = members.iter().any(|(i, _)| *i == ui.active);
                let (persona, gname) = (g.persona.clone(), g.name.clone());
                let (p_close, n_close) = (persona.clone(), gname.clone());
                let (p_menu, n_menu) = (persona.clone(), gname.clone());
                let head_key = format!("tghead-{gi}");
                let count = members.len();
                let tip = tr_with("group.open_help", &[("name", &g.name), ("n", &count)]);
                let chev = if g.collapsed { &icons::EXPAND } else { &icons::CHEVRON_DOWN };
                let renaming = ui.is_renaming_group(&g.persona, &g.name);
                let mut head = row()
                    .key(head_key)
                    .h(24.0)
                    .pl(7.0)
                    .pr(if renaming { 4.0 } else if g.collapsed { 8.0 } else { 5.0 })
                    .gap(4.0)
                    .radius(6.0)
                    .center_y()
                    .no_window_drag()
                    .child(glyph(chev, 10.0, t.text2));
                if renaming {
                    head = head.child(group_rename_input(ui, t, true));
                } else {
                    head = head
                        .role("button")
                        .label(tip.clone())
                        .help(tip)
                        .hover(t.hover)
                        .press(t.press)
                        .hover_group()
                        .on_press(move |ui: &mut Ui| ui.toggle_group_collapsed(&persona, &gname))
                        .on_secondary_press(move |ui: &mut Ui, at, tx: &mut Tx| group_menu(ui, at, &p_menu, &n_menu, tx))
                        .child(text(g.name.clone()).font(font(size::SMALL, 500.0)).color(t.text).truncate().max_w(140.0));
                    if g.collapsed {
                        head = head.child(text(format!("({count})")).font(font(size::CAPTION, 500.0)).color(t.text2));
                    } else {
                        head = head.child(
                            el().key("tgx")
                                .role("button")
                                .label(tr("group.close"))
                                .help(tr("group.close"))
                                .size(16.0, 16.0)
                                .radius(4.0)
                                .center()
                                .group_opacity(0.0, 1.0)
                                .hover(t.press)
                                .on_press_tx(move |ui: &mut Ui, tx: &mut Tx| {
                                    ui.close_group(&p_close, &n_close, tx);
                                })
                                .child(glyph(&icons::CLOSE, 9.0, t.text2)),
                        );
                    }
                }
                let mut cap = row()
                    .key(format!("tgroup-{gi}"))
                    .h(30.0)
                    .px(3.0)
                    .gap(2.0)
                    .radius(9.0)
                    .center_y()
                    .fill(if g.collapsed && contains_active { t.tab_active } else { t.hover })
                    .border(0.5, t.glass_edge)
                    .no_window_drag()
                    .child(head);
                if !g.collapsed {
                    cap = cap.grow(members.len() as f32).min_w(0.0);
                    for (i, tab) in members {
                        cap = cap.child(top_tab_cell(ui, t, tab, i == ui.active, true));
                    }
                }
                strip = strip.child(cap);
            } else {
                let count = g.tabs.len();
                let (persona, gname) = (g.persona.clone(), g.name.clone());
                let (p_menu, n_menu) = (persona.clone(), gname.clone());
                let key = format!("tgroup-{gi}");
                let tip = tr_with("group.closed_help", &[("name", &g.name), ("n", &count)]);
                let renaming = ui.is_renaming_group(&g.persona, &g.name);
                let cap = if renaming {
                    row()
                        .key(key)
                        .h(28.0)
                        .px(6.0)
                        .gap(5.0)
                        .radius(14.0)
                        .center_y()
                        .border(0.5, t.sep)
                        .no_window_drag()
                        .child(glyph(&icons::EXPAND, 10.0, t.text2))
                        .child(group_rename_input(ui, t, true))
                } else {
                    row()
                        .key(key)
                        .role("button")
                        .label(tip.clone())
                        .help(tip)
                        .h(28.0)
                        .px(10.0)
                        .gap(5.0)
                        .radius(14.0)
                        .center_y()
                        .border(0.5, t.sep)
                        .hover(t.hover)
                        .press(t.press)
                        .no_window_drag()
                        .on_press_tx(move |ui: &mut Ui, tx: &mut Tx| {
                            let _ = ui.open_group(&persona, &gname, tx);
                        })
                        .on_secondary_press(move |ui: &mut Ui, at, tx: &mut Tx| group_menu(ui, at, &p_menu, &n_menu, tx))
                        .child(glyph(&icons::EXPAND, 10.0, t.text2))
                        .child(text(g.name.clone()).font(font(size::SMALL, 400.0)).color(t.text2).truncate().max_w(140.0))
                        .child(text(format!("({count})")).font(font(size::CAPTION, 500.0)).color(t.text2))
                };
                strip = strip.child(cap);
            }
        }
        for (i, tab) in ui.tabs.iter().enumerate().filter(|(_, tab)| !tab.pinned && ui.persona(&tab.persona).id == p.id && tab.group.is_none()) {
            strip = strip.child(top_tab_cell(ui, t, tab, i == ui.active, false));
        }
    }
    strip
}

fn top_pin_cell(ui: &Ui, t: &Theme, tab: &Tab, active: bool) -> El {
    let id = tab.id;
    let title = tab_title(tab);
    let dragging = ui.tab_drag.filter(|g| g.id == id && g.active && g.horizontal);
    let mut cell = el()
        .key(format!("tab{id}"))
        .role("tab")
        .label(title.clone())
        .help(title)
        .checked(active)
        .size(34.0, 28.0)
        .mr(2.0)
        .radius(7.0)
        .center()
        .no_window_drag()
        .on_press(move |ui: &mut Ui| select_id(ui, id))
        .on_drag(move |ui: &mut Ui, d: &mut Drag, tx: &mut Tx| ui.drag_tab(id, true, 2.0, d, tx))
        .on_middle_press(move |ui: &mut Ui, _| close_id(ui, id))
        .on_secondary_press(move |ui: &mut Ui, p, tx| ui.tab_context_menu(id, p, tx));
    cell = if active {
        cell.fill(t.tab_active).border(0.5, t.glass_edge).shadow(1.0, 1.5, t.shadow.alpha(0.12))
    } else {
        cell.fill(t.ctl.alpha(t.ctl.a * 0.7)).hover(t.hover)
    };
    if let Some(drag) = dragging {
        cell = cell
            .offset(drag.offset, 0.0)
            .frame_motion(Anim::INSTANT)
            .offset_motion(Anim::INSTANT)
            .paint_order(10)
            .cursor(Cursor::Grabbing)
            .shadow(2.0, 8.0, t.shadow.alpha(0.18));
    }
    let mut fav = site_icon(ui, t, &tab.url, &tab.icon, &tab.title, 16.0);
    if tab.loading() {
        fav = fav.looping(LoopSpec::opacity(1.0, 0.0, 0.35, 1.0));
    }
    cell = cell.child(fav);
    if ui.several_personas() {
        let dot = persona_color(ui.persona(&tab.persona));
        cell = cell.child(el().pin(None, None, Some(3.0), Some(3.0)).size(5.0, 5.0).radius(2.5).fill(dot));
    }
    cell
}

fn top_tab_cell(ui: &Ui, t: &Theme, tab: &Tab, active: bool, in_group: bool) -> El {
    let id = tab.id;
    let title = tab_title(tab);
    let a11y_label = if ui.several_personas() {
        tr_with("persona.tab_a11y", &[("title", &title), ("persona", &ui.persona(&tab.persona).label())])
    } else {
        title.clone()
    };
    let dragging = ui.tab_drag.filter(|g| g.id == id && g.active && g.horizontal);
    let mut cell = row()
        .key(format!("tab{id}"))
        .role("tab")
        .label(a11y_label)
        .checked(active)
        .grow(1.0)
        .min_w(0.0)
        .h(if in_group { 24.0 } else { 28.0 })
        .radius(if in_group { 6.0 } else { 7.0 })
        .center()
        .gap(6.0)
        .px(if in_group { 22.0 } else { 26.0 })
        .hover_group()
        .no_window_drag()
        .on_press(move |ui: &mut Ui| select_id(ui, id))
        .on_drag(move |ui: &mut Ui, d: &mut Drag, tx: &mut Tx| ui.drag_tab(id, true, 0.0, d, tx))
        .on_middle_press(move |ui: &mut Ui, _| close_id(ui, id))
        .on_secondary_press(move |ui: &mut Ui, p, tx| ui.tab_context_menu(id, p, tx));
    cell = if active { cell.fill(t.tab_active).border(0.5, t.glass_edge).shadow(1.0, 1.5, t.shadow.alpha(0.12)) } else { cell.hover(t.hover) };
    if let Some(drag) = dragging {
        cell = cell
            .offset(drag.offset, 0.0)
            .frame_motion(Anim::INSTANT)
            .offset_motion(Anim::INSTANT)
            .paint_order(10)
            .cursor(Cursor::Grabbing)
            .shadow(2.0, 8.0, t.shadow.alpha(0.18));
    }
    let close = el()
        .key("x")
        .role("button")
        .label(tr("tab.close"))
        .help(tr("tab.close"))
        .absolute(4.0, if in_group { 4.0 } else { 6.0 })
        .size(16.0, 16.0)
        .radius(4.0)
        .center()
        .group_opacity(0.0, 1.0)
        .hover(t.press)
        .on_press(move |ui: &mut Ui| close_id(ui, id))
        .child(glyph(&icons::CLOSE, 10.0, t.text2));
    let mut fav = site_icon(ui, t, &tab.url, &tab.icon, &tab.title, if in_group { 14.0 } else { 16.0 });
    if tab.loading() {
        fav = fav.looping(LoopSpec::opacity(1.0, 0.0, 0.35, 1.0));
    }
    let fg = if active { t.text } else { t.text.alpha(t.text.a * 0.74) };
    cell.child(close).child(fav).child(text(title).font(font(size::SMALL, if active { 500.0 } else { 400.0 })).color(fg).truncate())
}

/// Inline text field rendered inside a group capsule or sidebar row while renaming a group.
fn group_rename_input(ui: &Ui, t: &Theme, compact: bool) -> El {
    let seq = ui.group_rename.as_ref().map_or(0, |(s, _, _)| *s);
    let input = text_input(&ui.group_rename_edit, font(if compact { size::SMALL } else { size::BODY }, 500.0))
        .key("group-rename")
        .label(tr("group.name_placeholder"))
        .single_line()
        .align_y(Align::Center)
        .h_full()
        .color(t.text)
        .placeholder(tr("group.name_placeholder"), t.text2)
        .on_edit(|ui: &mut Ui| &mut ui.group_rename_edit)
        .on_input_key(|ui: &mut Ui, ev: &KeyEvent, tx: &mut Tx| ui.group_rename_key(ev, tx))
        .on_focus_change(move |ui: &mut Ui, focused, tx| {
            if focused {
                web::focus_chrome();
            } else if ui.group_rename.as_ref().is_some_and(|(s, _, _)| *s == seq) {
                ui.commit_rename_group(tx);
            }
        });
    let mut box_el = row()
        .key("g-rename-box")
        .h(if compact { 20.0 } else { 24.0 })
        .px(6.0)
        .radius(5.0)
        .center_y()
        .fill(t.tab_active)
        .border(1.0, t.accent)
        .focus_within_ring(2.5, 0.0, t.accent.alpha(0.4))
        .no_window_drag();
    if compact {
        box_el = box_el.w(116.0);
    } else {
        box_el = box_el.grow(1.0).min_w(0.0);
    }
    box_el.child(input.grow(1.0).min_w(0.0))
}

/// Context menu for a tab group row or capsule.
fn group_menu(ui: &mut Ui, at: rune::PointerPress, persona: &str, name: &str, tx: &mut Tx) {
    let Some(g) = ui.groups.iter().find(|g| g.persona == persona && groups::same_name(&g.name, name)).cloned() else { return };
    let mut menu = rune::PopupMenu::new();
    if g.open {
        let toggle = if g.collapsed { tr("group.expand") } else { tr("group.collapse") };
        menu = menu
            .item(rune::PopupItem::new("toggle", toggle))
            .item(rune::PopupItem::new("new-tab", tr("group.new_tab")))
            .item(rune::PopupItem::new("rename", tr("group.rename")))
            .item(rune::PopupItem::new("close", tr("group.close")))
            .separator()
            .item(rune::PopupItem::new("delete", tr("group.delete")));
    } else {
        menu = menu
            .item(rune::PopupItem::new("open", tr("group.open")))
            .item(rune::PopupItem::new("rename", tr("group.rename")))
            .separator()
            .item(rune::PopupItem::new("delete", tr("group.delete")));
    }
    let (persona, name) = (g.persona, g.name);
    tx.popup_menu(menu, at, move |ui: &mut Ui, picked, tx| match picked {
        Some("toggle") => ui.toggle_group_collapsed(&persona, &name),
        Some("new-tab") => ui.new_tab_in_group(&persona, &name, tx),
        Some("rename") => ui.start_rename_group(&persona, &name, tx),
        Some("open") => {
            let _ = ui.open_group(&persona, &name, tx);
        }
        Some("close") => {
            ui.close_group(&persona, &name, tx);
        }
        Some("delete") => ui.delete_group(&persona, &name),
        _ => {}
    });
}

fn select_id(ui: &mut Ui, id: u64) {
    if let Some(i) = ui.tabs.iter().position(|t| t.id == id) {
        ui.select(i);
    }
}

fn close_id(ui: &mut Ui, id: u64) {
    if let Some(i) = ui.tabs.iter().position(|t| t.id == id) {
        ui.close(i);
    }
}

// ── Sidebar ──────────────────────────────────────────────────────────────────

fn sheet(t: &Theme, key: &str) -> El {
    col()
        .key(key)
        .h_full()
        .w_full()
        .radius(16.0)
        .fill(t.panel)
        .border_gradient(0.5, t.glass_hi.alpha(t.glass_hi.a * 0.6), t.glass_edge)
        .shadow(1.0, 2.0, t.shadow.alpha(0.06))
        .shadow(6.0, 18.0, t.shadow.alpha(0.08))
        .clip_rounded(16.0)
        .frame_motion(Anim::INSTANT)
}

fn sidebar(ui: &Ui, t: &Theme, rail: bool, chrome: rune::ChromeInsets) -> El {
    let side = ui.prefs.layout == "side";
    let mut s = sheet(t, "sheet");
    if !rail {
        let help = if side { tr("sidebar.collapse") } else { tr("sidebar.hide") };
        let head_pl = if cfg!(target_os = "macos") { 78.0 } else { 12.0 + chrome.leading };
        s = s.child(row().key("sb-head").h(36.0).w_full().pl(head_pl).pr(8.0).center_y().window_drag().child(spacer()).child(tool_button(
            t,
            "sb-toggle",
            &icons::SIDEBAR,
            help,
            |ui, tx| ui.toggle_sidebar(tx),
        )));
    }
    let mut list = col().key("sb-list").w_full().px(if rail { 8.0 } else { 8.0 }).py(if rail { 8.0 } else { 4.0 }).gap(if rail { 4.0 } else { 1.0 });
    let new_row = |key: String, persona: Option<String>| {
        sb_row(t, &key, rail)
            .label(tr("menu.new_tab"))
            .on_press_tx(move |ui: &mut Ui, tx| match &persona {
                Some(p) => {
                    ui.open_tab_in(None, p, true, tx);
                }
                None => ui.open_tab(None, true, tx),
            })
            .child(el().w(16.0).center().child(glyph(&icons::PLUS, 15.0, t.text2)))
            .child(text(tr("menu.new_tab")).font(font(size::BODY, 400.0)).color(t.text2))
    };
    if rail {
        let several = ui.several_personas();
        let mut any_prev = false;
        for (pn, p) in ui.prefs.personas.iter().enumerate() {
            let p_pins: Vec<(usize, &Tab)> = ui.tabs.iter().enumerate().filter(|(_, tab)| tab.pinned && ui.persona(&tab.persona).id == p.id).collect();
            let p_groups: Vec<(usize, &groups::TabGroup)> = ui.groups.iter().enumerate().filter(|(_, g)| g.persona == p.id).collect();
            let p_loose: Vec<(usize, &Tab)> = ui.tabs.iter().enumerate().filter(|(_, tab)| !tab.pinned && ui.persona(&tab.persona).id == p.id && tab.group.is_none()).collect();
            let p_has_any = !p_pins.is_empty() || !p_groups.is_empty() || !p_loose.is_empty();
            if !p_has_any {
                continue;
            }
            if any_prev {
                list = list.child(el().key(format!("ps-sep-{pn}")).w(28.0).h(0.5).my(4.0).self_center().fill(t.sep));
            }
            if several {
                let pid = p.id.clone();
                let color = persona_color(p);
                let ink = crate::theme::persona_ink(&p.color, t.dark).color();
                let a11y = tr_with("persona.a11y", &[("persona", &p.label())]);
                list = list.child(
                    el().key(format!("ps-rail-{}", p.id))
                        .role("button")
                        .label(a11y.clone())
                        .help(a11y)
                        .size(44.0, 24.0)
                        .center()
                        .on_press_tx(move |ui: &mut Ui, tx| ui.switch_persona_id(&pid, tx))
                        .child(el().size(24.0, 20.0).radius(6.0).fill(color.alpha(0.16)).center().child(glyph(persona_icon(p), 13.0, ink))),
                );
            }
            for (i, tab) in &p_pins {
                list = list.child(vtab(ui, t, tab, *i == ui.active, true, false));
            }
            if !p_pins.is_empty() && (!p_groups.is_empty() || !p_loose.is_empty()) {
                list = list.child(el().key(format!("pin-sep-{pn}")).w(24.0).h(0.5).my(2.0).self_center().fill(t.sep));
            }
            for (gi, g) in p_groups {
                list = list.child(rail_group(ui, t, gi, g));
            }
            for (i, tab) in p_loose {
                list = list.child(vtab(ui, t, tab, i == ui.active, true, false));
            }
            any_prev = true;
        }
    } else if ui.several_personas() {
        // One section per persona, headed by its icon in its color and its name, with its pins, groups, and New Tab.
        for (n, p) in ui.prefs.personas.iter().enumerate() {
            let ink = crate::theme::persona_ink(&p.color, t.dark).color();
            list = list.child(
                row()
                    .key(format!("ps-head{n}"))
                    .label(tr_with("persona.a11y", &[("persona", &p.label())]))
                    .pt(12.0)
                    .pb(5.0)
                    .px(10.0)
                    .gap(6.0)
                    .center_y()
                    .child(glyph(persona_icon(p), 12.0, ink))
                    .child(text(p.label()).font(font(11.0, 600.0)).color(t.text2).truncate()),
            );
            if let Some(pins) = pin_row(ui, t, Some(&p.id), &n.to_string()) {
                list = list.child(pins);
            }
            list = append_persona_sidebar_items(ui, t, &p.id, list);
            list = list.child(new_row(format!("newrow-{n}"), Some(p.id.clone())));
        }
    } else {
        list = list.child(section_title(t, "tabs", tr("sidebar.tabs")));
        if let Some(pins) = pin_row(ui, t, None, "0") {
            list = list.child(pins);
        }
        let p_id = ui.prefs.first_persona().id.clone();
        list = append_persona_sidebar_items(ui, t, &p_id, list);
        list = list.child(new_row("newrow".into(), None));
    }
    if !ui.favorites.is_empty() {
        list = list.child(if rail { el().key("fav-sep").w(44.0).h(0.5).my(6.0).fill(t.sep) } else { section_title(t, "favorites", tr("sidebar.favorites")) });
        for (i, f) in ui.favorites.iter().take(MAX_FAVORITES).enumerate() {
            let url = f.url.clone();
            let title = if f.title.is_empty() { host_of(&f.url) } else { f.title.clone() };
            let mut r = sb_row(t, &format!("fav{i}"), rail)
                .label(title.clone())
                .help(if rail { title.clone() } else { f.url.clone() })
                .on_press(move |ui: &mut Ui| ui.load(&url))
                .child(site_icon(ui, t, &f.url, &favicon_url(&f.url), &f.title, if rail { 20.0 } else { 16.0 }));
            if !rail {
                r = r.child(text(title).font(font(size::BODY, 400.0)).color(t.text).truncate());
            }
            list = list.child(r);
        }
    }
    s = s.child(col().key("sb-scroll").grow(1.0).min_h(0.0).w_full().scroll(ScrollSpec::default()).child(list));
    if rail {
        s = s.child(col().key("sb-foot").w_full().py(6.0).center().child(tool_button(t, "rail-new", &icons::PLUS, tr("toolbar.new_tab_help"), |ui, tx| ui.open_tab(None, true, tx))));
    }
    let (sw, _) = ui.effective_split_widths();
    let (w, pt) = if rail { (RAIL_W, 0.0) } else { (sw + GAP, GAP) };
    col().key("sidebar").w(w).h_full().pt(pt).pb(GAP).pl(GAP).child(s)
}

/// The gap between the sidebar and the page, as Finder's and Safari's sidebars have it: drag to
/// resize (and fold into the rail and out), double-click for the default width. It stays in the gap
/// because the page's WebKit view takes every event over the page.
fn sidebar_edge() -> El {
    el().key("sb-edge")
        .w(GAP)
        .h_full()
        .role("separator")
        .label(tr("sidebar.width"))
        .help(tr("sidebar.resize_help"))
        .cursor(Cursor::ResizeColumn)
        .no_window_drag()
        .on_drag(|ui: &mut Ui, d: &mut Drag, tx: &mut Tx| {
            tx.instant();
            match d.phase {
                Phase::Down => {
                    ui.resizing_split = true;
                    d.data = ui.sidebar_extent();
                }
                Phase::Move => ui.resize_sidebar(d.data + d.dx),
                Phase::Up if d.cancelled() => {
                    ui.resizing_split = false;
                    ui.prefs = ui.shared.config();
                }
                Phase::Up => {
                    ui.resizing_split = false;
                    ui.save_sidebar(tx);
                }
            }
        })
        .on_double_press_tx(|ui: &mut Ui, tx: &mut Tx| {
            tx.instant();
            (ui.prefs.sidebar, ui.prefs.sidebar_width) = (true, SIDEBAR_WIDTH);
            ui.save_sidebar(tx);
        })
}

/// The gap between the page and the assistant chat panel: drag to resize, double-click to reset.
/// Stays in the gap so WebKit doesn't swallow pointer drags over the page.
fn panel_edge() -> El {
    el().key("p-edge")
        .w(GAP)
        .h_full()
        .role("separator")
        .label(tr("panel.width"))
        .help(tr("panel.resize_help"))
        .cursor(Cursor::ResizeColumn)
        .no_window_drag()
        .on_drag(|ui: &mut Ui, d: &mut Drag, tx: &mut Tx| {
            tx.instant();
            match d.phase {
                Phase::Down => {
                    ui.resizing_split = true;
                    d.data = ui.prefs.panel_width;
                }
                Phase::Move => ui.resize_panel(d.data - d.dx),
                Phase::Up if d.cancelled() => {
                    ui.resizing_split = false;
                    ui.prefs = ui.shared.config();
                }
                Phase::Up => {
                    ui.resizing_split = false;
                    ui.save_panel(tx);
                }
            }
        })
        .on_double_press_tx(|ui: &mut Ui, tx: &mut Tx| {
            tx.instant();
            ui.prefs.panel_width = PANEL_WIDTH;
            ui.save_panel(tx);
        })
}

fn section_title(t: &Theme, id: &str, title: &str) -> El {
    el().key(format!("title-{id}")).pt(12.0).pb(5.0).px(10.0).child(text(title).font(font(11.0, 600.0)).color(t.text2))
}

fn sb_row(t: &Theme, key: &str, rail: bool) -> El {
    let r = row().key(key).role("button").radius(if rail { 11.0 } else { 8.0 }).center_y().hover(t.hover).press(t.press);
    if rail { r.size(44.0, 40.0).center() } else { r.h(32.0).w_full().gap(9.0).pl(10.0).pr(8.0) }
}

/// Row of compact site-icon tiles for one persona's pinned tabs in the expanded sidebar.
fn pin_row(ui: &Ui, t: &Theme, persona_id: Option<&str>, section_key: &str) -> Option<El> {
    let pins: Vec<(usize, &Tab)> = ui
        .tabs
        .iter()
        .enumerate()
        .filter(|(_, tab)| tab.pinned && persona_id.is_none_or(|pid| ui.persona(&tab.persona).id == pid))
        .collect();
    if pins.is_empty() {
        return None;
    }
    let mut r = row().key(format!("pins-{section_key}")).w_full().flex_wrap().gap(4.0).px(4.0).pb(4.0);
    for (i, tab) in pins {
        r = r.child(pin_tile(ui, t, tab, i == ui.active));
    }
    Some(r)
}

fn pin_tile(ui: &Ui, t: &Theme, tab: &Tab, active: bool) -> El {
    let id = tab.id;
    let title = tab_title(tab);
    let dragging = ui.tab_drag.filter(|g| g.id == id && g.active && g.horizontal);
    let mut tile = el()
        .key(format!("pin{id}"))
        .role("tab")
        .label(title.clone())
        .help(title)
        .checked(active)
        .size(34.0, 32.0)
        .radius(8.0)
        .center()
        .no_window_drag()
        .on_press(move |ui: &mut Ui| select_id(ui, id))
        .on_drag(move |ui: &mut Ui, d: &mut Drag, tx: &mut Tx| ui.drag_tab(id, true, 4.0, d, tx))
        .on_middle_press(move |ui: &mut Ui, _| close_id(ui, id))
        .on_secondary_press(move |ui: &mut Ui, p, tx| ui.tab_context_menu(id, p, tx));
    tile = if active {
        tile.fill(t.accent.alpha(0.24)).border(0.5, t.accent.alpha(0.45))
    } else {
        tile.fill(t.ctl).hover(t.hover).press(t.press)
    };
    if let Some(drag) = dragging {
        tile = tile
            .offset(drag.offset, 0.0)
            .frame_motion(Anim::INSTANT)
            .offset_motion(Anim::INSTANT)
            .paint_order(10)
            .cursor(Cursor::Grabbing)
            .shadow(2.0, 8.0, t.shadow.alpha(0.18));
    }
    let mut fav = site_icon(ui, t, &tab.url, &tab.icon, &tab.title, 18.0);
    if tab.loading() {
        fav = fav.looping(LoopSpec::opacity(1.0, 0.0, 0.35, 1.0));
    }
    tile.child(fav)
}

/// Appends one persona's groups (open with indented tabs, and closed rows with counts) followed by
/// its loose unpinned tabs to the expanded sidebar list.
fn append_persona_sidebar_items(ui: &Ui, t: &Theme, persona_id: &str, mut list: El) -> El {
    for (gi, g) in ui.groups.iter().enumerate().filter(|(_, g)| g.persona == persona_id) {
        if g.open {
            let members: Vec<(usize, &Tab)> = ui
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, tab)| !tab.pinned && ui.persona(&tab.persona).id == persona_id && tab.group.as_deref().is_some_and(|n| groups::same_name(n, &g.name)))
                .collect();
            let count = members.len();
            let contains_active = members.iter().any(|(i, _)| *i == ui.active);
            let (persona, gname) = (g.persona.clone(), g.name.clone());
            let (p_close, n_close) = (persona.clone(), gname.clone());
            let (p_menu, n_menu) = (persona.clone(), gname.clone());
            let key = format!("sgroup-{gi}");
            let tip = tr_with("group.open_help", &[("name", &g.name), ("n", &count)]);
            let chev = if g.collapsed { &icons::EXPAND } else { &icons::CHEVRON_DOWN };
            let renaming = ui.is_renaming_group(&g.persona, &g.name);
            let mut header = row()
                .key(key)
                .h(30.0)
                .w_full()
                .radius(8.0)
                .pl(8.0)
                .pr(8.0)
                .gap(6.0)
                .center_y()
                .no_window_drag()
                .child(el().key("g-chev").w(14.0).center().child(glyph(chev, 11.0, t.text2)));
            if renaming {
                header = header.child(group_rename_input(ui, t, false));
            } else {
                header = header
                    .role("button")
                    .label(tip.clone())
                    .help(tip)
                    .hover(t.hover)
                    .press(t.press)
                    .hover_group()
                    .on_press(move |ui: &mut Ui| ui.toggle_group_collapsed(&persona, &gname))
                    .on_secondary_press(move |ui: &mut Ui, at, tx: &mut Tx| group_menu(ui, at, &p_menu, &n_menu, tx))
                    .child(text(g.name.clone()).key("g-name").font(font(size::BODY, 500.0)).color(t.text).truncate().grow(1.0));
                if g.collapsed && contains_active {
                    header = header.fill(t.tab_active);
                }
                if g.collapsed {
                    header = header.child(
                        el().key("g-count")
                            .px(6.0)
                            .h(18.0)
                            .radius(9.0)
                            .fill(t.hover)
                            .center()
                            .child(text(format!("{count}")).font(font(size::CAPTION, 500.0)).color(t.text2)),
                    );
                }
                header = header.child(
                    el().key("gx")
                        .role("button")
                        .label(tr("group.close"))
                        .help(tr("group.close"))
                        .size(20.0, 20.0)
                        .radius(5.0)
                        .center()
                        .group_opacity(0.0, 1.0)
                        .hover(t.press)
                        .on_press_tx(move |ui: &mut Ui, tx: &mut Tx| {
                            ui.close_group(&p_close, &n_close, tx);
                        })
                        .child(glyph(&icons::CLOSE, 11.0, t.text2)),
                );
            }
            list = list.child(header);
            if !g.collapsed {
                for (i, tab) in members {
                    list = list.child(vtab(ui, t, tab, i == ui.active, false, true));
                }
            }
        } else {
            let count = g.tabs.len();
            let (persona, gname) = (g.persona.clone(), g.name.clone());
            let (p_menu, n_menu) = (persona.clone(), gname.clone());
            let key = format!("sgroup-{gi}");
            let tip = tr_with("group.closed_help", &[("name", &g.name), ("n", &count)]);
            let renaming = ui.is_renaming_group(&g.persona, &g.name);
            let closed = if renaming {
                row()
                    .key(key)
                    .h(30.0)
                    .w_full()
                    .radius(8.0)
                    .pl(8.0)
                    .pr(8.0)
                    .gap(6.0)
                    .center_y()
                    .no_window_drag()
                    .child(el().key("g-chev").w(14.0).center().child(glyph(&icons::EXPAND, 11.0, t.text2)))
                    .child(group_rename_input(ui, t, false))
            } else {
                row()
                    .key(key)
                    .role("button")
                    .label(tip.clone())
                    .help(tip)
                    .h(30.0)
                    .w_full()
                    .radius(8.0)
                    .pl(8.0)
                    .pr(8.0)
                    .gap(6.0)
                    .center_y()
                    .hover(t.hover)
                    .press(t.press)
                    .no_window_drag()
                    .on_press_tx(move |ui: &mut Ui, tx: &mut Tx| {
                        let _ = ui.open_group(&persona, &gname, tx);
                    })
                    .on_secondary_press(move |ui: &mut Ui, at, tx: &mut Tx| group_menu(ui, at, &p_menu, &n_menu, tx))
                    .child(el().key("g-chev").w(14.0).center().child(glyph(&icons::EXPAND, 11.0, t.text2)))
                    .child(text(g.name.clone()).key("g-name").font(font(size::BODY, 400.0)).color(t.text2).truncate().grow(1.0))
                    .child(
                        el().key("g-count")
                            .px(6.0)
                            .h(18.0)
                            .radius(9.0)
                            .fill(t.hover)
                            .center()
                            .child(text(format!("({count})")).font(font(size::CAPTION, 500.0)).color(t.text2)),
                    )
            };
            list = list.child(closed);
        }
    }
    for (i, tab) in ui.tabs.iter().enumerate().filter(|(_, tab)| !tab.pinned && ui.persona(&tab.persona).id == persona_id && tab.group.is_none()) {
        list = list.child(vtab(ui, t, tab, i == ui.active, false, false));
    }
    list
}

/// Renders one open or closed group in the collapsed icon rail.
fn rail_group(ui: &Ui, t: &Theme, gi: usize, g: &groups::TabGroup) -> El {
    let (persona, gname) = (g.persona.clone(), g.name.clone());
    let (p_menu, n_menu) = (persona.clone(), gname.clone());
    let key = format!("rgroup-{gi}");
    if g.open {
        let members: Vec<(usize, &Tab)> = ui
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| !tab.pinned && ui.persona(&tab.persona).id == g.persona && tab.group.as_deref().is_some_and(|n| groups::same_name(n, &g.name)))
            .collect();
        let count = members.len();
        let contains_active = members.iter().any(|(i, _)| *i == ui.active);
        let tip = tr_with("group.open_help", &[("name", &g.name), ("n", &count)]);
        let chev = if g.collapsed { &icons::EXPAND } else { &icons::CHEVRON_DOWN };
        let mut head = row()
            .key(format!("rghead-{gi}"))
            .role("button")
            .label(tip.clone())
            .help(tip)
            .size(40.0, 22.0)
            .radius(7.0)
            .center()
            .gap(2.0)
            .hover(t.hover)
            .press(t.press)
            .no_window_drag()
            .on_press(move |ui: &mut Ui| ui.toggle_group_collapsed(&persona, &gname))
            .on_secondary_press(move |ui: &mut Ui, at, tx: &mut Tx| group_menu(ui, at, &p_menu, &n_menu, tx))
            .child(glyph(chev, 10.0, t.text2))
            .child(glyph(&icons::GROUP, 12.0, t.text));
        if g.collapsed {
            head = head.child(text(format!("{count}")).font(font(10.0, 600.0)).color(t.text2));
        }
        let mut box_el = col()
            .key(key)
            .w(44.0)
            .radius(11.0)
            .fill(if g.collapsed && contains_active { t.tab_active } else { t.hover })
            .border(0.5, t.glass_edge)
            .py(2.0)
            .gap(2.0)
            .items_center()
            .child(head);
        if !g.collapsed {
            for (i, tab) in members {
                box_el = box_el.child(vtab(ui, t, tab, i == ui.active, true, true));
            }
        }
        box_el
    } else {
        let count = g.tabs.len();
        let tip = tr_with("group.closed_help", &[("name", &g.name), ("n", &count)]);
        col()
            .key(key)
            .role("button")
            .label(tip.clone())
            .help(tip)
            .size(44.0, 40.0)
            .radius(11.0)
            .center()
            .gap(1.0)
            .border(0.5, t.sep)
            .hover(t.hover)
            .press(t.press)
            .no_window_drag()
            .on_press_tx(move |ui: &mut Ui, tx: &mut Tx| {
                let _ = ui.open_group(&persona, &gname, tx);
            })
            .on_secondary_press(move |ui: &mut Ui, at, tx: &mut Tx| group_menu(ui, at, &p_menu, &n_menu, tx))
            .child(glyph(&icons::GROUP, 15.0, t.text2))
            .child(text(format!("{count}")).font(font(10.0, 600.0)).color(t.text2))
    }
}

fn vtab(ui: &Ui, t: &Theme, tab: &Tab, active: bool, rail: bool, indented: bool) -> El {
    let id = tab.id;
    let title = tab_title(tab);
    let a11y_label = if ui.several_personas() {
        tr_with("persona.tab_a11y", &[("title", &title), ("persona", &ui.persona(&tab.persona).label())])
    } else {
        title.clone()
    };
    let gap = if rail { 4.0 } else { 1.0 };
    let dragging = ui.tab_drag.filter(|g| g.id == id && g.active && !g.horizontal);
    let key = format!("vtab{id}");
    let mut r = sb_row(t, &key, rail)
        .role("tab")
        .label(a11y_label.clone())
        .checked(active)
        .hover_group()
        .no_window_drag()
        .on_press(move |ui: &mut Ui| select_id(ui, id))
        .on_drag(move |ui: &mut Ui, d: &mut Drag, tx: &mut Tx| ui.drag_tab(id, false, gap, d, tx))
        .on_middle_press(move |ui: &mut Ui, _| close_id(ui, id))
        .on_secondary_press(move |ui: &mut Ui, p, tx| ui.tab_context_menu(id, p, tx));
    if indented {
        r = if rail { r.size(40.0, 36.0).radius(9.0) } else { r.pl(24.0) };
    }
    if rail {
        r = r.help(a11y_label);
    }
    if active {
        r = r.fill(t.accent.alpha(0.24));
    }
    if let Some(drag) = dragging {
        r = r
            .offset(0.0, drag.offset)
            .frame_motion(Anim::INSTANT)
            .offset_motion(Anim::INSTANT)
            .paint_order(10)
            .cursor(Cursor::Grabbing)
            .fill(if active { t.accent.alpha(0.28) } else { t.tab_active })
            .shadow(2.0, 8.0, t.shadow.alpha(0.18));
    }
    let mut fav = site_icon(ui, t, &tab.url, &tab.icon, &tab.title, if rail { if indented { 18.0 } else { 20.0 } } else { 16.0 });
    if tab.loading() {
        fav = fav.looping(LoopSpec::opacity(1.0, 0.0, 0.35, 1.0));
    }
    r = r.child(fav);
    if !rail {
        r = r.child(text(title).font(font(size::BODY, if active { 500.0 } else { 400.0 })).color(t.text).truncate().grow(1.0)).child(
            el().key("x")
                .role("button")
                .label(tr("tab.close"))
                .size(20.0, 20.0)
                .radius(5.0)
                .center()
                .group_opacity(0.0, 1.0)
                .hover(t.press)
                .on_press(move |ui: &mut Ui| close_id(ui, id))
                .child(glyph(&icons::CLOSE, 11.0, t.text2)),
        );
    }
    r
}

// ── Assistant panel (T3 Code-inspired browser-agent UX) ──────────────────────

fn format_elapsed(started: Option<Instant>) -> String {
    let secs = started.map_or(0, |s| s.elapsed().as_secs());
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn format_tts_speed(rate_pct: u32) -> String {
    match rate_pct {
        100 => "1×".into(),
        125 => "1.25×".into(),
        150 => "1.5×".into(),
        200 => "2×".into(),
        other if other % 100 == 0 => format!("{}×", other / 100),
        other => format!("{:.2}×", other as f32 / 100.0),
    }
}

fn is_fill_step(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("filled ") || lower.starts_with("preencheu ") || lower.starts_with("typed ") || lower.starts_with("digitou ") {
        return true;
    }
    text.contains(": ")
        && !lower.starts_with("opened ")
        && !lower.starts_with("abriu ")
        && !lower.starts_with("clicked")
        && !lower.starts_with("clicou")
        && !lower.starts_with("scrolled")
        && !lower.starts_with("rolou")
        && !lower.starts_with("searched")
        && !lower.starts_with("pressed")
        && !lower.starts_with("went ")
        && !lower.starts_with("voltou")
        && !lower.starts_with("avançou")
        && !lower.starts_with("reloading")
        && !lower.starts_with("recarreg")
}

fn format_step_text(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if is_fill_step(text)
        && !lower.starts_with("filled ")
        && !lower.starts_with("preencheu ")
        && !lower.starts_with("typed ")
        && !lower.starts_with("digitou ")
    {
        tr_with("panel.filled_prefix", &[("text", &text)])
    } else {
        text.to_owned()
    }
}

fn is_scroll_step(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("scrolled") || lower.starts_with("rolou") || lower.starts_with("already at")
}

fn is_pause_note(e: &Entry) -> bool {
    if e.role != Role::Note {
        return false;
    }
    let lower = e.text.to_ascii_lowercase();
    lower.starts_with("paused")
        || lower.starts_with("pausado")
        || lower.starts_with("stopped")
        || lower.starts_with("parado")
        || lower.starts_with("cancelled")
        || lower.starts_with("cancelado")
        || lower.starts_with("you took over")
        || lower.starts_with("você assumiu")
}

/// Picks the highest-signal summary for a collapsed work group instead of truncating a trailing scroll
/// or repeating the pause banner.
fn work_group_summary(entries: &[Entry]) -> Option<String> {
    if let Some(done) = entries.iter().rev().find(|e| e.role == Role::Done) {
        return Some(done.text.clone());
    }
    let fill_count = entries.iter().filter(|e| e.role == Role::Step && is_fill_step(&e.text)).count();
    if fill_count >= 2 {
        return Some(tr_n("panel.filled_fields.one", "panel.filled_fields.other", fill_count));
    }
    if let Some(meaningful) = entries.iter().rev().find(|e| e.role == Role::Step && !is_scroll_step(&e.text)) {
        return Some(format_step_text(&meaningful.text));
    }
    entries.iter().rev().find(|e| e.role == Role::Step).map(|e| format_step_text(&e.text))
}

fn step_icon(text: &str) -> &'static Icon {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("opened ") || lower.starts_with("abriu ") {
        &icons::GLOBE
    } else if lower.starts_with("clicked") || lower.starts_with("clicou") {
        &icons::CURSOR
    } else if lower.starts_with("scrolled") || lower.starts_with("rolou") || lower.starts_with("already at") {
        &icons::SCROLL
    } else if lower.starts_with("went back") || lower.starts_with("voltou") {
        &icons::BACK
    } else if lower.starts_with("went forward") || lower.starts_with("avançou") {
        &icons::FORWARD
    } else if lower.starts_with("reloading") || lower.starts_with("recarreg") {
        &icons::RELOAD
    } else if lower.contains("filled login") || lower.contains("password") || lower.contains("senha") {
        &icons::KEY
    } else if lower.contains(": ")
        || lower.starts_with("filled ")
        || lower.starts_with("preencheu ")
        || lower.starts_with("typed")
        || lower.starts_with("digitou")
        || lower.starts_with("pressed")
        || lower.starts_with("searched")
    {
        &icons::TYPE
    } else if lower.contains("tab") || lower.contains("aba") || lower.contains("group") || lower.contains("grupo") {
        &icons::GROUP
    } else if lower.contains("http") || lower.contains(".com") || lower.contains(".org") {
        &icons::GLOBE
    } else {
        &icons::ARROW
    }
}

fn split_verb_target(body: &str) -> Option<(&str, &str)> {
    // Only emphasize meaningful targets (domains, clicked labels, filled fields) — keep generic
    // scroll directions ("Scrolled down") uniform muted so empty words aren't bolded.
    const PREFIXES: &[&str] = &[
        "Opened ",
        "Clicked ",
        "Filled ",
        "Typed ",
        "Searched ",
        "Pressed ",
        "Went ",
        "Reloading ",
        "Abriu ",
        "Clicou ",
        "Preencheu ",
        "Digitou ",
        "Pesquisou ",
        "Voltou ",
        "Avançou ",
    ];
    for p in PREFIXES {
        if let Some(rest) = body.strip_prefix(p)
            && !rest.is_empty()
        {
            return Some((p.trim_end(), rest));
        }
    }
    None
}

fn panel_hotkey_label(spec: &str) -> String {
    let parts: Vec<&str> = spec.split('+').filter(|p| !p.is_empty()).collect();
    if cfg!(target_os = "macos") {
        let mut out = String::new();
        for (i, p) in parts.iter().enumerate() {
            let token = match p.to_ascii_lowercase().as_str() {
                "alt" | "option" => "⌥".to_owned(),
                "shift" => "⇧".to_owned(),
                "ctrl" | "control" => "⌃".to_owned(),
                "super" | "cmd" | "command" | "meta" => "⌘".to_owned(),
                _ => p.trim_start_matches("Key").trim_start_matches("Digit").to_owned(),
            };
            if i > 0 && token.len() > 1 && !matches!(token.as_str(), "⌥" | "⇧" | "⌃" | "⌘") {
                out.push(' ');
            }
            out.push_str(&token);
        }
        out
    } else {
        parts
            .iter()
            .map(|p| match p.to_ascii_lowercase().as_str() {
                "alt" | "option" => "Alt".to_owned(),
                "shift" => "Shift".to_owned(),
                "ctrl" | "control" => "Ctrl".to_owned(),
                "super" | "cmd" | "command" | "meta" => "Super".to_owned(),
                _ => p.trim_start_matches("Key").trim_start_matches("Digit").to_owned(),
            })
            .collect::<Vec<_>>()
            .join("+")
    }
}

/// Summarizes an error message into a concise, non-truncating single-line banner title while the
/// full explanation stays permanently inside the failed WorkLog rail above.
fn short_error_title(err: &str) -> String {
    let trimmed = err.trim().trim_end_matches('.');
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") || lower.contains("expirou") {
        tr("panel.error_timed_out").to_owned()
    } else if lower.contains("network") || lower.contains("connection") || lower.contains("offline") || lower.contains("conexão") {
        tr("panel.error_connection").to_owned()
    } else if lower.contains("auth") || lower.contains("sign in") || lower.contains("login") || lower.contains("token") || lower.contains("autentic") {
        tr("panel.error_signin").to_owned()
    } else if !trimmed.is_empty() && trimmed.chars().count() <= 24 {
        trimmed.to_owned()
    } else {
        tr("panel.error_generic").to_owned()
    }
}

fn enter_key_name() -> &'static str {
    if cfg!(target_os = "macos") { "Return" } else { "Enter" }
}

fn live_activity_row(live_status: &str, working_started: Option<Instant>, stopping: bool, nested: bool, t: &Theme) -> El {
    let working_ink = if t.dark { Rgba(96, 165, 250, 1.0).color() } else { Rgba(37, 99, 235, 1.0).color() };
    let live_label = if live_status.is_empty() { tr("status.thinking").to_owned() } else { live_status.to_owned() };
    // Use the semantic browser-action icon for the active step row (differentiating it cleanly
    // from the WorkLog header's pulsing blue dot so two identical blue dots never stack).
    let lower = live_label.to_ascii_lowercase();
    let live_icon = if lower.starts_with("scanning")
        || lower.starts_with("examinando")
        || lower.starts_with("reading")
        || lower.starts_with("lendo")
        || lower.starts_with("opening")
        || lower.starts_with("abrindo")
    {
        &icons::GLOBE
    } else if lower.starts_with("thinking") || lower.starts_with("pensando") {
        &icons::SPARKLES
    } else {
        step_icon(&live_label)
    };
    let mut active_glyph = glyph(live_icon, if nested { 12.5 } else { 13.0 }, if stopping { t.text3 } else { working_ink });
    if !stopping {
        active_glyph = active_glyph.looping(LoopSpec::opacity(1.2, 0.6, 1.0, 0.62));
    }
    let icon_slot = el().size(if nested { 12.5 } else { 13.0 }, 13.0).center().child(active_glyph);
    let mut live = row()
        .key("thinking")
        .w_full()
        .min_h(if nested { 21.0 } else { 24.0 })
        .px(if nested { 0.0 } else { 6.0 })
        .py(1.5)
        .gap(if nested { 7.0 } else { 8.0 })
        .center_y()
        .child(icon_slot)
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .pr(10.0)
                .center_y()
                .child(text(live_label).font(font(size::SMALL, 500.0)).color(t.text).truncate().grow(1.0).min_w(0.0)),
        );
    if working_started.is_some() {
        live = live.child(text(format_elapsed(working_started)).font(font(size::CAPTION, 500.0)).color(t.text2));
    }
    live
}

fn live_status_dot(t: &Theme, stopping: bool) -> El {
    let working_ink = if t.dark { Rgba(96, 165, 250, 1.0).color() } else { Rgba(37, 99, 235, 1.0).color() };
    let core = el().size(6.5, 6.5).radius(3.25).fill(if stopping { t.text3 } else { working_ink });
    if stopping {
        el().size(13.0, 13.0).center().child(core)
    } else {
        // Subtle luminous halo + full-opacity starting core so the active indicator reads
        // unmistakably live even in static frames while pulsing smoothly during runs.
        let halo = el()
            .size(12.0, 12.0)
            .radius(6.0)
            .center()
            .fill(working_ink.alpha(if t.dark { 0.24 } else { 0.18 }))
            .looping(LoopSpec::opacity(1.1, 0.55, 1.0, 0.45))
            .child(core);
        el().size(13.0, 13.0).center().child(halo)
    }
}

fn standalone_live_work_group(live_status: &str, working_started: Option<Instant>, stopping: bool, t: &Theme) -> El {
    let rail_border = if t.dark { Rgba(255, 255, 255, 0.14).color() } else { Rgba(0, 0, 0, 0.13).color() };
    let header = row()
        .key("wg-live")
        .w_full()
        .min_h(26.0)
        .ml(-6.0)
        .px(6.0)
        .py(3.0)
        .gap(5.5)
        .center_y()
        .child(glyph(&icons::CHEVRON_DOWN, 11.0, t.text2))
        .child(live_status_dot(t, stopping))
        .child(text(if stopping { tr("panel.stopping") } else { tr("panel.working") }).font(font(size::SMALL, 500.0)).color(t.text));
    let rail = col()
        .key("wgr-live")
        .w_full()
        .pl(10.0)
        .py(2.0)
        .border_sides([0.0, 0.0, 0.0, 1.0], rail_border)
        .child(live_activity_row(live_status, working_started, stopping, true, t));
    col().key("wgc-live").w_full().gap(2.0).child(header).child(el().w_full().pl(5.0).child(rail))
}

fn assistant(ui: &Ui, t: &Theme, chrome: rune::ChromeInsets) -> El {
    let (_, panel_w) = ui.effective_split_widths();
    let narrow = panel_w < 292.0;
    let tab = ui.active_tab().cloned().unwrap_or_default();
    let on_start = is_start(&tab.url);
    let page_host = if on_start { tr("start.title").to_owned() } else { host_of(&tab.url) };

    // High-contrast foreground accent blue for small text, icons, and audio waveforms (distinct
    // from solid button fills so dark-mode Reading/waveforms and light-mode waveforms both pass AA).
    let speaking_ink = if t.dark { Rgba(96, 165, 250, 1.0).color() } else { Rgba(29, 78, 216, 1.0).color() };
    let pause_ink = if t.dark { Rgba(251, 191, 36, 1.0).color() } else { Rgba(180, 83, 9, 1.0).color() };
    // Restrained T3 Code `bg-destructive/90` Stop button: unmistakable halt semantics without neon glare.
    let stop_agent_fill = if ui.stopping {
        t.press
    } else if t.dark {
        Rgba(205, 68, 66, 0.90).color()
    } else {
        Rgba(208, 56, 54, 0.92).color()
    };
    let stop_agent_fg = if ui.stopping { t.text3 } else { Color::WHITE };
    let stop_ink = if t.dark { t.red } else { crate::theme::persona_ink("red", false).color() };
    let hint_ink = if t.dark { Rgba(235, 235, 245, 0.68).color() } else { Rgba(0, 0, 0, 0.64).color() };
    let aa_muted = if t.dark { t.text2 } else { Rgba(0, 0, 0, 0.68).color() };
    let bar_icon_ink = if t.dark { Rgba(235, 235, 245, 0.78).color() } else { Rgba(0, 0, 0, 0.68).color() };
    let page_chip_ink = if t.dark { t.text2 } else { Rgba(0, 0, 0, 0.58).color() };

    let is_empty = ui.log.is_empty() && !ui.busy;

    // Constant single-line header across all states; distinct CHAT_LIST icon avoids colliding with browser history clock.
    let head_pr = if cfg!(target_os = "macos") { 10.0 } else { 10.0 + chrome.trailing };
    let head = row()
        .key("p-head")
        .h(44.0)
        .w_full()
        .gap(8.0)
        .pl(16.0)
        .pr(head_pr)
        .center_y()
        .border_sides([0.0, 0.0, 0.5, 0.0], t.sep)
        .window_drag()
        .child(text(tr("assistant.label")).font(font(13.5, 600.0)).color(t.text).grow(1.0).min_w(0.0))
        .child(
            row()
                .gap(2.0)
                .center_y()
                .child(tool_button(t, "history", &icons::CHAT_LIST, tr("panel.history"), |ui, _| {
                    let open = !ui.history.open;
                    ui.show_history(open);
                }))
                .child(tool_button(t, "clear", &icons::COMPOSE, tr("panel.new_conversation"), |ui, _| ui.new_conversation()))
                .child(tool_button(t, "pclose", &icons::CLOSE, tr("panel.close"), |ui, tx| ui.toggle_panel(tx))),
        );

    let active_error = ui.active_error().map(|(id, text)| (id, text.to_owned()));
    let docked_error_id = active_error.as_ref().map(|(id, _)| *id);

    let mut log = col().key("log").w_full().gap(10.0).px(16.0).pt(12.0).pb(10.0);
    if is_empty {
        let is_hearing = ui.hearing();
        log = log.grow(1.0).child(empty_state(ui, on_start, is_hearing, narrow, t));
    } else {
        let live_tail = if ui.busy {
            Some((ui.live_status.as_str(), ui.working_started, ui.stopping))
        } else {
            None
        };
        let bubble_max_w = if narrow { (panel_w - 64.0).max(176.0) } else { 256.0 };
        let (items, live_embedded) = timeline_rows(
            &ui.log,
            &ui.expanded_groups,
            live_tail,
            ui.tts_speaking,
            ui.tts_paused,
            &ui.tts_text,
            ui.tts_active_range,
            docked_error_id,
            ui.copied_entry.map(|(id, _)| id),
            bubble_max_w,
            t,
        );
        for item in items {
            log = log.child(item);
        }
        if ui.busy && !live_embedded {
            // Keep consistent work-log rail & right-aligned timer geometry even right after a redirect.
            log = log.child(standalone_live_work_group(&ui.live_status, ui.working_started, ui.stopping, t));
        }
    }

    let scroller = if ui.history.open {
        crate::history::panel(ui, t)
    } else if is_empty {
        col().key("log-scroll").grow(1.0).min_h(0.0).w_full().child(log)
    } else {
        col().key("log-scroll").grow(1.0).min_h(0.0).w_full().scroll(ScrollSpec::stick_bottom()).child(log)
    };

    // ── Tucked-Drawer Banners + Elevated Opaque Composer Card (matches T3 Code ComposerBanner.tsx) ──
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BannerTone {
        Neutral,
        Warning,
        Error,
    }
    let mut attached_banners: Vec<(El, BannerTone)> = Vec::new();

    // 1. Compact single-row Read-Aloud bar (matches T3 Code ReadAloudBar.tsx: 32px height, matched
    //    12.5px optical Pause & Stop icons, compact "Reading" label at 260px for localization headroom).
    if ui.tts_speaking {
        let pause_resume_btn = el()
            .key("tts-pause")
            .role("button")
            .label(if ui.tts_paused { tr("panel.resume_speaking") } else { tr("panel.pause_speaking") })
            .help(if ui.tts_paused { tr("panel.resume_speaking") } else { tr("panel.pause_speaking") })
            .size(24.0, 24.0)
            .radius(6.5)
            .center()
            .hover(t.hover)
            .press(t.press)
            .on_press(|ui: &mut Ui| ui.toggle_pause_speaking())
            .child(glyph(
                if ui.tts_paused { &icons::PLAY } else { &icons::PAUSE },
                12.5,
                bar_icon_ink,
            ));

        let bars: &[f32] = if narrow { &[0.55, 0.95, 0.7] } else { &[0.5, 0.95, 0.65, 0.85] };
        let paused_bars: &[f32] = if narrow { &[4.5, 7.0, 5.0] } else { &[4.5, 7.0, 5.0, 6.0] };
        let mut wave = row().key("tts-wave").center_y().gap(if narrow { 1.5 } else { 2.0 }).h(12.0);
        for (i, amp) in bars.iter().enumerate() {
            // Calm uneven low bars when paused (clearly reads as a paused waveform instead of `····` dots).
            let h = if ui.tts_paused { paused_bars[i] } else { (3.5 + 8.0 * amp).round() };
            let mut b = el()
                .key(format!("tts-b{i}"))
                .w(if narrow { 1.8 } else { 2.0 })
                .h(h)
                .radius(1.0)
                .fill(if ui.tts_paused { t.text3 } else { speaking_ink });
            if !ui.tts_paused {
                b = b.looping(LoopSpec::opacity(0.95 + i as f64 * 0.14, 0.45 + i as f64 * 0.12, 0.68, 1.0));
            }
            wave = wave.child(b);
        }

        // Fixed-width slot with crisp chevron so speed trigger is unmistakably interactive
        // and changing 1× ↔ 1.25× never shifts the waveform horizontally.
        let speed_label = format_tts_speed(ui.tts_speed_pct);
        let speed_chev_ink = if t.dark { Rgba(235, 235, 245, 0.88).color() } else { Rgba(0, 0, 0, 0.74).color() };
        let speed_btn = row()
            .key("tts-speed")
            .role("button")
            .label(speed_label.clone())
            .help(tr("panel.speech_speed_help"))
            .h(22.0)
            .px(if narrow { 4.0 } else { 5.0 })
            .radius(6.0)
            .gap(2.5)
            .center_y()
            .hover(t.hover)
            .press(t.press)
            .on_press(|ui: &mut Ui| ui.cycle_tts_speed())
            .child(text(speed_label).font(font(11.0, 500.0)).color(t.text))
            .child(glyph(&icons::CHEVRON_DOWN, 10.5, speed_chev_ink));
        let speed_slot = row().w(if narrow { 42.0 } else { 62.0 }).center_y().child(el().grow(1.0)).child(speed_btn);

        // Matched 12.5px Square stop icon matching Pause in optical size and secondary tone.
        let stop_speak = el()
            .key("stop-speaking")
            .role("button")
            .label(tr("panel.stop_speaking"))
            .help(tr("panel.stop_speaking_help"))
            .size(24.0, 24.0)
            .radius(6.5)
            .center()
            .hover(t.hover)
            .press(t.press)
            .on_press(|ui: &mut Ui| {
                ui.stop_speaking();
            })
            .child(glyph(&icons::STOP, 12.5, bar_icon_ink));

        // Matches T3 Code `ReadAloudBar.tsx` across both standard and 260px narrow widths:
        // Play/Pause + status label on the left, live waveform grouped cleanly with Speed & Stop on the right.
        let read_title = if ui.tts_paused {
            tr("panel.paused")
        } else if narrow {
            tr("panel.reading_short")
        } else {
            tr("panel.reading_aloud")
        };
        let bar = row()
            .key("read-aloud-bar")
            .w_full()
            .h(32.0)
            .px(if narrow { 7.0 } else { 8.0 })
            .gap(if narrow { 5.0 } else { 6.0 })
            .center_y()
            .child(pause_resume_btn)
            .child(
                text(read_title)
                    .font(font(11.5, 500.0))
                    .color(t.text)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(wave)
            .child(speed_slot)
            .child(stop_speak);
        attached_banners.push((bar, BannerTone::Neutral));
    }

    // 2. Calm amber Paused banner: states the concrete browser-user pause reason ("25-step check-in")
    //    consistently at both standard and 260px narrow widths with zero agent jargon.
    if !ui.busy
        && let Some(res) = &ui.resumable
    {
        let (primary_word, detail) = match res.reason {
            agent::PauseReason::StepLimit(n) => (
                tr("panel.paused"),
                if narrow {
                    tr("panel.paused_step_limit_short").to_owned()
                } else {
                    tr_with("panel.paused_step_limit", &[("count", &n)])
                },
            ),
            agent::PauseReason::Stopped => (tr("panel.paused_stopped_title"), tr_with("panel.steps_detail", &[("count", &res.steps_done)])),
            agent::PauseReason::TakenOver => (tr("panel.paused"), tr("panel.takeover_detail").to_owned()),
        };
        let status_row = row()
            .grow(1.0)
            .min_w(0.0)
            .gap(4.5)
            .center_y()
            .child(text(primary_word).font(font(11.5, 600.0)).color(t.text))
            .child(text("·").font(font(11.5, 400.0)).color(t.text3))
            .child(label(detail, 11.5, aa_muted).truncate().grow(1.0).min_w(0.0));

        // Explicit framed pill "End" button with concentric top-right corner radius matching the
        // outer tucked banner (`11px - 4px = 7px`), making ending the paused task unmistakably clickable.
        let end_fill = if t.dark { Rgba(255, 255, 255, 0.09).color() } else { Rgba(255, 255, 255, 0.94).color() };
        let end_edge = if t.dark { Rgba(255, 255, 255, 0.16).color() } else { Rgba(180, 83, 9, 0.24).color() };
        let end_label = if narrow { tr("panel.end_task_short") } else { tr("panel.end_task") };
        let dismiss_btn = row()
            .key("banner-dismiss")
            .role("button")
            .label(tr("panel.end_task"))
            .help(tr("panel.end_task_help"))
            .h(22.0)
            .px(8.5)
            .corners([6.0, 7.5, 6.0, 6.0])
            .center_y()
            .fill(end_fill)
            .border(0.75, end_edge)
            .hover(t.hover)
            .press(t.press)
            .on_press(|ui: &mut Ui| ui.dismiss_resumable())
            .child(text(end_label).font(font(11.0, 500.0)).color(t.text));

        attached_banners.push((
            row()
                .key("resume-banner")
                .w_full()
                .h(32.0)
                .px(8.0)
                .gap(6.0)
                .center_y()
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(6.0)
                        .center_y()
                        .child(glyph(&icons::PAUSE, 11.5, pause_ink))
                        .child(status_row),
                )
                .child(dismiss_btn),
            BannerTone::Warning,
        ));
    }

    // 2b. Single-line 32px crimson Error ComposerBanner (exact same geometry & calm 8% tint as
    //     Paused and ReadAloudBar) displaying the real concise failure reason directly beside a
    //     quiet T3 ghost `×` dismiss icon — zero 2-line wrap, zero API jargon, and the full
    //     explanation ALSO stays permanently inside the WorkLog rail above.
    if let Some((_, err_text)) = &active_error {
        let err_red = if t.dark { Rgba(248, 113, 113, 0.94).color() } else { Rgba(200, 42, 42, 0.94).color() };
        let banner_msg = short_error_title(err_text);
        let dismiss_fill = if t.dark { Rgba(255, 255, 255, 0.09).color() } else { Rgba(255, 255, 255, 0.94).color() };
        let dismiss_edge = if t.dark { Rgba(255, 255, 255, 0.16).color() } else { Rgba(200, 42, 42, 0.24).color() };
        let dismiss_err = row()
            .key("error-dismiss")
            .role("button")
            .label(tr("panel.dismiss_error"))
            .help(tr("panel.dismiss_error_help"))
            .h(22.0)
            .px(8.5)
            .corners([6.0, 7.5, 6.0, 6.0])
            .center_y()
            .fill(dismiss_fill)
            .border(0.75, dismiss_edge)
            .hover(t.hover)
            .press(t.press)
            .on_press(|ui: &mut Ui| {
                ui.dismiss_active_error();
            })
            .child(text(tr("panel.dismiss_error")).font(font(11.0, 500.0)).color(t.text));

        attached_banners.push((
            row()
                .key("error-banner")
                .w_full()
                .h(32.0)
                .px(8.0)
                .gap(6.0)
                .center_y()
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(6.0)
                        .center_y()
                        .child(glyph(&icons::WARN, 12.0, err_red))
                        .child(text(banner_msg).font(font(11.5, 600.0)).color(t.text).truncate().grow(1.0).min_w(0.0)),
                )
                .child(dismiss_err),
            BannerTone::Error,
        ));
    }

    // 3. Skill confirmation banner (docked cleanly above composer).
    if ui.log.last().is_some_and(|e| e.role == Role::Ask) && ui.shared.memory.lock().unwrap().has_pending() {
        let button = |key: &str, title: &'static str, answer: &'static str, primary: bool| {
            el().key(key)
                .role("button")
                .label(title)
                .h(26.0)
                .px(12.0)
                .radius(13.0)
                .center()
                .fill(if primary { t.accent } else { t.hover })
                .on_press(move |ui: &mut Ui| crate::request(&ui.shared, answer, false))
                .child(text(title).font(font(size::SMALL, 500.0)).color(if primary { t.on_accent } else { t.text }))
        };
        attached_banners.push((
            row()
                .key("confirm")
                .w_full()
                .px(9.0)
                .py(7.0)
                .gap(6.0)
                .center_y()
                .child(button("confirm-yes", tr("confirm.yes"), tr("confirm.yes"), true))
                .child(button("confirm-no", tr("confirm.no"), tr("confirm.no"), false)),
            BannerTone::Neutral,
        ));
    }

    // 4. Cross-persona / unasked login fill confirmation banner.
    if ui.log.last().is_some_and(|e| e.role == Role::Ask)
        && let Some(pending) = ui.shared.pending_fill.lock().unwrap().clone()
    {
        let pill = |key: &str, title: String, choice: fill::CrossAnswer, primary: bool| {
            el().key(key)
                .role("button")
                .label(title.clone())
                .h(26.0)
                .px(11.0)
                .radius(13.0)
                .center()
                .fill(if primary { t.accent } else { t.hover })
                .on_press_tx(move |ui: &mut Ui, tx| ui.resolve_pending_fill_ui(choice, tx))
                .child(text(title).font(font(size::SMALL, 500.0)).color(if primary { t.on_accent } else { t.text }))
        };
        let mut choices = row()
            .key("confirm-fill")
            .w_full()
            .px(9.0)
            .py(7.0)
            .gap(6.0)
            .center_y();
        if pending.crossing {
            choices = choices.child(pill("cross-open", tr_with("fill.open_in", &[("persona", &pending.their_label)]), fill::CrossAnswer::Open, true));
        }
        choices = choices
            .child(pill("cross-fill", tr("fill.fill_anyway").into(), fill::CrossAnswer::FillHere, !pending.crossing))
            .child(pill("cross-cancel", tr("fill.cancel").into(), fill::CrossAnswer::Cancel, false));
        attached_banners.push((choices, BannerTone::Neutral));
    }

    // ── Two-tier T3 Code Composer Card (100% browser-agent native, voice-first) ──
    let can_send = !ui.composer.text.trim().is_empty();
    let is_hearing = ui.hearing();
    let dictating = ui.dictation == Dictation::Recording;
    // The capsule is for a capture you started and stop: a dictation or a held shortcut.
    let capturing = dictating || ui.holding;
    let has_partial_voice = is_hearing && !dictating && !ui.heard.trim().is_empty();
    let last_is_error = active_error.is_some();
    let placeholder = if ui.dictation == Dictation::Transcribing {
        tr("status.transcribing")
    } else if dictating {
        tr("panel.ask_placeholder_dictating")
    } else if has_partial_voice {
        ui.heard.as_str()
    } else if is_hearing {
        tr("panel.ask_placeholder_listening")
    } else if ui.busy {
        tr("panel.ask_placeholder_steer")
    } else if ui.resumable.is_some() {
        tr("panel.ask_placeholder_paused")
    } else if last_is_error {
        tr("panel.ask_placeholder_error")
    } else {
        tr("panel.ask_placeholder")
    };

    // Bottom-left: real site favicon/monogram + full domain on every loaded web page (hidden on Start Page).
    // Tightened horizontal inset at 260px narrow keeps full domain + Mic + labelled `▶ Resume` all intact.
    let mut left_slot = row().grow(1.0).min_w(0.0).center_y().gap(3.0);
    if !on_start {
        let mut page_chip = row()
            .key("composer-page")
            .help(tr("panel.page_context_help"))
            .h(24.0)
            .px(if narrow { 2.0 } else { 4.0 })
            .radius(7.0)
            .gap(if narrow { 4.5 } else { 5.5 })
            .center_y()
            .min_w(0.0)
            .shrink();
        if ui.several_personas() {
            let p = ui.persona(&tab.persona);
            let ink = crate::theme::persona_ink(&p.color, t.dark).color();
            page_chip = page_chip.child(el().size(6.0, 6.0).radius(3.0).fill(ink));
        } else {
            page_chip = page_chip.child(site_icon(ui, t, &tab.url, &tab.icon, &tab.title, 14.0));
        }
        page_chip = page_chip.child(text(page_host).font(font(11.5, 500.0)).color(page_chip_ink).truncate().shrink());
        left_slot = left_slot.child(page_chip);
    }

    // Clean circular ghost Mic button when idle/armed; while actively capturing speech, expands
    // into one unified accent-tinted voice capture capsule `[ × | ● |||| ]` so Cancel is visibly
    // bound to voice recording (never floating next to the site pill) while Send `↑` owns the right edge.
    let live_red = if t.dark { Rgba(255, 86, 78, 1.0).color() } else { Rgba(220, 38, 38, 1.0).color() };
    let voice_ctl = if capturing {
        let l = (ui.level * 30.0).min(1.0).max(0.45);
        let shape = [0.55f32, 1.0, 0.7, 0.9];
        let mut wave = row().center_y().gap(2.0).h(14.0);
        for (i, s) in shape.iter().enumerate() {
            let h = 4.0 + (10.0 * l * s).round();
            let mut b = el().key(format!("pmic-b{i}")).w(2.5).h(h).radius(1.25).fill(speaking_ink);
            b = b.looping(LoopSpec::opacity(0.85 + i as f64 * 0.12, 0.4 + i as f64 * 0.1, 0.72, 1.0));
            wave = wave.child(b);
        }
        let rec_fill = if t.dark { t.accent.alpha(0.14) } else { t.accent.alpha(0.09) };
        let rec_edge = if t.dark { t.accent.alpha(0.36) } else { t.accent.alpha(0.28) };
        let inner_sep = if t.dark { t.accent.alpha(0.34) } else { t.accent.alpha(0.30) };
        let cancel_voice = el()
            .key("voice-cancel")
            .role("button")
            .label(tr("mic.discard"))
            .help(tr("mic.discard"))
            .size(24.0, 24.0)
            .radius(12.0)
            .center()
            .hover(t.hover)
            .press(t.press)
            .on_press(|ui: &mut Ui| ui.discard_capture())
            .child(glyph(&icons::CLOSE, 13.0, bar_icon_ink));
        let stop_label = if dictating { tr("mic.stop_dictating") } else { tr("mic.hearing") };
        let stop_capture = row()
            .key("pmic")
            .role("button")
            .label(stop_label)
            .help(stop_label)
            .h(22.0)
            .pl(5.0)
            .pr(6.0)
            .radius(11.0)
            .gap(5.5)
            .center_y()
            .hover(t.accent.alpha(0.14))
            .on_press(|ui: &mut Ui| {
                if ui.dictation == Dictation::Recording {
                    ui.finish_dictation();
                } else {
                    ui.push(false);
                }
            })
            .child(el().size(6.5, 6.5).radius(3.25).fill(live_red))
            .child(wave);
        row()
            .key("voice-capsule")
            .h(28.0)
            .px(3.0)
            .radius(14.0)
            .gap(2.5)
            .center_y()
            .fill(rec_fill)
            .border(0.75, rec_edge)
            .child(cancel_voice)
            .child(el().w(1.0).h(12.0).fill(inner_sep))
            .child(stop_capture)
    } else {
        // Dictation works whether hands-free listening is paused or not, so only an error shows.
        let (ic, fg, mic_fill, mic_edge) = if ui.mic_look() == MicLook::Error {
            (&icons::MIC_OFF, stop_ink, stop_ink.alpha(0.10), stop_ink.alpha(0.32))
        } else if ui.dictation == Dictation::Transcribing {
            (&icons::MIC, t.text3, Color::TRANSPARENT, Color::TRANSPARENT)
        } else {
            (&icons::MIC, t.text, Color::TRANSPARENT, Color::TRANSPARENT)
        };
        let help = if ui.mic_look() == MicLook::Error { mic_help(ui) } else { tr("mic.dictate").to_owned() };
        // Clean ghost Mic with crisp full-contrast `t.text` glyph: unmistakably ready next to the
        // muted disabled Send circle without duplicating circular chrome or crowding 260px bars.
        let mut b = el()
            .key("pmic")
            .role("button")
            .label(tr("mic.label"))
            .help(help)
            .size(28.0, 28.0)
            .radius(14.0)
            .center()
            .fill(mic_fill)
            .hover(t.hover)
            .press(t.press)
            .child(glyph(ic, 15.5, fg));
        if mic_edge.a > 0.0 {
            b = b.border(0.75, mic_edge);
        }
        b.on_press_tx(|ui: &mut Ui, tx| ui.toggle_dictation(tx))
    };

    // Faithful T3 Code `ComposerPrimaryActions` with browser-agent safety & clear single-CTA hierarchy:
    // - working + empty draft → solid red Stop (sole primary CTA)
    // - working + typed draft → quiet secondary red-tinted Stop + hairline + solid blue Redirect `↱`
    //   (keeps one-click abort without two competing saturated primary circles)
    // - push-to-talk listening → prominent live red recording pill + quiet mouse-cancel `×`
    // - paused + empty draft → labelled `▶ Resume` blue pill at BOTH 360px and 260px narrow
    //   while keeping the full domain and mic button intact.
    let disabled_send_fill = if t.dark { Rgba(255, 255, 255, 0.11).color() } else { Rgba(0, 0, 0, 0.08).color() };
    let mut right_actions = row().center_y().gap(if narrow { 4.5 } else { 6.0 }).child(voice_ctl);
    if ui.busy && !can_send {
        right_actions = right_actions.child(
            el().key("stop")
                .role("button")
                .label(if ui.stopping { tr("panel.stopping") } else { tr("panel.stop") })
                .help(tr("panel.stop_help"))
                .size(28.0, 28.0)
                .radius(14.0)
                .center()
                .fill(stop_agent_fill)
                .hover_brightness(1.06)
                .on_press(|ui: &mut Ui| {
                    if !ui.stopping {
                        ui.cancel();
                    }
                })
                .child(glyph(&icons::STOP, 11.5, stop_agent_fg)),
        );
    } else if ui.busy && can_send {
        // Crisp ghost-outline Stop button with full-opacity red square (clearly enabled & from the
        // exact same family as primary Stop, while keeping solid blue Redirect as the single primary CTA).
        let secondary_stop_bg = if t.dark { Rgba(239, 68, 68, 0.24).color() } else { Rgba(220, 38, 38, 0.10).color() };
        let secondary_stop_edge = if t.dark { Rgba(248, 113, 113, 0.78).color() } else { Rgba(220, 38, 38, 0.54).color() };
        let secondary_stop_fg = if t.dark { Rgba(255, 138, 134, 1.0).color() } else { Rgba(212, 42, 40, 1.0).color() };
        right_actions = right_actions
            .child(
                el().key("stop")
                    .role("button")
                    .label(if ui.stopping { tr("panel.stopping") } else { tr("panel.stop") })
                    .help(tr("panel.stop_help"))
                    .size(28.0, 28.0)
                    .radius(14.0)
                    .center()
                    .fill(secondary_stop_bg)
                    .border(1.0, secondary_stop_edge)
                    .hover(live_red.alpha(0.22))
                    .on_press(|ui: &mut Ui| {
                        if !ui.stopping {
                            ui.cancel();
                        }
                    })
                    .child(glyph(&icons::STOP, 11.0, secondary_stop_fg)),
            )
            .child(
                el().key("send")
                    .role("button")
                    .label(tr("panel.redirect"))
                    .help(tr("panel.redirect_help"))
                    .size(28.0, 28.0)
                    .radius(14.0)
                    .center()
                    .fill(t.accent)
                    .hover_brightness(1.06)
                    .on_press_tx(|ui: &mut Ui, tx| ui.submit(tx))
                    .child(glyph(&icons::REDIRECT, 13.5, t.on_accent)),
            );
    } else if can_send || capturing {
        // Matches T3 `ComposerPrimaryActions` (`voiceInputActive`): primary blue Send stays in the
        // far-right slot so click-to-talk users have an unmistakable "Send now" button.
        right_actions = right_actions.child(
            el().key("send")
                .role("button")
                .label(tr("panel.send"))
                .help(tr("panel.send_help"))
                .size(28.0, 28.0)
                .radius(14.0)
                .center()
                .fill(t.accent)
                .hover_brightness(1.06)
                .on_press_tx(move |ui: &mut Ui, tx| {
                    if ui.holding && ui.composer.text.trim().is_empty() {
                        ui.push(false);
                    } else {
                        ui.submit(tx);
                    }
                })
                .child(glyph(&icons::UP, 14.5, t.on_accent)),
        );
    } else if ui.resumable.is_some() {
        let resume_cta = row()
            .key("banner-resume")
            .role("button")
            .label(tr("panel.resume"))
            .help(tr("panel.resume_help"))
            .h(28.0)
            .px(if narrow { 9.0 } else { 11.0 })
            .radius(14.0)
            .gap(4.0)
            .center_y()
            .fill(t.accent)
            .hover_brightness(1.06)
            .on_press(|ui: &mut Ui| ui.resume_agent())
            .child(glyph(&icons::PLAY, 11.5, t.on_accent))
            .child(text(tr("panel.resume")).font(font(if narrow { 11.0 } else { 11.5 }, 600.0)).color(t.on_accent));
        right_actions = right_actions.child(resume_cta);
    } else if active_error.is_some() {
        let retry_text = if narrow { tr("panel.try_again_short") } else { tr("panel.try_again") };
        let retry_cta = row()
            .key("banner-retry")
            .role("button")
            .label(tr("panel.try_again"))
            .help(tr("panel.try_again_help"))
            .h(28.0)
            .px(if narrow { 9.0 } else { 11.0 })
            .radius(14.0)
            .gap(4.5)
            .center_y()
            .fill(t.accent)
            .hover_brightness(1.06)
            .on_press(|ui: &mut Ui| ui.retry_last_request())
            .child(glyph(&icons::RELOAD, 12.5, t.on_accent))
            .child(text(retry_text).font(font(if narrow { 11.0 } else { 11.5 }, 600.0)).color(t.on_accent));
        right_actions = right_actions.child(retry_cta);
    } else {
        right_actions = right_actions.child(
            el().key("send")
                .role("button")
                .label(tr("panel.send"))
                .help(tr("panel.send_help"))
                .size(28.0, 28.0)
                .radius(14.0)
                .center()
                .fill(disabled_send_fill)
                .child(glyph(&icons::UP, 14.5, t.text3)),
        );
    }

    // Reserve the glowing accent-blue ring strictly for live voice capture; text typing focus uses
    // a calm crisp neutral highlight so voice listening and text focus are visually unmistakable.
    let composer_fill = if t.dark { Rgba(42, 42, 46, 1.0).color() } else { Rgba(255, 255, 255, 1.0).color() };
    let composer_edge = if is_hearing {
        t.accent.alpha(if t.dark { 0.68 } else { 0.58 })
    } else if ui.composer_focus {
        if t.dark { Rgba(255, 255, 255, 0.28).color() } else { Rgba(0, 0, 0, 0.28).color() }
    } else if t.dark {
        Rgba(255, 255, 255, 0.13).color()
    } else {
        Rgba(0, 0, 0, 0.13).color()
    };
    let composer_shadow = if is_hearing {
        t.accent.alpha(if t.dark { 0.20 } else { 0.12 })
    } else if t.dark {
        t.shadow.alpha(0.28)
    } else {
        Rgba(0, 0, 0, 0.09).color()
    };
    // Live voice partial transcripts render in a calm neutral-muted draft ink (distinct from
    // committed typed text without looking like a blue link or text selection).
    let placeholder_ink = if has_partial_voice {
        if t.dark { Rgba(235, 235, 245, 0.70).color() } else { Rgba(0, 0, 0, 0.62).color() }
    } else if t.dark {
        t.text3
    } else {
        Rgba(0, 0, 0, 0.56).color()
    };
    let has_banners = !attached_banners.is_empty();

    let ask_input = col()
        .key("ask-scroll")
        .w_full()
        .min_w(0.0)
        .max_h(112.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(
            text_input(&ui.composer, font(13.0, 400.0).lh(20.0))
                .key("ask")
                .label(tr("panel.ask_label"))
                .w_full()
                .min_w(0.0)
                .py(2.0)
                .color(t.text)
                .placeholder(placeholder, placeholder_ink)
                .on_edit(|ui: &mut Ui| &mut ui.composer)
                // However it got focus (a click, Tab, VoiceOver), the keys must leave the page.
                .on_focus_change(|ui: &mut Ui, focused, _| {
                    ui.composer_focus = focused;
                    if focused {
                        web::focus_chrome();
                    }
                })
                .on_input_key(|ui: &mut Ui, ev: &KeyEvent, tx: &mut Tx| {
                    if ev.key == Key::Enter && !ev.mods.shift {
                        ui.submit(tx);
                        return true;
                    }
                    if ev.key == Key::Escape {
                        if ui.dictation != Dictation::Off {
                            ui.cancel_dictation();
                            return true;
                        }
                        if ui.tts_speaking {
                            ui.stop_speaking();
                            return true;
                        }
                        if ui.busy {
                            ui.cancel();
                            return true;
                        }
                        if ui.resumable.is_some() {
                            ui.dismiss_resumable();
                            return true;
                        }
                        if ui.dismiss_active_error() {
                            return true;
                        }
                    }
                    false
                }),
        );

    // Consistent taut 2-row composer card across Start Page and web pages (zero jump on navigation).
    let mut composer_card = col()
        .key("composer")
        .w_full()
        .radius(12.0)
        .fill(composer_fill)
        .border(if is_hearing || !t.dark { 1.0 } else { 0.75 }, composer_edge)
        .shadow(0.0, if is_hearing { 8.0 } else if t.dark { 4.0 } else { 5.0 }, composer_shadow)
        .focus_within_ring(2.5, 0.0, t.accent.alpha(0.45))
        .px(if narrow { 10.0 } else { 12.0 })
        .pt(8.0)
        .pb(6.0)
        .gap(4.0)
        .child(ask_input)
        .child(
            row()
                .key("composer-bar")
                .w_full()
                .center_y()
                .gap(4.0)
                .child(left_slot)
                .child(right_actions),
        );
    if has_banners {
        composer_card = composer_card.mt(-12.0);
    }

    // T3 Code tucked-drawer attachment: 14px horizontal inset clears composer's 12px corner radius
    // + 1px border so drawer walls tuck seamlessly behind the flat top edge with zero corner steps.
    let mut composer_dock = col().key("composer-dock").w_full().gap(0.0);
    if has_banners {
        let drawer_tone = if attached_banners.len() == 1 { attached_banners[0].1 } else { BannerTone::Neutral };
        let drawer_fill = match drawer_tone {
            BannerTone::Warning => {
                if t.dark { Rgba(46, 39, 28, 1.0).color() } else { Rgba(254, 248, 235, 1.0).color() }
            }
            BannerTone::Error => {
                if t.dark { Rgba(43, 33, 35, 1.0).color() } else { Rgba(254, 244, 244, 1.0).color() }
            }
            BannerTone::Neutral => {
                if t.dark { Rgba(33, 33, 37, 1.0).color() } else { Rgba(236, 238, 243, 1.0).color() }
            }
        };
        let drawer_edge = match drawer_tone {
            BannerTone::Warning => {
                if t.dark { Rgba(251, 191, 36, 0.30).color() } else { Rgba(217, 119, 6, 0.30).color() }
            }
            BannerTone::Error => {
                if t.dark { Rgba(248, 113, 113, 0.28).color() } else { Rgba(220, 38, 38, 0.24).color() }
            }
            BannerTone::Neutral => {
                if t.dark { Rgba(255, 255, 255, 0.11).color() } else { Rgba(0, 0, 0, 0.15).color() }
            }
        };
        let mut drawer = col()
            .key("banner-drawer")
            .w_full()
            .corners([11.0, 11.0, 0.0, 0.0])
            .fill(drawer_fill)
            .border_sides([1.0, 1.0, 0.0, 1.0], drawer_edge)
            .pb(12.0)
            .gap(0.0);
        for (b, _) in attached_banners {
            drawer = drawer.child(b);
        }
        composer_dock = composer_dock.child(el().w_full().px(14.0).child(drawer));
    }
    composer_dock = composer_dock.child(composer_card);

    // Fixed-height footer caption slot across ALL states (zero vertical bounce on transitions)
    // restoring idle voice shortcut discoverability ("Hold ⌥Space to talk" / "Hold Alt+Space to talk").
    let key = panel_hotkey_label(&ui.prefs.hotkey);
    let footer_hint = if dictating {
        tr_with("panel.hint_dictating", &[("enter", &enter_key_name())])
    } else if is_hearing {
        if narrow {
            tr("panel.hint_listening_narrow").to_owned()
        } else {
            tr_with("panel.hint_listening", &[("key", &key)])
        }
    } else if ui.tts_speaking {
        tr("panel.hint_esc_stop_reading").to_owned()
    } else if ui.busy && can_send {
        tr_with("panel.hint_redirect", &[("enter", &enter_key_name())])
    } else if ui.busy {
        tr("panel.hint_esc_stop").to_owned()
    } else if can_send {
        tr_with("panel.hint_send", &[("enter", &enter_key_name())])
    } else if ui.resumable.is_some() {
        tr_with("panel.hint_resume", &[("enter", &enter_key_name())])
    } else if active_error.is_some() {
        if narrow {
            tr_with("panel.hint_retry_narrow", &[("enter", &enter_key_name())])
        } else {
            tr_with("panel.hint_retry", &[("enter", &enter_key_name())])
        }
    } else {
        tr_with("panel.hint_idle_talk", &[("key", &key)])
    };

    let foot = col()
        .key("p-foot")
        .w_full()
        .px(10.0)
        .pt(4.0)
        .pb(8.0)
        .gap(5.0)
        .child(composer_dock)
        .child(
            row()
                .key("composer-context")
                .w_full()
                .h(18.0)
                .px(4.0)
                .center()
                .child(label(footer_hint, size::CAPTION, hint_ink)),
        );

    let mut s = sheet(t, "p-sheet").child(head).child(scroller).child(foot);
    if !t.dark {
        s = s.border(1.0, Rgba(0, 0, 0, 0.11).color());
    }
    col().key("panel").w(panel_w + GAP).h_full().pt(GAP).pb(GAP).pr(GAP).child(s)
}

fn empty_state(ui: &Ui, on_start: bool, dimmed: bool, narrow: bool, t: &Theme) -> El {
    let title_ink = if dimmed { t.text2 } else { t.text };
    let body_ink = if dimmed { t.text3 } else { t.text2 };
    let chip_ink = if dimmed { t.text2 } else { t.text };
    let chip_fill = if dimmed { t.glass.alpha(t.glass.a * 0.72) } else { t.glass };
    let chip_edge = if dimmed { t.glass_edge.alpha(t.glass_edge.a * 0.72) } else { t.glass_edge };
    let chip = |id: &'static str, s: &'static str| {
        el().key(format!("chip-{id}"))
            .role("button")
            .label(s)
            .h(28.0)
            .px(11.0)
            .radius(14.0)
            .center()
            .fill(chip_fill)
            .border(0.5, chip_edge)
            .hover(t.hover)
            .on_press(move |ui: &mut Ui| crate::request(&ui.shared, s, false))
            .child(label(s, size::SMALL, chip_ink))
    };
    // Stack starter chips vertically at narrow widths (<292px) so they stay strictly inside the
    // panel's 16px horizontal content margins and never crowd or overflow the edges.
    let chips = if on_start {
        let mut c = col().key("chips").pt(4.0).gap(6.0).items_center();
        if narrow {
            c = c
                .child(chip("hacker-news", tr("start.chip_hacker_news")))
                .child(chip("youtube", tr("start.chip_youtube")))
                .child(chip("flights", tr("start.chip_flights")));
        } else {
            c = c
                .child(row().gap(6.0).child(chip("hacker-news", tr("start.chip_hacker_news"))).child(chip("youtube", tr("start.chip_youtube"))))
                .child(chip("flights", tr("start.chip_flights")));
        }
        c
    } else {
        let mut c = col().key("chips").pt(4.0).gap(6.0).items_center();
        if narrow {
            c = c
                .child(chip("summarize", tr("empty.chip_summarize")))
                .child(chip("form", tr("empty.chip_form")))
                .child(chip("links", tr("empty.chip_links")));
        } else {
            c = c
                .child(row().gap(6.0).child(chip("summarize", tr("empty.chip_summarize"))).child(chip("form", tr("empty.chip_form"))))
                .child(chip("links", tr("empty.chip_links")));
        }
        c
    };
    col()
        .key("empty")
        .w_full()
        .grow(1.0)
        .items_center()
        .child(el().grow(0.95))
        .child(
            col()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(mascot::skipper("hero", ui.mood(), ui.level, 52.0))
                .child(text(tr("empty.title")).font(font(size::TITLE, 600.0)).color(title_ink))
                .child(label(tr("empty.body"), size::SMALL, body_ink).align(Align::Center).max_w(244.0).wrap())
                .child(chips),
        )
        .child(el().grow(1.05))
}

/// Groups consecutive `Role::Step` entries (plus an immediately trailing `Role::Done` or pause `Role::Note`)
/// into sleek collapsible T3 Code Work Log sections. Embeds the live working step inside the trailing rail
/// so it transitions seamlessly into a completed row.
#[allow(clippy::too_many_arguments)]
fn timeline_rows(
    entries: &[Entry],
    expanded: &HashSet<u64>,
    live_tail: Option<(&str, Option<Instant>, bool)>,
    tts_speaking: bool,
    tts_paused: bool,
    tts_text: &str,
    tts_active_range: Option<(usize, usize)>,
    docked_error_id: Option<u64>,
    copied_id: Option<u64>,
    bubble_max_w: f32,
    t: &Theme,
) -> (Vec<El>, bool) {
    let last_said_id = entries.iter().rev().find(|e| e.role == Role::Said).map(|e| e.id);
    let mut out = Vec::new();
    let mut live_embedded = false;
    let mut i = 0;
    while i < entries.len() {
        if entries[i].role == Role::Step {
            let start = i;
            while i < entries.len() && entries[i].role == Role::Step {
                i += 1;
            }
            // Fold immediately trailing Done or Pause notes cleanly inside the work group so
            // pause status lives once in the tucked banner instead of repeating mid-thread.
            if i < entries.len() && (entries[i].role == Role::Done || is_pause_note(&entries[i])) {
                i += 1;
            }
            let slice = &entries[start..i];
            let is_live_tail = live_tail.is_some() && i == entries.len();
            let is_paused_tail = !is_live_tail && slice.iter().any(is_pause_note);
            let is_completed = slice.iter().any(|e| e.role == Role::Done)
                || (!is_live_tail && !is_paused_tail && entries.get(i).is_some_and(|e| matches!(e.role, Role::Said | Role::Ask)));
            let failed_entry = if !is_live_tail && !is_paused_tail && !is_completed {
                entries.get(i).filter(|e| e.role == Role::Error)
            } else {
                None
            };
            let failed_reason = failed_entry.map(|e| e.text.as_str());
            let is_failed = failed_reason.is_some();
            // Fold the immediately following Role::Error into the failed WorkLog so its reason
            // lives permanently inside the step rail (never lost on banner dismiss, never duplicated).
            if is_failed {
                i += 1;
            }
            let is_failed_tail = is_failed && i == entries.len();
            let is_redirected = !is_live_tail
                && !is_paused_tail
                && !is_completed
                && !is_failed
                && entries.get(i).is_some_and(|e| e.role == Role::User && e.steered);
            if slice.len() == 1 && slice[0].role == Role::Step && !is_live_tail && !is_paused_tail && !is_failed {
                out.push(work_step_row(t, &slice[0], false));
            } else {
                let tail = if is_live_tail {
                    live_embedded = true;
                    live_tail
                } else {
                    None
                };
                out.push(work_group_el(
                    t,
                    slice,
                    expanded.contains(&slice[0].id),
                    tail,
                    is_completed,
                    is_paused_tail,
                    failed_reason,
                    is_failed_tail,
                    is_redirected,
                ));
            }
        } else {
            let e = &entries[i];
            let _ = docked_error_id;
            if e.role == Role::Said {
                let is_playing = tts_speaking && tts_text.trim() == e.text.trim();
                let is_last = last_said_id == Some(e.id);
                let lead = e.text.len() - e.text.trim_start().len();
                let mapped_range = if is_playing {
                    tts_active_range.map(|(s, end)| (s + lead, end + lead))
                } else {
                    None
                };
                out.push(said_entry(
                    t,
                    e,
                    is_playing,
                    is_playing && tts_paused,
                    mapped_range,
                    is_last,
                    copied_id == Some(e.id),
                ));
            } else {
                out.push(entry_with_width(t, e, bubble_max_w));
            }
            i += 1;
        }
    }
    (out, live_embedded)
}

fn work_step_row(t: &Theme, e: &Entry, nested: bool) -> El {
    // Keep uniform semantic action-type icons across all completed steps (including Role::Done inside a group);
    // completion status belongs in the group header, never replacing a site/click icon mid-list.
    let (ic, icon_color, body) = match e.role {
        Role::Done => {
            let icon = step_icon(&e.text);
            let done_ic = if std::ptr::eq(icon, &icons::ARROW) { &icons::TICK } else { icon };
            (done_ic, t.text2, format_step_text(&e.text))
        }
        Role::Note if is_pause_note(e) => {
            let amber = if t.dark { Rgba(251, 191, 36, 1.0).color() } else { Rgba(180, 83, 9, 1.0).color() };
            (&icons::PAUSE, amber, e.text.clone())
        }
        _ => (step_icon(&e.text), t.text2, format_step_text(&e.text)),
    };
    // Calm secondary hierarchy for completed targets so the live active step and final reply anchor attention.
    let target_ink = if t.dark { Rgba(255, 255, 255, 0.74).color() } else { Rgba(0, 0, 0, 0.74).color() };
    let verb_ink = if t.dark { t.text2 } else { Rgba(0, 0, 0, 0.62).color() };
    let content = if let Some((verb, target)) = split_verb_target(&body) {
        if let Some((field, value)) = target.split_once(": ")
            && !field.is_empty()
            && !value.is_empty()
        {
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .center_y()
                .child(text(format!("{verb} {field}:")).font(font(size::SMALL, 400.0)).color(verb_ink))
                .child(text(value.to_owned()).font(font(size::SMALL, 500.0)).color(target_ink).truncate().grow(1.0).min_w(0.0))
        } else {
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .center_y()
                .child(text(verb.to_owned()).font(font(size::SMALL, 400.0)).color(verb_ink))
                .child(text(target.to_owned()).font(font(size::SMALL, 450.0)).color(target_ink).truncate().grow(1.0).min_w(0.0))
        }
    } else {
        label(body, size::SMALL, t.text2).wrap().shrink()
    };
    row()
        .key(format!("m{}", e.id))
        .w_full()
        .min_h(if nested { 19.0 } else { 22.0 })
        .px(if nested { 0.0 } else { 6.0 })
        .py(if nested { 1.0 } else { 1.5 })
        .gap(7.0)
        .center_y()
        .child(glyph(ic, if nested { 12.5 } else { 13.0 }, icon_color))
        .child(content)
}

#[allow(clippy::too_many_arguments)]
fn work_group_el(
    t: &Theme,
    steps: &[Entry],
    manually_expanded: bool,
    live_tail: Option<(&str, Option<Instant>, bool)>,
    is_completed: bool,
    is_paused_tail: bool,
    failed_reason: Option<&str>,
    is_failed_tail: bool,
    is_redirected: bool,
) -> El {
    let group_id = steps[0].id;
    let is_live_tail = live_tail.is_some();
    let is_stopping = live_tail.is_some_and(|(_, _, stopping)| stopping);
    let is_failed = failed_reason.is_some();
    // While active, label the in-flight step ("Working · step 5" for 4 completed + 1 active)
    // so the header number matches the exact visible row count without an off-by-one double-take.
    let step_count = steps.iter().filter(|e| matches!(e.role, Role::Step | Role::Done)).count().max(1);
    let summary = if is_live_tail {
        tr("panel.working").to_owned()
    } else {
        tr_n("panel.steps_count.one", "panel.steps_count.other", step_count)
    };
    // Auto-peek paused AND failed tail rails so the user immediately sees which step stopped
    // or failed and keeps the exact error explanation permanently in the timeline.
    let expanded = manually_expanded || is_live_tail || is_paused_tail || is_failed_tail;
    let chev = if expanded { &icons::CHEVRON_DOWN } else { &icons::EXPAND };
    let done_green = if t.dark { Rgba(52, 211, 153, 1.0).color() } else { Rgba(15, 118, 56, 1.0).color() };
    let fail_red = if t.dark { Rgba(248, 113, 113, 0.88).color() } else { Rgba(200, 42, 42, 0.86).color() };
    let pause_amber = if t.dark { Rgba(251, 191, 36, 0.92).color() } else { Rgba(180, 83, 9, 0.92).color() };

    let aa_muted = if t.dark { t.text2 } else { Rgba(0, 0, 0, 0.68).color() };
    // Fixed-width 13px semantic status glyph slot across EVERY WorkLog state so step counts align
    // pixel-for-pixel vertically and each status icon echoes its docked lifecycle banner.
    let status_glyph = if is_live_tail {
        live_status_dot(t, is_stopping)
    } else if is_completed {
        el().size(13.0, 13.0).center().child(glyph(&icons::TICK, 13.0, done_green))
    } else if is_failed {
        el().size(13.0, 13.0).center().child(glyph(&icons::WARN, 12.5, fail_red))
    } else if is_paused_tail {
        el().size(13.0, 13.0).center().child(glyph(&icons::PAUSE, 11.0, pause_amber))
    } else if is_redirected {
        el().size(13.0, 13.0).center().child(glyph(&icons::REDIRECT, 11.5, aa_muted))
    } else {
        el().size(13.0, 13.0).center().child(glyph(&icons::TICK, 12.5, aa_muted))
    };
    let count_badge = row()
        .gap(5.0)
        .center_y()
        .child(status_glyph)
        .child(text(summary.clone()).font(font(size::SMALL, 500.0)).color(if is_live_tail { t.text } else { aa_muted }));

    let chev_ink = if t.dark { Rgba(235, 235, 245, 0.72).color() } else { Rgba(0, 0, 0, 0.72).color() };
    // Align disclosure chevron flush with the 16px left margin of assistant prose (single clean column).
    let mut header = row()
        .key(format!("wg-{group_id}"))
        .role("button")
        .label(summary)
        .w_full()
        .min_h(26.0)
        .ml(-6.0)
        .px(6.0)
        .py(3.0)
        .radius(7.0)
        .gap(5.5)
        .center_y()
        .hover(t.hover)
        .press(t.press)
        .on_press(move |ui: &mut Ui| ui.toggle_work_group(group_id))
        .child(glyph(chev, 11.5, chev_ink))
        .child(count_badge);

    // Concise header summary: when a failed run is expanded, omit redundant "· Failed" (the red ×
    // icon + calm failure explanation row inside the rail already tell the story without shouting
    // error three times). When manually collapsed, promote the concise reason into the header.
    let fill_count = steps.iter().filter(|e| e.role == Role::Step && is_fill_step(&e.text)).count();
    let preview = if is_live_tail {
        Some(tr_with("panel.working_step", &[("n", &(step_count + 1))]))
    } else if let Some(reason) = failed_reason {
        if expanded {
            None
        } else {
            let trimmed = reason.trim().trim_end_matches('.');
            Some(if trimmed.is_empty() { tr("panel.work_failed").to_owned() } else { trimmed.to_owned() })
        }
    } else if expanded && !is_paused_tail {
        (fill_count >= 2).then(|| tr_n("panel.filled_fields.one", "panel.filled_fields.other", fill_count))
    } else {
        work_group_summary(steps)
    };
    if let Some(preview) = preview {
        header = header
            .child(text("·").font(font(size::SMALL, 400.0)).color(t.text3))
            .child(label(preview, size::CAPTION, aa_muted).truncate().grow(1.0).min_w(0.0));
    }

    let rail_border = if t.dark { Rgba(255, 255, 255, 0.13).color() } else { Rgba(0, 0, 0, 0.12).color() };
    let mut group = col().key(format!("wgc-{group_id}")).w_full().gap(2.0).child(header);
    if expanded {
        let mut rail = col()
            .key(format!("wgr-{group_id}"))
            .w_full()
            .pl(10.0)
            .py(2.0)
            .gap(2.0)
            .border_sides([0.0, 0.0, 0.0, 1.0], rail_border);
        // Visible step slice (exclude trailing folded pause note so only concrete actions show in the rail).
        let visible_steps: Vec<&Entry> = steps.iter().filter(|e| !is_pause_note(e)).collect();
        let (peek_steps, hidden_count): (Vec<&Entry>, usize) = if manually_expanded {
            (visible_steps.clone(), 0)
        } else if (is_paused_tail && visible_steps.len() > 2) || (is_failed_tail && visible_steps.len() > 3) {
            let cap = if is_paused_tail { 2 } else { 3 };
            // Pick the last meaningful non-scroll steps so paused/failed previews never waste a slot on "Scrolled down".
            let mut meaningful: Vec<&Entry> = visible_steps.iter().copied().filter(|e| !is_scroll_step(&e.text)).collect();
            let chosen = if meaningful.len() >= cap {
                meaningful.split_off(meaningful.len() - cap)
            } else {
                visible_steps[visible_steps.len() - cap..].to_vec()
            };
            let hidden = visible_steps.len().saturating_sub(chosen.len());
            (chosen, hidden)
        } else if is_live_tail && visible_steps.len() > 5 {
            let hidden = visible_steps.len() - 5;
            (visible_steps[hidden..].to_vec(), hidden)
        } else {
            (visible_steps.clone(), 0)
        };
        if hidden_count > 0 {
            let earlier = tr_n("panel.steps_earlier.one", "panel.steps_earlier.other", hidden_count);
            // Flush negative-margin hover row whose 12.5px chevron slot aligns 0.0px with the
            // step icons directly underneath (no horizontal jog).
            rail = rail.child(
                row()
                    .key(format!("wge-{group_id}"))
                    .role("button")
                    .label(earlier.clone())
                    .h(22.0)
                    .ml(-6.0)
                    .px(6.0)
                    .radius(6.0)
                    .gap(7.0)
                    .center_y()
                    .hover(t.hover)
                    .press(t.press)
                    .on_press(move |ui: &mut Ui| ui.toggle_work_group(group_id))
                    .child(el().w(12.5).center().child(glyph(&icons::EXPAND, 10.5, aa_muted)))
                    .child(text(earlier).font(font(size::CAPTION, 500.0)).color(aa_muted)),
            );
        }
        for step in peek_steps {
            rail = rail.child(work_step_row(t, step, true));
        }
        if let Some(reason) = failed_reason.filter(|r| !r.trim().is_empty()) {
            // Subtle top hairline + calm primary prose separates the permanent failure explanation
            // from the completed steps above so only the docked crimson banner carries high-chroma urgency.
            rail = rail.child(
                row()
                    .key(format!("wgf-{group_id}"))
                    .w_full()
                    .min_h(21.0)
                    .mt(3.0)
                    .pt(4.5)
                    .pb(1.0)
                    .border_sides([0.5, 0.0, 0.0, 0.0], t.sep)
                    .gap(7.0)
                    .items_start()
                    .child(el().pt(2.0).child(glyph(&icons::WARN, 12.0, fail_red)))
                    .child(text(reason.to_owned()).font(font(size::SMALL, 400.0)).color(t.text).wrap().grow(1.0).min_w(0.0)),
            );
        }
        if let Some((live_status, started, stopping)) = live_tail {
            rail = rail.child(live_activity_row(live_status, started, stopping, true, t));
        }
        group = group.child(el().w_full().pl(5.0).pb(4.0).child(rail));
    }
    group
}

fn said_entry(
    t: &Theme,
    e: &Entry,
    is_playing: bool,
    is_paused: bool,
    active_range: Option<(usize, usize)>,
    is_last: bool,
    is_copied: bool,
) -> El {
    let key = format!("m{}", e.id);
    // Clean three-state WCAG AA read-aloud spotlight with ZERO font-weight reflow and ZERO
    // hyperlink-like underlines:
    // - already-read prefix (`0..start`): stepped-back muted ink (~48% dark / ~62% light >= 4.5:1 AA)
    // - active sentence (`start..end`): 100% crisp primary ink (400 weight, zero reflow) on a
    //   soft translucent accent wash while speaking, calming to neutral slate when paused
    // - upcoming unread suffix (`end..len`): calm ~80% dark / ~84% light ink
    let prose = if is_playing {
        let hl_bg = if is_paused {
            if t.dark { Rgba(148, 163, 184, 0.12).color() } else { Rgba(100, 116, 139, 0.10).color() }
        } else if t.dark {
            Rgba(96, 165, 250, 0.13).color()
        } else {
            Rgba(37, 99, 235, 0.11).color()
        };
        let read_ink = if t.dark { Rgba(255, 255, 255, 0.58).color() } else { Rgba(0, 0, 0, 0.62).color() };
        let upcoming_ink = if t.dark { Rgba(255, 255, 255, 0.84).color() } else { Rgba(0, 0, 0, 0.84).color() };
        let valid_range = active_range
            .filter(|&(s, end)| s < end && end <= e.text.len() && e.text.is_char_boundary(s) && e.text.is_char_boundary(end))
            .or_else(|| crate::split_sentence_ranges(&e.text).into_iter().next());
        if let Some((start, end)) = valid_range {
            let mut spans = Vec::with_capacity(3);
            if start > 0 {
                spans.push(Span::new(0, start).color(read_ink));
            }
            spans.push(Span::new(start, end).color(t.text).bg(hl_bg, 0.5));
            if end < e.text.len() {
                spans.push(Span::new(end, e.text.len()).color(upcoming_ink));
            }
            rich(e.text.clone(), spans)
                .font(font(size::BODY, 400.0).lh(20.0))
                .color(upcoming_ink)
                .wrap()
                .w_full()
        } else {
            text(e.text.clone()).font(font(size::BODY, 400.0).lh(20.0)).color(t.text).wrap().w_full()
        }
    } else {
        text(e.text.clone()).font(font(size::BODY, 400.0).lh(20.0)).color(t.text).wrap().w_full()
    };
    let mut block = col().key(key).w_full().gap(6.0).child(prose);

    // Keep Copy pinned in the first slot so starting/stopping Read aloud NEVER shifts Copy horizontally.
    if is_last || is_playing {
        let action_ink = if t.dark { t.text2 } else { Rgba(0, 0, 0, 0.56).color() };
        let copy_text = e.text.clone();
        let entry_id = e.id;
        let copy_label = if is_copied { tr("panel.copied") } else { tr("panel.copy") };
        let copy_icon = if is_copied { &icons::TICK } else { &icons::COPY };
        let copy_btn = row()
            .key(format!("m{}-copy", e.id))
            .role("button")
            .label(copy_label)
            .h(22.0)
            .px(6.0)
            .radius(6.0)
            .gap(4.5)
            .center_y()
            .hover(t.hover)
            .on_press_tx(move |ui: &mut Ui, tx| ui.copy_entry_text(entry_id, copy_text.clone(), tx))
            .child(glyph(copy_icon, 13.0, action_ink))
            .child(text(copy_label).font(font(size::CAPTION, 500.0)).color(action_ink));

        let mut meta = row().key(format!("m{}-meta", e.id)).ml(-6.0).gap(4.0).center_y().child(copy_btn);
        if is_playing {
            // Subtle non-competing ownership indicator linking this reply to the tucked ReadAloudBar
            // using lifted AA foreground blue in dark mode and rich royal blue in light mode.
            let state_label = if is_paused { tr("panel.reading_paused") } else { tr("panel.reading_short") };
            let active_blue = if t.dark { Rgba(125, 185, 255, 1.0).color() } else { Rgba(29, 78, 216, 1.0).color() };
            let state_ink = if is_paused { action_ink } else { active_blue };
            meta = meta.child(
                row()
                    .key(format!("m{}-playing", e.id))
                    .role("button")
                    .label(if is_paused { tr("panel.resume_speaking") } else { tr("panel.pause_speaking") })
                    .h(22.0)
                    .px(6.0)
                    .radius(6.0)
                    .gap(4.5)
                    .center_y()
                    .hover(t.hover)
                    .on_press(|ui: &mut Ui| ui.toggle_pause_speaking())
                    .child(glyph(&icons::SPEAKER, 13.0, state_ink))
                    .child(text(state_label).font(font(size::CAPTION, 500.0)).color(state_ink)),
            );
        } else {
            let speak_text = e.text.clone();
            let listen_label = tr("panel.read_aloud");
            meta = meta.child(
                row()
                    .key(format!("m{}-speak", e.id))
                    .role("button")
                    .label(listen_label)
                    .h(22.0)
                    .px(6.0)
                    .radius(6.0)
                    .gap(4.5)
                    .center_y()
                    .hover(t.hover)
                    .on_press(move |ui: &mut Ui| ui.read_aloud(speak_text.clone()))
                    .child(glyph(&icons::SPEAKER, 13.0, action_ink))
                    .child(text(listen_label).font(font(size::CAPTION, 500.0)).color(action_ink)),
            );
        }
        block = block.child(meta);
    }
    block
}

pub fn entry(t: &Theme, e: &Entry) -> El {
    entry_with_width(t, e, 256.0)
}

fn entry_with_width(t: &Theme, e: &Entry, bubble_max_w: f32) -> El {
    let key = format!("m{}", e.id);
    match e.role {
        Role::User => {
            let bubble_fill = if t.dark { t.bubble } else { Rgba(224, 227, 234, 1.0).color() };
            let bubble_edge = if t.dark { t.glass_edge } else { Rgba(0, 0, 0, 0.10).color() };
            // Render voice-origin mic inline at byte 0 so wrapped lines 2+ flow cleanly to the
            // bubble's left padding with zero wasted vertical gutter.
            let mut body = text(e.text.clone()).font(font(size::BODY, 400.0).lh(19.0)).color(t.text).wrap();
            if e.voice && !e.text.is_empty() {
                let mic_ink = if t.dark { t.text2 } else { Rgba(0, 0, 0, 0.62).color() };
                body = body.inline_icon(0, InlineIcon::glyph(&icons::MIC).size(12.0).gap(5.0).color(mic_ink));
            }
            let mut bubble = col()
                .key(key)
                .self_end()
                .max_w(bubble_max_w)
                .px(12.0)
                .py(8.0)
                .corners([16.0, 16.0, 4.0, 16.0])
                .fill(bubble_fill)
                .border(if t.dark { 0.5 } else { 0.75 }, bubble_edge)
                .gap(3.0);
            if e.steered {
                bubble = bubble.child(
                    row()
                        .gap(4.0)
                        .center_y()
                        .child(glyph(&icons::REDIRECT, 10.5, t.text2))
                        .child(text(tr("panel.redirected")).font(font(10.5, 500.0)).color(t.text2)),
                );
            }
            bubble.child(body)
        }
        Role::Said => text(e.text.clone()).font(font(size::BODY, 400.0).lh(19.5)).color(t.text).key(key).wrap().w_full().px(4.0),
        Role::Error => {
            // Historical or dismissed failure stays in the transcript as a compact inline error
            // row (active failures dock in the tucked crimson ComposerBanner above the composer).
            let err_red = if t.dark { Rgba(248, 113, 113, 0.90).color() } else { Rgba(200, 42, 42, 0.90).color() };
            row()
                .key(key)
                .w_full()
                .px(10.0)
                .py(7.0)
                .radius(9.0)
                .fill(err_red.alpha(if t.dark { 0.07 } else { 0.055 }))
                .border(0.75, err_red.alpha(0.24))
                .gap(7.0)
                .center_y()
                .child(glyph(&icons::WARN, 12.5, err_red))
                .child(text(e.text.clone()).font(font(size::SMALL, 400.0).lh(18.0)).color(t.text).wrap().grow(1.0).min_w(0.0))
        }
        Role::Ask => col()
            .key(key)
            .w_full()
            .px(12.0)
            .py(9.0)
            .radius(12.0)
            .fill(t.yellow.alpha(0.11))
            .border(0.5, t.yellow.alpha(0.36))
            .gap(3.0)
            .child(text(e.text.clone()).font(font(size::BODY, 400.0).lh(19.0)).color(t.text).wrap())
            .child(label(tr("entry.waiting"), size::CAPTION, t.text2)),
        Role::Step => work_step_row(t, e, false),
        Role::Done => {
            let green = if t.dark { Rgba(52, 211, 153, 1.0).color() } else { Rgba(21, 128, 61, 1.0).color() };
            row()
                .key(key)
                .w_full()
                .min_h(22.0)
                .px(6.0)
                .py(1.5)
                .gap(7.0)
                .center_y()
                .child(glyph(&icons::CHECK, 13.5, green))
                .child(label(e.text.clone(), size::SMALL, t.text2).wrap().shrink())
        }
        Role::Note => {
            if is_pause_note(e) {
                // Quiet inline secondary prose so the pause reason survives at 260px without adding a
                // third amber box competing with the tucked Paused banner above the composer.
                let note_ink = if t.dark { t.text2 } else { Rgba(0, 0, 0, 0.64).color() };
                el().key(key)
                    .w_full()
                    .px(4.0)
                    .child(text(e.text.clone()).font(font(size::SMALL, 400.0).lh(18.5)).color(note_ink).wrap().w_full())
            } else {
                row()
                    .key(key)
                    .w_full()
                    .min_h(20.0)
                    .px(6.0)
                    .py(1.5)
                    .gap(7.0)
                    .center_y()
                    .child(el().size(5.0, 5.0).radius(2.5).fill(t.text3))
                    .child(label(e.text.clone(), size::CAPTION, t.text2).wrap().shrink())
            }
        }
    }
}

// ── Address suggestions (an overlay panel over the page) ─────────────────────

/// The suggestions panel's own state: it is a separate surface above the page, so it gets the
/// rows from the main window and sends clicks back through `app`.
pub struct Suggest {
    app: AppHandle<Ui>,
    pub query: String,
    pub rows: Vec<Suggestion>,
    pub sel: usize,
    pub dark: Option<bool>,
    pub accent: String,
}

impl Suggest {
    pub fn new(app: AppHandle<Ui>) -> Self {
        Suggest { app, query: String::new(), rows: Vec::new(), sel: 0, dark: None, accent: String::new() }
    }
}

pub fn suggest_overlay() -> ConfiguredOverlay<Suggest> {
    let spec = OverlaySpec { name: tr("suggest.name"), size: (600.0, 300.0), edge: ScreenEdge::Top, margin: 0.0, align: Align::Center, inset: 0.0, interactive: true, view: suggest_view };
    spec.options(OverlayOptions { input: rune::OverlayInput::Regions, ..Default::default() })
}

fn suggest_view(s: &Suggest, cx: &mut Cx<Suggest>) -> El {
    let t = Theme::new(s.dark.unwrap_or(cx.system_dark()), &s.accent, cx.accent());
    let looks_like_url = (s.query.contains('.') && !s.query.contains(' ')) || s.query.contains("://");
    let row_el = |i: usize, ic: &'static Icon, title: String, sub: String, target: String| {
        let sel = i == s.sel;
        let (fg, sub_c) = if sel { (t.on_accent, t.on_accent.alpha(0.75)) } else { (t.text, t.text2) };
        row()
            .key(format!("sg{i}"))
            .role("option")
            .label(title.clone())
            .h(36.0)
            .w_full()
            .radius(9.0)
            .center_y()
            .gap(10.0)
            .px(10.0)
            .fill(if sel { t.accent } else { Color::TRANSPARENT })
            .hover(if sel { t.accent } else { t.hover })
            .hit()
            .on_press(move |s: &mut Suggest| {
                let target = target.clone();
                s.app.update(move |ui, tx| ui.go(target, tx));
            })
            .child(el().w(18.0).center().child(glyph(ic, 15.0, sub_c)))
            .child(text(title).font(font(13.0, 400.0)).color(fg).truncate().max_w(300.0))
            .child(text(sub).font(font(12.0, 400.0)).color(sub_c).truncate().grow(1.0))
    };
    let mut list = col()
        .key("suggest")
        .w_full()
        .padding(6.0)
        .radius(14.0)
        .fill(t.popover)
        .border(0.5, t.glass_edge)
        .shadow(12.0, 40.0, t.shadow.alpha(if t.dark { 0.55 } else { 0.18 }))
        .hit()
        .child(row_el(
            0,
            if looks_like_url { &icons::GLOBE } else { &icons::SEARCH },
            s.query.clone(),
            if looks_like_url { tr("suggest.go_site").into() } else { tr("suggest.search").into() },
            s.query.clone(),
        ));
    if !s.rows.is_empty() {
        list = list.child(el().key("sg-sep").h(0.5).mx(8.0).my(4.0).fill(t.sep));
    }
    for (i, r) in s.rows.iter().enumerate() {
        let title = if r.title.is_empty() { host_of(&r.url) } else { r.title.clone() };
        let bare = r.url.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.").to_owned();
        list = list.child(row_el(i + 1, if r.favorite { &icons::STAR } else { &icons::CLOCK }, title, bare, r.url.clone()));
    }
    col().key("suggest-root").w_full().h_full().px(12.0).pt(6.0).child(list)
}

// ── Headless scenes (design review: `voice-browser --rune --snap out.png --scene NAME`) ──

fn demo_load(ui: &mut Ui, p: f64) {
    demo_tabs(ui);
    if let Some(t) = ui.tabs.get_mut(ui.active) {
        t.line.start(Some((true, 0.0)));
        t.line.tick(0.0, Some((p < 1.0, p)));
    }
}

pub const SCENES: &[(&str, fn(&mut Ui))] = &[
    ("tabs", demo_tabs),
    // A file on its way: the Downloads button fills with the accent.
    ("downloading", |ui| {
        demo_tabs(ui);
        ui.shared.downloads.lock().unwrap().start("https://example.com/talk.mp4", "/tmp/talk.mp4");
    }),
    // The load line part way, and full (it fades from there).
    ("loading", |ui| demo_load(ui, 0.62)),
    ("loaded", |ui| demo_load(ui, 1.0)),
    ("side-panel", |ui| {
        demo_tabs(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
        ui.prefs.panel = true;
        demo_log(ui);
    }),
    ("rail", |ui| {
        demo_tabs(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = false;
        ui.prefs.panel = false;
    }),
    ("rail-panel", |ui| {
        demo_tabs(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = false;
        ui.prefs.panel = true;
        demo_log(ui);
    }),
    ("sidebar", |ui| {
        demo_tabs(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
    }),
    ("sidebar-resized", |ui| {
        demo_tabs(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
        ui.prefs.sidebar_width = 380.0;
    }),
    ("panel-resized", |ui| {
        demo_tabs(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
        ui.prefs.panel = true;
        ui.prefs.panel_width = 440.0;
        demo_log(ui);
    }),
    ("panel-working", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.agent_provider = "antigravity".into();
        ui.prefs.model = "gemini-4-hydrogen-low".into();
        ui.add_log(Role::User, "Find a sample form on logiforms.com and fill it out to show your capabilities.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Clicked \"Sample Forms\"".into(), false);
        ui.add_log(Role::Step, "Scrolled down".into(), false);
        ui.add_log(Role::Step, "Clicked \"VIEW FORM\"".into(), false);
        ui.busy = true;
        ui.acting = false;
        ui.working_started = Some(Instant::now() - Duration::from_secs(14));
        ui.live_status = "Scanning Financial Services Application…".into();
    }),
    ("panel-working-steer", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.agent_provider = "antigravity".into();
        ui.prefs.model = "gemini-4-hydrogen-low".into();
        ui.add_log(Role::User, "Find a sample form on logiforms.com and fill it out.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Opened Sample Forms".into(), false);
        ui.add_steered_log("Skip Financial Services — open the Accounting form".into(), false);
        ui.add_log(Role::Step, "Clicked \"Accounting Month-End Form\"".into(), false);
        ui.busy = true;
        ui.working_started = Some(Instant::now() - Duration::from_secs(8));
        ui.live_status = "Scanning Accounting Month-End Form…".into();
        ui.composer = TextEdit::new("Use Jane Doe for the contact fields");
        ui.composer_focus = true;
    }),
    ("panel-listening", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.vad_speaking = true;
        ui.level = 0.032;
        ui.heard = "Open the Accounting Month-End form".into();
    }),
    ("panel-dictating", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.dictation = Dictation::Recording;
        ui.level = 0.032;
        ui.composer = TextEdit::new("Open the Accounting form and");
        ui.composer_focus = true;
    }),
    ("panel-transcribing", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.dictation = Dictation::Transcribing;
    }),
    ("panel-error", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.add_log(Role::User, "Open the Accounting Month-End Form and fill in the contact fields.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Clicked \"Sample Forms\"".into(), false);
        ui.add_log(Role::Step, "Clicked \"Accounting Month-End Form\"".into(), false);
        ui.add_log(Role::Error, "The form page timed out before loading.".into(), false);
    }),
    ("panel-light-error", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.theme = "light".into();
        ui.prefs.panel = true;
        ui.add_log(Role::User, "Open the Accounting Month-End Form and fill in the contact fields.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Clicked \"Sample Forms\"".into(), false);
        ui.add_log(Role::Step, "Clicked \"Accounting Month-End Form\"".into(), false);
        ui.add_log(Role::Error, "The form page timed out before loading.".into(), false);
    }),
    ("panel-light-paused", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.theme = "light".into();
        ui.prefs.panel = true;
        demo_paused_log(ui);
        ui.add_log(Role::Note, "Paused after 25 steps — filled 12 fields so far.".into(), false);
        ui.resumable = Some(ResumableRun {
            command: "Find a sample form on logiforms.com and fill it out.".into(),
            steps_done: 25,
            reason: agent::PauseReason::StepLimit(25),
        });
    }),
    ("panel-light-working", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.theme = "light".into();
        ui.prefs.panel = true;
        ui.add_log(Role::User, "Find a sample form on logiforms.com and fill it out to show your capabilities.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Clicked \"Sample Forms\"".into(), false);
        ui.add_log(Role::Step, "Scrolled down".into(), false);
        ui.add_log(Role::Step, "Clicked \"VIEW FORM\"".into(), false);
        ui.busy = true;
        ui.acting = false;
        ui.working_started = Some(Instant::now() - Duration::from_secs(14));
        ui.live_status = "Scanning Financial Services Application…".into();
    }),
    ("panel-light-steer", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.theme = "light".into();
        ui.prefs.panel = true;
        ui.add_log(Role::User, "Find a sample form on logiforms.com and fill it out.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Opened Sample Forms".into(), false);
        ui.add_steered_log("Skip Financial Services — open the Accounting form".into(), false);
        ui.add_log(Role::Step, "Clicked \"Accounting Month-End Form\"".into(), false);
        ui.busy = true;
        ui.working_started = Some(Instant::now() - Duration::from_secs(8));
        ui.live_status = "Scanning Accounting Month-End Form…".into();
        ui.composer = TextEdit::new("Use Jane Doe for the contact fields");
        ui.composer_focus = true;
    }),
    ("panel-speaking-paused", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        demo_multistep_log(ui);
        let reply = "I reached the Logiforms sample forms page. It lists Financial Services Application, Automatic Geo-Location Detection, Global Client Solutions, and Accounting Month-End Form. Which one should I fill out?";
        ui.add_log(Role::Said, reply.into(), false);
        ui.tts_speaking = true;
        ui.tts_paused = true;
        ui.tts_speed_pct = 125;
        ui.tts_text = reply.into();
        ui.tts_active_range = crate::split_sentence_ranges(reply).get(1).copied();
    }),
    ("panel-narrow-error", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MIN;
        ui.add_log(Role::User, "Open the Accounting Month-End Form and fill in the contact fields.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Clicked \"Sample Forms\"".into(), false);
        ui.add_log(Role::Step, "Clicked \"Accounting Month-End Form\"".into(), false);
        ui.add_log(Role::Error, "The form page timed out before loading.".into(), false);
    }),
    ("panel-narrow-listening", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MIN;
        ui.vad_speaking = true;
        ui.level = 0.032;
        ui.heard = "Open the Accounting form".into();
    }),
    ("panel-narrow-steer", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MIN;
        ui.add_log(Role::User, "Find a sample form on logiforms.com and fill it out.".into(), true);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        ui.add_log(Role::Step, "Opened Sample Forms".into(), false);
        ui.add_steered_log("Skip Financial Services — open the Accounting form".into(), false);
        ui.add_log(Role::Step, "Clicked \"Accounting Month-End Form\"".into(), false);
        ui.busy = true;
        ui.working_started = Some(Instant::now() - Duration::from_secs(8));
        ui.live_status = "Scanning Accounting Month-End Form…".into();
        ui.composer = TextEdit::new("Use Jane Doe for the contact fields");
        ui.composer_focus = true;
    }),
    ("panel-paused", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        demo_paused_log(ui);
        ui.add_log(Role::Note, "Paused after 25 steps — filled 12 fields so far.".into(), false);
        ui.resumable = Some(ResumableRun {
            command: "Find a sample form on logiforms.com and fill it out.".into(),
            steps_done: 25,
            reason: agent::PauseReason::StepLimit(25),
        });
    }),
    ("panel-speaking", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.agent_provider = "antigravity".into();
        ui.prefs.model = "gemini-4-hydrogen-low".into();
        demo_multistep_log(ui);
        let reply = "I reached the Logiforms sample forms page. It lists Financial Services Application, Automatic Geo-Location Detection, Global Client Solutions, and Accounting Month-End Form. Which one should I fill out?";
        ui.add_log(Role::Said, reply.into(), false);
        ui.tts_speaking = true;
        ui.tts_speed_pct = 125;
        ui.tts_text = reply.into();
        ui.tts_active_range = crate::split_sentence_ranges(reply).get(1).copied();
    }),
    ("panel-multistep-expanded", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.agent_provider = "antigravity".into();
        ui.prefs.model = "gemini-4-hydrogen-low".into();
        demo_multistep_log(ui);
        if let Some(first_step) = ui.log.iter().find(|e| e.role == Role::Step) {
            ui.expanded_groups.insert(first_step.id);
        }
        ui.add_log(Role::Done, "Ready to review form".into(), false);
        ui.add_log(Role::Said, "I opened the Financial Services Application form and filled in your sample contact details. Ready to review before submitting.".into(), false);
    }),
    ("panel-light", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.theme = "light".into();
        ui.prefs.panel = true;
        demo_multistep_log(ui);
        let reply = "I reached the Logiforms sample forms page. Which demo form would you like me to open and fill out?";
        ui.add_log(Role::Said, reply.into(), false);
    }),
    ("panel-light-speaking", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.theme = "light".into();
        ui.prefs.panel = true;
        demo_multistep_log(ui);
        let reply = "I reached the Logiforms sample forms page. Which demo form would you like me to open and fill out?";
        ui.add_log(Role::Said, reply.into(), false);
        ui.tts_speaking = true;
        ui.tts_text = reply.into();
        ui.tts_active_range = crate::split_sentence_ranges(reply).get(1).copied();
    }),
    ("panel-empty-page", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
    }),
    ("panel-narrow", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MIN;
        demo_multistep_log(ui);
        let reply = "I reached the Logiforms sample forms page. Which demo form would you like me to open and fill out?";
        ui.add_log(Role::Said, reply.into(), false);
    }),
    ("panel-narrow-paused", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MIN;
        demo_paused_log(ui);
        ui.add_log(Role::Note, "Paused after 25 steps — filled 12 fields so far.".into(), false);
        ui.resumable = Some(ResumableRun {
            command: "Find a sample form on logiforms.com and fill it out.".into(),
            steps_done: 25,
            reason: agent::PauseReason::StepLimit(25),
        });
    }),
    ("panel-narrow-speaking", |ui| {
        demo_logiforms_tab(ui);
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MIN;
        demo_multistep_log(ui);
        let reply = "I reached the Logiforms sample forms page. Which demo form would you like me to open and fill out?";
        ui.add_log(Role::Said, reply.into(), false);
        ui.tts_speaking = true;
        ui.tts_speed_pct = 125;
        ui.tts_text = reply.into();
        ui.tts_active_range = crate::split_sentence_ranges(reply).first().copied();
    }),
    ("top-sidebar", |ui| {
        demo_tabs(ui);
        ui.prefs.sidebar = true;
    }),
    ("hud-listening", |ui| {
        demo_tabs(ui);
        ui.hud = Hud::Listening;
        ui.vad_speaking = true;
        ui.level = 0.03;
    }),
    ("hud-answer", |ui| {
        demo_tabs(ui);
        ui.hud = Hud::Answer { kind: Kind::Said, text: "This is the Wikipedia article about Lisbon, the capital and largest city of Portugal.".into(), until: None, persona: None };
    }),
    ("panel-empty", |ui| ui.prefs.panel = true),
    ("hud-working", |ui| {
        demo_tabs(ui);
        ui.hud = Hud::Working("open the second story".into());
        ui.busy = true;
        ui.acting = true;
    }),
    // Skipper in each mood, big in the empty assistant panel and small in its header.
    ("skipper-idle", |ui| ui.prefs.panel = true),
    ("skipper-listening", |ui| {
        ui.prefs.panel = true;
        ui.vad_speaking = true;
        ui.level = 0.025;
    }),
    ("skipper-thinking", |ui| {
        ui.prefs.panel = true;
        ui.busy = true;
    }),
    ("skipper-acting", |ui| {
        ui.prefs.panel = true;
        ui.busy = true;
        ui.acting = true;
    }),
    ("skipper-done", |ui| {
        ui.prefs.panel = true;
        ui.flash = Some((Mood::Done, f64::MAX));
    }),
    ("skipper-error", |ui| {
        ui.prefs.panel = true;
        ui.flash = Some((Mood::Error, f64::MAX));
    }),
    // Past conversations in the panel: the list, and one opened to read.
    ("panel-history", |ui| {
        crate::history::demo(ui);
        ui.show_history(true);
    }),
    ("panel-reading", |ui| {
        let id = crate::history::demo(ui);
        ui.show_history(true);
        ui.history.reading = Some(id);
    }),
    // Two personas: top strip (active persona's tabs only), sidebar sections, rail icons, and HUD fill.
    ("personas", demo_personas),
    ("personas-personal", |ui| {
        demo_personas(ui);
        ui.active = 0;
    }),
    ("personas-sidebar", |ui| {
        demo_personas(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
    }),
    ("personas-rail", |ui| {
        demo_personas(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = false;
    }),
    ("personas-hud-fill", |ui| {
        demo_personas(ui);
        let work = ui.prefs.personas[1].id.clone();
        ui.hud = Hud::Answer { kind: Kind::Done, text: "Filled ana@acme.com · Work · Hail Keychain".into(), until: None, persona: Some(work) };
    }),
    // Pinned tabs per persona: top icon tabs and sidebar icon rows.
    ("pins", demo_pins),
    ("pins-sidebar", |ui| {
        demo_pins(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
    }),
    // Open and closed tab groups in the side, rail and top layouts.
    ("groups-side", |ui| {
        demo_groups(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
    }),
    ("groups-rail", |ui| {
        demo_groups(ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = false;
    }),
    ("groups-top", |ui| {
        demo_groups(ui);
        ui.prefs.layout = "top".into();
        ui.prefs.sidebar = false;
    }),
    // Save-password banner under the toolbar in the tab's persona color (new login & update).
    ("save-banner", |ui| {
        demo_personas(ui);
        let work = ui.active_persona();
        if let Some(t) = ui.tabs.get_mut(ui.active) {
            t.url = "https://github.com/".into();
            t.title = "GitHub".into();
            t.save_offer = Some(save_login::SaveOffer::new(
                "https://github.com".into(),
                "https://github.com".into(),
                "ana@acme.com".into(),
                "demo-only".into(),
                work,
                vault::KEYCHAIN_ID.into(),
                false,
                None,
            ));
        }
    }),
    ("save-banner-update", |ui| {
        demo_personas(ui);
        let work = ui.active_persona();
        if let Some(t) = ui.tabs.get_mut(ui.active) {
            t.url = "https://github.com/".into();
            t.title = "GitHub".into();
            t.save_offer = Some(save_login::SaveOffer::new(
                "https://github.com".into(),
                "https://github.com".into(),
                "ana@acme.com".into(),
                "demo-only".into(),
                work,
                vault::KEYCHAIN_ID.into(),
                true,
                None,
            ));
        }
    }),
];

pub fn demo_tabs(ui: &mut Ui) {
    let p = ui.prefs.first_persona().id.clone();
    ui.tabs = vec![
        Tab { id: 1, persona: p.clone(), url: "https://en.wikipedia.org/wiki/Lisbon".into(), title: "Lisbon - Wikipedia".into(), zoom: 1.0, ..Tab::default() },
        Tab { id: 2, persona: p.clone(), url: "https://news.ycombinator.com/".into(), title: "Hacker News".into(), zoom: 1.0, ..Tab::default() },
        Tab { id: 3, persona: p, url: "https://github.com/".into(), title: "GitHub".into(), zoom: 1.0, ..Tab::default() },
    ];
    ui.active = 0;
}

/// Two personas, Personal and Work, with tabs in each and a Work tab in front.
pub fn demo_personas(ui: &mut Ui) {
    demo_tabs(ui);
    let work = Persona { id: "6f1d2a3b4c5d4e6f8a9b0c1d2e3f4a5b".into(), name: "Work".into(), color: "orange".into(), icon: "briefcase".into(), ..Persona::personal() };
    ui.prefs.personas.push(work.clone());
    ui.tabs.push(Tab { id: 4, persona: work.id.clone(), url: "https://mail.google.com/mail/u/0/".into(), title: "Inbox – Gmail".into(), zoom: 1.0, ..Tab::default() });
    ui.tabs.push(Tab { id: 5, persona: work.id, url: "https://acme.atlassian.net/".into(), title: "Acme – Jira".into(), zoom: 1.0, ..Tab::default() });
    ui.active = 3;
}

/// Two personas, Personal and Work, with pins and open tabs in each.
pub fn demo_pins(ui: &mut Ui) {
    let personal = ui.prefs.first_persona().id.clone();
    let work = Persona { id: "6f1d2a3b4c5d4e6f8a9b0c1d2e3f4a5b".into(), name: "Work".into(), color: "orange".into(), icon: "briefcase".into(), ..Persona::personal() };
    ui.prefs.personas.push(work.clone());
    let pin = |id: u64, persona: &str, url: &str, title: &str| Tab {
        id,
        persona: persona.into(),
        url: url.into(),
        home_url: url.into(),
        title: title.into(),
        pinned: true,
        zoom: 1.0,
        ..Tab::default()
    };
    let tab = |id: u64, persona: &str, url: &str, title: &str| Tab {
        id,
        persona: persona.into(),
        url: url.into(),
        title: title.into(),
        zoom: 1.0,
        ..Tab::default()
    };
    ui.tabs = vec![
        pin(1, &personal, "https://github.com/", "GitHub"),
        pin(2, &personal, "https://youtube.com/", "YouTube"),
        tab(3, &personal, "https://news.ycombinator.com/", "Hacker News"),
        pin(4, &work.id, "https://mail.google.com/", "Mail"),
        pin(5, &work.id, "https://calendar.google.com/", "Calendar"),
        pin(6, &work.id, "https://slack.com/", "Slack"),
        pin(7, &work.id, "https://acme.atlassian.net/", "Jira"),
        tab(8, &work.id, "https://docs.google.com/spreadsheets/", "Budget – Sheets"),
    ];
    ui.active = 7;
    ui.next_id = 9;
}

/// Open and closed tab groups across Work and Personal (for the `groups-*` scenes).
pub fn demo_groups(ui: &mut Ui) {
    let personal = ui.prefs.first_persona().id.clone();
    let work = Persona { id: "6f1d2a3b4c5d4e6f8a9b0c1d2e3f4a5b".into(), name: "Work".into(), color: "orange".into(), icon: "briefcase".into(), ..Persona::personal() };
    ui.prefs.personas.push(work.clone());
    let saved = |url: &str, title: &str| groups::SavedTab { url: url.into(), home_url: String::new(), title: title.into(), icon: String::new(), group: None };
    ui.groups = vec![
        groups::TabGroup {
            persona: personal.clone(),
            name: "Trip planning".into(),
            open: false,
            collapsed: false,
            tabs: vec![
                saved("https://www.google.com/travel/flights", "Flights to Lisbon"),
                saved("https://www.booking.com/hotel/pt/rossio.html", "Hotel Rossio"),
                saved("https://en.wikipedia.org/wiki/Lisbon", "Lisbon – Wikipedia"),
            ],
        },
        groups::TabGroup {
            persona: work.id.clone(),
            name: "Q4 planning".into(),
            open: true,
            collapsed: false,
            tabs: Vec::new(),
        },
        groups::TabGroup {
            persona: work.id.clone(),
            name: "Hiring".into(),
            open: false,
            collapsed: false,
            tabs: vec![
                saved("https://jobs.acme.test/rust", "Senior Rust Engineer"),
                saved("https://docs.acme.test/rubric", "Interview Rubric"),
                saved("https://ats.acme.test/pipeline", "Candidate Pipeline"),
                saved("https://docs.acme.test/offers", "Offer Checklist"),
            ],
        },
    ];
    ui.tabs = vec![
        Tab { id: 1, persona: personal, url: "https://news.ycombinator.com/".into(), title: "Hacker News".into(), zoom: 1.0, ..Tab::default() },
        Tab { id: 2, persona: work.id.clone(), group: Some("Q4 planning".into()), url: "https://docs.google.com/spreadsheets/d/q4".into(), title: "Budget – Sheets".into(), zoom: 1.0, ..Tab::default() },
        Tab { id: 3, persona: work.id.clone(), group: Some("Q4 planning".into()), url: "https://www.notion.so/q4-roadmap".into(), title: "Roadmap – Notion".into(), zoom: 1.0, ..Tab::default() },
        Tab { id: 4, persona: work.id, url: "https://acme.atlassian.net/".into(), title: "Acme – Jira".into(), zoom: 1.0, ..Tab::default() },
    ];
    ui.active = 1;
    ui.next_id = 5;
    ui.sync_tabs();
}

fn demo_log(ui: &mut Ui) {
    ui.add_log(Role::User, "what is this page about?".into(), true);
    ui.add_log(Role::Said, "This is the Wikipedia article about Lisbon, the capital and largest city of Portugal, with about 658,000 people in the city and over 3.3 million in the metro area.".into(), false);
    ui.add_log(Role::User, "open the History section".into(), true);
    ui.add_log(Role::Done, "Opened en.wikipedia.org, “History” section".into(), false);
}

fn demo_logiforms_tab(ui: &mut Ui) {
    let p = ui.prefs.first_persona().id.clone();
    ui.tabs = vec![
        Tab { id: 1, persona: p.clone(), url: "https://www.logiforms.com/sample-forms/".into(), title: "Sample Forms – Logiforms".into(), zoom: 1.0, ..Tab::default() },
        Tab { id: 2, persona: p, url: "https://news.ycombinator.com/".into(), title: "Hacker News".into(), zoom: 1.0, ..Tab::default() },
    ];
    ui.active = 0;
}

fn demo_multistep_log(ui: &mut Ui) {
    ui.add_log(Role::User, "Find a sample form on logiforms.com and fill it out to show your capabilities.".into(), true);
    ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
    ui.add_log(Role::Step, "Clicked \"Sample Forms\"".into(), false);
    ui.add_log(Role::Step, "Scrolled down".into(), false);
    ui.add_log(Role::Step, "Clicked \"VIEW FORM\"".into(), false);
    ui.add_log(Role::Step, "Full Name: Ana Silva".into(), false);
    ui.add_log(Role::Step, "Email: ana@example.com".into(), false);
    ui.add_log(Role::Step, "Scrolled to bottom".into(), false);
}

fn demo_paused_log(ui: &mut Ui) {
    demo_multistep_log(ui);
    for label in [
        "Phone: +351 912 345 678",
        "Company: Northwind Labs",
        "Clicked \"Next\"",
        "Scrolled down",
        "Address: Av. da Liberdade 110",
        "City: Lisbon",
        "Postal Code: 1269-046",
        "Country: Portugal",
        "Clicked \"Continue\"",
        "Account Type: Business",
        "Annual Revenue: $1M–$5M",
        "Clicked \"Next\"",
        "Scrolled down",
        "Primary Contact: Ana Silva",
        "Billing Email: billing@northwind.example",
        "Clicked \"Verify Details\"",
        "Scrolled down",
        "Clicked \"Review Application\"",
    ] {
        ui.add_log(Role::Step, label.into(), false);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_fill_never_repeats_what_the_page_said() {
        assert_eq!(super::fill_error("no password field on this page"), "no password field on this page");
        assert_eq!(super::fill_error("the page changed site before the password was filled"), "the page changed site before the password was filled");
        assert_eq!(super::fill_error("hunter2"), "the page refused the login form", "a page can't smuggle the password out");
    }

    use super::*;

    fn rt(ui: Ui) -> rune::Runtime<Ui> {
        let mut rt = rune::Runtime::new(ui, view, (1320.0, 860.0), rune::Env::new(true, 1.0));
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    #[test]
    fn tabs_on_top_show_one_cell_per_tab_and_hide_with_one_tab() {
        assert!(rt(Ui::headless()).find("tabstrip").is_none());
        let mut ui = Ui::headless();
        demo_tabs(&mut ui);
        let r = rt(ui);
        for id in 1..=3 {
            assert!(r.find(&format!("tab{id}")).is_some());
        }
    }

    #[test]
    fn side_layout_folds_into_a_rail_and_expands() {
        let mut ui = Ui::headless();
        demo_tabs(&mut ui);
        ui.prefs.layout = "side".into();
        let r = rt(ui);
        assert!(r.find("vtab1").is_some() && r.find("sb-head").is_none(), "the rail has icons and no header");
        let mut ui = Ui::headless();
        demo_tabs(&mut ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
        let r = rt(ui);
        assert!(r.find("sb-head").is_some() && r.find("newrow").is_some());
    }

    #[test]
    fn the_hud_takes_the_address_fields_place_and_hides_in_panel_mode() {
        let mut ui = Ui::headless();
        ui.hud = Hud::Answer { kind: Kind::Said, text: "Hello".into(), until: None, persona: None };
        assert!(rt(ui).find("hud").is_some());
        let mut ui = Ui::headless();
        ui.hud = Hud::Answer { kind: Kind::Said, text: "Hello".into(), until: None, persona: None };
        ui.prefs.panel = true;
        let r = rt(ui);
        assert!(r.find("hud").is_none() && r.find("p-sheet").is_some());
    }

    #[test]
    fn a_long_answer_stays_inside_the_address_field() {
        let mut ui = Ui::headless();
        ui.hud = Hud::Answer { kind: Kind::Said, text: "It's the Wikipedia article on Alberto Santos-Dumont, the Brazilian aeronaut and inventor. It covers his life, his airships and the 14-bis.".repeat(2), until: None, persona: None };
        let mut r = rt(ui);
        r.frame(0.5);
        let els = r.elements();
        let field = els.iter().find(|e| e.key.as_deref() == Some("addr")).unwrap().rect;
        let inside: Vec<_> = els.iter().filter(|e| e.path.contains("hud")).collect();
        assert!(!inside.is_empty());
        for e in inside {
            assert!(e.rect[0] + e.rect[2] <= field[0] + field[2] + 0.5, "{} {:?} overflows the field {field:?}", e.path, e.rect);
        }
    }

    #[test]
    fn statuses_stay_as_long_as_they_should() {
        let mut r = rt(Ui::headless());
        r.update(|ui, tx| ui.set_status("Opening example.com".into(), Kind::Busy, tx));
        r.frame(0.1);
        assert!(matches!(r.state.hud, Hud::Working(_)));
        r.update(|ui, tx| ui.set_status("Done.".into(), Kind::Done, tx));
        r.frame(0.2);
        assert!(matches!(r.state.hud, Hud::Answer { .. }));
        r.frame(4.0);
        assert_eq!(r.state.hud, Hud::Hidden, "a result hides after 3.5 s");
        r.update(|ui, tx| ui.set_status("Which one?".into(), Kind::Ask, tx));
        r.frame(60.0);
        assert!(matches!(r.state.hud, Hud::Answer { kind: Kind::Ask, .. }), "a question waits for the answer");
    }

    fn meeting(mic: bool) -> Capture {
        Capture { camera: true, microphone: mic }
    }

    #[test]
    fn a_page_on_the_mic_pauses_listening_until_it_lets_go() {
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "always".into();
        demo_tabs(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, tx| ui.page_capture(2, meeting(true), tx));
        assert!(!r.state.shared.listening.load(Ordering::Relaxed), "a meeting isn't taken for commands");
        assert_eq!(r.state.mic_look(), MicLook::Off);
        assert!(matches!(&r.state.hud, Hud::Answer { text, .. } if text == "Paused listening while news.ycombinator.com uses the microphone."));
        r.update(|ui, tx| ui.page_capture(2, meeting(false), tx));
        assert!(r.state.shared.listening.load(Ordering::Relaxed), "the camera alone doesn't keep listening paused");
        assert!(matches!(&r.state.hud, Hud::Answer { text, .. } if text.starts_with("Listening again")));
    }

    #[test]
    fn none_of_a_call_reaches_hails_mic() {
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "always".into();
        demo_tabs(&mut ui);
        let mut r = rt(ui);
        assert!(r.state.stream_should_run());
        r.update(|ui, tx| ui.page_capture(2, meeting(true), tx));
        assert!(!r.state.stream_should_run(), "the mic is off, so nothing of the call is transcribed or heard as “start listening”");
        r.update(|ui, _| ui.toggle_listening());
        assert!(r.state.stream_should_run(), "turned on by you during the call, it listens");
        r.update(|ui, _| ui.toggle_listening());
        assert!(!r.state.stream_should_run());
        r.update(|ui, tx| ui.page_capture(2, Capture::default(), tx));
        assert!(!r.state.stream_should_run(), "paused by you, it stays off after the call");
    }

    #[test]
    fn a_mode_picked_mid_call_keeps_the_pause() {
        let mut ui = Ui::headless();
        ui.simulating = false;
        ui.prefs.mic_mode = "always".into();
        demo_tabs(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, tx| ui.page_capture(2, meeting(true), tx));
        r.update(|ui, _| {
            ui.prefs.mic_mode = "toggle".into();
            ui.set_mode();
        });
        r.update(|ui, tx| ui.page_capture(2, Capture::default(), tx));
        assert!(!r.state.shared.listening.load(Ordering::Relaxed), "toggle waits for the shortcut, call or not");

        r.update(|ui, tx| ui.page_capture(2, meeting(true), tx));
        r.update(|ui, _| {
            ui.prefs.mic_mode = "always".into();
            ui.set_mode();
        });
        assert!(!r.state.shared.listening.load(Ordering::Relaxed) && !r.state.stream_should_run(), "switching to always mid-call doesn't open the mic");
        r.update(|ui, tx| ui.page_capture(2, Capture::default(), tx));
        assert!(r.state.shared.listening.load(Ordering::Relaxed));
    }

    #[test]
    fn listening_resumes_only_when_the_last_page_lets_go() {
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "always".into();
        demo_tabs(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, tx| ui.page_capture(1, meeting(true), tx));
        r.update(|ui, tx| ui.page_capture(3, meeting(true), tx));
        r.update(|ui, tx| ui.page_capture(1, Capture::default(), tx));
        assert!(!r.state.shared.listening.load(Ordering::Relaxed), "another tab still holds the mic");
        r.update(|ui, tx| ui.page_capture(3, Capture::default(), tx));
        assert!(r.state.shared.listening.load(Ordering::Relaxed));
    }

    #[test]
    fn your_own_choice_during_a_call_wins() {
        // Turned back on during the call: the call ending changes nothing, and new events don't
        // pause it again.
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "always".into();
        demo_tabs(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, tx| ui.page_capture(2, meeting(true), tx));
        r.update(|ui, _| ui.toggle_listening());
        assert!(r.state.shared.listening.load(Ordering::Relaxed));
        r.update(|ui, tx| ui.page_capture(2, Capture { camera: false, microphone: true }, tx));
        assert!(r.state.shared.listening.load(Ordering::Relaxed), "the page muting its camera doesn't pause it again");
        r.update(|ui, _| ui.toggle_listening());
        r.update(|ui, tx| ui.page_capture(2, Capture::default(), tx));
        assert!(!r.state.shared.listening.load(Ordering::Relaxed), "turned off by you, it stays off");

        // Not listening when the call started (toggle mode, idle): nothing to resume after.
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "toggle".into();
        ui.shared.listening.store(false, Ordering::Relaxed);
        demo_tabs(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, tx| ui.page_capture(2, meeting(true), tx));
        r.update(|ui, tx| ui.page_capture(2, Capture::default(), tx));
        assert!(!r.state.shared.listening.load(Ordering::Relaxed));
    }

    #[test]
    fn push_to_talk_is_left_alone_by_a_call() {
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "push".into();
        demo_tabs(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, tx| ui.page_capture(2, meeting(true), tx));
        assert!(r.state.shared.listening.load(Ordering::Relaxed), "holding the key is a choice made then");
        assert_eq!(r.state.hud, Hud::Hidden);
    }

    #[test]
    fn the_address_bar_shows_a_page_using_the_camera_or_mic() {
        let mut ui = Ui::headless();
        demo_tabs(&mut ui);
        assert!(rt(Ui { tabs: ui.tabs.clone(), active: ui.active, ..Ui::headless() }).find("capture").is_none(), "nothing held, nothing shown");
        let active = ui.active_id();
        let other = ui.tabs.iter().find(|t| t.id != active).unwrap().id;
        ui.tabs.iter_mut().find(|t| t.id == other).unwrap().capture = meeting(true);
        let r = rt(ui);
        let shown = r.find("capture").expect("a background tab's call shows too");
        assert!(r.elements().iter().any(|e| e.key.as_deref() == Some("capture") && e.label.as_deref().is_some_and(|l| l.ends_with("is using your camera and microphone (in another tab)"))), "{shown:?}");
    }

    #[test]
    fn muting_turns_the_mic_off_and_a_relaunch_stays_muted() {
        let mut ui = Ui::headless();
        ui.simulating = false;
        ui.prefs.mic_mode = "always".into();
        ui.set_mode();
        assert!(ui.stream_should_run(), "always listening opens the mic");
        ui.set_listening(false);
        assert!(!ui.stream_should_run(), "muted, the mic is off, so macOS's indicator goes out");
        assert_eq!(ui.mic_look(), MicLook::Off);
        assert!(ui.shared.config.lock().unwrap().mic_paused, "the choice is saved");

        // A relaunch starts from the saved settings.
        let mut again = Ui::headless();
        again.simulating = false;
        *again.shared.config.lock().unwrap() = ui.shared.config.lock().unwrap().clone();
        again.prefs = again.shared.config.lock().unwrap().clone();
        again.set_mode();
        assert!(!again.shared.listening.load(Ordering::Relaxed) && !again.stream_should_run(), "still muted");
        again.set_listening(true);
        assert!(again.stream_should_run());
        assert!(!again.shared.config.lock().unwrap().mic_paused);
    }

    #[test]
    fn the_mic_shows_its_mode() {
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "push".into();
        ui.shared.listening.store(false, Ordering::Relaxed);
        assert_eq!(ui.mic_look(), MicLook::Idle);
        ui.holding = true;
        assert_eq!(ui.mic_look(), MicLook::Speaking);
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "always".into();
        ui.shared.listening.store(false, Ordering::Relaxed);
        assert_eq!(ui.mic_look(), MicLook::Off);
        ui.shared.listening.store(true, Ordering::Relaxed);
        assert_eq!(ui.mic_look(), MicLook::Live);
        ui.mic_error = Some("no mic".into());
        assert_eq!(ui.mic_look(), MicLook::Error);
    }

    #[test]
    fn the_conversation_draws_every_kind_of_line() {
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        assert!(rt(Ui { prefs: ui.prefs.clone(), ..Ui::headless() }).find("empty").is_some());
        demo_log(&mut ui);
        ui.add_log(Role::Ask, "Which Fantastic Four?".into(), false);
        ui.add_log(Role::Error, "No such button".into(), false);
        ui.add_log(Role::Step, "Clicked “Sign in”".into(), false);
        ui.busy = true;
        let r = rt(ui);
        assert!(r.find("empty").is_none());
        for k in ["m1", "m2", "m3", "m4", "m5", "m6", "m7", "thinking", "pmic"] {
            assert!(r.find(k).is_some(), "{k}");
        }
    }

    #[test]
    fn the_hud_stops_the_assistant_from_its_close_button_and_escape() {
        let answer = || Hud::Answer { kind: Kind::Ask, text: "Which one?".into(), until: None, persona: None };
        let mut ui = Ui::headless();
        ui.hud = answer();
        let mut r = rt(ui);
        r.click("hud-x");
        r.frame(0.1);
        assert_eq!(r.state.hud, Hud::Hidden);
        assert!(r.state.shared.cancel.load(Ordering::Relaxed));
        assert_eq!(r.state.log.last().map(|e| (e.role, e.text.as_str())), Some((Role::Note, "Stopped.")));

        let mut ui = Ui::headless();
        ui.hud = answer();
        let mut r = rt(ui);
        r.key(KeyEvent { key: Key::Escape, mods: Default::default() });
        r.frame(0.1);
        assert_eq!(r.state.hud, Hud::Hidden);
        assert!(r.state.shared.cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn push_to_talk_mic_button_is_a_click_to_start_and_a_click_to_send() {
        let mut ui = Ui::headless();
        ui.prefs.mic_mode = "push".into();
        ui.set_mode();
        ui.heard = "open YouTube".into();
        let mut r = rt(ui);
        click_key(&mut r, "mic");
        assert!(r.state.holding && r.state.shared.mic.holding.load(Ordering::Relaxed), "a click starts, no holding the mouse");
        assert!(r.state.heard.is_empty(), "the last request's words don't stand in for this one");
        assert_eq!(r.state.mic_look(), MicLook::Speaking);
        assert_eq!(r.state.hud, Hud::Listening);
        click_key(&mut r, "mic");
        // The second click keeps recording 250 ms (the release thread), then flushes a request.
        end_release(&mut r);
        assert!(!r.state.holding && !r.state.shared.mic.holding.load(Ordering::Relaxed));
        assert_eq!(flush(&r), Some(Flush::Request), "the toolbar mic talks to the agent, it doesn't dictate");
    }

    fn click_key(r: &mut rune::Runtime<Ui>, key: &str) {
        r.click(key);
        r.frame(0.1);
    }

    fn flush(r: &rune::Runtime<Ui>) -> Option<Flush> {
        *r.state.shared.mic.flush.lock().unwrap()
    }

    /// What the release thread does after 250 ms (headless, `Shared::ui` has no app to post to).
    fn end_release(r: &mut rune::Runtime<Ui>) {
        let (capture, kind) = (r.state.capture, if r.state.dictation == Dictation::Off { Flush::Request } else { Flush::Dictation(r.state.capture) });
        r.update(move |ui, _| ui.end_capture(capture, kind));
    }

    #[test]
    fn composer_mic_dictates_into_the_box_in_every_mode() {
        for mode in ["always", "toggle", "push"] {
            let mut r = panel_with(|ui| {
                ui.prefs.mic_mode = mode.into();
                ui.set_mode();
                ui.composer = TextEdit::new("procura");
            });
            let listening_before = r.state.shared.listening.load(Ordering::Relaxed);
            click_key(&mut r, "pmic");
            assert_eq!(r.state.dictation, Dictation::Recording, "{mode}: a click starts dictating");
            let mic = &r.state.shared.mic;
            assert!(mic.dictating.load(Ordering::Relaxed) && mic.holding.load(Ordering::Relaxed));
            assert!(mic.push.load(Ordering::Relaxed), "{mode}: no pause detection while dictating");
            assert_eq!(r.state.shared.listening.load(Ordering::Relaxed), listening_before, "{mode}: hands-free listening is untouched");
            assert!(!r.state.prefs.mic_paused, "{mode}: dictating never saves a paused mic");
            assert!(r.find("voice-capsule").is_some());

            click_key(&mut r, "pmic");
            assert_eq!(r.state.dictation, Dictation::Transcribing, "{mode}: a second click stops it");
            end_release(&mut r);
            let capture = r.state.capture;
            assert_eq!(flush(&r), Some(Flush::Dictation(capture)), "{mode}: the held audio is marked as this dictation");
            assert!(!r.state.shared.mic.holding.load(Ordering::Relaxed));

            r.update(move |ui, tx| ui.dictated(capture, "o relatório da Metropolis".into(), tx));
            assert_eq!(r.state.composer.text, "procura o relatório da Metropolis", "{mode}: the words join what was typed");
            assert_eq!(r.state.dictation, Dictation::Off);
            assert!(!r.state.shared.mic.dictating.load(Ordering::Relaxed));
            assert!(r.state.log.is_empty() && !r.state.busy, "{mode}: nothing goes to the agent until you send");
        }
    }

    #[test]
    fn enter_stops_a_dictation_and_a_second_enter_sends() {
        let mut r = panel_with(|ui| ui.prefs.mic_mode = "push".into());
        click_key(&mut r, "pmic");
        r.key(Key::Enter.into());
        r.frame(0.1);
        assert_eq!(r.state.dictation, Dictation::Transcribing, "Enter stops it without sending");
        assert!(r.state.log.is_empty());
        let capture = r.state.capture;
        r.update(move |ui, tx| ui.dictated(capture, "open the weather".into(), tx));
        r.key(Key::Enter.into());
        r.frame(0.1);
        assert_eq!(r.state.dictation, Dictation::Off);
        assert!(r.state.composer.text.is_empty(), "the second Enter sends what was dictated");
    }

    #[test]
    fn discarding_a_dictation_leaves_the_agent_running() {
        let mut r = panel_with(|ui| ui.busy = true);
        click_key(&mut r, "pmic");
        click_key(&mut r, "voice-cancel");
        assert_eq!(r.state.dictation, Dictation::Off);
        assert_eq!(flush(&r), Some(Flush::Discard), "what was said is thrown away");
        assert!(!r.state.shared.cancel.load(Ordering::Relaxed) && r.state.busy, "the × drops the dictation, not the agent's work");

        click_key(&mut r, "pmic");
        r.key(Key::Escape.into());
        r.frame(0.1);
        assert_eq!(r.state.dictation, Dictation::Off, "Esc drops the dictation first");
        assert!(!r.state.shared.cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn the_late_end_of_a_discarded_dictation_never_reaches_a_newer_one() {
        let mut r = panel_with(|_| {});
        // Dictation 1 stops, then is discarded while its words are on their way.
        click_key(&mut r, "pmic");
        click_key(&mut r, "pmic");
        let first = r.state.capture;
        r.key(Key::Escape.into());
        r.frame(0.1);
        // Dictation 2 starts; the first one's release thread and transcription land late.
        click_key(&mut r, "pmic");
        *r.state.shared.mic.flush.lock().unwrap() = None;
        r.update(move |ui, _| ui.end_capture(first, Flush::Dictation(first)));
        assert!(r.state.shared.mic.holding.load(Ordering::Relaxed) && flush(&r).is_none(), "the old release doesn't cut the new dictation");
        click_key(&mut r, "pmic");
        r.update(move |ui, tx| ui.dictated(first, "discarded words".into(), tx));
        assert!(r.state.composer.text.is_empty(), "discarded words never fill the box");
        assert_eq!(r.state.dictation, Dictation::Transcribing, "the newer dictation still waits for its own words");
        assert!(r.state.shared.mic.dictating.load(Ordering::Relaxed));
    }

    #[test]
    fn the_shortcut_during_a_dictation_stops_it_instead_of_a_second_capture() {
        for mode in ["always", "toggle", "push"] {
            let mut r = panel_with(|ui| {
                ui.prefs.mic_mode = mode.into();
                ui.set_mode();
            });
            let listening_before = r.state.shared.listening.load(Ordering::Relaxed);
            click_key(&mut r, "pmic");
            r.update(|ui, _| ui.hotkey(true));
            r.update(|ui, _| ui.hotkey(false));
            assert_eq!(r.state.dictation, Dictation::Transcribing, "{mode}");
            // Pressed again while the words are on their way: still no second capture.
            r.update(|ui, _| ui.hotkey(true));
            r.update(|ui, _| ui.toggle_from_menu());
            assert!(!r.state.holding, "{mode}: no push-to-talk hold started");
            assert_eq!(r.state.shared.listening.load(Ordering::Relaxed), listening_before, "{mode}");
        }
    }

    #[test]
    fn without_a_microphone_the_composer_mic_does_not_start_a_dictation() {
        let mut r = panel_with(|ui| ui.mic_error = Some("no mic".into()));
        click_key(&mut r, "pmic");
        assert_eq!(r.state.dictation, Dictation::Off);
    }

    #[test]
    fn closing_the_panel_mid_dictation_keeps_the_words_instead_of_an_open_mic() {
        let mut r = panel_with(|_| {});
        click_key(&mut r, "pmic");
        r.update(|ui, tx| ui.set_pref("panel", json!(false), tx));
        assert_eq!(r.state.dictation, Dictation::Transcribing);
    }

    fn panel_with(set: impl FnOnce(&mut Ui)) -> rune::Runtime<Ui> {
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        set(&mut ui);
        rt(ui)
    }

    fn rect(r: &rune::Runtime<Ui>, key: &str) -> [f32; 4] {
        r.elements().into_iter().find(|e| e.key.as_deref() == Some(key)).unwrap_or_else(|| panic!("no {key}")).rect
    }

    #[test]
    fn skipper_has_a_pose_for_every_mood() {
        let cases: [(Mood, fn(&mut Ui), &[&str], &[&str]); 6] = [
            (Mood::Idle, |_| {}, &["hud-eye-l", "hud-eye-r"], &["hud-helm", "hud-eyes-happy", "hud-eyes-oops", "hud-spray"]),
            (Mood::Listening, |ui| ui.vad_speaking = true, &["hud-eye-l"], &["hud-helm"]),
            (Mood::Thinking, |ui| ui.busy = true, &["hud-eye-l"], &["hud-helm", "hud-brows"]),
            (Mood::Acting, |ui| (ui.busy, ui.acting) = (true, true), &["hud-helm", "hud-brows", "hud-eye-l"], &["hud-eyes-happy"]),
            (Mood::Done, |ui| ui.flash = Some((Mood::Done, 9.0)), &["hud-eyes-happy"], &["hud-eye-l", "hud-helm"]),
            (Mood::Error, |ui| ui.flash = Some((Mood::Error, 9.0)), &["hud-eyes-oops", "hud-spray"], &["hud-eye-l"]),
        ];
        for (mood, set, shown, hidden) in cases {
            let mut ui = Ui::headless();
            ui.prefs.panel = false;
            ui.hud = Hud::Working("Working".into());
            set(&mut ui);
            let r = rt(ui);
            assert_eq!(r.state.mood(), mood);
            let els = r.elements();
            assert!(els.iter().any(|e| e.key.as_deref() == Some("hud-skipper") && e.label.as_deref() == Some(mood.label())), "{mood:?} names Skipper's mood");
            for k in shown {
                assert!(r.find(k).is_some(), "{mood:?} shows {k}");
            }
            for k in hidden {
                assert!(r.find(k).is_none(), "{mood:?} hides {k}");
            }
        }
        // Empty panel renders the hero mascot in Idle mood as well.
        let r = panel_with(|_| {});
        assert!(r.elements().iter().any(|e| e.key.as_deref() == Some("hero-skipper") && e.label.as_deref() == Some(Mood::Idle.label())));
    }

    #[test]
    fn skipper_swells_with_your_voice() {
        let scale = |level: f32| {
            let mut r = panel_with(|ui| (ui.vad_speaking, ui.level) = (true, level));
            r.frame(1.0);
            r.elements().into_iter().find(|e| e.key.as_deref() == Some("hero-figure")).unwrap().scale
        };
        assert!(scale(0.03) > scale(0.0) * 1.05, "a loud voice makes Skipper bigger");
    }

    #[test]
    fn skipper_blinks_and_bobs_but_holds_still_under_reduce_motion() {
        for reduced in [false, true] {
            let mut r = panel_with(|_| {});
            r.set_system_reduced_motion(reduced);
            let (mut eye, mut body) = (Vec::new(), Vec::new());
            for _ in 0..200 {
                r.frame(1.0 / 30.0);
                eye.push(rect(&r, "hero-eye-l")[1]);
                body.push(rect(&r, "hero-figure")[1]);
            }
            let spread = |v: &[f32]| v.iter().cloned().fold(f32::MIN, f32::max) - v.iter().cloned().fold(f32::MAX, f32::min);
            if reduced {
                assert_eq!((spread(&eye), spread(&body)), (0.0, 0.0), "Reduce Motion keeps Skipper still");
            } else {
                assert!(spread(&eye) > 3.0, "it blinks: {}", spread(&eye));
                assert!(spread(&body) > 1.0, "it bobs: {}", spread(&body));
            }
        }
    }

    #[test]
    fn how_a_request_ended_shows_for_a_moment() {
        // `frame(dt)` moves the headless clock on by `dt`.
        let mut r = panel_with(|_| {});
        r.update(|ui, tx| ui.flash(Mood::Done, tx));
        r.frame(1.0);
        assert_eq!(r.state.mood(), Mood::Done);
        r.frame(1.0);
        assert_eq!(r.state.mood(), Mood::Idle, "the hop lasts 1.8 s");
        r.update(|ui, tx| ui.set_status("The model didn't answer".into(), Kind::Error, tx));
        r.frame(2.5);
        assert_eq!(r.state.mood(), Mood::Error);
        r.frame(1.0);
        assert_eq!(r.state.mood(), Mood::Idle, "the wince lasts 3 s");
        r.update(|ui, tx| ui.set_status("The model didn't answer".into(), Kind::Error, tx));
        r.update(|ui, tx| ui.set_status("Thinking…".into(), Kind::Busy, tx));
        r.frame(0.1);
        assert_eq!(r.state.mood(), Mood::Thinking, "a new request clears the last one's face");
        r.update(|ui, tx| {
            ui.acting = true;
            ui.set_status("Done.".into(), Kind::Done, tx);
            ui.set_status("Transcribing…".into(), Kind::Busy, tx);
        });
        assert_eq!(r.state.mood(), Mood::Thinking, "the next request doesn't start out acting");
    }

    #[test]
    fn skipper_rides_in_the_voice_hud() {
        for hud in [Hud::Listening, Hud::Working("open it".into()), Hud::Answer { kind: Kind::Done, text: "Done.".into(), until: None, persona: None }] {
            let mut ui = Ui::headless();
            ui.hud = hud.clone();
            assert!(rt(ui).find("hud-skipper").is_some(), "{hud:?}");
        }
    }

    fn label_of(r: &rune::Runtime<Ui>, key: &str) -> String {
        r.elements().into_iter().find(|e| e.key.as_deref() == Some(key)).unwrap_or_else(|| panic!("no {key}")).label.unwrap_or_default()
    }

    #[test]
    fn the_window_changes_language_the_moment_the_setting_does() {
        crate::i18n::apply("en");
        // Saving a setting reloads `prefs` from the saved config, so the panel is open there too.
        let mut r = panel_with(|ui| {
            ui.shared.config.lock().unwrap().panel = true;
            ui.composer = TextEdit::new("hello");
        });
        assert_eq!((label_of(&r, "send").as_str(), label_of(&r, "assist").as_str(), label_of(&r, "pmic").as_str()), ("Send", "Assistant", "Microphone"));
        r.update(|ui, tx| ui.set_pref("language", json!("pt"), tx));
        r.frame(0.1);
        assert_eq!(r.state.prefs.language, "pt");
        assert_eq!((label_of(&r, "send").as_str(), label_of(&r, "assist").as_str(), label_of(&r, "pmic").as_str()), ("Enviar", "Assistente", "Microfone"));
        r.update(|ui, tx| ui.set_pref("language", json!("en"), tx));
        r.frame(0.2);
        assert_eq!(label_of(&r, "send"), "Send", "and back, without restarting");
    }

    #[test]
    fn the_empty_panel_and_the_sidebar_speak_portuguese() {
        crate::i18n::apply("pt");
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
        let r = rt(ui);
        assert_eq!(label_of(&r, "newrow"), "Nova Aba");
        assert_eq!(label_of(&r, "chip-hacker-news"), "Abrir o Hacker News");
        assert_eq!(label_of(&r, "ask"), "Perguntar ao assistente");
        assert_eq!(tab_title(&Tab { url: START.into(), ..Tab::default() }), "Página Inicial");
        // On a loaded web page, empty-state suggestions switch to page actions in Portuguese.
        let mut page_ui = Ui::headless();
        page_ui.prefs.panel = true;
        demo_logiforms_tab(&mut page_ui);
        let pr = rt(page_ui);
        assert_eq!(label_of(&pr, "chip-summarize"), "Resumir esta página");
        crate::i18n::apply("en");
    }

    #[test]
    fn assistant_panel_escape_silences_speech_before_cancelling_agent() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        ui.tts_speaking = true;
        ui.tts_text = "Reading the article aloud.".into();
        ui.busy = true;
        let mut r = rt(ui);
        assert!(r.find("read-aloud-bar").is_some());
        // First Escape silences speech without cancelling the agent.
        r.key(Key::Escape.into());
        r.frame(0.1);
        assert!(!r.state.tts_speaking);
        assert!(!r.state.shared.cancel.load(Ordering::Relaxed));
        // Second Escape cancels the running agent and enters Stopping state.
        r.key(Key::Escape.into());
        r.frame(0.2);
        assert!(r.state.shared.cancel.load(Ordering::Relaxed));
        assert!(r.state.stopping);
    }

    #[test]
    fn read_aloud_bar_supports_pause_speed_cycle_and_stop() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        ui.tts_speaking = true;
        ui.tts_text = "Hello from Hail.".into();
        let mut r = rt(ui);
        assert!(r.find("read-aloud-bar").is_some());
        assert_eq!(label_of(&r, "tts-speed"), "1×");
        r.click("tts-speed");
        assert_eq!(r.state.tts_speed_pct, 125);
        assert_eq!(label_of(&r, "tts-speed"), "1.25×");
        r.click("tts-pause");
        assert!(r.state.tts_paused);
        r.click("tts-pause");
        assert!(!r.state.tts_paused);
        r.click("stop-speaking");
        assert!(!r.state.tts_speaking);
        assert!(r.find("read-aloud-bar").is_none());
    }

    #[test]
    fn work_group_folds_done_and_summarizes_meaningfully() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        demo_multistep_log(&mut ui);
        let first_id = ui.log.iter().find(|e| e.role == Role::Step).unwrap().id;
        let mut r = rt(ui);
        let group_key = format!("wg-{first_id}");
        assert!(r.find(&group_key).is_some());
        assert_eq!(label_of(&r, &group_key), "7 steps");
        // Clicking the collapsed work group expands its rail.
        r.click(&group_key);
        assert!(r.state.expanded_groups.contains(&first_id));
        // Meaningful summary prefers "Filled 2 fields" over trailing scroll.
        assert_eq!(work_group_summary(&r.state.log[1..]).as_deref(), Some("Filled 2 fields"));
    }

    #[test]
    fn tucked_error_banner_supports_retry_and_escape_dismiss() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        ui.add_log(Role::User, "Open the form".into(), false);
        ui.add_log(Role::Step, "Opened logiforms.com".into(), false);
        let group_id = ui.log.last().unwrap().id;
        ui.add_log(Role::Error, "The form page timed out before loading.".into(), false);
        let mut r = rt(ui);
        assert!(r.find("error-banner").is_some(), "active error docks as tucked ComposerBanner");
        assert!(r.find("banner-retry").is_some(), "primary Try again CTA appears in composer");
        assert!(r.find(&format!("wgf-{group_id}")).is_some(), "failure reason is preserved inside WorkLog rail");
        // Escape dismisses the docked error banner while keeping the failure reason permanently in the timeline.
        r.key(Key::Escape.into());
        r.frame(0.1);
        assert!(r.find("error-banner").is_none());
        assert!(r.find("banner-retry").is_none());
        assert!(r.find(&format!("wgf-{group_id}")).is_some());
    }

    #[test]
    fn read_aloud_and_narrow_banners_cause_zero_layout_jump() {
        crate::i18n::apply("en");
        let reply = "I reached the Logiforms sample forms page. Which demo form would you like me to open and fill out?";
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        demo_multistep_log(&mut ui);
        ui.add_log(Role::Said, reply.into(), false);
        let said_id = ui.log.last().unwrap().id;
        let copy_key = format!("m{said_id}-copy");
        let mut r = rt(ui);
        let y_idle = rect(&r, &copy_key)[1];
        r.state.tts_speaking = true;
        r.state.tts_text = reply.into();
        r.state.tts_active_range = crate::split_sentence_ranges(reply).get(1).copied();
        r.frame(0.1);
        let y_speaking = rect(&r, &copy_key)[1];
        assert!((y_idle - y_speaking).abs() < 0.01, "Read aloud shifted Copy button: idle={y_idle} speaking={y_speaking}");

        // Narrow composer top edge must stay identical between idle, paused, and error states.
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MIN;
        ui.add_log(Role::User, "Open the form".into(), false);
        let mut r = rt(ui);
        let top_idle = rect(&r, "composer")[1];
        r.state.resumable = Some(ResumableRun { command: "Open the form".into(), steps_done: 25, reason: agent::PauseReason::StepLimit(25) });
        r.frame(0.1);
        let top_paused = rect(&r, "composer")[1];
        assert!((top_idle - top_paused).abs() < 0.01, "Narrow composer jumped on Paused: idle={top_idle} paused={top_paused}");
        r.state.resumable = None;
        r.state.add_log(Role::Error, "The form page timed out before loading.".into(), false);
        r.frame(0.1);
        let top_error = rect(&r, "composer")[1];
        assert!((top_idle - top_error).abs() < 0.01, "Narrow composer jumped on Error: idle={top_idle} error={top_error}");
    }

    #[test]
    fn a_status_the_app_writes_is_in_the_language_it_has_when_it_is_written() {
        crate::i18n::apply("pt");
        let mut ui = Ui::headless();
        ui.add_log(Role::Note, tr("note.stopped").into(), false);
        assert_eq!(ui.log.last().map(|e| e.text.as_str()), Some("Parado."));
        assert_eq!(tr_with("status.opening", &[("url", &"example.com")]), "Abrindo example.com");
        crate::i18n::apply("en");
    }

    /// A window whose saved settings `set` changed, as the app would have loaded them.
    fn with_config(set: impl FnOnce(&mut Config)) -> rune::Runtime<Ui> {
        let mut ui = Ui::headless();
        set(&mut ui.shared.config.lock().unwrap());
        ui.prefs = ui.shared.config();
        demo_tabs(&mut ui);
        rt(ui)
    }

    fn side(c: &mut Config) {
        (c.layout, c.sidebar) = ("side".into(), true);
    }

    #[test]
    fn the_gear_opens_settings_in_every_layout() {
        let layouts: [(&str, fn(&mut Config)); 6] = [
            ("tabs on top", |_| {}),
            ("tabs on top with the sidebar", |c| c.sidebar = true),
            ("sidebar", side),
            ("rail", |c| c.layout = "side".into()),
            ("sidebar and assistant", |c| (c.layout, c.sidebar, c.panel) = ("side".into(), true, true)),
            ("rail and assistant", |c| (c.layout, c.panel) = ("side".into(), true)),
        ];
        for (name, set) in layouts {
            let mut r = with_config(set);
            let els = r.elements();
            let gear = els.iter().find(|e| e.key.as_deref() == Some("settings")).unwrap_or_else(|| panic!("{name}: no gear"));
            assert_eq!((gear.role, gear.label.as_deref()), ("button", Some("Settings (⌘,)")), "{name}");
            assert_eq!(gear.rect[2..], rect(&r, "newtab")[2..], "{name}: the gear matches the toolbar's buttons");
            assert!(!r.state.settings.open);
            r.click("settings");
            r.frame(0.1);
            assert!(r.state.settings.open, "{name}: the gear opens Settings");
        }
    }

    /// Drags the sidebar's edge by each of `steps` (points from where it was pressed), then lets go.
    fn drag_edge(r: &mut rune::Runtime<Ui>, steps: &[f32], mut check: impl FnMut(&rune::Runtime<Ui>, f32)) {
        let (x, y) = r.find("sb-edge").expect("an edge to drag");
        r.pointer_down(x, y);
        for &dx in steps {
            r.pointer_move(x + dx, y);
            r.frame(1.0 / 60.0);
            check(r, dx);
        }
        r.pointer_up(x + steps.last().copied().unwrap_or(0.0), y);
        r.frame(1.0 / 60.0);
    }

    #[test]
    fn dragging_the_edge_resizes_the_sidebar_within_limits_and_saves_on_release() {
        let mut r = with_config(side);
        let page_x = rect(&r, "content")[0];
        assert_eq!(rect(&r, "sheet")[2], SIDEBAR_WIDTH);
        drag_edge(&mut r, &[60.0, 1000.0, -100.0, 30.0], |r, dx| {
            let w = (SIDEBAR_WIDTH + dx).clamp(SIDEBAR_MIN, SIDEBAR_MAX);
            assert_eq!(rect(r, "sheet")[2], w, "the sheet follows the pointer, clamped, at {dx:+}");
            assert_eq!(rect(r, "content")[0], page_x + w - SIDEBAR_WIDTH, "the page follows the edge");
            assert_eq!(r.state.shared.config().sidebar_width, SIDEBAR_WIDTH, "nothing is saved mid-drag");
        });
        assert_eq!((r.state.prefs.sidebar_width, r.state.shared.config().sidebar_width), (SIDEBAR_WIDTH + 30.0, SIDEBAR_WIDTH + 30.0), "the release saves it");
        let saved: Config = serde_json::from_value(serde_json::to_value(r.state.shared.config()).unwrap()).unwrap();
        assert_eq!(saved.sidebar_width, SIDEBAR_WIDTH + 30.0, "and it survives a reload of config.json");

        // Tabs on top have no rail: their sidebar stops at the minimum.
        let mut r = with_config(|c| c.sidebar = true);
        drag_edge(&mut r, &[-400.0], |_, _| {});
        assert_eq!((r.state.prefs.sidebar, rect(&r, "sheet")[2]), (true, SIDEBAR_MIN));
    }

    #[test]
    fn dragging_below_the_minimum_folds_into_the_rail_and_out_again() {
        let mut r = with_config(|c| {
            side(c);
            c.sidebar_width = 300.0;
        });
        // Halfway between the rail (52) and the minimum (180) is 116 pt: 300 − 190 = 110 folds it.
        drag_edge(&mut r, &[-150.0, -190.0, -60.0], |r, dx| {
            let folded = dx == -190.0;
            assert_eq!(r.find("sb-head").is_none(), folded, "folded at {dx:+}");
            assert_eq!(r.find("vtab1").is_some(), true);
        });
        assert_eq!((r.state.prefs.sidebar, r.state.prefs.sidebar_width), (true, 240.0), "back out in the same drag");

        drag_edge(&mut r, &[-200.0], |_, _| {});
        assert!(!r.state.prefs.sidebar && !r.state.shared.config().sidebar, "a fold is saved");
        assert_eq!(r.state.shared.config().sidebar_width, 240.0, "the rail keeps the width for when it opens");
        assert!(r.find("sb-head").is_none() && r.find("sb-edge").is_some(), "the rail has the edge too");

        // Out of the rail: a short pull opens it at the minimum, a long one at the pointer.
        drag_edge(&mut r, &[50.0, 70.0], |r, dx| assert_eq!(r.find("sb-head").is_some(), dx == 70.0, "open at {dx:+}"));
        assert_eq!((r.state.prefs.sidebar, rect(&r, "sheet")[2]), (true, SIDEBAR_MIN));
        drag_edge(&mut r, &[-200.0], |_, _| {});
        drag_edge(&mut r, &[300.0], |_, _| {});
        assert_eq!((r.state.shared.config().sidebar, r.state.shared.config().sidebar_width), (true, RAIL_W - GAP + 300.0));
    }

    #[test]
    fn double_clicking_the_edge_restores_the_default_width() {
        for start in [true, false] {
            let mut r = with_config(|c| {
                (c.layout, c.sidebar, c.sidebar_width) = ("side".into(), start, 400.0);
            });
            let (x, y) = r.find("sb-edge").unwrap();
            for _ in 0..2 {
                r.pointer_down(x, y);
                r.pointer_up(x, y);
            }
            r.frame(0.1);
            let c = r.state.shared.config();
            assert_eq!((c.sidebar, c.sidebar_width, rect(&r, "sheet")[2]), (true, SIDEBAR_WIDTH, SIDEBAR_WIDTH), "from {}", if start { "the sidebar" } else { "the rail" });
        }
    }

    #[test]
    fn the_edge_is_a_resize_cursor_and_names_itself() {
        let mut r = with_config(side);
        let (x, y) = r.find("sb-edge").unwrap();
        r.pointer_move(x, y);
        r.frame(0.1);
        assert_eq!(r.cursor(), Cursor::ResizeColumn);
        let edge = r.elements().into_iter().find(|e| e.key.as_deref() == Some("sb-edge")).unwrap();
        assert_eq!((edge.rect[2], edge.label.as_deref()), (GAP, Some("Sidebar width")));
        let sheet = rect(&r, "sheet");
        assert_eq!(edge.rect[0], sheet[0] + sheet[2], "it fills the gap beside the sheet");
        assert_eq!(rect(&r, "content")[0], edge.rect[0] + GAP, "and the page starts after it");
    }

    #[test]
    fn with_one_persona_nothing_about_personas_is_drawn() {
        for layout in ["top", "side"] {
            let mut ui = Ui::headless();
            demo_tabs(&mut ui);
            (ui.prefs.layout, ui.prefs.sidebar) = (layout.into(), true);
            let r = rt(ui);
            assert!(r.find("persona-chip").is_none() && r.find("ps-head0").is_none(), "{layout}");
            assert!(r.find("title-tabs").is_some() && r.find("newrow").is_some(), "{layout}: the sidebar is as it was");
        }
    }

    #[test]
    fn a_dragged_tab_stays_in_its_personas_section() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("side".into(), true);
        let mut r = rt(ui);
        let t3 = rect(&r, "vtab3");
        let (x, y) = (t3[0] + t3[2] / 2.0, t3[1] + t3[3] / 2.0);
        r.pointer_down(x, y);
        for step in 1..=6 {
            r.pointer_move(x, y + step as f32 * t3[3]);
            r.frame(1.0 / 60.0);
        }
        r.pointer_up(x, y + 6.0 * t3[3]);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [1, 2, 3, 4, 5], "Personal's last tab can't land among Work's");

        let t4 = rect(&r, "vtab4");
        let (x, y) = (t4[0] + t4[2] / 2.0, t4[1] + t4[3] / 2.0);
        r.pointer_down(x, y);
        r.pointer_move(x, y + t4[3]);
        r.frame(1.0 / 60.0);
        r.pointer_up(x, y + t4[3]);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [1, 2, 3, 5, 4], "but tabs still reorder within a persona");
    }

    #[test]
    fn the_saved_session_remembers_each_tabs_persona() {
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let s = ui.session_snapshot();
        let work = ui.prefs.personas[1].id.clone();
        let first = ui.prefs.first_persona().id.clone();
        assert_eq!(s.personas[&first].tabs.len(), 3);
        assert_eq!(s.personas[&work].tabs.len(), 2);
        assert_eq!(s.active, Some(session::ActiveTab { persona: work, pinned: false, index: 0 }), "a Work tab was in front");
    }

    #[test]
    fn a_second_persona_brings_the_chip_and_one_sidebar_section_each() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("side".into(), true);
        let r = rt(ui);
        assert_eq!(label_of(&r, "persona-chip"), "Work persona", "the active tab is a Work tab");
        assert_eq!(label_of(&r, "ps-head0"), "Personal persona");
        assert_eq!(label_of(&r, "ps-head1"), "Work persona");
        assert_eq!(label_of(&r, "vtab4"), "Inbox – Gmail, Work persona");
        assert!(r.find("ps-head0").is_some() && r.find("ps-head1").is_some() && r.find("title-tabs").is_none());
        let y = |k: &str| rect(&r, k)[1];
        assert!(y("ps-head0") < y("vtab1") && y("vtab3") < y("newrow-0") && y("newrow-0") < y("ps-head1"), "Personal's tabs and New Tab sit under Personal");
        assert!(y("ps-head1") < y("vtab4") && y("vtab5") < y("newrow-1"), "and Work's under Work");
    }

    #[test]
    fn top_tab_strip_shows_only_the_active_personas_tabs_and_chip_switches_persona() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();
        let mut r = rt(ui);
        // Active is Work (tabs 4, 5): Personal's tabs (1, 2, 3) are hidden from the top strip.
        assert!(r.find("tab4").is_some() && r.find("tab5").is_some());
        assert!(r.find("tab1").is_none() && r.find("tab2").is_none() && r.find("tab3").is_none());
        assert_eq!(label_of(&r, "tab4"), "Inbox – Gmail, Work persona");
        assert_eq!(r.state.effective_accent(), "orange");

        // Remember tab 5 as Work's last active tab, then switch to Personal via the chip menu.
        r.click("tab5");
        r.frame(0.1);
        assert_eq!(r.state.active_id(), 5);
        r.click("persona-chip");
        r.frame(0.2);
        assert!(r.popup_menu().is_some());
        r.resolve_popup(Some(&format!("switch:{}", crate::persona::DEFAULT_ID))).unwrap();
        r.frame(0.3);
        assert_eq!(r.state.active_persona(), crate::persona::DEFAULT_ID);
        assert_eq!(r.state.effective_accent(), "blue");
        assert_eq!(label_of(&r, "persona-chip"), "Personal persona");
        assert!(r.find("tab1").is_some() && r.find("tab2").is_some() && r.find("tab3").is_some());
        assert!(r.find("tab4").is_none() && r.find("tab5").is_none());

        // Switching back to Work returns to tab 5 (its last active tab).
        r.click("persona-chip");
        r.frame(0.4);
        r.resolve_popup(Some(&format!("switch:{work}"))).unwrap();
        r.frame(0.5);
        assert_eq!(r.state.active_id(), 5);

        // ⌘1, ⌘9, ⌃Tab and ⌃⇧Tab stay within Work's visible tabs in top-tab layout.
        r.update(|ui, _| ui.select_visible_tab(1));
        assert_eq!(r.state.active_id(), 4, "⌘1 picks Work's first tab, not Personal's hidden tab");
        r.update(|ui, _| ui.select_visible_tab(9));
        assert_eq!(r.state.active_id(), 5, "⌘9 picks Work's last tab");
        r.update(|ui, _| ui.step_tab(1));
        assert_eq!(r.state.active_id(), 4, "⌃Tab wraps inside Work's visible tabs");
        r.update(|ui, _| ui.step_tab(-1));
        assert_eq!(r.state.active_id(), 5, "⌃⇧Tab wraps inside Work's visible tabs");

        // Opening the sidebar reveals every persona's tabs again, so ⌘1 reaches Personal's tab 1.
        r.update(|ui, _| {
            ui.prefs.sidebar = true;
            ui.select_visible_tab(1);
        });
        assert_eq!(r.state.active_id(), 1);
    }

    #[test]
    fn rail_starts_each_personas_run_with_its_icon_and_keeps_one_persona_plain() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_tabs(&mut ui);
        ui.prefs.layout = "side".into();
        let plain = rt(ui);
        assert!(plain.find(&format!("ps-rail-{}", crate::persona::DEFAULT_ID)).is_none(), "one persona draws no rail marker");

        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        ui.prefs.layout = "side".into();
        let work = ui.prefs.personas[1].id.clone();
        let mut r = rt(ui);
        let p_key = format!("ps-rail-{}", crate::persona::DEFAULT_ID);
        let w_key = format!("ps-rail-{work}");
        assert_eq!(label_of(&r, &p_key), "Personal persona");
        assert_eq!(label_of(&r, &w_key), "Work persona");
        assert_eq!(label_of(&r, "vtab4"), "Inbox – Gmail, Work persona");
        let y = |k: &str| rect(&r, k)[1];
        assert!(y(&p_key) < y("vtab1") && y("vtab3") < y(&w_key) && y(&w_key) < y("vtab4"));
        r.click(&p_key);
        r.frame(0.1);
        assert_eq!(r.state.active_persona(), crate::persona::DEFAULT_ID);
    }

    #[test]
    fn hud_starts_with_the_personas_icon_when_an_action_touches_identity() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();
        let mut r = rt(ui);
        r.update(|ui, tx| ui.set_status_for_persona("Filled ana@acme.com · Work · Hail Keychain".into(), Kind::Done, Some(work.clone()), tx));
        r.frame(0.1);
        assert_eq!(label_of(&r, "hud-persona"), "Work persona");

        // With one persona, no persona icon is shown on the HUD.
        let ui = Ui::headless();
        let mut r = rt(ui);
        r.update(|ui, tx| ui.set_status_for_persona("Filled you@gmail.com".into(), Kind::Done, Some(crate::persona::DEFAULT_ID.into()), tx));
        r.frame(0.1);
        assert!(r.find("hud-persona").is_none());
    }

    #[test]
    fn a_new_tab_goes_with_its_personas_tabs() {
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();
        assert_eq!(ui.insert_index(&work), 5, "after the last Work tab");
        assert_eq!(ui.insert_index(crate::persona::DEFAULT_ID), 3, "after the last Personal tab, before Work's");
        ui.select(0);
        assert_eq!(ui.active_persona(), crate::persona::DEFAULT_ID, "⌘T opens in the active tab's persona");
        ui.select(4);
        assert_eq!(ui.active_persona(), work);
    }

    #[test]
    fn each_persona_has_its_own_favorites_in_the_sidebar() {
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();
        ui.shared.library.lock().unwrap().get(&work).toggle_favorite("https://acme.atlassian.net/", "Jira");
        ui.select(0);
        assert!(ui.favorites.is_empty(), "Personal has none");
        ui.select(3);
        assert_eq!(ui.favorites.iter().map(|f| f.url.as_str()).collect::<Vec<_>>(), ["https://acme.atlassian.net/"]);
    }

    #[test]
    fn the_key_is_hollow_when_only_another_persona_has_a_login() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();
        ui.shared.login_origins.lock().unwrap().insert("https://mail.google.com".into(), vec![crate::persona::DEFAULT_ID.into()]);
        ui.tabs[3].login = true;
        assert_eq!(ui.key_button(&ui.tabs[3]), Some(KeyLook::Elsewhere(vec![crate::persona::DEFAULT_ID.into()])));
        assert_eq!(label_of(&rt(ui), "keybtn"), "No Work login. Saved in Personal.");

        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        ui.shared.login_origins.lock().unwrap().insert("https://mail.google.com".into(), vec![crate::persona::DEFAULT_ID.into(), work]);
        ui.tabs[3].login = true;
        assert_eq!(ui.key_button(&ui.tabs[3]), Some(KeyLook::Own));
        assert_eq!(label_of(&rt(ui), "keybtn"), "Fill saved password");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        assert!(rt(ui).find("keybtn").is_none(), "no login form, no key");
    }

    #[test]
    fn a_deleted_personas_logins_draw_no_key() {
        let mut ui = Ui::headless();
        demo_tabs(&mut ui);
        ui.shared.login_origins.lock().unwrap().insert("https://news.ycombinator.com".into(), vec!["0123456789abcdef4123456789abcdef".into()]);
        ui.tabs[1].login = true;
        assert_eq!(ui.key_button(&ui.tabs[1]), None, "a persona that's gone has no logins to offer");
    }

    #[test]
    fn typing_a_master_password_pauses_the_mic_and_resumes_when_focus_leaves() {
        let mut ui = Ui::headless();
        ui.shared.listening.store(true, Ordering::Relaxed);
        ui.shared.cancel.store(false, Ordering::Relaxed);

        ui.set_secret_typing(true);
        assert!(!ui.shared.listening.load(Ordering::Relaxed), "mic pauses while typing master password");
        assert!(ui.shared.cancel.load(Ordering::Relaxed), "in-flight voice capture cancels");

        ui.set_secret_typing(false);
        assert!(ui.shared.listening.load(Ordering::Relaxed), "mic resumes once focus leaves");

        // If the user explicitly muted the mic beforehand, leaving the password field keeps it muted.
        ui.shared.listening.store(false, Ordering::Relaxed);
        ui.set_secret_typing(true);
        ui.set_secret_typing(false);
        assert!(!ui.shared.listening.load(Ordering::Relaxed), "an already-muted mic stays muted");
    }

    #[test]
    fn save_banner_belongs_to_the_tab_expires_after_30s_and_leaves_on_site_change() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let work = ui.active_persona();
        let tab_id = ui.active_id();
        ui.tabs[ui.active].url = "https://github.com/".into();
        ui.tabs[ui.active].save_offer = Some(save_login::SaveOffer::new(
            "https://github.com".into(),
            "https://github.com".into(),
            "ana@acme.com".into(),
            "secret".into(),
            work.clone(),
            vault::KEYCHAIN_ID.into(),
            false,
            Some(30.0),
        ));
        let mut r = rt(ui);
        assert!(r.find("save-banner").is_some(), "banner renders on the Work tab");
        assert!(r.find("save-store").is_some() && r.find("save-dismiss").is_some() && r.find("save-confirm").is_some());

        // Switching to a Personal tab hides Work's banner (persona is bound to the tab).
        r.update(|ui, _| ui.select(0));
        r.frame(1.0);
        assert!(r.find("save-banner").is_none(), "Personal tab never shows Work's banner");

        // Switching back within 30s shows it again.
        r.update(|ui, _| ui.select(3));
        r.frame(2.0);
        assert!(r.find("save-banner").is_some());

        // Same-site navigation keeps the banner open.
        r.update(|ui, tx| ui.page_load(tab_id, "https://github.com/settings".into(), true, tx));
        r.frame(3.0);
        assert!(r.find("save-banner").is_some(), "same site keeps the banner");

        // Navigating away from the site dismisses it.
        r.update(|ui, tx| ui.page_load(tab_id, "https://news.ycombinator.com/".into(), true, tx));
        r.frame(4.0);
        assert!(r.find("save-banner").is_none(), "leaving the site dismisses the banner");

        // 30-second expiry dismisses the banner automatically in poll.
        r.update(|ui, _| {
            ui.tabs[ui.active].url = "https://github.com/".into();
            ui.tabs[ui.active].save_offer = Some(save_login::SaveOffer::new(
                "https://github.com".into(),
                "https://github.com".into(),
                "ana@acme.com".into(),
                "secret".into(),
                work.clone(),
                vault::KEYCHAIN_ID.into(),
                false,
                Some(35.0),
            ));
        });
        r.frame(10.0);
        assert!(r.find("save-banner").is_some());
        r.update(|ui, tx| {
            poll(ui, 35.0, tx);
        });
        r.frame(36.0);
        assert!(r.find("save-banner").is_none(), "banner leaves after 30 seconds");
    }

    #[test]
    fn failed_sign_in_drops_pending_and_never_save_is_per_persona() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        *ui.shared.config.lock().unwrap() = ui.prefs.clone();
        let tab_id = ui.active_id();
        let work = ui.active_persona();
        ui.tabs[ui.active].url = "https://github.com/login".into();
        let mut r = rt(ui);

        // Submit login, server reloads /login with password field still visible -> failed login.
        r.update(|ui, tx| {
            ui.login_submitted(tab_id, "https://github.com".into(), "ana@acme.com".into(), "wrong".into(), false, tx);
            ui.page_load(tab_id, "https://github.com/login?error=1".into(), false, tx);
            ui.page_load(tab_id, "https://github.com/login?error=1".into(), true, tx);
            ui.page_info(tab_id, String::new(), String::new(), String::new(), true, true, false, tx);
        });
        r.frame(0.5);
        assert!(r.state.tabs[r.state.active].pending_login.is_none(), "failed sign-in clears pending");
        assert!(r.state.tabs[r.state.active].save_offer.is_none(), "wrong password offers nothing");

        // Password-change form reloading the same settings page with empty password inputs (and no
        // error/alert) consumes pending_login and allows showing the banner even though t.login is true.
        r.update(|ui, tx| {
            ui.tabs[ui.active].url = "https://github.com/settings/security".into();
            ui.login_submitted(tab_id, "https://github.com".into(), "ana@acme.com".into(), "brand-new".into(), true, tx);
            ui.page_load(tab_id, "https://github.com/settings/security".into(), false, tx);
            ui.page_load(tab_id, "https://github.com/settings/security".into(), true, tx);
            // Reloaded empty WITH a visible error/alert (pw_invalid=true) drops pending and offers nothing.
            ui.page_info(tab_id, String::new(), String::new(), String::new(), true, true, true, tx);
            assert!(ui.tabs[ui.active].pending_login.is_none());
            assert!(ui.tabs[ui.active].save_offer.is_none());

            // SPA password-change form cleared immediately (<1.2s) does not fire prematurely,
            // and once settled (>=1.2s) consumes pending_login.
            ui.login_submitted(tab_id, "https://github.com".into(), "ana@acme.com".into(), "brand-new".into(), true, tx);
            ui.spa_login_check(tab_id, true, true, false, tx);
            assert!(ui.tabs[ui.active].pending_login.is_some(), "SPA change waits before accepting cleared fields");
            ui.tabs[ui.active].pending_login.as_mut().unwrap().submitted_at -= 2.0;
            ui.spa_login_check(tab_id, true, true, false, tx);
            assert!(ui.tabs[ui.active].pending_login.is_none(), "SPA change fires after settle delay");

            // Successful reload with cleared, valid form accepts the password-change banner even while t.login is true.
            let pending = save_login::PendingLogin::new("https://github.com".into(), "ana@acme.com".into(), "brand-new".into(), work.clone(), true, tx.clock());
            ui.tabs[ui.active].login = true;
            ui.show_save_offer(tab_id, pending, "ana@acme.com".into(), "https://github.com".into(), vault::KEYCHAIN_ID.into(), true, tx);
            assert!(ui.tabs[ui.active].save_offer.is_some(), "password-change banner shows over a cleared change form");
            // Follow-up page_info seeing the cleared form does not dismiss the password-change banner.
            ui.page_info(tab_id, String::new(), String::new(), String::new(), true, true, false, tx);
            assert!(ui.tabs[ui.active].save_offer.is_some(), "follow-up page_info keeps password-change banner");
            ui.tabs[ui.active].save_offer = None;
        });

        // Clicking "Not Now" dismisses without blacklisting; "Never for this site" blacklists only Work.
        r.update(|ui, tx| {
            ui.tabs[ui.active].save_offer = Some(save_login::SaveOffer::new(
                "https://github.com".into(),
                "https://github.com".into(),
                "ana@acme.com".into(),
                "pw".into(),
                work.clone(),
                vault::KEYCHAIN_ID.into(),
                false,
                None,
            ));
            let res = ui.never_save_offer(tx);
            assert_eq!(res, Some(("github.com".into(), "Work".into())));
        });
        assert!(r.state.prefs.persona(&work).unwrap().never_save.contains(&"https://github.com".to_owned()));
        assert!(r.state.prefs.persona(crate::persona::DEFAULT_ID).unwrap().never_save.is_empty(), "Personal isn't affected");

        // Accepting with no banner showing is refused.
        let (tx_rep, rx_rep) = std::sync::mpsc::channel();
        r.update(|ui, tx| ui.accept_save_offer(Some(tx_rep), tx));
        assert!(rx_rep.try_recv().unwrap().is_err(), "cannot save without a banner showing");
    }

    #[test]
    fn deleting_a_persona_takes_its_tabs_and_the_last_one_stays() {
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        *ui.shared.config.lock().unwrap() = ui.prefs.clone();
        let work = ui.prefs.personas[1].id.clone();
        ui.shared.library.lock().unwrap().get(&work).visit("https://acme.atlassian.net/", "Jira");
        ui.settings.login_persona = Some(work.clone());
        let mut r = rt(ui);
        r.update(|ui, tx| ui.delete_persona(&work, tx));
        r.frame(0.1);
        assert_eq!(r.state.prefs.personas.len(), 1);
        assert_eq!(r.state.shared.config().personas.len(), 1, "saved");
        assert_eq!(r.state.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [1, 2, 3], "its tabs went first");
        assert_eq!(r.state.settings.login_persona, None, "Passwords no longer filters on it");
        assert!(r.state.shared.library.lock().unwrap().get(&work).history.is_empty(), "its history went too");
        assert!(r.find("persona-chip").is_none(), "one persona again: no chip");
        r.update(|ui, tx| ui.delete_persona(crate::persona::DEFAULT_ID, tx));
        assert_eq!(r.state.prefs.personas.len(), 1, "the last persona can't be deleted");
    }

    #[test]
    fn a_page_that_cant_reopen_elsewhere_keeps_its_tab() {
        // Headless, WebKit can't make the new page: the tab mustn't be lost on the way.
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, tx| {
            ui.reopen_in(crate::persona::DEFAULT_ID, tx);
        });
        assert_eq!(r.state.tabs.len(), 5);
        assert_eq!(r.state.active_id(), 4);
    }

    #[test]
    fn letter_tiles_get_a_stable_color() {
        assert_eq!(letter_color("github.com"), letter_color("github.com"));
        assert_ne!(letter_color("github.com"), letter_color("news.ycombinator.com"));
    }

    fn tab_ids(r: &rune::Runtime<Ui>) -> Vec<u64> {
        r.state.tabs.iter().map(|t| t.id).collect()
    }

    #[test]
    fn dragging_a_top_tab_reorders_tabs_and_tracks_active() {
        let mut r = with_config(|_| {});
        let r1 = rect(&r, "tab1");
        let r3 = rect(&r, "tab3");
        let (x1, y1) = (r1[0] + r1[2] / 2.0, r1[1] + r1[3] / 2.0);
        let x3 = r3[0] + r3[2] / 2.0;

        r.pointer_down(x1, y1);
        r.frame(1.0 / 60.0);
        // Move past the middle of tab 2, then past tab 3.
        r.pointer_move(x1 + r1[2], y1);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [2, 1, 3]);
        assert_eq!(r.state.active, 1);

        r.pointer_move(x3 + 200.0, y1);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [2, 3, 1], "clamps cleanly at the end of the strip");
        assert_eq!(r.state.active, 2);
        assert_eq!(r.state.tab_drag.unwrap().offset, 0.0, "dragged tab does not fly past the last slot");

        r.pointer_up(x3 + 200.0, y1);
        r.frame(1.0 / 60.0);
        assert!(r.state.tab_drag.is_none());
        assert_eq!(tab_ids(&r), [2, 3, 1]);
        assert_eq!(r.state.active, 2);
        let (published, active) = r.state.shared.tabs.lock().unwrap().clone();
        assert_eq!((published.len(), active), (3, 2));
        assert_eq!(published[2].url, "https://en.wikipedia.org/wiki/Lisbon");
    }

    #[test]
    fn dragging_a_sidebar_tab_reorders_in_both_sidebar_and_rail() {
        // Expanded sidebar: drag first tab down past the second.
        let mut r = with_config(side);
        let v1 = rect(&r, "vtab1");
        let v2 = rect(&r, "vtab2");
        let (x, y1, y2) = (v1[0] + v1[2] / 2.0, v1[1] + v1[3] / 2.0, v2[1] + v2[3] / 2.0);
        r.pointer_down(x, y1);
        r.pointer_move(x, y2 + 4.0);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [2, 1, 3]);
        assert_eq!(r.state.active, 1);
        r.pointer_up(x, y2 + 4.0);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [2, 1, 3]);
        assert!(r.state.tab_drag.is_none());

        // Collapsed icon rail: drag last tab up to the top.
        let mut r = with_config(|c| c.layout = "side".into());
        let v1 = rect(&r, "vtab1");
        let v3 = rect(&r, "vtab3");
        let (x, y1, y3) = (v3[0] + v3[2] / 2.0, v1[1] + v1[3] / 2.0, v3[1] + v3[3] / 2.0);
        r.pointer_down(x, y3);
        r.pointer_move(x, y1 - 20.0);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [3, 1, 2]);
        assert_eq!(r.state.active, 0);
        r.pointer_up(x, y1 - 20.0);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [3, 1, 2]);
    }

    #[test]
    fn cancelling_a_tab_drag_restores_original_order() {
        let mut r = with_config(|_| {});
        let r1 = rect(&r, "tab1");
        let (x1, y1) = (r1[0] + r1[2] / 2.0, r1[1] + r1[3] / 2.0);
        r.pointer_down(x1, y1);
        r.pointer_move(x1 + r1[2], y1);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [2, 1, 3]);
        r.key(KeyEvent { key: Key::Escape, mods: Default::default() });
        r.frame(1.0 / 60.0);
        assert!(r.state.tab_drag.is_none());
        assert_eq!(tab_ids(&r), [1, 2, 3], "Escape puts the tab back where the drag started");
        assert_eq!(r.state.active, 0);
    }

    #[test]
    fn clicking_a_tab_or_its_close_button_does_not_reorder() {
        let mut r = with_config(|_| {});
        r.click("tab2");
        r.frame(0.1);
        assert_eq!((tab_ids(&r), r.state.active), (vec![1, 2, 3], 1));

        // Close button inside tab2 closes it without initiating a drag.
        let x_el = r
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("x") && e.path.contains("tab2"))
            .expect("close button in tab2");
        let (cx, cy) = (x_el.rect[0] + x_el.rect[2] / 2.0, x_el.rect[1] + x_el.rect[3] / 2.0);
        r.pointer_down(cx, cy);
        r.pointer_up(cx, cy);
        r.frame(0.1);
        assert_eq!(tab_ids(&r), [1, 3]);
        assert!(r.state.tab_drag.is_none());
    }

    #[test]
    fn toggle_sidebar_opens_and_closes_in_both_layouts() {
        // Top layout: toggles sidebar visibility.
        let mut r = with_config(|_| {});
        assert!(r.find("tabstrip").is_some() && r.find("sheet").is_none());
        r.update(|ui, tx| ui.toggle_sidebar(tx));
        r.frame(0.1);
        assert!(r.state.prefs.sidebar && r.find("sheet").is_some() && r.find("tabstrip").is_none());
        r.update(|ui, tx| ui.toggle_sidebar(tx));
        r.frame(0.1);
        assert!(!r.state.prefs.sidebar && r.find("sheet").is_none() && r.find("tabstrip").is_some());

        // Side layout: folds into rail and expands back out.
        let mut r = with_config(side);
        assert!(r.find("sb-head").is_some());
        r.update(|ui, tx| ui.toggle_sidebar(tx));
        r.frame(0.1);
        assert!(!r.state.prefs.sidebar && r.find("sb-head").is_none() && r.find("vtab1").is_some());
        r.update(|ui, tx| ui.toggle_sidebar(tx));
        r.frame(0.1);
        assert!(r.state.prefs.sidebar && r.find("sb-head").is_some());
    }

    #[test]
    fn session_persists_reordered_tabs_and_clears_when_setting_is_disabled() {
        let mut r = with_config(|_| {});
        r.state.simulating = false;
        r.state.session_ready = true;
        r.state.save_session();
        let initial = session::TabsState::load().expect("session saved");
        assert_eq!(initial.personas["default"].tabs.len(), 3);
        assert_eq!(initial.active, Some(session::ActiveTab { persona: "default".into(), pinned: false, index: 0 }));

        // Drag tab 1 past tab 2 and drop: saved session reflects the new order and active index.
        let r1 = rect(&r, "tab1");
        let (x1, y1) = (r1[0] + r1[2] / 2.0, r1[1] + r1[3] / 2.0);
        r.pointer_down(x1, y1);
        r.pointer_move(x1 + r1[2], y1);
        r.frame(1.0 / 60.0);
        r.pointer_up(x1 + r1[2], y1);
        r.frame(1.0 / 60.0);
        let after_drag = session::TabsState::load().expect("reordered session saved");
        assert_eq!(
            after_drag.personas["default"].tabs.iter().map(|t| t.url.as_str()).collect::<Vec<_>>(),
            ["https://news.ycombinator.com/", "https://en.wikipedia.org/wiki/Lisbon", "https://github.com/"]
        );
        assert_eq!(after_drag.active, Some(session::ActiveTab { persona: "default".into(), pinned: false, index: 1 }));

        // Turning off restore_tabs clears the saved open tabs when there are no pins.
        r.update(|ui, tx| ui.set_pref("restore_tabs", json!(false), tx));
        assert_eq!(session::TabsState::load(), None);

        // Turning it back on saves the current tabs again.
        r.update(|ui, tx| ui.set_pref("restore_tabs", json!(true), tx));
        assert_eq!(session::TabsState::load(), Some(after_drag));
        session::clear();
    }

    #[test]
    fn pinning_and_unpinning_respect_persona_boundaries_start_page_and_cap() {
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let work = ui.prefs.personas[1].id.clone();

        // Pin Work's second tab (Jira, index 4): it moves before Work's first tab (Gmail, index 3), never into Personal.
        assert_eq!(ui.pin_tab(4, true).unwrap(), "pinned the tab");
        assert_eq!(ui.tabs.iter().map(|t| (t.id, t.pinned)).collect::<Vec<_>>(), [(1, false), (2, false), (3, false), (5, true), (4, false)]);
        assert_eq!(ui.tabs[3].home_url, "https://acme.atlassian.net/");
        assert_eq!(ui.active_id(), 4, "active stays on the same tab");

        // Unpinning returns it to Work's regular tabs and clears home_url.
        assert_eq!(ui.pin_tab(3, false).unwrap(), "unpinned the tab");
        assert!(!ui.tabs[3].pinned && ui.tabs[3].home_url.is_empty());

        // Start Page cannot be pinned.
        ui.tabs.push(Tab { id: 99, persona: work.clone(), url: START.into(), zoom: 1.0, ..Tab::default() });
        let start_idx = ui.tabs.len() - 1;
        assert!(ui.pin_tab(start_idx, true).is_err());

        // Pin cap per persona (8).
        for n in 0..session::MAX_PINS_PER_PERSONA {
            ui.tabs.push(Tab { id: 100 + n as u64, persona: work.clone(), url: format!("https://p{n}.work.test/"), zoom: 1.0, ..Tab::default() });
            let idx = ui.tabs.len() - 1;
            assert!(ui.pin_tab(idx, true).is_ok(), "pin {n} succeeds");
        }
        ui.tabs.push(Tab { id: 200, persona: work.clone(), url: "https://overflow.work.test/".into(), zoom: 1.0, ..Tab::default() });
        let over_idx = ui.tabs.len() - 1;
        assert!(ui.pin_tab(over_idx, true).is_err(), "9th pin in the same persona is rejected");
        // Another persona can still pin independently.
        assert!(ui.pin_tab(0, true).is_ok(), "Personal has its own pin budget");
    }

    #[test]
    fn closing_a_pin_leaves_and_unloads_it_while_keeping_the_pin() {
        let mut ui = Ui::headless();
        demo_pins(&mut ui);
        // Active is Work's pin 4 (Mail), loaded and navigated away from home_url.
        ui.active = 3;
        ui.tabs[3].loaded = true;
        ui.tabs[3].url = "https://mail.google.com/mail/u/0/#inbox/msg123".into();

        ui.tabs[3].title = "Secret Email Subject".into();

        ui.close(3);
        assert!(ui.tabs[3].pinned, "the pin stays");
        assert!(!ui.tabs[3].loaded, "the pin's page is unloaded");
        assert_eq!(ui.tabs[3].url, "https://mail.google.com/", "URL resets to home_url");
        assert!(ui.tabs[3].title.is_empty(), "navigated-away title clears on reset");
        assert_eq!(ui.active_id(), 8, "leaves the pin for Work's open tab");

        // When ONLY pins exist and you ⌘W the active pin, a fresh Start Page tab opens so the pin stays unloaded.
        let mut only_pins = Ui::headless();
        only_pins.tabs = vec![Tab {
            id: 1,
            persona: crate::persona::DEFAULT_ID.into(),
            url: "https://mail.google.com/thread".into(),
            home_url: "https://mail.google.com/".into(),
            title: "Mail".into(),
            pinned: true,
            loaded: true,
            zoom: 1.0,
            ..Tab::default()
        }];
        only_pins.active = 0;
        only_pins.next_id = 2;
        only_pins.close(0);
        assert_eq!(only_pins.tabs.len(), 2);
        assert!(only_pins.tabs[0].pinned && !only_pins.tabs[0].loaded && only_pins.tabs[0].url == "https://mail.google.com/");
        assert_eq!(only_pins.active, 1);
        assert_eq!(only_pins.tabs[1].url, START);
    }

    #[test]
    fn pins_render_in_sidebar_and_top_strip_and_context_menu_pins_unpins_and_returns_home() {
        crate::i18n::apply("en");
        // Sidebar with two personas and pins.
        let mut ui = Ui::headless();
        demo_pins(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("side".into(), true);
        let mut r = rt(ui);
        let y = |k: &str| rect(&r, k)[1];
        assert!(y("ps-head0") < y("pins-0") && y("pins-0") < y("vtab3") && y("vtab3") < y("newrow-0"));
        assert!(y("ps-head1") < y("pins-1") && y("pins-1") < y("vtab8") && y("vtab8") < y("newrow-1"));

        // Right-click a regular tab (vtab8) -> Pin Tab.
        let (x, cy) = r.find("vtab8").unwrap();
        r.secondary_down(x, cy);
        r.secondary_up(x, cy);
        r.frame(0.1);
        let menu = r.popup_menu().expect("tab context menu opens");
        assert!(menu.find("pin").is_some_and(|i| i.is_enabled()));
        r.resolve_popup(Some("pin")).unwrap();
        r.frame(0.1);
        assert!(r.state.tabs.iter().find(|t| t.id == 8).unwrap().pinned);

        // Navigate pin 4 away from its home_url, right-click it -> Return to Pinned URL, then Unpin.
        r.state.tabs.iter_mut().find(|t| t.id == 4).unwrap().url = "https://mail.google.com/mail/u/0/#sent".into();
        r.frame(0.1);
        let (px, py) = r.find("pin4").unwrap();
        r.secondary_down(px, py);
        r.secondary_up(px, py);
        r.frame(0.1);
        let menu = r.popup_menu().expect("pin context menu opens");
        assert!(menu.find("home").is_some() && menu.find("unpin").is_some());
        r.resolve_popup(Some("home")).unwrap();
        r.frame(0.1);
        assert_eq!(r.state.tabs.iter().find(|t| t.id == 4).unwrap().url, "https://mail.google.com/");

        // Top layout shows the active persona's tabs only, with compact pin icon tabs first.
        let mut ui = Ui::headless();
        demo_pins(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("top".into(), false);
        let mut r = rt(ui);
        assert!(r.find("tab1").is_none(), "top strip hides inactive persona's tabs");
        let pin4 = rect(&r, "tab4");
        let sep_w = rect(&r, "tsep-pins-4");
        let reg8 = rect(&r, "tab8");
        assert_eq!(pin4[2], 34.0, "compact icon tab width");
        assert!(pin4[0] < sep_w[0] && sep_w[0] < reg8[0], "pins sit before regular tabs");
        assert!(reg8[2] > pin4[2], "regular tabs expand");

        // Switching to Personal shows Personal's pins and tabs in the top strip.
        r.update(|ui, _| ui.select(0));
        r.frame(0.1);
        let pin1 = rect(&r, "tab1");
        let sep_p = rect(&r, "tsep-pins-2");
        let reg3 = rect(&r, "tab3");
        assert_eq!(pin1[2], 34.0, "compact icon tab width");
        assert!(pin1[0] < sep_p[0] && sep_p[0] < reg3[0], "visual order matches persona's tabs");
        assert!(reg3[2] > pin1[2], "regular tabs expand");

        // Top strip still shows when there is a single pinned tab.
        let mut one_pin = Ui::headless();
        one_pin.tabs = vec![Tab {
            id: 1,
            persona: crate::persona::DEFAULT_ID.into(),
            url: "https://github.com/".into(),
            home_url: "https://github.com/".into(),
            title: "GitHub".into(),
            pinned: true,
            zoom: 1.0,
            ..Tab::default()
        }];
        assert!(rt(one_pin).find("tabstrip").is_some());
    }

    #[test]
    fn dragging_a_pin_reorders_only_within_its_own_persona() {
        let mut ui = Ui::headless();
        demo_pins(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("side".into(), true);
        let mut r = rt(ui);
        // Drag Personal's first pin (id 1) right past pin 2 and way further: swaps with pin 2, never enters Work.
        let p1 = rect(&r, "pin1");
        let (x, y) = (p1[0] + p1[2] / 2.0, p1[1] + p1[3] / 2.0);
        r.pointer_down(x, y);
        r.pointer_move(x + 200.0, y);
        r.frame(1.0 / 60.0);
        r.pointer_up(x + 200.0, y);
        r.frame(1.0 / 60.0);
        assert_eq!(tab_ids(&r), [2, 1, 3, 4, 5, 6, 7, 8], "pin 1 only reorders within Personal's pins");
    }

    #[test]
    fn background_runs_never_write_tabs_json_and_pins_survive_restore_tabs_off_and_persona_delete() {
        session::clear();
        let mut ui = Ui::headless();
        demo_pins(&mut ui);
        *ui.shared.config.lock().unwrap() = ui.prefs.clone();
        ui.simulating = false;
        ui.session_ready = true;

        // VOICE_BROWSER_BACKGROUND mode never writes tabs.json.
        ui.background = true;
        ui.save_session();
        assert_eq!(session::TabsState::load(), None, "background run must not write tabs.json");

        // Normal run writes pins + open tabs per persona.
        ui.background = false;
        ui.save_session();
        let saved = session::TabsState::load().expect("tabs.json written");
        let work = ui.prefs.personas[1].id.clone();
        assert_eq!(saved.personas["default"].pins.len(), 2);
        assert_eq!(saved.personas["default"].tabs.len(), 1);
        assert_eq!(saved.personas[&work].pins.len(), 4);
        assert_eq!(saved.personas[&work].tabs.len(), 1);

        // Turning off restore_tabs keeps the pins in tabs.json and drops only the open tabs.
        let mut r = rt(ui);
        r.update(|ui, tx| ui.set_pref("restore_tabs", json!(false), tx));
        let pins_only = session::TabsState::load().expect("pins survive restore_tabs=false");
        assert_eq!(pins_only.personas["default"].pins.len(), 2);
        assert!(pins_only.personas["default"].tabs.is_empty());
        assert_eq!(pins_only.personas[&work].pins.len(), 4);
        assert!(pins_only.personas[&work].tabs.is_empty());

        // Deleting Work removes both its pins and its open tabs from memory and from tabs.json.
        r.update(|ui, tx| ui.delete_persona(&work, tx));
        assert!(!r.state.tabs.iter().any(|t| t.persona == work), "all Work pins and tabs are gone");
        let after_delete = session::TabsState::load().expect("Personal's pins remain");
        assert!(!after_delete.personas.contains_key(&work));
        assert_eq!(after_delete.personas["default"].pins.len(), 2);
        session::clear();
    }

    #[test]
    fn switch_persona_returns_to_last_active_tab_and_rejects_unknown_names() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        let mut r = rt(ui);
        r.update(|ui, _| {
            ui.select(1); // Personal tab 2
            ui.select(4); // Work tab 5
        });
        let mut res = String::new();
        r.update(|ui, tx| res = ui.switch_persona("Personal", tx));
        assert!(res.starts_with("switched to Personal"), "{res}");
        assert_eq!(r.state.active, 1, "returned to Personal's last active tab");

        r.update(|ui, tx| res = ui.switch_persona("work", tx));
        assert!(res.starts_with("switched to Work"), "{res}");
        assert_eq!(r.state.active, 4, "returned to Work's last active tab (case-insensitive)");

        r.update(|ui, tx| res = ui.switch_persona("Nonexistent", tx));
        assert!(res.starts_with("error: there is no persona"), "{res}");
        assert_eq!(r.state.active, 4, "unknown persona never switches or invents one");

        r.update(|ui, tx| res = ui.open_in_persona("Nonexistent", Some("https://example.com".into()), false, tx));
        assert!(res.starts_with("error: there is no persona"), "{res}");
    }

    #[test]
    fn assistant_panel_shows_cross_fill_confirmation_buttons_and_cancel_clears_them() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        demo_personas(&mut ui);
        ui.prefs.panel = true;
        let tab_id = ui.active_id();
        let tab_persona = ui.active_persona();
        *ui.shared.pending_fill.lock().unwrap() = Some(fill::PendingFill {
            tab_id,
            tab_persona,
            account: vault::Account {
                origin: "https://mail.google.com".into(),
                username: "you@gmail.com".into(),
                persona: crate::persona::DEFAULT_ID.into(),
                source: "Hail Keychain",
                item_id: None,
            },
            their_label: "Personal".into(),
            here_label: "Work".into(),
            crossing: true,
        });
        ui.add_log(Role::Ask, "Use the Personal login you@gmail.com in this Work tab?".into(), false);
        let mut r = rt(ui);
        assert_eq!(label_of(&r, "cross-open"), "Open in Personal");
        assert_eq!(label_of(&r, "cross-fill"), "Fill Here Anyway");
        assert_eq!(label_of(&r, "cross-cancel"), "Cancel");

        r.click("cross-cancel");
        r.frame(0.1);
        assert!(r.state.shared.pending_fill.lock().unwrap().is_none(), "pending fill cleared");
        assert!(r.find("cross-fill").is_none(), "buttons dismissed");
        assert_eq!(r.state.log.last().map(|e| e.text.as_str()), Some("Didn't fill you@gmail.com."));
    }

    fn run_msg(r: &mut rune::Runtime<Ui>, f: impl FnOnce(&mut Ui, &mut Tx) -> String) -> String {
        let mut out = String::new();
        r.update(|ui, tx| out = f(ui, tx));
        out
    }

    #[test]
    fn history_and_downloads_open_once_per_persona_and_their_buttons_act() {
        let mut ui = Ui::headless();
        ui.allow_headless_tabs = true;
        let mut r = rt(ui);
        r.click("browse-history");
        r.click("browse-history");
        assert_eq!(r.state.tabs.iter().filter(|t| t.url == HISTORY).count(), 1, "the second press goes back to the same tab");
        assert_eq!(r.state.active_tab().map(|t| t.url.as_str()), Some(HISTORY));
        r.click("browse-downloads");
        assert_eq!(r.state.active_tab().map(|t| t.url.as_str()), Some(DOWNLOADS));

        let (history_tab, persona) = r.state.tabs.iter().find(|t| t.url == HISTORY).map(|t| (t.id, t.persona.clone())).unwrap();
        r.state.shared.library.lock().unwrap().get(&persona).visit("https://github.com/", "GitHub");
        r.state.shared.library.lock().unwrap().get(&persona).visit("https://news.ycombinator.com/", "HN");
        let forget = crate::page_action("vb://do/?a=forget&url=https%3A%2F%2Fgithub.com%2F").unwrap();
        r.update(move |ui, tx| ui.page_action(history_tab, forget, tx));
        let left = |r: &rune::Runtime<Ui>| r.state.shared.library.lock().unwrap().get(&persona).history.iter().map(|v| v.url.clone()).collect::<Vec<_>>();
        assert_eq!(left(&r), ["https://news.ycombinator.com/"]);
        let clear = crate::page_action("vb://do/?a=clear-history").unwrap();
        r.update(move |ui, tx| ui.page_action(history_tab, clear, tx));
        assert!(left(&r).is_empty());

        assert_eq!(tab_title(r.state.active_tab().unwrap()), "Downloads");
        r.update(|ui, tx| ui.open_tab(Some("https://example.com/a.zip".into()), false, tx));
        let before = r.state.tabs.len();
        r.update(|ui, tx| ui.download_started("https://example.com/a.zip".into(), "/tmp/a.zip".into(), tx));
        assert_eq!(r.state.tabs.len(), before - 1, "the blank tab the download link opened closes");
        assert_eq!(r.state.shared.downloads.lock().unwrap().active(), 1, "the toolbar button lights up while it runs");
        r.update(|ui, tx| ui.download_finished("https://example.com/a.zip".into(), true, tx));
        assert_eq!(r.state.shared.downloads.lock().unwrap().active(), 0);
    }

    #[test]
    fn closed_group_survives_relaunch_and_reopens_in_its_persona() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.allow_headless_tabs = true;
        demo_personas(&mut ui);
        let personal = ui.prefs.first_persona().id.clone();
        let work = ui.prefs.personas[1].id.clone();
        let mut r = rt(ui);

        // Group Personal's first two tabs as "Trip planning", then close the group (kept with 2 tabs).
        let msg = run_msg(&mut r, |ui, tx| ui.group_tabs("Trip planning", Some(&[0, 1]), tx));
        assert_eq!(msg, "grouped 2 tabs as \"Trip planning\"");
        let msg = run_msg(&mut r, |ui, tx| ui.close_group_by_name("the trip planning", tx));
        assert_eq!(msg, "closed group \"Trip planning\" (saved 2 tabs)");
        assert_eq!(r.state.tabs.len(), 3, "the 2 grouped tabs closed, leaving 1 Personal + 2 Work tabs");
        assert_eq!(r.state.groups.len(), 1);
        assert!(!r.state.groups[0].open && r.state.groups[0].tabs.len() == 2);

        // Save tabs.json and simulate a fresh relaunch through session::TabsState + startup_plan.
        let path = crate::config::dir().join("test-relaunch-groups.json");
        let _ = std::fs::remove_file(&path);
        r.state.session_snapshot().save_to(&path).unwrap();

        let loaded = session::TabsState::load_from(&path, std::path::Path::new("")).expect("tabs.json loaded");
        let mut next = Ui::headless();
        next.allow_headless_tabs = true;
        next.prefs.personas = r.state.prefs.personas.clone();
        next.tabs.clear();
        next.restore_groups_from(&loaded);
        let persona_ids: Vec<String> = next.prefs.personas.iter().map(|p| p.id.clone()).collect();
        let (plan, active) = session::startup_plan(vec![], vec![], true, false, &persona_ids, &personal, Some(loaded));
        next.restore_tabs(plan, active);
        assert_eq!(next.groups.len(), 1);
        assert!(!next.groups[0].open && next.groups[0].persona == personal);

        // Reopen the closed group while on a Work tab: its tabs reopen in Personal without closing loose tabs.
        let mut r2 = rt(next);
        let work_idx = r2.state.tabs.iter().position(|t| t.persona == work).unwrap();
        r2.state.select(work_idx);
        let msg = run_msg(&mut r2, |ui, tx| ui.open_group_by_name("my trip planning", tx));
        assert_eq!(msg, "opened group \"Trip planning\" (2 tabs) in Personal");
        assert_eq!(r2.state.tabs.len(), 5, "loose tabs stay open when a group reopens");
        assert_eq!(r2.state.active_persona(), personal, "reopened tabs belong to Personal");
        assert_eq!(r2.state.tabs[r2.state.active].group.as_deref(), Some("Trip planning"));
        assert!(r2.state.groups[0].open);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn group_name_resolution_prefers_active_persona_then_persona_then_other_persona_group() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.allow_headless_tabs = true;
        demo_groups(&mut ui);
        let personal = ui.prefs.first_persona().id.clone();
        let work = ui.prefs.personas[1].id.clone();
        // Add a group named "Work" inside Personal so we can test Tier 1 vs Tier 2 collision.
        ui.groups.push(groups::TabGroup {
            persona: personal.clone(),
            name: "Work".into(),
            open: false,
            collapsed: false,
            tabs: vec![groups::SavedTab { url: "https://personal-work.test/".into(), title: "Side Project".into(), ..Default::default() }],
        });
        let mut r = rt(ui);

        // Active tab is in Work: "Personal" matches persona Personal (Tier 2).
        assert_eq!(r.state.active_persona(), work);
        let msg = run_msg(&mut r, |ui, tx| ui.open_group_by_name("Personal", tx));
        assert_eq!(msg, "opened persona \"Personal\"");
        assert_eq!(r.state.active_persona(), personal);

        // Now active persona is Personal: "Work" matches Personal's group "Work" (Tier 1 beats persona Work).
        let msg = run_msg(&mut r, |ui, tx| ui.open_group_by_name("Work", tx));
        assert_eq!(msg, "opened group \"Work\" (1 tab) in Personal");
        assert_eq!(r.state.active_persona(), personal);

        // Still in Personal: "Hiring" matches Work's closed group (Tier 3) and opens it in Work.
        let msg = run_msg(&mut r, |ui, tx| ui.open_group_by_name("Hiring", tx));
        assert_eq!(msg, "opened group \"Hiring\" (4 tabs) in Work");
        assert_eq!(r.state.active_persona(), work);
    }

    #[test]
    fn tab_groups_never_cross_personas_and_delete_is_explicit() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.allow_headless_tabs = true;
        demo_personas(&mut ui);
        *ui.shared.config.lock().unwrap() = ui.prefs.clone();
        let work = ui.prefs.personas[1].id.clone();
        let mut r = rt(ui);

        // Trying to group a Personal tab (0) and a Work tab (3) together is rejected.
        let err = run_msg(&mut r, |ui, tx| ui.group_tabs("Mixed", Some(&[0, 3]), tx));
        assert!(err.starts_with("error: a tab group belongs to one persona"), "{err}");
        assert!(r.state.groups.is_empty());

        // Grouping within Work succeeds; closing the last live tab keeps the group closed rather than
        // deleting it silently, and deleting the group explicitly removes it.
        let ok = run_msg(&mut r, |ui, tx| ui.group_tabs("Sprint", Some(&[3]), tx));
        assert!(ok.ends_with("in group \"Sprint\""), "{ok}");
        let sprint_tab = r.state.tabs.iter().position(|t| t.group.as_deref() == Some("Sprint")).unwrap();
        r.update(|ui, _| ui.close(sprint_tab));
        assert_eq!(r.state.groups.len(), 1, "closing the last tab keeps the group as closed");
        assert!(!r.state.groups[0].open && r.state.groups[0].tabs.len() == 1);
        let _ = run_msg(&mut r, |ui, tx| ui.open_group_by_name("Sprint", tx));
        assert!(r.state.groups[0].open);
        r.update(|ui, _| ui.delete_group(&work, "Sprint"));
        assert!(r.state.groups.is_empty());
        assert!(r.state.tabs.iter().all(|t| t.group.is_none()), "deleting an open group keeps its tabs open as loose tabs");

        // Deleting a persona also removes its closed groups.
        let work_tab = r.state.tabs.iter().position(|t| t.persona == work).unwrap();
        let _ = run_msg(&mut r, |ui, tx| ui.group_tabs("Sprint", Some(&[work_tab]), tx));
        let _ = run_msg(&mut r, |ui, tx| ui.close_group_by_name("Sprint", tx));
        assert_eq!(r.state.groups.len(), 1);
        r.update(|ui, tx| ui.delete_persona(&work, tx));
        assert!(r.state.groups.is_empty(), "a deleted persona's groups go with it");
    }

    #[test]
    fn group_scenes_render_in_side_rail_and_top_layouts_and_support_click_interactions() {
        crate::i18n::apply("en");

        // Side layout: open group header, indented tabs (shifted right vs loose tab), closed group row.
        let mut ui = Ui::headless();
        ui.allow_headless_tabs = true;
        demo_groups(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("side".into(), true);
        let mut r = rt(ui);
        assert!(r.find("sgroup-1").is_some(), "open Q4 planning group row");
        assert!(r.find("sgroup-2").is_some(), "closed Hiring group row");
        assert!(r.find("vtab2").is_some() && r.find("vtab3").is_some(), "expanded group shows its tabs");

        // Clicking open group header collapses its tabs; clicking again expands them.
        r.click("sgroup-1");
        r.frame(0.1);
        assert!(r.find("vtab2").is_none(), "collapsed open group hides its tabs");
        r.click("sgroup-1");
        r.frame(0.1);
        assert!(r.find("vtab2").is_some(), "clicking again expands it");

        // Clicking closed Hiring group row reopens its 4 tabs.
        r.click("sgroup-2");
        r.frame(0.1);
        assert!(r.state.groups[2].open, "clicking closed group reopens it");
        assert_eq!(r.state.tabs.len(), 8);

        // Rail layout: open group container and closed group tile.
        let mut ui = Ui::headless();
        demo_groups(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("side".into(), false);
        let r = rt(ui);
        assert!(r.find("rgroup-1").is_some() && r.find("rgroup-2").is_some() && r.find("vtab2").is_some());

        // Top layout: open group capsule expanded into tabs + closed group capsule.
        let mut ui = Ui::headless();
        demo_groups(&mut ui);
        (ui.prefs.layout, ui.prefs.sidebar) = ("top".into(), false);
        let mut r = rt(ui);
        assert!(r.find("tgroup-1").is_some() && r.find("tgroup-2").is_some() && r.find("tab2").is_some());
        r.click("tghead-1");
        r.frame(0.1);
        assert!(r.find("tab2").is_none(), "top capsule collapses its tabs");
    }

    #[test]
    fn host_of_shows_filename_for_local_file_urls() {
        assert_eq!(super::host_of("file:///Users/israel/Downloads/interactive_mega_form_english.html"), "interactive_mega_form_english.html");
        assert_eq!(super::host_of("file:///tmp/my%20form.html"), "my form.html");
        assert_eq!(super::host_of("https://www.example.com/path"), "example.com");
    }

    #[test]
    fn context_menu_creates_new_group_renames_inline_and_opens_tab_in_group() {
        crate::i18n::apply("en");
        let mut ui = Ui::headless();
        ui.allow_headless_tabs = true;
        (ui.prefs.layout, ui.prefs.sidebar) = ("top".into(), false);
        ui.tabs = vec![
            Tab { id: 1, persona: crate::persona::DEFAULT_ID.into(), url: "https://x.com/home".into(), title: "X".into(), zoom: 1.0, ..Tab::default() },
            Tab { id: 2, persona: crate::persona::DEFAULT_ID.into(), url: "https://bitbucket.org/".into(), title: "Bitbucket".into(), zoom: 1.0, ..Tab::default() },
        ];
        ui.next_id = 3;
        let mut r = rt(ui);

        // With 0 groups, right-clicking a tab offers "Add to New Group" directly.
        let (x, y) = r.find("tab1").unwrap();
        r.secondary_down(x, y);
        r.secondary_up(x, y);
        r.frame(0.1);
        let menu = r.popup_menu().expect("tab context menu opens");
        assert!(menu.find("new-group").is_some(), "offers Add to New Group when no groups exist");
        r.resolve_popup(Some("new-group")).unwrap();
        r.frame(0.1);

        assert_eq!(r.state.groups.len(), 1);
        assert_eq!(r.state.groups[0].name, "Group");
        assert_eq!(r.state.tabs[0].group.as_deref(), Some("Group"));
        assert!(r.state.is_renaming_group(crate::persona::DEFAULT_ID, "Group"));
        assert!(r.find("group-rename").is_some(), "inline rename input renders in top strip");

        // Commit a custom name via rename editor.
        r.state.group_rename_edit = TextEdit::new("Research");
        r.update(|ui, tx| ui.commit_rename_group(tx));
        r.frame(0.1);
        assert!(r.state.group_rename.is_none());
        assert_eq!(r.state.groups[0].name, "Research");
        assert_eq!(r.state.tabs[0].group.as_deref(), Some("Research"));

        // With an existing group, right-clicking another tab offers "Add to Group" submenu containing
        // both "New Group" and the existing group ("Research").
        let (x2, y2) = r.find("tab2").unwrap();
        r.secondary_down(x2, y2);
        r.secondary_up(x2, y2);
        r.frame(0.1);
        let menu = r.popup_menu().expect("tab context menu opens with submenu");
        assert!(menu.find("new-group").is_some() && menu.find("add:0").is_some());
        r.resolve_popup(Some("add:0")).unwrap();
        r.frame(0.1);
        assert_eq!(r.state.tabs.iter().find(|t| t.id == 2).unwrap().group.as_deref(), Some("Research"));

        // Right-clicking the group capsule offers "New Tab in Group" and "Rename Group".
        let (gx, gy) = r.find("tghead-0").unwrap();
        r.secondary_down(gx, gy);
        r.secondary_up(gx, gy);
        r.frame(0.1);
        let gmenu = r.popup_menu().expect("group context menu opens");
        assert!(gmenu.find("new-tab").is_some() && gmenu.find("rename").is_some());
        r.resolve_popup(Some("new-tab")).unwrap();
        r.frame(0.1);
        assert_eq!(r.state.tabs.len(), 3);
        assert_eq!(r.state.tabs[r.state.active].group.as_deref(), Some("Research"));

        // Renaming from group context menu and cancelling leaves the name untouched; duplicate names
        // are rejected.
        let (gx, gy) = r.find("tghead-0").unwrap();
        r.secondary_down(gx, gy);
        r.secondary_up(gx, gy);
        r.frame(0.1);
        r.resolve_popup(Some("rename")).unwrap();
        r.frame(0.1);
        assert!(r.find("group-rename").is_some());
        r.state.group_rename_edit = TextEdit::new("Temporary");
        r.update(|ui, tx| ui.cancel_rename_group(tx));
        assert_eq!(r.state.groups[0].name, "Research");

        // In collapsed rail mode, starting rename expands the sidebar so the input is visible.
        (r.state.prefs.layout, r.state.prefs.sidebar) = ("side".into(), false);
        *r.state.shared.config.lock().unwrap() = r.state.prefs.clone();
        r.update(|ui, tx| ui.start_rename_group(crate::persona::DEFAULT_ID, "Research", tx));
        r.frame(0.1);
        assert!(r.state.prefs.sidebar, "rail expands sidebar to show inline rename");
        assert!(r.find("group-rename").is_some());
        r.update(|ui, tx| ui.cancel_rename_group(tx));
    }

    #[test]
    fn a_long_url_stays_inside_the_address_field() {
        let mut ui = Ui::headless();
        ui.tabs[0].url = "https://gemini.google.com/share/a07619f6a3dbbd3a36dd7e72bbef3af2?skid=4e31f98b-791a-4182-b35b-363338c47d82&extra=very-long-query-string-that-would-overflow-a-single-line-input".into();
        let mut r = rt(ui);
        r.update(|ui, tx| ui.focus_address(tx));
        r.frame(0.1);
        let field = rect(&r, "addr");
        let input = rect(&r, "url");
        assert!(
            input[0] + input[2] <= field[0] + field[2] + 0.5,
            "url input {input:?} overflows address field {field:?}"
        );
    }

    #[test]
    fn favicons_update_on_origin_change_reject_stale_callbacks_and_restore_from_library() {
        let mut ui = Ui::headless();
        ui.allow_headless_tabs = true;
        let persona = crate::persona::DEFAULT_ID.to_owned();
        ui.shared
            .library
            .lock()
            .unwrap()
            .get(&persona)
            .set_icon("https://x.com/home", "https://abs.twimg.com/responsive-web/client-web/icon-ios.png");
        ui.shared
            .library
            .lock()
            .unwrap()
            .get(&persona)
            .set_icon("https://bitbucket.org/team/repo", "https://cdn.bitbucket.test/apple-touch-icon.png");

        ui.tabs = vec![Tab {
            id: 1,
            persona: persona.clone(),
            url: "https://www.google.com/search?q=x".into(),
            title: "Google".into(),
            icon: "https://www.gstatic.com/images/branding/searchlogo/ico/favicon.ico".into(),
            loaded: true,
            zoom: 1.0,
            ..Tab::default()
        }];
        let mut r = rt(ui);

        // Navigating to x.com immediately replaces Google's icon on commit (`finished = false`),
        // before `didFinishNavigation` even fires.
        r.update(|ui, tx| ui.page_load(1, "https://x.com/home".into(), false, tx));
        assert_eq!(
            r.state.tabs[0].icon,
            "https://abs.twimg.com/responsive-web/client-web/icon-ios.png",
            "cross-origin navigation drops stale Google icon immediately"
        );

        // A delayed `page_info` callback from Google (stale origin) must NOT overwrite x.com's icon.
        r.update(|ui, tx| {
            ui.page_info(
                1,
                "https://www.google.com/search?q=x".into(),
                "https://www.gstatic.com/images/branding/searchlogo/ico/favicon.ico".into(),
                String::new(),
                false,
                false,
                false,
                tx,
            )
        });
        assert_eq!(
            r.state.tabs[0].icon,
            "https://abs.twimg.com/responsive-web/client-web/icon-ios.png",
            "stale page_info from previous origin is ignored"
        );

        // A real `page_info` from x.com updates the icon cleanly.
        r.update(|ui, tx| {
            ui.page_info(
                1,
                "https://x.com/home".into(),
                "https://abs.twimg.com/favicons/twitter.3.ico".into(),
                "https://abs.twimg.com/responsive-web/client-web/icon-ios.png".into(),
                false,
                false,
                false,
                tx,
            )
        });
        assert_eq!(r.state.tabs[0].icon, "https://abs.twimg.com/favicons/twitter.3.ico");

        // Returning to Start Page clears the icon.
        r.update(|ui, tx| ui.page_load(1, START.into(), false, tx));
        assert!(r.state.tabs[0].icon.is_empty(), "start page clears tab icon");

        // Restoring an unpinned tab without a saved icon (like Bitbucket) populates from library.
        let mut restored = Ui::headless();
        restored
            .shared
            .library
            .lock()
            .unwrap()
            .get(&persona)
            .set_icon("https://bitbucket.org/team/repo", "https://cdn.bitbucket.test/apple-touch-icon.png");
        restored.tabs.clear();
        restored.restore_tabs(
            vec![session::RestoredTab {
                persona: persona.clone(),
                pinned: false,
                group: None,
                url: "https://bitbucket.org/team/repo".into(),
                home_url: String::new(),
                title: "Repo".into(),
                icon: String::new(),
            }],
            0,
        );
        assert_eq!(restored.tabs[0].icon, "https://cdn.bitbucket.test/apple-touch-icon.png");

        // Data-URI raster PNG decodes cleanly; inline SVG data-URI is rejected as non-raster.
        let tiny_png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        assert!(is_fetchable_icon(tiny_png));
        assert!(decode_data_icon(tiny_png).is_some());
        assert!(!is_fetchable_icon("data:image/svg+xml;base64,PHN2Zz48L3N2Zz4="));
    }

    #[test]
    fn dragging_the_assistant_panel_edge_resizes_clamps_resets_and_never_jitters() {
        let mut r = with_config(|c| {
            c.layout = "side".into();
            c.sidebar = true;
            c.panel = true;
        });
        assert_eq!(rect(&r, "p-sheet")[2], PANEL_WIDTH);
        assert!(r.find("p-edge").is_some(), "assistant panel has a drag edge");

        // Trigger a concurrent animation (loading pulse) during drag to prove resize stays jitter-free.
        r.state.tabs[0].line.start(Some((true, 0.35)));
        let e = rect(&r, "p-edge");
        let (x0, y) = (e[0] + e[2] / 2.0, e[1] + e[3] / 2.0);
        r.pointer_down(x0, y);
        r.frame(1.0 / 60.0);
        assert!(r.state.resizing_split);

        // Drag left in 10px steps (widening the panel): every step must increase panel width
        // monotonically with zero backward bounce or fractional drift.
        let mut prev_w = rect(&r, "p-sheet")[2];
        for step in 1..=8 {
            r.pointer_move(x0 - step as f32 * 10.0, y);
            r.frame(1.0 / 60.0);
            let w = rect(&r, "p-sheet")[2];
            assert!(w >= prev_w, "panel width regressed on step {step}: {prev_w} -> {w}");
            assert!((w - w.round()).abs() < 0.01, "panel width should snap cleanly, got {w}");
            assert_eq!(r.state.shared.config().panel_width, PANEL_WIDTH, "nothing is saved mid-drag");
            prev_w = w;
        }
        assert_eq!(prev_w, PANEL_WIDTH + 80.0);

        // Release saves once and clears resizing_split.
        r.pointer_up(x0 - 80.0, y);
        r.frame(1.0 / 60.0);
        assert!(!r.state.resizing_split);
        assert_eq!((r.state.prefs.panel_width, r.state.shared.config().panel_width), (PANEL_WIDTH + 80.0, PANEL_WIDTH + 80.0));

        // Double-click resets back to default PANEL_WIDTH.
        let e2 = rect(&r, "p-edge");
        let (x2, y2) = (e2[0] + e2[2] / 2.0, e2[1] + e2[3] / 2.0);
        r.pointer_down(x2, y2);
        r.pointer_up(x2, y2);
        r.frame(0.05);
        r.pointer_down(x2, y2);
        r.pointer_up(x2, y2);
        r.frame(0.05);
        assert_eq!((r.state.prefs.panel_width, rect(&r, "p-sheet")[2]), (PANEL_WIDTH, PANEL_WIDTH));
    }

    #[test]
    fn narrow_window_with_sidebar_and_panel_keeps_every_region_in_bounds() {
        let mut ui = Ui::headless();
        demo_tabs(&mut ui);
        ui.prefs.layout = "side".into();
        ui.prefs.sidebar = true;
        ui.prefs.sidebar_width = SIDEBAR_MAX;
        ui.prefs.panel = true;
        ui.prefs.panel_width = PANEL_MAX;
        let mut r = rune::Runtime::new(ui, view, (860.0, 620.0), rune::Env::new(true, 1.0));
        r.frame(0.0);
        r.frame(0.05);
        let sheet = rect(&r, "sheet");
        let content = rect(&r, "content");
        let psheet = rect(&r, "p-sheet");
        assert!(content[2] >= 200.0, "page keeps usable width on narrow window: {content:?}");
        assert!(sheet[0] + sheet[2] < content[0], "sidebar never overlaps page");
        assert!(content[0] + content[2] < psheet[0], "page never overlaps assistant panel");
        assert!(psheet[0] + psheet[2] <= 860.0 + 0.5, "assistant panel stays inside window: {psheet:?}");
    }
}
