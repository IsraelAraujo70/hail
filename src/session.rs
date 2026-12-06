//! Open tabs and per-persona pinned tabs remembered across launches, in
//! `~/Library/Application Support/voice-browser/tabs.json` (beside `config.json`).
//!
//! If `tabs.json` does not exist yet, a legacy `session.json` is read once so upgrades keep their
//! tabs. Simulated (`--simulate`) and background (`VOICE_BROWSER_BACKGROUND`) runs never read or
//! write the real `tabs.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::START;

/// Maximum pinned tabs allowed per persona (one compact row of site icons).
pub const MAX_PINS_PER_PERSONA: usize = 8;

/// One saved tab or pin in `tabs.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct SavedTab {
    pub url: String,
    /// For pinned tabs that navigated away: the URL the pin returns to on ⌘W or reset.
    /// Omitted in JSON when empty or identical to `url`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    /// Name of the tab group this open tab belongs to, if any (pins never belong to a group).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// One persona's pinned tabs, open tabs, and tab groups, in display order.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct PersonaTabs {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<SavedTab>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<SavedTab>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<crate::groups::Group>,
}

/// Which tab was active when `tabs.json` was written.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct ActiveTab {
    pub persona: String,
    pub pinned: bool,
    pub index: usize,
}

/// Persisted tabs state (`tabs.json`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct TabsState {
    pub personas: BTreeMap<String, PersonaTabs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<ActiveTab>,
}

/// A tab to create (lazily) during startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredTab {
    pub persona: String,
    pub pinned: bool,
    pub group: Option<String>,
    pub url: String,
    pub home_url: String,
    pub title: String,
    pub icon: String,
}

/// Input entry for building a [`TabsState`] snapshot from live UI tabs.
pub struct TabEntry<'a> {
    pub persona: &'a str,
    pub pinned: bool,
    pub group: Option<&'a str>,
    pub url: &'a str,
    pub home_url: &'a str,
    pub title: &'a str,
    pub icon: &'a str,
}

/// Legacy `session.json` layout, read once when migrating to `tabs.json`.
#[derive(Deserialize, Default)]
#[serde(default)]
struct LegacySession {
    tabs: Vec<String>,
    active: usize,
    personas: Vec<String>,
}

/// Whether this process was launched in background test mode (`VOICE_BROWSER_BACKGROUND`).
pub fn is_background() -> bool {
    std::env::var_os("VOICE_BROWSER_BACKGROUND").is_some()
}

/// Only web pages and the Start Page belong in a restored open tab (never internal command links
/// or local files). Blank tabs normalize to the Start Page.
pub fn restorable_url(url: &str) -> Option<String> {
    let u = url.trim();
    if u.is_empty() || u == "about:blank" || u == START || u == START.trim_end_matches('/') {
        return Some(START.into());
    }
    if u.starts_with("http://") || u.starts_with("https://") || u == crate::HISTORY || u == crate::DOWNLOADS {
        return Some(u.to_owned());
    }
    None
}

/// Only real web pages (`http://` or `https://`) can be pinned.
pub fn pinnable_url(url: &str) -> Option<String> {
    let u = url.trim();
    if u.starts_with("http://") || u.starts_with("https://") {
        Some(u.to_owned())
    } else {
        None
    }
}

fn clean_icon(url: &str) -> String {
    let u = url.trim();
    if u.starts_with("http://") || u.starts_with("https://") {
        u.to_owned()
    } else {
        String::new()
    }
}

fn clean_pin(url: &str, home_url: &str, title: &str, icon: &str) -> Option<SavedTab> {
    let clean_home = pinnable_url(home_url);
    let clean_url = pinnable_url(url);
    let (url, home) = match (clean_url, clean_home) {
        (Some(u), Some(h)) => (u, h),
        (Some(u), None) => (u.clone(), u),
        (None, Some(h)) => (h.clone(), h),
        (None, None) => return None,
    };
    let home_url = if home == url { String::new() } else { home };
    Some(SavedTab { url, home_url, title: title.trim().to_owned(), icon: clean_icon(icon), group: None })
}

pub(crate) fn clean_open_tab(url: &str, title: &str, icon: &str, group: Option<&str>) -> Option<SavedTab> {
    let url = restorable_url(url)?;
    let group = group.map(|g| g.trim().to_owned()).filter(|g| !g.is_empty());
    Some(SavedTab { url, home_url: String::new(), title: title.trim().to_owned(), icon: clean_icon(icon), group })
}

impl TabsState {
    pub fn path() -> PathBuf {
        crate::config::dir().join("tabs.json")
    }

    fn legacy_path() -> PathBuf {
        crate::config::dir().join("session.json")
    }

    /// True if there are no pins, open tabs, or saved groups in any persona.
    pub fn is_empty(&self) -> bool {
        self.personas.values().all(|p| p.pins.is_empty() && p.tabs.is_empty() && p.groups.is_empty())
    }

    /// Builds a clean [`TabsState`] from live tabs and the active index.
    /// When `include_open_tabs` is false (e.g. `restore_tabs` is disabled), only pins are kept.
    pub fn from_entries<'a>(
        entries: impl IntoIterator<Item = TabEntry<'a>>,
        active: usize,
        include_open_tabs: bool,
    ) -> Self {
        let mut personas: BTreeMap<String, PersonaTabs> = BTreeMap::new();
        let mut active_tab = None;
        for (i, entry) in entries.into_iter().enumerate() {
            let persona_id = if entry.persona.trim().is_empty() { crate::persona::DEFAULT_ID } else { entry.persona.trim() };
            if entry.pinned {
                let bucket = personas.entry(persona_id.to_owned()).or_default();
                if bucket.pins.len() >= MAX_PINS_PER_PERSONA {
                    continue;
                }
                if let Some(saved) = clean_pin(entry.url, entry.home_url, entry.title, entry.icon) {
                    let idx = bucket.pins.len();
                    bucket.pins.push(saved);
                    if i == active && include_open_tabs {
                        active_tab = Some(ActiveTab { persona: persona_id.to_owned(), pinned: true, index: idx });
                    }
                }
            } else if include_open_tabs {
                if let Some(saved) = clean_open_tab(entry.url, entry.title, entry.icon, entry.group) {
                    let bucket = personas.entry(persona_id.to_owned()).or_default();
                    let idx = bucket.tabs.len();
                    bucket.tabs.push(saved);
                    if i == active {
                        active_tab = Some(ActiveTab { persona: persona_id.to_owned(), pinned: false, index: idx });
                    }
                }
            }
        }
        personas.retain(|_, p| !p.pins.is_empty() || !p.tabs.is_empty() || !p.groups.is_empty());
        Self { personas, active: active_tab }
    }

    /// Attaches open and closed tab groups per persona to this [`TabsState`], snapshotting live
    /// member tabs of open groups so they survive even when `include_open_tabs` is false.
    pub fn attach_groups(
        &mut self,
        personas: &[crate::persona::Persona],
        live: &[TabEntry<'_>],
        groups: &[crate::groups::TabGroup],
        include_open_tabs: bool,
    ) {
        for p in personas {
            let mut pgroups = Vec::new();
            for g in groups.iter().filter(|g| g.persona == p.id) {
                let mut persisted = g.to_persisted();
                if persisted.open {
                    let group_live: Vec<SavedTab> = live
                        .iter()
                        .filter(|e| !e.pinned && e.persona == p.id && e.group.is_some_and(|n| crate::groups::same_name(n, &g.name)))
                        .filter_map(|e| clean_open_tab(e.url, e.title, e.icon, None))
                        .collect();
                    if !group_live.is_empty() {
                        persisted.tabs = group_live;
                    }
                    if !include_open_tabs {
                        persisted.open = false;
                        persisted.collapsed = false;
                    }
                }
                if !persisted.tabs.is_empty() {
                    pgroups.push(persisted);
                }
            }
            if !pgroups.is_empty() {
                self.personas.entry(p.id.clone()).or_default().groups = pgroups;
            }
        }
        self.personas.retain(|_, p| !p.pins.is_empty() || !p.tabs.is_empty() || !p.groups.is_empty());
    }

    /// Reconstructs all valid tab groups for the configured personas (deduplicated per persona).
    pub fn restored_groups(&self, personas: &[crate::persona::Persona]) -> Vec<crate::groups::TabGroup> {
        let mut out: Vec<crate::groups::TabGroup> = Vec::new();
        for p in personas {
            let Some(pt) = self.personas.get(&p.id) else { continue };
            for g in &pt.groups {
                let Some(group) = crate::groups::TabGroup::from_persisted(p.id.clone(), g.clone()) else { continue };
                if !out.iter().any(|e| e.persona == p.id && crate::groups::same_name(&e.name, &group.name)) {
                    out.push(group);
                }
            }
        }
        out
    }

    /// Sanitizes a parsed [`TabsState`] (hand-edited JSON, unsafe schemes, excess pins).
    fn sanitize(self) -> Self {
        let mut personas = BTreeMap::new();
        let mut active = self.active;
        for (persona_id, pt) in self.personas {
            let id = persona_id.trim();
            if id.is_empty() {
                continue;
            }
            let mut clean = PersonaTabs::default();
            let mut mapped_pin_active = None;
            for (i, pin) in pt.pins.into_iter().enumerate() {
                if clean.pins.len() >= MAX_PINS_PER_PERSONA {
                    break;
                }
                if let Some(saved) = clean_pin(&pin.url, &pin.home_url, &pin.title, &pin.icon) {
                    if active.as_ref().is_some_and(|a| a.persona == id && a.pinned && a.index == i) {
                        mapped_pin_active = Some(clean.pins.len());
                    }
                    clean.pins.push(saved);
                }
            }
            let mut mapped_tab_active = None;
            for (i, tab) in pt.tabs.into_iter().enumerate() {
                if let Some(saved) = clean_open_tab(&tab.url, &tab.title, &tab.icon, tab.group.as_deref()) {
                    if active.as_ref().is_some_and(|a| a.persona == id && !a.pinned && a.index == i) {
                        mapped_tab_active = Some(clean.tabs.len());
                    }
                    clean.tabs.push(saved);
                }
            }
            for g in pt.groups {
                let Some(tg) = crate::groups::TabGroup::from_persisted(id.to_owned(), g) else { continue };
                if !clean.groups.iter().any(|e| crate::groups::same_name(&e.name, &tg.name)) {
                    clean.groups.push(tg.to_persisted());
                }
            }
            if let Some(a) = &mut active {
                if a.persona == id {
                    if a.pinned {
                        if let Some(idx) = mapped_pin_active {
                            a.index = idx;
                        } else {
                            active = None;
                        }
                    } else if let Some(idx) = mapped_tab_active {
                        a.index = idx;
                    } else {
                        active = None;
                    }
                }
            }
            if !clean.pins.is_empty() || !clean.tabs.is_empty() || !clean.groups.is_empty() {
                personas.insert(id.to_owned(), clean);
            }
        }
        if let Some(a) = &active {
            if !personas.contains_key(&a.persona) {
                active = None;
            }
        }
        Self { personas, active }
    }

    pub fn load() -> Option<Self> {
        Self::load_from(&Self::path(), &Self::legacy_path())
    }

    pub fn load_from(path: &Path, legacy_path: &Path) -> Option<Self> {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let parsed: Self = serde_json::from_str(&raw).ok()?;
            let clean = parsed.sanitize();
            return (!clean.is_empty()).then_some(clean);
        }
        Self::load_legacy(legacy_path)
    }

    fn load_legacy(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let legacy: LegacySession = serde_json::from_str(&raw).ok()?;
        let entries = legacy.tabs.iter().enumerate().map(|(i, url)| {
            let persona = legacy.personas.get(i).map(String::as_str).filter(|p| !p.is_empty()).unwrap_or(crate::persona::DEFAULT_ID);
            TabEntry { persona, pinned: false, group: None, url, home_url: "", title: "", icon: "" }
        });
        let state = Self::from_entries(entries, legacy.active, true);
        (!state.is_empty()).then_some(state)
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())?;
        // Once tabs.json exists, drop any legacy session.json so it never shadows later clears.
        let legacy = Self::legacy_path();
        if legacy.exists() {
            let _ = std::fs::remove_file(legacy);
        }
        Ok(())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let dir = path.parent().expect("tabs path has parent");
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

/// Removes persisted tabs (and legacy `session.json`).
pub fn clear() {
    clear_at(&TabsState::path());
    clear_at(&TabsState::legacy_path());
}

pub fn clear_at(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Builds the ordered list of tabs to open at launch and which index should be active.
///
/// - When `ephemeral` is true (`--simulate` or `VOICE_BROWSER_BACKGROUND`), `saved` is ignored.
/// - Otherwise, for each persona in `persona_order`, its saved pins always come back, and its
///   saved open tabs come back when `restore_tabs` is enabled.
/// - Any URLs passed on the command line or opened from another app are appended to the default
///   persona's section and the first of those becomes active.
/// - When `restore_tabs` is disabled (and no extra URLs were given), a Start Page tab is opened
///   and made active so sleeping pins aren't force-loaded at launch.
pub fn startup_plan(
    cli_urls: Vec<String>,
    mut launch_urls: Vec<String>,
    restore_tabs: bool,
    ephemeral: bool,
    persona_order: &[String],
    default_persona: &str,
    saved: Option<TabsState>,
) -> (Vec<RestoredTab>, usize) {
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

    let make_extra = |url: String| RestoredTab {
        persona: default_persona.to_owned(),
        pinned: false,
        group: None,
        url,
        home_url: String::new(),
        title: String::new(),
        icon: String::new(),
    };

    if ephemeral {
        return if extra.is_empty() {
            (vec![make_extra(START.into())], 0)
        } else {
            (extra.into_iter().map(make_extra).collect(), 0)
        };
    }

    let mut plan: Vec<RestoredTab> = Vec::new();
    let mut saved_active: Option<usize> = None;

    if let Some(state) = saved {
        // Any persona id in `tabs.json` that isn't in `config.json` (e.g. a reset config or a
        // migrated legacy `session.json` after `default` was deleted) falls back to `default_persona`
        // so tabs aren't silently lost.
        let mut by_persona: BTreeMap<String, PersonaTabs> = BTreeMap::new();
        let mut remapped_active = state.active.clone();
        for (persona_id, pt) in state.personas {
            let target = if persona_order.contains(&persona_id) { persona_id.clone() } else { default_persona.to_owned() };
            let dest = by_persona.entry(target.clone()).or_default();
            for (i, pin) in pt.pins.into_iter().enumerate() {
                if dest.pins.len() >= MAX_PINS_PER_PERSONA {
                    break;
                }
                if state.active.as_ref().is_some_and(|a| a.persona == persona_id && a.pinned && a.index == i) {
                    remapped_active = Some(ActiveTab { persona: target.clone(), pinned: true, index: dest.pins.len() });
                }
                dest.pins.push(pin);
            }
            for (i, tab) in pt.tabs.into_iter().enumerate() {
                if state.active.as_ref().is_some_and(|a| a.persona == persona_id && !a.pinned && a.index == i) {
                    remapped_active = Some(ActiveTab { persona: target.clone(), pinned: false, index: dest.tabs.len() });
                }
                dest.tabs.push(tab);
            }
        }
        for persona_id in persona_order {
            let Some(pt) = by_persona.get(persona_id) else { continue };
            for (i, pin) in pt.pins.iter().enumerate() {
                let home = if pin.home_url.is_empty() { pin.url.clone() } else { pin.home_url.clone() };
                if remapped_active.as_ref().is_some_and(|a| a.persona == *persona_id && a.pinned && a.index == i) {
                    saved_active = Some(plan.len());
                }
                plan.push(RestoredTab {
                    persona: persona_id.clone(),
                    pinned: true,
                    group: None,
                    url: pin.url.clone(),
                    home_url: home,
                    title: pin.title.clone(),
                    icon: pin.icon.clone(),
                });
            }
            if restore_tabs {
                for (i, tab) in pt.tabs.iter().enumerate() {
                    if remapped_active.as_ref().is_some_and(|a| a.persona == *persona_id && !a.pinned && a.index == i) {
                        saved_active = Some(plan.len());
                    }
                    plan.push(RestoredTab {
                        persona: persona_id.clone(),
                        pinned: false,
                        group: tab.group.clone(),
                        url: tab.url.clone(),
                        home_url: String::new(),
                        title: tab.title.clone(),
                        icon: tab.icon.clone(),
                    });
                }
            }
        }
    }

    // Where new unpinned tabs for `default_persona` go (keeping persona sections contiguous).
    let insert_at = {
        let rank = |id: &str| persona_order.iter().position(|p| p == id).unwrap_or(0);
        let r = rank(default_persona);
        plan.iter().rposition(|t| rank(&t.persona) <= r).map_or(0, |i| i + 1)
    };

    if !extra.is_empty() {
        let first_extra = insert_at;
        let new_tabs: Vec<RestoredTab> = extra.into_iter().map(make_extra).collect();
        plan.splice(insert_at..insert_at, new_tabs);
        return (plan, first_extra);
    }

    // If restore_tabs is off (or there are no tabs at all), open a fresh Start Page tab so we
    // never launch with zero tabs and never force-load a sleeping pin when session restore is off.
    if plan.is_empty() || (!restore_tabs && plan.iter().all(|t| t.pinned)) {
        plan.insert(insert_at, make_extra(START.into()));
        return (plan, insert_at);
    }

    let active = saved_active
        .filter(|&i| i < plan.len())
        .or_else(|| plan.iter().position(|t| !t.pinned))
        .unwrap_or(0);
    (plan, active)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        crate::config::dir().join(format!("test-tabs-{name}.json"))
    }

    fn personas(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn duplicate_cli_and_launch_urls_open_once() {
        let p = personas(&["default"]);
        let (plan, active) = startup_plan(
            vec!["https://a.example".into(), "https://b.example/path".into()],
            vec!["https://a.example/".into(), "https://b.example/path".into()],
            true,
            false,
            &p,
            "default",
            None,
        );
        assert_eq!(plan.iter().map(|t| t.url.as_str()).collect::<Vec<_>>(), ["https://a.example", "https://b.example/path"]);
        assert_eq!(active, 0);
    }

    #[test]
    fn from_entries_keeps_web_and_start_pages_drops_unsafe_schemes_and_protects_pins() {
        let entries = [
            TabEntry { persona: "default", pinned: true, group: None, url: "https://mail.google.com/inbox", home_url: "https://mail.google.com/", title: "Gmail", icon: "https://mail.google.com/favicon.ico" },
            TabEntry { persona: "default", pinned: true, group: None, url: START, home_url: START, title: "Start", icon: "" },
            TabEntry { persona: "default", pinned: false, group: None, url: "https://github.com/", home_url: "", title: "GitHub", icon: "file:///etc/passwd" },
            TabEntry { persona: "default", pinned: false, group: None, url: "vb://command/?q=open", home_url: "", title: "", icon: "" },
            TabEntry { persona: "default", pinned: false, group: None, url: "about:blank", home_url: "", title: "", icon: "" },
            TabEntry { persona: "default", pinned: false, group: None, url: "file:///etc/passwd", home_url: "", title: "", icon: "" },
            TabEntry { persona: "default", pinned: false, group: None, url: "https://news.ycombinator.com/", home_url: "", title: "HN", icon: "https://news.ycombinator.com/favicon.ico" },
        ];
        let state = TabsState::from_entries(entries, 6, true);
        let p = &state.personas["default"];
        assert_eq!(p.pins.len(), 1, "Start Page cannot be pinned");
        assert_eq!(p.pins[0].url, "https://mail.google.com/inbox");
        assert_eq!(p.pins[0].home_url, "https://mail.google.com/");
        assert_eq!(p.tabs.iter().map(|t| t.url.as_str()).collect::<Vec<_>>(), ["https://github.com/", START, "https://news.ycombinator.com/"]);
        assert_eq!(p.tabs[0].icon, "", "file:// icon URLs are stripped");
        assert_eq!(state.active, Some(ActiveTab { persona: "default".into(), pinned: false, index: 2 }));
    }

    #[test]
    fn pins_and_tabs_round_trip_per_persona_with_0600_permissions() {
        let path = scratch("roundtrip");
        let legacy = scratch("roundtrip-legacy");
        clear_at(&path);
        clear_at(&legacy);
        assert_eq!(TabsState::load_from(&path, &legacy), None);

        let state = TabsState::from_entries(
            [
                TabEntry { persona: "default", pinned: true, group: None, url: "https://mail.google.com/", home_url: "https://mail.google.com/", title: "Gmail", icon: "https://mail.google.com/favicon.ico" },
                TabEntry { persona: "default", pinned: false, group: None, url: "https://news.ycombinator.com/", home_url: "", title: "Hacker News", icon: "" },
                TabEntry { persona: "work", pinned: true, group: None, url: "https://slack.com/app", home_url: "https://slack.com/", title: "Slack", icon: "https://slack.com/favicon.ico" },
                TabEntry { persona: "work", pinned: false, group: None, url: "https://docs.google.com/", home_url: "", title: "Budget", icon: "" },
            ],
            2,
            true,
        );
        state.save_to(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(TabsState::load_from(&path, &legacy), Some(state));
        clear_at(&path);
    }

    #[test]
    fn legacy_session_json_migrates_when_tabs_json_is_absent() {
        let path = scratch("migrate-tabs");
        let legacy = scratch("migrate-legacy");
        clear_at(&path);
        std::fs::write(&legacy, r#"{"tabs":["https://a.test/","https://b.test/"],"active":1,"personas":["default","work"]}"#).unwrap();

        let loaded = TabsState::load_from(&path, &legacy).expect("legacy session loads");
        assert_eq!(loaded.personas["default"].tabs[0].url, "https://a.test/");
        assert_eq!(loaded.personas["work"].tabs[0].url, "https://b.test/");
        assert_eq!(loaded.active, Some(ActiveTab { persona: "work".into(), pinned: false, index: 0 }));

        clear_at(&legacy);
    }

    #[test]
    fn startup_plan_restores_personas_pins_respects_restore_setting_and_ephemeral_mode() {
        let saved = Some(TabsState::from_entries(
            [
                TabEntry { persona: "default", pinned: true, group: None, url: "https://gmail.com/", home_url: "https://gmail.com/", title: "Gmail", icon: "" },
                TabEntry { persona: "default", pinned: false, group: None, url: "https://hn.test/", home_url: "", title: "HN", icon: "" },
                TabEntry { persona: "work", pinned: true, group: None, url: "https://slack.test/", home_url: "https://slack.test/", title: "Slack", icon: "" },
                TabEntry { persona: "work", pinned: false, group: None, url: "https://jira.test/", home_url: "", title: "Jira", icon: "" },
            ],
            3,
            true,
        ));
        let order = personas(&["default", "work"]);

        // Normal relaunch: restores pins and open tabs in persona order, preserving active tab.
        let (plan, active) = startup_plan(vec![], vec![], true, false, &order, "default", saved.clone());
        assert_eq!(plan.len(), 4);
        assert_eq!(
            plan.iter().map(|t| (t.persona.as_str(), t.pinned, t.url.as_str())).collect::<Vec<_>>(),
            [
                ("default", true, "https://gmail.com/"),
                ("default", false, "https://hn.test/"),
                ("work", true, "https://slack.test/"),
                ("work", false, "https://jira.test/"),
            ]
        );
        assert_eq!(active, 3);

        // Opened via a link from another app: keeps saved pins/tabs and focuses the new link in default persona.
        let (plan, active) = startup_plan(vec![], vec!["https://link.test/".into()], true, false, &order, "default", saved.clone());
        assert_eq!(plan[active].url, "https://link.test/");
        assert_eq!(plan[active].persona, "default");
        assert_eq!(plan.len(), 5);

        // restore_tabs disabled: pins survive, open tabs don't, and Start Page is active (pins stay unloaded).
        let (plan, active) = startup_plan(vec![], vec![], false, false, &order, "default", saved.clone());
        assert_eq!(
            plan.iter().map(|t| (t.persona.as_str(), t.pinned, t.url.as_str())).collect::<Vec<_>>(),
            [
                ("default", true, "https://gmail.com/"),
                ("default", false, START),
                ("work", true, "https://slack.test/"),
            ]
        );
        assert_eq!(active, 1);

        // Ephemeral (--simulate / VOICE_BROWSER_BACKGROUND): ignores saved pins and tabs completely.
        let (plan, active) = startup_plan(vec![], vec![], true, true, &order, "default", saved);
        assert_eq!(plan.len(), 1);
        assert_eq!((plan[0].url.as_str(), plan[0].pinned, active), (START, false, 0));
    }

    #[test]
    fn pins_are_capped_per_persona() {
        let urls: Vec<String> = (0..12).map(|i| format!("https://s{i}.test/")).collect();
        let entries = urls.iter().map(|u| TabEntry { persona: "default", pinned: true, group: None, url: u, home_url: u, title: "", icon: "" });
        let state = TabsState::from_entries(entries, 0, true);
        assert_eq!(state.personas["default"].pins.len(), MAX_PINS_PER_PERSONA);
    }

    #[test]
    fn unknown_personas_in_tabs_json_fall_back_to_default_persona() {
        let saved = Some(TabsState::from_entries(
            [
                TabEntry { persona: "gone", pinned: true, group: None, url: "https://mail.test/", home_url: "https://mail.test/", title: "Mail", icon: "" },
                TabEntry { persona: "gone", pinned: false, group: None, url: "https://docs.test/", home_url: "", title: "Docs", icon: "" },
            ],
            1,
            true,
        ));
        let order = personas(&["work"]);
        let (plan, active) = startup_plan(vec![], vec![], true, false, &order, "work", saved);
        assert_eq!(plan.len(), 2);
        assert!(plan.iter().all(|t| t.persona == "work"));
        assert_eq!((plan[0].pinned, plan[1].pinned, active), (true, false, 1));
    }
}
