//! Antigravity CLI (`agy acp`): official Agent Client Protocol (ACP) integration over stdio for
//! browser-control chat. Local on-device speech-to-text lives in its own `local_speech` provider
//! (`id: "local"`) because `agy acp` advertises `promptCapabilities.audio = false`.
//!
//! Follows T3 Code's ACP integration (`AntigravityAcpSupport.ts` and `AntigravityTextGeneration.ts`):
//! keeps a warm `agy acp` child process in an isolated scratch cwd, authenticates eagerly before
//! creating sessions, reuses the active ACP session across multi-step browser tasks (sending only
//! incremental deltas for full prompt-cache reuse), cancels in-flight turns immediately via
//! `session/cancel`, disables host filesystem and terminal capabilities, denies any unexpected
//! permission prompts, and requests strict JSON tool calls from the selected Antigravity model.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Chat, ChatProvider, Model, Provider};
use crate::config::{self, Config};
use crate::i18n::tkey;

const DEFAULT_CHAT_MODEL: &str = "gemini-4-hydrogen-low";
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_STDERR_BYTES: usize = 4096;
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(35);
const CANCEL_ACK_TIMEOUT: Duration = Duration::from_millis(450);
const CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_RPC_TIMEOUT: Duration = Duration::from_secs(20);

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

struct ActiveSession {
    id: String,
    model: String,
    system_prompt: String,
    tools_text: String,
    first_user_msg: Option<Value>,
    sent_count: usize,
    call_names: HashMap<String, String>,
}

struct AcpProcess {
    binary: PathBuf,
    cwd: PathBuf,
    child: Child,
    stdin: ChildStdin,
    lines_rx: Receiver<Option<String>>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
    supports_system_prompt_append: bool,
    session: Option<ActiveSession>,
    /// Set when a cancelled turn did not settle cleanly so the next call respawns fresh.
    dirty: bool,
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl AcpProcess {
    fn spawn(binary: &Path, cwd: PathBuf, cancel: Option<&AtomicBool>) -> Result<Self, String> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("Antigravity cancelled the turn.".into());
        }
        fs::create_dir_all(&cwd).map_err(|e| format!("create Antigravity scratch dir: {e}"))?;
        let mut child = Command::new(binary)
            .arg("acp")
            .current_dir(&cwd)
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("start Antigravity CLI ({}): {e}", binary.display()))?;

        let stdin = child.stdin.take().ok_or("Antigravity CLI stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("Antigravity CLI stdout unavailable")?;
        let (lines_tx, lines_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = String::new();
            loop {
                buf.clear();
                match reader.read_line(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = lines_tx.send(None);
                        break;
                    }
                    Ok(_) => {
                        if lines_tx.send(Some(std::mem::take(&mut buf))).is_err() {
                            break;
                        }
                    }
                }
            }
        });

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
            lines_rx,
            stderr: stderr_buf,
            next_id: 1,
            supports_system_prompt_append: false,
            session: None,
            dirty: false,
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
            None,
            cancel,
            Some(Instant::now() + CONTROL_RPC_TIMEOUT),
        )?;
        proc.supports_system_prompt_append = init["agentCapabilities"]["_meta"]["antigravity"]["systemPrompt"]["append"].as_bool() == Some(true);

        // `agy acp` 1.5+ requires an eager `authenticate` call before `session/new` even when the
        // user is already signed in (matching T3 Code's `authenticateEagerly: true`).
        if let Some(method_id) = pick_auth_method(&init) {
            match proc.rpc(
                "authenticate",
                json!({"methodId": method_id}),
                None,
                None,
                cancel,
                Some(Instant::now() + CONTROL_RPC_TIMEOUT),
            ) {
                Ok(_) => {}
                // Older ACP servers that do not expose `authenticate` return -32601.
                Err(e) if e.contains("(-32601)") => {}
                Err(e) if e.contains("timed out") => {
                    return Err("Antigravity authentication timed out (if not signed in, run `agy acp --login` in Terminal).".into());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(proc)
    }

    fn is_alive(&mut self) -> bool {
        !self.dirty && matches!(self.child.try_wait(), Ok(None))
    }

    fn send(&mut self, msg: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).map_err(|e| format!("Antigravity ACP write: {e}"))?;
        self.stdin.flush().map_err(|e| format!("Antigravity ACP flush: {e}"))
    }

    fn send_cancel(&mut self, sid: &str) {
        let _ = self.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": sid},
        }));
    }

    fn close_session_async(&mut self, sid: &str) {
        let id = self.next_id;
        self.next_id += 1;
        if self
            .send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/close",
                "params": {"sessionId": sid},
            }))
            .is_err()
        {
            self.dirty = true;
        }
    }

    fn close_active_session(&mut self) {
        if let Some(prev) = self.session.take() {
            self.close_session_async(&prev.id);
        }
    }

    fn rpc(
        &mut self,
        method: &str,
        params: Value,
        mut collect_text: Option<&mut String>,
        cancel_sid: Option<&str>,
        cancel: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<Value, String> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("Antigravity cancelled the turn.".into());
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;

        let mut cancel_sent_at: Option<Instant> = None;
        loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                self.dirty = true;
                return Err(format!("Antigravity ACP timed out waiting for {method}."));
            }
            let line = match self.lines_rx.recv_timeout(CANCEL_POLL_INTERVAL) {
                Ok(Some(line)) => line,
                Ok(None) => {
                    let err_tail = self.stderr.lock().unwrap().trim().to_owned();
                    return Err(if err_tail.is_empty() {
                        "Antigravity CLI closed unexpectedly.".into()
                    } else {
                        format!("Antigravity CLI exited: {err_tail}")
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("Antigravity CLI closed unexpectedly.".into());
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(sent_at) = cancel_sent_at {
                        if sent_at.elapsed() >= CANCEL_ACK_TIMEOUT {
                            self.dirty = true;
                            return Err("Antigravity cancelled the turn.".into());
                        }
                    } else if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        if let Some(sid) = cancel_sid {
                            self.send_cancel(sid);
                            cancel_sent_at = Some(Instant::now());
                        } else {
                            self.dirty = true;
                            return Err("Antigravity cancelled the turn.".into());
                        }
                    }
                    continue;
                }
            };

            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                // agy can emit non-JSON lines (e.g. auth URLs) before JSON-RPC frames.
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            // Incoming server->client JSON-RPC request: never allow local tools, files, or commands.
            if let (Some(req_id), Some(req_method)) = (msg.get("id"), msg["method"].as_str()) {
                let reply = match req_method {
                    "session/request_permission" => {
                        json!({"jsonrpc": "2.0", "id": req_id, "result": {"outcome": {"outcome": "cancelled"}}})
                    }
                    "session/elicitation" | "elicitation/create" => {
                        json!({"jsonrpc": "2.0", "id": req_id, "result": {"action": "decline"}})
                    }
                    _ => {
                        json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Method not supported"}})
                    }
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

    fn chat_turn(&mut self, model: &str, messages: &[Value], tools: &Value, cancel: Option<&AtomicBool>) -> Result<Value, String> {
        let system_prompt = build_system_prompt(messages);
        let tools_text = format_compact_tools(tools);

        // Reuse the warm ACP session when this turn extends the exact same browser task:
        // avoids `session/new` + `session/set_model` + re-sending earlier page snapshots and
        // preserves server-side prompt KV caching across steps.
        let first_user = messages.iter().find(|m| m["role"].as_str() == Some("user")).cloned();
        let can_reuse = self.session.as_ref().is_some_and(|s| {
            s.model == model
                && s.system_prompt == system_prompt
                && s.tools_text == tools_text
                && s.sent_count > 0
                && messages.len() > s.sent_count
                && s.first_user_msg == first_user
        });

        let (sid, prompt_text) = if can_reuse {
            let sess = self.session.as_mut().unwrap();
            let delta = format_delta_turns(&messages[sess.sent_count..], &mut sess.call_names);
            (sess.id.clone(), delta)
        } else {
            self.close_active_session();
            let sid = self.open_session(model, &system_prompt, cancel)?;
            let mut call_names = HashMap::new();
            let turns_text = format_all_turns(messages, &mut call_names);
            let prompt = format_initial_prompt(&system_prompt, &tools_text, &turns_text, self.supports_system_prompt_append);
            self.session = Some(ActiveSession {
                id: sid.clone(),
                model: model.to_owned(),
                system_prompt,
                tools_text,
                first_user_msg: first_user,
                sent_count: 0,
                call_names,
            });
            (sid, prompt)
        };

        let mut collected = String::new();
        let prompt_res = self.rpc(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{"type": "text", "text": prompt_text}],
            }),
            Some(&mut collected),
            Some(&sid),
            cancel,
            None,
        );

        let result = match prompt_res {
            Ok(r) => r,
            Err(e) => {
                // Drop session state on error/cancel so the next turn never inherits a broken session.
                if !self.dirty {
                    self.close_active_session();
                } else {
                    self.session = None;
                }
                return Err(e);
            }
        };
        if result["stopReason"].as_str() == Some("cancelled") {
            self.close_active_session();
            return Err("Antigravity cancelled the turn.".into());
        }
        let parsed = match parse_tool_calls_reply(&collected) {
            Ok(v) => v,
            Err(e) => {
                self.close_active_session();
                return Err(e);
            }
        };
        if let Some(sess) = self.session.as_mut() {
            sess.sent_count = messages.len();
        }
        Ok(parsed)
    }

    fn open_session(&mut self, model: &str, system_prompt: &str, cancel: Option<&AtomicBool>) -> Result<String, String> {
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
        let session = self.rpc("session/new", session_params, None, None, cancel, Some(Instant::now() + SESSION_RPC_TIMEOUT))?;
        let sid = session["sessionId"].as_str().ok_or("Antigravity ACP returned no sessionId")?.to_owned();

        if !model.is_empty() {
            self.select_model(&sid, model, &session, cancel)?;
        }
        Ok(sid)
    }

    fn text_turn(&mut self, model: &str, system: &str, user: &str) -> Result<String, String> {
        self.close_active_session();
        let system_prompt = format!(
            "{system}\n\nIMPORTANT: Do not use any tools, read or write files, run commands, or ask questions. Reply with plain text only."
        );
        let sid = self.open_session(model, &system_prompt, None)?;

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
            Some(&sid),
            None,
            None,
        );
        self.close_session_async(&sid);

        let result = prompt_res?;
        if result["stopReason"].as_str() == Some("cancelled") {
            return Err("Antigravity cancelled the turn.".into());
        }
        Ok(collected.trim().to_owned())
    }

    fn select_model(&mut self, sid: &str, model: &str, session: &Value, cancel: Option<&AtomicBool>) -> Result<(), String> {
        let deadline = || Some(Instant::now() + SESSION_RPC_TIMEOUT);
        let current_model = session["models"]["currentModelId"].as_str().unwrap_or("");
        let available_models: Vec<&str> = session["models"]["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["modelId"].as_str().or_else(|| m["id"].as_str()))
            .collect();
        let options = session["configOptions"].as_array();
        let find_option = |opts: Option<&Vec<Value>>, category: &str, fallback_id: Option<&str>| {
            opts.and_then(|arr| {
                arr.iter()
                    .find(|o| o["category"].as_str() == Some(category) || fallback_id.is_some_and(|id| o["id"].as_str() == Some(id)))
                    .map(|o| (o["id"].as_str().unwrap_or("").to_owned(), o["currentValue"].as_str().unwrap_or("").to_owned()))
                    .filter(|(id, _)| !id.is_empty())
            })
        };
        let model_config = find_option(options, "model", Some("model"));
        let thinking_config = find_option(options, "thought_level", None);

        // Exact match with the current model and no separate thought_level override needed.
        if current_model == model {
            return Ok(());
        }

        // If `session/new` advertised a split family + thought_level setup and `model` is `<family>-<effort>`
        // (e.g. `gemini-4-hydrogen-low` when the server lists `gemini-4-hydrogen` + `thought_level`),
        // apply them directly without wasting a failing `session/set_model` round-trip.
        if let Some((family, effort)) = split_model_effort(model) {
            let exact_advertised = available_models.contains(&model);
            let family_advertised = available_models.contains(&family) || current_model == family;
            if !exact_advertised && family_advertised && thinking_config.is_some() {
                if current_model != family {
                    if let Some((mid, _)) = &model_config {
                        let resp = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": mid, "value": family}), None, None, cancel, deadline())?;
                        let updated_thinking = find_option(resp["configOptions"].as_array(), "thought_level", None).or(thinking_config);
                        if let Some((tid, cur)) = updated_thinking
                            && cur != effort
                        {
                            let _ = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": tid, "value": effort}), None, None, cancel, deadline());
                        }
                        return Ok(());
                    }
                    self.rpc("session/set_model", json!({"sessionId": sid, "modelId": family}), None, None, cancel, deadline())?;
                }
                if let Some((tid, cur)) = thinking_config
                    && cur != effort
                {
                    let _ = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": tid, "value": effort}), None, None, cancel, deadline());
                }
                return Ok(());
            }
        }

        // Prefer `session/set_model` (works on agy 1.5+ with full model IDs like `gemini-4-hydrogen-low`).
        let set_model_err = match self.rpc("session/set_model", json!({"sessionId": sid, "modelId": model}), None, None, cancel, deadline()) {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };

        // Fallback for runtimes exposing separate `model` + `thought_level` config options.
        if let Some((mid, _)) = &model_config {
            if let Some((family, effort)) = split_model_effort(model)
                && let Ok(resp) = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": mid, "value": family}), None, None, cancel, deadline())
            {
                let tid = find_option(resp["configOptions"].as_array(), "thought_level", None).or(thinking_config);
                if let Some((tid, _)) = tid {
                    let _ = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": tid, "value": effort}), None, None, cancel, deadline());
                }
                return Ok(());
            }
            if self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": mid, "value": model}), None, None, cancel, deadline()).is_ok() {
                return Ok(());
            }
        }

        // Fallback for runtimes where `session/set_model` takes a base model family ID and
        // reasoning effort is set separately via `thought_level`.
        if let Some((family, effort)) = split_model_effort(model)
            && self.rpc("session/set_model", json!({"sessionId": sid, "modelId": family}), None, None, cancel, deadline()).is_ok()
        {
            if let Some((tid, _)) = thinking_config {
                let _ = self.rpc("session/set_config_option", json!({"sessionId": sid, "configId": tid, "value": effort}), None, None, cancel, deadline());
            }
            return Ok(());
        }
        Err(format!("Antigravity could not select model “{model}”: {set_model_err}"))
    }
}

fn pick_auth_method(init: &Value) -> Option<&str> {
    let methods = init["authMethods"].as_array()?;
    if methods.is_empty() {
        return None;
    }
    let has = |id: &str| methods.iter().any(|m| m["id"].as_str() == Some(id));
    if std::env::var("GEMINI_API_KEY").is_ok_and(|k| !k.trim().is_empty()) && has("gemini-api-key") {
        return Some("gemini-api-key");
    }
    if has("oauth-personal") {
        return Some("oauth-personal");
    }
    None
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
        || (code == -32603 && lower.contains("no browser is available"))
        || lower.contains("unauthenticated")
        || lower.contains("not signed in")
}

static WARM_ACP: OnceLock<Mutex<Option<AcpProcess>>> = OnceLock::new();

struct AntigravityChat {
    binary: PathBuf,
}

impl ChatProvider for AntigravityChat {
    fn chat(&self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String> {
        self.with_proc(None, |proc| proc.chat_turn(model, messages, tools, None))
    }

    fn chat_cancellable(&self, model: &str, messages: &[Value], tools: &Value, cancel: &AtomicBool) -> Result<Value, String> {
        self.with_proc(Some(cancel), |proc| proc.chat_turn(model, messages, tools, Some(cancel)))
    }

    fn complete_text(&self, model: &str, system: &str, user: &str) -> Result<String, String> {
        self.with_proc(None, |proc| proc.text_turn(model, system, user))
    }
}

impl AntigravityChat {
    fn with_proc<T>(&self, cancel: Option<&AtomicBool>, f: impl FnOnce(&mut AcpProcess) -> Result<T, String>) -> Result<T, String> {
        let lock = WARM_ACP.get_or_init(|| Mutex::new(None));
        let mut guard = lock.lock().unwrap();
        let needs_spawn = match guard.as_mut() {
            Some(p) => p.binary != self.binary || !p.is_alive(),
            None => true,
        };
        if needs_spawn {
            *guard = None;
            let cwd = config::dir().join("antigravity-acp-cwd");
            *guard = Some(AcpProcess::spawn(&self.binary, cwd, cancel)?);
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

fn build_system_prompt(messages: &[Value]) -> String {
    let parts: Vec<&str> = messages
        .iter()
        .filter(|m| m["role"].as_str() == Some("system"))
        .filter_map(|m| m["content"].as_str().filter(|s| !s.is_empty()))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(
            "{}\n\nIMPORTANT: You are acting as a browser-action planner. NEVER use any local coding, filesystem, shell, browser, or MCP tools. Reply ONLY with a single raw JSON object: {{\"tool_calls\":[{{\"name\":\"<tool>\",\"arguments\":{{...}}}}]}}.",
            parts.join("\n\n")
        )
    }
}

/// Compact tool signatures (~65% smaller than raw JSON Schema) to cut latency and input tokens.
fn format_compact_tools(tools: &Value) -> String {
    let mut lines = Vec::new();
    for t in tools.as_array().into_iter().flatten() {
        let Some(f) = t.get("function") else { continue };
        let name = f["name"].as_str().unwrap_or("");
        let desc = f["description"].as_str().unwrap_or("");
        let props = f["parameters"]["properties"].as_object();
        let req: Vec<&str> = f["parameters"]["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut params = Vec::new();
        let mut finish_param = None;
        if let Some(map) = props {
            for (k, v) in map {
                let ty = if let Some(en) = v["enum"].as_array() {
                    en.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("|")
                } else {
                    v["type"].as_str().unwrap_or("any").to_owned()
                };
                let opt = if req.contains(&k.as_str()) { "" } else { "?" };
                let entry = format!("{k}{opt}: {ty}");
                if k == "finish" {
                    finish_param = Some(entry);
                } else {
                    params.push(entry);
                }
            }
        }
        if let Some(fp) = finish_param {
            params.push(fp);
        }
        lines.push(format!("- {name}({}) — {desc}", params.join(", ")));
    }
    lines.join("\n")
}

fn format_all_turns(messages: &[Value], call_names: &mut HashMap<String, String>) -> String {
    format_turns(messages, call_names, false)
}

fn format_delta_turns(delta: &[Value], call_names: &mut HashMap<String, String>) -> String {
    // The warm ACP session already generated the leading assistant message in `delta`; record its
    // tool call IDs for tool-result labeling without echoing it back as redundant text.
    let body = format_turns(delta, call_names, true);
    format!(
        "Next step results below. Return ONLY raw JSON {{\"tool_calls\":[{{\"name\":\"...\",\"arguments\":{{...}}}}]}} (no prose, no markdown fences, never use local tools).\n\n{body}"
    )
}

fn format_turns(messages: &[Value], call_names: &mut HashMap<String, String>, skip_leading_assistant: bool) -> String {
    let mut turns: Vec<String> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        match msg["role"].as_str().unwrap_or("") {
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
                    if !rendered.is_empty() && !(skip_leading_assistant && idx == 0) {
                        turns.push(format!("ASSISTANT:\n{}", rendered.join("\n")));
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
    turns.join("\n\n")
}

fn format_initial_prompt(system_prompt: &str, tools_text: &str, turns_text: &str, system_in_meta: bool) -> String {
    let core = format!(
        "Do not use any of your own tools, files, shell, or questions.\n\
         Return ONLY a single raw JSON object (no markdown fences, no commentary):\n\
         {{\"tool_calls\":[{{\"name\":\"<tool_name>\",\"arguments\":{{...}}}}]}}\n\
         For actions with `finish`: set `finish: true` when it completes the request, `false` to see the next page.\n\n\
         Tools:\n{tools_text}\n\n\
         {turns_text}"
    );
    if system_in_meta || system_prompt.is_empty() {
        core
    } else {
        format!("{system_prompt}\n\n{core}")
    }
}

/// Extracts `{"tool_calls": [...]}` (or `tool_call`, array, or single `{"name": ..., "arguments": ...}`)
/// from the assistant's text reply and converts it into the OpenAI assistant message shape `agent.rs` uses.
fn parse_tool_calls_reply(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Antigravity returned an empty response.".into());
    }
    let parsed = extract_json_value(trimmed)
        .ok_or_else(|| format!("Antigravity did not return valid JSON tool calls: {}", trimmed.chars().take(200).collect::<String>()))?;

    let list: Vec<Value> = if let Some(arr) = parsed["tool_calls"].as_array() {
        arr.clone()
    } else if let Some(single) = parsed.get("tool_call").filter(|v| v.is_object()) {
        vec![single.clone()]
    } else if let Some(arr) = parsed.as_array() {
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

fn extract_json_value(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text)
        && (v.is_object() || v.is_array())
    {
        return Some(v);
    }
    // Strip ```json ... ``` fenced block if the model wrapped its answer.
    if let Some(start) = text.find("```") {
        let after_fence = &text[start + 3..];
        let body = after_fence.split_once('\n').map_or(after_fence, |(_, rest)| rest);
        if let Some(end) = body.rfind("```")
            && let Ok(v) = serde_json::from_str::<Value>(body[..end].trim())
            && (v.is_object() || v.is_array())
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

        let wrapped = r#"{"tool_call":{"name":"reload","arguments":{"finish":true}}}"#;
        let msg = parse_tool_calls_reply(wrapped).unwrap();
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "reload");
    }

    #[test]
    fn splits_legacy_model_effort_suffixes() {
        assert_eq!(split_model_effort("gemini-4-hydrogen-low"), Some(("gemini-4-hydrogen", "low")));
        assert_eq!(split_model_effort("gemini-4-neon-xhigh"), Some(("gemini-4-neon", "xhigh")));
        assert_eq!(split_model_effort("gemini-4-hydrogen"), None);
    }

    #[test]
    fn compact_tool_formatting_is_significantly_smaller_than_raw_schema() {
        let tools = agent::tools(&["Personal".into(), "Work".into()]);
        let raw_len = tools.to_string().len();
        let compact = format_compact_tools(&tools);
        assert!(compact.contains("- navigate(url: string"));
        assert!(compact.contains("direction: down|up|top|bottom"));
        assert!(compact.len() * 2 < raw_len, "compact {} vs raw {}", compact.len(), raw_len);
    }

    #[cfg(unix)]
    #[test]
    fn acp_client_authenticates_reuses_session_and_denies_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("voice-browser-mock-acp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-agy");
        fs::write(
            &script,
            r#"#!/usr/bin/env python3
import sys, json, os

assert sys.argv[1:] == ["acp"], f"bad args: {sys.argv}"
assert os.environ.get("AGY_CLI_DISABLE_AUTO_UPDATE") == "true"
authed = False
new_count = 0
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
                "agentInfo": {"name": "Mock ACP", "version": "1.5.22"},
                "authMethods": [{"id": "oauth-personal", "name": "Google"}],
                "agentCapabilities": {"_meta": {"antigravity": {"systemPrompt": {"append": True}}}}
            }
        }), flush=True)
    elif m == "authenticate":
        assert msg["params"]["methodId"] == "oauth-personal"
        authed = True
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif m == "session/new":
        if not authed:
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32000, "message": "Authentication required"}}), flush=True)
            continue
        new_count += 1
        assert msg["params"]["mcpServers"] == []
        assert "append" in msg["params"]["_meta"]["antigravity"]["systemPrompt"]
        print(json.dumps({
            "jsonrpc": "2.0", "id": rid,
            "result": {"sessionId": f"sess-{new_count}", "models": {"currentModelId": "gemini-4-neon-high"}}
        }), flush=True)
    elif m == "session/set_model":
        assert msg["params"]["modelId"] == "gemini-4-hydrogen-low"
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif m == "session/prompt":
        prompt_text = msg["params"]["prompt"][0]["text"]
        if new_count == 1 and "Tools:" in prompt_text:
            # Step 1: send permission request and verify cancellation before completing turn.
            print(json.dumps({
                "jsonrpc": "2.0", "id": 99, "method": "session/request_permission",
                "params": {"sessionId": "sess-1", "toolCall": {"toolCallId": "t1"}}
            }), flush=True)
            perm_reply = json.loads(sys.stdin.readline())
            assert perm_reply["id"] == 99
            assert perm_reply["result"]["outcome"]["outcome"] == "cancelled"
            reply = json.dumps({"tool_calls": [{"name": "click", "arguments": {"index": 2, "finish": False}}]})
        else:
            # Step 2 must reuse sess-1 and only send incremental delta (no full Tools: block or echoed assistant turn).
            assert msg["params"]["sessionId"] == "sess-1", f"expected reused session, got {msg['params']['sessionId']}"
            assert "Tools:" not in prompt_text, "delta turn must not resend full tool list"
            assert "ASSISTANT:" not in prompt_text, "delta turn must not echo own assistant turn"
            assert "TOOL RESULT (click): clicked" in prompt_text
            reply = json.dumps({"tool_calls": [{"name": "done", "arguments": {"summary": f"sessions={new_count}"}}]})
        print(json.dumps({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": msg["params"]["sessionId"], "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}}}
        }), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}), flush=True)
    elif m == "session/close":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut proc = AcpProcess::spawn(&script, dir.join("cwd"), None).unwrap();
        assert!(proc.supports_system_prompt_append);
        let tools = agent::tools(&["Personal".into(), "Work".into()]);
        let mut messages = vec![
            json!({"role": "system", "content": "You are a browser assistant."}),
            json!({"role": "user", "content": "Click button 2"}),
        ];
        let msg = proc.chat_turn("gemini-4-hydrogen-low", &messages, &tools, None).unwrap();
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "click");

        // Step 2 extends messages: must reuse sess-1 with zero extra `session/new` calls.
        messages.push(msg);
        messages.push(json!({"role": "tool", "tool_call_id": "call_1", "content": "clicked \"Submit\""}));
        messages.push(json!({"role": "user", "content": "Page now: done"}));
        let msg2 = proc.chat_turn("gemini-4-hydrogen-low", &messages, &tools, None).unwrap();
        assert_eq!(msg2["tool_calls"][0]["function"]["name"], "done");
        let args2: Value = serde_json::from_str(msg2["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args2["summary"], "sessions=1");

        drop(proc);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn acp_cancels_in_flight_prompt_immediately() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("voice-browser-mock-acp-cancel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-agy-cancel");
        fs::write(
            &script,
            r#"#!/usr/bin/env python3
import sys, json

pending_prompt_id = None
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess-c", "models": {"currentModelId": "gemini-4-hydrogen-low"}}}), flush=True)
    elif m == "session/prompt":
        pending_prompt_id = rid
    elif m == "session/cancel":
        if pending_prompt_id is not None:
            print(json.dumps({"jsonrpc": "2.0", "id": pending_prompt_id, "result": {"stopReason": "cancelled"}}), flush=True)
            pending_prompt_id = None
    elif m == "session/close":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut proc = AcpProcess::spawn(&script, dir.join("cwd"), None).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            c2.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let res = proc.chat_turn("gemini-4-hydrogen-low", &[json!({"role": "user", "content": "slow"})], &json!([]), Some(&cancel));
        assert!(res.is_err());
        assert!(started.elapsed() < Duration::from_secs(2), "cancel should abort quickly");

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

        let mut proc = AcpProcess::spawn(&script, dir.join("cwd"), None).unwrap();
        let messages = vec![json!({"role": "user", "content": "Go back"})];

        // Turn 1: `session/set_model` rejects combined ID, falls back to `configOptions` (`llm_model` + updated `thinking_v2`).
        let msg = proc.chat_turn("gemini-4-neon-high", &messages, &agent::tools(&["Personal".into()]), None).unwrap();
        let args: Value = serde_json::from_str(msg["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["selected"], json!([["config", "llm_model", "gemini-4-neon"], ["config", "thinking_v2", "high"]]));

        // Turn 2 (same messages, not extending): opens a fresh session; `configOptions` has no `model` option,
        // falls back to `session/set_model` with base family + `effort` config option.
        let msg2 = proc.chat_turn("gemini-4-neon-high", &messages, &agent::tools(&["Personal".into()]), None).unwrap();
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
