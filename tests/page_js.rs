//! page.js in a real WebKit view: the assistant's cursor, ring and glow never reach the page
//! snapshot, never take a click, and never look like a DOM change to the page. Also
//! no_passkeys.js, which a build without Apple's passkey entitlement runs in every page. A plain `main`
//! (harness = false) because WebKit runs on the main thread; the view is never put in a window, so
//! nothing shows on screen or takes focus.

#[cfg(target_os = "macos")]
fn main() {
    webkit::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
mod webkit {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSError, NSRunLoop, NSString, NSURL};
    use objc2_web_kit::{WKUserScript, WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration};
    use serde_json::Value;

    const PAGE_JS: &str = include_str!("../src/page.js");
    const NO_PASSKEYS: &str = include_str!("../src/no_passkeys.js");
    const LOGIN_CAPTURE: &str = include_str!("../src/login_capture.js");

    /// A page that fights back: its stylesheet tries to make everything clickable and on top.
    const FIXTURE: &str = r##"<!doctype html><html><head><meta charset="utf-8"><title>Fixture</title>
<style>
  * { pointer-events: auto !important; }
  html > * { z-index: 3 !important; position: relative; }
  body { margin: 0; font: 14px -apple-system; }
  header { display: flex; gap: 12px; padding: 12px; }
  main { padding: 12px; height: 1400px; }
  button, input { font: inherit; padding: 6px 10px; }
</style></head><body>
<header><button id="signin">Sign in</button><a href="#about">About</a></header>
<main>
  <p>Welcome aboard. This page has a form.</p>
  <label for="email">Email</label> <input id="email" type="email">
  <label for="pw">Password</label> <input id="pw" type="password">
  <button id="go" style="border-radius: 14px">Continue</button>
</main>
</body></html>"##;

    struct Page {
        view: Retained<WKWebView>,
    }

    fn spin(secs: f64) {
        // SAFETY: the main thread's run loop, from the main thread.
        unsafe { NSRunLoop::currentRunLoop().runMode_beforeDate(NSDefaultRunLoopMode, &NSDate::dateWithTimeIntervalSinceNow(secs)) };
    }

    impl Page {
        fn load(mtm: MainThreadMarker, html: &str) -> Page {
            Page::load_with(mtm, html, None)
        }

        /// Loads `html`, running `start_js` at document start in every frame first, as wry's
        /// initialization scripts do.
        fn load_with(mtm: MainThreadMarker, html: &str, start_js: Option<&str>) -> Page {
            let frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(900.0, 700.0));
            // SAFETY: plain WebKit calls on the main thread with valid arguments.
            let view = unsafe {
                let config = WKWebViewConfiguration::new(mtm);
                if let Some(js) = start_js {
                    let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(mtm.alloc(), &NSString::from_str(js), WKUserScriptInjectionTime::AtDocumentStart, false);
                    config.userContentController().addUserScript(&script);
                }
                let view = WKWebView::initWithFrame_configuration(mtm.alloc(), frame, &config);
                view.loadHTMLString_baseURL(&NSString::from_str(html), NSURL::URLWithString(&NSString::from_str("https://fixture.test/")).as_deref());
                view
            };
            let page = Page { view };
            let start = Instant::now();
            // SAFETY: as above.
            while unsafe { page.view.isLoading() } || page.eval("document.readyState") != "complete" {
                assert!(start.elapsed() < Duration::from_secs(20), "the fixture never finished loading");
                spin(0.02);
            }
            page
        }

        /// Runs `expr` with the page helpers, wrapped as `agent::wrap` does, and returns its value.
        fn eval(&self, expr: &str) -> Value {
            let js = format!("JSON.stringify((function(){{try{{{PAGE_JS}\nreturn ({expr});}}catch(e){{return {{__error: String(e && e.message || e)}};}}}})())");
            let out: Rc<RefCell<Option<Result<String, String>>>> = Rc::default();
            let slot = out.clone();
            let done = RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
                // SAFETY: WebKit hands back a live object (or null) for the duration of the call.
                let text = unsafe { value.as_ref() }.and_then(|v| v.downcast_ref::<NSString>()).map(|s| s.to_string());
                let err = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                *slot.borrow_mut() = Some(match (text, err) {
                    (Some(t), _) => Ok(t),
                    (None, Some(e)) => Err(e),
                    (None, None) => Ok("null".into()),
                });
            });
            // SAFETY: main thread; the block outlives the call (WebKit retains it).
            unsafe { self.view.evaluateJavaScript_completionHandler(&NSString::from_str(&js), Some(&done)) };
            let start = Instant::now();
            loop {
                if let Some(r) = out.borrow_mut().take() {
                    let v: Value = serde_json::from_str(&r.unwrap_or_else(|e| panic!("{expr}: {e}"))).unwrap();
                    assert!(v.get("__error").is_none(), "{expr} threw: {}", v["__error"]);
                    return v;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "{expr} never answered");
                spin(0.01);
            }
        }
    }

    impl Page {
        /// Waits for the promise `expr` evaluates to: `{"v": value}`, or `{"e": error}`.
        fn resolve(&self, expr: &str) -> Value {
            self.eval(&format!("(window.__vbDone = null, Promise.resolve().then(() => {expr}).then((v) => (window.__vbDone = {{ v }}), (e) => (window.__vbDone = {{ e: String(e) }})), 0)"));
            let start = Instant::now();
            loop {
                let done = self.eval("window.__vbDone");
                if !done.is_null() {
                    return done;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "{expr} never settled");
                spin(0.01);
            }
        }
    }

    fn check(what: &str, ok: bool) {
        assert!(ok, "FAILED: {what}");
        println!("ok - {what}");
    }

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("runs on the main thread");
        let page = Page::load(mtm, FIXTURE);
        page.eval("(document.getElementById('pw').value = 'hunter2', 0)");

        let before = page.eval("snapshot()");
        let signin = page.eval("window.__vbEls.findIndex((e) => e.id === 'signin')").as_i64().unwrap();
        let go = page.eval("window.__vbEls.findIndex((e) => e.id === 'go')").as_i64().unwrap();
        check("the fixture lists its controls", signin >= 0 && go >= 0 && before["elements"].as_array().unwrap().len() >= 5);

        let wait = page.eval(&format!("aim({signin})")).as_i64().unwrap();
        check("aiming waits for the glide (200 to 320 ms, or 120 ms with Reduce Motion)", (200..=320).contains(&wait) || wait == 120);
        check("the overlay is in the page", page.eval("document.querySelectorAll('vb-assistant').length") == 1);
        check("the glow is on", page.eval("window.__vbHands.glow.classList.contains('on')") == true);
        check("with no persona color, the cursor keeps the default fill", page.eval("window.__vbHands.cursor.children[0].getAttribute('fill')") == "#5b5cff");

        page.eval(&format!("aim({signin}, '#62ba46')"));
        check("a persona color tints the cursor fill", page.eval("window.__vbHands.cursor.children[0].getAttribute('fill')") == "#62ba46");
        check("and the glow shadow uses the persona RGB", page.eval("window.__vbHands.glow.style.boxShadow.includes('98, 186, 70') || window.__vbHands.glow.style.boxShadow.includes('98,186,70')") == true);
        check("and the ring shadow uses the persona RGB", page.eval("window.__vbHands.ring.style.boxShadow.includes('98, 186, 70') || window.__vbHands.ring.style.boxShadow.includes('98,186,70')") == true);
        page.eval(&format!("aim({signin})"));
        check("omitting color restores the default cursor fill", page.eval("window.__vbHands.cursor.children[0].getAttribute('fill')") == "#5b5cff");

        let during = page.eval("snapshot()");
        check("the snapshot lists the same elements with the cursor over one", during["elements"] == before["elements"]);
        check("the snapshot reads the same text", during["text"] == before["text"]);
        check("the snapshot never mentions the overlay", !during.to_string().to_lowercase().contains("vb-assistant"));
        let shown = during.to_string();
        check("a password stays out of the snapshot", shown.contains(r#"input[password] \"Password\" filled"#) && !shown.contains("hunter2"));

        let hit = |sel: &str| page.eval(&format!("(() => {{ const b = document.querySelector('{sel}'); const r = b.getBoundingClientRect(); return document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2) === b; }})()"));
        check("a click under the cursor lands on the page's button", hit("#signin") == true);
        check("a click inside the ring lands on the page's button", page.eval(&format!("aim({go})")).as_i64().unwrap() > 0 && hit("#go") == true);
        // clientWidth/Height, not innerWidth/Height: with a mouse plugged in (CI) macOS shows a fixed
        // scroll bar, and a point on it hits no element at all.
        let (w, h) = ("document.documentElement.clientWidth", "document.documentElement.clientHeight");
        for (x, y) in [("1".to_owned(), "1".to_owned()), (format!("{w} - 2"), format!("{h} / 2")), (format!("{w} / 2"), format!("{h} - 2"))] {
            check(&format!("a click on the glowing edge ({x}, {y}) reaches the page"), page.eval(&format!("document.elementFromPoint({x}, {y}).tagName !== 'VB-ASSISTANT'")) == true);
        }
        check("the page's stylesheet can't make the overlay clickable", page.eval("getComputedStyle(document.querySelector('vb-assistant')).pointerEvents") == "none");

        let changed = page.eval("window.__vbLastChange");
        page.eval(&format!("aim({signin})"));
        spin(0.4);
        check("moving the cursor isn't a DOM change to the page", page.eval("window.__vbLastChange") == changed);

        check("the assistant's own click doesn't count as you taking over", page.eval(&format!("click({signin})")) == r#"clicked "Sign in""#);
        page.eval("(document.body.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true })), 0)");
        check("nor does a key event the page's script makes", page.eval(&format!("aim({go})")).as_i64().unwrap() > 0);

        // A real click (isTrusted) can't be made from script; the live run covers it. Its effect:
        page.eval("(window.__vbHands.tookOver = true, 0)");
        check("after you take over, the next action is refused", page.eval(&format!("aim({go})")) == -1);
        check("and the agent can see it between steps", page.eval("tookOver()") == true);
        check("release puts the hands down", page.eval("window.__vbRelease()") == "released" && page.eval("window.__vbHands.glow.classList.contains('on')") == false);
        check("and forgets you took over", page.eval("tookOver()") == false);
        check("and the next request starts fresh", page.eval(&format!("aim({go})")).as_i64().unwrap() > 0);
        page.eval("release()");
        check("the page still has one overlay", page.eval("document.querySelectorAll('vb-assistant').length") == 1);

        // A framework re-rendering <html> drops the overlay after you took over.
        page.eval(&format!("aim({go})"));
        page.eval("(window.__vbHands.tookOver = true, document.querySelector('vb-assistant').remove(), 0)");
        check("you taking over outlives the page dropping the overlay", page.eval(&format!("aim({go})")) == -1);
        page.eval("release()");

        // A page that broke the animation APIs still gets its click and its text: first animate()
        // alone (so the glide and the press do call it), then matchMedia too.
        let email = page.eval("window.__vbEls.findIndex((e) => e.id === 'email')").as_i64().unwrap();
        for (broken, setup) in [
            ("animate", "(Element.prototype.animate = () => { throw new Error('nope'); }, window.matchMedia = () => ({ matches: false }), 0)"),
            ("animate and matchMedia", "(window.matchMedia = undefined, 0)"),
        ] {
            page.eval(setup);
            check(&format!("aiming still answers when the page broke {broken}"), page.eval(&format!("aim({go})")).as_i64().unwrap() >= 0);
            check("the click still lands there", page.eval(&format!("click({go})")) == r#"clicked "Continue""#);
            check("and so does typing", page.eval(&format!("typeText({email}, 'a@b.c', false)")) == "Email: a@b.c");
            page.eval("release()");
        }

        // A strict style CSP (no 'unsafe-inline') blocks <style> elements, the overlay's included.
        let strict = FIXTURE.replace(r#"<meta charset="utf-8">"#, r#"<meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="style-src 'nonce-abc'">"#);
        let csp = Page::load(mtm, &strict);
        let first = csp.eval("snapshot().elements.length");
        check("the CSP page lists its controls", first.as_i64().unwrap() >= 5);
        csp.eval("aim(0)");
        check("under a strict CSP the cursor stays cursor-sized", csp.eval("window.__vbHands.cursor.getBoundingClientRect().width <= 30") == true);
        check("and the edge still glows", csp.eval("getComputedStyle(window.__vbHands.glow).boxShadow !== 'none'") == true);
        check("and the page's elements are all still there", csp.eval("snapshot().elements.length") == first);
        println!("page.js: all checks passed");

        passkeys(mtm);
        login_capture(mtm);
        chosen(mtm);
    }

    /// jQuery Chosen (static + AJAX) and Bootstrap-style stock forms in a real WKWebView:
    /// hidden `<select>`, `<a class="chosen-single" tabindex="-1">`, `li.active-result` options,
    /// broken `<label for>`, `.add-on` prepends, preserve checkboxes and offscreen submit buttons.
    fn chosen(mtm: MainThreadMarker) {
        const CHOSEN_HTML: &str = r##"<!doctype html><html><head><meta charset="utf-8"><title>Stock Add</title>
<style>
  body { margin: 0; font: 13px -apple-system; padding: 12px; }
  .control-group { margin-bottom: 12px; }
  .spacer { height: 800px; }
  .chosen-container { display: inline-block; position: relative; width: 280px; }
  .chosen-single { display: block; height: 26px; line-height: 24px; border: 1px solid #aaa; padding: 0 8px; }
  .chosen-drop { position: absolute; top: 100%; left: -9000px; width: 100%; background: #fff; border: 1px solid #999; z-index: 1060; }
  .chosen-container.chosen-with-drop .chosen-drop { left: 0; }
  .chosen-results { max-height: 80px; overflow: hidden auto; margin: 0; padding: 0; }
  .chosen-results li { list-style: none; padding: 6px; }
  .chosen-results li.active-result { display: list-item; }
  .chosen-results li.no-results { display: none; }
  .chosen-search input { width: 95%; height: 22px; }
</style></head><body>
<form id="f" onsubmit="event.preventDefault(); window.__saved = { title: document.getElementById('title').value, grade: document.getElementById('grade').value, price: document.getElementById('price').value };">
  <div class="control-group">
    <label class="control-label" for="stock_input_* title_code">* Title Code</label>
    <div class="controls">
      <input class="control-preserve" type="checkbox">
      <select id="title" name="title_code" class="chosen-ajax" style="display:none"><option value=""></option></select>
      <div class="chosen-container chosen-container-single" id="title_chosen">
        <a class="chosen-single chosen-default" tabindex="-1"><span>Select an Option</span></a>
        <div class="chosen-drop">
          <div class="chosen-search"><input type="text"></div>
          <ul class="chosen-results"><li class="no-results">No results match</li></ul>
        </div>
      </div>
    </div>
  </div>
  <div class="spacer"></div>
  <div class="control-group">
    <label class="control-label" for="grade">* Grade</label>
    <div class="controls">
      <select id="grade" name="grade_id" class="chosen" style="display:none">
        <option value=""></option><option value="98">9.8 (NM/M)</option><option value="65">6.5 (FN+)</option>
      </select>
      <div class="chosen-container chosen-container-single" id="grade_chosen">
        <a class="chosen-single chosen-default" tabindex="-1"><span>Select an Option</span></a>
        <div class="chosen-drop"><div class="chosen-search"><input type="text"></div><ul class="chosen-results"></ul></div>
      </div>
    </div>
  </div>
  <div class="control-group">
    <label class="control-label" for="stock_input_* Price">* Price</label>
    <div class="controls">
      <span class="input-prepend"><span class="add-on">List $</span><input id="price" name="list_price" type="text"></span>
      <span class="input-prepend"><span class="add-on">Disc. Price</span><input id="disc" name="discount_price" type="text" readonly></span>
    </div>
  </div>
  <div class="form-actions"><button type="submit" name="save_new">Save &amp; New</button></div>
</form>
<script>
const tc = document.getElementById('title_chosen');
const ts = document.getElementById('title');
const ti = tc.querySelector('.chosen-search input');
const tr = tc.querySelector('.chosen-results');
tc.querySelector('.chosen-single').addEventListener('mousedown', () => tc.classList.add('chosen-with-drop'));
ti.addEventListener('keyup', () => {
  const q = ti.value.trim().toUpperCase();
  ti.style.background = 'transparent url("/img/loading.gif") no-repeat right 3px';
  window.__finishAjax = () => {
    ti.style.background = '';
    tr.innerHTML = '';
    if (q === 'FN012') {
      ts.innerHTML = '<option value=""></option><option value="42">FN012 - Fantastic Four</option>';
      tr.innerHTML = '<li class="active-result" data-v="42">FN012 - Fantastic Four</li>';
    } else if (q === 'FAN') {
      tr.innerHTML = '<li class="active-result" data-v="1">FAN1</li><li class="active-result" data-v="2">FAN2</li><li class="active-result" data-v="3">FAN3</li><li class="active-result" data-v="4">FAN4</li>';
    } else {
      tr.innerHTML = '<li class="no-results" style="display:list-item">No results match "' + q + '"</li>';
    }
  };
});
tr.addEventListener('mouseup', (e) => {
  const li = e.target.closest('li.active-result');
  if (!li) return;
  ts.value = li.dataset.v;
  const a = tc.querySelector('.chosen-single');
  a.classList.remove('chosen-default');
  a.querySelector('span').textContent = li.textContent;
  tc.classList.remove('chosen-with-drop');
});
</script></body></html>"##;
        let page = Page::load(mtm, CHOSEN_HTML);
        let snap = page.eval("snapshot()");
        let els: Vec<String> = snap["elements"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
        let find = |list: &[String], needle: &str| list.iter().position(|e| e.contains(needle));

        let title = find(&els, r#"dropdown-search "Title Code" empty"#);
        let grade = find(&els, r#"dropdown "Grade" empty options: 9.8 (NM/M) | 6.5 (FN+)"#);
        let price = find(&els, r#"input[text] "Price List $" empty"#);
        let disc = find(&els, r#"input[text] "Disc. Price" empty readonly"#);
        let save = find(&els, r#"button "Save & New""#);
        check("Chosen AJAX field surfaces with broken-for group label", title.is_some());
        check("preserve checkbox is labeled and doesn't steal Title Code", find(&els, r#"input[checkbox] "Preserve Title Code""#).is_some());
        check("below-the-fold static Chosen, Price add-on, readonly and Save & New surface", grade.is_some() && price.is_some() && disc.is_some() && save.is_some());

        page.eval(&format!("typeText({}, 'FN012', false)", title.unwrap()));
        check("pageState detects chosen-ajax loading background", page.eval("pageState().searching") == true);
        page.eval("(window.__finishAjax(), 0)");
        check("pageState clears once chosen-ajax finishes", page.eval("pageState().searching") == false);

        let snap2 = page.eval("snapshot()");
        let els2: Vec<String> = snap2["elements"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
        let opt = find(&els2, r#"option "FN012 - Fantastic Four""#);
        check("open Chosen option appears in snapshot", opt.is_some());
        page.eval(&format!("click({})", opt.unwrap()));

        let snap3 = page.eval("snapshot()");
        let els3: Vec<String> = snap3["elements"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
        check("selected Chosen value shows up", find(&els3, r#"dropdown-search "Title Code" value="FN012 - Fantastic Four""#).is_some());

        // Scrolled-out options inside a short max-height Chosen list still surface.
        page.eval(&format!("typeText({}, 'FAN', false)", find(&els3, r#"dropdown-search "Title Code""#).unwrap()));
        page.eval("(window.__finishAjax(), 0)");
        let snap4 = page.eval("snapshot()");
        let els4: Vec<String> = snap4["elements"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
        check("options below Chosen's max-height scroll fold still appear", find(&els4, r#"option "FAN4""#).is_some());

        // No results surfaces in notes.
        page.eval(&format!("typeText({}, 'ZZZZ', false)", find(&els4, r#"dropdown-search-box "Title Code""#).unwrap()));
        page.eval("(window.__finishAjax(), 0)");
        let snap5 = page.eval("snapshot()");
        check("Chosen no-results message surfaces in notes", snap5["notes"].to_string().contains("No results match"));

        // Fill static Chosen, Price and click off-viewport Save & New.
        let snap6 = page.eval("snapshot()");
        let els6: Vec<String> = snap6["elements"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
        page.eval(&format!("typeText({}, '6.5', false)", find(&els6, r#"dropdown "Grade""#).unwrap()));
        page.eval(&format!("typeText({}, '48', false)", find(&els6, r#"input[text] "Price List $""#).unwrap()));
        page.eval(&format!("click({})", find(&els6, r#"button "Save & New""#).unwrap()));
        let saved = page.eval("window.__saved");
        check("full Chosen stock form submits expected values", saved["title"] == "42" && saved["grade"] == "65" && saved["price"] == "48");
        println!("chosen: all checks passed");
    }

    /// `login_capture.js` in a real WKWebView: captures login, sign-up (`autocomplete="new-password"`),
    /// password-change and SPA submissions over IPC without ever exposing the password in `snapshot()`.
    fn login_capture(mtm: MainThreadMarker) {
        const TOKEN: &str = "test-ipc-token-50";
        let harness = format!(
            "window.__vbPosted = []; Object.defineProperty(window, 'ipc', {{ value: Object.freeze({{ postMessage: (s) => window.__vbPosted.push(JSON.parse(s)) }}) }});\n{}",
            LOGIN_CAPTURE.replace("__VB_IPC_TOKEN__", TOKEN)
        );
        const LOGIN_HTML: &str = r##"<!doctype html><html><head><meta charset="utf-8"><title>Sign in</title></head><body>
<form id="f-login" onsubmit="event.preventDefault()">
  <input id="u" type="email" autocomplete="username">
  <input id="p" type="password" autocomplete="current-password">
  <button id="show-pw" onclick="event.preventDefault(); document.getElementById('p').type = 'text'">Show</button>
  <button id="cancel" type="button">Cancel</button>
  <button id="go" type="submit">Sign in</button>
</form>
<form id="f-signup" onsubmit="event.preventDefault()">
  <input id="su0" type="email" autocomplete="username">
  <input id="sp0" type="password" autocomplete="new-password">
  <input id="sp0-conf" type="password">
  <button id="signup-go" type="submit">Sign up</button>
</form>
<form id="f-change" onsubmit="event.preventDefault()">
  <input id="u2" type="email" autocomplete="username">
  <input id="old" type="password" autocomplete="current-password">
  <input id="newp" type="password" autocomplete="new-password">
  <input id="conf" type="password" autocomplete="new-password">
  <button id="save-new" type="submit">Change password</button>
  <div id="err" role="alert" style="display:none">Wrong current password</div>
</form>
<div id="spa">
  <button id="spa-close" type="button">Close</button>
  <input id="su" type="text">
  <input id="sp" type="password">
  <button id="spa-cancel" type="button">Cancel</button>
  <button id="spa-go" type="button">Continue</button>
  <button id="spa-alt" type="button">Create account</button>
</div>
<a id="leave" href="#home">Home</a>
</body></html>"##;
        let page = Page::load_with(mtm, LOGIN_HTML, Some(&harness));

        // 1. Secondary buttons (Show password, Cancel) inside a form do not post login_submit.
        page.eval("(document.getElementById('u').value = 'ana@acme.com', document.getElementById('p').value = 's3cr3t-login', document.getElementById('p').dispatchEvent(new Event('input', {bubbles: true})), document.getElementById('cancel').click(), document.getElementById('show-pw').click(), 0)");
        check("Cancel and Show Password clicks never post login_submit", page.eval("window.__vbPosted.length") == 0);
        // Even after Show Password turned the input into type="text", snapshot() still masks it and loginForm() still sees it.
        let snap = page.eval("snapshot()").to_string();
        check("revealed password never reaches snapshot", !snap.contains("s3cr3t-login"));
        check("revealed password field still counts as a login form", page.eval("loginForm().hasPassword") == true);

        // Classic login submit posts username, password, change=false and token.
        page.eval("(document.getElementById('go').click(), 0)");
        let last = page.eval("window.__vbPosted[window.__vbPosted.length - 1]");
        check("login submit posts username, password and token", last["token"] == TOKEN && last["kind"] == "login_submit" && last["username"] == "ana@acme.com" && last["password"] == "s3cr3t-login" && last["change"] == false);

        // 1b. Sign-up form with unlabeled confirm password (same value as new-password) has change=false.
        page.eval("(document.getElementById('su0').value = 'new@acme.com', document.getElementById('sp0').value = 'fresh-pw', document.getElementById('sp0-conf').value = 'fresh-pw', document.getElementById('signup-go').click(), 0)");
        let last = page.eval("window.__vbPosted[window.__vbPosted.length - 1]");
        check("sign-up with unlabeled confirm password is not flagged as password change", last["kind"] == "login_submit" && last["username"] == "new@acme.com" && last["password"] == "fresh-pw" && last["change"] == false);

        // 2. Change-password form prefers autocomplete="new-password" and flags change=true.
        page.eval("(document.getElementById('u2').value = 'ana@acme.com', document.getElementById('old').value = 'old-pw', document.getElementById('newp').value = 'brand-new-pw', document.getElementById('conf').value = 'brand-new-pw', document.getElementById('save-new').click(), 0)");
        let last = page.eval("window.__vbPosted[window.__vbPosted.length - 1]");
        check("new-password wins over current-password and flags change", last["kind"] == "login_submit" && last["username"] == "ana@acme.com" && last["password"] == "brand-new-pw" && last["change"] == true);

        // A visible error alert in the form marks loginForm().invalid = true.
        page.eval("(document.getElementById('err').style.display = 'block', 0)");
        check("visible form alert marks loginForm invalid", page.eval("loginForm().invalid") == true);
        page.eval("(document.getElementById('err').style.display = 'none', 0)");

        // 3. SPA modal without <form>: Close/Cancel/Create account don't capture; primary [Continue] does.
        page.eval("(document.getElementById('p').value = '', document.getElementById('sp0').value = '', document.getElementById('sp0-conf').value = '', document.getElementById('old').value = '', document.getElementById('newp').value = '', document.getElementById('conf').value = '', document.getElementById('su').value = 'bia@acme.com', document.getElementById('sp').value = 'spa-pw', 0)");
        let before = page.eval("window.__vbPosted.length").as_u64().unwrap();
        page.eval("(document.getElementById('spa-close').click(), document.getElementById('spa-cancel').click(), document.getElementById('spa-alt').click(), 0)");
        check("SPA Close, Cancel and Create account clicks do not capture", page.eval("window.__vbPosted.length").as_u64().unwrap() == before);
        page.eval("(document.getElementById('spa-go').click(), 0)");
        let last = page.eval("window.__vbPosted[window.__vbPosted.length - 1]");
        check("SPA primary button click captures login without a form", last["kind"] == "login_submit" && last["username"] == "bia@acme.com" && last["password"] == "spa-pw");

        // 4. Following a link while a password field is still filled marks abandonment.
        page.eval("(document.getElementById('leave').click(), 0)");
        let last = page.eval("window.__vbPosted[window.__vbPosted.length - 1]");
        check("clicking a link while a login form is open abandons pending login", last["kind"] == "login_abandoned");
        println!("login_capture.js: all checks passed");
    }

    /// What a sign-in page learns about passkeys, in this unentitled process as in Hail's own build.
    fn passkeys(mtm: MainThreadMarker) {
        const UVPAA: &str = "PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable()";
        const CONDITIONAL: &str = "PublicKeyCredential.isConditionalMediationAvailable()";
        const CAPS: &str = "PublicKeyCredential.getClientCapabilities ? PublicKeyCredential.getClientCapabilities() : 'none'";
        let plain = Page::load(mtm, FIXTURE);
        check("a secure page has WebAuthn", plain.eval("typeof PublicKeyCredential") == "function");
        // What WebKit says on its own, without the entitlement: the reason sites offer passkeys.
        println!("# WebKit alone: platform authenticator {}, conditional {}, capabilities {}", plain.resolve(UVPAA), plain.resolve(CONDITIONAL), plain.resolve(CAPS));

        check("WebKit alone answers with its own code", plain.eval("/native code/.test(PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable)") == true);

        let page = Page::load_with(mtm, FIXTURE, Some(NO_PASSKEYS));
        // WebKit itself may already say false on a Mac with no Touch ID (CI): the answer must be ours.
        check("the page asks no_passkeys.js, not WebKit", page.eval("/native code/.test(PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable)") == false);
        check("no user-verifying platform authenticator is reported", page.resolve(UVPAA)["v"] == false);
        check("nor passkeys in autofill", page.resolve(CONDITIONAL)["v"] == false && page.eval("/native code/.test(PublicKeyCredential.isConditionalMediationAvailable)") == false);
        let caps = page.resolve(CAPS);
        let webkit_has_caps = plain.eval("typeof PublicKeyCredential.getClientCapabilities") == "function";
        check(
            &format!("nor in the client capabilities ({})", caps["v"]),
            (!webkit_has_caps && caps["v"] == "none") || (caps["v"] != "none" && ["passkeyPlatformAuthenticator", "userVerifyingPlatformAuthenticator", "conditionalGet", "conditionalCreate", "hybridTransport"].iter().all(|k| caps["v"][k] == false)),
        );
        check("security keys still go to WebKit", page.eval("navigator.credentials.get === Object.getPrototypeOf(navigator.credentials).get && /native code/.test(navigator.credentials.get)") == true);
        let frame = page.resolve("new Promise((ok) => { const f = document.createElement('iframe'); f.srcdoc = '<p>frame</p>'; f.onload = () => { const P = f.contentWindow.PublicKeyCredential; P.isUserVerifyingPlatformAuthenticatorAvailable().then((v) => ok({ v, ours: !/native code/.test(P.isUserVerifyingPlatformAuthenticatorAvailable) })); }; document.body.append(f); })");
        check("frames too", frame["v"]["v"] == false && frame["v"]["ours"] == true);
        println!("no_passkeys.js: all checks passed");
    }
}
