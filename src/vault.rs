//! The browser's own saved logins: one macOS Keychain item (generic password) whose data is the
//! JSON array of logins. One item means one Keychain entry for the user to see, and a single read
//! or write for everything. Every persona's logins share that item, each marked with its persona:
//! one item per persona would add its own password prompt after every update (#19).
//!
//! A fill asks the login sources ([`SOURCES`]): each finds the accounts saved for a site, without
//! their passwords, and reveals one password when a fill goes ahead. The Keychain item is the
//! first source; a password manager can be another.

use crate::chrome::Login;
use crate::i18n::tr;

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

/// Which persona a login belongs to, and the first persona's id that a login without one means.
#[derive(Clone, Copy)]
pub struct Owner<'a> {
    pub persona: &'a str,
    pub first: &'a str,
}

/// Whether `l` is the login `origin` + `username` of `owner`'s persona: logins are keyed by all three.
fn same(l: &Login, origin: &str, username: &str, owner: Owner) -> bool {
    l.origin == origin && l.username == username && l.persona_or(owner.first) == owner.persona
}

/// Adds logins to `owner`'s persona, keyed by persona + origin + username; a later password for the
/// same key replaces the old one. Returns `(added, updated)`; a login already stored unchanged
/// counts as neither.
pub fn merge(imported: Vec<Login>, owner: Owner) -> Result<(usize, usize), String> {
    let mut all = load()?;
    let (added, updated) = merge_into(&mut all, imported, owner);
    if added + updated > 0 {
        save(&all)?;
    }
    Ok((added, updated))
}

fn merge_into(all: &mut Vec<Login>, imported: Vec<Login>, owner: Owner) -> (usize, usize) {
    let (mut added, mut updated) = (0, 0);
    for mut l in imported {
        match all.iter_mut().find(|e| same(e, &l.origin, &l.username, owner)) {
            Some(e) if e.password == l.password => {}
            Some(e) => {
                e.password = l.password;
                updated += 1;
            }
            None => {
                l.persona = Some(owner.persona.to_owned());
                all.push(l);
                added += 1;
            }
        }
    }
    (added, updated)
}

/// Deletes one login of `owner`'s persona; `Ok(false)` if there was none.
pub fn remove(origin: &str, username: &str, owner: Owner) -> Result<bool, String> {
    let mut all = load()?;
    let before = all.len();
    all.retain(|l| !same(l, origin, username, owner));
    if all.len() == before {
        return Ok(false);
    }
    save(&all)?;
    Ok(true)
}

/// Moves one login from `from`'s persona to `to`; a login the other persona already had under the
/// same site and username gives way to it. `Ok(false)` if there was none to move.
pub fn move_login(origin: &str, username: &str, from: Owner, to: &str) -> Result<bool, String> {
    let mut all = load()?;
    let moved = move_in(&mut all, origin, username, from, to);
    if moved {
        save(&all)?;
    }
    Ok(moved)
}

fn move_in(all: &mut Vec<Login>, origin: &str, username: &str, from: Owner, to: &str) -> bool {
    let Some(i) = all.iter().position(|l| same(l, origin, username, from)) else { return false };
    let mut l = all.remove(i);
    all.retain(|e| !same(e, origin, username, Owner { persona: to, first: from.first }));
    l.persona = Some(to.to_owned());
    all.push(l);
    true
}

/// Deletes every login of a persona that is being deleted; returns how many went.
pub fn remove_persona(owner: Owner) -> Result<usize, String> {
    let mut all = load()?;
    let before = all.len();
    all.retain(|l| l.persona_or(owner.first) != owner.persona);
    let gone = before - all.len();
    if gone > 0 {
        save(&all)?;
    }
    Ok(gone)
}

/// A saved login without its password: what a fill decides with and reports.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub origin: String,
    pub username: String,
    /// The persona it belongs to.
    pub persona: String,
    /// The [`LoginSource::name`] of where it is saved.
    pub source: &'static str,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SourceState {
    Ready,
    Unavailable(String),
}

/// Somewhere logins are saved. `find` never returns a password; `reveal` hands over one, for a
/// fill that goes ahead.
pub trait LoginSource: Sync {
    fn name(&self) -> &'static str;
    fn state(&self) -> SourceState;
    /// Every account saved for exactly `origin`, in every persona (`first` is the first persona's id).
    fn find(&self, origin: &str, first: &str) -> Result<Vec<Account>, String>;
    fn reveal(&self, account: &Account, first: &str) -> Result<String, String>;
}

/// The Keychain item above.
pub struct Keychain;

impl LoginSource for Keychain {
    fn name(&self) -> &'static str {
        tr("source.keychain")
    }

    fn state(&self) -> SourceState {
        if cfg!(target_os = "macos") { SourceState::Ready } else { SourceState::Unavailable("the login vault needs the macOS Keychain".into()) }
    }

    fn find(&self, origin: &str, first: &str) -> Result<Vec<Account>, String> {
        Ok(accounts(&load()?, origin, first, self.name()))
    }

    fn reveal(&self, account: &Account, first: &str) -> Result<String, String> {
        let owner = Owner { persona: &account.persona, first };
        load()?.into_iter().find(|l| same(l, &account.origin, &account.username, owner)).map(|l| l.password).ok_or_else(|| "the saved login is gone".to_owned())
    }
}

fn accounts(all: &[Login], origin: &str, first: &str, source: &'static str) -> Vec<Account> {
    all.iter()
        .filter(|l| l.origin == origin)
        .map(|l| Account { origin: l.origin.clone(), username: l.username.clone(), persona: l.persona_or(first).to_owned(), source })
        .collect()
}

/// Where fills look, in order.
pub static SOURCES: &[&dyn LoginSource] = &[&Keychain];

/// The accounts saved for the page at `url`, from every ready source and in every persona. Scheme,
/// host and port must match exactly: an http page never gets an https login, and no subdomain or
/// suffix matching. A source that fails reads as "none saved" there.
pub fn find(url: &str, first: &str) -> Vec<Account> {
    let Some(origin) = origin_of(url) else { return Vec::new() };
    let mut out = Vec::new();
    for source in SOURCES.iter().filter(|s| s.state() == SourceState::Ready) {
        match source.find(&origin, first) {
            Ok(found) => out.extend(found),
            Err(e) => eprintln!("[vault] {}: {e}", source.name()),
        }
    }
    out
}

/// The password of an account `find` returned, from the source that holds it.
pub fn reveal(account: &Account, first: &str) -> Result<String, String> {
    let source = SOURCES.iter().find(|s| s.name() == account.source).ok_or("that login source is gone")?;
    source.reveal(account, first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(origin: &str, user: &str, pw: &str) -> Login {
        Login { origin: origin.into(), username: user.into(), password: pw.into(), persona: None }
    }

    const FIRST: &str = crate::persona::DEFAULT_ID;
    const WORK: &str = "0123456789abcdef4123456789abcdef";

    fn owner(persona: &str) -> Owner<'_> {
        Owner { persona, first: FIRST }
    }

    fn users(all: &[Login], url: &str) -> Vec<(String, String)> {
        let o = origin_of(url).unwrap_or_default();
        accounts(all, &o, FIRST, "Hail Keychain").into_iter().map(|a| (a.username, a.persona)).collect()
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
        let names = |url: &str| users(&all, url).into_iter().map(|(u, _)| u).collect::<Vec<_>>();
        assert_eq!(names("https://example.com/login?next=/x"), ["a"]); // path ignored
        assert_eq!(names("http://example.com/"), ["b"]); // http page never gets the https login
        assert_eq!(names("https://example.com:8443/"), ["c"]); // port matters
        assert!(names("https://www.example.com/").is_empty()); // no subdomain matching
        assert!(names("https://evil-example.com/").is_empty()); // no suffix matching
        assert!(names("https://example.com.evil.test/").is_empty());
        assert!(find("about:blank", FIRST).is_empty());
    }

    #[test]
    fn merge_counts_added_and_updated() {
        let mut all = vec![login("https://a.test", "ana", "old")];
        let (added, updated) = merge_into(
            &mut all,
            vec![login("https://a.test", "ana", "new"), login("https://a.test", "bia", "x"), login("https://b.test", "ana", "y"), login("https://b.test", "ana", "y")],
            owner(FIRST),
        );
        assert_eq!((added, updated), (2, 1));
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].password, "new");
        assert_eq!(merge_into(&mut all, vec![login("https://a.test", "ana", "new")], owner(FIRST)), (0, 0));
    }

    #[test]
    fn logins_are_keyed_by_persona_and_a_vault_from_before_personas_is_the_first_personas() {
        // The vault as an install from before personas saved it: no persona field at all.
        let old: Vec<Login> = serde_json::from_str(r#"[{"origin":"https://mail.example.com","username":"you@gmail.com","password":"p1"}]"#).unwrap();
        let mut all = old.clone();
        assert_eq!(users(&all, "https://mail.example.com/"), [("you@gmail.com".to_owned(), FIRST.to_owned())]);
        // The same site and username in Work is a second login, not an update of the first.
        assert_eq!(merge_into(&mut all, vec![login("https://mail.example.com", "you@gmail.com", "p2")], owner(WORK)), (1, 0));
        assert_eq!(merge_into(&mut all, vec![login("https://mail.example.com", "ana@acme.com", "p3")], owner(WORK)), (1, 0));
        let mut got = users(&all, "https://mail.example.com/");
        got.sort();
        assert_eq!(got.len(), 3);
        assert_eq!(all[0], old[0], "the old login isn't rewritten");
        // An older build reading the new vault sees one flat list (it ignores the field).
        let json = serde_json::to_string(&all).unwrap();
        assert!(json.contains(&format!(r#""persona":"{WORK}""#)) && !json.contains(r#""persona":null"#), "{}", json.replace(|c: char| c.is_ascii_digit(), "#"));

        assert!(move_in(&mut all, "https://mail.example.com", "ana@acme.com", owner(WORK), FIRST));
        assert_eq!(users(&all, "https://mail.example.com/").iter().filter(|(_, p)| p == FIRST).count(), 2, "moved to Personal");
        assert!(!move_in(&mut all, "https://mail.example.com", "ana@acme.com", owner(WORK), FIRST), "nothing left to move");
        // Moving onto a login the other persona already has: the moved one wins, no duplicate.
        assert!(move_in(&mut all, "https://mail.example.com", "you@gmail.com", owner(WORK), FIRST));
        assert_eq!(all.iter().filter(|l| l.username == "you@gmail.com").map(|l| l.password.as_str()).collect::<Vec<_>>(), ["p2"]);
    }

    #[test]
    fn an_account_never_carries_the_password() {
        let all = [login("https://a.test", "ana", "hunter2-secret")];
        let found = accounts(&all, "https://a.test", FIRST, "Hail Keychain");
        assert!(!format!("{found:?}").contains("hunter2"));
        assert!(!format!("{:?}", all[0]).contains("hunter2"), "the Debug impl hides it");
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
        assert_eq!(merge(vec![login("https://example.com", "ana", "pw1"), login("http://example.com", "ana", "pw2")], owner(FIRST)).unwrap(), (2, 0));
        assert_eq!(merge(vec![login("https://example.com", "ana", "pw3")], owner(FIRST)).unwrap(), (0, 1));
        assert_eq!(load().unwrap().len(), 2);
        let reveal_first = |url: &str| find(url, FIRST).first().map(|a| reveal(a, FIRST).unwrap());
        assert_eq!(reveal_first("https://example.com/path").as_deref(), Some("pw3"));
        assert_eq!(reveal_first("http://example.com/").as_deref(), Some("pw2"));
        assert!(find("https://www.example.com/", FIRST).is_empty());
        assert!(find("https://example.com:8443/", FIRST).is_empty());
        assert!(remove("https://example.com", "nobody", owner(FIRST)).unwrap() == false);
        assert!(remove("https://example.com", "ana", owner(WORK)).unwrap() == false, "Work has no such login");
        assert!(remove("https://example.com", "ana", owner(FIRST)).unwrap());
        assert!(remove("http://example.com", "ana", owner(FIRST)).unwrap());
        // Last removal deletes the Keychain item itself.
        assert_eq!(keychain::get(&svc, ACCOUNT).unwrap(), None);
        println!("vault round trip ok on service {svc}");
    }
}
