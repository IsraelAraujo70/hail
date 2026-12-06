//! Files pages download: where each one went and how it ended, newest first, kept in
//! `downloads.json` beside the settings. WebKit saves them to ~/Downloads (wry picks a free name);
//! the Downloads page (`vb://downloads/`) lists them and opens or reveals them.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX: usize = 200;
/// A `data:` URL can be megabytes long; the list only needs to tell downloads apart.
const URL_CAP: usize = 2048;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Active,
    Done,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Download {
    pub id: u64,
    pub url: String,
    pub path: String,
    /// Seconds since the Unix epoch.
    pub started: i64,
    pub state: State,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Downloads {
    pub list: Vec<Download>,
    #[serde(skip)]
    on_disk: bool,
}

fn cap(url: &str) -> &str {
    match url.char_indices().nth(URL_CAP) {
        Some((i, _)) => &url[..i],
        None => url,
    }
}

fn file() -> std::path::PathBuf {
    crate::config::dir().join("downloads.json")
}

impl Downloads {
    /// The saved list. A download still running when the app quit didn't finish.
    pub fn on_disk() -> Self {
        let mut d: Downloads = std::fs::read_to_string(file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        d.on_disk = true;
        for x in d.list.iter_mut().filter(|x| x.state == State::Active) {
            x.state = State::Failed;
        }
        d
    }

    fn save(&self) {
        if !self.on_disk {
            return;
        }
        let _ = std::fs::create_dir_all(crate::config::dir());
        if let Ok(s) = serde_json::to_string(self) {
            let _ = std::fs::write(file(), s);
        }
    }

    /// A download began; returns its id.
    pub fn start(&mut self, url: &str, path: &str) -> u64 {
        let id = self.list.iter().map(|d| d.id).max().unwrap_or(0) + 1;
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        self.list.insert(0, Download { id, url: cap(url).to_owned(), path: path.to_owned(), started, state: State::Active });
        self.list.truncate(MAX);
        self.save();
        id
    }

    /// The newest running download of `url` ended (macOS tells only the URL, never the file).
    pub fn finish(&mut self, url: &str, ok: bool) -> Option<Download> {
        let d = self.list.iter_mut().find(|d| d.state == State::Active && d.url == cap(url))?;
        d.state = if ok { State::Done } else { State::Failed };
        let d = d.clone();
        self.save();
        Some(d)
    }

    pub fn get(&self, id: u64) -> Option<&Download> {
        self.list.iter().find(|d| d.id == id)
    }

    pub fn remove(&mut self, id: u64) {
        self.list.retain(|d| d.id != id || d.state == State::Active);
        self.save();
    }

    /// Forgets every finished download; the files stay where they are.
    pub fn clear(&mut self) {
        self.list.retain(|d| d.state == State::Active);
        self.save();
    }

    pub fn active(&self) -> usize {
        self.list.iter().filter(|d| d.state == State::Active).count()
    }

    /// The list as the Downloads page draws it, with each file's name, size and whether it's still there.
    pub fn page_rows(&self) -> Vec<Value> {
        self.list
            .iter()
            .map(|d| {
                let meta = std::fs::metadata(&d.path).ok();
                let name = std::path::Path::new(&d.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                json!({
                    "id": d.id,
                    "name": name,
                    "host": crate::library::host(&d.url),
                    "state": d.state,
                    "exists": meta.is_some(),
                    "size": meta.map_or(0, |m| m.len()),
                    "started": d.started,
                })
            })
            .collect()
    }
}

/// The file's name, for status lines.
pub fn name_of(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_owned())
}

/// Opens the file with its app, or shows it selected in Finder.
pub fn open(path: &str, reveal: bool) {
    #[cfg(target_os = "macos")]
    let r = if reveal { std::process::Command::new("open").arg("-R").arg(path).spawn() } else { std::process::Command::new("open").arg(path).spawn() };
    // ponytail: Linux has no portable "reveal"; it opens the folder instead.
    #[cfg(not(target_os = "macos"))]
    let r = {
        let p = std::path::Path::new(path);
        let target = if reveal { p.parent().unwrap_or(p) } else { p };
        std::process::Command::new("xdg-open").arg(target).spawn()
    };
    let _ = r;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_runs_then_finishes_and_clear_keeps_running_ones() {
        let mut d = Downloads::default();
        let a = d.start("https://example.com/a.zip", "/tmp/a.zip");
        let b = d.start("https://example.com/b.pdf", "/tmp/b.pdf");
        assert_eq!((d.list[0].id, d.active()), (b, 2), "newest first, both running");
        assert_eq!(d.finish("https://example.com/a.zip", true).map(|x| x.state), Some(State::Done));
        assert!(d.finish("https://example.com/a.zip", true).is_none(), "a finished download doesn't finish twice");
        d.clear();
        assert_eq!(d.list.iter().map(|x| x.id).collect::<Vec<_>>(), [b], "the running one stays");
        d.remove(b);
        assert_eq!(d.list.len(), 1, "a running download can't be removed");
        d.finish("https://example.com/b.pdf", false);
        assert_eq!(d.get(b).map(|x| x.state), Some(State::Failed));
        let _ = a;
    }

    #[test]
    fn long_data_urls_are_capped_but_still_match() {
        let mut d = Downloads::default();
        let url = format!("data:text/plain,{}", "x".repeat(10_000));
        d.start(&url, "/tmp/x.txt");
        assert_eq!(d.list[0].url.chars().count(), URL_CAP);
        assert!(d.finish(&url, true).is_some());
    }
}
