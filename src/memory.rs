//! What the assistant keeps between requests and launches: past conversations (sessions), facts it
//! was asked to remember (memories) and procedures it was taught (skills). All of it is plain files
//! in the settings folder, readable only by you:
//!
//! ```text
//! sessions/<id>.json   one conversation each
//! memories.json        the remembered facts
//! skills/<name>.md     one skill each: a little front matter, then the steps
//! ```
//!
//! What reaches the model, and when (`Store::context`): memories on every request, since they're
//! short; the skill list, only the skills for the site you're on; a skill's steps only when the
//! request names the skill, or when the model asks for them (`use_skill`); a past session only when
//! you continue it, as its "Earlier requests". Nothing that looks like a password, a card number,
//! a one-time code or an API key is kept: memories and skills refuse it, and conversation lines
//! are redacted before they are written.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Requests a continued conversation hands back to the agent, like its own short log.
const RECENT: usize = 8;
/// A memory is one short fact, not a document.
const MEMORY_CHARS: usize = 300;
/// A conversation keeps its newest lines, like the panel.
const SESSION_LINES: usize = 500;
/// The steps a request took, as the agent's log of earlier requests shows them.
pub const STEPS_CHARS: usize = 400;

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// ── Types ────────────────────────────────────────────────────────────────────

/// One line of a conversation, as the panel shows it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Line {
    /// Seconds since the Unix epoch.
    pub at: i64,
    /// user, step, done, said, ask, error or note (`ui::Role`).
    pub role: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub voice: bool,
    /// The site the request was made on (requests only).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub site: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Session {
    /// When it started, in milliseconds since the epoch; also its file name.
    pub id: u64,
    pub lines: Vec<Line>,
}

impl Session {
    /// Its first request.
    pub fn title(&self) -> &str {
        self.lines.iter().find(|l| l.role == "user").map_or("Conversation", |l| l.text.as_str())
    }

    pub fn updated(&self) -> i64 {
        self.lines.last().map_or((self.id / 1000) as i64, |l| l.at)
    }

    pub fn site(&self) -> &str {
        self.lines.iter().find(|l| !l.site.is_empty()).map_or("", |l| l.site.as_str())
    }

    pub fn matches(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        q.is_empty() || self.lines.iter().any(|l| l.text.to_lowercase().contains(&q) || l.site.contains(&q))
    }

    /// Its requests and how each ended, in the agent's "Earlier requests" form.
    pub fn recent(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (i, l) in self.lines.iter().enumerate().filter(|(_, l)| l.role == "user") {
            let answer: Vec<&Line> = self.lines[i + 1..].iter().take_while(|r| r.role != "user").collect();
            let steps: Vec<&str> = answer.iter().filter(|r| r.role == "step").map(|r| r.text.as_str()).collect();
            let what = match answer.iter().find(|r| r.role != "step") {
                Some(r) if r.role == "said" => format!("said: {}", r.text),
                Some(r) if r.role == "ask" => format!("asked the user: {} (waiting for their answer)", r.text),
                Some(r) if r.role == "error" => format!("failed: {}", r.text),
                Some(r) => r.text.clone(),
                None => "no answer".into(),
            };
            out.push(format!("- \"{}\" → {}{what}", l.text, steps_prefix(&steps)));
        }
        let skip = out.len().saturating_sub(RECENT);
        out.split_off(skip)
    }
}

/// "Typed 12 into Issue · Clicked Save → ", what a request did before its last line, kept short.
pub fn steps_prefix(steps: &[&str]) -> String {
    if steps.is_empty() {
        return String::new();
    }
    let all = steps.join(" · ");
    let short: String = all.chars().take(STEPS_CHARS).collect();
    format!("{}{} → ", short, if short.len() < all.len() { "…" } else { "" })
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Memory {
    pub id: u64,
    pub text: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    /// When to use it, in a few words.
    pub when: String,
    /// The host it is for ("stock.example.com", "127.0.0.1:8765"), or empty for any site.
    pub site: String,
    /// The steps, in plain language.
    pub steps: String,
    pub enabled: bool,
}

impl Skill {
    fn file_name(&self) -> String {
        let slug: String = self.name.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
        let slug = slug.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
        format!("{}.md", if slug.is_empty() { "skill" } else { &slug })
    }

    /// The file: front matter, then the steps.
    pub fn to_markdown(&self) -> String {
        let one = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out = format!("---\nname: {}\nwhen: {}\n", one(&self.name), one(&self.when));
        if !self.site.is_empty() {
            out.push_str(&format!("site: {}\n", one(&self.site)));
        }
        if !self.enabled {
            out.push_str("enabled: false\n");
        }
        format!("{out}---\n{}\n", self.steps.trim())
    }

    pub fn from_markdown(s: &str) -> Option<Skill> {
        let rest = s.strip_prefix("---\n")?;
        let (head, steps) = rest.split_once("\n---")?;
        let mut skill = Skill { name: String::new(), when: String::new(), site: String::new(), steps: steps.trim().to_owned(), enabled: true };
        for line in head.lines() {
            let Some((k, v)) = line.split_once(':') else { continue };
            let v = v.trim().to_owned();
            match k.trim() {
                "name" => skill.name = v,
                "when" => skill.when = v,
                "site" => skill.site = v,
                "enabled" => skill.enabled = v != "false",
                _ => {}
            }
        }
        (!skill.name.is_empty()).then_some(skill)
    }

    /// Name, when and steps trimmed and checked for secrets and length; the site cut down to its host.
    fn checked(self) -> Result<Skill, String> {
        Ok(Skill { name: checked(&self.name, 60)?, when: checked(&self.when, 300)?, site: host_of(&self.site), steps: checked(&self.steps, 4000)?, enabled: self.enabled })
    }

    /// For this site: unscoped, or scoped to this host or a parent domain of it.
    fn for_site(&self, host: &str) -> bool {
        self.site.is_empty() || host == self.site || host.ends_with(&format!(".{}", self.site))
    }

    /// The request names it: every word of its name is in the request.
    fn named_in(&self, command: &str) -> bool {
        let said = words(command);
        let name = words(&self.name);
        !name.is_empty() && name.iter().all(|w| said.contains(w))
    }
}

/// "https://www.Stock.example.com/new?x" → "stock.example.com"; a bare host stays as it is.
pub fn host_of(url: &str) -> String {
    let rest = url.trim().split_once("://").map_or(url.trim(), |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.trim_start_matches("www.").to_lowercase()
}

/// Your answer to "Save the skill …?": Some(true) for a yes, Some(false) for a no, None when the
/// words are another request. Decided here, never by the model, so only you can confirm.
pub fn confirmation(text: &str) -> Option<bool> {
    // A short answer made only of these words; the first one says which way it goes.
    const YES: [&str; 10] = ["yes", "yeah", "yep", "yup", "sure", "ok", "okay", "confirm", "save", "delete"];
    const NO: [&str; 6] = ["no", "nope", "nah", "don", "dont", "cancel"];
    const FILLER: [&str; 14] = ["it", "that", "please", "do", "go", "ahead", "t", "thanks", "thank", "you", "keep", "not", "never", "mind"];
    let w = words(text);
    let first = w.first()?.as_str();
    if w.len() > 5 || !w.iter().all(|x| YES.contains(&x.as_str()) || NO.contains(&x.as_str()) || FILLER.contains(&x.as_str())) {
        return None;
    }
    if YES.contains(&first) && !w.iter().any(|x| NO.contains(&x.as_str()) || x == "not") {
        Some(true)
    } else if NO.contains(&first) {
        Some(false)
    } else {
        None
    }
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// A skill change waiting for your yes: the agent proposes it, only your answer applies it.
#[derive(Clone, Debug, PartialEq)]
pub enum Pending {
    Save(Skill),
    Delete(String),
}

// ── The store ────────────────────────────────────────────────────────────────

/// Sessions, memories and skills, loaded once and written through to their files. Without a
/// folder (tests, headless scenes) it lives in memory only.
#[derive(Default)]
pub struct Store {
    dir: Option<PathBuf>,
    pub sessions: Vec<Session>,
    pub memories: Vec<Memory>,
    pub skills: Vec<Skill>,
    /// The conversation new lines go to; None until the first line after a launch or New conversation.
    pub current: Option<u64>,
    pending: Option<Pending>,
    /// Earlier requests for the agent to take over on its next run (a new or continued conversation).
    resume: Option<Vec<String>>,
}

impl Store {
    pub fn open(dir: &Path) -> Store {
        let read = |p: PathBuf| std::fs::read_to_string(p).ok();
        let files = |sub: &str| std::fs::read_dir(dir.join(sub)).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
        let mut sessions: Vec<Session> = files("sessions").into_iter().filter(|p| p.extension().is_some_and(|e| e == "json")).filter_map(|p| serde_json::from_str(&read(p)?).ok()).collect();
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated()));
        let mut skills: Vec<Skill> = files("skills").into_iter().filter(|p| p.extension().is_some_and(|e| e == "md")).filter_map(|p| Skill::from_markdown(&read(p)?)).collect();
        skills.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        let memories = read(dir.join("memories.json")).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Store { dir: Some(dir.to_owned()), sessions, memories, skills, ..Store::default() }
    }

    /// The folder it keeps its files in (None in memory only).
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    fn write(&self, rel: &str, contents: &str) {
        let Some(dir) = &self.dir else { return };
        let path = dir.join(rel);
        if let Err(e) = write_private(&path, contents) {
            eprintln!("[memory] couldn't save {rel}: {e}");
        }
    }

    fn remove(&self, rel: &str) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(rel));
        }
    }

    // Sessions.

    /// Adds a line to the current conversation (starting one if needed), with secrets redacted.
    pub fn record(&mut self, role: &str, text: &str, voice: bool, site: &str) {
        let id = match self.current {
            Some(id) if self.sessions.iter().any(|s| s.id == id) => id,
            _ => {
                let id = (now() as u64 * 1000).max(self.sessions.iter().map(|s| s.id + 1).max().unwrap_or(0));
                self.sessions.insert(0, Session { id, lines: Vec::new() });
                self.current = Some(id);
                id
            }
        };
        let i = self.sessions.iter().position(|s| s.id == id).unwrap();
        let mut s = self.sessions.remove(i);
        s.lines.push(Line { at: now(), role: role.into(), text: redact(text), voice, site: site.into() });
        let extra = s.lines.len().saturating_sub(SESSION_LINES);
        s.lines.drain(..extra);
        self.write(&format!("sessions/{id}.json"), &serde_json::to_string(&s).unwrap_or_default());
        // Newest activity first.
        self.sessions.insert(0, s);
    }

    pub fn session(&self, id: u64) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    /// The next line starts a new conversation, and the agent forgets the earlier requests (and
    /// any skill change still waiting for a yes).
    pub fn new_conversation(&mut self) {
        self.current = None;
        self.resume = Some(Vec::new());
        self.pending = None;
    }

    /// New lines go to this conversation again, and the agent picks up its requests.
    pub fn continue_session(&mut self, id: u64) -> Option<Session> {
        let s = self.session(id)?.clone();
        self.current = Some(id);
        self.resume = Some(s.recent());
        Some(s)
    }

    pub fn delete_session(&mut self, id: u64) {
        self.sessions.retain(|s| s.id != id);
        self.remove(&format!("sessions/{id}.json"));
        if self.current == Some(id) {
            self.new_conversation();
        }
    }

    pub fn clear_sessions(&mut self) {
        for s in std::mem::take(&mut self.sessions) {
            self.remove(&format!("sessions/{}.json", s.id));
        }
        self.new_conversation();
    }

    pub fn take_resume(&mut self) -> Option<Vec<String>> {
        self.resume.take()
    }

    // Memories.

    fn save_memories(&self) {
        self.write("memories.json", &serde_json::to_string_pretty(&self.memories).unwrap_or_default());
    }

    /// Keeps a fact; refuses secrets and duplicates.
    pub fn remember(&mut self, text: &str) -> Result<String, String> {
        let text = checked(text, MEMORY_CHARS)?;
        if self.memories.iter().any(|m| m.text.eq_ignore_ascii_case(&text)) {
            return Ok(format!("already remembered: {text}"));
        }
        let id = self.memories.iter().map(|m| m.id).max().unwrap_or(0) + 1;
        self.memories.push(Memory { id, text: text.clone(), at: now() });
        self.save_memories();
        Ok(format!("remembered: {text}"))
    }

    pub fn forget(&mut self, id: u64) -> Result<String, String> {
        let i = self.memories.iter().position(|m| m.id == id).ok_or(format!("error: there is no memory {id}"))?;
        let m = self.memories.remove(i);
        self.save_memories();
        Ok(format!("forgot: {}", m.text))
    }

    /// Settings: you change what it remembers (same rules as the model); empty deletes it.
    pub fn edit_memory(&mut self, id: u64, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return self.forget(id).map(|_| ());
        }
        let text = checked(text, MEMORY_CHARS)?;
        let m = self.memories.iter_mut().find(|m| m.id == id).ok_or("error: that memory is gone")?;
        m.text = text;
        self.save_memories();
        Ok(())
    }

    // Skills.

    pub fn skill(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name.eq_ignore_ascii_case(name.trim()))
    }

    /// Checks a skill from the model and holds it until you say yes; returns the question to ask.
    pub fn propose_save(&mut self, skill: Skill) -> Result<String, String> {
        let skill = Skill { enabled: true, ..skill }.checked()?;
        self.same_file(&skill.name, &skill.name)?;
        let verb = if self.skill(&skill.name).is_some() { "Update" } else { "Save" };
        let site = if skill.site.is_empty() { String::new() } else { format!(" (on {})", skill.site) };
        let q = format!("{verb} the skill “{}”{site}? Use it for: {}. Steps: {} — say yes to save it, or no.", skill.name, skill.when, skill.steps.split_whitespace().collect::<Vec<_>>().join(" "));
        self.pending = Some(Pending::Save(skill));
        Ok(q)
    }

    pub fn propose_delete(&mut self, name: &str) -> Result<String, String> {
        let skill = self.skill(name).ok_or(format!("error: there is no skill “{name}”"))?;
        let q = format!("Delete the skill “{}”? Say yes to delete it, or no.", skill.name);
        self.pending = Some(Pending::Delete(skill.name.clone()));
        Ok(q)
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Your answer to the pending change: yes applies it, no drops it. Anything else drops it too.
    pub fn answer(&mut self, yes: bool) -> Option<String> {
        let p = self.pending.take()?;
        Some(match (p, yes) {
            (Pending::Save(s), true) => {
                let name = s.name.clone();
                let updated = self.put_skill(None, s);
                format!("{} the skill “{name}”", if updated { "Updated" } else { "Saved" })
            }
            (Pending::Delete(name), true) => {
                self.delete_skill(&name);
                format!("Deleted the skill “{name}”")
            }
            (Pending::Save(s), false) => format!("Didn't save the skill “{}”", s.name),
            (Pending::Delete(name), false) => format!("Kept the skill “{name}”"),
        })
    }

    /// Saves a skill, replacing the one named `old` (a rename in Settings) or of the same name.
    /// True when it replaced one.
    fn put_skill(&mut self, old: Option<&str>, skill: Skill) -> bool {
        let old = old.unwrap_or(&skill.name).to_owned();
        let replaced = match self.skills.iter().position(|s| s.name.eq_ignore_ascii_case(&old)) {
            Some(i) => {
                let gone = self.skills.remove(i);
                self.remove(&format!("skills/{}", gone.file_name()));
                true
            }
            None => false,
        };
        self.write(&format!("skills/{}", skill.file_name()), &skill.to_markdown());
        self.skills.push(skill);
        self.skills.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        replaced
    }

    /// Settings: you edit a skill directly (no confirmation; same secret rules).
    pub fn edit_skill(&mut self, old: &str, skill: Skill) -> Result<(), String> {
        let skill = skill.checked()?;
        if !skill.name.eq_ignore_ascii_case(old) && self.skill(&skill.name).is_some() {
            return Err(format!("error: there is already a skill “{}”", skill.name));
        }
        self.same_file(&skill.name, old)?;
        self.put_skill(Some(old), skill);
        Ok(())
    }

    /// Two names that make the same file ("Register comic", "register-comic") would overwrite
    /// each other's file; `replacing` is the skill this one takes the place of.
    fn same_file(&self, name: &str, replacing: &str) -> Result<(), String> {
        let file = Skill { name: name.into(), when: String::new(), site: String::new(), steps: String::new(), enabled: true }.file_name();
        match self.skills.iter().find(|s| s.file_name() == file && !s.name.eq_ignore_ascii_case(replacing)) {
            Some(s) => Err(format!("error: that name is too close to the skill “{}”; pick another", s.name)),
            None => Ok(()),
        }
    }

    /// Settings: turns a skill on or off.
    pub fn set_skill_enabled(&mut self, name: &str, enabled: bool) {
        if let Some(s) = self.skill(name).cloned() {
            self.put_skill(None, Skill { enabled, ..s });
        }
    }

    pub fn delete_skill(&mut self, name: &str) {
        if let Some(i) = self.skills.iter().position(|s| s.name.eq_ignore_ascii_case(name)) {
            let s = self.skills.remove(i);
            self.remove(&format!("skills/{}", s.file_name()));
        }
    }

    // What the model sees.

    /// The system prompt's memory part (what it remembers, your notes, the skills for this site),
    /// and the steps of the skill this request names, if any.
    pub fn context(&self, command: &str, host: &str, notes: &str) -> (String, Option<String>) {
        let mut out = String::new();
        if !self.memories.is_empty() {
            out.push_str("\n\nWhat you remember about the user (from earlier sessions; [id] for forget):\n");
            out.push_str(&self.memories.iter().map(|m| format!("[{}] {}", m.id, m.text)).collect::<Vec<_>>().join("\n"));
        }
        if !notes.trim().is_empty() {
            out.push_str(&format!("\n\nThe user's notes about their sites (follow them):\n{}", notes.trim()));
        }
        let here: Vec<&Skill> = self.skills.iter().filter(|s| s.enabled && s.for_site(host)).collect();
        if !here.is_empty() {
            out.push_str("\n\nSkills (saved procedures; when a request matches one, call use_skill with its name and follow its steps):\n");
            out.push_str(&here.iter().map(|s| format!("- \"{}\": {}", s.name, s.when)).collect::<Vec<_>>().join("\n"));
        }
        let picked = here.iter().filter(|s| s.named_in(command)).max_by_key(|s| words(&s.name).len());
        (out, picked.map(|s| format!("This request names the skill \"{}\". Its steps:\n{}", s.name, s.steps)))
    }

    /// `use_skill`: the steps of a skill the model picked.
    pub fn use_skill(&self, name: &str, host: &str) -> Result<String, String> {
        match self.skill(name) {
            Some(s) if !s.enabled => Err(format!("error: the skill “{}” is turned off", s.name)),
            Some(s) if !s.for_site(host) => Err(format!("error: the skill “{}” is for {}", s.name, s.site)),
            Some(s) => Ok(format!("Skill \"{}\" steps:\n{}", s.name, s.steps)),
            None => Err(format!("error: there is no skill “{name}”")),
        }
    }

    /// `list_skills`.
    pub fn list_skills(&self) -> String {
        if self.skills.is_empty() {
            return "no skills saved yet".into();
        }
        self.skills
            .iter()
            .map(|s| format!("- \"{}\": {}{}{}", s.name, s.when, if s.site.is_empty() { String::new() } else { format!(" (on {})", s.site) }, if s.enabled { "" } else { " (turned off)" }))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Writes a file only you can read, whole or not at all: a crash mid-write leaves the old file.
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder.create(parent)?;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    let mut f = file.open(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Trims text for the store, refusing secrets and overlong text.
fn checked(text: &str, max: usize) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("error: nothing to save".into());
    }
    if let Some(what) = secret(text) {
        return Err(format!("error: not saved, it looks like {what}. Passwords, card numbers, one-time codes and keys are never stored."));
    }
    if text.chars().count() > max {
        return Err(format!("error: too long (at most {max} characters)"));
    }
    Ok(text.to_owned())
}

// ── Secrets ──────────────────────────────────────────────────────────────────

const PASSWORD_WORDS: [&str; 6] = ["password", "passwd", "passcode", "passphrase", "senha", "contraseña"];
const CODE_WORDS: [&str; 9] = ["otp", "2fa", "pin", "cvv", "cvc", "one-time", "verification", "two-factor", "authenticator"];
/// "… code is 123456", but not a zip or area code.
const PLAIN_CODES: [&str; 4] = ["zip", "postal", "area", "country"];

/// What kind of secret the text holds, if any.
pub fn secret(text: &str) -> Option<&'static str> {
    find_secrets(text).first().map(|s| s.2)
}

/// The text with every secret replaced by a placeholder.
pub fn redact(text: &str) -> String {
    let mut out = text.to_owned();
    let mut spans = find_secrets(text);
    spans.sort_by_key(|s| std::cmp::Reverse(s.0));
    let mut last = usize::MAX;
    for (start, end, _) in spans {
        if end <= last {
            out.replace_range(start..end, "[removed]");
            last = start;
        }
    }
    out
}

/// Words with their byte ranges, edge punctuation trimmed.
fn spans(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        match (c.is_whitespace(), start) {
            (true, Some(s)) => {
                let w: &str = &text[s..i];
                let trimmed = w.trim_matches(|c: char| ",.;!?\"'()“”‘’".contains(c));
                if !trimmed.is_empty() {
                    let off = s + w.find(trimmed).unwrap_or(0);
                    out.push((off, off + trimmed.len(), trimmed));
                }
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    out
}

fn luhn(digits: &[u8]) -> bool {
    let sum: u32 = digits.iter().rev().enumerate().map(|(i, d)| {
        let d = (*d - b'0') as u32;
        if i % 2 == 1 { if d * 2 > 9 { d * 2 - 9 } else { d * 2 } } else { d }
    }).sum();
    sum % 10 == 0
}

/// Byte ranges of the secrets in `text`, and what each one is.
fn find_secrets(text: &str) -> Vec<(usize, usize, &'static str)> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    // Card numbers: 13–19 digits, maybe grouped by spaces or dashes, that pass the Luhn check.
    // ponytail: one greedy run per group of digits; a card glued to other digits ("4111… 12") is
    // missed, try every 13–19 digit window of the run if that shows up.
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_alphanumeric()) {
            let (start, mut end, mut j) = (i, i, i);
            let mut digits = Vec::new();
            while j < b.len() {
                if b[j].is_ascii_digit() {
                    digits.push(b[j]);
                    j += 1;
                    end = j;
                } else if matches!(b[j], b' ' | b'-') && b.get(j + 1).is_some_and(u8::is_ascii_digit) {
                    j += 1;
                } else {
                    break;
                }
            }
            if (13..=19).contains(&digits.len()) && luhn(&digits) {
                out.push((start, end, "a card number"));
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    let ws = spans(text);
    let lower: Vec<String> = ws.iter().map(|w| w.2.to_lowercase()).collect();
    let marker = |w: &str| matches!(w, "is" | "was" | "é" | "=" | ":" | "equals" | "to");
    // Passwords: the word, then a value after "is" / ":" / "=", or a word with a digit or symbol
    // right after it ("password hunter2"). "the saved password, then …" is no secret.
    for (k, w) in lower.iter().enumerate() {
        let Some(kw) = PASSWORD_WORDS.iter().find(|p| w.starts_with(*p)) else { continue };
        let tail = &w[kw.len()..];
        let value = if tail.starts_with(':') || tail.starts_with('=') {
            Some(k + 1)
        } else {
            lower[k + 1..].iter().take(3).position(|x| marker(x)).map(|p| k + p + 2).or_else(|| {
                let next = lower.get(k + 1)?;
                (next.chars().any(|c| c.is_ascii_digit()) || next.chars().any(|c| !c.is_alphanumeric() && c != '-')).then_some(k + 1)
            })
        };
        if let Some(v) = value.filter(|v| *v < ws.len()) {
            // To the end of the clause.
            let last = (v..ws.len()).find(|&x| text[ws[x].1..].starts_with([',', ';', '.'])).unwrap_or(ws.len() - 1);
            out.push((ws[v].0, ws[last].1, "a password"));
        }
    }
    // One-time codes and PINs: a 3–8 digit number in a sentence about codes.
    let digits = |w: &str| (3..=8).contains(&w.len()) && w.bytes().all(|c| c.is_ascii_digit());
    // "CVV: 123" and "Security code: 4821" are how a filled field reads in the conversation.
    let bare = |w: &str| w.trim_end_matches(':').to_owned();
    let plain = |k: usize| PLAIN_CODES.contains(&lower[k].as_str());
    let about_codes = lower.iter().map(|w| bare(w)).any(|w| CODE_WORDS.iter().any(|c| w == *c || w.starts_with(&format!("{c}-")))) || text.to_lowercase().contains("one time");
    for (k, w) in lower.iter().enumerate() {
        let code_is = (k >= 2 && marker(&lower[k - 1]) && lower[k - 2].starts_with("code") && !(k >= 3 && plain(k - 3)))
            || (k >= 1 && lower[k - 1].ends_with(':') && bare(&lower[k - 1]) == "code" && !(k >= 2 && plain(k - 2)));
        if digits(w) && (about_codes || code_is) {
            out.push((ws[k].0, ws[k].1, "a one-time code"));
        }
    }
    // API keys and tokens: a long run of letters and digits in mixed case, or a known key prefix.
    for (s, e, w) in &ws {
        let token = w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        let mixed = w.len() >= 24 && w.chars().any(|c| c.is_ascii_digit()) && w.chars().any(|c| c.is_ascii_lowercase()) && w.chars().any(|c| c.is_ascii_uppercase());
        let prefixed = w.len() >= 16 && ["sk-", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-", "AKIA"].iter().any(|p| w.starts_with(p));
        if token && (mixed || prefixed) {
            out.push((*s, *e, "a key or token"));
        }
    }
    out.sort_by_key(|s| s.0);
    out
}

// ── Dates ────────────────────────────────────────────────────────────────────

/// Local (year, month 1–12, day of month, day of year) of a Unix time.
pub fn local_date(t: i64) -> (i32, u32, u32, i32) {
    let tt = t as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r reads `tt` and writes only into `tm`, both valid for the call.
    unsafe { libc::localtime_r(&tt, &mut tm) };
    (tm.tm_year + 1900, tm.tm_mon as u32 + 1, tm.tm_mday as u32, tm.tm_yday)
}

/// "Today", "Yesterday", or "December 3" (with the year when it isn't this one).
pub fn day_label(t: i64, now: i64) -> String {
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let d = local_date(t);
    if d == local_date(now) {
        "Today".into()
    } else if d == local_date(now - 86_400) {
        "Yesterday".into()
    } else if d.0 == local_date(now).0 {
        format!("{} {}", MONTHS[d.1 as usize - 1], d.2)
    } else {
        format!("{} {}, {}", MONTHS[d.1 as usize - 1], d.2, d.0)
    }
}

/// "14:05", local time.
pub fn clock(t: i64) -> String {
    let tt = t as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: as in `local_date`.
    unsafe { libc::localtime_r(&tt, &mut tm) };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hail-memory-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn comic() -> Skill {
        Skill {
            name: "register comic".into(),
            when: "adding a comic to the stock form".into(),
            site: "127.0.0.1:8765".into(),
            steps: "1. Title code, issue, grade, price come in that order.\n2. Fill each field, then click Save & next.".into(),
            enabled: true,
        }
    }

    #[test]
    fn everything_survives_a_relaunch() {
        let dir = scratch("roundtrip");
        let mut s = Store::open(&dir);
        s.record("user", "open hacker news", true, "en.wikipedia.org");
        s.record("done", "Opened news.ycombinator.com", false, "");
        s.remember("I prefer results in Portuguese").unwrap();
        s.propose_save(comic()).unwrap();
        s.answer(true);
        let again = Store::open(&dir);
        assert_eq!(again.sessions, s.sessions);
        assert_eq!(again.sessions[0].title(), "open hacker news");
        assert_eq!(again.sessions[0].site(), "en.wikipedia.org");
        assert_eq!(again.memories[0].text, "I prefer results in Portuguese");
        assert_eq!(again.skills, vec![comic()]);
        assert!(dir.join("skills/register-comic.md").exists(), "one plain file per skill");
        let mode = std::fs::metadata(dir.join("memories.json")).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600, "readable only by you");
    }

    #[test]
    fn deleting_removes_the_files() {
        let dir = scratch("delete");
        let mut s = Store::open(&dir);
        s.record("user", "a", false, "");
        s.new_conversation();
        s.record("user", "b", false, "");
        assert_eq!(s.sessions.len(), 2);
        let b = s.sessions[0].id;
        s.delete_session(b);
        assert_eq!(Store::open(&dir).sessions.iter().map(Session::title).collect::<Vec<_>>(), ["a"]);
        assert_eq!(s.current, None, "deleting the current conversation starts a new one");
        s.clear_sessions();
        assert!(Store::open(&dir).sessions.is_empty());

        s.remember("x likes tea").unwrap();
        s.forget(1).unwrap();
        assert!(Store::open(&dir).memories.is_empty());
        s.propose_save(comic()).unwrap();
        s.answer(true);
        s.propose_delete("Register Comic").unwrap();
        assert_eq!(s.answer(true).as_deref(), Some("Deleted the skill “register comic”"));
        assert!(Store::open(&dir).skills.is_empty() && !dir.join("skills/register-comic.md").exists());
    }

    #[test]
    fn a_skill_waits_for_your_yes() {
        let mut s = Store::default();
        let q = s.propose_save(comic()).unwrap();
        assert!(q.starts_with("Save the skill “register comic” (on 127.0.0.1:8765)?"), "{q}");
        assert!(s.skills.is_empty(), "nothing saved before the answer");
        assert_eq!(s.answer(false).as_deref(), Some("Didn't save the skill “register comic”"));
        assert!(s.skills.is_empty() && !s.has_pending());
        s.propose_save(comic()).unwrap();
        s.answer(true);
        let q = s.propose_save(Skill { steps: "new steps".into(), ..comic() }).unwrap();
        assert!(q.starts_with("Update the skill"), "{q}");
        assert_eq!(s.answer(true).as_deref(), Some("Updated the skill “register comic”"));
        assert_eq!(s.skills.len(), 1);
        assert_eq!(s.skills[0].steps, "new steps");
    }

    #[test]
    fn secrets_are_refused_and_redacted() {
        let refused = [
            ("my card is 4111 1111 1111 1111", "a card number"),
            ("card 5500-0000-0000-0004 exp 12/28", "a card number"),
            ("my gmail password is hunter2", "a password"),
            ("password: correct horse battery staple", "a password"),
            ("my senha é abc123", "a password"),
            ("the verification code is 482913", "a one-time code"),
            ("my PIN is 4921", "a one-time code"),
            ("the code is 773311", "a one-time code"),
            ("my key is sk-or-v1-abcdef0123456789abcdef", "a key or token"),
            ("CVV: 123", "a one-time code"),
            ("Security code: 4821", "a one-time code"),
            ("Password: correct horse", "a password"),
        ];
        let mut s = Store::default();
        for (text, what) in refused {
            assert_eq!(secret(text), Some(what), "{text}");
            let e = s.remember(text).unwrap_err();
            assert!(e.contains(what) && e.contains("never stored"), "{e}");
        }
        assert!(s.memories.is_empty());
        for fine in [
            "I prefer results in Portuguese",
            "my work email is israel@example.com",
            "on the stock site, next means Save & next",
            "sign in with the saved password, then click Sign in",
            "title code fan, Fantastic Four 1998, issue 12",
            "my zip code is 90210",
            "price 1200 dollars, issue 300",
            "the model is deepseek/deepseek-v4.1-flash",
            "Zip code: 90210",
            "Issue: 300",
        ] {
            assert_eq!(secret(fine), None, "{fine}");
        }
        assert_eq!(redact("type 4111111111111111 in the card field"), "type [removed] in the card field");
        assert_eq!(redact("my password is hunter2, then sign in"), "my password is [removed], then sign in");
        let mut s = Store::default();
        s.record("user", "my code is 123456 for the one-time login", false, "");
        assert_eq!(s.sessions[0].lines[0].text, "my code is [removed] for the one-time login", "conversations are redacted too");
        assert!(s.propose_save(Skill { steps: "type the password hunter2".into(), ..comic() }).is_err(), "skills too");
        assert!(s.edit_memory(99, "pin 1234").is_err(), "and your own edits");
    }

    #[test]
    fn continuing_hands_the_requests_back_to_the_agent() {
        let mut s = Store::default();
        s.record("user", "open hacker news", true, "");
        s.record("step", "Typed “hacker news” into Search", false, "");
        s.record("done", "Opened news.ycombinator.com", false, "");
        s.record("user", "what is this page about?", true, "");
        s.record("said", "A tech news site.", false, "");
        s.record("user", "title code fan", true, "");
        s.record("ask", "Which Fantastic Four?", false, "");
        let id = s.sessions[0].id;
        s.new_conversation();
        assert_eq!(s.take_resume(), Some(Vec::new()), "a new conversation starts the agent fresh");
        assert_eq!(s.take_resume(), None, "once");
        s.continue_session(id).unwrap();
        assert_eq!(
            s.take_resume().unwrap(),
            [
                "- \"open hacker news\" → Typed “hacker news” into Search → Opened news.ycombinator.com",
                "- \"what is this page about?\" → said: A tech news site.",
                "- \"title code fan\" → asked the user: Which Fantastic Four? (waiting for their answer)",
            ]
        );
        s.record("user", "fan two", false, "");
        assert_eq!(s.sessions.len(), 1, "new lines go to the continued conversation");
        assert!(s.sessions[0].matches("FANTASTIC") && !s.sessions[0].matches("lisbon"));
    }

    #[test]
    fn context_has_memories_and_site_skills_and_a_body_only_when_named() {
        let mut s = Store::default();
        s.remember("I prefer results in Portuguese").unwrap();
        s.propose_save(comic()).unwrap();
        s.answer(true);
        s.propose_save(Skill { name: "morning news".into(), when: "catching up".into(), site: String::new(), steps: "Open Hacker News.".into(), enabled: true }).unwrap();
        s.answer(true);

        let (sys, body) = s.context("scroll down", "127.0.0.1:8765", "next means Save & next");
        assert!(sys.contains("[1] I prefer results in Portuguese"));
        assert!(sys.contains("next means Save & next"));
        assert!(sys.contains("\"register comic\": adding a comic") && sys.contains("\"morning news\""));
        assert!(!sys.contains("Title code, issue"), "the list carries no steps");
        assert_eq!(body, None, "no skill named, no steps");

        let (_, body) = s.context("Register comic FAN2 12 9.8 25", "127.0.0.1:8765", "");
        assert!(body.unwrap().contains("Title code, issue, grade, price"));

        let (sys, body) = s.context("register comic FAN2", "news.ycombinator.com", "");
        assert!(!sys.contains("register comic") && body.is_none(), "a skill for another site stays out");
        assert!(s.use_skill("register comic", "news.ycombinator.com").is_err());

        s.edit_skill("register comic", Skill { enabled: false, ..comic() }).unwrap();
        let (sys, body) = s.context("register comic FAN2", "127.0.0.1:8765", "");
        assert!(!sys.contains("register comic") && body.is_none(), "a turned-off skill stays out");

        let empty = Store::default();
        assert_eq!(empty.context("hi", "", ""), (String::new(), None), "nothing stored, nothing added");
    }

    #[test]
    fn skill_files_are_plain_markdown() {
        let md = comic().to_markdown();
        assert_eq!(md, "---\nname: register comic\nwhen: adding a comic to the stock form\nsite: 127.0.0.1:8765\n---\n1. Title code, issue, grade, price come in that order.\n2. Fill each field, then click Save & next.\n");
        assert_eq!(Skill::from_markdown(&md), Some(comic()));
        assert_eq!(Skill::from_markdown("no front matter"), None);
    }

    #[test]
    fn only_a_short_yes_or_no_answers_a_skill_question() {
        for yes in ["yes", "Yes.", "yeah, save it", "ok", "sure, go ahead", "confirm", "yes please", "delete it"] {
            assert_eq!(confirmation(yes), Some(true), "{yes}");
        }
        for no in ["no", "No thanks", "don't", "don't save it", "nope", "cancel", "no, keep it"] {
            assert_eq!(confirmation(no), Some(false), "{no}");
        }
        for other in ["", "open hacker news", "yes and open youtube", "save this as a skill", "register comic FAN2 12", "ok google search the weather in lisbon", "sure not"] {
            assert_eq!(confirmation(other), None, "{other}");
        }
    }

    #[test]
    fn a_skill_is_scoped_to_a_host_and_names_cannot_share_a_file() {
        let mut s = Store::default();
        s.propose_save(Skill { site: "https://www.Stock.example.com/new?x=1".into(), ..comic() }).unwrap();
        s.answer(true);
        assert_eq!(s.skills[0].site, "stock.example.com");
        assert!(s.use_skill("register comic", "stock.example.com").is_ok());
        assert!(s.use_skill("register comic", "eu.stock.example.com").is_ok(), "subdomains too");
        assert!(s.use_skill("register comic", "example.com").is_err());
        assert!(s.propose_save(Skill { name: "Register-Comic!".into(), ..comic() }).is_err(), "same file as “register comic”");
        assert!(s.edit_skill("register comic", Skill { name: "Register Comic".into(), ..comic() }).is_ok(), "renaming itself is fine");
    }

    #[test]
    fn a_new_conversation_drops_a_skill_waiting_for_a_yes() {
        let mut s = Store::default();
        s.propose_save(comic()).unwrap();
        s.new_conversation();
        assert!(!s.has_pending());
        assert_eq!(s.answer(true), None);
        assert!(s.skills.is_empty());
    }

    #[test]
    fn turning_a_skill_off_survives_a_relaunch() {
        let dir = scratch("toggle");
        let mut s = Store::open(&dir);
        s.propose_save(comic()).unwrap();
        s.answer(true);
        s.set_skill_enabled("Register Comic", false);
        let again = Store::open(&dir);
        assert!(!again.skills[0].enabled);
        assert!(std::fs::read_to_string(dir.join("skills/register-comic.md")).unwrap().contains("enabled: false"));
        assert!(!dir.join("skills/register-comic.tmp").exists(), "no half-written file left behind");
    }

    #[test]
    fn days_are_labelled_like_the_history_list() {
        let now = now();
        assert_eq!(day_label(now, now), "Today");
        assert_eq!(day_label(now - 86_400, now), "Yesterday");
        assert!(day_label(now - 40 * 86_400, now).chars().next().unwrap().is_alphabetic());
    }
}
