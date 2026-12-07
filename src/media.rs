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

use crate::i18n::{tkey, tr, tr_with};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    Camera,
    Microphone,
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

/// Answers a page's request: what was decided before, or the user's answer to `prompt` about the
/// devices not answered yet (so refusing the camera keeps an allowed microphone), kept for next
/// time. `prompt` gets the question and returns None when it couldn't be shown: that refuses this
/// once and keeps nothing. The saved answers are read again after the prompt, since an answer for
/// another tab may have been saved while it was up.
pub fn answer(site: &str, devices: &[Device], read: impl Fn() -> Store, prompt: impl FnOnce(&str) -> Option<bool>, write: impl FnOnce(Store)) -> bool {
    let saved = read();
    match decide(&saved, site, devices) {
        Decision::Allow => return true,
        Decision::Deny => return false,
        Decision::Ask => {}
    }
    let known = saved.get(site);
    let open: Vec<Device> = devices.iter().copied().filter(|d| known.and_then(|k| k.get(d)).is_none()).collect();
    let Some(allow) = prompt(&question(site, &open)) else { return false };
    let mut fresh = read();
    remember(&mut fresh, site, &open, allow);
    write(fresh);
    allow
}

/// "https" + "meet.google.com" + 0 → "https://meet.google.com" (WebKit gives port 0 for the
/// scheme's default port). Only web sites keep an answer: a local file, a sandboxed frame (an
/// opaque origin, all empty) or any other scheme gets None, and its requests are refused, since
/// they'd all share one key.
pub fn origin(protocol: &str, host: &str, port: isize) -> Option<String> {
    if !matches!(protocol, "https" | "http") || host.is_empty() {
        return None;
    }
    Some(match port {
        0 => format!("{protocol}://{host}"),
        p => format!("{protocol}://{host}:{p}"),
    })
}

/// The key a decision is kept under: the page's own site, or "frame in page" for a frame from
/// another site, so allowing meet.google.com never lets another page that embeds it in.
pub fn site(requester: &str, page: &str) -> String {
    if requester == page { requester.to_owned() } else { format!("{requester} in {page}") }
}

/// The page a site key belongs to: "https://meet.google.com" for itself and for frames on it.
pub fn page_of(site: &str) -> &str {
    site.split_once(" in ").map_or(site, |(_, page)| page)
}

/// "https://meet.google.com" → "meet.google.com"; "http://localhost:8765" → "localhost:8765".
pub fn host(origin: &str) -> &str {
    let rest = origin.split_once("://").map_or(origin, |(_, r)| r);
    if rest.is_empty() { tr("media.this_page") } else { rest }
}

/// A site key as people read it: "meet.google.com", or "meet.google.com (on evil.example)".
pub fn display(site: &str) -> String {
    match site.split_once(" in ") {
        Some((frame, page)) => tr_with("media.frame_on", &[("frame", &host(frame)), ("page", &host(page))]),
        None => host(site).to_owned(),
    }
}

/// Which of the two devices a request is for. Each sentence about them has its own text per
/// combination, because "your camera" and "your microphone" agree differently in other languages.
fn pick(camera: bool, microphone: bool, both: &'static str, only_camera: &'static str, only_microphone: &'static str) -> &'static str {
    match (camera, microphone) {
        (true, false) => only_camera,
        (false, true) => only_microphone,
        // Both, or (never asked) neither.
        _ => both,
    }
}

/// The prompt's question, "Allow meet.google.com to use your camera and microphone?".
pub fn question(site: &str, devices: &[Device]) -> String {
    let (camera, microphone) = (devices.contains(&Device::Camera), devices.contains(&Device::Microphone));
    let key = pick(camera, microphone, tkey("media.question_both"), tkey("media.question_camera"), tkey("media.question_microphone"));
    tr_with(key, &[("site", &display(site))])
}

/// "Camera: Allowed · Microphone: Not allowed", for Settings → Websites.
pub fn summary(saved: &BTreeMap<Device, bool>) -> String {
    let parts: Vec<&str> = saved
        .iter()
        .map(|(d, allow)| match (d, allow) {
            (Device::Camera, true) => tr("media.camera_allowed"),
            (Device::Camera, false) => tr("media.camera_refused"),
            (Device::Microphone, true) => tr("media.microphone_allowed"),
            (Device::Microphone, false) => tr("media.microphone_refused"),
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

    /// What the indicator says: "meet.google.com is using your camera and microphone", with
    /// "(in another tab)" when it isn't the tab in front.
    pub fn using(self, site: &str, elsewhere: bool) -> String {
        let key = pick(self.camera, self.microphone, tkey("media.using_both"), tkey("media.using_camera"), tkey("media.using_microphone"));
        let tip = tr_with(key, &[("site", &site)]);
        if elsewhere { format!("{tip} {}", tr("media.elsewhere")) } else { tip }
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

thread_local! {
    static ASKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `ask` unless another native question is already up (this one or dialogs.rs's, from any
/// tab), in which case None: a page must never put its question over one the user is answering,
/// where the keys meant for the first (a password) would land in the second.
pub fn one_at_a_time<T>(ask: impl FnOnce() -> T) -> Option<T> {
    if ASKING.with(|a| a.replace(true)) {
        return None;
    }
    let answer = ask();
    ASKING.with(|a| a.set(false));
    Some(answer)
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
                let devices = super::devices(capture_type.0);
                let allow = match (requester, origin_of(origin)) {
                    (Some(requester), Some(page)) => {
                        let site = super::site(&requester, &page);
                        let changed = &self.ivars().changed;
                        let allow = super::answer(&site, &devices, super::load, self.ivars().prompt, |s| {
                            super::save(&s);
                            changed();
                        });
                        eprintln!("[media] {} → {}", super::question(&site, &devices), if allow { "allowed" } else { "refused" });
                        allow
                    }
                    _ => {
                        eprintln!("[media] refused a request from a page that isn't a web site");
                        false
                    }
                };
                decision_handler.call((if allow { WKPermissionDecision::Grant } else { WKPermissionDecision::Deny },));
            }
        }
    );

    fn origin_of(o: &WKSecurityOrigin) -> Option<String> {
        // SAFETY: as above.
        unsafe { super::origin(&o.protocol().to_string(), &o.host().to_string(), o.port()) }
    }

    /// The native question. Return answers "Don't Allow", so a key pressed for something else as
    /// the alert appears can't hand a page a device; "Allow" takes a click. One question at a time
    /// (`one_at_a_time`): a request while one is up is refused (not remembered), and the page can
    /// ask again.
    pub fn prompt(question: &str) -> Option<bool> {
        super::one_at_a_time(|| ask(question)).flatten()
    }

    fn ask(question: &str) -> Option<bool> {
        let alert = MessageDialog::info(question)
            .detail(crate::i18n::tr("media.change_in_settings"))
            .button(MessageButton::default_action(crate::i18n::tr("media.dont_allow")))
            .button(MessageButton::new(crate::i18n::tr("media.allow")));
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

    /// `answer` over an in-memory store, as the delegate runs it over permissions.json.
    fn ask(s: &std::cell::RefCell<Store>, site: &str, devices: &[Device], prompt: impl FnOnce(&str) -> Option<bool>) -> bool {
        answer(site, devices, || s.borrow().clone(), prompt, |fresh| *s.borrow_mut() = fresh)
    }

    #[test]
    fn the_prompt_shows_once_per_site_and_its_answer_sticks() {
        let s = std::cell::RefCell::new(Store::new());
        let meet = "https://meet.google.com";
        let mut asked = Vec::new();
        assert!(ask(&s, meet, &devices(2), |q| {
            asked.push(q.to_owned());
            Some(true)
        }));
        assert_eq!(asked, ["Allow meet.google.com to use your camera and microphone?"]);
        assert!(ask(&s, meet, &devices(1), |_| panic!("already allowed: no prompt")));

        assert!(!ask(&s, "https://b.example", &devices(0), |_| Some(false)), "Don't Allow refuses");
        assert!(!ask(&s, "https://b.example", &devices(0), |_| panic!("already refused: no prompt")));
    }

    #[test]
    fn refusing_the_camera_keeps_an_allowed_microphone() {
        let s = std::cell::RefCell::new(Store::new());
        let meet = "https://meet.google.com";
        assert!(ask(&s, meet, &devices(1), |_| Some(true)));
        let mut asked = String::new();
        assert!(!ask(&s, meet, &devices(2), |q| {
            asked = q.to_owned();
            Some(false)
        }));
        assert_eq!(asked, "Allow meet.google.com to use your camera?", "only what wasn't answered is asked");
        assert!(ask(&s, meet, &devices(1), |_| panic!("no prompt")), "audio-only calls still work");
    }

    #[test]
    fn an_answer_saved_while_the_prompt_was_up_is_kept() {
        let s = std::cell::RefCell::new(Store::new());
        assert!(ask(&s, "https://a.example", &[Camera], |_| {
            // Another tab's prompt finished first.
            remember(&mut s.borrow_mut(), "https://b.example", &[Microphone], true);
            Some(true)
        }));
        assert_eq!(decide(&s.borrow(), "https://b.example", &[Microphone]), Decision::Allow);
        assert_eq!(decide(&s.borrow(), "https://a.example", &[Camera]), Decision::Allow);
    }

    #[test]
    fn a_prompt_that_cannot_show_refuses_without_remembering() {
        let s = std::cell::RefCell::new(Store::new());
        assert!(!ask(&s, "https://a.example", &[Camera], |_| None), "no prompt, no device");
        assert!(s.borrow().is_empty(), "and nothing kept, so it asks next time");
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
        assert_eq!(origin("https", "meet.google.com", 0).as_deref(), Some("https://meet.google.com"));
        assert_eq!(origin("http", "localhost", 8765).as_deref(), Some("http://localhost:8765"));
        assert_eq!(origin("file", "", 0), None, "local files would all share one key");
        assert_eq!(origin("", "", 0), None, "so would sandboxed (opaque) frames");
        assert_eq!(origin("vb", "start", 0), None);
        assert_eq!(question("http://localhost:8765", &[Microphone]), "Allow localhost:8765 to use your microphone?");
        assert_eq!(summary(&BTreeMap::from([(Camera, true), (Microphone, false)])), "Camera: Allowed · Microphone: Not allowed");
        assert_eq!(Capture { camera: true, microphone: true }.using("meet.google.com", true), "meet.google.com is using your camera and microphone (in another tab)");
        assert_eq!(Capture { camera: false, microphone: true }.using("meet.google.com", false), "meet.google.com is using your microphone");
        crate::i18n::apply("pt");
        assert_eq!(Capture { camera: true, microphone: false }.using("meet.google.com", true), "meet.google.com está usando a sua câmera (em outra aba)");
        assert_eq!(question("https://meet.google.com", &[Device::Camera, Device::Microphone]), "Permitir que meet.google.com use a sua câmera e o seu microfone?");
        assert_eq!(summary(&BTreeMap::from([(Device::Camera, true), (Device::Microphone, false)])), "Câmera: permitida · Microfone: não permitido");
        crate::i18n::apply("en");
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
