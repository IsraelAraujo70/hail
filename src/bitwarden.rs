//! Bitwarden as a password source and save destination, through the `bw` CLI.
//!
//! Each connected Bitwarden account gets its own `BITWARDENCLI_APPDATA_DIR` under Hail's config
//! folder, while its session key lives in one macOS Keychain item shared across all external
//! password sources (`dev.voicebrowser.app.sessions`), gated at the app level by Touch ID
//! (`LocalAuthentication`). Neither the master password nor the session key ever touches a file,
//! a log, the conversation, or the model.
//!
//! One `bw` call per action, off the UI thread, with a 10-second timeout so a hung CLI never
//! blocks the Hail Keychain.

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::chrome::Login;
use crate::config::Config;
use crate::i18n::{tr, tr_with};
use crate::persona::Persona;
use crate::vault::{Account, LoginSource, SaveStatus, SourceState};

/// Stable [`LoginSource::id`] persisted in `Persona::save_to`.
pub const SOURCE_ID: &str = "bitwarden";

/// Default timeout for any `bw` CLI subprocess before Hail kills it and reports "Bitwarden didn't answer".
pub const BW_TIMEOUT: Duration = Duration::from_secs(10);

/// Periodic sync interval while an account is unlocked.
pub const SYNC_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Default idle lock timeout in minutes (adjustable in Settings → Passwords).
pub const DEFAULT_LOCK_TIMEOUT_MINS: u32 = 15;

/// A secret kept only in memory: never printed in Debug output and zeroed on drop.
#[derive(Clone, PartialEq, Eq)]
struct Secret(String);

impl Secret {
    fn new(s: String) -> Self {
        Self(s)
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn zero_string(s: &mut String) {
    // SAFETY: overwriting UTF-8 bytes with 0x00 leaves valid UTF-8 (all NULs) before freeing.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}

impl Drop for Secret {
    fn drop(&mut self) {
        zero_string(&mut self.0);
    }
}

// ── Persistent non-secret metadata (saved in config.json) ───────────────────

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct OrgInfo {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CollectionInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub organization_id: String,
}

/// Non-secret metadata for a connected Bitwarden account. No password, API secret, or session key
/// ever lives here.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BitwardenAccount {
    /// 32-char hex id; also names the isolated `BITWARDENCLI_APPDATA_DIR`.
    pub id: String,
    /// Display email (or client label until `bw status` supplies the email).
    pub email: String,
    /// Custom server URL (self-hosted or EU, e.g. `https://vault.bitwarden.eu`); empty = default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    /// Cached organizations from the last sync, for the scope picker while locked.
    #[serde(default)]
    pub organizations: Vec<OrgInfo>,
    /// Cached collections from the last sync, for the scope picker while locked.
    #[serde(default)]
    pub collections: Vec<CollectionInfo>,
}

/// Which subset of a Bitwarden account a persona may fill from.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Scope {
    All,
    Personal,
    Organization {
        id: String,
        #[serde(default)]
        name: String,
    },
    Collection {
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        organization_id: String,
    },
}

impl Scope {
    pub fn matches(&self, org_id: Option<&str>, collection_ids: &[String]) -> bool {
        let org = org_id.filter(|s| !s.is_empty());
        match self {
            Scope::All => true,
            Scope::Personal => org.is_none(),
            Scope::Organization { id, .. } => org == Some(id.as_str()),
            Scope::Collection { id, .. } => collection_ids.iter().any(|c| c == id),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Scope::All => tr("bw.scope.all").into(),
            Scope::Personal => tr("bw.scope.personal").into(),
            Scope::Organization { name, id } => {
                let shown = if name.is_empty() { id.as_str() } else { name.as_str() };
                tr_with("bw.scope.org", &[("name", &shown)])
            }
            Scope::Collection { name, id, .. } => {
                let shown = if name.is_empty() { id.as_str() } else { name.as_str() };
                tr_with("bw.scope.collection", &[("name", &shown)])
            }
        }
    }
}

/// Binding stored on a `Persona`: which Bitwarden account and vault scope it uses.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PersonaBitwarden {
    pub account_id: String,
    pub scope: Scope,
}

/// Bitwarden CLI two-step login methods (`bw login --method <n>`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TwoStepMethod {
    #[default]
    Authenticator = 0,
    Email = 1,
    YubiKey = 3,
}

impl TwoStepMethod {
    pub const ALL: [TwoStepMethod; 3] = [TwoStepMethod::Authenticator, TwoStepMethod::Email, TwoStepMethod::YubiKey];

    pub fn code(self) -> &'static str {
        match self {
            TwoStepMethod::Authenticator => "0",
            TwoStepMethod::Email => "1",
            TwoStepMethod::YubiKey => "3",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TwoStepMethod::Authenticator => tr("bw.2fa.authenticator"),
            TwoStepMethod::Email => tr("bw.2fa.email"),
            TwoStepMethod::YubiKey => tr("bw.2fa.yubikey"),
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        match s {
            "0" => Some(TwoStepMethod::Authenticator),
            "1" => Some(TwoStepMethod::Email),
            "3" => Some(TwoStepMethod::YubiKey),
            _ => None,
        }
    }
}

/// Current lock state of a connected Bitwarden account in this Hail process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockState {
    /// Locked: session key (if kept) sits in the Keychain behind Touch ID; nothing is in memory.
    Locked,
    /// Unlocked in memory and ready to answer fills.
    Unlocked,
    /// Session ended elsewhere or no Keychain session exists: needs master password again.
    NeedsMasterPassword,
}

/// Errors from Bitwarden CLI operations, classified into the user-visible states of issue #49.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BwError {
    NotInstalled,
    Locked,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    TouchIdCancelled,
    SessionExpired,
    /// Bitwarden sent a new-device verification OTP to the login email and `bw` is waiting for it.
    DeviceVerificationRequired,
    /// Two-step login code is required. `needs_method` is true when the user must choose among
    /// multiple 2FA providers (or when `bw` exited non-interactively without a selected provider).
    TwoStepRequired {
        message: String,
        needs_method: bool,
    },
    WrongCredentials(String),
    TrustedDevice,
    Timeout,
    CliError(String),
}

impl BwError {
    pub fn user_message(&self) -> String {
        match self {
            BwError::NotInstalled => tr("bw.err.not_installed").into(),
            BwError::Locked => tr("bw.err.locked").into(),
            BwError::TouchIdCancelled => tr("bw.err.touch_id_cancelled").into(),
            BwError::SessionExpired => tr("bw.err.session_expired").into(),
            BwError::DeviceVerificationRequired => tr("bw.err.device_verification").into(),
            BwError::TwoStepRequired { message, .. } => {
                if message.is_empty() { tr("bw.err.two_step").into() } else { message.clone() }
            }
            BwError::WrongCredentials(msg) => {
                if msg.is_empty() { tr("bw.err.wrong_credentials").into() } else { msg.clone() }
            }
            BwError::TrustedDevice => tr("bw.err.trusted_device").into(),
            BwError::Timeout => tr("bw.err.timeout").into(),
            BwError::CliError(msg) => msg.clone(),
        }
    }

    /// Whether the error should trigger the horizontal field shake in Settings.
    pub fn shakes_field(&self) -> bool {
        matches!(self, BwError::WrongCredentials(_))
    }
}

impl fmt::Display for BwError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.user_message())
    }
}

/// Parameters for connecting a Bitwarden account. Contains sensitive values — never log or format.
pub struct ConnectRequest {
    pub email: String,
    pub master_password: String,
    pub use_api_key: bool,
    pub client_id: String,
    pub client_secret: String,
    pub server: String,
    pub two_step_method: Option<TwoStepMethod>,
    pub two_step_code: String,
    /// Reuse an existing local account id when retrying 2FA or reconnecting.
    pub existing_id: Option<String>,
}

impl fmt::Debug for ConnectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectRequest")
            .field("email", &self.email)
            .field("use_api_key", &self.use_api_key)
            .field("server", &self.server)
            .field("two_step_method", &self.two_step_method)
            .field("master_password", &"[REDACTED]")
            .field("client_secret", &"[REDACTED]")
            .field("two_step_code", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ConnectRequest {
    fn drop(&mut self) {
        zero_string(&mut self.master_password);
        zero_string(&mut self.client_secret);
        zero_string(&mut self.two_step_code);
    }
}

/// Result of a Bitwarden-aware lookup across all sources for one page.
#[derive(Clone, Debug, PartialEq)]
pub struct LookupOutcome {
    pub accounts: Vec<Account>,
    /// Non-fatal Bitwarden warning/error (e.g. Timeout while Hail Keychain still has accounts,
    /// or SessionExpired when Bitwarden needs the master password again).
    pub bw_error: Option<BwError>,
    /// Whether the tab's persona is configured to use Bitwarden.
    pub persona_uses_bitwarden: bool,
}

// ── Single Keychain item for all external source sessions ───────────────────

mod sessions {
    use std::collections::BTreeMap;

    #[cfg(all(target_os = "macos", not(test)))]
    mod backend {
        use security_framework::passwords as kc;

        const DEFAULT_SERVICE: &str = "dev.voicebrowser.app.sessions";
        const ACCOUNT: &str = "sessions";
        const NOT_FOUND: i32 = -25300;

        fn service() -> String {
            std::env::var("VOICE_BROWSER_SESSIONS_SERVICE").unwrap_or_else(|_| DEFAULT_SERVICE.into())
        }

        pub fn load_raw() -> Result<Option<Vec<u8>>, String> {
            match kc::get_generic_password(&service(), ACCOUNT) {
                Ok(v) => Ok(Some(v)),
                Err(e) if e.code() == NOT_FOUND => Ok(None),
                Err(e) => Err(format!("Keychain read failed: {e}")),
            }
        }

        pub fn save_raw(data: &[u8]) -> Result<(), String> {
            kc::set_generic_password(&service(), ACCOUNT, data).map_err(|e| format!("Keychain write failed: {e}"))
        }

        pub fn delete_raw() -> Result<(), String> {
            match kc::delete_generic_password(&service(), ACCOUNT) {
                Err(e) if e.code() != NOT_FOUND => Err(format!("Keychain delete failed: {e}")),
                _ => Ok(()),
            }
        }
    }

    // Non-macOS and unit tests: strictly in-memory, never touches a file or the user's Keychain.
    #[cfg(any(not(target_os = "macos"), test))]
    mod backend {
        use std::sync::{Mutex, OnceLock};

        fn store() -> &'static Mutex<Option<Vec<u8>>> {
            static STORE: OnceLock<Mutex<Option<Vec<u8>>>> = OnceLock::new();
            STORE.get_or_init(|| Mutex::new(None))
        }

        pub fn load_raw() -> Result<Option<Vec<u8>>, String> {
            Ok(store().lock().unwrap().clone())
        }

        pub fn save_raw(data: &[u8]) -> Result<(), String> {
            *store().lock().unwrap() = Some(data.to_vec());
            Ok(())
        }

        pub fn delete_raw() -> Result<(), String> {
            *store().lock().unwrap() = None;
            Ok(())
        }
    }

    fn key(account_id: &str) -> String {
        format!("bitwarden:{account_id}")
    }

    fn zero_bytes(buf: &mut Vec<u8>) {
        for b in buf.iter_mut() {
            // SAFETY: volatile write to owned byte buffer prevents dead-store elimination.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        buf.clear();
    }

    fn load_map() -> Result<BTreeMap<String, String>, String> {
        match backend::load_raw()? {
            None => Ok(BTreeMap::new()),
            Some(mut bytes) => {
                let res = serde_json::from_slice(&bytes).map_err(|e| format!("session store unreadable: {e}"));
                zero_bytes(&mut bytes);
                res
            }
        }
    }

    fn save_map(map: &BTreeMap<String, String>) -> Result<(), String> {
        if map.is_empty() {
            return backend::delete_raw();
        }
        let mut json = serde_json::to_vec(map).map_err(|e| e.to_string())?;
        let res = backend::save_raw(&json);
        zero_bytes(&mut json);
        res
    }

    pub fn get(account_id: &str) -> Result<Option<String>, String> {
        Ok(load_map()?.remove(&key(account_id)))
    }

    pub fn set(account_id: &str, session: &str) -> Result<(), String> {
        let mut map = load_map()?;
        map.insert(key(account_id), session.to_owned());
        save_map(&map)
    }

    pub fn remove(account_id: &str) -> Result<(), String> {
        let mut map = load_map()?;
        if map.remove(&key(account_id)).is_some() {
            save_map(&map)?;
        }
        Ok(())
    }
}

/// Pluggable backing store for sessions and Touch ID, so tests can run isolated without touching
/// the real macOS Keychain or showing a system Touch ID sheet.
trait SessionStore: Send + Sync {
    fn get(&self, account_id: &str) -> Result<Option<String>, String>;
    fn set(&self, account_id: &str, session: &str) -> Result<(), String>;
    fn remove(&self, account_id: &str) -> Result<(), String>;
}

struct KeychainSessionStore;

impl SessionStore for KeychainSessionStore {
    fn get(&self, account_id: &str) -> Result<Option<String>, String> {
        sessions::get(account_id)
    }
    fn set(&self, account_id: &str, session: &str) -> Result<(), String> {
        sessions::set(account_id, session)
    }
    fn remove(&self, account_id: &str) -> Result<(), String> {
        sessions::remove(account_id)
    }
}

trait TouchIdGate: Send + Sync {
    /// Prompt the user via Touch ID (or macOS device-owner authentication).
    /// Returns `Ok(())` if verified, `Err(BwError::TouchIdCancelled)` if dismissed/failed.
    fn verify(&self, reason: &str) -> Result<(), BwError>;
}

struct SystemTouchId;

impl TouchIdGate for SystemTouchId {
    fn verify(&self, reason: &str) -> Result<(), BwError> {
        platform::verify_touch_id(reason)
    }
}

// ── macOS LocalAuthentication + sleep/screen-lock observers ─────────────────

#[cfg(target_os = "macos")]
mod platform {
    use std::ptr;
    use std::sync::mpsc;
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::NSString;

    use super::BwError;

    #[link(name = "LocalAuthentication", kind = "framework")]
    unsafe extern "C" {}

    /// App-level Touch ID (with macOS login password fallback when Touch ID isn't enrolled).
    /// Policy 2 = `LAPolicyDeviceOwnerAuthentication`.
    pub fn verify_touch_id(reason: &str) -> Result<(), BwError> {
        let cls = AnyClass::get(c"LAContext").or_else(|| {
            // Ensure LocalAuthentication.framework is loaded even if the linker stripped unused frameworks.
            // SAFETY: static NUL-terminated system framework path passed to dlopen.
            unsafe {
                libc::dlopen(
                    c"/System/Library/Frameworks/LocalAuthentication.framework/LocalAuthentication".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_GLOBAL,
                );
            }
            AnyClass::get(c"LAContext")
        });
        let Some(cls) = cls else {
            return Err(BwError::TouchIdCancelled);
        };
        let policy: isize = 2;
        // SAFETY: `LAContext` is thread-safe; `canEvaluatePolicy:error:` accepts NULL for `error`,
        // and `evaluatePolicy:localizedReason:reply:` invokes its reply block on a private queue.
        unsafe {
            let ctx: Retained<AnyObject> = msg_send![cls, new];
            let can: Bool = msg_send![&*ctx, canEvaluatePolicy: policy, error: ptr::null_mut::<*mut AnyObject>()];
            if !can.as_bool() {
                return Err(BwError::TouchIdCancelled);
            }
            let (tx, rx) = mpsc::channel::<bool>();
            let reply = RcBlock::new(move |ok: Bool, _err: *mut AnyObject| {
                let _ = tx.send(ok.as_bool());
            });
            let reason_ns = NSString::from_str(reason);
            let _: () = msg_send![&*ctx, evaluatePolicy: policy, localizedReason: &*reason_ns, reply: &*reply];
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(true) => Ok(()),
                _ => Err(BwError::TouchIdCancelled),
            }
        }
    }

    /// Registers macOS sleep and screen-lock observers so Bitwarden locks immediately on sleep or
    /// screen lock. Must be called once from the main thread.
    pub fn observe_system_lock(on_lock: impl Fn() + Send + Sync + 'static) {
        let on_lock = std::sync::Arc::new(on_lock);
        let null: *const AnyObject = ptr::null();
        // SAFETY: `NSWorkspace.sharedWorkspace.notificationCenter` and
        // `NSDistributedNotificationCenter.defaultCenter` retain the block until the returned
        // observer token is removed; we intentionally keep the tokens for the app's lifetime.
        unsafe {
            if let Some(ws_cls) = AnyClass::get(c"NSWorkspace") {
                let ws: Option<Retained<AnyObject>> = msg_send![ws_cls, sharedWorkspace];
                if let Some(ws) = ws {
                    let nc: Option<Retained<AnyObject>> = msg_send![&*ws, notificationCenter];
                    if let Some(nc) = nc {
                        for name_str in [
                            "NSWorkspaceWillSleepNotification",
                            "NSWorkspaceScreensDidSleepNotification",
                            "NSWorkspaceSessionDidResignActiveNotification",
                        ] {
                            let cb = on_lock.clone();
                            let block = RcBlock::new(move |_notif: *mut AnyObject| cb());
                            let name = NSString::from_str(name_str);
                            let token: Option<Retained<AnyObject>> = msg_send![&*nc, addObserverForName: &*name, object: null, queue: null, usingBlock: &*block];
                            std::mem::forget(token);
                        }
                    }
                }
            }
            if let Some(dnc_cls) = AnyClass::get(c"NSDistributedNotificationCenter") {
                let dnc: Option<Retained<AnyObject>> = msg_send![dnc_cls, defaultCenter];
                if let Some(dnc) = dnc {
                    let cb = on_lock.clone();
                    let block = RcBlock::new(move |_notif: *mut AnyObject| cb());
                    let name = NSString::from_str("com.apple.screenIsLocked");
                    let token: Option<Retained<AnyObject>> = msg_send![&*dnc, addObserverForName: &*name, object: null, queue: null, usingBlock: &*block];
                    std::mem::forget(token);
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::BwError;

    /// Non-macOS has no Touch ID; sessions aren't persisted in Keychain, so unlock uses the
    /// master password (or proceeds in memory when already present).
    pub fn verify_touch_id(_reason: &str) -> Result<(), BwError> {
        Ok(())
    }

    pub fn observe_system_lock(_on_lock: impl Fn() + Send + Sync + 'static) {}
}

// ── Binary discovery & isolated appdata directory ───────────────────────────

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Finds the `bw` CLI binary: user-configured path first (if set), then `PATH`, then common
/// macOS/Linux install paths (GUI apps on macOS don't inherit shell PATH).
pub fn find_bw(configured: &str) -> Option<PathBuf> {
    let custom = configured.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        return is_executable(&p).then_some(p);
    }
    if let Ok(env_bin) = std::env::var("VOICE_BROWSER_BW_BIN") {
        let p = PathBuf::from(env_bin.trim());
        if is_executable(&p) {
            return Some(p);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("bw");
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    let mut fallbacks = vec![
        PathBuf::from("/opt/homebrew/bin/bw"),
        PathBuf::from("/usr/local/bin/bw"),
        PathBuf::from("/usr/bin/bw"),
    ];
    if let Some(home) = dirs::home_dir() {
        fallbacks.push(home.join(".npm-global/bin/bw"));
        fallbacks.push(home.join(".volta/bin/bw"));
        fallbacks.push(home.join(".asdf/shims/bw"));
        fallbacks.push(home.join(".nvm/current/bin/bw"));
        fallbacks.push(home.join(".local/bin/bw"));
    }
    fallbacks.into_iter().find(|p| is_executable(p))
}

fn valid_account_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn appdata_dir(base_dir: &Path, account_id: &str) -> Result<PathBuf, BwError> {
    if !valid_account_id(account_id) {
        return Err(BwError::CliError("invalid Bitwarden account id".into()));
    }
    let dir = base_dir.join("bitwarden").join(account_id);
    std::fs::create_dir_all(&dir).map_err(|e| BwError::CliError(format!("couldn't prepare Bitwarden folder: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

/// Validates a custom Bitwarden server URL (self-hosted or EU). Rejects flags and non-web schemes.
pub fn validate_server_url(raw: &str) -> Result<Option<String>, BwError> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.starts_with('-') {
        return Err(BwError::CliError("server URL must start with https://".into()));
    }
    let candidate = if s.contains("://") { s.to_owned() } else { format!("https://{s}") };
    let u = url::Url::parse(&candidate).map_err(|_| BwError::CliError("invalid Bitwarden server URL".into()))?;
    let ok_scheme = u.scheme() == "https" || (u.scheme() == "http" && matches!(u.host_str(), Some("localhost" | "127.0.0.1")));
    if !ok_scheme || u.host_str().is_none() {
        return Err(BwError::CliError("Bitwarden server URL must use https://".into()));
    }
    Ok(Some(u.as_str().trim_end_matches('/').to_owned()))
}

// ── Subprocess execution with 10s timeout & secret hygiene ──────────────────

struct CmdOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for s in secrets {
        if !s.is_empty() && s.len() >= 3 {
            out = out.replace(s, "[REDACTED]");
        }
    }
    out
}

/// Strips ANSI escape codes and picks the most useful single line from `bw` output.
fn clean_cli_message(stderr: &str, stdout: &str, secrets: &[&str]) -> String {
    let raw = if !stderr.trim().is_empty() { stderr } else { stdout };
    let cleaned = strip_ansi(&scrub(raw, secrets));
    let mut lines: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("? ") && !l.starts_with("Could not find data file,"))
        .collect();
    // Drop generic trailing help hints from bw CLI.
    lines.retain(|l| !l.starts_with("Run `bw ") && !l.starts_with("For more information"));
    lines.join(" ").trim().to_owned()
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for nc in chars.by_ref() {
                if nc.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Runs one `bw` command with isolated appdata, zero ambient Bitwarden env vars, secrets ONLY in
/// child env (or optional stdin pipe), pipe draining on helper threads, and a hard kill timeout.
fn run_bw(
    bw_bin: &Path,
    appdata: &Path,
    args: &[&str],
    env_secrets: &[(&str, &str)],
    timeout: Duration,
) -> Result<CmdOutput, BwError> {
    run_bw_with_stdin(bw_bin, appdata, args, env_secrets, None, timeout)
}

fn run_bw_with_stdin(
    bw_bin: &Path,
    appdata: &Path,
    args: &[&str],
    env_secrets: &[(&str, &str)],
    stdin_data: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<CmdOutput, BwError> {
    let mut cmd = Command::new(bw_bin);
    cmd.args(args)
        .arg("--nointeraction")
        .env("BITWARDENCLI_APPDATA_DIR", appdata)
        .env("NO_COLOR", "1")
        .env_remove("BW_NOINTERACTION")
        .env_remove("BW_SESSION")
        .env_remove("BW_PASSWORD")
        .env_remove("BW_CLIENTID")
        .env_remove("BW_CLIENTSECRET")
        .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env_secrets {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BwError::NotInstalled
        } else {
            BwError::CliError(format!("couldn't start bw: {e}"))
        }
    })?;

    if let Some(mut payload) = stdin_data
        && let Some(mut in_pipe) = child.stdin.take()
    {
        std::thread::spawn(move || {
            let _ = in_pipe.write_all(&payload);
            payload.fill(0);
        });
    }

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = out_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = err_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(BwError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(BwError::CliError(format!("bw wait failed: {e}")));
            }
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(CmdOutput { success: status.success(), stdout, stderr })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptKind {
    DeviceVerification,
    TwoStepCode,
    TwoStepMethod,
}

/// Detects interactive `inquirer` prompts printed to stderr by `bw login`.
/// Matches the trailing colon so non-interactive error messages (e.g.
/// "Two-step login code required (authenticator).") are not mistaken for open prompts.
fn detect_prompt(raw_stderr: &str) -> Option<PromptKind> {
    let cleaned = strip_ansi(raw_stderr).to_ascii_lowercase();
    if cleaned.contains("enter otp sent to login email:")
        || (cleaned.contains("new device verification") && cleaned.contains(':'))
    {
        Some(PromptKind::DeviceVerification)
    } else if cleaned.contains("two-step login code:") {
        Some(PromptKind::TwoStepCode)
    } else if cleaned.contains("two-step login method:") {
        Some(PromptKind::TwoStepMethod)
    } else {
        None
    }
}

/// A live interactive `bw login` subprocess waiting on stdin for a verification code
/// (new-device email OTP or single-provider 2FA code). Holding the process open avoids
/// re-running `bw login` — which for new-device verification both ignores `--code` and
/// would trigger a second verification email.
struct PendingLogin {
    account_id: String,
    email: String,
    server: Option<String>,
    kind: PromptKind,
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stderr_buf: Arc<Mutex<String>>,
    stdout_thread: Option<std::thread::JoinHandle<String>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
}

impl PendingLogin {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

fn kill_child_tree(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl Drop for PendingLogin {
    fn drop(&mut self) {
        self.stdin.take();
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            kill_child_tree(&mut self.child);
        }
        // Don't block Drop waiting on pipe reader threads in case a detached grandchild held an fd.
        self.stdout_thread.take();
        self.stderr_thread.take();
    }
}

enum InteractiveStep {
    Exited(CmdOutput),
    Prompted(PendingLogin),
}

/// Spawns `bw login` without `--nointeraction` so `bw` can prompt for Bitwarden's new-device
/// email OTP (which `bw` CLI does not accept via `--code`) or a two-step login code.
fn spawn_interactive_login(
    bw_bin: &Path,
    appdata: &Path,
    args: &[&str],
    master_password: &str,
    account_id: &str,
    email: &str,
    server: Option<String>,
    timeout: Duration,
) -> Result<InteractiveStep, BwError> {
    let mut cmd = Command::new(bw_bin);
    cmd.args(args)
        .env("BITWARDENCLI_APPDATA_DIR", appdata)
        .env("NO_COLOR", "1")
        .env_remove("BW_NOINTERACTION")
        .env_remove("BW_SESSION")
        .env_remove("BW_PASSWORD")
        .env_remove("BW_CLIENTID")
        .env_remove("BW_CLIENTSECRET")
        .env("BW_PASSWORD", master_password)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BwError::NotInstalled
        } else {
            BwError::CliError(format!("couldn't start bw: {e}"))
        }
    })?;

    let stdin = child.stdin.take();
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = out_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let err_buf_clone = stderr_buf.clone();
    let err_thread = std::thread::spawn(move || {
        let mut chunk = [0u8; 1024];
        if let Some(ref mut r) = err_pipe {
            while let Ok(n) = r.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]);
                err_buf_clone.lock().unwrap().push_str(&text);
            }
        }
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                drop(stdin);
                let stdout = out_thread.join().unwrap_or_default();
                let _ = err_thread.join();
                let stderr = stderr_buf.lock().unwrap().clone();
                return Ok(InteractiveStep::Exited(CmdOutput { success: status.success(), stdout, stderr }));
            }
            Ok(None) => {
                let prompted = detect_prompt(&stderr_buf.lock().unwrap());
                if let Some(kind) = prompted {
                    if let Ok(Some(status)) = child.try_wait() {
                        drop(stdin);
                        let stdout = out_thread.join().unwrap_or_default();
                        let _ = err_thread.join();
                        let stderr = stderr_buf.lock().unwrap().clone();
                        return Ok(InteractiveStep::Exited(CmdOutput { success: status.success(), stdout, stderr }));
                    }
                    return Ok(InteractiveStep::Prompted(PendingLogin {
                        account_id: account_id.to_owned(),
                        email: email.to_owned(),
                        server,
                        kind,
                        child,
                        stdin,
                        stderr_buf,
                        stdout_thread: Some(out_thread),
                        stderr_thread: Some(err_thread),
                    }));
                }
                if Instant::now() >= deadline {
                    drop(stdin);
                    kill_child_tree(&mut child);
                    return Err(BwError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                drop(stdin);
                kill_child_tree(&mut child);
                return Err(BwError::CliError(format!("bw wait failed: {e}")));
            }
        }
    }
}

/// Writes `code` to a waiting interactive `bw login` process and waits for it to finish.
fn submit_pending_login(mut pending: PendingLogin, code: &str, timeout: Duration) -> Result<CmdOutput, BwError> {
    // Discard the pre-submission prompt text so post-submission error classification only inspects
    // what `bw` prints after receiving the code.
    pending.stderr_buf.lock().unwrap().clear();

    let mut line = format!("{code}\n").into_bytes();
    let write_res = if let Some(ref mut stdin) = pending.stdin {
        stdin.write_all(&line).and_then(|()| stdin.flush())
    } else {
        Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "login prompt closed"))
    };
    line.fill(0);
    if let Err(e) = write_res {
        return Err(BwError::CliError(format!("couldn't send verification code to bw: {e}")));
    }

    let deadline = Instant::now() + timeout;
    loop {
        match pending.child.try_wait() {
            Ok(Some(status)) => {
                pending.stdin.take();
                let stdout = pending.stdout_thread.take().and_then(|t| t.join().ok()).unwrap_or_default();
                if let Some(t) = pending.stderr_thread.take() {
                    let _ = t.join();
                }
                let stderr = pending.stderr_buf.lock().unwrap().clone();
                return Ok(CmdOutput { success: status.success(), stdout, stderr });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err(BwError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                return Err(BwError::CliError(format!("bw wait failed: {e}")));
            }
        }
    }
}

/// Classifies a failed `bw` command output into the specific states from issue #49.
fn classify_error(stderr: &str, stdout: &str, secrets: &[&str]) -> BwError {
    let msg = clean_cli_message(stderr, stdout, secrets);
    let lower = msg.to_ascii_lowercase();

    if lower.contains("trusted device")
        || lower.contains("device approval")
        || lower.contains("key connector")
        || lower.contains("master password is not set")
        || lower.contains("cannot use the cli")
        || lower.contains("can't be used from the cli")
        || lower.contains("sso with trusted")
    {
        return BwError::TrustedDevice;
    }

    if lower.contains("invalid master password")
        || lower.contains("username or password is incorrect")
        || lower.contains("two-step token is invalid")
        || lower.contains("invalid new device otp")
        || lower.contains("invalid token")
        || lower.contains("invalid_grant")
        || lower.contains("incorrect password")
        || lower.contains("wrong password")
        || lower.contains("invalid credentials")
        || lower.contains("invalid client")
        || lower.contains("client_secret")
        || lower == "login failed."
        || lower == "login failed"
        || ((lower.contains("two-step") || lower.contains("2fa") || lower.contains("two step"))
            && (lower.contains("invalid") || lower.contains("incorrect") || lower.contains("failed")))
        || ((lower.contains("otp") || lower.contains("verification code") || lower.contains("code"))
            && (lower.contains("invalid") || lower.contains("incorrect") || lower.contains("expired")))
    {
        return BwError::WrongCredentials(msg);
    }

    if lower.contains("new device verification")
        || lower.contains("new_device_verification")
        || lower.contains("enter otp sent to login email")
    {
        return BwError::DeviceVerificationRequired;
    }

    if lower.contains("no provider selected") || lower.contains("code is required") {
        return BwError::TwoStepRequired { message: tr("bw.err.two_step").into(), needs_method: true };
    }

    if (lower.contains("two-step") || lower.contains("2fa") || lower.contains("two step"))
        && (lower.contains("code") || lower.contains("required") || lower.contains("method") || lower.contains("authenticator"))
        && !lower.contains("invalid")
        && !lower.contains("incorrect")
        && !lower.contains("failed")
    {
        return BwError::TwoStepRequired { message: msg, needs_method: true };
    }

    if lower.contains("vault is locked")
        || lower.contains("you are not logged in")
        || lower.contains("invalid session")
        || lower.contains("mac failed")
        || lower.contains("unauthenticated")
    {
        return BwError::SessionExpired;
    }

    BwError::CliError(if msg.is_empty() { "Bitwarden command failed".into() } else { msg })
}

// ── JSON models returned by `bw` (NO password field on list items!) ─────────

#[derive(Deserialize)]
struct BwStatus {
    status: String,
    #[serde(rename = "userEmail", default)]
    user_email: Option<String>,
}

#[derive(Deserialize)]
struct BwOrg {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct BwCollection {
    id: String,
    name: String,
    #[serde(rename = "organizationId", default)]
    organization_id: Option<String>,
}

/// Deserializes `bw list items --url <url>`: deliberately omits `login.password` so passwords are
/// never even allocated during `find`.
#[derive(Deserialize)]
struct BwListItem {
    id: String,
    #[serde(rename = "organizationId", default)]
    organization_id: Option<String>,
    #[serde(rename = "type", default)]
    item_type: u8,
    #[serde(rename = "collectionIds", default)]
    collection_ids: Vec<String>,
    #[serde(rename = "deletedDate", default)]
    deleted_date: Option<String>,
    #[serde(default)]
    login: Option<BwListLogin>,
}

#[derive(Deserialize)]
struct BwListLogin {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    uris: Vec<BwUri>,
}

#[derive(Deserialize)]
struct BwUri {
    #[serde(default)]
    uri: Option<String>,
}

/// Deserializes `bw get item <id>` ONLY during `reveal`, right before filling.
#[derive(Deserialize)]
struct BwRevealItem {
    #[serde(rename = "deletedDate", default)]
    deleted_date: Option<String>,
    #[serde(default)]
    login: Option<BwRevealLogin>,
}

#[derive(Deserialize)]
struct BwRevealLogin {
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    uris: Vec<BwUri>,
}

/// Cached item metadata in memory (ids, usernames, org/collections, https origins — NEVER passwords).
#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedItem {
    id: String,
    username: String,
    organization_id: Option<String>,
    collection_ids: Vec<String>,
    origins: Vec<String>,
}

/// Extracts exact `https://` origins from a Bitwarden item's URIs. Non-https URIs are dropped.
fn https_origins(uris: &[BwUri]) -> Vec<String> {
    let mut out = Vec::new();
    for u in uris {
        let Some(raw) = u.uri.as_deref() else { continue };
        let Ok(parsed) = url::Url::parse(raw.trim()) else { continue };
        if parsed.scheme() != "https" {
            continue;
        }
        let origin = parsed.origin().ascii_serialization();
        if !out.contains(&origin) {
            out.push(origin);
        }
    }
    out
}

fn parse_list_items(json: &str, expected_origin: &str) -> Result<Vec<CachedItem>, BwError> {
    let raw: Vec<BwListItem> = serde_json::from_str(json).map_err(|e| BwError::CliError(format!("unreadable Bitwarden items: {e}")))?;
    let mut out = Vec::new();
    for item in raw {
        // Type 1 = Login; ignore deleted/trashed items.
        if item.item_type != 1 || item.deleted_date.is_some() {
            continue;
        }
        let Some(login) = item.login else { continue };
        let origins = https_origins(&login.uris);
        if !origins.iter().any(|o| o == expected_origin) {
            continue;
        }
        out.push(CachedItem {
            id: item.id,
            username: login.username.unwrap_or_default(),
            organization_id: item.organization_id.filter(|s| !s.is_empty()),
            collection_ids: item.collection_ids,
            origins,
        });
    }
    Ok(out)
}

// ── Runtime Manager ─────────────────────────────────────────────────────────

struct RuntimeAccount {
    lock_state: LockState,
    session: Option<Secret>,
    last_active: Option<Instant>,
    last_sync: Option<Instant>,
    /// Cached lookup results by `origin` -> metadata-only items (NEVER passwords).
    cache: HashMap<String, Vec<CachedItem>>,
}

impl Default for RuntimeAccount {
    fn default() -> Self {
        Self {
            lock_state: LockState::Locked,
            session: None,
            last_active: None,
            last_sync: None,
            cache: HashMap::new(),
        }
    }
}

struct State {
    bw_path: String,
    accounts: Vec<BitwardenAccount>,
    personas: Vec<Persona>,
    runtime: HashMap<String, RuntimeAccount>,
}

pub struct BitwardenManager {
    state: Mutex<State>,
    pending_login: Mutex<Option<PendingLogin>>,
    base_dir: PathBuf,
    timeout: Duration,
    sessions: Arc<dyn SessionStore>,
    touch_id: Arc<dyn TouchIdGate>,
}

impl BitwardenManager {
    fn new(base_dir: PathBuf, timeout: Duration, sessions: Arc<dyn SessionStore>, touch_id: Arc<dyn TouchIdGate>) -> Self {
        Self {
            state: Mutex::new(State {
                bw_path: String::new(),
                accounts: Vec::new(),
                personas: Vec::new(),
                runtime: HashMap::new(),
            }),
            pending_login: Mutex::new(None),
            base_dir,
            timeout,
            sessions,
            touch_id,
        }
    }

    pub fn sync_config(&self, cfg: &Config) {
        let mut st = self.state.lock().unwrap();
        st.bw_path = cfg.bw_path.clone();
        st.accounts = cfg.bitwarden_accounts.clone();
        st.personas = cfg.personas.clone();
        // Ensure runtime entries exist for all configured accounts, and drop removed ones.
        let ids: Vec<String> = st.accounts.iter().map(|a| a.id.clone()).collect();
        st.runtime.retain(|id, _| ids.contains(id));
        for id in ids {
            st.runtime.entry(id).or_default();
        }
    }

    pub fn lock_state(&self, account_id: &str) -> LockState {
        self.state.lock().unwrap().runtime.get(account_id).map_or(LockState::Locked, |r| r.lock_state)
    }

    pub fn any_unlocked(&self) -> bool {
        self.state.lock().unwrap().runtime.values().any(|r| r.lock_state == LockState::Unlocked)
    }

    /// Lock state for a persona's configured Bitwarden account, if any.
    pub fn persona_lock_state(&self, persona_id: &str) -> Option<LockState> {
        let st = self.state.lock().unwrap();
        let binding = st.personas.iter().find(|p| p.id == persona_id)?.bitwarden.as_ref()?;
        if !st.accounts.iter().any(|a| a.id == binding.account_id) {
            return None;
        }
        Some(st.runtime.get(&binding.account_id).map_or(LockState::Locked, |r| r.lock_state))
    }

    /// Connects a new (or re-authenticating) Bitwarden account and returns its updated non-secret
    /// metadata (with populated organizations and collections).
    pub fn connect(&self, req: ConnectRequest) -> Result<BitwardenAccount, BwError> {
        let configured = self.state.lock().unwrap().bw_path.clone();
        let bw_bin = find_bw(&configured).ok_or(BwError::NotInstalled)?;
        let account_id = req.existing_id.clone().filter(|id| valid_account_id(id)).unwrap_or_else(crate::persona::new_id);
        let appdata = appdata_dir(&self.base_dir, &account_id)?;

        let server = validate_server_url(&req.server)?;
        let email_trimmed = req.email.trim();
        if !req.use_api_key && (email_trimmed.is_empty() || email_trimmed.starts_with('-')) {
            return Err(BwError::WrongCredentials(tr("bw.err.email_required").into()));
        }
        if req.master_password.is_empty() {
            return Err(BwError::WrongCredentials(tr("bw.err.password_required").into()));
        }
        if req.use_api_key && (req.client_id.trim().is_empty() || req.client_secret.trim().is_empty()) {
            return Err(BwError::WrongCredentials(tr("bw.err.apikey_required").into()));
        }

        let secrets_slice: Vec<&str> = vec![req.master_password.as_str(), req.client_secret.as_str(), req.two_step_code.as_str()];
        let login_timeout = self.timeout.saturating_mul(3);

        let session_key = if req.use_api_key {
            self.pending_login.lock().unwrap().take();
            if let Some(ref url) = server {
                let out = run_bw(&bw_bin, &appdata, &["config", "server", url], &[], self.timeout)?;
                if !out.success {
                    return Err(classify_error(&out.stderr, &out.stdout, &[]));
                }
            }
            // Step 1: API key login (for SSO / passkey / Duo accounts).
            let login_out = run_bw(
                &bw_bin,
                &appdata,
                &["login", "--apikey"],
                &[("BW_CLIENTID", req.client_id.trim()), ("BW_CLIENTSECRET", req.client_secret.trim())],
                login_timeout,
            )?;
            if !login_out.success {
                let err = classify_error(&login_out.stderr, &login_out.stdout, &secrets_slice);
                // Ignore "already logged in" when retrying unlock with the same appdata dir.
                let already = login_out.stderr.to_ascii_lowercase().contains("already logged in")
                    || login_out.stdout.to_ascii_lowercase().contains("already logged in");
                if !already {
                    return Err(err);
                }
            }
            // Step 2: unlock with master password (always required by Bitwarden CLI).
            let unlock_out = run_bw(
                &bw_bin,
                &appdata,
                &["unlock", "--passwordenv", "BW_PASSWORD", "--raw"],
                &[("BW_PASSWORD", &req.master_password)],
                login_timeout,
            )?;
            if !unlock_out.success {
                return Err(classify_error(&unlock_out.stderr, &unlock_out.stdout, &secrets_slice));
            }
            unlock_out.stdout.trim().to_owned()
        } else {
            // Email + master password (with optional 2FA method/code or live new-device OTP prompt).
            let code_trimmed = req.two_step_code.trim();
            let existing_pending = {
                let mut guard = self.pending_login.lock().unwrap();
                let matches = guard.as_ref().is_some_and(|p| {
                    p.account_id == account_id && p.email == email_trimmed && p.server == server
                });
                if matches {
                    if code_trimmed.is_empty() && req.two_step_method.is_none() {
                        if guard.as_mut().is_some_and(|p| p.is_alive()) {
                            return Err(BwError::WrongCredentials(tr("bw.err.code_required").into()));
                        }
                        guard.take();
                        None
                    } else {
                        let mut p = guard.take().unwrap();
                        if p.is_alive() { Some(p) } else { None }
                    }
                } else {
                    guard.take();
                    None
                }
            };

            let out = if let Some(pending) = existing_pending {
                submit_pending_login(pending, code_trimmed, login_timeout)?
            } else {
                if let Some(method) = req.two_step_method
                    && method != TwoStepMethod::Email
                    && code_trimmed.is_empty()
                {
                    return Err(BwError::WrongCredentials(tr("bw.err.code_required").into()));
                }
                // Configure custom server URL if provided (self-hosted or EU).
                if let Some(ref url) = server {
                    let out = run_bw(&bw_bin, &appdata, &["config", "server", url], &[], self.timeout)?;
                    if !out.success {
                        return Err(classify_error(&out.stderr, &out.stdout, &[]));
                    }
                }
                let mut args: Vec<&str> = vec!["login", email_trimmed, "--passwordenv", "BW_PASSWORD", "--raw"];
                if let Some(method) = req.two_step_method {
                    args.push("--method");
                    args.push(method.code());
                    if !code_trimmed.is_empty() {
                        args.push("--code");
                        args.push(code_trimmed);
                    }
                }
                match spawn_interactive_login(
                    &bw_bin,
                    &appdata,
                    &args,
                    &req.master_password,
                    &account_id,
                    email_trimmed,
                    server.clone(),
                    login_timeout,
                )? {
                    InteractiveStep::Exited(out) => out,
                    InteractiveStep::Prompted(pending) => match pending.kind {
                        PromptKind::TwoStepMethod => {
                            drop(pending);
                            return Err(BwError::TwoStepRequired {
                                message: tr("bw.err.two_step").into(),
                                needs_method: true,
                            });
                        }
                        PromptKind::DeviceVerification => {
                            if !code_trimmed.is_empty() {
                                submit_pending_login(pending, code_trimmed, login_timeout)?
                            } else {
                                *self.pending_login.lock().unwrap() = Some(pending);
                                return Err(BwError::DeviceVerificationRequired);
                            }
                        }
                        PromptKind::TwoStepCode => {
                            if !code_trimmed.is_empty() {
                                submit_pending_login(pending, code_trimmed, login_timeout)?
                            } else {
                                let msg = if req.two_step_method == Some(TwoStepMethod::Email) {
                                    tr("bw.field.email_code_help").into()
                                } else {
                                    tr("bw.err.two_step").into()
                                };
                                *self.pending_login.lock().unwrap() = Some(pending);
                                return Err(BwError::TwoStepRequired { message: msg, needs_method: false });
                            }
                        }
                    },
                }
            };

            if !out.success {
                // If already logged in (e.g. retrying), fall through to `bw unlock`.
                let already = out.stderr.to_ascii_lowercase().contains("already logged in")
                    || out.stdout.to_ascii_lowercase().contains("already logged in");
                if !already {
                    return Err(classify_error(&out.stderr, &out.stdout, &secrets_slice));
                }
                let unlock_out = run_bw(
                    &bw_bin,
                    &appdata,
                    &["unlock", "--passwordenv", "BW_PASSWORD", "--raw"],
                    &[("BW_PASSWORD", &req.master_password)],
                    login_timeout,
                )?;
                if !unlock_out.success {
                    return Err(classify_error(&unlock_out.stderr, &unlock_out.stdout, &secrets_slice));
                }
                unlock_out.stdout.trim().to_owned()
            } else {
                out.stdout.trim().to_owned()
            }
        };

        if session_key.is_empty() {
            return Err(BwError::CliError("Bitwarden returned an empty session key".into()));
        }

        // Persist session key in the single Keychain item (never a file).
        if let Err(e) = self.sessions.set(&account_id, &session_key) {
            eprintln!("[bitwarden] {e}");
        }

        // Resolve real email from `bw status`, sync vault, and list orgs/collections.
        let status_email = self.fetch_email(&bw_bin, &appdata, &session_key).ok().flatten();
        let email = status_email
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| if !email_trimmed.is_empty() { email_trimmed.to_owned() } else { req.client_id.trim().to_owned() });

        let _ = run_bw(&bw_bin, &appdata, &["sync"], &[("BW_SESSION", &session_key)], self.timeout);
        let orgs = self.fetch_orgs(&bw_bin, &appdata, &session_key).unwrap_or_default();
        let collections = self.fetch_collections(&bw_bin, &appdata, &session_key).unwrap_or_default();

        let acct = BitwardenAccount {
            id: account_id.clone(),
            email,
            server: server.unwrap_or_default(),
            organizations: orgs,
            collections,
        };

        let now = Instant::now();
        {
            let mut st = self.state.lock().unwrap();
            if let Some(existing) = st.accounts.iter_mut().find(|a| a.id == account_id) {
                *existing = acct.clone();
            } else {
                st.accounts.push(acct.clone());
            }
            let rt = st.runtime.entry(account_id).or_default();
            rt.lock_state = LockState::Unlocked;
            rt.session = Some(Secret::new(session_key));
            rt.last_active = Some(now);
            rt.last_sync = Some(now);
            rt.cache.clear();
        }
        Ok(acct)
    }

    /// Unlocks a locked account using Touch ID + the Keychain session key, then syncs.
    pub fn unlock_with_touch_id(&self, account_id: &str) -> Result<BitwardenAccount, BwError> {
        let (bw_bin, mut acct) = self.account_and_bin(account_id)?;
        let appdata = appdata_dir(&self.base_dir, account_id)?;

        // Gate with app-level Touch ID before touching the Keychain session key.
        self.touch_id.verify(tr("bw.touch_id_reason"))?;

        let Some(session_key) = self.sessions.get(account_id).map_err(BwError::CliError)? else {
            self.mark_needs_master_password(account_id);
            return Err(BwError::SessionExpired);
        };

        // Verify session is still valid on this CLI state and sync on unlock.
        let status = self.check_status(&bw_bin, &appdata, &session_key)?;
        if status.status != "unlocked" {
            let _ = self.sessions.remove(account_id);
            self.mark_needs_master_password(account_id);
            return Err(BwError::SessionExpired);
        }

        let sync_out = run_bw(&bw_bin, &appdata, &["sync"], &[("BW_SESSION", &session_key)], self.timeout)?;
        if !sync_out.success {
            let err = classify_error(&sync_out.stderr, &sync_out.stdout, &[&session_key]);
            if err == BwError::SessionExpired {
                let _ = self.sessions.remove(account_id);
                self.mark_needs_master_password(account_id);
            }
            return Err(err);
        }

        if let Some(email) = status.user_email.filter(|e| !e.is_empty()) {
            acct.email = email;
        }
        if let Ok(orgs) = self.fetch_orgs(&bw_bin, &appdata, &session_key) {
            acct.organizations = orgs;
        }
        if let Ok(cols) = self.fetch_collections(&bw_bin, &appdata, &session_key) {
            acct.collections = cols;
        }

        let now = Instant::now();
        {
            let mut st = self.state.lock().unwrap();
            if let Some(existing) = st.accounts.iter_mut().find(|a| a.id == account_id) {
                *existing = acct.clone();
            }
            let rt = st.runtime.entry(account_id.to_owned()).or_default();
            rt.lock_state = LockState::Unlocked;
            rt.session = Some(Secret::new(session_key));
            rt.last_active = Some(now);
            rt.last_sync = Some(now);
            rt.cache.clear();
        }
        Ok(acct)
    }

    /// Re-unlocks an account whose session ended elsewhere, using the master password.
    pub fn unlock_with_master_password(&self, account_id: &str, master_password: &str) -> Result<BitwardenAccount, BwError> {
        if master_password.is_empty() {
            return Err(BwError::WrongCredentials(tr("bw.err.password_required").into()));
        }
        let (bw_bin, mut acct) = self.account_and_bin(account_id)?;
        let appdata = appdata_dir(&self.base_dir, account_id)?;

        let out = run_bw(
            &bw_bin,
            &appdata,
            &["unlock", "--passwordenv", "BW_PASSWORD", "--raw"],
            &[("BW_PASSWORD", master_password)],
            self.timeout,
        )?;
        if !out.success {
            return Err(classify_error(&out.stderr, &out.stdout, &[master_password]));
        }
        let session_key = out.stdout.trim().to_owned();
        if session_key.is_empty() {
            return Err(BwError::CliError("Bitwarden returned an empty session key".into()));
        }

        if let Err(e) = self.sessions.set(account_id, &session_key) {
            eprintln!("[bitwarden] {e}");
        }
        let _ = run_bw(&bw_bin, &appdata, &["sync"], &[("BW_SESSION", &session_key)], self.timeout);
        if let Ok(orgs) = self.fetch_orgs(&bw_bin, &appdata, &session_key) {
            acct.organizations = orgs;
        }
        if let Ok(cols) = self.fetch_collections(&bw_bin, &appdata, &session_key) {
            acct.collections = cols;
        }

        let now = Instant::now();
        {
            let mut st = self.state.lock().unwrap();
            if let Some(existing) = st.accounts.iter_mut().find(|a| a.id == account_id) {
                *existing = acct.clone();
            }
            let rt = st.runtime.entry(account_id.to_owned()).or_default();
            rt.lock_state = LockState::Unlocked;
            rt.session = Some(Secret::new(session_key));
            rt.last_active = Some(now);
            rt.last_sync = Some(now);
            rt.cache.clear();
        }
        Ok(acct)
    }

    /// Locks every Bitwarden account in memory (clearing active session keys and cached lookups).
    /// Keychain sessions remain behind Touch ID for the next unlock. Returns true if anything was unlocked.
    pub fn lock_all(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        let mut locked_any = false;
        for rt in st.runtime.values_mut() {
            if rt.lock_state == LockState::Unlocked || rt.session.is_some() {
                locked_any = true;
            }
            rt.session = None;
            rt.last_active = None;
            rt.cache.clear();
            if rt.lock_state == LockState::Unlocked {
                rt.lock_state = LockState::Locked;
            }
        }
        locked_any
    }

    /// Checks whether any unlocked account has been idle longer than `timeout_mins` (0 = never).
    /// Returns true if any account was locked.
    pub fn check_idle_lock(&self, timeout_mins: u32) -> bool {
        if timeout_mins == 0 {
            return false;
        }
        let limit = Duration::from_secs(timeout_mins as u64 * 60);
        let now = Instant::now();
        let mut st = self.state.lock().unwrap();
        let mut locked_any = false;
        for rt in st.runtime.values_mut() {
            if rt.lock_state == LockState::Unlocked && rt.last_active.is_some_and(|t| now.duration_since(t) >= limit) {
                rt.session = None;
                rt.last_active = None;
                rt.cache.clear();
                rt.lock_state = LockState::Locked;
                locked_any = true;
            }
        }
        locked_any
    }

    /// Cancels any live interactive `bw login` prompt for `account_id` (kills and reaps the child).
    pub fn cancel_pending_login(&self, account_id: &str) {
        let mut guard = self.pending_login.lock().unwrap();
        if guard.as_ref().is_some_and(|p| p.account_id == account_id) {
            guard.take();
        }
    }

    /// Removes a temporary appdata directory from an abandoned connect attempt (never touches a
    /// connected account).
    pub fn cleanup_pending(&self, account_id: &str) {
        self.cancel_pending_login(account_id);
        if !valid_account_id(account_id) {
            return;
        }
        let connected = self.state.lock().unwrap().accounts.iter().any(|a| a.id == account_id);
        if connected {
            return;
        }
        let dir = self.base_dir.join("bitwarden").join(account_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Disconnects an account: best-effort `bw logout`, removes its Keychain session, wipes cache
    /// and isolated appdata directory.
    pub fn disconnect(&self, account_id: &str) {
        self.cancel_pending_login(account_id);
        let configured = self.state.lock().unwrap().bw_path.clone();
        if let Ok(appdata) = appdata_dir(&self.base_dir, account_id) {
            if let Some(bw_bin) = find_bw(&configured) {
                let _ = run_bw(&bw_bin, &appdata, &["logout"], &[], Duration::from_secs(5));
            }
            let _ = std::fs::remove_dir_all(&appdata);
        }
        let _ = self.sessions.remove(account_id);
        let mut st = self.state.lock().unwrap();
        st.accounts.retain(|a| a.id != account_id);
        st.runtime.remove(account_id);
    }

    /// Runs `bw sync` and refreshes orgs/collections for an unlocked account.
    pub fn sync_account(&self, account_id: &str) -> Result<BitwardenAccount, BwError> {
        let (bw_bin, mut acct) = self.account_and_bin(account_id)?;
        let appdata = appdata_dir(&self.base_dir, account_id)?;
        let session = self.active_session(account_id)?;

        let out = run_bw(&bw_bin, &appdata, &["sync"], &[("BW_SESSION", session.expose())], self.timeout)?;
        if !out.success {
            let err = classify_error(&out.stderr, &out.stdout, &[session.expose()]);
            if err == BwError::SessionExpired {
                let _ = self.sessions.remove(account_id);
                self.mark_needs_master_password(account_id);
            }
            return Err(err);
        }
        if let Ok(orgs) = self.fetch_orgs(&bw_bin, &appdata, session.expose()) {
            acct.organizations = orgs;
        }
        if let Ok(cols) = self.fetch_collections(&bw_bin, &appdata, session.expose()) {
            acct.collections = cols;
        }
        let now = Instant::now();
        {
            let mut st = self.state.lock().unwrap();
            if let Some(existing) = st.accounts.iter_mut().find(|a| a.id == account_id) {
                *existing = acct.clone();
            }
            if let Some(rt) = st.runtime.get_mut(account_id) {
                rt.last_sync = Some(now);
                rt.last_active = Some(now);
                rt.cache.clear();
            }
        }
        Ok(acct)
    }

    /// Looks up matching logins for `origin` across unlocked Bitwarden accounts bound to personas.
    /// HTTPS-only. Runs periodic 30-minute sync if due. Never returns passwords.
    pub fn find_origin(&self, origin: &str) -> Result<Vec<Account>, BwError> {
        if !origin.starts_with("https://") {
            return Ok(Vec::new());
        }
        let (bw_bin_opt, bindings) = {
            let st = self.state.lock().unwrap();
            let b: Vec<(String, PersonaBitwarden)> = st
                .personas
                .iter()
                .filter_map(|p| p.bitwarden.as_ref().map(|bw| (p.id.clone(), bw.clone())))
                .collect();
            (find_bw(&st.bw_path), b)
        };
        if bindings.is_empty() {
            return Ok(Vec::new());
        }
        let bw_bin = bw_bin_opt.ok_or(BwError::NotInstalled)?;

        // Deduplicate account IDs so one account serving multiple personas runs `bw` only once.
        let mut unique_accounts: Vec<String> = Vec::new();
        for (_, bw) in &bindings {
            if !unique_accounts.contains(&bw.account_id) {
                unique_accounts.push(bw.account_id.clone());
            }
        }

        let mut items_by_account: HashMap<String, Vec<CachedItem>> = HashMap::new();
        let mut first_err: Option<BwError> = None;

        for account_id in unique_accounts {
            match self.query_account_origin(&bw_bin, &account_id, origin) {
                Ok(items) => {
                    items_by_account.insert(account_id, items);
                }
                Err(BwError::Locked) => {}
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }

        let mut out = Vec::new();
        let source_name = tr("source.bitwarden");
        for (persona_id, bw) in &bindings {
            let Some(items) = items_by_account.get(&bw.account_id) else { continue };
            for item in items {
                if bw.scope.matches(item.organization_id.as_deref(), &item.collection_ids) {
                    out.push(Account {
                        origin: origin.to_owned(),
                        username: item.username.clone(),
                        persona: persona_id.clone(),
                        source: source_name,
                        item_id: Some(format!("{}:{}", bw.account_id, item.id)),
                    });
                }
            }
        }

        if out.is_empty()
            && let Some(err) = first_err
        {
            return Err(err);
        }
        Ok(out)
    }

    /// Full fill-time lookup for `url` in `target_persona`:
    /// 1. If `target_persona` uses Bitwarden and its account is `Locked`, prompts Touch ID & unlocks.
    /// 2. Queries Bitwarden (for `https://`) and Hail Keychain.
    /// 3. On a miss for `target_persona` in Bitwarden, runs `bw sync` ONCE and retries.
    /// 4. If Bitwarden times out (10s) or errors, reports `bw_error` while still returning Hail Keychain accounts.
    pub fn lookup_for_fill(&self, url: &str, target_persona: &str, known_personas: &[String]) -> LookupOutcome {
        let Some(origin) = crate::vault::origin_of(url) else {
            return LookupOutcome { accounts: Vec::new(), bw_error: None, persona_uses_bitwarden: false };
        };

        let target_binding = {
            let st = self.state.lock().unwrap();
            st.personas
                .iter()
                .find(|p| p.id == target_persona)
                .and_then(|p| p.bitwarden.clone())
                .filter(|b| st.accounts.iter().any(|a| a.id == b.account_id))
        };
        let persona_uses_bitwarden = target_binding.is_some();

        // Always read Hail Keychain regardless of Bitwarden's state or timeout.
        let mut accounts: Vec<Account> = crate::vault::find_keychain_only(url)
            .into_iter()
            .filter(|a| known_personas.contains(&a.persona))
            .collect();

        if !origin.starts_with("https://") {
            return LookupOutcome { accounts, bw_error: None, persona_uses_bitwarden };
        }

        let mut bw_error: Option<BwError> = None;

        // If the tab's persona uses Bitwarden, unlock it first if locked.
        let mut unlocked_just_now = false;
        if let Some(ref binding) = target_binding {
            match self.lock_state(&binding.account_id) {
                LockState::Locked => match self.unlock_with_touch_id(&binding.account_id) {
                    Ok(_) => unlocked_just_now = true,
                    Err(e) => bw_error = Some(e),
                },
                LockState::NeedsMasterPassword => {
                    bw_error = Some(BwError::SessionExpired);
                }
                LockState::Unlocked => {}
            }
        }

        // Query Bitwarden: only errors affecting `target_binding`'s account become `bw_error`, so
        // another persona's expired or broken Bitwarden setup never disrupts a Keychain-only persona.
        if bw_error.is_none() {
            let any_unlocked = self.any_unlocked();
            if target_binding.is_some() || any_unlocked {
                match self.find_origin_for_fill(&origin, target_binding.as_ref().map(|b| b.account_id.as_str())) {
                    Ok((mut bw_accounts, target_err)) => {
                        bw_accounts.retain(|a| known_personas.contains(&a.persona));
                        if let Some(err) = target_err {
                            bw_error = Some(err);
                        } else {
                            let target_hit = bw_accounts.iter().any(|a| a.persona == target_persona);
                            // Sync once on a miss (skip if we literally just synced during unlock).
                            if !target_hit
                                && !unlocked_just_now
                                && let Some(ref binding) = target_binding
                                && self.lock_state(&binding.account_id) == LockState::Unlocked
                            {
                                match self.sync_account(&binding.account_id) {
                                    Ok(_) => match self.find_origin_for_fill(&origin, Some(&binding.account_id)) {
                                        Ok((mut retried, retry_err)) => {
                                            retried.retain(|a| known_personas.contains(&a.persona));
                                            if let Some(err) = retry_err {
                                                bw_error = Some(err);
                                            }
                                            bw_accounts = retried;
                                        }
                                        Err(e) => bw_error = Some(e),
                                    },
                                    Err(e) => bw_error = Some(e),
                                }
                            }
                        }
                        accounts.extend(bw_accounts);
                    }
                    Err(e) => {
                        if target_binding.is_some() {
                            bw_error = Some(e);
                        }
                    }
                }
            }
        }

        LookupOutcome { accounts, bw_error, persona_uses_bitwarden }
    }

    /// Like `find_origin`, but isolates errors to `target_account` so unrelated personas' locked or
    /// expired Bitwarden accounts never report errors during another persona's fill.
    fn find_origin_for_fill(&self, origin: &str, target_account: Option<&str>) -> Result<(Vec<Account>, Option<BwError>), BwError> {
        if !origin.starts_with("https://") {
            return Ok((Vec::new(), None));
        }
        let (bw_bin_opt, bindings) = {
            let st = self.state.lock().unwrap();
            let b: Vec<(String, PersonaBitwarden)> = st
                .personas
                .iter()
                .filter_map(|p| p.bitwarden.as_ref().map(|bw| (p.id.clone(), bw.clone())))
                .collect();
            (find_bw(&st.bw_path), b)
        };
        if bindings.is_empty() {
            return Ok((Vec::new(), None));
        }
        let bw_bin = bw_bin_opt.ok_or(BwError::NotInstalled)?;

        let mut unique_accounts: Vec<String> = Vec::new();
        for (_, bw) in &bindings {
            if !unique_accounts.contains(&bw.account_id) {
                unique_accounts.push(bw.account_id.clone());
            }
        }

        let mut items_by_account: HashMap<String, Vec<CachedItem>> = HashMap::new();
        let mut target_err: Option<BwError> = None;

        for account_id in unique_accounts {
            match self.query_account_origin(&bw_bin, &account_id, origin) {
                Ok(items) => {
                    items_by_account.insert(account_id, items);
                }
                Err(BwError::Locked) => {}
                Err(e) => {
                    if target_account == Some(account_id.as_str()) {
                        target_err = Some(e);
                    }
                }
            }
        }

        let mut out = Vec::new();
        let source_name = tr("source.bitwarden");
        for (persona_id, bw) in &bindings {
            let Some(items) = items_by_account.get(&bw.account_id) else { continue };
            for item in items {
                if bw.scope.matches(item.organization_id.as_deref(), &item.collection_ids) {
                    out.push(Account {
                        origin: origin.to_owned(),
                        username: item.username.clone(),
                        persona: persona_id.clone(),
                        source: source_name,
                        item_id: Some(format!("{}:{}", bw.account_id, item.id)),
                    });
                }
            }
        }
        Ok((out, target_err))
    }

    /// Reveals the password for one Bitwarden account right before filling. Never caches it.
    pub fn reveal(&self, account: &Account) -> Result<String, BwError> {
        let Some(ref key) = account.item_id else {
            return Err(BwError::CliError("missing Bitwarden item id".into()));
        };
        let Some((account_id, item_id)) = key.split_once(':') else {
            return Err(BwError::CliError("invalid Bitwarden item id".into()));
        };
        if item_id.is_empty() || item_id.starts_with('-') {
            return Err(BwError::CliError("invalid Bitwarden item id".into()));
        }
        let (bw_bin, _) = self.account_and_bin(account_id)?;
        let appdata = appdata_dir(&self.base_dir, account_id)?;
        let session = self.active_session(account_id)?;

        let out = run_bw(&bw_bin, &appdata, &["get", "item", item_id], &[("BW_SESSION", session.expose())], self.timeout)?;
        if !out.success {
            let err = classify_error(&out.stderr, &out.stdout, &[session.expose()]);
            if err == BwError::SessionExpired {
                let _ = self.sessions.remove(account_id);
                self.mark_needs_master_password(account_id);
            }
            return Err(err);
        }
        let item: BwRevealItem = serde_json::from_str(&out.stdout).map_err(|e| BwError::CliError(format!("unreadable Bitwarden item: {e}")))?;
        if item.deleted_date.is_some() {
            return Err(BwError::CliError("the Bitwarden login is in the trash".into()));
        }
        let login = item.login.ok_or_else(|| BwError::CliError("the Bitwarden item has no login".into()))?;
        let origins = https_origins(&login.uris);
        if !origins.iter().any(|o| o == &account.origin) {
            return Err(BwError::CliError("the Bitwarden item no longer matches this site".into()));
        }
        self.touch_active(account_id);
        login.password.filter(|p| !p.is_empty()).ok_or_else(|| BwError::CliError("the Bitwarden login has no password".into()))
    }

    /// Whether `persona_id` has a connected Bitwarden account and an executable `bw` binary so
    /// Bitwarden can be offered as a save destination (even when currently locked: Save asks for
    /// Touch ID first).
    pub fn can_save_for(&self, persona_id: &str) -> bool {
        let st = self.state.lock().unwrap();
        let Some(binding) = st.personas.iter().find(|p| p.id == persona_id).and_then(|p| p.bitwarden.as_ref()) else {
            return false;
        };
        st.accounts.iter().any(|a| a.id == binding.account_id) && find_bw(&st.bw_path).is_some()
    }

    /// Saves or updates `login` in the Bitwarden account & scope bound to `persona_id`.
    /// If the account is locked, prompts Touch ID to unlock first. Organization/collection
    /// permission refusals return [`SaveStatus::PermissionDenied`] so [`crate::vault::save_to`]
    /// falls back to the Hail Keychain and explains why.
    pub fn save_login(&self, login: &Login, persona_id: &str) -> Result<SaveStatus, String> {
        let binding = {
            let st = self.state.lock().unwrap();
            st.personas
                .iter()
                .find(|p| p.id == persona_id)
                .and_then(|p| p.bitwarden.clone())
                .ok_or_else(|| "no Bitwarden vault is connected for this persona".to_owned())?
        };
        let account_id = binding.account_id.clone();

        // With Bitwarden locked, ask for Touch ID before writing.
        if self.lock_state(&account_id) == LockState::Locked {
            self.unlock_with_touch_id(&account_id).map_err(|e| e.to_string())?;
        }

        let (bw_bin, acct) = self.account_and_bin(&account_id).map_err(|e| e.to_string())?;
        let appdata = appdata_dir(&self.base_dir, &account_id).map_err(|e| e.to_string())?;
        let session = self.active_session(&account_id).map_err(|e| e.to_string())?;
        let secrets = [session.expose(), login.password.as_str()];

        // Check whether this persona's scope already holds an item for (origin, username).
        let existing_id = self
            .query_account_origin(&bw_bin, &account_id, &login.origin)
            .ok()
            .and_then(|items| {
                items
                    .into_iter()
                    .find(|it| it.username == login.username && binding.scope.matches(it.organization_id.as_deref(), &it.collection_ids))
                    .map(|it| it.id)
            });

        if let Some(item_id) = existing_id
            && !item_id.is_empty()
            && !item_id.starts_with('-')
        {
            let get_out = run_bw(&bw_bin, &appdata, &["get", "item", &item_id], &[("BW_SESSION", session.expose())], self.timeout)
                .map_err(|e| e.to_string())?;
            if !get_out.success {
                let err = classify_error(&get_out.stderr, &get_out.stdout, &secrets);
                if err == BwError::SessionExpired {
                    let _ = self.sessions.remove(&account_id);
                    self.mark_needs_master_password(&account_id);
                }
                return Err(err.to_string());
            }
            let mut item: serde_json::Value =
                serde_json::from_str(&get_out.stdout).map_err(|e| format!("unreadable Bitwarden item: {e}"))?;
            if item["login"]["password"].as_str() == Some(login.password.as_str()) {
                self.touch_active(&account_id);
                return Ok(SaveStatus::Unchanged);
            }
            if !item["login"].is_object() {
                item["login"] = serde_json::json!({});
            }
            item["login"]["password"] = serde_json::Value::String(login.password.clone());
            if !login.username.is_empty() {
                item["login"]["username"] = serde_json::Value::String(login.username.clone());
            }
            let mut json = serde_json::to_vec(&item).map_err(|e| e.to_string())?;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&json).into_bytes();
            json.fill(0);
            let edit_out = run_bw_with_stdin(
                &bw_bin,
                &appdata,
                &["edit", "item", &item_id],
                &[("BW_SESSION", session.expose())],
                Some(encoded),
                self.timeout,
            )
            .map_err(|e| e.to_string())?;
            if !edit_out.success {
                return self.classify_write_failure(&account_id, &edit_out, &secrets);
            }
            self.invalidate_origin(&account_id, &login.origin);
            return Ok(SaveStatus::Updated);
        }

        // Creating a new Bitwarden login item in the persona's scope.
        let (org_id, col_ids): (Option<String>, Option<Vec<String>>) = match &binding.scope {
            Scope::All | Scope::Personal => (None, None),
            Scope::Collection { id, organization_id, .. } => {
                let org = if !organization_id.is_empty() {
                    organization_id.clone()
                } else {
                    acct.collections
                        .iter()
                        .find(|c| c.id == *id)
                        .map(|c| c.organization_id.clone())
                        .unwrap_or_default()
                };
                if org.is_empty() {
                    return Ok(SaveStatus::PermissionDenied("collection has no organization".into()));
                }
                (Some(org), Some(vec![id.clone()]))
            }
            Scope::Organization { id, .. } => {
                let cols: Vec<String> = acct.collections.iter().filter(|c| c.organization_id == *id).map(|c| c.id.clone()).collect();
                if cols.is_empty() {
                    return Ok(SaveStatus::PermissionDenied("no writable collection in this organization".into()));
                }
                (Some(id.clone()), Some(vec![cols[0].clone()]))
            }
        };

        let payload = serde_json::json!({
            "type": 1,
            "name": crate::save_login::display_host(&login.origin),
            "organizationId": org_id,
            "collectionIds": col_ids,
            "login": {
                "username": login.username,
                "password": login.password,
                "uris": [{ "match": null, "uri": login.origin }],
            },
        });
        let mut json = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&json).into_bytes();
        json.fill(0);
        let create_out = run_bw_with_stdin(
            &bw_bin,
            &appdata,
            &["create", "item"],
            &[("BW_SESSION", session.expose())],
            Some(encoded),
            self.timeout,
        )
        .map_err(|e| e.to_string())?;
        if !create_out.success {
            return self.classify_write_failure(&account_id, &create_out, &secrets);
        }
        self.invalidate_origin(&account_id, &login.origin);
        Ok(SaveStatus::Added)
    }

    fn classify_write_failure(&self, account_id: &str, out: &CmdOutput, secrets: &[&str]) -> Result<SaveStatus, String> {
        let err = classify_error(&out.stderr, &out.stdout, secrets);
        if err == BwError::SessionExpired {
            let _ = self.sessions.remove(account_id);
            self.mark_needs_master_password(account_id);
            return Err(err.to_string());
        }
        if is_permission_denied(&out.stderr, &out.stdout) {
            let msg = clean_cli_message(&out.stderr, &out.stdout, secrets);
            let reason = if msg.is_empty() { "no write permission".into() } else { msg };
            return Ok(SaveStatus::PermissionDenied(reason));
        }
        Err(err.to_string())
    }

    fn invalidate_origin(&self, account_id: &str, origin: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(rt) = st.runtime.get_mut(account_id) {
            rt.cache.remove(origin);
            if rt.lock_state == LockState::Unlocked {
                rt.last_active = Some(Instant::now());
            }
        }
    }

    fn query_account_origin(&self, bw_bin: &Path, account_id: &str, origin: &str) -> Result<Vec<CachedItem>, BwError> {
        // Periodic sync every 30 minutes while unlocked.
        let needs_sync = {
            let st = self.state.lock().unwrap();
            let Some(rt) = st.runtime.get(account_id) else { return Err(BwError::Locked) };
            if rt.lock_state != LockState::Unlocked {
                return Err(if rt.lock_state == LockState::NeedsMasterPassword { BwError::SessionExpired } else { BwError::Locked });
            }
            rt.last_sync.is_none_or(|t| t.elapsed() >= SYNC_INTERVAL)
        };
        if needs_sync {
            let _ = self.sync_account(account_id)?;
        }

        // Check in-memory metadata cache first.
        {
            let mut st = self.state.lock().unwrap();
            if let Some(rt) = st.runtime.get_mut(account_id) {
                if rt.lock_state != LockState::Unlocked {
                    return Err(if rt.lock_state == LockState::NeedsMasterPassword { BwError::SessionExpired } else { BwError::Locked });
                }
                if let Some(cached) = rt.cache.get(origin).cloned() {
                    rt.last_active = Some(Instant::now());
                    return Ok(cached);
                }
            }
        }

        let appdata = appdata_dir(&self.base_dir, account_id)?;
        let session = self.active_session(account_id)?;
        let out = run_bw(&bw_bin, &appdata, &["list", "items", "--url", origin], &[("BW_SESSION", session.expose())], self.timeout)?;
        if !out.success {
            let err = classify_error(&out.stderr, &out.stdout, &[session.expose()]);
            if err == BwError::SessionExpired {
                let _ = self.sessions.remove(account_id);
                self.mark_needs_master_password(account_id);
            }
            return Err(err);
        }

        let items = parse_list_items(&out.stdout, origin)?;
        {
            let mut st = self.state.lock().unwrap();
            if let Some(rt) = st.runtime.get_mut(account_id) {
                rt.last_active = Some(Instant::now());
                rt.cache.insert(origin.to_owned(), items.clone());
            }
        }
        Ok(items)
    }

    fn account_and_bin(&self, account_id: &str) -> Result<(PathBuf, BitwardenAccount), BwError> {
        let st = self.state.lock().unwrap();
        let acct = st.accounts.iter().find(|a| a.id == account_id).cloned().ok_or_else(|| BwError::CliError("Bitwarden account not found".into()))?;
        let bw_bin = find_bw(&st.bw_path).ok_or(BwError::NotInstalled)?;
        Ok((bw_bin, acct))
    }

    fn active_session(&self, account_id: &str) -> Result<Secret, BwError> {
        let st = self.state.lock().unwrap();
        let Some(rt) = st.runtime.get(account_id) else {
            return Err(BwError::Locked);
        };
        match (rt.lock_state, &rt.session) {
            (LockState::Unlocked, Some(s)) => Ok(s.clone()),
            (LockState::NeedsMasterPassword, _) => Err(BwError::SessionExpired),
            _ => Err(BwError::Locked),
        }
    }

    fn mark_needs_master_password(&self, account_id: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(rt) = st.runtime.get_mut(account_id) {
            rt.lock_state = LockState::NeedsMasterPassword;
            rt.session = None;
            rt.last_active = None;
            rt.cache.clear();
        }
    }

    fn touch_active(&self, account_id: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(rt) = st.runtime.get_mut(account_id)
            && rt.lock_state == LockState::Unlocked
        {
            rt.last_active = Some(Instant::now());
        }
    }

    fn check_status(&self, bw_bin: &Path, appdata: &Path, session_key: &str) -> Result<BwStatus, BwError> {
        let out = run_bw(bw_bin, appdata, &["status"], &[("BW_SESSION", session_key)], self.timeout)?;
        if !out.success {
            return Err(classify_error(&out.stderr, &out.stdout, &[session_key]));
        }
        serde_json::from_str(&out.stdout).map_err(|e| BwError::CliError(format!("unreadable Bitwarden status: {e}")))
    }

    fn fetch_email(&self, bw_bin: &Path, appdata: &Path, session_key: &str) -> Result<Option<String>, BwError> {
        Ok(self.check_status(bw_bin, appdata, session_key)?.user_email)
    }

    fn fetch_orgs(&self, bw_bin: &Path, appdata: &Path, session_key: &str) -> Result<Vec<OrgInfo>, BwError> {
        let out = run_bw(bw_bin, appdata, &["list", "organizations"], &[("BW_SESSION", session_key)], self.timeout)?;
        if !out.success {
            return Err(classify_error(&out.stderr, &out.stdout, &[session_key]));
        }
        let raw: Vec<BwOrg> = serde_json::from_str(&out.stdout).map_err(|e| BwError::CliError(e.to_string()))?;
        Ok(raw.into_iter().map(|o| OrgInfo { id: o.id, name: o.name }).collect())
    }

    fn fetch_collections(&self, bw_bin: &Path, appdata: &Path, session_key: &str) -> Result<Vec<CollectionInfo>, BwError> {
        let out = run_bw(bw_bin, appdata, &["list", "collections"], &[("BW_SESSION", session_key)], self.timeout)?;
        if !out.success {
            return Err(classify_error(&out.stderr, &out.stdout, &[session_key]));
        }
        let raw: Vec<BwCollection> = serde_json::from_str(&out.stdout).map_err(|e| BwError::CliError(e.to_string()))?;
        Ok(raw
            .into_iter()
            .map(|c| CollectionInfo { id: c.id, name: c.name, organization_id: c.organization_id.unwrap_or_default() })
            .collect())
    }
}

// ── Global singleton + LoginSource implementation ───────────────────────────

pub fn manager() -> &'static BitwardenManager {
    static MANAGER: OnceLock<BitwardenManager> = OnceLock::new();
    MANAGER.get_or_init(|| {
        BitwardenManager::new(
            crate::config::dir(),
            BW_TIMEOUT,
            Arc::new(KeychainSessionStore),
            Arc::new(SystemTouchId),
        )
    })
}

pub fn sync_config(cfg: &Config) {
    manager().sync_config(cfg);
}

pub fn lock_all() -> bool {
    manager().lock_all()
}

pub fn check_idle_lock(timeout_mins: u32) -> bool {
    manager().check_idle_lock(timeout_mins)
}

pub fn observe_system_lock(on_lock: impl Fn() + Send + Sync + 'static) {
    platform::observe_system_lock(on_lock);
}

fn is_permission_denied(stderr: &str, stdout: &str) -> bool {
    let lower = format!("{stderr}\n{stdout}").to_lowercase();
    [
        "do not have permission",
        "don't have permission",
        "no permission",
        "access denied",
        "read-only",
        "read only",
        "cannot create",
        "cannot edit",
        "cannot add",
        "cannot assign",
        "forbidden",
        "not allowed",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

/// Second [`LoginSource`], registered in [`crate::vault::SOURCES`].
pub struct Bitwarden;

impl LoginSource for Bitwarden {
    fn id(&self) -> &'static str {
        SOURCE_ID
    }

    fn name(&self) -> &'static str {
        tr("source.bitwarden")
    }

    fn state(&self) -> SourceState {
        let m = manager();
        let st = m.state.lock().unwrap();
        if st.accounts.is_empty() {
            return SourceState::Unavailable(tr("bw.state.not_connected").into());
        }
        if find_bw(&st.bw_path).is_none() {
            return SourceState::Unavailable(tr("bw.err.not_installed").into());
        }
        if st.runtime.values().any(|r| r.lock_state == LockState::Unlocked) {
            SourceState::Ready
        } else {
            SourceState::Unavailable(tr("bw.err.locked").into())
        }
    }

    fn find(&self, origin: &str) -> Result<Vec<Account>, String> {
        manager().find_origin(origin).map_err(|e| e.to_string())
    }

    fn reveal(&self, account: &Account) -> Result<String, String> {
        manager().reveal(account).map_err(|e| e.to_string())
    }

    fn can_save(&self, persona: &str) -> bool {
        manager().can_save_for(persona)
    }

    fn save(&self, login: &Login, persona: &str) -> Result<SaveStatus, String> {
        manager().save_login(login, persona)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MemSessions(Mutex<BTreeMap<String, String>>);
    impl MemSessions {
        fn new() -> Arc<Self> {
            Arc::new(Self(Mutex::new(BTreeMap::new())))
        }
    }
    impl SessionStore for MemSessions {
        fn get(&self, id: &str) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }
        fn set(&self, id: &str, session: &str) -> Result<(), String> {
            self.0.lock().unwrap().insert(id.to_owned(), session.to_owned());
            Ok(())
        }
        fn remove(&self, id: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(id);
            Ok(())
        }
    }

    struct StubTouchId {
        allow: Mutex<bool>,
        calls: AtomicUsize,
    }
    impl StubTouchId {
        fn new(allow: bool) -> Arc<Self> {
            Arc::new(Self { allow: Mutex::new(allow), calls: AtomicUsize::new(0) })
        }
    }
    impl TouchIdGate for StubTouchId {
        fn verify(&self, _reason: &str) -> Result<(), BwError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if *self.allow.lock().unwrap() { Ok(()) } else { Err(BwError::TouchIdCancelled) }
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("hail-bw-test-{}-{}-{}", tag, std::process::id(), crate::persona::new_id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Creates a real executable fake `bw` shell script that logs its invocations (args + env var
    /// presence, NEVER secret values except into an audit file checked by the test) and simulates
    /// real Bitwarden CLI behaviors.
    fn write_fake_bw(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("bw");
        let script = format!("#!/bin/sh\nset -eu\n{body}\n");
        std::fs::write(&p, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }

    const FAKE_BW_FULL: &str = r#"
LOG="$BITWARDENCLI_APPDATA_DIR/invocations.log"
echo "ARGS:$*" >> "$LOG"
if [ -n "${BW_SESSION:-}" ]; then echo "HAS_SESSION=1" >> "$LOG"; fi
if [ -n "${BW_PASSWORD:-}" ]; then echo "HAS_PASSWORD=1" >> "$LOG"; fi

cmd="${1:-}"
shift || true
case "$cmd" in
  config)
    echo "server=$2" > "$BITWARDENCLI_APPDATA_DIR/server.txt"
    echo "Saved setting."
    ;;
  login)
    if [ "${1:-}" = "--apikey" ]; then
      if [ "${BW_CLIENTID:-}" = "user.good" ] && [ "${BW_CLIENTSECRET:-}" = "sec-good" ]; then
        echo "apikey-ok" > "$BITWARDENCLI_APPDATA_DIR/authed"
        echo "You are logged in!"
        exit 0
      else
        echo "invalid_client: Client secret is invalid." >&2
        exit 1
      fi
    fi
    email="$1"
    if [ "$email" = "trusted@acme.com" ]; then
      echo "This account uses SSO with trusted device approval and cannot use the CLI." >&2
      exit 1
    fi
    if [ "$email" = "2fa@acme.com" ]; then
      case " $* " in
        *" --code 654321 "*) ;;
        *" --code "*)
          echo "Two-step token is invalid. Try again." >&2
          exit 1
          ;;
        *)
          echo "Two-step login code required (authenticator)." >&2
          exit 1
          ;;
      esac
    fi
    if [ "${BW_PASSWORD:-}" != "CorrectMaster!99" ]; then
      echo "Username or password is incorrect. Try again." >&2
      exit 1
    fi
    echo "SESSION_KEY_SUPER_SECRET_XYZ" > "$BITWARDENCLI_APPDATA_DIR/session"
    echo "$email" > "$BITWARDENCLI_APPDATA_DIR/email"
    echo "SESSION_KEY_SUPER_SECRET_XYZ"
    ;;
  unlock)
    if [ "${BW_PASSWORD:-}" != "CorrectMaster!99" ]; then
      echo "Invalid master password." >&2
      exit 1
    fi
    echo "SESSION_KEY_SUPER_SECRET_XYZ" > "$BITWARDENCLI_APPDATA_DIR/session"
    echo "SESSION_KEY_SUPER_SECRET_XYZ"
    ;;
  status)
    saved=""
    [ -f "$BITWARDENCLI_APPDATA_DIR/session" ] && saved=$(cat "$BITWARDENCLI_APPDATA_DIR/session")
    email="ana@acme.com"
    [ -f "$BITWARDENCLI_APPDATA_DIR/email" ] && email=$(cat "$BITWARDENCLI_APPDATA_DIR/email")
    if [ -n "$saved" ] && [ "${BW_SESSION:-}" = "$saved" ]; then
      printf '{"status":"unlocked","userEmail":"%s"}\n' "$email"
    elif [ -n "$saved" ] || [ -f "$BITWARDENCLI_APPDATA_DIR/authed" ]; then
      printf '{"status":"locked","userEmail":"%s"}\n' "$email"
    else
      echo '{"status":"unauthenticated"}'
    fi
    ;;
  sync)
    saved=""
    [ -f "$BITWARDENCLI_APPDATA_DIR/session" ] && saved=$(cat "$BITWARDENCLI_APPDATA_DIR/session")
    if [ -z "$saved" ] || [ "${BW_SESSION:-}" != "$saved" ]; then
      echo "Vault is locked." >&2
      exit 1
    fi
    touch "$BITWARDENCLI_APPDATA_DIR/synced"
    echo "Syncing complete."
    ;;
  list)
    saved=""
    [ -f "$BITWARDENCLI_APPDATA_DIR/session" ] && saved=$(cat "$BITWARDENCLI_APPDATA_DIR/session")
    if [ -z "$saved" ] || [ "${BW_SESSION:-}" != "$saved" ]; then
      echo "Vault is locked." >&2
      exit 1
    fi
    kind="${1:-}"
    case "$kind" in
      organizations)
        echo '[{"id":"org-acme","name":"Acme"}]'
        ;;
      collections)
        echo '[{"id":"col-eng","name":"Engineering","organizationId":"org-acme"}]'
        ;;
      items)
        if [ -f "$BITWARDENCLI_APPDATA_DIR/after_sync_only" ] && [ ! -f "$BITWARDENCLI_APPDATA_DIR/synced_miss" ]; then
          if [ -f "$BITWARDENCLI_APPDATA_DIR/synced" ]; then
            echo '[{"id":"item-late","organizationId":"org-acme","type":1,"collectionIds":["col-eng"],"deletedDate":null,"login":{"username":"late@acme.com","password":"SUPER_SECRET_LATE","uris":[{"uri":"https://late.acme.com/login"}]}}]'
          else
            echo '[]'
          fi
          exit 0
        fi
        cat <<'JSON'
[
  {
    "id": "item-work-1",
    "organizationId": "org-acme",
    "type": 1,
    "collectionIds": ["col-eng"],
    "deletedDate": null,
    "login": {
      "username": "ana@acme.com",
      "password": "WORK_PASSWORD_SECRET_1",
      "uris": [{"uri": "https://app.acme.com/signin"}]
    }
  },
  {
    "id": "item-personal-1",
    "organizationId": null,
    "type": 1,
    "collectionIds": [],
    "deletedDate": null,
    "login": {
      "username": "ana@gmail.com",
      "password": "PERSONAL_PASSWORD_SECRET_2",
      "uris": [{"uri": "https://app.acme.com/signin"}]
    }
  },
  {
    "id": "item-http-only",
    "organizationId": "org-acme",
    "type": 1,
    "collectionIds": ["col-eng"],
    "deletedDate": null,
    "login": {
      "username": "http@acme.com",
      "password": "HTTP_PASSWORD_SECRET_3",
      "uris": [{"uri": "http://app.acme.com/signin"}]
    }
  },
  {
    "id": "item-trashed",
    "organizationId": "org-acme",
    "type": 1,
    "collectionIds": ["col-eng"],
    "deletedDate": "2026-01-01T00:00:00Z",
    "login": {
      "username": "old@acme.com",
      "password": "TRASH_PASSWORD_SECRET_4",
      "uris": [{"uri": "https://app.acme.com/signin"}]
    }
  },
  {
    "id": "item-note",
    "organizationId": "org-acme",
    "type": 2,
    "collectionIds": [],
    "deletedDate": null,
    "login": null
  }
]
JSON
        ;;
    esac
    ;;
  get)
    saved=""
    [ -f "$BITWARDENCLI_APPDATA_DIR/session" ] && saved=$(cat "$BITWARDENCLI_APPDATA_DIR/session")
    if [ -z "$saved" ] || [ "${BW_SESSION:-}" != "$saved" ]; then
      echo "Vault is locked." >&2
      exit 1
    fi
    id="${2:-}"
    case "$id" in
      item-work-1)
        echo '{"id":"item-work-1","deletedDate":null,"login":{"password":"WORK_PASSWORD_SECRET_1","uris":[{"uri":"https://app.acme.com/signin"}]}}'
        ;;
      item-personal-1)
        echo '{"id":"item-personal-1","deletedDate":null,"login":{"password":"PERSONAL_PASSWORD_SECRET_2","uris":[{"uri":"https://app.acme.com/signin"}]}}'
        ;;
      *)
        echo "Not found." >&2
        exit 1
        ;;
    esac
    ;;
  logout)
    rm -f "$BITWARDENCLI_APPDATA_DIR/session" "$BITWARDENCLI_APPDATA_DIR/authed"
    echo "You have logged out."
    ;;
esac
"#;

    fn test_env(tag: &str, bw_script: &str, timeout: Duration, touch_allow: bool) -> (TempDir, BitwardenManager, Arc<MemSessions>, Arc<StubTouchId>, PathBuf) {
        crate::i18n::apply("en");
        let tmp = TempDir::new(tag);
        let bw_bin = write_fake_bw(&tmp.0, bw_script);
        let sessions = MemSessions::new();
        let touch = StubTouchId::new(touch_allow);
        let mgr = BitwardenManager::new(tmp.0.clone(), timeout, sessions.clone(), touch.clone());
        let mut cfg = Config::default();
        cfg.bw_path = bw_bin.display().to_string();
        mgr.sync_config(&cfg);
        (tmp, mgr, sessions, touch, bw_bin)
    }

    #[test]
    fn one_account_serves_work_org_and_personal_vault_with_one_unlock_and_no_secret_leaks() {
        let (tmp, mgr, sessions, touch, bw_bin) = test_env("scopes", FAKE_BW_FULL, Duration::from_secs(5), true);

        let acct = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: "https://vault.bitwarden.eu".into(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .expect("connect succeeds");

        assert_eq!(acct.email, "ana@acme.com");
        assert_eq!(acct.server, "https://vault.bitwarden.eu");
        assert_eq!(acct.organizations, vec![OrgInfo { id: "org-acme".into(), name: "Acme".into() }]);
        assert_eq!(acct.collections, vec![CollectionInfo { id: "col-eng".into(), name: "Engineering".into(), organization_id: "org-acme".into() }]);
        assert_eq!(sessions.get(&acct.id).unwrap().as_deref(), Some("SESSION_KEY_SUPER_SECRET_XYZ"));

        // Verify password and session key NEVER appeared in argv!
        let inv = std::fs::read_to_string(tmp.0.join("bitwarden").join(&acct.id).join("invocations.log")).unwrap();
        assert!(!inv.contains("CorrectMaster!99"), "master password must never appear in argv: {inv}");
        assert!(!inv.contains("SESSION_KEY_SUPER_SECRET_XYZ"), "session key must never appear in argv: {inv}");
        assert!(inv.contains("HAS_PASSWORD=1"));
        assert!(inv.contains("HAS_SESSION=1"));
        assert_eq!(std::fs::read_to_string(tmp.0.join("bitwarden").join(&acct.id).join("server.txt")).unwrap().trim(), "server=https://vault.bitwarden.eu");

        // Bind Personal -> My vault only, Work -> Acme organization, Eng -> Engineering collection.
        let mut personal = Persona::personal();
        personal.bitwarden = Some(PersonaBitwarden { account_id: acct.id.clone(), scope: Scope::Personal });
        let mut work = crate::persona::next(&[personal.clone()], "Work".into());
        work.bitwarden = Some(PersonaBitwarden { account_id: acct.id.clone(), scope: Scope::Organization { id: "org-acme".into(), name: "Acme".into() } });
        let mut eng = crate::persona::next(&[personal.clone(), work.clone()], "Eng".into());
        eng.bitwarden = Some(PersonaBitwarden { account_id: acct.id.clone(), scope: Scope::Collection { id: "col-eng".into(), name: "Engineering".into(), organization_id: "org-acme".into() } });

        let mut cfg = Config::default();
        cfg.bw_path = bw_bin.display().to_string();
        cfg.bitwarden_accounts = vec![acct.clone()];
        cfg.personas = vec![personal.clone(), work.clone(), eng.clone()];
        mgr.sync_config(&cfg);

        // Lock, then unlock via Touch ID on first fill.
        assert!(mgr.lock_all());
        assert_eq!(mgr.lock_state(&acct.id), LockState::Locked);

        let known = vec![personal.id.clone(), work.id.clone(), eng.id.clone()];
        let out = mgr.lookup_for_fill("https://app.acme.com/signin", &work.id, &known);
        assert_eq!(touch.calls.load(Ordering::Relaxed), 1, "Touch ID asked once on first fill");
        assert!(out.bw_error.is_none());
        assert_eq!(mgr.lock_state(&acct.id), LockState::Unlocked);

        // Work gets ONLY the Acme org login; Personal gets ONLY the personal login; http & trashed items excluded!
        let work_users: Vec<_> = out.accounts.iter().filter(|a| a.persona == work.id).map(|a| (a.username.as_str(), a.source)).collect();
        let personal_users: Vec<_> = out.accounts.iter().filter(|a| a.persona == personal.id).map(|a| (a.username.as_str(), a.source)).collect();
        let eng_users: Vec<_> = out.accounts.iter().filter(|a| a.persona == eng.id).map(|a| (a.username.as_str(), a.source)).collect();
        assert_eq!(work_users, vec![("ana@acme.com", "Bitwarden")]);
        assert_eq!(personal_users, vec![("ana@gmail.com", "Bitwarden")]);
        assert_eq!(eng_users, vec![("ana@acme.com", "Bitwarden")]);

        // Accounts and cache debug output never contain passwords or session keys!
        let dump = format!("{:?} {:?}", out.accounts, acct);
        assert!(!dump.contains("WORK_PASSWORD_SECRET_1"));
        assert!(!dump.contains("PERSONAL_PASSWORD_SECRET_2"));
        assert!(!dump.contains("SESSION_KEY_SUPER_SECRET_XYZ"));

        // Fill line reads "Filled ana@acme.com · Work · Bitwarden".
        let work_acct = out.accounts.iter().find(|a| a.persona == work.id).unwrap();
        assert_eq!(crate::fill::line(work_acct, "Work", None), "Filled ana@acme.com · Work · Bitwarden");

        // Reveal fetches the real password on demand.
        assert_eq!(mgr.reveal(work_acct).unwrap(), "WORK_PASSWORD_SECRET_1");
        let personal_acct = out.accounts.iter().find(|a| a.persona == personal.id).unwrap();
        assert_eq!(mgr.reveal(personal_acct).unwrap(), "PERSONAL_PASSWORD_SECRET_2");

        // HTTP page NEVER receives Bitwarden logins.
        assert!(mgr.find_origin("http://app.acme.com").unwrap().is_empty());

        // Second lookup uses the unlocked session without re-asking Touch ID.
        let _ = mgr.lookup_for_fill("https://app.acme.com/signin", &personal.id, &known);
        assert_eq!(touch.calls.load(Ordering::Relaxed), 1, "one unlock serves both Work and Personal");
    }

    #[test]
    fn every_error_state_matches_issue_49_wording() {
        let (_tmp, mgr, _sessions, _touch, _) = test_env("errors", FAKE_BW_FULL, Duration::from_secs(5), true);

        // 1. Wrong password -> shakes field with CLI's message.
        let err = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "WrongPassword!".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap_err();
        assert!(err.shakes_field(), "{err:?}");
        assert!(err.user_message().contains("incorrect"), "{err}");

        // 2. Two-step required -> then wrong code shakes -> then valid code succeeds.
        let err = mgr
            .connect(ConnectRequest {
                email: "2fa@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, BwError::TwoStepRequired { .. }), "{err:?}");

        let err = mgr
            .connect(ConnectRequest {
                email: "2fa@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: Some(TwoStepMethod::Authenticator),
                two_step_code: "000000".into(),
                existing_id: None,
            })
            .unwrap_err();
        assert!(err.shakes_field(), "{err:?}");

        let ok = mgr.connect(ConnectRequest {
            email: "2fa@acme.com".into(),
            master_password: "CorrectMaster!99".into(),
            use_api_key: false,
            client_id: String::new(),
            client_secret: String::new(),
            server: String::new(),
            two_step_method: Some(TwoStepMethod::Authenticator),
            two_step_code: "654321".into(),
            existing_id: None,
        });
        assert!(ok.is_ok(), "{ok:?}");

        // 3. Trusted-device account.
        let err = mgr
            .connect(ConnectRequest {
                email: "trusted@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap_err();
        assert_eq!(err, BwError::TrustedDevice);
        assert_eq!(err.user_message(), "This account can't be used from the CLI");

        // 4. API key login + master password unlock (SSO / passkey / Duo).
        let ok = mgr.connect(ConnectRequest {
            email: String::new(),
            master_password: "CorrectMaster!99".into(),
            use_api_key: true,
            client_id: "user.good".into(),
            client_secret: "sec-good".into(),
            server: String::new(),
            two_step_method: None,
            two_step_code: String::new(),
            existing_id: None,
        });
        assert!(ok.is_ok(), "{ok:?}");
        assert_eq!(ok.unwrap().email, "ana@acme.com");

        // 5. bw not found.
        assert_eq!(BwError::NotInstalled.user_message(), "Install the Bitwarden CLI");
    }

    #[test]
    fn session_ended_elsewhere_asks_for_master_password_again() {
        let (tmp, mgr, _sessions, _touch, _) = test_env("expired", FAKE_BW_FULL, Duration::from_secs(5), true);
        let acct = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap();

        // Simulate `bw lock` / `bw logout` run outside Hail.
        std::fs::remove_file(tmp.0.join("bitwarden").join(&acct.id).join("session")).unwrap();
        mgr.lock_all();

        let err = mgr.unlock_with_touch_id(&acct.id).unwrap_err();
        assert_eq!(err, BwError::SessionExpired);
        assert_eq!(err.user_message(), "Bitwarden needs your master password again");
        assert_eq!(mgr.lock_state(&acct.id), LockState::NeedsMasterPassword);

        // Re-unlocking with master password restores Unlocked state.
        let back = mgr.unlock_with_master_password(&acct.id, "CorrectMaster!99").unwrap();
        assert_eq!(back.id, acct.id);
        assert_eq!(mgr.lock_state(&acct.id), LockState::Unlocked);
    }

    #[test]
    fn hanging_bw_command_times_out_cleanly() {
        let (_tmp, mgr, _sessions, _touch, _) = test_env("hang", "sleep 30", Duration::from_millis(150), true);
        let start = Instant::now();
        let err = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap_err();
        assert_eq!(err, BwError::Timeout);
        assert_eq!(err.user_message(), "Bitwarden didn't answer");
        assert!(start.elapsed() < Duration::from_secs(2), "child was killed promptly");
    }

    #[test]
    fn miss_triggers_one_sync_and_finds_newly_added_login() {
        let (tmp, mgr, _sessions, _touch, bw_bin) = test_env("miss-sync", FAKE_BW_FULL, Duration::from_secs(5), true);
        let acct = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap();

        let appdata = tmp.0.join("bitwarden").join(&acct.id);
        // Simulate a newly added item that appears only after a fresh `bw sync`.
        let _ = std::fs::remove_file(appdata.join("synced"));
        std::fs::write(appdata.join("after_sync_only"), "1").unwrap();

        let mut work = Persona::personal();
        work.bitwarden = Some(PersonaBitwarden { account_id: acct.id.clone(), scope: Scope::Organization { id: "org-acme".into(), name: "Acme".into() } });
        let mut cfg = Config::default();
        cfg.bw_path = bw_bin.display().to_string();
        cfg.bitwarden_accounts = vec![acct.clone()];
        cfg.personas = vec![work.clone()];
        mgr.sync_config(&cfg);

        let out = mgr.lookup_for_fill("https://late.acme.com/login", &work.id, &[work.id.clone()]);
        assert!(out.bw_error.is_none());
        assert_eq!(out.accounts.len(), 1);
        assert_eq!(out.accounts[0].username, "late@acme.com");
        assert!(appdata.join("synced").exists(), "a miss ran bw sync once");
    }

    #[test]
    fn idle_timeout_locks_unlocked_accounts() {
        let (_tmp, mgr, _sessions, _touch, _) = test_env("idle", FAKE_BW_FULL, Duration::from_secs(5), true);
        let acct = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap();

        // Backdate last_active to 16 minutes ago.
        {
            let mut st = mgr.state.lock().unwrap();
            st.runtime.get_mut(&acct.id).unwrap().last_active = Some(Instant::now() - Duration::from_secs(16 * 60));
        }
        assert!(!mgr.check_idle_lock(0), "0 = never auto-lock");
        assert_eq!(mgr.lock_state(&acct.id), LockState::Unlocked);
        assert!(mgr.check_idle_lock(15), "15 min idle locks it");
        assert_eq!(mgr.lock_state(&acct.id), LockState::Locked);
    }

    #[test]
    fn secret_is_redacted_in_debug() {
        let s = Secret::new("top-secret-token".into());
        assert_eq!(format!("{s:?}"), "[REDACTED]");
        assert!(!format!("{s:?}").contains("top-secret"));
    }

    #[test]
    fn server_url_validation_rejects_flags_and_non_https() {
        assert_eq!(validate_server_url("").unwrap(), None);
        assert_eq!(validate_server_url("vault.bitwarden.eu").unwrap().as_deref(), Some("https://vault.bitwarden.eu"));
        assert_eq!(validate_server_url("https://bw.acme.com/").unwrap().as_deref(), Some("https://bw.acme.com"));
        assert!(validate_server_url("--help").is_err());
        assert!(validate_server_url("file:///etc/passwd").is_err());
        assert!(validate_server_url("http://evil.example.com").is_err());
    }

    #[test]
    fn unrelated_persona_bitwarden_error_never_disrupts_keychain_only_persona() {
        let (_tmp, mgr, _sessions, _touch, bw_bin) = test_env("isolation", FAKE_BW_FULL, Duration::from_secs(5), true);
        let acct = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap();

        let personal = Persona::personal(); // No Bitwarden binding (Keychain only)
        let mut work = crate::persona::next(&[personal.clone()], "Work".into());
        work.bitwarden = Some(PersonaBitwarden {
            account_id: acct.id.clone(),
            scope: Scope::Organization { id: "org-acme".into(), name: "Acme".into() },
        });

        let mut cfg = Config::default();
        cfg.bw_path = bw_bin.display().to_string();
        cfg.bitwarden_accounts = vec![acct.clone()];
        cfg.personas = vec![personal.clone(), work.clone()];
        mgr.sync_config(&cfg);

        // Mark Work's Bitwarden session expired.
        mgr.mark_needs_master_password(&acct.id);

        let known = vec![personal.id.clone(), work.id.clone()];
        // Filling in Personal (Keychain-only) must NOT report Work's Bitwarden error!
        let p_out = mgr.lookup_for_fill("https://app.acme.com/signin", &personal.id, &known);
        assert!(p_out.bw_error.is_none(), "expected no bw_error for Keychain-only persona, got {:?}", p_out.bw_error);
        assert!(!p_out.persona_uses_bitwarden);

        // Filling in Work MUST report SessionExpired!
        let w_out = mgr.lookup_for_fill("https://app.acme.com/signin", &work.id, &known);
        assert_eq!(w_out.bw_error, Some(BwError::SessionExpired));
        assert!(w_out.persona_uses_bitwarden);
    }

    #[test]
    fn lookup_for_fill_reports_timeout_when_bw_hangs() {
        let (tmp, mut mgr, _sessions, _touch, bw_bin) = test_env("fill-timeout", FAKE_BW_FULL, Duration::from_secs(5), true);
        let acct = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap();
        mgr.timeout = Duration::from_millis(200);

        let mut work = Persona::personal();
        work.bitwarden = Some(PersonaBitwarden { account_id: acct.id.clone(), scope: Scope::All });
        // Swap bw binary for a hanging script after connect.
        let hang_dir = tmp.0.join("hang-bin-dir");
        std::fs::create_dir_all(&hang_dir).unwrap();
        let hang_bin = write_fake_bw(&hang_dir, "sleep 30");
        let mut cfg = Config::default();
        cfg.bw_path = hang_bin.display().to_string();
        cfg.bitwarden_accounts = vec![acct.clone()];
        cfg.personas = vec![work.clone()];
        mgr.sync_config(&cfg);
        let _ = bw_bin;

        let out = mgr.lookup_for_fill("https://app.acme.com/signin", &work.id, &[work.id.clone()]);
        assert_eq!(out.bw_error, Some(BwError::Timeout));
        assert_eq!(out.bw_error.unwrap().user_message(), "Bitwarden didn't answer");
    }

    #[test]
    fn cleanup_pending_removes_abandoned_dir_but_keeps_connected_account() {
        let (tmp, mgr, _sessions, _touch, _) = test_env("cleanup", FAKE_BW_FULL, Duration::from_secs(5), true);
        let pending_id = crate::persona::new_id();
        let pending_dir = appdata_dir(&tmp.0, &pending_id).unwrap();
        assert!(pending_dir.exists());
        mgr.cleanup_pending(&pending_id);
        assert!(!pending_dir.exists(), "abandoned pending dir should be removed");

        // A connected account's directory must NOT be removed by cleanup_pending.
        let acct = mgr
            .connect(ConnectRequest {
                email: "ana@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: None,
            })
            .unwrap();
        let acct_dir = tmp.0.join("bitwarden").join(&acct.id);
        assert!(acct_dir.exists());
        mgr.cleanup_pending(&acct.id);
        assert!(acct_dir.exists(), "connected account dir must not be removed");
    }

    #[test]
    fn connect_request_debug_and_config_json_never_leak_secrets() {
        let req = ConnectRequest {
            email: "ana@acme.com".into(),
            master_password: "UltraSecretMaster!99".into(),
            use_api_key: true,
            client_id: "user.abc".into(),
            client_secret: "UltraSecretClientKey!".into(),
            server: "https://vault.bitwarden.eu".into(),
            two_step_method: Some(TwoStepMethod::Authenticator),
            two_step_code: "987654".into(),
            existing_id: None,
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("UltraSecretMaster!99"));
        assert!(!dbg.contains("UltraSecretClientKey!"));
        assert!(!dbg.contains("987654"));
    }

    const FAKE_BW_WRITE: &str = r#"
LOG="$BITWARDENCLI_APPDATA_DIR/invocations.log"
echo "ARGS:$*" >> "$LOG"
cmd="${1:-}"
shift || true
case "$cmd" in
  status)
    echo '{"status":"unlocked","userEmail":"ana@acme.com"}'
    ;;
  sync)
    echo "Syncing complete."
    ;;
  list)
    sub="${1:-}"
    case "$sub" in
      organizations)
        echo '[{"id":"org-1","name":"Acme"}]'
        ;;
      collections)
        echo '[{"id":"col-eng","name":"Engineering","organizationId":"org-1"}]'
        ;;
      items)
        if [ -f "$BITWARDENCLI_APPDATA_DIR/existing_item.json" ]; then
          cat "$BITWARDENCLI_APPDATA_DIR/existing_item.json"
        else
          echo '[]'
        fi
        ;;
    esac
    ;;
  get)
    cat "$BITWARDENCLI_APPDATA_DIR/get_item.json"
    ;;
  create)
    if [ -f "$BITWARDENCLI_APPDATA_DIR/deny_write" ]; then
      echo "You do not have permission to edit this collection." >&2
      exit 1
    fi
    cat > "$BITWARDENCLI_APPDATA_DIR/created.b64"
    echo '{"id":"new-item-1"}'
    ;;
  edit)
    cat > "$BITWARDENCLI_APPDATA_DIR/edited.b64"
    echo '{"id":"item-existing-1"}'
    ;;
esac
"#;

    #[test]
    fn save_login_creates_in_collection_unlocks_with_touch_id_updates_and_handles_permission_denial() {
        let (tmp, mgr, sessions, touch, bw_bin) = test_env("save", FAKE_BW_WRITE, Duration::from_secs(5), true);
        let acct_id = crate::persona::new_id();
        sessions.set(&acct_id, "sess-secret-token-50").unwrap();
        let appdata = appdata_dir(&tmp.0, &acct_id).unwrap();

        let acct = BitwardenAccount {
            id: acct_id.clone(),
            email: "ana@acme.com".into(),
            server: String::new(),
            organizations: vec![OrgInfo { id: "org-1".into(), name: "Acme".into() }],
            collections: vec![CollectionInfo { id: "col-eng".into(), name: "Engineering".into(), organization_id: "org-1".into() }],
        };
        let work_id = crate::persona::new_id();
        let mut work = Persona { id: work_id.clone(), name: "Work".into(), color: "orange".into(), icon: "briefcase".into(), ..Persona::personal() };
        work.bitwarden = Some(PersonaBitwarden {
            account_id: acct_id.clone(),
            scope: Scope::Collection { id: "col-eng".into(), name: "Engineering".into(), organization_id: "org-1".into() },
        });
        let mut cfg = Config::default();
        cfg.bw_path = bw_bin.to_string_lossy().into_owned();
        cfg.bitwarden_accounts = vec![acct];
        cfg.personas = vec![Persona::personal(), work];
        mgr.sync_config(&cfg);
        assert!(mgr.can_save_for(&work_id), "connected persona can save to Bitwarden even while locked");
        assert!(!mgr.can_save_for(crate::persona::DEFAULT_ID), "unconnected persona cannot save to Bitwarden");

        // 1. Account starts locked -> save asks for Touch ID first, then pipes base64 JSON to `bw create item`.
        let new_login = Login {
            origin: "https://github.com".into(),
            username: "ana@acme.com".into(),
            password: "SuperSecretCreate!50".into(),
            persona: Some(work_id.clone()),
        };
        assert_eq!(mgr.save_login(&new_login, &work_id).unwrap(), SaveStatus::Added);
        assert_eq!(touch.calls.load(Ordering::Relaxed), 1, "Touch ID prompted on locked Bitwarden");
        let b64 = std::fs::read_to_string(appdata.join("created.b64")).unwrap();
        let created: serde_json::Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(b64.trim()).unwrap()).unwrap();
        assert_eq!(created["type"], 1);
        assert_eq!(created["name"], "github.com");
        assert_eq!(created["organizationId"], "org-1");
        assert_eq!(created["collectionIds"], serde_json::json!(["col-eng"]));
        assert_eq!(created["login"]["username"], "ana@acme.com");
        assert_eq!(created["login"]["password"], "SuperSecretCreate!50");
        assert_eq!(created["login"]["uris"][0]["uri"], "https://github.com");
        let log = std::fs::read_to_string(appdata.join("invocations.log")).unwrap();
        assert!(!log.contains("SuperSecretCreate!50"), "password never appears in bw args");
        assert!(!log.contains("sess-secret-token-50"), "session key never appears in bw args");

        // 2. Updating an existing login preserves its notes/custom fields and pipes to `bw edit item <id>`.
        std::fs::write(
            appdata.join("existing_item.json"),
            r#"[{"id":"item-existing-1","type":1,"organizationId":"org-1","collectionIds":["col-eng"],"login":{"username":"ana@acme.com","uris":[{"uri":"https://github.com"}]}}]"#,
        )
        .unwrap();
        std::fs::write(
            appdata.join("get_item.json"),
            r#"{"id":"item-existing-1","type":1,"name":"GitHub","notes":"keep-me","organizationId":"org-1","collectionIds":["col-eng"],"login":{"username":"ana@acme.com","password":"OldPassword!1","uris":[{"uri":"https://github.com"}]}}"#,
        )
        .unwrap();
        let updated_login = Login { password: "UpdatedPassword!2".into(), ..new_login.clone() };
        assert_eq!(mgr.save_login(&updated_login, &work_id).unwrap(), SaveStatus::Updated);
        let b64 = std::fs::read_to_string(appdata.join("edited.b64")).unwrap();
        let edited: serde_json::Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(b64.trim()).unwrap()).unwrap();
        assert_eq!(edited["notes"], "keep-me", "existing item metadata is preserved on update");
        assert_eq!(edited["login"]["password"], "UpdatedPassword!2");

        // 3. Organization permission refusal returns PermissionDenied so vault::save_to falls back to Keychain.
        std::fs::remove_file(appdata.join("existing_item.json")).unwrap();
        std::fs::write(appdata.join("deny_write"), "1").unwrap();
        let denied = mgr.save_login(&new_login, &work_id).unwrap();
        assert!(matches!(denied, SaveStatus::PermissionDenied(ref m) if m.contains("permission")), "got {denied:?}");

        // 4. Cancelling Touch ID while locked propagates an error without creating an item.
        mgr.lock_all();
        *touch.allow.lock().unwrap() = false;
        let err = mgr.save_login(&new_login, &work_id).unwrap_err();
        assert_eq!(err, BwError::TouchIdCancelled.to_string());
    }

    const FAKE_BW_INTERACTIVE: &str = r#"
LOG="$BITWARDENCLI_APPDATA_DIR/invocations.log"
echo "ARGS:$*" >> "$LOG"
cmd="${1:-}"
shift || true
case "$cmd" in
  login)
    email="$1"
    shift || true
    method=""
    code=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --method) method="${2:-}"; shift 2 || break ;;
        --code) code="${2:-}"; shift 2 || break ;;
        *) shift ;;
      esac
    done
    case "$email" in
      newdevice@acme.com)
        printf 'Could not find data file, "%s/data.json"; creating it instead.\n' "$BITWARDENCLI_APPDATA_DIR" >&2
        printf '? New device verification required. Enter OTP sent to login email: ' >&2
        if ! IFS= read -r otp; then
          echo "Code is required." >&2
          exit 1
        fi
        printf '\033[17D\033[2K? New device verification required. Enter OTP sent to login email: %s\n' "$otp" >&2
        if [ "$otp" != "84729103" ]; then
          echo "Invalid New Device OTP" >&2
          exit 1
        fi
        echo "SESSION_NEW_DEVICE_OK" > "$BITWARDENCLI_APPDATA_DIR/session"
        echo "$email" > "$BITWARDENCLI_APPDATA_DIR/email"
        echo "SESSION_NEW_DEVICE_OK"
        ;;
      email2fa@acme.com)
        printf '? Two-step login code: ' >&2
        if ! IFS= read -r otp; then
          echo "Code is required." >&2
          exit 1
        fi
        if [ "$otp" != "654321" ]; then
          echo "Two-step token is invalid. Try again." >&2
          exit 1
        fi
        echo "SESSION_EMAIL_2FA_OK" > "$BITWARDENCLI_APPDATA_DIR/session"
        echo "$email" > "$BITWARDENCLI_APPDATA_DIR/email"
        echo "SESSION_EMAIL_2FA_OK"
        ;;
      multi2fa@acme.com)
        if [ -z "$method" ]; then
          printf '? Two-step login method: (Use arrow keys)\n> Authenticator\n  Email\n' >&2
          IFS= read -r _ || true
          exit 1
        fi
        if [ "$method" = "1" ] && [ -z "$code" ]; then
          printf '? Two-step login code: ' >&2
          IFS= read -r code || true
        fi
        if [ "$code" != "998877" ]; then
          echo "Two-step token is invalid. Try again." >&2
          exit 1
        fi
        echo "SESSION_MULTI_2FA_OK" > "$BITWARDENCLI_APPDATA_DIR/session"
        echo "$email" > "$BITWARDENCLI_APPDATA_DIR/email"
        echo "SESSION_MULTI_2FA_OK"
        ;;
    esac
    ;;
  status)
    email="newdevice@acme.com"
    [ -f "$BITWARDENCLI_APPDATA_DIR/email" ] && email=$(cat "$BITWARDENCLI_APPDATA_DIR/email")
    printf '{"status":"unlocked","userEmail":"%s"}\n' "$email"
    ;;
  sync)
    echo "Syncing complete."
    ;;
  list)
    echo '[]'
    ;;
esac
"#;

    #[test]
    fn new_device_email_otp_reuses_live_bw_prompt_without_sending_second_email() {
        let (tmp, mgr, sessions, _touch, _) = test_env("new-device", FAKE_BW_INTERACTIVE, Duration::from_secs(5), true);
        let pending_id = crate::persona::new_id();

        // 1. Initial login pauses on Bitwarden's new-device OTP prompt and returns DeviceVerificationRequired.
        let err = mgr
            .connect(ConnectRequest {
                email: "newdevice@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: Some(pending_id.clone()),
            })
            .unwrap_err();
        assert_eq!(err, BwError::DeviceVerificationRequired);

        // 2. Submitting an empty code keeps the SAME bw process alive (does not re-run bw login).
        let empty_err = mgr
            .connect(ConnectRequest {
                email: "newdevice@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: "   ".into(),
                existing_id: Some(pending_id.clone()),
            })
            .unwrap_err();
        assert!(empty_err.shakes_field(), "{empty_err:?}");

        // 3. Submitting the OTP writes to the SAME live bw process and connects cleanly.
        let acct = mgr
            .connect(ConnectRequest {
                email: "newdevice@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: "84729103".into(),
                existing_id: Some(pending_id.clone()),
            })
            .expect("new-device OTP succeeds");
        assert_eq!(acct.email, "newdevice@acme.com");
        assert_eq!(sessions.get(&acct.id).unwrap().as_deref(), Some("SESSION_NEW_DEVICE_OK"));

        // Verify `bw login` was invoked ONLY ONCE (never triggered a second email) and OTP never appeared in argv.
        let inv = std::fs::read_to_string(tmp.0.join("bitwarden").join(&acct.id).join("invocations.log")).unwrap();
        let login_count = inv.lines().filter(|l| l.starts_with("ARGS:login ")).count();
        assert_eq!(login_count, 1, "must reuse live bw login prompt: {inv}");
        assert!(!inv.contains("84729103"), "OTP must never appear in argv: {inv}");
    }

    #[test]
    fn new_device_wrong_otp_shakes_and_allows_retry_and_cleanup_kills_prompt() {
        let (tmp, mgr, _sessions, _touch, _) = test_env("new-device-err", FAKE_BW_INTERACTIVE, Duration::from_secs(5), true);
        let pending_id = crate::persona::new_id();

        let err = mgr
            .connect(ConnectRequest {
                email: "newdevice@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: Some(pending_id.clone()),
            })
            .unwrap_err();
        assert_eq!(err, BwError::DeviceVerificationRequired);

        // Wrong OTP -> WrongCredentials (shakes field), cleanly excludes "Could not find data file" and "? " echo.
        let bad = mgr
            .connect(ConnectRequest {
                email: "newdevice@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: "00000000".into(),
                existing_id: Some(pending_id.clone()),
            })
            .unwrap_err();
        assert!(bad.shakes_field(), "{bad:?}");
        assert_eq!(bad.user_message(), "Invalid New Device OTP");

        // Retrying with the corrected code re-spawns bw, detects the prompt, submits the code, and connects.
        let ok = mgr
            .connect(ConnectRequest {
                email: "newdevice@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: "84729103".into(),
                existing_id: Some(pending_id.clone()),
            })
            .expect("retry with valid OTP succeeds");
        assert_eq!(ok.email, "newdevice@acme.com");

        // Abandoning an open prompt via cleanup_pending kills the child and removes its directory.
        let abandoned_id = crate::persona::new_id();
        let err = mgr
            .connect(ConnectRequest {
                email: "newdevice@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: Some(abandoned_id.clone()),
            })
            .unwrap_err();
        assert_eq!(err, BwError::DeviceVerificationRequired);
        assert!(mgr.pending_login.lock().unwrap().is_some());
        mgr.cleanup_pending(&abandoned_id);
        assert!(mgr.pending_login.lock().unwrap().is_none());
        assert!(!tmp.0.join("bitwarden").join(&abandoned_id).exists());
    }

    #[test]
    fn single_and_multi_provider_interactive_2fa_flows() {
        let (_tmp, mgr, _sessions, _touch, _) = test_env("interactive-2fa", FAKE_BW_INTERACTIVE, Duration::from_secs(5), true);

        // Single-provider 2FA -> needs_method == false, reuses live prompt.
        let id1 = crate::persona::new_id();
        let err = mgr
            .connect(ConnectRequest {
                email: "email2fa@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: Some(id1.clone()),
            })
            .unwrap_err();
        assert!(matches!(err, BwError::TwoStepRequired { needs_method: false, .. }), "{err:?}");

        let ok = mgr
            .connect(ConnectRequest {
                email: "email2fa@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: "654321".into(),
                existing_id: Some(id1),
            })
            .expect("single-provider 2FA succeeds");
        assert_eq!(ok.email, "email2fa@acme.com");

        // Multi-provider 2FA -> needs_method == true; choosing Email with blank code triggers email & pauses.
        let id2 = crate::persona::new_id();
        let err = mgr
            .connect(ConnectRequest {
                email: "multi2fa@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: String::new(),
                existing_id: Some(id2.clone()),
            })
            .unwrap_err();
        assert!(matches!(err, BwError::TwoStepRequired { needs_method: true, .. }), "{err:?}");

        let sent = mgr
            .connect(ConnectRequest {
                email: "multi2fa@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: Some(TwoStepMethod::Email),
                two_step_code: String::new(),
                existing_id: Some(id2.clone()),
            })
            .unwrap_err();
        assert!(matches!(sent, BwError::TwoStepRequired { needs_method: false, .. }), "{sent:?}");

        let ok2 = mgr
            .connect(ConnectRequest {
                email: "multi2fa@acme.com".into(),
                master_password: "CorrectMaster!99".into(),
                use_api_key: false,
                client_id: String::new(),
                client_secret: String::new(),
                server: String::new(),
                two_step_method: None,
                two_step_code: "998877".into(),
                existing_id: Some(id2),
            })
            .expect("email 2FA code completes login");
        assert_eq!(ok2.email, "multi2fa@acme.com");
    }

    #[test]
    fn classify_error_handles_real_bw_code_required_and_new_device_errors() {
        crate::i18n::apply("en");
        assert!(matches!(classify_error("Code is required.", "", &[]), BwError::TwoStepRequired { needs_method: true, .. }));
        assert!(matches!(classify_error("Login failed. No provider selected.", "", &[]), BwError::TwoStepRequired { needs_method: true, .. }));
        assert_eq!(classify_error("Invalid New Device OTP", "", &[]), BwError::WrongCredentials("Invalid New Device OTP".into()));
        assert_eq!(
            clean_cli_message(
                "Could not find data file, \"/tmp/data.json\"; creating it instead.\n? New device verification required. Enter OTP sent to login email: 123\nInvalid New Device OTP\n",
                "",
                &["123"]
            ),
            "Invalid New Device OTP"
        );
    }
}
