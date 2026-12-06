//! Local on-device speech-to-text, modeled after T3 Code's Voice settings:
//! pinned `@handy-computer/models` GGUF weights downloaded from Hugging Face (reusing copies
//! already in T3 Code, Handy, or the Hugging Face cache) and run locally via the prebuilt
//! `handy-computer/transcribe.cpp` native library (`libtranscribe`), loaded on demand.

use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::{Model, Provider, Speech, SpeechProvider};
use crate::i18n::{tkey, tr};
use crate::{audio, config};

pub const DEFAULT_MODEL: &str = "handy-computer/parakeet-ultra-gguf";

const ENGINE_VERSION: &str = "0.5.2";
const ENGINE_RELEASE_BASE: &str = "https://github.com/handy-computer/transcribe.cpp/releases/download/v0.5.2";
const HF_BASE: &str = "https://huggingface.co";
const DOWNLOAD_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeedTier {
    Fastest,
    Fast,
    Balanced,
    Accurate,
}

impl SpeedTier {
    pub const fn rank(self) -> u8 {
        match self {
            SpeedTier::Fastest => 0,
            SpeedTier::Fast => 1,
            SpeedTier::Balanced => 2,
            SpeedTier::Accurate => 3,
        }
    }

    pub const fn label_key(self) -> &'static str {
        match self {
            SpeedTier::Fastest => tkey("settings.local.speed_fastest"),
            SpeedTier::Fast => tkey("settings.local.speed_fast"),
            SpeedTier::Balanced => tkey("settings.local.speed_balanced"),
            SpeedTier::Accurate => tkey("settings.local.speed_accurate"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelSort {
    #[default]
    Recommended,
    Speed,
    Size,
}

impl ModelSort {
    pub const fn id(self) -> &'static str {
        match self {
            ModelSort::Recommended => "recommended",
            ModelSort::Speed => "speed",
            ModelSort::Size => "size",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "speed" => ModelSort::Speed,
            "size" => ModelSort::Size,
            _ => ModelSort::Recommended,
        }
    }
}

#[derive(Clone, Copy)]
pub struct CatalogModel {
    pub id: &'static str,
    pub name: &'static str,
    pub note: &'static str,
    pub revision: &'static str,
    pub filename: &'static str,
    pub size: u64,
    pub sha256: &'static str,
    /// ISO 639-1 codes, or `&["all"]` for Whisper's 99-language coverage.
    pub languages: &'static [&'static str],
    pub languages_summary: &'static str,
    pub speed: SpeedTier,
    pub recommended: bool,
    pub faster_badge: bool,
    pub streaming: bool,
}

impl CatalogModel {
    pub fn supports_language(&self, lang: &str) -> bool {
        lang == "all" || self.languages.contains(&"all") || self.languages.contains(&lang)
    }

    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        self.name.to_lowercase().contains(&q)
            || self.id.to_lowercase().contains(&q)
            || tr(self.note).to_lowercase().contains(&q)
            || tr(self.languages_summary).to_lowercase().contains(&q)
            || self.languages.iter().any(|l| l.eq_ignore_ascii_case(&q))
    }
}

const EURO_25: &[&str] = &[
    "en", "pt", "es", "fr", "de", "it", "nl", "pl", "ru", "uk", "cs", "sk", "hu", "ro", "bg", "hr", "sl", "da", "sv", "fi", "et", "lv", "lt", "el", "mt",
];
const NEMOTRON_26: &[&str] = &[
    "en", "pt", "es", "fr", "de", "it", "nl", "pl", "ru", "uk", "cs", "sk", "hu", "bg", "hr", "da", "sv", "nb", "fi", "tr", "ar", "hi", "ja", "ko", "vi", "zh",
];
const COHERE_14: &[&str] = &["en", "pt", "es", "fr", "de", "it", "nl", "pl", "el", "ar", "ja", "zh", "vi", "ko"];
const CANARY_4: &[&str] = &["en", "es", "de", "fr"];

/// Pinned GGUF speech models from `@handy-computer/models` (ordered by default recommendation).
pub const CATALOG: &[CatalogModel] = &[
    CatalogModel {
        id: "handy-computer/parakeet-ultra-gguf",
        name: "Parakeet Ultra",
        note: tkey("providers.note.local_parakeet_ultra"),
        revision: "a1539be1b849ea7463b88343e5277b373d0c4ea9",
        filename: "parakeet-ultra-Q8_0.gguf",
        size: 740_363_168,
        sha256: "007a59761e9258779f189df396b50d12b83bb5b79e66df4b955c230d2f2a0a59",
        languages: EURO_25,
        languages_summary: tkey("settings.local.lang_euro25"),
        speed: SpeedTier::Fast,
        recommended: true,
        faster_badge: false,
        streaming: false,
    },
    CatalogModel {
        id: "handy-computer/nemotron-3.5-asr-streaming-0.6b-gguf",
        name: "Nemotron Streaming 3.5",
        note: tkey("providers.note.local_nemotron"),
        revision: "53ce288f69326b415aeef030cfcb02a08a8096dd",
        filename: "nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf",
        size: 751_094_240,
        sha256: "b94545b313b3223fda7b2857a52681da813935c2127643d1e9ff0c23d988089c",
        languages: NEMOTRON_26,
        languages_summary: tkey("settings.local.lang_multi26"),
        speed: SpeedTier::Fast,
        recommended: false,
        faster_badge: false,
        streaming: true,
    },
    CatalogModel {
        id: "handy-computer/orukeet-gguf",
        name: "Orukeet",
        note: tkey("providers.note.local_orukeet"),
        revision: "c5511a3850fce1cbbfa5d94ef815966e1d99275f",
        filename: "orukeet-Q8_0.gguf",
        size: 739_508_704,
        sha256: "68cd64b2a6c3c747f0a9f109884ed75b277c266c0fb8e5888c5a9f4d824fb9f7",
        languages: EURO_25,
        languages_summary: tkey("settings.local.lang_euro25"),
        speed: SpeedTier::Fast,
        recommended: false,
        faster_badge: true,
        streaming: false,
    },
    CatalogModel {
        id: "handy-computer/cohere-transcribe-03-2026-gguf",
        name: "Cohere Transcribe",
        note: tkey("providers.note.local_cohere"),
        revision: "7353b6040bdc1be9e5a3823d99d5fe12afe88264",
        filename: "cohere-transcribe-03-2026-Q8_0.gguf",
        size: 2_410_655_232,
        sha256: "931916663432fd895423a4291a8400221802b288967ca2d435fc5e3141c9e71e",
        languages: COHERE_14,
        languages_summary: tkey("settings.local.lang_multi14"),
        speed: SpeedTier::Accurate,
        recommended: false,
        faster_badge: false,
        streaming: false,
    },
    CatalogModel {
        id: "handy-computer/whisper-medium-gguf",
        name: "Whisper Medium",
        note: tkey("providers.note.local_whisper_medium"),
        revision: "60cfb00405a9a5bb85ee347ef93b68df7a311dc5",
        filename: "whisper-medium-Q8_0.gguf",
        size: 831_538_144,
        sha256: "09e6a65e7de377aa5b10bae24608bc6f8ca2ed04b3993ef10d4a02bcd9a82adf",
        languages: &["all"],
        languages_summary: tkey("settings.local.lang_whisper99"),
        speed: SpeedTier::Balanced,
        recommended: false,
        faster_badge: false,
        streaming: false,
    },
    CatalogModel {
        id: "handy-computer/whisper-base-gguf",
        name: "Whisper Base",
        note: tkey("providers.note.local_whisper_base"),
        revision: "42fcd2077de47c36d779309e0e91b76ec620f56d",
        filename: "whisper-base-Q8_0.gguf",
        size: 84_962_880,
        sha256: "81c069428bc8a24551a8169cf31cf09bcfd9d4cf50389ae281323c9aa9648c81",
        languages: &["all"],
        languages_summary: tkey("settings.local.lang_whisper99"),
        speed: SpeedTier::Fastest,
        recommended: false,
        faster_badge: true,
        streaming: false,
    },
    CatalogModel {
        id: "handy-computer/parakeet-unified-en-0.6b-gguf",
        name: "Parakeet Unified 0.6B",
        note: tkey("providers.note.local_parakeet_en"),
        revision: "843b1b175ace04f5a89d379c79e2518c0d065b25",
        filename: "parakeet-unified-en-0.6b-Q8_0.gguf",
        size: 731_357_568,
        sha256: "4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795",
        languages: &["en"],
        languages_summary: tkey("settings.local.lang_en_only"),
        speed: SpeedTier::Fast,
        recommended: false,
        faster_badge: true,
        streaming: false,
    },
    CatalogModel {
        id: "handy-computer/canary-180m-flash-gguf",
        name: "Canary 180M Flash",
        note: tkey("providers.note.local_canary"),
        revision: "8b01fc77ac169a0a05c5c0332bbfe54acf65c26f",
        filename: "canary-180m-flash-Q8_0.gguf",
        size: 218_447_648,
        sha256: "f942ab746040b531a29ab78ca3afc8dc9564efd8e4c942b5541e53644be9c408",
        languages: CANARY_4,
        languages_summary: tkey("settings.local.lang_canary4"),
        speed: SpeedTier::Fastest,
        recommended: false,
        faster_badge: true,
        streaming: false,
    },
];

pub const SPEECH: Speech = Speech {
    default_model: DEFAULT_MODEL,
    models: &[
        Model { id: "handy-computer/parakeet-ultra-gguf", name: "Parakeet Ultra", note: tkey("providers.note.local_parakeet_ultra") },
        Model {
            id: "handy-computer/nemotron-3.5-asr-streaming-0.6b-gguf",
            name: "Nemotron Streaming 3.5",
            note: tkey("providers.note.local_nemotron"),
        },
        Model { id: "handy-computer/orukeet-gguf", name: "Orukeet", note: tkey("providers.note.local_orukeet") },
        Model { id: "handy-computer/cohere-transcribe-03-2026-gguf", name: "Cohere Transcribe", note: tkey("providers.note.local_cohere") },
        Model { id: "handy-computer/whisper-medium-gguf", name: "Whisper Medium", note: tkey("providers.note.local_whisper_medium") },
        Model { id: "handy-computer/whisper-base-gguf", name: "Whisper Base", note: tkey("providers.note.local_whisper_base") },
        Model { id: "handy-computer/parakeet-unified-en-0.6b-gguf", name: "Parakeet Unified 0.6B", note: tkey("providers.note.local_parakeet_en") },
        Model { id: "handy-computer/canary-180m-flash-gguf", name: "Canary 180M Flash", note: tkey("providers.note.local_canary") },
    ],
    build: |config| Ok(Box::new(LocalSpeech { model: config.voice_model.clone() })),
};

pub const PROVIDER: Provider = Provider {
    id: "local",
    name: "Local",
    settings: &[],
    chat: None,
    speech: Some(SPEECH),
};

pub fn catalog_entry(id: &str) -> Option<&'static CatalogModel> {
    CATALOG.iter().find(|m| m.id == id)
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else {
        format!("{:.0} MB", bytes as f64 / 1_000_000.0)
    }
}

pub fn filter_and_sort(query: &str, lang: &str, sort: ModelSort) -> Vec<&'static CatalogModel> {
    let mut items: Vec<(usize, &'static CatalogModel)> = CATALOG
        .iter()
        .enumerate()
        .filter(|(_, m)| m.supports_language(lang) && m.matches_query(query))
        .collect();
    match sort {
        ModelSort::Recommended => items.sort_by_key(|(idx, _)| *idx),
        ModelSort::Speed => items.sort_by_key(|(idx, m)| (m.speed.rank(), m.size, *idx)),
        ModelSort::Size => items.sort_by_key(|(idx, m)| (m.size, *idx)),
    }
    items.into_iter().map(|(_, m)| m).collect()
}

/// Fast check of which catalog models are already present locally (or in a shared T3 Code / Handy / HF cache).
pub fn installed_model_ids() -> HashSet<String> {
    let dir = models_dir();
    CATALOG
        .iter()
        .filter(|m| is_installed_fast(m, &dir, &known_external_copies(m)))
        .map(|m| m.id.to_owned())
        .collect()
}

fn is_installed_fast(model: &CatalogModel, dir: &Path, external_copies: &[PathBuf]) -> bool {
    let local = dir.join(model.filename);
    if file_size(&local) == Some(model.size) {
        return true;
    }
    external_copies.iter().any(|p| file_size(p) == Some(model.size))
}

/// Downloads (or reuses a verified local copy of) a catalog model, invoking `on_progress(received, total)`.
pub fn download_model_with_progress(id: &str, on_progress: impl FnMut(u64, u64)) -> Result<PathBuf, String> {
    let entry = catalog_entry(id).ok_or_else(|| format!("Unknown local speech model “{id}”."))?;
    ensure_catalog_model_with_progress(entry, &models_dir(), HF_BASE, &known_external_copies(entry), on_progress)
}

/// Removes a downloaded catalog model (or symlink) from Hail's local speech store.
pub fn delete_model(id: &str) -> Result<(), String> {
    let entry = catalog_entry(id).ok_or_else(|| format!("Unknown local speech model “{id}”."))?;
    delete_model_in(entry, &models_dir())
}

fn delete_model_in(model: &CatalogModel, dir: &Path) -> Result<(), String> {
    let final_path = dir.join(model.filename);
    // Drop the active session first if it holds this model file open.
    if let Some(lock) = ACTIVE_SESSION.get()
        && let Ok(mut guard) = lock.lock()
        && guard.as_ref().is_some_and(|s| s.model_path == final_path)
        && let Some(old) = guard.take()
        && let Some(Ok(engine)) = ENGINE.get()
    {
        unsafe { (engine.session_free)(old.session) };
    }
    for path in [final_path.clone(), verified_marker_path(&final_path), dir.join(format!("{}.part", model.filename))] {
        if path.exists() || path.symlink_metadata().is_ok() {
            fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// Loads `spec` (catalog ID or existing `.gguf` file/folder path) and runs a short smoke transcription.
pub fn test_model(spec: &str) -> Result<Duration, String> {
    let t0 = Instant::now();
    let model_path = resolve_model_path(spec)?;
    // 0.5 s of silence at 16 kHz exercises model load + inference without requiring a microphone.
    let samples = vec![0.0f32; audio::RATE as usize / 2];
    let _ = transcribe_samples(&model_path, &samples)?;
    Ok(t0.elapsed())
}

struct LocalSpeech {
    model: String,
}

impl SpeechProvider for LocalSpeech {
    fn transcribe(&self, wav: &[u8]) -> Result<String, String> {
        let samples = audio::read_wav(wav)?;
        if samples.is_empty() {
            return Ok(String::new());
        }
        let model_path = resolve_model_path(&self.model)?;
        transcribe_samples(&model_path, &samples)
    }
}

// ── Model store (mirrors T3 Code's SpeechModelStore.ts) ──────────────────────

fn speech_root() -> PathBuf {
    config::dir().join("speech")
}

fn models_dir() -> PathBuf {
    speech_root().join("models")
}

fn engine_dir() -> PathBuf {
    speech_root().join("engine").join(format!("v{ENGINE_VERSION}"))
}

/// Resolves a local path entered in "Use existing": accepts either a `.gguf` file or a folder
/// containing one or more `.gguf` files (picking deterministically by name).
pub fn resolve_existing_path(path: &str) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Enter a path to a local .gguf file or folder.".into());
    }
    let expanded = expand_tilde(trimmed);
    if expanded.is_file() {
        if expanded.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("gguf")) {
            return Ok(expanded);
        }
        return Err(format!("“{}” is not a .gguf model file.", expanded.display()));
    }
    if expanded.is_dir() {
        let mut ggufs: Vec<PathBuf> = fs::read_dir(&expanded)
            .map_err(|e| format!("read {}: {e}", expanded.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("gguf")))
            .collect();
        ggufs.sort();
        if let Some(first) = ggufs.into_iter().next() {
            return Ok(first);
        }
        return Err(format!("No .gguf model file found in “{}”.", expanded.display()));
    }
    Err(format!("Local model path not found: “{}”.", expanded.display()))
}

fn resolve_model_path(model_spec: &str) -> Result<PathBuf, String> {
    let trimmed = model_spec.trim();
    if let Some(entry) = catalog_entry(trimmed) {
        return ensure_catalog_model_with_progress(entry, &models_dir(), HF_BASE, &known_external_copies(entry), |_, _| {});
    }
    resolve_existing_path(trimmed)
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// Locations where T3 Code, Handy, or Hugging Face may already keep the exact pinned GGUF file.
fn known_external_copies(model: &CatalogModel) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".t3/userdata/speech/models").join(model.filename));
        paths.push(home.join(".t3/speech/models").join(model.filename));
        paths.push(
            home.join(".cache/huggingface/hub")
                .join(format!("models--{}", model.id.replace('/', "--")))
                .join("snapshots")
                .join(model.revision)
                .join(model.filename),
        );
        #[cfg(target_os = "macos")]
        paths.push(home.join("Library/Application Support/com.pais.handy/models").join(model.filename));
        #[cfg(not(target_os = "macos"))]
        {
            paths.push(home.join(".local/share/com.pais.handy/models").join(model.filename));
            paths.push(home.join(".config/com.pais.handy/models").join(model.filename));
        }
    }
    paths
}

fn ensure_catalog_model_with_progress(
    model: &CatalogModel,
    dir: &Path,
    hf_base: &str,
    external_copies: &[PathBuf],
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create speech model dir: {e}"))?;
    let final_path = dir.join(model.filename);
    if verified_path(model, &final_path)? {
        on_progress(model.size, model.size);
        return Ok(final_path);
    }
    // Reuse a verified file already downloaded by T3 Code, Handy, or Hugging Face via symlink.
    for copy in external_copies {
        if copy.is_file() && copy != &final_path && file_size(copy) == Some(model.size) && sha256_file(copy).ok().as_deref() == Some(model.sha256) {
            let _ = fs::remove_file(&final_path);
            #[cfg(unix)]
            let linked = std::os::unix::fs::symlink(copy, &final_path).or_else(|_| fs::hard_link(copy, &final_path));
            #[cfg(not(unix))]
            let linked = fs::hard_link(copy, &final_path);
            if linked.is_ok() && verified_path(model, &final_path)? {
                eprintln!("[speech] Reusing local model {} from {}", model.filename, copy.display());
                on_progress(model.size, model.size);
                return Ok(final_path);
            }
        }
    }

    let url = format!("{}/{}/resolve/{}/{}", hf_base.trim_end_matches('/'), model.id, model.revision, model.filename);
    let partial = dir.join(format!("{}.part", model.filename));
    eprintln!("[speech] Downloading {} ({:.0} MB)…", model.filename, model.size as f64 / 1_000_000.0);
    download_resumable(&url, &partial, model.size, &mut on_progress)?;
    let digest = sha256_file(&partial)?;
    if digest != model.sha256 {
        let _ = fs::remove_file(&partial);
        return Err(format!("Downloaded model {} failed SHA-256 verification.", model.filename));
    }
    fs::rename(&partial, &final_path).map_err(|e| format!("install speech model: {e}"))?;
    write_verified_marker(model, &final_path);
    eprintln!("[speech] Installed local model {}", final_path.display());
    Ok(final_path)
}

fn file_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| m.len())
}

fn file_marker(model: &CatalogModel, path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() != model.size {
        return None;
    }
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    Some(format!("{}:{}:{mtime}", model.sha256, meta.len()))
}

fn verified_marker_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".verified");
    PathBuf::from(os)
}

fn write_verified_marker(model: &CatalogModel, path: &Path) {
    if let Some(marker) = file_marker(model, path) {
        let _ = fs::write(verified_marker_path(path), marker);
    }
}

fn verified_path(model: &CatalogModel, path: &Path) -> Result<bool, String> {
    let Some(marker) = file_marker(model, path) else {
        return Ok(false);
    };
    if fs::read_to_string(verified_marker_path(path)).ok().as_deref() == Some(marker.as_str()) {
        return Ok(true);
    }
    if sha256_file(path)? == model.sha256 {
        write_verified_marker(model, path);
        return Ok(true);
    }
    Ok(false)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("hash {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let bytes = hasher.finalize();
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn download_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// Downloads `url` to `partial` with HTTP `Range` resume support until `expected_size` bytes are on disk.
fn download_resumable(url: &str, partial: &Path, expected_size: u64, on_progress: &mut impl FnMut(u64, u64)) -> Result<(), String> {
    let agent = download_agent();
    let mut failures = 0usize;
    loop {
        let offset = file_size(partial).unwrap_or(0);
        if offset == expected_size {
            on_progress(expected_size, expected_size);
            return Ok(());
        }
        if offset > expected_size {
            let _ = fs::remove_file(partial);
            continue;
        }
        on_progress(offset, expected_size);
        let mut req = agent.get(url);
        if offset > 0 {
            req = req.header("Range", format!("bytes={offset}-"));
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(e) => {
                failures += 1;
                if failures >= DOWNLOAD_ATTEMPTS {
                    return Err(format!("download failed: {e}"));
                }
                continue;
            }
        };
        let status = resp.status().as_u16();
        let resumed = offset > 0 && status == 206;
        if !resumed && status != 200 {
            return Err(format!("download failed with HTTP {status}"));
        }
        let mut file = if resumed {
            OpenOptions::new().append(true).open(partial)
        } else {
            File::create(partial)
        }
        .map_err(|e| format!("open {}: {e}", partial.display()))?;

        let mut received = if resumed { offset } else { 0 };
        let mut reader = resp.into_body().into_reader();
        let mut buf = [0u8; 64 * 1024];
        let mut read_err = None;
        let mut last_report = Instant::now();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    received += n as u64;
                    if received > expected_size {
                        let _ = fs::remove_file(partial);
                        return Err("downloaded file exceeded expected size".into());
                    }
                    file.write_all(&buf[..n]).map_err(|e| format!("write {}: {e}", partial.display()))?;
                    if last_report.elapsed() >= Duration::from_millis(120) || received == expected_size {
                        on_progress(received, expected_size);
                        last_report = Instant::now();
                    }
                }
                Err(e) => {
                    read_err = Some(e);
                    break;
                }
            }
        }
        let _ = file.flush();
        if received == expected_size {
            on_progress(expected_size, expected_size);
            return Ok(());
        }
        if received > offset {
            failures = 0;
        } else {
            failures += 1;
        }
        if failures >= DOWNLOAD_ATTEMPTS {
            return Err(match read_err {
                Some(e) => format!("download interrupted: {e}"),
                None => format!("download incomplete ({received} of {expected_size} bytes)"),
            });
        }
    }
}

// ── Native transcribe.cpp runtime (dynamic load) ─────────────────────────────

struct EngineAsset {
    archive_name: &'static str,
    extracted_dir: &'static str,
    lib_name: &'static str,
    preload_libs: &'static [&'static str],
}

fn engine_asset() -> Result<EngineAsset, String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return Ok(EngineAsset {
        archive_name: "transcribe-native-0.5.2-macos-arm64-metal.tar.gz",
        extracted_dir: "transcribe-native-macos-arm64-metal",
        lib_name: "libtranscribe.dylib",
        preload_libs: &["libggml-base.dylib", "libggml.dylib"],
    });
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return Ok(EngineAsset {
        archive_name: "transcribe-native-0.5.2-macos-x86_64-cpu.tar.gz",
        extracted_dir: "transcribe-native-macos-x86_64-cpu",
        lib_name: "libtranscribe.dylib",
        preload_libs: &["libggml-base.dylib", "libggml.dylib"],
    });
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return Ok(EngineAsset {
        archive_name: "transcribe-native-0.5.2-linux-x86_64-cpu-vulkan.tar.gz",
        extracted_dir: "transcribe-native-linux-x86_64-cpu-vulkan",
        lib_name: "libtranscribe.so",
        preload_libs: &["libggml-base.so", "libggml.so"],
    });
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    return Ok(EngineAsset {
        archive_name: "transcribe-native-0.5.2-linux-aarch64-cpu-vulkan.tar.gz",
        extracted_dir: "transcribe-native-linux-aarch64-cpu-vulkan",
        lib_name: "libtranscribe.so",
        preload_libs: &["libggml-base.so", "libggml.so"],
    });
    #[allow(unreachable_code)]
    Err("Local speech engine is not supported on this OS/architecture.".into())
}

fn ensure_engine_dir(asset: &EngineAsset) -> Result<PathBuf, String> {
    let root = engine_dir();
    let target_dir = root.join(asset.extracted_dir);
    if target_dir.join(asset.lib_name).is_file() {
        return Ok(target_dir);
    }
    fs::create_dir_all(&root).map_err(|e| format!("create speech engine dir: {e}"))?;
    let archive_path = root.join(format!("{}.part", asset.archive_name));
    let url = format!("{ENGINE_RELEASE_BASE}/{}", asset.archive_name);
    eprintln!("[speech] Downloading local speech engine ({})…", asset.archive_name);
    let resp = download_agent().get(&url).call().map_err(|e| format!("download speech engine: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download speech engine failed with HTTP {}", resp.status().as_u16()));
    }
    {
        let mut out = File::create(&archive_path).map_err(|e| format!("create engine archive: {e}"))?;
        let mut reader = resp.into_body().into_reader();
        std::io::copy(&mut reader, &mut out).map_err(|e| format!("save engine archive: {e}"))?;
    }
    let status = Command::new("tar")
        .args(["-xzf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&root)
        .status()
        .map_err(|e| format!("extract speech engine (tar): {e}"))?;
    let _ = fs::remove_file(&archive_path);
    if !status.success() {
        return Err("failed to extract local speech engine archive".into());
    }
    if !target_dir.join(asset.lib_name).is_file() {
        return Err(format!("extracted speech engine missing {}", asset.lib_name));
    }
    eprintln!("[speech] Installed local speech engine at {}", target_dir.display());
    Ok(target_dir)
}

#[repr(C)]
struct TranscribeSession {
    _private: [u8; 0],
}

type FnInitBackends = unsafe extern "C" fn(*const c_char) -> c_int;
type FnOpen = unsafe extern "C" fn(*const c_char, *const c_void, *const c_void, *mut *mut TranscribeSession) -> c_int;
type FnRun = unsafe extern "C" fn(*mut TranscribeSession, *const f32, c_int, *const c_void) -> c_int;
type FnFullText = unsafe extern "C" fn(*const TranscribeSession) -> *const c_char;
type FnSessionFree = unsafe extern "C" fn(*mut TranscribeSession);
type FnStatusString = unsafe extern "C" fn(c_int) -> *const c_char;

struct LoadedEngine {
    _preloaded: Vec<libloading::Library>,
    _lib: libloading::Library,
    open: FnOpen,
    run: FnRun,
    full_text: FnFullText,
    session_free: FnSessionFree,
    status_string: FnStatusString,
}

// LoadedEngine holds immutable function pointers and keeps the shared libraries loaded for the
// process lifetime; calls into sessions are serialized through `ACTIVE_SESSION`.
unsafe impl Send for LoadedEngine {}
unsafe impl Sync for LoadedEngine {}

struct ActiveSession {
    model_path: PathBuf,
    session: *mut TranscribeSession,
}

// `transcribe_session` is single-threaded and may move across threads while not used concurrently
// (per transcribe.h); `ACTIVE_SESSION` mutex enforces serialized access.
unsafe impl Send for ActiveSession {}

static ENGINE: OnceLock<Result<LoadedEngine, String>> = OnceLock::new();
static ACTIVE_SESSION: OnceLock<Mutex<Option<ActiveSession>>> = OnceLock::new();

fn load_engine() -> Result<&'static LoadedEngine, String> {
    ENGINE
        .get_or_init(|| {
            let asset = engine_asset()?;
            let dir = ensure_engine_dir(&asset)?;
            // Preload sibling ggml libraries so the dynamic linker finds them regardless of RPATH.
            let mut preloaded = Vec::new();
            for name in asset.preload_libs {
                let p = dir.join(name);
                if p.is_file() {
                    #[cfg(unix)]
                    let lib = unsafe {
                        libloading::os::unix::Library::open(Some(&p), libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_GLOBAL)
                            .map(libloading::Library::from)
                    };
                    #[cfg(not(unix))]
                    let lib = unsafe { libloading::Library::new(&p) };
                    if let Ok(l) = lib {
                        preloaded.push(l);
                    }
                }
            }
            let lib_path = dir.join(asset.lib_name);
            let lib = unsafe { libloading::Library::new(&lib_path) }.map_err(|e| format!("load {}: {e}", lib_path.display()))?;
            let (init_backends, open, run, full_text, session_free, status_string) = unsafe {
                let init_backends: FnInitBackends = *lib.get(b"transcribe_init_backends\0").map_err(|e| e.to_string())?;
                let open: FnOpen = *lib.get(b"transcribe_open\0").map_err(|e| e.to_string())?;
                let run: FnRun = *lib.get(b"transcribe_run\0").map_err(|e| e.to_string())?;
                let full_text: FnFullText = *lib.get(b"transcribe_full_text\0").map_err(|e| e.to_string())?;
                let session_free: FnSessionFree = *lib.get(b"transcribe_session_free\0").map_err(|e| e.to_string())?;
                let status_string: FnStatusString = *lib.get(b"transcribe_status_string\0").map_err(|e| e.to_string())?;
                (init_backends, open, run, full_text, session_free, status_string)
            };
            let dir_c = CString::new(dir.to_string_lossy().as_bytes()).map_err(|_| "invalid engine path")?;
            let st = unsafe { init_backends(dir_c.as_ptr()) };
            if st != 0 {
                return Err(format!("local speech engine init failed: {}", status_msg(status_string, st)));
            }
            Ok(LoadedEngine { _preloaded: preloaded, _lib: lib, open, run, full_text, session_free, status_string })
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn status_msg(status_string: FnStatusString, code: c_int) -> String {
    unsafe {
        let ptr = status_string(code);
        if ptr.is_null() {
            format!("error {code}")
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

fn transcribe_samples(model_path: &Path, samples: &[f32]) -> Result<String, String> {
    let engine = load_engine()?;
    let lock = ACTIVE_SESSION.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap();

    let needs_open = guard.as_ref().is_none_or(|s| s.model_path != model_path);
    if needs_open {
        if let Some(old) = guard.take() {
            unsafe { (engine.session_free)(old.session) };
        }
        let path_c = CString::new(model_path.to_string_lossy().as_bytes()).map_err(|_| "invalid model path")?;
        let mut session_ptr: *mut TranscribeSession = std::ptr::null_mut();
        let st = unsafe { (engine.open)(path_c.as_ptr(), std::ptr::null(), std::ptr::null(), &mut session_ptr) };
        if st != 0 || session_ptr.is_null() {
            return Err(format!("load local speech model failed: {}", status_msg(engine.status_string, st)));
        }
        *guard = Some(ActiveSession { model_path: model_path.to_path_buf(), session: session_ptr });
    }

    let session = guard.as_ref().unwrap().session;
    let n = c_int::try_from(samples.len()).map_err(|_| "audio utterance is too long")?;
    let st = unsafe { (engine.run)(session, samples.as_ptr(), n, std::ptr::null()) };
    if st != 0 {
        return Err(format!("local transcription failed: {}", status_msg(engine.status_string, st)));
    }
    let text = unsafe {
        let ptr = (engine.full_text)(session);
        if ptr.is_null() { String::new() } else { CStr::from_ptr(ptr).to_string_lossy().trim().to_owned() }
    };
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("voice-browser-local-speech-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn test_catalog_model(id: &'static str, filename: &'static str, size: u64, sha256: &'static str) -> CatalogModel {
        CatalogModel {
            id,
            name: "Test Model",
            note: "providers.note.local_parakeet_ultra",
            revision: "rev1",
            filename,
            size,
            sha256,
            languages: &["en", "pt"],
            languages_summary: "settings.local.lang_euro25",
            speed: SpeedTier::Fast,
            recommended: false,
            faster_badge: false,
            streaming: false,
        }
    }

    #[test]
    fn catalog_matches_listed_speech_models_and_defaults_to_multilingual_parakeet_ultra() {
        assert_eq!(PROVIDER.id, "local");
        assert!(PROVIDER.chat.is_none());
        assert!(PROVIDER.speech.is_some());
        assert_eq!(DEFAULT_MODEL, "handy-computer/parakeet-ultra-gguf");
        assert_eq!(CATALOG.len(), 8);
        assert_eq!(SPEECH.models.len(), CATALOG.len());
        let default = catalog_entry(DEFAULT_MODEL).expect("default model in catalog");
        assert!(default.recommended);
        assert!(default.supports_language("pt"));
        assert!(default.supports_language("en"));
        for m in SPEECH.models {
            let entry = catalog_entry(m.id).unwrap_or_else(|| panic!("missing catalog entry for {}", m.id));
            assert_eq!(entry.name, m.name);
            assert_eq!(entry.sha256.len(), 64);
            assert!(entry.size > 0);
            assert!(entry.filename.ends_with(".gguf"));
        }
    }

    #[test]
    fn language_filter_search_and_sort_work_across_the_catalog() {
        let pt = filter_and_sort("", "pt", ModelSort::Recommended);
        assert_eq!(pt[0].id, DEFAULT_MODEL, "Parakeet Ultra leads Recommended for PT");
        assert!(pt.iter().any(|m| m.id == "handy-computer/orukeet-gguf"));
        assert!(pt.iter().any(|m| m.id == "handy-computer/cohere-transcribe-03-2026-gguf"));
        assert!(pt.iter().any(|m| m.id == "handy-computer/whisper-medium-gguf"));
        assert!(!pt.iter().any(|m| m.id == "handy-computer/parakeet-unified-en-0.6b-gguf"), "EN-only Parakeet excluded for PT");
        assert!(!pt.iter().any(|m| m.id == "handy-computer/canary-180m-flash-gguf"), "Canary 180M Flash excluded for PT");

        let by_size = filter_and_sort("", "all", ModelSort::Size);
        assert_eq!(by_size.first().unwrap().id, "handy-computer/whisper-base-gguf");
        assert_eq!(by_size.last().unwrap().id, "handy-computer/cohere-transcribe-03-2026-gguf");

        let by_speed = filter_and_sort("", "all", ModelSort::Speed);
        assert_eq!(by_speed[0].speed, SpeedTier::Fastest);
        assert_eq!(by_speed.last().unwrap().speed, SpeedTier::Accurate);

        let search = filter_and_sort("cohere", "all", ModelSort::Recommended);
        assert_eq!(search.len(), 1);
        assert_eq!(search[0].id, "handy-computer/cohere-transcribe-03-2026-gguf");
    }

    #[test]
    fn resolve_existing_path_accepts_gguf_file_or_folder_and_rejects_invalid() {
        let root = scratch_dir("existing");
        let file = root.join("custom-model.gguf");
        fs::write(&file, b"gguf").unwrap();
        assert_eq!(resolve_existing_path(file.to_str().unwrap()).unwrap(), file);
        assert_eq!(resolve_existing_path(root.to_str().unwrap()).unwrap(), file);

        let not_gguf = root.join("notes.txt");
        fs::write(&not_gguf, b"hi").unwrap();
        assert!(resolve_existing_path(not_gguf.to_str().unwrap()).is_err());

        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(resolve_existing_path(empty.to_str().unwrap()).is_err());
        assert!(resolve_existing_path(root.join("missing.gguf").to_str().unwrap()).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reuses_verified_external_copy_via_link_without_downloading() {
        let root = scratch_dir("reuse");
        let ext_dir = root.join("external");
        let store_dir = root.join("store");
        fs::create_dir_all(&ext_dir).unwrap();
        let data = b"fake-gguf-weights-content";
        let ext_file = ext_dir.join("test.gguf");
        fs::write(&ext_file, data).unwrap();
        let digest = sha256_file(&ext_file).unwrap();
        let model = test_catalog_model("handy-computer/test-gguf", "test.gguf", data.len() as u64, Box::leak(digest.into_boxed_str()));

        let installed = ensure_catalog_model_with_progress(&model, &store_dir, "http://127.0.0.1:1", &[ext_file.clone()], |_, _| {}).unwrap();
        assert_eq!(installed, store_dir.join("test.gguf"));
        assert_eq!(fs::read(&installed).unwrap(), data);
        assert!(verified_marker_path(&installed).is_file());

        delete_model_in(&model, &store_dir).unwrap();
        assert!(!installed.exists());
        assert!(!verified_marker_path(&installed).exists());
        assert!(ext_file.is_file(), "deleting a symlinked copy never removes the external original");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn downloads_resumable_reports_progress_and_verifies_sha256() {
        let root = scratch_dir("download");
        let store_dir = root.join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        // Seed a partial file with the first 10 bytes to exercise HTTP Range resume.
        fs::write(store_dir.join("resume.gguf.part"), &payload[..10]).unwrap();
        let digest: String = Sha256::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
        let model = test_catalog_model("handy-computer/resume-gguf", "resume.gguf", payload.len() as u64, Box::leak(digest.into_boxed_str()));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("GET /handy-computer/resume-gguf/resolve/rev1/resume.gguf"), "{req}");
            assert!(req.to_ascii_lowercase().contains("range: bytes=10-"), "{req}");
            let rest = &payload[10..];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len() - 1,
                payload.len(),
                rest.len()
            );
            stream.write_all(hdr.as_bytes()).unwrap();
            stream.write_all(rest).unwrap();
        });

        let mut progress = Vec::new();
        let installed = ensure_catalog_model_with_progress(&model, &store_dir, &format!("http://{addr}"), &[], |done, total| {
            progress.push((done, total));
        })
        .unwrap();
        assert_eq!(fs::read(&installed).unwrap(), payload);
        assert!(!store_dir.join("resume.gguf.part").exists());
        assert_eq!(progress.last(), Some(&(payload.len() as u64, payload.len() as u64)));
        server.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_corrupt_download_and_removes_partial() {
        let root = scratch_dir("corrupt");
        let store_dir = root.join("store");
        let payload = b"corrupted-bytes";
        let model = test_catalog_model(
            "handy-computer/bad-gguf",
            "bad.gguf",
            payload.len() as u64,
            "0000000000000000000000000000000000000000000000000000000000000000",
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len());
            stream.write_all(hdr.as_bytes()).unwrap();
            stream.write_all(payload).unwrap();
        });

        let err = ensure_catalog_model_with_progress(&model, &store_dir, &format!("http://{addr}"), &[], |_, _| {}).unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!store_dir.join("bad.gguf").exists());
        assert!(!store_dir.join("bad.gguf.part").exists());
        server.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
