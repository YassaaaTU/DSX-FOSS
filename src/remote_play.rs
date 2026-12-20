//! Automatic & manual PS Remote Play coexistence.
//!
//! Sony PS Remote Play v9.0+ ("Theia" anti-tamper) intentionally crashes (`0xc0000005` / "Badware ViGemBus")
//! when `ViGEmBus` or `nssvpd` is active, and requires direct uncloaked access to the physical DualSense.
//! This module detects `RemotePlay.exe`, releases open `\\.\ViGEmBus` handles (`Parsec`,
//! `Nefarius VirtualPad Driver Service`), disables the virtual gamepad buses via `pnputil.exe`,
//! uncloaks HidHide, and restores everything when PS Remote Play exits.

use crate::hidhide::HidHideClient;
use crate::pnp::DevInfoSet;
use crate::win::{from_wide, wide, Handle};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{mem, ptr};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, SetupDiGetDeviceRegistryPropertyW, CM_PROB_DISABLED, CR_SUCCESS,
    DIGCF_ALLCLASSES, DN_NEED_RESTART, DN_STARTED, SPDRP_SERVICE,
};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_SERVICE_DOES_NOT_EXIST};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, GetServiceKeyNameW, OpenSCManagerW, OpenServiceW,
    QueryServiceStatus, StartServiceW, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_CONTROL_STOP,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, SERVICE_STOP,
    SERVICE_STOPPED,
};
use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, CREATE_NO_WINDOW, PROCESS_TERMINATE};

#[derive(Debug, Clone)]
pub struct VirtualBusDevice {
    pub instance_id: String,
    pub service: String,
    pub is_started: bool,
    pub needs_reboot: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RemotePlaySuspension {
    pub disabled_bus_ids: Vec<String>,
    pub stopped_services: Vec<String>,
    pub reboot_required: bool,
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

/// Checks whether Sony `RemotePlay.exe` is currently running.
pub fn is_remote_play_running() -> bool {
    !find_processes("RemotePlay.exe").is_empty()
}

fn kill_processes(exe: &str) {
    for pid in find_processes(exe) {
        if let Some(process) = Handle::new(unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) }) {
            unsafe { TerminateProcess(process.raw(), 1) };
        }
    }
}

/// Discovers all installed ViGEmBus (`vigembus`) and ViGEm G2 (`nssvpd`) virtual bus devices,
/// including disabled nodes. Both are root-enumerated, so only `ROOT\...` nodes are scanned
/// instead of every device ever installed on the PC.
pub fn find_virtual_gamepad_bus_devices() -> Vec<VirtualBusDevice> {
    let Some(set) = DevInfoSet::new(None, Some("ROOT"), DIGCF_ALLCLASSES) else {
        return Vec::new();
    };
    set.devices()
        .filter_map(|dev| {
            let mut svc = [0u16; 128];
            let ok = unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    set.raw(),
                    &dev,
                    SPDRP_SERVICE,
                    ptr::null_mut(),
                    svc.as_mut_ptr() as *mut u8,
                    mem::size_of_val(&svc) as u32,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return None;
            }
            let service = from_wide(&svc);
            if !service.eq_ignore_ascii_case("vigembus") && !service.eq_ignore_ascii_case("nssvpd") {
                return None;
            }
            let instance_id = set.instance_id(&dev)?;
            let (mut status, mut problem) = (0u32, 0u32);
            let cr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dev.DevInst, 0) };
            let (is_started, needs_reboot) = if cr == CR_SUCCESS {
                (status & DN_STARTED != 0 && problem != CM_PROB_DISABLED, status & DN_NEED_RESTART != 0)
            } else {
                (false, false)
            };
            Some(VirtualBusDevice { instance_id, service, is_started, needs_reboot })
        })
        .collect()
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

fn service_state(svc: &ScHandle) -> Option<u32> {
    let mut status: SERVICE_STATUS = unsafe { mem::zeroed() };
    (unsafe { QueryServiceStatus(svc.0, &mut status) } != 0).then_some(status.dwCurrentState)
}

fn is_service_running(name: &str) -> bool {
    open_service(name, SERVICE_QUERY_STATUS).and_then(|s| service_state(&s)) == Some(SERVICE_RUNNING)
}

/// Requests a stop and waits (up to 3 s) until the service has released its handles.
fn stop_service_quiet(name: &str) {
    let Some(svc) = open_service(name, SERVICE_STOP | SERVICE_QUERY_STATUS) else { return };
    let mut status: SERVICE_STATUS = unsafe { mem::zeroed() };
    unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) };
    let deadline = Instant::now() + Duration::from_secs(3);
    while service_state(&svc).is_some_and(|s| s != SERVICE_STOPPED) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn start_service_quiet(name: &str) {
    if let Some(svc) = open_service(name, SERVICE_START) {
        unsafe { StartServiceW(svc.0, 0, ptr::null()) };
    }
}

/// Runs `pnputil.exe <action> <instance_id>` without a console window; returns its exit code.
pub fn run_pnputil(action: &str, instance_id: &str) -> i32 {
    Command::new("pnputil.exe")
        .args([action, instance_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .ok()
        .and_then(|s| s.code())
        .unwrap_or(-1)
}

/// Uncloaks HidHide, stops services holding open `\\.\ViGEmBus` handles (`Parsec`,
/// `Nefarius VirtualPad Driver Service`), and disables virtual gamepad buses so Sony PS Remote Play
/// will not crash and can use the physical DualSense directly.
pub fn suspend_virtual_gamepads_for_remote_play() -> RemotePlaySuspension {
    let _ = HidHideClient::clear_session_blacklist();
    let _ = HidHideClient::set_active(false);

    let mut suspension = RemotePlaySuspension::default();

    for svc in ["Parsec", "Nefarius VirtualPad Driver Service"] {
        if is_service_running(svc) {
            suspension.stopped_services.push(svc.to_string());
            stop_service_quiet(svc);
            if svc == "Parsec" {
                kill_processes("parsecd.exe");
            }
        }
    }

    for dev in find_virtual_gamepad_bus_devices() {
        if !dev.is_started && !dev.needs_reboot {
            continue;
        }
        if dev.is_started {
            suspension.disabled_bus_ids.push(dev.instance_id.clone());
        }
        if dev.needs_reboot {
            let _ = run_pnputil("/enable-device", &dev.instance_id);
            std::thread::sleep(Duration::from_millis(150));
        }
        let code = run_pnputil("/disable-device", &dev.instance_id);
        let still_started = find_virtual_gamepad_bus_devices()
            .into_iter()
            .any(|d| d.instance_id.eq_ignore_ascii_case(&dev.instance_id) && d.is_started);

        // 3010 = "reboot required": a handle was still open. Bounce once more now that it's released.
        if code == 3010 || still_started {
            let _ = run_pnputil("/enable-device", &dev.instance_id);
            std::thread::sleep(Duration::from_millis(150));
            let _ = run_pnputil("/disable-device", &dev.instance_id);
        }
    }

    suspension.reboot_required = find_virtual_gamepad_bus_devices()
        .iter()
        .any(|d| d.is_started || d.needs_reboot);
    suspension
}

/// Re-enables previously suspended virtual gamepad buses and restarts any stopped services.
pub fn restore_virtual_gamepads(suspension: &RemotePlaySuspension) {
    for id in &suspension.disabled_bus_ids {
        let _ = run_pnputil("/enable-device", id);
    }
    ensure_vigembus_enabled();
    std::thread::sleep(Duration::from_millis(250));

    for svc in &suspension.stopped_services {
        start_service_quiet(svc);
    }
}

/// Ensures any installed `ViGEmBus` device node is enabled. Returns `true` if any node was enabled.
pub fn ensure_vigembus_enabled() -> bool {
    let mut enabled_any = false;
    for dev in find_virtual_gamepad_bus_devices() {
        if dev.service.eq_ignore_ascii_case("vigembus")
            && !dev.is_started
            && run_pnputil("/enable-device", &dev.instance_id) == 0
        {
            enabled_any = true;
        }
    }
    if enabled_any {
        std::thread::sleep(Duration::from_millis(250));
    }
    enabled_any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_virtual_gamepad_bus_devices_readonly() {
        for d in find_virtual_gamepad_bus_devices() {
            assert!(
                d.service.eq_ignore_ascii_case("vigembus") || d.service.eq_ignore_ascii_case("nssvpd"),
                "Unexpected service returned: {}",
                d.service
            );
            assert!(d.instance_id.to_ascii_uppercase().starts_with("ROOT\\"));
        }
    }

    #[test]
    fn test_process_lookup_is_case_insensitive() {
        let me = std::env::current_exe().unwrap();
        let name = me.file_name().unwrap().to_string_lossy().to_ascii_uppercase();
        assert!(find_processes(&name).contains(&std::process::id()));
        assert!(find_processes("definitely-not-running-dsx.exe").is_empty());
        let _ = is_remote_play_running();
        assert!(!is_service_running("definitely-not-a-service-dsx"));
    }
}
