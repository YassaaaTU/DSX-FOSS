//! Direct pure-Rust client for the `\\.\HidHide` kernel filter driver.
//! Implements the exact ABI contract from `nefarius/HidHide/Shared/HidHideIoctlContract.h`.

use crate::win::{from_wide, wide, Handle};
use std::ffi::c_void;
use std::path::Path;
use std::ptr;
use windows_sys::Win32::Foundation::{GetLastError, GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, QueryDosDeviceW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

const IO_CONTROL_DEVICE_TYPE: u32 = 32769; // 0x8001
const METHOD_BUFFERED: u32 = 0;
const FILE_READ_DATA: u32 = 1;

pub const IOCTL_GET_WHITELIST: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2048, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_SET_WHITELIST: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2049, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_GET_BLACKLIST: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2050, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_SET_BLACKLIST: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2051, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_GET_ACTIVE: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2052, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_SET_ACTIVE: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2053, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_SET_WLINVERSE: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2055, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_ADD_SESSION_BLACKLIST: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2056, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_CLR_SESSION_BLACKLIST: u32 =
    ctl_code(IO_CONTROL_DEVICE_TYPE, 2057, METHOD_BUFFERED, FILE_READ_DATA);

pub struct HidHideClient;

impl HidHideClient {
    fn open_control_device() -> Result<Handle, String> {
        let path = wide(r"\\.\HidHide");

        // Because HidHide's control device sets WdfDeviceInitSetExclusive(TRUE),
        // retry briefly if another tool (or HidHideCLI) is mid-call.
        for attempt in 0..5 {
            let handle = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    ptr::null_mut(),
                )
            };
            if let Some(handle) = Handle::new(handle) {
                return Ok(handle);
            }
            if attempt < 4 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        let err = unsafe { GetLastError() };
        Err(format!(
            "Failed to open \\\\.\\HidHide control device (Win32 error {})",
            err
        ))
    }

    /// Checks for the `\\.\HidHide` symbolic link without opening the (exclusive) control device,
    /// so it never contends with a concurrent cloak/uncloak call or the HidHide Configuration Client.
    pub fn is_present() -> bool {
        let mut target = [0u16; 260];
        unsafe { QueryDosDeviceW(wide("HidHide").as_ptr(), target.as_mut_ptr(), target.len() as u32) != 0 }
    }

    pub fn get_active() -> Result<bool, String> {
        let dev = Self::open_control_device()?;
        let mut active: u8 = 0;
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                dev.raw(),
                IOCTL_GET_ACTIVE,
                ptr::null(),
                0,
                &mut active as *mut u8 as *mut c_void,
                1,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!("IOCTL_GET_ACTIVE failed: {}", unsafe {
                GetLastError()
            }));
        }
        Ok(active != 0)
    }

    pub fn set_active(active: bool) -> Result<(), String> {
        let dev = Self::open_control_device()?;
        let val: u8 = if active { 1 } else { 0 };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                dev.raw(),
                IOCTL_SET_ACTIVE,
                &val as *const u8 as *const c_void,
                1,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!("IOCTL_SET_ACTIVE failed: {}", unsafe {
                GetLastError()
            }));
        }
        Ok(())
    }

    pub fn set_whitelist_inverse(inverse: bool) -> Result<(), String> {
        let dev = Self::open_control_device()?;
        let val: u8 = if inverse { 1 } else { 0 };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                dev.raw(),
                IOCTL_SET_WLINVERSE,
                &val as *const u8 as *const c_void,
                1,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!("IOCTL_SET_WLINVERSE failed: {}", unsafe {
                GetLastError()
            }));
        }
        Ok(())
    }

    fn get_multi_sz(ioctl_code: u32) -> Result<Vec<String>, String> {
        let dev = Self::open_control_device()?;
        let mut needed_bytes: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                dev.raw(),
                ioctl_code,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut needed_bytes,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "HidHide size query IOCTL 0x{:X} failed: {}",
                ioctl_code,
                unsafe { GetLastError() }
            ));
        }
        if needed_bytes == 0 {
            return Ok(Vec::new());
        }

        let char_count = (needed_bytes as usize) / 2;
        let mut buf = vec![0u16; char_count];
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                dev.raw(),
                ioctl_code,
                ptr::null(),
                0,
                buf.as_mut_ptr() as *mut c_void,
                needed_bytes,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "HidHide read IOCTL 0x{:X} failed: {}",
                ioctl_code,
                unsafe { GetLastError() }
            ));
        }

        Ok(decode_multi_sz(&buf))
    }

    fn set_multi_sz(ioctl_code: u32, items: &[String]) -> Result<(), String> {
        let dev = Self::open_control_device()?;
        let buf = encode_multi_sz(items);
        let byte_len = (buf.len() * 2) as u32;
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                dev.raw(),
                ioctl_code,
                buf.as_ptr() as *const c_void,
                byte_len,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "HidHide write IOCTL 0x{:X} failed: {}",
                ioctl_code,
                unsafe { GetLastError() }
            ));
        }
        Ok(())
    }

    pub fn get_whitelist() -> Result<Vec<String>, String> {
        Self::get_multi_sz(IOCTL_GET_WHITELIST)
    }

    pub fn set_whitelist(paths: &[String]) -> Result<(), String> {
        Self::set_multi_sz(IOCTL_SET_WHITELIST, paths)
    }

    pub fn get_blacklist() -> Result<Vec<String>, String> {
        Self::get_multi_sz(IOCTL_GET_BLACKLIST)
    }

    pub fn set_blacklist(instance_ids: &[String]) -> Result<(), String> {
        Self::set_multi_sz(IOCTL_SET_BLACKLIST, instance_ids)
    }

    /// Adds instance IDs to HidHide's persistent blacklist (written only if something is new) and to
    /// the kernel-held per-process session blacklist. Returns the IDs that were not blacklisted yet,
    /// so the caller can later remove exactly what it added.
    pub fn cloak_multiple_instance_ids(instance_ids: &[String]) -> Result<Vec<String>, String> {
        let batch: Vec<String> = instance_ids
            .iter()
            .map(|id| id.trim().to_ascii_uppercase())
            .filter(|id| !id.is_empty())
            .collect();
        if batch.is_empty() {
            return Ok(Vec::new());
        }

        let mut list = Self::get_blacklist()?;
        let added: Vec<String> = batch
            .iter()
            .filter(|id| !list.iter().any(|existing| existing.eq_ignore_ascii_case(id)))
            .cloned()
            .collect();
        if !added.is_empty() {
            list.extend(added.iter().cloned());
            Self::set_blacklist(&list)?;
        }
        let _ = Self::set_multi_sz(IOCTL_ADD_SESSION_BLACKLIST, &batch);
        Ok(added)
    }

    /// Removes the specified device instance IDs from the HidHide blacklist.
    pub fn uncloak_instance_ids(to_remove: &[String]) -> Result<(), String> {
        let _ = Self::clear_session_blacklist();
        let mut list = Self::get_blacklist()?;
        let before = list.len();
        list.retain(|item| !to_remove.iter().any(|rem| rem.eq_ignore_ascii_case(item)));
        if list.len() == before {
            return Ok(());
        }
        Self::set_blacklist(&list)
    }

    pub fn clear_session_blacklist() -> Result<(), String> {
        let dev = Self::open_control_device()?;
        let mut returned: u32 = 0;
        unsafe {
            DeviceIoControl(
                dev.raw(),
                IOCTL_CLR_SESSION_BLACKLIST,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            );
        }
        Ok(())
    }

    /// Converts a standard Win32 path (`C:\path\to\app.exe`) into the NT device path
    /// (`\Device\HarddiskVolume3\path\to\app.exe`) required by HidHide's kernel `OnSystemLoadImage` hook.
    pub fn win32_path_to_dos_device_path(path: &Path) -> Result<String, String> {
        let path_str = path.to_string_lossy();
        let clean = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);
        if clean.len() < 3 || clean.as_bytes()[1] != b':' {
            return Err(format!("Path does not start with a drive letter: {}", clean));
        }

        let drive = &clean[0..2]; // e.g. "C:"
        let remainder = &clean[2..]; // e.g. "\Git\DSX-FOSS\target\release\dsx-foss.exe"

        let drive_w = wide(drive);
        let mut target_buf = vec![0u16; 1024];
        let chars = unsafe {
            QueryDosDeviceW(
                drive_w.as_ptr(),
                target_buf.as_mut_ptr(),
                target_buf.len() as u32,
            )
        };
        if chars == 0 {
            return Err(format!("QueryDosDeviceW failed for {}: {}", drive, unsafe {
                GetLastError()
            }));
        }

        Ok(format!("{}{}", from_wide(&target_buf), remainder))
    }

    /// Whitelists our own executable in HidHide, ensures inverse whitelist mode is OFF,
    /// and optionally removes Steam (`steam.exe`, `gameoverlayui.exe`) from the whitelist
    /// so Steam cannot bypass HidHide to double-grab the DualSense.
    pub fn ensure_self_whitelisted_and_sanitize_steam(remove_steam: bool) -> Result<bool, String> {
        Self::set_whitelist_inverse(false)?;

        let exe_path = std::env::current_exe().map_err(|e| e.to_string())?;
        let dos_path = Self::win32_path_to_dos_device_path(&exe_path)?;

        let mut whitelist = Self::get_whitelist()?;
        let mut steam_removed = false;

        if remove_steam {
            let before_len = whitelist.len();
            whitelist.retain(|entry| {
                let lower = entry.to_ascii_lowercase();
                !lower.ends_with("\\steam.exe")
                    && !lower.ends_with("\\steamservice.exe")
                    && !lower.ends_with("\\gameoverlayui.exe")
                    && !lower.ends_with("\\chrome.exe")
                    && !lower.ends_with("\\msedge.exe")
                    && !lower.ends_with("\\firefox.exe")
                    && !lower.ends_with("\\brave.exe")
                    && !lower.ends_with("\\opera.exe")
            });
            steam_removed = whitelist.len() != before_len;
        }

        let missing_self = !whitelist.iter().any(|p| p.eq_ignore_ascii_case(&dos_path));
        if missing_self {
            whitelist.push(dos_path);
        }
        if missing_self || steam_removed {
            Self::set_whitelist(&whitelist)?;
        }
        Ok(steam_removed)
    }

    /// Removes this executable from the whitelist (used by the uninstaller).
    pub fn unwhitelist_self() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let dos_path = Self::win32_path_to_dos_device_path(&exe)?;
        let mut whitelist = Self::get_whitelist()?;
        let before = whitelist.len();
        whitelist.retain(|p| !p.eq_ignore_ascii_case(&dos_path));
        if whitelist.len() != before {
            Self::set_whitelist(&whitelist)?;
        }
        Ok(())
    }
}

pub fn decode_multi_sz(buf: &[u16]) -> Vec<String> {
    let mut result = Vec::new();
    let mut start = 0;
    for i in 0..buf.len() {
        if buf[i] == 0 {
            if i > start {
                result.push(String::from_utf16_lossy(&buf[start..i]));
            } else {
                break; // Double NUL reached
            }
            start = i + 1;
        }
    }
    result
}

pub fn encode_multi_sz(items: &[String]) -> Vec<u16> {
    let mut out = Vec::new();
    for item in items {
        if !item.is_empty() {
            out.extend(item.encode_utf16());
            out.push(0);
        }
    }
    if out.is_empty() {
        out.push(0);
    }
    out.push(0); // Trailing second NUL for MULTI_SZ
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ioctl_hex_codes_match_hidhide_contract() {
        assert_eq!(IOCTL_GET_WHITELIST, 0x8001_6000);
        assert_eq!(IOCTL_SET_WHITELIST, 0x8001_6004);
        assert_eq!(IOCTL_GET_BLACKLIST, 0x8001_6008);
        assert_eq!(IOCTL_SET_BLACKLIST, 0x8001_600C);
        assert_eq!(IOCTL_GET_ACTIVE, 0x8001_6010);
        assert_eq!(IOCTL_SET_ACTIVE, 0x8001_6014);
        assert_eq!(IOCTL_SET_WLINVERSE, 0x8001_601C);
        assert_eq!(IOCTL_ADD_SESSION_BLACKLIST, 0x8001_6020);
        assert_eq!(IOCTL_CLR_SESSION_BLACKLIST, 0x8001_6024);
    }

    #[test]
    fn test_multi_sz_roundtrip() {
        let input = vec![
            r"HID\VID_054C&PID_0CE6\6&12345&0&0000".to_string(),
            r"HID\{00001124-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0CE6\8&ABCD".to_string(),
        ];
        let encoded = encode_multi_sz(&input);
        assert_eq!(encoded[encoded.len() - 1], 0);
        assert_eq!(encoded[encoded.len() - 2], 0);
        let decoded = decode_multi_sz(&encoded);
        assert_eq!(input, decoded);
    }

    #[test]
    fn test_dos_device_path_conversion() {
        let exe = std::env::current_exe().unwrap();
        let dos = HidHideClient::win32_path_to_dos_device_path(&exe).unwrap();
        assert!(dos.starts_with(r"\Device\HarddiskVolume"));
    }

    #[test]
    fn test_live_hidhide_driver_queries() {
        if !HidHideClient::is_present() {
            return;
        }
        let active = HidHideClient::get_active().expect("Failed to query IOCTL_GET_ACTIVE");
        let _whitelist =
            HidHideClient::get_whitelist().expect("Failed to query IOCTL_GET_WHITELIST");
        let _blacklist =
            HidHideClient::get_blacklist().expect("Failed to query IOCTL_GET_BLACKLIST");
        // Restore original active state unchanged
        HidHideClient::set_active(active).expect("Failed to set IOCTL_SET_ACTIVE");
    }
}
