//! The browser's own history and favorites, kept as JSON next to the settings.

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

impl Library {
    fn path() -> PathBuf {
        crate::config::dir().join("library.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&mut self) {
        if !self.dirty {
            return;
        }
        let path = Self::path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        if let Ok(s) = serde_json::to_string(self) {
            if std::fs::write(&path, s).is_ok() {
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
