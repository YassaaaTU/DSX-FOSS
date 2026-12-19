//! Out-of-process crash watchdog (`--watchdog <parent_pid>`).
//! Ensures that if `dsx-foss.exe` crashes or is killed via Task Manager (`TerminateProcess`),
//! HidHide is immediately uncloaked so the physical DualSense controller is never left inaccessible.

use crate::hidhide::HidHideClient;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE,
    PROCESS_SYNCHRONIZE,
};

/// Spawns a background `--watchdog <current_pid>` companion process that blocks at 0% CPU
/// on the parent process handle and uncloaks HidHide if the parent terminates unexpectedly.
pub fn spawn_crash_watchdog() {
    if let Ok(exe) = std::env::current_exe() {
        let pid = unsafe { GetCurrentProcessId() };
        let _ = Command::new(exe)
            .arg("--watchdog")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

/// Entrypoint for `--watchdog <parent_pid>`.
pub fn run_watchdog_wait(parent_pid: u32) {
    let h_parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid) };
    if !h_parent.is_null() && h_parent != INVALID_HANDLE_VALUE {
        unsafe {
            WaitForSingleObject(h_parent, INFINITE);
            CloseHandle(h_parent);
        }
    }

    // Parent process has exited or crashed -> guarantee DualSense is uncloaked in HidHide
    let _ = HidHideClient::clear_session_blacklist();
    let _ = HidHideClient::set_active(false);
}
