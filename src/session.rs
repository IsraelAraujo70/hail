//! Open tabs remembered across launches, in `~/Library/Application Support/voice-browser/session.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::START;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Session {
    pub tabs: Vec<String>,
    pub active: usize,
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
        let mut tabs = Vec::new();
        let mut mapped_active = 0;
        for (i, u) in urls.into_iter().enumerate() {
            if let Some(clean) = restorable(u) {
                if i <= active {
                    mapped_active = tabs.len();
                }
                tabs.push(clean);
            }
        }
        if tabs.is_empty() {
            mapped_active = 0;
        } else {
            mapped_active = mapped_active.min(tabs.len() - 1);
        }
        Self { tabs, active: mapped_active }
    }

    pub fn load() -> Option<Self> {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed: Self = serde_json::from_str(&raw).ok()?;
        let clean = Self::from_tabs(parsed.tabs.iter().map(String::as_str), parsed.active);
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
    launch_urls: Vec<String>,
    restore_tabs: bool,
    simulating: bool,
    saved: Option<Session>,
) -> (Vec<String>, usize) {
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
    fn session_round_trips_and_clears_on_disk() {
        let path = scratch("roundtrip");
        clear_at(&path);
        assert_eq!(Session::load_from(&path), None);

        let s = Session { tabs: vec!["https://a.test/".into(), "https://b.test/".into()], active: 1 };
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
        let bad_active = Some(Session { tabs: vec!["https://a.test/".into()], active: 99 });
        assert_eq!(startup_tabs(vec![], vec![], true, false, bad_active), (vec!["https://a.test/".into()], 0));
    }
}
