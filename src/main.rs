//! Voice Browser: a web browser you drive with your voice.
//!
//! Threads: the UI thread owns the windows and every webview (the window chrome, one per tab, and
//! Settings); the audio worker cuts the microphone into utterances; the voice thread transcribes
//! them; the agent thread turns each request into page actions, reaching the page through the UI
//! thread.
//!
//! The main window is one transparent "chrome" webview covering the window (toolbar, tabs, sidebar,
//! assistant panel), with the active tab's webview laid over the hole the chrome leaves for it.

mod agent;
mod audio;
mod chrome;
mod config;
mod library;
mod providers;
mod updater;
mod vault;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Theme, Window, WindowBuilder};
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::http::{Request, Response};
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};

use agent::{Agent, Browser, Outcome};
use audio::AudioEvent;
use config::Config;
use library::Library;

const START: &str = "vb://start/";
/// Sites serve their full experience to Safari; WebKit's default user agent gets basic pages.
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const VERSION: &str = env!("CARGO_PKG_VERSION");

enum UserEvent {
    Ui(Value),
    Settings(Value),
    ChromeIpc(String),
    SettingsIpc(String),
    HudIpc(String),
    /// A suggestion chip on the start page (`vb://command/?q=…`) asked the assistant to do this.
    Command(String),
    Eval { js: String, reply: Sender<String> },
    Navigate(String),
    NewTab(Option<String>),
    SelectTab(usize),
    CloseTab(Option<usize>),
    PageLoad { tab: u64, url: String, finished: bool },
    Title { tab: u64, title: String },
    PageInfo { tab: u64, icon: String, touch: String, login: bool },
    FillLogin(Sender<String>),
    /// A saved login read off the UI thread, to fill into the tab it was read for.
    FillWith { tab: u64, origin: String, username: String, password: String, reply: Sender<String> },
    Hotkey(bool),
    PushReleased,
    Menu(String),
    Cookies(Vec<cookie::Cookie<'static>>, String),
    UpdateChecked { result: Result<Option<updater::Release>, String>, manual: bool },
    Quit,
}

/// State shared by the threads.
struct Shared {
    config: Mutex<Config>,
    library: Arc<Mutex<Library>>,
    listening: AtomicBool,
    mic: Arc<audio::Control>,
    cancel: Arc<AtomicBool>,
    loading: AtomicBool,
    /// Title and URL of each tab and the active index, for the agent.
    tabs: Mutex<(Vec<(String, String)>, usize)>,
    /// Origins with a saved password (no passwords), so page loads never touch the Keychain.
    login_origins: Mutex<std::collections::HashSet<String>>,
    proxy: EventLoopProxy<UserEvent>,
}

/// Reads the saved logins in the background (the Keychain may ask the user, which must never
/// freeze the window), then refreshes the origin list and the Settings → Passwords pane.
fn refresh_logins(shared: &Arc<Shared>) {
    let shared = shared.clone();
    std::thread::spawn(move || {
        let logins = vault::load().unwrap_or_else(|e| {
            eprintln!("[vault] {e}");
            Vec::new()
        });
        *shared.login_origins.lock().unwrap() = logins.iter().map(|l| l.origin.clone()).collect();
        let list: Vec<Value> = logins.iter().map(|l| json!({"origin": l.origin, "username": l.username})).collect();
        let _ = shared.proxy.send_event(UserEvent::Settings(json!({"logins": list})));
        let _ = shared.proxy.send_event(UserEvent::Menu("refresh-tabs".into()));
    });
}

impl Shared {
    fn ui(&self, v: Value) {
        let _ = self.proxy.send_event(UserEvent::Ui(v));
    }

    fn log(&self, role: &str, text: &str) {
        if !text.is_empty() {
            self.ui(json!({"log": {"role": role, "text": text}}));
        }
    }
}

/// The agent's view of the window: every call hops to the UI thread.
struct PageHandle(Arc<Shared>);

impl PageHandle {
    fn ask_ui(&self, ev: UserEvent, rx: Receiver<String>, timeout: Duration) -> Result<String, String> {
        self.0.proxy.send_event(ev).map_err(|_| "window closed")?;
        rx.recv_timeout(timeout).map_err(|_| "the page didn't answer".to_owned())
    }
}

impl Browser for PageHandle {
    fn eval(&self, expr: &str) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        let raw = self.ask_ui(UserEvent::Eval { js: agent::wrap(expr), reply: tx }, rx, Duration::from_secs(8))?;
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
        let _ = self.0.proxy.send_event(UserEvent::Navigate(url.to_owned()));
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
        self.0.ui(json!({"status": text, "kind": kind}));
    }

    fn log(&self, role: &str, text: &str) {
        self.0.log(role, text);
    }

    fn speak(&self, text: &str) {
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        eprintln!("[speak] at {}: {text}", epoch.as_millis());
        if !self.0.config.lock().unwrap().speak {
            return;
        }
        #[cfg(target_os = "macos")]
        {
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
        // Without `say`, the simulation still waits about as long as speaking would take.
        #[cfg(not(target_os = "macos"))]
        if std::env::var_os("VOICE_BROWSER_SIMULATING").is_some() {
            std::thread::sleep(Duration::from_millis(text.split_whitespace().count() as u64 * 330));
        }
    }

    fn tabs(&self) -> (Vec<(String, String)>, usize) {
        self.0.tabs.lock().unwrap().clone()
    }

    fn new_tab(&self, url: Option<&str>) {
        self.0.loading.store(true, Ordering::Relaxed);
        let _ = self.0.proxy.send_event(UserEvent::NewTab(url.map(str::to_owned)));
    }

    fn switch_tab(&self, index: usize) {
        let _ = self.0.proxy.send_event(UserEvent::SelectTab(index));
    }

    fn close_tab(&self, index: Option<usize>) {
        let _ = self.0.proxy.send_event(UserEvent::CloseTab(index));
    }

    fn fill_login(&self) -> String {
        let (tx, rx) = mpsc::channel();
        self.ask_ui(UserEvent::FillLogin(tx), rx, Duration::from_secs(30)).unwrap_or_else(|e| format!("error: {e}"))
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
    let t = t.trim();
    match t {
        "stop listening" | "pause listening" | "stop listening please" | "go to sleep" | "mute" => Some(Local::Pause),
        "start listening" | "resume listening" | "wake up" | "unmute" => Some(Local::Resume),
        "stop" | "cancel" | "never mind" | "nevermind" | "wait stop" => Some(Local::Cancel),
        _ => None,
    }
}

/// A request heard or typed: handled locally, or queued for the agent.
fn request(shared: &Shared, text: &str, via: &str, commands: &Sender<String>) {
    let listening = shared.listening.load(Ordering::Relaxed);
    match local_command(text) {
        Some(Local::Resume) => {
            shared.listening.store(true, Ordering::Relaxed);
            shared.ui(json!({"mic": "live", "heard": text, "status": "Listening again.", "kind": ""}));
            shared.log("note", "Listening again.");
        }
        _ if !listening && via == "voice" => {}
        Some(Local::Pause) => {
            shared.listening.store(false, Ordering::Relaxed);
            shared.cancel.store(true, Ordering::Relaxed);
            shared.ui(json!({"mic": "off", "heard": text, "status": "Paused. Say “start listening” to resume.", "kind": ""}));
            shared.log("note", "Paused listening.");
        }
        Some(Local::Cancel) => {
            shared.cancel.store(true, Ordering::Relaxed);
            shared.ui(json!({"heard": text, "status": "Cancelled.", "kind": ""}));
            shared.log("note", "Cancelled.");
        }
        None => {
            shared.ui(json!({"heard": text, "log": {"role": "user", "text": text, "via": via}}));
            let _ = commands.send(text.to_owned());
        }
    }
}

fn voice_thread(shared: Arc<Shared>, audio_rx: Receiver<AudioEvent>, commands: Sender<String>) {
    for ev in audio_rx {
        match ev {
            AudioEvent::Level(l) => shared.ui(json!({"level": l})),
            AudioEvent::Speaking(on) => {
                let mic = if !shared.listening.load(Ordering::Relaxed) { "off" } else if on { "speaking" } else { "live" };
                shared.ui(json!({"mic": mic}));
            }
            AudioEvent::Utterance(samples) => {
                let config = shared.config.lock().unwrap().clone();
                let speech = match providers::speech_provider(&config) {
                    Ok(p) => p,
                    Err(e) => {
                        shared.ui(json!({"status": e, "kind": "error"}));
                        // Credentials live in the Voice pane unless the assistant's provider is the same one.
                        let pane = if config.voice_provider == config.agent_provider { "settings-assistant" } else { "settings-voice" };
                        let _ = shared.proxy.send_event(UserEvent::Menu(pane.into()));
                        continue;
                    }
                };
                shared.ui(json!({"status": "Transcribing…", "kind": "busy"}));
                let t0 = Instant::now();
                let text = match speech.transcribe(&audio::wav(&samples)) {
                    Ok(t) => t,
                    Err(e) => {
                        shared.ui(json!({"status": e, "kind": "error"}));
                        shared.log("error", &e);
                        continue;
                    }
                };
                eprintln!("[voice] {:.1}s of audio -> \"{text}\" in {:.2}s", samples.len() as f32 / audio::RATE as f32, t0.elapsed().as_secs_f32());
                if text.is_empty() {
                    shared.ui(json!({"status": "", "kind": ""}));
                    continue;
                }
                request(&shared, &text, "voice", &commands);
            }
        }
    }
}

fn agent_thread(shared: Arc<Shared>, commands: Receiver<String>, idle: Sender<()>) {
    let page = PageHandle(shared.clone());
    // The provider id goes with the agent: switching provider starts fresh, like switching model.
    let mut agent: Option<(String, Agent)> = None;
    for command in commands {
        let config = shared.config.lock().unwrap().clone();
        let client = match providers::chat_provider(&config) {
            Ok(c) => c,
            Err(e) => {
                page.status(&e, "error");
                shared.log("error", &e);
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
        shared.cancel.store(false, Ordering::Relaxed);
        match agent.run(&command, &page, &shared.cancel) {
            Outcome::Done(s) => {
                page.status(&s, "");
                shared.log("done", &s);
            }
            Outcome::Said(s) => shared.log("said", &s),
            Outcome::Asked(q) => shared.log("ask", &q),
            Outcome::Ignored => {
                page.status("", "");
                shared.log("note", "That didn’t sound like a request, so I let it pass.");
            }
            Outcome::Cancelled => {
                page.status("Cancelled.", "");
                shared.log("note", "Cancelled.");
            }
            Outcome::Failed(e) => {
                page.status(&e, "error");
                shared.log("error", &e);
            }
        }
        let _ = idle.send(());
    }
}

/// `--simulate a.wav b.wav`: feed recorded commands instead of the microphone, at the pace of
/// someone speaking them, then quit. Tests the whole loop on machines without a mic.
fn simulate(files: Vec<String>, audio_tx: Sender<AudioEvent>, idle: Receiver<()>, proxy: EventLoopProxy<UserEvent>) {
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
        let _ = proxy.send_event(UserEvent::Quit);
    });
}

/// The `vb://start/` page: favorites and the most visited sites.
fn start_page(shared: &Shared) -> Response<std::borrow::Cow<'static, [u8]>> {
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
    Response::builder().header("Content-Type", "text/html; charset=utf-8").body(std::borrow::Cow::Owned(html.into_bytes())).unwrap()
}

/// "alt+Space" → "⌥Space", the way macOS writes shortcuts.
fn hotkey_label(spec: &str) -> String {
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
fn command_link(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    (u.scheme() == "vb" && u.host_str() == Some("command")).then(|| u.query_pairs().find(|(k, _)| k == "q").map(|(_, v)| v.into_owned()))?
}

fn theme(name: &str) -> Option<Theme> {
    match name {
        "light" => Some(Theme::Light),
        "dark" => Some(Theme::Dark),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn vibrancy(window: &Window) {
    use window_vibrancy::{NSVisualEffectMaterial, NSVisualEffectState, apply_vibrancy};
    let _ = apply_vibrancy(window, NSVisualEffectMaterial::Sidebar, Some(NSVisualEffectState::FollowsWindowActiveState), None);
}

#[cfg(not(target_os = "macos"))]
fn vibrancy(_: &Window) {}

/// Builds a webview inside `window` at the builder's bounds.
fn child(window: &Window, builder: WebViewBuilder) -> wry::Result<WebView> {
    #[cfg(target_os = "linux")]
    {
        // ponytail: Linux stacks every webview in the window's box; the overlay layout is macOS-only.
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().unwrap())
    }
    #[cfg(not(target_os = "linux"))]
    builder.build_as_child(window)
}

/// Rounds a webview's corners (0 for square), like the content area of a Tahoe window between its
/// floating sidebar and inspector.
#[cfg(target_os = "macos")]
fn round_corners(view: &WebView, radius: f64) {
    use wry::WebViewExtMacOS;
    let wk = view.webview();
    wk.setWantsLayer(true);
    if let Some(layer) = wk.layer() {
        layer.setCornerRadius(radius);
        layer.setMasksToBounds(radius > 0.0);
    }
}

#[cfg(not(target_os = "macos"))]
fn round_corners(_: &WebView, _: f64) {}

fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
    Rect { position: LogicalPosition::new(x, y).into(), size: LogicalSize::new(w, h).into() }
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
}

fn fmt_count(n: usize) -> String {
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

/// The app icon for the Settings "Updates" pane, as a data URL.
fn app_icon() -> String {
    const PNG: &[u8] = include_bytes!("../packaging/AppIcon.png");
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::from("data:image/png;base64,");
    for c in PNG.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

struct Tab {
    id: u64,
    view: WebView,
    url: String,
    title: String,
    loading: bool,
    icon: String,
    login: bool,
    zoom: f64,
}

struct App {
    window: Window,
    chrome: WebView,
    /// The voice HUD docked over the address field (status line mode), and its height while shown.
    hud: WebView,
    hud_size: Option<(u32, u32)>,
    /// The address field's frame in the window: x, y, width, height.
    addr: [i32; 4],
    /// The page sits between floating panels, so its corners round to match them.
    framed: bool,
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    /// Space the chrome leaves around the page: top, left, right, bottom.
    insets: [u32; 4],
    settings: Option<(Window, WebView)>,
    shared: Arc<Shared>,
    commands: Sender<String>,
    stream: Option<cpal::Stream>,
    mic_error: Option<String>,
    #[cfg(target_os = "macos")]
    hotkeys: Option<global_hotkey::GlobalHotKeyManager>,
    #[cfg(target_os = "macos")]
    hotkey: Option<global_hotkey::hotkey::HotKey>,
    holding: bool,
    simulating: bool,
    /// A newer release, once a check found one.
    update: Option<updater::Release>,
    update_text: String,
}

impl App {
    fn config(&self) -> Config {
        self.shared.config.lock().unwrap().clone()
    }

    fn content_rect(&self) -> Rect {
        let s = self.window.inner_size().to_logical::<u32>(self.window.scale_factor());
        let [top, left, right, bottom] = self.insets;
        rect(left as i32, top as i32, s.width.saturating_sub(left + right).max(1), s.height.saturating_sub(top + bottom).max(1))
    }

    fn layout(&self) {
        let s = self.window.inner_size().to_logical::<u32>(self.window.scale_factor());
        let _ = self.chrome.set_bounds(rect(0, 0, s.width, s.height));
        let r = self.content_rect();
        for t in &self.tabs {
            let _ = t.view.set_bounds(r);
            round_corners(&t.view, if self.framed { 12.0 } else { 0.0 });
        }
        self.place_hud();
    }

    /// Centers the HUD over the top of the page and keeps it above the tab views.
    fn place_hud(&self) {
        let Some((_, h)) = self.hud_size else { return };
        // Over the address field (its own margins hold the shadow), so it never covers the page's header.
        let [x, y, w, _] = self.addr;
        let _ = self.hud.set_bounds(rect(x - 14, y - 6, w.max(200) as u32 + 28, h));
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowExtMacOS;
            use wry::WebViewExtMacOS;
            let _ = self.hud.reparent(self.window.ns_window() as *mut _);
        }
    }

    fn hud_ipc(&mut self, body: &str) {
        let msg: Value = serde_json::from_str(body).unwrap_or_default();
        if msg["type"] == "open" && !self.config().panel {
            self.set_pref("panel", &json!(true));
            return;
        }
        if msg["type"] == "cancel" {
            self.shared.cancel.store(true, Ordering::Relaxed);
            self.shared.log("note", "Stopped.");
        }
        if msg["type"] != "hud" {
            return;
        }
        if msg["show"].as_bool() == Some(true) && !self.config().panel {
            self.hud_size = Some((msg["w"].as_u64().unwrap_or(300) as u32, msg["h"].as_u64().unwrap_or(50) as u32));
            self.place_hud();
            let _ = self.hud.set_visible(true);
        } else {
            self.hud_size = None;
            let _ = self.hud.set_visible(false);
        }
    }

    fn tab_view(&self, id: u64, url: &str) -> wry::Result<WebView> {
        let p = self.shared.proxy.clone();
        let (p1, p2, p3, p4) = (p.clone(), p.clone(), p.clone(), p.clone());
        let shared = self.shared.clone();
        child(
            &self.window,
            WebViewBuilder::new()
                .with_bounds(self.content_rect())
                .with_url(url)
                .with_user_agent(USER_AGENT)
                .with_back_forward_navigation_gestures(true)
                .with_devtools(true)
                .with_custom_protocol("vb".into(), move |_, _req: Request<Vec<u8>>| start_page(&shared))
                .with_on_page_load_handler(move |ev, url| {
                    drop(p1.send_event(UserEvent::PageLoad { tab: id, url, finished: matches!(ev, PageLoadEvent::Finished) }))
                })
                .with_document_title_changed_handler(move |title| drop(p2.send_event(UserEvent::Title { tab: id, title })))
                // Start-page chips are links to vb://command/?q=…: run them instead of navigating.
                .with_navigation_handler(move |url| match command_link(&url) {
                    Some(text) => {
                        drop(p4.send_event(UserEvent::Command(text)));
                        false
                    }
                    None => true,
                })
                // Links that ask for a new window open in a new tab (web pages only).
                .with_new_window_req_handler(move |url, _| {
                    if let Some(url) = agent::web_url(&url) {
                        drop(p3.send_event(UserEvent::NewTab(Some(url))));
                    }
                    NewWindowResponse::Deny
                }),
        )
    }

    fn open_tab(&mut self, url: Option<String>, focus_url: bool) {
        let url = url.map(|u| agent::normalize_url(&u)).unwrap_or_else(|| START.into());
        let id = self.next_id;
        self.next_id += 1;
        match self.tab_view(id, &url) {
            Ok(view) => {
                round_corners(&view, if self.framed { 12.0 } else { 0.0 });
                self.tabs.push(Tab { id, view, url, title: String::new(), loading: true, icon: String::new(), login: false, zoom: 1.0 });
                self.select(self.tabs.len() - 1);
                if focus_url {
                    let _ = self.chrome.focus();
                    self.shared.ui(json!({"focusUrl": true}));
                }
            }
            Err(e) => self.shared.ui(json!({"status": format!("Couldn't open a tab: {e}"), "kind": "error"})),
        }
    }

    fn select(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.active = index;
        let r = self.content_rect();
        for (i, t) in self.tabs.iter().enumerate() {
            let _ = t.view.set_visible(i == index);
            if i == index {
                let _ = t.view.set_bounds(r);
            }
        }
        let _ = self.tabs[index].view.focus();
        self.shared.loading.store(self.tabs[index].loading, Ordering::Relaxed);
        self.push_tabs();
        self.place_hud();
    }

    fn close(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            let _ = self.tabs[0].view.load_url(START);
            return;
        }
        self.tabs.remove(index);
        let next = if index < self.active || self.active >= self.tabs.len() { self.active.saturating_sub(1) } else { self.active };
        self.select(next.min(self.tabs.len() - 1));
    }

    fn active(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn push_tabs(&self) {
        let origins = self.shared.login_origins.lock().unwrap().clone();
        let can_fill = |t: &Tab| t.login && vault::origin_of(&t.url).is_some_and(|o| origins.contains(&o));
        let lib = self.shared.library.lock().unwrap();
        let tabs: Vec<Value> = self
            .tabs
            .iter()
            .map(|t| json!({"id": t.id, "title": t.title, "url": t.url, "loading": t.loading, "icon": t.icon, "favorite": lib.is_favorite(&t.url), "login": can_fill(t)}))
            .collect();
        drop(lib);
        *self.shared.tabs.lock().unwrap() = (self.tabs.iter().map(|t| (t.title.clone(), t.url.clone())).collect(), self.active);
        self.shared.ui(json!({"tabs": tabs, "active": self.active}));
    }

    fn push_favorites(&self) {
        let favs: Vec<Value> = self
            .shared
            .library
            .lock()
            .unwrap()
            .favorites
            .iter()
            .map(|f| json!({"title": f.title, "url": f.url, "icon": vault::origin_of(&f.url).map(|o| format!("{o}/favicon.ico")).unwrap_or_default()}))
            .collect();
        self.shared.ui(json!({"favorites": favs}));
    }

    fn push_prefs(&self) {
        let c = self.config();
        self.shared.ui(json!({"prefs": c.public(), "model": c.model}));
        self.settings_ui(json!({"config": c.public()}));
    }

    fn settings_ui(&self, v: Value) {
        if let Some((_, view)) = &self.settings {
            let _ = view.evaluate_script(&format!("window.ui && ui.update({v})"));
        }
    }

    fn apply_theme(&self) {
        let t = theme(&self.config().theme);
        self.window.set_theme(t);
        if let Some((w, _)) = &self.settings {
            w.set_theme(t);
        }
    }

    /// Raises the chrome over the page while a popover is open, and puts the page back after.
    fn overlay(&self, open: bool) {
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowExtMacOS;
            use wry::WebViewExtMacOS;
            let ns_window = self.window.ns_window() as *mut _;
            let _ = if open { self.chrome.reparent(ns_window) } else { self.active().view.reparent(ns_window) };
        }
        if !open {
            self.place_hud();
        }
        #[cfg(not(target_os = "macos"))]
        let _ = open;
    }

    // ── Microphone ────────────────────────────────────────

    fn mic_state(&self) -> &'static str {
        if self.mic_error.is_some() {
            "error"
        } else if self.holding {
            "speaking"
        } else if self.shared.listening.load(Ordering::Relaxed) && self.stream_should_run() {
            "live"
        } else {
            "off"
        }
    }

    fn stream_should_run(&self) -> bool {
        match self.config().mic_mode.as_str() {
            "push" => self.holding,
            "toggle" => self.shared.listening.load(Ordering::Relaxed),
            _ => true,
        }
    }

    /// Starts or stops the capture to match the mode, so macOS's mic indicator is off when idle.
    fn sync_stream(&self) {
        use cpal::traits::StreamTrait;
        if let Some(s) = &self.stream {
            let _ = if self.stream_should_run() { s.play() } else { s.pause() };
        }
        self.shared.mic.push.store(self.config().mic_mode == "push", Ordering::Relaxed);
        self.shared.ui(json!({"mic": self.mic_state()}));
    }

    fn set_mode(&mut self) {
        let mode = self.config().mic_mode;
        self.holding = false;
        self.shared.mic.holding.store(false, Ordering::Relaxed);
        self.shared.listening.store(mode != "toggle" || self.simulating, Ordering::Relaxed);
        self.sync_stream();
    }

    fn toggle_listening(&mut self) {
        let on = !self.shared.listening.load(Ordering::Relaxed);
        self.shared.listening.store(on, Ordering::Relaxed);
        if !on {
            self.shared.cancel.store(true, Ordering::Relaxed);
        }
        self.sync_stream();
    }

    fn push(&mut self, down: bool) {
        if down && !self.holding {
            self.holding = true;
            self.shared.listening.store(true, Ordering::Relaxed);
            self.shared.mic.holding.store(true, Ordering::Relaxed);
            self.sync_stream();
        } else if !down && self.holding {
            // Keep recording a moment so the last syllable isn't cut, then send what was held.
            let (mic, proxy) = (self.shared.mic.clone(), self.shared.proxy.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                mic.holding.store(false, Ordering::Relaxed);
                mic.flush.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(120));
                let _ = proxy.send_event(UserEvent::PushReleased);
            });
        }
    }

    fn hotkey(&mut self, pressed: bool) {
        match self.config().mic_mode.as_str() {
            "push" => self.push(pressed),
            _ if pressed => self.toggle_listening(),
            _ => {}
        }
    }

    #[cfg(target_os = "macos")]
    fn register_hotkey(&mut self) -> Result<(), String> {
        let Some(mgr) = &self.hotkeys else { return Err("Global shortcuts are unavailable.".into()) };
        if let Some(old) = self.hotkey.take() {
            let _ = mgr.unregister(old);
        }
        let spec = self.config().hotkey;
        let hk: global_hotkey::hotkey::HotKey = spec.parse().map_err(|e| format!("“{spec}” isn't a shortcut: {e}"))?;
        mgr.register(hk).map_err(|e| format!("That shortcut is taken by another app ({e}). Pick another."))?;
        self.hotkey = Some(hk);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn pause_hotkey(&mut self) {
        if let (Some(mgr), Some(hk)) = (&self.hotkeys, self.hotkey.take()) {
            let _ = mgr.unregister(hk);
        }
    }

    // ── Updates ───────────────────────────────────────────

    fn check_updates(&self, manual: bool) {
        let proxy = self.shared.proxy.clone();
        std::thread::spawn(move || {
            let test_tag = std::env::var("VOICE_BROWSER_UPDATE_TAG").ok();
            let result = updater::check(VERSION, test_tag.as_deref()).map(|r| {
                // Never offer again a release that already failed to start here.
                let rejected = updater::rolled_back(&updater::notice_path(), VERSION);
                r.filter(|r| Some(&r.tag_name) != rejected.as_ref())
            });
            let _ = proxy.send_event(UserEvent::UpdateChecked { result, manual });
        });
    }

    fn update_checked(&mut self, result: Result<Option<updater::Release>, String>, manual: bool) {
        let (state, text) = match result {
            Ok(Some(r)) => {
                let text = format!("Version {} is ready to install.", r.tag_name.trim_start_matches('v'));
                self.update = Some(r);
                ("ready", text)
            }
            Ok(None) => ("current", format!("Voice Browser {VERSION} is up to date.")),
            // Background checks fail quietly (offline, no token); a click shows why.
            Err(e) if manual => ("error", format!("Couldn't check for updates: {e}")),
            Err(_) => return,
        };
        self.update_text = text.clone();
        self.shared.ui(json!({"update": self.update.is_some()}));
        self.settings_ui(json!({"update": {"state": state, "text": text}}));
    }

    fn install_update(&self) {
        let Some(release) = self.update.clone() else { return };
        self.settings_ui(json!({"update": {"state": "working", "text": "Downloading and checking the update…"}}));
        self.shared.ui(json!({"status": "Downloading the update…", "kind": "busy"}));
        let proxy = self.shared.proxy.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let target = updater::install_target(&std::env::current_exe().map_err(|e| e.to_string())?)?;
                let stage = updater::prepare(&release, &target)?;
                updater::install(&stage, &target, &release.tag_name, &updater::notice_path())
            })();
            match result {
                // The helper swaps the app once this process is gone, then reopens it.
                Ok(()) => drop(proxy.send_event(UserEvent::Quit)),
                Err(e) => {
                    let text = format!("Couldn't install the update: {e}");
                    let _ = proxy.send_event(UserEvent::Settings(json!({"update": {"state": "error", "text": text}})));
                    let _ = proxy.send_event(UserEvent::Ui(json!({"status": text, "kind": "error"})));
                }
            }
        });
    }

    // ── Settings window ───────────────────────────────────

    fn open_settings(&mut self, target: &EventLoopWindowTarget<UserEvent>, pane: Option<&str>) {
        if let Some((w, _)) = &self.settings {
            w.set_focus();
        } else {
            let mut builder = WindowBuilder::new()
                .with_title("General")
                .with_inner_size(tao::dpi::LogicalSize::new(700.0, 640.0))
                .with_resizable(false)
                .with_transparent(true)
                // Shown once the page has drawn, like a native window (no blank frame first).
                .with_visible(false);
            #[cfg(target_os = "macos")]
            {
                use tao::platform::macos::WindowBuilderExtMacOS;
                // The page draws the centered title above its tab icons, like Safari's Settings.
                builder = builder.with_titlebar_transparent(true).with_fullsize_content_view(true).with_title_hidden(true);
            }
            let Ok(w) = builder.build(target) else { return };
            w.set_theme(theme(&self.config().theme));
            vibrancy(&w);
            let p = self.shared.proxy.clone();
            let size = w.inner_size().to_logical::<u32>(w.scale_factor());
            let view = child(
                &w,
                WebViewBuilder::new()
                    .with_bounds(rect(0, 0, size.width, size.height))
                    .with_transparent(true)
                    .with_html(include_str!("settings.html"))
            // This page can message the app: it must never load anything else (a dropped link, a redirect).
            .with_navigation_handler(|url| url.starts_with("about:") || url.starts_with("data:"))
            .with_drag_drop_handler(|_| true)
                    .with_ipc_handler(move |req| drop(p.send_event(UserEvent::SettingsIpc(req.into_body())))),
            );
            match view {
                Ok(view) => self.settings = Some((w, view)),
                Err(e) => eprintln!("settings: {e}"),
            }
        }
        if let Some(p) = pane {
            self.settings_ui(json!({"pane": p}));
        }
    }

    fn settings_ipc(&mut self, body: &str) {
        let msg: Value = serde_json::from_str(body).unwrap_or_default();
        match msg["type"].as_str().unwrap_or("") {
            "ready" => {
                if let Some((w, _)) = &self.settings {
                    w.set_visible(true);
                    w.set_focus();
                }
                let profiles: Vec<Value> = chrome::profiles().into_iter().map(|p| json!({"dir": p.dir, "name": p.name})).collect();
                let update = if self.update.is_some() { "ready" } else { "idle" };
                let text = if self.update_text.is_empty() { "Not checked yet.".to_owned() } else { self.update_text.clone() };
                self.settings_ui(json!({"config": self.config().public(), "version": VERSION, "profiles": profiles, "icon": app_icon(), "update": {"state": update, "text": text}}));
                self.push_logins();
            }
            "title" => {
                if let Some((w, _)) = &self.settings {
                    w.set_title(msg["text"].as_str().unwrap_or("Settings"));
                }
            }
            "drag" => {
                if let Some((w, _)) = &self.settings {
                    let _ = w.drag_window();
                }
            }
            "resize" => {
                if let Some((w, view)) = &self.settings {
                    // Grow or shrink downward from the title bar, as macOS does for Settings windows.
                    let h = msg["height"].as_f64().unwrap_or(600.0).clamp(300.0, 900.0);
                    let top = w.outer_position().ok();
                    w.set_inner_size(tao::dpi::LogicalSize::new(700.0, h));
                    if let Some(top) = top {
                        w.set_outer_position(top);
                    }
                    let _ = view.set_bounds(rect(0, 0, 700, h as u32));
                }
            }
            "pref" => self.set_pref(msg["name"].as_str().unwrap_or(""), &msg["value"]),
            "recording" => {
                #[cfg(target_os = "macos")]
                if msg["on"].as_bool() == Some(true) {
                    self.pause_hotkey();
                } else {
                    let err = self.register_hotkey().err();
                    self.settings_ui(json!({"hotkeyError": err}));
                }
            }
            "removeLogin" => {
                let (origin, username) = (msg["origin"].as_str().unwrap_or("").to_owned(), msg["username"].as_str().unwrap_or("").to_owned());
                let shared = self.shared.clone();
                std::thread::spawn(move || {
                    if let Err(e) = vault::remove(&origin, &username) {
                        eprintln!("[vault] {e}");
                    }
                    refresh_logins(&shared);
                });
            }
            "importChrome" => self.import_chrome(msg["profile"].as_str().unwrap_or("").to_owned(), &msg["what"]),
            "checkUpdate" => self.check_updates(true),
            "installUpdate" => self.install_update(),
            _ => {}
        }
    }

    fn push_logins(&self) {
        refresh_logins(&self.shared);
    }

    fn set_pref(&mut self, name: &str, value: &Value) {
        let saved = {
            let mut c = self.shared.config.lock().unwrap();
            c.set(name, value);
            c.save()
        };
        if let Err(e) = saved {
            self.shared.ui(json!({"status": format!("Couldn't save settings: {e}"), "kind": "error"}));
        }
        match name {
            "theme" => self.apply_theme(),
            "mic_mode" => self.set_mode(),
            "panel" => {
                self.hud_size = None;
                let _ = self.hud.set_visible(false);
            }
            #[cfg(target_os = "macos")]
            "hotkey" => {
                let err = self.register_hotkey().err();
                self.settings_ui(json!({"hotkeyError": err}));
            }
            "provider_setting" => self.shared.ui(json!({"status": "Saved. Just talk.", "kind": ""})),
            _ => {}
        }
        self.push_prefs();
    }

    /// Imports in the background (reading Chrome's key waits on a Keychain prompt); cookies come
    /// back to the UI thread because WebKit's cookie store lives there.
    fn import_chrome(&self, dir: String, what: &Value) {
        let want = |k: &str| what.as_array().is_some_and(|a| a.iter().any(|v| v == k));
        let (bookmarks, history, passwords, cookies) = (want("bookmarks"), want("history"), want("passwords"), want("cookies"));
        let (library, proxy) = (self.shared.library.clone(), self.shared.proxy.clone());
        std::thread::spawn(move || {
            let mut done: Vec<String> = Vec::new();
            let mut failed: Vec<String> = Vec::new();
            let plural = |n: usize, one: &str, many: &str| format!("{} {}", fmt_count(n), if n == 1 { one } else { many });
            let Some(profile) = chrome::profiles().into_iter().find(|p| p.dir == dir) else {
                let _ = proxy.send_event(UserEvent::Settings(json!({"import": {"ok": false, "text": "Chrome profile not found."}})));
                return;
            };
            if bookmarks {
                match chrome::bookmarks(&profile) {
                    Ok(b) => {
                        let n = library.lock().unwrap().import_favorites(b.into_iter().map(|b| library::Favorite { title: b.title, url: b.url }).collect());
                        done.push(plural(n, "favorite", "favorites"));
                    }
                    Err(e) => failed.push(format!("bookmarks ({e})")),
                }
            }
            if history {
                match chrome::history(&profile, 5000) {
                    Ok(h) => {
                        let visits = h.into_iter().map(|v| library::Visit { url: v.url, title: v.title, visits: v.visit_count.max(1) as u32, last: v.last_visit_unix }).collect();
                        let n = library.lock().unwrap().import_history(visits);
                        done.push(plural(n, "history item", "history items"));
                        // Chrome's cached icons for the sites the start page will show.
                        let hosts = library.lock().unwrap().frequent_hosts(40);
                        if let Ok(icons) = chrome::favicons(&profile, &hosts) {
                            library.lock().unwrap().import_icons(icons);
                        }
                    }
                    Err(e) => failed.push(format!("history ({e})")),
                }
            }
            library.lock().unwrap().save();
            let mut pending_cookies = None;
            if passwords || cookies {
                match chrome::safe_storage_key() {
                    Err(e) => failed.push(format!("passwords and sign-ins ({e})")),
                    Ok(key) => {
                        if passwords {
                            match chrome::passwords(&profile, &key).and_then(vault::merge) {
                                Ok((added, updated)) => done.push(plural(added + updated, "password", "passwords")),
                                Err(e) => failed.push(format!("passwords ({e})")),
                            }
                        }
                        if cookies {
                            match chrome::cookies(&profile, &key) {
                                Ok(c) => pending_cookies = Some(c.iter().map(chrome::CookieRecord::to_cookie).collect::<Vec<_>>()),
                                Err(e) => failed.push(format!("sign-ins ({e})")),
                            }
                        }
                    }
                }
            }
            let mut text = if done.is_empty() { String::new() } else { format!("Imported {}", done.join(", ")) };
            if !failed.is_empty() {
                text.push_str(&format!("{}Couldn't import {}.", if text.is_empty() { "" } else { ". " }, failed.join("; ")));
            }
            match pending_cookies {
                Some(c) => drop(proxy.send_event(UserEvent::Cookies(c, text))),
                None => {
                    let ok = failed.is_empty();
                    let text = if text.is_empty() { "Nothing to import.".into() } else if ok { format!("{text}.") } else { text };
                    let _ = proxy.send_event(UserEvent::Settings(json!({"import": {"ok": ok, "text": text}})));
                    let _ = proxy.send_event(UserEvent::Menu("refresh-library".into()));
                }
            }
        });
    }

    /// Reads the password for the active tab's site off the UI thread, then fills it there. The page
    /// itself checks it is still on that origin when the password arrives (see `fillLogin`).
    fn fill_login(&self, reply: Sender<String>) {
        if self.active().loading {
            let _ = reply.send("error: the page is still loading; try again once it has loaded".into());
            return;
        }
        let (tab, url) = (self.active().id, self.active().url.clone());
        let proxy = self.shared.proxy.clone();
        std::thread::spawn(move || match vault::for_url(&url).into_iter().next() {
            Some(l) => drop(proxy.send_event(UserEvent::FillWith { tab, origin: l.origin, username: l.username, password: l.password, reply })),
            None => drop(reply.send(format!("no saved password for {}", library::host(&url)))),
        });
    }

    fn fill_with(&self, tab: u64, origin: &str, username: &str, password: &str, reply: Sender<String>) {
        let Some(t) = self.tabs.iter().find(|t| t.id == tab) else {
            let _ = reply.send("error: the tab was closed".into());
            return;
        };
        let host = library::host(&t.url).to_owned();
        // The password goes straight into the page; neither the reply nor any log carries it.
        let js = agent::wrap(&format!(
            "fillLogin({}, {}, {})",
            Value::String(username.to_owned()),
            Value::String(password.to_owned()),
            Value::String(origin.to_owned())
        ));
        let _ = t.view.evaluate_script_with_callback(&js, move |r| {
            let r: Value = serde_json::from_str(&r).unwrap_or(Value::String(r));
            let r = match &r {
                Value::String(s) if s.starts_with('{') => serde_json::from_str(s).unwrap_or(r),
                _ => r,
            };
            let msg = match r.get("__error").and_then(Value::as_str) {
                Some(e) => format!("error: {e}"),
                None => format!("{} for {host}", r.as_str().unwrap_or("filled login")),
            };
            let _ = reply.send(msg);
        });
    }

    // ── Chrome window events ──────────────────────────────

    fn chrome_ipc(&mut self, target: &EventLoopWindowTarget<UserEvent>, body: &str) {
        let msg: Value = serde_json::from_str(body).unwrap_or_default();
        let index = msg["id"].as_u64().and_then(|id| self.tabs.iter().position(|t| t.id == id));
        match msg["type"].as_str().unwrap_or("") {
            "ready" => {
                self.push_prefs();
                self.push_tabs();
                self.push_favorites();
                let mut state = json!({"mic": self.mic_state(), "update": self.update.is_some()});
                if let Some(e) = &self.mic_error {
                    state["status"] = json!(format!("Microphone unavailable: {e}"));
                    state["kind"] = json!("error");
                }
                self.shared.ui(state);
                if providers::chat_provider(&self.config()).is_err() {
                    self.open_settings(target, Some("assistant"));
                }
            }
            "insets" => {
                let n = |k: &str| msg[k].as_u64().unwrap_or(0) as u32;
                self.insets = [n("top"), n("left"), n("right"), n("bottom")];
                self.framed = msg["framed"].as_bool() == Some(true);
                if let Some(a) = msg["addr"].as_array() {
                    let v = |i: usize| a.get(i).and_then(Value::as_i64).unwrap_or(0) as i32;
                    self.addr = [v(0), v(1), v(2), v(3)];
                }
                self.layout();
            }
            "drag" => drop(self.window.drag_window()),
            "zoomWindow" => self.window.set_maximized(!self.window.is_maximized()),
            "overlay" => self.overlay(msg["open"].as_bool() == Some(true)),
            "navigate" => {
                let url = agent::normalize_url(msg["url"].as_str().unwrap_or(""));
                self.shared.loading.store(true, Ordering::Relaxed);
                let _ = self.active().view.load_url(&url);
                let _ = self.active().view.focus();
            }
            "back" => drop(self.active().view.evaluate_script("history.back()")),
            "forward" => drop(self.active().view.evaluate_script("history.forward()")),
            "reload" => drop(self.active().view.evaluate_script("location.reload()")),
            "newTab" => self.open_tab(None, true),
            "selectTab" => {
                if let Some(i) = index {
                    self.select(i)
                }
            }
            "closeTab" => {
                if let Some(i) = index {
                    self.close(i)
                }
            }
            "favorite" => self.toggle_favorite(),
            "fillLogin" => {
                let (tx, rx) = mpsc::channel();
                self.fill_login(tx);
                let shared = self.shared.clone();
                std::thread::spawn(move || {
                    if let Ok(r) = rx.recv_timeout(Duration::from_secs(10)) {
                        shared.ui(json!({"status": r, "kind": if r.starts_with("error") { "error" } else { "" }}));
                    }
                });
            }
            "suggest" => {
                let s = self.shared.library.lock().unwrap().suggest(msg["q"].as_str().unwrap_or(""), 6);
                self.shared.ui(json!({"suggestions": s}));
            }
            "toggleMic" => {
                if self.config().mic_mode != "push" {
                    self.toggle_listening();
                }
            }
            "push" => self.push(msg["down"].as_bool() == Some(true)),
            "command" => {
                let text = msg["text"].as_str().unwrap_or("").trim().to_owned();
                if !text.is_empty() {
                    request(&self.shared, &text, "text", &self.commands);
                }
            }
            "pref" => self.set_pref(msg["name"].as_str().unwrap_or(""), &msg["value"]),
            "settings" => self.open_settings(target, None),
            "installUpdate" => self.install_update(),
            _ => {}
        }
    }

    fn toggle_favorite(&self) {
        let (url, title) = (self.active().url.clone(), self.active().title.clone());
        if url.starts_with("http") {
            let added = {
                let mut lib = self.shared.library.lock().unwrap();
                let added = lib.toggle_favorite(&url, &title);
                lib.save();
                added
            };
            self.push_favorites();
            self.push_tabs();
            self.shared.ui(json!({"status": if added { "Added to Favorites." } else { "Removed from Favorites." }, "kind": "done"}));
        }
    }

    fn menu(&mut self, target: &EventLoopWindowTarget<UserEvent>, id: &str) {
        match id {
            "favorite" => self.toggle_favorite(),
            "settings" => self.open_settings(target, None),
            "settings-assistant" => self.open_settings(target, Some("assistant")),
            "settings-voice" => self.open_settings(target, Some("voice")),
            "check-update" => {
                self.open_settings(target, Some("updates"));
                self.check_updates(true);
            }
            "new-tab" => self.open_tab(None, true),
            "close-tab" => self.close(self.active),
            "open-location" => {
                let _ = self.chrome.focus();
                self.shared.ui(json!({"focusUrl": true}));
            }
            "reload" => drop(self.active().view.evaluate_script("location.reload()")),
            "back" => drop(self.active().view.evaluate_script("history.back()")),
            "forward" => drop(self.active().view.evaluate_script("history.forward()")),
            "home" => drop(self.active().view.load_url(START)),
            "toggle-sidebar" => {
                let v = !self.config().sidebar;
                self.set_pref("sidebar", &json!(v));
            }
            "toggle-panel" => {
                let v = !self.config().panel;
                self.set_pref("panel", &json!(v));
            }
            "toggle-mic" => self.hotkey(true),
            "zoom-in" | "zoom-out" | "zoom-reset" => {
                let t = &mut self.tabs[self.active];
                t.zoom = match id {
                    "zoom-in" => (t.zoom * 1.1).min(3.0),
                    "zoom-out" => (t.zoom / 1.1).max(0.3),
                    _ => 1.0,
                };
                let _ = t.view.zoom(t.zoom);
            }
            "next-tab" => self.select((self.active + 1) % self.tabs.len()),
            "prev-tab" => self.select((self.active + self.tabs.len() - 1) % self.tabs.len()),
            "refresh-tabs" => self.push_tabs(),
            "refresh-library" => {
                self.push_favorites();
                self.push_logins();
            }
            t if t.starts_with("tab-") => {
                let n: usize = t[4..].parse().unwrap_or(1);
                self.select(if n == 9 { self.tabs.len() - 1 } else { n - 1 });
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "macos")]
fn menu() -> muda::Menu {
    use muda::accelerator::{Accelerator, Code, Modifiers as M};
    use muda::{Menu, MenuItem, PredefinedMenuItem as P, Submenu};
    let item = |id: &str, text: &str, mods: Option<M>, code: Option<Code>| MenuItem::with_id(id, text, true, code.map(|c| Accelerator::new(mods.unwrap_or(M::empty()), c)));
    let cmd = Some(M::META);
    let cmd_shift = Some(M::META | M::SHIFT);
    let about = muda::AboutMetadata { name: Some("Voice Browser".into()), version: Some(VERSION.into()), ..Default::default() };
    let menu = Menu::new();
    let app = Submenu::with_items(
        "Voice Browser",
        true,
        &[
            &P::about(None, Some(about)),
            &P::separator(),
            &item("settings", "Settings…", cmd, Some(Code::Comma)),
            &item("check-update", "Check for Updates…", None, None),
            &P::separator(),
            &P::services(None),
            &P::separator(),
            &P::hide(None),
            &P::hide_others(None),
            &P::show_all(None),
            &P::separator(),
            &P::quit(None),
        ],
    )
    .unwrap();
    let file = Submenu::with_items(
        "File",
        true,
        &[
            &item("new-tab", "New Tab", cmd, Some(Code::KeyT)),
            &item("open-location", "Open Location…", cmd, Some(Code::KeyL)),
            &P::separator(),
            &item("close-tab", "Close Tab", cmd, Some(Code::KeyW)),
        ],
    )
    .unwrap();
    let edit = Submenu::with_items(
        "Edit",
        true,
        &[&P::undo(None), &P::redo(None), &P::separator(), &P::cut(None), &P::copy(None), &P::paste(None), &P::select_all(None)],
    )
    .unwrap();
    let view = Submenu::with_items(
        "View",
        true,
        &[
            &item("toggle-sidebar", "Toggle Sidebar", cmd_shift, Some(Code::KeyL)),
            &item("toggle-panel", "Toggle Assistant Panel", cmd_shift, Some(Code::KeyA)),
            &P::separator(),
            &item("reload", "Reload Page", cmd, Some(Code::KeyR)),
            &P::separator(),
            &item("zoom-reset", "Actual Size", cmd, Some(Code::Digit0)),
            &item("zoom-in", "Zoom In", cmd, Some(Code::Equal)),
            &item("zoom-out", "Zoom Out", cmd, Some(Code::Minus)),
            &P::separator(),
            &P::fullscreen(None),
        ],
    )
    .unwrap();
    let history = Submenu::with_items(
        "History",
        true,
        &[
            &item("back", "Back", cmd, Some(Code::BracketLeft)),
            &item("forward", "Forward", cmd, Some(Code::BracketRight)),
            &item("home", "Start Page", cmd_shift, Some(Code::KeyH)),
            &P::separator(),
            &item("favorite", "Add to Favorites", cmd, Some(Code::KeyD)),
        ],
    )
    .unwrap();
    let voice = Submenu::with_items("Voice", true, &[&item("toggle-mic", "Start or Stop Listening", cmd_shift, Some(Code::KeyM))]).unwrap();
    let digits = [Code::Digit1, Code::Digit2, Code::Digit3, Code::Digit4, Code::Digit5, Code::Digit6, Code::Digit7, Code::Digit8, Code::Digit9];
    let tabs = Submenu::new("Select Tab", true);
    for (i, d) in digits.into_iter().enumerate() {
        let label = if i == 8 { "Last Tab".to_owned() } else { format!("Tab {}", i + 1) };
        tabs.append(&item(&format!("tab-{}", i + 1), &label, cmd, Some(d))).unwrap();
    }
    let window = Submenu::with_items(
        "Window",
        true,
        &[
            &P::minimize(None),
            &P::maximize(None),
            &P::separator(),
            &item("next-tab", "Show Next Tab", Some(M::CONTROL), Some(Code::Tab)),
            &item("prev-tab", "Show Previous Tab", Some(M::CONTROL | M::SHIFT), Some(Code::Tab)),
            &tabs,
        ],
    )
    .unwrap();
    menu.append_items(&[&app, &file, &edit, &view, &history, &voice, &window]).unwrap();
    menu.init_for_nsapp();
    window.set_as_windows_menu_for_nsapp();
    menu
}

fn main() -> wry::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--chrome-report") {
        chrome::report(args.iter().any(|a| a == "--with-secrets"));
        return Ok(());
    }
    // Each URL given on the command line opens in its own tab.
    let mut urls: Vec<String> = Vec::new();
    let mut simulated: Vec<String> = Vec::new();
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
    let simulating = !simulated.is_empty();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let config = Config::load();
    let mut builder = WindowBuilder::new()
        .with_title("Voice Browser")
        .with_inner_size(tao::dpi::LogicalSize::new(1320.0, 860.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(640.0, 420.0))
        .with_transparent(true)
        .with_theme(theme(&config.theme));
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::WindowBuilderExtMacOS;
        builder = builder
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true)
            .with_traffic_light_inset(tao::dpi::LogicalPosition::new(20.0, 28.0))
            .with_automatic_window_tabbing(false);
    }
    let window = builder.build(&event_loop).expect("window");
    vibrancy(&window);

    #[cfg(target_os = "macos")]
    let _menu = {
        let m = menu();
        let p = proxy.clone();
        muda::MenuEvent::set_event_handler(Some(Arc::new(move |e: muda::MenuEvent| drop(p.send_event(UserEvent::Menu(e.id.0))))));
        m
    };
    #[cfg(target_os = "macos")]
    let hotkeys = {
        let p = proxy.clone();
        global_hotkey::GlobalHotKeyEvent::set_event_handler(Some(move |e: global_hotkey::GlobalHotKeyEvent| {
            drop(p.send_event(UserEvent::Hotkey(e.state == global_hotkey::HotKeyState::Pressed)))
        }));
        global_hotkey::GlobalHotKeyManager::new().ok()
    };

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
    let shared = Arc::new(Shared {
        config: Mutex::new(config),
        library,
        listening: AtomicBool::new(true),
        mic: Arc::new(audio::Control::default()),
        cancel: Arc::new(AtomicBool::new(false)),
        loading: AtomicBool::new(true),
        tabs: Mutex::new((Vec::new(), 0)),
        login_origins: Mutex::new(Default::default()),
        proxy: proxy.clone(),
    });
    if !simulating {
        refresh_logins(&shared);
    }

    let size = window.inner_size().to_logical::<u32>(window.scale_factor());
    let p = proxy.clone();
    let chrome_view = child(
        &window,
        WebViewBuilder::new()
            .with_bounds(rect(0, 0, size.width, size.height))
            .with_transparent(true)
            .with_html(include_str!("chrome.html"))
            // This page can message the app: it must never load anything else (a dropped link, a redirect).
            .with_navigation_handler(|url| url.starts_with("about:") || url.starts_with("data:"))
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |req| drop(p.send_event(UserEvent::ChromeIpc(req.into_body())))),
    )?;

    let p = proxy.clone();
    let hud_view = child(
        &window,
        WebViewBuilder::new()
            .with_bounds(rect(0, 0, 640, 90))
            .with_transparent(true)
            .with_visible(false)
            .with_html(include_str!("hud.html"))
            // This page can message the app: it must never load anything else (a dropped link, a redirect).
            .with_navigation_handler(|url| url.starts_with("about:") || url.starts_with("data:"))
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |req| drop(p.send_event(UserEvent::HudIpc(req.into_body())))),
    )?;

    let (audio_tx, audio_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (idle_tx, idle_rx) = mpsc::channel();
    let mut mic_error = None;
    let stream = if simulating {
        // SAFETY: set before any other thread starts.
        unsafe { std::env::set_var("VOICE_BROWSER_SIMULATING", "1") };
        simulate(simulated, audio_tx.clone(), idle_rx, proxy.clone());
        None
    } else {
        audio::start(audio_tx.clone(), shared.mic.clone()).map_err(|e| mic_error = Some(e)).ok()
    };
    {
        let (s, c) = (shared.clone(), cmd_tx.clone());
        std::thread::spawn(move || voice_thread(s, audio_rx, c));
        let s = shared.clone();
        std::thread::spawn(move || agent_thread(s, cmd_rx, idle_tx));
    }

    let mut app = App {
        window,
        chrome: chrome_view,
        hud: hud_view,
        hud_size: None,
        addr: [200, 8, 600, 36],
        framed: false,
        tabs: Vec::new(),
        active: 0,
        next_id: 1,
        insets: [88, 0, 0, 0],
        settings: None,
        shared: shared.clone(),
        commands: cmd_tx,
        stream,
        mic_error,
        #[cfg(target_os = "macos")]
        hotkeys,
        #[cfg(target_os = "macos")]
        hotkey: None,
        holding: false,
        simulating,
        update: None,
        update_text: String::new(),
    };
    if urls.is_empty() {
        urls.push(START.into());
    }
    for u in urls {
        app.open_tab(Some(u), false);
    }
    app.select(0);
    app.set_mode();
    #[cfg(target_os = "macos")]
    if let Err(e) = app.register_hotkey() {
        eprintln!("[hotkey] {e}");
    }
    if !simulating {
        // Check now and then every few hours, unless turned off in Settings.
        let p = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(8));
            loop {
                let _ = p.send_event(UserEvent::Menu("auto-check-update".into()));
                std::thread::sleep(Duration::from_secs(4 * 3600));
            }
        });
    }

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        let _ = &audio_tx;
        match event {
            Event::NewEvents(StartCause::Init) => updater::confirm_current_start(),
            Event::WindowEvent { event: WindowEvent::CloseRequested, window_id, .. } => {
                if app.settings.as_ref().is_some_and(|(w, _)| w.id() == window_id) {
                    app.settings = None;
                    #[cfg(target_os = "macos")]
                    if app.hotkey.is_none() {
                        let _ = app.register_hotkey();
                    }
                } else {
                    app.shared.library.lock().unwrap().save();
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::Quit) | Event::LoopDestroyed => {
                app.shared.library.lock().unwrap().save();
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent { event: WindowEvent::Resized(_), window_id, .. } if window_id == app.window.id() => app.layout(),
            Event::UserEvent(UserEvent::Ui(v)) => {
                let _ = app.chrome.evaluate_script(&format!("window.ui && ui.update({v})"));
                // The voice HUD shows what's heard and what the assistant is doing (status line mode).
                if ["mic", "level", "heard", "status"].iter().any(|k| v.get(k).is_some()) && !app.config().panel {
                    let _ = app.hud.evaluate_script(&format!("window.ui && ui.update({v})"));
                }
            }
            Event::UserEvent(UserEvent::Settings(v)) => app.settings_ui(v),
            Event::UserEvent(UserEvent::Eval { js, reply }) => {
                // On failure the reply sender is dropped with the callback and the agent times out.
                let _ = app.active().view.evaluate_script_with_callback(&js, move |r| drop(reply.send(r)));
            }
            Event::UserEvent(UserEvent::Navigate(url)) => {
                app.shared.loading.store(true, Ordering::Relaxed);
                app.tabs[app.active].loading = true;
                let _ = app.active().view.load_url(&url);
            }
            Event::UserEvent(UserEvent::NewTab(url)) => app.open_tab(url, false),
            Event::UserEvent(UserEvent::SelectTab(i)) => app.select(i),
            Event::UserEvent(UserEvent::CloseTab(i)) => app.close(i.unwrap_or(app.active)),
            Event::UserEvent(UserEvent::PageLoad { tab, url, finished }) => {
                let active_id = app.active().id;
                let Some(t) = app.tabs.iter_mut().find(|t| t.id == tab) else { return };
                t.loading = !finished;
                t.url = url.clone();
                if !finished {
                    t.login = false;
                }
                if tab == active_id {
                    app.shared.loading.store(!finished, Ordering::Relaxed);
                }
                if finished {
                    app.shared.library.lock().unwrap().visit(&url, &t.title);
                    // The page's icon, and whether it has a login form we hold a password for.
                    let p = app.shared.proxy.clone();
                    // Icons honor their media query, so a site's dark-mode favicon shows on a dark tab.
                    let js = agent::wrap(
                        "(() => { const ls = [...document.querySelectorAll('link[rel~=\"icon\"], link[rel^=\"apple-touch-icon\"]')].filter(l => !l.media || matchMedia(l.media).matches); const touch = ls.find(l => l.rel.startsWith('apple-touch')); const icon = ls.find(l => !l.rel.startsWith('apple-touch')) || touch; return {icon: icon ? icon.href : (location.protocol.startsWith('http') ? location.origin + '/favicon.ico' : ''), touch: touch ? touch.href : '', login: loginForm().hasPassword}; })()",
                    );
                    let _ = t.view.evaluate_script_with_callback(&js, move |r| {
                        let v: Value = serde_json::from_str(&r).unwrap_or_default();
                        let v = match &v {
                            Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
                            _ => v,
                        };
                        let (icon, touch) = (v["icon"].as_str().unwrap_or("").to_owned(), v["touch"].as_str().unwrap_or("").to_owned());
                        drop(p.send_event(UserEvent::PageInfo { tab, icon, touch, login: v["login"].as_bool().unwrap_or(false) }));
                    });
                }
                app.push_tabs();
            }
            Event::UserEvent(UserEvent::Title { tab, title }) => {
                if let Some(t) = app.tabs.iter_mut().find(|t| t.id == tab) {
                    app.shared.library.lock().unwrap().title(&t.url, &title);
                    t.title = title;
                }
                app.push_tabs();
            }
            Event::UserEvent(UserEvent::PageInfo { tab, icon, touch, login }) => {
                if let Some(t) = app.tabs.iter_mut().find(|t| t.id == tab) {
                    app.shared.library.lock().unwrap().set_icon(&t.url, if touch.is_empty() { &icon } else { &touch });
                    t.icon = icon;
                    // Whether the page has a login form; push_tabs shows the key when a password is saved for it.
                    t.login = login;
                }
                app.push_tabs();
            }
            Event::UserEvent(UserEvent::FillLogin(reply)) => app.fill_login(reply),
            Event::UserEvent(UserEvent::FillWith { tab, origin, username, password, reply }) => app.fill_with(tab, &origin, &username, &password, reply),
            Event::UserEvent(UserEvent::Hotkey(pressed)) => app.hotkey(pressed),
            Event::UserEvent(UserEvent::PushReleased) => {
                app.holding = false;
                app.sync_stream();
            }
            Event::UserEvent(UserEvent::Menu(id)) if id == "auto-check-update" => {
                if app.config().auto_update {
                    app.check_updates(false);
                }
            }
            Event::UserEvent(UserEvent::Menu(id)) => app.menu(target, &id),
            Event::UserEvent(UserEvent::UpdateChecked { result, manual }) => app.update_checked(result, manual),
            Event::UserEvent(UserEvent::Cookies(cookies, text)) => {
                let view = &app.active().view;
                let set = cookies.iter().filter(|c| view.set_cookie(c).is_ok()).count();
                let text = format!("{}{}{} sign-ins.", text, if text.is_empty() { "Imported " } else { ", " }, fmt_count(set));
                app.settings_ui(json!({"import": {"ok": !text.contains("Couldn't"), "text": text}}));
                app.push_favorites();
                app.push_logins();
            }
            Event::UserEvent(UserEvent::ChromeIpc(body)) => app.chrome_ipc(target, &body),
            Event::UserEvent(UserEvent::SettingsIpc(body)) => app.settings_ipc(&body),
            Event::UserEvent(UserEvent::HudIpc(body)) => app.hud_ipc(&body),
            Event::UserEvent(UserEvent::Command(text)) => request(&app.shared, &text, "text", &app.commands),
            _ => {}
        }
    });
}
