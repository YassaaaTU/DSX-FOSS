//! Client for the `\\.\HidHide` kernel filter driver, which hides devices from every app that isn't on its
//! whitelist (ABI: `nefarius/HidHide/Shared/HidHideIoctlContract.h`). Errors are Win32 codes.

use crate::win::{from_wide, wide, Handle, SHARED};
use std::path::Path;
use std::time::Duration;
use windows_sys::Win32::Foundation::{ERROR_BAD_PATHNAME, ERROR_FILE_NOT_FOUND};
use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;

/// `CTL_CODE(0x8001, function, METHOD_BUFFERED, FILE_READ_DATA)`
const fn ctl_code(function: u32) -> u32 {
    (0x8001 << 16) | (1 << 14) | (function << 2)
}

const IOCTL_GET_WHITELIST: u32 = ctl_code(2048);
const IOCTL_SET_WHITELIST: u32 = ctl_code(2049);
const IOCTL_GET_BLACKLIST: u32 = ctl_code(2050);
const IOCTL_SET_BLACKLIST: u32 = ctl_code(2051);
const IOCTL_GET_ACTIVE: u32 = ctl_code(2052);
const IOCTL_SET_ACTIVE: u32 = ctl_code(2053);
const IOCTL_SET_WLINVERSE: u32 = ctl_code(2055);
const IOCTL_ADD_SESSION_BLACKLIST: u32 = ctl_code(2056);
const IOCTL_CLR_SESSION_BLACKLIST: u32 = ctl_code(2057);

/// Apps that must not see the hidden controller even if someone whitelisted them: with it they would
/// handle every button twice.
const NEVER_WHITELISTED: [&str; 8] = [
    "\\steam.exe",
    "\\steamservice.exe",
    "\\gameoverlayui.exe",
    "\\chrome.exe",
    "\\msedge.exe",
    "\\firefox.exe",
    "\\brave.exe",
    "\\opera.exe",
];

pub struct HidHideClient;

impl HidHideClient {
    /// Only one process at a time can have the control device open, so retry briefly.
    fn open() -> Result<Handle, u32> {
        let mut attempts = 1;
        loop {
            match Handle::open_device(r"\\.\HidHide", SHARED, 0) {
                Err(_) if attempts < 5 => attempts += 1,
                result => return result,
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Checks for the `\\.\HidHide` symbolic link without opening the (exclusive) control device,
    /// so it never contends with a concurrent cloak/uncloak call or the HidHide Configuration Client.
    pub fn is_present() -> bool {
        let mut target = [0u16; 260];
        unsafe { QueryDosDeviceW(wide("HidHide").as_ptr(), target.as_mut_ptr(), target.len() as u32) != 0 }
    }

    pub fn get_active() -> Result<bool, u32> {
        let mut active = 0u8;
        unsafe { Self::open()?.ioctl(IOCTL_GET_ACTIVE, &(), &mut active) }?;
        Ok(active != 0)
    }

    pub fn set_active(active: bool) -> Result<(), u32> {
        unsafe { Self::open()?.ioctl(IOCTL_SET_ACTIVE, &u8::from(active), &mut ()) }.map(drop)
    }

    fn get_list(code: u32) -> Result<Vec<String>, u32> {
        let dev = Self::open()?;
        // Without a buffer the driver returns the size it needs.
        let bytes = unsafe { dev.ioctl(code, &(), &mut ()) }?;
        let mut buf = vec![0u16; bytes as usize / 2];
        if !buf.is_empty() {
            unsafe { dev.ioctl(code, &(), buf.as_mut_slice()) }?;
        }
        Ok(decode_multi_sz(&buf))
    }

    fn set_list(code: u32, items: &[String]) -> Result<(), u32> {
        unsafe { Self::open()?.ioctl(code, encode_multi_sz(items).as_slice(), &mut ()) }.map(drop)
    }

    /// Adds instance IDs to HidHide's persistent blacklist (written only if something is new) and to
    /// the kernel-held per-process session blacklist. Returns the IDs that were not blacklisted yet,
    /// so the caller can later remove exactly what it added.
    pub fn cloak_multiple_instance_ids(instance_ids: &[String]) -> Result<Vec<String>, u32> {
        let mut list = Self::get_list(IOCTL_GET_BLACKLIST)?;
        let added: Vec<String> = instance_ids
            .iter()
            .filter(|id| !list.iter().any(|existing| existing.eq_ignore_ascii_case(id)))
            .cloned()
            .collect();
        if !added.is_empty() {
            list.extend(added.iter().cloned());
            Self::set_list(IOCTL_SET_BLACKLIST, &list)?;
        }
        let _ = Self::set_list(IOCTL_ADD_SESSION_BLACKLIST, instance_ids);
        Ok(added)
    }

    /// Removes device instance IDs from the blacklist.
    pub fn uncloak_instance_ids(instance_ids: &[String]) -> Result<(), u32> {
        Self::clear_session_blacklist();
        Self::remove(IOCTL_GET_BLACKLIST, IOCTL_SET_BLACKLIST, |item| {
            instance_ids.iter().any(|id| id.eq_ignore_ascii_case(item))
        })
    }

    pub fn clear_session_blacklist() {
        if let Ok(dev) = Self::open() {
            let _ = unsafe { dev.ioctl(IOCTL_CLR_SESSION_BLACKLIST, &(), &mut ()) };
        }
    }

    /// Lets this process see hidden controllers, and makes sure that Steam and browsers don't.
    pub fn whitelist_self() -> Result<(), u32> {
        unsafe { Self::open()?.ioctl(IOCTL_SET_WLINVERSE, &0u8, &mut ()) }?;
        Self::remove(IOCTL_GET_WHITELIST, IOCTL_SET_WHITELIST, |app| {
            let app = app.to_ascii_lowercase();
            NEVER_WHITELISTED.iter().any(|exe| app.ends_with(exe))
        })?;
        let me = Self::own_nt_path()?;
        let mut whitelist = Self::get_list(IOCTL_GET_WHITELIST)?;
        if whitelist.iter().any(|app| app.eq_ignore_ascii_case(&me)) {
            return Ok(());
        }
        whitelist.push(me);
        Self::set_list(IOCTL_SET_WHITELIST, &whitelist)
    }

    /// Removes this executable from the whitelist (used by the uninstaller).
    pub fn unwhitelist_self() -> Result<(), u32> {
        let me = Self::own_nt_path()?;
        Self::remove(IOCTL_GET_WHITELIST, IOCTL_SET_WHITELIST, |app| app.eq_ignore_ascii_case(&me))
    }

    /// Removes the matching entries from one of HidHide's lists.
    fn remove(get: u32, set: u32, matches: impl Fn(&str) -> bool) -> Result<(), u32> {
        let mut list = Self::get_list(get)?;
        let before = list.len();
        list.retain(|item| !matches(item));
        if list.len() == before { Ok(()) } else { Self::set_list(set, &list) }
    }

    fn own_nt_path() -> Result<String, u32> {
        nt_path(&std::env::current_exe().map_err(|_| ERROR_FILE_NOT_FOUND)?).ok_or(ERROR_BAD_PATHNAME)
    }
}

/// `C:\path\app.exe` as the NT path (`\Device\HarddiskVolume3\path\app.exe`) that HidHide compares with.
fn nt_path(path: &Path) -> Option<String> {
    let path = path.to_string_lossy();
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let (drive, rest) = path.split_at_checked(2).filter(|(drive, _)| drive.ends_with(':'))?;
    let mut target = [0u16; 1024];
    let len = unsafe { QueryDosDeviceW(wide(drive).as_ptr(), target.as_mut_ptr(), target.len() as u32) };
    (len != 0).then(|| from_wide(&target) + rest)
}

fn decode_multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

fn encode_multi_sz(items: &[String]) -> Vec<u16> {
    let mut out: Vec<u16> = items.iter().filter(|s| !s.is_empty()).flat_map(|s| wide(s)).collect();
    if out.is_empty() {
        out.push(0);
    }
    out.push(0);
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
        assert!(encoded.ends_with(&[0, 0]));
        assert_eq!(decode_multi_sz(&encoded), input);
        assert_eq!(encode_multi_sz(&[]), [0, 0]);
        assert!(decode_multi_sz(&[0, 0]).is_empty() && decode_multi_sz(&[]).is_empty());
    }

    #[test]
    fn test_nt_path() {
        let exe = std::env::current_exe().unwrap();
        let nt = nt_path(&exe).unwrap();
        assert!(nt.starts_with(r"\Device\") && nt.ends_with(&exe.to_string_lossy()[2..]));
        assert_eq!(nt_path(Path::new(r"\\server\share\app.exe")), None);
        assert_eq!(nt_path(Path::new("x")), None);
    }

    #[test]
    fn test_live_hidhide_driver_queries() {
        if !HidHideClient::is_present() {
            return;
        }
        let active = HidHideClient::get_active().expect("IOCTL_GET_ACTIVE");
        HidHideClient::get_list(IOCTL_GET_WHITELIST).expect("IOCTL_GET_WHITELIST");
        HidHideClient::get_list(IOCTL_GET_BLACKLIST).expect("IOCTL_GET_BLACKLIST");
        HidHideClient::set_active(active).expect("IOCTL_SET_ACTIVE"); // to the value it has
    }
}
