//! Every page's WKWebView, kept on the UI thread (webviews aren't `Send`) in a thread-local
//! registry keyed by tab id. The Rune view never holds one: it asks this module to place, show,
//! focus or script them, and their events come back through `AppHandle::update`.
//!
//! The webviews are subviews of the Rune window's content view, so they draw above everything
//! Rune paints; the view leaves a hole for the page (`Ui::page`) and the active tab fills it.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use rune::raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, WindowHandle};
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};

use crate::{Shared, agent};

#[derive(Default)]
struct Web {
    window: Option<rune::WindowHandle>,
    views: Vec<(u64, WebView)>,
    active: u64,
    /// The page's frame in the window, and its corner radius (12 between floating panels).
    rect: [f32; 4],
    radius: f64,
    /// The microphone stream lives here too: cpal streams must stay on the thread that made them.
    stream: Option<cpal::Stream>,
    /// Each page's camera and microphone prompt and capture observer (media.rs).
    #[cfg(target_os = "macos")]
    media: Vec<(u64, crate::media::Hooks)>,
}

/// The registry is never dropped. A quit ends the process without running destructors (Rune's
/// fast exit), but a panic Rune re-raises out of `main` ends it through libc `exit`, which runs
/// this thread's thread-local destructors, newest first: wry's own registry goes before this one,
/// and dropping a page after it aborts the process (issue #27). The OS takes the pages back.
type Registry = std::mem::ManuallyDrop<RefCell<Web>>;
const _: () = assert!(!std::mem::needs_drop::<Registry>(), "the page registry must never run a destructor at exit");

thread_local! {
    static WEB: Registry = std::mem::ManuallyDrop::new(RefCell::new(Web::default()));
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

/// Opens tab `id`'s page. Its events (loads, titles, start-page chips, new-window links) come
/// back to the UI through `shared.app`.
pub fn create(id: u64, url: &str, shared: &Arc<Shared>) -> Result<(), String> {
    let app = shared.app.get().cloned().ok_or("the app isn't running")?;
    let (a1, a2, a3) = (app.clone(), app.clone(), app.clone());
    let (s1, s2) = (shared.clone(), shared.clone());
    let (window, rect, radius) = WEB.with(|w| {
        let w = w.borrow();
        (w.window.clone(), w.rect, w.radius)
    });
    let window = window.ok_or("the window isn't open yet")?;
    let builder = WebViewBuilder::new()
        .with_bounds(bounds(rect))
        .with_url(url)
        .with_user_agent(crate::USER_AGENT)
        .with_back_forward_navigation_gestures(true)
        .with_devtools(true)
        .with_visible(false)
        // media.rs answers camera and microphone requests in front of wry's delegate; should that
        // ever be skipped, wry refuses them instead of granting (its default with no handler).
        .with_permission_handler(|_| wry::PermissionResponse::Deny)
        .with_custom_protocol("vb".into(), move |_, _req| crate::start_page(&s1))
        .with_on_page_load_handler(move |ev, url| {
            let finished = matches!(ev, PageLoadEvent::Finished);
            a1.update(move |ui, _| ui.page_load(id, url, finished));
        })
        .with_document_title_changed_handler(move |title| a2.update(move |ui, _| ui.page_title(id, title)))
        // Start-page chips are links to vb://command/?q=…: run them instead of navigating. Only the
        // start page may: any other page could otherwise talk to the assistant as the user.
        .with_navigation_handler(move |url| match crate::command_link(&url) {
            Some(text) => {
                // The assistant clicking a chip (it reads the start page too) would ask itself again.
                let from_start = current_url(id).is_some_and(|u| u.starts_with(crate::START));
                if from_start && !s2.working.load(std::sync::atomic::Ordering::Relaxed) {
                    crate::request(&s2, &text, false);
                }
                false
            }
            None => true,
        })
        // Links that ask for a new window open in a new tab (web pages only).
        .with_new_window_req_handler(move |url, _| {
            if let Some(url) = agent::web_url(&url) {
                a3.update(move |ui, tx| ui.open_tab(Some(url), false, tx));
            }
            NewWindowResponse::Deny
        });
    let view = window.with_raw_handle(|h| builder.build_as_child(&Raw(h)))?.map_err(|e| e.to_string())?;
    round_corners(&view, radius);
    paint_while_covered(&view);
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;
        let a4 = app.clone();
        let on_capture = move |c: crate::media::Capture| app.update(move |ui, tx| ui.page_capture(id, c, tx));
        let hooks = crate::media::attach(&view.webview(), crate::media::prompt, on_capture, move || a4.update(|ui, _| ui.settings.sites = crate::media::sites()));
        // Without its hooks a page would get every device silently (wry's default), so no page.
        let hooks = hooks.ok_or("couldn't set up camera and microphone permissions")?;
        WEB.with(|w| w.borrow_mut().media.push((id, hooks)));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;
    WEB.with(|w| w.borrow_mut().views.push((id, view)));
    Ok(())
}

pub fn remove(id: u64) {
    // Dropping the webview takes it out of the window.
    let view = WEB.with(|w| {
        let mut w = w.borrow_mut();
        #[cfg(target_os = "macos")]
        w.media.retain(|(v, _)| *v != id);
        let i = w.views.iter().position(|(v, _)| *v == id)?;
        Some(w.views.remove(i))
    });
    drop(view);
}

/// Ends the camera and microphone capture of every page on `page` (an origin, as media.rs keys
/// sites): Settings → Websites took the permission back.
pub fn stop_capture(page: &str) {
    #[cfg(target_os = "macos")]
    WEB.with(|w| {
        let Ok(w) = w.try_borrow() else { return };
        for (_, view) in &w.views {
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
        for (v, view) in &w.views {
            if *v == id {
                let _ = view.set_bounds(bounds(w.rect));
            }
            let _ = view.set_visible(*v == id);
        }
    });
}

/// Places every page at `rect` (window points) with rounded corners when it sits between panels.
pub fn layout(rect: [f32; 4], radius: f64) {
    WEB.with(|w| {
        let mut w = w.borrow_mut();
        if w.rect == rect && w.radius == radius {
            return;
        }
        w.rect = rect;
        w.radius = radius;
        for (_, view) in &w.views {
            let _ = view.set_bounds(bounds(rect));
            round_corners(view, radius);
        }
    });
}

/// The URL tab `id` shows now (None if the registry is busy or the tab is gone).
pub fn current_url(id: u64) -> Option<String> {
    WEB.with(|w| w.try_borrow().ok()?.views.iter().find(|(v, _)| *v == id).and_then(|(_, view)| view.url().ok()))
}

pub fn with<R>(id: u64, f: impl FnOnce(&WebView) -> R) -> Option<R> {
    WEB.with(|w| w.borrow().views.iter().find(|(v, _)| *v == id).map(|(_, view)| f(view)))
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
        for (_, view) in &w.views {
            let _ = view.evaluate_script(js);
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
}

/// Whether the keyboard is in the active page rather than in Rune's view (a click on the page
/// never reaches Rune, so this is how the address field learns it lost focus).
pub fn page_has_focus() -> bool {
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;
        WEB.with(|w| {
            let w = w.borrow();
            let Some((_, view)) = w.views.iter().find(|(v, _)| *v == w.active) else { return false };
            let wk = view.webview();
            let Some(win) = wk.window() else { return false };
            let Some(responder) = win.firstResponder() else { return false };
            match responder.downcast_ref::<objc2_app_kit::NSView>() {
                Some(v) => v.isDescendantOf(&wk),
                None => false,
            }
        })
    }
    #[cfg(not(target_os = "macos"))]
    false
}

/// Puts imported cookies into WebKit's store (shared by every tab); returns how many it took.
/// Cookies WebKit can't hold are skipped.
pub fn set_cookies(cookies: &[cookie::Cookie<'static>]) -> usize {
    WEB.with(|w| {
        let w = w.borrow();
        let Some((_, view)) = w.views.first() else { return 0 };
        cookies.iter().filter(|c| webkit_can_store(c) && set_cookie(view, c)).count()
    })
}

/// When WebKit can't make an `NSHTTPCookie` of a cookie, wry panics instead of returning an error
/// (issue #27). It does so before touching the page, so a shape `webkit_can_store` doesn't know
/// yet is skipped here rather than ending the app.
pub fn set_cookie(view: &WebView, c: &cookie::Cookie<'static>) -> bool {
    matches!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| view.set_cookie(c))), Ok(Ok(())))
}

/// The cookies WebKit refuses (macOS 15): nameless ones, a line break in the name or value, and a
/// name and value over 4096 bytes together, Chrome's own limit. Chrome keeps the first two. Other
/// control characters have no place in a cookie either (RFC 6265); a tab does.
fn webkit_can_store(c: &cookie::Cookie<'_>) -> bool {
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
}
