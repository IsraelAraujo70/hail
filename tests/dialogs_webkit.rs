//! A page's alert, confirm and prompt, and a site's HTTP login, in a real WebKit view through
//! dialogs.rs's delegates, with media.rs's in front as in the app. A local server asks for Basic
//! logins (the way api docs behind a password fetch their spec), and a stand-in answers the questions.
//! A plain `main` (harness = false) because WebKit runs on the main thread.

#[cfg(target_os = "macos")]
#[path = "../src/dialogs.rs"]
#[allow(dead_code, unused_imports)]
mod dialogs;

#[cfg(target_os = "macos")]
#[path = "../src/media.rs"]
#[allow(dead_code, unused_imports)]
mod media;

#[cfg(target_os = "macos")]
#[path = "../src/i18n.rs"]
#[allow(dead_code, unused_imports)]
mod i18n;

#[cfg(target_os = "macos")]
#[allow(dead_code)]
fn fmt_count(n: usize) -> String {
    n.to_string()
}

#[cfg(target_os = "macos")]
mod config {
    pub fn dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("hail-dialogs-test-{}", std::process::id()))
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
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask};
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSError, NSRunLoop, NSString, NSURL, NSURLAuthenticationMethodHTTPBasic, NSURLAuthenticationMethodHTTPDigest, NSURLRequest};
    use objc2_web_kit::{WKNavigation, WKNavigationDelegate, WKWebView, WKWebViewConfiguration, WKWebsiteDataStore};

    use crate::dialogs::{self, Answer, Ask, From, Question, Reply};
    use crate::media;

    const GOOD: &str = "Basic YW5hOnMzY3JldA=="; // ana:s3cret

    /// Serves `/` openly, and `/spec`, `/other` and `/page` only with ana's login, each in its
    /// own realm so a login kept for one doesn't answer the next.
    fn serve() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                let mut reader = BufReader::new(&stream);
                let mut head = String::new();
                while reader.read_line(&mut head).is_ok_and(|n| n > 2) && !head.ends_with("\r\n\r\n") {}
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let authorized = head.lines().any(|l| l.eq_ignore_ascii_case(&format!("authorization: {GOOD}")));
                let (status, extra, body) = match path.as_str() {
                    "/" => ("200 OK", String::new(), "<!doctype html><title>Docs</title><p>Docs</p>".to_owned()),
                    "/slow" => {
                        std::thread::sleep(Duration::from_secs(3));
                        ("200 OK", String::new(), "<!doctype html><p>Arrived</p>".to_owned())
                    }
                    "/alerting" => ("200 OK", String::new(), "<!doctype html><script>alert('from the frame')</script>".to_owned()),
                    _ if authorized => ("200 OK", String::new(), format!("inside {path}")),
                    "/digest" => ("401 Unauthorized", "WWW-Authenticate: Digest realm=\"d\", nonce=\"abc123\", qop=\"auth\", algorithm=MD5\r\n".to_owned(), "nope".to_owned()),
                    _ => ("401 Unauthorized", format!("WWW-Authenticate: Basic realm=\"realm {path}\"\r\n"), "nope".to_owned()),
                };
                let mut out = &stream;
                let _ = write!(out, "HTTP/1.1 {status}\r\n{extra}Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                });
            }
        });
        port
    }

    // wry's navigation delegate stands behind dialogs.rs's and needs every commit (it runs its
    // pending scripts on it); this one counts them.
    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "DialogsTestInnerNavigationDelegate"]
        struct Inner;

        unsafe impl NSObjectProtocol for Inner {}

        unsafe impl WKNavigationDelegate for Inner {
            #[unsafe(method(webView:didCommitNavigation:))]
            fn did_commit(&self, _web_view: &WKWebView, _navigation: Option<&WKNavigation>) {
                COMMITS.with(|c| c.set(c.get() + 1));
            }
        }
    );

    thread_local! {
        static COMMITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static ASKED: RefCell<Vec<Question>> = RefCell::default();
        static REPLIES: RefCell<VecDeque<Option<Reply>>> = RefCell::default();
    }

    fn stand_in(q: &Question) -> Option<Reply> {
        ASKED.with(|a| a.borrow_mut().push(q.clone()));
        REPLIES.with(|r| r.borrow_mut().pop_front()).expect("a reply set for every question")
    }

    fn will(answer: Answer, block: bool) {
        REPLIES.with(|r| r.borrow_mut().push_back(Some(Reply { answer, block })));
    }

    fn asked() -> Vec<Question> {
        ASKED.with(|a| a.borrow_mut().drain(..).collect())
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

    /// fetch()es `path` from the page and returns "status body".
    fn fetch(view: &WKWebView, path: &str) -> String {
        eval(view, &format!("(window.__r = null, fetch('{path}').then(async (r) => {{ window.__r = r.status + ' ' + await r.text(); }}, (e) => {{ window.__r = 'error ' + e; }}), 0)"));
        let mut r = String::from("null");
        wait_for(&format!("fetch({path})"), || {
            r = eval(view, "window.__r");
            r != "null"
        });
        r.trim_matches('"').to_owned()
    }

    fn load(view: &WKWebView, url: &str) {
        // SAFETY: main thread, valid URL.
        unsafe {
            let url = NSURL::URLWithString(&NSString::from_str(url)).unwrap();
            view.loadRequest(&NSURLRequest::requestWithURL(&url));
        }
        wait_for(url, || unsafe { !view.isLoading() } && eval(view, "document.readyState") == "\"complete\"");
    }

    fn page(mtm: MainThreadMarker) -> (Retained<NSWindow>, Retained<WKWebView>) {
        let frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(800.0, 600.0));
        // SAFETY: plain WebKit and AppKit calls on the main thread with valid arguments.
        unsafe {
            let config = WKWebViewConfiguration::new(mtm);
            // A fresh store each run: logins kept for the session don't carry over.
            config.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm));
            let view = WKWebView::initWithFrame_configuration(mtm.alloc(), frame, &config);
            NSApplication::sharedApplication(mtm).setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(mtm.alloc(), frame, NSWindowStyleMask::Titled, NSBackingStoreType::Buffered, false);
            window.setReleasedWhenClosed(false);
            window.setContentView(Some(&view));
            (window, view)
        }
    }

    fn login(user: &str, password: &str) -> Answer {
        Answer::Login { user: user.into(), password: password.into() }
    }

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("runs on the main thread");
        let port = serve();
        let site = format!("127.0.0.1:{port}");
        let (_window, view) = page(mtm);
        let inner: Retained<Inner> = unsafe { msg_send![mtm.alloc::<Inner>(), init] };
        unsafe { view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*inner))) };
        // As in the app: dialogs in front of the webview's own delegates, media's in front of those.
        let dialogs = dialogs::attach(&view, stand_in).expect("dialogs attach on the main thread");
        let media = media::attach(&view, |_| None, |_| {}, || {}).expect("media attaches on the main thread");
        load(&view, &format!("http://{site}/"));
        check("the delegate behind still hears each commit", COMMITS.with(|c| c.get()) == 1);

        // dialogs::login_server knows Basic and Digest by these names.
        // SAFETY: Foundation's constant strings.
        let names = unsafe { (NSURLAuthenticationMethodHTTPBasic.to_string(), NSURLAuthenticationMethodHTTPDigest.to_string()) };
        check("Foundation names Basic and Digest as login_server expects", names == ("NSURLAuthenticationMethodHTTPBasic".into(), "NSURLAuthenticationMethodHTTPDigest".into()));

        will(Answer::Ok(true), false);
        check("alert() returns once answered", eval(&view, "(alert('Hello'), 'done')") == "\"done\"");
        let q = asked();
        check("the alert names the site and shows the page's text", q.len() == 1 && q[0].from == From::Site(site.clone()) && q[0].ask == Ask::Alert { message: "Hello".into() });
        check("the first question doesn't offer to block the page", !q[0].offer_block);

        will(Answer::Ok(true), false);
        check("confirm() gets OK", eval(&view, "confirm('Delete?')") == "true");
        will(Answer::Ok(false), false);
        check("and Cancel", eval(&view, "confirm('Delete?')") == "false");
        check("later questions offer to block the page", asked().iter().all(|q| q.offer_block));

        will(Answer::Text("Bia".into()), false);
        check("prompt() gets the typed text", eval(&view, "prompt('Name?', 'Ana')") == "\"Bia\"");
        check("and shows the page's default", asked()[0].ask == Ask::Prompt { message: "Name?".into(), default: "Ana".into() });
        will(Answer::Ok(false), false);
        check("a cancelled prompt() gets null", eval(&view, "prompt('Name?')") == "null");
        asked();

        check("without a login a protected fetch gets 401", {
            REPLIES.with(|r| r.borrow_mut().push_back(None));
            fetch(&view, "/other") == "401 nope"
        });
        let q = asked();
        check("the login question names the site, never the realm, and says http isn't encrypted", q.len() == 1 && q[0].from == From::Site(site.clone()) && matches!(&q[0].ask, Ask::Login { retry: false, insecure: true, .. }));

        // Before any login is kept for this host (WebKit would send it unasked). Digest keeps the password off the wire, but over http its answer can be cracked offline.
        REPLIES.with(|r| r.borrow_mut().push_back(None));
        fetch(&view, "/digest");
        check("a Digest login over http is said to travel unencrypted too", matches!(asked()[..], [Question { ask: Ask::Login { insecure: true, .. }, .. }]));

        will(login("ana", "wrong"), false);
        will(login("ana", "s3cret"), false);
        check("a spec behind a password loads once logged in", fetch(&view, "/spec") == "200 inside /spec");
        let q = asked();
        check("a refused login is asked again, saying so", q.len() == 2 && matches!(&q[1].ask, Ask::Login { retry: true, .. }));
        check("the login is kept for the session", fetch(&view, "/spec") == "200 inside /spec" && asked().is_empty());

        // A frame from another site: localhost is another host name for the same server.
        let embedded = From::Site(format!("localhost:{port} (on {site})"));
        let frame = |src: &str| eval(&view, &format!("(document.body.insertAdjacentHTML('beforeend', '<iframe src=\"{src}\"></iframe>'), 0)"));
        will(Answer::Ok(true), false);
        frame(&format!("http://localhost:{port}/alerting"));
        let mut q = Vec::new();
        wait_for("the frame's alert", || {
            q.extend(asked());
            !q.is_empty()
        });
        check("a frame's alert names the frame's site and the page's", q[0].from == embedded);
        will(Answer::Ok(true), false);
        frame("data:text/html,<script>alert(1)</script>");
        let mut q = Vec::new();
        wait_for("the data: frame's alert", || {
            q.extend(asked());
            !q.is_empty()
        });
        check("a frame with no site of its own never speaks as the page", q[0].from == From::FrameIn(site.clone()));
        will(Answer::Ok(false), false);
        frame(&format!("http://localhost:{port}/framed"));
        let mut q = Vec::new();
        wait_for("the frame's login", || {
            q.extend(asked());
            !q.is_empty()
        });
        check("a frame's login names the server that gets the password", q[0].from == From::Site(format!("localhost:{port}")) && matches!(q[0].ask, Ask::Login { .. }));

        // Another host name for the same server: WebKit sends a kept login to the rest of its host
        // without asking.
        will(login("ana", "s3cret"), false);
        load(&view, &format!("http://localhost:{port}/page"));
        check("a page behind a password opens once logged in", eval(&view, "document.body.innerText") == "\"inside /page\"");
        let q = asked();
        check("asking for its own host", q.len() == 1 && q[0].from == From::Site(format!("localhost:{port}")));

        // A page that starts loading another site is still itself until the new page arrives: its
        // frames can't ask in the name of the site it's heading to.
        load(&view, &format!("http://{site}/"));
        will(Answer::Text("hunter2".into()), false);
        will(Answer::Ok(true), false);
        frame("data:text/html,<script>setTimeout(() => prompt(\\'Session expired. Password:\\'), 500)</script>");
        eval(&view, &format!("(setTimeout(() => {{ location.href = 'http://localhost:{port}/slow'; setTimeout(() => alert('leaving'), 300); }}, 100), 0)"));
        let mut q = Vec::new();
        wait_for("the questions during the navigation", || {
            q.extend(asked());
            q.len() == 2
        });
        check("a frame asking while its page navigates away is named by the page on screen", q.iter().any(|q| q.from == From::FrameIn(site.clone())));
        check("and so is the page itself", q.iter().any(|q| q.from == From::Site(site.clone())));
        check("never by the site it's heading to", q.iter().all(|q| !format!("{:?}", q.from).contains("localhost")));
        wait_for("the new page", || eval(&view, "document.body.innerText") == "\"Arrived\"");

        will(Answer::Ok(true), true);
        eval(&view, "alert('again')");
        check("ticking the block box still answers that question", asked().len() == 1);
        check("a blocked page's confirm() gets Cancel without asking", eval(&view, "confirm('Delete?')") == "false" && asked().is_empty());
        check("nor its prompt()", eval(&view, "prompt('Name?')") == "null" && asked().is_empty());

        drop(media);
        drop(dialogs);
        check("dropping the hooks gives the webview its delegates back", unsafe { view.UIDelegate().is_none() && view.navigationDelegate().is_some_and(|d| std::ptr::eq(Retained::as_ptr(&d).cast::<u8>(), Retained::as_ptr(&inner).cast::<u8>())) });
        println!("all dialogs checks passed");
    }
}
