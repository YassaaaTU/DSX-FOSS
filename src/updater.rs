//! Offline-safe GitHub release check plus a tiny native HTTPS client (WinHTTP).
//!
//! No PowerShell, no extra crates: one background request a few seconds after launch. If the PC is
//! offline or GitHub is unreachable, nothing happens.

use crate::controller_manager::SharedControllerState;
use crate::win::{system32, wide};
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use std::ptr;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_GITHUB_REPO: &str = "YassaaaTU/DSX-FOSS";

#[derive(Debug, Clone, Default)]
pub struct UpdateInfo {
    pub latest_tag: Option<String>,
    pub release_url: Option<String>,
    pub update_available: bool,
}

/// Checks once, 3 seconds after launch, so startup stays instant and offline play is never affected.
pub fn spawn_background_update_check(shared: Arc<SharedControllerState>) {
    let _ = std::thread::Builder::new().name("dsx-update".into()).spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        if let Some(info) = check_latest_release_out_of_process(&shared.config().github_repo) {
            shared.set_update_info(info);
        }
    });
}

/// Runs the check in a short-lived child (`dsx-foss.exe --check-update <owner/repo>`), so the HTTPS/TLS
/// stack (about 20 DLLs, 1 MB of private memory and its worker threads) never stays loaded in the
/// long-running app, and a network-stack fault can't take it down.
pub fn check_latest_release_out_of_process(repo_slug: &str) -> Option<UpdateInfo> {
    let exe = std::env::current_exe().ok()?;
    let out = Command::new(exe)
        .args(["--check-update", repo_slug])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok().filter(|_| out.status.success())?;
    let mut lines = text.lines().map(str::trim);
    let (tag, url) = (lines.next()?, lines.next()?);
    Some(UpdateInfo {
        update_available: is_semver_newer(CURRENT_VERSION, tag),
        latest_tag: Some(tag.to_string()),
        release_url: Some(url.to_string()),
    })
}

/// Entry point for `--check-update <owner/repo>`: prints the latest tag and release URL.
pub fn run_check_update_cli(repo_slug: &str) -> i32 {
    match check_github_latest_release(repo_slug) {
        Some(UpdateInfo { latest_tag: Some(tag), release_url: Some(url), .. }) => {
            // Not `println!`: if the app quit meanwhile, the pipe is gone and that would abort.
            use std::io::Write;
            i32::from(writeln!(std::io::stdout(), "{tag}\n{url}").is_err())
        }
        _ => 1,
    }
}

/// Queries `https://api.github.com/repos/<owner>/<repo>/releases/latest`. `None` when offline.
fn check_github_latest_release(repo_slug: &str) -> Option<UpdateInfo> {
    if !is_repo_slug(repo_slug) {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        html_url: String,
    }
    let body = http_get(&format!("https://api.github.com/repos/{repo_slug}/releases/latest"), 1 << 20).ok()?;
    let release: Release = serde_json::from_slice(&body).ok()?;
    Some(UpdateInfo {
        update_available: is_semver_newer(CURRENT_VERSION, &release.tag_name),
        latest_tag: Some(release.tag_name),
        release_url: Some(release.html_url),
    })
}

/// `owner/repo` with GitHub's allowed characters only, so a hand-edited config can't inject a path.
fn is_repo_slug(s: &str) -> bool {
    let ok = |part: &str| {
        !part.is_empty() && !part.starts_with('.') && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    matches!(s.split_once('/'), Some((owner, repo)) if ok(owner) && ok(repo))
}

/// Opens an `https://` URL in the user's default browser.
///
/// Goes through `explorer.exe`, which hands the URL to the already-running (non-elevated) shell: the
/// browser never inherits our administrator token, and no command interpreter ever parses the URL.
pub fn open_url_in_browser(url: &str) {
    if url.starts_with("https://") && !url.contains(['"', ' ']) {
        let _ = Command::new(system32(r"..\explorer.exe")).arg(url).creation_flags(CREATE_NO_WINDOW).spawn();
    }
}

/// Compares `current` (e.g. `"0.1.0"`) against `remote_tag` (e.g. `"v0.2.0"` or `"0.1.1-beta"`).
pub fn is_semver_newer(current: &str, remote_tag: &str) -> bool {
    let parse_ver = |s: &str| -> (u32, u32, u32) {
        let clean = s.trim().trim_start_matches(['v', 'V']).split('-').next().unwrap_or("");
        let mut parts = clean.split('.').filter_map(|p| p.parse::<u32>().ok());
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0))
    };
    parse_ver(remote_tag) > parse_ver(current)
}

/// WinHTTP handle, closed on drop.
struct Internet(*mut c_void);

impl Internet {
    fn new(h: *mut c_void, what: &str) -> Result<Self, String> {
        if h.is_null() {
            Err(format!("{what} failed (error {})", unsafe { GetLastError() }))
        } else {
            Ok(Self(h))
        }
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Minimal HTTPS GET using the system proxy settings and TLS stack. Follows redirects, requires
/// HTTP 200, and refuses bodies larger than `max_bytes`.
pub fn http_get(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("https://").ok_or("only https:// URLs are supported")?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let agent = wide(concat!("DSX-FOSS/", env!("CARGO_PKG_VERSION")));
    unsafe {
        let session = Internet::new(
            WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, ptr::null(), ptr::null(), 0),
            "WinHttpOpen",
        )?;
        WinHttpSetTimeouts(session.0, 5_000, 5_000, 10_000, 15_000);
        let connect = Internet::new(
            WinHttpConnect(session.0, wide(host).as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0),
            "WinHttpConnect",
        )?;
        let request = Internet::new(
            WinHttpOpenRequest(
                connect.0,
                wide("GET").as_ptr(),
                wide(path).as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "WinHttpOpenRequest",
        )?;
        if WinHttpSendRequest(request.0, ptr::null(), 0, ptr::null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, ptr::null_mut()) == 0
        {
            return Err(format!("network error {}", GetLastError()));
        }

        let mut status = 0u32;
        let mut len = 4u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut len,
            ptr::null_mut(),
        );
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }

        let mut body = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            if WinHttpReadData(request.0, chunk.as_mut_ptr() as *mut c_void, chunk.len() as u32, &mut read) == 0 {
                return Err(format!("download interrupted (error {})", GetLastError()));
            }
            if read == 0 {
                return Ok(body);
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > max_bytes {
                return Err("response too large".into());
            }
        }
    }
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

    #[test]
    fn test_repo_slug_validation() {
        assert!(is_repo_slug("YassaaaTU/DSX-FOSS"));
        assert!(is_repo_slug("a_b/c.d"));
        assert!(!is_repo_slug("owner"));
        assert!(!is_repo_slug("owner/repo/../../x"));
        assert!(!is_repo_slug("../repo"));
        assert!(!is_repo_slug("owner/re po"));
    }

    #[test]
    fn test_http_get_rejects_plain_http() {
        assert!(http_get("http://example.com/", 10).is_err());
    }
}
