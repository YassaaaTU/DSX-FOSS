//! Self-contained installer (`--install`, `/S`, or launched as `*Setup*.exe`), uninstaller
//! (`--uninstall`, registered in Windows "Installed apps") and sign-in autostart.

use crate::driver_setup::{install_missing_drivers, ps_quote, DriverHealth};
use crate::hidhide::HidHideClient;
use crate::updater::CURRENT_VERSION;
use crate::vigem::BusState;
use crate::win::{data_dir, from_wide, is_elevated, reg_read_user, run_hidden, wide, Handle};
use std::env;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegSetValueExW,
    HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_SYNCHRONIZE};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO};

const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\DSX-FOSS";
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APP_NAME: &str = "DSX-FOSS";

/// `--install`, `/S`, or an executable named like `DSX-FOSS-v1.0.0-Setup.exe`.
pub fn is_invoked_as_installer(args: &[String]) -> bool {
    if args.iter().any(|a| a == "--install" || a == "/S") {
        return true;
    }
    env::current_exe()
        .ok()
        .and_then(|exe| exe.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()))
        .is_some_and(|stem| stem.contains("setup") || stem.contains("installer"))
}

pub fn install_dir() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("Programs")
        .join(APP_NAME)
}

fn ask(text: &str, title: &str) -> bool {
    unsafe { MessageBoxW(ptr::null_mut(), wide(text).as_ptr(), wide(title).as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

fn show_msg(text: &str, silent: bool) {
    if !silent {
        unsafe {
            MessageBoxW(ptr::null_mut(), wide(text).as_ptr(), wide("DSX-FOSS Setup").as_ptr(), MB_OK | MB_ICONINFORMATION);
        }
    }
}

/// Asks a running DSX-FOSS to quit cleanly (so it uncloaks the controller and unplugs its virtual
/// pad), waits for it, then force-closes any copy still running (never this process).
pub fn stop_running_instance() {
    if let Some(pid) = crate::tray::signal_running_instance(crate::tray::CMD_QUIT) {
        if let Some(process) = Handle::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) }) {
            unsafe { WaitForSingleObject(process.raw(), 5000) };
        }
    }
    let not_me = format!("PID ne {}", std::process::id());
    run_hidden("taskkill.exe", &["/F", "/IM", "dsx-foss.exe", "/FI", &not_me]);
}

/// Runs the interactive (or `/S` silent) installation.
pub fn run_installer(silent: bool) {
    let target_dir = install_dir();
    let target_exe = target_dir.join("dsx-foss.exe");

    if !silent {
        let drv = DriverHealth::check();
        let drv_note = if drv.all_ready() {
            "- ViGEmBus & HidHide drivers: already installed"
        } else if drv.vigem == BusState::Disabled && drv.hidhide_installed {
            "- ViGEmBus & HidHide drivers: installed (ViGEmBus will be enabled)"
        } else {
            "- ViGEmBus & HidHide drivers: missing drivers will be installed"
        };
        let prompt = format!(
            "Welcome to DSX-FOSS v{CURRENT_VERSION} Setup!\n\n\
             This will:\n\
             - Install DSX-FOSS to:\n  {}\n\
             - Create Start Menu & Desktop shortcuts\n\
             - Register it in Windows Installed apps\n\
             {drv_note}\n\n\
             Install DSX-FOSS now?",
            target_dir.display()
        );
        if !ask(&prompt, &format!("DSX-FOSS v{CURRENT_VERSION} Setup")) {
            return;
        }
    }

    stop_running_instance();

    if let Err(e) = fs::create_dir_all(&target_dir) {
        show_msg(&format!("Failed to create {}: {e}", target_dir.display()), silent);
        return;
    }
    if let Ok(current_exe) = env::current_exe() {
        if current_exe != target_exe {
            // A running copy can be renamed but not overwritten.
            let old_exe = target_dir.join("dsx-foss.old.exe");
            let _ = fs::remove_file(&old_exe);
            if target_exe.exists() {
                let _ = fs::rename(&target_exe, &old_exe);
            }
            if let Err(e) = fs::copy(&current_exe, &target_exe) {
                show_msg(&format!("Failed to copy DSX-FOSS to {}: {e}", target_exe.display()), silent);
                return;
            }
        }
    }

    create_shortcuts(&target_exe);
    register_uninstaller(&target_dir, &target_exe);
    let restart = !DriverHealth::check().all_ready() && install_missing_drivers() == Ok(true);
    let _ = Command::new(&target_exe).spawn();

    show_msg(
        &format!(
            "DSX-FOSS v{CURRENT_VERSION} is installed and running.\n\n\
             Find it in the notification area, on the Desktop, or in the Start menu.{}",
            if restart { "\n\nRestart Windows to finish installing the drivers." } else { "" }
        ),
        silent,
    );
}

/// Runs the uninstaller (`dsx-foss.exe --uninstall`). Expects to be elevated already.
pub fn run_uninstaller(silent: bool) {
    if !silent && !ask("Uninstall DSX-FOSS and uncloak all controllers?", "Uninstall DSX-FOSS") {
        return;
    }

    stop_running_instance();
    let _ = set_autostart(false);

    // Leave the drivers as if DSX-FOSS had never been there.
    crate::remote_play::resume();
    if HidHideClient::is_present() {
        let _ = HidHideClient::uncloak_instance_ids(&crate::pnp::known_dualsense_ids());
        let _ = HidHideClient::unwhitelist_self();
        HidHideClient::clear_session_blacklist();
        let _ = HidHideClient::set_active(false);
    }

    remove_shortcuts();
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(UNINSTALL_SUBKEY).as_ptr()) };
    if let Some(dir) = data_dir() {
        let _ = fs::remove_dir_all(dir);
    }

    // The folder holds this running executable: delete it a moment after we exit. `raw_arg` keeps
    // cmd.exe's own quoting intact.
    let dir = install_dir();
    if dir.join("dsx-foss.exe").exists() {
        let _ = Command::new("cmd.exe")
            .raw_arg(format!("/D /C ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display()))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    show_msg("DSX-FOSS has been uninstalled and your controller is visible to all apps again.", silent);
}

fn create_shortcuts(target_exe: &Path) {
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         foreach ($dir in [Environment]::GetFolderPath('Programs'), [Environment]::GetFolderPath('Desktop')) {{ \
           $s = $ws.CreateShortcut((Join-Path $dir 'DSX-FOSS.lnk')); $s.TargetPath = {exe}; \
           $s.Description = 'DSX-FOSS DualSense Controller Manager'; $s.Save() }}",
        exe = ps_quote(&target_exe.to_string_lossy())
    );
    run_hidden("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]);
}

fn remove_shortcuts() {
    let script = "foreach ($dir in [Environment]::GetFolderPath('Programs'), [Environment]::GetFolderPath('Desktop')) { \
                  Remove-Item -LiteralPath (Join-Path $dir 'DSX-FOSS.lnk') -Force -ErrorAction SilentlyContinue }";
    run_hidden("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", script]);
}

fn register_uninstaller(target_dir: &Path, target_exe: &Path) {
    unsafe {
        let mut hkey = ptr::null_mut();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide(UNINSTALL_SUBKEY).as_ptr(),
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
            let v = wide(val);
            RegSetValueExW(hkey, wide(name).as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32);
        };
        let set_dword = |name: &str, val: u32| {
            RegSetValueExW(hkey, wide(name).as_ptr(), 0, REG_DWORD, &val as *const u32 as *const u8, 4);
        };

        let exe = target_exe.to_string_lossy();
        set_str("DisplayName", "DSX-FOSS - DualSense Controller Manager");
        set_str("DisplayVersion", CURRENT_VERSION);
        set_str("Publisher", "Yasir Jumaah (YassaaaTU)");
        set_str("URLInfoAbout", env!("CARGO_PKG_REPOSITORY"));
        set_str("DisplayIcon", &exe);
        set_str("InstallLocation", &target_dir.to_string_lossy());
        set_str("UninstallString", &format!("\"{exe}\" --uninstall"));
        set_str("QuietUninstallString", &format!("\"{exe}\" --uninstall /S"));
        set_dword("NoModify", 1);
        set_dword("NoRepair", 1);
        set_dword("EstimatedSize", (fs::metadata(target_exe).map_or(0, |m| m.len()) / 1024) as u32);
        RegCloseKey(hkey);
    }
}

// ---------------------------------------------------------------------------------------------
// Autostart
//
// DSX-FOSS runs elevated (it restarts device nodes and toggles drivers). A plain `Run` registry
// entry would show a UAC prompt at every sign-in, so autostart is a Task Scheduler logon task with
// "Run with highest privileges" instead. The `Run` value is only a fallback when not elevated.
// ---------------------------------------------------------------------------------------------

/// The `Run` value's command line, if present.
fn run_value() -> Option<String> {
    let mut buf = [0u16; 1024];
    // SAFETY: plain-old-data reinterpretation of the u16 buffer as bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 2) };
    reg_read_user(RUN_SUBKEY, APP_NAME, RRF_RT_REG_SZ, bytes)?;
    Some(from_wide(&buf))
}

fn run_value_present() -> bool {
    run_value().is_some()
}

fn set_run_value(enable: bool) -> Result<(), String> {
    unsafe {
        if !enable {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN_SUBKEY).as_ptr(), wide(APP_NAME).as_ptr());
            return Ok(());
        }
        let exe = env::current_exe().map_err(|e| e.to_string())?;
        let mut hkey = ptr::null_mut();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide(RUN_SUBKEY).as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        ) != 0
        {
            return Err("Could not open the Windows Run registry key.".into());
        }
        let data = wide(&format!("\"{}\" --minimized", exe.display()));
        let rc = RegSetValueExW(
            hkey,
            wide(APP_NAME).as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            (data.len() * 2) as u32,
        );
        RegCloseKey(hkey);
        if rc == 0 {
            Ok(())
        } else {
            Err(format!("Could not write the Run registry value (error {rc})."))
        }
    }
}

fn task_present() -> bool {
    let file = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(r"System32\Tasks")
        .join(APP_NAME);
    match fs::metadata(&file) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        // The Tasks folder is admin-only; ask the Task Scheduler instead.
        Err(_) => run_hidden("schtasks.exe", &["/Query", "/TN", APP_NAME]),
    }
}

pub fn autostart_enabled() -> bool {
    task_present() || run_value_present()
}

/// A `Run` entry for this very executable, left by an older version (or written while not elevated),
/// that can now be upgraded to a prompt-free scheduled task. Entries for another copy are left alone.
pub fn legacy_autostart_present() -> bool {
    let Ok(exe) = env::current_exe() else { return false };
    let exe = exe.to_string_lossy().to_ascii_lowercase();
    is_elevated() && run_value().is_some_and(|cmd| cmd.to_ascii_lowercase().contains(&exe))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn create_logon_task() -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let user = match (env::var("USERDOMAIN"), env::var("USERNAME")) {
        (Ok(domain), Ok(name)) => format!("{domain}\\{name}"),
        (_, Ok(name)) => name,
        _ => return Err("Could not determine the current user.".into()),
    };
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts DSX-FOSS in the notification area when you sign in.</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId><Delay>PT3S</Delay></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{exe}"</Command><Arguments>--minimized</Arguments></Exec></Actions>
</Task>"#,
        user = xml_escape(&user),
        exe = xml_escape(&exe.to_string_lossy()),
    );
    // schtasks wants the file as UTF-16 with a BOM, matching the declared encoding.
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
    let path = env::temp_dir().join(format!("dsx-foss-task-{}.xml", std::process::id()));
    fs::write(&path, bytes).map_err(|e| e.to_string())?;
    let ok = run_hidden("schtasks.exe", &["/Create", "/TN", APP_NAME, "/XML", &path.to_string_lossy(), "/F"]);
    let _ = fs::remove_file(&path);
    if ok {
        Ok(())
    } else {
        Err("Task Scheduler refused the sign-in task.".into())
    }
}

/// Turns sign-in autostart on or off. Prefers the elevated scheduled task; falls back to `Run`.
pub fn set_autostart(enable: bool) -> Result<(), String> {
    if enable {
        if create_logon_task().is_ok() {
            return set_run_value(false);
        }
        return set_run_value(true);
    }
    if task_present() {
        run_hidden("schtasks.exe", &["/Delete", "/TN", APP_NAME, "/F"]);
    }
    set_run_value(false)?;
    if task_present() {
        return Err("Could not remove the DSX-FOSS sign-in task. Run DSX-FOSS as administrator and try again.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_xml_escape() {
        assert_eq!(xml_escape(r#"C:\A&B\<x>"q"'.exe"#), r"C:\A&amp;B\&lt;x&gt;&quot;q&quot;&apos;.exe");
    }
}
