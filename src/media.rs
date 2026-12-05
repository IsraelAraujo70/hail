//! Which sites may use the camera and the microphone, like Safari's Websites settings.
//!
//! A page that asks gets a native prompt the first time; the answer is kept per site in
//! `permissions.json` and Settings → Websites forgets it. Pages never get a device silently: left
//! alone, wry grants every request without asking, since the app already holds the microphone for
//! its own listening. Screen sharing (getDisplayMedia) isn't here: WebKit asks about it itself,
//! every time, as Safari does.
//!
//! While a page holds a device the address bar shows it, and while it holds the microphone Hail's
//! own listening pauses (`Ui::page_capture`).

// The prompt's caller is the WebKit delegate below; other platforms only build the rest.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    Camera,
    Microphone,
}

impl Device {
    pub fn name(self) -> &'static str {
        match self {
            Device::Camera => "camera",
            Device::Microphone => "microphone",
        }
    }
}

/// The devices a WebKit request is for (`WKMediaCaptureType`: 0 camera, 1 microphone, 2 both). A
/// kind this doesn't know asks for nothing, which `decide` refuses.
pub fn devices(capture_type: isize) -> Vec<Device> {
    match capture_type {
        0 => vec![Device::Camera],
        1 => vec![Device::Microphone],
        2 => vec![Device::Camera, Device::Microphone],
        _ => Vec::new(),
    }
}

/// Site (see `site`) → device → allowed.
pub type Store = BTreeMap<String, BTreeMap<Device, bool>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Ask,
}

/// What to do with a request for `devices` from `site`: a device it was refused refuses the whole
/// request (getUserMedia fails as a whole anyway), all of them allowed lets it through, and anything
/// not answered yet asks.
pub fn decide(store: &Store, site: &str, devices: &[Device]) -> Decision {
    let saved = store.get(site);
    let answer = |d: &Device| saved.and_then(|s| s.get(d)).copied();
    if devices.is_empty() || devices.iter().any(|d| answer(d) == Some(false)) {
        Decision::Deny
    } else if devices.iter().all(|d| answer(d) == Some(true)) {
        Decision::Allow
    } else {
        Decision::Ask
    }
}

pub fn remember(store: &mut Store, site: &str, devices: &[Device], allow: bool) {
    let saved = store.entry(site.to_owned()).or_default();
    for d in devices {
        saved.insert(*d, allow);
    }
}

/// Answers a page's request: what was decided before, or the user's answer to `prompt` (which gets
/// the question and returns None when it couldn't be shown), kept for next time. A prompt that
/// couldn't be shown refuses this once and keeps nothing.
pub fn answer(store: &mut Store, site: &str, devices: &[Device], prompt: impl FnOnce(&str) -> Option<bool>) -> bool {
    match decide(store, site, devices) {
        Decision::Allow => true,
        Decision::Deny => false,
        Decision::Ask => match prompt(&question(site, devices)) {
            Some(allow) => {
                remember(store, site, devices, allow);
                allow
            }
            None => false,
        },
    }
}

/// "https" + "meet.google.com" + 0 → "https://meet.google.com" (WebKit gives port 0 for the
/// scheme's default port).
pub fn origin(protocol: &str, host: &str, port: isize) -> String {
    match port {
        0 => format!("{protocol}://{host}"),
        p => format!("{protocol}://{host}:{p}"),
    }
}

/// The key a decision is kept under: the page's own site, or "frame in page" for a frame from
/// another site, so allowing meet.google.com never lets another page that embeds it in.
pub fn site(requester: &str, page: &str) -> String {
    if requester == page || page.is_empty() { requester.to_owned() } else { format!("{requester} in {page}") }
}

/// The page a site key belongs to: "https://meet.google.com" for itself and for frames on it.
pub fn page_of(site: &str) -> &str {
    site.split_once(" in ").map_or(site, |(_, page)| page)
}

/// "https://meet.google.com" → "meet.google.com"; "http://localhost:8765" → "localhost:8765".
pub fn host(origin: &str) -> &str {
    let rest = origin.split_once("://").map_or(origin, |(_, r)| r);
    if rest.is_empty() { "this page" } else { rest }
}

/// A site key as people read it: "meet.google.com", or "meet.google.com (on evil.example)".
pub fn display(site: &str) -> String {
    match site.split_once(" in ") {
        Some((frame, page)) => format!("{} (on {})", host(frame), host(page)),
        None => host(site).to_owned(),
    }
}

/// "camera and microphone".
fn names(devices: &[Device]) -> String {
    devices.iter().map(|d| d.name()).collect::<Vec<_>>().join(" and ")
}

/// The prompt's question, "Allow meet.google.com to use your camera and microphone?".
pub fn question(site: &str, devices: &[Device]) -> String {
    format!("Allow {} to use your {}?", display(site), names(devices))
}

/// "Camera: Allowed · Microphone: Not allowed", for Settings → Websites.
pub fn summary(saved: &BTreeMap<Device, bool>) -> String {
    let parts: Vec<String> = saved
        .iter()
        .map(|(d, allow)| {
            let mut name = d.name().to_owned();
            name[..1].make_ascii_uppercase();
            format!("{name}: {}", if *allow { "Allowed" } else { "Not allowed" })
        })
        .collect();
    parts.join(" · ")
}

/// What a page holds right now (Active or Muted both hold the device).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capture {
    pub camera: bool,
    pub microphone: bool,
}

impl Capture {
    pub fn any(self) -> bool {
        self.camera || self.microphone
    }

    /// "camera and microphone", "camera" or "microphone", for the indicator and the status.
    pub fn what(self) -> String {
        let held: Vec<Device> = [(self.camera, Device::Camera), (self.microphone, Device::Microphone)].into_iter().filter(|(on, _)| *on).map(|(_, d)| d).collect();
        names(&held)
    }
}

fn path() -> PathBuf {
    crate::config::dir().join("permissions.json")
}

pub fn load() -> Store {
    std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(store: &Store) {
    let path = path();
    let written = std::fs::create_dir_all(path.parent().unwrap()).and_then(|_| std::fs::write(&path, serde_json::to_string_pretty(store).unwrap_or_default()));
    if let Err(e) = written {
        eprintln!("[media] couldn't save {}: {e}", path.display());
    }
}

/// Settings → Websites: each site with what it was told, by how people read it.
pub fn sites() -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = load().iter().map(|(site, saved)| (site.clone(), summary(saved))).collect();
    all.sort_by_key(|(site, _)| display(site));
    all
}

/// Settings → Websites → Remove: the site is asked again next time.
pub fn forget(site: &str) {
    let mut store = load();
    if store.remove(site).is_some() {
        save(&store);
    }
}

#[cfg(target_os = "macos")]
pub use mac::{Hooks, attach, prompt, stop};

/// The WebKit side. wry's own UI delegate keeps doing what it does (file pickers, new windows); a
/// small delegate in front of it answers the media requests and passes everything else on.
#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::c_void;
    use std::ptr::null_mut;

    use block2::Block;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
    use objc2_foundation::{NSDictionary, NSKeyValueChangeKey, NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, NSString};
    use objc2_web_kit::{WKFrameInfo, WKMediaCaptureState, WKMediaCaptureType, WKPermissionDecision, WKSecurityOrigin, WKUIDelegate, WKWebView};
    use rune::{MessageButton, MessageDialog, MessageResult};

    use super::Capture;

    pub struct DelegateIvars {
        /// wry's delegate, which keeps answering everything but media requests.
        inner: Option<Retained<ProtocolObject<dyn WKUIDelegate>>>,
        /// Asks the question (`prompt`, or a test's stand-in).
        prompt: fn(&str) -> Option<bool>,
        /// Called after each answer that changed the saved permissions.
        changed: Box<dyn Fn()>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = DelegateIvars]
        #[name = "HailMediaDelegate"]
        struct MediaDelegate;

        impl MediaDelegate {
            // WebKit asks once, when the delegate is set, which methods it implements: these and
            // wry's.
            #[unsafe(method(respondsToSelector:))]
            fn responds_to_selector(&self, sel: Sel) -> bool {
                // SAFETY: NSObject's own respondsToSelector:, with a selector.
                let own: bool = unsafe { msg_send![super(self), respondsToSelector: sel] };
                own || self.ivars().inner.as_ref().is_some_and(|i| i.respondsToSelector(sel))
            }

            #[unsafe(method(forwardingTargetForSelector:))]
            fn forwarding_target_for_selector(&self, _sel: Sel) -> *mut AnyObject {
                self.ivars().inner.as_ref().map_or(null_mut(), |i| Retained::as_ptr(i) as *mut AnyObject)
            }
        }

        unsafe impl NSObjectProtocol for MediaDelegate {}

        unsafe impl WKUIDelegate for MediaDelegate {
            #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
            fn request_media_capture_permission(
                &self,
                _web_view: &WKWebView,
                origin: &WKSecurityOrigin,
                frame: &WKFrameInfo,
                capture_type: WKMediaCaptureType,
                decision_handler: &Block<dyn Fn(WKPermissionDecision)>,
            ) {
                // `origin` is the top page's; the frame says who actually asked.
                // SAFETY: plain property reads on objects WebKit hands us, on the main thread.
                let requester = unsafe { origin_of(&frame.securityOrigin()) };
                let site = super::site(&requester, &origin_of(origin));
                let devices = super::devices(capture_type.0);
                let mut store = super::load();
                let before = store.clone();
                let allow = super::answer(&mut store, &site, &devices, self.ivars().prompt);
                eprintln!("[media] {} → {}", super::question(&site, &devices), if allow { "allowed" } else { "refused" });
                if store != before {
                    super::save(&store);
                    (self.ivars().changed)();
                }
                decision_handler.call((if allow { WKPermissionDecision::Grant } else { WKPermissionDecision::Deny },));
            }
        }
    );

    fn origin_of(o: &WKSecurityOrigin) -> String {
        // SAFETY: as above.
        unsafe { super::origin(&o.protocol().to_string(), &o.host().to_string(), o.port()) }
    }

    /// The native question. Return (and Escape) answer "Don't Allow": a page can't get a device
    /// from a key pressed for something else while the alert appears.
    pub fn prompt(question: &str) -> Option<bool> {
        let alert = MessageDialog::info(question)
            .detail("You can change this in Settings → Websites.")
            .button(MessageButton::default_action("Don't Allow"))
            .button(MessageButton::new("Allow"));
        match alert.try_show() {
            MessageResult::Clicked(i) => Some(i == 1),
            MessageResult::Dismissed => Some(false),
            MessageResult::Unsupported => None,
        }
    }

    pub struct ObserverIvars {
        view: Retained<WKWebView>,
        on_change: Box<dyn Fn(Capture)>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = ObserverIvars]
        #[name = "HailCaptureObserver"]
        struct CaptureObserver;

        /// NSKeyValueObserving.
        impl CaptureObserver {
            #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
            fn observe_value_for_key_path(&self, _key_path: Option<&NSString>, _object: Option<&AnyObject>, _change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>, _context: *mut c_void) {
                (self.ivars().on_change)(capture_of(&self.ivars().view));
            }
        }

        unsafe impl NSObjectProtocol for CaptureObserver {}
    );

    fn capture_of(view: &WKWebView) -> Capture {
        // SAFETY: property reads on a live WKWebView, on the main thread.
        unsafe { Capture { camera: view.cameraCaptureState() != WKMediaCaptureState::None, microphone: view.microphoneCaptureState() != WKMediaCaptureState::None } }
    }

    const KEYS: [&str; 2] = ["cameraCaptureState", "microphoneCaptureState"];

    /// What a page's webview carries for this module; dropping it takes both off the webview.
    pub struct Hooks {
        delegate: Retained<MediaDelegate>,
        observer: Retained<CaptureObserver>,
    }

    impl Drop for Hooks {
        fn drop(&mut self) {
            let view = &self.observer.ivars().view;
            for key in KEYS {
                // SAFETY: the observer was added for exactly these key paths in `attach`.
                unsafe { view.removeObserver_forKeyPath(&self.observer, &NSString::from_str(key)) };
            }
            // SAFETY: the webview holds its UI delegate weakly; give it wry's back before ours goes.
            unsafe { view.setUIDelegate(self.delegate.ivars().inner.as_deref()) };
        }
    }

    /// Puts the permission prompt and the capture observer on a page's webview: `prompt` asks the
    /// user (`prompt` above), `on_capture` gets what the page holds each time that changes, and
    /// `changed` runs after an answer is saved.
    pub fn attach(wk: &WKWebView, prompt: fn(&str) -> Option<bool>, on_capture: impl Fn(Capture) + 'static, changed: impl Fn() + 'static) -> Option<Hooks> {
        let mtm = MainThreadMarker::new()?;
        // SAFETY: WebKit calls on the main thread; `inner` stays retained by `MediaDelegate`, and
        // `Hooks` (kept next to the webview) retains the delegate WebKit only holds weakly.
        unsafe {
            let inner = wk.UIDelegate();
            let delegate = mtm.alloc::<MediaDelegate>().set_ivars(DelegateIvars { inner, prompt, changed: Box::new(changed) });
            let delegate: Retained<MediaDelegate> = msg_send![super(delegate), init];
            wk.setUIDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            let observer = mtm.alloc::<CaptureObserver>().set_ivars(ObserverIvars { view: wk.retain(), on_change: Box::new(on_capture) });
            let observer: Retained<CaptureObserver> = msg_send![super(observer), init];
            for key in KEYS {
                wk.addObserver_forKeyPath_options_context(&observer, &NSString::from_str(key), NSKeyValueObservingOptions::New, null_mut());
            }
            Some(Hooks { delegate, observer })
        }
    }

    /// Ends whatever the page captures (Settings → Websites removed its site mid-call).
    pub fn stop(wk: &WKWebView) {
        // SAFETY: WebKit calls on the main thread; no completion handler.
        unsafe {
            wk.setCameraCaptureState_completionHandler(WKMediaCaptureState::None, None);
            wk.setMicrophoneCaptureState_completionHandler(WKMediaCaptureState::None, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Device::*;

    #[test]
    fn a_site_is_asked_once_and_its_answer_is_kept() {
        let mut s = Store::new();
        let meet = "https://meet.google.com";
        assert_eq!(decide(&s, meet, &[Camera, Microphone]), Decision::Ask, "never asked: ask");
        remember(&mut s, meet, &[Camera, Microphone], true);
        assert_eq!(decide(&s, meet, &[Camera, Microphone]), Decision::Allow);
        assert_eq!(decide(&s, meet, &[Microphone]), Decision::Allow, "a part of what was allowed");
        assert_eq!(decide(&s, "https://evil.example", &[Camera]), Decision::Ask, "another site starts from scratch");
    }

    #[test]
    fn a_refused_device_refuses_the_whole_request() {
        let mut s = Store::new();
        remember(&mut s, "https://a.example", &[Camera], false);
        remember(&mut s, "https://a.example", &[Microphone], true);
        assert_eq!(decide(&s, "https://a.example", &[Camera, Microphone]), Decision::Deny);
        assert_eq!(decide(&s, "https://a.example", &[Microphone]), Decision::Allow);
        assert_eq!(decide(&s, "https://a.example", &[]), Decision::Deny, "a request for nothing gets nothing");
        assert_eq!(devices(7), Vec::<Device>::new(), "a capture kind WebKit adds later asks for nothing");
    }

    #[test]
    fn the_prompt_shows_once_per_site_and_its_answer_sticks() {
        let mut s = Store::new();
        let meet = "https://meet.google.com";
        let mut asked = Vec::new();
        let both = devices(2);
        assert!(answer(&mut s, meet, &both, |q| {
            asked.push(q.to_owned());
            Some(true)
        }));
        assert_eq!(asked, ["Allow meet.google.com to use your camera and microphone?"]);
        assert!(answer(&mut s, meet, &devices(1), |_| panic!("already allowed: no prompt")));

        assert!(!answer(&mut s, "https://b.example", &devices(0), |_| Some(false)), "Don't Allow refuses");
        assert!(!answer(&mut s, "https://b.example", &devices(0), |_| panic!("already refused: no prompt")));
    }

    #[test]
    fn a_prompt_that_cannot_show_refuses_without_remembering() {
        let mut s = Store::new();
        assert!(!answer(&mut s, "https://a.example", &[Camera], |_| None), "no prompt, no device");
        assert!(s.is_empty(), "and nothing kept, so it asks next time");
    }

    #[test]
    fn forgetting_a_site_asks_again() {
        let mut s = Store::new();
        remember(&mut s, "https://a.example", &[Camera], true);
        s.remove("https://a.example");
        assert_eq!(decide(&s, "https://a.example", &[Camera]), Decision::Ask);
    }

    #[test]
    fn an_embedded_frame_is_its_own_site() {
        let mut s = Store::new();
        remember(&mut s, "https://meet.google.com", &[Camera], true);
        let framed = site("https://meet.google.com", "https://evil.example");
        assert_eq!(decide(&s, &framed, &[Camera]), Decision::Ask, "allowing Meet doesn't let a page that embeds it in");
        assert_eq!(site("https://meet.google.com", "https://meet.google.com"), "https://meet.google.com");
        assert_eq!(question(&framed, &[Camera]), "Allow meet.google.com (on evil.example) to use your camera?");
        assert_eq!(page_of(&framed), "https://evil.example");
        assert_eq!(page_of("https://meet.google.com"), "https://meet.google.com");
    }

    #[test]
    fn origins_read_like_the_address_bar() {
        assert_eq!(origin("https", "meet.google.com", 0), "https://meet.google.com");
        assert_eq!(origin("http", "localhost", 8765), "http://localhost:8765");
        assert_eq!(question("http://localhost:8765", &[Microphone]), "Allow localhost:8765 to use your microphone?");
        assert_eq!(summary(&BTreeMap::from([(Camera, true), (Microphone, false)])), "Camera: Allowed · Microphone: Not allowed");
        assert_eq!(Capture { camera: true, microphone: true }.what(), "camera and microphone");
        assert_eq!(Capture { camera: false, microphone: true }.what(), "microphone");
        assert!(!Capture::default().any());
    }

    #[test]
    fn the_store_survives_a_round_trip() {
        let mut s = Store::new();
        remember(&mut s, "https://meet.google.com", &[Camera, Microphone], true);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, r#"{"https://meet.google.com":{"camera":true,"microphone":true}}"#);
        assert_eq!(serde_json::from_str::<Store>(&json).unwrap(), s);
    }
}
