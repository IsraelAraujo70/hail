//! The two OpenRouter calls: speech to text, and the model choosing browser actions.

use std::time::Duration;

use serde_json::{Value, json};

const BASE: &str = "https://openrouter.ai/api/v1";
pub const STT_MODEL: &str = "moondream/parakeet-ultra";
pub const DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash";

pub struct Client {
    agent: ureq::Agent,
    key: String,
}

impl Client {
    pub fn new(key: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .http_status_as_error(false)
            .build()
            .into();
        Self { agent, key }
    }

    fn check(mut resp: ureq::http::Response<ureq::Body>) -> Result<Value, String> {
        let status = resp.status();
        let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or(body);
            return Err(format!("OpenRouter {}: {message}", status.as_u16()));
        }
        serde_json::from_str(&body).map_err(|e| e.to_string())
    }

    pub fn transcribe(&self, wav: &[u8]) -> Result<String, String> {
        let boundary = "----voicebrowser7f3a9c";
        let mut body = Vec::with_capacity(wav.len() + 512);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{STT_MODEL}\r\n").as_bytes(),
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
            .agent
            .post(format!("{BASE}/audio/transcriptions"))
            .header("Authorization", format!("Bearer {}", self.key))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .send(&body[..])
            .map_err(|e| e.to_string())?;
        let v = Self::check(resp)?;
        Ok(v["text"].as_str().unwrap_or_default().trim().to_owned())
    }

    /// One model turn. Returns the assistant message (with `tool_calls`).
    pub fn chat(&self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String> {
        let body = json!({
            "model": model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "required",
            "parallel_tool_calls": true,
            "max_tokens": 600,
            "temperature": 0.2,
            "reasoning": { "enabled": false },
            // Of the providers serving the model, take the one generating fastest right now.
            "provider": { "sort": "throughput" },
        });
        let resp = self
            .agent
            .post(format!("{BASE}/chat/completions"))
            .header("Authorization", format!("Bearer {}", self.key))
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let v = Self::check(resp)?;
        v["choices"][0]["message"].clone().as_object().map(|_| v["choices"][0]["message"].clone()).ok_or_else(|| format!("unexpected response: {v}"))
    }
}
