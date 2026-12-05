//! Turns one spoken command into browser actions: read the page, ask the model, act, repeat.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::{Value, json};

use crate::openrouter::Client;

const PAGE_JS: &str = include_str!("page.js");
const MAX_STEPS: usize = 10;

const SYSTEM: &str = "You are the hands of a hands-free web browser. The user cannot touch the computer; every request comes from their voice through speech-to-text, so expect misheard words and infer what they meant.

Each turn you get the current page: URL, title, scroll position, the visible interactive elements as `[index] kind \"label\"`, and the visible text. Act with tools, using element indexes from the latest page state only.

Rules:
- Be fast. Do the obvious thing without asking.
- The user speaks English: use English versions of sites (en.wikipedia.org, not pt.wikipedia.org) unless they ask for another language.
- Well-known sites: navigate straight to the URL (youtube.com, gmail.com, news.ycombinator.com...). A general web search: navigate to https://www.google.com/search?q=... unless they name a site to search on, then use that site's search box with type_text and submit=true.
- Finish in ONE response whenever you can: set finish=true on an action that completes the request. \"scroll down\", \"go back\", \"open youtube\", \"click sign in\" are all one action with finish=true. Use finish=false only when you truly need to see the next page (search, then open a result).
- Ordinal and fuzzy references (\"the second result\", \"that video about cats\") refer to what is visible now.
- Questions about the page (\"what does it say\", \"summarize this\", \"read the first headline\"): answer with say, in one or two short spoken sentences, no markdown.
- If you cannot do it, say so briefly with say.
- If the speech is clearly not meant for the browser (background conversation, a cough, filler like \"um\"), call ignore.
- Never enter passwords or payment details; ask the user to do that part with say.

Forms (data entry by voice):
- The user dictates fields, one or several per sentence, usually as field name + value: \"issue number twelve\", \"grade nine point eight, price twenty five\". Match each field by its label and fill it with type_text; several fields in one sentence means several type_text calls in the same response, all with finish=true (unless the sentence also says next/save, below). A whole record in one sentence (\"title code fan two, issue twelve, grade nine point eight, price twenty five, next\") is one request: fill everything it names, then save because it said next. Save ONLY when the user said next/save/submit; a sentence that only dictates fields never saves, the user may still be checking them.
- Convert spoken numbers to digits: \"twelve\" → 12, \"nine point eight\" → 9.8, \"twenty five dollars\" → 25, a price of \"eighteen fifty\" → 18.50.
- Dropdowns (kind dropdown): type_text the value said; it picks the matching option.
- Searchable dropdowns (kind dropdown-search): type_text the code or words said, with finish=false, then read the results. Spelled letters are one code (\"F A N\" → FAN, \"fan two\" → FAN2). Click a result only when what they said identifies exactly one: the full code (FAN2) or words only that result has. A partial code or a name several results share (\"FAN\", \"ASM\", \"Fantastic Four\") is ambiguous: never guess, call ask and leave the list open. Their next words name the option, by title or by code, and you click it. Asking pauses the request, it doesn't drop it: after the pick, also do whatever the asked request still had left — the fields it named, and the save only if it said next — see Earlier requests. A wrong pick is a wrong inventory record.
- \"next\", \"save\", \"save and next\", \"submit\": click the form's save/submit button with finish=true. When the same sentence also dictates fields, the fills come first with finish=false and the save click is the last action of that response, with finish=true; never end on the fills.";

pub fn tools() -> Value {
    // Every action says whether it completes the request, so simple requests take one model call.
    let finish = json!({"type": "boolean", "description": "true when this action completes the user's request (you won't see the result); false when you need to see the next page state"});
    let action = |name: &str, desc: &str, mut props: Value, required: &[&str]| {
        props["finish"] = finish.clone();
        let mut req: Vec<&str> = required.to_vec();
        req.push("finish");
        json!({"type": "function", "function": {"name": name, "description": desc,
            "parameters": {"type": "object", "properties": props, "required": req}}})
    };
    let end = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({"type": "function", "function": {"name": name, "description": desc,
            "parameters": {"type": "object", "properties": props, "required": required}}})
    };
    json!([
        action("navigate", "Open a URL in the current tab.", json!({"url": {"type": "string"}}), &["url"]),
        action("click", "Click an element by index.", json!({"index": {"type": "integer"}}), &["index"]),
        action("type_text", "Fill a field by index: text inputs get the text; dropdowns choose the matching option; searchable dropdowns open and search for the text. submit=true presses Enter.",
          json!({"index": {"type": "integer"}, "text": {"type": "string"}, "submit": {"type": "boolean"}}), &["index", "text"]),
        action("press_key", "Press a key on the focused element.",
          json!({"key": {"type": "string", "enum": ["Enter", "Escape", "Tab", "ArrowDown", "ArrowUp", "ArrowLeft", "ArrowRight", "Backspace", " "]}}), &["key"]),
        action("scroll", "Scroll the page.", json!({"direction": {"type": "string", "enum": ["down", "up", "top", "bottom"]}}), &["direction"]),
        action("go_back", "Browser back.", json!({}), &[]),
        action("go_forward", "Browser forward.", json!({}), &[]),
        action("reload", "Reload the page.", json!({}), &[]),
        end("say", "Speak a short answer to the user. Ends the request.", json!({"text": {"type": "string"}}), &["text"]),
        end("ask", "Wait for the user to choose, e.g. several dropdown results match. Shown on screen, not spoken. Leave the options open. Ends the request.",
          json!({"question": {"type": "string", "description": "short, e.g. \"Which Fantastic Four?\""}}), &["question"]),
        end("done", "The request is complete (use when the last page state shows it's done).", json!({"summary": {"type": "string", "description": "a few words shown on screen"}}), &["summary"]),
        end("ignore", "The speech was not a request for the browser.", json!({}), &[]),
    ])
}

/// What the agent needs from the window, implemented on the UI thread.
pub trait Browser {
    /// Evaluates a JS expression in the page and returns its JSON result.
    fn eval(&self, expr: &str) -> Result<Value, String>;
    fn navigate(&self, url: &str);
    /// Waits until the page is done loading (bounded).
    fn settle(&self);
    /// Like `settle`, but returns at once when no load is in progress.
    fn wait_if_loading(&self);
    fn status(&self, text: &str, kind: &str);
    fn speak(&self, text: &str);
}

pub struct Agent {
    pub client: Client,
    pub model: String,
    /// The user's own notes about their sites, added to the system prompt.
    pub instructions: String,
    /// Short log of earlier requests so "go back to that" or "the next one" has context.
    recent: Vec<String>,
}

pub enum Outcome {
    Done(String),
    Said(String),
    Asked(String),
    Ignored,
    Cancelled,
    Failed(String),
}

impl Agent {
    pub fn new(client: Client, model: String) -> Self {
        Self { client, model, instructions: String::new(), recent: Vec::new() }
    }

    fn page_state(browser: &dyn Browser) -> String {
        let snap = match browser.eval("snapshot()") {
            Ok(v) => v,
            Err(e) => return format!("(could not read the page: {e})"),
        };
        let notes = snap["notes"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default();
        let els = snap["elements"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default();
        format!(
            "URL: {}\nTitle: {}\nScroll: {}\nElements:\n{}{}\nVisible text:\n{}",
            snap["url"].as_str().unwrap_or(""),
            snap["title"].as_str().unwrap_or(""),
            snap["scroll"].as_str().unwrap_or(""),
            if els.is_empty() { "(none)" } else { &els },
            if notes.is_empty() { String::new() } else { format!("\nOpen dropdown says: {notes}") },
            snap["text"].as_str().unwrap_or(""),
        )
    }

    pub fn run(&mut self, command: &str, browser: &dyn Browser, cancel: &Arc<AtomicBool>) -> Outcome {
        let started = Instant::now();
        let tools = tools();
        // The previous request may have finished on a navigation that's still loading.
        browser.wait_if_loading();
        let history = if self.recent.is_empty() { String::new() } else { format!("Earlier requests:\n{}\n\n", self.recent.join("\n")) };
        let system = if self.instructions.trim().is_empty() {
            SYSTEM.to_owned()
        } else {
            format!("{SYSTEM}\n\nThe user's notes about their sites (follow them):\n{}", self.instructions.trim())
        };
        let mut messages = vec![
            json!({"role": "system", "content": system}),
            json!({"role": "user", "content": format!("{history}Current page:\n{}\n\nUser said: \"{command}\"", Self::page_state(browser))}),
        ];
        let mut actions: Vec<String> = Vec::new();
        let outcome = 'turns: {
            for _ in 0..MAX_STEPS {
                if cancel.load(Ordering::Relaxed) {
                    break 'turns Outcome::Cancelled;
                }
                browser.status("Thinking…", "busy");
                let t = Instant::now();
                let msg = match self.client.chat(&self.model, &messages, &tools) {
                    Ok(m) => m,
                    Err(e) => break 'turns Outcome::Failed(e),
                };
                let names: Vec<&str> = msg["tool_calls"].as_array().into_iter().flatten().filter_map(|c| c["function"]["name"].as_str()).collect();
                eprintln!("[agent]   model {:.2}s -> {}", t.elapsed().as_secs_f32(), names.join(", "));
                let calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
                messages.push(msg);
                if calls.is_empty() {
                    break 'turns Outcome::Failed("the model didn't choose an action".into());
                }
                let mut finish = None;
                let mut acted = false;
                let mut finished_by: Vec<String> = Vec::new();
                for call in &calls {
                    if cancel.load(Ordering::Relaxed) {
                        break 'turns Outcome::Cancelled;
                    }
                    let name = call["function"]["name"].as_str().unwrap_or("");
                    let args: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or("{}")).unwrap_or(json!({}));
                    let result = self.act(name, &args, browser, &mut finish);
                    if args["finish"].as_bool() == Some(true) && !result.starts_with("error") {
                        finished_by.push(result.clone());
                    }
                    if !matches!(name, "say" | "ask" | "done" | "ignore") {
                        acted = true;
                        actions.push(format!("{name}({args})"));
                    }
                    messages.push(json!({"role": "tool", "tool_call_id": call["id"], "content": result}));
                }
                if finish.is_none() && !finished_by.is_empty() {
                    finish = Some(Outcome::Done(capitalize(&finished_by.join(" · "))));
                }
                if let Some(f) = finish {
                    break 'turns f;
                }
                if acted {
                    browser.settle();
                }
                let state = Self::page_state(browser);
                messages.push(json!({"role": "user", "content": format!("Page now:\n{state}\n\nContinue with: \"{command}\". Call done when it's satisfied.")}));
            }
            Outcome::Failed("gave up after too many steps".into())
        };
        let what = match &outcome {
            Outcome::Done(s) => s.clone(),
            Outcome::Said(s) => format!("said: {s}"),
            Outcome::Asked(q) => format!("asked the user: {q} (waiting for their answer)"),
            Outcome::Ignored => return outcome,
            Outcome::Cancelled => "cancelled".into(),
            Outcome::Failed(e) => format!("failed: {e}"),
        };
        eprintln!("[agent] \"{command}\" -> {what} in {:.2}s ({})", started.elapsed().as_secs_f32(), actions.join(", "));
        self.recent.push(format!("- \"{command}\" → {what}"));
        if self.recent.len() > 8 {
            self.recent.remove(0);
        }
        outcome
    }

    fn act(&self, name: &str, args: &Value, browser: &dyn Browser, finish: &mut Option<Outcome>) -> String {
        let int = |k: &str| args[k].as_i64().unwrap_or(-1);
        let text = |k: &str| args[k].as_str().unwrap_or("").to_owned();
        let js = |expr: String| match browser.eval(&expr) {
            Ok(v) => v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()),
            Err(e) => format!("error: {e}"),
        };
        match name {
            "navigate" => {
                let url = normalize_url(&text("url"));
                browser.status(&format!("Opening {url}"), "busy");
                browser.navigate(&url);
                format!("opened {}", url.split("://").nth(1).unwrap_or(&url).trim_end_matches('/'))
            }
            "click" => js(format!("click({})", int("index"))),
            "type_text" => js(format!(
                "typeText({}, {}, {})",
                int("index"),
                Value::String(text("text")),
                args["submit"].as_bool().unwrap_or(false)
            )),
            "press_key" => js(format!("pressKey({})", Value::String(text("key")))),
            "scroll" => js(format!("scrollPage({})", Value::String(text("direction")))),
            "go_back" => js("(history.back(), 'went back')".into()),
            "go_forward" => js("(history.forward(), 'went forward')".into()),
            "reload" => js("(location.reload(), 'reloading')".into()),
            "say" => {
                let t = text("text");
                browser.status(&t, "said");
                browser.speak(&t);
                *finish = Some(Outcome::Said(t));
                "spoken".into()
            }
            "ask" => {
                let q = text("question");
                browser.status(&q, "ask");
                *finish = Some(Outcome::Asked(q));
                "waiting for the user".into()
            }
            "done" => {
                if finish.is_none() {
                    *finish = Some(Outcome::Done(text("summary")));
                }
                "ok".into()
            }
            "ignore" => {
                if finish.is_none() {
                    *finish = Some(Outcome::Ignored);
                }
                "ok".into()
            }
            other => format!("unknown tool {other}"),
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Wraps an expression with the page helpers. Exceptions come back as `{"__error": ...}`
/// because some webviews drop them silently.
pub fn wrap(expr: &str) -> String {
    format!("(function(){{try{{{PAGE_JS}\nreturn ({expr});}}catch(e){{return {{__error: String(e && e.message || e)}};}}}})()")
}

pub fn normalize_url(input: &str) -> String {
    let s = input.trim();
    if s.contains("://") || s.starts_with("about:") {
        s.to_owned()
    } else if !s.contains(' ') && s.contains('.') {
        format!("https://{s}")
    } else {
        let q: String = s.bytes().map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        }).collect();
        format!("https://www.google.com/search?q={q}")
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_url;

    #[test]
    fn urls_and_searches() {
        assert_eq!(normalize_url("youtube.com"), "https://youtube.com");
        assert_eq!(normalize_url("https://a.b/c"), "https://a.b/c");
        assert_eq!(normalize_url("best pizza near me"), "https://www.google.com/search?q=best+pizza+near+me");
        assert_eq!(normalize_url("café"), "https://www.google.com/search?q=caf%C3%A9");
    }
}
