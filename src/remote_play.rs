//! Automatic & manual PS Remote Play coexistence.
//!
//! Sony PS Remote Play v9.0+ ("Theia" anti-tamper) intentionally crashes (`0xc0000005` / "Badware ViGemBus")
//! when `ViGEmBus` or `nssvpd` is active, and requires direct uncloaked access to the physical DualSense.
//! This module detects `RemotePlay.exe`, cleanly releases open `\\.\ViGEmBus` handles (such as `Parsec` and
//! `Nefarius VirtualPad Driver Service`), disables virtual gamepad buses via `pnputil.exe`, uncloaks
//! HidHide, and restores everything cleanly when PS Remote Play exits.

use crate::hidhide::HidHideClient;
use std::mem;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW,
    CM_PROB_DISABLED, CR_SUCCESS, DIGCF_ALLCLASSES, DN_NEED_RESTART, DN_STARTED, SPDRP_SERVICE,
    SP_DEVINFO_DATA,
};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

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

/// Checks whether Sony `RemotePlay.exe` is currently running using a lightweight ToolHelp snapshot.
pub fn is_remote_play_running() -> bool {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return false;
    }

    let mut entry: PROCESSENTRY32W = unsafe { mem::zeroed() };
    entry.dwSize = mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut found = false;
    let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
    while ok != 0 {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        if name.eq_ignore_ascii_case("remoteplay.exe") {
            found = true;
            break;
        }
        ok = unsafe { Process32NextW(snapshot, &mut entry) };
    }

    unsafe {
        CloseHandle(snapshot);
    }
    found
}

/// Discovers all installed ViGEmBus (`vigembus`) and ViGEm G2 (`nssvpd`) virtual bus devices,
/// including currently disabled nodes.
pub fn find_virtual_gamepad_bus_devices() -> Vec<VirtualBusDevice> {
    let mut devices = Vec::new();
    let dev_info =
        unsafe { SetupDiGetClassDevsW(ptr::null(), ptr::null(), ptr::null_mut(), DIGCF_ALLCLASSES) };
    if dev_info == INVALID_HANDLE_VALUE as isize {
        return devices;
    }

    let mut index = 0u32;
    loop {
        let mut devinfo_data: SP_DEVINFO_DATA = unsafe { mem::zeroed() };
        devinfo_data.cbSize = mem::size_of::<SP_DEVINFO_DATA>() as u32;
        if unsafe { SetupDiEnumDeviceInfo(dev_info, index, &mut devinfo_data) } == 0 {
            break;
        }
        index += 1;

        let mut svc_buf = [0u8; 256];
        let mut req_size = 0u32;
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                dev_info,
                &devinfo_data,
                SPDRP_SERVICE,
                ptr::null_mut(),
                svc_buf.as_mut_ptr(),
                svc_buf.len() as u32,
                &mut req_size,
            )
        };
        if ok == 0 {
            continue;
        }

        let byte_len = (req_size as usize).min(svc_buf.len());
        let wide: Vec<u16> = svc_buf[..byte_len]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let svc_end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let service = String::from_utf16_lossy(&wide[..svc_end]);

        if !service.eq_ignore_ascii_case("vigembus") && !service.eq_ignore_ascii_case("nssvpd") {
            continue;
        }

        let mut inst_buf = [0u16; 512];
        if unsafe {
            SetupDiGetDeviceInstanceIdW(
                dev_info,
                &devinfo_data,
                inst_buf.as_mut_ptr(),
                inst_buf.len() as u32,
                ptr::null_mut(),
            )
        } == 0
        {
            continue;
        }
        let inst_end = inst_buf.iter().position(|&c| c == 0).unwrap_or(0);
        let instance_id = String::from_utf16_lossy(&inst_buf[..inst_end]);

        let mut status: u32 = 0;
        let mut problem: u32 = 0;
        let cr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, devinfo_data.DevInst, 0) };
        let (is_started, needs_reboot) = if cr == CR_SUCCESS {
            (
                (status & DN_STARTED) != 0 && problem != CM_PROB_DISABLED,
                (status & DN_NEED_RESTART) != 0,
            )
        } else {
            (false, false)
        };

        devices.push(VirtualBusDevice {
            instance_id,
            service,
            is_started,
            needs_reboot,
        });
    }

    unsafe {
        SetupDiDestroyDeviceInfoList(dev_info);
    }
    devices
}

fn is_service_running(service_name: &str) -> bool {
    let Ok(out) = Command::new("sc.exe")
        .args(["query", service_name])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout.contains("RUNNING")
}

fn stop_service_quiet(service_name: &str) {
    let _ = Command::new("sc.exe")
        .args(["stop", service_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

pub fn start_service_quiet(service_name: &str) {
    let _ = Command::new("sc.exe")
        .args(["start", service_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn kill_process_quiet(exe_name: &str) {
    let _ = Command::new("taskkill.exe")
        .args(["/F", "/IM", exe_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn run_pnputil(action: &str, instance_id: &str) -> i32 {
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
                kill_process_quiet("parsecd.exe");
            }
        }
    }

    if !suspension.stopped_services.is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(400));
    }

    let initial_devices = find_virtual_gamepad_bus_devices();
    for dev in initial_devices {
        if dev.is_started || dev.needs_reboot {
            if dev.is_started {
                suspension.disabled_bus_ids.push(dev.instance_id.clone());
            }
            if dev.needs_reboot {
                let _ = run_pnputil("/enable-device", &dev.instance_id);
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            let code = run_pnputil("/disable-device", &dev.instance_id);
            let still_started = find_virtual_gamepad_bus_devices()
                .into_iter()
                .any(|d| d.instance_id.eq_ignore_ascii_case(&dev.instance_id) && d.is_started);

            if code == 3010 || still_started {
                let _ = run_pnputil("/enable-device", &dev.instance_id);
                std::thread::sleep(std::time::Duration::from_millis(150));
                let _ = run_pnputil("/disable-device", &dev.instance_id);
            }
        }
    }

    let final_devices = find_virtual_gamepad_bus_devices();
    suspension.reboot_required = final_devices
        .iter()
        .any(|d| d.is_started || d.needs_reboot);

    suspension
}

/// Re-enables previously suspended virtual gamepad buses and restarts any stopped services.
pub fn restore_virtual_gamepads(suspension: &RemotePlaySuspension) {
    for id in &suspension.disabled_bus_ids {
        let _ = run_pnputil("/enable-device", id);
    }
    let _ = ensure_vigembus_enabled();
    std::thread::sleep(std::time::Duration::from_millis(250));

    for svc in &suspension.stopped_services {
        start_service_quiet(svc);
    }
}

/// Ensures any installed `ViGEmBus` device node is enabled. Returns `true` if any node was enabled.
pub fn ensure_vigembus_enabled() -> bool {
    let mut enabled_any = false;
    for dev in find_virtual_gamepad_bus_devices() {
        if dev.service.eq_ignore_ascii_case("vigembus") && !dev.is_started {
            if run_pnputil("/enable-device", &dev.instance_id) == 0 {
                enabled_any = true;
            }
        }
    }
    if enabled_any {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    enabled_any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_virtual_gamepad_bus_devices_readonly() {
        let devs = find_virtual_gamepad_bus_devices();
        for d in &devs {
            assert!(
                d.service.eq_ignore_ascii_case("vigembus")
                    || d.service.eq_ignore_ascii_case("nssvpd"),
                "Unexpected service returned: {}",
                d.service
            );
            assert!(!d.instance_id.is_empty());
        }
    }

    #[test]
    fn test_remote_play_process_check_does_not_panic() {
        let _ = is_remote_play_running();
    }
}
