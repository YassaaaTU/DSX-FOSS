//! Out-of-process crash watchdog (`--watchdog <parent_pid>`).
//!
//! If `dsx-foss.exe` crashes or is killed from Task Manager, it cannot uncloak the controller itself.
//! A tiny companion process blocks (0% CPU) on the parent's process handle and, if the parent ended
//! abnormally, switches HidHide off so the physical DualSense never stays hidden, and resumes whatever
//! was paused for PS Remote Play.

use crate::hidhide::HidHideClient;
use crate::remote_play;
use crate::win::Handle;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetExitCodeProcess, OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

/// Spawns `dsx-foss.exe --watchdog <current_pid>`.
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

/// Entry point for `--watchdog <parent_pid>`.
pub fn run_watchdog_wait(parent_pid: u32) {
    let parent = Handle::new(unsafe {
        OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, parent_pid)
    });
    let clean_exit = parent.is_some_and(|p| unsafe {
        WaitForSingleObject(p.raw(), INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(p.raw(), &mut code) != 0 && code == 0
    });

    // A clean exit already released HidHide (and restored its previous state); don't override that.
    if !clean_exit {
        let _ = HidHideClient::clear_session_blacklist();
        let _ = HidHideClient::set_active(false);
        // Drivers paused for PS Remote Play have to stay off until it closes.
        while remote_play::is_remote_play_running() {
            std::thread::sleep(Duration::from_secs(2));
        }
        remote_play::resume();
    }
}
