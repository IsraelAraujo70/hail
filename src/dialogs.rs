//! What a page asks the user directly, as Safari shows it: `alert`, `confirm` and `prompt`, and the
//! user name and password a site behind HTTP authentication (Basic or Digest) asks for. Left alone,
//! WebKit drops all of them: an alert never shows, confirm answers Cancel, prompt answers nothing,
//! and a site that asks for a login gets none, so the page shows its error.
//!
//! Each question names the site asking (and the page around it, for a frame or a request from
//! another site), never the realm the server chose, since that text is the server's. A page that
//! asks again gets "Prevent this page from creating more dialogs"; once ticked, everything it asks
//! is answered Cancel without showing, for as long as the tab is open, so a page asking in a loop
//! can't lock the window.

// The questions' callers are the WebKit delegates below; other platforms only build the rest.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::i18n::tr;

/// The longest page text a question shows: a page can pass any string, and an alert grows to fit it.
const LONGEST: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    Alert { message: String },
    Confirm { message: String },
    Prompt { message: String, default: String },
    /// `retry` after a user name and password the site turned down; `insecure` when the login
    /// would travel without TLS (plain http, Digest included: its hash can be cracked offline).
    Login { user: String, retry: bool, insecure: bool },
}

/// Who asks, as people read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum From {
    /// "example.com", or "frame.example (on page.example)" (see `media::display`).
    Site(String),
    /// A page that isn't a web site (a local file, about:blank): it has no name to give.
    ThisPage,
    /// A frame with no name of its own (a data: or sandboxed iframe) inside the page named here.
    /// Never "this page": that would let an ad in a bank's page speak as the bank.
    FrameIn(String),
}

/// One question: who asks, what, and whether to offer "Prevent this page from creating more
/// dialogs".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub from: From,
    pub ask: Ask,
    pub offer_block: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// OK, or Cancel (`false`). Also what a prompt or a login gets when cancelled.
    Ok(bool),
    Text(String),
    Login { user: String, password: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub answer: Answer,
    /// "Prevent this page from creating more dialogs" was ticked.
    pub block: bool,
}

/// What a page has been through: how many questions it asked, and whether the user stopped it.
#[derive(Default)]
pub struct PageState {
    shown: usize,
    blocked: bool,
}

/// Answers one question from a page: Cancel without asking for a page the user stopped or while
/// another question is up (`media::one_at_a_time`), otherwise whatever `show` gets from the user
/// (None when it couldn't show, which is Cancel too).
pub fn answer(state: &mut PageState, from: From, ask: Ask, show: impl FnOnce(&Question) -> Option<Reply>) -> Answer {
    if state.blocked {
        return Answer::Ok(false);
    }
    let question = Question { from, ask: clip(ask), offer_block: state.shown > 0 };
    let Some(Some(reply)) = crate::media::one_at_a_time(|| show(&question)) else { return Answer::Ok(false) };
    state.shown += 1;
    state.blocked = reply.block;
    reply.answer
}

fn clip(ask: Ask) -> Ask {
    let cut = |s: String| if s.chars().count() > LONGEST { s.chars().take(LONGEST).chain(['…']).collect() } else { s };
    match ask {
        Ask::Alert { message } => Ask::Alert { message: cut(message) },
        Ask::Confirm { message } => Ask::Confirm { message: cut(message) },
        Ask::Prompt { message, default } => Ask::Prompt { message: cut(message), default: cut(default) },
        login @ Ask::Login { .. } => login,
    }
}

/// The site a login goes to, when it's one this module asks about: Basic or Digest (by the names
/// Foundation gives them) from a web server. Certificates (server trust, client certificates),
/// NTLM and Negotiate, proxies and anything that isn't http(s) stay WebKit's.
pub fn login_server(method: &str, proxy: bool, protocol: &str, host: &str, port: isize) -> Option<String> {
    let login = matches!(method, "NSURLAuthenticationMethodHTTPBasic" | "NSURLAuthenticationMethodHTTPDigest");
    if !login || proxy {
        return None;
    }
    crate::media::origin(protocol, host, default_port(protocol, port))
}

/// "https" + "example.com" + 443 → port 0, the way WebKit's security origins say "the scheme's
/// own port", so `media::origin` names it the same way for both.
pub fn default_port(protocol: &str, port: isize) -> isize {
    match (protocol, port) {
        ("https", 443) | ("http", 80) => 0,
        _ => port,
    }
}

/// Who a frame's question comes from, given its own site, whether it's the page's own (main)
/// frame, and the site of the page on screen. `page` must be the committed document's, never the
/// address a navigation is heading to: a page that starts loading bank.com would otherwise ask in
/// bank.com's name until the new page arrives. The main frame is the page, so it's named by its
/// own site alone.
pub fn from(own: Option<String>, main: bool, page: Option<String>) -> From {
    match (own, main, page) {
        (Some(own), false, Some(page)) => From::Site(crate::media::display(&crate::media::site(&own, &page))),
        (Some(own), _, _) => From::Site(crate::media::display(&own)),
        (None, false, Some(page)) => From::FrameIn(crate::media::display(&page)),
        // A subframe always has a committed page around it.
        (None, _, _) => From::ThisPage,
    }
}

/// The question's bold line and the line under it.
pub fn texts(q: &Question) -> (String, String) {
    let says = || match &q.from {
        From::Site(site) => crate::i18n::tr_with("dialogs.says", &[("site", site)]),
        From::ThisPage => tr("dialogs.this_page_says").to_owned(),
        From::FrameIn(page) => crate::i18n::tr_with("dialogs.frame_says", &[("page", page)]),
    };
    match &q.ask {
        Ask::Alert { message } | Ask::Confirm { message } | Ask::Prompt { message, .. } => (says(), message.clone()),
        Ask::Login { retry, insecure, .. } => {
            let site = match &q.from {
                From::Site(site) | From::FrameIn(site) => site.as_str(),
                From::ThisPage => tr("media.this_page"),
            };
            let title = crate::i18n::tr_with("dialogs.login_title", &[("site", &site)]);
            let mut detail = Vec::new();
            if *retry {
                detail.push(tr("dialogs.login_retry"));
            }
            detail.push(if *insecure { tr("dialogs.login_insecure") } else { tr("dialogs.login_secure") });
            (title, detail.join(" "))
        }
    }
}

#[cfg(target_os = "macos")]
pub use mac::{Hooks, attach, show};

/// The WebKit side: a UI delegate in front of wry's for the page's own dialogs, and a navigation
/// delegate in front of wry's for logins. Both pass everything else on, as media.rs's does.
#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;
    use std::ptr::null_mut;

    use block2::Block;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject, Sel};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{NSAlert, NSAlertStyle, NSApplication, NSControlStateValueOn, NSSecureTextField, NSTextField, NSView};
    use objc2_foundation::{
        NSPoint as CGPoint, NSRect as CGRect, NSSize as CGSize, NSString, NSURLAuthenticationChallenge, NSURLCredential, NSURLCredentialPersistence,
        NSURLSessionAuthChallengeDisposition,
    };
    use objc2_web_kit::{WKFrameInfo, WKNavigation, WKNavigationDelegate, WKUIDelegate, WKWebView};

    use super::{Answer, Ask, From, PageState, Question, Reply};
    use crate::i18n::tr;

    type Show = fn(&Question) -> Option<Reply>;

    pub struct UiIvars {
        /// wry's delegate (or whoever was in front of it), answering everything but the dialogs.
        inner: Option<Retained<ProtocolObject<dyn WKUIDelegate>>>,
        state: RefCell<PageState>,
        show: Show,
        /// The site of the page on screen, as of its last committed navigation (`from`).
        page: RefCell<Option<String>>,
    }

    pub struct NavIvars {
        inner: Option<Retained<ProtocolObject<dyn WKNavigationDelegate>>>,
        /// The page's dialogs delegate, which keeps what the page went through for logins too.
        ui: Retained<UiDelegate>,
    }

    impl UiDelegate {
        fn ask(&self, from: From, ask: Ask) -> Answer {
            // `answer` turns away a question that comes in while another is up; this borrow can only
            // be taken then, so it gives the same answer.
            let Ok(mut state) = self.ivars().state.try_borrow_mut() else { return Answer::Ok(false) };
            super::answer(&mut state, from, ask, self.ivars().show)
        }
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = UiIvars]
        #[name = "HailDialogsUiDelegate"]
        struct UiDelegate;

        impl UiDelegate {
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

        unsafe impl NSObjectProtocol for UiDelegate {}

        unsafe impl WKUIDelegate for UiDelegate {
            #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
            fn alert(&self, web_view: &WKWebView, message: &NSString, frame: &WKFrameInfo, done: &Block<dyn Fn()>) {
                self.ask(self.from(frame), Ask::Alert { message: message.to_string() });
                done.call(());
            }

            #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
            fn confirm(&self, web_view: &WKWebView, message: &NSString, frame: &WKFrameInfo, done: &Block<dyn Fn(Bool)>) {
                let ok = self.ask(self.from(frame), Ask::Confirm { message: message.to_string() }) == Answer::Ok(true);
                done.call((Bool::new(ok),));
            }

            #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
            fn prompt(&self, web_view: &WKWebView, message: &NSString, default: Option<&NSString>, frame: &WKFrameInfo, done: &Block<dyn Fn(*mut NSString)>) {
                let ask = Ask::Prompt { message: message.to_string(), default: default.map(|d| d.to_string()).unwrap_or_default() };
                match self.ask(self.from(frame), ask) {
                    Answer::Text(text) => {
                        let text = NSString::from_str(&text);
                        done.call((Retained::as_ptr(&text) as *mut NSString,));
                    }
                    _ => done.call((null_mut(),)),
                }
            }
        }
    );

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = NavIvars]
        #[name = "HailDialogsNavigationDelegate"]
        struct NavDelegate;

        impl NavDelegate {
            #[unsafe(method(respondsToSelector:))]
            fn responds_to_selector(&self, sel: Sel) -> bool {
                // SAFETY: as UiDelegate's.
                let own: bool = unsafe { msg_send![super(self), respondsToSelector: sel] };
                own || self.ivars().inner.as_ref().is_some_and(|i| i.respondsToSelector(sel))
            }

            #[unsafe(method(forwardingTargetForSelector:))]
            fn forwarding_target_for_selector(&self, _sel: Sel) -> *mut AnyObject {
                self.ivars().inner.as_ref().map_or(null_mut(), |i| Retained::as_ptr(i) as *mut AnyObject)
            }
        }

        unsafe impl NSObjectProtocol for NavDelegate {}

        unsafe impl WKNavigationDelegate for NavDelegate {
            #[unsafe(method(webView:didCommitNavigation:))]
            fn did_commit(&self, web_view: &WKWebView, navigation: Option<&WKNavigation>) {
                // The address is the new document's from here on.
                *self.ivars().ui.ivars().page.borrow_mut() = page_origin(web_view);
                // Implementing it here stops the forwarding, so pass it on by hand: wry runs its
                // pending scripts on it.
                if let Some(inner) = &self.ivars().inner {
                    let sel = objc2::sel!(webView:didCommitNavigation:);
                    if inner.respondsToSelector(sel) {
                        // SAFETY: the inner delegate implements this selector, with these arguments.
                        let _: () = unsafe { msg_send![&**inner, webView: web_view, didCommitNavigation: navigation] };
                    }
                }
            }

            #[unsafe(method(webView:didReceiveAuthenticationChallenge:completionHandler:))]
            fn challenge(&self, _web_view: &WKWebView, challenge: &NSURLAuthenticationChallenge, done: &Block<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>) {
                let space = challenge.protectionSpace();
                let protocol = space.protocol().map(|p| p.to_string()).unwrap_or_default();
                let server = super::login_server(&space.authenticationMethod().to_string(), space.isProxy(), &protocol, &space.host().to_string(), space.port());
                let Some(server) = server else {
                    done.call((NSURLSessionAuthChallengeDisposition::PerformDefaultHandling, null_mut()));
                    return;
                };
                // Named by the server that gets the password, as Safari does: whatever page asks, that's
                // who the user is trusting with it.
                let from = From::Site(crate::media::display(&server));
                let user = challenge.proposedCredential().and_then(|c| c.user()).map(|u| u.to_string()).unwrap_or_default();
                let ask = Ask::Login { user, retry: challenge.previousFailureCount() > 0, insecure: protocol != "https" || !space.receivesCredentialSecurely() };
                match self.ivars().ui.ask(from, ask) {
                    Answer::Login { user, password } => {
                        // Kept for this run only, as Safari does until you save it.
                        let credential = NSURLCredential::credentialWithUser_password_persistence(&NSString::from_str(&user), &NSString::from_str(&password), NSURLCredentialPersistence::ForSession);
                        done.call((NSURLSessionAuthChallengeDisposition::UseCredential, Retained::as_ptr(&credential) as *mut NSURLCredential));
                    }
                    // Without a login the site answers with its own error page (or status), as in Safari.
                    _ => done.call((NSURLSessionAuthChallengeDisposition::PerformDefaultHandling, null_mut())),
                }
            }
        }
    );

    fn page_origin(web_view: &WKWebView) -> Option<String> {
        // SAFETY: a property read on a live WKWebView, on the main thread.
        let url = unsafe { web_view.URL() }?;
        let url = url::Url::parse(&url.absoluteString()?.to_string()).ok()?;
        crate::media::origin(url.scheme(), url.host_str().unwrap_or(""), url.port().map_or(0, |p| p as isize))
    }

    impl UiDelegate {
        /// Who a frame's question comes from (`From`).
        fn from(&self, frame: &WKFrameInfo) -> From {
            // SAFETY: property reads on objects WebKit hands us, on the main thread.
            let o = unsafe { frame.securityOrigin() };
            let own = unsafe { crate::media::origin(&o.protocol().to_string(), &o.host().to_string(), o.port()) };
            super::from(own, unsafe { frame.isMainFrame() }, self.ivars().page.borrow().clone())
        }
    }

    const WIDTH: f64 = 260.0;
    const FIELD: f64 = 24.0;

    fn field(mtm: MainThreadMarker, secure: bool, value: &str, placeholder: &str, y: f64) -> Retained<NSTextField> {
        let frame = CGRect::new(CGPoint::new(0.0, y), CGSize::new(WIDTH, FIELD));
        let field: Retained<NSTextField> = if secure { Retained::into_super(NSSecureTextField::initWithFrame(mtm.alloc(), frame)) } else { NSTextField::initWithFrame(mtm.alloc(), frame) };
        field.setStringValue(&NSString::from_str(value));
        field.setPlaceholderString(Some(&NSString::from_str(placeholder)));
        field
    }

    /// The native question, an app-modal alert like media.rs's. None when it can't show.
    pub fn show(q: &Question) -> Option<Reply> {
        let mtm = MainThreadMarker::new()?;
        let _app = NSApplication::sharedApplication(mtm);
        let alert = NSAlert::new(mtm);
        let (title, detail) = super::texts(q);
        alert.setMessageText(&NSString::from_str(&title));
        alert.setInformativeText(&NSString::from_str(&detail));
        let (ok, cancel) = match q.ask {
            Ask::Alert { .. } => (tr("dialogs.ok"), None),
            Ask::Login { .. } => (tr("dialogs.log_in"), Some(tr("dialogs.cancel"))),
            _ => (tr("dialogs.ok"), Some(tr("dialogs.cancel"))),
        };
        alert.addButtonWithTitle(&NSString::from_str(ok));
        if let Some(cancel) = cancel {
            alert.addButtonWithTitle(&NSString::from_str(cancel)).setKeyEquivalent(&NSString::from_str("\u{1b}"));
        }
        let fields: Vec<Retained<NSTextField>> = match &q.ask {
            Ask::Prompt { default, .. } => vec![field(mtm, false, default, "", 0.0)],
            Ask::Login { user, .. } => vec![field(mtm, false, user, tr("dialogs.user"), FIELD + 8.0), field(mtm, true, "", tr("dialogs.password"), 0.0)],
            _ => Vec::new(),
        };
        if !fields.is_empty() {
            let height = fields.len() as f64 * (FIELD + 8.0) - 8.0;
            let box_ = NSView::initWithFrame(mtm.alloc(), CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(WIDTH, height)));
            for f in &fields {
                box_.addSubview(f);
            }
            if let [user, password] = &fields[..] {
                // SAFETY: both fields live in the same accessory view for as long as the alert.
                unsafe { user.setNextKeyView(Some(password)) };
            }
            alert.setAccessoryView(Some(&box_));
        }
        alert.setAlertStyle(NSAlertStyle::Informational);
        alert.setShowsSuppressionButton(q.offer_block);
        if let Some(b) = alert.suppressionButton() {
            b.setTitle(&NSString::from_str(tr("dialogs.block")));
        }
        alert.layout();
        // A login with its user name filled in starts on the password.
        let first = match (&q.ask, &fields[..]) {
            (Ask::Login { user, .. }, [_, password]) if !user.is_empty() => Some(password),
            (_, [first, ..]) => Some(first),
            _ => None,
        };
        if let Some(first) = first {
            alert.window().setInitialFirstResponder(Some(first));
        }
        let clicked_ok = alert.runModal() == 1000; // NSAlertFirstButtonReturn
        let block = alert.suppressionButton().is_some_and(|b| b.state() == NSControlStateValueOn);
        let value = |i: usize| fields.get(i).map(|f| f.stringValue().to_string()).unwrap_or_default();
        let answer = match (&q.ask, clicked_ok) {
            (Ask::Prompt { .. }, true) => Answer::Text(value(0)),
            (Ask::Login { .. }, true) => Answer::Login { user: value(0), password: value(1) },
            (_, ok) => Answer::Ok(ok),
        };
        Some(Reply { answer, block })
    }

    /// What a page's webview carries for this module; dropping it gives wry its delegates back.
    pub struct Hooks {
        view: Retained<WKWebView>,
        ui: Retained<UiDelegate>,
        nav: Retained<NavDelegate>,
    }

    impl Drop for Hooks {
        fn drop(&mut self) {
            // SAFETY: the webview holds its delegates weakly; give it wry's back before ours go.
            unsafe {
                self.view.setUIDelegate(self.ui.ivars().inner.as_deref());
                self.view.setNavigationDelegate(self.nav.ivars().inner.as_deref());
            }
        }
    }

    /// Puts the dialogs and the login question on a page's webview, in front of the delegates it has
    /// now. `show` asks the user (`show` above, or a test's stand-in).
    pub fn attach(wk: &WKWebView, show: Show) -> Option<Hooks> {
        let mtm = MainThreadMarker::new()?;
        // SAFETY: WebKit calls on the main thread; `Hooks` (kept next to the webview) retains the
        // delegates WebKit only holds weakly, and they retain the ones they pass calls on to.
        unsafe {
            let ui = mtm.alloc::<UiDelegate>().set_ivars(UiIvars { inner: wk.UIDelegate(), state: RefCell::default(), show, page: RefCell::new(page_origin(wk)) });
            let ui: Retained<UiDelegate> = msg_send![super(ui), init];
            let nav = mtm.alloc::<NavDelegate>().set_ivars(NavIvars { inner: wk.navigationDelegate(), ui: ui.clone() });
            let nav: Retained<NavDelegate> = msg_send![super(nav), init];
            wk.setUIDelegate(Some(ProtocolObject::from_ref(&*ui)));
            wk.setNavigationDelegate(Some(ProtocolObject::from_ref(&*nav)));
            Some(Hooks { view: objc2::Message::retain(wk), ui, nav })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(answer: Answer, block: bool) -> Option<Reply> {
        Some(Reply { answer, block })
    }

    #[test]
    fn the_first_question_offers_no_block_and_later_ones_do() {
        let mut state = PageState::default();
        let mut offered = Vec::new();
        for _ in 0..2 {
            answer(&mut state, From::Site("example.com".into()), Ask::Alert { message: "hi".into() }, |q| {
                offered.push(q.offer_block);
                reply(Answer::Ok(true), false)
            });
        }
        assert_eq!(offered, [false, true]);
    }

    #[test]
    fn a_blocked_page_gets_cancel_without_asking() {
        let mut state = PageState::default();
        let confirm = || Ask::Confirm { message: "Delete?".into() };
        assert_eq!(answer(&mut state, From::Site("a".into()), confirm(), |_| reply(Answer::Ok(true), true)), Answer::Ok(true), "the ticked answer still counts");
        let asked = std::cell::Cell::new(false);
        assert_eq!(
            answer(&mut state, From::Site("a".into()), confirm(), |_| {
                asked.set(true);
                reply(Answer::Ok(true), false)
            }),
            Answer::Ok(false)
        );
        assert!(!asked.get());
    }

    #[test]
    fn a_question_that_cannot_show_is_cancel_and_is_not_counted() {
        let mut state = PageState::default();
        assert_eq!(answer(&mut state, From::Site("a".into()), Ask::Prompt { message: "Name?".into(), default: String::new() }, |_| None), Answer::Ok(false));
        answer(&mut state, From::Site("a".into()), Ask::Alert { message: "x".into() }, |q| {
            assert!(!q.offer_block);
            reply(Answer::Ok(true), false)
        });
    }

    #[test]
    fn long_page_text_is_cut() {
        let mut state = PageState::default();
        answer(&mut state, From::Site("a".into()), Ask::Alert { message: "x".repeat(5000) }, |q| {
            let Ask::Alert { message } = &q.ask else { unreachable!() };
            assert_eq!(message.chars().count(), LONGEST + 1);
            assert!(message.ends_with('…'));
            reply(Answer::Ok(true), false)
        });
    }

    #[test]
    fn default_ports_match_webkit_origins() {
        assert_eq!(default_port("https", 443), 0);
        assert_eq!(default_port("http", 80), 0);
        assert_eq!(default_port("https", 8443), 8443);
        assert_eq!(default_port("http", 443), 443);
    }

    #[test]
    fn a_page_without_a_site_says_so_without_naming_one() {
        let q = |from: From| Question { from, ask: Ask::Alert { message: "hi".into() }, offer_block: false };
        assert_eq!(texts(&q(From::ThisPage)).0, tr("dialogs.this_page_says"));
        assert!(texts(&q(From::Site("example.com".into()))).0.contains("example.com"));
    }

    #[test]
    fn a_frame_without_a_site_is_named_by_the_page_around_it() {
        let site = |s: &str| Some(s.to_owned());
        assert_eq!(from(None, false, site("https://bank.example")), From::FrameIn("bank.example".into()), "a data: or sandboxed iframe");
        assert_eq!(from(None, true, None), From::ThisPage, "a local file");
        assert_eq!(from(site("https://ads.example"), false, site("https://bank.example")), From::Site("ads.example (on bank.example)".into()));
        assert_eq!(from(site("https://bank.example"), true, site("https://bank.example")), From::Site("bank.example".into()));
        // A page heading somewhere else is still itself until the new page commits; even if the
        // address it heads to were passed, the main frame names only its own site.
        assert_eq!(from(site("https://evil.example"), true, site("https://bank.example")), From::Site("evil.example".into()));
        let q = Question { from: From::FrameIn("bank.example".into()), ask: Ask::Alert { message: "hi".into() }, offer_block: false };
        let title = texts(&q).0;
        assert!(title.contains("bank.example") && title != tr("dialogs.this_page_says"), "{title}");
    }

    #[test]
    fn only_basic_and_digest_logins_from_web_servers_are_asked_about() {
        let basic = "NSURLAuthenticationMethodHTTPBasic";
        assert_eq!(login_server(basic, false, "https", "api.example.com", 443), Some("https://api.example.com".into()));
        assert_eq!(login_server("NSURLAuthenticationMethodHTTPDigest", false, "http", "intra.example", 8080), Some("http://intra.example:8080".into()));
        for other in ["NSURLAuthenticationMethodServerTrust", "NSURLAuthenticationMethodClientCertificate", "NSURLAuthenticationMethodNTLM", "NSURLAuthenticationMethodNegotiate", "NSURLAuthenticationMethodDefault"] {
            assert_eq!(login_server(other, false, "https", "api.example.com", 443), None, "{other}");
        }
        assert_eq!(login_server(basic, true, "https", "proxy.example", 3128), None, "a proxy's login");
        assert_eq!(login_server(basic, false, "ftp", "files.example", 21), None);
    }

    #[test]
    fn a_question_is_turned_away_while_another_is_up() {
        let mut first = PageState::default();
        let mut second = PageState::default();
        let mut nested = None;
        answer(&mut first, From::Site("bank.example".into()), Ask::Login { user: String::new(), retry: false, insecure: false }, |_| {
            nested = Some(answer(&mut second, From::Site("evil.example".into()), Ask::Prompt { message: "Password?".into(), default: String::new() }, |_| panic!("shown over the login")));
            reply(Answer::Ok(false), false)
        });
        assert_eq!(nested, Some(Answer::Ok(false)));
        let mut shown = false;
        answer(&mut second, From::Site("evil.example".into()), Ask::Alert { message: "hi".into() }, |_| {
            shown = true;
            reply(Answer::Ok(true), false)
        });
        assert!(shown, "asks again once the first is answered");
    }

    #[test]
    fn login_text_names_the_site_and_warns_about_plain_http() {
        let q = |retry, insecure| Question { from: From::Site("api.example.com".into()), ask: Ask::Login { user: String::new(), retry, insecure }, offer_block: false };
        let (title, detail) = texts(&q(false, false));
        assert!(title.contains("api.example.com"), "{title}");
        assert_eq!(detail, tr("dialogs.login_secure"));
        let (_, detail) = texts(&q(true, true));
        assert!(detail.starts_with(tr("dialogs.login_retry")) && detail.ends_with(tr("dialogs.login_insecure")), "{detail}");
    }
}
