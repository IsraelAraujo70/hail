//! Antigravity CLI (`agy acp`): official Agent Client Protocol (ACP) integration over stdio for
//! browser-control chat. Local on-device speech-to-text lives in its own `local_speech` provider
//! (`id: "local"`) because `agy acp` advertises `promptCapabilities.audio = false`.
//!
//! Follows T3 Code's ACP integration (`AntigravityAcpSupport.ts` and `AntigravityTextGeneration.ts`):
//! keeps a warm `agy acp` child process in an isolated scratch cwd, disables host filesystem and
//! terminal capabilities, denies any unexpected permission prompts, and requests strict JSON tool
//! calls from the selected Antigravity model.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use super::{Chat, ChatProvider, Model, Provider};
use crate::config::{self, Config};
use crate::i18n::tkey;

const DEFAULT_CHAT_MODEL: &str = "gemini-4-hydrogen-low";
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_STDERR_BYTES: usize = 4096;

pub const PROVIDER: Provider = Provider {
    id: "antigravity",
    name: "Antigravity",
    // Uses your signed-in `agy` CLI account; no API key required. `ANTIGRAVITY_BIN` overrides the binary path.
    settings: &[],
    chat: Some(Chat {
        default_model: DEFAULT_CHAT_MODEL,
        models: &[
            Model { id: DEFAULT_CHAT_MODEL, name: "Gemini 4 Hydrogen (Low)", note: tkey("providers.note.agy_hydrogen_low") },
            Model { id: "gemini-4-hydrogen-medium", name: "Gemini 4 Hydrogen (Medium)", note: tkey("providers.note.agy_hydrogen_medium") },
            Model { id: "gemini-4-neon-low", name: "Gemini 4 Neon (Low)", note: tkey("providers.note.agy_neon_low") },
            Model { id: "gemini-4-neon-high", name: "Gemini 4 Neon (High)", note: tkey("providers.note.agy_neon_high") },
            Model { id: "claude-sonnet-5-5-low", name: "Claude Sonnet 5.5 (Low)", note: tkey("providers.note.fast_careful") },
        ],
        build: |config| Ok(Box::new(AntigravityChat { binary: resolve_binary(config)? })),
    }),
    speech: None,
};

fn resolve_binary(config: &Config) -> Result<PathBuf, String> {
    if let Ok(env_bin) = std::env::var("ANTIGRAVITY_BIN") {
        let p = env_bin.trim();
        if !p.is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    let configured = config.setting(PROVIDER.id, "binary").trim();
    if !configured.is_empty() {
        return Ok(PathBuf::from(configured));
    }
    if let Some(found) = find_agy_on_system() {
        return Ok(found);
    }
    Err("Antigravity CLI (agy) not found. Install it from antigravity.google/docs/getting-started or set ANTIGRAVITY_BIN.".into())
}

fn find_agy_on_system() -> Option<PathBuf> {
    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            let candidate = dir.join("agy");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let mut candidates = Vec::new();
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/bin/agy"));
        candidates.push(home.join(".antigravity/bin/agy"));
        candidates.push(home.join(".t3/userdata/providers/antigravity/runtime/current/agy"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/agy"));
    candidates.push(PathBuf::from("/usr/local/bin/agy"));
    candidates.into_iter().find(|p| p.is_file())
}

// ── Warm ACP client ──────────────────────────────────────────────────────────

struct AcpProcess {
    binary: PathBuf,
    cwd: PathBuf,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
    supports_system_prompt_append: bool,
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl AcpProcess {
    fn spawn(binary: &Path, cwd: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&cwd).map_err(|e| format!("create Antigravity scratch dir: {e}"))?;
        let mut child = Command::new(binary)
            .arg("acp")
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("start Antigravity CLI ({}): {e}", binary.display()))?;

        let stdin = child.stdin.take().ok_or("Antigravity CLI stdin unavailable")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("Antigravity CLI stdout unavailable")?);
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(mut err_pipe) = child.stderr.take() {
            let buf = Arc::clone(&stderr_buf);
            std::thread::spawn(move || {
                let mut tmp = [0u8; 1024];
                loop {
                    match err_pipe.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut s = buf.lock().unwrap();
                            s.push_str(&String::from_utf8_lossy(&tmp[..n]));
                            if s.len() > MAX_STDERR_BYTES {
                                let keep = s.len() - MAX_STDERR_BYTES;
                                let boundary = s.ceil_char_boundary(keep);
                                s.drain(..boundary);
                            }
                        }
                    }
                }
            });
        }

        let mut proc = Self {
            binary: binary.to_path_buf(),
            cwd,
            child,
            stdin,
            stdout,
            stderr: stderr_buf,
            next_id: 1,
            supports_system_prompt_append: false,
        };

        let init = proc.rpc(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {
                    "name": "hail",
                    "title": "Hail",
                    "version": crate::VERSION,
                },
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                },
            }),
            None,
        )?;
        proc.supports_system_prompt_append = init["agentCapabilities"]["_meta"]["antigravity"]["systemPrompt"]["append"].as_bool() == Some(true);
        Ok(proc)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn send(&mut self, msg: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).map_err(|e| format!("Antigravity ACP write: {e}"))?;
        self.stdin.flush().map_err(|e| format!("Antigravity ACP flush: {e}"))
    }

    fn rpc(&mut self, method: &str, params: Value, mut collect_text: Option<&mut String>) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).map_err(|e| format!("Antigravity ACP read: {e}"))?;
            if n == 0 {
                let err_tail = self.stderr.lock().unwrap().trim().to_owned();
                return Err(if err_tail.is_empty() {
                    "Antigravity CLI closed unexpectedly.".into()
                } else {
                    format!("Antigravity CLI exited: {err_tail}")
                });
            }
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                // agy can emit non-JSON lines (e.g. auth URLs) before JSON-RPC frames.
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            // Incoming server->client JSON-RPC request: never allow tools, files, or commands.
            if let (Some(req_id), Some(req_method)) = (msg.get("id"), msg["method"].as_str()) {
                let reply = if req_method == "session/request_permission" {
                    json!({"jsonrpc": "2.0", "id": req_id, "result": {"outcome": {"outcome": "cancelled"}}})
                } else {
                    json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Method not supported"}})
                };
                self.send(&reply)?;
                continue;
            }

            // Streaming notification.
            if msg["method"].as_str() == Some("session/update") {
                if let Some(out) = collect_text.as_deref_mut() {
                    let update = &msg["params"]["update"];
                    if update["sessionUpdate"].as_str() == Some("agent_message_chunk")
                        && update["content"]["type"].as_str() == Some("text")
                        && let Some(chunk) = update["content"]["text"].as_str()
                        && out.len() < MAX_OUTPUT_BYTES
                    {
                        let remaining = MAX_OUTPUT_BYTES - out.len();
                        let take = if chunk.len() <= remaining { chunk } else { &chunk[..chunk.floor_char_boundary(remaining)] };
                        out.push_str(take);
                    }
                }
                continue;
            }

            // Matching response to our RPC call.
            if msg["id"].as_u64() == Some(id) {
                if let Some(err) = msg.get("error") {
                    let message = err["message"].as_str().unwrap_or("ACP error");
                    let code = err["code"].as_i64().unwrap_or(0);
                    if is_sign_in_error(code, message) {
                        return Err("Sign in to Antigravity CLI first (run `agy acp --login` in Terminal).".into());
                    }
                    return Err(format!("Antigravity ACP ({code}): {message}"));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    fn chat_turn(&mut self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String> {
        let (system_prompt, prompt_text) = format_acp_prompt(messages, tools);
        let mut session_params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "mcpServers": [],
        });
        if self.supports_system_prompt_append && !system_prompt.is_empty() {
            session_params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": {
                        "append": system_prompt,
                    }
                }
            });
        }
        let session = self.rpc("session/new", session_params, None)?;
        let sid = session["sessionId"].as_str().ok_or("Antigravity ACP returned no sessionId")?.to_owned();

        let current_model = session["models"]["currentModelId"].as_str().unwrap_or("");
        if !model.is_empty() && model != current_model {
            self.select_model(&sid, model, &session)?;
        }

        let full_prompt = if self.supports_system_prompt_append || system_prompt.is_empty() {
            prompt_text
        } else {
            format!("{system_prompt}\n\n{prompt_text}")
        };
        let mut collected = String::new();
        let prompt_res = self.rpc(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{"type": "text", "text": full_prompt}],
            }),
            Some(&mut collected),
        );
        // Best-effort session cleanup so the warm process does not accumulate idle sessions.
        let _ = self.rpc("session/close", json!({"sessionId": sid}), None);

        let result = prompt_res?;
        if result["stopReason"].as_str() == Some("cancelled") {
            return Err("Antigravity cancelled the turn.".into());
        }
        parse_tool_calls_reply(&collected)
    }

    fn text_turn(&mut self, model: &str, system: &str, user: &str) -> Result<String, String> {
        let system_prompt = format!(
            "{system}\n\nIMPORTANT: Do not use any tools, read or write files, run commands, or ask questions. Reply with plain text only."
        );
        let mut session_params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "mcpServers": [],
        });
        if self.supports_system_prompt_append {
            session_params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": {
                        "append": system_prompt,
                    }
                }
            });
        }
        let session = self.rpc("session/new", session_params, None)?;
        let sid = session["sessionId"].as_str().ok_or("Antigravity ACP returned no sessionId")?.to_owned();

        let current_model = session["models"]["currentModelId"].as_str().unwrap_or("");
        if !model.is_empty() && model != current_model {
            self.select_model(&sid, model, &session)?;
        }

        let full_prompt = if self.supports_system_prompt_append {
            user.to_owned()
        } else {
            format!("{system_prompt}\n\n{user}")
        };
        let mut collected = String::new();
        let prompt_res = self.rpc(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{"type": "text", "text": full_prompt}],
            }),
            Some(&mut collected),
        );
        let _ = self.rpc("session/close", json!({"sessionId": sid}), None);

        let result = prompt_res?;
        if result["stopReason"].as_str() == Some("cancelled") {
            return Err("Antigravity cancelled the turn.".into());
        }
        Ok(collected.trim().to_owned())
    }

    fn select_model(&mut self, sid: &str, model: &str, session: &Value) -> Result<(), String> {
        // Prefer `session/set_model` (works on agy 1.5+ with full model IDs like `gemini-4-hydrogen-low`).
        let set_model_err = match self.rpc("session/set_model", json!({"sessionId": sid, "modelId": model}), None) {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        // Fallback for runtimes exposing separate `model` + `thought_level` config options (as in T3 Code).
        let find_option = |opts: Option<&Vec<Value>>, category: &str, fallback_id: Option<&str>| {
            opts.and_then(|arr| {
                arr.iter()
                    .find(|o| o["category"].as_str() == Some(category) || fallback_id.is_some_and(|id| o["id"].as_str() == Some(id)))
                    .and_then(|o| o["id"].as_str())
                    .map(str::to_owned)
            })
        };
        let options = session["configOptions"].as_array();
        let model_config_id = find_option(options, "model", Some("model"));
        let thinking_id = find_option(options, "thought_level", None);

        if let Some(mid) = &model_config_id {
            if let Some((family, effort)) = split_model_effort(model)
                && let Ok(resp) = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": mid, "value": family}), None)
            {
                let tid = find_option(resp["configOptions"].as_array(), "thought_level", None).or(thinking_id);
                if let Some(tid) = tid {
                    let _ = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": tid, "value": effort}), None);
                }
                return Ok(());
            }
            if self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": mid, "value": model}), None).is_ok() {
                return Ok(());
            }
        }
        // Fallback for runtimes where `session/set_model` takes a base model family ID and
        // reasoning effort is set separately via `thought_level`.
        if let Some((family, effort)) = split_model_effort(model)
            && self.rpc("session/set_model", json!({"sessionId": sid, "modelId": family}), None).is_ok()
        {
            if let Some(tid) = thinking_id {
                let _ = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": tid, "value": effort}), None);
            }
            return Ok(());
        }
        Err(format!("Antigravity could not select model “{model}”: {set_model_err}"))
    }
}

fn split_model_effort(model: &str) -> Option<(&str, &str)> {
    for suffix in ["xhigh", "high", "medium", "low", "max", "minimal"] {
        if let Some(family) = model.strip_suffix(&format!("-{suffix}"))
            && !family.is_empty()
        {
            return Some((family, suffix));
        }
    }
    None
}

fn is_sign_in_error(code: i64, message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    code == -32000 && (lower.contains("auth") || lower.contains("login") || lower.contains("sign in") || lower.contains("credential"))
        || lower.contains("unauthenticated")
        || lower.contains("not signed in")
}

static WARM_ACP: OnceLock<Mutex<Option<AcpProcess>>> = OnceLock::new();

struct AntigravityChat {
    binary: PathBuf,
}

impl ChatProvider for AntigravityChat {
    fn chat(&self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String> {
        self.with_proc(|proc| proc.chat_turn(model, messages, tools))
    }

    fn complete_text(&self, model: &str, system: &str, user: &str) -> Result<String, String> {
        self.with_proc(|proc| proc.text_turn(model, system, user))
    }
}

impl AntigravityChat {
    fn with_proc<T>(&self, f: impl FnOnce(&mut AcpProcess) -> Result<T, String>) -> Result<T, String> {
        let lock = WARM_ACP.get_or_init(|| Mutex::new(None));
        let mut guard = lock.lock().unwrap();
        let needs_spawn = match guard.as_mut() {
            Some(p) => p.binary != self.binary || !p.is_alive(),
            None => true,
        };
        if needs_spawn {
            *guard = None;
            let cwd = config::dir().join("antigravity-acp-cwd");
            *guard = Some(AcpProcess::spawn(&self.binary, cwd)?);
        }
        let proc = guard.as_mut().unwrap();
        let res = f(proc);
        if res.is_err() && !proc.is_alive() {
            *guard = None;
        }
        res
    }
}

// ── Prompt formatting & JSON tool-call extraction ────────────────────────────

fn format_acp_prompt(messages: &[Value], tools: &Value) -> (String, String) {
    let mut system_parts: Vec<&str> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut turns: Vec<String> = Vec::new();

    for msg in messages {
        match msg["role"].as_str().unwrap_or("") {
            "system" => {
                if let Some(s) = msg["content"].as_str().filter(|s| !s.is_empty()) {
                    system_parts.push(s);
                }
            }
            "user" => {
                if let Some(s) = msg["content"].as_str() {
                    turns.push(format!("USER:\n{s}"));
                }
            }
            "assistant" => {
                if let Some(calls) = msg["tool_calls"].as_array() {
                    let mut rendered = Vec::new();
                    for call in calls {
                        let id = call["id"].as_str().unwrap_or("");
                        let name = call["function"]["name"].as_str().unwrap_or("");
                        let args = call["function"]["arguments"].as_str().unwrap_or("{}");
                        if !id.is_empty() && !name.is_empty() {
                            call_names.insert(id.to_owned(), name.to_owned());
                        }
                        rendered.push(format!("{name}({args})"));
                    }
                    if !rendered.is_empty() {
                        turns.push(format!("ASSISTANT TOOL CALLS:\n{}", rendered.join("\n")));
                    }
                }
            }
            "tool" => {
                let id = msg["tool_call_id"].as_str().unwrap_or("");
                let name = call_names.get(id).map_or("tool", String::as_str);
                let content = msg["content"].as_str().unwrap_or("");
                turns.push(format!("TOOL RESULT ({name}): {content}"));
            }
            _ => {}
        }
    }

    let mut tool_lines = Vec::new();
    for t in tools.as_array().into_iter().flatten() {
        if let Some(f) = t.get("function") {
            let name = f["name"].as_str().unwrap_or("");
            let desc = f["description"].as_str().unwrap_or("");
            let params = &f["parameters"];
            tool_lines.push(format!("- {name}: {desc} | params: {params}"));
        }
    }

    let system_append = if system_parts.is_empty() {
        String::new()
    } else {
        format!(
            "{}\n\nIMPORTANT: You are acting as a stateless browser-action planner. NEVER use any local coding, filesystem, shell, browser, or MCP tools. Reply ONLY with a single raw JSON object.",
            system_parts.join("\n\n")
        )
    };

    let prompt = format!(
        "Use only the input below. Do not use any of your own tools, read or write files, run commands, or ask questions.\n\
         Choose one or more browser actions from the tool list below and return ONLY a single raw JSON object with this exact shape (no markdown fences, no commentary):\n\
         {{\"tool_calls\": [{{\"name\": \"<tool_name>\", \"arguments\": {{...}}}}]}}\n\n\
         Available browser tools:\n{}\n\n\
         Conversation:\n{}",
        tool_lines.join("\n"),
        turns.join("\n\n"),
    );

    (system_append, prompt)
}

/// Extracts `{"tool_calls": [...]}` (or a single `{"name": ..., "arguments": ...}`) from the
/// assistant's text reply and converts it into the OpenAI assistant message shape `agent.rs` uses.
fn parse_tool_calls_reply(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Antigravity returned an empty response.".into());
    }
    let parsed = extract_json_object(trimmed)
        .ok_or_else(|| format!("Antigravity did not return valid JSON tool calls: {}", trimmed.chars().take(200).collect::<String>()))?;

    let list: Vec<Value> = if let Some(arr) = parsed["tool_calls"].as_array() {
        arr.clone()
    } else if parsed.get("name").and_then(Value::as_str).is_some() {
        vec![parsed]
    } else {
        return Err(format!("Antigravity reply missing `tool_calls`: {parsed}"));
    };

    let mut out_calls = Vec::new();
    for (i, item) in list.iter().enumerate() {
        let name = item["name"]
            .as_str()
            .or_else(|| item["function"]["name"].as_str())
            .unwrap_or("")
            .trim();
        if name.is_empty() {
            continue;
        }
        let args = item
            .get("arguments")
            .or_else(|| item.get("args"))
            .or_else(|| item["function"].get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let args_str = match args {
            Value::String(s) => s,
            other => other.to_string(),
        };
        out_calls.push(json!({
            "id": format!("call_{}", i + 1),
            "type": "function",
            "function": {
                "name": name,
                "arguments": args_str,
            }
        }));
    }
    if out_calls.is_empty() {
        return Err("Antigravity did not choose a browser action.".into());
    }
    Ok(json!({
        "role": "assistant",
        "tool_calls": out_calls,
    }))
}

fn extract_json_object(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text)
        && v.is_object()
    {
        return Some(v);
    }
    // Strip ```json ... ``` fenced block if the model wrapped its answer.
    if let Some(start) = text.find("```") {
        let after_fence = &text[start + 3..];
        let body = after_fence.split_once('\n').map_or(after_fence, |(_, rest)| rest);
        if let Some(end) = body.rfind("```")
            && let Ok(v) = serde_json::from_str::<Value>(body[..end].trim())
            && v.is_object()
        {
            return Some(v);
        }
    }
    // Last resort: locate the outermost `{ ... }` JSON object.
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end > start
        && let Ok(v) = serde_json::from_str::<Value>(&text[start..=end])
        && v.is_object()
    {
        return Some(v);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent;

    #[test]
    fn parses_raw_fenced_and_single_tool_call_replies() {
        let raw = r#"{"tool_calls":[{"name":"navigate","arguments":{"url":"https://news.ycombinator.com","finish":true}}]}"#;
        let msg = parse_tool_calls_reply(raw).unwrap();
        assert_eq!(msg["role"], "assistant");
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "navigate");

        let fenced = "Sure!\n```json\n{\"tool_calls\":[{\"name\":\"scroll\",\"arguments\":{\"direction\":\"down\",\"finish\":true}}]}\n```";
        let msg = parse_tool_calls_reply(fenced).unwrap();
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "scroll");

        let single = r#"{"name":"go_back","arguments":{"finish":true}}"#;
        let msg = parse_tool_calls_reply(single).unwrap();
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "go_back");
    }

    #[test]
    fn splits_legacy_model_effort_suffixes() {
        assert_eq!(split_model_effort("gemini-4-hydrogen-low"), Some(("gemini-4-hydrogen", "low")));
        assert_eq!(split_model_effort("gemini-4-neon-xhigh"), Some(("gemini-4-neon", "xhigh")));
        assert_eq!(split_model_effort("gemini-4-hydrogen"), None);
    }

    #[cfg(unix)]
    #[test]
    fn acp_client_handshakes_denies_permissions_and_returns_tool_calls() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("voice-browser-mock-acp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-agy");
        // Mock `agy acp` server that tests initialize, session/new, session/set_model,
        // session/request_permission cancellation, streaming agent_message_chunk, and session/close.
        fs::write(
            &script,
            r#"#!/usr/bin/env python3
import sys, json

assert sys.argv[1:] == ["acp"], f"bad args: {sys.argv}"
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print("non-json preamble line", flush=True)
        print(json.dumps({
            "jsonrpc": "2.0", "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock ACP", "version": "1.5.14"},
                "agentCapabilities": {"_meta": {"antigravity": {"systemPrompt": {"append": True}}}}
            }
        }), flush=True)
    elif m == "session/new":
        assert msg["params"]["mcpServers"] == []
        assert "append" in msg["params"]["_meta"]["antigravity"]["systemPrompt"]
        print(json.dumps({
            "jsonrpc": "2.0", "id": rid,
            "result": {"sessionId": "sess-1", "models": {"currentModelId": "gemini-4-neon-high"}}
        }), flush=True)
    elif m == "session/set_model":
        assert msg["params"]["modelId"] == "gemini-4-hydrogen-low"
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif m == "session/prompt":
        # Send a permission request and verify the client cancels it before completing the turn.
        print(json.dumps({
            "jsonrpc": "2.0", "id": 99, "method": "session/request_permission",
            "params": {"sessionId": "sess-1", "toolCall": {"toolCallId": "t1"}}
        }), flush=True)
        perm_reply = json.loads(sys.stdin.readline())
        assert perm_reply["id"] == 99
        assert perm_reply["result"]["outcome"]["outcome"] == "cancelled"
        print(json.dumps({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "sess-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "{\"tool_calls\":["}}}
        }), flush=True)
        print(json.dumps({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "sess-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "{\"name\":\"click\",\"arguments\":{\"index\":2,\"finish\":true}}]}"}}}
        }), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}), flush=True)
    elif m == "session/close":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut proc = AcpProcess::spawn(&script, dir.join("cwd")).unwrap();
        assert!(proc.supports_system_prompt_append);
        let messages = vec![
            json!({"role": "system", "content": "You are a browser assistant."}),
            json!({"role": "user", "content": "Click button 2"}),
        ];
        let msg = proc.chat_turn("gemini-4-hydrogen-low", &messages, &agent::tools(&["Personal".into(), "Work".into()])).unwrap();
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "click");
        let args: Value = serde_json::from_str(msg["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["index"], 2);
        assert_eq!(args["finish"], true);

        drop(proc);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn acp_select_model_falls_back_to_split_config_options_and_family_set_model() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("voice-browser-mock-acp-model-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-agy-model");
        fs::write(
            &script,
            r#"#!/usr/bin/env python3
import sys, json

mode = "config"
selected = []
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}}), flush=True)
    elif m == "session/new":
        if mode == "config":
            print(json.dumps({
                "jsonrpc": "2.0", "id": rid,
                "result": {
                    "sessionId": "sess-config",
                    "models": {"currentModelId": "gemini-4-hydrogen"},
                    "configOptions": [
                        {"id": "llm_model", "category": "model", "currentValue": "gemini-4-hydrogen"},
                        {"id": "thinking", "category": "thought_level", "currentValue": "low"}
                    ]
                }
            }), flush=True)
            mode = "family"
        else:
            print(json.dumps({
                "jsonrpc": "2.0", "id": rid,
                "result": {
                    "sessionId": "sess-family",
                    "models": {"currentModelId": "gemini-4-hydrogen"},
                    "configOptions": [
                        {"id": "effort", "category": "thought_level", "currentValue": "low"}
                    ]
                }
            }), flush=True)
    elif m == "session/set_model":
        mid = msg["params"]["modelId"]
        if mid == "gemini-4-neon" and msg["params"]["sessionId"] == "sess-family":
            selected.append(("set_model", mid))
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32602, "message": f"unknown model {mid}"}}), flush=True)
    elif m == "session/set_config_option":
        cid = msg["params"]["configId"]
        val = msg["params"]["value"]
        selected.append(("config", cid, val))
        if cid == "llm_model" and val == "gemini-4-neon":
            print(json.dumps({
                "jsonrpc": "2.0", "id": rid,
                "result": {"configOptions": [{"id": "thinking_v2", "category": "thought_level", "currentValue": "low"}]}
            }), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif m == "session/prompt":
        reply = json.dumps({"tool_calls": [{"name": "go_back", "arguments": {"selected": selected, "finish": True}}]})
        print(json.dumps({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": msg["params"]["sessionId"], "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}}}
        }), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}), flush=True)
        selected.clear()
    elif m == "session/close":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut proc = AcpProcess::spawn(&script, dir.join("cwd")).unwrap();
        let messages = vec![json!({"role": "user", "content": "Go back"})];

        // Turn 1: `session/set_model` rejects combined ID, falls back to `configOptions` (`llm_model` + updated `thinking_v2`).
        let msg = proc.chat_turn("gemini-4-neon-high", &messages, &agent::tools(&["Personal".into()])).unwrap();
        let args: Value = serde_json::from_str(msg["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["selected"], json!([["config", "llm_model", "gemini-4-neon"], ["config", "thinking_v2", "high"]]));

        // Turn 2: `configOptions` has no `model` option; falls back to `session/set_model` with base family + `effort` config option.
        let msg2 = proc.chat_turn("gemini-4-neon-high", &messages, &agent::tools(&["Personal".into()])).unwrap();
        let args2: Value = serde_json::from_str(msg2["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args2["selected"], json!([["set_model", "gemini-4-neon"], ["config", "effort", "high"]]));

        drop(proc);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_is_chat_only_and_never_exposes_speech() {
        assert!(PROVIDER.chat.is_some());
        assert!(PROVIDER.speech.is_none());
    }
}
