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

/// Whether `l` is the login `origin` + `username` of `persona`: logins are keyed by all three.
fn same(l: &Login, origin: &str, username: &str, persona: &str) -> bool {
    l.origin == origin && l.username == username && l.persona() == persona
}

/// Adds logins to `persona`, keyed by persona + origin + username; a later password for the
/// same key replaces the old one. Returns `(added, updated)`; a login already stored unchanged
/// counts as neither.
pub fn merge(imported: Vec<Login>, persona: &str) -> Result<(usize, usize), String> {
    let mut all = load()?;
    let (added, updated) = merge_into(&mut all, imported, persona);
    if added + updated > 0 {
        save(&all)?;
    }
    Ok((added, updated))
}

pub(crate) fn merge_into(all: &mut Vec<Login>, imported: Vec<Login>, persona: &str) -> (usize, usize) {
    let (mut added, mut updated) = (0, 0);
    for mut l in imported {
        match all.iter_mut().find(|e| same(e, &l.origin, &l.username, persona)) {
            Some(e) if e.password == l.password => {}
            Some(e) => {
                e.password = l.password;
                updated += 1;
            }
            None => {
                l.persona = Some(persona.to_owned());
                all.push(l);
                added += 1;
            }
        }
    }
    (added, updated)
}

/// Deletes one login of `persona`; `Ok(false)` if there was none.
pub fn remove(origin: &str, username: &str, persona: &str) -> Result<bool, String> {
    let mut all = load()?;
    let before = all.len();
    all.retain(|l| !same(l, origin, username, persona));
    if all.len() == before {
        return Ok(false);
    }
    save(&all)?;
    Ok(true)
}

/// Moves one login from persona `from` to `to`; a login the other persona already had under the
/// same site and username gives way to it. `Ok(false)` if there was none to move.
pub fn move_login(origin: &str, username: &str, from: &str, to: &str) -> Result<bool, String> {
    let mut all = load()?;
    let moved = move_in(&mut all, origin, username, from, to);
    if moved {
        save(&all)?;
    }
    Ok(moved)
}

fn move_in(all: &mut Vec<Login>, origin: &str, username: &str, from: &str, to: &str) -> bool {
    let Some(i) = all.iter().position(|l| same(l, origin, username, from)) else { return false };
    let mut l = all.remove(i);
    all.retain(|e| !same(e, origin, username, to));
    l.persona = Some(to.to_owned());
    all.push(l);
    true
}

/// Deletes every login of a persona that is being deleted; returns how many went.
pub fn remove_persona(persona: &str) -> Result<usize, String> {
    let mut all = load()?;
    let before = all.len();
    all.retain(|l| l.persona() != persona);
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
    /// Opaque source-specific item identifier (e.g. Bitwarden `account:item_id`); never a password.
    pub item_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SourceState {
    Ready,
    Unavailable(String),
}

/// Stable [`LoginSource::id`] of Hail's own Keychain store.
pub const KEYCHAIN_ID: &str = "keychain";

/// Outcome of asking a [`LoginSource`] to save or update one login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveStatus {
    /// Stored as a new login.
    Added,
    /// Replaced an existing login's password.
    Updated,
    /// Already stored with the same password.
    Unchanged,
    /// The source refused for lack of permission (for example a read-only Bitwarden organization
    /// collection). [`save_to`] falls back to the Hail Keychain and reports this reason.
    PermissionDenied(String),
}

/// What [`save_to`] actually did, including any fallback to the Hail Keychain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedOutcome {
    /// Prepositional phrase for spoken/status confirmations, e.g. `"in the Hail Keychain"` or `"in Bitwarden"`.
    pub source_in: String,
    /// True when an existing password was replaced; false when a new login was added.
    pub updated: bool,
    /// Set when the requested store refused for lack of permission and Hail fell back to the
    /// Hail Keychain: `(requested_source_name, reason)`.
    pub fallback: Option<(&'static str, String)>,
}

/// Somewhere logins are saved. `find` never returns a password; `reveal` hands over one, for a
/// fill that goes ahead; `save` stores or updates a login when the source is writable.
pub trait LoginSource: Sync {
    /// Stable identifier persisted in `config.json` (e.g. `"keychain"`, `"bitwarden"`).
    fn id(&self) -> &'static str {
        self.name()
    }
    fn name(&self) -> &'static str;
    /// Custom prepositional phrase for confirmations (e.g. `"in the Hail Keychain"` /
    /// `"nas Chaves do Hail"`). `None` uses the default `"in {source}"` / `"no {source}"`.
    fn in_phrase(&self) -> Option<&'static str> {
        None
    }
    fn state(&self) -> SourceState;
    /// Every account saved for exactly `origin`, in every persona.
    fn find(&self, origin: &str) -> Result<Vec<Account>, String>;
    fn reveal(&self, account: &Account) -> Result<String, String>;
    /// Whether this source can save logins for `persona` (including a connected Bitwarden vault
    /// that is currently locked and will ask for Touch ID on save).
    fn can_save(&self, _persona: &str) -> bool {
        false
    }
    /// Saves or updates `login` in `persona`. Off the UI thread.
    fn save(&self, _login: &Login, _persona: &str) -> Result<SaveStatus, String> {
        Err("this password source is read-only".into())
    }
}

/// The Keychain item above.
pub struct Keychain;

impl LoginSource for Keychain {
    fn id(&self) -> &'static str {
        KEYCHAIN_ID
    }

    fn name(&self) -> &'static str {
        tr("source.keychain")
    }

    fn in_phrase(&self) -> Option<&'static str> {
        Some(tr("source.keychain_in"))
    }

    fn state(&self) -> SourceState {
        if cfg!(target_os = "macos") { SourceState::Ready } else { SourceState::Unavailable("the login vault needs the macOS Keychain".into()) }
    }

    fn find(&self, origin: &str) -> Result<Vec<Account>, String> {
        Ok(accounts(&load()?, origin, self.name()))
    }

    fn reveal(&self, account: &Account) -> Result<String, String> {
        load()?.into_iter().find(|l| same(l, &account.origin, &account.username, &account.persona)).map(|l| l.password).ok_or_else(|| "the saved login is gone".to_owned())
    }

    fn can_save(&self, _persona: &str) -> bool {
        self.state() == SourceState::Ready
    }

    fn save(&self, login: &Login, persona: &str) -> Result<SaveStatus, String> {
        let (added, updated) = merge(vec![login.clone()], persona)?;
        Ok(if updated > 0 {
            SaveStatus::Updated
        } else if added > 0 {
            SaveStatus::Added
        } else {
            SaveStatus::Unchanged
        })
    }
}

fn accounts(all: &[Login], origin: &str, source: &'static str) -> Vec<Account> {
    all.iter()
        .filter(|l| l.origin == origin)
        .map(|l| Account { origin: l.origin.clone(), username: l.username.clone(), persona: l.persona().to_owned(), source, item_id: None })
        .collect()
}

/// Where fills look, in order.
pub static SOURCES: &[&dyn LoginSource] = &[&Keychain, &crate::bitwarden::Bitwarden];

/// Only the Hail Keychain accounts for `url`, so a Bitwarden timeout never blocks Keychain fills.
pub fn find_keychain_only(url: &str) -> Vec<Account> {
    let Some(origin) = origin_of(url) else { return Vec::new() };
    if Keychain.state() != SourceState::Ready {
        return Vec::new();
    }
    match Keychain.find(&origin) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("[vault] {}: {e}", Keychain.name());
            Vec::new()
        }
    }
}

/// The accounts saved for the page at `url`, from every ready source and in every persona. Scheme,
/// host and port must match exactly: an http page never gets an https login, and no subdomain or
/// suffix matching. A source that fails reads as "none saved" there.
#[cfg_attr(not(test), allow(dead_code))]
pub fn find(url: &str) -> Vec<Account> {
    let Some(origin) = origin_of(url) else { return Vec::new() };
    let mut out = Vec::new();
    for source in SOURCES.iter().filter(|s| s.state() == SourceState::Ready) {
        match source.find(&origin) {
            Ok(found) => out.extend(found),
            Err(e) => eprintln!("[vault] {}: {e}", source.name()),
        }
    }
    out
}

/// The password of an account `find` returned, from the source that holds it.
pub fn reveal(account: &Account) -> Result<String, String> {
    let source = SOURCES.iter().find(|s| s.name() == account.source).ok_or("that login source is gone")?;
    source.reveal(account)
}

/// The sources `persona` can save a new login to, as `(id, display_name)`, in source order.
pub fn save_destinations(persona: &str) -> Vec<(&'static str, &'static str)> {
    SOURCES.iter().filter(|s| s.can_save(persona)).map(|s| (s.id(), s.name())).collect()
}

/// Picks the default save destination from `writable` using one rule for both the banner and
/// Settings: the persona's `save_to` if writable, else Hail Keychain if writable, else the first
/// writable source.
pub fn pick_default_destination<'a>(save_to: &str, writable: &[&'a str]) -> Option<&'a str> {
    if let Some(&id) = writable.iter().find(|&&id| id == save_to) {
        return Some(id);
    }
    if let Some(&id) = writable.iter().find(|&&id| id == KEYCHAIN_ID) {
        return Some(id);
    }
    writable.first().copied()
}

/// The default save destination id for `persona`, or `None` when no source can save for it.
pub fn default_save_destination(persona: &crate::persona::Persona) -> Option<&'static str> {
    let ids: Vec<&'static str> = save_destinations(&persona.id).into_iter().map(|(id, _)| id).collect();
    pick_default_destination(&persona.save_to, &ids)
}

/// Display name of a save destination by its [`LoginSource::id`].
pub fn source_name(id: &str) -> &'static str {
    SOURCES.iter().find(|s| s.id() == id).map_or_else(|| tr("source.keychain"), |s| s.name())
}

/// Stable [`LoginSource::id`] of the source matching an `Account::source` display name.
pub fn source_id_by_name(name: &str) -> &'static str {
    SOURCES.iter().find(|s| s.name() == name).map_or(KEYCHAIN_ID, |s| s.id())
}

/// Saves or updates `login` in `persona` using the source with id `source_id`. If a non-Keychain
/// source refuses for lack of permission (e.g. a read-only Bitwarden organization collection),
/// falls back to the Hail Keychain and reports the fallback in [`SavedOutcome::fallback`].
pub fn save_to(source_id: &str, login: &Login, persona: &str) -> Result<SavedOutcome, String> {
    save_to_in(SOURCES, source_id, login, persona)
}

fn source_in_phrase(source: &dyn LoginSource) -> String {
    match source.in_phrase() {
        Some(p) => p.to_owned(),
        None => crate::i18n::tr_with("save.in_source", &[("source", &source.name())]),
    }
}

fn save_to_in(sources: &[&dyn LoginSource], source_id: &str, login: &Login, persona: &str) -> Result<SavedOutcome, String> {
    let chosen = sources
        .iter()
        .copied()
        .find(|s| s.id() == source_id && s.can_save(persona))
        .or_else(|| sources.iter().copied().find(|s| s.id() == KEYCHAIN_ID))
        .ok_or_else(|| "no password store is available".to_owned())?;
    match chosen.save(login, persona)? {
        SaveStatus::Added => Ok(SavedOutcome { source_in: source_in_phrase(chosen), updated: false, fallback: None }),
        SaveStatus::Updated => Ok(SavedOutcome { source_in: source_in_phrase(chosen), updated: true, fallback: None }),
        SaveStatus::Unchanged => Ok(SavedOutcome { source_in: source_in_phrase(chosen), updated: false, fallback: None }),
        SaveStatus::PermissionDenied(reason) if chosen.id() != KEYCHAIN_ID => {
            let fallback = sources.iter().copied().find(|s| s.id() == KEYCHAIN_ID).ok_or_else(|| format!("{} refused ({reason}) and Hail Keychain is unavailable", chosen.name()))?;
            let status = fallback.save(login, persona)?;
            Ok(SavedOutcome {
                source_in: source_in_phrase(fallback),
                updated: status == SaveStatus::Updated,
                fallback: Some((chosen.name(), reason)),
            })
        }
        SaveStatus::PermissionDenied(reason) => Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(origin: &str, user: &str, pw: &str) -> Login {
        Login { origin: origin.into(), username: user.into(), password: pw.into(), persona: None }
    }

    const FIRST: &str = crate::persona::DEFAULT_ID;
    const WORK: &str = "0123456789abcdef4123456789abcdef";

    fn users(all: &[Login], url: &str) -> Vec<(String, String)> {
        let o = origin_of(url).unwrap_or_default();
        accounts(all, &o, "Hail Keychain").into_iter().map(|a| (a.username, a.persona)).collect()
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
        assert!(find("about:blank").is_empty());
    }

    #[test]
    fn merge_counts_added_and_updated() {
        let mut all = vec![login("https://a.test", "ana", "old")];
        let (added, updated) = merge_into(
            &mut all,
            vec![login("https://a.test", "ana", "new"), login("https://a.test", "bia", "x"), login("https://b.test", "ana", "y"), login("https://b.test", "ana", "y")],
            FIRST,
        );
        assert_eq!((added, updated), (2, 1));
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].password, "new");
        assert_eq!(merge_into(&mut all, vec![login("https://a.test", "ana", "new")], FIRST), (0, 0));
    }

    #[test]
    fn logins_are_keyed_by_persona_and_a_vault_from_before_personas_is_personals() {
        // The vault as an install from before personas saved it: no persona field at all.
        let old: Vec<Login> = serde_json::from_str(r#"[{"origin":"https://mail.example.com","username":"you@gmail.com","password":"p1"}]"#).unwrap();
        let mut all = old.clone();
        assert_eq!(users(&all, "https://mail.example.com/"), [("you@gmail.com".to_owned(), FIRST.to_owned())]);
        // The same site and username in Work is a second login, not an update of the first.
        assert_eq!(merge_into(&mut all, vec![login("https://mail.example.com", "you@gmail.com", "p2")], WORK), (1, 0));
        assert_eq!(merge_into(&mut all, vec![login("https://mail.example.com", "ana@acme.com", "p3")], WORK), (1, 0));
        let mut got = users(&all, "https://mail.example.com/");
        got.sort();
        assert_eq!(got.len(), 3);
        assert_eq!(all[0], old[0], "the old login isn't rewritten");
        // An older build reading the new vault sees one flat list (it ignores the field).
        let json = serde_json::to_string(&all).unwrap();
        assert!(json.contains(&format!(r#""persona":"{WORK}""#)) && !json.contains(r#""persona":null"#), "{}", json.replace(|c: char| c.is_ascii_digit(), "#"));

        assert!(move_in(&mut all, "https://mail.example.com", "ana@acme.com", WORK, FIRST));
        assert_eq!(users(&all, "https://mail.example.com/").iter().filter(|(_, p)| p == FIRST).count(), 2, "moved to Personal");
        assert!(!move_in(&mut all, "https://mail.example.com", "ana@acme.com", WORK, FIRST), "nothing left to move");
        // Moving onto a login the other persona already has: the moved one wins, no duplicate.
        assert!(move_in(&mut all, "https://mail.example.com", "you@gmail.com", WORK, FIRST));
        assert_eq!(all.iter().filter(|l| l.username == "you@gmail.com").map(|l| l.password.as_str()).collect::<Vec<_>>(), ["p2"]);
    }

    #[test]
    fn a_login_from_before_personas_never_follows_another_persona_to_first_place() {
        // Personal deleted, its logins not yet gone from the Keychain (or the removal was refused):
        // they still read as Personal's, never as the persona that's first now.
        let all: Vec<Login> = serde_json::from_str(r#"[{"origin":"https://mail.example.com","username":"you@gmail.com","password":"p1"}]"#).unwrap();
        assert_eq!(users(&all, "https://mail.example.com/"), [("you@gmail.com".to_owned(), FIRST.to_owned())]);
    }

    #[test]
    fn an_account_never_carries_the_password() {
        let all = [login("https://a.test", "ana", "hunter2-secret")];
        let found = accounts(&all, "https://a.test", "Hail Keychain");
        assert!(!format!("{found:?}").contains("hunter2"));
        assert!(!format!("{:?}", all[0]).contains("hunter2"), "the Debug impl hides it");
    }

    struct MemSource {
        id: &'static str,
        name: &'static str,
        in_phrase: Option<&'static str>,
        logins: std::sync::Mutex<Vec<Login>>,
        deny: Option<&'static str>,
        fail: Option<&'static str>,
    }

    impl LoginSource for MemSource {
        fn id(&self) -> &'static str { self.id }
        fn name(&self) -> &'static str { self.name }
        fn in_phrase(&self) -> Option<&'static str> { self.in_phrase }
        fn state(&self) -> SourceState { SourceState::Ready }
        fn find(&self, origin: &str) -> Result<Vec<Account>, String> {
            Ok(accounts(&self.logins.lock().unwrap(), origin, self.name))
        }
        fn reveal(&self, account: &Account) -> Result<String, String> {
            self.logins.lock().unwrap().iter().find(|l| same(l, &account.origin, &account.username, &account.persona)).map(|l| l.password.clone()).ok_or_else(|| "missing".into())
        }
        fn can_save(&self, _persona: &str) -> bool { true }
        fn save(&self, l: &Login, persona: &str) -> Result<SaveStatus, String> {
            if let Some(e) = self.fail {
                return Err(e.into());
            }
            if let Some(r) = self.deny {
                return Ok(SaveStatus::PermissionDenied(r.into()));
            }
            let mut all = self.logins.lock().unwrap();
            let (added, updated) = merge_into(&mut all, vec![l.clone()], persona);
            Ok(if updated > 0 { SaveStatus::Updated } else if added > 0 { SaveStatus::Added } else { SaveStatus::Unchanged })
        }
    }

    #[test]
    fn save_to_in_writes_updates_and_falls_back_on_org_permission_denial() {
        crate::i18n::apply("en");
        let kc = MemSource { id: KEYCHAIN_ID, name: "Hail Keychain", in_phrase: Some("in the Hail Keychain"), logins: Default::default(), deny: None, fail: None };
        let bw = MemSource { id: "bitwarden", name: "Bitwarden", in_phrase: None, logins: Default::default(), deny: None, fail: None };
        let sources: [&dyn LoginSource; 2] = [&kc, &bw];

        // New login to Keychain.
        let r = save_to_in(&sources, KEYCHAIN_ID, &login("https://github.com", "ana@acme.com", "pw1"), WORK).unwrap();
        assert_eq!(r, SavedOutcome { source_in: "in the Hail Keychain".into(), updated: false, fallback: None });

        // Changed password updates in place and old one is gone.
        let r = save_to_in(&sources, KEYCHAIN_ID, &login("https://github.com", "ana@acme.com", "pw2"), WORK).unwrap();
        assert!(r.updated && r.fallback.is_none());
        let saved = kc.logins.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].password, "pw2");
        assert_eq!(saved[0].persona(), WORK);
        drop(saved);

        // Saving to Bitwarden works through the same trait seam.
        let r = save_to_in(&sources, "bitwarden", &login("https://acme.test", "ana@acme.com", "bw-pw"), WORK).unwrap();
        assert_eq!(r, SavedOutcome { source_in: "in Bitwarden".into(), updated: false, fallback: None });
        assert_eq!(bw.logins.lock().unwrap().len(), 1);

        // Organization vault permission refusal falls back to Hail Keychain and says why.
        let bw_ro = MemSource { id: "bitwarden", name: "Bitwarden", in_phrase: None, logins: Default::default(), deny: Some("read-only collection"), fail: None };
        let sources_ro: [&dyn LoginSource; 2] = [&kc, &bw_ro];
        let r = save_to_in(&sources_ro, "bitwarden", &login("https://org.test", "ana@acme.com", "org-pw"), WORK).unwrap();
        assert_eq!(r.source_in, "in the Hail Keychain");
        assert_eq!(r.fallback, Some(("Bitwarden", "read-only collection".into())));
        assert!(kc.logins.lock().unwrap().iter().any(|l| l.origin == "https://org.test" && l.persona() == WORK));

        // Hard errors (e.g. Touch ID cancelled) propagate without silently falling back.
        let bw_locked = MemSource { id: "bitwarden", name: "Bitwarden", in_phrase: None, logins: Default::default(), deny: None, fail: Some("Touch ID cancelled") };
        let sources_err: [&dyn LoginSource; 2] = [&kc, &bw_locked];
        assert_eq!(save_to_in(&sources_err, "bitwarden", &login("https://locked.test", "ana", "p"), WORK).unwrap_err(), "Touch ID cancelled");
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
        assert_eq!(merge(vec![login("https://example.com", "ana", "pw1"), login("http://example.com", "ana", "pw2")], FIRST).unwrap(), (2, 0));
        assert_eq!(merge(vec![login("https://example.com", "ana", "pw3")], FIRST).unwrap(), (0, 1));
        assert_eq!(load().unwrap().len(), 2);
        let reveal_first = |url: &str| find(url).first().map(|a| reveal(a).unwrap());
        assert_eq!(reveal_first("https://example.com/path").as_deref(), Some("pw3"));
        assert_eq!(reveal_first("http://example.com/").as_deref(), Some("pw2"));
        assert!(find("https://www.example.com/").is_empty());
        assert!(find("https://example.com:8443/").is_empty());
        assert!(remove("https://example.com", "nobody", FIRST).unwrap() == false);
        assert!(remove("https://example.com", "ana", WORK).unwrap() == false, "Work has no such login");
        assert!(remove("https://example.com", "ana", FIRST).unwrap());
        assert!(remove("http://example.com", "ana", FIRST).unwrap());
        // Last removal deletes the Keychain item itself.
        assert_eq!(keychain::get(&svc, ACCOUNT).unwrap(), None);
        println!("vault round trip ok on service {svc}");
    }
}
