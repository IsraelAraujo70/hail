//! Personas keep their sign-ins apart, in real WebKit views built the way web.rs builds a tab's
//! page: wry's `with_data_store_identifier` with `Persona::store`, and no identifier (WebKit's
//! default store) for the first persona of an install from before personas. A cookie set in one
//! persona is never seen by the other, a new page of the same persona sees it, and deleting the
//! persona (its store emptied by `webkit_store::clear`, then deleted) takes it away. A plain `main` (harness = false) because WebKit runs on the main
//! thread.

#[cfg(target_os = "macos")]
#[path = "../src/persona.rs"]
#[allow(dead_code, unused_imports)]
mod persona;

/// What deleting a persona empties its store with, as web.rs calls it.
#[cfg(target_os = "macos")]
#[path = "../src/webkit_store.rs"]
mod webkit_store;

/// Persona names come from the app's catalog, the real one here, in English.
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

/// persona.rs picks colors from the accent list; only the names matter here.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
mod theme {
    pub const ACCENTS: [(&str, ()); 8] = [("blue", ()), ("purple", ()), ("pink", ()), ("red", ()), ("orange", ()), ("yellow", ()), ("green", ()), ("graphite", ())];
}

#[cfg(target_os = "macos")]
fn main() {
    webkit::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
mod webkit {
    use std::ptr::NonNull;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use objc2::MainThreadMarker;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask};
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop};
    use wry::raw_window_handle::{AppKitWindowHandle, HandleError, HasWindowHandle, RawWindowHandle, WindowHandle};
    use wry::{WebView, WebViewBuilder, WebViewBuilderExtDarwin, WebViewExtDarwin};

    use crate::persona::{self, Persona};

    const SITE: &str = "fixture.test";

    /// The window's content view, as wry takes a parent (the app hands it Rune's window the same way).
    struct Parent(NonNull<std::ffi::c_void>);

    impl HasWindowHandle for Parent {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            // SAFETY: the view outlives every page built on it (the window lives for the whole run).
            Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::AppKit(AppKitWindowHandle::new(self.0))) })
        }
    }

    fn spin(secs: f64) {
        // SAFETY: the main thread's run loop, from the main thread.
        unsafe { NSRunLoop::currentRunLoop().runMode_beforeDate(NSDefaultRunLoopMode, &NSDate::dateWithTimeIntervalSinceNow(secs)) };
    }

    fn check(what: &str, ok: bool) {
        assert!(ok, "FAILED: {what}");
        println!("ok - {what}");
    }

    /// A tab's page in `persona`, as web.rs creates it.
    fn page(parent: &Parent, persona: &Persona) -> WebView {
        let mut builder = WebViewBuilder::new().with_url("about:blank");
        if let Some(store) = persona.store() {
            builder = builder.with_data_store_identifier(store);
        }
        builder.build_as_child(parent).expect("a page builds")
    }

    fn cookie(name: &str, value: &str) -> cookie::Cookie<'static> {
        cookie::Cookie::build((name.to_owned(), value.to_owned())).domain(SITE).path("/").secure(true).build()
    }

    /// The value of cookie `name` for the site, as the page's persona's store holds it.
    fn seen(view: &WebView, name: &str) -> Option<String> {
        let all = view.cookies().expect("the cookie store answers");
        all.into_iter().find(|c| c.name() == name && c.domain().is_some_and(|d| d.trim_start_matches('.') == SITE)).map(|c| c.value().to_owned())
    }

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("runs on the main thread");
        let frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(800.0, 600.0));
        NSApplication::sharedApplication(mtm).setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        // SAFETY: AppKit calls on the main thread with valid arguments.
        let window: Retained<NSWindow> = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(mtm.alloc(), frame, NSWindowStyleMask::Titled, NSBackingStoreType::Buffered, false) };
        unsafe { window.setReleasedWhenClosed(false) };
        window.orderFrontRegardless();
        let view = window.contentView().expect("a content view");
        let parent = Parent(NonNull::from(&*view).cast());

        let personal = Persona::personal();
        let work = Persona { id: persona::new_id(), name: "Work".into(), color: "orange".into(), icon: "briefcase".into() };
        check("Personal is on WebKit's default store, Work on its own", personal.store().is_none() && work.store().is_some());

        // A cookie name of this run only, so a default store left from another run can't answer.
        let name = format!("hail_sid_{}", std::process::id());
        let other = format!("{name}_personal");
        let personal_tab = page(&parent, &personal);
        // The Work pages live in an autorelease pool that drains when they're dropped, as AppKit's
        // event loop drains one after every event in the app: until then WebKit counts the
        // objects they left behind as the store still being in use, and won't delete it.
        autoreleasepool(|_| {
            let work_tab = page(&parent, &work);
            work_tab.set_cookie(&cookie(&name, "work")).expect("Work takes the cookie");
            check("a sign-in cookie set in Work is in Work", seen(&work_tab, &name).as_deref() == Some("work"));
            check("Personal doesn't see Work's cookie", seen(&personal_tab, &name).is_none());

            personal_tab.set_cookie(&cookie(&other, "you")).expect("Personal takes the cookie");
            check("Work doesn't see Personal's cookie", seen(&work_tab, &other).is_none() && seen(&personal_tab, &other).as_deref() == Some("you"));

            let second_work_tab = page(&parent, &work);
            check("another Work tab shares Work's sign-ins", seen(&second_work_tab, &name).as_deref() == Some("work") && seen(&second_work_tab, &other).is_none());
            // Deleting the persona: its pages go first, then its store (web.rs, remove_store).
            drop(work_tab);
            drop(second_work_tab);
        });
        let store = work.store().unwrap();
        let (tx, rx) = mpsc::channel();
        autoreleasepool(|_| {
            crate::webkit_store::clear(Some(store), move |ok| {
                let _ = tx.send(ok);
            })
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        let cleared = loop {
            if let Ok(ok) = rx.try_recv() {
                break ok;
            }
            assert!(Instant::now() < deadline, "FAILED: timed out emptying Work's store");
            autoreleasepool(|_| spin(0.05));
        };
        check("WebKit empties a deleted persona's store", cleared);
        // WebKit refuses while a dropped page is still letting go of the store: ask again.
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut removed = false;
        while !removed && Instant::now() < deadline {
            let (tx, rx) = mpsc::channel();
            <WebView as WebViewExtDarwin>::remove_data_store(&store, move |r| {
                let _ = tx.send(r.is_ok());
            });
            let answer = loop {
                if let Ok(ok) = rx.try_recv() {
                    break Some(ok);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                autoreleasepool(|_| spin(0.05));
            };
            removed = answer == Some(true);
            if answer == Some(false) {
                autoreleasepool(|_| spin(0.5));
            }
        }
        check("WebKit deletes a deleted persona's store", removed);
        autoreleasepool(|_| {
            let fresh_work_tab = page(&parent, &work);
            check("and its sign-ins went with it", seen(&fresh_work_tab, &name).is_none());
            check("Personal's sign-ins stay", seen(&personal_tab, &other).as_deref() == Some("you"));
            let _ = personal_tab.delete_cookie(&cookie(&other, "you"));
        });
        <WebView as WebViewExtDarwin>::remove_data_store(&store, |_| {});
        spin(0.5);
        println!("persona_webkit: all checks passed");
    }
}
