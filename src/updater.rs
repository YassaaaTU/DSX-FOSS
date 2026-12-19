//! Non-intrusive, 100% offline-safe GitHub Releases update checker.
//! Queries the GitHub Releases API in the background and notifies the user in the GUI
//! if a newer version tag (e.g. `v0.2.0` > `v0.1.0`) is published.
//! If the user is offline or GitHub is unreachable, it silently does nothing.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_GITHUB_REPO: &str = "YassaaaTU/DSX-FOSS";

#[derive(Debug, Clone, Default)]
pub struct UpdateInfo {
    pub checked: bool,
    pub latest_tag: Option<String>,
    pub release_url: Option<String>,
    pub update_available: bool,
}

/// Spawns a single background check 3 seconds after launch so startup is instant
/// and offline gaming is never impacted.
pub fn spawn_background_update_check(
    repo_slug: String,
    update_state: Arc<Mutex<UpdateInfo>>,
) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        if let Some(info) = check_github_latest_release(&repo_slug) {
            if let Ok(mut st) = update_state.lock() {
                *st = info;
            }
        } else if let Ok(mut st) = update_state.lock() {
            st.checked = true;
        }
    });
}

/// Checks `https://api.github.com/repos/<repo_slug>/releases/latest` using a 4-second timeout.
/// Returns `None` silently if offline.
pub fn check_github_latest_release(repo_slug: &str) -> Option<UpdateInfo> {
    let api_url = format!("https://api.github.com/repos/{}/releases/latest", repo_slug);
    let ps_cmd = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         $r = Invoke-RestMethod -Uri '{}' -Headers @{{'User-Agent'='DSX-FOSS/{}'}} -TimeoutSec 4 -ErrorAction Stop; \
         Write-Output \"$($r.tag_name)|$($r.html_url)\"",
        api_url, CURRENT_VERSION
    );

    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    let (tag, url) = line.split_once('|')?;

    let is_newer = is_semver_newer(CURRENT_VERSION, tag);
    Some(UpdateInfo {
        checked: true,
        latest_tag: Some(tag.to_string()),
        release_url: Some(url.to_string()),
        update_available: is_newer,
    })
}

/// Opens a URL in the user's default web browser.
pub fn open_url_in_browser(url: &str) {
    let _ = Command::new("cmd.exe")
        .args(["/C", "start", "", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

/// Compares `current` (e.g. `"0.1.0"`) against `remote_tag` (e.g. `"v0.2.0"` or `"0.1.1-beta"`).
pub fn is_semver_newer(current: &str, remote_tag: &str) -> bool {
    let parse_ver = |s: &str| -> (u32, u32, u32) {
        let clean = s
            .trim()
            .trim_start_matches(['v', 'V'])
            .split('-')
            .next()
            .unwrap_or("");
        let mut parts = clean.split('.').filter_map(|p| p.parse::<u32>().ok());
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        )
    };

    let cur = parse_ver(current);
    let rem = parse_ver(remote_tag);
    rem > cur
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_comparison() {
        assert!(is_semver_newer("0.1.0", "v0.1.1"));
        assert!(is_semver_newer("0.1.0", "v0.2.0"));
        assert!(is_semver_newer("0.1.0", "v1.0.0"));
        assert!(!is_semver_newer("0.1.0", "v0.1.0"));
        assert!(!is_semver_newer("0.2.0", "v0.1.9"));
    }
}
