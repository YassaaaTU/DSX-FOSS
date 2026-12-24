//! Brand-new machine readiness: checks whether the `ViGEmBus` and `HidHide` kernel drivers are
//! installed and installs missing ones, from a bundled `drivers\` folder (100% offline) or from the
//! official Nefarius GitHub releases. Installers must carry a valid Nefarius signature.

use crate::hidhide::HidHideClient;
use crate::remote_play;
use crate::updater::http_get;
use crate::vigem::VirtualController;
use crate::win::is_elevated;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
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
pub enum BusState {
    Ready,
    Disabled,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverHealth {
    pub vigem: BusState,
    pub hidhide_installed: bool,
}

impl DriverHealth {
    pub fn check() -> Self {
        let vigem = if VirtualController::is_bus_present() {
            BusState::Ready
        } else if remote_play::find_virtual_gamepad_bus_devices()
            .iter()
            .any(|d| d.service.eq_ignore_ascii_case("vigembus"))
        {
            BusState::Disabled
        } else {
            BusState::Missing
        };
        Self { vigem, hidhide_installed: HidHideClient::is_present() }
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

/// Installs any missing kernel driver (`ViGEmBus` and/or `HidHide`), or re-enables a disabled
/// `ViGEmBus` device node without re-running its MSI installer.
///
/// 1. If `ViGEmBus` is installed but disabled, enables it in place (elevating if needed).
/// 2. Uses an installer already in `drivers\` (`ViGEmBus*.exe` / `HidHide*.exe`, newest name wins).
/// 3. Otherwise downloads the official installer into `drivers\`, so later offline installs work.
/// 4. Verifies its Authenticode signature, then runs it elevated and waits for it.
pub fn install_missing_drivers() -> Result<String, String> {
    let health = DriverHealth::check();
    if health.all_ready() {
        return Ok("Both ViGEmBus and HidHide drivers are already installed and active!".into());
    }

    let mut actions = Vec::new();
    let mut vigem_ready = health.vigem == BusState::Ready;
    if health.vigem == BusState::Disabled {
        remote_play::ensure_vigembus_enabled();
        if !VirtualController::is_bus_present() && !is_elevated() {
            let ids: Vec<String> = remote_play::find_virtual_gamepad_bus_devices()
                .into_iter()
                .filter(|d| d.service.eq_ignore_ascii_case("vigembus"))
                .map(|d| format!("'{}'", d.instance_id.replace('\'', "''")))
                .collect();
            if !ids.is_empty() {
                enable_elevated(&ids.join(","))?;
            }
        }
        vigem_ready = VirtualController::is_bus_present();
        if vigem_ready {
            if health.hidhide_installed {
                return Ok("Re-enabled the ViGEmBus driver.".into());
            }
            actions.push("re-enabled ViGEmBus");
        }
    }

    let dir = offline_drivers_dir();
    let _ = fs::create_dir_all(&dir);

    let mut installed = Vec::new();
    let mut reboot = false;
    for (missing, driver) in [(!vigem_ready, &VIGEMBUS), (!health.hidhide_installed, &HIDHIDE)] {
        if !missing {
            continue;
        }
        let installer = match find_offline_installer(&dir, driver.prefix) {
            Some(path) => path,
            None => download(driver.url, &dir)?,
        };
        reboot |= run_verified_installer(&installer)?;
        installed.push(driver.name);
    }

    if !installed.is_empty() {
        actions.push(if installed.len() == 1 {
            if !vigem_ready { "installed ViGEmBus v1.22.0" } else { "installed HidHide v1.5.230" }
        } else {
            "installed ViGEmBus v1.22.0 & HidHide v1.5.230"
        });
    }

    Ok(format!(
        "Successfully {}.{}",
        actions.join(" and "),
        if reboot { " Please reboot to finish setting up the drivers." } else { "" }
    ))
}

fn enable_elevated(instance_id_list: &str) -> Result<(), String> {
    let inner = format!("Enable-PnpDevice -InstanceId {instance_id_list} -Confirm:$false");
    let script = format!(
        "$r = Start-Process -FilePath 'powershell.exe' -ArgumentList '-NoProfile','-NonInteractive','-Command',{} -Verb RunAs -Wait -PassThru; exit $r.ExitCode",
        ps_quote(&inner)
    );
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("Failed to enable ViGEmBus: {e}"))?;
    if !status.success() {
        return Err("Could not enable ViGEmBus. Was the UAC prompt declined?".into());
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    while !VirtualController::is_bus_present() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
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
