//! Brand-new machine readiness: checks whether the `ViGEmBus` and `HidHide` kernel drivers are
//! installed and installs missing ones, from a bundled `drivers\` folder (100% offline) or from the
//! official Nefarius GitHub releases. Installers must carry a valid Nefarius signature.

use crate::hidhide::HidHideClient;
use crate::remote_play;
use crate::updater::http_get;
use crate::vigem::BusState;
use crate::win::{is_elevated, run_hidden};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

struct Driver {
    name: &'static str,
    /// Offline installers are matched by this file-name prefix (any version).
    prefix: &'static str,
    url: &'static str,
}

const VIGEMBUS: Driver = Driver {
    name: "ViGEmBus v1.22.0",
    prefix: "ViGEmBus",
    url: "https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe",
};
const HIDHIDE: Driver = Driver {
    name: "HidHide v1.5.230",
    prefix: "HidHide",
    url: "https://github.com/nefarius/HidHide/releases/download/v1.5.230.0/HidHide_1.5.230_x64.exe",
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverHealth {
    pub vigem: BusState,
    pub hidhide_installed: bool,
}

impl DriverHealth {
    pub fn check() -> Self {
        Self { vigem: BusState::check(), hidhide_installed: HidHideClient::is_present() }
    }

    pub fn all_ready(&self) -> bool {
        self.vigem == BusState::Ready && self.hidhide_installed
    }
}

/// The `drivers\` directory next to `dsx-foss.exe` (offline bundle and download cache).
pub fn offline_drivers_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("drivers")
}

/// Enables or installs whatever is missing, and says what it did.
///
/// Installers already in `drivers\` are used first (`ViGEmBus*.exe` / `HidHide*.exe`, newest name wins).
/// Otherwise the official one is downloaded there, so that later offline installs work. Either way it runs
/// only if it's validly signed by Nefarius.
pub fn install_missing_drivers() -> Result<String, String> {
    let health = DriverHealth::check();
    let mut done = Vec::new();
    let mut restart = false;

    if health.vigem == BusState::Disabled {
        enable_vigembus()?;
        done.push("ViGEmBus is enabled again".to_string());
    }
    let dir = offline_drivers_dir();
    for (missing, driver) in [(health.vigem == BusState::Missing, &VIGEMBUS), (!health.hidhide_installed, &HIDHIDE)] {
        if missing {
            let installer = match find_offline_installer(&dir, driver.prefix) {
                Some(path) => path,
                None => download(driver.url, &dir)?,
            };
            restart |= run_verified_installer(&installer)?;
            done.push(format!("{} is installed", driver.name));
        }
    }

    Ok(match (done.is_empty(), restart) {
        (true, _) => "Both drivers, ViGEmBus and HidHide, are installed and working.".into(),
        (false, false) => format!("{}.", done.join(" and ")),
        (false, true) => format!("{}. Restart Windows to finish.", done.join(" and ")),
    })
}

/// Enables ViGEmBus, through an elevated copy of this program if necessary.
fn enable_vigembus() -> Result<(), String> {
    if is_elevated() {
        remote_play::resume();
    } else if let Ok(exe) = std::env::current_exe() {
        let exe = ps_quote(&exe.to_string_lossy());
        let script = format!("Start-Process {exe} '--remote-play-off' -Verb RunAs -Wait");
        run_hidden("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]);
    }
    if BusState::check() == BusState::Ready {
        Ok(())
    } else {
        Err("Could not enable ViGEmBus. Was the UAC prompt declined?".into())
    }
}

fn find_offline_installer(dir: &Path, prefix: &str) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
            name.starts_with(&prefix.to_ascii_lowercase()) && name.ends_with(".exe")
        })
        .max()
}

/// Downloads to `<name>.part` and renames on success, so an interrupted download never leaves a
/// truncated installer behind.
fn download(url: &str, dir: &Path) -> Result<PathBuf, String> {
    let name = url.rsplit('/').next().unwrap_or("driver-setup.exe");
    let dest = dir.join(name);
    let offline_hint = || format!("Could not download {name} (offline? place the installer in '{}')", dir.display());
    let bytes = http_get(url, 64 << 20).map_err(|e| format!("{}: {e}", offline_hint()))?;
    let _ = fs::create_dir_all(dir);
    let part = dest.with_extension("part");
    fs::write(&part, bytes)
        .and_then(|_| fs::rename(&part, &dest))
        .map_err(|e| format!("Failed to save {}: {e}", dest.display()))?;
    Ok(dest)
}

/// Single-quoted PowerShell literal.
pub fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Verifies the installer is Nefarius-signed and untampered, then runs it elevated and waits.
/// Returns whether a reboot is required.
fn run_verified_installer(installer: &Path) -> Result<bool, String> {
    // `UnknownError` is accepted because offline PCs cannot reach revocation servers; anything
    // unsigned, tampered (`HashMismatch`) or chained to an untrusted root is refused.
    let script = format!(
        "$p = {path}; $s = Get-AuthenticodeSignature -LiteralPath $p; \
         if ($s.Status -notin 'Valid','UnknownError' -or $s.SignerCertificate.Subject -notmatch 'Nefarius|glinger') {{ exit 87 }}; \
         $r = Start-Process -FilePath $p -ArgumentList '/passive','/norestart' -Verb RunAs -Wait -PassThru; exit $r.ExitCode",
        path = ps_quote(&installer.to_string_lossy())
    );
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("Failed to launch driver installer: {e}"))?;

    match status.code() {
        Some(0) => Ok(false),
        Some(3010 | 1641) => Ok(true),
        Some(87) => Err(format!(
            "Refused to run '{}': it is not validly signed by Nefarius. Delete it and try again.",
            installer.display()
        )),
        code => Err(format!(
            "Installer '{}' did not complete (exit code {}). Was the UAC prompt declined?",
            installer.display(),
            code.map_or("unknown".into(), |c| c.to_string())
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ps_quote_escapes_single_quotes() {
        assert_eq!(ps_quote(r"C:\Users\O'Brien\x.exe"), r"'C:\Users\O''Brien\x.exe'");
    }

    #[test]
    fn test_offline_installer_lookup_matches_official_names() {
        let dir = std::env::temp_dir().join(format!("dsx-drivers-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("ViGEmBus_1.22.0_x64_x86_arm64.exe"), b"x").unwrap();
        fs::write(dir.join("HidHide_1.5.230_x64.exe"), b"x").unwrap();
        fs::write(dir.join("HidHide_1.5.230_x64.part"), b"x").unwrap();
        assert!(find_offline_installer(&dir, "ViGEmBus").is_some());
        assert_eq!(
            find_offline_installer(&dir, "HidHide").unwrap().file_name().unwrap(),
            "HidHide_1.5.230_x64.exe"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
