//! Voice Browser: a web browser you drive with your voice.
//!
//! Threads: the UI thread owns the window and both webviews (top bar and page); the audio worker
//! cuts the microphone into utterances; the voice thread transcribes them; the agent thread turns
//! each request into page actions, reaching the page through the UI thread.

mod agent;
mod audio;
mod chrome;
mod openrouter;
mod updater;
mod vault;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};

use agent::{Agent, Browser, Outcome};
use audio::AudioEvent;
use openrouter::Client;

const BAR_HEIGHT: u32 = 72;
/// The bar grows to this while settings are open.
const BAR_HEIGHT_SETTINGS: u32 = 300;
const HOME: &str = "https://www.google.com";

enum UserEvent {
    Bar(Value),
    BarIpc(String),
    Eval { js: String, reply: Sender<String> },
    Navigate(String),
    PageLoad { url: String, finished: bool },
    Quit,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct Config {
    #[serde(default)]
    key: String,
    #[serde(default)]
    model: String,
    /// Notes for the assistant about the user's sites, e.g. what "next" means on their form.
    #[serde(default)]
    instructions: String,
}

impl Config {
    fn path() -> PathBuf {
        dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("voice-browser").join("config.json")
    }

    fn load() -> Self {
        let mut c: Config = std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        if let Ok(k) = std::env::var("OPENROUTER_API_KEY") {
            c.key = k;
        }
        if c.model.is_empty() {
            c.model = openrouter::DEFAULT_MODEL.into();
        }
        c
    }

    fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, serde_json::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

/// State shared by the threads.
struct Shared {
    config: Mutex<Config>,
    listening: AtomicBool,
    /// Set while the app speaks, so the microphone doesn't hear it.
    muted: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    loading: AtomicBool,
    proxy: EventLoopProxy<UserEvent>,
}

impl Shared {
    fn bar(&self, v: Value) {
        let _ = self.proxy.send_event(UserEvent::Bar(v));
    }
}

/// The agent's view of the window: every call hops to the UI thread.
struct PageHandle(Arc<Shared>);

impl Browser for PageHandle {
    fn eval(&self, expr: &str) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        self.0.proxy.send_event(UserEvent::Eval { js: agent::wrap(expr), reply: tx }).map_err(|_| "window closed")?;
        let raw = rx.recv_timeout(Duration::from_secs(8)).map_err(|_| "the page didn't answer")?;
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
        self.0.bar(json!({"status": text, "kind": kind}));
    }

    fn speak(&self, text: &str) {
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        eprintln!("[speak] at {}: {text}", epoch.as_millis());
        #[cfg(target_os = "macos")]
        {
            self.0.muted.store(true, Ordering::Relaxed);
            let _ = std::process::Command::new("say").arg(text).status();
            std::thread::sleep(Duration::from_millis(200));
            self.0.muted.store(false, Ordering::Relaxed);
        }
        // Without `say`, the simulation still waits about as long as speaking would take.
        #[cfg(not(target_os = "macos"))]
        if std::env::var_os("VOICE_BROWSER_SIMULATING").is_some() {
            std::thread::sleep(Duration::from_millis(text.split_whitespace().count() as u64 * 330));
        }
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

fn voice_thread(shared: Arc<Shared>, audio_rx: Receiver<AudioEvent>, commands: Sender<String>) {
    for ev in audio_rx {
        match ev {
            AudioEvent::Level(l) => shared.bar(json!({"level": l})),
            AudioEvent::Speaking(on) => {
                let mic = if !shared.listening.load(Ordering::Relaxed) { "off" } else if on { "speaking" } else { "live" };
                shared.bar(json!({"mic": mic}));
            }
            AudioEvent::Utterance(samples) => {
                let key = shared.config.lock().unwrap().key.clone();
                if key.is_empty() {
                    shared.bar(json!({"needsKey": true, "status": "Add your OpenRouter key to start.", "kind": "error"}));
                    continue;
                }
                let t0 = Instant::now();
                let text = match Client::new(key).transcribe(&audio::wav(&samples)) {
                    Ok(t) => t,
                    Err(e) => {
                        shared.bar(json!({"status": e, "kind": "error"}));
                        continue;
                    }
                };
                eprintln!("[voice] {:.1}s of audio -> \"{text}\" in {:.2}s", samples.len() as f32 / audio::RATE as f32, t0.elapsed().as_secs_f32());
                if text.is_empty() {
                    continue;
                }
                let listening = shared.listening.load(Ordering::Relaxed);
                match local_command(&text) {
                    Some(Local::Resume) => {
                        shared.listening.store(true, Ordering::Relaxed);
                        shared.bar(json!({"mic": "live", "heard": text, "status": "Listening again.", "kind": ""}));
                    }
                    _ if !listening => {}
                    Some(Local::Pause) => {
                        shared.listening.store(false, Ordering::Relaxed);
                        shared.cancel.store(true, Ordering::Relaxed);
                        shared.bar(json!({"mic": "off", "heard": text, "status": "Paused. Say “start listening” to resume.", "kind": ""}));
                    }
                    Some(Local::Cancel) => {
                        shared.cancel.store(true, Ordering::Relaxed);
                        shared.bar(json!({"heard": text, "status": "Cancelled.", "kind": ""}));
                    }
                    None => {
                        shared.bar(json!({"heard": text}));
                        let _ = commands.send(text);
                    }
                }
            }
        }
    }
}

fn agent_thread(shared: Arc<Shared>, commands: Receiver<String>, idle: Sender<()>) {
    let page = PageHandle(shared.clone());
    let mut agent: Option<Agent> = None;
    for command in commands {
        let config = shared.config.lock().unwrap().clone();
        let agent = match &mut agent {
            Some(a) if a.model == config.model => {
                a.client = Client::new(config.key.clone());
                a
            }
            slot => slot.insert(Agent::new(Client::new(config.key.clone()), config.model.clone())),
        };
        agent.instructions = config.instructions.clone();
        shared.cancel.store(false, Ordering::Relaxed);
        match agent.run(&command, &page, &shared.cancel) {
            Outcome::Done(s) => page.status(&s, ""),
            Outcome::Said(_) | Outcome::Asked(_) => {}
            Outcome::Ignored => page.status("", ""),
            Outcome::Cancelled => page.status("Cancelled.", ""),
            Outcome::Failed(e) => page.status(&e, "error"),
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

fn layout(window: &tao::window::Window, bar: &WebView, page: &WebView, bar_height: u32) {
    let s = window.inner_size().to_logical::<u32>(window.scale_factor());
    let _ = bar.set_bounds(bounds(s.width, s.height, bar_height, true));
    let _ = page.set_bounds(bounds(s.width, s.height, bar_height, false));
}

fn bounds(width: u32, height: u32, bar_height: u32, bar: bool) -> Rect {
    if bar {
        Rect { position: LogicalPosition::new(0, 0).into(), size: LogicalSize::new(width, bar_height).into() }
    } else {
        Rect {
            position: LogicalPosition::new(0, bar_height).into(),
            size: LogicalSize::new(width, height.saturating_sub(bar_height)).into(),
        }
    }
}

fn main() -> wry::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--chrome-report") {
        chrome::report(args.iter().any(|a| a == "--with-secrets"));
        return Ok(());
    }
    let mut home = HOME.to_owned();
    let mut simulated: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--url" => home = agent::normalize_url(&it.next().expect("--url needs a URL")),
            "--simulate" => simulated.extend(it.by_ref()),
            "--check-update" => updater::cli(false),
            "--self-update" => updater::cli(true),
            other => home = agent::normalize_url(other),
        }
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("Voice Browser")
        .with_inner_size(tao::dpi::LogicalSize::new(1280.0, 840.0))
        .build(&event_loop)
        .expect("window");

    // Without an Edit menu, Cmd+V doesn't paste (the API key field needs it) and Cmd+Q doesn't quit.
    #[cfg(target_os = "macos")]
    let _menu = {
        use muda::{Menu, PredefinedMenuItem as P, Submenu};
        let menu = Menu::new();
        let app = Submenu::with_items("Voice Browser", true, &[&P::about(None, None), &P::separator(), &P::hide(None), &P::quit(None)]).unwrap();
        let edit = Submenu::with_items(
            "Edit",
            true,
            &[&P::undo(None), &P::redo(None), &P::separator(), &P::cut(None), &P::copy(None), &P::paste(None), &P::select_all(None)],
        )
        .unwrap();
        menu.append_items(&[&app, &edit]).unwrap();
        menu.init_for_nsapp();
        menu
    };

    let shared = Arc::new(Shared {
        config: Mutex::new(Config::load()),
        listening: AtomicBool::new(true),
        muted: Arc::new(AtomicBool::new(false)),
        cancel: Arc::new(AtomicBool::new(false)),
        loading: AtomicBool::new(true),
        proxy: proxy.clone(),
    });

    #[cfg(target_os = "linux")]
    let fixed = {
        use gtk::prelude::*;
        use tao::platform::unix::WindowExtUnix;
        let fixed = gtk::Fixed::new();
        window.default_vbox().unwrap().pack_start(&fixed, true, true, 0);
        fixed.show_all();
        fixed
    };
    let build = |builder: WebViewBuilder| -> wry::Result<WebView> {
        #[cfg(target_os = "linux")]
        {
            use wry::WebViewBuilderExtUnix;
            builder.build_gtk(&fixed)
        }
        #[cfg(not(target_os = "linux"))]
        builder.build_as_child(&window)
    };

    let size = window.inner_size().to_logical::<u32>(window.scale_factor());
    let p = proxy.clone();
    let bar = build(
        WebViewBuilder::new()
            .with_bounds(bounds(size.width, size.height, BAR_HEIGHT, true))
            .with_html(include_str!("bar.html"))
            .with_ipc_handler(move |req| drop(p.send_event(UserEvent::BarIpc(req.into_body())))),
    )?;
    let (p1, p2) = (proxy.clone(), proxy.clone());
    let page = build(
        WebViewBuilder::new()
            .with_bounds(bounds(size.width, size.height, BAR_HEIGHT, false))
            .with_url(&home)
            .with_devtools(cfg!(debug_assertions))
            .with_on_page_load_handler(move |ev, url| {
                drop(p1.send_event(UserEvent::PageLoad { url, finished: matches!(ev, PageLoadEvent::Finished) }))
            })
            // Links that open a new window open here instead: one tab is easier to drive by voice.
            .with_new_window_req_handler(move |url, _| {
                drop(p2.send_event(UserEvent::Navigate(url)));
                NewWindowResponse::Deny
            }),
    )?;

    let (audio_tx, audio_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (idle_tx, idle_rx) = mpsc::channel();
    let mut mic_error = None;
    let _stream = if simulated.is_empty() {
        audio::start(audio_tx.clone(), shared.muted.clone()).map_err(|e| mic_error = Some(e)).ok()
    } else {
        // SAFETY: set before any other thread starts.
        unsafe { std::env::set_var("VOICE_BROWSER_SIMULATING", "1") };
        simulate(simulated, audio_tx.clone(), idle_rx, proxy.clone());
        None
    };
    {
        let s = shared.clone();
        std::thread::spawn(move || voice_thread(s, audio_rx, cmd_tx));
        let s = shared.clone();
        std::thread::spawn(move || agent_thread(s, cmd_rx, idle_tx));
    }

    let mut bar_height = BAR_HEIGHT;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let _ = &audio_tx;
        match event {
            Event::NewEvents(tao::event::StartCause::Init) => updater::confirm_current_start(),
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } | Event::UserEvent(UserEvent::Quit) => {
                *control_flow = ControlFlow::Exit
            }
            Event::WindowEvent { event: WindowEvent::Resized(_), .. } => layout(&window, &bar, &page, bar_height),
            Event::UserEvent(UserEvent::Bar(v)) => {
                let _ = bar.evaluate_script(&format!("window.ui && ui.update({v})"));
            }
            Event::UserEvent(UserEvent::Eval { js, reply }) => {
                if page.evaluate_script_with_callback(&js, move |r| drop(reply.send(r))).is_err() {
                    // The reply sender was moved into the callback; the agent times out on its own.
                }
            }
            Event::UserEvent(UserEvent::Navigate(url)) => {
                shared.loading.store(true, Ordering::Relaxed);
                let _ = page.load_url(&url);
                shared.bar(json!({"url": url}));
            }
            Event::UserEvent(UserEvent::PageLoad { url, finished }) => {
                shared.loading.store(!finished, Ordering::Relaxed);
                shared.bar(json!({"url": url}));
            }
            Event::UserEvent(UserEvent::BarIpc(body)) => {
                let msg: Value = serde_json::from_str(&body).unwrap_or_default();
                match msg["type"].as_str().unwrap_or("") {
                    "ready" => {
                        let c = shared.config.lock().unwrap().clone();
                        let mic = if mic_error.is_some() { "error" } else { "live" };
                        let mut state = json!({"mic": mic, "model": c.model, "instructions": c.instructions, "url": page.url().unwrap_or_default()});
                        if let Some(e) = &mic_error {
                            state["status"] = json!(format!("Microphone unavailable: {e}"));
                            state["kind"] = json!("error");
                        }
                        if c.key.is_empty() {
                            state["needsKey"] = json!(true);
                        }
                        shared.bar(state);
                    }
                    "settings" => {
                        bar_height = if msg["open"].as_bool() == Some(true) { BAR_HEIGHT_SETTINGS } else { BAR_HEIGHT };
                        layout(&window, &bar, &page, bar_height);
                    }
                    "navigate" => {
                        let url = agent::normalize_url(msg["url"].as_str().unwrap_or(""));
                        let _ = page.load_url(&url);
                        let _ = page.focus();
                    }
                    "back" => drop(page.evaluate_script("history.back()")),
                    "forward" => drop(page.evaluate_script("history.forward()")),
                    "reload" => drop(page.evaluate_script("location.reload()")),
                    "toggleMic" => {
                        let on = !shared.listening.load(Ordering::Relaxed);
                        shared.listening.store(on, Ordering::Relaxed);
                        if !on {
                            shared.cancel.store(true, Ordering::Relaxed);
                        }
                        shared.bar(json!({"mic": if on { "live" } else { "off" }}));
                    }
                    "setup" => {
                        let mut c = shared.config.lock().unwrap();
                        if let Some(k) = msg["key"].as_str().filter(|k| !k.is_empty()) {
                            c.key = k.to_owned();
                        }
                        if let Some(m) = msg["model"].as_str().filter(|m| !m.is_empty()) {
                            c.model = m.to_owned();
                        }
                        if let Some(n) = msg["instructions"].as_str() {
                            c.instructions = n.trim().to_owned();
                        }
                        let saved = c.save();
                        let status = match saved {
                            Ok(()) if c.key.is_empty() => json!({"status": "Add your OpenRouter key to start.", "kind": "error", "needsKey": true}),
                            Ok(()) => json!({"status": "Saved. Just talk.", "kind": "", "model": c.model}),
                            Err(e) => json!({"status": format!("Couldn't save settings: {e}"), "kind": "error"}),
                        };
                        drop(c);
                        shared.bar(status);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    });
}
