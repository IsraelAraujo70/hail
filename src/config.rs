//! Settings saved between launches, in `~/Library/Application Support/voice-browser/config.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::openrouter;

pub fn dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("voice-browser")
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    pub key: String,
    pub model: String,
    /// Notes for the assistant about the user's sites, e.g. what "next" means on their form.
    pub instructions: String,
    /// "side" (vertical tabs in a sidebar, like Chrome) or "top" (Safari's tab row).
    pub layout: String,
    /// Whether the sidebar is expanded (side layout) or shown (top layout).
    pub sidebar: bool,
    /// "system", "light" or "dark".
    pub theme: String,
    /// One of the macOS accent colors, or "multicolor" to follow the system's.
    pub accent: String,
    /// "always", "toggle" or "push".
    pub mic_mode: String,
    /// Global shortcut for toggle and push-to-talk, in `global-hotkey` syntax ("alt+Space").
    pub hotkey: String,
    /// Show the assistant as a chat panel on the right instead of the status line under the toolbar.
    pub panel: bool,
    /// Speak answers out loud.
    pub speak: bool,
    pub auto_update: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            key: String::new(),
            model: openrouter::DEFAULT_MODEL.into(),
            instructions: String::new(),
            layout: "top".into(),
            sidebar: false,
            theme: "system".into(),
            accent: "multicolor".into(),
            mic_mode: "always".into(),
            hotkey: "alt+Space".into(),
            panel: false,
            speak: true,
            auto_update: true,
        }
    }
}

impl Config {
    fn path() -> PathBuf {
        dir().join("config.json")
    }

    pub fn load() -> Self {
        let mut c: Config = std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        if let Ok(k) = std::env::var("OPENROUTER_API_KEY") {
            c.key = k;
        }
        if c.model.is_empty() {
            c.model = openrouter::DEFAULT_MODEL.into();
        }
        c
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, serde_json::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// What the window and settings pages may see: everything but the key itself.
    pub fn public(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        v["key"] = serde_json::Value::Null;
        v["hasKey"] = (!self.key.is_empty()).into();
        v
    }

    /// Applies one setting sent by a page. Unknown names and wrong types are ignored.
    pub fn set(&mut self, name: &str, value: &serde_json::Value) {
        let s = || value.as_str().map(str::to_owned);
        let b = value.as_bool();
        match name {
            "key" => {
                if let Some(k) = s().map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()) {
                    self.key = k;
                }
            }
            "model" => {
                if let Some(m) = s().map(|m| m.trim().to_owned()) {
                    self.model = if m.is_empty() { openrouter::DEFAULT_MODEL.into() } else { m };
                }
            }
            "instructions" => self.instructions = s().unwrap_or_default().trim().to_owned(),
            "layout" if matches!(value.as_str(), Some("side" | "top")) => self.layout = s().unwrap(),
            "theme" if matches!(value.as_str(), Some("system" | "light" | "dark")) => self.theme = s().unwrap(),
            "accent" => self.accent = s().unwrap_or_else(|| self.accent.clone()),
            "mic_mode" if matches!(value.as_str(), Some("always" | "toggle" | "push")) => self.mic_mode = s().unwrap(),
            "hotkey" => self.hotkey = s().unwrap_or_else(|| self.hotkey.clone()),
            "sidebar" if b.is_some() => self.sidebar = b.unwrap(),
            "panel" if b.is_some() => self.panel = b.unwrap(),
            "speak" if b.is_some() => self.speak = b.unwrap(),
            "auto_update" if b.is_some() => self.auto_update = b.unwrap(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_config_files_keep_their_key_and_get_defaults() {
        let c: Config = serde_json::from_str(r#"{"key":"sk-or-x","model":"","instructions":"n"}"#).unwrap();
        assert_eq!((c.key.as_str(), c.layout.as_str(), c.mic_mode.as_str()), ("sk-or-x", "top", "always"));
    }

    #[test]
    fn pages_never_see_the_key_and_cannot_set_nonsense() {
        let mut c = Config { key: "sk-or-secret".into(), ..Config::default() };
        assert!(!c.public().to_string().contains("secret"));
        c.set("layout", &json!("diagonal"));
        c.set("key", &json!("  "));
        c.set("mic_mode", &json!("push"));
        assert_eq!((c.layout.as_str(), c.key.as_str(), c.mic_mode.as_str()), ("top", "sk-or-secret", "push"));
    }
}
