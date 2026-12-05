//! Which sites may use the camera, the microphone or the screen, like Safari's Websites settings.
//! A page that asks gets a native prompt the first time; the answer is kept per site in
//! `permissions.json` and Settings → Websites forgets it. Pages never get a device silently.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    Camera,
    Microphone,
    Screen,
}

impl Device {
    pub fn name(self) -> &'static str {
        match self {
            Device::Camera => "camera",
            Device::Microphone => "microphone",
            Device::Screen => "screen",
        }
    }
}

/// Site (see `site`) → device → allowed.
pub type Store = BTreeMap<String, BTreeMap<Device, bool>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Ask,
}

/// What to do with a request for `devices` from `site`: a device it was refused refuses the whole
/// request (getUserMedia fails as a whole anyway), all of them allowed lets it through, and anything
/// not answered yet asks.
pub fn decide(store: &Store, site: &str, devices: &[Device]) -> Decision {
    let saved = store.get(site);
    let answer = |d: &Device| saved.and_then(|s| s.get(d)).copied();
    if devices.is_empty() || devices.iter().any(|d| answer(d) == Some(false)) {
        Decision::Deny
    } else if devices.iter().all(|d| answer(d) == Some(true)) {
        Decision::Allow
    } else {
        Decision::Ask
    }
}

pub fn remember(store: &mut Store, site: &str, devices: &[Device], allow: bool) {
    let saved = store.entry(site.to_owned()).or_default();
    for d in devices {
        saved.insert(*d, allow);
    }
}

/// The key a decision is kept under: the page's own site, or "frame in page" for a frame from
/// another site, so allowing meet.google.com never lets another page that embeds it in.
pub fn site(requester: &str, page: &str) -> String {
    if requester == page || page.is_empty() { requester.to_owned() } else { format!("{requester} in {page}") }
}

/// "https://meet.google.com" → "meet.google.com"; "http://localhost:8765" → "localhost:8765".
pub fn host(origin: &str) -> &str {
    let rest = origin.split_once("://").map_or(origin, |(_, r)| r);
    if rest.is_empty() { "this page" } else { rest }
}

/// The prompt's question, "Allow meet.google.com to use your camera and microphone?".
pub fn question(site: &str, devices: &[Device]) -> String {
    let who = match site.split_once(" in ") {
        Some((frame, page)) => format!("{} (on {})", host(frame), host(page)),
        None => host(site).to_owned(),
    };
    let what = match devices {
        [Device::Screen] => "share your screen".to_owned(),
        _ => {
            let names: Vec<&str> = devices.iter().map(|d| d.name()).collect();
            format!("use your {}", names.join(" and "))
        }
    };
    format!("Allow {who} to {what}?")
}

/// "Camera: Allowed · Microphone: Not allowed", for Settings → Websites.
pub fn summary(saved: &BTreeMap<Device, bool>) -> String {
    let parts: Vec<String> = saved
        .iter()
        .map(|(d, allow)| {
            let mut name = d.name().to_owned();
            name[..1].make_ascii_uppercase();
            format!("{name}: {}", if *allow { "Allowed" } else { "Not allowed" })
        })
        .collect();
    parts.join(" · ")
}

fn path() -> PathBuf {
    crate::config::dir().join("permissions.json")
}

pub fn load() -> Store {
    std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(store: &Store) {
    let path = path();
    let written = std::fs::create_dir_all(path.parent().unwrap()).and_then(|_| std::fs::write(&path, serde_json::to_string_pretty(store).unwrap_or_default()));
    if let Err(e) = written {
        eprintln!("[media] couldn't save {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Device::*;

    #[test]
    fn a_site_is_asked_once_and_its_answer_is_kept() {
        let mut s = Store::new();
        let meet = "https://meet.google.com";
        assert_eq!(decide(&s, meet, &[Camera, Microphone]), Decision::Ask, "never asked: ask");
        remember(&mut s, meet, &[Camera, Microphone], true);
        assert_eq!(decide(&s, meet, &[Camera, Microphone]), Decision::Allow);
        assert_eq!(decide(&s, meet, &[Microphone]), Decision::Allow, "a part of what was allowed");
        assert_eq!(decide(&s, meet, &[Screen]), Decision::Ask, "the screen is its own question");
        assert_eq!(decide(&s, "https://evil.example", &[Camera]), Decision::Ask, "another site starts from scratch");
    }

    #[test]
    fn a_refused_device_refuses_the_whole_request() {
        let mut s = Store::new();
        remember(&mut s, "https://a.example", &[Camera], false);
        remember(&mut s, "https://a.example", &[Microphone], true);
        assert_eq!(decide(&s, "https://a.example", &[Camera, Microphone]), Decision::Deny);
        assert_eq!(decide(&s, "https://a.example", &[Microphone]), Decision::Allow);
        assert_eq!(decide(&s, "https://a.example", &[]), Decision::Deny, "a request for nothing gets nothing");
    }

    #[test]
    fn forgetting_a_site_asks_again() {
        let mut s = Store::new();
        remember(&mut s, "https://a.example", &[Camera], true);
        s.remove("https://a.example");
        assert_eq!(decide(&s, "https://a.example", &[Camera]), Decision::Ask);
    }

    #[test]
    fn an_embedded_frame_is_its_own_site() {
        let mut s = Store::new();
        remember(&mut s, "https://meet.google.com", &[Camera], true);
        let framed = site("https://meet.google.com", "https://evil.example");
        assert_eq!(decide(&s, &framed, &[Camera]), Decision::Ask, "allowing Meet doesn't let a page that embeds it in");
        assert_eq!(site("https://meet.google.com", "https://meet.google.com"), "https://meet.google.com");
        assert_eq!(question(&framed, &[Camera]), "Allow meet.google.com (on evil.example) to use your camera?");
    }

    #[test]
    fn the_prompt_names_the_site_and_the_devices() {
        assert_eq!(question("https://meet.google.com", &[Camera, Microphone]), "Allow meet.google.com to use your camera and microphone?");
        assert_eq!(question("http://localhost:8765", &[Microphone]), "Allow localhost:8765 to use your microphone?");
        assert_eq!(question("https://zoom.us", &[Screen]), "Allow zoom.us to share your screen?");
        assert_eq!(summary(&BTreeMap::from([(Camera, true), (Microphone, false)])), "Camera: Allowed · Microphone: Not allowed");
    }

    #[test]
    fn the_store_survives_a_round_trip() {
        let mut s = Store::new();
        remember(&mut s, "https://meet.google.com", &[Camera, Screen], true);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, r#"{"https://meet.google.com":{"camera":true,"screen":true}}"#);
        assert_eq!(serde_json::from_str::<Store>(&json).unwrap(), s);
    }
}
