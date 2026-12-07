//! The AI backends behind the assistant. The model that drives the browser (chat with tool calls)
//! and the speech-to-text engine are picked independently in Settings, each from this registry.
//!
//! Adding a provider: write `src/providers/<name>.rs` with a `pub const PROVIDER: Provider`, add it
//! to `REGISTRY` below. Nothing else changes: the agent loop only sees the two traits, and the
//! Settings pages are drawn from the registry's data.
//!
//! Next up, Google Cloud (Vertex AI): its chat endpoint speaks the OpenAI shape
//! (`https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}/endpoints/openapi`
//! plus `/chat/completions`, with an OAuth bearer token), so its chat side is
//! `openrouter::OpenAiCompat::new(base, token, "Google")` with its own settings (project, location,
//! credentials); its speech side implements `SpeechProvider` against Cloud Speech-to-Text.

pub mod antigravity;
pub mod claude_code;
pub mod google;
pub mod local_speech;
pub mod openrouter;

use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::config::Config;
use crate::i18n::{tr, tr_with};

/// One model turn, in the OpenAI chat-completions shape the agent uses: `messages` and `tools` in,
/// the assistant message (with `tool_calls`) out. Providers translate to their own wire format.
pub trait ChatProvider: Send {
    fn chat(&self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String>;

    /// Like [`ChatProvider::chat`], but polls `cancel` so Stop / Esc interrupts in-flight turns.
    fn chat_cancellable(&self, model: &str, messages: &[Value], tools: &Value, cancel: &AtomicBool) -> Result<Value, String> {
        let _ = cancel;
        self.chat(model, messages, tools)
    }

    /// Plain text completion with no tool calling (used e.g. for optional transcript cleanup).
    fn complete_text(&self, model: &str, system: &str, user: &str) -> Result<String, String> {
        let messages = [
            serde_json::json!({"role": "system", "content": system}),
            serde_json::json!({"role": "user", "content": user}),
        ];
        let msg = self.chat(model, &messages, &serde_json::json!([]))?;
        Ok(msg["content"].as_str().unwrap_or_default().trim().to_owned())
    }
}

/// Speech to text for one utterance: 16 kHz mono WAV in, the words out.
pub trait SpeechProvider: Send {
    fn transcribe(&self, wav: &[u8]) -> Result<String, String>;
}

pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    pub note: &'static str,
}

/// One value a provider needs from the user, kept in `config.providers.<id>.<name>`.
pub struct Setting {
    pub name: &'static str,
    pub label: &'static str,
    pub placeholder: &'static str,
    /// Shown under the label while the value is missing.
    pub help: &'static str,
    /// Environment variable that overrides the saved value.
    pub env: Option<&'static str>,
}

pub struct Chat {
    pub default_model: &'static str,
    /// The models Settings lists; any other ID can still be typed in.
    pub models: &'static [Model],
    pub build: fn(&Config) -> Result<Box<dyn ChatProvider>, String>,
}

pub struct Speech {
    pub default_model: &'static str,
    pub models: &'static [Model],
    pub build: fn(&Config) -> Result<Box<dyn SpeechProvider>, String>,
}

pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    pub settings: &'static [Setting],
    pub chat: Option<Chat>,
    pub speech: Option<Speech>,
}

pub const DEFAULT_PROVIDER: &str = openrouter::PROVIDER.id;

pub static REGISTRY: &[Provider] = &[local_speech::PROVIDER, openrouter::PROVIDER, google::PROVIDER, antigravity::PROVIDER, claude_code::PROVIDER];

pub fn get(id: &str) -> Option<&'static Provider> {
    REGISTRY.iter().find(|p| p.id == id)
}

pub fn default_chat_model(id: &str) -> &'static str {
    get(id).and_then(|p| p.chat.as_ref()).map_or("", |c| c.default_model)
}

pub fn default_speech_model(id: &str) -> &'static str {
    get(id).and_then(|p| p.speech.as_ref()).map_or("", |s| s.default_model)
}

/// The chat provider the config selects, or what the user still has to set up.
pub fn chat_provider(config: &Config) -> Result<Box<dyn ChatProvider>, String> {
    let chat = get(&config.agent_provider).and_then(|p| p.chat.as_ref());
    (chat.ok_or_else(|| tr_with("provider.unknown_chat", &[("id", &config.agent_provider)]))?.build)(config)
}

/// The speech-to-text provider the config selects, or what the user still has to set up.
pub fn speech_provider(config: &Config) -> Result<Box<dyn SpeechProvider>, String> {
    let speech = get(&config.voice_provider).and_then(|p| p.speech.as_ref());
    (speech.ok_or_else(|| tr_with("provider.unknown_speech", &[("id", &config.voice_provider)]))?.build)(config)
}

fn models_json(models: &[Model]) -> Value {
    models.iter().map(|m| serde_json::json!({"id": m.id, "name": m.name, "note": tr(m.note)})).collect()
}

/// The registry as the Settings page draws it: no credentials, just what each provider offers.
pub fn registry_json() -> Value {
    REGISTRY
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "name": p.name,
                "settings": p.settings.iter().map(|s| serde_json::json!({"name": s.name, "label": tr(s.label), "placeholder": s.placeholder, "help": tr(s.help)})).collect::<Vec<_>>(),
                "chat": p.chat.as_ref().map(|c| serde_json::json!({"defaultModel": c.default_model, "models": models_json(c.models)})),
                "speech": p.speech.as_ref().map(|s| serde_json::json!({"defaultModel": s.default_model, "models": models_json(s.models)})),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the registry shows people is `tkey`'d catalog keys: a plain English string (or a typo)
    /// there would come out of `tr` unchanged, in both languages.
    #[test]
    fn everything_the_registry_shows_is_a_catalog_key_in_both_languages() {
        let shown = |p: &Provider| {
            let models = p.chat.iter().flat_map(|c| c.models).chain(p.speech.iter().flat_map(|s| s.models)).map(|m| m.note);
            let settings = p.settings.iter().flat_map(|s| [s.label, s.help]);
            models.chain(settings).collect::<Vec<_>>()
        };
        for lang in ["en", "pt"] {
            crate::i18n::apply(lang);
            for p in REGISTRY {
                for key in shown(p) {
                    assert_ne!(tr(key), key, "{} shows {key:?}, which isn't in the {lang} catalog", p.id);
                }
            }
        }
        crate::i18n::apply("en");
    }
}
