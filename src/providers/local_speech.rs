//! Local on-device speech-to-text, modeled after T3 Code's dictation pipeline:
//! pinned `@handy-computer/models` GGUF weights downloaded from Hugging Face (reusing copies
//! already in T3 Code, Handy, or the Hugging Face cache) and run locally via the prebuilt
//! `handy-computer/transcribe.cpp` native library (`libtranscribe`), loaded on demand.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::{Model, Speech, SpeechProvider};
use crate::i18n::tkey;
use crate::{audio, config};

pub const DEFAULT_MODEL: &str = "handy-computer/parakeet-unified-en-0.6b-gguf";

const ENGINE_VERSION: &str = "0.5.2";
const ENGINE_RELEASE_BASE: &str = "https://github.com/handy-computer/transcribe.cpp/releases/download/v0.5.2";
const HF_BASE: &str = "https://huggingface.co";
const DOWNLOAD_ATTEMPTS: usize = 3;

#[derive(Clone, Copy)]
pub struct CatalogModel {
    pub id: &'static str,
    pub revision: &'static str,
    pub filename: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

/// Pinned GGUF speech models from T3 Code's `@handy-computer/models` catalog.
pub const CATALOG: &[CatalogModel] = &[
    CatalogModel {
        id: "handy-computer/parakeet-unified-en-0.6b-gguf",
        revision: "7e948f21b7bdbac698d3318db9d350f1096f3b6c",
        filename: "parakeet-unified-en-0.6b-Q8_0.gguf",
        size: 731_357_568,
        sha256: "4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795",
    },
    CatalogModel {
        id: "handy-computer/nemotron-3.5-asr-streaming-0.6b-gguf",
        revision: "6d44e540bc31b0de1dbe174a3cea87f53a7f22fb",
        filename: "nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf",
        size: 751_094_240,
        sha256: "b94545b313b3223fda7b2857a52681da813935c2127643d1e9ff0c23d988089c",
    },
    CatalogModel {
        id: "handy-computer/parakeet-ultra-gguf",
        revision: "39eeb55181f0d354fd934f06e92fd8d5037fed8e",
        filename: "parakeet-ultra-Q8_0.gguf",
        size: 740_363_168,
        sha256: "007a59761e9258779f189df396b50d12b83bb5b79e66df4b955c230d2f2a0a59",
    },
    CatalogModel {
        id: "handy-computer/canary-180m-flash-gguf",
        revision: "46b86384d1db59108d6e060a0fc00924cb58499f",
        filename: "canary-180m-flash-Q8_0.gguf",
        size: 218_447_648,
        sha256: "f942ab746040b531a29ab78ca3afc8dc9564efd8e4c942b5541e53644be9c408",
    },
    CatalogModel {
        id: "handy-computer/whisper-base-gguf",
        revision: "e0f69524f648720eca44c024d1d0dbb7027d1fa0",
        filename: "whisper-base-Q8_0.gguf",
        size: 84_962_880,
        sha256: "81c069428bc8a24551a8169cf31cf09bcfd9d4cf50389ae281323c9aa9648c81",
    },
    CatalogModel {
        id: "handy-computer/whisper-medium-gguf",
        revision: "ec78f06fded51aa82cde751678b78f76f78c8b7f",
        filename: "whisper-medium-Q8_0.gguf",
        size: 831_538_144,
        sha256: "09e6a65e7de377aa5b10bae24608bc6f8ca2ed04b3993ef10d4a02bcd9a82adf",
    },
];

pub const SPEECH: Speech = Speech {
    default_model: DEFAULT_MODEL,
    models: &[
        Model { id: DEFAULT_MODEL, name: "Parakeet Unified 0.6B (Local)", note: tkey("providers.note.local_parakeet_en") },
        Model {
            id: "handy-computer/nemotron-3.5-asr-streaming-0.6b-gguf",
            name: "Nemotron Streaming 3.5 (Local)",
            note: tkey("providers.note.local_nemotron"),
        },
        Model { id: "handy-computer/parakeet-ultra-gguf", name: "Parakeet Ultra (Local)", note: tkey("providers.note.local_parakeet_ultra") },
        Model { id: "handy-computer/canary-180m-flash-gguf", name: "Canary 180M Flash (Local)", note: tkey("providers.note.local_canary") },
        Model { id: "handy-computer/whisper-base-gguf", name: "Whisper Base (Local)", note: tkey("providers.note.local_whisper_base") },
        Model { id: "handy-computer/whisper-medium-gguf", name: "Whisper Medium (Local)", note: tkey("providers.note.local_whisper_medium") },
    ],
    build: |config| Ok(Box::new(LocalSpeech { model: config.voice_model.clone() })),
};

pub fn catalog_entry(id: &str) -> Option<&'static CatalogModel> {
    CATALOG.iter().find(|m| m.id == id)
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

fn resolve_model_path(model_spec: &str) -> Result<PathBuf, String> {
    let trimmed = model_spec.trim();
    if let Some(entry) = catalog_entry(trimmed) {
        return ensure_catalog_model(entry, &models_dir(), HF_BASE, &known_external_copies(entry));
    }
    // Custom local .gguf path entered via "Other…".
    let expanded = expand_tilde(trimmed);
    if expanded.is_file() {
        return Ok(expanded);
    }
    Err(format!("Unknown local speech model “{trimmed}”. Pick a listed model or enter a path to a local .gguf file."))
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

fn ensure_catalog_model(model: &CatalogModel, dir: &Path, hf_base: &str, external_copies: &[PathBuf]) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create speech model dir: {e}"))?;
    let final_path = dir.join(model.filename);
    if verified_path(model, &final_path)? {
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
                return Ok(final_path);
            }
        }
    }

    let url = format!("{}/{}/resolve/{}/{}", hf_base.trim_end_matches('/'), model.id, model.revision, model.filename);
    let partial = dir.join(format!("{}.part", model.filename));
    eprintln!("[speech] Downloading {} ({:.0} MB)…", model.filename, model.size as f64 / 1_000_000.0);
    download_resumable(&url, &partial, model.size)?;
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
fn download_resumable(url: &str, partial: &Path, expected_size: u64) -> Result<(), String> {
    let agent = download_agent();
    let mut failures = 0usize;
    loop {
        let offset = file_size(partial).unwrap_or(0);
        if offset == expected_size {
            return Ok(());
        }
        if offset > expected_size {
            let _ = fs::remove_file(partial);
            continue;
        }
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
                }
                Err(e) => {
                    read_err = Some(e);
                    break;
                }
            }
        }
        let _ = file.flush();
        if received == expected_size {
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

    #[test]
    fn catalog_matches_listed_speech_models() {
        for m in SPEECH.models {
            let entry = catalog_entry(m.id).unwrap_or_else(|| panic!("missing catalog entry for {}", m.id));
            assert_eq!(entry.sha256.len(), 64);
            assert!(entry.size > 0);
            assert!(entry.filename.ends_with(".gguf"));
        }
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
        let model = CatalogModel {
            id: "handy-computer/test-gguf",
            revision: "deadbeef",
            filename: "test.gguf",
            size: data.len() as u64,
            sha256: Box::leak(digest.into_boxed_str()),
        };

        let installed = ensure_catalog_model(&model, &store_dir, "http://127.0.0.1:1", &[ext_file.clone()]).unwrap();
        assert_eq!(installed, store_dir.join("test.gguf"));
        assert_eq!(fs::read(&installed).unwrap(), data);
        assert!(verified_marker_path(&installed).is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn downloads_resumable_and_verifies_sha256() {
        let root = scratch_dir("download");
        let store_dir = root.join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        // Seed a partial file with the first 10 bytes to exercise HTTP Range resume.
        fs::write(store_dir.join("resume.gguf.part"), &payload[..10]).unwrap();
        let digest: String = Sha256::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
        let model = CatalogModel {
            id: "handy-computer/resume-gguf",
            revision: "rev1",
            filename: "resume.gguf",
            size: payload.len() as u64,
            sha256: Box::leak(digest.into_boxed_str()),
        };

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

        let installed = ensure_catalog_model(&model, &store_dir, &format!("http://{addr}"), &[]).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), payload);
        assert!(!store_dir.join("resume.gguf.part").exists());
        server.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_corrupt_download_and_removes_partial() {
        let root = scratch_dir("corrupt");
        let store_dir = root.join("store");
        let payload = b"corrupted-bytes";
        let model = CatalogModel {
            id: "handy-computer/bad-gguf",
            revision: "rev1",
            filename: "bad.gguf",
            size: payload.len() as u64,
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        };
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

        let err = ensure_catalog_model(&model, &store_dir, &format!("http://{addr}"), &[]).unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!store_dir.join("bad.gguf").exists());
        assert!(!store_dir.join("bad.gguf.part").exists());
        server.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
