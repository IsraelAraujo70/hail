//! Camera and microphone requests in a real WebKit view, through media.rs's delegate: a site is
//! asked once and its answer kept, a refused one gets NotAllowedError without being asked again, a
//! prompt that can't show gives nothing and keeps nothing, and what the page holds reaches the
//! capture observer (the address bar indicator and the listening pause run on it). WebKit's mock
//! camera and microphone stand in for real ones, and a stand-in answers the prompt. A plain `main`
//! (harness = false) because WebKit runs on the main thread.

#[cfg(target_os = "macos")]
#[path = "../src/media.rs"]
#[allow(dead_code, unused_imports)]
mod media;

/// The words media.rs puts on screen come from the app's catalog, the real one here, in English.
#[cfg(target_os = "macos")]
#[path = "../src/i18n.rs"]
#[allow(dead_code, unused_imports)]
mod i18n;

/// What `i18n::tr_n` counts with; this test never reads a count.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
fn fmt_count(n: usize) -> String {
    n.to_string()
}

/// media.rs keeps permissions.json in the app's config folder; here, a fresh temporary one.
#[cfg(target_os = "macos")]
mod config {
    pub fn dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("hail-media-test-{}", std::process::id()))
    }
}

#[cfg(target_os = "macos")]
fn main() {
    webkit::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
mod webkit {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{MainThreadMarker, msg_send, sel};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask};
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSError, NSRunLoop, NSString, NSURL};
    use objc2_web_kit::{WKWebView, WKWebViewConfiguration};

    use crate::media::{self, Capture, Device};

    thread_local! {
        static ASKED: RefCell<Vec<String>> = RefCell::default();
        static REPLY: Cell<Option<bool>> = const { Cell::new(None) };
        static HELD: Cell<Capture> = Cell::new(Capture::default());
        static SAVED: Cell<usize> = const { Cell::new(0) };
    }

    /// The prompt's stand-in: notes the question and gives the answer the test set.
    fn stand_in(question: &str) -> Option<bool> {
        ASKED.with(|a| a.borrow_mut().push(question.to_owned()));
        REPLY.with(Cell::get)
    }

    fn asked() -> Vec<String> {
        ASKED.with(|a| a.borrow_mut().drain(..).collect())
    }

    fn held() -> Capture {
        HELD.with(Cell::get)
    }

    fn spin(secs: f64) {
        // SAFETY: the main thread's run loop, from the main thread.
        unsafe { NSRunLoop::currentRunLoop().runMode_beforeDate(NSDefaultRunLoopMode, &NSDate::dateWithTimeIntervalSinceNow(secs)) };
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(15), "FAILED: timed out waiting for {what}");
            spin(0.02);
        }
    }

    fn check(what: &str, ok: bool) {
        assert!(ok, "FAILED: {what}");
        println!("ok - {what}");
    }

    fn eval(view: &WKWebView, expr: &str) -> String {
        let js = format!("JSON.stringify({expr})");
        let out: Rc<RefCell<Option<String>>> = Rc::default();
        let slot = out.clone();
        let done = RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
            // SAFETY: WebKit hands back a live object (or null) for the duration of the call.
            let text = unsafe { value.as_ref() }.and_then(|v| v.downcast_ref::<NSString>()).map(|s| s.to_string());
            let err = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
            *slot.borrow_mut() = Some(text.unwrap_or_else(|| format!("error: {}", err.unwrap_or_default())));
        });
        // SAFETY: main thread; the block outlives the call (WebKit retains it).
        unsafe { view.evaluateJavaScript_completionHandler(&NSString::from_str(&js), Some(&done)) };
        let mut result = None;
        wait_for(expr, || {
            result = out.borrow_mut().take();
            result.is_some()
        });
        result.unwrap()
    }

    /// Calls getUserMedia and returns "granted" or the error's name.
    fn request(view: &WKWebView, constraints: &str) -> String {
        let can = eval(view, "[typeof navigator.mediaDevices, window.isSecureContext, document.hasFocus()]");
        assert!(can.starts_with("[\"object\",true"), "FAILED: getUserMedia isn't available on the page: [mediaDevices, secure, focus] = {can}");
        eval(view, &format!("(window.__r = null, navigator.mediaDevices.getUserMedia({constraints}).then((s) => {{ window.__s = s; window.__r = 'granted'; }}, (e) => {{ window.__r = e.name; }}), 0)"));
        let mut r = String::from("null");
        wait_for(&format!("getUserMedia({constraints}) to settle"), || {
            r = eval(view, "window.__r");
            r != "null"
        });
        r.trim_matches('"').to_owned()
    }

    /// A WKWebView with WebKit's mock devices (its private testing switches, WKPreferencesPrivate.h)
    /// on a page at https://fixture.test/, in an on-screen window like the app's pages (WebKit holds
    /// capture back for pages that aren't visible).
    fn page(mtm: MainThreadMarker) -> (Retained<NSWindow>, Retained<WKWebView>) {
        let frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(800.0, 600.0));
        // SAFETY: plain WebKit calls on the main thread with valid arguments; each private setter is
        // checked to exist and takes one BOOL.
        unsafe {
            let config = WKWebViewConfiguration::new(mtm);
            let prefs = config.preferences();
            for (setter, on) in [
                (sel!(_setMediaDevicesEnabled:), true),
                (sel!(_setMockCaptureDevicesEnabled:), true),
                (sel!(_setMockCaptureDevicesPromptEnabled:), true),
                (sel!(_setGetUserMediaRequiresFocus:), false),
            ] {
                let responds: bool = msg_send![&*prefs, respondsToSelector: setter];
                assert!(responds, "WKPreferences has no {setter:?}");
                let _: () = objc2::runtime::MessageReceiver::send_message(&*prefs, setter, (Bool::new(on),));
            }
            let view = WKWebView::initWithFrame_configuration(mtm.alloc(), frame, &config);
            NSApplication::sharedApplication(mtm).setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(mtm.alloc(), frame, NSWindowStyleMask::Titled, NSBackingStoreType::Buffered, false);
            window.setReleasedWhenClosed(false);
            window.setContentView(Some(&view));
            window.orderFrontRegardless();
            window.makeFirstResponder(Some(&view));
            let html = "<!doctype html><title>Call</title><p>A video call.</p>";
            view.loadHTMLString_baseURL(&NSString::from_str(html), NSURL::URLWithString(&NSString::from_str("https://fixture.test/")).as_deref());
            wait_for("the page to load", || !view.isLoading() && eval(&view, "document.readyState") == "\"complete\"");
            (window, view)
        }
    }

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("runs on the main thread");
        let _ = std::fs::remove_dir_all(crate::config::dir());
        let (_window, view) = page(mtm);
        let hooks = media::attach(&view, stand_in, |c| HELD.with(|h| h.set(c)), || SAVED.with(|s| s.set(s.get() + 1))).expect("hooks attach on the main thread");
        let site = "https://fixture.test";

        REPLY.with(|r| r.set(Some(true)));
        check("a call asks once and gets the devices when allowed", request(&view, "{audio: true, video: true}") == "granted");
        check("the question names the site and both devices", asked() == ["Allow fixture.test to use your camera and microphone?"]);
        check("the answer is kept", media::load().get(site).is_some_and(|s| s.get(&Device::Camera) == Some(&true) && s.get(&Device::Microphone) == Some(&true)));
        check("Settings hears about it", SAVED.with(Cell::get) == 1);
        wait_for("the observer to see the camera and microphone", || held() == Capture { camera: true, microphone: true });
        check("the observer sees what the page holds", true);

        eval(&view, "(window.__s.getTracks().forEach((t) => t.stop()), 0)");
        wait_for("the observer to see the page let go", || held() == Capture::default());
        check("the observer sees the page let go", true);

        check("asking again for a part of it needs no prompt", request(&view, "{audio: true}") == "granted" && asked().is_empty());
        wait_for("the microphone alone", || held() == Capture { camera: false, microphone: true });
        media::stop(&view);
        wait_for("Settings → Websites' Remove to end the capture", || held() == Capture::default());
        check("taking the permission back ends the capture", true);

        media::forget(site);
        REPLY.with(|r| r.set(Some(false)));
        check("Don't Allow refuses", request(&view, "{video: true}") == "NotAllowedError");
        check("and is asked about", asked() == ["Allow fixture.test to use your camera?"]);
        check("a refused site isn't asked again", request(&view, "{video: true}") == "NotAllowedError" && asked().is_empty());
        check("nor gets the device another way", request(&view, "{audio: true, video: true}") == "NotAllowedError" && asked().is_empty());

        media::forget(site);
        REPLY.with(|r| r.set(None));
        check("a prompt that can't show gives nothing", request(&view, "{audio: true}") == "NotAllowedError");
        check("and keeps nothing, so it asks next time", !media::load().contains_key(site) && asked().len() == 1);

        drop(hooks);
        let _ = std::fs::remove_dir_all(crate::config::dir());
        println!("media_webkit: all checks passed");
    }
}
