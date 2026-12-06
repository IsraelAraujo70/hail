//! Emptying a persona's WebKit data store (macOS): cookies, local storage, caches, everything a
//! site kept. A deleted persona's store is emptied first and then deleted (web.rs): deleting alone
//! leaves its cookies in WebKit's network process for as long as it runs. tests/persona_webkit.rs
//! runs this same code against real pages.

use std::cell::RefCell;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_foundation::{NSDate, NSUUID};
use objc2_web_kit::WKWebsiteDataStore;

/// Empties the store `store` names (None: WebKit's default store) of every kind of website data.
/// `done` runs once WebKit has, with false if this isn't the main thread.
pub fn clear(store: Option<[u8; 16]>, done: impl FnOnce(bool) + 'static) {
    let Some(mtm) = MainThreadMarker::new() else { return done(false) };
    let done = RefCell::new(Some(done));
    let cleared = RcBlock::new(move || {
        if let Some(done) = done.borrow_mut().take() {
            done(true);
        }
    });
    // SAFETY: WKWebsiteDataStore's class methods and `removeDataOfTypes:modifiedSince:
    // completionHandler:` (macOS 10.11; stores by identifier are macOS 14, Hail's minimum), on the
    // main thread; WebKit copies the block and calls it once.
    unsafe {
        let data = match store {
            Some(id) => WKWebsiteDataStore::dataStoreForIdentifier(&NSUUID::from_bytes(id), mtm),
            None => WKWebsiteDataStore::defaultDataStore(mtm),
        };
        let types = WKWebsiteDataStore::allWebsiteDataTypes(mtm);
        data.removeDataOfTypes_modifiedSince_completionHandler(&types, &NSDate::distantPast(), &cleared);
    }
}
