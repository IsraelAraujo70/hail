//! Settings saved between launches, in `~/Library/Application Support/voice-browser/config.json`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::persona::{self, Persona};
use crate::providers;

/// The tab sidebar's width in points: its default, and the range a drag keeps it in.
pub const SIDEBAR_WIDTH: f32 = 252.0;
pub const SIDEBAR_MIN: f32 = 180.0;
pub const SIDEBAR_MAX: f32 = 420.0;

/// The assistant chat panel's width in points: its default, and the range a drag keeps it in.
pub const PANEL_WIDTH: f32 = 320.0;
pub const PANEL_MIN: f32 = 260.0;
pub const PANEL_MAX: f32 = 560.0;

pub fn dir() -> PathBuf {
    // Tests that change a setting save it, so they write to a scratch folder, never the user's.
    if cfg!(test) {
        return std::env::temp_dir().join(format!("voice-browser-test-{}", std::process::id()));
    }
    dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("voice-browser")
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    /// Provider (id from the registry) of the model that drives the browser.
    pub agent_provider: String,
    /// That provider's model.
    pub model: String,
    /// Provider of speech to text, chosen independently of the assistant's.
    pub voice_provider: String,
    pub voice_model: String,
    /// Skip silence and background noise before sending audio to transcription.
    pub voice_silence_filter: bool,
    /// Strip filler words ("um", "uh", "éé", "tipo", …) from raw transcripts.
    pub voice_remove_fillers: bool,
    /// Optional lightweight AI cleanup pass on transcripts using the assistant provider.
    pub voice_ai_cleanup: bool,
    /// What each provider needs, by provider id then setting name: `{"openrouter": {"key": "…"}}`.
    pub providers: BTreeMap<String, BTreeMap<String, String>>,
    /// The OpenRouter key from before `providers` existed; read once, moved by `normalize`, never written.
    #[serde(rename = "key", skip_serializing)]
    legacy_key: String,
    /// Notes for the assistant about the user's sites, e.g. what "next" means on their form.
    pub instructions: String,
    /// "side" (vertical tabs in a sidebar, like Chrome) or "top" (Safari's tab row).
    pub layout: String,
    /// Whether the sidebar is expanded (side layout) or shown (top layout).
    pub sidebar: bool,
    /// The expanded sidebar's width (dragging its edge sets it), within `SIDEBAR_MIN..=SIDEBAR_MAX`.
    pub sidebar_width: f32,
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
    /// The assistant panel's width (dragging its edge sets it), within `PANEL_MIN..=PANEL_MAX`.
    pub panel_width: f32,
    /// Speak answers out loud.
    pub speak: bool,
    /// Listening is paused in "always" mode (the mic is off); kept so a relaunch stays muted.
    pub mic_paused: bool,
    /// The assistant's cursor glides to each element before it clicks or types (about a quarter
    /// second each); off, it acts at once and only the page's glow shows it has the page.
    pub show_cursor: bool,
    pub auto_update: bool,
    /// Reopen the tabs that were open when Hail last quit.
    pub restore_tabs: bool,
    /// The language of Hail's own interface: "auto" (the macOS language), "en" or "pt".
    pub language: String,
    /// The identities a tab can belong to, in the order the sidebar and menus list them. Never
    /// empty: a config from before personas reads as one, "Personal" on WebKit's default store.
    pub personas: Vec<Persona>,
    /// Connected Bitwarden accounts (metadata only: no master password, API secret, or session key).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bitwarden_accounts: Vec<crate::bitwarden::BitwardenAccount>,
    /// User-chosen path to the `bw` binary ("Choose its location…"); empty = auto-detect.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bw_path: String,
    /// Idle minutes before external password sources lock (0 = never; default 15).
    #[serde(default = "default_lock_timeout_mins")]
    pub lock_timeout_mins: u32,
}

fn default_lock_timeout_mins() -> u32 {
    crate::bitwarden::DEFAULT_LOCK_TIMEOUT_MINS
}

impl Default for Config {
    fn default() -> Self {
        Self {
            agent_provider: providers::DEFAULT_PROVIDER.into(),
            model: providers::default_chat_model(providers::DEFAULT_PROVIDER).into(),
            voice_provider: providers::DEFAULT_PROVIDER.into(),
            voice_model: providers::default_speech_model(providers::DEFAULT_PROVIDER).into(),
            voice_silence_filter: true,
            voice_remove_fillers: true,
            voice_ai_cleanup: false,
            providers: BTreeMap::new(),
            legacy_key: String::new(),
            instructions: String::new(),
            layout: "top".into(),
            sidebar: false,
            sidebar_width: SIDEBAR_WIDTH,
            theme: "system".into(),
            accent: "multicolor".into(),
            mic_mode: "always".into(),
            hotkey: "alt+Space".into(),
            panel: false,
            panel_width: PANEL_WIDTH,
            speak: true,
            mic_paused: false,
            show_cursor: true,
            auto_update: true,
            restore_tabs: true,
            language: "auto".into(),
            personas: vec![Persona::personal()],
            bitwarden_accounts: Vec::new(),
            bw_path: String::new(),
            lock_timeout_mins: default_lock_timeout_mins(),
        }
    }
}

impl Config {
    fn path() -> PathBuf {
        dir().join("config.json")
    }

    /// Whether a saved `config.json` already exists on disk (false on a brand-new install).
    pub fn exists() -> bool {
        Self::path().exists()
    }

    pub fn load() -> Self {
        let mut c: Self = std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let migrating = !c.legacy_key.is_empty() || c.voice_provider == "antigravity";
        Self::normalize(&mut c);
        if migrating {
            // Rewrite the file now so the old top-level key doesn't linger next to the new place.
            let _ = c.save();
        }
        // The environment wins over what's saved.
        for p in providers::REGISTRY {
            for s in p.settings {
                if let Some(v) = s.env.and_then(|e| std::env::var(e).ok()).filter(|v| !v.is_empty()) {
                    c.providers.entry(p.id.into()).or_default().insert(s.name.into(), v);
                }
            }
        }
        c
    }

    /// Moves the old top-level key into `providers` and replaces unknown providers and empty models
    /// with the defaults.
    fn normalize(&mut self) {
        let legacy = std::mem::take(&mut self.legacy_key);
        if !legacy.is_empty() {
            self.providers.entry("openrouter".into()).or_default().entry("key".into()).or_insert(legacy);
        }
        if providers::get(&self.agent_provider).is_none_or(|p| p.chat.is_none()) {
            self.agent_provider = providers::DEFAULT_PROVIDER.into();
            self.model.clear();
        }
        if self.voice_provider == "antigravity" {
            self.voice_provider = providers::local_speech::PROVIDER.id.into();
        }
        if providers::get(&self.voice_provider).is_none_or(|p| p.speech.is_none()) {
            self.voice_provider = providers::DEFAULT_PROVIDER.into();
            self.voice_model.clear();
        }
        // If voice_provider was migrated (or loaded without a voice_model field, picking up
        // Config::default()'s OpenRouter model), replace a model belonging to another provider.
        let model_from_other_speech_provider = providers::REGISTRY
            .iter()
            .filter(|p| p.id != self.voice_provider)
            .filter_map(|p| p.speech.as_ref())
            .any(|s| s.default_model == self.voice_model || s.models.iter().any(|m| m.id == self.voice_model));
        if model_from_other_speech_provider {
            self.voice_model.clear();
        }
        if self.model.is_empty() {
            self.model = providers::default_chat_model(&self.agent_provider).into();
        }
        if self.voice_model.is_empty() {
            self.voice_model = providers::default_speech_model(&self.voice_provider).into();
        }
        self.sidebar_width = self.sidebar_width.clamp(SIDEBAR_MIN, SIDEBAR_MAX);
        self.panel_width = self.panel_width.clamp(PANEL_MIN, PANEL_MAX);
        persona::normalize(&mut self.personas);
        let account_ids: Vec<String> = self.bitwarden_accounts.iter().map(|a| a.id.clone()).collect();
        for p in &mut self.personas {
            if p.bitwarden.as_ref().is_some_and(|b| !account_ids.contains(&b.account_id)) {
                p.bitwarden = None;
            }
        }
    }

    /// The persona with this id, if it still exists.
    pub fn persona(&self, id: &str) -> Option<&Persona> {
        self.personas.iter().find(|p| p.id == id)
    }

    /// The first persona: what a login without one belongs to, and where tabs open by default.
    pub fn first_persona(&self) -> &Persona {
        &self.personas[0]
    }

    /// One provider setting ("" while unset).
    pub fn setting(&self, provider: &str, name: &str) -> &str {
        self.providers.get(provider).and_then(|p| p.get(name)).map_or("", String::as_str)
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

    /// What the window and settings pages may see: no secret, only whether each setting is filled in.
    pub fn public(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        let filled: serde_json::Map<String, serde_json::Value> = providers::REGISTRY
            .iter()
            .map(|p| (p.id.to_owned(), p.settings.iter().map(|s| (s.name.to_owned(), serde_json::Value::from(!self.setting(p.id, s.name).is_empty()))).collect::<serde_json::Map<_, _>>().into()))
            .collect();
        v["providers"] = filled.into();
        v["registry"] = providers::registry_json();
        v
    }

    /// Applies one setting sent by a page. Unknown names and wrong types are ignored.
    pub fn set(&mut self, name: &str, value: &serde_json::Value) {
        let s = || value.as_str().map(str::to_owned);
        let b = value.as_bool();
        match name {
            "agent_provider" => {
                if let Some(id) = s().filter(|id| providers::get(id).is_some_and(|p| p.chat.is_some())) {
                    if id != self.agent_provider {
                        self.model = providers::default_chat_model(&id).into();
                    }
                    self.agent_provider = id;
                }
            }
            "model" => {
                if let Some(m) = s().map(|m| m.trim().to_owned()) {
                    self.model = if m.is_empty() { providers::default_chat_model(&self.agent_provider).into() } else { m };
                }
            }
            "voice_provider" => {
                if let Some(id) = s().filter(|id| providers::get(id).is_some_and(|p| p.speech.is_some())) {
                    if id != self.voice_provider {
                        self.voice_model = providers::default_speech_model(&id).into();
                    }
                    self.voice_provider = id;
                }
            }
            "voice_model" => {
                if let Some(m) = s().map(|m| m.trim().to_owned()) {
                    self.voice_model = if m.is_empty() { providers::default_speech_model(&self.voice_provider).into() } else { m };
                }
            }
            "voice_silence_filter" if b.is_some() => self.voice_silence_filter = b.unwrap(),
            "voice_remove_fillers" if b.is_some() => self.voice_remove_fillers = b.unwrap(),
            "voice_ai_cleanup" if b.is_some() => self.voice_ai_cleanup = b.unwrap(),
            // {"provider": "openrouter", "name": "key", "value": "…"}: an empty value changes nothing.
            "provider_setting" => {
                let field = |k: &str| value[k].as_str().map(str::trim).unwrap_or_default();
                let known = providers::get(field("provider")).is_some_and(|p| p.settings.iter().any(|s| s.name == field("name")));
                if known && !field("value").is_empty() {
                    self.providers.entry(field("provider").into()).or_default().insert(field("name").into(), field("value").into());
                }
            }
            "instructions" => self.instructions = s().unwrap_or_default().trim().to_owned(),
            "layout" if matches!(value.as_str(), Some("side" | "top")) => self.layout = s().unwrap(),
            "theme" if matches!(value.as_str(), Some("system" | "light" | "dark")) => self.theme = s().unwrap(),
            "accent" => self.accent = s().unwrap_or_else(|| self.accent.clone()),
            "mic_mode" if matches!(value.as_str(), Some("always" | "toggle" | "push")) => self.mic_mode = s().unwrap(),
            "hotkey" => self.hotkey = s().unwrap_or_else(|| self.hotkey.clone()),
            "sidebar" if b.is_some() => self.sidebar = b.unwrap(),
            "sidebar_width" if value.is_number() => self.sidebar_width = (value.as_f64().unwrap() as f32).clamp(SIDEBAR_MIN, SIDEBAR_MAX),
            "panel" if b.is_some() => self.panel = b.unwrap(),
            "panel_width" if value.is_number() => self.panel_width = (value.as_f64().unwrap() as f32).clamp(PANEL_MIN, PANEL_MAX),
            "speak" if b.is_some() => self.speak = b.unwrap(),
            "mic_paused" if b.is_some() => self.mic_paused = b.unwrap(),
            "show_cursor" if b.is_some() => self.show_cursor = b.unwrap(),
            "auto_update" if b.is_some() => self.auto_update = b.unwrap(),
            "restore_tabs" if b.is_some() => self.restore_tabs = b.unwrap(),
            "language" if value.as_str().is_some_and(|l| crate::i18n::SETTINGS.contains(&l)) => self.language = s().unwrap(),
            "bw_path" if value.is_string() => self.bw_path = s().unwrap_or_default().trim().to_owned(),
            "lock_timeout_mins" if value.is_u64() => {
                let mins = value.as_u64().unwrap();
                if matches!(mins, 0 | 5 | 15 | 30 | 60) {
                    self.lock_timeout_mins = mins as u32;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(json: &str) -> Config {
        let mut c: Config = serde_json::from_str(json).unwrap();
        c.normalize();
        c
    }

    #[test]
    fn old_config_files_move_their_key_and_get_defaults() {
        let c = parse(r#"{"key":"sk-or-x","model":"","instructions":"n"}"#);
        assert_eq!(c.setting("openrouter", "key"), "sk-or-x");
        assert_eq!((c.agent_provider.as_str(), c.voice_provider.as_str(), c.layout.as_str()), ("openrouter", "openrouter", "top"));
        assert_eq!((c.model.as_str(), c.voice_model.as_str()), ("deepseek/deepseek-v4.1-flash", "moondream/parakeet-ultra"));
        // Saved again, the key lives only under providers.
        let saved = serde_json::to_value(&c).unwrap();
        assert_eq!(saved["providers"]["openrouter"]["key"], "sk-or-x");
        assert!(saved.get("key").is_none());
    }

    #[test]
    fn a_config_from_before_personas_reads_as_personal_on_the_default_store() {
        let c = parse(r#"{"model":"x/y","layout":"side"}"#);
        assert_eq!(c.personas, [Persona::personal()]);
        assert_eq!(c.first_persona().id, crate::persona::DEFAULT_ID);
        let mut two = c.clone();
        two.personas.push(crate::persona::next(&two.personas, "Work".into()));
        let saved = serde_json::to_string(&two).unwrap();
        let back = parse(&saved);
        assert_eq!(back.personas, two.personas, "both personas survive a relaunch");
        assert_eq!(back.persona(&two.personas[1].id).map(|p| p.name.as_str()), Some("Work"));
    }

    #[test]
    fn the_new_key_wins_over_a_leftover_old_one() {
        let c = parse(r#"{"key":"old","providers":{"openrouter":{"key":"new"}}}"#);
        assert_eq!(c.setting("openrouter", "key"), "new");
    }

    #[test]
    fn pages_never_see_a_provider_secret_and_cannot_set_nonsense() {
        let mut c = parse(r#"{"key":"sk-or-secret"}"#);
        let public = c.public();
        assert!(!public.to_string().contains("secret"));
        assert_eq!(public["providers"]["openrouter"]["key"], true);
        c.set("layout", &json!("diagonal"));
        c.set("provider_setting", &json!({"provider": "openrouter", "name": "key", "value": "  "}));
        c.set("mic_mode", &json!("push"));
        c.set("sidebar_width", &json!("wide"));
        assert_eq!(c.sidebar_width, SIDEBAR_WIDTH);
        c.set("sidebar_width", &json!(9000));
        assert_eq!(c.sidebar_width, SIDEBAR_MAX);
        assert_eq!(parse(r#"{"sidebar_width":3}"#).sidebar_width, SIDEBAR_MIN, "a hand-edited width is clamped on load");
        c.set("panel_width", &json!("wide"));
        assert_eq!(c.panel_width, PANEL_WIDTH);
        c.set("panel_width", &json!(9000));
        assert_eq!(c.panel_width, PANEL_MAX);
        assert_eq!(parse(r#"{"panel_width":3}"#).panel_width, PANEL_MIN, "a hand-edited panel width is clamped on load");
        assert_eq!((c.layout.as_str(), c.setting("openrouter", "key"), c.mic_mode.as_str()), ("top", "sk-or-secret", "push"));
        c.set("provider_setting", &json!({"provider": "openrouter", "name": "key", "value": " sk-or-new "}));
        assert_eq!(c.setting("openrouter", "key"), "sk-or-new");
    }

    #[test]
    fn the_interface_language_is_automatic_until_chosen_and_only_takes_the_ones_hail_has() {
        let mut c = parse("{}");
        assert_eq!(c.language, "auto", "an old config file follows macOS");
        c.set("language", &json!("pt"));
        assert_eq!(c.language, "pt");
        c.set("language", &json!("klingon"));
        c.set("language", &json!(3));
        assert_eq!(c.language, "pt");
        assert_eq!(serde_json::to_value(&c).unwrap()["language"], "pt", "it is saved in config.json");
        c.set("language", &json!("auto"));
        assert_eq!(c.language, "auto");
    }

    #[test]
    fn restore_tabs_defaults_to_on_and_accepts_only_booleans() {
        let mut c = parse("{}");
        assert!(c.restore_tabs, "an old config file remembers open tabs by default");
        c.set("restore_tabs", &json!(false));
        assert!(!c.restore_tabs);
        c.set("restore_tabs", &json!("yes"));
        assert!(!c.restore_tabs);
        assert_eq!(serde_json::to_value(&c).unwrap()["restore_tabs"], false);
        c.set("restore_tabs", &json!(true));
        assert!(c.restore_tabs);
    }

    #[test]
    fn unknown_providers_and_settings_are_ignored() {
        let mut c = Config::default();
        c.set("agent_provider", &json!("nope"));
        c.set("voice_provider", &json!(7));
        c.set("provider_setting", &json!({"provider": "nope", "name": "key", "value": "x"}));
        c.set("provider_setting", &json!({"provider": "openrouter", "name": "nope", "value": "x"}));
        assert_eq!((c.agent_provider.as_str(), c.voice_provider.as_str()), ("openrouter", "openrouter"));
        assert!(c.providers.is_empty());
        let c = parse(r#"{"agent_provider":"gone","model":"x/y","voice_provider":"gone","voice_model":"z"}"#);
        assert_eq!((c.agent_provider.as_str(), c.model.as_str(), c.voice_model.as_str()), ("openrouter", "deepseek/deepseek-v4.1-flash", "moondream/parakeet-ultra"));
    }

    #[test]
    fn antigravity_voice_provider_migrates_transparently_to_local() {
        let omitted = parse(r#"{"voice_provider":"antigravity"}"#);
        assert_eq!(omitted.voice_provider, "local");
        assert_eq!(omitted.voice_model, providers::local_speech::DEFAULT_MODEL);

        let c = parse(r#"{"voice_provider":"antigravity","voice_model":""}"#);
        assert_eq!(c.voice_provider, "local");
        assert_eq!(c.voice_model, providers::local_speech::DEFAULT_MODEL);

        let preserved = parse(r#"{"voice_provider":"antigravity","voice_model":"handy-computer/whisper-medium-gguf"}"#);
        assert_eq!(preserved.voice_provider, "local");
        assert_eq!(preserved.voice_model, "handy-computer/whisper-medium-gguf");

        let custom = parse(r#"{"voice_provider":"antigravity","voice_model":"/tmp/custom.gguf"}"#);
        assert_eq!(custom.voice_provider, "local");
        assert_eq!(custom.voice_model, "/tmp/custom.gguf");

        // Antigravity cannot be selected as voice_provider and Local cannot be selected as agent_provider.
        let mut live = Config::default();
        live.set("voice_provider", &json!("antigravity"));
        assert_eq!(live.voice_provider, "openrouter");
        live.set("agent_provider", &json!("local"));
        assert_eq!(live.agent_provider, "openrouter");
    }

    #[test]
    fn voice_cleanup_toggles_have_sensible_defaults_and_accept_only_booleans() {
        let mut c = parse("{}");
        assert!(c.voice_silence_filter);
        assert!(c.voice_remove_fillers);
        assert!(!c.voice_ai_cleanup);

        c.set("voice_silence_filter", &json!(false));
        c.set("voice_remove_fillers", &json!(false));
        c.set("voice_ai_cleanup", &json!(true));
        c.set("voice_silence_filter", &json!("yes"));
        c.set("voice_remove_fillers", &json!(1));
        c.set("voice_ai_cleanup", &json!("no"));
        assert!(!c.voice_silence_filter);
        assert!(!c.voice_remove_fillers);
        assert!(c.voice_ai_cleanup);

        let saved = serde_json::to_value(&c).unwrap();
        assert_eq!(saved["voice_silence_filter"], false);
        assert_eq!(saved["voice_remove_fillers"], false);
        assert_eq!(saved["voice_ai_cleanup"], true);
    }
}
