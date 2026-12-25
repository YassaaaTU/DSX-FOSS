//! PS Remote Play coexistence.
//!
//! PS Remote Play 9 and later closes itself (`0xc0000005`, "Badware ViGemBus") while `ViGEmBus` or
//! ViGEm G2 is running, and it needs the physical DualSense to itself. [`pause`] makes room for it and
//! [`resume`] undoes that.

use crate::hidhide::HidHideClient;
use crate::vigem::{BusNode, NodeState};
use crate::win::{data_dir, is_elevated, wide, Handle};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{mem, ptr};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_SERVICE_DOES_NOT_EXIST};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, GetServiceKeyNameW, OpenSCManagerW, OpenServiceW,
    QueryServiceStatus, StartServiceW, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_CONTROL_STOP,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOP_PENDING,
};
use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

/// Services that keep ViGEmBus open. Both start with Windows.
const BUS_SERVICES: [&str; 2] = ["Parsec", "Nefarius VirtualPad Driver Service"];

/// Uncloaks the DualSense, stops the services that use ViGEmBus and pauses the virtual gamepad buses.
/// Returns `false` if a game or another app keeps one of them busy; call it again to retry.
pub fn pause() -> bool {
    HidHideClient::clear_session_blacklist();
    let _ = HidHideClient::set_active(false);
    if !is_elevated() {
        return false;
    }
    for name in BUS_SERVICES {
        // The Parsec service starts parsecd.exe in the user's session, and does so again when it resumes.
        if stop_service(name) && name == "Parsec" {
            kill_processes("parsecd.exe");
        }
    }
    let mut paused = true;
    for bus in BusNode::all() {
        paused &= bus.state != NodeState::Running || bus.pause();
    }
    paused
}

/// Switches everything back on, also what a crash or an older version left off.
pub fn resume() {
    if !is_elevated() {
        return;
    }
    for bus in BusNode::all() {
        // DSX-FOSS can't work without ViGEmBus. A G2 bus that the user disabled stays disabled. `Failed` can
        // be a pause that Windows is still working on, after a crash.
        if bus.state != NodeState::Running && (bus.is_vigembus || bus.state != NodeState::Disabled) {
            bus.enable();
        }
    }
    let Some(file) = stopped_services_file() else { return };
    if let Ok(names) = fs::read_to_string(&file) {
        for name in BUS_SERVICES.into_iter().filter(|name| names.lines().any(|line| line == *name)) {
            start_service(name);
        }
        let _ = fs::remove_file(file);
    }
}

/// Lists the services that [`pause`] stopped, one per line. It's a file so that a crash can't leave them
/// stopped.
fn stopped_services_file() -> Option<PathBuf> {
    data_dir().map(|dir| dir.join("stopped-services.txt"))
}

/// Checks whether Sony `RemotePlay.exe` is currently running.
pub fn is_remote_play_running() -> bool {
    !find_processes("RemotePlay.exe").is_empty()
}

/// PIDs of running processes whose image name equals `exe` (ASCII, case-insensitive).
/// Allocation-free unless a match is found.
fn find_processes(exe: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    let Some(snapshot) = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return pids;
    };
    let mut entry: PROCESSENTRY32W = unsafe { mem::zeroed() };
    entry.dwSize = mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut ok = unsafe { Process32FirstW(snapshot.raw(), &mut entry) };
    while ok != 0 {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let name = &entry.szExeFile[..len];
        if name.len() == exe.len()
            && name.iter().zip(exe.bytes()).all(|(&w, b)| w < 128 && (w as u8).eq_ignore_ascii_case(&b))
        {
            pids.push(entry.th32ProcessID);
        }
        ok = unsafe { Process32NextW(snapshot.raw(), &mut entry) };
    }
    pids
}

fn kill_processes(exe: &str) {
    for pid in find_processes(exe) {
        if let Some(process) = Handle::new(unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) }) {
            unsafe { TerminateProcess(process.raw(), 1) };
        }
    }
}

/// Service Control Manager handle, closed on drop.
struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

/// Opens a service by key name or display name (e.g. "Nefarius VirtualPad Driver Service").
fn open_service(name: &str, access: u32) -> Option<ScHandle> {
    let scm = ScHandle(unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) });
    if scm.0.is_null() {
        return None;
    }
    let svc = unsafe { OpenServiceW(scm.0, wide(name).as_ptr(), access) };
    if !svc.is_null() {
        return Some(ScHandle(svc));
    }
    if unsafe { GetLastError() } != ERROR_SERVICE_DOES_NOT_EXIST {
        return None;
    }
    let mut key = [0u16; 257];
    let mut len = key.len() as u32;
    if unsafe { GetServiceKeyNameW(scm.0, wide(name).as_ptr(), key.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    let svc = unsafe { OpenServiceW(scm.0, key.as_ptr(), access) };
    (!svc.is_null()).then_some(ScHandle(svc))
}

fn is_in_state(svc: &ScHandle, state: u32) -> bool {
    let mut status: SERVICE_STATUS = unsafe { mem::zeroed() };
    unsafe { QueryServiceStatus(svc.0, &mut status) != 0 && status.dwCurrentState == state }
}

/// Asks a running service to stop, noting it for [`resume`] first. Returns `false` if it wasn't running.
fn stop_service(name: &str) -> bool {
    let Some(svc) = open_service(name, SERVICE_STOP | SERVICE_QUERY_STATUS) else { return false };
    if !is_in_state(&svc, SERVICE_RUNNING) {
        return false;
    }
    if let Some(file) = stopped_services_file() {
        let _ = OpenOptions::new().create(true).append(true).open(file).and_then(|mut f| writeln!(f, "{name}"));
    }
    let mut status: SERVICE_STATUS = unsafe { mem::zeroed() };
    unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) };
    true
}

fn start_service(name: &str) {
    let Some(svc) = open_service(name, SERVICE_START | SERVICE_QUERY_STATUS) else { return };
    // If PS Remote Play closed right after it started, the service may still be stopping.
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_in_state(&svc, SERVICE_STOP_PENDING) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe { StartServiceW(svc.0, 0, ptr::null()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_lookup_is_case_insensitive() {
        let me = std::env::current_exe().unwrap();
        let name = me.file_name().unwrap().to_string_lossy().to_ascii_uppercase();
        assert!(find_processes(&name).contains(&std::process::id()));
        assert!(find_processes("definitely-not-running-dsx.exe").is_empty());
        let _ = is_remote_play_running();
    }

    #[test]
    fn test_service_lookup() {
        assert!(open_service("RpcSs", SERVICE_QUERY_STATUS).is_some_and(|svc| is_in_state(&svc, SERVICE_RUNNING))); // always runs
        assert!(open_service("definitely-not-a-service-dsx", SERVICE_QUERY_STATUS).is_none());
    }
}
