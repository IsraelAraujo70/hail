//! The browser's own saved logins: one macOS Keychain item (generic password) whose data is the
//! JSON array of logins. One item means one Keychain entry for the user to see, and a single read
//! or write for everything.

// Nothing calls this yet: the import UI lands in a follow-up PR (#6). Remove then.

use crate::chrome::Login;

const DEFAULT_SERVICE: &str = "dev.voicebrowser.app.logins";
const ACCOUNT: &str = "logins";

/// Tests point this at a throwaway item: an unsigned test binary reading the real one would make
/// macOS ask for the login password (opening Settings, for one, refreshes the saved logins).
fn service() -> String {
    let default = if cfg!(test) { "dev.voicebrowser.app.logins.test" } else { DEFAULT_SERVICE };
    std::env::var("VOICE_BROWSER_VAULT_SERVICE").unwrap_or_else(|_| default.into())
}

#[cfg(target_os = "macos")]
mod keychain {
    use security_framework::passwords as kc;

    /// errSecItemNotFound
    const NOT_FOUND: i32 = -25300;

    pub fn get(service: &str, account: &str) -> Result<Option<Vec<u8>>, String> {
        match kc::get_generic_password(service, account) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(format!("Keychain read failed: {e}")),
        }
    }

    pub fn set(service: &str, account: &str, data: &[u8]) -> Result<(), String> {
        kc::set_generic_password(service, account, data).map_err(|e| format!("Keychain write failed: {e}"))
    }

    pub fn delete(service: &str, account: &str) -> Result<(), String> {
        match kc::delete_generic_password(service, account) {
            Err(e) if e.code() != NOT_FOUND => Err(format!("Keychain delete failed: {e}")),
            _ => Ok(()),
        }
    }
}

// The browser only ships on macOS; this keeps the crate compiling elsewhere.
#[cfg(not(target_os = "macos"))]
mod keychain {
    const NO: &str = "the login vault needs the macOS Keychain";
    pub fn get(_: &str, _: &str) -> Result<Option<Vec<u8>>, String> { Err(NO.into()) }
    pub fn set(_: &str, _: &str, _: &[u8]) -> Result<(), String> { Err(NO.into()) }
    pub fn delete(_: &str, _: &str) -> Result<(), String> { Err(NO.into()) }
}

/// `scheme://host[:port]` of an http(s) URL, lowercased, default port dropped. `None` for anything else.
pub fn origin_of(url: &str) -> Option<String> {
    let u = url::Url::parse(url.trim()).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.origin().ascii_serialization())
}

/// Every saved login. A missing item is an empty vault.
pub fn load() -> Result<Vec<Login>, String> {
    match keychain::get(&service(), ACCOUNT)? {
        None => Ok(Vec::new()),
        Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("the saved logins are unreadable: {e}")),
    }
}

/// Replaces the whole vault. An empty list deletes the Keychain item.
pub fn save(logins: &[Login]) -> Result<(), String> {
    if logins.is_empty() {
        return keychain::delete(&service(), ACCOUNT);
    }
    let json = serde_json::to_vec(logins).map_err(|e| e.to_string())?;
    keychain::set(&service(), ACCOUNT, &json)
}

/// Adds logins, keyed by origin + username; a later password for the same key replaces the old one.
/// Returns `(added, updated)`; a login that is already stored unchanged counts as neither.
pub fn merge(imported: Vec<Login>) -> Result<(usize, usize), String> {
    let mut all = load()?;
    let (added, updated) = merge_into(&mut all, imported);
    if added + updated > 0 {
        save(&all)?;
    }
    Ok((added, updated))
}

fn merge_into(all: &mut Vec<Login>, imported: Vec<Login>) -> (usize, usize) {
    let (mut added, mut updated) = (0, 0);
    for l in imported {
        match all.iter_mut().find(|e| e.origin == l.origin && e.username == l.username) {
            Some(e) if e.password == l.password => {}
            Some(e) => {
                e.password = l.password;
                updated += 1;
            }
            None => {
                all.push(l);
                added += 1;
            }
        }
    }
    (added, updated)
}

/// Deletes one login; `Ok(false)` if there was none.
pub fn remove(origin: &str, username: &str) -> Result<bool, String> {
    let mut all = load()?;
    let before = all.len();
    all.retain(|l| !(l.origin == origin && l.username == username));
    if all.len() == before {
        return Ok(false);
    }
    save(&all)?;
    Ok(true)
}

/// Logins for the page at `url`. Scheme, host and port must match exactly: an http page never gets
/// an https login, and no subdomain or suffix matching. Keychain errors read as "none saved".
pub fn for_url(url: &str) -> Vec<Login> {
    match load() {
        Ok(all) => matching(&all, url),
        Err(e) => {
            eprintln!("[vault] {e}");
            Vec::new()
        }
    }
}

fn matching(all: &[Login], url: &str) -> Vec<Login> {
    match origin_of(url) {
        Some(o) => all.iter().filter(|l| l.origin == o).cloned().collect(),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(origin: &str, user: &str, pw: &str) -> Login {
        Login { origin: origin.into(), username: user.into(), password: pw.into() }
    }

    #[test]
    fn origin_normalizes() {
        assert_eq!(origin_of("HTTPS://Example.com:443/a/b?c=1#d").as_deref(), Some("https://example.com"));
        assert_eq!(origin_of("http://example.com:80/").as_deref(), Some("http://example.com"));
        assert_eq!(origin_of("https://u:p@host.test:8443/x").as_deref(), Some("https://host.test:8443"));
        assert_eq!(origin_of("android://abc@com.app/"), None);
        assert_eq!(origin_of("about:blank"), None);
        assert_eq!(origin_of("not a url"), None);
    }

    #[test]
    fn matching_is_exact_origin_only() {
        let all = [login("https://example.com", "a", "1"), login("http://example.com", "b", "2"), login("https://example.com:8443", "c", "3")];
        let users = |url: &str| matching(&all, url).into_iter().map(|l| l.username).collect::<Vec<_>>();
        assert_eq!(users("https://example.com/login?next=/x"), ["a"]); // path ignored
        assert_eq!(users("http://example.com/"), ["b"]); // http page never gets the https login
        assert_eq!(users("https://example.com:8443/"), ["c"]); // port matters
        assert!(users("https://www.example.com/").is_empty()); // no subdomain matching
        assert!(users("https://evil-example.com/").is_empty()); // no suffix matching
        assert!(users("https://example.com.evil.test/").is_empty());
        assert!(users("about:blank").is_empty());
    }

    #[test]
    fn merge_counts_added_and_updated() {
        let mut all = vec![login("https://a.test", "ana", "old")];
        let (added, updated) = merge_into(
            &mut all,
            vec![login("https://a.test", "ana", "new"), login("https://a.test", "bia", "x"), login("https://b.test", "ana", "y"), login("https://b.test", "ana", "y")],
        );
        assert_eq!((added, updated), (2, 1));
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].password, "new");
        assert_eq!(merge_into(&mut all, vec![login("https://a.test", "ana", "new")]), (0, 0));
    }

    /// Real Keychain round trip on a throwaway item. Run with:
    /// `cargo test vault_round_trip -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn vault_round_trip() {
        let svc = format!("dev.voicebrowser.test.{}", std::process::id());
        // Safe: this is the only test that touches the variable, and it runs alone with --ignored.
        unsafe { std::env::set_var("VOICE_BROWSER_VAULT_SERVICE", &svc) };
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = keychain::delete(&self.0, ACCOUNT);
            }
        }
        let _cleanup = Cleanup(svc.clone());

        assert_eq!(load().unwrap(), []); // missing item reads as empty
        assert_eq!(merge(vec![login("https://example.com", "ana", "pw1"), login("http://example.com", "ana", "pw2")]).unwrap(), (2, 0));
        assert_eq!(merge(vec![login("https://example.com", "ana", "pw3")]).unwrap(), (0, 1));
        assert_eq!(load().unwrap().len(), 2);
        assert_eq!(for_url("https://example.com/path")[0].password, "pw3");
        assert_eq!(for_url("http://example.com/")[0].password, "pw2");
        assert!(for_url("https://www.example.com/").is_empty());
        assert!(for_url("https://example.com:8443/").is_empty());
        assert!(remove("https://example.com", "nobody").unwrap() == false);
        assert!(remove("https://example.com", "ana").unwrap());
        assert!(remove("http://example.com", "ana").unwrap());
        // Last removal deletes the Keychain item itself.
        assert_eq!(keychain::get(&svc, ACCOUNT).unwrap(), None);
        println!("vault round trip ok on service {svc}");
    }
}
