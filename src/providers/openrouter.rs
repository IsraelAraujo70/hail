//! OpenRouter: speech to text and the model choosing browser actions.
//!
//! `OpenAiCompat` is a plain OpenAI-style client (base URL + bearer token), so any endpoint that
//! speaks `/chat/completions` can reuse it; OpenRouter just adds its routing options on top.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use serde_json::{Value, json};

use super::{Chat, ChatProvider, Model, Provider, Setting, Speech, SpeechProvider};
use crate::config::Config;
use crate::i18n::{tkey, tr};

const BASE: &str = "https://openrouter.ai/api/v1";
const STT_MODEL: &str = "moondream/parakeet-ultra";
const DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash";

pub const PROVIDER: Provider = Provider {
    id: "openrouter",
    name: "OpenRouter",
    settings: &[Setting {
        name: "key",
        label: tkey("providers.openrouter.key_label"),
        placeholder: "sk-or-…",
        help: tkey("providers.openrouter.key_help"),
        env: Some("OPENROUTER_API_KEY"),
    }],
    chat: Some(Chat {
        default_model: DEFAULT_MODEL,
        // Checked to support tool calling on OpenRouter.
        models: &[
            Model { id: DEFAULT_MODEL, name: "DeepSeek V4.1 Flash", note: tkey("providers.note.fastest_default") },
            Model { id: "anthropic/claude-haiku-5.5", name: "Claude Haiku 5.5", note: tkey("providers.note.fast_careful") },
            Model { id: "openai/gpt-5.6-luna-pro", name: "GPT-5.6 Luna Pro", note: tkey("providers.note.fast_forms") },
            Model { id: "google/gemini-4-hydrogen", name: "Gemini 4 Hydrogen", note: tkey("providers.note.balanced") },
            Model { id: "anthropic/claude-sonnet-5.5", name: "Claude Sonnet 5.5", note: tkey("providers.note.smartest") },
        ],
        build: |config| Ok(Box::new(OpenRouterChat(client(config)?))),
    }),
    speech: Some(Speech {
        default_model: STT_MODEL,
        models: &[Model { id: STT_MODEL, name: "Parakeet Ultra", note: tkey("providers.note.fast_default") }],
        build: |config| Ok(Box::new(OpenRouterSpeech { http: client(config)?, model: config.voice_model.clone() })),
    }),
};

fn client(config: &Config) -> Result<OpenAiCompat, String> {
    match config.setting(PROVIDER.id, "key") {
        "" => Err(tr("provider.add_key").into()),
        key => Ok(OpenAiCompat::new(BASE, key, PROVIDER.name)),
    }
}

#[derive(Clone)]
pub struct OpenAiCompat {
    agent: ureq::Agent,
    base_url: String,
    token: String,
    /// Names the service in error messages.
    label: String,
}

impl OpenAiCompat {
    pub fn new(base_url: &str, token: &str, label: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .http_status_as_error(false)
            .build()
            .into();
        Self { agent, base_url: base_url.trim_end_matches('/').to_owned(), token: token.to_owned(), label: label.to_owned() }
    }

    fn check(&self, mut resp: ureq::http::Response<ureq::Body>) -> Result<Value, String> {
        let status = resp.status();
        let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or(body);
            return Err(format!("{} {}: {message}", self.label, status.as_u16()));
        }
        serde_json::from_str(&body).map_err(|e| e.to_string())
    }

    /// One `/chat/completions` turn; `extra` holds the service's own request options.
    pub fn chat_completion(&self, model: &str, messages: &[Value], tools: &Value, extra: Value) -> Result<Value, String> {
        let mut body = json!({
            "model": model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "required",
            "parallel_tool_calls": true,
            "max_tokens": 600,
            "temperature": 0.2,
        });
        body.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        let resp = self
            .agent
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {}", self.token))
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let v = self.check(resp)?;
        match &v["choices"][0]["message"] {
            m if m.is_object() => Ok(m.clone()),
            _ => Err(format!("unexpected response: {v}")),
        }
    }

    /// Plain text `/chat/completions` turn without tool calling.
    pub fn text_completion(&self, model: &str, system: &str, user: &str, extra: Value) -> Result<String, String> {
        let mut body = json!({
            "model": model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
            "max_tokens": 300,
            "temperature": 0.1,
        });
        body.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        let resp = self
            .agent
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {}", self.token))
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let v = self.check(resp)?;
        match v["choices"][0]["message"]["content"].as_str() {
            Some(text) => Ok(text.trim().to_owned()),
            None => Err(format!("unexpected response: {v}")),
        }
    }
}

struct OpenRouterChat(OpenAiCompat);

impl ChatProvider for OpenRouterChat {
    fn chat(&self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String> {
        let extra = json!({
            "reasoning": { "enabled": false },
            // Of the providers serving the model, take the one generating fastest right now.
            "provider": { "sort": "throughput" },
        });
        self.0.chat_completion(model, messages, tools, extra)
    }

    fn chat_cancellable(&self, model: &str, messages: &[Value], tools: &Value, cancel: &AtomicBool) -> Result<Value, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let client = self.0.clone();
        let model = model.to_owned();
        let messages = messages.to_vec();
        let tools = tools.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let extra = json!({
                "reasoning": { "enabled": false },
                "provider": { "sort": "throughput" },
            });
            let _ = tx.send(client.chat_completion(&model, &messages, &tools, extra));
        });
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            match rx.recv_timeout(Duration::from_millis(35)) {
                Ok(res) => return res,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err("request aborted".into()),
            }
        }
    }

    fn complete_text(&self, model: &str, system: &str, user: &str) -> Result<String, String> {
        let extra = json!({
            "reasoning": { "enabled": false },
            "provider": { "sort": "throughput" },
        });
        self.0.text_completion(model, system, user, extra)
    }
}

struct OpenRouterSpeech {
    http: OpenAiCompat,
    model: String,
}

impl SpeechProvider for OpenRouterSpeech {
    fn transcribe(&self, wav: &[u8]) -> Result<String, String> {
        let boundary = "----voicebrowser7f3a9c";
        let mut body = Vec::with_capacity(wav.len() + 512);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n", self.model).as_bytes(),
        );
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(wav);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let resp = self
            .http
            .agent
            .post(format!("{}/audio/transcriptions", self.http.base_url))
            .header("Authorization", format!("Bearer {}", self.http.token))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .send(&body[..])
            .map_err(|e| e.to_string())?;
        let v = self.http.check(resp)?;
        Ok(v["text"].as_str().unwrap_or_default().trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn text_completion_omits_tools_and_returns_trimmed_content() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]);
            let len = headers
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < header_end + len {
                let n = stream.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            let body: Value = serde_json::from_slice(&buf[header_end..header_end + len]).unwrap();
            assert!(body.get("tools").is_none(), "text completion must not send tools");
            assert!(body.get("tool_choice").is_none(), "text completion must not force tool_choice");
            assert_eq!(body["messages"][0]["role"], "system");
            assert_eq!(body["messages"][1]["content"], "abre mayo");
            let reply = json!({"choices": [{"message": {"role": "assistant", "content": "  Abre o Gmail.  "}}]}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let chat = OpenRouterChat(OpenAiCompat::new(&format!("http://{addr}"), "test-key", "OpenRouter"));
        let out = chat.complete_text("deepseek/deepseek-v4.1-flash", "Clean up", "abre mayo").unwrap();
        assert_eq!(out, "Abre o Gmail.");
        server.join().unwrap();
    }
}
