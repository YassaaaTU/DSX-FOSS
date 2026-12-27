//! Self-contained installer (`--install`, `/S`, or launched as `*Setup*.exe`), uninstaller
//! (`--uninstall`, registered in Windows "Installed apps") and sign-in autostart.

use crate::driver_setup::{install_missing_drivers, ps_quote};
use crate::hidhide::HidHideClient;
use crate::updater::CURRENT_VERSION;
use crate::win::{data_dir, from_wide, is_elevated, reg_read_user, run_hidden, run_powershell, system32, wide, Handle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::{env, fs, io, mem, ptr, thread};
use windows_sys::Win32::Foundation::{HWND, LPARAM, S_OK, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegSetValueExW,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_SYNCHRONIZE};
use windows_sys::Win32::UI::Controls::{
    TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDCBF_CANCEL_BUTTON, TDCBF_CLOSE_BUTTON,
    TDF_ALLOW_DIALOG_CANCELLATION, TDF_CALLBACK_TIMER, TDF_SHOW_MARQUEE_PROGRESS_BAR, TDM_CLICK_BUTTON,
    TDM_ENABLE_BUTTON, TDM_SET_PROGRESS_BAR_MARQUEE, TDN_CREATED, TDN_TIMER,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, SendMessageW, IDCLOSE};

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

/// `C:\Program Files\DSX-FOSS`. Windows starts DSX-FOSS as administrator at sign-in, so other programs must
/// not be able to replace it.
fn install_dir() -> PathBuf {
    env::var_os("ProgramFiles").map_or_else(|| PathBuf::from(r"C:\Program Files"), PathBuf::from).join(APP_NAME)
}

enum Kind<'a> {
    Message,
    /// Asks to press this button or Cancel.
    Question(&'a str),
    /// Shows a progress bar until the flag is set.
    Progress(&'a AtomicBool),
}

/// Shows a native dialog. Returns whether a question was answered with its button.
fn dialog(heading: &str, text: &str, kind: Kind) -> bool {
    const ACTION: i32 = 100;
    let (title, heading, text) = (wide("DSX-FOSS Setup"), wide(heading), wide(text));
    let label = wide(if let Kind::Question(label) = kind { label } else { "" });
    let button = TASKDIALOG_BUTTON { nButtonID: ACTION, pszButtonText: label.as_ptr() };
    let mut pressed = 0;
    unsafe {
        let mut config: TASKDIALOGCONFIG = mem::zeroed();
        config.cbSize = mem::size_of::<TASKDIALOGCONFIG>() as u32;
        config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION;
        config.hInstance = GetModuleHandleW(ptr::null());
        config.Anonymous1.pszMainIcon = ptr::without_provenance(1); // the program's icon, see build.rs
        config.pszWindowTitle = title.as_ptr();
        config.pszMainInstruction = heading.as_ptr();
        config.pszContent = text.as_ptr();
        config.dwCommonButtons = TDCBF_CLOSE_BUTTON;
        match kind {
            Kind::Message => {}
            Kind::Question(_) => {
                config.dwCommonButtons = TDCBF_CANCEL_BUTTON;
                config.cButtons = 1;
                config.pButtons = &button;
            }
            Kind::Progress(done) => {
                config.dwFlags = TDF_SHOW_MARQUEE_PROGRESS_BAR | TDF_CALLBACK_TIMER;
                config.pfCallback = Some(progress_proc);
                config.lpCallbackData = ptr::from_ref(done) as isize;
            }
        }
        TaskDialogIndirect(&config, &mut pressed, ptr::null_mut(), ptr::null_mut());
    }
    pressed == ACTION
}

/// Starts the bar of a progress dialog, and presses its (until then disabled) Close button when `done` is set.
unsafe extern "system" fn progress_proc(hwnd: HWND, msg: u32, _: WPARAM, _: LPARAM, done: isize) -> i32 {
    let send = |msg: i32, wparam: usize, lparam: isize| unsafe { SendMessageW(hwnd, msg as u32, wparam, lparam) };
    if msg as i32 == TDN_CREATED {
        send(TDM_SET_PROGRESS_BAR_MARQUEE, 1, 0);
        send(TDM_ENABLE_BUTTON, IDCLOSE as usize, 0);
    } else if msg as i32 == TDN_TIMER && unsafe { &*(done as *const AtomicBool) }.load(Relaxed) {
        send(TDM_ENABLE_BUTTON, IDCLOSE as usize, 1);
        send(TDM_CLICK_BUTTON, IDCLOSE as usize, 0);
    }
    S_OK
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

/// Installs DSX-FOSS, or updates it. Expects to be elevated already. Returns whether it's installed.
pub fn run_installer(silent: bool) -> bool {
    let dir = install_dir();
    if silent {
        return install(&dir).is_ok();
    }
    let question = format!("Install DSX-FOSS {CURRENT_VERSION}?");
    let text = format!(
        "Setup copies it to {}, adds shortcuts, and installs the ViGEmBus and HidHide drivers by Nefarius if \
         they're missing.",
        dir.display()
    );
    if !dialog(&question, &text, Kind::Question("Install")) {
        return false;
    }

    let done = AtomicBool::new(false);
    let result = thread::scope(|s| {
        let work = s.spawn(|| {
            let result = install(&dir);
            done.store(true, Relaxed);
            result
        });
        dialog("Installing DSX-FOSS...", "Downloading the drivers can take a minute.", Kind::Progress(&done));
        work.join().unwrap()
    });
    match &result {
        Ok(None) => {} // The window that opens now says enough.
        Ok(Some((heading, text))) => _ = dialog(heading, text, Kind::Message),
        Err(e) => _ = dialog("DSX-FOSS couldn't be installed", e, Kind::Message),
    }
    result.is_ok()
}

/// Installs or updates everything and starts DSX-FOSS. Returns a note (heading, text) if something is left to do.
fn install(dir: &Path) -> Result<Option<(&'static str, String)>, String> {
    let exe = dir.join("dsx-foss.exe");
    stop_running_instance();
    copy_program(dir, &exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    create_shortcuts(&exe);
    register_uninstaller(dir, &exe);
    // "Start with Windows" may still start a portable copy.
    if autostart_enabled() && create_logon_task(&exe).is_ok() {
        let _ = set_run_value(false);
    }

    let note = match install_missing_drivers() {
        Ok(false) => None,
        Ok(true) => Some((
            "Restart Windows to finish",
            "DSX-FOSS is installed. Its drivers start working after a restart.".into(),
        )),
        Err(e) => Some(("DSX-FOSS is installed, but a driver is missing", e)),
    };
    if let Ok(app) = Command::new(&exe).spawn() {
        unsafe { AllowSetForegroundWindow(app.id()) };
    }
    Ok(note)
}

/// Copies this program to `exe`. If that fails, an installed version stays.
fn copy_program(dir: &Path, exe: &Path) -> io::Result<()> {
    // Not `fs::copy`, which also copies the mark of a downloaded file: SmartScreen would ask again.
    let program = fs::read(env::current_exe()?)?;
    fs::create_dir_all(dir)?;
    // A running program can be renamed but not overwritten.
    let old = dir.join("dsx-foss.old.exe");
    let _ = fs::rename(exe, &old);
    if let Err(e) = fs::write(exe, program) {
        let _ = fs::rename(&old, exe);
        return Err(e);
    }
    let _ = fs::remove_file(old);
    Ok(())
}

/// Removes DSX-FOSS. Expects to be elevated already. Returns whether it's removed.
pub fn run_uninstaller(silent: bool) -> bool {
    if !silent
        && !dialog(
            "Uninstall DSX-FOSS?",
            "This also deletes its settings. The ViGEmBus and HidHide drivers stay installed, because other \
             apps may use them.",
            Kind::Question("Uninstall"),
        )
    {
        return false;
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
    unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, wide(UNINSTALL_SUBKEY).as_ptr()) };
    if let Some(dir) = data_dir() {
        let _ = fs::remove_dir_all(dir);
    }

    if !silent {
        dialog("DSX-FOSS is uninstalled", "Your controller is visible to all apps again.", Kind::Message);
    }

    // The folder holds this running executable: delete it a moment after we exit, and not from inside it.
    // `raw_arg` keeps cmd.exe's own quoting intact.
    let dir = install_dir();
    if dir.join("dsx-foss.exe").exists() {
        let _ = Command::new(system32("cmd.exe"))
            .raw_arg(format!("/D /C ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display()))
            .current_dir(system32(""))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    true
}

fn create_shortcuts(target_exe: &Path) {
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         foreach ($dir in [Environment]::GetFolderPath('CommonPrograms'), [Environment]::GetFolderPath('CommonDesktopDirectory')) {{ \
           $s = $ws.CreateShortcut((Join-Path $dir 'DSX-FOSS.lnk')); $s.TargetPath = {exe}; \
           $s.Description = 'DSX-FOSS DualSense Controller Manager'; $s.Save() }}",
        exe = ps_quote(&target_exe.to_string_lossy())
    );
    run_powershell(&script);
}

fn remove_shortcuts() {
    let script = "foreach ($dir in [Environment]::GetFolderPath('CommonPrograms'), [Environment]::GetFolderPath('CommonDesktopDirectory')) { \
                  Remove-Item -LiteralPath (Join-Path $dir 'DSX-FOSS.lnk') -Force -ErrorAction SilentlyContinue }";
    run_powershell(script);
}

fn register_uninstaller(target_dir: &Path, target_exe: &Path) {
    unsafe {
        let mut hkey = ptr::null_mut();
        if RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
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
    match fs::metadata(system32("Tasks").join(APP_NAME)) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        // The Tasks folder is admin-only; ask the Task Scheduler instead.
        Err(_) => run_hidden("schtasks.exe", &["/Query", "/TN", APP_NAME]) == Some(0),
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

fn create_logon_task(exe: &Path) -> Result<(), String> {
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
    let result = run_hidden("schtasks.exe", &["/Create", "/TN", APP_NAME, "/XML", &path.to_string_lossy(), "/F"]);
    let _ = fs::remove_file(&path);
    if result == Some(0) {
        Ok(())
    } else {
        Err("Task Scheduler refused the sign-in task.".into())
    }
}

/// Turns sign-in autostart on or off. Prefers the elevated scheduled task; falls back to `Run`.
pub fn set_autostart(enable: bool) -> Result<(), String> {
    if enable {
        if env::current_exe().is_ok_and(|exe| create_logon_task(&exe).is_ok()) {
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
