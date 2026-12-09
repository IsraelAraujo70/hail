//! Hail: a voice browser for the Mac, a web browser you drive with your voice.
//!
//! Threads: the UI thread runs Rune (every window the app draws) and owns every page's WKWebView
//! (`web`); the audio worker cuts the microphone into utterances; the voice thread transcribes
//! them; the agent thread turns each request into page actions, reaching the page through the UI
//! thread with `AppHandle::update`.
//!
//! The main window is a Rune view (toolbar, tabs, sidebar, assistant panel, voice HUD) with the
//! active tab's WKWebView laid over the hole it leaves for the page; the address suggestions sit
//! over the page in a Rune overlay panel. Settings is a second Rune window over the same state.

mod agent;
mod audio;
mod bitwarden;
mod chrome;
mod config;
mod dialogs;
mod downloads;
mod fill;
mod groups;
mod i18n;
mod history;
mod library;
mod load;
mod mascot;
mod media;
mod memory;
mod persona;
mod providers;
mod save_login;
mod session;
mod settings;
mod theme;
mod ui;
mod updater;
mod vault;
mod voice;
mod web;
#[cfg(test)]
mod bombadil_tests;
#[cfg(target_os = "macos")]
mod webkit_store;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rune::{App, AppHandle, AppSpec, ColorScheme, MacWindowOptions, MenuItem, Titlebar, Tx, WindowOptions};
use serde_json::{Value, json};

use agent::{Agent, Browser, Outcome};
use audio::AudioEvent;
use config::Config;
use i18n::{tr, tr_with};
use library::Libraries;
use ui::{Kind, Role, Ui};

pub const START: &str = "vb://start/";
/// Sites serve their full experience to Safari; WebKit's default user agent gets basic pages.
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What the UI or voice thread sends to the agent thread.
pub enum AgentCommand {
    Run { command: String, voice: bool },
    Resume,
    ClearPaused,
}

/// Summary of a paused/stopped run surfaced in the UI so the user can resume with one click or by voice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumableRun {
    pub command: String,
    pub steps_done: usize,
    pub reason: agent::PauseReason,
}

/// Splits `text` into trimmed sentence UTF-8 byte ranges for sentence-by-sentence TTS and live highlight.
pub fn split_sentence_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < len {
        let ch = text[i..].chars().next().unwrap();
        let next = i + ch.len_utf8();
        let is_break = match ch {
            '\n' => true,
            '.' | '!' | '?' => next == len || text[next..].starts_with(char::is_whitespace),
            _ => false,
        };
        if is_break {
            let slice = &text[start..next];
            let trim_start = start + (slice.len() - slice.trim_start().len());
            let trim_end = start + slice.trim_end().len();
            if trim_start < trim_end {
                ranges.push((trim_start, trim_end));
            }
            start = next;
        }
        i = next;
    }
    if start < len {
        let slice = &text[start..len];
        let trim_start = start + (slice.len() - slice.trim_start().len());
        let trim_end = start + slice.trim_end().len();
        if trim_start < trim_end {
            ranges.push((trim_start, trim_end));
        }
    }
    if ranges.is_empty() && !text.trim().is_empty() {
        let trim_start = text.len() - text.trim_start().len();
        let trim_end = text.trim_end().len();
        ranges.push((trim_start, trim_end));
    }
    ranges
}

#[derive(Default)]
struct SpeechState {
    epoch: u64,
    speaking: bool,
    paused: bool,
    current_text: String,
    sentence_idx: usize,
    child: Option<std::process::Child>,
    queue: VecDeque<String>,
}

/// Interruptible text-to-speech controller (`say` on macOS, `espeak-ng`/`espeak` on Linux).
/// Supports immediate stop, pause/resume (SIGSTOP/SIGCONT), sentence-level highlight tracking,
/// sequential queueing for back-to-back agent utterances, and playback speed changes without
/// restarting from the first sentence.
pub struct SpeechPlayer {
    pub speaking: AtomicBool,
    pub rate_pct: AtomicU32,
    state: Mutex<SpeechState>,
}

impl Default for SpeechPlayer {
    fn default() -> Self {
        Self {
            speaking: AtomicBool::new(false),
            rate_pct: AtomicU32::new(100),
            state: Mutex::new(SpeechState::default()),
        }
    }
}

impl SpeechPlayer {
    pub fn next_speed(rate_pct: u32) -> u32 {
        match rate_pct {
            ..=112 => 125,
            113..=137 => 150,
            138..=175 => 200,
            _ => 100,
        }
    }

    pub fn is_epoch(&self, epoch: u64) -> bool {
        self.state.lock().unwrap().epoch == epoch
    }

    fn kill_child(mut child: std::process::Child) {
        #[cfg(unix)]
        unsafe {
            // Resume before killing so a SIGSTOP'd child exits promptly.
            libc::kill(child.id() as libc::pid_t, libc::SIGCONT);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn spawn_tts(text: String, rate_pct: u32) -> Option<std::process::Child> {
        use std::io::Write;
        let clamped = rate_pct.clamp(75, 250);
        #[cfg(target_os = "macos")]
        let wpm = ((185 * clamped) / 100).to_string();
        #[cfg(target_os = "macos")]
        let candidates: &[(&str, Vec<&str>)] = &[("say", vec!["-r", wpm.as_str()])];
        #[cfg(not(target_os = "macos"))]
        let wpm = ((175 * clamped) / 100).to_string();
        #[cfg(not(target_os = "macos"))]
        let candidates: &[(&str, Vec<&str>)] = &[
            ("espeak-ng", vec!["-s", wpm.as_str(), "--stdin"]),
            ("espeak", vec!["-s", wpm.as_str(), "--stdin"]),
        ];

        for (bin, args) in candidates {
            // Text goes in on stdin (via a background writer thread so large unpunctuated text
            // never blocks on the OS pipe buffer) and can never be parsed as a CLI flag.
            if let Ok(mut child) = std::process::Command::new(bin)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let bytes = text.into_bytes();
                    std::thread::spawn(move || {
                        let _ = stdin.write_all(&bytes);
                    });
                }
                return Some(child);
            }
        }
        None
    }

    pub fn stop(&self, shared: &Shared) -> bool {
        let (was_speaking, old_child, stop_epoch) = {
            let mut st = self.state.lock().unwrap();
            let was = st.speaking;
            st.epoch += 1;
            st.speaking = false;
            st.paused = false;
            st.sentence_idx = 0;
            st.current_text.clear();
            st.queue.clear();
            self.speaking.store(false, Ordering::SeqCst);
            shared.mic.muted.store(false, Ordering::Relaxed);
            (was, st.child.take(), st.epoch)
        };
        if let Some(child) = old_child {
            Self::kill_child(child);
        }
        shared.ui(move |ui, _| {
            if ui.shared.speech.is_epoch(stop_epoch) {
                ui.tts_speaking = false;
                ui.tts_paused = false;
                ui.tts_text.clear();
                ui.tts_active_range = None;
            }
        });
        was_speaking
    }

    pub fn toggle_pause(&self, shared: &Shared) -> bool {
        let (next_paused, my_epoch) = {
            let mut st = self.state.lock().unwrap();
            if !st.speaking {
                return false;
            }
            let next_paused = !st.paused;
            st.paused = next_paused;
            #[cfg(unix)]
            if let Some(child) = st.child.as_ref() {
                let sig = if next_paused { libc::SIGSTOP } else { libc::SIGCONT };
                unsafe {
                    libc::kill(child.id() as libc::pid_t, sig);
                }
            }
            // Unmute mic while paused so the user can speak cleanly; mute again on resume.
            shared.mic.muted.store(!next_paused, Ordering::Relaxed);
            (next_paused, st.epoch)
        };
        shared.ui(move |ui, _| {
            if ui.shared.speech.is_epoch(my_epoch) {
                ui.tts_paused = next_paused;
            }
        });
        next_paused
    }

    pub fn cycle_speed(shared: &Arc<Shared>) -> u32 {
        let (next, restart) = {
            let st = shared.speech.state.lock().unwrap();
            let cur = shared.speech.rate_pct.load(Ordering::SeqCst);
            let next = Self::next_speed(cur);
            shared.speech.rate_pct.store(next, Ordering::SeqCst);
            let restart = (st.speaking && !st.paused && !st.current_text.is_empty()).then(|| (st.current_text.clone(), st.sentence_idx));
            (next, restart)
        };
        shared.ui(move |ui, _| {
            ui.tts_speed_pct = next;
        });
        // If actively speaking (and not paused), restart at the current sentence at the new speed
        // without clearing any queued agent utterances.
        if let Some((text, idx)) = restart {
            Self::speak_from(shared, &text, idx, true, true, false);
        }
        next
    }

    /// Speaks `text`. `force = true` (user-triggered Read Aloud) interrupts any active speech and
    /// clears queued announcements; `force = false` (agent-triggered) respects the voice-reply
    /// setting and queues sequentially behind an in-progress utterance so consecutive agent
    /// announcements never cut each other off.
    pub fn speak(shared: &Arc<Shared>, text: &str, force: bool) {
        Self::speak_from(shared, text, 0, force, force, force);
    }

    fn speak_from(shared: &Arc<Shared>, text: &str, start_idx: usize, force: bool, interrupt: bool, clear_queue: bool) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        eprintln!("[speak] at {}: {trimmed}", epoch.as_millis());
        if !force && !shared.config.lock().unwrap().speak {
            return;
        }
        // Speaking mutes the mic, which would cut a dictation; the answer stays in the conversation.
        if !force && shared.mic.dictating.load(Ordering::Relaxed) {
            return;
        }
        let ranges = split_sentence_ranges(trimmed);
        if ranges.is_empty() {
            return;
        }
        let start_idx = start_idx.min(ranges.len() - 1);
        let first_range = ranges[start_idx];
        let player = &shared.speech;

        let (my_epoch, old_child) = {
            let mut st = player.state.lock().unwrap();
            if !interrupt && st.speaking {
                st.queue.push_back(trimmed.to_owned());
                return;
            }
            st.epoch += 1;
            let my_epoch = st.epoch;
            let old_child = st.child.take();
            if clear_queue {
                st.queue.clear();
            }
            st.current_text = trimmed.to_owned();
            st.sentence_idx = start_idx;
            st.speaking = true;
            st.paused = false;
            player.speaking.store(true, Ordering::SeqCst);
            shared.mic.muted.store(true, Ordering::Relaxed);
            (my_epoch, old_child)
        };

        if let Some(child) = old_child {
            Self::kill_child(child);
        }

        let ui_text = trimmed.to_owned();
        shared.ui(move |ui, _| {
            if ui.shared.speech.is_epoch(my_epoch) {
                ui.tts_speaking = true;
                ui.tts_paused = false;
                ui.tts_text = ui_text;
                ui.tts_active_range = Some(first_range);
            }
        });

        let shared_bg = Arc::clone(shared);
        let initial_text = trimmed.to_owned();
        std::thread::spawn(move || {
            let mut cur_text = initial_text;
            let mut cur_start = start_idx;
            loop {
                let ranges = split_sentence_ranges(&cur_text);
                if !ranges.is_empty() {
                    let from = cur_start.min(ranges.len() - 1);
                    for (offset, &range) in ranges[from..].iter().enumerate() {
                        let idx = from + offset;
                        loop {
                            let (stale, paused) = {
                                let st = shared_bg.speech.state.lock().unwrap();
                                (st.epoch != my_epoch, st.paused)
                            };
                            if stale {
                                return;
                            }
                            if !paused {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(35));
                        }

                        let rate = shared_bg.speech.rate_pct.load(Ordering::SeqCst);
                        let Some(child) = Self::spawn_tts(cur_text[range.0..range.1].to_owned(), rate) else {
                            break;
                        };
                        let replaced = {
                            let mut st = shared_bg.speech.state.lock().unwrap();
                            if st.epoch != my_epoch {
                                drop(st);
                                Self::kill_child(child);
                                return;
                            }
                            #[cfg(unix)]
                            if st.paused {
                                unsafe {
                                    libc::kill(child.id() as libc::pid_t, libc::SIGSTOP);
                                }
                            }
                            st.sentence_idx = idx;
                            st.child.replace(child)
                        };
                        if let Some(prev) = replaced {
                            Self::kill_child(prev);
                        }
                        shared_bg.ui(move |ui, _| {
                            if ui.shared.speech.is_epoch(my_epoch) {
                                ui.tts_active_range = Some(range);
                            }
                        });

                        loop {
                            let (stale, done) = {
                                let mut st = shared_bg.speech.state.lock().unwrap();
                                if st.epoch != my_epoch {
                                    (true, true)
                                } else {
                                    let finished = match st.child.as_mut() {
                                        Some(ch) => match ch.try_wait() {
                                            Ok(Some(_)) | Err(_) => {
                                                st.child = None;
                                                true
                                            }
                                            Ok(None) => false,
                                        },
                                        None => true,
                                    };
                                    (false, finished)
                                }
                            };
                            if stale {
                                return;
                            }
                            if done {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(35));
                        }
                    }
                }

                // Check for another queued agent utterance before entering the acoustic tail.
                let queued_now = {
                    let mut st = shared_bg.speech.state.lock().unwrap();
                    if st.epoch != my_epoch {
                        return;
                    }
                    st.queue.pop_front().map(|next| {
                        st.current_text = next.clone();
                        st.sentence_idx = 0;
                        next
                    })
                };
                if let Some(next_text) = queued_now {
                    let next_range = split_sentence_ranges(&next_text).into_iter().next();
                    let ui_next = next_text.clone();
                    shared_bg.ui(move |ui, _| {
                        if ui.shared.speech.is_epoch(my_epoch) {
                            ui.tts_text = ui_next;
                            ui.tts_active_range = next_range;
                        }
                    });
                    cur_text = next_text;
                    cur_start = 0;
                    continue;
                }

                // Short acoustic tail so always-listening VAD doesn't catch room echo.
                std::thread::sleep(Duration::from_millis(180));
                let queued_after_tail = {
                    let mut st = shared_bg.speech.state.lock().unwrap();
                    if st.epoch != my_epoch {
                        return;
                    }
                    if let Some(next) = st.queue.pop_front() {
                        st.current_text = next.clone();
                        st.sentence_idx = 0;
                        Some(next)
                    } else {
                        st.speaking = false;
                        st.paused = false;
                        st.sentence_idx = 0;
                        st.current_text.clear();
                        shared_bg.speech.speaking.store(false, Ordering::SeqCst);
                        shared_bg.mic.muted.store(false, Ordering::Relaxed);
                        None
                    }
                };
                if let Some(next_text) = queued_after_tail {
                    let next_range = split_sentence_ranges(&next_text).into_iter().next();
                    let ui_next = next_text.clone();
                    shared_bg.ui(move |ui, _| {
                        if ui.shared.speech.is_epoch(my_epoch) {
                            ui.tts_text = ui_next;
                            ui.tts_active_range = next_range;
                        }
                    });
                    cur_text = next_text;
                    cur_start = 0;
                    continue;
                }
                shared_bg.ui(move |ui, _| {
                    if ui.shared.speech.is_epoch(my_epoch) {
                        ui.tts_speaking = false;
                        ui.tts_paused = false;
                        ui.tts_text.clear();
                        ui.tts_active_range = None;
                    }
                });
                break;
            }
        });
    }
}

/// State shared by the threads. The UI's own state lives in `Ui` on the UI thread; other threads
/// reach it through `ui(..)`.
pub struct Shared {
    pub config: Mutex<Config>,
    /// History and favorites, one library per persona.
    pub library: Arc<Mutex<Libraries>>,
    pub listening: AtomicBool,
    pub mic: Arc<audio::Control>,
    pub cancel: Arc<AtomicBool>,
    /// The agent is working on a request.
    pub working: AtomicBool,
    pub loading: AtomicBool,
    /// Interruptible text-to-speech playback state.
    pub speech: SpeechPlayer,
    /// Latest steering instruction (text, voice) sent by the user while the agent is already working.
    pub steer: Mutex<Option<(String, bool)>>,
    /// Unfinished run that can be resumed with one click or by voice.
    pub resumable: Mutex<Option<ResumableRun>>,
    /// Title, URL, persona, pin and group state of each tab and the active index, for the agent.
    pub tabs: Mutex<(Vec<agent::TabInfo>, usize)>,
    /// Closed tab groups published for `agent::Agent::page_state`.
    pub closed_groups: Mutex<Vec<agent::ClosedGroupSummary>>,
    /// Origins with a saved password and the personas that have one there (no passwords, no
    /// usernames), so page loads never touch the Keychain.
    pub login_origins: Mutex<HashMap<String, Vec<String>>>,
    /// A cross-persona (or unasked) login fill waiting for the user's explicit confirmation.
    pub pending_fill: Mutex<Option<fill::PendingFill>>,
    /// Past conversations, memories and skills, shared by the panel, Settings and the agent.
    pub memory: Arc<Mutex<memory::Store>>,
    /// Files pages downloaded (the Downloads page).
    pub downloads: Mutex<downloads::Downloads>,
    pub commands: Sender<AgentCommand>,
    pub app: OnceLock<AppHandle<Ui>>,
}

impl Shared {
    /// Runs `f` on the UI thread with the UI's state (dropped if the app is gone).
    pub fn ui(&self, f: impl FnOnce(&mut Ui, &mut Tx) + Send + 'static) {
        if let Some(app) = self.app.get() {
            app.update(f);
        }
    }

    pub fn status(&self, text: &str, kind: Kind) {
        self.status_for_persona(text, kind, None);
    }

    pub fn status_for_persona(&self, text: &str, kind: Kind, persona: Option<&str>) {
        let text = text.to_owned();
        let persona = persona.map(str::to_owned);
        self.ui(move |ui, tx| ui.set_status_for_persona(text, kind, persona, tx));
    }

    pub fn log(&self, role: Role, text: &str) {
        if !text.is_empty() {
            let text = text.to_owned();
            self.ui(move |ui, _| ui.add_log(role, text, false));
        }
    }

    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn stop_speaking(&self) -> bool {
        self.speech.stop(self)
    }

    pub fn toggle_pause_speaking(&self) -> bool {
        self.speech.toggle_pause(self)
    }

    pub fn cycle_tts_speed(self: &Arc<Self>) -> u32 {
        SpeechPlayer::cycle_speed(self)
    }

    pub fn has_resumable(&self) -> bool {
        self.resumable.lock().unwrap().is_some()
    }

    pub fn set_resumable(&self, next: Option<ResumableRun>) {
        *self.resumable.lock().unwrap() = next.clone();
        self.ui(move |ui, _| ui.resumable = next);
    }

    pub fn resume_agent(&self) {
        self.stop_speaking();
        self.set_resumable(None);
        let _ = self.commands.send(AgentCommand::Resume);
    }

    pub fn dismiss_resumable(&self) {
        self.set_resumable(None);
        let _ = self.commands.send(AgentCommand::ClearPaused);
    }
}

/// Reads the saved logins in the background (the Keychain may ask the user, which must never
/// freeze the window), then refreshes the origin list and the Settings → Passwords pane.
pub fn refresh_logins(shared: &Arc<Shared>) {
    let shared = shared.clone();
    std::thread::spawn(move || {
        let logins = vault::load().unwrap_or_else(|e| {
            eprintln!("[vault] {e}");
            Vec::new()
        });
        let personas: Vec<String> = shared.config.lock().unwrap().personas.iter().map(|p| p.id.clone()).collect();
        let (origins, list) = index_logins(&logins, &personas);
        *shared.login_origins.lock().unwrap() = origins;
        shared.ui(move |ui, _| {
            ui.settings.logins = Some(list);
            ui.sync_tabs();
        });
    });
}

/// What the window knows of the saved logins (no passwords): the personas with a login at each
/// origin, and the list Settings shows. A login of a persona that no longer exists (its deletion
/// still on its way out of the Keychain, or refused there) belongs to nobody: it's left out.
fn index_logins(logins: &[chrome::Login], personas: &[String]) -> (HashMap<String, Vec<String>>, Vec<settings::SavedLogin>) {
    let mut origins: HashMap<String, Vec<String>> = HashMap::new();
    let mut list = Vec::new();
    for l in logins.iter().filter(|l| personas.iter().any(|p| p == l.persona())) {
        let at = origins.entry(l.origin.clone()).or_default();
        if !at.iter().any(|p| p == l.persona()) {
            at.push(l.persona().to_owned());
        }
        list.push(settings::SavedLogin { origin: l.origin.clone(), username: l.username.clone(), persona: l.persona().to_owned() });
    }
    (origins, list)
}

/// The agent's view of the window: every call hops to the UI thread.
struct PageHandle(Arc<Shared>);

impl PageHandle {
    fn ask_ui(&self, rx: Receiver<String>, timeout: Duration) -> Result<String, String> {
        rx.recv_timeout(timeout).map_err(|_| "the page didn't answer".to_owned())
    }
}

impl Browser for PageHandle {
    fn eval(&self, expr: &str) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        let js = agent::wrap(expr);
        // On failure the reply sender is dropped with the callback and this times out.
        self.0.ui(move |ui, _| web::eval(ui.active_id(), &js, tx));
        let raw = self.ask_ui(rx, Duration::from_secs(8))?;
        let v: Value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        // Some webviews hand back the JSON of a string; unwrap one level.
        let v = match &v {
            Value::String(s) if s.starts_with('{') => serde_json::from_str(s).unwrap_or(v),
            _ => v,
        };
        match v.get("__error").and_then(Value::as_str) {
            Some(e) => Err(e.to_owned()),
            None => Ok(v),
        }
    }

    fn navigate(&self, url: &str) {
        self.0.loading.store(true, Ordering::Relaxed);
        let url = url.to_owned();
        self.0.ui(move |ui, _| ui.navigate(&url));
    }

    fn settle(&self) {
        let start = Instant::now();
        // Give a click that navigates time to report the load starting, checking cancel in small slices.
        for _ in 0..3 {
            if self.0.cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        while start.elapsed() < Duration::from_secs(6) {
            if self.0.cancel.load(Ordering::Relaxed) {
                return;
            }
            let st = self.eval("pageState()").unwrap_or_default();
            let ready = st["ready"].as_str().unwrap_or("loading");
            let searching = st["searching"].as_bool().unwrap_or(false);
            let quiet = st["quietMs"].as_u64().unwrap_or(0) >= 250;
            let loading = self.0.loading.load(Ordering::Relaxed);
            // Settled: loaded, no dropdown still searching, and the DOM still for a moment. Pages that
            // never stop animating (or waiting on ads) get through once the document is interactive.
            if (ready == "complete" && !loading && !searching && quiet)
                || (ready != "loading" && !searching && start.elapsed() > Duration::from_secs(2))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(75));
        }
    }

    fn wait_if_loading(&self) {
        if self.0.loading.load(Ordering::Relaxed) {
            self.settle();
        }
    }

    fn status(&self, text: &str, kind: &str) {
        self.0.status(text, Kind::parse(kind, text));
    }

    fn log(&self, role: &str, text: &str) {
        self.0.log(Role::parse(role), text);
    }

    fn speak(&self, text: &str) {
        SpeechPlayer::speak(&self.0, text, false);
    }

    fn tabs(&self) -> (Vec<agent::TabInfo>, usize) {
        self.0.tabs.lock().unwrap().clone()
    }

    fn personas(&self) -> Vec<String> {
        self.0.config.lock().unwrap().personas.iter().map(persona::Persona::label).collect()
    }

    fn closed_groups(&self) -> Vec<agent::ClosedGroupSummary> {
        self.0.closed_groups.lock().unwrap().clone()
    }

    fn new_tab(&self, url: Option<&str>) {
        self.0.loading.store(true, Ordering::Relaxed);
        let url = url.map(str::to_owned);
        self.0.ui(move |ui, tx| ui.open_tab(url, false, tx));
    }

    fn switch_tab(&self, index: usize) {
        self.0.ui(move |ui, _| ui.select(index));
    }

    fn close_tab(&self, index: Option<usize>) {
        self.0.ui(move |ui, _| ui.close(index.unwrap_or(ui.active)));
    }

    fn pin_tab(&self, on: bool) -> String {
        let (tx, rx) = mpsc::channel();
        self.0.ui(move |ui, _| {
            let _ = tx.send(ui.pin_active(on));
        });
        self.ask_ui(rx, Duration::from_secs(5)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn group_tabs(&self, name: &str, tabs: Option<&[usize]>) -> String {
        let (tx, rx) = mpsc::channel();
        let name = name.to_owned();
        let tabs = tabs.map(|t| t.to_vec());
        self.0.ui(move |ui, rtx| {
            let msg = ui.group_tabs(&name, tabs.as_deref(), rtx);
            let _ = tx.send(msg);
        });
        self.ask_ui(rx, Duration::from_secs(8)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn open_group(&self, name: &str) -> String {
        let (tx, rx) = mpsc::channel();
        let name = name.to_owned();
        self.0.ui(move |ui, rtx| {
            let msg = ui.open_group_by_name(&name, rtx);
            let _ = tx.send(msg);
        });
        self.ask_ui(rx, Duration::from_secs(8)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn close_group(&self, name: &str) -> String {
        let (tx, rx) = mpsc::channel();
        let name = name.to_owned();
        self.0.ui(move |ui, rtx| {
            let msg = ui.close_group_by_name(&name, rtx);
            let _ = tx.send(msg);
        });
        self.ask_ui(rx, Duration::from_secs(8)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn open_in_persona(&self, persona: &str, url: Option<&str>, close_current: bool) -> String {
        let (tx, rx) = mpsc::channel();
        let persona = persona.to_owned();
        let url = url.map(str::to_owned);
        self.0.loading.store(true, Ordering::Relaxed);
        self.0.ui(move |ui, rtx| {
            let res = ui.open_in_persona(&persona, url, close_current, rtx);
            let _ = tx.send(res);
        });
        self.ask_ui(rx, Duration::from_secs(8)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn switch_persona(&self, persona: &str) -> String {
        let (tx, rx) = mpsc::channel();
        let persona = persona.to_owned();
        self.0.ui(move |ui, rtx| {
            let res = ui.switch_persona(&persona, rtx);
            let _ = tx.send(res);
        });
        self.ask_ui(rx, Duration::from_secs(8)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn fill_login(&self, persona: Option<&str>, account: Option<&str>, require_confirm: bool) -> agent::FillOutcome {
        let (tx, rx) = mpsc::channel();
        let persona = persona.map(str::to_owned);
        let account = account.map(str::to_owned);
        self.0.ui(move |ui, _| ui.fill_login(persona, account, require_confirm, tx));
        rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| agent::FillOutcome::Message("error: the page didn't answer".into()))
    }

    fn pending_fill(&self) -> Option<(String, bool)> {
        self.0.pending_fill.lock().unwrap().as_ref().map(|p| (p.their_label.clone(), p.crossing))
    }

    fn answer_fill(&self, answer: fill::CrossAnswer) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        self.0.ui(move |ui, rtx| ui.answer_pending_fill(answer, tx, rtx));
        rx.recv_timeout(Duration::from_secs(30)).ok().flatten()
    }

    fn open_new_persona_settings(&self, name: Option<&str>) -> String {
        let (tx, rx) = mpsc::channel();
        let name = name.map(str::to_owned);
        self.0.ui(move |ui, rtx| {
            let res = ui.open_new_persona_settings(name, rtx);
            let _ = tx.send(res);
        });
        self.ask_ui(rx, Duration::from_secs(8)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn lock_passwords(&self) -> String {
        bitwarden::lock_all();
        self.0.status(tr("bw.status.locked"), Kind::Done);
        tr("bw.status.locked").to_owned()
    }

    fn save_offer(&self) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        self.0.ui(move |ui, _| {
            let _ = tx.send(ui.save_offer_summary());
        });
        rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
    }

    fn answer_save_offer(&self, answer: save_login::VoiceAnswer) -> Result<String, String> {
        let (tx, rx) = mpsc::channel();
        self.0.ui(move |ui, ui_tx| match answer {
            save_login::VoiceAnswer::Save => ui.accept_save_offer(Some(tx), ui_tx),
            save_login::VoiceAnswer::Dismiss => {
                let res = if ui.dismiss_save_offer() { Ok(tr("save.dismissed").into()) } else { Err("no save-password banner is showing".into()) };
                let _ = tx.send(res);
            }
            save_login::VoiceAnswer::Never => {
                let res = match ui.never_save_offer(ui_tx) {
                    Some((site, persona)) => Ok(tr_with("save.never_done", &[("site", &site), ("persona", &persona)])),
                    None => Err("no save-password banner is showing".into()),
                };
                let _ = tx.send(res);
            }
        });
        rx.recv_timeout(Duration::from_secs(30)).map_err(|_| "timed out saving the password".to_owned())?
    }

    fn acting(&self, on: bool) {
        self.0.ui(move |ui, _| ui.acting = on);
    }

    fn hands_off(&self) {
        self.0.ui(|_, _| web::release_all());
    }

    fn active_persona(&self) -> Option<(String, String, String)> {
        let (tx, rx) = mpsc::channel();
        self.0.ui(move |ui, _| {
            let _ = tx.send(ui.active_persona_info());
        });
        rx.recv_timeout(Duration::from_secs(2)).ok().flatten()
    }

    fn take_steer(&self) -> Option<String> {
        self.0.steer.lock().unwrap().take().map(|(text, _)| text)
    }
}

/// Requests handled on the spot, without the model.
enum Local {
    Pause,
    Resume,
    Cancel,
    StopSpeaking,
    ResumeAgent,
    LockPasswords,
}

/// What you say is not the interface language: both languages' phrases work whichever one the
/// window is in.
fn local_command(text: &str) -> Option<Local> {
    let t: String = text.to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == ' ').collect();
    match t.trim() {
        "stop listening" | "pause listening" | "stop listening please" | "go to sleep" | "mute" => Some(Local::Pause),
        "parar de ouvir" | "pare de ouvir" | "pausar a escuta" | "pausar escuta" | "silenciar" | "dormir" => Some(Local::Pause),
        "start listening" | "resume listening" | "wake up" | "unmute" => Some(Local::Resume),
        "voltar a ouvir" | "volte a ouvir" | "comecar a ouvir" | "começar a ouvir" | "continuar ouvindo" | "acordar" | "ativar o som" => Some(Local::Resume),
        "stop talking" | "be quiet" | "quiet" | "shut up" | "silence" | "stop reading" => Some(Local::StopSpeaking),
        "parar de falar" | "pare de falar" | "para de falar" | "silêncio" | "silencio" | "quieta" | "quieto" | "cala a boca" => Some(Local::StopSpeaking),
        "stop" | "cancel" | "never mind" | "nevermind" | "wait stop" => Some(Local::Cancel),
        "parar" | "pare" | "cancelar" | "cancela" | "deixa pra lá" | "deixa pra la" | "esquece" => Some(Local::Cancel),
        "resume" | "continue" | "keep going" | "retomar" | "retoma" | "continuar" | "continua" | "pode continuar" => Some(Local::ResumeAgent),
        "lock passwords" | "lock my passwords" | "lock bitwarden" | "lock vault" => Some(Local::LockPasswords),
        "bloquear senhas" | "bloquear minhas senhas" | "trancar senhas" | "bloquear bitwarden" | "bloquear cofre" => Some(Local::LockPasswords),
        _ => None,
    }
}

pub(crate) fn is_local_command(text: &str) -> bool {
    local_command(text).is_some()
}

/// A request heard or typed: handled locally, steered mid-run, or queued for the agent.
pub fn request(shared: &Arc<Shared>, text: &str, voice: bool) {
    request_inner(shared, text, voice, voice);
}

/// Retries a prior request from the UI (e.g. clicking Retry on the error banner): bypasses the
/// microphone `listening` gate while preserving whether the assistant should speak its reply.
pub fn retry_request(shared: &Arc<Shared>, text: &str, speak_reply: bool) {
    request_inner(shared, text, speak_reply, false);
}

fn request_inner(shared: &Arc<Shared>, text: &str, voice: bool, from_mic: bool) {
    let listening = shared.listening.load(Ordering::Relaxed);
    let heard = text.to_owned();
    // Any new input from the user silences active TTS playback immediately.
    shared.stop_speaking();
    match local_command(text) {
        Some(Local::Resume) => {
            shared.listening.store(true, Ordering::Relaxed);
            shared.ui(move |ui, tx| {
                ui.heard = heard;
                ui.set_listening(true);
                ui.set_status(tr("status.listening_again").into(), Kind::Done, tx);
            });
            shared.log(Role::Note, tr("status.listening_again"));
        }
        _ if !listening && from_mic => {}
        Some(Local::Pause) => {
            shared.listening.store(false, Ordering::Relaxed);
            shared.cancel.store(true, Ordering::Relaxed);
            shared.ui(move |ui, tx| {
                ui.heard = heard;
                ui.set_listening(false);
                let key = crate::hotkey_label(&ui.prefs.hotkey);
                ui.set_status(tr_with("status.paused", &[("key", &key)]), Kind::Done, tx);
            });
            shared.log(Role::Note, tr("note.paused"));
        }
        Some(Local::StopSpeaking) => {
            shared.ui(move |ui, tx| {
                ui.heard = heard;
                ui.set_status(tr("status.speech_stopped").into(), Kind::Done, tx);
            });
        }
        Some(Local::Cancel) => {
            shared.cancel.store(true, Ordering::Relaxed);
            shared.steer.lock().unwrap().take();
            shared.pending_fill.lock().unwrap().take();
            // "Cancel" answers a skill waiting for a yes, too.
            // (Let go of the store before logging: the log writes to it too.)
            let dropped = shared.memory.lock().unwrap().answer(false);
            if let Some(dropped) = dropped {
                shared.log(Role::Note, &dropped);
            }
            shared.ui(move |ui, tx| {
                web::release_all();
                ui.heard = heard;
                ui.set_status(tr("status.cancelled").into(), Kind::Done, tx);
            });
            shared.log(Role::Note, tr("status.cancelled"));
        }
        Some(Local::ResumeAgent) if shared.has_resumable() && !shared.working.load(Ordering::Relaxed) => {
            shared.ui(move |ui, _| {
                ui.heard = heard.clone();
                ui.add_log(Role::User, heard, voice);
            });
            shared.resume_agent();
        }
        Some(Local::LockPasswords) => {
            shared.ui(move |ui, tx| {
                ui.heard = heard;
                ui.lock_passwords(tx);
            });
        }
        Some(Local::ResumeAgent) | None => {
            // Only steer an active, non-cancelling run; if the run finishes in the tiny window
            // between reading `working` and writing `steer`, fall back cleanly to a normal Run
            // so user input is never silently stranded.
            let mut steering = shared.working.load(Ordering::SeqCst) && !shared.cancel.load(Ordering::SeqCst);
            if steering {
                // Words said in pieces while it works add up to one redirection, not the last piece.
                let mut steer = shared.steer.lock().unwrap();
                let joined = match steer.take() {
                    Some((before, _)) => format!("{before} {text}"),
                    None => text.to_owned(),
                };
                *steer = Some((joined, voice));
                drop(steer);
                if !shared.working.load(Ordering::SeqCst) || shared.cancel.load(Ordering::SeqCst) {
                    if let Some((cmd, v)) = shared.steer.lock().unwrap().take() {
                        steering = false;
                        shared.set_resumable(None);
                        let _ = shared.commands.send(AgentCommand::Run { command: cmd, voice: v });
                    }
                }
            } else {
                shared.set_resumable(None);
                let _ = shared.commands.send(AgentCommand::Run { command: text.to_owned(), voice });
            }
            shared.ui(move |ui, _| {
                ui.heard = heard.clone();
                if steering {
                    ui.add_steered_log(heard, voice);
                    ui.live_status = tr("panel.redirecting").to_owned();
                } else {
                    ui.add_log(Role::User, heard, voice);
                }
            });
        }
    }
}

/// Speech to cleaned-up text; None when nothing was said or transcription failed (error shown).
/// A dictation shows its progress in the composer, not the status line (whose busy state is the
/// agent's), and its words are never commands.
fn transcribe(shared: &Arc<Shared>, samples: &[f32], dictation: bool) -> Option<String> {
    let quiet_status = |shared: &Arc<Shared>| {
        if !dictation {
            shared.status("", Kind::Done);
        }
    };
    let config = shared.config();
    let filtered;
    let samples = if config.voice_silence_filter {
        filtered = voice::filter_silence(samples);
        if filtered.is_empty() {
            quiet_status(shared);
            return None;
        }
        &filtered[..]
    } else {
        samples
    };
    let speech = match providers::speech_provider(&config) {
        Ok(p) => p,
        Err(e) => {
            shared.status(&e, Kind::Error);
            // Credentials live in the Voice pane unless the assistant's provider is the same one.
            let pane = if config.voice_provider == config.agent_provider { settings::Pane::Assistant } else { settings::Pane::Voice };
            shared.ui(move |ui, tx| ui.open_settings(Some(pane), tx));
            return None;
        }
    };
    if !dictation {
        shared.status(tr("status.transcribing"), Kind::Busy);
    }
    let t0 = Instant::now();
    let raw = match speech.transcribe(&audio::wav(samples)) {
        Ok(t) => t,
        Err(e) => {
            shared.status(&e, Kind::Error);
            shared.log(Role::Error, &e);
            return None;
        }
    };
    let text = voice::process_transcript(&raw, &config, |s| !dictation && local_command(s).is_some());
    eprintln!("[voice] {:.1}s of audio -> \"{text}\" in {:.2}s", samples.len() as f32 / audio::RATE as f32, t0.elapsed().as_secs_f32());
    if text.is_empty() {
        quiet_status(shared);
        return None;
    }
    Some(text)
}

fn voice_thread(shared: Arc<Shared>, audio_rx: Receiver<AudioEvent>) {
    for ev in audio_rx {
        match ev {
            AudioEvent::Level(l) => shared.ui(move |ui, _| ui.set_level(l)),
            AudioEvent::Speaking(on) => shared.ui(move |ui, tx| ui.set_speaking(on, tx)),
            AudioEvent::Utterance(samples) => {
                if let Some(text) = transcribe(&shared, &samples, false) {
                    request(&shared, &text, true);
                }
            }
            // A dictation is words for the composer: never a command, never sent on its own.
            AudioEvent::Dictation(id, samples) => {
                eprintln!("[voice] dictation of {:.1}s", samples.len() as f32 / audio::RATE as f32);
                let text = if samples.is_empty() { None } else { transcribe(&shared, &samples, true) };
                shared.ui(move |ui, tx| ui.dictated(id, text.unwrap_or_default(), tx));
            }
        }
    }
}

fn agent_thread(shared: Arc<Shared>, commands: Receiver<AgentCommand>, idle: Sender<()>) {
    let page = PageHandle(shared.clone());
    // The provider id goes with the agent: switching provider starts fresh, like switching model.
    let mut agent: Option<(String, Agent)> = None;
    for cmd in commands {
        if matches!(cmd, AgentCommand::ClearPaused) {
            if let Some((_, a)) = &mut agent {
                a.clear_paused();
            }
            continue;
        }
        let config = shared.config();
        let client = match providers::chat_provider(&config) {
            Ok(c) => c,
            Err(e) => {
                shared.status(&e, Kind::Error);
                shared.log(Role::Error, &e);
                let _ = idle.send(());
                continue;
            }
        };
        let agent = match &mut agent {
            Some((provider, a)) if *provider == config.agent_provider && a.model == config.model => {
                a.client = client;
                a
            }
            slot => {
                // Carry any resumable checkpoint across provider/model switches so the visible
                // Resume banner and Agent state never diverge.
                let carried_paused = slot.as_mut().and_then(|(_, old)| old.take_paused());
                let mut fresh = Agent::new(client, config.model.clone());
                fresh.restore_paused(carried_paused);
                &mut slot.insert((config.agent_provider.clone(), fresh)).1
            }
        };
        agent.instructions = config.instructions.clone();
        agent.memory = shared.memory.clone();
        agent.show_cursor = config.show_cursor;
        shared.cancel.store(false, Ordering::SeqCst);
        shared.working.store(true, Ordering::SeqCst);
        shared.set_resumable(None);
        shared.ui(|ui, tx| {
            ui.busy = true;
            ui.stopping = false;
            ui.working_started = Some(Instant::now());
            ui.live_status = tr("status.thinking").to_owned();
            tx.wake_after(Duration::from_millis(500));
        });
        let outcome = match cmd {
            AgentCommand::Run { command, voice } => agent.run(&command, voice, &page, &shared.cancel),
            AgentCommand::Resume => agent.resume(&page, &shared.cancel),
            AgentCommand::ClearPaused => unreachable!(),
        };
        shared.working.store(false, Ordering::SeqCst);
        // Drain any steering instruction that arrived right as the run exited so it runs next
        // instead of being silently lost (unless the user explicitly cancelled).
        let unconsumed_steer = if shared.cancel.load(Ordering::SeqCst) {
            shared.steer.lock().unwrap().take();
            None
        } else {
            shared.steer.lock().unwrap().take()
        };
        shared.ui(|ui, _| {
            ui.busy = false;
            ui.stopping = false;
            ui.acting = false;
            ui.working_started = None;
            ui.live_status.clear();
        });
        // Surface resumable state whenever the agent stopped, was taken over, or paused at its step limit.
        let resumable = if unconsumed_steer.is_some() {
            None
        } else {
            agent.paused().map(|p| ResumableRun {
                command: p.command.clone(),
                steps_done: p.steps.len(),
                reason: p.reason,
            })
        };
        shared.set_resumable(resumable);
        // Skipper hops when a request lands and winces when one fails.
        let mood = match &outcome {
            Outcome::Done(_) | Outcome::Said(_) => Some(mascot::Mood::Done),
            Outcome::Failed(_) => Some(mascot::Mood::Error),
            _ => None,
        };
        if let Some(m) = mood {
            shared.ui(move |ui, tx| ui.flash(m, tx));
        }
        match outcome {
            Outcome::Done(s) => {
                shared.status_for_persona(&s, Kind::Done, agent.identity_persona.as_deref());
                shared.log(Role::Done, &s);
            }
            Outcome::Said(s) => shared.log(Role::Said, &s),
            Outcome::Asked(q) => shared.log(Role::Ask, &q),
            Outcome::Ignored => {
                shared.status("", Kind::Done);
                shared.log(Role::Note, tr("note.not_a_request"));
            }
            Outcome::Cancelled => {
                shared.status(tr("status.cancelled"), Kind::Done);
                shared.log(Role::Note, tr("status.cancelled"));
            }
            Outcome::TakenOver => {
                shared.status(tr("status.took_over"), Kind::Done);
                shared.log(Role::Note, tr("note.took_over"));
            }
            Outcome::Paused(n) => {
                let msg = tr_with("agent.paused_steps", &[("count", &n)]);
                shared.status(&msg, Kind::Done);
                shared.log(Role::Note, &msg);
            }
            Outcome::Failed(e) => {
                shared.status(&e, Kind::Error);
                shared.log(Role::Error, &e);
            }
        }
        if let Some((steer_cmd, steer_voice)) = unconsumed_steer {
            let _ = shared.commands.send(AgentCommand::Run { command: steer_cmd, voice: steer_voice });
            continue;
        }
        let _ = idle.send(());
    }
}

/// `--simulate a.wav b.wav`: feed recorded commands instead of the microphone, at the pace of
/// someone speaking them, then quit. Tests the whole loop on machines without a mic.
fn simulate(files: Vec<String>, audio_tx: Sender<AudioEvent>, idle: Receiver<()>, shared: Arc<Shared>) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        for f in files {
            let bytes = std::fs::read(&f).unwrap_or_else(|e| panic!("{f}: {e}"));
            let samples = audio::read_wav(&bytes).expect("16 kHz mono wav");
            let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            eprintln!("[simulate] {} starts at {}", f, epoch.as_millis());
            let _ = audio_tx.send(AudioEvent::Speaking(true));
            for chunk in samples.chunks(audio::RATE as usize / 10) {
                let _ = audio_tx.send(AudioEvent::Level(audio::Vad::rms(chunk)));
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = audio_tx.send(AudioEvent::Speaking(false));
            let _ = audio_tx.send(AudioEvent::Utterance(samples));
            let _ = idle.recv_timeout(Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(1800));
        }
        std::thread::sleep(Duration::from_secs(2));
        shared.ui(|ui, tx| ui.quit(tx));
    });
}

pub const HISTORY: &str = "vb://history/";
pub const DOWNLOADS: &str = "vb://downloads/";

type Page = wry::http::Response<std::borrow::Cow<'static, [u8]>>;

fn page(content_type: &str, body: String) -> Page {
    wry::http::Response::builder().header("Content-Type", content_type).body(std::borrow::Cow::Owned(body.into_bytes())).unwrap()
}

/// Every `vb://` page a tab in `persona` asks for: History, Downloads (and its live list), or the Start Page.
pub fn vb_page(shared: &Shared, persona: &str, uri: &str) -> Page {
    let u = url::Url::parse(uri).ok();
    match (u.as_ref().and_then(|u| u.host_str()), u.as_ref().map_or("/", |u| u.path())) {
        (Some("history"), _) => history_page(shared, persona),
        (Some("downloads"), "/data") => page("application/json", json!(shared.downloads.lock().unwrap().page_rows()).to_string()),
        (Some("downloads"), _) => downloads_page(shared),
        _ => start_page(shared, persona),
    }
}

/// Fills an internal page's template with its language, title and data.
fn fill_page(template: &str, title: &str, data: &Value) -> Page {
    let html = template.replace("__LANG__", i18n::current().tag()).replace("__TITLE__", title).replace("__DATA__", &data.to_string().replace("</", "<\\/"));
    page("text/html; charset=utf-8", html)
}

/// `vb://history/`: the persona's visited pages, newest first, by day and searchable.
fn history_page(shared: &Shared, persona: &str) -> Page {
    let words = json!({
        "search": tr("browsing.search"), "clear": tr("browsing.clear"), "confirm": tr("browsing.clear_confirm"),
        "today": tr("browsing.today"), "yesterday": tr("browsing.yesterday"), "empty": tr("browsing.empty"),
        "no_match": tr("browsing.no_match"), "remove": tr("browsing.remove"),
    });
    let data = {
        let mut libs = shared.library.lock().unwrap();
        let lib = libs.get(persona);
        let rows: Vec<Value> = lib.history.iter().map(|v| json!({"url": v.url, "title": v.title, "last": v.last, "icon": lib.icons.get(library::host(&v.url))})).collect();
        json!({"history": rows, "t": words})
    };
    fill_page(include_str!("history.html"), tr("browsing.title"), &data)
}

/// `vb://downloads/`: the files pages downloaded, with Open and Show in Finder.
fn downloads_page(shared: &Shared) -> Page {
    let words = json!({
        "clear": tr("downloads.clear"), "open": tr("downloads.open"), "reveal": tr("downloads.reveal"), "remove": tr("downloads.remove"),
        "active": tr("downloads.active"), "failed": tr("downloads.failed"), "missing": tr("downloads.missing"), "empty": tr("downloads.empty"),
    });
    let data = json!({"downloads": shared.downloads.lock().unwrap().page_rows(), "t": words});
    fill_page(include_str!("downloads.html"), tr("downloads.title"), &data)
}

/// What a History or Downloads page asked for with a `vb://do/?a=…` link (only those pages may).
pub fn page_action(url: &str) -> Option<Vec<(String, String)>> {
    let u = url::Url::parse(url).ok()?;
    (u.scheme() == "vb" && u.host_str() == Some("do")).then(|| u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
}

/// The `vb://start/` page of a tab in `persona`: that persona's favorites and most visited sites,
/// under its name when there are several.
pub fn start_page(shared: &Shared, persona: &str) -> Page {
    let (mode, hotkey, name, a11y, color, ink_light, ink_dark, icon) = {
        let c = shared.config.lock().unwrap();
        let (name, a11y, color, ink_light, ink_dark, icon) = if c.personas.len() > 1 {
            let p = c.persona(persona).unwrap_or_else(|| c.first_persona());
            let label = p.label();
            let a11y = tr_with("persona.a11y", &[("persona", &label)]);
            (
                label,
                a11y,
                theme::accent_hex(&p.color).unwrap_or_default(),
                theme::persona_ink(&p.color, false).hex(),
                theme::persona_ink(&p.color, true).hex(),
                p.icon.clone(),
            )
        } else {
            (String::new(), String::new(), String::new(), String::new(), String::new(), String::new())
        };
        (c.mic_mode.clone(), hotkey_label(&c.hotkey), name, a11y, color, ink_light, ink_dark, icon)
    };
    let hint = match mode.as_str() {
        "push" => tr_with("start.hint_push", &[("hotkey", &hotkey)]),
        "toggle" => tr_with("start.hint_toggle", &[("hotkey", &hotkey)]),
        _ => tr("start.hint_always").to_owned(),
    };
    // The page's own words, in the interface language; the page is rebuilt when the language changes.
    let words = json!({
        "where_to": tr("start.where_to"),
        "chips": [tr("start.chip_youtube"), tr("start.chip_flights"), tr("start.chip_hacker_news")],
        "favorites": tr("start.favorites"),
        "frequent": tr("start.frequent"),
        "skipper": tr("mascot.idle"),
    });
    let data = {
        let mut libs = shared.library.lock().unwrap();
        let lib = libs.get(persona);
        json!({
            "favorites": lib.favorites.iter().take(24).collect::<Vec<_>>(),
            "frequent": lib.frequent(12),
            "hint": hint,
            "persona": name,
            "persona_a11y": a11y,
            "color": color,
            "ink_light": ink_light,
            "ink_dark": ink_dark,
            "icon": icon,
            "t": words,
        })
    };
    fill_page(include_str!("start.html"), tr("start.title"), &data)
}

/// "alt+Space" → "⌥Space", the way macOS writes shortcuts.
pub fn hotkey_label(spec: &str) -> String {
    spec.split('+')
        .map(|p| match p.to_ascii_lowercase().as_str() {
            "alt" | "option" => "⌥".to_owned(),
            "shift" => "⇧".to_owned(),
            "ctrl" | "control" => "⌃".to_owned(),
            "super" | "cmd" | "command" | "meta" => "⌘".to_owned(),
            _ => p.trim_start_matches("Key").trim_start_matches("Digit").to_owned(),
        })
        .collect()
}

/// The request in a start-page chip link, `vb://command/?q=Open%20YouTube` → "Open YouTube".
pub fn command_link(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    (u.scheme() == "vb" && u.host_str() == Some("command")).then(|| u.query_pairs().find(|(k, _)| k == "q").map(|(_, v)| v.into_owned()))?
}

/// A link another app opened with Hail, if it's a web page (the only schemes the bundle claims).
fn web_link(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.into())
}

fn open_incoming_url(ui: &mut Ui, url: String, tx: &mut Tx) {
    if ui.tabs.is_empty() {
        ui.launch_urls.push(url);
    } else {
        ui.open_tab(Some(url), false, tx);
    }
}

/// `App::on_open_url`: links the system hands Hail as the default browser open in a new tab. The
/// one that launched the app arrives before the first tabs open, so it joins them instead.
fn open_link(ui: &mut Ui, url: &str, tx: &mut Tx) {
    let Some(url) = web_link(url) else { return };
    open_incoming_url(ui, url, tx);
}

/// Decodes the standard XML character entities that appear in XML `.webloc` plists (especially
/// `&amp;` in query strings).
fn decode_xml_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            out.push('&');
            break;
        };
        let entity = &rest[..semi];
        if entity.contains('&') {
            out.push('&');
            continue;
        }
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32),
            s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
        } else {
            out.push('&');
            out.push_str(entity);
            out.push(';');
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// Extracts the `http`/`https` URL from an XML `.webloc` plist (`<key>URL</key><string>...</string>`).
fn parse_webloc_xml(xml: &str) -> Option<String> {
    let after_key = xml.split_once("<key>URL</key>")?.1;
    let after_open = after_key.trim_start().strip_prefix("<string>")?;
    let raw = after_open.split_once("</string>")?.0.trim();
    web_link(&decode_xml_entities(raw))
}

/// Extracts the `http`/`https` URL from a `.url` internet shortcut (`[InternetShortcut]\nURL=...`).
fn parse_url_shortcut(contents: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.len() > 4 && trimmed[..4].eq_ignore_ascii_case("url=") {
            return web_link(trimmed[4..].trim());
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn read_webloc_plist(path: &std::path::Path) -> Option<String> {
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSDictionary, NSString};
    let path_str = path.to_str()?;
    objc2::rc::autoreleasepool(|_| {
        let ns_path = NSString::from_str(path_str);
        // SAFETY: reads a plist dictionary from `ns_path`; Apple plists use string keys and
        // arbitrary Foundation values, checked via `downcast_ref::<NSString>()` before use.
        #[allow(deprecated)]
        let dict: objc2::rc::Retained<NSDictionary<NSString, AnyObject>> =
            unsafe { NSDictionary::dictionaryWithContentsOfFile(&ns_path) }?;
        let key = NSString::from_str("URL");
        let val = dict.objectForKey(&key)?;
        let url_str = val.downcast_ref::<NSString>()?;
        web_link(&url_str.to_string())
    })
}

/// Turns a local file opened with Hail into the URL to open: `.webloc` / `.url` shortcuts resolve
/// to their `http(s)` target, and local documents (`.html`, `.svg`, `.pdf`, ...) become `file://`.
fn file_target_url(path: &std::path::Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let ext = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("webloc") => {
            #[cfg(target_os = "macos")]
            if let Some(url) = read_webloc_plist(path) {
                return Some(url);
            }
            let xml = std::fs::read_to_string(path).ok()?;
            return parse_webloc_xml(&xml);
        }
        Some("url") => {
            let text = std::fs::read_to_string(path).ok()?;
            return parse_url_shortcut(&text);
        }
        _ => {}
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    url::Url::from_file_path(&abs).ok().map(String::from)
}

/// `App::on_open_files`: local documents (HTML, PDF, SVG, `.webloc`, ...) opened from Finder
/// (double-click, Open With, Dock drop, `open -a Hail <file>`) open in new tabs.
fn open_files(ui: &mut Ui, paths: &[std::path::PathBuf], tx: &mut Tx) {
    for path in paths {
        if let Some(url) = file_target_url(path) {
            open_incoming_url(ui, url, tx);
        }
    }
}

/// Resolves a CLI positional argument: existing local files open as `file://` (or `.webloc` target),
/// everything else normalizes like an address-bar entry.
fn cli_target_url(arg: &str) -> String {
    let trimmed = arg.trim();
    if !trimmed.contains("://") && !trimmed.starts_with("about:") {
        if let Some(url) = file_target_url(std::path::Path::new(trimmed)) {
            return url;
        }
    }
    agent::normalize_url(trimmed)
}

pub fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(i18n::thousands());
        }
        out.push(c);
    }
    out
}

pub fn color_scheme(name: &str) -> ColorScheme {
    match name {
        "light" => ColorScheme::Light,
        "dark" => ColorScheme::Dark,
        _ => ColorScheme::System,
    }
}

/// The menu bar, in the interface language. Items with a key equivalent work wherever focus is, the
/// page included. Each item keeps one id whatever its title says; the menu a title belongs to is
/// named in English here and shown in the language by `rune_label`. After the language changes
/// the app sets this menu again (`apply_language`).
pub fn menu() -> Vec<MenuItem<Ui>> {
    let key = |s: &str| s.parse().expect("valid shortcut");
    let item = |menu: &str, id: &str, title: &str, shortcut: Option<&str>, f: fn(&mut Ui, &mut Tx)| {
        let it = MenuItem::new(title, f).id(id).menu(menu);
        match shortcut {
            Some(s) => it.key_equivalent(key(s)),
            None => it,
        }
    };
    let mut items = vec![
        MenuItem::about(tr("menu.about"), |ui: &mut Ui, tx| ui.open_settings(Some(settings::Pane::Updates), tx)).id("about"),
        MenuItem::new(tr("menu.settings"), |ui: &mut Ui, tx| ui.open_settings(None, tx)).id("settings").key_equivalent(key("cmd+comma")),
        MenuItem::new(tr("menu.check_updates"), |ui: &mut Ui, tx| {
            ui.open_settings(Some(settings::Pane::Updates), tx);
            ui.check_updates(true);
        })
        .id("check-update"),
        item("File", "new-tab", tr("menu.new_tab"), Some("cmd+t"), |ui, tx| ui.open_tab(None, true, tx)),
        item("File", "open-location", tr("menu.open_location"), Some("cmd+l"), |ui, tx| ui.focus_address(tx)),
        item("File", "lock-passwords", tr("menu.lock_passwords"), Some("cmd+shift+l"), |ui, tx| ui.lock_passwords(tx)),
        MenuItem::separator().menu("File"),
        // ⌘W closes Settings when it's the window in front, a tab otherwise. Menu actions run on the
        // main window's runtime, so Settings tracks its own focus.
        item("File", "close-tab", tr("menu.close_tab"), Some("cmd+w"), |ui, _| match (&ui.settings.window, ui.settings.focused) {
            (Some(w), true) => w.close(),
            _ => ui.close(ui.active),
        }),
        item("View", "toggle-sidebar", tr("menu.toggle_sidebar"), Some("cmd+b"), |ui, tx| ui.toggle_sidebar(tx)),
        item("View", "toggle-assistant", tr("menu.toggle_assistant"), Some("cmd+shift+a"), |ui, tx| ui.toggle_panel(tx)),
        MenuItem::separator().menu("View"),
        item("View", "reload", tr("menu.reload"), Some("cmd+r"), |ui, _| ui.reload()),
        MenuItem::separator().menu("View"),
        item("View", "actual-size", tr("menu.actual_size"), Some("cmd+0"), |ui, _| ui.zoom(0)),
        item("View", "zoom-in", tr("menu.zoom_in"), Some("cmd+equal"), |ui, _| ui.zoom(1)),
        item("View", "zoom-out", tr("menu.zoom_out"), Some("cmd+minus"), |ui, _| ui.zoom(-1)),
        item("History", "back", tr("menu.back"), Some("cmd+bracketleft"), |ui, _| ui.back()),
        item("History", "forward", tr("menu.forward"), Some("cmd+bracketright"), |ui, _| ui.forward()),
        item("History", "start-page", tr("menu.start_page"), Some("cmd+shift+h"), |ui, _| ui.load(START)),
        item("History", "show-history", tr("menu.show_history"), Some("cmd+y"), |ui, tx| ui.open_internal(HISTORY, tx)),
        MenuItem::separator().menu("History"),
        item("History", "add-favorite", tr("menu.add_favorite"), Some("cmd+d"), |ui, tx| ui.toggle_favorite(tx)),
        item("Voice", "listen", tr("menu.listen"), Some("cmd+shift+m"), |ui, _| ui.toggle_from_menu()),
        item("Window", "downloads", tr("menu.downloads"), Some("cmd+alt+l"), |ui, tx| ui.open_internal(DOWNLOADS, tx)),
        MenuItem::separator().menu("Window"),
        item("Window", "next-tab", tr("menu.next_tab"), Some("ctrl+tab"), |ui, _| ui.step_tab(1)),
        item("Window", "prev-tab", tr("menu.prev_tab"), Some("ctrl+shift+tab"), |ui, _| ui.step_tab(-1)),
    ];
    let tabs = (1..=9).map(|n| {
        let title = if n == 9 { tr("menu.last_tab").to_owned() } else { tr_with("menu.tab_n", &[("n", &n)]) };
        MenuItem::with_action(title, move |ui: &mut Ui, _| ui.select_visible_tab(n))
            .id(format!("tab-{n}"))
            .key_equivalent(key(&format!("cmd+{n}")))
    });
    items.push(MenuItem::submenu(tr("menu.select_tab"), tabs).id("select-tab").menu("Window"));
    items
}

/// Rune's own words (the text field menu, the menu bar's standard items, the names of the menus)
/// in the interface language. Rune asks each time it shows one, so this follows a language change.
fn rune_label(label: rune::Label<'_>) -> Option<String> {
    use rune::Label as L;
    Some(match label {
        L::Cut => tr("rune.cut").into(),
        L::Copy => tr("rune.copy").into(),
        L::Paste => tr("rune.paste").into(),
        L::SelectAll => tr("rune.select_all").into(),
        L::Undo => tr("rune.undo").into(),
        L::Redo => tr("rune.redo").into(),
        L::LearnSpelling => tr("rune.learn_spelling").into(),
        L::NoGuesses => tr("rune.no_guesses").into(),
        L::Spellcheck => tr("rune.spellcheck").into(),
        L::SpellcheckLanguages => tr("rune.spellcheck_languages").into(),
        L::Minimize => tr("rune.minimize").into(),
        L::Zoom => tr("rune.zoom").into(),
        L::Close => tr("rune.close").into(),
        L::BringAllToFront => tr("rune.bring_all_to_front").into(),
        L::StartDictation => tr("rune.start_dictation").into(),
        L::EmojiAndSymbols => tr("rune.emoji_and_symbols").into(),
        L::About(app) => tr_with("rune.about", &[("app", &app)]),
        L::Services => tr("rune.services").into(),
        L::Hide(app) => tr_with("rune.hide", &[("app", &app)]),
        L::HideOthers => tr("rune.hide_others").into(),
        L::ShowAll => tr("rune.show_all").into(),
        L::Quit(app) => tr_with("rune.quit", &[("app", &app)]),
        L::OpenLink => tr("rune.open_link").into(),
        L::CopyLink => tr("rune.copy_link").into(),
        L::Clear => tr("rune.clear").into(),
        L::Menu(name) => match name {
            "File" => tr("menu.file"),
            "Edit" => tr("menu.edit"),
            "View" => tr("menu.view"),
            "History" => tr("menu.history"),
            "Voice" => tr("menu.voice"),
            "Window" => tr("menu.window"),
            _ => return None,
        }
        .into(),
        _ => return None,
    })
}

/// Makes `setting` (the `language` setting) the interface language: the texts the code looks up,
/// and what Rune calls its own labels and spellcheck dictionaries.
pub fn apply_language(setting: &str) {
    let lang = i18n::apply(setting);
    rune::labels::set_locale(lang.tag());
}

/// Puts the menu bar in the language again (Rune takes the names of its menus and standard items at
/// each `set_menu`).
pub fn refresh_menu(app: &AppHandle<Ui>) {
    if let Err(e) = app.set_menu(menu()) {
        eprintln!("[menu] couldn't update the menu: {e:?}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--chrome-report") {
        chrome::report(args.iter().any(|a| a == "--with-secrets"));
        return;
    }
    // `--rune --snap out.png --scene dark`: hand the rest to Rune's headless tooling (debug builds).
    let rune_args: Vec<String> = if args.first().map(String::as_str) == Some("--rune") { args[1..].to_vec() } else { Vec::new() };
    // Each URL given on the command line opens in its own tab.
    let mut urls: Vec<String> = Vec::new();
    let mut simulated: Vec<String> = Vec::new();
    if rune_args.is_empty() {
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--url" => urls.push(agent::normalize_url(&it.next().expect("--url needs a URL"))),
                "--simulate" => simulated.extend(it.by_ref()),
                "--check-update" => updater::cli(false),
                "--self-update" => updater::cli(true),
                other => urls.push(cli_target_url(other)),
            }
        }
    }
    let simulating = !simulated.is_empty();
    // A self-contained `--simulate` fixture directory (e.g. `tests/fixtures/groups/`) may ship a
    // read-only `tabs.json` beside its WAVs to seed closed groups without touching real user data.
    let sim_tabs_file = simulated
        .first()
        .and_then(|f| std::path::Path::new(f).parent())
        .map(|d| d.join("tabs.json"))
        .filter(|p| p.is_file());
    let headless = !rune_args.is_empty();
    if simulating {
        // SAFETY: set before any other thread starts (GPU prewarm and the history saver come later).
        unsafe { std::env::set_var("VOICE_BROWSER_SIMULATING", "1") };
    }
    #[cfg(target_os = "linux")]
    if !headless {
        init_linux_gui();
    }
    rune::prewarm_gpu();

    let config = Config::load();
    bitwarden::sync_config(&config);
    // Before the menu is built: its titles are looked up now.
    apply_language(&config.language);
    rune::set_labels(rune_label);
    let scheme = color_scheme(&config.theme);
    let library = Arc::new(Mutex::new(Libraries::on_disk()));
    {
        // Save history every half minute; it's also saved on quit.
        let library = library.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(30));
                library.lock().unwrap().save();
            }
        });
    }
    let (audio_tx, audio_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (idle_tx, idle_rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        config: Mutex::new(config),
        library,
        listening: AtomicBool::new(true),
        mic: Arc::new(audio::Control::default()),
        cancel: Arc::new(AtomicBool::new(false)),
        working: AtomicBool::new(false),
        loading: AtomicBool::new(true),
        speech: SpeechPlayer::default(),
        steer: Mutex::new(None),
        resumable: Mutex::new(None),
        tabs: Mutex::new((Vec::new(), 0)),
        closed_groups: Mutex::new(Vec::new()),
        login_origins: Mutex::new(Default::default()),
        pending_fill: Mutex::new(None),
        // A simulated run (tests, CI) keeps its conversations and memories to itself.
        memory: Arc::new(Mutex::new(if simulating { memory::Store::default() } else { memory::Store::open(&config::dir()) })),
        downloads: Mutex::new(if simulating { Default::default() } else { downloads::Downloads::on_disk() }),
        commands: cmd_tx,
        app: OnceLock::new(),
    });

    let spec = AppSpec::<Ui> {
        min_size: Some((640.0, 420.0)),
        families: ("system-ui", "ui-monospace"),
        poll: Some(ui::poll),
        on_key: Some(ui::on_key),
        scenes: ui::SCENES,
        ..AppSpec::new("Hail", (1320.0, 860.0), Ui::headless, ui::view)
    };
    let mut app = menu()
        .into_iter()
        .fold(App::new(spec), App::menu_item)
        .standard_menus()
        .args(rune_args)
        .color_scheme(scheme)
        .titlebar(Titlebar::new(ui::TOOLBAR_H).traffic_lights(20.0, 19.0))
        .window_options(WindowOptions { transparent: cfg!(target_os = "macos"), ..Default::default() })
        .macos_window(MacWindowOptions::default())
        .on_focus(|ui, focused, tx| ui.window_focus(focused, tx))
        .on_open_url(open_link)
        .on_open_files(open_files)
        .on_quit(|ui, _| {
            ui.save_session();
            ui.shared.library.lock().unwrap().save();
            // Only as the process ends: a running app whose bundle moved drops out of a restarted
            // Dock and ⌘Tab (issue #26).
            if !ui.simulating {
                updater::adopt_name();
            }
        });
    // A simulated run (tests, CI) or VOICE_BROWSER_BACKGROUND=1 opens without taking focus from
    // the app you're working in, and must not read or write the real tabs.json.
    let background = session::is_background();
    if simulating || background {
        app = app.open_inactive();
    }
    let handle = app.handle();
    let _ = shared.app.set(handle.clone());
    let suggest = app.overlay(ui::suggest_overlay(), ui::Suggest::new(handle.clone()));

    let init_shared = shared.clone();
    if simulating {
        simulate(simulated, audio_tx.clone(), idle_rx, shared.clone());
    } else if !headless {
        refresh_logins(&shared);
    }
    {
        let s = shared.clone();
        std::thread::spawn(move || voice_thread(s, audio_rx));
        let s = shared.clone();
        std::thread::spawn(move || agent_thread(s, cmd_rx, idle_tx));
    }
    app = app.init(move || Ui::new(init_shared, simulating, background, suggest));
    app.on_window(move |window| {
        web::attach(window);
        // Lock external password sources immediately on macOS sleep or screen lock.
        if !headless {
            let lock_shared = shared.clone();
            bitwarden::observe_system_lock(move || {
                if bitwarden::lock_all() {
                    lock_shared.ui(|ui, _| ui.sync_tabs());
                }
            });
        }
        // The mic opens once the window is up (it takes a moment); the stream stays on this thread
        // (cpal streams aren't Send), in the UI thread's registry.
        let mut mic_error = None;
        if !simulating && !headless {
            match audio::start(audio_tx.clone(), shared.mic.clone()) {
                Ok(s) => web::keep_stream(Some(s)),
                Err(e) => mic_error = Some(e),
            }
        }
        let urls = urls.clone();
        let sim_tabs_file = sim_tabs_file.clone();
        if let Some(app) = shared.app.get() {
            app.update(move |ui, tx| {
                if let Some(e) = &mic_error {
                    ui.set_status(tr_with("mic.unavailable", &[("error", e)]), Kind::Error, tx);
                }
                ui.mic_error = mic_error;
                let ephemeral = ui.ephemeral();
                let saved = if !ephemeral {
                    session::TabsState::load()
                } else if ui.simulating {
                    sim_tabs_file.as_deref().and_then(|p| session::TabsState::load_from(p, std::path::Path::new("")))
                } else {
                    None
                };
                let first_launch_empty = !config::Config::exists() && saved.is_none() && settings::is_empty_hail(&ui.prefs, &ui.shared.library);
                if let Some(s) = &saved {
                    ui.restore_groups_from(s);
                }
                let personas: Vec<String> = ui.prefs.personas.iter().map(|p| p.id.clone()).collect();
                let default_persona = ui.prefs.first_persona().id.clone();
                let (plan, active) = session::startup_plan(
                    urls,
                    std::mem::take(&mut ui.launch_urls),
                    ui.prefs.restore_tabs,
                    ephemeral,
                    &personas,
                    &default_persona,
                    saved,
                );
                ui.restore_tabs(plan, active);
                ui.set_mode();
                ui.register_hotkey();
                updater::confirm_current_start();
                let chrome_profiles = if first_launch_empty && !ui.simulating { chrome::profiles().len() } else { 0 };
                if let Some(pane) = startup_settings_pane(ui.simulating, first_launch_empty, chrome_profiles, providers::chat_provider(&ui.prefs).is_ok()) {
                    ui.open_settings(Some(pane), tx);
                }
            });
        }
        if !simulating {
            // Check now and then every few hours, unless turned off in Settings.
            let shared = shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(8));
                loop {
                    shared.ui(|ui, _| {
                        if ui.prefs.auto_update {
                            ui.check_updates(false);
                        }
                    });
                    std::thread::sleep(Duration::from_secs(4 * 3600));
                }
            });
        }
    })
    .run();
}

/// Which Settings pane to open on launch, if any: first launch of an empty Hail with several
/// Chrome profiles opens on Import so each profile can land in its own persona; otherwise a
/// missing chat provider opens on Assistant.
fn startup_settings_pane(simulating: bool, first_launch_empty: bool, chrome_profile_count: usize, chat_ready: bool) -> Option<settings::Pane> {
    if simulating {
        return None;
    }
    if first_launch_empty && chrome_profile_count > 1 {
        return Some(settings::Pane::Import);
    }
    if !chat_ready {
        return Some(settings::Pane::Assistant);
    }
    None
}

/// Prepares the process environment and initializes GTK on Linux before any worker thread starts.
///
/// wry's `build_as_child` only embeds WebKitGTK into an X11 window (`RawWindowHandle::Xlib`), so
/// when an X11/XWayland `DISPLAY` is available we align both Rune (winit) and GTK on X11. When no
/// `/dev/dri` GPU node exists (software rendering / headless Xvfb), disabling WebKitGTK's DMA-BUF
/// renderer avoids blank frames and compositor crashes.
#[cfg(target_os = "linux")]
fn init_linux_gui() {
    // SAFETY: called on the main thread at startup before any background threads are spawned.
    unsafe {
        if std::env::var_os("GDK_BACKEND").is_none() {
            std::env::set_var("GDK_BACKEND", "x11");
        }
        if std::env::var_os("DISPLAY").is_some() {
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("WAYLAND_SOCKET");
        }
        if !std::path::Path::new("/dev/dri").exists() && std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
    }
    if let Err(e) = web::init() {
        eprintln!("hail: GTK initialization failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_deleted_personas_logins_belong_to_nobody_until_they_are_gone() {
        let login = |user: &str, persona: Option<&str>| crate::chrome::Login { origin: "https://mail.example.com".into(), username: user.into(), password: "pw".into(), persona: persona.map(str::to_owned) };
        let work = "0123456789abcdef4123456789abcdef".to_owned();
        // Personal was deleted, so Work is first now; its logins (saved before personas, so with no
        // persona) haven't left the Keychain yet.
        let logins = [login("you@gmail.com", None), login("ana@acme.com", Some(&work))];
        let (origins, list) = super::index_logins(&logins, &[work.clone()]);
        assert_eq!(origins["https://mail.example.com"], [work.clone()], "Personal's login doesn't become Work's");
        assert_eq!(list.iter().map(|l| l.username.as_str()).collect::<Vec<_>>(), ["ana@acme.com"]);
        let (origins, _) = super::index_logins(&logins, &[crate::persona::DEFAULT_ID.into(), work.clone()]);
        assert_eq!(origins["https://mail.example.com"], [crate::persona::DEFAULT_ID.to_owned(), work]);
    }

    #[test]
    fn shortcuts_are_written_the_mac_way() {
        assert_eq!(super::hotkey_label("alt+Space"), "⌥Space");
        assert_eq!(super::hotkey_label("ctrl+shift+KeyK"), "⌃⇧K");
    }

    #[test]
    fn start_page_chips_carry_their_request() {
        assert_eq!(super::command_link("vb://command/?q=Open%20YouTube").as_deref(), Some("Open YouTube"));
        assert_eq!(super::command_link("vb://start/"), None);
        assert_eq!(super::command_link("https://command/?q=x"), None);
    }

    #[test]
    fn internal_pages_ask_with_vb_do_links_only() {
        assert_eq!(super::page_action("vb://do/?a=open&id=3"), Some(vec![("a".into(), "open".into()), ("id".into(), "3".into())]));
        assert_eq!(super::page_action("https://do/?a=open&id=3"), None);
        assert_eq!(super::page_action("vb://command/?q=x"), None);
    }

    #[test]
    fn the_listening_commands_work_in_both_languages_whatever_the_window_speaks() {
        for (said, local) in [
            ("Stop listening", "pause"),
            ("Parar de ouvir.", "pause"),
            ("Voltar a ouvir", "resume"),
            ("Start listening!", "resume"),
            ("Stop talking", "stop_speaking"),
            ("Para de falar!", "stop_speaking"),
            ("Cancelar", "cancel"),
            ("never mind", "cancel"),
            ("Resume", "resume_agent"),
            ("Continuar.", "resume_agent"),
            ("Lock passwords", "lock"),
            ("Bloquear senhas.", "lock"),
        ] {
            let got = match super::local_command(said) {
                Some(super::Local::Pause) => "pause",
                Some(super::Local::Resume) => "resume",
                Some(super::Local::StopSpeaking) => "stop_speaking",
                Some(super::Local::Cancel) => "cancel",
                Some(super::Local::ResumeAgent) => "resume_agent",
                Some(super::Local::LockPasswords) => "lock",
                None => "none",
            };
            assert_eq!(got, local, "{said}");
        }
        assert!(super::local_command("abrir o YouTube").is_none());
    }

    #[test]
    fn rune_names_its_own_labels_and_our_menus_in_the_interface_language() {
        use rune::Label;
        crate::i18n::apply("pt");
        assert_eq!(super::rune_label(Label::Menu("File")).as_deref(), Some("Arquivo"));
        assert_eq!(super::rune_label(Label::Menu("Window")).as_deref(), Some("Janela"));
        assert_eq!(super::rune_label(Label::Paste).as_deref(), Some("Colar"));
        assert_eq!(super::rune_label(Label::Quit("Hail")).as_deref(), Some("Encerrar Hail"));
        assert_eq!(super::rune_label(Label::Menu("Something else")), None, "a menu we don't know keeps its own name");
        crate::i18n::apply("en");
        assert_eq!(super::rune_label(Label::Menu("File")).as_deref(), Some("File"));
        assert_eq!(super::rune_label(Label::Quit("Hail")).as_deref(), Some("Quit Hail"));
    }

    #[test]
    fn the_start_page_is_built_in_the_interface_language() {
        let page = |lang: &str| {
            crate::i18n::apply(lang);
            let ui = crate::ui::Ui::headless();
            String::from_utf8(super::start_page(&ui.shared, crate::persona::DEFAULT_ID).into_body().into_owned()).unwrap()
        };
        let en = page("en");
        assert!(en.contains("<html lang=\"en\">") && en.contains("<title>Start Page</title>") && en.contains("Where to?") && en.contains("Open YouTube"), "{en}");
        let pt = page("pt");
        assert!(pt.contains("<html lang=\"pt-BR\">") && pt.contains("<title>Página Inicial</title>") && pt.contains("Para onde?") && pt.contains("Abrir o YouTube"), "{pt}");
        assert!(!pt.contains("__") && !pt.contains("Where to?"), "everything the page says came from the catalog");
        crate::i18n::apply("en");
    }

    #[test]
    fn start_page_carries_the_personas_color_and_icon_only_with_several_personas() {
        crate::i18n::apply("en");
        let ui = crate::ui::Ui::headless();
        let single = String::from_utf8(super::start_page(&ui.shared, crate::persona::DEFAULT_ID).into_body().into_owned()).unwrap();
        assert!(single.contains(r#""persona":""#) && single.contains(r#""color":""#), "one persona stays untinted");

        let work = crate::persona::Persona { id: "6f1d2a3b4c5d4e6f8a9b0c1d2e3f4a5b".into(), name: "Work".into(), color: "green".into(), icon: "briefcase".into(), chrome_profile: None, bitwarden: None, save_to: String::new(), never_save: Vec::new() };
        ui.shared.config.lock().unwrap().personas.push(work.clone());
        let multi = String::from_utf8(super::start_page(&ui.shared, &work.id).into_body().into_owned()).unwrap();
        assert!(
            multi.contains(r#""persona":"Work""#)
                && multi.contains(r##""color":"#62ba46""##)
                && multi.contains(r##""ink_light":"#226c12""##)
                && multi.contains(r##""ink_dark":"#80d862""##)
                && multi.contains(r#""icon":"briefcase""#)
                && multi.contains(r#""persona_a11y":"Work persona""#),
            "{multi}"
        );
    }

    #[test]
    fn only_web_links_from_other_apps_open() {
        assert_eq!(super::web_link("https://example.com/a?b=1").as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(super::web_link("http://localhost:3000").as_deref(), Some("http://localhost:3000/"));
        for other in ["file:///etc/passwd", "javascript:alert(1)", "vb://command/?q=x", "not a url"] {
            assert_eq!(super::web_link(other), None, "{other}");
        }
    }

    #[test]
    fn info_plist_claims_web_schemes_and_html_documents() {
        let plist = include_str!("../packaging/Info.plist");
        for required in [
            "<key>CFBundleURLTypes</key>",
            "<string>http</string>",
            "<string>https</string>",
            "<key>CFBundleDocumentTypes</key>",
            "<string>public.html</string>",
            "<string>public.xhtml</string>",
            "<string>com.apple.web-internet-location</string>",
            "<key>LSHandlerRank</key><string>Alternate</string>",
        ] {
            assert!(plist.contains(required), "packaging/Info.plist missing {required}");
        }
    }

    #[test]
    fn opened_local_files_and_shortcuts_resolve_to_safe_urls() {
        let dir = std::env::temp_dir().join(format!("hail-open-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let html = dir.join("interactive mega form.html");
        std::fs::write(&html, "<!doctype html><title>Form</title>").unwrap();
        let html_url = super::file_target_url(&html).expect("html file resolves");
        assert!(html_url.starts_with("file:///"), "{html_url}");
        assert!(html_url.ends_with("/interactive%20mega%20form.html"), "{html_url}");
        assert_eq!(super::cli_target_url(html.to_str().unwrap()), html_url);

        let webloc = dir.join("Example.webloc");
        std::fs::write(
            &webloc,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>URL</key>
  <string>https://example.com/search?a=1&amp;b=2</string>
</dict></plist>"#,
        )
        .unwrap();
        assert_eq!(super::file_target_url(&webloc).as_deref(), Some("https://example.com/search?a=1&b=2"));
        assert_eq!(super::cli_target_url(webloc.to_str().unwrap()), "https://example.com/search?a=1&b=2");

        let bad_webloc = dir.join("Evil.webloc");
        std::fs::write(&bad_webloc, "<plist><dict><key>URL</key><string>javascript:alert(1)</string></dict></plist>").unwrap();
        assert_eq!(super::file_target_url(&bad_webloc), None);

        let url_file = dir.join("Shortcut.url");
        std::fs::write(&url_file, "[InternetShortcut]\r\nURL=https://example.com/docs\r\n").unwrap();
        assert_eq!(super::file_target_url(&url_file).as_deref(), Some("https://example.com/docs"));

        let bad_url_file = dir.join("Bad.url");
        std::fs::write(&bad_url_file, "[InternetShortcut]\nURL=file:///etc/passwd\n").unwrap();
        assert_eq!(super::file_target_url(&bad_url_file), None);

        assert_eq!(super::file_target_url(&dir), None, "directories are ignored");
        assert_eq!(super::file_target_url(&dir.join("missing.html")), None);
        assert_eq!(super::cli_target_url("example.com"), "https://example.com");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_files_buffers_before_first_tabs_open() {
        let dir = std::env::temp_dir().join(format!("hail-open-files-buf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let html = dir.join("hello.html");
        std::fs::write(&html, "<h1>Hi</h1>").unwrap();

        let mut ui = crate::ui::Ui::headless();
        ui.tabs.clear();
        let mut tx = rune::Tx::default();
        super::open_files(&mut ui, &[html.clone(), dir.clone()], &mut tx);
        assert_eq!(ui.launch_urls.len(), 1);
        assert!(ui.launch_urls[0].starts_with("file:///") && ui.launch_urls[0].ends_with("/hello.html"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_shortcuts_parse_as_global_shortcuts() {
        for spec in ["alt+Space", "ctrl+shift+KeyK", "super+alt+Digit1", "F5", "cmd+b"] {
            assert!(spec.parse::<rune::Shortcut>().is_ok(), "{spec}");
        }
    }

    #[test]
    fn menu_builds_cleanly_in_both_languages() {
        for lang in ["en", "pt"] {
            crate::i18n::apply(lang);
            assert!(!super::menu().is_empty());
        }
        crate::i18n::apply("en");
    }

    #[test]
    fn first_launch_with_empty_hail_and_several_chrome_profiles_opens_import() {
        assert_eq!(super::startup_settings_pane(false, true, 2, false), Some(crate::settings::Pane::Import));
        assert_eq!(super::startup_settings_pane(false, true, 2, true), Some(crate::settings::Pane::Import));
        assert_eq!(super::startup_settings_pane(false, true, 1, false), Some(crate::settings::Pane::Assistant));
        assert_eq!(super::startup_settings_pane(false, false, 2, false), Some(crate::settings::Pane::Assistant));
        assert_eq!(super::startup_settings_pane(false, false, 2, true), None);
        assert_eq!(super::startup_settings_pane(true, true, 2, false), None);
    }

    #[test]
    fn split_sentence_ranges_and_speed_cycle_work_cleanly() {
        let text = "Opened logiforms.com at 1.25x speed. Você quer continuar? Tudo certo!\nÚltima linha sem ponto";
        let ranges = super::split_sentence_ranges(text);
        let slices: Vec<&str> = ranges.iter().map(|&(s, e)| &text[s..e]).collect();
        assert_eq!(
            slices,
            vec![
                "Opened logiforms.com at 1.25x speed.",
                "Você quer continuar?",
                "Tudo certo!",
                "Última linha sem ponto",
            ]
        );

        assert!(super::split_sentence_ranges("   \n\t ").is_empty());
        assert_eq!(super::split_sentence_ranges("Single sentence without punctuation"), vec![(0, 35)]);

        assert_eq!(super::SpeechPlayer::next_speed(100), 125);
        assert_eq!(super::SpeechPlayer::next_speed(125), 150);
        assert_eq!(super::SpeechPlayer::next_speed(150), 200);
        assert_eq!(super::SpeechPlayer::next_speed(200), 100);
    }

    #[test]
    fn retry_request_dispatches_with_mic_off_and_request_never_strands_steer_during_cancel() {
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = std::sync::Arc::new(super::Shared {
            config: Default::default(),
            library: Default::default(),
            listening: false.into(),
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
            commands: tx,
            app: std::sync::OnceLock::new(),
        });

        // Voice input from mic is ignored when listening == false.
        super::request(&shared, "open wikipedia", true);
        assert!(rx.try_recv().is_err(), "mic input stays gated while listening is off");

        // UI retry of a voice entry MUST dispatch even when listening == false, preserving voice = true.
        super::retry_request(&shared, "open wikipedia", true);
        assert!(
            matches!(rx.try_recv(), Ok(super::AgentCommand::Run { ref command, voice: true }) if command == "open wikipedia"),
            "retry_request must bypass mic listening gate and preserve voice flag"
        );

        // When working && cancel == true (Stop just pressed), a new request queues a Run instead of stranding in steer.
        shared.working.store(true, std::sync::atomic::Ordering::SeqCst);
        shared.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        super::request(&shared, "open gmail", false);
        assert!(shared.steer.lock().unwrap().is_none(), "must not strand steer on a cancelling run");
        assert!(
            matches!(rx.try_recv(), Ok(super::AgentCommand::Run { ref command, voice: false }) if command == "open gmail"),
            "new request while stopping must queue a fresh Run"
        );

        // When working && !cancel, request routes to steer cleanly.
        shared.cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        super::request(&shared, "actually open calendar", false);
        assert_eq!(shared.steer.lock().unwrap().as_ref().map(|(s, _)| s.as_str()), Some("actually open calendar"));
        assert!(rx.try_recv().is_err());

        // A sentence that arrives in pieces while it works adds up, instead of the last piece winning.
        super::request(&shared, "for next week", false);
        assert_eq!(shared.steer.lock().unwrap().as_ref().map(|(s, _)| s.as_str()), Some("actually open calendar for next week"));
    }
}
