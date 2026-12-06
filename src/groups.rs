//! Named tab groups inside a persona, persisted in `tabs.json` alongside pinned and open tabs.
//!
//! Each group belongs to one persona and has a name (no color: color means persona). Closing a
//! group closes its live tabs and keeps the group with its saved tabs so it can be reopened later
//! by voice or click, including after a relaunch. Deleting a group is a separate explicit action.

use serde::{Deserialize, Serialize};

use crate::persona::Persona;
pub use crate::session::{SavedTab, restorable_url};

fn is_false(b: &bool) -> bool {
    !*b
}

/// A persisted tab group inside one persona's section of `tabs.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Group {
    pub name: String,
    /// True while the group's tabs are open in the window; false when closed and kept for later.
    pub open: bool,
    /// Visual fold state while open (ignored when closed).
    #[serde(skip_serializing_if = "is_false")]
    pub collapsed: bool,
    /// The group's tabs (URL, title, icon), kept up to date on close and save.
    pub tabs: Vec<SavedTab>,
}

/// A tab group in memory, tagged with its owning persona id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabGroup {
    pub persona: String,
    pub name: String,
    pub open: bool,
    pub collapsed: bool,
    pub tabs: Vec<SavedTab>,
}

impl TabGroup {
    pub fn from_persisted(persona: String, g: Group) -> Option<Self> {
        let name = g.name.trim().to_owned();
        if name.is_empty() {
            return None;
        }
        let tabs: Vec<SavedTab> = g
            .tabs
            .into_iter()
            .filter_map(|t| crate::session::clean_open_tab(&t.url, &t.title, &t.icon, None))
            .collect();
        if !g.open && tabs.is_empty() {
            return None;
        }
        Some(Self { persona, name, open: g.open, collapsed: g.open && g.collapsed, tabs })
    }

    pub fn to_persisted(&self) -> Group {
        Group {
            name: self.name.clone(),
            open: self.open,
            collapsed: self.open && self.collapsed,
            tabs: self.tabs.iter().map(|t| SavedTab { group: None, ..t.clone() }).collect(),
        }
    }
}

/// Case-insensitive comparison of group or persona names.
pub fn same_name(a: &str, b: &str) -> bool {
    normalize_name(a) == normalize_name(b)
}

/// Lowercase, collapse whitespace, trim surrounding punctuation.
pub fn normalize_name(s: &str) -> String {
    let trimmed = s.trim().trim_matches(|c: char| matches!(c, '"' | '\'' | '“' | '”' | '.' | ',' | '?' | '!'));
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Strips spoken filler around a group/persona name ("my trip planning" -> "trip planning",
/// "the research group" -> "research").
fn strip_filler(norm: &str) -> String {
    let mut s = norm;
    for prefix in ["my ", "the ", "tab group ", "group ", "persona "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    for suffix in [" tab group", " group", " tabs", " persona"] {
        if let Some(rest) = s.strip_suffix(suffix) {
            s = rest.trim();
        }
    }
    s.to_owned()
}

fn queries(raw: &str) -> Vec<String> {
    let base = normalize_name(raw);
    if base.is_empty() {
        return Vec::new();
    }
    let stripped = strip_filler(&base);
    if stripped.is_empty() || stripped == base {
        vec![base]
    } else {
        vec![base, stripped]
    }
}

fn exact_match(candidate: &str, qs: &[String]) -> bool {
    let c = normalize_name(candidate);
    !c.is_empty() && qs.iter().any(|q| c == *q)
}

fn partial_match(candidate: &str, qs: &[String]) -> bool {
    let c = normalize_name(candidate);
    if c.is_empty() {
        return false;
    }
    let c_words: Vec<&str> = c.split_whitespace().collect();
    qs.iter().any(|q| {
        if q.len() < 2 {
            return false;
        }
        let q_words: Vec<&str> = q.split_whitespace().collect();
        // Match only on word boundaries (every query word prefixes a candidate word) so short
        // names like "AI" or "Work" never falsely match unrelated words like "email" or "homework".
        !q_words.is_empty() && q_words.iter().all(|qw| c_words.iter().any(|cw| cw.starts_with(qw)))
    })
}

/// Result of resolving a spoken name for `open_group(name)`.
///
/// Priority (issue #48): groups of the active persona win, then personas, then groups elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    ActivePersonaGroup { persona: String, name: String },
    Persona { id: String, label: String },
    OtherPersonaGroup { persona: String, persona_label: String, name: String },
    Ambiguous { matches: Vec<String> },
    NotFound,
}

/// Resolves a spoken name against groups and personas:
/// 1. Groups of the active persona
/// 2. Personas
/// 3. Groups in other personas
///
/// Exact matches are checked across the three tiers before falling back to unambiguous partial
/// matches in the same tier order.
pub fn resolve_open(query: &str, active_persona: &str, personas: &[Persona], groups: &[TabGroup]) -> OpenTarget {
    let qs = queries(query);
    if qs.is_empty() {
        return OpenTarget::NotFound;
    }
    let persona_label = |id: &str| {
        personas
            .iter()
            .find(|p| p.id == id)
            .map(Persona::label)
            .unwrap_or_else(|| id.to_owned())
    };
    let persona_matches = |p: &Persona, exact: bool| {
        let lbl = p.label();
        if exact {
            exact_match(&lbl, &qs) || (!p.name.trim().is_empty() && exact_match(&p.name, &qs))
        } else {
            partial_match(&lbl, &qs) || (!p.name.trim().is_empty() && partial_match(&p.name, &qs))
        }
    };

    for exact in [true, false] {
        // Tier 1: groups of the active persona.
        let t1: Vec<&TabGroup> = groups
            .iter()
            .filter(|g| g.persona == active_persona && if exact { exact_match(&g.name, &qs) } else { partial_match(&g.name, &qs) })
            .collect();
        if t1.len() == 1 {
            return OpenTarget::ActivePersonaGroup { persona: t1[0].persona.clone(), name: t1[0].name.clone() };
        }
        if t1.len() > 1 {
            return OpenTarget::Ambiguous { matches: t1.into_iter().map(|g| g.name.clone()).collect() };
        }

        // Tier 2: personas.
        let t2: Vec<&Persona> = personas.iter().filter(|p| persona_matches(p, exact)).collect();
        if t2.len() == 1 {
            return OpenTarget::Persona { id: t2[0].id.clone(), label: t2[0].label() };
        }
        if t2.len() > 1 {
            return OpenTarget::Ambiguous { matches: t2.into_iter().map(Persona::label).collect() };
        }

        // Tier 3: groups in other personas.
        let t3: Vec<&TabGroup> = groups
            .iter()
            .filter(|g| g.persona != active_persona && if exact { exact_match(&g.name, &qs) } else { partial_match(&g.name, &qs) })
            .collect();
        if t3.len() == 1 {
            return OpenTarget::OtherPersonaGroup {
                persona: t3[0].persona.clone(),
                persona_label: persona_label(&t3[0].persona),
                name: t3[0].name.clone(),
            };
        }
        if t3.len() > 1 {
            return OpenTarget::Ambiguous {
                matches: t3.into_iter().map(|g| format!("{} ({})", g.name, persona_label(&g.persona))).collect(),
            };
        }
    }

    OpenTarget::NotFound
}

/// Result of resolving a group name for `close_group(name)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseTarget {
    Group { persona: String, name: String },
    Ambiguous { matches: Vec<String> },
    NotFound,
}

/// Resolves a group name for `close_group`, preferring open groups in the active persona, then
/// open groups elsewhere, then closed groups (so the caller can report it is already closed).
pub fn resolve_close(query: &str, active_persona: &str, personas: &[Persona], groups: &[TabGroup]) -> CloseTarget {
    let qs = queries(query);
    if qs.is_empty() {
        return CloseTarget::NotFound;
    }
    let persona_label = |id: &str| {
        personas
            .iter()
            .find(|p| p.id == id)
            .map(Persona::label)
            .unwrap_or_else(|| id.to_owned())
    };
    let tiers: [(bool, bool); 4] = [
        (true, true),   // active persona, open
        (false, true),  // other persona, open
        (true, false),  // active persona, closed
        (false, false), // other persona, closed
    ];
    for exact in [true, false] {
        for (in_active, is_open) in tiers {
            let found: Vec<&TabGroup> = groups
                .iter()
                .filter(|g| {
                    (g.persona == active_persona) == in_active
                        && g.open == is_open
                        && if exact { exact_match(&g.name, &qs) } else { partial_match(&g.name, &qs) }
                })
                .collect();
            if found.len() == 1 {
                return CloseTarget::Group { persona: found[0].persona.clone(), name: found[0].name.clone() };
            }
            if found.len() > 1 {
                return CloseTarget::Ambiguous {
                    matches: found
                        .into_iter()
                        .map(|g| if in_active { g.name.clone() } else { format!("{} ({})", g.name, persona_label(&g.persona)) })
                        .collect(),
                };
            }
        }
    }
    CloseTarget::NotFound
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::persona::DEFAULT_ID;
    use crate::session::{TabEntry, TabsState};

    fn personas() -> Vec<Persona> {
        vec![
            Persona::personal(),
            Persona { id: "6f1d2a3b4c5d4e6f8a9b0c1d2e3f4a5b".into(), name: "Work".into(), color: "orange".into(), icon: "briefcase".into(), ..Persona::personal() },
        ]
    }

    fn tab(url: &str, title: &str, group: Option<&str>) -> SavedTab {
        SavedTab { url: url.into(), home_url: String::new(), title: title.into(), icon: String::new(), group: group.map(str::to_owned) }
    }

    #[test]
    fn tabs_json_round_trips_open_and_closed_groups_alongside_pins() {
        let ps = personas();
        let work = ps[1].id.clone();
        let path = crate::config::dir().join("test-tabs-groups-roundtrip.json");
        let legacy = crate::config::dir().join("test-tabs-groups-legacy.json");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&legacy);

        let entries = [
            TabEntry { persona: &work, pinned: true, group: None, url: "https://mail.google.com/", home_url: "https://mail.google.com/", title: "Gmail", icon: "" },
            TabEntry { persona: DEFAULT_ID, pinned: false, group: None, url: "https://en.wikipedia.org/wiki/Lisbon", home_url: "", title: "Lisbon", icon: "" },
            TabEntry { persona: &work, pinned: false, group: Some("Q4 planning"), url: "https://docs.google.com/spreadsheets/1", home_url: "", title: "Budget", icon: "" },
            TabEntry { persona: &work, pinned: false, group: Some("Q4 planning"), url: "https://www.notion.so/roadmap", home_url: "", title: "Roadmap", icon: "" },
            TabEntry { persona: &work, pinned: false, group: None, url: "file:///etc/passwd", home_url: "", title: "Bad", icon: "" },
        ];
        let groups = vec![
            TabGroup { persona: work.clone(), name: "Q4 planning".into(), open: true, collapsed: false, tabs: vec![] },
            TabGroup {
                persona: work.clone(),
                name: "Hiring".into(),
                open: false,
                collapsed: false,
                tabs: vec![
                    tab("https://jobs.example.com/1", "Rust Engineer", None),
                    tab("https://jobs.example.com/2", "Interview Rubric", None),
                ],
            },
        ];

        let mut built = TabsState::from_entries(entries.iter().map(|e| TabEntry { ..*e }), 3, true);
        built.attach_groups(&ps, &entries, &groups, true);
        built.save_to(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let loaded = TabsState::load_from(&path, &legacy).unwrap();
        assert_eq!(loaded.personas[&work].pins.len(), 1, "pins survive alongside groups");
        assert_eq!(loaded.personas[&work].tabs.len(), 2, "unsafe file:// tab dropped");
        assert_eq!(loaded.personas[&work].tabs[0].group.as_deref(), Some("Q4 planning"));

        let restored_groups = loaded.restored_groups(&ps);
        assert_eq!(restored_groups.len(), 2);
        assert_eq!((restored_groups[0].name.as_str(), restored_groups[0].open, restored_groups[0].tabs.len()), ("Q4 planning", true, 2));
        assert_eq!((restored_groups[1].name.as_str(), restored_groups[1].open, restored_groups[1].tabs.len()), ("Hiring", false, 2));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn spoken_name_prefers_active_persona_group_then_persona_then_other_persona_group() {
        crate::i18n::apply("en");
        let ps = personas();
        let work = ps[1].id.clone();
        let groups = vec![
            TabGroup { persona: DEFAULT_ID.into(), name: "Work".into(), open: false, collapsed: false, tabs: vec![tab("https://a.test/", "A", None)] },
            TabGroup { persona: DEFAULT_ID.into(), name: "Trip planning".into(), open: false, collapsed: false, tabs: vec![tab("https://b.test/", "B", None)] },
            TabGroup { persona: work.clone(), name: "Hiring".into(), open: false, collapsed: false, tabs: vec![tab("https://c.test/", "C", None)] },
        ];

        // Active persona is Personal: Personal has a group named "Work", so it wins over persona Work.
        assert_eq!(
            resolve_open("Work", DEFAULT_ID, &ps, &groups),
            OpenTarget::ActivePersonaGroup { persona: DEFAULT_ID.into(), name: "Work".into() }
        );

        // Spoken filler ("my trip planning") resolves cleanly to the group in the active persona.
        assert_eq!(
            resolve_open("my trip planning", DEFAULT_ID, &ps, &groups),
            OpenTarget::ActivePersonaGroup { persona: DEFAULT_ID.into(), name: "Trip planning".into() }
        );

        // Active persona is Work: Work has no group named "Personal", so persona Personal wins.
        assert_eq!(
            resolve_open("Personal", &work, &ps, &groups),
            OpenTarget::Persona { id: DEFAULT_ID.into(), label: "Personal".into() }
        );

        // Active persona is Personal: no active group or persona named "Hiring", so Work's group matches.
        assert_eq!(
            resolve_open("Hiring", DEFAULT_ID, &ps, &groups),
            OpenTarget::OtherPersonaGroup { persona: work.clone(), persona_label: "Work".into(), name: "Hiring".into() }
        );

        // Active persona is Work: Work has no group named "Work", so persona Work wins over Personal's group "Work".
        assert_eq!(
            resolve_open("Work", &work, &ps, &groups),
            OpenTarget::Persona { id: work, label: "Work".into() }
        );

        // Word-prefix partial matching works ("trip" -> "Trip planning") without false substring hits
        // ("email" must not match a group named "AI", and "homework" must not match persona "Work").
        let mut with_short = groups;
        with_short.push(TabGroup { persona: DEFAULT_ID.into(), name: "AI".into(), open: false, collapsed: false, tabs: vec![tab("https://ai.test/", "AI", None)] });
        assert_eq!(
            resolve_open("trip", DEFAULT_ID, &ps, &with_short),
            OpenTarget::ActivePersonaGroup { persona: DEFAULT_ID.into(), name: "Trip planning".into() }
        );
        assert_eq!(resolve_open("my email", DEFAULT_ID, &ps, &with_short), OpenTarget::NotFound);
        assert_eq!(resolve_open("homework", DEFAULT_ID, &ps, &with_short), OpenTarget::NotFound);
    }

    #[test]
    fn groups_fixture_seed_loads_and_resolves_trip_planning() {
        crate::i18n::apply("en");
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/groups/tabs.json");
        let file = TabsState::load_from(&path, Path::new("")).expect("fixture tabs.json loads");
        let ps = vec![Persona::personal()];
        let groups = file.restored_groups(&ps);
        assert_eq!(groups.len(), 1);
        assert!(!groups[0].open && groups[0].name == "Trip planning" && groups[0].tabs.len() == 3);
        assert_eq!(
            resolve_open("my trip planning", DEFAULT_ID, &ps, &groups),
            OpenTarget::ActivePersonaGroup { persona: DEFAULT_ID.into(), name: "Trip planning".into() }
        );
    }

    #[test]
    fn resolve_close_prefers_open_groups_in_active_persona() {
        crate::i18n::apply("en");
        let ps = personas();
        let work = ps[1].id.clone();
        let groups = vec![
            TabGroup { persona: DEFAULT_ID.into(), name: "Research".into(), open: true, collapsed: false, tabs: vec![] },
            TabGroup { persona: work.clone(), name: "Research".into(), open: true, collapsed: false, tabs: vec![] },
        ];
        assert_eq!(
            resolve_close("the research group", DEFAULT_ID, &ps, &groups),
            CloseTarget::Group { persona: DEFAULT_ID.into(), name: "Research".into() }
        );
        assert_eq!(
            resolve_close("research", &work, &ps, &groups),
            CloseTarget::Group { persona: work, name: "Research".into() }
        );
    }
}
