//! Google AI (Gemini Developer API): chat with tool calling and speech to text.
//!
//! Chat talks directly to Gemini's native `generateContent` endpoint so forced tool calls
//! (`toolConfig.functionCallingConfig.mode = "ANY"`), parallel calls, `thinkingLevel` and
//! multi-turn `thoughtSignature` round-tripping work reliably across Gemini 3.5, 3.8 and 4.
//!
//! Speech supports both the real-time Live API (`BidiGenerateContent` WebSocket, used by
//! `gemini-4-live` and `gemini-3.5-transcribe-live`) and the REST `generateContent` endpoint
//! (`gemini-3.5-transcribe` or any multimodal Gemini model).

use std::collections::HashMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, client_tls_with_config};

use super::{Chat, ChatProvider, Model, Provider, Setting, Speech, SpeechProvider};
use crate::config::Config;
use crate::i18n::{tkey, tr};

const REST_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const LIVE_WS_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

const DEFAULT_CHAT_MODEL: &str = "gemini-3.5-flash-lite";
const DEFAULT_SPEECH_MODEL: &str = "gemini-4-live";

/// 0.5 s of 16 kHz, 16-bit mono PCM per Live API WebSocket frame.
const LIVE_PCM_CHUNK_BYTES: usize = 16_000;

/// Raw Gemini `content.parts` stashed on the OpenAI-shaped assistant message we hand back to the
/// agent loop, so the next turn replays `thoughtSignature` and `functionCall` parts verbatim.
const RAW_PARTS_KEY: &str = "_gemini_parts";

pub const PROVIDER: Provider = Provider {
    id: "google",
    name: "Google",
    settings: &[Setting {
        name: "key",
        label: tkey("providers.google.key_label"),
        placeholder: "AIza…",
        help: tkey("providers.google.key_help"),
        env: Some("GEMINI_API_KEY"),
    }],
    chat: Some(Chat {
        default_model: DEFAULT_CHAT_MODEL,
        models: &[
            Model { id: DEFAULT_CHAT_MODEL, name: "Gemini 3.5 Flash-Lite", note: tkey("providers.note.google_highest_tps") },
            Model { id: "gemini-4-hydrogen", name: "Gemini 4 Hydrogen", note: tkey("providers.note.google_hydrogen") },
            Model { id: "gemini-3.8-flash", name: "Gemini 3.8 Flash", note: tkey("providers.note.google_flash") },
            Model { id: "gemini-4-neon", name: "Gemini 4 Neon", note: tkey("providers.note.smartest") },
        ],
        build: |config| Ok(Box::new(GoogleChat::new(api_key(config)?))),
    }),
    speech: Some(Speech {
        default_model: DEFAULT_SPEECH_MODEL,
        models: &[
            Model { id: DEFAULT_SPEECH_MODEL, name: "Gemini 4 Live", note: tkey("providers.note.google_live_default") },
            Model { id: "gemini-3.5-transcribe-live", name: "Gemini 3.5 Transcribe Live", note: tkey("providers.note.google_transcribe_live") },
            Model { id: "gemini-3.5-transcribe", name: "Gemini 3.5 Transcribe", note: tkey("providers.note.google_transcribe_rest") },
        ],
        build: |config| Ok(Box::new(GoogleSpeech::new(api_key(config)?, config.voice_model.clone()))),
    }),
};

fn api_key(config: &Config) -> Result<String, String> {
    match config.setting(PROVIDER.id, "key") {
        "" => Err(tr("providers.google.add_key").into()),
        key => Ok(key.to_owned()),
    }
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(45)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn check_response(mut resp: ureq::http::Response<ureq::Body>) -> Result<Value, String> {
    let status = resp.status();
    let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    if !status.is_success() {
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or(body);
        return Err(format!("Google {}: {message}", status.as_u16()));
    }
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

/// Strips a leading `models/` prefix so callers can type either `gemini-4-hydrogen` or
/// `models/gemini-4-hydrogen`.
fn bare_model(model: &str) -> &str {
    model.trim().strip_prefix("models/").unwrap_or(model.trim())
}

/// Fastest supported `thinkingLevel` for low-latency browser control.
/// Flash-Lite / Gemini 3 Flash accept `MINIMAL`; Gemini 4 and 3.8 Flash start at `LOW`.
fn thinking_level_for(model: &str) -> Option<&'static str> {
    let m = bare_model(model).to_ascii_lowercase();
    if m.contains("transcribe") || m.contains("live") {
        return None;
    }
    if m.contains("flash-lite") || m.starts_with("gemini-3-flash") {
        return Some("MINIMAL");
    }
    if m.starts_with("gemini-4") || m.starts_with("gemini-3.") {
        return Some("LOW");
    }
    None
}

// ── Chat (native generateContent) ────────────────────────────────────────────

#[derive(Clone)]
struct GoogleChat {
    agent: ureq::Agent,
    base_url: String,
    api_key: String,
}

impl GoogleChat {
    fn new(api_key: String) -> Self {
        Self::with_base(REST_BASE, api_key)
    }

    fn with_base(base_url: &str, api_key: String) -> Self {
        Self { agent: http_agent(), base_url: base_url.trim_end_matches('/').to_owned(), api_key }
    }
}

impl ChatProvider for GoogleChat {
    fn chat(&self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String> {
        let model_id = bare_model(model);
        let body = build_chat_request(model_id, messages, tools);
        let resp = self
            .agent
            .post(format!("{}/models/{model_id}:generateContent", self.base_url))
            .header("x-goog-api-key", &self.api_key)
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let v = check_response(resp)?;
        parse_chat_response(&v)
    }

    fn chat_cancellable(&self, model: &str, messages: &[Value], tools: &Value, cancel: &AtomicBool) -> Result<Value, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let client = self.clone();
        let model = model.to_owned();
        let messages = messages.to_vec();
        let tools = tools.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(client.chat(&model, &messages, &tools));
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
}

/// Converts OpenAI-style `messages` + `tools` into a native Gemini `generateContent` body.
fn build_chat_request(model: &str, messages: &[Value], tools: &Value) -> Value {
    let mut system_chunks: Vec<String> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    // Maps each OpenAI tool_call_id to (function_name, optional_original_gemini_id) so tool
    // result messages carry the exact function name (and id, if Gemini emitted one).
    let mut call_meta: HashMap<String, (String, Option<String>)> = HashMap::new();

    for msg in messages {
        match msg["role"].as_str().unwrap_or("") {
            "system" => {
                if let Some(s) = msg["content"].as_str().filter(|s| !s.is_empty()) {
                    system_chunks.push(s.to_owned());
                }
            }
            "user" => {
                let text = msg["content"].as_str().unwrap_or("");
                push_content(&mut contents, "user", vec![json!({"text": text})]);
            }
            "assistant" => {
                // Record tool call metadata so following `tool` messages can resolve their names.
                let raw_parts = msg.get(RAW_PARTS_KEY).and_then(Value::as_array);
                let mut raw_fc_ids: Vec<Option<String>> = raw_parts
                    .into_iter()
                    .flatten()
                    .filter(|p| p.get("functionCall").is_some())
                    .map(|p| p["functionCall"]["id"].as_str().map(str::to_owned))
                    .collect();
                if let Some(calls) = msg["tool_calls"].as_array() {
                    for (idx, call) in calls.iter().enumerate() {
                        let id = call["id"].as_str().unwrap_or("").to_owned();
                        let name = call["function"]["name"].as_str().unwrap_or("").to_owned();
                        let gemini_id = raw_fc_ids.get_mut(idx).and_then(Option::take);
                        if !id.is_empty() && !name.is_empty() {
                            call_meta.insert(id, (name, gemini_id));
                        }
                    }
                }
                if let Some(parts) = raw_parts {
                    push_content(&mut contents, "model", parts.clone());
                } else {
                    let mut parts = Vec::new();
                    if let Some(t) = msg["content"].as_str().filter(|t| !t.is_empty()) {
                        parts.push(json!({"text": t}));
                    }
                    if let Some(calls) = msg["tool_calls"].as_array() {
                        for call in calls {
                            let name = call["function"]["name"].as_str().unwrap_or("");
                            let args: Value = call["function"]["arguments"]
                                .as_str()
                                .and_then(|s| serde_json::from_str(s).ok())
                                .unwrap_or_else(|| json!({}));
                            parts.push(json!({"functionCall": {"name": name, "args": args}}));
                        }
                    }
                    if !parts.is_empty() {
                        push_content(&mut contents, "model", parts);
                    }
                }
            }
            "tool" => {
                let id = msg["tool_call_id"].as_str().unwrap_or("");
                let (name, gemini_id) = call_meta.get(id).cloned().unwrap_or_else(|| (String::new(), None));
                let result = msg["content"].as_str().unwrap_or("");
                let mut fr = json!({
                    "name": name,
                    "response": { "result": result },
                });
                if let Some(gid) = gemini_id {
                    fr["id"] = Value::String(gid);
                }
                push_content(&mut contents, "user", vec![json!({"functionResponse": fr})]);
            }
            _ => {}
        }
    }

    let mut generation_config = json!({
        "temperature": 0.2,
        // Thinking tokens count against maxOutputTokens on Gemini 3/4, so leave headroom above the
        // short tool-call JSON.
        "maxOutputTokens": 2048,
    });
    if let Some(level) = thinking_level_for(model) {
        generation_config["thinkingConfig"] = json!({"thinkingLevel": level});
    }

    let mut body = json!({
        "contents": contents,
        "generationConfig": generation_config,
    });
    if !system_chunks.is_empty() {
        body["systemInstruction"] = json!({"parts": [{"text": system_chunks.join("\n\n")}]});
    }
    let decls = convert_tools(tools);
    if !decls.is_empty() {
        body["tools"] = json!([{"functionDeclarations": decls}]);
        body["toolConfig"] = json!({"functionCallingConfig": {"mode": "ANY"}});
    }
    body
}

/// Appends `parts` to `contents`, merging consecutive turns with the same Gemini role so the
/// conversation strictly alternates `user` and `model`.
fn push_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if let Some(last) = contents.last_mut()
        && last["role"].as_str() == Some(role)
        && let Some(arr) = last["parts"].as_array_mut()
    {
        arr.extend(parts);
        return;
    }
    contents.push(json!({"role": role, "parts": parts}));
}

fn convert_tools(tools: &Value) -> Vec<Value> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let f = t.get("function")?;
            let mut decl = Map::new();
            decl.insert("name".into(), f["name"].clone());
            if let Some(desc) = f.get("description") {
                decl.insert("description".into(), desc.clone());
            }
            // Gemini rejects OBJECT schemas whose `properties` map is empty, so omit `parameters`
            // for zero-argument tools like `ignore`.
            if let Some(params) = f.get("parameters")
                && let Some(schema) = convert_schema(params)
            {
                decl.insert("parameters".into(), schema);
            }
            Some(Value::Object(decl))
        })
        .collect()
}

fn convert_schema(schema: &Value) -> Option<Value> {
    let obj = schema.as_object()?;
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if ty.eq_ignore_ascii_case("object") {
        let props = obj.get("properties").and_then(Value::as_object);
        if props.is_none_or(Map::is_empty) {
            return None;
        }
    }
    let mut out = Map::new();
    for (k, v) in obj {
        match k.as_str() {
            "type" => {
                if let Some(s) = v.as_str() {
                    out.insert("type".into(), Value::String(s.to_ascii_uppercase()));
                }
            }
            "properties" => {
                if let Some(map) = v.as_object() {
                    let converted: Map<String, Value> = map.iter().filter_map(|(pk, pv)| Some((pk.clone(), convert_schema(pv)?))).collect();
                    out.insert("properties".into(), Value::Object(converted));
                }
            }
            "items" => {
                if let Some(item) = convert_schema(v) {
                    out.insert("items".into(), item);
                }
            }
            "required" => {
                if v.as_array().is_some_and(|a| !a.is_empty()) {
                    out.insert("required".into(), v.clone());
                }
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Some(Value::Object(out))
}

/// Converts a Gemini `generateContent` response into the OpenAI assistant message shape `agent.rs`
/// reads, stashing the raw Gemini parts for faithful multi-turn replay.
fn parse_chat_response(v: &Value) -> Result<Value, String> {
    let Some(candidate) = v["candidates"].as_array().and_then(|c| c.first()) else {
        if let Some(reason) = v["promptFeedback"]["blockReason"].as_str() {
            return Err(format!("Google: prompt blocked ({reason})"));
        }
        return Err(format!("unexpected response: {v}"));
    };
    let parts = match candidate["content"]["parts"].as_array() {
        Some(p) => p,
        None => {
            if let Some(reason) = candidate["finishReason"].as_str() {
                return Err(format!("Google: empty response ({reason})"));
            }
            return Err(format!("unexpected response: {v}"));
        }
    };

    let mut text_parts: Vec<&str> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    for part in parts {
        if part["thought"].as_bool() == Some(true) {
            continue;
        }
        if let Some(t) = part["text"].as_str() {
            text_parts.push(t);
        }
        if let Some(fc) = part.get("functionCall") {
            let name = fc["name"].as_str().unwrap_or("");
            let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
            let id = fc["id"].as_str().map(str::to_owned).unwrap_or_else(|| format!("call_{}", tool_calls.len() + 1));
            tool_calls.push(json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": args.to_string(),
                }
            }));
        }
    }

    let mut msg = json!({"role": "assistant"});
    if !text_parts.is_empty() {
        msg["content"] = Value::String(text_parts.join(""));
    }
    if !tool_calls.is_empty() {
        msg["tool_calls"] = Value::Array(tool_calls);
    }
    msg[RAW_PARTS_KEY] = Value::Array(parts.clone());
    Ok(msg)
}

// ── Speech (Gemini Live WebSocket + REST generateContent) ────────────────────

struct GoogleSpeech {
    agent: ureq::Agent,
    rest_base: String,
    ws_url: String,
    api_key: String,
    model: String,
}

impl GoogleSpeech {
    fn new(api_key: String, model: String) -> Self {
        Self::with_endpoints(REST_BASE, LIVE_WS_URL, api_key, model)
    }

    fn with_endpoints(rest_base: &str, ws_url: &str, api_key: String, model: String) -> Self {
        Self {
            agent: http_agent(),
            rest_base: rest_base.trim_end_matches('/').to_owned(),
            ws_url: ws_url.to_owned(),
            api_key,
            model,
        }
    }

    fn transcribe_live(&self, wav: &[u8]) -> Result<String, String> {
        let pcm = wav_pcm_bytes(wav)?;
        if pcm.is_empty() {
            return Ok(String::new());
        }

        let mut req = self.ws_url.as_str().into_client_request().map_err(|e| format!("Google Live URL: {e}"))?;
        let key_header = HeaderValue::from_str(&self.api_key).map_err(|_| "Gemini API key contains invalid characters.".to_owned())?;
        req.headers_mut().insert("x-goog-api-key", key_header);

        let tcp = connect_tcp(&self.ws_url)?;
        let (mut ws, _) = client_tls_with_config(req, tcp, None, None).map_err(|e| format!("Google Live connect: {e}"))?;

        let model_id = bare_model(&self.model);
        let transcribe_only = model_id.to_ascii_lowercase().contains("transcribe");
        let setup = live_setup_payload(model_id, transcribe_only);
        ws.send(Message::Text(setup.to_string().into())).map_err(|e| format!("Google Live setup: {e}"))?;

        // Wait for `setupComplete` before sending audio.
        loop {
            let Some(frame) = read_ws_json(&mut ws)? else {
                return Err("Google Live closed before setup completed.".into());
            };
            if frame.get("setupComplete").is_some() {
                break;
            }
            if let Some(err) = frame["error"]["message"].as_str() {
                return Err(format!("Google Live: {err}"));
            }
        }

        ws.send(Message::Text(json!({"realtimeInput": {"activityStart": {}}}).to_string().into()))
            .map_err(|e| format!("Google Live send: {e}"))?;
        for chunk in pcm.chunks(LIVE_PCM_CHUNK_BYTES) {
            let msg = json!({
                "realtimeInput": {
                    "audio": {
                        "mimeType": "audio/pcm;rate=16000",
                        "data": BASE64.encode(chunk),
                    }
                }
            });
            ws.send(Message::Text(msg.to_string().into())).map_err(|e| format!("Google Live send: {e}"))?;
        }
        ws.send(Message::Text(json!({"realtimeInput": {"activityEnd": {}}}).to_string().into()))
            .map_err(|e| format!("Google Live send: {e}"))?;

        let mut input_transcript = String::new();
        let mut model_text = String::new();
        while let Some(frame) = read_ws_json(&mut ws)? {
            if let Some(err) = frame["error"]["message"].as_str() {
                let _ = ws.close(None);
                return Err(format!("Google Live: {err}"));
            }
            if let Some(sc) = frame.get("serverContent") {
                if let Some(t) = sc["inputTranscription"]["text"].as_str() {
                    input_transcript.push_str(t);
                }
                if transcribe_only && let Some(parts) = sc["modelTurn"]["parts"].as_array() {
                    for part in parts {
                        if part["thought"].as_bool() != Some(true)
                            && let Some(t) = part["text"].as_str()
                        {
                            model_text.push_str(t);
                        }
                    }
                }
                if sc["turnComplete"].as_bool() == Some(true) {
                    break;
                }
            }
            if frame.get("goAway").is_some() {
                break;
            }
        }
        let _ = ws.close(None);

        let result = if !input_transcript.trim().is_empty() { input_transcript } else { model_text };
        Ok(result.trim().to_owned())
    }

    fn transcribe_rest(&self, wav: &[u8]) -> Result<String, String> {
        let model_id = bare_model(&self.model);
        let mut body = json!({
            "contents": [{
                "role": "user",
                "parts": [
                    {
                        "inlineData": {
                            "mimeType": "audio/wav",
                            "data": BASE64.encode(wav),
                        }
                    },
                    {
                        "text": "Transcribe the speech verbatim. Output only the spoken words, nothing else. If there is no speech, output nothing."
                    }
                ]
            }]
        });
        if let Some(level) = thinking_level_for(model_id) {
            body["generationConfig"] = json!({"thinkingConfig": {"thinkingLevel": level}});
        }
        let resp = self
            .agent
            .post(format!("{}/models/{model_id}:generateContent", self.rest_base))
            .header("x-goog-api-key", &self.api_key)
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let v = check_response(resp)?;
        let text: String = v["candidates"][0]["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["thought"].as_bool() != Some(true))
            .filter_map(|p| p["text"].as_str())
            .collect();
        Ok(text.trim().to_owned())
    }
}

impl SpeechProvider for GoogleSpeech {
    fn transcribe(&self, wav: &[u8]) -> Result<String, String> {
        if bare_model(&self.model).to_ascii_lowercase().contains("live") {
            self.transcribe_live(wav)
        } else {
            self.transcribe_rest(wav)
        }
    }
}

fn live_setup_payload(model_id: &str, transcribe_only: bool) -> Value {
    let mut setup = json!({
        "model": format!("models/{model_id}"),
        "generationConfig": {
            "responseModalities": [if transcribe_only { "TEXT" } else { "AUDIO" }],
        },
        "realtimeInputConfig": {
            "automaticActivityDetection": {
                "disabled": true,
            }
        },
        "inputAudioTranscription": {},
    });
    if !transcribe_only {
        setup["systemInstruction"] = json!({
            "parts": [{"text": "Acknowledge silently in one word."}]
        });
    }
    json!({"setup": setup})
}

/// Extracts the raw PCM slice from a 16-bit WAV container's `data` chunk.
fn wav_pcm_bytes(wav: &[u8]) -> Result<&[u8], String> {
    let pos = wav.windows(4).position(|w| w == b"data").ok_or("invalid WAV: no data chunk")?;
    if wav.len() < pos + 8 {
        return Err("invalid WAV: truncated data chunk".into());
    }
    let len = u32::from_le_bytes([wav[pos + 4], wav[pos + 5], wav[pos + 6], wav[pos + 7]]) as usize;
    let start = pos + 8;
    let end = start.saturating_add(len).min(wav.len());
    Ok(&wav[start..end])
}

fn connect_tcp(ws_url: &str) -> Result<TcpStream, String> {
    let parsed = url::Url::parse(ws_url).map_err(|e| format!("Google Live URL: {e}"))?;
    let host = parsed.host_str().ok_or("Google Live URL has no host")?;
    let port = parsed.port_or_known_default().ok_or("Google Live URL has no port")?;
    let addrs: Vec<_> = (host, port).to_socket_addrs().map_err(|e| format!("Google Live DNS: {e}"))?.collect();
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!("Google Live connect: {}", last_err.map_or_else(|| "no address resolved".into(), |e| e.to_string())))
}

/// Reads the next JSON frame from the Live WebSocket, handling both Text and Binary UTF-8 frames
/// (Gemini Live frequently delivers JSON in Binary frames) and responding to Pings.
fn read_ws_json<S: std::io::Read + std::io::Write>(ws: &mut tungstenite::WebSocket<S>) -> Result<Option<Value>, String> {
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                return serde_json::from_str(text.as_str()).map(Some).map_err(|e| format!("Google Live JSON: {e}"));
            }
            Ok(Message::Binary(bytes)) => {
                return serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("Google Live JSON: {e}"));
            }
            Ok(Message::Ping(data)) => {
                let _ = ws.send(Message::Pong(data));
            }
            Ok(Message::Pong(_) | Message::Frame(_)) => {}
            Ok(Message::Close(frame)) => {
                if let Some(f) = frame
                    && f.code != tungstenite::protocol::frame::coding::CloseCode::Normal
                    && !f.reason.is_empty()
                {
                    return Err(format!("Google Live closed ({}): {}", u16::from(f.code), f.reason));
                }
                return Ok(None);
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return Ok(None),
            Err(e) => return Err(format!("Google Live: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::agent;
    use crate::audio;

    #[test]
    fn chat_request_translates_tools_system_thinking_and_thought_signatures() {
        let tools = agent::tools(&["Personal".into(), "Work".into()]);
        let messages = vec![
            json!({"role": "system", "content": "Be fast."}),
            json!({"role": "user", "content": "Open Hacker News"}),
            json!({
                "role": "assistant",
                "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{\"index\":0,\"finish\":false}"}},
                    {"id": "call_2", "type": "function", "function": {"name": "type_text", "arguments": "{\"index\":1,\"text\":\"hi\",\"finish\":false}"}}
                ],
                "_gemini_parts": [
                    {"functionCall": {"name": "click", "args": {"index": 0, "finish": false}}, "thoughtSignature": "sig-abc"},
                    {"functionCall": {"name": "type_text", "args": {"index": 1, "text": "hi", "finish": false}}}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "clicked"}),
            json!({"role": "tool", "tool_call_id": "call_2", "content": "typed"}),
            json!({"role": "user", "content": "Page now: ..."}),
        ];

        let req = build_chat_request("gemini-3.5-flash-lite", &messages, &tools);
        assert_eq!(req["systemInstruction"]["parts"][0]["text"], "Be fast.");
        assert_eq!(req["generationConfig"]["thinkingConfig"]["thinkingLevel"], "MINIMAL");
        assert_eq!(req["toolConfig"]["functionCallingConfig"]["mode"], "ANY");

        // Zero-arg tool `ignore` must omit `parameters` so Gemini doesn't reject empty OBJECT properties.
        let decls = req["tools"][0]["functionDeclarations"].as_array().unwrap();
        let ignore = decls.iter().find(|d| d["name"] == "ignore").unwrap();
        assert!(ignore.get("parameters").is_none());
        let click = decls.iter().find(|d| d["name"] == "click").unwrap();
        assert_eq!(click["parameters"]["type"], "OBJECT");
        assert_eq!(click["parameters"]["properties"]["index"]["type"], "INTEGER");

        // Roles strictly alternate: user -> model -> user (two tool responses + follow-up text merged).
        let contents = req["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "sig-abc");
        assert_eq!(contents[2]["role"], "user");
        let user2_parts = contents[2]["parts"].as_array().unwrap();
        assert_eq!(user2_parts.len(), 3);
        assert_eq!(user2_parts[0]["functionResponse"]["name"], "click");
        assert_eq!(user2_parts[1]["functionResponse"]["name"], "type_text");
        assert_eq!(user2_parts[2]["text"], "Page now: ...");

        // Hydrogen and 3.8 Flash use LOW (MINIMAL is not supported on Gemini 4 / 3.8 Flash).
        assert_eq!(thinking_level_for("gemini-4-hydrogen"), Some("LOW"));
        assert_eq!(thinking_level_for("gemini-3.8-flash"), Some("LOW"));
        assert_eq!(thinking_level_for("gemini-2.5-flash"), None);
    }

    #[test]
    fn chat_response_skips_thoughts_and_preserves_raw_parts() {
        let raw = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"thought": true, "text": "internal chain of thought"},
                        {"functionCall": {"name": "navigate", "args": {"url": "https://news.ycombinator.com", "finish": true}}, "thoughtSignature": "sig-xyz"}
                    ]
                }
            }]
        });
        let msg = parse_chat_response(&raw).unwrap();
        assert_eq!(msg["role"], "assistant");
        assert!(msg.get("content").is_none(), "thought parts must not leak into visible content");
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "navigate");
        let args: Value = serde_json::from_str(msg["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["url"], "https://news.ycombinator.com");
        assert_eq!(msg[RAW_PARTS_KEY][1]["thoughtSignature"], "sig-xyz");
    }

    fn read_http_request(stream: &mut TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_len = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP body");
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned();
        (headers, body)
    }

    #[test]
    fn chat_round_trips_over_http_with_api_key_header() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, req_body) = read_http_request(&mut stream);
            assert!(headers.starts_with("POST /v1beta/models/gemini-4-hydrogen:generateContent HTTP/1.1"), "{headers}");
            assert!(headers.to_ascii_lowercase().contains("x-goog-api-key: test-key-123"), "{headers}");
            let sent: Value = serde_json::from_str(&req_body).unwrap();
            assert_eq!(sent["generationConfig"]["thinkingConfig"]["thinkingLevel"], "LOW");
            let body = json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"functionCall": {"name": "scroll", "args": {"direction": "down", "finish": true}}, "thoughtSignature": "sig-1"}]
                    }
                }]
            })
            .to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let client = GoogleChat::with_base(&format!("http://{addr}/v1beta"), "test-key-123".into());
        let msg = client
            .chat("gemini-4-hydrogen", &[json!({"role": "user", "content": "scroll down"})], &agent::tools(&["Personal".into()]))
            .unwrap();
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "scroll");
        handle.join().unwrap();
    }

    #[test]
    fn live_speech_streams_pcm_over_websocket_and_collects_binary_transcription() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut saw_key = false;
            let mut ws = tungstenite::accept_hdr(stream, |req: &tungstenite::handshake::server::Request, resp| {
                saw_key = req.headers().get("x-goog-api-key").and_then(|v| v.to_str().ok()) == Some("live-key");
                Ok(resp)
            })
            .unwrap();
            assert!(saw_key, "x-goog-api-key header must be sent on the Live WebSocket handshake");

            // 1. Setup frame
            let setup: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(setup["setup"]["model"], "models/gemini-4-live");
            assert_eq!(setup["setup"]["generationConfig"]["responseModalities"], json!(["AUDIO"]));
            assert_eq!(setup["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"], true);
            assert!(setup["setup"].get("inputAudioTranscription").is_some());
            ws.send(Message::Text(json!({"setupComplete": {}}).to_string().into())).unwrap();

            // 2. activityStart -> audio chunk(s) -> activityEnd
            let start: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert!(start["realtimeInput"].get("activityStart").is_some());
            let mut audio_bytes = 0usize;
            loop {
                let frame: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                if let Some(audio) = frame["realtimeInput"].get("audio") {
                    assert_eq!(audio["mimeType"], "audio/pcm;rate=16000");
                    audio_bytes += BASE64.decode(audio["data"].as_str().unwrap()).unwrap().len();
                } else if frame["realtimeInput"].get("activityEnd").is_some() {
                    break;
                } else {
                    panic!("unexpected frame: {frame}");
                }
            }
            assert_eq!(audio_bytes, 6400);

            // 3. Emit incremental inputTranscription in Binary JSON frames (as Gemini Live does) then turnComplete.
            ws.send(Message::Binary(json!({"serverContent": {"inputTranscription": {"text": "open "}}}).to_string().into_bytes().into()))
                .unwrap();
            ws.send(Message::Binary(
                json!({"serverContent": {"inputTranscription": {"text": "Hacker News"}, "modelTurn": {"parts": [{"text": "OK"}]}}})
                    .to_string()
                    .into_bytes()
                    .into(),
            ))
            .unwrap();
            ws.send(Message::Text(json!({"serverContent": {"turnComplete": true}}).to_string().into())).unwrap();
        });

        let speech = GoogleSpeech::with_endpoints("http://unused", &format!("ws://{addr}/live"), "live-key".into(), "gemini-4-live".into());
        // 0.2 s of 16 kHz audio = 3200 samples = 6400 bytes of 16-bit PCM.
        let wav = audio::wav(&vec![0.1f32; 3200]);
        let transcript = speech.transcribe(&wav).unwrap();
        assert_eq!(transcript, "open Hacker News");
        server.join().unwrap();
    }

    #[test]
    fn transcribe_live_requests_text_modality() {
        let setup = live_setup_payload("gemini-3.5-transcribe-live", true);
        assert_eq!(setup["setup"]["model"], "models/gemini-3.5-transcribe-live");
        assert_eq!(setup["setup"]["generationConfig"]["responseModalities"], json!(["TEXT"]));
        assert!(setup["setup"].get("systemInstruction").is_none());
    }

    #[test]
    fn rest_speech_transcribes_wav_via_generate_content() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, req_body) = read_http_request(&mut stream);
            assert!(headers.starts_with("POST /v1beta/models/gemini-3.5-transcribe:generateContent HTTP/1.1"), "{headers}");
            assert!(headers.to_ascii_lowercase().contains("x-goog-api-key: rest-key"), "{headers}");
            let sent: Value = serde_json::from_str(&req_body).unwrap();
            assert_eq!(sent["contents"][0]["parts"][0]["inlineData"]["mimeType"], "audio/wav");
            let body = json!({"candidates": [{"content": {"parts": [{"text": "  go back \n"}]}}]}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let speech = GoogleSpeech::with_endpoints(&format!("http://{addr}/v1beta"), "ws://unused", "rest-key".into(), "gemini-3.5-transcribe".into());
        let wav = audio::wav(&vec![0.05f32; 800]);
        assert_eq!(speech.transcribe(&wav).unwrap(), "go back");
        server.join().unwrap();
    }
}
