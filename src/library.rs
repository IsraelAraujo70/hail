//! The browser's own history and favorites, one library per persona, kept as JSON next to the
//! settings. The first persona of an install from before personas ([`crate::persona::DEFAULT_ID`])
//! keeps `library.json`, in the shape it always had, so nothing moves and an older build reading it
//! after an update rollback still finds everything; any other persona has `library-<id>.json`.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_HISTORY: usize = 5000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Visit {
    pub url: String,
    pub title: String,
    pub visits: u32,
    /// Seconds since the Unix epoch.
    pub last: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Favorite {
    pub title: String,
    pub url: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Library {
    pub history: Vec<Visit>,
    pub favorites: Vec<Favorite>,
    /// The best icon each site declared when it was last visited (touch icon first), by host.
    pub icons: HashMap<String, String>,
    #[serde(skip)]
    dirty: bool,
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Pages that aren't worth remembering: the start page, blanks, errors.
fn remembered(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub fn host(url: &str) -> &str {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    host.strip_prefix("www.").unwrap_or(host)
}

/// Every persona's library, each read from its file the first time it's asked for.
#[derive(Default)]
pub struct Libraries {
    open: HashMap<String, Library>,
    /// Read and write the files in `config::dir()`; off for tests and headless scenes, whose
    /// libraries start empty and stay in memory.
    on_disk: bool,
}

/// The file persona `id`'s library lives in.
pub fn file_of(id: &str) -> PathBuf {
    let name = if id == crate::persona::DEFAULT_ID { "library.json".to_owned() } else { format!("library-{id}.json") };
    crate::config::dir().join(name)
}

impl Libraries {
    pub fn on_disk() -> Self {
        Libraries { open: HashMap::new(), on_disk: true }
    }

    /// Persona `id`'s library.
    pub fn get(&mut self, id: &str) -> &mut Library {
        let on_disk = self.on_disk;
        self.open.entry(id.to_owned()).or_insert_with(|| if on_disk { Library::load(&file_of(id)) } else { Library::default() })
    }

    /// Writes every library that changed.
    pub fn save(&mut self) {
        if !self.on_disk {
            return;
        }
        for (id, lib) in &mut self.open {
            lib.save(&file_of(id));
        }
    }

    /// A deleted persona's history and favorites go with it.
    pub fn remove(&mut self, id: &str) {
        self.open.remove(id);
        if self.on_disk {
            let _ = std::fs::remove_file(file_of(id));
        }
    }
}

impl Library {
    fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&mut self, path: &std::path::Path) {
        if !self.dirty {
            return;
        }
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        if let Ok(s) = serde_json::to_string(self) {
            if std::fs::write(path, s).is_ok() {
                self.dirty = false;
            }
        }
    }

    pub fn visit(&mut self, url: &str, title: &str) {
        if !remembered(url) {
            return;
        }
        match self.history.iter().position(|v| v.url == url) {
            Some(i) => {
                let mut v = self.history.remove(i);
                v.visits += 1;
                v.last = now();
                if !title.is_empty() {
                    v.title = title.to_owned();
                }
                self.history.insert(0, v);
            }
            None => self.history.insert(0, Visit { url: url.into(), title: title.into(), visits: 1, last: now() }),
        }
        self.history.truncate(MAX_HISTORY);
        self.dirty = true;
    }

    /// The title arrives after the load finishes; attach it to the newest visit of that page.
    pub fn title(&mut self, url: &str, title: &str) {
        if let Some(v) = self.history.iter_mut().find(|v| v.url == url) {
            if v.title != title && !title.is_empty() {
                v.title = title.to_owned();
                self.dirty = true;
            }
        }
    }

    /// Merges imported visits, keeping the higher count and the newer date of each page.
    pub fn import_history(&mut self, visits: Vec<Visit>) -> usize {
        let mut by_url: HashMap<String, Visit> = self.history.drain(..).map(|v| (v.url.clone(), v)).collect();
        let mut added = 0;
        for v in visits.into_iter().filter(|v| remembered(&v.url)) {
            match by_url.get_mut(&v.url) {
                Some(old) => {
                    old.visits = old.visits.max(v.visits);
                    old.last = old.last.max(v.last);
                    if old.title.is_empty() {
                        old.title = v.title;
                    }
                }
                None => {
                    added += 1;
                    by_url.insert(v.url.clone(), v);
                }
            }
        }
        self.history = by_url.into_values().collect();
        self.history.sort_by(|a, b| b.last.cmp(&a.last));
        self.history.truncate(MAX_HISTORY);
        self.dirty = true;
        added
    }

    /// Takes one page out of the history (the History page's ×).
    pub fn forget(&mut self, url: &str) {
        let before = self.history.len();
        self.history.retain(|v| v.url != url);
        self.dirty |= self.history.len() != before;
    }

    /// Empties the history; favorites and site icons stay.
    pub fn clear_history(&mut self) {
        self.dirty |= !self.history.is_empty();
        self.history.clear();
    }

    pub fn import_favorites(&mut self, favorites: Vec<Favorite>) -> usize {
        let before = self.favorites.len();
        for f in favorites {
            if remembered(&f.url) && !self.favorites.iter().any(|g| g.url == f.url) {
                self.favorites.push(f);
            }
        }
        self.dirty = true;
        self.favorites.len() - before
    }

    pub fn toggle_favorite(&mut self, url: &str, title: &str) -> bool {
        self.dirty = true;
        match self.favorites.iter().position(|f| f.url == url) {
            Some(i) => {
                self.favorites.remove(i);
                false
            }
            None => {
                self.favorites.push(Favorite { title: title.into(), url: url.into() });
                true
            }
        }
    }

    /// The hosts the start page would show, so an import can fetch their icons.
    pub fn frequent_hosts(&self, limit: usize) -> Vec<String> {
        self.frequent(limit).iter().filter_map(|v| v["url"].as_str().map(|u| host(u).to_owned())).collect()
    }

    /// Icons imported from another browser, for sites that don't have one of their own here yet.
    pub fn import_icons(&mut self, icons: HashMap<String, String>) -> usize {
        let mut added = 0;
        for (h, icon) in icons {
            if !self.icons.contains_key(&h) {
                self.icons.insert(h, icon);
                added += 1;
            }
        }
        self.dirty |= added > 0;
        added
    }

    pub fn icon(&self, url: &str) -> Option<&str> {
        remembered(url).then(|| self.icons.get(host(url)).map(String::as_str)).flatten()
    }

    pub fn set_icon(&mut self, url: &str, icon: &str) {
        if remembered(url) && remembered(icon) && self.icons.get(host(url)).map(String::as_str) != Some(icon) {
            self.icons.insert(host(url).to_owned(), icon.to_owned());
            self.dirty = true;
        }
    }

    pub fn is_favorite(&self, url: &str) -> bool {
        self.favorites.iter().any(|f| f.url == url)
    }

    /// Address bar suggestions: favorites, then history, scored by how well and how often they match.
    pub fn suggest(&self, query: &str, limit: usize) -> Vec<Value> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let bare = |u: &str| u.split("://").nth(1).unwrap_or(u).trim_start_matches("www.").to_lowercase();
        let mut scored: Vec<(f64, Value)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let favs = self.favorites.iter().map(|f| (f.url.as_str(), f.title.as_str(), 20u32, true));
        let hist = self.history.iter().map(|v| (v.url.as_str(), v.title.as_str(), v.visits, false));
        for (url, title, visits, fav) in favs.chain(hist) {
            let u = bare(url);
            let t = title.to_lowercase();
            let rank = if u.starts_with(&q) {
                3.0
            } else if host(url).split('.').any(|part| part.starts_with(&q)) || t.split_whitespace().any(|w| w.starts_with(&q)) {
                2.0
            } else if u.contains(&q) || t.contains(&q) {
                1.0
            } else {
                continue;
            };
            if !seen.insert(url.trim_end_matches('/').to_owned()) {
                continue;
            }
            let score = rank * 10.0 + (visits as f64).ln_1p() + if fav { 2.0 } else { 0.0 };
            scored.push((score, json!({"url": url, "title": title, "favorite": fav})));
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.into_iter().take(limit).map(|(_, v)| v).collect()
    }

    /// The most visited sites, one entry per host (titled by its most visited page), for the start page.
    pub fn frequent(&self, limit: usize) -> Vec<Value> {
        let mut by_host: HashMap<&str, (u32, &Visit)> = HashMap::new();
        // Sign-in pages are steps on the way somewhere, not places people want to go back to.
        let auth = |h: &str| ["accounts.", "login.", "auth.", "signin.", "sso.", "id."].iter().any(|p| h.starts_with(p));
        for v in self.history.iter().filter(|v| !auth(host(&v.url))) {
            let e = by_host.entry(host(&v.url)).or_insert((0, v));
            e.0 += v.visits;
            if v.visits > e.1.visits {
                e.1 = v;
            }
        }
        let mut list: Vec<_> = by_host.into_iter().collect();
        list.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(b.0)));
        list.into_iter()
            .take(limit)
            .map(|(h, (_, v))| {
                let scheme = if v.url.starts_with("http://") { "http" } else { "https" };
                json!({"url": format!("{scheme}://{h}"), "title": if v.title.is_empty() { h } else { &v.title }, "icon": self.icons.get(h)})
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> Library {
        let mut l = Library::default();
        l.visit("https://news.ycombinator.com/", "Hacker News");
        l.visit("https://www.youtube.com/watch?v=1", "Cats");
        l.visit("https://www.youtube.com/", "YouTube");
        l.visit("https://www.youtube.com/", "YouTube");
        l.visit("vb://start/", "Start Page");
        l
    }

    #[test]
    fn visits_count_up_and_skip_internal_pages() {
        let l = lib();
        assert_eq!(l.history.len(), 3);
        assert_eq!((l.history[0].url.as_str(), l.history[0].visits), ("https://www.youtube.com/", 2));
    }

    #[test]
    fn suggestions_prefer_prefix_matches_and_frequent_pages() {
        let l = lib();
        let s = l.suggest("you", 5);
        assert_eq!(s[0]["url"], "https://www.youtube.com/");
        assert_eq!(s.len(), 2);
        assert_eq!(l.suggest("hacker", 5)[0]["title"], "Hacker News");
        assert!(l.suggest("zzz", 5).is_empty());
    }

    #[test]
    fn frequent_sites_group_by_host() {
        let f = lib().frequent(8);
        assert_eq!(f[0]["title"], "YouTube");
        assert_eq!(f[0]["url"], "https://youtube.com");
        assert_eq!(f.len(), 2);
    }

    #[test]
    fn frequent_sites_skip_sign_in_pages_and_carry_their_icon() {
        let mut l = lib();
        l.visit("https://accounts.google.com/signin", "Sign In");
        l.visit("https://accounts.google.com/signin", "Sign In");
        l.set_icon("https://www.youtube.com/watch?v=2", "https://www.youtube.com/apple-touch-icon.png");
        let f = l.frequent(8);
        assert!(f.iter().all(|s| s["title"] != "Sign In"));
        assert_eq!(f[0]["icon"], "https://www.youtube.com/apple-touch-icon.png");
    }

    #[test]
    fn each_persona_has_its_own_library_and_the_first_keeps_library_json() {
        let dir = crate::config::dir();
        let _ = std::fs::create_dir_all(&dir);
        // An install from before personas: its library.json is the first persona's, as it was.
        let mut old = lib();
        old.toggle_favorite("https://mail.google.com/", "Gmail");
        old.save(&file_of(crate::persona::DEFAULT_ID));
        assert!(file_of(crate::persona::DEFAULT_ID).ends_with("library.json"));

        let work = crate::persona::new_id();
        let mut libs = Libraries::on_disk();
        assert!(libs.get(crate::persona::DEFAULT_ID).is_favorite("https://mail.google.com/"), "favorites and history stay");
        assert_eq!(libs.get(crate::persona::DEFAULT_ID).history.len(), 3);
        assert!(libs.get(&work).history.is_empty() && libs.get(&work).favorites.is_empty(), "a new persona starts empty");
        libs.get(&work).visit("https://jira.example.com/", "Jira");
        libs.save();
        assert!(file_of(&work).exists());

        let mut again = Libraries::on_disk();
        assert_eq!(again.get(&work).history[0].url, "https://jira.example.com/", "it survives a relaunch");
        assert!(again.get(crate::persona::DEFAULT_ID).suggest("jira", 5).is_empty(), "and stays out of the other persona");
        again.remove(&work);
        assert!(!file_of(&work).exists());
        let _ = std::fs::remove_file(file_of(crate::persona::DEFAULT_ID));
    }

    #[test]
    fn forgetting_a_page_or_clearing_keeps_favorites() {
        let mut l = lib();
        l.toggle_favorite("https://github.com/", "GitHub");
        l.forget("https://www.youtube.com/");
        assert!(l.history.iter().all(|v| v.url != "https://www.youtube.com/"));
        assert_eq!(l.history.len(), 2);
        l.clear_history();
        assert!(l.history.is_empty() && l.is_favorite("https://github.com/"));
    }

    #[test]
    fn imported_history_merges_without_duplicates() {
        let mut l = lib();
        let added = l.import_history(vec![
            Visit { url: "https://www.youtube.com/".into(), title: "YT".into(), visits: 50, last: 1 },
            Visit { url: "https://github.com/".into(), title: "GitHub".into(), visits: 3, last: 2 },
            Visit { url: "chrome://settings".into(), title: "".into(), visits: 3, last: 2 },
        ]);
        assert_eq!(added, 1);
        assert_eq!(l.history.iter().find(|v| v.url == "https://www.youtube.com/").unwrap().visits, 50);
        assert_eq!(l.history.len(), 4);
    }
}
