//! Updates to the latest published GitHub release by replacing this exe in
//! place and restarting. config.json and the registry settings live outside
//! the exe, so they carry over; the new version reads them as before.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

use crate::diagnostics;
use crate::registry::{KEY_QUERY_VALUE, KEY_SET_VALUE, Key, REG_DWORD};
use crate::winhttp;

const RELEASES_HOST: &str = "api.github.com";
const LATEST_RELEASE: &str = "/repos/hexnniliuum/QuotaTray/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/";
const ASSET_NAME: &str = "quota-tray.exe";
/// How long a check result stays on the Settings menu line.
const RESULT_DISPLAY: Duration = Duration::from_secs(15);
/// The shortest time a manual check shows "Checking for updates...".
const CHECKING_DISPLAY: Duration = Duration::from_secs(1);
const SETTINGS_KEY: &str = "Software\\QuotaTray";
const AUTO_UPDATE_VALUE: &str = "AutoUpdate";
/// Marks the restart after an update, which skips the launch check.
pub const UPDATED_ARG: &str = "--updated";

#[derive(Clone, Debug, PartialEq)]
struct Release {
    version: String,
    download_path: String,
    size: usize,
}

enum Status {
    Idle,
    Checking,
    Available(Release, Instant),
    UpToDate(Instant),
    Failed(&'static str, Instant),
    Installing(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
/// The exe path to start once the UI loop has ended, set after an install.
static RESTART: OnceLock<PathBuf> = OnceLock::new();
/// Held while the exe files are swapped; true once the app is closing, which
/// stops a swap that has not started yet.
static SWAP: Mutex<bool> = Mutex::new(false);

pub fn auto_update_enabled() -> bool {
    let mut data = [0u8; 4];
    Key::open(SETTINGS_KEY, KEY_QUERY_VALUE)
        .and_then(|key| key.query(AUTO_UPDATE_VALUE, &mut data))
        .is_some_and(|found| found == (REG_DWORD, 4) && data[0] != 0)
}

pub fn set_auto_update(enabled: bool) -> Result<(), String> {
    let saved = Key::create(SETTINGS_KEY, KEY_SET_VALUE).is_some_and(|key| {
        key.set(
            AUTO_UPDATE_VALUE,
            REG_DWORD,
            &u32::from(enabled).to_le_bytes(),
        )
    });
    saved
        .then_some(())
        .ok_or_else(|| "Automatic update setting could not be saved.".to_string())
}

/// The Settings menu line for updates and whether it can be clicked.
pub fn menu_label() -> (String, bool) {
    match &*current_status() {
        Status::Idle => ("Check for updates...".into(), true),
        Status::Checking => ("Checking for updates...".into(), false),
        Status::Available(release, _) => (
            format!("Click again to update to {}", release.version),
            true,
        ),
        Status::UpToDate(_) => ("No updates found".into(), false),
        Status::Failed(message, _) => ((*message).into(), false),
        Status::Installing(version) => (format!("Updating to {version}..."), false),
    }
}

/// Checks for an update, or installs the one the last check found and
/// closes `tray` to restart.
pub fn menu_clicked(tray: HWND) {
    let tray = tray.0 as isize;
    // No expiry here: the click answers the line the open menu still shows.
    let mut status = STATUS.lock().unwrap();
    match &*status {
        Status::Idle => {
            *status = Status::Checking;
            drop(status);
            thread::spawn(|| {
                let started = Instant::now();
                let release = latest_release();
                thread::sleep(CHECKING_DISPLAY.saturating_sub(started.elapsed()));
                set_check_result(release, false);
            });
        }
        Status::Available(release, _) => {
            let release = release.clone();
            *status = Status::Installing(release.version.clone());
            drop(status);
            thread::spawn(move || install_and_restart(tray, &release));
        }
        _ => {}
    }
}

/// Removes the exe a previous update replaced and, when automatic updates
/// are on, installs a newer release without asking.
pub fn start_launch_check(tray: HWND) {
    let tray = tray.0 as isize;
    thread::spawn(move || {
        remove_replaced_exe();
        if std::env::args().any(|arg| arg == UPDATED_ARG) || !auto_update_enabled() {
            return;
        }
        {
            let mut status = STATUS.lock().unwrap();
            if !matches!(*status, Status::Idle) {
                return;
            }
            *status = Status::Checking;
        }
        if let Some(release) = set_check_result(latest_release(), true) {
            install_and_restart(tray, &release);
        }
    });
}

/// Waits out a swap in progress and blocks later ones, so exiting never
/// leaves the exe missing. Call after the UI loop ends, while the
/// single-instance mutex is still held.
pub fn stop_swaps() {
    *SWAP.lock().unwrap() = true;
}

/// Starts the installed update. Call after `stop_swaps` and once the
/// single-instance mutex is released.
/// If Windows refuses the new exe, the replaced one goes back and starts.
pub fn restart_if_installed() {
    let Some(exe) = RESTART.get() else {
        return;
    };
    let start = || std::process::Command::new(exe).arg(UPDATED_ARG).spawn();
    let Err(error) = start() else {
        return;
    };
    diagnostics::event("ERROR", &format!("could not start the update: {error}"));
    let restored = fs::rename(sibling(exe, "old"), exe);
    if let Err(error) = restored.and_then(|_| start().map(drop)) {
        diagnostics::event(
            "ERROR",
            &format!("could not restore the previous exe: {error}"),
        );
    }
}

/// Locks the status, clearing a result shown for long enough.
fn current_status() -> MutexGuard<'static, Status> {
    let mut status = STATUS.lock().unwrap();
    if let Status::Available(_, at) | Status::UpToDate(at) | Status::Failed(_, at) = &*status
        && at.elapsed() >= RESULT_DISPLAY
    {
        *status = Status::Idle;
    }
    status
}

/// Sets the menu status from a fresh check and returns a newer release.
/// `install_found` marks a found release as installing, so no click can
/// start a second install.
fn set_check_result(result: Result<Release, String>, install_found: bool) -> Option<Release> {
    let now = Instant::now();
    let (status, newer) = match result {
        Ok(release) if is_newer(&release.version, env!("CARGO_PKG_VERSION")) => {
            diagnostics::event("INFO", &format!("update {} available", release.version));
            let status = if install_found {
                Status::Installing(release.version.clone())
            } else {
                Status::Available(release.clone(), now)
            };
            (status, Some(release))
        }
        Ok(_) => (Status::UpToDate(now), None),
        Err(error) => {
            diagnostics::event("WARN", &format!("update check failed: {error}"));
            (Status::Failed("Update check failed", now), None)
        }
    };
    *STATUS.lock().unwrap() = status;
    newer
}

fn latest_release() -> Result<Release, String> {
    let (status, body) = winhttp::get(
        RELEASES_HOST,
        LATEST_RELEASE,
        &[("Accept", "application/vnd.github+json")],
    )?;
    if status != 200 {
        return Err(format!("GitHub answered HTTP {status}"));
    }
    parse_release(&body)
}

fn parse_release(body: &[u8]) -> Result<Release, String> {
    let invalid = || "Unexpected release data from GitHub.".to_string();
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let version = root["tag_name"]
        .as_str()
        .and_then(|tag| tag.strip_prefix('v'))
        .filter(|version| parse_version(version).is_some())
        .ok_or_else(invalid)?;
    let asset = root["assets"]
        .as_array()
        .and_then(|assets| {
            assets
                .iter()
                .find(|asset| asset["name"].as_str() == Some(ASSET_NAME))
        })
        .ok_or_else(|| format!("Release {version} has no {ASSET_NAME}."))?;
    let download_path = asset["browser_download_url"]
        .as_str()
        .and_then(|url| url.strip_prefix(DOWNLOAD_PREFIX))
        .filter(|path| !path.contains(['?', '#', ' ']))
        .map(|path| format!("/{path}"))
        .ok_or_else(invalid)?;
    let size = asset["size"]
        .as_u64()
        .and_then(|size| usize::try_from(size).ok())
        .filter(|size| *size > 0)
        .ok_or_else(invalid)?;
    Ok(Release {
        version: version.to_string(),
        download_path,
        size,
    })
}

fn parse_version(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    let parsed = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(parsed)
}

fn is_newer(candidate: &str, current: &str) -> bool {
    matches!(
        (parse_version(candidate), parse_version(current)),
        (Some(candidate), Some(current)) if candidate > current
    )
}

/// `tray` is the tray window handle; closing it ends the UI loop.
fn install_and_restart(tray: isize, release: &Release) {
    diagnostics::event("INFO", &format!("installing update {}", release.version));
    match install(release) {
        Ok(()) => unsafe {
            PostMessageW(Some(HWND(tray as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)).ok();
        },
        Err(error) => {
            diagnostics::event("ERROR", &format!("update failed: {error}"));
            *STATUS.lock().unwrap() = Status::Failed("Update failed", Instant::now());
        }
    }
}

/// Swaps the running exe for the release. Windows lets a running exe be
/// renamed but not overwritten, so the current one moves aside first.
fn install(release: &Release) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| format!("exe path unavailable: {error}"))?;
    let (status, body) = winhttp::download("github.com", &release.download_path)?;
    if status != 200 {
        return Err(format!("download answered HTTP {status}"));
    }
    if body.len() != release.size || !body.starts_with(b"MZ") {
        return Err("downloaded file is incomplete".into());
    }
    let new = sibling(&exe, "new");
    let old = sibling(&exe, "old");
    if let Err(error) = fs::write(&new, &body) {
        let _ = fs::remove_file(&new);
        return Err(format!("could not save the update: {error}"));
    }
    let closing = SWAP.lock().unwrap();
    if *closing {
        let _ = fs::remove_file(&new);
        return Err("the app is closing".into());
    }
    let _ = fs::remove_file(&old);
    if let Err(error) = fs::rename(&exe, &old) {
        let _ = fs::remove_file(&new);
        return Err(format!("could not move the running exe: {error}"));
    }
    if let Err(error) = fs::rename(&new, &exe) {
        // Without the old exe back in place, the update file is the only copy left.
        if let Err(restore) = fs::rename(&old, &exe) {
            return Err(format!(
                "could not place the update ({error}) or restore the previous exe ({restore})"
            ));
        }
        let _ = fs::remove_file(&new);
        return Err(format!("could not place the update: {error}"));
    }
    let _ = RESTART.set(exe);
    Ok(())
}

/// `quota-tray.exe` becomes `quota-tray.exe.<suffix>`.
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// The replaced exe stays locked until its process exits, shortly after the
/// new one starts.
fn remove_replaced_exe() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old = sibling(&exe, "old");
    for _ in 0..20 {
        if !old.exists() || fs::remove_file(&old).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_versions_numerically() {
        assert!(is_newer("0.2.10", "0.2.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.2.1", "0.2.1"));
        assert!(!is_newer("0.2.0", "0.2.1"));
        assert!(!is_newer("0.3", "0.2.1"));
        assert!(!is_newer("0.3.0-beta", "0.2.1"));
    }

    #[test]
    fn reads_the_exe_asset_from_the_latest_release() {
        let body = br#"{"tag_name":"v0.3.0","assets":[
            {"name":"quota-tray-0.3.0-windows-x64.zip","size":1,"browser_download_url":"https://github.com/o/r/releases/download/v0.3.0/quota-tray-0.3.0-windows-x64.zip"},
            {"name":"quota-tray.exe","size":632832,"browser_download_url":"https://github.com/o/r/releases/download/v0.3.0/quota-tray.exe"}]}"#;
        assert_eq!(
            parse_release(body),
            Ok(Release {
                version: "0.3.0".into(),
                download_path: "/o/r/releases/download/v0.3.0/quota-tray.exe".into(),
                size: 632_832,
            })
        );
    }

    #[test]
    fn rejects_releases_without_a_github_exe() {
        for body in [
            r#"{"tag_name":"v0.3.0","assets":[]}"#,
            r#"{"tag_name":"latest","assets":[{"name":"quota-tray.exe","size":1,"browser_download_url":"https://github.com/a"}]}"#,
            r#"{"tag_name":"v0.3.0","assets":[{"name":"quota-tray.exe","size":1,"browser_download_url":"https://example.com/a"}]}"#,
            r#"{"tag_name":"v0.3.0","assets":[{"name":"quota-tray.exe","size":0,"browser_download_url":"https://github.com/a"}]}"#,
        ] {
            assert!(parse_release(body.as_bytes()).is_err(), "{body}");
        }
    }

    #[test]
    fn replaced_files_sit_next_to_the_exe() {
        assert_eq!(
            sibling(Path::new(r"C:\Apps\quota-tray.exe"), "old"),
            PathBuf::from(r"C:\Apps\quota-tray.exe.old")
        );
    }
}
