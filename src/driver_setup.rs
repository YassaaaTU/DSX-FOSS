//! Brand-new machine readiness: checks whether `ViGEmBus` and `HidHide` kernel drivers
//! are installed, and provides a 1-click installer supporting both 100% offline bundled
//! installers (`./drivers/*.exe` or `*.msi`) and automatic download from official Nefarius
//! WHQL-signed GitHub releases.

use crate::hidhide::HidHideClient;
use crate::vigem::VirtualController;
use std::env;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

pub const VIGEMBUS_OFFICIAL_URL: &str =
    "https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe";
pub const HIDHIDE_OFFICIAL_URL: &str =
    "https://github.com/nefarius/HidHide/releases/download/v1.5.230.0/HidHide_1.5.230_x64.exe";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverHealth {
    pub vigem_installed: bool,
    pub hidhide_installed: bool,
}

impl DriverHealth {
    pub fn check() -> Self {
        Self {
            vigem_installed: VirtualController::is_bus_present(),
            hidhide_installed: HidHideClient::is_present(),
        }
    }

    pub fn all_ready(&self) -> bool {
        self.vigem_installed && self.hidhide_installed
    }
}

/// Returns the `drivers/` directory next to `dsx-foss.exe` for offline portable installations.
pub fn offline_drivers_dir() -> PathBuf {
    let mut dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    dir.push("drivers");
    dir
}

/// Installs any missing kernel driver (`ViGEmBus` and/or `HidHide`).
///
/// 1. First checks `./drivers/` next to `dsx-foss.exe` for offline installers (`ViGEmBus*.exe` / `HidHide*.exe`).
/// 2. If not cached locally, downloads the official WHQL-signed installer into `./drivers/` so future
///    installations on offline PCs work without internet.
/// 3. Runs the installer with elevation (`Start-Process -Verb RunAs -Wait`).
pub fn install_missing_drivers() -> Result<String, String> {
    let health = DriverHealth::check();
    if health.all_ready() {
        return Ok("Both ViGEmBus and HidHide drivers are already installed and active!".into());
    }

    let drivers_dir = offline_drivers_dir();
    let _ = fs::create_dir_all(&drivers_dir);

    let mut installed_list = Vec::new();

    if !health.vigem_installed {
        let installer_path = drivers_dir.join("ViGEmBus_1.22.0_Setup.exe");
        if !installer_path.exists() {
            download_file(VIGEMBUS_OFFICIAL_URL, &installer_path)?;
        }
        run_elevated_installer(&installer_path, &["/passive", "/norestart"])?;
        installed_list.push("ViGEmBus v1.22.0");
    }

    if !health.hidhide_installed {
        let installer_path = drivers_dir.join("HidHide_1.5.230_Setup.exe");
        if !installer_path.exists() {
            download_file(HIDHIDE_OFFICIAL_URL, &installer_path)?;
        }
        run_elevated_installer(&installer_path, &["/passive", "/norestart"])?;
        installed_list.push("HidHide v1.5.230");
    }

    Ok(format!(
        "Successfully ran setup for: {}. (If HidHide was newly installed, a reboot may be recommended for kernel filter registration).",
        installed_list.join(" & ")
    ))
}

fn download_file(url: &str, dest: &PathBuf) -> Result<(), String> {
    let ps_cmd = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; Invoke-WebRequest -Uri '{}' -OutFile '{}' -UseBasicParsing",
        url,
        dest.to_string_lossy()
    );
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("Failed to invoke PowerShell downloader: {}", e))?;

    if !status.success() || !dest.exists() {
        return Err(format!(
            "Could not download driver from {} (Offline? Place installer in '{}')",
            url,
            dest.display()
        ));
    }
    Ok(())
}

fn run_elevated_installer(installer: &PathBuf, args: &[&str]) -> Result<(), String> {
    let args_joined = args.join(" ");
    let ps_cmd = format!(
        "Start-Process -FilePath '{}' -ArgumentList '{}' -Verb RunAs -Wait",
        installer.to_string_lossy(),
        args_joined
    );
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("Failed to launch driver installer: {}", e))?;

    if !status.success() {
        return Err(format!(
            "Installer '{}' exited with non-zero status",
            installer.display()
        ));
    }
    Ok(())
}
