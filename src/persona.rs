//! Personas: identities inside one window. A tab belongs to one persona for its whole life, and
//! each persona has its own cookies and site data (a WebKit data store), history, favorites and
//! saved logins. The list lives in `config.json` (`Config::personas`).
//!
//! The first persona of an install from before personas is "Personal" with the id [`DEFAULT_ID`]:
//! it keeps WebKit's default data store, so no cookie moves and every sign-in stays. A persona made
//! later gets a fresh id that doubles as its data store's identifier (macOS 14 and later, which is
//! why that's Hail's minimum).

use serde::{Deserialize, Serialize};

/// The persona on WebKit's default data store and the `library.json` of before personas.
pub const DEFAULT_ID: &str = "default";

/// The icons a persona can wear, by name (drawn by `icon`).
pub const ICONS: [&str; 6] = ["person", "briefcase", "home", "star", "heart", "book"];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Persona {
    /// [`DEFAULT_ID`], or 32 hex digits that are also the data store's identifier.
    pub id: String,
    /// Empty until someone names it: then it reads "Personal" in the interface language.
    pub name: String,
    /// One of the eight accent colors (`theme::ACCENTS`).
    pub color: String,
    /// One of [`ICONS`].
    pub icon: String,
    /// Chrome profile folder (`Default`, `Profile 1`, …) imported into this persona, so
    /// re-importing the same profile updates this persona instead of making a second one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome_profile: Option<String>,
    /// Optional Bitwarden account and vault scope used as a password source for this persona.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitwarden: Option<crate::bitwarden::PersonaBitwarden>,
    /// Default destination for newly saved logins (`vault::LoginSource::id`, e.g. `"keychain"` or
    /// `"bitwarden"`). Empty means the Hail Keychain.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub save_to: String,
    /// Origins (`scheme://host[:port]`) where Hail never offers to save a password in this persona.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub never_save: Vec<String>,
}

impl Persona {
    /// What an install from before personas becomes.
    pub fn personal() -> Persona {
        Persona { id: DEFAULT_ID.into(), name: String::new(), color: "blue".into(), icon: "person".into(), chrome_profile: None, bitwarden: None, save_to: String::new(), never_save: Vec::new() }
    }

    /// The name to show.
    pub fn label(&self) -> String {
        match self.name.trim() {
            "" => crate::i18n::tr("persona.personal").into(),
            name => name.into(),
        }
    }

    /// The WebKit data store this persona's pages use: None for the default store.
    pub fn store(&self) -> Option<[u8; 16]> {
        store_of(&self.id)
    }
}

/// The data store identifier an id names; None for [`DEFAULT_ID`] (WebKit's default store).
pub fn store_of(id: &str) -> Option<[u8; 16]> {
    if id.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(id.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// A fresh persona id: 16 random bytes in hex, set up as a version 4 UUID (WebKit takes any UUID).
pub fn new_id() -> String {
    let mut bytes = [0u8; 16];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    if read.is_err() {
        // No /dev/urandom: the clock and the process are unique enough for an id that only has to
        // differ from this install's others.
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        bytes = (t ^ ((std::process::id() as u128) << 64)).to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The persona a new one gets: a name, the first accent color nobody wears yet, and an icon.
pub fn next(existing: &[Persona], name: String) -> Persona {
    let colors = crate::theme::ACCENTS.map(|(c, _)| c);
    let color = colors.iter().find(|c| !existing.iter().any(|p| p.color == **c)).unwrap_or(&colors[existing.len() % colors.len()]);
    let icon = ICONS[existing.len().min(ICONS.len() - 1).max(1)];
    Persona { id: new_id(), name, color: (*color).into(), icon: icon.into(), chrome_profile: None, bitwarden: None, save_to: String::new(), never_save: Vec::new() }
}

/// A list a hand-edited or old config can't break: at least one persona, ids unique, colors and
/// icons ones Hail draws.
pub fn normalize(list: &mut Vec<Persona>) {
    let mut seen = std::collections::HashSet::new();
    list.retain(|p| (p.id == DEFAULT_ID || store_of(&p.id).is_some()) && seen.insert(p.id.clone()));
    if list.is_empty() {
        list.push(Persona::personal());
    }
    for p in list.iter_mut() {
        if !crate::theme::ACCENTS.iter().any(|(c, _)| *c == p.color) {
            p.color = "blue".into();
        }
        if !ICONS.contains(&p.icon.as_str()) {
            p.icon = "person".into();
        }
        let mut seen_never = std::collections::HashSet::new();
        p.never_save.retain(|o| !o.is_empty() && seen_never.insert(o.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_persona_keeps_webkits_default_store_and_new_ones_get_their_own() {
        assert_eq!(Persona::personal().store(), None, "an existing install's sign-ins stay where they are");
        let a = new_id();
        let b = new_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        let store = store_of(&a).expect("a new id is a data store identifier");
        assert_eq!(store.iter().map(|b| format!("{b:02x}")).collect::<String>(), a);
        assert_eq!(store[6] >> 4, 4, "a version 4 UUID");
        assert_eq!(store_of("not hex at all, but 32 chars long"), None);
    }

    #[test]
    fn a_broken_list_still_gives_one_persona_and_unique_ids() {
        let mut list = Vec::new();
        normalize(&mut list);
        assert_eq!(list, [Persona::personal()]);

        let work = Persona { id: new_id(), name: "Work".into(), color: "chartreuse".into(), icon: "rocket".into(), ..Persona::personal() };
        let mut list = vec![Persona::personal(), work.clone(), work.clone(), Persona { id: "../evil".into(), ..work.clone() }];
        normalize(&mut list);
        assert_eq!(list.len(), 2, "duplicates and ids that aren't store identifiers go");
        assert_eq!((list[1].color.as_str(), list[1].icon.as_str()), ("blue", "person"));
    }

    #[test]
    fn an_unnamed_first_persona_reads_personal_in_the_interface_language() {
        crate::i18n::apply("pt");
        assert_eq!(Persona::personal().label(), "Pessoal");
        crate::i18n::apply("en");
        assert_eq!(Persona::personal().label(), "Personal");
        assert_eq!(Persona { name: " Me ".into(), ..Persona::personal() }.label(), "Me");
    }

    #[test]
    fn a_new_persona_wears_a_color_nobody_has() {
        let list = vec![Persona::personal()];
        let work = next(&list, "Work".into());
        assert_eq!((work.color.as_str(), work.icon.as_str()), ("purple", "briefcase"));
        assert!(work.store().is_some());
    }

    #[test]
    fn chrome_profile_is_optional_and_survives_serialization() {
        let old: Persona = serde_json::from_str(r#"{"id":"default","name":"","color":"blue","icon":"person"}"#).unwrap();
        assert_eq!(old.chrome_profile, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("chrome_profile"));

        let imported = Persona { chrome_profile: Some("Profile 1".into()), ..next(&[old], "Acme".into()) };
        let json = serde_json::to_string(&imported).unwrap();
        let back: Persona = serde_json::from_str(&json).unwrap();
        assert_eq!(back.chrome_profile.as_deref(), Some("Profile 1"));
    }
}
