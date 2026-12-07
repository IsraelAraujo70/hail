//! Every page's WKWebView, kept on the UI thread (webviews aren't `Send`) in a thread-local
//! registry keyed by tab id. The Rune view never holds one: it asks this module to place, show,
//! focus or script them, and their events come back through `AppHandle::update`.
//!
//! The webviews are subviews of the Rune window's content view, so they draw above everything
//! Rune paints; the view leaves a hole for the page (`Ui::page`) and the active tab fills it.
//!
//! Each page runs in its tab's persona: on that persona's WebKit data store (`Persona::store`), so
//! its cookies and site data are that persona's alone.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::mpsc::Sender;

#[cfg(target_os = "macos")]
use rune::raw_window_handle::RawWindowHandle;
use rune::raw_window_handle::{HandleError, HasWindowHandle, WindowHandle};
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};

use crate::{Shared, agent};

/// A tab's page.
struct Page {
    id: u64,
    view: WebView,
}

#[derive(Default)]
struct Web {
    window: Option<rune::WindowHandle>,
    views: Vec<Page>,
    /// The page of each download in flight. WebKit tells only that page when a download ends, so a
    /// tab closed mid-download leaves its page hidden in `leaving` until then.
    downloads: Vec<u64>,
    leaving: Vec<Page>,
    active: u64,
    /// The page's frame in the window, and its corner radius (12 between floating panels).
    rect: [f32; 4],
    radius: f64,
    /// The microphone stream lives here too: cpal streams must stay on the thread that made them.
    stream: Option<cpal::Stream>,
    /// Each page's camera and microphone prompt and capture observer (media.rs), and its dialogs
    /// and login question (dialogs.rs). Media's go first: they sit in front of the dialogs'.
    #[cfg(target_os = "macos")]
    media: Vec<(u64, crate::media::Hooks, crate::dialogs::Hooks)>,
}

/// The registry is never dropped. A quit ends the process without running destructors (Rune's
/// fast exit), but a panic Rune re-raises out of `main` ends it through libc `exit`, which runs
/// this thread's thread-local destructors, newest first: wry's own registry goes before this one,
/// and dropping a page after it aborts the process (issue #27). The OS takes the pages back.
type Registry = std::mem::ManuallyDrop<RefCell<Web>>;
const _: () = assert!(!std::mem::needs_drop::<Registry>(), "the page registry must never run a destructor at exit");

thread_local! {
    static WEB: Registry = std::mem::ManuallyDrop::new(RefCell::new(Web::default()));
    // Per-persona WebKitGTK contexts on Linux: kept alive for as long as the process runs (wry
    // warns dropping a WebContext breaks its views' custom protocols) and Never-dropped for the
    // same exit-order reason as WEB above.
    #[cfg(target_os = "linux")]
    static CONTEXTS: std::mem::ManuallyDrop<RefCell<std::collections::HashMap<String, wry::WebContext>>> =
        std::mem::ManuallyDrop::new(RefCell::new(std::collections::HashMap::new()));
}

#[cfg(target_os = "linux")]
fn persona_data_dir(persona_id: &str) -> std::path::PathBuf {
    crate::config::dir().join("webkit").join(persona_id)
}

/// Initializes GTK on the UI thread on Linux before any WebKitGTK view is created.
#[cfg(target_os = "linux")]
pub fn init() -> Result<(), String> {
    gtk::init().map_err(|e| e.to_string())
}

/// Pumps pending GTK/WebKitGTK events on Linux so pages paint, load and answer JS while Rune owns
/// the outer event loop. Returns true while GTK is active and needs periodic polling.
#[cfg(target_os = "linux")]
pub fn pump() -> bool {
    if !gtk::is_initialized() {
        return false;
    }
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
    true
}

struct Raw<'a>(WindowHandle<'a>);

impl HasWindowHandle for Raw<'_> {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        Ok(self.0)
    }
}

fn bounds([x, y, w, h]: [f32; 4]) -> Rect {
    Rect { position: LogicalPosition::new(x as f64, y as f64).into(), size: LogicalSize::new(w.max(1.0) as f64, h.max(1.0) as f64).into() }
}

pub fn attach(window: &rune::WindowHandle) {
    WEB.with(|w| w.borrow_mut().window = Some(window.clone()));
}

pub fn keep_stream(stream: Option<cpal::Stream>) {
    WEB.with(|w| w.borrow_mut().stream = stream);
}

/// Starts or pauses the microphone capture, so macOS's mic indicator is off while idle.
pub fn run_stream(on: bool) {
    use cpal::traits::StreamTrait;
    WEB.with(|w| {
        if let Some(s) = &w.borrow().stream {
            let _ = if on { s.play() } else { s.pause() };
        }
    });
}

/// Opens tab `id`'s page in `persona`. Its events (loads, titles, start-page chips, new-window
/// links) come back to the UI through `shared.app`.
pub fn create(id: u64, url: &str, persona: &crate::persona::Persona, shared: &Arc<Shared>) -> Result<(), String> {
    let app = shared.app.get().cloned().ok_or("the app isn't running")?;
    let (a1, a2, a3, a_watch, a_ipc) = (app.clone(), app.clone(), app.clone(), app.clone(), app.clone());
    let (a_dl, a_dl_end, a_do) = (app.clone(), app.clone(), app.clone());
    let (s1, s2) = (shared.clone(), shared.clone());
    let (p_start, p_open) = (persona.id.clone(), persona.id.clone());
    let ipc_token = crate::save_login::new_ipc_token();
    let capture_js = LOGIN_CAPTURE.replace("__VB_IPC_TOKEN__", &ipc_token);
    let (window, rect, radius) = WEB.with(|w| {
        let w = w.borrow();
        (w.window.clone(), w.rect, w.radius)
    });
    let window = window.ok_or("the window isn't open yet")?;
    let build = |mut builder: WebViewBuilder<'_>, register_vb: bool| -> Result<WebView, String> {
        if !passkeys_allowed() {
            builder = builder.with_initialization_script_for_main_only(NO_PASSKEYS, false);
        }
        builder = builder
            .with_initialization_script_for_main_only(capture_js, true)
            .with_ipc_handler(move |req| {
                let Some(ev) = crate::save_login::parse_ipc(req.body(), &ipc_token) else { return };
                match ev {
                    crate::save_login::CaptureEvent::Submit { username, password, is_password_change } => {
                        let origin = crate::vault::origin_of(&req.uri().to_string())
                            .or_else(|| current_url(id).and_then(|u| crate::vault::origin_of(&u)));
                        if let Some(origin) = origin {
                            a_ipc.update(move |ui, tx| ui.login_submitted(id, origin, username, password, is_password_change, tx));
                        }
                    }
                    crate::save_login::CaptureEvent::Abandoned => {
                        a_ipc.update(move |ui, _| ui.login_abandoned(id));
                    }
                }
            });
        if register_vb {
            builder = builder.with_custom_protocol("vb".into(), move |_, req| crate::vb_page(&s1, &p_start, &req.uri().to_string()));
        }
        #[cfg(target_os = "macos")]
        let defer_file_load = file_url_path(url).is_some();
        #[cfg(not(target_os = "macos"))]
        let defer_file_load = false;
        let mut builder = builder.with_bounds(bounds(rect));
        if !defer_file_load {
            builder = builder.with_url(url);
        }
        let builder = builder
            .with_user_agent(crate::USER_AGENT)
            .with_back_forward_navigation_gestures(true)
            .with_devtools(true)
            .with_visible(false)
            // media.rs answers camera and microphone requests in front of wry's delegate; should that
            // ever be skipped, wry refuses them instead of granting (its default with no handler).
            .with_permission_handler(|_| wry::PermissionResponse::Deny)
            .with_on_page_load_handler(move |ev, url| {
                let finished = matches!(ev, PageLoadEvent::Finished);
                a1.update(move |ui, tx| ui.page_load(id, url, finished, tx));
            })
            // WebKit saves downloads to ~/Downloads under a free name; the list keeps where each went.
            .with_download_started_handler(move |url, path| {
                let path = path.display().to_string();
                a_dl.update(move |ui, tx| {
                    WEB.with(|w| w.borrow_mut().downloads.push(id));
                    ui.download_started(url, path, tx)
                });
                true
            })
            .with_download_completed_handler(move |url, _, ok| {
                a_dl_end.update(move |ui, tx| {
                    ui.download_finished(url, ok, tx);
                    download_ended(id);
                })
            })
            .with_document_title_changed_handler(move |title| a2.update(move |ui, _| ui.page_title(id, title)))
            // Start-page chips are links to vb://command/?q=…: run them instead of navigating. Only the
            // start page may: any other page could otherwise talk to the assistant as the user.
            .with_navigation_handler(move |url| match crate::command_link(&url) {
                // History and Downloads ask for their buttons with vb://do/ links; no other page may.
                None if url.starts_with("vb://do/") => {
                    let internal = current_url(id).is_some_and(|u| u.starts_with(crate::HISTORY) || u.starts_with(crate::DOWNLOADS));
                    if let (true, Some(action)) = (internal, crate::page_action(&url)) {
                        a_do.update(move |ui, tx| ui.page_action(id, action, tx));
                    }
                    false
                }
                Some(text) => {
                    // The assistant clicking a chip (it reads the start page too) would ask itself again.
                    let from_start = current_url(id).is_some_and(|u| u.starts_with(crate::START));
                    if from_start && !s2.working.load(std::sync::atomic::Ordering::Relaxed) {
                        crate::request(&s2, &text, false);
                    }
                    false
                }
                None => {
                    // wry reports a load only once the server answers: look for it now, so the load
                    // line shows from the click, as in Safari. Nothing shows yet, so no redraw: the
                    // poll it asks for does the rest.
                    a_watch.update_if(move |ui, tx| {
                        ui.watch_load(id, tx);
                        false
                    });
                    true
                }
            })
            // Links that ask for a new window open in a new tab (web pages only, plus local files
            // when opened from another local file), in the opener's persona.
            .with_new_window_req_handler(move |url, _| {
                let allowed = agent::web_url(&url).or_else(|| {
                    let opener_is_file = current_url(id).is_some_and(|u| file_url_path(&u).is_some());
                    (opener_is_file && file_url_path(&url).is_some()).then(|| url.clone())
                });
                if let Some(url) = allowed {
                    let persona = p_open.clone();
                    a3.update(move |ui, tx| {
                        ui.open_tab_in(Some(url), &persona, false, tx);
                    });
                }
                NewWindowResponse::Deny
            });
        window.with_raw_handle(|h| builder.build_as_child(&Raw(h)))?.map_err(|e| e.to_string())
    };
    #[cfg(target_os = "linux")]
    let view = CONTEXTS.with(|ctxs| {
        let mut ctxs = ctxs.borrow_mut();
        let ctx = ctxs.entry(persona.id.clone()).or_insert_with(|| {
            let dir = persona_data_dir(&persona.id);
            let _ = std::fs::create_dir_all(&dir);
            wry::WebContext::new(Some(dir))
        });
        let register_vb = !ctx.is_custom_protocol_registered("vb");
        build(WebViewBuilder::new_with_web_context(ctx), register_vb)
    })?;
    #[cfg(not(target_os = "linux"))]
    let view = {
        let mut builder = WebViewBuilder::new();
        #[cfg(target_os = "macos")]
        if let Some(store) = persona.store() {
            use wry::WebViewBuilderExtDarwin;
            builder = builder.with_data_store_identifier(store);
        }
        build(builder, true)?
    };
    round_corners(&view, radius);
    paint_while_covered(&view);
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;
        let a4 = app.clone();
        let dialogs = crate::dialogs::attach(&view.webview(), crate::dialogs::show).ok_or("couldn't set up page dialogs")?;
        let on_capture = move |c: crate::media::Capture| app.update(move |ui, tx| ui.page_capture(id, c, tx));
        let hooks = crate::media::attach(&view.webview(), crate::media::prompt, on_capture, move || a4.update(|ui, _| ui.settings.sites = crate::media::sites()));
        // Without its hooks a page would get every device silently (wry's default), so no page.
        let hooks = hooks.ok_or("couldn't set up camera and microphone permissions")?;
        WEB.with(|w| w.borrow_mut().media.push((id, hooks, dialogs)));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;
    WEB.with(|w| w.borrow_mut().views.push(Page { id, view }));
    #[cfg(target_os = "macos")]
    if file_url_path(url).is_some() {
        load(id, url);
    }
    Ok(())
}

/// Empties a persona's WebKit store of every cookie and bit of site data (`webkit_store`): what
/// deleting a persona does first, once its pages are gone. `done` gets whether WebKit did.
pub fn clear_store(persona: &crate::persona::Persona, done: impl FnOnce(bool) + 'static) {
    #[cfg(target_os = "macos")]
    crate::webkit_store::clear(persona.store(), done);
    #[cfg(target_os = "linux")]
    {
        CONTEXTS.with(|ctxs| {
            ctxs.borrow_mut().remove(&persona.id);
        });
        let dir = persona_data_dir(&persona.id);
        let ok = !dir.exists() || std::fs::remove_dir_all(&dir).is_ok();
        done(ok);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = persona;
        done(false);
    }
}

/// Deletes a persona's own data store, emptied first (`clear_store`). WebKit refuses while an
/// object of one of its pages is still alive; `done` gets whether it took it.
pub fn delete_store(store: [u8; 16], done: impl FnOnce(bool) + Send + 'static) {
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtDarwin;
        <WebView as WebViewExtDarwin>::remove_data_store(&store, move |r| done(r.is_ok()));
    }
    #[cfg(target_os = "linux")]
    {
        let id: String = store.iter().map(|b| format!("{b:02x}")).collect();
        CONTEXTS.with(|ctxs| {
            ctxs.borrow_mut().remove(&id);
        });
        let dir = persona_data_dir(&id);
        let ok = !dir.exists() || std::fs::remove_dir_all(&dir).is_ok();
        done(ok);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = store;
        done(false);
    }
}

/// Turns passkeys off for pages in a build that can't use them (`no_passkeys.js`).
const NO_PASSKEYS: &str = include_str!("no_passkeys.js");

/// Watches login, sign-up and password-change submissions and reports them over wry's IPC.
const LOGIN_CAPTURE: &str = include_str!("login_capture.js");

/// Whether WebKit may use passkeys and security keys on any site: only in a build signed with
/// Apple's `com.apple.developer.web-browser.public-key-credential` entitlement, which needs a
/// Developer ID (#19). Without it WebKit allows them only for the app's associated domains.
pub fn passkeys_allowed() -> bool {
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALLOWED.get_or_init(|| entitled("com.apple.developer.web-browser.public-key-credential"))
}

/// Whether this process is signed with the boolean entitlement `name`, set to true.
fn entitled(name: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CString, c_char, c_void};
        use std::ptr::{null, null_mut};
        type CFTypeRef = *const c_void;
        #[link(name = "Security", kind = "framework")]
        unsafe extern "C" {
            fn SecTaskCreateFromSelf(allocator: CFTypeRef) -> CFTypeRef;
            fn SecTaskCopyValueForEntitlement(task: CFTypeRef, entitlement: CFTypeRef, error: *mut CFTypeRef) -> CFTypeRef;
        }
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            static kCFBooleanTrue: CFTypeRef;
            fn CFStringCreateWithCString(allocator: CFTypeRef, s: *const c_char, encoding: u32) -> CFTypeRef;
            fn CFRelease(cf: CFTypeRef);
        }
        const UTF8: u32 = 0x0800_0100;
        let Ok(name) = CString::new(name) else { return false };
        // SAFETY: Core Foundation calls with valid arguments; each object created or copied here
        // is released once, and kCFBooleanTrue is a constant singleton (compared, never released).
        unsafe {
            let task = SecTaskCreateFromSelf(null());
            if task.is_null() {
                return false;
            }
            let key = CFStringCreateWithCString(null(), name.as_ptr(), UTF8);
            let value = if key.is_null() { null() } else { SecTaskCopyValueForEntitlement(task, key, null_mut()) };
            let yes = !value.is_null() && value == kCFBooleanTrue;
            for cf in [value, key, task] {
                if !cf.is_null() {
                    CFRelease(cf);
                }
            }
            yes
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = name;
        false
    }
}

pub fn remove(id: u64) {
    // Dropping the webview takes it out of the window.
    let view = WEB.with(|w| {
        let mut w = w.borrow_mut();
        #[cfg(target_os = "macos")]
        w.media.retain(|(v, ..)| *v != id);
        let i = w.views.iter().position(|p| p.id == id)?;
        let page = w.views.remove(i);
        if !w.downloads.contains(&id) {
            return Some(page);
        }
        let _ = page.view.set_visible(false);
        w.leaving.push(page);
        None
    });
    drop(view);
}

/// One of page `id`'s downloads ended; a page whose tab already closed goes with its last one.
fn download_ended(id: u64) {
    let page = WEB.with(|w| {
        let mut w = w.borrow_mut();
        let i = w.downloads.iter().position(|d| *d == id)?;
        w.downloads.remove(i);
        let i = w.leaving.iter().position(|p| p.id == id).filter(|_| !w.downloads.contains(&id))?;
        Some(w.leaving.remove(i))
    });
    drop(page);
}

/// Ends the camera and microphone capture of every page on `page` (an origin, as media.rs keys
/// sites): Settings → Websites took the permission back.
pub fn stop_capture(page: &str) {
    #[cfg(target_os = "macos")]
    WEB.with(|w| {
        let Ok(w) = w.try_borrow() else { return };
        for Page { view, .. } in &w.views {
            let origin = view.url().ok().and_then(|u| url::Url::parse(&u).ok()).map(|u| u.origin().ascii_serialization());
            if origin.as_deref() == Some(page) {
                use wry::WebViewExtMacOS;
                crate::media::stop(&view.webview());
            }
        }
    });
    #[cfg(not(target_os = "macos"))]
    let _ = page;
}

/// Shows tab `id`'s page over the hole and hides the others.
pub fn show(id: u64) {
    WEB.with(|w| {
        let mut w = w.borrow_mut();
        w.active = id;
        for p in &w.views {
            if p.id == id {
                let _ = p.view.set_bounds(bounds(w.rect));
                round_corners(&p.view, w.radius);
            }
            let _ = p.view.set_visible(p.id == id);
        }
    });
}

/// Places the active page at `rect` (snapped to whole window points to prevent subpixel jitter
/// during resize) with rounded corners when it sits between panels. Background tabs pick up the
/// current rect and radius when `show` brings them to the front.
pub fn layout(rect: [f32; 4], radius: f64) {
    let rect = [rect[0].round(), rect[1].round(), rect[2].round(), rect[3].round()];
    WEB.with(|w| {
        let mut w = w.borrow_mut();
        let rect_changed = w.rect != rect;
        let radius_changed = w.radius != radius;
        if !rect_changed && !radius_changed {
            return;
        }
        w.rect = rect;
        w.radius = radius;
        for p in &w.views {
            if w.active != 0 && p.id != w.active {
                continue;
            }
            if rect_changed {
                let _ = p.view.set_bounds(bounds(rect));
            }
            if radius_changed {
                round_corners(&p.view, radius);
            }
        }
    });
}

/// The URL tab `id` shows now (None if the registry is busy or the tab is gone).
pub fn current_url(id: u64) -> Option<String> {
    WEB.with(|w| w.try_borrow().ok()?.views.iter().find(|p| p.id == id).and_then(|p| p.view.url().ok()))
}

/// Whether tab `id`'s page is loading, and WebKit's estimate of how far along it is (0 to 1).
/// WebKit's own loading flag also drops when a load fails or is cancelled (no server, a 204, a
/// download), which wry never reports.
pub fn progress(id: u64) -> Option<(bool, f64)> {
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;
        with(id, |view| {
            let wk = view.webview();
            // SAFETY: WKWebView's `isLoading` (BOOL) and `estimatedProgress` (double) getters, on the
            // UI thread that owns the view.
            unsafe { (objc2::msg_send![&*wk, isLoading], objc2::msg_send![&*wk, estimatedProgress]) }
        })
    }
    #[cfg(target_os = "linux")]
    {
        use webkit2gtk::WebViewExt;
        use wry::WebViewExtUnix;
        with(id, |view| {
            let wk = view.webview();
            (wk.is_loading(), wk.estimated_load_progress())
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = id;
        None
    }
}

pub fn with<R>(id: u64, f: impl FnOnce(&WebView) -> R) -> Option<R> {
    WEB.with(|w| w.borrow().views.iter().find(|p| p.id == id).map(|p| f(&p.view)))
}

/// Extracts the local filesystem path from a `file://` URL.
pub(crate) fn file_url_path(url: &str) -> Option<std::path::PathBuf> {
    let parsed = url::Url::parse(url).ok()?;
    (parsed.scheme() == "file").then(|| parsed.to_file_path().ok())?
}

/// Loads `url` in `view`. On macOS, `file://` URLs go through WKWebView's
/// `loadFileURL:allowingReadAccessToURL:` so WebKit's sandboxed WebContent process gets read
/// access to the file and its sibling assets (CSS, JS, images) in the same folder.
fn load_on(view: &WebView, url: &str) {
    #[cfg(target_os = "macos")]
    if let Some(path) = file_url_path(url) {
        use objc2_foundation::{NSString, NSURL};
        use wry::WebViewExtMacOS;
        objc2::rc::autoreleasepool(|_| {
            let path_str = path.to_string_lossy();
            let is_dir = path.is_dir();
            let file_url = url::Url::parse(url)
                .ok()
                .filter(|u| u.query().is_some() || u.fragment().is_some())
                .and_then(|u| NSURL::URLWithString(&NSString::from_str(u.as_str())))
                .unwrap_or_else(|| NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path_str), is_dir));
            let access_dir = if is_dir { path.as_path() } else { path.parent().unwrap_or(path.as_path()) };
            let access_str = access_dir.to_string_lossy();
            let access_url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&access_str), true);
            let wk = view.webview();
            // SAFETY: WKWebView's `loadFileURL:allowingReadAccessToURL:` called on the main thread
            // with valid file `NSURL`s.
            let _ = unsafe { wk.loadFileURL_allowingReadAccessToURL(&file_url, &access_url) };
        });
        return;
    }
    let _ = view.load_url(url);
}

/// Loads `url` in tab `id`'s webview.
pub fn load(id: u64, url: &str) {
    with(id, |view| load_on(view, url));
}

/// Runs `js` in tab `id`'s page and sends back its result. If the page is gone the sender is
/// dropped and the caller's wait times out.
pub fn eval(id: u64, js: &str, reply: Sender<String>) {
    with(id, |view| view.evaluate_script_with_callback(js, move |r| drop(reply.send(r))));
}

/// Takes the assistant's cursor and glow off every page: the request ended or you stopped it. Only
/// pages it put its hands on have `__vbRelease` (page.js); the others run nothing.
pub fn release_all() {
    let js = "window.__vbRelease && window.__vbRelease()";
    WEB.with(|w| {
        let Ok(w) = w.try_borrow() else { return };
        for p in &w.views {
            let _ = p.view.evaluate_script(js);
        }
    });
}

/// Gives the page the keyboard (after a navigation from the address field).
pub fn focus_page(id: u64) {
    with(id, |view| view.focus());
}

/// Takes the keyboard back from the page for Rune's own fields (⌘L, a new tab), since a field
/// Rune focuses gets no keys while a webview is the window's first responder.
pub fn focus_chrome() {
    #[cfg(target_os = "macos")]
    WEB.with(|w| {
        let w = w.borrow();
        let Some(window) = &w.window else { return };
        let _ = window.with_raw_handle(|h| {
            if let RawWindowHandle::AppKit(h) = h.as_raw() {
                // SAFETY: the handle is the live content view of the Rune window, on its thread.
                let view: &objc2_app_kit::NSView = unsafe { h.ns_view.cast().as_ref() };
                if let Some(win) = view.window() {
                    win.makeFirstResponder(Some(view));
                }
            }
        });
    });
    #[cfg(target_os = "linux")]
    WEB.with(|w| {
        if let Some(window) = &w.borrow().window {
            window.focus();
        }
    });
}

/// Whether the keyboard is in the active page rather than in Rune's view (a click on the page
/// never reaches Rune, so this is how the address field learns it lost focus).
pub fn page_has_focus() -> bool {
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;
        WEB.with(|w| {
            let w = w.borrow();
            let Some(page) = w.views.iter().find(|p| p.id == w.active) else { return false };
            let wk = page.view.webview();
            let Some(win) = wk.window() else { return false };
            let Some(responder) = win.firstResponder() else { return false };
            match responder.downcast_ref::<objc2_app_kit::NSView>() {
                Some(v) => v.isDescendantOf(&wk),
                None => false,
            }
        })
    }
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::WidgetExt;
        use wry::WebViewExtUnix;
        WEB.with(|w| {
            let w = w.borrow();
            let Some(page) = w.views.iter().find(|p| p.id == w.active) else { return false };
            page.view.webview().has_focus()
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    false
}

/// Puts imported cookies into `persona`'s WebKit store (shared by that persona's tabs). Opens a
/// temporary hidden webview on that store so importing into a new persona (with no open tab yet)
/// works too, and keeps `WEB` unborrowed while `set_cookie` pumps the run loop. Returns how many
/// it took; cookies WebKit can't hold are skipped.
pub fn set_cookies(cookies: &[cookie::Cookie<'static>], persona: &crate::persona::Persona) -> usize {
    let valid: Vec<&cookie::Cookie<'static>> = cookies.iter().filter(|c| webkit_can_store(c)).collect();
    if valid.is_empty() {
        return 0;
    }
    let window = WEB.with(|w| w.borrow().window.clone());
    let Some(window) = window else { return 0 };
    write_cookies(&window, &valid, persona)
}

#[cfg(target_os = "macos")]
fn write_cookies(window: &rune::WindowHandle, cookies: &[&cookie::Cookie<'static>], persona: &crate::persona::Persona) -> usize {
    objc2::rc::autoreleasepool(|_| {
        let mut builder = WebViewBuilder::new().with_url("about:blank").with_visible(false).with_bounds(bounds([0.0, 0.0, 1.0, 1.0]));
        if let Some(store) = persona.store() {
            use wry::WebViewBuilderExtDarwin;
            builder = builder.with_data_store_identifier(store);
        }
        let Ok(Ok(view)) = window.with_raw_handle(|h| builder.build_as_child(&Raw(h))) else {
            return 0;
        };
        cookies.iter().filter(|c| set_cookie(&view, c)).count()
    })
}

#[cfg(target_os = "linux")]
fn write_cookies(window: &rune::WindowHandle, cookies: &[&cookie::Cookie<'static>], persona: &crate::persona::Persona) -> usize {
    let view = CONTEXTS.with(|ctxs| {
        let mut ctxs = ctxs.borrow_mut();
        let ctx = ctxs.entry(persona.id.clone()).or_insert_with(|| {
            let dir = persona_data_dir(&persona.id);
            let _ = std::fs::create_dir_all(&dir);
            wry::WebContext::new(Some(dir))
        });
        let builder = WebViewBuilder::new_with_web_context(ctx).with_url("about:blank").with_visible(false).with_bounds(bounds([0.0, 0.0, 1.0, 1.0]));
        window.with_raw_handle(|h| builder.build_as_child(&Raw(h)))
    });
    let Ok(Ok(view)) = view else {
        return 0;
    };
    cookies.iter().filter(|c| set_cookie(&view, c)).count()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn write_cookies(_window: &rune::WindowHandle, _cookies: &[&cookie::Cookie<'static>], _persona: &crate::persona::Persona) -> usize {
    0
}

/// When WebKit can't make an `NSHTTPCookie` of a cookie, wry panics instead of returning an error
/// (issue #27). It does so before touching the page, so a shape `webkit_can_store` doesn't know
/// yet is skipped here rather than ending the app.
fn set_cookie(view: &WebView, c: &cookie::Cookie<'static>) -> bool {
    matches!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| view.set_cookie(c))), Ok(Ok(())))
}

/// The cookies WebKit refuses (macOS 15): nameless ones, a line break in the name or value, and a
/// name and value over 4096 bytes together, Chrome's own limit. Chrome keeps the first two. Other
/// control characters have no place in a cookie either (RFC 6265); a tab does.
pub(crate) fn webkit_can_store(c: &cookie::Cookie<'_>) -> bool {
    let clean = |s: &str| !s.chars().any(|ch| ch.is_control() && ch != '\t');
    !c.name().is_empty()
        && c.name().len() + c.value().len() <= 4096
        && [c.name(), c.value(), c.path().unwrap_or(""), c.domain().unwrap_or("")].into_iter().all(clean)
}

/// A debug run in the background (`VOICE_BROWSER_BACKGROUND=1`: an agent testing while you work)
/// keeps painting its pages under other windows, so captures of its window aren't stale. Private
/// WebKit API, so debug builds only.
fn paint_while_covered(view: &WebView) {
    #[cfg(all(target_os = "macos", debug_assertions))]
    if std::env::var_os("VOICE_BROWSER_BACKGROUND").is_some() {
        use objc2::runtime::NSObjectProtocol;
        use wry::WebViewExtMacOS;
        let wk = view.webview();
        if wk.respondsToSelector(objc2::sel!(_setWindowOcclusionDetectionEnabled:)) {
            // SAFETY: WKWebView answers this selector (checked above); it takes one BOOL.
            unsafe { objc2::msg_send![&*wk, _setWindowOcclusionDetectionEnabled: false] }
        }
    }
    #[cfg(not(all(target_os = "macos", debug_assertions)))]
    let _ = view;
}

/// Rounds a webview's corners (0 for square), like the content area of a Tahoe window between its
/// floating sidebar and inspector.
fn round_corners(view: &WebView, radius: f64) {
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;
        let wk = view.webview();
        wk.setWantsLayer(true);
        if let Some(layer) = wk.layer() {
            layer.setCornerRadius(radius);
            layer.setMasksToBounds(radius > 0.0);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (view, radius);
}

#[cfg(test)]
mod tests {
    use super::webkit_can_store;

    fn cookie(name: &str, value: &str) -> cookie::Cookie<'static> {
        cookie::Cookie::build((name.to_owned(), value.to_owned())).domain("..example.com").path("/").build()
    }

    // What a macOS 15 runner's WebKit refused (wry panicked on each, issue #27's CI probe), and
    // control characters anywhere.
    #[test]
    fn cookies_webkit_refuses_are_skipped() {
        assert!(!webkit_can_store(&cookie("", "1")), "nameless");
        assert!(!webkit_can_store(&cookie("a", "line\nbreak")), "a line break in the value");
        assert!(!webkit_can_store(&cookie("a", "carriage\rreturn")));
        assert!(!webkit_can_store(&cookie("a\n", "1")));
        let path = cookie::Cookie::build(("a", "1")).path("/a\nb").build();
        assert!(!webkit_can_store(&path), "a control character in the path");
        assert!(!webkit_can_store(&cookie("a", &"x".repeat(8000))), "a long value");
        assert!(!webkit_can_store(&cookie("a", &"x".repeat(4096))), "over Chrome's 4096 bytes");
    }

    // Shapes the same WebKit stored, which must still go through.
    #[test]
    fn ordinary_cookies_still_go_through() {
        for (name, value) in [("sid", "tok"), ("a", ""), ("a b", "1"), ("a=b", "1"), ("a", "a;b"), ("a", "\"q\""), ("a", "çãõ✓"), ("a", "tab\there"), ("a", &"x".repeat(4095))] {
            assert!(webkit_can_store(&cookie(name, value)), "{name:?}={value:?}");
        }
    }

    #[test]
    fn a_build_without_the_browser_entitlement_turns_passkeys_off() {
        // The test binary is signed ad hoc, like Hail's own self-signed build, with no entitlements.
        assert!(!super::passkeys_allowed());
        assert!(!super::entitled("com.apple.security.app-sandbox"));
    }

    #[test]
    fn file_url_path_decodes_local_files_and_rejects_other_schemes() {
        assert_eq!(super::file_url_path("file:///tmp/hello.html"), Some(std::path::PathBuf::from("/tmp/hello.html")));
        assert_eq!(
            super::file_url_path("file:///tmp/my%20form.html?a=1#section"),
            Some(std::path::PathBuf::from("/tmp/my form.html"))
        );
        for other in ["https://example.com/a.html", "http://localhost/a.html", "vb://start/", "not a url"] {
            assert_eq!(super::file_url_path(other), None, "{other}");
        }
    }
}
