//! The interface language: every word Hail itself puts on screen comes from one catalog, a static
//! table per language (`i18n/en.rs`, `i18n/pt.rs`), looked up by key with [`tr`].
//!
//! The language is process-wide so any thread (the agent's status lines, the updater) reads the
//! same one the window draws with. Settings → General picks `auto` (the macOS preferred language),
//! `en` or `pt`; [`apply`] resolves it and views read it again on their next frame, so the window
//! changes language without a restart.
//!
//! Keys are string literals at the call site (`tr("menu.new_tab")`), never built at run time, so the
//! tests can read the sources: a key missing from either table, a key used but not defined, and a
//! key defined but not used all fail `cargo test`. A `{name}` in a text is filled by [`tr_with`].
//! A key that only sits in a `static` (the provider registry) is marked with [`tkey`] and read
//! with [`tr`] where it is drawn.

// Explicit paths so tests/media_webkit.rs, which includes this file by `#[path]`, finds them too.
#[path = "i18n/en.rs"]
mod en;
#[path = "i18n/pt.rs"]
mod pt;

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;

/// One language's texts, by key.
pub type Table = &'static [(&'static str, &'static str)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Pt,
}

impl Lang {
    const ALL: [Lang; 2] = [Lang::En, Lang::Pt];

    fn table(self) -> Table {
        match self {
            Lang::En => en::TABLE,
            Lang::Pt => pt::TABLE,
        }
    }

    /// The BCP 47 tag Rune names its own labels in.
    pub fn tag(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Pt => "pt-BR",
        }
    }
}

/// The values of the `language` setting, in the order Settings lists them.
pub const SETTINGS: [&str; 3] = ["auto", "en", "pt"];

/// The language a `language` setting means, given the macOS preferred languages (most preferred
/// first). Automatic takes the first one Hail has; Portuguese from Portugal reads the same text as
/// Brazil's, the closest of the two it has. Anything else falls back to English.
pub fn resolve(setting: &str, system: &[String]) -> Lang {
    match setting {
        "en" => Lang::En,
        "pt" => Lang::Pt,
        _ => system
            .iter()
            .find_map(|tag| match tag.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase().as_str() {
                "pt" => Some(Lang::Pt),
                "en" => Some(Lang::En),
                _ => None,
            })
            .unwrap_or(Lang::En),
    }
}

#[cfg(not(test))]
mod current_lang {
    use std::sync::atomic::{AtomicU8, Ordering};

    use super::Lang;

    const UNSET: u8 = u8::MAX;
    static CURRENT: AtomicU8 = AtomicU8::new(UNSET);

    pub fn get() -> Lang {
        match CURRENT.load(Ordering::Relaxed) {
            0 => Lang::En,
            1 => Lang::Pt,
            // Before the first `apply` (the command-line flags): the system's language.
            _ => {
                let lang = super::resolve("auto", &rune::system_languages());
                // An explicit `apply` that got in first wins over this default.
                match CURRENT.compare_exchange(UNSET, lang as u8, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => lang,
                    Err(1) => Lang::Pt,
                    Err(_) => Lang::En,
                }
            }
        }
    }

    pub fn set(lang: Lang) {
        CURRENT.store(lang as u8, Ordering::Relaxed);
    }
}

// Tests run in parallel and one may switch the language, so each test thread has its own, English
// until it says otherwise.
#[cfg(test)]
mod current_lang {
    use std::cell::Cell;

    use super::Lang;

    thread_local!(static CURRENT: Cell<Lang> = const { Cell::new(Lang::En) });

    pub fn get() -> Lang {
        CURRENT.with(Cell::get)
    }

    pub fn set(lang: Lang) {
        CURRENT.with(|c| c.set(lang));
    }
}

pub fn current() -> Lang {
    current_lang::get()
}

/// Makes the `language` setting the language of every `tr` from now on, and returns it.
pub fn apply(setting: &str) -> Lang {
    #[cfg(not(test))]
    let system = rune::system_languages();
    #[cfg(test)]
    let system: Vec<String> = Vec::new();
    let lang = resolve(setting, &system);
    current_lang::set(lang);
    lang
}

fn lookup(lang: Lang, key: &str) -> Option<&'static str> {
    static MAPS: OnceLock<[HashMap<&'static str, &'static str>; 2]> = OnceLock::new();
    MAPS.get_or_init(|| Lang::ALL.map(|l| l.table().iter().copied().collect()))[lang as usize].get(key).copied()
}

/// The text for `key` in the current language. A key the language lacks reads in English; the
/// tests keep that from happening.
pub fn tr(key: &'static str) -> &'static str {
    lookup(current(), key).or_else(|| lookup(Lang::En, key)).unwrap_or(key)
}

/// Marks a catalog key held in a `static` (where `tr` can't run yet); the screen reads it with `tr`.
pub const fn tkey(key: &'static str) -> &'static str {
    key
}

/// `tr` with each `{name}` in the text replaced by its value.
pub fn tr_with(key: &'static str, args: &[(&str, &dyn Display)]) -> String {
    // One pass over the text, so a value that happens to contain "{name}" is left as it is.
    let text = tr(key);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        match tail.find('}').and_then(|end| args.iter().find(|(name, _)| *name == &tail[1..end]).map(|(_, v)| (end, v))) {
            Some((end, value)) => {
                out.push_str(&value.to_string());
                rest = &tail[end + 1..];
            }
            None => {
                out.push('{');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A count with its noun: `one` when `n` is 1, `other` otherwise, each with `{n}` in it.
pub fn tr_n(one: &'static str, other: &'static str, n: usize) -> String {
    tr_with(if n == 1 { one } else { other }, &[("n", &crate::fmt_count(n))])
}

/// The grouping mark between thousands in the current language ("1,234" or "1.234").
pub fn thousands() -> char {
    match current() {
        Lang::En => ',',
        Lang::Pt => '.',
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use super::*;

    fn keys(table: Table) -> BTreeSet<&'static str> {
        table.iter().map(|(k, _)| *k).collect()
    }

    /// The `{name}` placeholders of a text.
    fn placeholders(text: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else { break };
            found.insert(rest[start + 1..start + len].to_owned());
            rest = &rest[start + len + 1..];
        }
        found
    }

    #[test]
    fn a_key_is_never_missing_in_either_language() {
        let (en, pt) = (keys(en::TABLE), keys(pt::TABLE));
        let only_en: Vec<_> = en.difference(&pt).collect();
        let only_pt: Vec<_> = pt.difference(&en).collect();
        assert!(only_en.is_empty(), "in English but not in Português: {only_en:?}");
        assert!(only_pt.is_empty(), "in Português but not in English: {only_pt:?}");
    }

    #[test]
    fn a_key_is_defined_once_and_every_text_says_something() {
        for lang in Lang::ALL {
            let table = lang.table();
            assert_eq!(keys(table).len(), table.len(), "{lang:?} defines a key twice");
            for (key, text) in table {
                assert!(!text.trim().is_empty(), "{lang:?} {key} is empty");
            }
        }
    }

    #[test]
    fn both_languages_fill_the_same_placeholders() {
        let pt: BTreeMap<_, _> = pt::TABLE.iter().copied().collect();
        for (key, en_text) in en::TABLE {
            let pt_text = pt[key];
            assert_eq!(placeholders(en_text), placeholders(pt_text), "{key}: English {en_text:?} and Português {pt_text:?} differ in their {{names}}");
        }
    }

    /// Every `tr("key")`, `tr_with("key", ..)`, `tr_n("one", "other", ..)` and `tkey("key")` in the
    /// sources, with the file each is in.
    fn used_keys() -> BTreeMap<String, String> {
        fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    // The catalog itself and this module's tests don't count as uses.
                    if path.file_name().is_some_and(|n| n != "i18n") {
                        walk(&path, out);
                    }
                } else if path.file_name().is_some_and(|n| n != "i18n.rs") {
                    out.push(path);
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);
        let mut used = BTreeMap::new();
        for file in files.into_iter().filter(|f| f.extension().is_some_and(|e| e == "rs")) {
            let text = std::fs::read_to_string(&file).unwrap();
            let name = file.strip_prefix(&src).unwrap().display().to_string();
            for (marker, literals) in [("tr(", 1), ("tr_with(", 1), ("tr_n(", 2), ("tkey(", 1)] {
                for (at, _) in text.match_indices(marker) {
                    // `.tr(`, `str(`, `entr(`: only a call to this module's function.
                    if text[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                        continue;
                    }
                    let mut rest = &text[at + marker.len()..];
                    for _ in 0..literals {
                        let Some(open) = rest.trim_start().strip_prefix('"') else { break };
                        let Some(close) = open.find('"') else { break };
                        used.entry(open[..close].to_owned()).or_insert_with(|| name.clone());
                        rest = open[close + 1..].trim_start().trim_start_matches(',');
                    }
                }
            }
        }
        used
    }

    #[test]
    fn every_key_the_code_asks_for_exists() {
        let defined = keys(en::TABLE);
        let missing: Vec<_> = used_keys().into_iter().filter(|(k, _)| !defined.contains(k.as_str())).collect();
        assert!(missing.is_empty(), "used in the code, defined in no catalog: {missing:?}");
    }

    #[test]
    fn every_key_in_the_catalog_is_used() {
        let used = used_keys();
        let unused: Vec<_> = keys(en::TABLE).into_iter().filter(|k| !used.contains_key(*k)).collect();
        assert!(unused.is_empty(), "defined in the catalog, used nowhere: {unused:?}");
    }

    #[test]
    fn automatic_follows_the_macos_language_and_a_choice_wins() {
        let sys = |tags: &[&str]| tags.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert_eq!(resolve("auto", &sys(&["pt-BR", "en-US"])), Lang::Pt);
        assert_eq!(resolve("auto", &sys(&["pt-PT"])), Lang::Pt);
        assert_eq!(resolve("auto", &sys(&["en-GB", "pt-BR"])), Lang::En);
        // The first language Hail has: French isn't one, so Portuguese after it is.
        assert_eq!(resolve("auto", &sys(&["fr-FR", "pt-BR"])), Lang::Pt);
        assert_eq!(resolve("auto", &sys(&["ja-JP"])), Lang::En);
        assert_eq!(resolve("auto", &[]), Lang::En);
        assert_eq!(resolve("en", &sys(&["pt-BR"])), Lang::En);
        assert_eq!(resolve("pt", &sys(&["en-US"])), Lang::Pt);
        assert_eq!(resolve("nonsense", &sys(&["pt-BR"])), Lang::Pt, "an unknown value acts as automatic");
    }

    #[test]
    fn the_language_changes_what_tr_says_and_fills_names() {
        assert_eq!(apply("en"), Lang::En);
        assert_eq!(tr("menu.new_tab"), "New Tab");
        assert_eq!(tr_with("menu.tab_n", &[("n", &3)]), "Tab 3");
        assert_eq!(apply("pt"), Lang::Pt);
        assert_eq!(tr("menu.new_tab"), "Nova Aba");
        assert_eq!(tr_with("menu.tab_n", &[("n", &3)]), "Aba 3");
        assert_eq!(thousands(), '.');
    }

    #[test]
    fn a_value_that_looks_like_a_placeholder_is_left_alone() {
        apply("en");
        assert_eq!(tr_with("hotkey.invalid", &[("shortcut", &"{error}"), ("error", &"nope")]), "“{error}” isn't a shortcut: nope");
    }

    #[test]
    fn the_wording_is_the_one_macos_and_safari_use() {
        apply("pt");
        for (key, text) in [("menu.settings", "Ajustes…"), ("menu.new_tab", "Nova Aba"), ("menu.add_favorite", "Adicionar aos Favoritos"), ("menu.reload", "Recarregar Página"), ("menu.toggle_sidebar", "Alternar Barra Lateral")] {
            assert_eq!(tr(key), text, "{key}");
        }
    }
}
