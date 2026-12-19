//! Plug-and-Play (PnP) DualSense discovery, Parsec/ViGEm loopback filtering,
//! and automatic Steam handle eviction (`ERROR_SHARING_VIOLATION` + `DICS_PROPCHANGE` soft device restart).

use crate::dualsense::TransportType;
use crate::hidhide::HidHideClient;
use std::ffi::c_void;
use std::mem;
use std::ptr;
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CM_Locate_DevNodeW, CM_Query_And_Remove_SubTreeW,
    CM_Reenumerate_DevNode, CM_Setup_DevNode, SetupDiCallClassInstaller,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiSetClassInstallParamsW, CM_REMOVE_NO_RESTART, CM_SETUP_DEVNODE_READY,
    CM_SETUP_DEVNODE_RESET, CR_SUCCESS, DICS_FLAG_GLOBAL, DICS_PROPCHANGE, DIF_PROPERTYCHANGE,
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_CLASSINSTALL_HEADER, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{HidD_GetFeature, HidD_GetHidGuid};
use windows_sys::Win32::Foundation::{
    GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};

#[derive(Debug, Clone)]
pub struct DiscoveredDualSense {
    pub device_path: String,
    pub instance_id: String,
    pub parent_instance_id: String,
    pub is_edge: bool,
    pub transport_hint: TransportType,
}

impl DiscoveredDualSense {
    /// Checks whether an Instance ID belongs to a physical Sony DualSense (`054C:0CE6`)
    /// or DualSense Edge (`054C:0DF2`) and is NOT a virtual ViGEmBus or Parsec device.
    pub fn matches_dualsense_instance(instance_id: &str, parent_id: &str) -> Option<(bool, TransportType)> {
        let up = instance_id.to_ascii_uppercase();
        let parent_up = parent_id.to_ascii_uppercase();

        // 1. Parsec & ViGEmBus Loopback Protection:
        // Never bind to or cloak a virtual controller spawned by ViGEmBus or Parsec!
        if up.contains("VIGEM")
            || up.contains("PARSEC")
            || parent_up.contains("VIGEM")
            || parent_up.contains("PARSEC")
            || parent_up.starts_with("ROOT\\")
        {
            return None;
        }

        // 2. Match Sony Vendor ID (USB uses VID_054C, Windows Bluetooth uses VID&0002054C)
        let is_sony = up.contains("VID_054C") || up.contains("VID&0002054C");
        if !is_sony {
            return None;
        }

        // 3. Match DualSense (0CE6) or DualSense Edge (0DF2)
        let is_standard = up.contains("PID_0CE6") || up.contains("PID&0CE6");
        let is_edge = up.contains("PID_0DF2") || up.contains("PID&0DF2");
        if !is_standard && !is_edge {
            return None;
        }

        // Ignore secondary sub-collections if Windows splits consumer/vendor collections
        if up.contains("&COL02") || up.contains("&COL03") {
            return None;
        }

        let transport = if up.contains("BTHENUM")
            || up.contains("{00001124-")
            || parent_up.contains("BTHENUM")
        {
            TransportType::Bluetooth
        } else {
            TransportType::Usb
        };

        Some((is_edge, transport))
    }
}

/// Scans Windows SetupAPI for all connected physical Sony DualSense controllers.
pub fn enumerate_dualsense_devices() -> Vec<DiscoveredDualSense> {
    let mut results = Vec::new();
    let mut hid_guid: GUID = unsafe { mem::zeroed() };
    unsafe {
        HidD_GetHidGuid(&mut hid_guid);
    }

    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            &hid_guid,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if dev_info == INVALID_HANDLE_VALUE as isize {
        return results;
    }

    let mut index = 0u32;
    loop {
        let mut iface_data: SP_DEVICE_INTERFACE_DATA = unsafe { mem::zeroed() };
        iface_data.cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;

        let ok = unsafe {
            SetupDiEnumDeviceInterfaces(dev_info, ptr::null(), &hid_guid, index, &mut iface_data)
        };
        if ok == 0 {
            break;
        }
        index += 1;

        let mut required_size = 0u32;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                ptr::null_mut(),
                0,
                &mut required_size,
                ptr::null_mut(),
            );
        }
        if required_size < 8 {
            continue;
        }

        let mut detail_buf = vec![0u8; required_size as usize];
        let detail_ptr = detail_buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        let mut devinfo_data: SP_DEVINFO_DATA = unsafe { mem::zeroed() };
        devinfo_data.cbSize = mem::size_of::<SP_DEVINFO_DATA>() as u32;

        unsafe {
            (*detail_ptr).cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }

        let ok = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                detail_ptr,
                required_size,
                ptr::null_mut(),
                &mut devinfo_data,
            )
        };
        if ok == 0 {
            continue;
        }

        let path_u16_slice = unsafe {
            std::slice::from_raw_parts(
                ptr::addr_of!((*detail_ptr).DevicePath) as *const u16,
                ((required_size as usize) - 4) / 2,
            )
        };
        let end = path_u16_slice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(path_u16_slice.len());
        let device_path = String::from_utf16_lossy(&path_u16_slice[..end]);

        // Query Device Instance ID (e.g. HID\VID_054C&PID_0CE6&MI_03\...)
        let mut inst_buf = [0u16; 512];
        let mut inst_req = 0u32;
        let ok = unsafe {
            SetupDiGetDeviceInstanceIdW(
                dev_info,
                &devinfo_data,
                inst_buf.as_mut_ptr(),
                inst_buf.len() as u32,
                &mut inst_req,
            )
        };
        if ok == 0 {
            continue;
        }
        let inst_end = inst_buf.iter().position(|&c| c == 0).unwrap_or(0);
        let instance_id = String::from_utf16_lossy(&inst_buf[..inst_end]);

        // Query Parent Device Instance ID via CfgMgr32 (to filter out ViGEmBus / Parsec)
        let parent_instance_id = get_parent_instance_id(devinfo_data.DevInst).unwrap_or_default();

        if let Some((is_edge, transport_hint)) =
            DiscoveredDualSense::matches_dualsense_instance(&instance_id, &parent_instance_id)
        {
            results.push(DiscoveredDualSense {
                device_path,
                instance_id,
                parent_instance_id,
                is_edge,
                transport_hint,
            });
        }
    }

    unsafe {
        SetupDiDestroyDeviceInfoList(dev_info);
    }

    // Prioritize USB Wired over Bluetooth Wireless when both exist simultaneously
    results.sort_by_key(|d| match d.transport_hint {
        TransportType::Usb => 0,
        TransportType::Bluetooth => 1,
    });

    results
}

/// Returns ALL known physical DualSense `HID\...` Instance IDs registered on this PC
/// (both currently connected AND previously connected USB ports / Bluetooth pairings).
/// Pre-cloaking all known instance IDs in HidHide ensures that when the user plugs in USB
/// or switches to Bluetooth while Chrome (`Gamepad Tester`) or Steam is open, HidHide blocks
/// Chrome/Steam at `0.0ms` on PnP arrival before they can open a handle!
pub fn enumerate_all_known_dualsense_instance_ids() -> Vec<String> {
    let mut ids = Vec::new();
    let mut hid_guid: GUID = unsafe { mem::zeroed() };
    unsafe {
        HidD_GetHidGuid(&mut hid_guid);
    }

    // Omit DIGCF_PRESENT so we get every USB port & Bluetooth pairing ever used by DualSense
    let dev_info = unsafe {
        SetupDiGetClassDevsW(&hid_guid, ptr::null(), ptr::null_mut(), DIGCF_DEVICEINTERFACE)
    };
    if dev_info == INVALID_HANDLE_VALUE as isize {
        return ids;
    }

    let mut index = 0u32;
    loop {
        let mut devinfo_data: SP_DEVINFO_DATA = unsafe { mem::zeroed() };
        devinfo_data.cbSize = mem::size_of::<SP_DEVINFO_DATA>() as u32;
        if unsafe { SetupDiEnumDeviceInfo(dev_info, index, &mut devinfo_data) } == 0 {
            break;
        }
        index += 1;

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
        let end = inst_buf.iter().position(|&c| c == 0).unwrap_or(0);
        let instance_id = String::from_utf16_lossy(&inst_buf[..end]);
        let parent_id = get_parent_instance_id(devinfo_data.DevInst).unwrap_or_default();

        if DiscoveredDualSense::matches_dualsense_instance(&instance_id, &parent_id).is_some() {
            let up = instance_id.to_uppercase();
            if !ids.iter().any(|existing: &String| existing.eq_ignore_ascii_case(&up)) {
                ids.push(up);
            }
        }
    }

    unsafe {
        SetupDiDestroyDeviceInfoList(dev_info);
    }
    ids
}

fn get_parent_instance_id(dev_inst: u32) -> Option<String> {
    let mut parent_inst: u32 = 0;
    let cr = unsafe { CM_Get_Parent(&mut parent_inst, dev_inst, 0) };
    if cr != CR_SUCCESS {
        return None;
    }
    let mut buf = [0u16; 512];
    let cr = unsafe { CM_Get_Device_IDW(parent_inst, buf.as_mut_ptr(), buf.len() as u32, 0) };
    if cr != CR_SUCCESS {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// Programmatically disconnects and reconnects the HID device node (`DICS_PROPCHANGE` + `pnputil` + `CfgMgr32`).
///
/// When Steam or a browser (`Gamepad Tester`) was started BEFORE `DSX-FOSS`, it already holds an open
/// kernel `HANDLE` to the DualSense. Because HidHide only intercepts `CreateFileW` (`OnDeviceFileCreate`),
/// we bounce the device node AFTER enabling HidHide so Windows tears down the existing handle.
/// When the device comes back up ~150ms later, HidHide blocks Steam/Chrome's reconnect with `STATUS_ACCESS_DENIED`!
pub fn restart_hid_device_node(target_instance_id: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let mut bounced = false;
    let mut hid_guid: GUID = unsafe { mem::zeroed() };
    unsafe {
        HidD_GetHidGuid(&mut hid_guid);
    }

    let dev_info = unsafe {
        SetupDiGetClassDevsW(&hid_guid, ptr::null(), ptr::null_mut(), DIGCF_PRESENT)
    };
    if dev_info != INVALID_HANDLE_VALUE as isize {
        let mut index = 0u32;
        loop {
            let mut devinfo_data: SP_DEVINFO_DATA = unsafe { mem::zeroed() };
            devinfo_data.cbSize = mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if unsafe { SetupDiEnumDeviceInfo(dev_info, index, &mut devinfo_data) } == 0 {
                break;
            }
            index += 1;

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
            let end = inst_buf.iter().position(|&c| c == 0).unwrap_or(0);
            let inst_str = String::from_utf16_lossy(&inst_buf[..end]);

            if inst_str.eq_ignore_ascii_case(target_instance_id) {
                let mut prop_change = SP_PROPCHANGE_PARAMS {
                    ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                        cbSize: mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                        InstallFunction: DIF_PROPERTYCHANGE,
                    },
                    StateChange: DICS_PROPCHANGE,
                    Scope: DICS_FLAG_GLOBAL,
                    HwProfile: 0,
                };

                let set_ok = unsafe {
                    SetupDiSetClassInstallParamsW(
                        dev_info,
                        &devinfo_data,
                        &mut prop_change.ClassInstallHeader,
                        mem::size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                    )
                };
                if set_ok != 0 {
                    let call_ok = unsafe {
                        SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, dev_info, &devinfo_data)
                    };
                    if call_ok != 0 {
                        bounced = true;
                    }
                }
            }
        }
        unsafe {
            SetupDiDestroyDeviceInfoList(dev_info);
        }
    }

    if !bounced {
        // Fallback 1: pnputil.exe /restart-device "<instance_id>"
        if let Ok(status) = Command::new("pnputil.exe")
            .args(["/restart-device", target_instance_id])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            if status.success() {
                bounced = true;
            }
        }
    }

    if !bounced {
        // Fallback 2: CfgMgr32 DevNode reset
        let mut inst_w: Vec<u16> = target_instance_id.encode_utf16().collect();
        inst_w.push(0);
        let mut dev_inst: u32 = 0;
        let cr = unsafe { CM_Locate_DevNodeW(&mut dev_inst, inst_w.as_ptr(), 0) };
        if cr == CR_SUCCESS {
            unsafe {
                let _ = CM_Query_And_Remove_SubTreeW(
                    dev_inst,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    0,
                    CM_REMOVE_NO_RESTART,
                );
                let _ = CM_Setup_DevNode(dev_inst, CM_SETUP_DEVNODE_RESET);
                let _ = CM_Setup_DevNode(dev_inst, CM_SETUP_DEVNODE_READY);
                let _ = CM_Reenumerate_DevNode(dev_inst, 0);
            }
        }
    }

    Ok(())
}

/// Synchronizes all known physical DualSense Instance IDs (USB + Bluetooth) into HidHide's blacklist.
pub fn sync_all_dualsense_to_hidhide_blacklist() -> Vec<String> {
    let mut all_ids = enumerate_all_known_dualsense_instance_ids();
    for d in enumerate_dualsense_devices() {
        let up = d.instance_id.to_uppercase();
        if !all_ids.iter().any(|x| x.eq_ignore_ascii_case(&up)) {
            all_ids.push(up);
        }
        if !d.parent_instance_id.is_empty() {
            let pup = d.parent_instance_id.to_uppercase();
            if !all_ids.iter().any(|x| x.eq_ignore_ascii_case(&pup)) {
                all_ids.push(pup);
            }
        }
    }
    if HidHideClient::is_present() {
        let _ = HidHideClient::ensure_self_whitelisted_and_sanitize_steam(true);
        let _ = HidHideClient::cloak_multiple_instance_ids(&all_ids);
        let _ = HidHideClient::set_active(true);
    }
    all_ids
}

/// Cloaks all physical DualSense nodes in HidHide, verifies liveness (filtering out Windows
/// ghost Bluetooth nodes), detects if Steam or Chrome (`Gamepad Tester`) already holds an open
/// handle (`ERROR_SHARING_VIOLATION`), bounces the device node to evict existing handles, and
/// returns an open overlapped `HANDLE`.
pub fn cloak_evict_steam_and_open_dualsense(
    dev: &DiscoveredDualSense,
    use_hidhide: bool,
    force_bounce: bool,
) -> Result<(HANDLE, Option<[u8; 6]>), String> {
    if use_hidhide && HidHideClient::is_present() {
        let _ = sync_all_dualsense_to_hidhide_blacklist();
    }

    // Step 0: For Bluetooth nodes, verify that the controller is actually powered on and streaming
    // packets BEFORE we attempt a device bounce or Feature Report query. Windows 11 Bluetooth
    // sets `AlwaysShowDeviceAsConnected = True`, keeping paired Bluetooth DualSense nodes marked
    // `Present` even when turned off!
    let mut initial_report_len = 64usize;
    if dev.transport_hint == TransportType::Bluetooth {
        match probe_dualsense_liveness(&dev.device_path, 220) {
            Ok(0) | Err(_) => {
                return Err("Bluetooth DualSense node is asleep or disconnected".into());
            }
            Ok(n) => {
                initial_report_len = n;
            }
        }
    }

    let mut path_w: Vec<u16> = dev.device_path.encode_utf16().collect();
    path_w.push(0);

    // Step 1: Attempt to open with Exclusive Mode (dwShareMode = 0)
    // If Steam, Chrome (`Gamepad Tester`), or a game already opened the DualSense before
    // DSX-FOSS started, Windows returns ERROR_SHARING_VIOLATION (32)!
    let mut handle = if force_bounce {
        INVALID_HANDLE_VALUE
    } else {
        unsafe {
            CreateFileW(
                path_w.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0, // Exclusive mode: tests if Steam/Chrome already holds an open handle AND locks them out!
                ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        }
    };

    if handle == INVALID_HANDLE_VALUE {
        if use_hidhide {
            // Another process (Steam, Chrome `Gamepad Tester`, or Windows RawInput) grabbed
            // the controller before DSX-FOSS started, or the user clicked "Re-Cloak & Evict"!
            // Now that HidHide is active and has all DualSense Instance IDs blacklisted, bounce
            // the HID device node so Windows tears down Chrome/Steam's handle, and HidHide
            // blocks Chrome/Steam with STATUS_ACCESS_DENIED when they try to reconnect!
            let _ = restart_hid_device_node(&dev.instance_id);
            std::thread::sleep(std::time::Duration::from_millis(400));

            // Re-check device path in case PnP re-enumeration updated the interface path
            if let Some(refreshed) = enumerate_dualsense_devices()
                .into_iter()
                .find(|d| d.instance_id.eq_ignore_ascii_case(&dev.instance_id))
            {
                path_w = refreshed.device_path.encode_utf16().collect();
                path_w.push(0);
            }

            // Retry exclusive open after device bounce
            handle = unsafe {
                CreateFileW(
                    path_w.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                )
            };
        }

        // Fallback to shared mode if an internal Windows driver filter holds a handle,
        // while HidHide still blocks all non-whitelisted user-mode processes.
        if handle == INVALID_HANDLE_VALUE {
            handle = unsafe {
                CreateFileW(
                    path_w.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                )
            };
        }
    }

    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "Failed to open DualSense HID handle (Win32 error {})",
            unsafe { GetLastError() }
        ));
    }

    // Step 2: Only query Feature Report 0x05 if a live Bluetooth DualSense is still in 10-byte 0x01 mode
    if dev.transport_hint == TransportType::Bluetooth && initial_report_len < 64 {
        let mut calib_buf = [0u8; 41];
        calib_buf[0] = 0x05;
        unsafe {
            let _ = HidD_GetFeature(
                handle,
                calib_buf.as_mut_ptr() as *mut c_void,
                calib_buf.len() as u32,
            );
        }
    }

    Ok((handle, None))
}

/// Non-blocking liveness probe: opens the HID path in overlapped mode and waits up to `timeout_ms`
/// for at least 1 input report. Distinguishes a live USB/Bluetooth DualSense from a Windows
/// `BTHENUM` ghost node (`AlwaysShowDeviceAsConnected = True`) in <= 200ms without ever hanging!
pub fn probe_dualsense_liveness(device_path: &str, timeout_ms: u32) -> Result<usize, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, WAIT_OBJECT_0};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    let mut path_w: Vec<u16> = device_path.encode_utf16().collect();
    path_w.push(0);

    let handle = unsafe {
        CreateFileW(
            path_w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!("CreateFileW failed: {}", unsafe { GetLastError() }));
    }

    let evt = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
    ov.hEvent = evt;
    let mut buf = [0u8; 128];
    let mut bytes_read = 0u32;

    let ok = unsafe {
        ReadFile(
            handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut bytes_read,
            &mut ov,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_IO_PENDING {
            let w = unsafe { WaitForSingleObject(evt, timeout_ms) };
            if w == WAIT_OBJECT_0 {
                unsafe {
                    let _ = GetOverlappedResult(handle, &ov, &mut bytes_read, 0);
                }
            } else {
                unsafe {
                    CancelIoEx(handle, &ov);
                    let _ = GetOverlappedResult(handle, &ov, &mut bytes_read, 1);
                }
                bytes_read = 0;
            }
        }
    }

    unsafe {
        if !evt.is_null() && evt != INVALID_HANDLE_VALUE {
            CloseHandle(evt);
        }
        CloseHandle(handle);
    }

    Ok(bytes_read as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dualsense_filter_blocks_vigem_and_parsec() {
        // Real USB DualSense -> Allowed
        assert_eq!(
            DiscoveredDualSense::matches_dualsense_instance(
                r"HID\VID_054C&PID_0CE6&MI_03\7&1A2B3C&0&0000",
                r"USB\VID_054C&PID_0CE6&MI_03\6&98765"
            ),
            Some((false, TransportType::Usb))
        );

        // Real Bluetooth DualSense Edge -> Allowed
        assert_eq!(
            DiscoveredDualSense::matches_dualsense_instance(
                r"HID\{00001124-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0DF2\8&112233",
                r"BTHENUM\{00001124-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0DF2\7&4455"
            ),
            Some((true, TransportType::Bluetooth))
        );

        // Virtual controller on ViGEmBus or Parsec -> Rejected!
        assert_eq!(
            DiscoveredDualSense::matches_dualsense_instance(
                r"HID\VID_054C&PID_0CE6\1&VIGEMBUS",
                r"ROOT\VIGEMBUS\0000"
            ),
            None
        );
        assert_eq!(
            DiscoveredDualSense::matches_dualsense_instance(
                r"HID\VID_054C&PID_0CE6\1&2233",
                r"PARSEC\VUD\0000"
            ),
            None
        );
    }
}
