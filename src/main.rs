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
mod chrome;
mod config;
mod library;
mod mascot;
mod media;
mod providers;
mod settings;
mod theme;
mod ui;
mod updater;
mod vault;
mod web;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rune::{App, AppHandle, AppSpec, ColorScheme, MacWindowOptions, MenuItem, Titlebar, Tx, WindowOptions};
use serde_json::{Value, json};

use agent::{Agent, Browser, Outcome};
use audio::AudioEvent;
use config::Config;
use library::Library;
use ui::{Kind, Role, Ui};

pub const START: &str = "vb://start/";
/// Sites serve their full experience to Safari; WebKit's default user agent gets basic pages.
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// State shared by the threads. The UI's own state lives in `Ui` on the UI thread; other threads
/// reach it through `ui(..)`.
pub struct Shared {
    pub config: Mutex<Config>,
    pub library: Arc<Mutex<Library>>,
    pub listening: AtomicBool,
    pub mic: Arc<audio::Control>,
    pub cancel: Arc<AtomicBool>,
    /// The agent is working on a request.
    pub working: AtomicBool,
    pub loading: AtomicBool,
    /// Title and URL of each tab and the active index, for the agent.
    pub tabs: Mutex<(Vec<(String, String)>, usize)>,
    /// Origins with a saved password (no passwords), so page loads never touch the Keychain.
    pub login_origins: Mutex<HashSet<String>>,
    pub commands: Sender<String>,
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
        let text = text.to_owned();
        self.ui(move |ui, tx| ui.set_status(text, kind, tx));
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
        *shared.login_origins.lock().unwrap() = logins.iter().map(|l| l.origin.clone()).collect();
        let list: Vec<(String, String)> = logins.into_iter().map(|l| (l.origin, l.username)).collect();
        shared.ui(move |ui, _| {
            ui.settings.logins = Some(list);
            ui.sync_tabs();
        });
    });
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
        // Give a click that navigates time to report the load starting.
        std::thread::sleep(Duration::from_millis(150));
        while start.elapsed() < Duration::from_secs(6) {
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
            std::thread::sleep(Duration::from_millis(80));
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
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        eprintln!("[speak] at {}: {text}", epoch.as_millis());
        if !self.0.config.lock().unwrap().speak {
            return;
        }
        self.0.mic.muted.store(true, Ordering::Relaxed);
        // Text goes in on stdin: as an argument, text starting with "-" would be read as an option
        // (`-o path` overwrites a file).
        if let Ok(mut child) = std::process::Command::new("say").stdin(std::process::Stdio::piped()).spawn() {
            use std::io::Write;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
        std::thread::sleep(Duration::from_millis(200));
        self.0.mic.muted.store(false, Ordering::Relaxed);
    }

    fn tabs(&self) -> (Vec<(String, String)>, usize) {
        self.0.tabs.lock().unwrap().clone()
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

    fn fill_login(&self) -> String {
        let (tx, rx) = mpsc::channel();
        self.0.ui(move |ui, _| ui.fill_login(tx));
        self.ask_ui(rx, Duration::from_secs(30)).unwrap_or_else(|e| format!("error: {e}"))
    }

    fn acting(&self, on: bool) {
        self.0.ui(move |ui, _| ui.acting = on);
    }

    fn hands_off(&self) {
        self.0.ui(|_, _| web::release_all());
    }
}

/// Requests handled on the spot, without the model.
enum Local {
    Pause,
    Resume,
    Cancel,
}

fn local_command(text: &str) -> Option<Local> {
    let t: String = text.to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == ' ').collect();
    match t.trim() {
        "stop listening" | "pause listening" | "stop listening please" | "go to sleep" | "mute" => Some(Local::Pause),
        "start listening" | "resume listening" | "wake up" | "unmute" => Some(Local::Resume),
        "stop" | "cancel" | "never mind" | "nevermind" | "wait stop" => Some(Local::Cancel),
        _ => None,
    }
}

/// A request heard or typed: handled locally, or queued for the agent.
pub fn request(shared: &Arc<Shared>, text: &str, voice: bool) {
    let listening = shared.listening.load(Ordering::Relaxed);
    let heard = text.to_owned();
    match local_command(text) {
        Some(Local::Resume) => {
            shared.listening.store(true, Ordering::Relaxed);
            shared.ui(move |ui, tx| {
                ui.heard = heard;
                ui.set_listening(true);
                ui.set_status("Listening again.".into(), Kind::Done, tx);
            });
            shared.log(Role::Note, "Listening again.");
        }
        _ if !listening && voice => {}
        Some(Local::Pause) => {
            shared.listening.store(false, Ordering::Relaxed);
            shared.cancel.store(true, Ordering::Relaxed);
            shared.ui(move |ui, tx| {
                ui.heard = heard;
                ui.set_listening(false);
                let key = crate::hotkey_label(&ui.prefs.hotkey);
                ui.set_status(format!("Paused: the mic is off. Click the mic or press {key} to listen again."), Kind::Done, tx);
            });
            shared.log(Role::Note, "Paused listening.");
        }
        Some(Local::Cancel) => {
            shared.cancel.store(true, Ordering::Relaxed);
            shared.ui(move |ui, tx| {
                web::release_all();
                ui.heard = heard;
                ui.set_status("Cancelled.".into(), Kind::Done, tx);
            });
            shared.log(Role::Note, "Cancelled.");
        }
        None => {
            shared.ui(move |ui, _| {
                ui.heard = heard.clone();
                ui.add_log(Role::User, heard, voice);
            });
            let _ = shared.commands.send(text.to_owned());
        }
    }
}

fn voice_thread(shared: Arc<Shared>, audio_rx: Receiver<AudioEvent>) {
    for ev in audio_rx {
        match ev {
            AudioEvent::Level(l) => shared.ui(move |ui, _| ui.set_level(l)),
            AudioEvent::Speaking(on) => shared.ui(move |ui, tx| ui.set_speaking(on, tx)),
            AudioEvent::Utterance(samples) => {
                let config = shared.config();
                let speech = match providers::speech_provider(&config) {
                    Ok(p) => p,
                    Err(e) => {
                        shared.status(&e, Kind::Error);
                        // Credentials live in the Voice pane unless the assistant's provider is the same one.
                        let pane = if config.voice_provider == config.agent_provider { settings::Pane::Assistant } else { settings::Pane::Voice };
                        shared.ui(move |ui, tx| ui.open_settings(Some(pane), tx));
                        continue;
                    }
                };
                shared.status("Transcribing…", Kind::Busy);
                let t0 = Instant::now();
                let text = match speech.transcribe(&audio::wav(&samples)) {
                    Ok(t) => t,
                    Err(e) => {
                        shared.status(&e, Kind::Error);
                        shared.log(Role::Error, &e);
                        continue;
                    }
                };
                eprintln!("[voice] {:.1}s of audio -> \"{text}\" in {:.2}s", samples.len() as f32 / audio::RATE as f32, t0.elapsed().as_secs_f32());
                if text.is_empty() {
                    shared.status("", Kind::Done);
                    continue;
                }
                request(&shared, &text, true);
            }
        }
    }
}

fn agent_thread(shared: Arc<Shared>, commands: Receiver<String>, idle: Sender<()>) {
    let page = PageHandle(shared.clone());
    // The provider id goes with the agent: switching provider starts fresh, like switching model.
    let mut agent: Option<(String, Agent)> = None;
    for command in commands {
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
            slot => &mut slot.insert((config.agent_provider.clone(), Agent::new(client, config.model.clone()))).1,
        };
        agent.instructions = config.instructions.clone();
        agent.show_cursor = config.show_cursor;
        shared.cancel.store(false, Ordering::Relaxed);
        shared.working.store(true, Ordering::Relaxed);
        let outcome = agent.run(&command, &page, &shared.cancel);
        shared.working.store(false, Ordering::Relaxed);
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
                shared.status(&s, Kind::Done);
                shared.log(Role::Done, &s);
            }
            Outcome::Said(s) => shared.log(Role::Said, &s),
            Outcome::Asked(q) => shared.log(Role::Ask, &q),
            Outcome::Ignored => {
                shared.status("", Kind::Done);
                shared.log(Role::Note, "That didn’t sound like a request, so I let it pass.");
            }
            Outcome::Cancelled => {
                shared.status("Cancelled.", Kind::Done);
                shared.log(Role::Note, "Cancelled.");
            }
            Outcome::TakenOver => {
                shared.status("You took over.", Kind::Done);
                shared.log(Role::Note, "You took over the page, so I stopped.");
            }
            Outcome::Failed(e) => {
                shared.status(&e, Kind::Error);
                shared.log(Role::Error, &e);
            }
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

/// The `vb://start/` page: favorites and the most visited sites.
pub fn start_page(shared: &Shared) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
    let (mode, hotkey) = {
        let c = shared.config.lock().unwrap();
        (c.mic_mode.clone(), hotkey_label(&c.hotkey))
    };
    let hint = match mode.as_str() {
        "push" => format!("Hold {hotkey} and speak, type in the address bar, or click a suggestion."),
        "toggle" => format!("Press {hotkey} and speak, type in the address bar, or click a suggestion."),
        _ => "Just talk, type in the address bar, or click a suggestion.".to_owned(),
    };
    let data = {
        let lib = shared.library.lock().unwrap();
        json!({"favorites": lib.favorites.iter().take(24).collect::<Vec<_>>(), "frequent": lib.frequent(12), "hint": hint})
    };
    let html = include_str!("start.html").replace("__DATA__", &data.to_string().replace("</", "<\\/"));
    wry::http::Response::builder().header("Content-Type", "text/html; charset=utf-8").body(std::borrow::Cow::Owned(html.into_bytes())).unwrap()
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

pub fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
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

/// The menu bar. Items with a key equivalent work wherever focus is, the page included.
fn menu() -> Vec<MenuItem<Ui>> {
    let key = |s: &str| s.parse().expect("valid shortcut");
    let item = |menu: &str, title: &str, shortcut: Option<&str>, f: fn(&mut Ui, &mut Tx)| {
        let it = MenuItem::new(title, f).id(title).menu(menu);
        match shortcut {
            Some(s) => it.key_equivalent(key(s)),
            None => it,
        }
    };
    let mut items = vec![
        MenuItem::about("About Hail", |ui: &mut Ui, tx| ui.open_settings(Some(settings::Pane::Updates), tx)).id("about"),
        MenuItem::new("Settings…", |ui: &mut Ui, tx| ui.open_settings(None, tx)).id("settings").key_equivalent(key("cmd+comma")),
        MenuItem::new("Check for Updates…", |ui: &mut Ui, tx| {
            ui.open_settings(Some(settings::Pane::Updates), tx);
            ui.check_updates(true);
        })
        .id("check-update"),
        item("File", "New Tab", Some("cmd+t"), |ui, tx| ui.open_tab(None, true, tx)),
        item("File", "Open Location…", Some("cmd+l"), |ui, tx| ui.focus_address(tx)),
        MenuItem::separator().menu("File"),
        // ⌘W closes Settings when it's the window in front, a tab otherwise. Menu actions run on the
        // main window's runtime, so Settings tracks its own focus.
        item("File", "Close Tab", Some("cmd+w"), |ui, _| match (&ui.settings.window, ui.settings.focused) {
            (Some(w), true) => w.close(),
            _ => ui.close(ui.active),
        }),
        item("View", "Toggle Sidebar", Some("cmd+shift+l"), |ui, tx| {
            let v = !ui.prefs.sidebar;
            ui.set_pref("sidebar", json!(v), tx);
        }),
        item("View", "Toggle Assistant Panel", Some("cmd+shift+a"), |ui, tx| ui.toggle_panel(tx)),
        MenuItem::separator().menu("View"),
        item("View", "Reload Page", Some("cmd+r"), |ui, _| ui.reload()),
        MenuItem::separator().menu("View"),
        item("View", "Actual Size", Some("cmd+0"), |ui, _| ui.zoom(0)),
        item("View", "Zoom In", Some("cmd+equal"), |ui, _| ui.zoom(1)),
        item("View", "Zoom Out", Some("cmd+minus"), |ui, _| ui.zoom(-1)),
        item("History", "Back", Some("cmd+bracketleft"), |ui, _| ui.back()),
        item("History", "Forward", Some("cmd+bracketright"), |ui, _| ui.forward()),
        item("History", "Start Page", Some("cmd+shift+h"), |ui, _| ui.load(START)),
        MenuItem::separator().menu("History"),
        item("History", "Add to Favorites", Some("cmd+d"), |ui, tx| ui.toggle_favorite(tx)),
        item("Voice", "Start or Stop Listening", Some("cmd+shift+m"), |ui, _| ui.toggle_from_menu()),
        MenuItem::separator().menu("Window"),
        item("Window", "Show Next Tab", Some("ctrl+tab"), |ui, _| ui.select((ui.active + 1) % ui.tabs.len().max(1))),
        item("Window", "Show Previous Tab", Some("ctrl+shift+tab"), |ui, _| ui.select((ui.active + ui.tabs.len().max(1) - 1) % ui.tabs.len().max(1))),
    ];
    let tabs = (1..=9).map(|n| {
        let title = if n == 9 { "Last Tab".to_owned() } else { format!("Tab {n}") };
        MenuItem::with_action(title.clone(), move |ui: &mut Ui, _| ui.select(if n == 9 { ui.tabs.len().saturating_sub(1) } else { n - 1 }))
            .id(title)
            .key_equivalent(key(&format!("cmd+{n}")))
    });
    items.push(MenuItem::submenu("Select Tab", tabs).id("select-tab").menu("Window"));
    items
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
                other => urls.push(agent::normalize_url(other)),
            }
        }
    }
    let simulating = !simulated.is_empty();
    let headless = !rune_args.is_empty();
    if simulating {
        // SAFETY: set before any other thread starts (GPU prewarm and the history saver come later).
        unsafe { std::env::set_var("VOICE_BROWSER_SIMULATING", "1") };
    }
    if urls.is_empty() {
        urls.push(START.into());
    }
    rune::prewarm_gpu();

    let config = Config::load();
    let scheme = color_scheme(&config.theme);
    let library = Arc::new(Mutex::new(Library::load()));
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
        tabs: Mutex::new((Vec::new(), 0)),
        login_origins: Mutex::new(Default::default()),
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
        .window_options(WindowOptions { transparent: true, ..Default::default() })
        .macos_window(MacWindowOptions::default())
        .on_focus(|ui, focused, tx| ui.window_focus(focused, tx))
        .on_quit(|ui, _| ui.shared.library.lock().unwrap().save());
    // A simulated run (tests, CI) or VOICE_BROWSER_BACKGROUND=1 opens without taking focus from
    // the app you're working in.
    if simulating || std::env::var_os("VOICE_BROWSER_BACKGROUND").is_some() {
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
    app = app.init(move || Ui::new(init_shared, simulating, suggest));
    app.on_window(move |window| {
        web::attach(window);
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
        if let Some(app) = shared.app.get() {
            app.update(move |ui, tx| {
                if let Some(e) = &mic_error {
                    ui.set_status(format!("Microphone unavailable: {e}"), Kind::Error, tx);
                }
                ui.mic_error = mic_error;
                for u in urls {
                    ui.open_tab(Some(u), false, tx);
                }
                ui.select(0);
                ui.set_mode();
                ui.register_hotkey();
                updater::confirm_current_start();
                if providers::chat_provider(&ui.prefs).is_err() && !ui.simulating {
                    ui.open_settings(Some(settings::Pane::Assistant), tx);
                }
            });
        }
        // PROBE-27 (temporary, removed before review): `VB_PROBE=panic` panics in a UI update;
        // `VB_PROBE=cookie:<case>` hands one cookie shape to WebKit, then quits.
        #[cfg(debug_assertions)]
        if let Ok(probe) = std::env::var("VB_PROBE") {
            let shared = shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(6));
                shared.ui(move |ui, tx| {
                    eprintln!("[probe] {probe}");
                    if probe == "panic" {
                        panic!("probe-27 panic in a UI update");
                    }
                    let case = probe.strip_prefix("cookie:").unwrap_or("");
                    let mut c = chrome::CookieRecord { host: ".example.com".into(), name: "a".into(), value: "1".into(), path: "/".into(), expires_unix: Some(4_000_000_000), secure: true, http_only: true, same_site: Some(cookie::SameSite::Lax) };
                    match case {
                        "ok" => {}
                        "empty-name" => c.name.clear(),
                        "empty-value" => c.value.clear(),
                        "empty-path" => c.path.clear(),
                        "empty-host" => c.host.clear(),
                        "host-no-dot" => c.host = "example.com".into(),
                        "ip-host" => c.host = "127.0.0.1".into(),
                        "localhost" => c.host = "localhost".into(),
                        "session" => c.expires_unix = None,
                        "far-future" => c.expires_unix = Some(253_402_300_799),
                        "past" => c.expires_unix = Some(1),
                        "value-semicolon" => c.value = "a;b".into(),
                        "value-quote" => c.value = "\"q\"".into(),
                        "value-unicode" => c.value = "çãõ✓".into(),
                        "value-newline" => c.value = "a\nb".into(),
                        "name-space" => c.name = "a b".into(),
                        "name-equals" => c.name = "a=b".into(),
                        "samesite-none" => c.same_site = Some(cookie::SameSite::None),
                        "partitioned-host" => c.host = "__Host-x".into(),
                        "value-cr" => c.value = "a\rb".into(),
                        "value-tab" => c.value = "a\tb".into(),
                        "value-ctrl" => c.value = "a\u{1}b".into(),
                        "value-del" => c.value = "a\u{7f}b".into(),
                        "value-long" => c.value = "x".repeat(8000),
                        n if n.starts_with("size-") => c.value = "x".repeat(n[5..].parse::<usize>().unwrap() - 1),
                        "name-newline" => c.name = "a\nb".into(),
                        "name-semicolon" => c.name = "a;b".into(),
                        "path-newline" => c.path = "/a\nb".into(),
                        "host-newline" => c.host = ".exa\nmple.com".into(),
                        other => eprintln!("[probe] unknown case {other}"),
                    }
                    // Straight to wry, past `set_cookies`'s filter: what WebKit itself takes.
                    let n = if std::env::var_os("VB_PROBE_BACKSTOP").is_some() {
                        web::with(ui.active_id(), |v| web::set_cookie(v, &c.to_cookie()))
                    } else {
                        web::with(ui.active_id(), |v| v.set_cookie(&c.to_cookie()).is_ok())
                    };
                    eprintln!("[probe] {case} set {n:?}");
                    ui.quit(tx);
                });
            });
        }
        if !simulating {
            // Check now and then every few hours, unless turned off in Settings.
            let shared = shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(8));
                // By now a helper that installed this version has seen it confirm and left, so the
                // bundle may take the new name.
                updater::adopt_name();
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

#[cfg(test)]
mod tests {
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
    fn saved_shortcuts_parse_as_global_shortcuts() {
        for spec in ["alt+Space", "ctrl+shift+KeyK", "super+alt+Digit1", "F5"] {
            assert!(spec.parse::<rune::Shortcut>().is_ok(), "{spec}");
        }
    }
}
