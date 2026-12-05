//! Reads a local Google Chrome install (macOS): profiles, bookmarks, history, saved logins and cookies.
//!
//! Chrome keeps its SQLite files locked while it runs, so each database is copied to a private temp
//! dir first and read with the system `sqlite3`. Passwords and cookie values are encrypted with a key
//! kept in the Keychain ("Chrome Safe Storage"); reading that key makes macOS ask for the user's login
//! password, so `safe_storage_key` is only ever called on an explicit request. Secrets are never
//! logged or written to disk unencrypted.

// Nothing calls this yet: the import UI lands in a follow-up PR (#6). Remove then.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aes::Aes128;
use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockDecryptMut, KeyIvInit};
use cookie::{Cookie, SameSite};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

const SQLITE: &str = "/usr/bin/sqlite3";
/// Seconds between the Chrome epoch (1601-01-01) and the Unix epoch.
const CHROME_EPOCH_OFFSET: i64 = 11_644_473_600;

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    /// Folder name inside the Chrome dir, e.g. `Default` or `Profile 5`.
    pub dir: String,
    /// Name shown in Chrome's profile picker.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bookmark {
    pub title: String,
    pub url: String,
    /// Folder path, e.g. `Bookmarks bar/Dev`.
    pub folder: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Visit {
    pub url: String,
    pub title: String,
    pub visit_count: i64,
    pub last_visit_unix: i64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Login {
    /// `scheme://host[:port]`, see [`crate::vault::origin_of`].
    pub origin: String,
    pub username: String,
    pub password: String,
}

// Keeps the password out of `{:?}` output (and so out of logs and failed-assert messages).
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login").field("origin", &self.origin).field("username", &self.username).finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq)]
pub struct CookieRecord {
    pub host: String,
    pub name: String,
    pub value: String,
    pub path: String,
    /// `None` for session cookies.
    pub expires_unix: Option<i64>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<SameSite>,
}

impl std::fmt::Debug for CookieRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieRecord").field("host", &self.host).field("name", &self.name).finish_non_exhaustive()
    }
}

impl CookieRecord {
    /// For `WebView::set_cookie`. wry hands WebKit `Cookie::domain()`, which strips one leading dot,
    /// and a domain without its dot turns a `.example.com` cookie into a host-only one that
    /// `www.example.com` never sees. Doubling the dot leaves WebKit the dot it needs.
    /// ponytail: relies on the cookie crate stripping exactly one dot (pinned by a test below).
    pub fn to_cookie(&self) -> Cookie<'static> {
        let domain = if self.host.starts_with('.') { format!(".{}", self.host) } else { self.host.clone() };
        let mut b = Cookie::build((self.name.clone(), self.value.clone()))
            .domain(domain)
            .path(self.path.clone())
            .secure(self.secure)
            .http_only(self.http_only);
        if let Some(s) = self.same_site {
            b = b.same_site(s);
        }
        if let Some(t) = self.expires_unix.and_then(|t| cookie::time::OffsetDateTime::from_unix_timestamp(t).ok()) {
            b = b.expires(t);
        }
        b.build()
    }
}

// ---------------------------------------------------------------------------------------------
// Locations and temp copies

fn chrome_dir() -> Result<PathBuf, String> {
    let dir = dirs::data_dir().ok_or("no application support folder")?.join("Google").join("Chrome");
    if dir.is_dir() { Ok(dir) } else { Err("Chrome isn't installed here (no Google/Chrome folder)".into()) }
}

fn profile_dir(p: &Profile) -> Result<PathBuf, String> {
    Ok(chrome_dir()?.join(&p.dir))
}

/// A private (0700) scratch dir, removed when dropped, on every path out.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
        let path = std::env::temp_dir().join(format!("vb-chrome-{}-{nanos}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::DirBuilder::new().mode(0o700).create(&path).map_err(|e| format!("temp dir: {e}"))?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copies the database (and its -wal/-journal, if present) aside and runs one query on the copy.
fn query(db: &Path, sql: &str) -> Result<Vec<Value>, String> {
    let tmp = TempDir::new()?;
    let name = db.file_name().and_then(|n| n.to_str()).ok_or("bad database path")?;
    let copy = tmp.0.join(name);
    std::fs::copy(db, &copy).map_err(|e| format!("can't read {name}: {e}"))?;
    for suffix in ["-wal", "-journal"] {
        let side = db.with_file_name(format!("{name}{suffix}"));
        if side.exists() {
            std::fs::copy(&side, tmp.0.join(format!("{name}{suffix}"))).map_err(|e| format!("can't read {name}{suffix}: {e}"))?;
        }
    }
    let out = Command::new(SQLITE).arg("-json").arg(&copy).arg(sql).output().map_err(|e| format!("can't run sqlite3: {e}"))?;
    if !out.status.success() {
        return Err(format!("sqlite3 failed on {name}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    // sqlite3 prints nothing at all for an empty result.
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("unreadable sqlite3 output: {e}"))
}

fn text(row: &Value, col: &str) -> String {
    row[col].as_str().unwrap_or_default().to_owned()
}

fn int(row: &Value, col: &str) -> i64 {
    row[col].as_i64().unwrap_or(0)
}

fn from_hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()).collect()
}

fn chrome_to_unix(us: i64) -> i64 {
    us / 1_000_000 - CHROME_EPOCH_OFFSET
}

// ---------------------------------------------------------------------------------------------
// Profiles, bookmarks, history (no Keychain)

pub fn profiles() -> Vec<Profile> {
    let Ok(dir) = chrome_dir() else { return Vec::new() };
    let state: Value = std::fs::read_to_string(dir.join("Local State")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let mut out: Vec<Profile> = state["profile"]["info_cache"]
        .as_object()
        .map(|m| m.iter().map(|(d, v)| Profile { dir: d.clone(), name: v["name"].as_str().unwrap_or(d).to_owned() }).collect())
        .unwrap_or_default();
    out.sort_by(|a, b| (a.dir != "Default", &a.dir).cmp(&(b.dir != "Default", &b.dir)));
    out
}

pub fn bookmarks(p: &Profile) -> Result<Vec<Bookmark>, String> {
    match std::fs::read_to_string(profile_dir(p)?.join("Bookmarks")) {
        Ok(raw) => parse_bookmarks(&raw),
        // A profile that never saved a bookmark has no file.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("can't read bookmarks: {e}")),
    }
}

fn parse_bookmarks(raw: &str) -> Result<Vec<Bookmark>, String> {
    fn walk(node: &Value, folder: &str, out: &mut Vec<Bookmark>) {
        let title = node["name"].as_str().unwrap_or_default();
        match node["type"].as_str() {
            Some("url") => {
                if let Some(url) = node["url"].as_str() {
                    out.push(Bookmark { title: title.to_owned(), url: url.to_owned(), folder: folder.to_owned() });
                }
            }
            _ => {
                let here = if folder.is_empty() { title.to_owned() } else { format!("{folder}/{title}") };
                for child in node["children"].as_array().into_iter().flatten() {
                    walk(child, &here, out);
                }
            }
        }
    }
    let v: Value = serde_json::from_str(raw).map_err(|e| format!("bad bookmarks file: {e}"))?;
    let mut out = Vec::new();
    for root in v["roots"].as_object().into_iter().flat_map(|m| m.values()).filter(|r| r.is_object()) {
        walk(root, "", &mut out);
    }
    Ok(out)
}

/// The largest icon Chrome cached for each of `hosts` (a page on that host, www. ignored), as PNG
/// `data:` URLs, so imported sites show their own icon before they are opened here.
pub fn favicons(p: &Profile, hosts: &[String]) -> Result<std::collections::HashMap<String, String>, String> {
    favicons_at(&profile_dir(p)?.join("Favicons"), hosts)
}

fn favicons_at(db: &Path, hosts: &[String]) -> Result<std::collections::HashMap<String, String>, String> {
    use std::collections::HashMap;
    let wanted: std::collections::HashSet<&str> = hosts.iter().map(String::as_str).collect();
    let host_of = |url: &str| url::Url::parse(url).ok()?.host_str().map(|h| h.trim_start_matches("www.").to_owned());
    // First the icon each host's pages map to, then that icon's biggest bitmap.
    let mut icon_of: HashMap<String, i64> = HashMap::new();
    for r in query(db, "SELECT page_url, icon_id FROM icon_mapping")? {
        if let Some(h) = host_of(&text(&r, "page_url")).filter(|h| wanted.contains(h.as_str())) {
            icon_of.entry(h).or_insert_with(|| int(&r, "icon_id"));
        }
    }
    if icon_of.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<String> = icon_of.values().map(i64::to_string).collect();
    let rows = query(db, &format!("SELECT icon_id, width, hex(image_data) AS png FROM favicon_bitmaps WHERE icon_id IN ({}) ORDER BY width DESC", ids.join(",")))?;
    let mut png_of: HashMap<i64, String> = HashMap::new();
    for r in rows {
        let png = from_hex(&text(&r, "png"));
        // Only real PNGs (the magic number) become data URLs.
        if png.starts_with(b"\x89PNG") {
            png_of.entry(int(&r, "icon_id")).or_insert_with(|| format!("data:image/png;base64,{}", base64(&png)));
        }
    }
    Ok(icon_of.into_iter().filter_map(|(h, id)| Some((h, png_of.get(&id)?.clone()))).collect())
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

pub fn history(p: &Profile, limit: usize) -> Result<Vec<Visit>, String> {
    history_at(&profile_dir(p)?.join("History"), limit)
}

fn history_at(db: &Path, limit: usize) -> Result<Vec<Visit>, String> {
    let rows = query(db, &format!("SELECT url, title, visit_count, last_visit_time FROM urls ORDER BY last_visit_time DESC LIMIT {limit}"))?;
    Ok(rows
        .iter()
        .map(|r| Visit { url: text(r, "url"), title: text(r, "title"), visit_count: int(r, "visit_count"), last_visit_unix: chrome_to_unix(int(r, "last_visit_time")) })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// Encryption

/// Derives the AES key from the "Chrome Safe Storage" password the way Chrome does on macOS.
fn derive_key(password: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
    key
}

/// Reads the key from the Keychain. This is what makes macOS ask for the login password.
pub fn safe_storage_key() -> Result<[u8; 16], String> {
    let out = Command::new("security")
        .args(["find-generic-password", "-w", "-s", "Chrome Safe Storage", "-a", "Chrome"])
        .output()
        .map_err(|e| format!("can't run security: {e}"))?;
    if !out.status.success() {
        return Err("couldn't read \"Chrome Safe Storage\" from the Keychain (denied or not there)".into());
    }
    let pw = String::from_utf8(out.stdout).map_err(|_| "Keychain password isn't text")?;
    Ok(derive_key(pw.trim_end_matches('\n')))
}

/// Decrypts a Chrome `v10` blob (AES-128-CBC, IV of 16 spaces, PKCS7). For cookies pass the cookie's
/// `host_key` when the database is version 24 or newer: the plaintext then starts with SHA-256 of the
/// host, which is checked and stripped.
pub fn decrypt(key: &[u8; 16], blob: &[u8], host_for_cookie: Option<&str>) -> Result<String, String> {
    let body = blob.strip_prefix(b"v10").ok_or("not a v10 blob")?;
    let mut plain = cbc::Decryptor::<Aes128>::new(key.into(), (&[b' '; 16]).into())
        .decrypt_padded_vec_mut::<Pkcs7>(body)
        .map_err(|_| "wrong key or corrupt data")?;
    if let Some(host) = host_for_cookie {
        if plain.len() < 32 || plain[..32] != Sha256::digest(host.as_bytes())[..] {
            return Err("wrong key or cookie from another host".into());
        }
        plain.drain(..32);
    }
    String::from_utf8(plain).map_err(|_| "decrypted data isn't text (wrong key?)".into())
}

// ---------------------------------------------------------------------------------------------
// Logins and cookies (need the key)

pub fn passwords(p: &Profile, key: &[u8; 16]) -> Result<Vec<Login>, String> {
    passwords_counted(p, key).map(|(logins, _)| logins)
}

/// Like [`passwords`], plus how many saved logins were found (decrypted or not). Chrome keeps
/// passwords saved to the Google account in `Login Data For Account` and local ones in `Login Data`;
/// a missing file is no passwords.
pub fn passwords_counted(p: &Profile, key: &[u8; 16]) -> Result<(Vec<Login>, usize), String> {
    let dir = profile_dir(p)?;
    let mut all = (Vec::new(), 0);
    for name in ["Login Data For Account", "Login Data"] {
        let db = dir.join(name);
        if !db.exists() {
            continue;
        }
        let (logins, total) = passwords_at(&db, key)?;
        for l in logins {
            if !all.0.iter().any(|o: &Login| o.origin == l.origin && o.username == l.username) {
                all.0.push(l);
            }
        }
        all.1 += total;
    }
    Ok(all)
}

fn passwords_at(db: &Path, key: &[u8; 16]) -> Result<(Vec<Login>, usize), String> {
    let rows = query(
        db,
        "SELECT origin_url, signon_realm, username_value, hex(password_value) AS pw FROM logins WHERE blacklisted_by_user = 0 AND length(password_value) > 0",
    )?;
    let logins = rows
        .iter()
        .filter_map(|r| {
            let origin = crate::vault::origin_of(&text(r, "origin_url")).or_else(|| crate::vault::origin_of(&text(r, "signon_realm")))?;
            let password = decrypt(key, &from_hex(&text(r, "pw")), None).ok().filter(|p| !p.is_empty())?;
            Some(Login { origin, username: text(r, "username_value"), password })
        })
        .collect();
    Ok((logins, rows.len()))
}

pub fn cookies(p: &Profile, key: &[u8; 16]) -> Result<Vec<CookieRecord>, String> {
    cookies_counted(p, key).map(|(c, _)| c)
}

/// Like [`cookies`], plus how many unexpired cookies were found (decrypted or not).
pub fn cookies_counted(p: &Profile, key: &[u8; 16]) -> Result<(Vec<CookieRecord>, usize), String> {
    let dir = profile_dir(p)?;
    let network = dir.join("Network").join("Cookies");
    cookies_at(&if network.exists() { network } else { dir.join("Cookies") }, key)
}

fn cookies_at(db: &Path, key: &[u8; 16]) -> Result<(Vec<CookieRecord>, usize), String> {
    let version = query(db, "SELECT value FROM meta WHERE key = 'version'")?
        .first()
        .and_then(|r| r["value"].as_str().and_then(|v| v.parse::<i64>().ok()).or_else(|| r["value"].as_i64()))
        .unwrap_or(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let rows = query(
        db,
        "SELECT host_key, name, value, hex(encrypted_value) AS ev, path, expires_utc, is_secure, is_httponly, samesite, has_expires FROM cookies",
    )?;
    let mut total = 0;
    let mut out = Vec::new();
    for r in &rows {
        let expires = (int(r, "has_expires") != 0 && int(r, "expires_utc") > 0).then(|| chrome_to_unix(int(r, "expires_utc")));
        if expires.is_some_and(|t| t <= now) {
            continue;
        }
        total += 1;
        let host = text(r, "host_key");
        let enc = from_hex(&text(r, "ev"));
        let value = if enc.is_empty() {
            text(r, "value")
        } else {
            match decrypt(key, &enc, (version >= 24).then_some(host.as_str())) {
                Ok(v) => v,
                Err(_) => continue,
            }
        };
        let same_site = match int(r, "samesite") {
            0 => Some(SameSite::None),
            1 => Some(SameSite::Lax),
            2 => Some(SameSite::Strict),
            _ => None,
        };
        out.push(CookieRecord {
            host,
            name: text(r, "name"),
            value,
            path: text(r, "path"),
            expires_unix: expires,
            secure: int(r, "is_secure") != 0,
            http_only: int(r, "is_httponly") != 0,
            same_site,
        });
    }
    Ok((out, total))
}

// ---------------------------------------------------------------------------------------------

/// Hidden `--chrome-report [--with-secrets]`. Prints counts and hostnames only, never a username,
/// password or cookie value. Only `--with-secrets` touches the Keychain.
pub fn report(with_secrets: bool) {
    use std::collections::BTreeSet;
    let profiles = profiles();
    if profiles.is_empty() {
        println!("no Chrome profiles found");
    }
    let key = if with_secrets {
        match safe_storage_key() {
            Ok(k) => Some(k),
            Err(e) => {
                println!("{e}");
                None
            }
        }
    } else {
        None
    };
    for p in &profiles {
        println!("profile {} ({})", p.dir, p.name);
        match bookmarks(p) {
            Ok(b) => println!("  bookmarks: {}", b.len()),
            Err(e) => println!("  bookmarks: {e}"),
        }
        match history(p, usize::MAX >> 1) {
            Ok(h) => {
                let hosts: Vec<String> = h.iter().filter_map(|v| url::Url::parse(&v.url).ok()?.host_str().map(str::to_owned)).take(5).collect();
                println!("  history: {} (newest hosts: {})", h.len(), hosts.join(", "));
            }
            Err(e) => println!("  history: {e}"),
        }
        let Some(key) = &key else { continue };
        let mut origins = BTreeSet::new();
        match passwords_counted(p, key) {
            Ok((l, total)) => {
                println!("  passwords: {} decrypted of {total}", l.len());
                origins.extend(l.into_iter().map(|l| l.origin));
            }
            Err(e) => println!("  passwords: {e}"),
        }
        match cookies_counted(p, key) {
            Ok((c, total)) => println!("  cookies: {} decrypted of {total}", c.len()),
            Err(e) => println!("  cookies: {e}"),
        }
        println!("  distinct login origins: {}", origins.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncryptMut, KeyIvInit};

    #[test]
    fn imported_favicons_become_png_data_urls_per_host() {
        let dir = TempDir::new().unwrap();
        let png = "89504E470D0A1A0A0000000D49484452";
        let db = make_db(
            &dir,
            "Favicons",
            &format!(
                "CREATE TABLE icon_mapping(id INTEGER PRIMARY KEY, page_url TEXT, icon_id INTEGER);
                 CREATE TABLE favicon_bitmaps(id INTEGER PRIMARY KEY, icon_id INTEGER, image_data BLOB, width INTEGER);
                 INSERT INTO icon_mapping(page_url, icon_id) VALUES ('https://www.instagram.com/', 1), ('https://other.test/', 2);
                 INSERT INTO favicon_bitmaps(icon_id, image_data, width) VALUES (1, X'{png}', 16), (1, X'{png}00', 32), (2, X'00', 32);"
            ),
        );
        let icons = favicons_at(&db, &["instagram.com".to_owned(), "missing.test".to_owned()]).unwrap();
        assert_eq!(icons.len(), 1);
        assert!(icons["instagram.com"].starts_with("data:image/png;base64,iVBORw0KGgo"));
    }

    #[test]
    fn domain_cookies_keep_their_leading_dot_for_webkit() {
        let rec = |host: &str| CookieRecord { host: host.into(), name: "n".into(), value: "v".into(), path: "/".into(), expires_unix: None, secure: true, http_only: true, same_site: None };
        assert_eq!(rec(".google.com").to_cookie().domain(), Some(".google.com"));
        assert_eq!(rec("accounts.google.com").to_cookie().domain(), Some("accounts.google.com"));
    }

    fn encrypt(key: &[u8; 16], plain: &[u8]) -> Vec<u8> {
        let ct = cbc::Encryptor::<Aes128>::new(key.into(), (&[b' '; 16]).into()).encrypt_padded_vec_mut::<Pkcs7>(plain);
        [b"v10".as_slice(), &ct].concat()
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    const KEY: [u8; 16] = *b"0123456789abcdef";

    #[test]
    fn key_derivation_matches_python_pbkdf2() {
        // hashlib.pbkdf2_hmac('sha1', b'peanuts', b'saltysalt', 1003, 16)
        assert_eq!(hex(&derive_key("peanuts")), "d9a09d499b4e1b7461f28e67972c6dbd");
    }

    #[test]
    fn password_blob_round_trips() {
        let blob = encrypt(&KEY, "hunter2 çãõ".as_bytes());
        assert_eq!(decrypt(&KEY, &blob, None).unwrap(), "hunter2 çãõ");
    }

    #[test]
    fn cookie_blob_checks_and_strips_the_host_hash() {
        let mut plain = Sha256::digest(b".example.com").to_vec();
        plain.extend_from_slice(b"session-token");
        let blob = encrypt(&KEY, &plain);
        assert_eq!(decrypt(&KEY, &blob, Some(".example.com")).unwrap(), "session-token");
        assert!(decrypt(&KEY, &blob, Some(".evil.com")).is_err());
    }

    #[test]
    fn wrong_key_or_format_fails_cleanly() {
        let blob = encrypt(&KEY, b"hunter2");
        assert!(decrypt(b"fedcba9876543210", &blob, None).is_err());
        assert!(decrypt(&KEY, b"v11whatever-16-bytes", None).is_err());
        assert!(decrypt(&KEY, b"v10short", None).is_err());
        assert!(decrypt(&KEY, b"", None).is_err());
    }

    #[test]
    fn bookmarks_walk_every_root() {
        let raw = r#"{"roots":{
            "bookmark_bar":{"name":"Bookmarks bar","type":"folder","children":[
                {"name":"A","type":"url","url":"https://a.test/"},
                {"name":"Dev","type":"folder","children":[{"name":"B","type":"url","url":"https://b.test/"}]}]},
            "other":{"name":"Other","type":"folder","children":[{"name":"C","type":"url","url":"https://c.test/"}]},
            "sync_transaction_version":"3"}}"#;
        let b = parse_bookmarks(raw).unwrap();
        let got: Vec<_> = b.iter().map(|x| (x.title.as_str(), x.folder.as_str())).collect();
        assert_eq!(got, [("A", "Bookmarks bar"), ("B", "Bookmarks bar/Dev"), ("C", "Other")]);
    }

    /// Builds a throwaway sqlite file with the system sqlite3.
    fn make_db(dir: &TempDir, name: &str, sql: &str) -> PathBuf {
        let path = dir.0.join(name);
        let status = Command::new(SQLITE).arg(&path).arg(sql).status().unwrap();
        assert!(status.success());
        path
    }

    #[test]
    fn history_reads_a_locked_copy_and_converts_time() {
        let dir = TempDir::new().unwrap();
        // 2024-01-01T00:00:00Z in Chrome time.
        let chrome_us = (1_704_067_200 + CHROME_EPOCH_OFFSET) * 1_000_000;
        let db = make_db(
            &dir,
            "History",
            &format!(
                "CREATE TABLE urls(id INTEGER PRIMARY KEY, url TEXT, title TEXT, visit_count INTEGER, last_visit_time INTEGER);
                 INSERT INTO urls(url,title,visit_count,last_visit_time) VALUES ('https://old.test/','Old',1,1), ('https://new.test/','Nova \"aspas\"',3,{chrome_us});"
            ),
        );
        let v = history_at(&db, 10).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], Visit { url: "https://new.test/".into(), title: "Nova \"aspas\"".into(), visit_count: 3, last_visit_unix: 1_704_067_200 });
        assert_eq!(history_at(&db, 1).unwrap().len(), 1);
    }

    #[test]
    fn passwords_skip_blacklisted_empty_and_undecryptable() {
        let dir = TempDir::new().unwrap();
        let good = hex(&encrypt(&KEY, b"s3cret"));
        let other = hex(&encrypt(b"fedcba9876543210", b"x"));
        let db = make_db(
            &dir,
            "Login Data",
            &format!(
                "CREATE TABLE logins(origin_url TEXT, signon_realm TEXT, username_value TEXT, password_value BLOB, blacklisted_by_user INTEGER);
                 INSERT INTO logins VALUES
                  ('https://Example.com:443/login','https://example.com/','ana',X'{good}',0),
                  ('','https://realm.test:8443/','bia',X'{good}',0),
                  ('https://never.test/','https://never.test/','',X'',1),
                  ('https://empty.test/','https://empty.test/','cid',X'',0),
                  ('https://other.test/','https://other.test/','dan',X'{other}',0);"
            ),
        );
        let (logins, total) = passwords_at(&db, &KEY).unwrap();
        assert_eq!(total, 3);
        assert_eq!(
            logins.iter().map(|l| (l.origin.as_str(), l.username.as_str(), l.password.as_str())).collect::<Vec<_>>(),
            [("https://example.com", "ana", "s3cret"), ("https://realm.test:8443", "bia", "s3cret")]
        );
    }

    #[test]
    fn cookies_skip_expired_and_strip_host_hash_on_v24() {
        let dir = TempDir::new().unwrap();
        let future = (4_000_000_000 + CHROME_EPOCH_OFFSET) * 1_000_000;
        let past = (1_000_000_000 + CHROME_EPOCH_OFFSET) * 1_000_000;
        let enc = |host: &str, v: &str| {
            let mut p = Sha256::digest(host.as_bytes()).to_vec();
            p.extend_from_slice(v.as_bytes());
            hex(&encrypt(&KEY, &p))
        };
        let (a, gone) = (enc(".a.test", "tok-a"), enc(".gone.test", "x"));
        let db = make_db(
            &dir,
            "Cookies",
            &format!(
                "CREATE TABLE meta(key TEXT, value TEXT); INSERT INTO meta VALUES('version','24');
                 CREATE TABLE cookies(host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB, path TEXT, expires_utc INTEGER, is_secure INTEGER, is_httponly INTEGER, samesite INTEGER, has_expires INTEGER);
                 INSERT INTO cookies VALUES
                  ('.a.test','sid','',X'{a}','/',{future},1,1,1,1),
                  ('plain.test','pref','dark',X'','/x',0,0,0,-1,0),
                  ('.gone.test','old','',X'{gone}','/',{past},0,0,1,1);"
            ),
        );
        let (c, total) = cookies_at(&db, &KEY).unwrap();
        assert_eq!(total, 2);
        assert_eq!(c.len(), 2);
        assert_eq!((c[0].host.as_str(), c[0].value.as_str(), c[0].expires_unix, c[0].secure, c[0].http_only, c[0].same_site), (".a.test", "tok-a", Some(4_000_000_000), true, true, Some(SameSite::Lax)));
        assert_eq!((c[1].value.as_str(), c[1].expires_unix, c[1].path.as_str()), ("dark", None, "/x"));
        let k = c[0].to_cookie();
        assert_eq!((k.name(), k.value(), k.domain(), k.path(), k.secure(), k.http_only()), ("sid", "tok-a", Some(".a.test"), Some("/"), Some(true), Some(true)));
    }

    #[test]
    fn temp_copies_are_private_and_removed() {
        let dir = TempDir::new().unwrap();
        let path = dir.0.clone();
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(dir);
        assert!(!path.exists());
    }
}

#[cfg(test)]
mod probe {
    #[test]
    #[ignore]
    fn probe_import_all_profiles() {
        for p in super::profiles() {
            eprintln!("profile {:?}", p);
            let mut lib = crate::library::Library::default();
            let b = super::bookmarks(&p);
            eprintln!("  bookmarks {:?}", b.as_ref().map(|v| v.len()));
            if let Ok(b) = b { lib.import_favorites(b.into_iter().map(|b| crate::library::Favorite { title: b.title, url: b.url }).collect()); }
            let h = super::history(&p, 5000);
            eprintln!("  history {:?}", h.as_ref().map(|v| v.len()));
            if let Ok(h) = h {
                lib.import_history(h.into_iter().map(|v| crate::library::Visit { url: v.url, title: v.title, visits: v.visit_count.max(1) as u32, last: v.last_visit_unix }).collect());
                let hosts = lib.frequent_hosts(40);
                let f = super::favicons(&p, &hosts);
                eprintln!("  favicons {:?}", f.as_ref().map(|v| v.len()));
                if let Ok(f) = f { lib.import_icons(f); }
            }
            let mut ui = crate::ui::Ui::headless();
            *ui.shared.library.lock().unwrap() = lib;
            ui.refresh_favorites();
            eprintln!("  ok");
        }
    }
}
