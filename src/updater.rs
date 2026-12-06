//! Auto-update from GitHub Releases: discovery, a verified download staged beside the installed
//! app, and a helper that swaps it in and rolls back if the new version never confirms its start.
//! No UI here. The intended call sequence for the UI:
//!
//! 1. At startup: `rolled_back(&notice_path(), env!("CARGO_PKG_VERSION"))` says whether the helper
//!    took back a release that failed to start (do not offer that one again), and once the window is
//!    up `confirm_start(&std::env::current_exe()?)` tells a waiting helper this version is healthy.
//! 2. Now and then (e.g. hourly) and on "Check for updates": `check(env!("CARGO_PKG_VERSION"), test_tag)`
//!    with `test_tag = std::env::var("VOICE_BROWSER_UPDATE_TAG").ok().as_deref()`. `Ok(Some(release))` means
//!    a newer stable release (or the named test prerelease) exists; both calls block, run them off the UI thread.
//! 3. On "Restart to update": `target = current_target()?`, `stage = prepare(&release, &target)?`,
//!    `install(&stage, &target, &release.tag_name, &notice_path())?`, then quit the app. The helper waits
//!    for this process to exit, swaps the .app, relaunches it, and keeps the old one until it confirms.
//! 4. As the app quits: `adopt_name()` renames a bundle still called "Voice Browser.app" (where
//!    installs from before the rename update into) to "Hail.app". Never while it runs: LaunchServices
//!    keeps a running app at the path it launched from, so a restarted Dock (which also owns ⌘Tab)
//!    can't find it and leaves it out of both (issue #26).
//!
//! The repository is private, so requests carry a token (see [`token`]); it is only sent to
//! api.github.com and never logged or written. Only builds signed by the same identity as the running
//! app may replace it, so an ad-hoc signed app (no stable identity) refuses to auto-install.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde::Deserialize;

use crate::i18n::{tr, tr_with};

const API: &str = "https://api.github.com/repos/IsraelAraujo70/voice-controled-browser";
const ASSET: &str = "Hail-macOS.zip";
const APP: &str = "Hail.app";
/// The app's name before it was Hail. Installs from then (0.1.x) download `Voice-Browser-macOS.zip`
/// and swap the `Voice Browser.app` inside it into their own bundle path, so every release still
/// publishes that asset, and the app renames such a bundle once ([`adopt_name`]).
const LEGACY_APP: &str = "Voice Browser.app";
/// Shared with the helper of an older version that installed this one: this version confirms its
/// start there, so the name stays.
const STAGE: &str = ".voice-browser-update";
const INSTALL_SCRIPT: &str = include_str!("updater-install.sh");

#[derive(Clone, Deserialize)]
pub struct Asset {
    pub id: u64,
    pub name: String,
    pub digest: Option<String>,
    pub size: u64,
}

#[derive(Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub draft: bool,
    pub prerelease: bool,
    pub assets: Vec<Asset>,
    /// The release notes; the release workflow puts `minimum-macos: X.Y` in them.
    #[serde(default)]
    pub body: Option<String>,
}

/// The oldest macOS a release launches on, from the `minimum-macos: 14.0` line the release
/// workflow writes into its notes (from `LSMinimumSystemVersion`). Releases from before that line
/// existed all ran on macOS 12.
fn minimum_macos(release: &Release) -> (u64, u64) {
    let body = release.body.as_deref().unwrap_or_default();
    body.lines()
        .find_map(|line| line.split("minimum-macos:").nth(1))
        .and_then(|v| {
            let v = v.trim().trim_end_matches("-->").trim();
            let mut parts = v.split('.');
            Some((parts.next()?.parse().ok()?, parts.next().and_then(|m| m.parse().ok()).unwrap_or(0)))
        })
        .unwrap_or((12, 0))
}

/// The running macOS version (major, minor), or None when it can't be read (not macOS).
fn running_macos() -> Option<(u64, u64)> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 32];
        let mut len = buf.len();
        // SAFETY: sysctlbyname with a NUL-terminated name and a buffer of `len` bytes it may fill.
        let ok = unsafe { libc::sysctlbyname(c"kern.osproductversion".as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) } == 0;
        let text = std::str::from_utf8(buf.get(..len)?).ok()?.trim_end_matches('\0');
        let mut parts = text.split('.');
        ok.then(|| Some((parts.next()?.parse().ok()?, parts.next().and_then(|m| m.parse().ok()).unwrap_or(0))))?
    }
    #[cfg(not(target_os = "macos"))]
    None
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(300)))
        // The asset download redirects to another host, which must never see the token.
        .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
        .build()
        .into()
}

/// `GH_TOKEN` / `GITHUB_TOKEN`, else `gh auth token` (apps started from Finder have a tiny PATH, so
/// the usual Homebrew locations come first), else `None` (anonymous works once the repo is public).
pub fn token() -> Option<String> {
    let clean = |s: &str| Some(s.trim().to_owned()).filter(|t| !t.is_empty() && !t.contains(char::is_whitespace));
    ["GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .find_map(|name| std::env::var(name).ok().and_then(|v| clean(&v)))
        .or_else(|| {
            ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "gh"].iter().find_map(|gh| {
                let out = Command::new(gh).args(["auth", "token"]).stdin(std::process::Stdio::null()).output().ok()?;
                out.status.success().then(|| clean(&String::from_utf8_lossy(&out.stdout))).flatten()
            })
        })
}

fn get(url: &str, token: Option<&str>) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
    let request = agent().get(url).header("User-Agent", "Hail-updater");
    match token {
        Some(token) => request.header("Authorization", &format!("Bearer {token}")),
        None => request,
    }
}

/// Only stable semver triples participate in automatic updates.
fn stable(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim_start_matches('v').split('.');
    let value = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    parts.next().is_none().then_some(value)
}

/// Whether `release` should be offered to the running `current` version on macOS `running`: never
/// one this Mac can't launch, which would download, fail to start and roll back on every check.
fn offered(release: &Release, current: &str, test_tag: Option<&str>, running: Option<(u64, u64)>) -> bool {
    if running.is_some_and(|os| os < minimum_macos(release)) {
        return false;
    }
    let newer = if test_tag.is_some() {
        release.tag_name.trim_start_matches('v') != current
    } else {
        stable(&release.tag_name)
            .zip(stable(current.split('-').next().unwrap_or(current)))
            .is_some_and(|(next, installed)| next > installed || (next == installed && current.contains('-')))
    };
    !release.draft && (!release.prerelease || test_tag.is_some()) && newer
}

/// Finds a newer stable release; a prerelease is only offered when named by `test_tag`.
pub fn check(current: &str, test_tag: Option<&str>) -> Result<Option<Release>, String> {
    let url = match test_tag {
        Some(tag) => {
            if !(tag.starts_with('v') && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))) {
                return Err("Invalid test tag".into());
            }
            format!("{API}/releases/tags/{tag}")
        }
        None => format!("{API}/releases/latest"),
    };
    let token = token();
    let mut response = match get(&url, token.as_deref()).call() {
        Ok(response) => response,
        // A private repo answers 404 to a caller it does not know.
        Err(ureq::Error::StatusCode(404)) if token.is_none() => {
            return Err(tr("update.err.private_repo").into());
        }
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(_) => return Err(tr("update.err.check").into()),
    };
    let release: Release = response.body_mut().read_json().map_err(|_| tr("update.err.metadata"))?;
    Ok(offered(&release, current, test_tag, running_macos()).then_some(release))
}

/// Returns the enclosing .app of the running executable.
pub fn install_target(executable: &Path) -> Result<PathBuf, String> {
    let bundle = executable.parent().and_then(Path::parent).and_then(Path::parent);
    match bundle {
        Some(bundle) if bundle.extension().is_some_and(|v| v == "app") => Ok(bundle.to_owned()),
        _ => Err(tr("update.err.not_installed").into()),
    }
}

/// Where this process's bundle lives: the enclosing .app of the executable ([`adopt_name`] only moves
/// it as the process ends).
pub fn current_target() -> Result<PathBuf, String> {
    install_target(&std::env::current_exe().map_err(|e| e.to_string())?)
}

/// Where a bundle should move to become `Hail.app`, if it should. Only a bundle still called
/// `Voice Browser.app` moves, never a name the user picked, and never onto an existing `Hail.app`.
/// Never while someone else holds the stage (`staged`): from the swap until the helper deletes the
/// stage, the helper may still move the bundle at `target` back out to restore the previous
/// version, and a download in progress will hand the helper this path, so the bundle must stay put.
fn adopted_name(bundle: &Path, staged: bool, hail_exists: bool) -> Option<PathBuf> {
    let dir = bundle.parent()?;
    (bundle.file_name()? == LEGACY_APP && !staged && !hail_exists).then(|| dir.join(APP))
}

/// Renames this process's bundle from `Voice Browser.app` to `Hail.app` (see [`adopted_name`]).
/// The app calls it as it quits, so the next launch starts from the new path. A quit for an update
/// holds the stage, so the swapped-in version keeps the old name until its own quit. A folder this
/// user can't write to keeps the old name: taking the lock fails and nothing changes.
pub fn adopt_name() {
    let Ok(bundle) = current_target() else { return };
    if let Some(renamed) = adopt_in(&bundle) {
        eprintln!("[update] renamed {} to {}", bundle.display(), renamed.display());
    }
}

fn adopt_in(bundle: &Path) -> Option<PathBuf> {
    let stage = stage_dir(bundle).ok()?;
    // The stage is also the install lock (see [`prepare`]): while this holds it, no helper and no
    // download can start on the old path. Already taken means an update is in flight: next launch.
    let locked = fs::create_dir(&stage).is_ok();
    let renamed = adopted_name(bundle, !locked, bundle.with_file_name(APP).exists())
        .filter(|renamed| fs::rename(bundle, renamed).is_ok());
    if locked {
        let _ = fs::remove_dir(&stage);
    }
    renamed
}

fn stage_dir(target: &Path) -> Result<PathBuf, String> {
    Ok(target.parent().ok_or(tr("update.err.no_dir"))?.join(STAGE))
}

/// The requirement a replacement must satisfy: the running app's designated requirement, which for a
/// stable identity pins the certificate. An ad-hoc signature only pins this build's hash, so it can't
/// vouch for a future one.
fn designated_requirement(codesign_output: &str) -> Result<String, String> {
    let requirement = codesign_output
        .lines()
        // An ad-hoc signature has no explicit requirement, so codesign prints the implied one as a comment.
        .find_map(|line| line.trim_start_matches("# ").strip_prefix("designated => "))
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .ok_or(tr("update.err.signature_unreadable"))?;
    if requirement.contains("cdhash") {
        return Err(tr("update.err.ad_hoc").into());
    }
    Ok(requirement.to_owned())
}

fn run(cmd: &mut Command, failure: &str) -> Result<(), String> {
    match cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status() {
        Ok(status) if status.success() => Ok(()),
        _ => Err(failure.into()),
    }
}

/// The downloaded file must hash to the SHA-256 GitHub published for the asset.
fn verify_digest(path: &Path, digest: &str) -> Result<(), String> {
    let sum = Command::new("/usr/bin/shasum").args(["-a", "256"]).arg(path).output().map_err(|e| e.to_string())?;
    if sum.status.success() && String::from_utf8_lossy(&sum.stdout).split_whitespace().next() == Some(digest) {
        Ok(())
    } else {
        Err(tr("update.err.checksum").into())
    }
}

/// The new app must have a valid signature that also satisfies `requirement`, the running app's
/// designated requirement: only a build signed by the same identity may replace it.
fn verify_app(app: &Path, requirement: &str) -> Result<(), String> {
    run(Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(app), tr("update.err.bad_signature"))?;
    run(
        Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(format!("-R={requirement}")).arg(app),
        tr("update.err.other_identity"),
    )
}

/// Downloads beside the installation, verifies GitHub's SHA-256 and that the new app is signed by the
/// same identity as the running one. A unique staging directory also acts as the install lock; failed
/// attempts clean it.
pub fn prepare(release: &Release, target: &Path) -> Result<PathBuf, String> {
    let asset = release.assets.iter().find(|a| a.name == ASSET).ok_or(tr("update.err.no_asset"))?;
    let digest = asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(tr("update.err.no_digest"))?;
    if asset.size == 0 || asset.size >= 512 * 1024 * 1024 {
        return Err(tr("update.err.size").into());
    }
    // Lock first, so `target` can't be renamed (see [`adopt_name`]) between reading its signature
    // and the helper swapping it.
    let stage = stage_dir(target)?;
    fs::create_dir(&stage).map_err(|_| tr("update.err.staged"))?;
    let result = (|| {
        // Refuse before downloading anything if this app can't tell a genuine update from a forged one.
        let signature = Command::new("/usr/bin/codesign")
            .args(["-d", "-r-"])
            .arg(target)
            .output()
            .map_err(|e| tr_with("update.err.codesign", &[("error", &e)]))?;
        let requirement = designated_requirement(&format!(
            "{}\n{}",
            String::from_utf8_lossy(&signature.stdout),
            String::from_utf8_lossy(&signature.stderr)
        ))?;
        let path = stage.join("download");
        let mut response = get(&format!("{API}/releases/assets/{}", asset.id), token().as_deref())
            .header("Accept", "application/octet-stream")
            .call()
            .map_err(|_| tr("update.err.download"))?;
        let mut file = fs::File::create(&path).map_err(|e| e.to_string())?;
        let copied = std::io::copy(&mut response.body_mut().as_reader().take(asset.size + 1), &mut file)
            .map_err(|_| tr("update.err.download"))?;
        if copied != asset.size {
            return Err(tr("update.err.incomplete").to_owned());
        }
        file.sync_all().map_err(|e| e.to_string())?;
        verify_digest(&path, digest)?;
        run(Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(&path).arg(&stage), tr("update.err.extract"))?;
        verify_app(&stage.join(APP), &requirement)?;
        fs::remove_file(path).map_err(|e| e.to_string())?;
        Ok(stage.clone())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

/// Starts a helper that waits for this process to exit, replaces the installation, and restarts it.
/// The helper keeps the previous version until the new one calls [`confirm_start`]; if the new one
/// exits first, the helper puts the previous version back, writes `tag` to `notice` (see
/// [`rolled_back`]), and restarts it.
pub fn install(stage: &Path, target: &Path, tag: &str, notice: &Path) -> Result<(), String> {
    let source = stage.join(APP);
    if !source.exists() {
        return Err(tr("update.err.stage_missing").into());
    }
    if let Some(dir) = notice.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let script = stage.join("install.sh");
    fs::write(&script, INSTALL_SCRIPT).map_err(|e| e.to_string())?;
    Command::new("/bin/sh")
        .arg(script)
        .arg(std::process::id().to_string())
        .arg(target)
        .arg(stage)
        .arg(&source)
        .arg(std::env::consts::OS)
        .arg(tag)
        .arg(notice)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| tr_with("update.err.helper", &[("error", &e)]))
}

/// Tells a waiting install helper that this freshly installed version started well, so it drops the
/// previous version. Call it once the window is up. Returns whether an install was waiting; without
/// one it does nothing.
pub fn confirm_start(executable: &Path) -> Result<bool, String> {
    let stage = stage_dir(&install_target(executable)?)?;
    confirm_in(&stage)
}

fn confirm_in(stage: &Path) -> Result<bool, String> {
    // Only the helper creates `previous`, after the old version quit; a download still being staged
    // by this process has none.
    if !stage.join("previous").exists() && !stage.join("healthy").exists() {
        return Ok(false);
    }
    if helper_alive(stage) {
        fs::write(stage.join("healthy"), b"").map_err(|e| e.to_string())?;
        return Ok(true);
    }
    // The helper died mid-install (logout, reboot). This version is up, so keep it and free the
    // stage, which would otherwise block every later update.
    fs::remove_dir_all(stage).map_err(|e| e.to_string())?;
    Ok(false)
}

fn helper_alive(stage: &Path) -> bool {
    let Ok(pid) = fs::read_to_string(stage.join("helper")) else {
        return false;
    };
    let pid = pid.trim();
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && Command::new("/bin/sh")
            .args(["-c", "kill -0 \"$1\" 2>/dev/null", "sh", pid])
            .status()
            .is_ok_and(|status| status.success())
}

/// [`confirm_start`] for the running executable, reporting on stderr. Call once the event loop is up.
pub fn confirm_current_start() {
    match std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| confirm_start(&exe)) {
        Ok(true) => eprintln!("[update] confirmed start"),
        // Not an installed .app, or no install waiting: nothing to confirm.
        Ok(false) | Err(_) => {}
    }
}

/// Hidden `--check-update` / `--self-update` flags: print the result and exit. `--self-update` stages
/// the release and starts the helper, which swaps and relaunches once this process has exited.
pub fn cli(install_now: bool) -> ! {
    let result: Result<String, String> = (|| {
        let test_tag = std::env::var("VOICE_BROWSER_UPDATE_TAG").ok();
        let Some(release) = check(env!("CARGO_PKG_VERSION"), test_tag.as_deref())? else {
            return Ok("up to date".to_owned());
        };
        if !install_now {
            return Ok(format!("update available {}", release.tag_name));
        }
        let target = current_target()?;
        let stage = prepare(&release, &target)?;
        install(&stage, &target, &release.tag_name, &notice_path())?;
        Ok(format!("installing {}", release.tag_name))
    })();
    match result {
        Ok(message) => {
            println!("{message}");
            std::process::exit(0)
        }
        Err(error) => {
            eprintln!("update error: {error}");
            std::process::exit(1)
        }
    }
}

/// Where the install helper records a release it rolled back.
pub fn notice_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("voice-browser").join("update-rolled-back")
}

/// The release tag the helper rolled back because it exited before it confirmed its start, as
/// recorded in `notice` by [`install`]. A later good install clears it; a tag no newer than
/// `current` is stale and ignored.
#[allow(dead_code)] // called by the Settings → Updates UI, wired separately
pub fn rolled_back(notice: &Path, current: &str) -> Option<String> {
    let tag = fs::read_to_string(notice).ok()?;
    let tag = tag.trim();
    // A test tag such as v0.1.1-rc.1 counts as its stable triple.
    let base = |version: &str| stable(version.split('-').next().unwrap_or(version));
    let newer = match (base(tag), base(current)) {
        (Some(rejected), Some(running)) => rejected > running || (rejected == running && tag.trim_start_matches('v') != current),
        _ => false,
    };
    newer.then(|| tag.to_owned())
}

#[cfg(all(test, target_os = "macos"))]
mod verify_tests {
    use super::{Asset, Release, agent, prepare, verify_app, verify_digest};
    use std::{fs, path::PathBuf, process::Command};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vb-verify-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_download_must_match_the_published_digest() {
        let file = scratch("digest").join("download");
        fs::write(&file, "hello").unwrap();
        assert!(verify_digest(&file, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824").is_ok());
        assert!(verify_digest(&file, &"0".repeat(64)).is_err());
    }

    /// A tiny bundle signed ad hoc under `identifier`.
    fn app(dir: &PathBuf, identifier: &str) -> PathBuf {
        let app = dir.join(format!("{identifier}.app"));
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join("Contents/MacOS/run"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(app.join("Contents/Info.plist"), format!(r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleExecutable</key><string>run</string><key>CFBundleIdentifier</key><string>{identifier}</string></dict></plist>"#)).unwrap();
        assert!(Command::new("chmod").arg("+x").arg(app.join("Contents/MacOS/run")).status().unwrap().success());
        assert!(Command::new("/usr/bin/codesign").args(["--force", "--sign", "-", "-i", identifier]).arg(&app).status().unwrap().success());
        app
    }

    #[test]
    fn an_update_must_satisfy_the_running_apps_requirement() {
        let dir = scratch("sign");
        let genuine = app(&dir, "dev.voicebrowser.test.genuine");
        let other = app(&dir, "dev.voicebrowser.test.other");
        let requirement = r#"identifier "dev.voicebrowser.test.genuine""#;
        assert!(verify_app(&genuine, requirement).is_ok());
        assert_eq!(verify_app(&other, requirement).unwrap_err(), "Update is not signed by the same identity as this app");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_legacy_folder_name_keeps_the_signature_valid() {
        // Releases ship the same signed Hail.app as "Voice Browser.app" for installs from before the rename.
        let dir = scratch("legacy");
        let signed = app(&dir, "dev.voicebrowser.test.genuine");
        let legacy = dir.join("Voice Browser.app");
        fs::rename(&signed, &legacy).unwrap();
        assert!(verify_app(&legacy, r#"identifier "dev.voicebrowser.test.genuine""#).is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_update_for_a_bundle_that_moved_away_fails_and_frees_the_lock() {
        // The bundle was renamed after this process computed its path: refuse before downloading.
        let dir = scratch("moved");
        let gone = dir.join("Voice Browser.app");
        let asset = Asset { id: 1, name: super::ASSET.into(), digest: Some(format!("sha256:{}", "0".repeat(64))), size: 1 };
        let release = Release { tag_name: "v9.9.9".into(), draft: false, prerelease: false, assets: vec![asset], body: None };
        assert!(prepare(&release, &gone).is_err());
        assert!(!dir.join(super::STAGE).exists(), "the next update can stage");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_token_never_follows_a_redirect() {
        assert_eq!(agent().config().redirect_auth_headers(), ureq::config::RedirectAuthHeaders::Never);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn release(tag: &str, prerelease: bool) -> Release {
        Release { tag_name: tag.into(), draft: false, prerelease, assets: vec![], body: None }
    }

    #[test]
    fn stable_versions_order_numerically_and_exclude_prereleases() {
        assert!(stable("v0.1.10") > stable("v0.1.9"));
        assert_eq!(stable("v0.1.2-rc.1"), None);
        assert_eq!(stable("v0.1.2.3"), None);
        assert_eq!(stable("malformed"), None);
    }

    #[test]
    fn only_a_newer_stable_release_is_offered() {
        assert!(offered(&release("v0.1.1", false), "0.1.0", None, None));
        assert!(!offered(&release("v0.1.0", false), "0.1.0", None, None));
        assert!(!offered(&release("v0.1.0", false), "0.1.1", None, None));
        // A prerelease build is offered its own stable release.
        assert!(offered(&release("v0.1.1", false), "0.1.1-rc.1", None, None));
        assert!(!offered(&release("v0.1.2-rc.1", true), "0.1.0", None, None));
        let draft = Release { draft: true, ..release("v0.1.1", false) };
        assert!(!offered(&draft, "0.1.0", None, None));
    }

    #[test]
    fn a_release_this_mac_cant_launch_is_never_offered() {
        let notes = |body: &str| Release { body: Some(body.into()), ..release("v0.2.0", false) };
        let needs_14 = notes("Requires macOS 14 or later.\n<!-- minimum-macos: 14.0 -->\n## What's Changed\n* feat: personas");
        assert_eq!(minimum_macos(&needs_14), (14, 0));
        assert!(!offered(&needs_14, "0.1.11", None, Some((13, 6))), "a Ventura Mac skips it instead of rolling back on every check");
        assert!(offered(&needs_14, "0.1.11", None, Some((14, 0))));
        assert!(offered(&needs_14, "0.1.11", None, Some((26, 1))));
        assert!(!offered(&Release { prerelease: true, ..needs_14.clone() }, "0.1.11", Some("v0.2.0"), Some((13, 0))), "nor as a test release");
        // Releases from before the line ran on macOS 12.
        assert_eq!(minimum_macos(&release("v0.1.11", false)), (12, 0));
        assert!(offered(&release("v0.1.12", false), "0.1.11", None, Some((12, 7))));
        assert_eq!(minimum_macos(&notes("minimum-macos: 15")), (15, 0));
    }

    #[test]
    fn a_test_tag_opts_into_that_prerelease_unless_already_running() {
        let rc = release("v0.1.1-rc.2", true);
        assert!(offered(&rc, "0.1.1-rc.1", Some("v0.1.1-rc.2"), None));
        assert!(!offered(&rc, "0.1.1-rc.2", Some("v0.1.1-rc.2"), None));
        assert!(!offered(&rc, "0.1.1-rc.1", None, None));
    }

    #[test]
    fn a_stable_identity_requirement_is_accepted_and_ad_hoc_is_refused() {
        let stable = "Executable=/x/Voice Browser.app/Contents/MacOS/voice-browser\n\
                      designated => identifier \"dev.voicebrowser.app\" and certificate leaf = H\"2099401144b50aad7b56c3760b1705e342b88257\"\n";
        assert_eq!(
            designated_requirement(stable).unwrap(),
            "identifier \"dev.voicebrowser.app\" and certificate leaf = H\"2099401144b50aad7b56c3760b1705e342b88257\""
        );
        let adhoc = "# designated => cdhash H\"91125eae5e1b8038b3b14fc59c87fa38a339387e\" or cdhash H\"f52aa0f9635a9c8c3252173772fa3b18ee4d4baf\"\n";
        assert!(designated_requirement(adhoc).unwrap_err().contains("ad-hoc"));
        assert!(designated_requirement("code object is not signed at all").is_err());
    }

    #[test]
    fn install_target_is_the_enclosing_app() {
        let exe = Path::new("/Applications/Voice Browser.app/Contents/MacOS/voice-browser");
        assert_eq!(install_target(exe).unwrap(), Path::new("/Applications/Voice Browser.app"));
        assert!(install_target(Path::new("/repo/target/debug/voice-browser")).is_err());
    }

    #[test]
    fn a_rolled_back_tag_no_newer_than_the_running_version_is_stale() {
        let dir = std::env::temp_dir().join(format!("vb-notice-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let notice = dir.join("update-rolled-back");
        fs::write(&notice, "v0.1.10\n").unwrap();
        assert_eq!(rolled_back(&notice, "0.1.9").as_deref(), Some("v0.1.10"));
        assert_eq!(rolled_back(&notice, "0.1.10"), None);
        assert_eq!(rolled_back(&notice, "0.1.11"), None);
        fs::write(&notice, "v0.1.1-rc.1\n").unwrap();
        assert_eq!(rolled_back(&notice, "0.1.0").as_deref(), Some("v0.1.1-rc.1"));
        assert_eq!(rolled_back(&notice, "0.1.1").as_deref(), Some("v0.1.1-rc.1"));
        assert_eq!(rolled_back(&notice, "0.1.1-rc.1"), None);
        fs::remove_file(&notice).unwrap();
        assert_eq!(rolled_back(&notice, "0.1.9"), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn confirming_without_a_waiting_install_does_nothing() {
        let dir = std::env::temp_dir().join(format!("vb-confirm-{}", std::process::id()));
        let stage = dir.join(STAGE);
        fs::create_dir_all(&stage).unwrap();
        // A download this process is still staging has no `previous`.
        assert!(!confirm_in(&stage).unwrap());
        assert!(!stage.join("healthy").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stage_whose_helper_died_is_cleared() {
        let dir = std::env::temp_dir().join(format!("vb-orphan-{}", std::process::id()));
        let stage = dir.join(STAGE);
        fs::create_dir_all(stage.join("previous")).unwrap();
        // A pid no process has.
        fs::write(stage.join("helper"), "99999999\n").unwrap();
        assert!(!confirm_in(&stage).unwrap());
        assert!(!stage.exists(), "the next update can stage again");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_legacy_bundle_with_no_update_in_flight_takes_the_new_name() {
        let old = Path::new("/Applications/Voice Browser.app");
        let hail = Path::new("/Applications/Hail.app");
        assert_eq!(adopted_name(old, false, false).as_deref(), Some(hail));
        // The helper may still put the previous version back at this path.
        assert_eq!(adopted_name(old, true, false), None);
        // Never over another copy.
        assert_eq!(adopted_name(old, false, true), None);
        // Already renamed, or a name the user chose.
        assert_eq!(adopted_name(hail, false, false), None);
        assert_eq!(adopted_name(Path::new("/Applications/Voice Browser 2.app"), false, false), None);
    }

    fn legacy_install(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("vb-adopt-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bundle = dir.join(LEGACY_APP);
        fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        (dir, bundle)
    }

    #[test]
    fn a_legacy_bundle_is_renamed_once_the_helper_is_done() {
        let (dir, bundle) = legacy_install("done");
        assert_eq!(adopt_in(&bundle), Some(dir.join(APP)));
        assert!(!bundle.exists() && dir.join(APP).join("Contents/MacOS").exists());
        assert!(!dir.join(STAGE).exists(), "the lock is released, so updates can stage");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_existing_hail_app_is_never_replaced() {
        let (dir, bundle) = legacy_install("taken");
        fs::create_dir_all(dir.join(APP).join("Contents")).unwrap();
        fs::write(dir.join(APP).join("Contents/mine"), "").unwrap();
        assert_eq!(adopt_in(&bundle), None);
        assert!(bundle.exists() && dir.join(APP).join("Contents/mine").exists());
        assert!(!dir.join(STAGE).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_rollback_window_keeps_the_bundle_where_the_helper_put_it() {
        // Mid-install the stage holds the previous version; the helper's rollback moves `target`.
        let (dir, bundle) = legacy_install("rollback");
        fs::create_dir_all(dir.join(STAGE).join("previous")).unwrap();
        assert_eq!(adopt_in(&bundle), None);
        assert!(bundle.exists() && !dir.join(APP).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_folder_the_user_cant_write_keeps_the_old_name() {
        let (dir, bundle) = legacy_install("readonly");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let result = adopt_in(&bundle);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result, None);
        assert!(bundle.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
