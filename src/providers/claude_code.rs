//! Local Claude Code CLI (`claude`): non-interactive browser-control chat backend using the user's
//! locally installed and authenticated `claude` CLI.
//!
//! Runs `claude -p --output-format json --no-session-persistence --tools "" --strict-mcp-config
//! --disable-slash-commands` in an isolated scratch cwd so host filesystem, shell, and MCP tools
//! are completely disabled and Claude Code acts strictly as a stateless browser-action planner
//! returning JSON `tool_calls`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use super::{Chat, ChatProvider, Model, Provider};
use crate::config::{self, Config};
use crate::i18n::{tkey, tr, tr_with};

const DEFAULT_CHAT_MODEL: &str = "haiku";
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_STDERR_BYTES: usize = 4096;

pub const PROVIDER: Provider = Provider {
    id: "claude_code",
    name: "Claude Code",
    // Uses your signed-in `claude` CLI account; no API key required. `CLAUDE_BIN` overrides the binary path.
    settings: &[],
    chat: Some(Chat {
        default_model: DEFAULT_CHAT_MODEL,
        models: &[
            Model { id: DEFAULT_CHAT_MODEL, name: "Claude Haiku", note: tkey("providers.note.claude_haiku") },
            Model { id: "sonnet", name: "Claude Sonnet", note: tkey("providers.note.claude_sonnet") },
            Model { id: "opus", name: "Claude Opus", note: tkey("providers.note.claude_opus") },
        ],
        build: |config| Ok(Box::new(ClaudeCodeChat { binary: resolve_binary(config)?, cwd: config::dir().join("claude-code-cwd") })),
    }),
    speech: None,
};

fn resolve_binary(config: &Config) -> Result<PathBuf, String> {
    let system_fallbacks = [PathBuf::from("/opt/homebrew/bin/claude"), PathBuf::from("/usr/local/bin/claude")];
    resolve_binary_with(
        std::env::var("CLAUDE_BIN").ok().as_deref(),
        config.setting(PROVIDER.id, "binary"),
        std::env::var_os("PATH").as_deref(),
        dirs::home_dir().as_deref(),
        &system_fallbacks,
    )
}

fn resolve_binary_with(
    env_bin: Option<&str>,
    configured: &str,
    path_os: Option<&OsStr>,
    home: Option<&Path>,
    system_fallbacks: &[PathBuf],
) -> Result<PathBuf, String> {
    if let Some(p) = env_bin.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let configured = configured.trim();
    if !configured.is_empty() {
        return Ok(PathBuf::from(configured));
    }
    if let Some(found) = find_claude_on_system(path_os, home, system_fallbacks) {
        return Ok(found);
    }
    Err(tr("providers.claude_code.not_installed").into())
}

fn find_claude_on_system(path_os: Option<&OsStr>, home: Option<&Path>, system_fallbacks: &[PathBuf]) -> Option<PathBuf> {
    if let Some(path_os) = path_os {
        for dir in std::env::split_paths(path_os) {
            let candidate = dir.join("claude");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let mut candidates = Vec::new();
    if let Some(home) = home {
        candidates.push(home.join(".local/bin/claude"));
        candidates.push(home.join(".local/share/mise/shims/claude"));
        candidates.push(home.join(".claude/local/claude"));
    }
    candidates.extend(system_fallbacks.iter().cloned());
    candidates.into_iter().find(|p| p.is_file())
}

// ── Subprocess execution ─────────────────────────────────────────────────────

struct ClaudeCodeChat {
    binary: PathBuf,
    cwd: PathBuf,
}

impl ChatProvider for ClaudeCodeChat {
    fn chat(&self, model: &str, messages: &[Value], tools: &Value) -> Result<Value, String> {
        self.run_chat(model, messages, tools, None)
    }

    fn chat_cancellable(&self, model: &str, messages: &[Value], tools: &Value, cancel: &AtomicBool) -> Result<Value, String> {
        self.run_chat(model, messages, tools, Some(cancel))
    }
}

impl ClaudeCodeChat {
    fn run_chat(&self, model: &str, messages: &[Value], tools: &Value, cancel: Option<&AtomicBool>) -> Result<Value, String> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("cancelled".into());
        }
        let (system_prompt, prompt_text) = format_prompt(messages, tools);
        fs::create_dir_all(&self.cwd)
            .map_err(|e| tr_with("providers.claude_code.spawn_failed", &[("path", &self.cwd.display()), ("error", &e)]))?;

        let mut cmd = Command::new(&self.binary);
        cmd.arg("-p")
            .args(["--output-format", "json"])
            .arg("--no-session-persistence")
            .args(["--tools", ""])
            .arg("--strict-mcp-config")
            .arg("--disable-slash-commands")
            .current_dir(&self.cwd)
            // Avoid nested-session refusal when Hail is launched from inside a Claude Code terminal.
            .env_remove("CLAUDECODE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let model = model.trim();
        if !model.is_empty() {
            cmd.args(["--model", model]);
        }
        if !system_prompt.is_empty() {
            cmd.args(["--system-prompt", &system_prompt]);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| tr_with("providers.claude_code.spawn_failed", &[("path", &self.binary.display()), ("error", &e)]))?;

        // Write prompt and drain both pipes on worker threads so the caller can poll `cancel` and
        // kill the child immediately without deadlocking on pipe buffers.
        let stdin_writer = child.stdin.take().map(|mut stdin| {
            std::thread::spawn(move || {
                let _ = stdin.write_all(prompt_text.as_bytes());
                let _ = stdin.flush();
            })
        });
        let stderr_reader = child.stderr.take().map(|err_pipe| std::thread::spawn(move || read_capped(err_pipe, MAX_STDERR_BYTES)));
        let stdout_reader = child.stdout.take().map(|out_pipe| std::thread::spawn(move || read_capped(out_pipe, MAX_OUTPUT_BYTES)));

        let status = loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdin_writer {
                    let _ = h.join();
                }
                if let Some(h) = stdout_reader {
                    let _ = h.join();
                }
                if let Some(h) = stderr_reader {
                    let _ = h.join();
                }
                return Err("cancelled".into());
            }
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => std::thread::sleep(Duration::from_millis(35)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdin_writer {
                        let _ = h.join();
                    }
                    if let Some(h) = stdout_reader {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_reader {
                        let _ = h.join();
                    }
                    return Err(tr_with("providers.claude_code.cli_error", &[("error", &e)]));
                }
            }
        };

        if let Some(h) = stdin_writer {
            let _ = h.join();
        }
        let stdout_text = stdout_reader.and_then(|h| h.join().ok()).unwrap_or_default();
        let stderr_text = stderr_reader.and_then(|h| h.join().ok()).unwrap_or_default();

        handle_cli_output(status.success(), status.code(), &stdout_text, &stderr_text)
    }
}

/// Reads all bytes from `reader` (so the child never blocks on a full pipe), retaining up to
/// `limit` bytes as UTF-8.
fn read_capped<R: Read>(mut reader: R, limit: usize) -> String {
    let mut kept = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < limit {
                    let take = n.min(limit - kept.len());
                    kept.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn handle_cli_output(success: bool, exit_code: Option<i32>, stdout: &str, stderr: &str) -> Result<Value, String> {
    let stderr_trimmed = stderr.trim();
    if let Some(envelope) = parse_cli_envelope(stdout) {
        let is_error = envelope["is_error"].as_bool() == Some(true)
            || envelope["subtype"].as_str().is_some_and(|s| s.starts_with("error"))
            || !success;
        if is_error {
            let detail = extract_envelope_error(&envelope, stderr_trimmed, exit_code);
            if envelope["api_error_status"].as_u64() == Some(401)
                || envelope["api_error"].as_str() == Some("no_credential")
                || is_sign_in_error(&detail)
                || is_sign_in_error(stderr_trimmed)
            {
                return Err(tr("providers.claude_code.not_signed_in").into());
            }
            return Err(tr_with("providers.claude_code.cli_error", &[("error", &detail)]));
        }
        let result_text = envelope["result"].as_str().unwrap_or("");
        return parse_tool_calls_reply(result_text);
    }

    if !success {
        let detail = if !stderr_trimmed.is_empty() {
            stderr_trimmed.to_owned()
        } else if !stdout.trim().is_empty() {
            stdout.trim().chars().take(300).collect()
        } else {
            exit_code.map_or_else(|| "terminated by signal".to_owned(), |c| format!("exit code {c}"))
        };
        if is_sign_in_error(&detail) {
            return Err(tr("providers.claude_code.not_signed_in").into());
        }
        return Err(tr_with("providers.claude_code.cli_error", &[("error", &detail)]));
    }

    parse_tool_calls_reply(stdout)
}

fn parse_cli_envelope(stdout: &str) -> Option<Value> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() && is_envelope(&v) {
            return Some(v);
        }
        if let Some(arr) = v.as_array()
            && let Some(res) = arr.iter().rev().find(|item| item.is_object() && item["type"].as_str() == Some("result"))
        {
            return Some(res.clone());
        }
    }
    // Tolerate non-JSON preamble or diagnostic lines before/after the JSON result line.
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v.is_object()
            && is_envelope(&v)
        {
            return Some(v);
        }
    }
    None
}

fn is_envelope(v: &Value) -> bool {
    v["type"].as_str() == Some("result") || v.get("is_error").is_some() || v.get("result").is_some()
}

fn extract_envelope_error(envelope: &Value, stderr_trimmed: &str, exit_code: Option<i32>) -> String {
    if let Some(msg) = envelope["result"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return msg.to_owned();
    }
    if let Some(errs) = envelope["errors"].as_array() {
        let joined: Vec<&str> = errs.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).collect();
        if !joined.is_empty() {
            return joined.join("; ");
        }
    }
    if let Some(msg) = envelope["error"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return msg.to_owned();
    }
    if let Some(msg) = envelope["api_error"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return msg.to_owned();
    }
    if !stderr_trimmed.is_empty() {
        return stderr_trimmed.to_owned();
    }
    exit_code.map_or_else(|| "unknown error".to_owned(), |c| format!("exit code {c}"))
}

fn is_sign_in_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("please run /login")
        || lower.contains("claude auth login")
        || lower.contains("not signed in")
        || lower.contains("unauthenticated")
        || lower.contains("not authenticated")
        || lower.contains("authentication_error")
        || lower.contains("invalid api key")
        || lower.contains("invalid x-api-key")
        || lower.contains("oauth token has expired")
        || lower.contains("login required")
}

// ── Prompt formatting & JSON tool-call extraction ────────────────────────────

fn format_prompt(messages: &[Value], tools: &Value) -> (String, String) {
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

    let planner_rule = "IMPORTANT: You are acting as a stateless browser-action planner. NEVER use any local coding, filesystem, shell, browser, or MCP tools. Reply ONLY with a single raw JSON object.";
    let system_prompt = if system_parts.is_empty() {
        planner_rule.to_owned()
    } else {
        format!("{}\n\n{planner_rule}", system_parts.join("\n\n"))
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

    (system_prompt, prompt)
}

/// Extracts `{"tool_calls": [...]}` (or a single `{"name": ..., "arguments": ...}`) from the
/// assistant's text reply and converts it into the OpenAI assistant message shape `agent.rs` uses.
fn parse_tool_calls_reply(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(tr("providers.claude_code.empty_response").into());
    }
    let parsed = extract_json_object(trimmed).ok_or_else(|| {
        let snippet: String = trimmed.chars().take(200).collect();
        tr_with("providers.claude_code.invalid_json", &[("snippet", &snippet)])
    })?;

    let list: Vec<Value> = if let Some(arr) = parsed["tool_calls"].as_array() {
        arr.clone()
    } else if parsed.get("name").and_then(Value::as_str).is_some() {
        vec![parsed]
    } else {
        let snippet: String = parsed.to_string().chars().take(200).collect();
        return Err(tr_with("providers.claude_code.invalid_json", &[("snippet", &snippet)]));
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
        return Err(tr("providers.claude_code.no_action").into());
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

    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("voice-browser-claude-code-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolves_binary_precedence_and_common_install_locations() {
        let dir = scratch_dir("resolve");
        let path_bin = dir.join("path-bin");
        let home = dir.join("home");
        let mise = home.join(".local/share/mise/shims");
        let local_bin = home.join(".local/bin");
        let fallback_bin = dir.join("homebrew/bin");
        fs::create_dir_all(&path_bin).unwrap();
        fs::create_dir_all(&mise).unwrap();
        fs::create_dir_all(&local_bin).unwrap();
        fs::create_dir_all(&fallback_bin).unwrap();

        // 1. CLAUDE_BIN wins over everything.
        let chosen = resolve_binary_with(Some(" /custom/claude "), "/saved/claude", Some(path_bin.as_os_str()), Some(&home), &[]).unwrap();
        assert_eq!(chosen, PathBuf::from("/custom/claude"));

        // 2. Saved config setting wins over PATH and install dirs.
        let chosen = resolve_binary_with(Some("   "), " /saved/claude ", Some(path_bin.as_os_str()), Some(&home), &[]).unwrap();
        assert_eq!(chosen, PathBuf::from("/saved/claude"));

        // 3. Missing everywhere returns localized error.
        crate::i18n::apply("en");
        let err_en = resolve_binary_with(None, "", Some(path_bin.as_os_str()), Some(&home), &[fallback_bin.join("claude")]).unwrap_err();
        assert!(err_en.contains("CLAUDE_BIN"), "unexpected EN error: {err_en}");
        crate::i18n::apply("pt");
        let err_pt = resolve_binary_with(None, "", Some(path_bin.as_os_str()), Some(&home), &[fallback_bin.join("claude")]).unwrap_err();
        assert!(err_pt.contains("não encontrado"), "unexpected PT error: {err_pt}");
        crate::i18n::apply("en");

        // 4. System fallback location (e.g. /opt/homebrew/bin/claude).
        let hb_claude = fallback_bin.join("claude");
        fs::write(&hb_claude, "#!/bin/sh\n").unwrap();
        let chosen = resolve_binary_with(None, "", Some(path_bin.as_os_str()), Some(&home), std::slice::from_ref(&hb_claude)).unwrap();
        assert_eq!(chosen, hb_claude);

        // 5. Home install locations (~/.local/share/mise/shims/claude, ~/.local/bin/claude).
        let mise_claude = mise.join("claude");
        fs::write(&mise_claude, "#!/bin/sh\n").unwrap();
        let chosen = resolve_binary_with(None, "", Some(path_bin.as_os_str()), Some(&home), std::slice::from_ref(&hb_claude)).unwrap();
        assert_eq!(chosen, mise_claude);

        let local_claude = local_bin.join("claude");
        fs::write(&local_claude, "#!/bin/sh\n").unwrap();
        let chosen = resolve_binary_with(None, "", Some(path_bin.as_os_str()), Some(&home), std::slice::from_ref(&hb_claude)).unwrap();
        assert_eq!(chosen, local_claude);

        // 6. PATH beats home install locations.
        let path_claude = path_bin.join("claude");
        fs::write(&path_claude, "#!/bin/sh\n").unwrap();
        let chosen = resolve_binary_with(None, "", Some(path_bin.as_os_str()), Some(&home), std::slice::from_ref(&hb_claude)).unwrap();
        assert_eq!(chosen, path_claude);

        let _ = fs::remove_dir_all(&dir);
    }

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
    fn handles_json_envelope_success_auth_error_and_invalid_reply() {
        crate::i18n::apply("en");

        // Normal envelope with non-JSON preamble line.
        let ok_out = "warning: something\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"{\\\"tool_calls\\\":[{\\\"name\\\":\\\"click\\\",\\\"arguments\\\":{\\\"index\\\":4,\\\"finish\\\":true}}]}\"}\n";
        let msg = handle_cli_output(true, Some(0), ok_out, "").unwrap();
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "click");

        // Auth error in JSON envelope (exact shape emitted by `claude -p --output-format json`).
        let auth_out = r#"{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login"}"#;
        let err = handle_cli_output(false, Some(1), auth_out, "").unwrap_err();
        assert!(err.contains("claude auth login"), "expected sign-in guidance, got: {err}");

        crate::i18n::apply("pt");
        let err_pt = handle_cli_output(false, Some(1), auth_out, "").unwrap_err();
        assert!(err_pt.contains("Faça login"), "expected PT sign-in guidance, got: {err_pt}");
        crate::i18n::apply("en");

        // Auth error identified solely by Claude Code's `api_error: "no_credential"` field.
        let no_cred = r#"{"type":"result","subtype":"success","is_error":true,"api_error":"no_credential","result":""}"#;
        let err = handle_cli_output(false, Some(1), no_cred, "").unwrap_err();
        assert!(err.contains("claude auth login"), "expected sign-in guidance for no_credential, got: {err}");

        // Non-auth CLI error surfaces the error message.
        let model_err = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":404,"result":"There's an issue with the selected model (bad-model)."}"#;
        let err = handle_cli_output(false, Some(1), model_err, "").unwrap_err();
        assert!(err.contains("bad-model"), "expected model error detail, got: {err}");

        // Empty or non-JSON assistant result returns a clear error.
        let empty = r#"{"type":"result","subtype":"success","is_error":false,"result":"   "}"#;
        assert!(handle_cli_output(true, Some(0), empty, "").is_err());

        let prose = r#"{"type":"result","subtype":"success","is_error":false,"result":"I cannot do that."}"#;
        assert!(handle_cli_output(true, Some(0), prose, "").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn invokes_claude_in_isolated_cwd_with_tools_disabled_and_parses_tool_calls() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("mock-cli");
        let scratch_cwd = dir.join("isolated-cwd");
        let script = dir.join("mock-claude");
        fs::write(
            &script,
            r#"#!/usr/bin/env python3
import os, sys, json

args = sys.argv[1:]
assert "-p" in args, f"missing -p: {args}"
assert "--no-session-persistence" in args, f"missing --no-session-persistence: {args}"
assert "--strict-mcp-config" in args, f"missing --strict-mcp-config: {args}"
assert "--disable-slash-commands" in args, f"missing --disable-slash-commands: {args}"
assert "CLAUDECODE" not in os.environ, "CLAUDECODE must be cleared"

def opt(flag):
    i = args.index(flag)
    return args[i + 1]

assert opt("--output-format") == "json"
assert opt("--tools") == ""
assert opt("--model") == "sonnet"
assert "browser-action planner" in opt("--system-prompt")
assert os.path.basename(os.getcwd()) == "isolated-cwd", f"unexpected cwd: {os.getcwd()}"

prompt = sys.stdin.read()
assert "Click button 2" in prompt, f"prompt missing user turn: {prompt}"
assert "Available browser tools:" in prompt

print(json.dumps({
    "type": "result",
    "subtype": "success",
    "is_error": False,
    "result": json.dumps({"tool_calls": [{"name": "click", "arguments": {"index": 2, "finish": True}}]}),
}), flush=True)
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let client = ClaudeCodeChat { binary: script, cwd: scratch_cwd };
        let messages = vec![
            json!({"role": "system", "content": "You are a browser assistant."}),
            json!({"role": "user", "content": "Click button 2"}),
        ];
        let msg = client.chat("sonnet", &messages, &agent::tools(&[])).unwrap();
        assert_eq!(msg["role"], "assistant");
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "click");
        let args: Value = serde_json::from_str(msg["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["index"], 2);
        assert_eq!(args["finish"], true);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mock_cli_auth_failure_returns_localized_sign_in_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("mock-auth");
        let script = dir.join("mock-claude-unauth");
        fs::write(
            &script,
            r#"#!/usr/bin/env python3
import sys, json
print(json.dumps({
    "type": "result",
    "subtype": "success",
    "is_error": True,
    "result": "Not logged in · Please run /login",
}), flush=True)
sys.exit(1)
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        crate::i18n::apply("en");
        let client = ClaudeCodeChat { binary: script, cwd: dir.join("cwd") };
        let err = client.chat("haiku", &[json!({"role": "user", "content": "scroll down"})], &agent::tools(&[])).unwrap_err();
        assert!(err.contains("claude auth login"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats_multi_turn_conversation_with_tool_call_names_and_results() {
        let messages = vec![
            json!({"role": "system", "content": "System instructions."}),
            json!({"role": "user", "content": "Open news"}),
            json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "navigate", "arguments": "{\"url\":\"https://news.ycombinator.com\",\"finish\":false}"}
                }]
            }),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "Loaded Hacker News"}),
        ];
        let (system_prompt, prompt) = format_prompt(&messages, &agent::tools(&[]));
        assert!(system_prompt.contains("System instructions."));
        assert!(system_prompt.contains("stateless browser-action planner"));
        assert!(prompt.contains("USER:\nOpen news"));
        assert!(prompt.contains("ASSISTANT TOOL CALLS:\nnavigate("));
        assert!(prompt.contains("TOOL RESULT (navigate): Loaded Hacker News"));
        assert!(prompt.contains("Available browser tools:"));
    }

    #[test]
    fn provider_is_registered_chat_only_with_curated_models() {
        let p = crate::providers::get("claude_code").expect("claude_code registered");
        assert_eq!(p.name, "Claude Code");
        assert!(p.settings.is_empty());
        assert!(p.speech.is_none());
        let chat = p.chat.as_ref().expect("claude_code has chat");
        assert_eq!(chat.default_model, "haiku");
        let ids: Vec<&str> = chat.models.iter().map(|m| m.id).collect();
        assert_eq!(ids, ["haiku", "sonnet", "opus"]);
    }

    #[test]
    #[ignore = "requires an authenticated local `claude` CLI"]
    fn live_cli_returns_valid_browser_tool_call() {
        let config = Config::default();
        let binary = resolve_binary(&config).expect("local claude binary installed");
        let dir = scratch_dir("live-cli");
        let client = ClaudeCodeChat { binary, cwd: dir.join("cwd") };
        let messages = vec![
            json!({"role": "system", "content": "You are the hands of a hands-free web browser. Finish in ONE response with finish=true."}),
            json!({"role": "user", "content": "Current page:\nURL: about:blank\nTitle: New Tab\nElements:\n(none)\n\nUser said: \"open Hacker News\""}),
        ];
        let msg = client.chat("haiku", &messages, &agent::tools(&[])).expect("live claude chat");
        assert_eq!(msg["role"], "assistant");
        let name = msg["tool_calls"][0]["function"]["name"].as_str().unwrap_or("");
        assert_eq!(name, "navigate", "unexpected tool call: {msg}");
        let _ = fs::remove_dir_all(&dir);
    }
}
