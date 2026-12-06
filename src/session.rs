//! Open tabs remembered across launches, in `~/Library/Application Support/voice-browser/session.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::START;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Session {
    pub tabs: Vec<String>,
    pub active: usize,
    /// Each tab's persona id, by position. Empty in sessions saved before personas: those tabs
    /// reopen in the first persona.
    pub personas: Vec<String>,
}

/// Only web pages and the Start Page belong in a restored session (never internal command links or
/// local files). Blank tabs normalize to the Start Page.
fn restorable(url: &str) -> Option<String> {
    let u = url.trim();
    if u.is_empty() || u == "about:blank" || u == START || u == START.trim_end_matches('/') {
        return Some(START.into());
    }
    if u.starts_with("http://") || u.starts_with("https://") {
        return Some(u.to_owned());
    }
    None
}

impl Session {
    fn path() -> PathBuf {
        crate::config::dir().join("session.json")
    }

    /// Builds a clean session from open tab URLs and the active index, dropping anything that
    /// shouldn't be restored and keeping `active` on the same tab.
    pub fn from_tabs<'a>(urls: impl IntoIterator<Item = &'a str>, active: usize) -> Self {
        Self { personas: Vec::new(), ..Self::from_entries(urls.into_iter().map(|u| (u, "")), active) }
    }

    /// [`from_tabs`](Self::from_tabs) for tabs with their persona ids, kept in step with the URLs.
    pub fn from_entries<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>, active: usize) -> Self {
        let mut tabs = Vec::new();
        let mut personas = Vec::new();
        let mut mapped_active = 0;
        for (i, (u, persona)) in entries.into_iter().enumerate() {
            if let Some(clean) = restorable(u) {
                if i <= active {
                    mapped_active = tabs.len();
                }
                tabs.push(clean);
                personas.push(persona.to_owned());
            }
        }
        if tabs.is_empty() {
            mapped_active = 0;
        } else {
            mapped_active = mapped_active.min(tabs.len() - 1);
        }
        // A session with no persona on any tab reads the same as one saved before personas.
        if personas.iter().all(String::is_empty) {
            personas.clear();
        }
        Self { tabs, active: mapped_active, personas }
    }

    /// The persona id saved for tab `i`, if the session has one.
    pub fn persona(&self, i: usize) -> Option<&str> {
        self.personas.get(i).map(String::as_str).filter(|p| !p.is_empty())
    }

    pub fn load() -> Option<Self> {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed: Self = serde_json::from_str(&raw).ok()?;
        let persona = |i: usize| parsed.personas.get(i).map_or("", String::as_str);
        let clean = Self::from_entries(parsed.tabs.iter().enumerate().map(|(i, u)| (u.as_str(), persona(i))), parsed.active);
        (!clean.tabs.is_empty()).then_some(clean)
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let dir = path.parent().expect("session path has parent");
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)
    }
}

pub fn clear() {
    clear_at(&Session::path());
}

pub fn clear_at(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Which tabs to open at launch and which index should be active.
///
/// When `restore_tabs` is enabled (and this isn't a simulated test run), saved tabs reopen in their
/// saved order. Any URLs passed on the command line or opened from another app are appended and the
/// first of those becomes active, so clicking a link doesn't discard the previous session.
pub fn startup_tabs(
    cli_urls: Vec<String>,
    mut launch_urls: Vec<String>,
    restore_tabs: bool,
    simulating: bool,
    saved: Option<Session>,
) -> (Vec<String>, usize) {
    // On Linux Rune's `on_open_url` also delivers URL arguments from argv at launch, so drop one
    // matching launch URL per CLI URL to avoid opening every command-line tab twice. Compare as
    // parsed URLs too because `agent::normalize_url` keeps `"https://example.com"` while
    // `web_link` canonicalizes it to `"https://example.com/"`.
    let same_url = |a: &str, b: &str| a == b || url::Url::parse(a).ok().zip(url::Url::parse(b).ok()).is_some_and(|(x, y)| x == y);
    for u in &cli_urls {
        if let Some(i) = launch_urls.iter().position(|l| same_url(l, u)) {
            launch_urls.remove(i);
        }
    }
    let mut extra = cli_urls;
    extra.extend(launch_urls);
    if !simulating && restore_tabs {
        if let Some(mut s) = saved.filter(|s| !s.tabs.is_empty()) {
            if extra.is_empty() {
                let active = s.active.min(s.tabs.len() - 1);
                return (s.tabs, active);
            }
            let active = s.tabs.len();
            s.tabs.extend(extra);
            return (s.tabs, active);
        }
    }
    if extra.is_empty() {
        (vec![START.into()], 0)
    } else {
        (extra, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        crate::config::dir().join(format!("test-session-{name}.json"))
    }

    #[test]
    fn duplicate_cli_and_launch_urls_open_once() {
        let (tabs, active) = startup_tabs(
            vec!["https://a.example".into(), "https://b.example/path".into()],
            vec!["https://a.example/".into(), "https://b.example/path".into()],
            true,
            false,
            None,
        );
        assert_eq!(tabs, vec!["https://a.example", "https://b.example/path"]);
        assert_eq!(active, 0);
    }

    #[test]
    fn from_tabs_keeps_web_and_start_pages_and_drops_unsafe_schemes() {
        let s = Session::from_tabs(
            [
                "https://github.com/",
                "vb://command/?q=open",
                "about:blank",
                "file:///etc/passwd",
                "https://news.ycombinator.com/",
            ],
            4,
        );
        assert_eq!(s.tabs, ["https://github.com/", START, "https://news.ycombinator.com/"]);
        assert_eq!(s.active, 2);
    }

    #[test]
    fn personas_stay_with_their_tabs_and_old_sessions_still_load() {
        let s = Session::from_entries([("https://work.test/", "w"), ("file:///etc/passwd", "w"), ("https://home.test/", "p")], 2);
        assert_eq!((s.tabs.len(), s.persona(0), s.persona(1), s.active), (2, Some("w"), Some("p"), 1), "a dropped tab takes its persona with it");

        let path = scratch("personas");
        s.save_to(&path).unwrap();
        assert_eq!(Session::load_from(&path).unwrap().persona(1), Some("p"));

        // Saved before personas existed: every tab reopens in the first persona.
        std::fs::write(&path, r#"{"tabs":["https://a.test/"],"active":0}"#).unwrap();
        assert_eq!(Session::load_from(&path).unwrap().persona(0), None);
        clear_at(&path);
    }

    #[test]
    fn session_round_trips_and_clears_on_disk() {
        let path = scratch("roundtrip");
        clear_at(&path);
        assert_eq!(Session::load_from(&path), None);

        let s = Session { tabs: vec!["https://a.test/".into(), "https://b.test/".into()], active: 1, personas: vec![] };
        s.save_to(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(Session::load_from(&path), Some(s));

        clear_at(&path);
        assert_eq!(Session::load_from(&path), None);
    }

    #[test]
    fn startup_tabs_restores_session_respects_setting_and_appends_launch_links() {
        let saved = Some(Session {
            tabs: vec!["https://a.test/".into(), "https://b.test/".into(), "https://c.test/".into()],
            active: 1,
            personas: vec![],
        });

        // Normal launch with restore enabled: restores saved tabs and active index.
        assert_eq!(
            startup_tabs(vec![], vec![], true, false, saved.clone()),
            (vec!["https://a.test/".into(), "https://b.test/".into(), "https://c.test/".into()], 1)
        );

        // Opened via a link from another app: keeps saved tabs and focuses the new link.
        assert_eq!(
            startup_tabs(vec![], vec!["https://link.test/".into()], true, false, saved.clone()),
            (vec!["https://a.test/".into(), "https://b.test/".into(), "https://c.test/".into(), "https://link.test/".into()], 3)
        );

        // Restore disabled in Settings: starts fresh with the Start Page.
        assert_eq!(
            startup_tabs(vec![], vec![], false, false, saved.clone()),
            (vec![START.into()], 0)
        );

        // Simulated run ignores saved session.
        assert_eq!(
            startup_tabs(vec![], vec![], true, true, saved.clone()),
            (vec![START.into()], 0)
        );

        // Out-of-bounds saved active index is clamped safely.
        let bad_active = Some(Session { tabs: vec!["https://a.test/".into()], active: 99, personas: vec![] });
        assert_eq!(startup_tabs(vec![], vec![], true, false, bad_active), (vec!["https://a.test/".into()], 0));
    }
}
