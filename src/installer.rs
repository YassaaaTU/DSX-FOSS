//! Self-contained native Windows Installer (`--install` or when launched as `*Setup*.exe`)
//! and Uninstaller (`--uninstall` integrated with Windows "Installed Apps" / Add-Remove Programs).

use crate::driver_setup::{install_missing_drivers, DriverHealth};
use crate::hidhide::HidHideClient;
use crate::tray::set_autostart_enabled;
use crate::updater::CURRENT_VERSION;
use std::env;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY_CURRENT_USER, KEY_WRITE,
    REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
};

const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\DSX-FOSS";

fn to_wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

/// Checks if the current executable was launched as a Setup installer (e.g., `DSX-FOSS-v0.1.0-Setup.exe`
/// or with `--install`).
pub fn is_invoked_as_installer(args: &[String]) -> bool {
    if args.iter().any(|a| a == "--install" || a == "/S") {
        return true;
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) {
            let lower = stem.to_ascii_lowercase();
            if lower.contains("setup") || lower.contains("installer") {
                return true;
            }
        }
    }
    false
}

pub fn install_dir() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("Programs").join("DSX-FOSS")
}

/// Runs the interactive (or `/S` silent) installation wizard.
pub fn run_installer(silent: bool) {
    let target_dir = install_dir();
    let target_exe = target_dir.join("dsx-foss.exe");

    if !silent {
        let drv = DriverHealth::check();
        let drv_note = if drv.all_ready() {
            "• ViGEmBus & HidHide drivers: Already installed"
        } else {
            "• ViGEmBus & HidHide drivers: Missing drivers will be installed automatically"
        };

        let prompt = format!(
            "Welcome to DSX-FOSS v{} Setup!\n\n\
             This installer will:\n\
             • Install DSX-FOSS to:\n  {}\n\
             • Create Start Menu & Desktop shortcuts\n\
             • Register in Windows Installed Apps (Add/Remove Programs)\n\
             {}\n\n\
             Would you like to install DSX-FOSS now?",
            CURRENT_VERSION,
            target_dir.display(),
            drv_note
        );

        let ans = unsafe {
            MessageBoxW(
                ptr::null_mut(),
                to_wide(&prompt).as_ptr(),
                to_wide(&format!("DSX-FOSS v{} Setup", CURRENT_VERSION)).as_ptr(),
                MB_YESNO | MB_ICONQUESTION,
            )
        };
        if ans != IDYES {
            return;
        }
    }

    // 1. Stop any running instance of dsx-foss.exe so we can overwrite cleanly
    let _ = Command::new("taskkill.exe")
        .args(["/F", "/IM", "dsx-foss.exe"])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    std::thread::sleep(std::time::Duration::from_millis(250));

    // 2. Create install directory and copy executable
    if let Err(e) = fs::create_dir_all(&target_dir) {
        show_msg(
            &format!("Failed to create directory {}: {}", target_dir.display(), e),
            silent,
        );
        return;
    }

    if let Ok(current_exe) = env::current_exe() {
        if current_exe != target_exe {
            let old_exe = target_dir.join("dsx-foss.old.exe");
            let _ = fs::remove_file(&old_exe);
            if target_exe.exists() {
                let _ = fs::rename(&target_exe, &old_exe);
            }
            if let Err(e) = fs::copy(&current_exe, &target_exe) {
                show_msg(
                    &format!("Failed to copy executable to {}: {}", target_exe.display(), e),
                    silent,
                );
                return;
            }
        }
    }

    // 3. Create Start Menu & Desktop Shortcuts (.lnk)
    create_shortcuts(&target_exe);

    // 4. Register in Windows Installed Apps (Add/Remove Programs)
    register_uninstaller(&target_dir, &target_exe);

    // 5. Verify / Install Missing Kernel Drivers (ViGEmBus & HidHide)
    let drv = DriverHealth::check();
    if !drv.all_ready() {
        let _ = install_missing_drivers();
    }

    // 6. Launch Installed DSX-FOSS
    let _ = Command::new(&target_exe).spawn();

    if !silent {
        show_msg(
            &format!(
                "DSX-FOSS v{} has been installed successfully and launched!\n\n\
                 You can access it anytime from your System Tray, Desktop, or Start Menu.",
                CURRENT_VERSION
            ),
            false,
        );
    }
}

/// Runs the uninstaller (`dsx-foss.exe --uninstall`).
pub fn run_uninstaller(silent: bool) {
    if !silent {
        let ans = unsafe {
            MessageBoxW(
                ptr::null_mut(),
                to_wide(
                    "Are you sure you want to uninstall DSX-FOSS and uncloak all controllers?",
                )
                .as_ptr(),
                to_wide("Uninstall DSX-FOSS").as_ptr(),
                MB_YESNO | MB_ICONQUESTION,
            )
        };
        if ans != IDYES {
            return;
        }
    }

    // 1. Uncloak HidHide and remove autostart
    let _ = HidHideClient::clear_session_blacklist();
    let _ = HidHideClient::set_active(false);
    set_autostart_enabled(false);

    // 2. Remove shortcuts
    remove_shortcuts();

    // 3. Remove Windows Uninstall Registry Key
    unsafe {
        let subkey = to_wide(UNINSTALL_SUBKEY);
        RegDeleteTreeW(HKEY_CURRENT_USER, subkey.as_ptr());
    }

    // 4. Schedule self-deletion of the installation folder after exit
    let dir = install_dir();
    let cmd_str = format!(
        "ping 127.0.0.1 -n 2 > nul & rmdir /s /q \"{}\"",
        dir.to_string_lossy()
    );
    let _ = Command::new("cmd.exe")
        .args(["/C", &cmd_str])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();

    if !silent {
        show_msg("DSX-FOSS has been uninstalled and your controller is uncloaked.", false);
    }
}

fn create_shortcuts(target_exe: &PathBuf) {
    let ps_cmd = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $sm = Join-Path ([Environment]::GetFolderPath('Programs')) 'DSX-FOSS.lnk'; \
         $s1 = $ws.CreateShortcut($sm); $s1.TargetPath = '{0}'; $s1.Description = 'DSX-FOSS DualSense Controller Manager'; $s1.Save(); \
         $dt = Join-Path ([Environment]::GetFolderPath('Desktop')) 'DSX-FOSS.lnk'; \
         $s2 = $ws.CreateShortcut($dt); $s2.TargetPath = '{0}'; $s2.Description = 'DSX-FOSS DualSense Controller Manager'; $s2.Save()",
        target_exe.to_string_lossy()
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn remove_shortcuts() {
    let ps_cmd = "\
        Remove-Item (Join-Path ([Environment]::GetFolderPath('Programs')) 'DSX-FOSS.lnk') -Force -ErrorAction SilentlyContinue; \
        Remove-Item (Join-Path ([Environment]::GetFolderPath('Desktop')) 'DSX-FOSS.lnk') -Force -ErrorAction SilentlyContinue";
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn register_uninstaller(target_dir: &PathBuf, target_exe: &PathBuf) {
    unsafe {
        let mut hkey = ptr::null_mut();
        let subkey = to_wide(UNINSTALL_SUBKEY);
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        ) != 0
        {
            return;
        }

        let set_str = |name: &str, val: &str| {
            let n = to_wide(name);
            let v = to_wide(val);
            let _ = RegSetValueExW(
                hkey,
                n.as_ptr(),
                0,
                REG_SZ,
                v.as_ptr() as *const u8,
                (v.len() * 2) as u32,
            );
        };
        let set_dword = |name: &str, val: u32| {
            let n = to_wide(name);
            let _ = RegSetValueExW(
                hkey,
                n.as_ptr(),
                0,
                REG_DWORD,
                &val as *const u32 as *const u8,
                4,
            );
        };

        let exe_str = target_exe.to_string_lossy();
        let uninstall_cmd = format!("\"{}\" --uninstall", exe_str);

        set_str("DisplayName", "DSX-FOSS — DualSense Controller Manager");
        set_str("DisplayVersion", CURRENT_VERSION);
        set_str("Publisher", "Yasir Jumaah (YassaaaTU)");
        set_str("URLInfoAbout", "https://github.com/YassaaaTU/DSX-FOSS");
        set_str("DisplayIcon", &exe_str);
        set_str("InstallLocation", &target_dir.to_string_lossy());
        set_str("UninstallString", &uninstall_cmd);
        set_dword("NoModify", 1);
        set_dword("NoRepair", 1);
        set_dword("EstimatedSize", 512);

        RegCloseKey(hkey);
    }
}

fn show_msg(text: &str, silent: bool) {
    if !silent {
        unsafe {
            MessageBoxW(
                ptr::null_mut(),
                to_wide(text).as_ptr(),
                to_wide("DSX-FOSS Setup").as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }
}
