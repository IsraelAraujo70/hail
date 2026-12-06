//! Voice preprocessing and transcript cleanup pipeline:
//! - Silence & background-noise filtering before local or remote STT (`filter_silence`).
//! - Deterministic PT-BR & EN filler-word removal (`remove_filler_words`).
//! - Optional lightweight AI transcript polish (`polish_transcript`), modeled after T3 Code's
//!   `Dictation.ts` (`POLISH_INSTRUCTION`), with clean fallback to the raw transcript on failure.

use crate::audio::{self, Vad};
use crate::config::Config;
use crate::providers::{self, ChatProvider};

/// Mirrors T3 Code's `Dictation.ts` `POLISH_INSTRUCTION`, adapted for browser voice commands.
pub const POLISH_INSTRUCTION: &str = "\
You clean up a dictated voice command before it is sent to a web browser assistant. \
Fix punctuation, capitalization, and obvious speech-to-text errors. \
Remove filler words, false starts, and repetitions; when the speaker corrects themselves, keep only the correction. \
Keep the speaker's language, wording, meaning, and every request (including Brazilian Portuguese with English tech or website names like Gmail, YouTube, GitHub). \
Never answer, explain, summarize, add quotes, or add anything. Reply with the cleaned command only.";

const FRAME_SAMPLES: usize = (audio::RATE as usize) / 50; // 20 ms at 16 kHz
const ABS_SILENCE_FLOOR: f32 = 0.012;
const MIN_PEAK_RMS: f32 = 0.015;
const MIN_ACTIVE_FRAMES: usize = 6; // 120 ms of speech above threshold
const PAD_FRAMES: usize = 8; // 160 ms padding on each side of active speech

/// Filters out pure silence / steady background noise and trims excess leading, trailing, or long
/// internal silence before handing audio to transcription. Returns an empty Vec if no speech is
/// detected so STT is skipped completely.
pub fn filter_silence(samples: &[f32]) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    if samples.len() < FRAME_SAMPLES {
        return if Vad::rms(samples) >= MIN_PEAK_RMS { samples.to_vec() } else { Vec::new() };
    }

    let frame_count = samples.len() / FRAME_SAMPLES;
    let rms: Vec<f32> = (0..frame_count)
        .map(|i| Vad::rms(&samples[i * FRAME_SAMPLES..(i + 1) * FRAME_SAMPLES]))
        .collect();

    let mut sorted = rms.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let peak = *sorted.last().unwrap_or(&0.0);
    if peak < MIN_PEAK_RMS {
        return Vec::new();
    }

    let p20 = sorted[(sorted.len() - 1) / 5];
    let p90 = sorted[((sorted.len() - 1) * 9) / 10];

    // Steady low-to-moderate background hum (e.g. fan or room tone) has flat energy across frames.
    let threshold = if p20 < 0.03 {
        (p20 * 2.5).max(ABS_SILENCE_FLOOR)
    } else if p90 < 0.08 && p90 / p20.max(1e-6) < 1.35 {
        return Vec::new();
    } else {
        ABS_SILENCE_FLOOR
    };

    let active: Vec<bool> = rms.iter().map(|&r| r > threshold).collect();
    // Require at least one contiguous (or near-contiguous) run of speech, rejecting isolated clicks.
    let mut best_run = 0usize;
    let mut cur_run = 0usize;
    let mut gap = 0usize;
    for &is_loud in &active {
        if is_loud {
            cur_run += 1;
            gap = 0;
            best_run = best_run.max(cur_run);
        } else {
            gap += 1;
            if gap > 2 {
                cur_run = 0;
            }
        }
    }
    if best_run < MIN_ACTIVE_FRAMES {
        return Vec::new();
    }

    // Keep each active frame plus PAD_FRAMES on either side, collapsing long dead silences.
    let mut keep = vec![false; frame_count];
    for (i, &is_loud) in active.iter().enumerate() {
        if is_loud {
            let start = i.saturating_sub(PAD_FRAMES);
            let end = (i + PAD_FRAMES + 1).min(frame_count);
            for slot in &mut keep[start..end] {
                *slot = true;
            }
        }
    }

    let mut out = Vec::with_capacity(samples.len());
    for (i, &k) in keep.iter().enumerate() {
        if k {
            out.extend_from_slice(&samples[i * FRAME_SAMPLES..(i + 1) * FRAME_SAMPLES]);
        }
    }
    if keep.last().copied().unwrap_or(false) && samples.len() > frame_count * FRAME_SAMPLES {
        out.extend_from_slice(&samples[frame_count * FRAME_SAMPLES..]);
    }
    out
}

// ── Filler-word removal (PT-BR & EN) ─────────────────────────────────────────

struct Token {
    lead: String,
    word: String,
    trail: String,
}

impl Token {
    fn parse(raw: &str) -> Self {
        let mut chars = raw.char_indices().peekable();
        let mut lead_end = 0;
        while let Some(&(idx, c)) = chars.peek() {
            if is_word_char(c) {
                break;
            }
            lead_end = idx + c.len_utf8();
            chars.next();
        }
        let mut trail_start = raw.len();
        for (idx, c) in raw.char_indices().rev() {
            if idx < lead_end {
                break;
            }
            if is_word_char(c) {
                trail_start = idx + c.len_utf8();
                break;
            }
            trail_start = idx;
        }
        if trail_start < lead_end {
            trail_start = lead_end;
        }
        Self {
            lead: raw[..lead_end].to_owned(),
            word: raw[lead_end..trail_start].to_owned(),
            trail: raw[trail_start..].to_owned(),
        }
    }

    fn lower(&self) -> String {
        self.word.to_lowercase()
    }

    fn has_pause_trail(&self) -> bool {
        self.trail.contains(',') || self.trail.contains(';') || self.trail.contains('…') || self.trail.contains("...") || self.trail.contains('—')
    }

    fn has_sentence_end(&self) -> bool {
        self.trail.contains('.') || self.trail.contains('?') || self.trail.contains('!')
    }

    fn render(&self) -> String {
        format!("{}{}{}", self.lead, self.word, self.trail)
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '\'' || c == '’' || c == '-'
}

fn looks_portuguese(lower_words: &[String]) -> bool {
    const PT_HINTS: &[&str] = &[
        "abre", "abrir", "fecha", "fechar", "rola", "rolar", "clica", "clicar", "busca", "buscar", "pesquisa", "pesquisar", "manda", "mandar", "envia", "enviar",
        "escreve", "escrever", "vai", "volta", "voltar", "nova", "novo", "aba", "página", "pagina", "para", "pra", "com", "por", "que", "uma", "não", "nao",
        "sim", "vídeo", "video", "isso", "aqui", "como", "onde", "qual", "quais", "esse", "essa", "este", "esta", "meu", "minha", "seu", "sua", "mais", "menos",
        "baixo", "cima", "tipo", "então", "entao", "também", "tambem", "fazer", "quero", "pode", "preciso", "mostra", "mostrar", "ver",
    ];
    lower_words.iter().any(|w| {
        w.chars().any(|c| matches!(c, 'ã' | 'õ' | 'ç' | 'á' | 'é' | 'í' | 'ó' | 'ú' | 'â' | 'ê' | 'ô'))
            || PT_HINTS.contains(&w.as_str())
    })
}

fn is_unconditional_filler(lower: &str) -> bool {
    if matches!(
        lower,
        "uh" | "uhh"
            | "uhhh"
            | "umm"
            | "ummm"
            | "er"
            | "erm"
            | "hm"
            | "hmm"
            | "hmmm"
            | "ah"
            | "ahh"
            | "ahhh"
            | "uh-huh"
            | "mm"
            | "mmm"
            | "éé"
            | "ééé"
            | "éh"
            | "eh"
            | "ehh"
            | "hã"
            | "hãã"
            | "hããã"
            | "ãã"
            | "ããã"
            | "hum"
            | "humm"
            | "hummm"
            | "ahn"
            | "aham"
            | "uhum"
    ) {
        return true;
    }
    // Catch elongated hesitations like "éééé", "uhhhh", "ummmm", "hmmmm", "hãããã".
    let chars: Vec<char> = lower.chars().collect();
    if chars.len() >= 2 && chars.iter().all(|&c| c == 'é' || c == 'ã') {
        return true;
    }
    if chars.len() >= 3 {
        if chars[0] == 'u' && chars[1..].iter().all(|&c| c == 'h' || c == 'm') {
            return true;
        }
        if chars[0] == 'h' && chars[1..].iter().all(|&c| c == 'm' || c == 'ã') {
            return true;
        }
    }
    false
}

const TIPO_NON_FILLER_PREV: &[&str] = &[
    "de", "do", "da", "um", "uma", "esse", "essa", "este", "esta", "aquele", "aquela", "que", "qual", "todo", "toda", "outro", "outra", "mesmo", "mesma", "o",
    "no", "ao", "pelo", "algum", "nenhum", "cada", "meu", "seu", "nosso",
];

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Drops common English and Brazilian Portuguese hesitation / filler words ("um", "uh", "éé",
/// "tipo", "tipo assim", etc.) while preserving legitimate Portuguese uses like "abre um vídeo"
/// and "que tipo de filme".
pub fn remove_filler_words(text: &str) -> String {
    let raw_tokens: Vec<Token> = text.split_whitespace().map(Token::parse).collect();
    if raw_tokens.is_empty() {
        return String::new();
    }
    let lowers: Vec<String> = raw_tokens.iter().map(Token::lower).collect();
    let is_pt = looks_portuguese(&lowers);
    let started_capitalized = raw_tokens[0].word.chars().next().is_some_and(char::is_uppercase);

    let mut drop = vec![false; raw_tokens.len()];
    let mut i = 0;
    while i < raw_tokens.len() {
        let w = lowers[i].as_str();
        let tok = &raw_tokens[i];
        let prev_word = if i > 0 { Some(lowers[i - 1].as_str()) } else { None };
        let next_word = lowers.get(i + 1).map(String::as_str);

        // Two-word fillers: "tipo assim" (PT-BR), pause-delimited "you know" (EN).
        if w == "tipo" && next_word == Some("assim") {
            drop[i] = true;
            drop[i + 1] = true;
            i += 2;
            continue;
        }
        if w == "you" && next_word == Some("know") {
            let after_pause = i == 0 || raw_tokens[i - 1].has_pause_trail() || raw_tokens[i - 1].has_sentence_end();
            let ends_pause = raw_tokens[i + 1].has_pause_trail() || raw_tokens[i + 1].has_sentence_end() || i + 2 == raw_tokens.len();
            if after_pause && ends_pause {
                drop[i] = true;
                drop[i + 1] = true;
                i += 2;
                continue;
            }
        }

        if is_unconditional_filler(w) {
            drop[i] = true;
        } else if w == "um" {
            // In Portuguese "um" is an indefinite article ("abre um vídeo"); only drop it when
            // pause-delimited ("um, …"), standalone, repeated, followed by another filler,
            // when the whole utterance is fillers ("um uh éé"), or in an English utterance.
            let standalone = raw_tokens.len() == 1;
            let repeated = prev_word == Some("um") || next_word == Some("um");
            let all_fillers = lowers.iter().all(|w| w == "um" || is_unconditional_filler(w));
            let followed_by_filler = next_word.is_some_and(is_unconditional_filler);
            if tok.has_pause_trail() || standalone || repeated || all_fillers || followed_by_filler || !is_pt {
                drop[i] = true;
            }
        } else if w == "tipo" {
            let preceded_by_det = prev_word.is_some_and(|p| TIPO_NON_FILLER_PREV.contains(&p));
            let followed_by_de = matches!(next_word, Some("de" | "do" | "da" | "dos" | "das"));
            if tok.has_pause_trail() || (!preceded_by_det && !followed_by_de) {
                drop[i] = true;
            }
        } else if w == "né" {
            let after_pause = i == 0 || raw_tokens[i - 1].has_pause_trail();
            let at_end = i + 1 == raw_tokens.len();
            if after_pause || (at_end && tok.has_sentence_end()) || tok.has_pause_trail() {
                drop[i] = true;
            }
        }

        i += 1;
    }

    let mut kept: Vec<Token> = Vec::with_capacity(raw_tokens.len());
    let mut dropped_first = false;
    for (idx, tok) in raw_tokens.into_iter().enumerate() {
        if drop[idx] {
            if idx == 0 {
                dropped_first = true;
            }
            // If we dropped a trailing filler with sentence-ending punctuation (e.g. "abre o gmail, né?"),
            // clean any dangling comma on the previous kept token.
            if let Some(prev) = kept.last_mut()
                && prev.trail.ends_with(',')
                && (idx + 1 == drop.len() || drop[idx + 1..].iter().all(|&d| d))
            {
                prev.trail = prev.trail.trim_end_matches(',').to_owned();
                if tok.has_sentence_end() && !prev.has_sentence_end() {
                    if let Some(end_p) = tok.trail.chars().find(|c| matches!(c, '.' | '?' | '!')) {
                        prev.trail.push(end_p);
                    }
                }
            }
            continue;
        }
        // Clean dangling comma if a preceding kept token ended with comma and a filler stood in between.
        let mut tok = tok;
        if kept.is_empty() {
            tok.lead = tok.lead.trim_start_matches(|c: char| matches!(c, ',' | ';' | '-' | '—')).to_owned();
        }
        kept.push(tok);
    }

    // Remove stray empty punctuation-only tokens that may remain.
    kept.retain(|t| !t.word.is_empty() || !t.lead.is_empty() || !t.trail.is_empty());
    if kept.is_empty() {
        return String::new();
    }
    if dropped_first && started_capitalized && !kept[0].word.is_empty() {
        kept[0].word = capitalize_first(&kept[0].word);
    }
    // Trim a trailing comma left behind if a trailing filler was removed mid-list.
    if let Some(last) = kept.last_mut() {
        last.trail = last.trail.trim_end_matches([',', ';']).to_owned();
    }

    kept.iter().map(Token::render).collect::<Vec<_>>().join(" ").trim().to_owned()
}

// ── Optional AI polish layer (modeled after T3 Code's Dictation.ts) ──────────

fn strip_matching_quotes(s: &str, raw: &str) -> String {
    let trimmed = s.trim();
    for (open, close) in [('"', '"'), ('“', '”')] {
        if trimmed.starts_with(open)
            && trimmed.ends_with(close)
            && trimmed.len() > open.len_utf8() + close.len_utf8()
            && !raw.trim().starts_with(open)
        {
            return trimmed[open.len_utf8()..trimmed.len() - close.len_utf8()].trim().to_owned();
        }
    }
    trimmed.to_owned()
}

/// Cleans a transcript using `provider` and `model`. Falls back cleanly to `raw` on any failure or
/// empty reply, matching T3 Code's `Dictation.ts` contract.
pub fn polish_transcript(raw: &str, provider: &dyn ChatProvider, model: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match provider.complete_text(model, POLISH_INSTRUCTION, trimmed) {
        Ok(polished) => {
            let cleaned = strip_matching_quotes(&polished, trimmed);
            if cleaned.is_empty() { trimmed.to_owned() } else { cleaned }
        }
        Err(e) => {
            eprintln!("[voice] AI cleanup failed; keeping raw transcript: {e}");
            trimmed.to_owned()
        }
    }
}

/// Runs the post-STT transcript pipeline: optional filler-word removal and optional AI cleanup.
/// Instant local commands (e.g. "stop", "parar" — including after filler removal like "Éé, parar")
/// skip the AI polish call for zero latency.
pub fn process_transcript(raw: &str, config: &Config, is_local_cmd: impl Fn(&str) -> bool) -> String {
    process_transcript_with(raw, config, is_local_cmd, || providers::chat_provider(config))
}

fn process_transcript_with(
    raw: &str,
    config: &Config,
    is_local_cmd: impl Fn(&str) -> bool,
    build_provider: impl FnOnce() -> Result<Box<dyn ChatProvider>, String>,
) -> String {
    let mut text = raw.trim().to_owned();
    if text.is_empty() {
        return text;
    }
    let raw_local = is_local_cmd(&text);
    if config.voice_remove_fillers {
        text = remove_filler_words(&text);
        if text.is_empty() {
            return text;
        }
    }
    if config.voice_ai_cleanup && !raw_local && !is_local_cmd(&text) {
        match build_provider() {
            Ok(provider) => {
                let model = if config.model.trim().is_empty() {
                    providers::default_chat_model(&config.agent_provider)
                } else {
                    config.model.as_str()
                };
                text = polish_transcript(&text, provider.as_ref(), model);
            }
            Err(e) => {
                eprintln!("[voice] AI cleanup skipped (assistant provider unavailable): {e}");
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn tone(ms: usize, amp: f32) -> Vec<f32> {
        (0..audio::RATE as usize * ms / 1000).map(|i| (i as f32 * 0.07).sin() * amp).collect()
    }

    #[test]
    fn silence_filter_drops_silence_and_steady_background_noise() {
        assert!(filter_silence(&[]).is_empty());
        assert!(filter_silence(&vec![0.0; audio::RATE as usize]).is_empty());
        assert!(filter_silence(&tone(1000, 0.004)).is_empty(), "quiet room tone is filtered");
        assert!(filter_silence(&tone(2000, 0.05)).is_empty(), "steady fan hum is filtered");
        // Single short click (40 ms) amid silence is filtered.
        let click = [tone(500, 0.001), tone(40, 0.4), tone(500, 0.001)].concat();
        assert!(filter_silence(&click).is_empty());
    }

    #[test]
    fn silence_filter_trims_long_silence_and_keeps_speech() {
        let speech = [tone(1200, 0.001), tone(800, 0.25), tone(1200, 0.001)].concat();
        let filtered = filter_silence(&speech);
        assert!(!filtered.is_empty());
        // Should keep the 800 ms speech plus ~320 ms padding, well under the original 3200 ms.
        let ms = filtered.len() * 1000 / audio::RATE as usize;
        assert!((800..1500).contains(&ms), "trimmed duration was {ms} ms");

        // Continuous loud speech clip (like a short simulated WAV) is kept intact.
        let continuous = tone(900, 0.25);
        assert_eq!(filter_silence(&continuous).len(), continuous.len());
    }

    #[test]
    fn filler_removal_cleans_en_and_pt_without_breaking_real_words() {
        assert_eq!(remove_filler_words("Um, uh, open YouTube"), "Open YouTube");
        assert_eq!(remove_filler_words("um open hacker news"), "open hacker news");
        assert_eq!(remove_filler_words("Éé, tipo, abre o Gmail"), "Abre o Gmail");
        assert_eq!(remove_filler_words("Tipo assim, rola para baixo"), "Rola para baixo");
        assert_eq!(remove_filler_words("Hã, clica no primeiro link, né?"), "Clica no primeiro link?");
        assert_eq!(remove_filler_words("Abre tipo um vídeo no YouTube"), "Abre um vídeo no YouTube");
        assert_eq!(remove_filler_words("Abre um vídeo no YouTube"), "Abre um vídeo no YouTube");
        assert_eq!(remove_filler_words("Que tipo de filme é esse?"), "Que tipo de filme é esse?");
        assert_eq!(remove_filler_words("Do you know the weather in Lisbon?"), "Do you know the weather in Lisbon?");
        assert_eq!(remove_filler_words("You know, open Gmail"), "Open Gmail");
        assert_eq!(remove_filler_words("Quero um"), "Quero um");
        assert_eq!(remove_filler_words("um éé abre o Gmail"), "abre o Gmail");
        assert_eq!(remove_filler_words("um uh éé"), "");
    }

    struct StubChat {
        reply: Result<String, String>,
    }

    impl ChatProvider for StubChat {
        fn chat(&self, _model: &str, _messages: &[Value], _tools: &Value) -> Result<Value, String> {
            unreachable!("polish uses complete_text")
        }

        fn complete_text(&self, _model: &str, system: &str, _user: &str) -> Result<String, String> {
            assert!(system.contains("Fix punctuation"), "uses POLISH_INSTRUCTION");
            self.reply.clone()
        }
    }

    #[test]
    fn ai_polish_cleans_text_and_falls_back_cleanly_on_error_or_empty() {
        let ok = StubChat { reply: Ok("Abre o Gmail e limpa as promoções.".into()) };
        assert_eq!(polish_transcript("abre mayo limpa promocoes", &ok, "fast-model"), "Abre o Gmail e limpa as promoções.");

        let quoted = StubChat { reply: Ok("\"Open YouTube.\"".into()) };
        assert_eq!(polish_transcript("open youtube", &quoted, "fast-model"), "Open YouTube.");

        let err = StubChat { reply: Err("network down".into()) };
        assert_eq!(polish_transcript("abre o youtube", &err, "fast-model"), "abre o youtube");

        let empty = StubChat { reply: Ok("   ".into()) };
        assert_eq!(polish_transcript("abre o youtube", &empty, "fast-model"), "abre o youtube");
    }

    #[test]
    fn process_transcript_respects_toggles_and_skips_polish_for_local_commands() {
        let mut cfg = Config::default();
        cfg.voice_remove_fillers = true;
        cfg.voice_ai_cleanup = true;
        let is_cancel = |s: &str| matches!(s.trim().to_lowercase().as_str(), "parar" | "stop");

        // Normal utterance: filler removed, then polished.
        let out = process_transcript_with("Éé, abre o gmail", &cfg, is_cancel, || {
            Ok(Box::new(StubChat { reply: Ok("Abre o Gmail.".into()) }))
        });
        assert_eq!(out, "Abre o Gmail.");

        // Instant local command skips AI polish (provider builder not even needed), including after filler removal.
        let out = process_transcript_with("parar", &cfg, is_cancel, || Err("should not be called".into()));
        assert_eq!(out, "parar");
        let out = process_transcript_with("Éé, parar", &cfg, is_cancel, || Err("should not be called".into()));
        assert_eq!(out, "Parar");

        // Missing API key / provider failure falls back cleanly to filler-cleaned transcript.
        let out = process_transcript_with("Um, open YouTube", &cfg, is_cancel, || Err("no API key".into()));
        assert_eq!(out, "Open YouTube");

        // Toggles off keep raw text untouched.
        cfg.voice_remove_fillers = false;
        cfg.voice_ai_cleanup = false;
        let out = process_transcript_with("Um, open YouTube", &cfg, is_cancel, || Err("should not run".into()));
        assert_eq!(out, "Um, open YouTube");
    }
}
