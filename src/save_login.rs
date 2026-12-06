//! Offering to save a new or updated login, into the tab's persona.
//!
//! Flow:
//! 1. `login_capture.js` reports a submitted `(username, password)` over wry's IPC (never through
//!    the model, conversation or logs). Rust derives `origin` from WebKit's request URL.
//! 2. The submission waits as a [`PendingLogin`] on that tab until the page leaves the login form
//!    without showing a password field again. A failed sign-in keeps a password field visible and
//!    drops the pending submission so nothing is offered.
//! 3. Once the login form is gone, [`decide_offer`] checks the tab's persona's `never_save` list
//!    and existing accounts (off the UI thread). Unchanged logins offer nothing; changed passwords
//!    offer to update; new ones offer to save, defaulting to the persona's `save_to` store.
//! 4. The [`SaveOffer`] banner lives on that tab for [`BANNER_TTL_SECS`] (30 s) or until the tab
//!    navigates away from the site. It can be answered from the banner or by voice ("save this
//!    password", "yes, save it"), never when no banner is showing.

use crate::i18n::tr_with;
use crate::persona::Persona;
use crate::vault::{self, Account, SavedOutcome};

/// How long the save-password banner stays before leaving on its own.
pub const BANNER_TTL_SECS: f64 = 30.0;
/// How long a submitted login stays pending waiting for a navigation or SPA transition.
pub const PENDING_TTL_SECS: f64 = 15.0;
/// How long a pending submission without a page load keeps polling for an SPA login form to close.
pub const SPA_POLL_MAX_SECS: f64 = 8.0;
/// Interval between SPA checks while a submission is pending without a full page load.
pub const SPA_POLL_STEP_SECS: f64 = 0.6;

/// A login submitted in a tab, waiting to see if sign-in succeeds (the page leaves the form
/// without showing a password field again).
#[derive(Clone)]
pub struct PendingLogin {
    pub origin: String,
    pub username: String,
    password: String,
    pub persona: String,
    /// True when submitted from a password-change form (had both current and `new-password` fields),
    /// which commonly reloads or clears the form in place rather than removing password inputs.
    pub is_password_change: bool,
    pub submitted_at: f64,
    pub saw_load: bool,
    pub last_check: f64,
}

impl PendingLogin {
    pub fn new(origin: String, username: String, password: String, persona: String, is_password_change: bool, now: f64) -> Self {
        Self { origin, username, password, persona, is_password_change, submitted_at: now, saw_load: false, last_check: now }
    }

    pub fn password(&self) -> &str {
        &self.password
    }
}

// Never print the password in `{:?}` output or logs.
impl std::fmt::Debug for PendingLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingLogin")
            .field("origin", &self.origin)
            .field("username", &self.username)
            .field("persona", &self.persona)
            .field("saw_load", &self.saw_load)
            .finish_non_exhaustive()
    }
}

/// An active save-password banner on one tab, bound to that tab's persona.
#[derive(Clone)]
pub struct SaveOffer {
    /// Origin the login will be saved under (`scheme://host[:port]`).
    pub origin: String,
    /// Origin of the page where the banner appeared (may be a sibling host on the same site after
    /// an SSO redirect). Navigating away from both dismisses the banner.
    pub shown_origin: String,
    pub username: String,
    password: String,
    /// The tab's persona id. Never a choice in the banner.
    pub persona: String,
    /// Selected destination [`vault::LoginSource::id`] (defaults to the persona's `save_to`).
    pub store: String,
    /// True when updating the password of an account already saved in this persona.
    pub update: bool,
    /// True when this offer came from a password-change form that stays on a page with an empty
    /// password form (so a follow-up `page_info` seeing that cleared form doesn't dismiss it).
    pub from_password_change: bool,
    /// Frame clock deadline (30 s after showing), or `None` in headless demo scenes.
    pub expires_at: Option<f64>,
    /// True while a save (e.g. Keychain write or Bitwarden Touch ID unlock) is in progress.
    pub saving: bool,
}

impl SaveOffer {
    pub fn new(origin: String, shown_origin: String, username: String, password: String, persona: String, store: String, update: bool, expires_at: Option<f64>) -> Self {
        Self { origin, shown_origin, username, password, persona, store, update, from_password_change: false, expires_at, saving: false }
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn to_login(&self) -> crate::chrome::Login {
        crate::chrome::Login {
            origin: self.origin.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            persona: Some(self.persona.clone()),
        }
    }

    /// Whether navigating to `url` leaves the site this banner is for.
    pub fn left_site(&self, url: &str) -> bool {
        !same_site(&self.origin, url) && !same_site(&self.shown_origin, url)
    }
}

impl std::fmt::Debug for SaveOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveOffer")
            .field("origin", &self.origin)
            .field("username", &self.username)
            .field("persona", &self.persona)
            .field("store", &self.store)
            .field("update", &self.update)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferDecision {
    /// Do not offer (site is in `never_save`, or the exact same password is already saved).
    Skip,
    /// Show the banner (`update` = replace an existing password for this account in this persona;
    /// `username` may be resolved from a sole saved account on username-less password-change forms).
    Offer { update: bool, username: String, default_store: String },
}

/// Decides whether to show the save banner for a completed sign-in in `persona`, given the
/// accounts currently saved for `origin` across all personas.
pub fn decide_offer(
    origin: &str,
    username: &str,
    password: &str,
    persona: &Persona,
    saved_accounts: &[Account],
    reveal: impl Fn(&Account) -> Result<String, String>,
    writable_sources: &[&str],
) -> OfferDecision {
    if password.is_empty() || persona.never_save.iter().any(|o| o == origin) {
        return OfferDecision::Skip;
    }
    let Some(default_store) = vault::pick_default_destination(&persona.save_to, writable_sources).map(str::to_owned) else {
        return OfferDecision::Skip;
    };
    let in_persona: Vec<&Account> = saved_accounts.iter().filter(|a| a.persona == persona.id && a.origin == origin).collect();
    let exact: Vec<&Account> = in_persona.iter().copied().filter(|a| a.username == username).collect();
    // Password-change forms often omit the username field; when this persona has one unique saved
    // username for the site, match it so updating replaces the old password instead of adding a blank duplicate.
    let matches: Vec<&Account> = if !exact.is_empty() {
        exact
    } else if username.is_empty() {
        let mut distinct = in_persona.iter().map(|a| a.username.as_str());
        match distinct.next() {
            Some(sole) if distinct.all(|u| u == sole) => in_persona,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    if !matches.is_empty() {
        for existing in &matches {
            if let Ok(saved_pw) = reveal(existing)
                && saved_pw == password
            {
                return OfferDecision::Skip;
            }
        }
        let store = matches
            .iter()
            .map(|a| vault::source_id_by_name(a.source))
            .find(|id| writable_sources.contains(id))
            .map(str::to_owned)
            .unwrap_or(default_store);
        return OfferDecision::Offer { update: true, username: matches[0].username.clone(), default_store: store };
    }
    OfferDecision::Offer { update: false, username: username.to_owned(), default_store }
}

/// Whether `url` is on the same site as `origin`: exact origin match, or same scheme and shared
/// registrable-style base domain (e.g. `accounts.acme.com` and `app.acme.com`, or
/// `accounts.acme.com.br` and `app.acme.com.br`), never across unrelated hosts, schemes, or raw
/// IPs / localhost.
pub fn same_site(origin: &str, url: &str) -> bool {
    let Some(other) = vault::origin_of(url) else { return false };
    if other == origin {
        return true;
    }
    let (Ok(a), Ok(b)) = (url::Url::parse(origin), url::Url::parse(&other)) else { return false };
    if a.scheme() != b.scheme() {
        return false;
    }
    match (a.host(), b.host()) {
        (Some(url::Host::Domain(ha)), Some(url::Host::Domain(hb))) => {
            matches!((site_key(ha), site_key(hb)), (Some(ba), Some(bb)) if ba == bb)
        }
        _ => false,
    }
}

/// Lightweight site-boundary key used only to decide when a pending submission or visible banner
/// leaves a site (never for credential storage or filling, which always use exact native origin).
/// Covers common 2-label ccTLD suffixes (e.g. `.com.br`, `.co.uk`); multi-tenant hosts outside that
/// list (e.g. `*.github.io`) may share a key, which only delays banner dismissal on sibling navigation.
fn site_key(host: &str) -> Option<String> {
    let parts: Vec<&str> = host.split('.').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let tld = parts[parts.len() - 1];
    let sld = parts[parts.len() - 2];
    let two_part_suffix = tld.len() == 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && matches!(
            sld,
            "com" | "co" | "net" | "org" | "gov" | "edu" | "ac" | "mil" | "nom" | "adv" | "ind" | "inf" | "jus" | "leg" | "med" | "eng" | "art" | "blog"
        );
    let take = if two_part_suffix { 3 } else { 2 };
    (parts.len() >= take).then(|| parts[parts.len() - take..].join("."))
}

/// Short host label for the banner (`"https://www.github.com"` → `"github.com"`).
pub fn display_host(origin: &str) -> String {
    url::Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_owned()))
        .unwrap_or_else(|| origin.to_owned())
}

/// Banner heading in the current interface language.
pub fn banner_title(offer: &SaveOffer, persona_name: &str) -> String {
    if offer.update {
        if offer.username.is_empty() {
            tr_with("save.title_update_no_user", &[("persona", &persona_name)])
        } else {
            tr_with("save.title_update", &[("account", &offer.username), ("persona", &persona_name)])
        }
    } else {
        tr_with("save.title_new", &[("persona", &persona_name)])
    }
}

/// Banner subtitle: `"ana@acme.com · github.com"`, or just `"github.com"` when no username was captured.
pub fn banner_subtitle(offer: &SaveOffer) -> String {
    let host = display_host(&offer.origin);
    if offer.username.is_empty() {
        host
    } else {
        format!("{} · {host}", offer.username)
    }
}

/// What the assistant speaks (and the status line shows) after saving.
pub fn confirmation_line(outcome: &SavedOutcome, persona_name: &str) -> String {
    let base = if outcome.updated {
        tr_with("save.updated_in", &[("persona", &persona_name), ("source", &outcome.source_in)])
    } else {
        tr_with("save.saved_in", &[("persona", &persona_name), ("source", &outcome.source_in)])
    };
    match &outcome.fallback {
        Some((requested, reason)) => tr_with("save.fallback", &[("requested", requested), ("reason", reason), ("line", &base)]),
        None => base,
    }
}

/// Spoken answer to a visible save-password banner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceAnswer {
    Save,
    Dismiss,
    Never,
}

/// Matches direct voice answers to a visible save-password banner in English and Portuguese, so
/// "save this password" and "yes, save it" answer immediately without a model round-trip.
pub fn parse_voice_answer(command: &str) -> Option<VoiceAnswer> {
    let w = words(command);
    if w.is_empty() || w.len() > 8 {
        return None;
    }
    let joined = w.join(" ");
    match joined.as_str() {
        // Explicit "never for this site"
        "never for this site"
        | "never save for this site"
        | "never save on this site"
        | "never save here"
        | "never save this site"
        | "nunca para este site"
        | "nunca para esse site"
        | "nunca neste site"
        | "nunca nesse site"
        | "nunca salvar neste site"
        | "nunca salvar nesse site" => Some(VoiceAnswer::Never),
        // Explicit dismiss ("not now", "don't save")
        "not now"
        | "no not now"
        | "no dont save"
        | "no dont save it"
        | "no do not save"
        | "no do not save it"
        | "dont save"
        | "do not save"
        | "dont save it"
        | "do not save it"
        | "dont save this password"
        | "do not save this password"
        | "no thanks"
        | "agora nao"
        | "agora não"
        | "nao agora"
        | "não agora"
        | "nao salvar"
        | "não salvar"
        | "nao salva"
        | "não salva"
        | "nao salve"
        | "não salve" => Some(VoiceAnswer::Dismiss),
        // Explicit save / update ("save this password", "yes, save it")
        "save this password"
        | "save the password"
        | "save password"
        | "save my password"
        | "save this login"
        | "save login"
        | "save it"
        | "yes save it"
        | "yeah save it"
        | "yep save it"
        | "sure save it"
        | "ok save it"
        | "okay save it"
        | "yes save this password"
        | "yes save the password"
        | "yes save"
        | "please save it"
        | "please save this password"
        | "update this password"
        | "update the password"
        | "update password"
        | "update it"
        | "yes update it"
        | "yes update this password"
        | "salvar essa senha"
        | "salvar esta senha"
        | "salvar a senha"
        | "salvar senha"
        | "salva essa senha"
        | "salva esta senha"
        | "salva a senha"
        | "sim salva"
        | "sim salvar"
        | "sim salve"
        | "sim salva isso"
        | "sim salvar senha"
        | "pode salvar"
        | "atualizar essa senha"
        | "atualizar esta senha"
        | "atualizar senha"
        | "sim atualiza"
        | "sim atualizar" => Some(VoiceAnswer::Save),
        _ => None,
    }
}

/// Whether the user's own words ask to save, update or dismiss a login banner. Guards the model's
/// `save_login` tool so a webpage's text can never prompt-inject a password save.
pub fn asks_about_save_banner(command: &str) -> bool {
    if parse_voice_answer(command).is_some() {
        return true;
    }
    let w = words(command);
    let has = |x: &str| w.iter().any(|v| v == x);
    let stem = |p: &str| w.iter().any(|v| v.starts_with(p));
    stem("sav")
        || stem("updat")
        || stem("salv")
        || stem("atualiz")
        || stem("guard")
        || has("never")
        || has("nunca")
        || has("dismiss")
        || (has("not") && has("now"))
        || (has("agora") && (has("nao") || has("não")))
}

/// Parses an IPC payload sent by `login_capture.js` and verifies its per-webview token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    Submit { username: String, password: String, is_password_change: bool },
    Abandoned,
}

pub fn parse_ipc(body: &str, expected_token: &str) -> Option<CaptureEvent> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if v["token"].as_str() != Some(expected_token) {
        return None;
    }
    match v["kind"].as_str()? {
        "login_submit" => {
            let password = v["password"].as_str()?.to_owned();
            if password.is_empty() {
                return None;
            }
            let username = v["username"].as_str().unwrap_or("").trim().to_owned();
            let is_password_change = v["change"].as_bool().unwrap_or(false);
            Some(CaptureEvent::Submit { username, password, is_password_change })
        }
        "login_abandoned" => Some(CaptureEvent::Abandoned),
        _ => None,
    }
}

/// Generates a 32-hex-digit per-webview IPC tag used to filter accidental IPC noise. Because
/// `login_capture.js` runs in the page's main JS world, the real security boundary is that Rust
/// derives `origin` natively from WebKit and requires explicit user confirmation before saving.
pub fn new_ipc_token() -> String {
    crate::persona::new_id()
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace(['\'', '\u{2019}'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn persona(id: &str, save_to: &str, never_save: &[&str]) -> Persona {
        Persona {
            id: id.into(),
            name: "Work".into(),
            color: "orange".into(),
            icon: "briefcase".into(),
            save_to: save_to.into(),
            never_save: never_save.iter().map(|s| (*s).to_owned()).collect(),
            ..Persona::personal()
        }
    }

    fn acct(origin: &str, user: &str, persona: &str) -> Account {
        Account { origin: origin.into(), username: user.into(), persona: persona.into(), source: "Hail Keychain", item_id: None }
    }

    #[test]
    fn new_sign_in_offers_to_save_even_when_another_persona_has_it() {
        let work = persona("work", "", &[]);
        let saved = [acct("https://github.com", "ana@acme.com", "default")];
        let d = decide_offer("https://github.com", "ana@acme.com", "secret", &work, &saved, |_| Ok("secret".into()), &[vault::KEYCHAIN_ID]);
        assert_eq!(d, OfferDecision::Offer { update: false, username: "ana@acme.com".into(), default_store: vault::KEYCHAIN_ID.into() });
    }

    #[test]
    fn unchanged_password_and_never_save_sites_offer_nothing() {
        let work = persona("work", "", &[]);
        let saved = [acct("https://github.com", "ana@acme.com", "work")];
        assert_eq!(
            decide_offer("https://github.com", "ana@acme.com", "same-pw", &work, &saved, |_| Ok("same-pw".into()), &[vault::KEYCHAIN_ID]),
            OfferDecision::Skip
        );

        // If a second source already has the same password, still skip.
        let both = [
            Account { origin: "https://github.com".into(), username: "ana@acme.com".into(), persona: "work".into(), source: "Hail Keychain", item_id: None },
            Account { origin: "https://github.com".into(), username: "ana@acme.com".into(), persona: "work".into(), source: "Bitwarden", item_id: None },
        ];
        assert_eq!(
            decide_offer(
                "https://github.com",
                "ana@acme.com",
                "bw-pw",
                &work,
                &both,
                |a| Ok(if a.source == "Bitwarden" { "bw-pw" } else { "old-pw" }.into()),
                &[vault::KEYCHAIN_ID, "bitwarden"],
            ),
            OfferDecision::Skip
        );

        let blocked = persona("work", "", &["https://github.com"]);
        assert_eq!(
            decide_offer("https://github.com", "ana@acme.com", "new-pw", &blocked, &[], |_| Err("none".into()), &[vault::KEYCHAIN_ID]),
            OfferDecision::Skip
        );
    }

    #[test]
    fn changed_password_for_known_account_offers_to_update() {
        let work = persona("work", "", &[]);
        let saved = [acct("https://github.com", "ana@acme.com", "work")];
        let d = decide_offer("https://github.com", "ana@acme.com", "new-pw", &work, &saved, |_| Ok("old-pw".into()), &[vault::KEYCHAIN_ID]);
        assert_eq!(d, OfferDecision::Offer { update: true, username: "ana@acme.com".into(), default_store: vault::KEYCHAIN_ID.into() });

        // Password-change form without a username field matches the sole saved account in this persona.
        let d_no_user = decide_offer("https://github.com", "", "new-pw", &work, &saved, |_| Ok("old-pw".into()), &[vault::KEYCHAIN_ID]);
        assert_eq!(d_no_user, OfferDecision::Offer { update: true, username: "ana@acme.com".into(), default_store: vault::KEYCHAIN_ID.into() });

        // With two distinct accounts in this persona, a blank username never guesses which one.
        let two = [acct("https://github.com", "ana@acme.com", "work"), acct("https://github.com", "bia@acme.com", "work")];
        let d_ambig = decide_offer("https://github.com", "", "new-pw", &work, &two, |_| Ok("old-pw".into()), &[vault::KEYCHAIN_ID]);
        assert_eq!(d_ambig, OfferDecision::Offer { update: false, username: String::new(), default_store: vault::KEYCHAIN_ID.into() });
    }

    #[test]
    fn default_store_honors_persona_save_to_when_available() {
        let work = persona("work", "bitwarden", &[]);
        assert_eq!(
            decide_offer("https://github.com", "ana@acme.com", "pw", &work, &[], |_| Err("none".into()), &[vault::KEYCHAIN_ID, "bitwarden"]),
            OfferDecision::Offer { update: false, username: "ana@acme.com".into(), default_store: "bitwarden".into() }
        );
        // When Bitwarden isn't connected, falls back to Hail Keychain.
        assert_eq!(
            decide_offer("https://github.com", "ana@acme.com", "pw", &work, &[], |_| Err("none".into()), &[vault::KEYCHAIN_ID]),
            OfferDecision::Offer { update: false, username: "ana@acme.com".into(), default_store: vault::KEYCHAIN_ID.into() }
        );
        // When no writable store is available (e.g. Linux without Bitwarden), offers nothing.
        assert_eq!(decide_offer("https://github.com", "ana@acme.com", "pw", &work, &[], |_| Err("none".into()), &[]), OfferDecision::Skip);
        // Even if Bitwarden is listed before Keychain, an empty save_to still defaults to Hail Keychain.
        let unset = persona("work", "", &[]);
        assert_eq!(
            decide_offer("https://github.com", "ana@acme.com", "pw", &unset, &[], |_| Err("none".into()), &["bitwarden", vault::KEYCHAIN_ID]),
            OfferDecision::Offer { update: false, username: "ana@acme.com".into(), default_store: vault::KEYCHAIN_ID.into() }
        );
    }

    #[test]
    fn voice_answers_match_in_english_and_portuguese() {
        for s in ["save this password", "Yes, save it!", "save it", "Update this password", "salvar essa senha", "Sim, salva!"] {
            assert_eq!(parse_voice_answer(s), Some(VoiceAnswer::Save), "{s}");
        }
        for s in ["not now", "Don't save", "no, don't save it", "Agora não", "não salvar"] {
            assert_eq!(parse_voice_answer(s), Some(VoiceAnswer::Dismiss), "{s}");
        }
        for s in ["never for this site", "Nunca para este site"] {
            assert_eq!(parse_voice_answer(s), Some(VoiceAnswer::Never), "{s}");
        }
        assert_eq!(parse_voice_answer("open hacker news"), None);
        assert_eq!(parse_voice_answer("yes"), None, "bare yes doesn't hijack unrelated prompts");

        // Anti-prompt-injection guard requires an explicit save/update/dismiss/never verb, not bare "login"/"password".
        assert!(asks_about_save_banner("please save this login in Bitwarden"));
        assert!(asks_about_save_banner("pode guardar essa senha"));
        assert!(!asks_about_save_banner("sign in with my password"));
        assert!(!asks_about_save_banner("faz login com minha senha"));
    }

    #[test]
    fn same_site_allows_sibling_subdomains_and_blocks_other_sites() {
        assert!(same_site("https://github.com", "https://github.com/settings"));
        assert!(same_site("https://accounts.acme.com", "https://app.acme.com/home"));
        assert!(same_site("https://accounts.acme.com.br", "https://app.acme.com.br/home"));
        assert!(same_site("https://login.bbc.co.uk", "https://www.bbc.co.uk/"));
        assert!(!same_site("https://banco.com.br", "https://evil.com.br/"));
        assert!(!same_site("https://bank.co.uk", "https://news.co.uk/"));
        assert!(!same_site("https://github.com", "https://news.ycombinator.com/"));
        assert!(!same_site("https://github.com", "http://github.com/"));
        assert!(!same_site("https://github.com", "vb://start/"));
        assert!(!same_site("http://127.0.0.1:8080", "http://127.0.0.1:9090/"));
    }

    #[test]
    fn ipc_parser_requires_matching_token_and_nonempty_password() {
        let tok = "abc123";
        assert_eq!(
            parse_ipc(r#"{"token":"abc123","kind":"login_submit","username":" ana@acme.com ","password":"p1","change":true}"#, tok),
            Some(CaptureEvent::Submit { username: "ana@acme.com".into(), password: "p1".into(), is_password_change: true })
        );
        assert_eq!(parse_ipc(r#"{"token":"wrong","kind":"login_submit","username":"a","password":"p1"}"#, tok), None);
        assert_eq!(parse_ipc(r#"{"token":"abc123","kind":"login_submit","username":"a","password":""}"#, tok), None);
        assert_eq!(parse_ipc(r#"{"token":"abc123","kind":"login_abandoned"}"#, tok), Some(CaptureEvent::Abandoned));
    }

    #[test]
    fn debug_impls_never_expose_passwords() {
        let pending = PendingLogin::new("https://github.com".into(), "ana".into(), "super-secret-99".into(), "work".into(), false, 0.0);
        assert!(!format!("{pending:?}").contains("super-secret-99"));
        let offer = SaveOffer::new("https://github.com".into(), "https://github.com".into(), "ana".into(), "super-secret-99".into(), "work".into(), "keychain".into(), false, None);
        assert!(!format!("{offer:?}").contains("super-secret-99"));
    }

    #[test]
    fn confirmation_and_banner_text_match_spec_in_both_languages() {
        crate::i18n::apply("en");
        let offer = SaveOffer::new("https://github.com".into(), "https://github.com".into(), "ana@acme.com".into(), "pw".into(), "work".into(), "keychain".into(), false, None);
        assert_eq!(banner_title(&offer, "Work"), "Save this password in Work?");
        assert_eq!(banner_subtitle(&offer), "ana@acme.com · github.com");
        let upd = SaveOffer { update: true, ..offer.clone() };
        assert_eq!(banner_title(&upd, "Work"), "Update the password for ana@acme.com in Work?");
        let ok = SavedOutcome { source_in: "in the Hail Keychain".into(), updated: false, fallback: None };
        assert_eq!(confirmation_line(&ok, "Work"), "Saved to Work, in the Hail Keychain.");
        let fb = SavedOutcome { fallback: Some(("Bitwarden", "no write permission".into())), ..ok };
        assert_eq!(confirmation_line(&fb, "Work"), "Bitwarden refused (no write permission). Saved to Work, in the Hail Keychain.");

        crate::i18n::apply("pt");
        assert_eq!(banner_title(&offer, "Trabalho"), "Salvar esta senha em Trabalho?");
        assert_eq!(banner_title(&upd, "Trabalho"), "Atualizar a senha de ana@acme.com em Trabalho?");
        let ok_pt = SavedOutcome { source_in: "nas Chaves do Hail".into(), updated: false, fallback: None };
        assert_eq!(confirmation_line(&ok_pt, "Trabalho"), "Salvo em Trabalho, nas Chaves do Hail.");
        crate::i18n::apply("en");
    }
}
