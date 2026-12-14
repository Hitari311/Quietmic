//! Auto-updater.
//!
//! Every CI build of `main` is published as the GitHub release `latest` (quietmic.exe plus
//! quietmic.exe.sha256). In the background QuietMic checks that release shortly after start
//! and then every few hours. When it was built from a different commit than this copy, it
//! downloads the new exe next to the running one, checks its size and SHA-256, and swaps the
//! files (Windows lets a running exe be renamed). The new version then runs on the next start;
//! "Restart now" (or the automatic restart after 10 quiet minutes) starts it right away — the
//! new copy tells this one to quit through the single-instance port, so it takes ~2 seconds.
//!
//! Downloads use Windows' own curl.exe (built in since Windows 10 1803), so the updater adds no
//! TLS code to the app. Files fetched this way get no "downloaded from the internet" mark, so
//! SmartScreen doesn't complain about updates either.
//!
//! The repository may be private: then GitHub only answers with a token. The user can paste a
//! read-only fine-grained token (Contents: read, this repo only) in Advanced → Updates.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::engine::Shared;
use crate::platform::log;

pub const REPO: &str = "Hitari311/Quietmic";
const EXE_ASSET: &str = "quietmic.exe";
const SHA_ASSET: &str = "quietmic.exe.sha256";
const FIRST_CHECK: Duration = Duration::from_secs(20);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const RETRY_AFTER: Duration = Duration::from_secs(30 * 60);
/// Automatic restart into a downloaded update only after this long without any voice going out.
const QUIET_FOR: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Not a CI build (no commit id), so there is nothing to compare with.
    DevBuild,
    Off,
    Waiting,
    Checking,
    UpToDate,
    Downloading(String),
    /// The new exe is in place; it runs after a restart.
    Ready(String),
    /// GitHub answered 404/401: the repo is private and no (valid) token is set.
    NeedsToken,
    Failed(String),
}

impl Status {
    pub fn text(&self) -> String {
        match self {
            Status::DevBuild => "Updates: this is a local build — auto-update is off.".into(),
            Status::Off => "Automatic updates are off.".into(),
            Status::Waiting => "Will check for updates shortly.".into(),
            Status::Checking => "Checking for updates…".into(),
            Status::UpToDate => "QuietMic is up to date.".into(),
            Status::Downloading(v) => format!("Downloading update ({v})…"),
            Status::Ready(v) => format!("Update {v} downloaded — restart QuietMic to use it."),
            Status::NeedsToken => "Can't see the releases: the GitHub repository is private. Paste a read-only GitHub token below (or make the repository public).".into(),
            Status::Failed(e) => format!("Update check failed: {e}"),
        }
    }
}

struct Inner {
    status: Status,
    token: String,
    enabled: bool,
    last_check: Option<Instant>,
    /// "What's new": commit messages between this build and the downloaded one, newest first.
    notes: Vec<String>,
}

pub struct Updater {
    inner: Arc<Mutex<Inner>>,
    wake: Sender<()>,
}

/// An update is installed and waiting for a restart (read by the tray menu).
static READY: AtomicBool = AtomicBool::new(false);
/// "Restart now" was clicked (window or tray).
static RESTART: AtomicBool = AtomicBool::new(false);

pub fn update_ready() -> bool {
    READY.load(Ordering::Relaxed)
}

pub fn request_restart() {
    RESTART.store(true, Ordering::Relaxed);
}

/// Full commit id this exe was built from (CI builds only).
pub fn my_commit() -> Option<&'static str> {
    option_env!("GITHUB_SHA").filter(|s| s.len() >= 7)
}

impl Updater {
    pub fn spawn(enabled: bool, token: String, shared: Arc<Shared>) -> Self {
        let status = if my_commit().is_none() {
            Status::DevBuild
        } else if enabled {
            Status::Waiting
        } else {
            Status::Off
        };
        let inner = Arc::new(Mutex::new(Inner { status, token, enabled, last_check: None, notes: Vec::new() }));
        let (wake, rx) = channel::<()>();
        let i2 = inner.clone();
        std::thread::Builder::new()
            .name("quietmic-updater".into())
            .spawn(move || {
                std::thread::spawn(cleanup_leftovers);
                let Some(mine) = my_commit() else { return };
                let started = Instant::now();
                let mut forced = false;
                let mut quiet_since = Instant::now();
                let mut auto_tried = false;
                loop {
                    // Wake every second: watch for quiet time and the restart button.
                    match rx.recv_timeout(Duration::from_secs(1)) {
                        Ok(()) => forced = true,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                    if shared.out_peak() > 0.01 {
                        quiet_since = Instant::now();
                    }
                    let (enabled, token, ready, due) = {
                        let g = i2.lock().unwrap_or_else(|e| e.into_inner());
                        let due = match g.last_check {
                            None => started.elapsed() >= FIRST_CHECK,
                            // After a failure (e.g. no network yet right after boot) try again
                            // in half an hour instead of waiting 6 hours.
                            Some(t) => t.elapsed() >= if matches!(g.status, Status::Failed(_)) { RETRY_AFTER } else { CHECK_EVERY },
                        };
                        (g.enabled, g.token.clone(), matches!(g.status, Status::Ready(_)), due)
                    };
                    if RESTART.swap(false, Ordering::Relaxed) && ready {
                        restart_into_update(crate_window_visible());
                    }
                    if ready {
                        // Auto-install: after 10 minutes with no voice going out (and not
                        // muted — a restart would unmute), restart into the new version.
                        if enabled && !auto_tried && quiet_since.elapsed() >= QUIET_FOR && !shared.muted.load(Ordering::Relaxed) {
                            auto_tried = true;
                            log("auto-update: quiet for 10 minutes, restarting into the new version");
                            restart_into_update(crate_window_visible());
                        }
                        // Already installed; checking again would try to replace it twice.
                        forced = false;
                        continue;
                    }
                    if !(forced || enabled && due) {
                        continue;
                    }
                    forced = false;
                    set(&i2, Status::Checking);
                    let result = match std::env::current_exe() {
                        Ok(exe) => check_and_install(mine, token.trim(), &exe, |s| set(&i2, s)),
                        Err(e) => Err(CheckError::Other(format!("can't find own exe: {e}"))),
                    };
                    let mut g = i2.lock().unwrap_or_else(|e| e.into_inner());
                    g.last_check = Some(Instant::now());
                    g.status = match result {
                        Ok(Some((v, notes))) => {
                            log(&format!("update {v} installed; runs after a restart"));
                            g.notes = notes;
                            READY.store(true, Ordering::Relaxed);
                            Status::Ready(v)
                        }
                        Ok(None) => Status::UpToDate,
                        Err(CheckError::NotVisible) => Status::NeedsToken,
                        Err(CheckError::Other(e)) => {
                            log(&format!("update check failed: {e}"));
                            Status::Failed(e)
                        }
                    };
                }
            })
            .ok();
        Self { inner, wake }
    }

    pub fn status(&self) -> Status {
        self.inner.lock().map(|g| g.status.clone()).unwrap_or(Status::Waiting)
    }

    pub fn notes(&self) -> Vec<String> {
        self.inner.lock().map(|g| g.notes.clone()).unwrap_or_default()
    }

    pub fn check_now(&self) {
        let _ = self.wake.send(());
    }

    pub fn restart_now(&self) {
        request_restart();
    }

    pub fn configure(&self, enabled: bool, token: &str) {
        if let Ok(mut g) = self.inner.lock() {
            let token_changed = g.token != token;
            g.enabled = enabled;
            g.token = token.to_string();
            if !matches!(g.status, Status::Ready(_) | Status::DevBuild | Status::Checking | Status::Downloading(_)) {
                if !enabled {
                    g.status = Status::Off;
                } else if g.status == Status::Off {
                    g.status = Status::Waiting;
                }
            }
            // A new token: check right away if the last check failed for lack of a good one.
            if token_changed && enabled && !token.is_empty() && matches!(g.status, Status::NeedsToken | Status::Failed(_)) {
                drop(g);
                self.check_now();
            }
        }
    }
}

fn set(inner: &Mutex<Inner>, s: Status) {
    if let Ok(mut g) = inner.lock() {
        g.status = s;
    }
}

#[cfg(windows)]
fn crate_window_visible() -> bool {
    crate::tray::window_visible()
}
#[cfg(not(windows))]
fn crate_window_visible() -> bool {
    true
}

/// Start the (already swapped-in) new exe. It takes over through the single-instance port and
/// this process quits when it asks.
fn restart_into_update(window_visible: bool) {
    let Ok(exe) = std::env::current_exe() else { return };
    // current_exe() may report the renamed old file; the new one has the original name.
    let target = original_exe_path(&exe);
    let mut cmd = std::process::Command::new(&target);
    // Come back the way the user left it (visible, or hidden in the tray).
    cmd.arg(if window_visible { "--show" } else { "--minimized" });
    match cmd.spawn() {
        Ok(_) => {
            // Give the new copy time to take over; if it can't for some reason, keep running.
            std::thread::sleep(Duration::from_secs(15));
            log("update restart: new copy didn't take over; still running the old version");
        }
        Err(e) => log(&format!("update restart failed: {e}")),
    }
}

fn original_exe_path(exe: &Path) -> PathBuf {
    match exe.file_name().and_then(|n| n.to_str()) {
        Some(n) if n.eq_ignore_ascii_case(OLD_NAME) => exe.with_file_name(
            std::fs::read_to_string(exe.with_file_name(NAME_FILE)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| EXE_ASSET.into()),
        ),
        _ => exe.to_path_buf(),
    }
}

const OLD_NAME: &str = "quietmic.old.exe";
/// A just-installed version that crashed on start (kept for inspection, deleted later).
const BAD_NAME: &str = "quietmic.bad.exe";
/// In the settings folder: commit id of a release that crashed here and must not be installed again.
const SKIP_FILE: &str = "update-skip.txt";
const TMP_NAME: &str = "quietmic.update.tmp";
/// Remembers the exe's own file name (it may be e.g. "quietmic (1).exe") for the restart.
const NAME_FILE: &str = "quietmic.update.name";

/// Remove the previous version left behind by an update (it may still be running for a few
/// seconds after the handover, so retry a little).
fn cleanup_leftovers() {
    let Ok(exe) = std::env::current_exe() else { return };
    if exe.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(OLD_NAME)) {
        return; // we ARE the old copy
    }
    // Keep the previous version for a couple of minutes: if the new one doesn't start properly,
    // renaming quietmic.old.exe back is a manual way out.
    if exe.with_file_name(OLD_NAME).exists() {
        std::thread::sleep(Duration::from_secs(120));
    }
    for _ in 0..30 {
        let old = exe.with_file_name(OLD_NAME);
        let tmp = exe.with_file_name(TMP_NAME);
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(exe.with_file_name(NAME_FILE));
        let _ = std::fs::remove_file(exe.with_file_name(BAD_NAME));
        if !old.exists() || std::fs::remove_file(&old).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[derive(Debug)]
enum CheckError {
    NotVisible,
    Other(String),
}

impl From<String> for CheckError {
    fn from(e: String) -> Self {
        CheckError::Other(e)
    }
}

#[derive(Debug, PartialEq)]
pub struct Release {
    pub commit: String,
    pub exe_id: u64,
    pub exe_size: u64,
    pub sha_id: Option<u64>,
}

/// Reads GitHub's "get release" JSON.
pub fn parse_release(json: &str) -> Result<Release, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("bad reply from GitHub: {e}"))?;
    let commit = v["target_commitish"].as_str().unwrap_or("").to_string();
    let assets = v["assets"].as_array().ok_or("release has no files")?;
    let find = |name: &str| assets.iter().find(|a| a["name"].as_str() == Some(name));
    let exe = find(EXE_ASSET).ok_or("release has no quietmic.exe")?;
    Ok(Release {
        commit,
        exe_id: exe["id"].as_u64().ok_or("bad asset id")?,
        exe_size: exe["size"].as_u64().unwrap_or(0),
        sha_id: find(SHA_ASSET).and_then(|a| a["id"].as_u64()),
    })
}

/// Is the release a different build than this exe? (Releases always come from main's newest
/// commit, so "different" means "newer".) A branch name instead of a commit id → can't tell.
pub fn is_update(mine: &str, release_commit: &str) -> bool {
    let r = release_commit.trim().to_ascii_lowercase();
    r.len() >= 7 && r.chars().all(|c| c.is_ascii_hexdigit()) && !r.starts_with(&mine.to_ascii_lowercase()) && !mine.to_ascii_lowercase().starts_with(&r)
}

/// Returns Ok(Some((short id, what's new))) when an update was downloaded and swapped in.
fn check_and_install(mine: &str, token: &str, exe: &Path, progress: impl Fn(Status)) -> Result<Option<(String, Vec<String>)>, CheckError> {
    let api = format!("https://api.github.com/repos/{REPO}/releases/tags/latest");
    let (code, body) = http_get(&api, token, "application/vnd.github+json")?;
    match code {
        200 => {}
        401 | 404 if token.is_empty() => return Err(CheckError::NotVisible),
        401 | 404 => return Err(CheckError::Other("GitHub didn't accept the token (wrong, expired, or it has no access to Quietmic)".into())),
        403 | 429 => return Err(CheckError::Other("GitHub rate limit — will try again later".into())),
        c => return Err(CheckError::Other(format!("GitHub answered HTTP {c}"))),
    }
    let rel = parse_release(&String::from_utf8_lossy(&body))?;
    if !is_update(mine, &rel.commit) {
        return Ok(None);
    }
    if skipped_commit().is_some_and(|c| c.eq_ignore_ascii_case(rel.commit.trim())) {
        log("update: the latest release crashed here before and was rolled back; waiting for a newer one");
        return Ok(None);
    }
    let short: String = rel.commit.chars().take(7).collect();
    progress(Status::Downloading(short.clone()));

    let tmp = exe.with_file_name(TMP_NAME);
    let want_sha = match rel.sha_id {
        Some(id) => {
            let (_, b) = download_asset(id, token, None)?;
            Some(parse_sha_file(&String::from_utf8_lossy(&b)).ok_or_else(|| "bad checksum file".to_string())?)
        }
        None => None,
    };
    download_asset(rel.exe_id, token, Some(&tmp))?;
    let data = std::fs::read(&tmp).map_err(|e| format!("can't read download: {e}"))?;
    let verify = (|| {
        if rel.exe_size != 0 && data.len() as u64 != rel.exe_size {
            return Err(format!("download incomplete ({} of {} bytes)", data.len(), rel.exe_size));
        }
        if data.len() < 1_000_000 || &data[..2] != b"MZ" {
            return Err("download isn't a Windows program".into());
        }
        if let Some(want) = &want_sha {
            let got = sha256_hex(&data);
            if &got != want {
                return Err("download is corrupted (checksum mismatch)".into());
            }
        }
        Ok(())
    })();
    if let Err(e) = verify {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    swap_in(exe, &tmp)?;
    let notes = whats_new(mine, &rel.commit, token).unwrap_or_default();
    Ok(Some((short, notes)))
}

fn skipped_commit() -> Option<String> {
    let dir = crate::platform::app_dir()?;
    std::fs::read_to_string(dir.join(SKIP_FILE)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Called when this copy crashes (panic, or the window can't open). If it is a freshly
/// installed update (the previous exe is still next to it), put the previous version back,
/// never install this release again, and start the previous version. Returns true if it did.
pub fn rollback_if_fresh_update(reason: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    rollback_at(&exe, my_commit(), crate::platform::app_dir().as_deref(), reason, true)
}

fn rollback_at(exe: &Path, commit: Option<&str>, settings_dir: Option<&Path>, reason: &str, relaunch: bool) -> bool {
    let old = exe.with_file_name(OLD_NAME);
    let fresh = exe.with_file_name(NAME_FILE).exists() && old.exists();
    let is_old = exe.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(OLD_NAME));
    if !fresh || is_old {
        return false;
    }
    log(&format!("update rollback: new version failed ({reason}); restoring the previous version"));
    if let (Some(c), Some(dir)) = (commit, settings_dir) {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join(SKIP_FILE), c);
    }
    let bad = exe.with_file_name(BAD_NAME);
    let _ = std::fs::remove_file(&bad);
    if std::fs::rename(exe, &bad).is_err() {
        return false;
    }
    if std::fs::rename(&old, exe).is_err() {
        let _ = std::fs::rename(&bad, exe);
        return false;
    }
    let _ = std::fs::remove_file(exe.with_file_name(NAME_FILE));
    if relaunch {
        relaunch_later(exe);
    }
    true
}

/// Start `exe` a few seconds from now (after this crashing process is gone and has released
/// the single-instance port), through cmd so it works whatever version `exe` is.
fn relaunch_later(exe: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let cmd = PathBuf::from(root).join("System32").join("cmd.exe");
        let _ = std::process::Command::new(cmd)
            .raw_arg(format!("/C ping -n 5 127.0.0.1 >NUL & start \"\" \"{}\" --minimized", exe.display()))
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(not(windows))]
    let _ = exe;
}

/// Replace the running exe: running → quietmic.old.exe, download → original name.
fn swap_in(exe: &Path, tmp: &Path) -> Result<(), String> {
    let old = exe.with_file_name(OLD_NAME);
    let _ = std::fs::remove_file(&old);
    if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
        let _ = std::fs::write(exe.with_file_name(NAME_FILE), name);
    }
    rename_retry(exe, &old).map_err(|e| {
        let _ = std::fs::remove_file(tmp);
        format!("can't replace quietmic.exe in its folder ({e}). Move quietmic.exe to a folder you own, like Documents.")
    })?;
    if let Err(e) = rename_retry(tmp, exe) {
        let _ = std::fs::rename(&old, exe); // put the working version back
        let _ = std::fs::remove_file(tmp);
        return Err(format!("couldn't install the update: {e}"));
    }
    Ok(())
}

/// Antivirus scanners briefly lock a freshly written exe; try for a few seconds.
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for i in 0..8 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(e),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(250 * (i + 1)));
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// What changed between two builds (None if GitHub couldn't say, e.g. a dev build's commit).
fn whats_new(mine: &str, release: &str, token: &str) -> Option<Vec<String>> {
    let url = format!("https://api.github.com/repos/{REPO}/compare/{mine}...{release}");
    let (code, body) = http_get(&url, token, "application/vnd.github+json").ok()?;
    (code == 200).then(|| parse_compare(&String::from_utf8_lossy(&body)))
}

/// Commit subjects from GitHub's compare API, newest first, at most 20 (+ "…and N more").
pub fn parse_compare(json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    let mut out: Vec<String> = v["commits"]
        .as_array()
        .map(|a| {
            a.iter()
                .rev()
                .filter_map(|c| c["commit"]["message"].as_str())
                .map(|m| m.lines().next().unwrap_or("").trim().to_string())
                // Leave out merges and test/CI-only changes; users care about the app.
                .filter(|m| !m.is_empty() && !["Merge ", "Eval", "CI", "Test", "Changelog", "README", "Docs"].iter().any(|p| m.starts_with(p)))
                .collect()
        })
        .unwrap_or_default();
    let total = out.len();
    if total > 20 {
        out.truncate(20);
        out.push(format!("…and {} more", total - 20));
    }
    out
}

pub fn parse_sha_file(text: &str) -> Option<String> {
    let h = text.split_whitespace().next()?.trim_start_matches('\u{feff}').to_ascii_lowercase();
    (h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())).then_some(h)
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// GitHub serves release files through a redirect to a storage host. The token must only go to
/// api.github.com, so the redirect is followed by hand without it.
fn download_asset(id: u64, token: &str, to: Option<&Path>) -> Result<(u16, Vec<u8>), String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/assets/{id}");
    let (code, body, location) = curl(&url, token, "application/octet-stream", to, false)?;
    let (code, body) = match (code, location) {
        (301 | 302 | 303 | 307 | 308, Some(loc)) => {
            let (c, b, _) = curl(&loc, "", "application/octet-stream", to, true)?;
            (c, b)
        }
        (c, _) => (c, body),
    };
    if code != 200 {
        return Err(format!("download failed (HTTP {code})"));
    }
    Ok((code, body))
}

fn http_get(url: &str, token: &str, accept: &str) -> Result<(u16, Vec<u8>), String> {
    let (c, b, _) = curl(url, token, accept, None, false)?;
    Ok((c, b))
}

/// Runs curl.exe. Returns (HTTP status, body unless written to `to`, redirect target).
fn curl(url: &str, token: &str, accept: &str, to: Option<&Path>, follow: bool) -> Result<(u16, Vec<u8>, Option<String>), String> {
    let program = curl_path();
    let body_file = match to {
        Some(p) => p.to_path_buf(),
        None => std::env::temp_dir().join(format!("quietmic-http-{}.tmp", std::process::id())),
    };
    let mut cmd = std::process::Command::new(&program);
    cmd.args(["-sS", "--max-time", "300", "--connect-timeout", "20", "--retry", "2"])
        .args(["-H", &format!("Accept: {accept}"), "-H", "User-Agent: QuietMic-updater", "-H", "X-GitHub-Api-Version: 2022-11-28"])
        .arg("-o")
        .arg(&body_file)
        .args(["-w", "%{http_code} %{redirect_url}"]);
    if follow {
        cmd.arg("-L");
    }
    if !token.is_empty() {
        cmd.args(["-H", &format!("Authorization: Bearer {token}")]);
    }
    cmd.arg(url);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashing up
    }
    let out = cmd.output().map_err(|e| format!("couldn't run curl ({e}) — needs Windows 10 1803 or newer"))?;
    let meta = String::from_utf8_lossy(&out.stdout).to_string();
    let mut parts = meta.trim().splitn(2, ' ');
    let code: u16 = parts.next().and_then(|c| c.parse().ok()).unwrap_or(0);
    let location = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    if code == 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        let _ = std::fs::remove_file(&body_file);
        return Err(format!("no connection ({})", err.trim().trim_start_matches("curl: ")));
    }
    let body = if to.is_none() {
        let b = std::fs::read(&body_file).unwrap_or_default();
        let _ = std::fs::remove_file(&body_file);
        b
    } else {
        Vec::new()
    };
    Ok((code, body, location))
}

fn curl_path() -> PathBuf {
    #[cfg(windows)]
    {
        // The built-in one by full path (not whatever "curl" is first on PATH).
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let p = PathBuf::from(root).join("System32").join("curl.exe");
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("curl")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"tag_name":"latest","target_commitish":"a337abaf00d1c0ffee0123456789abcdef012345",
        "assets":[{"id":11,"name":"quietmic.exe","size":26720256},{"id":12,"name":"quietmic.exe.sha256","size":80}]}"#;

    #[test]
    fn parses_release() {
        let r = parse_release(SAMPLE).unwrap();
        assert_eq!(r, Release { commit: "a337abaf00d1c0ffee0123456789abcdef012345".into(), exe_id: 11, exe_size: 26720256, sha_id: Some(12) });
        assert!(parse_release(r#"{"assets":[]}"#).is_err());
        assert!(parse_release("not json").is_err());
    }

    #[test]
    fn compare_notes() {
        let j = r#"{"commits":[{"commit":{"message":"First change\n\nbody"}},{"commit":{"message":"Merge branch x"}},{"commit":{"message":"Eval: more voices"}},{"commit":{"message":"Second change"}}]}"#;
        assert_eq!(parse_compare(j), vec!["Second change".to_string(), "First change".to_string()]);
        let many = format!(r#"{{"commits":[{}]}}"#, (0..25).map(|i| format!(r#"{{"commit":{{"message":"c{i}"}}}}"#)).collect::<Vec<_>>().join(","));
        let n = parse_compare(&many);
        assert_eq!(n.len(), 21);
        assert_eq!(n[0], "c24");
        assert_eq!(n[20], "…and 5 more");
        assert!(parse_compare("x").is_empty());
    }

    #[test]
    fn update_decision() {
        let rel = "a337abaf00d1c0ffee0123456789abcdef012345";
        assert!(!is_update(rel, rel));
        assert!(!is_update("A337ABAF00D1C0FFEE0123456789ABCDEF012345", rel));
        assert!(is_update("7412d35000000000000000000000000000000000", rel));
        assert!(!is_update(rel, "main"), "branch name: can't tell, don't update");
        assert!(!is_update(rel, ""));
    }

    #[test]
    fn checksum_file_and_hash() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let line = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD *quietmic.exe\n";
        assert_eq!(parse_sha_file(line).as_deref(), Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert_eq!(parse_sha_file("nope"), None);
    }

    #[test]
    fn swap_keeps_a_working_exe() {
        let dir = std::env::temp_dir().join(format!("qm-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("quietmic (1).exe");
        let tmp = dir.join(TMP_NAME);
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&tmp, b"new").unwrap();
        swap_in(&exe, &tmp).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join(OLD_NAME)).unwrap(), b"old");
        assert!(!tmp.exists());
        // Running as the renamed old copy: restart must target the original name.
        assert_eq!(original_exe_path(&dir.join(OLD_NAME)), exe);
        assert_eq!(original_exe_path(&exe), exe);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real end-to-end run against the published release (CI: GITHUB_TOKEN can read the private
    /// repo): API call, redirect without the token, checksum, swap. Uses a stand-in exe.
    #[test]
    #[ignore]
    fn eval_updater_live() {
        let token = std::env::var("QUIETMIC_EVAL_GH_TOKEN").unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("qm-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("quietmic.exe");
        std::fs::write(&exe, b"old build").unwrap();
        let fake_old = "0000000000000000000000000000000000000000";
        let r = check_and_install(fake_old, &token, &exe, |s| println!("updater: {}", s.text()));
        match r {
            Ok(Some((v, notes))) => {
                let data = std::fs::read(&exe).unwrap();
                println!("updater: installed {v}, {} bytes; what's new: {} lines", data.len(), notes.len());
                assert_eq!(&data[..2], b"MZ");
                assert_eq!(std::fs::read(dir.join(OLD_NAME)).unwrap(), b"old build");
                // Same commit as the release → nothing to do.
                let rel = http_get(&format!("https://api.github.com/repos/{REPO}/releases/tags/latest"), &token, "application/vnd.github+json").unwrap();
                let commit = parse_release(&String::from_utf8_lossy(&rel.1)).unwrap().commit;
                assert_eq!(check_and_install(&commit, &token, &exe, |_| {}).unwrap(), None);
                // "What's new" from a real older build: 5 commits back.
                let older = http_get(&format!("https://api.github.com/repos/{REPO}/commits?sha={commit}&per_page=6"), &token, "application/vnd.github+json").unwrap();
                let list: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&older.1)).unwrap();
                if let Some(old) = list[5]["sha"].as_str() {
                    let notes = whats_new(old, &commit, &token).expect("compare API failed");
                    println!("updater: what's new since {}: {notes:?}", &old[..7]);
                    assert!(notes.len() <= 5);
                }
            }
            Ok(None) => panic!("release commit isn't a commit id?"),
            Err(CheckError::NotVisible) => println!("updater: release not visible (private repo without token) — skipped"),
            Err(CheckError::Other(e)) => panic!("updater failed: {e}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows must let us rename an exe while it is running (that's how the update is swapped
    /// in under the running app). Checked with a copy of ping.exe that keeps running.
    #[cfg(windows)]
    #[test]
    fn swap_while_exe_is_running() {
        let dir = std::env::temp_dir().join(format!("qm-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("quietmic.exe");
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        std::fs::copy(PathBuf::from(root).join("System32").join("PING.EXE"), &exe).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args(["-n", "4", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let tmp = dir.join(TMP_NAME);
        std::fs::write(&tmp, b"new").unwrap();
        swap_in(&exe, &tmp).expect("running exe could not be swapped");
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(child.try_wait().unwrap().is_none(), "the old copy keeps running");
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restores_previous_version() {
        let dir = std::env::temp_dir().join(format!("qm-rb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("quietmic.exe");
        let settings = dir.join("settings");
        // Not right after an update: nothing happens.
        std::fs::write(&exe, b"new").unwrap();
        assert!(!rollback_at(&exe, Some("abc1234"), Some(&settings), "test", false));
        // Right after an update (old exe + name marker present): roll back.
        std::fs::write(dir.join(OLD_NAME), b"old").unwrap();
        std::fs::write(dir.join(NAME_FILE), "quietmic.exe").unwrap();
        assert!(rollback_at(&exe, Some("abc1234"), Some(&settings), "test", false));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join(BAD_NAME)).unwrap(), b"new");
        assert!(!dir.join(OLD_NAME).exists() && !dir.join(NAME_FILE).exists());
        assert_eq!(std::fs::read_to_string(settings.join(SKIP_FILE)).unwrap(), "abc1234");
        // A second crash of the restored version doesn't bounce back.
        assert!(!rollback_at(&exe, Some("old0000"), Some(&settings), "test", false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The rollback relaunch goes through cmd's quoting: check it with a path that has spaces
    /// and parentheses, like "quietmic (1).exe" in a folder with spaces.
    #[cfg(windows)]
    #[test]
    fn relaunch_later_starts_the_program() {
        let dir = std::env::temp_dir().join(format!("qm relaunch {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("quietmic (1).cmd");
        std::fs::write(&script, "@echo %1> \"%~dp0started.txt\"\r\n").unwrap();
        relaunch_later(&script);
        let marker = dir.join("started.txt");
        let t = Instant::now();
        while !marker.exists() && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(300));
        let got = std::fs::read_to_string(&marker).unwrap_or_default();
        assert!(got.contains("--minimized"), "relaunch didn't run (got {got:?})");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configure_rechecks_after_new_token() {
        let (wake, rx) = channel::<()>();
        let u = Updater { inner: Arc::new(Mutex::new(Inner { status: Status::NeedsToken, token: String::new(), enabled: true, last_check: None, notes: Vec::new() })), wake };
        u.configure(true, "github_pat_x");
        assert!(rx.try_recv().is_ok(), "pasting a token re-checks at once");
        u.configure(true, "github_pat_x");
        assert!(rx.try_recv().is_err(), "same token: no new check");
        set(&u.inner, Status::Failed("GitHub didn't accept the token".into()));
        u.configure(true, "github_pat_fixed");
        assert!(rx.try_recv().is_ok(), "a corrected token re-checks too");
        u.configure(false, "github_pat_fixed");
        assert_eq!(u.status(), Status::Off);
        u.configure(true, "github_pat_fixed");
        assert_eq!(u.status(), Status::Waiting);
        set(&u.inner, Status::Ready("abc1234".into()));
        u.configure(false, "");
        assert_eq!(u.status(), Status::Ready("abc1234".into()), "an installed update stays ready");
    }
}
