//! Plug-and-Play DualSense discovery, HID handle setup, and automatic Steam / browser handle
//! eviction (exclusive-open probe + `DICS_PROPCHANGE` device restart).

use crate::dualsense::TransportType;
use crate::win::{from_wide, wide, Event, Handle};
use std::ffi::c_void;
use std::time::Duration;
use std::{mem, ptr};
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Disable_DevNode, CM_Enable_DevNode, CM_Get_DevNode_Status, CM_Get_Device_IDW,
    CM_Get_Parent, CM_Locate_DevNodeW, CM_Query_And_Remove_SubTreeW, CM_Reenumerate_DevNode,
    CM_Setup_DevNode, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstallParamsW, SetupDiGetDeviceInstanceIdW,
    SetupDiGetDeviceInterfaceDetailW, SetupDiOpenDeviceInfoW, SetupDiSetClassInstallParamsW,
    CM_PROB_DISABLED, CM_REMOVE_NO_RESTART, CM_SETUP_DEVNODE_READY, CM_SETUP_DEVNODE_RESET,
    CR_SUCCESS, DICS_DISABLE, DICS_ENABLE, DICS_FLAG_CONFIGSPECIFIC, DICS_FLAG_GLOBAL,
    DICS_PROPCHANGE, DIF_PROPERTYCHANGE, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, DI_NEEDREBOOT,
    DI_NEEDRESTART, DN_NEED_RESTART, DN_STARTED, HDEVINFO, SP_CLASSINSTALL_HEADER,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    SP_DEVINSTALL_PARAMS_W, SP_PROPCHANGE_PARAMS,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidP_GetCaps, HIDP_CAPS, HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

/// SetupAPI device-information set, destroyed on drop.
pub struct DevInfoSet(HDEVINFO);

impl DevInfoSet {
    /// `SetupDiGetClassDevsW` wrapper. `enumerator` narrows the scan (e.g. `"ROOT"`).
    pub fn new(guid: Option<&GUID>, enumerator: Option<&str>, flags: u32) -> Option<Self> {
        let enum_w = enumerator.map(wide);
        let h = unsafe {
            SetupDiGetClassDevsW(
                guid.map_or(ptr::null(), |g| g as *const GUID),
                enum_w.as_ref().map_or(ptr::null(), |w| w.as_ptr()),
                ptr::null_mut(),
                flags,
            )
        };
        (h != INVALID_HANDLE_VALUE as HDEVINFO).then_some(Self(h))
    }

    pub fn raw(&self) -> HDEVINFO {
        self.0
    }

    /// Every device in the set.
    pub fn devices(&self) -> impl Iterator<Item = SP_DEVINFO_DATA> + '_ {
        (0u32..).map_while(move |index| {
            let mut dev = empty_devinfo();
            (unsafe { SetupDiEnumDeviceInfo(self.0, index, &mut dev) } != 0).then_some(dev)
        })
    }

    /// `(device path, owning device)` for every interface of class `guid` in the set.
    pub fn interfaces<'a>(
        &'a self,
        guid: &'a GUID,
    ) -> impl Iterator<Item = (String, SP_DEVINFO_DATA)> + 'a {
        (0u32..)
            .map_while(move |index| {
                let mut iface: SP_DEVICE_INTERFACE_DATA = unsafe { mem::zeroed() };
                iface.cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
                let ok = unsafe {
                    SetupDiEnumDeviceInterfaces(self.0, ptr::null(), guid, index, &mut iface)
                };
                (ok != 0).then(|| self.interface_detail(&iface))
            })
            .flatten()
    }

    fn interface_detail(&self, iface: &SP_DEVICE_INTERFACE_DATA) -> Option<(String, SP_DEVINFO_DATA)> {
        let mut required = 0u32;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                self.0,
                iface,
                ptr::null_mut(),
                0,
                &mut required,
                ptr::null_mut(),
            );
        }
        if (required as usize) < mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
            return None;
        }
        // u32 storage gives the 4-byte alignment SP_DEVICE_INTERFACE_DETAIL_DATA_W requires.
        let mut buf = vec![0u32; (required as usize).div_ceil(4)];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        let mut dev = empty_devinfo();
        let ok = unsafe {
            (*detail).cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            SetupDiGetDeviceInterfaceDetailW(self.0, iface, detail, required, ptr::null_mut(), &mut dev)
        };
        if ok == 0 {
            return None;
        }
        let offset = mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        let path = unsafe {
            std::slice::from_raw_parts(
                (buf.as_ptr() as *const u8).add(offset) as *const u16,
                (required as usize - offset) / 2,
            )
        };
        Some((from_wide(path), dev))
    }

    pub fn instance_id(&self, dev: &SP_DEVINFO_DATA) -> Option<String> {
        let mut buf = [0u16; 256]; // MAX_DEVICE_ID_LEN is 200
        let ok = unsafe {
            SetupDiGetDeviceInstanceIdW(self.0, dev, buf.as_mut_ptr(), buf.len() as u32, ptr::null_mut())
        };
        (ok != 0).then(|| from_wide(&buf))
    }
}

impl Drop for DevInfoSet {
    fn drop(&mut self) {
        unsafe {
            SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

fn empty_devinfo() -> SP_DEVINFO_DATA {
    let mut dev: SP_DEVINFO_DATA = unsafe { mem::zeroed() };
    dev.cbSize = mem::size_of::<SP_DEVINFO_DATA>() as u32;
    dev
}

fn hid_guid() -> GUID {
    let mut guid: GUID = unsafe { mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut guid) };
    guid
}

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

        // Never bind to or cloak a virtual controller spawned by ViGEmBus or Parsec.
        if up.contains("VIGEM")
            || up.contains("PARSEC")
            || parent_up.contains("VIGEM")
            || parent_up.contains("PARSEC")
            || parent_up.starts_with("ROOT\\")
        {
            return None;
        }

        // Sony vendor ID (USB uses VID_054C, Windows Bluetooth uses VID&0002054C).
        if !up.contains("VID_054C") && !up.contains("VID&0002054C") {
            return None;
        }
        let is_standard = up.contains("PID_0CE6") || up.contains("PID&0CE6");
        let is_edge = up.contains("PID_0DF2") || up.contains("PID&0DF2");
        if !is_standard && !is_edge {
            return None;
        }

        // Ignore secondary sub-collections if Windows splits consumer/vendor collections.
        if up.contains("&COL02") || up.contains("&COL03") {
            return None;
        }

        let transport = if up.contains("BTHENUM") || up.contains("{00001124-") || parent_up.contains("BTHENUM") {
            TransportType::Bluetooth
        } else {
            TransportType::Usb
        };
        Some((is_edge, transport))
    }
}

/// Every connected physical DualSense, USB first.
pub fn enumerate_dualsense_devices() -> Vec<DiscoveredDualSense> {
    let guid = hid_guid();
    let Some(set) = DevInfoSet::new(Some(&guid), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE) else {
        return Vec::new();
    };
    let (mut usb, bluetooth): (Vec<_>, Vec<_>) = set
        .interfaces(&guid)
        .filter_map(|(device_path, dev)| {
            let instance_id = set.instance_id(&dev)?;
            // Cheap Sony pre-filter before the CfgMgr parent lookup (most HID nodes are mice/keyboards).
            if !instance_id.to_ascii_uppercase().contains("054C") {
                return None;
            }
            let parent_instance_id = parent_instance_id(dev.DevInst).unwrap_or_default();
            let (is_edge, transport_hint) =
                DiscoveredDualSense::matches_dualsense_instance(&instance_id, &parent_instance_id)?;
            Some(DiscoveredDualSense { device_path, instance_id, parent_instance_id, is_edge, transport_hint })
        })
        .partition(|d| d.transport_hint == TransportType::Usb);
    usb.extend(bluetooth);
    usb
}

/// Every physical DualSense HID instance ID Windows has ever seen (connected or not), plus the parent
/// node of each connected one, upper-cased. Pre-cloaking all of them lets HidHide hide a controller the
/// instant it arrives over USB or Bluetooth, before Steam or a browser can open it.
pub fn known_dualsense_ids() -> Vec<String> {
    fn push_unique(ids: &mut Vec<String>, id: &str) {
        let up = id.to_ascii_uppercase();
        if !up.is_empty() && !ids.contains(&up) {
            ids.push(up);
        }
    }

    let mut ids = Vec::new();
    let guid = hid_guid();
    // No DIGCF_PRESENT: include every USB port and Bluetooth pairing the controller has ever used.
    if let Some(set) = DevInfoSet::new(Some(&guid), None, DIGCF_DEVICEINTERFACE) {
        for dev in set.devices() {
            let Some(id) = set.instance_id(&dev) else { continue };
            if !id.to_ascii_uppercase().contains("054C") {
                continue;
            }
            let parent = parent_instance_id(dev.DevInst).unwrap_or_default();
            if DiscoveredDualSense::matches_dualsense_instance(&id, &parent).is_some() {
                push_unique(&mut ids, &id);
            }
        }
    }
    for d in enumerate_dualsense_devices() {
        push_unique(&mut ids, &d.instance_id);
        push_unique(&mut ids, &d.parent_instance_id);
    }
    ids
}

fn parent_instance_id(dev_inst: u32) -> Option<String> {
    let mut parent = 0u32;
    if unsafe { CM_Get_Parent(&mut parent, dev_inst, 0) } != CR_SUCCESS {
        return None;
    }
    let mut buf = [0u16; 256];
    if unsafe { CM_Get_Device_IDW(parent, buf.as_mut_ptr(), buf.len() as u32, 0) } != CR_SUCCESS {
        return None;
    }
    Some(from_wide(&buf))
}

fn open_device_info(instance_id: &str) -> Option<(DevInfoSet, SP_DEVINFO_DATA)> {
    let set = unsafe { SetupDiCreateDeviceInfoList(ptr::null(), ptr::null_mut()) };
    if set == INVALID_HANDLE_VALUE as HDEVINFO {
        return None;
    }
    let set = DevInfoSet(set);
    let mut dev = empty_devinfo();
    let ok = unsafe {
        SetupDiOpenDeviceInfoW(set.raw(), wide(instance_id).as_ptr(), ptr::null_mut(), 0, &mut dev)
    };
    (ok != 0).then_some((set, dev))
}

fn prop_change(set: &DevInfoSet, dev: &SP_DEVINFO_DATA, state_change: u32, scope: u32) -> bool {
    let params = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_PROPERTYCHANGE,
        },
        StateChange: state_change,
        Scope: scope,
        HwProfile: 0,
    };
    unsafe {
        SetupDiSetClassInstallParamsW(
            set.raw(),
            dev,
            &params.ClassInstallHeader,
            mem::size_of::<SP_PROPCHANGE_PARAMS>() as u32,
        ) != 0
            && SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.raw(), dev) != 0
    }
}

fn install_needs_reboot(set: &DevInfoSet, dev: &SP_DEVINFO_DATA) -> bool {
    let mut params: SP_DEVINSTALL_PARAMS_W = unsafe { mem::zeroed() };
    params.cbSize = mem::size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
    unsafe {
        SetupDiGetDeviceInstallParamsW(set.raw(), dev, &mut params) != 0
            && params.Flags & (DI_NEEDRESTART | DI_NEEDREBOOT) != 0
    }
}

/// Returns `(is_started, is_disabled, needs_reboot)` for a CfgMgr32 device instance.
pub fn devnode_state(dev_inst: u32) -> (bool, bool, bool) {
    let (mut status, mut problem) = (0u32, 0u32);
    if unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dev_inst, 0) } != CR_SUCCESS {
        return (false, false, false);
    }
    let disabled = problem == CM_PROB_DISABLED;
    (status & DN_STARTED != 0 && !disabled, disabled, status & DN_NEED_RESTART != 0)
}

/// Enables a device node in place via SetupAPI (two-scope `devcon` pattern), falling back to CfgMgr32.
/// Works even on root-enumerated devices that booted disabled (where `pnputil` reports `Disconnected`).
pub fn enable_device_node(instance_id: &str) -> bool {
    if let Some((set, dev)) = open_device_info(instance_id) {
        prop_change(&set, &dev, DICS_ENABLE, DICS_FLAG_GLOBAL);
        prop_change(&set, &dev, DICS_ENABLE, DICS_FLAG_CONFIGSPECIFIC);
        if devnode_state(dev.DevInst).0 {
            return true;
        }
        unsafe {
            CM_Enable_DevNode(dev.DevInst, 0);
            CM_Setup_DevNode(dev.DevInst, CM_SETUP_DEVNODE_READY);
        }
        return devnode_state(dev.DevInst).0;
    }

    let mut dev_inst = 0u32;
    if unsafe { CM_Locate_DevNodeW(&mut dev_inst, wide(instance_id).as_ptr(), 0) } != CR_SUCCESS {
        return false;
    }
    unsafe {
        CM_Enable_DevNode(dev_inst, 0);
        CM_Setup_DevNode(dev_inst, CM_SETUP_DEVNODE_READY);
    }
    devnode_state(dev_inst).0
}

/// Disables a device node via SetupAPI, falling back to CfgMgr32.
/// Returns `(stopped, needs_reboot)`.
pub fn disable_device_node(instance_id: &str) -> (bool, bool) {
    if let Some((set, dev)) = open_device_info(instance_id) {
        prop_change(&set, &dev, DICS_DISABLE, DICS_FLAG_GLOBAL);
        let (mut started, _, mut reboot) = devnode_state(dev.DevInst);
        reboot |= install_needs_reboot(&set, &dev);
        if started && !reboot {
            unsafe { CM_Disable_DevNode(dev.DevInst, 0) };
            let (s, _, r) = devnode_state(dev.DevInst);
            started = s;
            reboot |= r | install_needs_reboot(&set, &dev);
        }
        return (!started, reboot);
    }

    let mut dev_inst = 0u32;
    if unsafe { CM_Locate_DevNodeW(&mut dev_inst, wide(instance_id).as_ptr(), 0) } != CR_SUCCESS {
        return (false, false);
    }
    unsafe { CM_Disable_DevNode(dev_inst, 0) };
    let (started, _, reboot) = devnode_state(dev_inst);
    (!started, reboot)
}

/// Restarts a device node in place so Windows tears down every open handle to it.
///
/// HidHide only filters `CreateFileW`, so an app that opened the DualSense before we enabled cloaking
/// keeps reading it. Restarting the node drops that handle; when the node returns ~150 ms later,
/// HidHide denies the app's reopen while our whitelisted process claims it.
pub fn restart_hid_device_node(instance_id: &str) -> bool {
    // 1. SetupAPI DIF_PROPERTYCHANGE / DICS_PROPCHANGE (stop + start), located directly by instance ID.
    if let Some((set, dev)) = open_device_info(instance_id) {
        if prop_change(&set, &dev, DICS_PROPCHANGE, DICS_FLAG_GLOBAL) {
            return true;
        }
    }

    // 2. CfgMgr32 remove + reset + re-enumerate.
    let id_w = wide(instance_id);
    let mut dev_inst = 0u32;
    if unsafe { CM_Locate_DevNodeW(&mut dev_inst, id_w.as_ptr(), 0) } != CR_SUCCESS {
        return false;
    }
    unsafe {
        CM_Query_And_Remove_SubTreeW(dev_inst, ptr::null_mut(), ptr::null_mut(), 0, CM_REMOVE_NO_RESTART);
        CM_Setup_DevNode(dev_inst, CM_SETUP_DEVNODE_RESET);
        CM_Setup_DevNode(dev_inst, CM_SETUP_DEVNODE_READY);
        CM_Reenumerate_DevNode(dev_inst, 0) == CR_SUCCESS
    }
}

/// An open overlapped HID handle plus the report sizes Windows requires for `ReadFile`/`WriteFile`.
pub struct HidDevice {
    handle: Handle,
    pub input_len: usize,
    pub output_len: usize,
    pub feature_len: usize,
}

impl HidDevice {
    fn open(path_w: &[u16], share_mode: u32) -> Result<Self, u32> {
        let h = unsafe {
            CreateFileW(
                path_w.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                share_mode,
                ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        let handle = Handle::new(h).ok_or_else(|| unsafe { GetLastError() })?;
        let (input_len, output_len, feature_len) = report_lengths(handle.raw()).unwrap_or((0, 0, 0));
        Ok(Self { handle, input_len, output_len, feature_len })
    }

    pub fn raw(&self) -> HANDLE {
        self.handle.raw()
    }

    /// Reading the calibration feature report (`0x05`) switches a Bluetooth DualSense from the 10-byte
    /// compatibility report (`0x01`) to the full 78-byte report (`0x31`) with IMU, touchpad and battery.
    fn request_full_bluetooth_reports(&self) {
        let mut buf = vec![0u8; self.feature_len.max(64)];
        buf[0] = 0x05;
        unsafe {
            HidD_GetFeature(self.raw(), buf.as_mut_ptr() as *mut c_void, buf.len() as u32);
        }
    }
}

/// `(input, output, feature)` report byte lengths from the HID descriptor.
fn report_lengths(h: HANDLE) -> Option<(usize, usize, usize)> {
    let mut pp = 0;
    if unsafe { HidD_GetPreparsedData(h, &mut pp) } == 0 {
        return None;
    }
    let mut caps: HIDP_CAPS = unsafe { mem::zeroed() };
    let status = unsafe { HidP_GetCaps(pp, &mut caps) };
    unsafe { HidD_FreePreparsedData(pp) };
    (status == HIDP_STATUS_SUCCESS).then_some((
        caps.InputReportByteLength as usize,
        caps.OutputReportByteLength as usize,
        caps.FeatureReportByteLength as usize,
    ))
}

/// Opens a DualSense for exclusive overlapped I/O.
///
/// If another app (Steam, a browser's Gamepad API) already holds a handle, the exclusive open fails
/// with `ERROR_SHARING_VIOLATION`; with `allow_bounce` (HidHide cloaking on) we restart the device node
/// to evict it and retry. HidHide must already be cloaking the device so the app cannot reopen it.
pub fn open_dualsense(dev: &DiscoveredDualSense, allow_bounce: bool, force_bounce: bool) -> Result<HidDevice, String> {
    let bluetooth = dev.transport_hint == TransportType::Bluetooth;

    // Windows 11 keeps paired Bluetooth pads "present" while they are switched off; only touch
    // (and possibly restart) a node that is actually streaming.
    if bluetooth && !is_streaming(&dev.device_path, 220) {
        return Err("Bluetooth DualSense is asleep or out of range".into());
    }

    let mut path_w = wide(&dev.device_path);
    let mut opened = if force_bounce { Err(0) } else { HidDevice::open(&path_w, 0) };

    if opened.is_err() && allow_bounce {
        restart_hid_device_node(&dev.instance_id);
        std::thread::sleep(Duration::from_millis(400));
        // The interface path can change when the node is re-enumerated.
        if let Some(fresh) = enumerate_dualsense_devices()
            .into_iter()
            .find(|d| d.instance_id.eq_ignore_ascii_case(&dev.instance_id))
        {
            path_w = wide(&fresh.device_path);
        }
        opened = HidDevice::open(&path_w, 0);
    }

    // A Windows-internal client can still hold the device: fall back to shared access
    // (HidHide keeps blocking every non-whitelisted user-mode app either way).
    let device = match opened {
        Ok(device) => device,
        Err(_) => HidDevice::open(&path_w, FILE_SHARE_READ | FILE_SHARE_WRITE)
            .map_err(|e| format!("Failed to open DualSense HID handle (Win32 error {e})"))?,
    };

    if bluetooth {
        device.request_full_bluetooth_reports();
    }
    Ok(device)
}

/// Local Bluetooth radios register `GUID_BLUETOOTH_RADIO_INTERFACE` (current drivers) or
/// `GUID_BTHPORT_DEVICE_INTERFACE` (older ones).
const RADIO_INTERFACES: [GUID; 2] = [
    GUID::from_u128(0x92383b0e_f90e_4ac9_8d44_8c2d0d0ebda2),
    GUID::from_u128(0x0850302a_b344_4fda_9be9_90576b8d46f0),
];
/// `IOCTL_BTH_DISCONNECT_DEVICE` (bthioctl.h): input is the remote `BTH_ADDR`.
const IOCTL_BTH_DISCONNECT_DEVICE: u32 = 0x0041_000C;

/// Bluetooth address of a paired controller, from its parent node
/// `BTHENUM\{...}_VID&0002054C_PID&0CE6\B&62612BF&0&D0BCC1221794_C00000000`.
pub fn bluetooth_address(parent_instance_id: &str) -> Option<u64> {
    let last = parent_instance_id.rsplit(['\\', '&']).next()?;
    let hex = last.split('_').next()?;
    if hex.len() != 12 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok().filter(|&a| a != 0)
}

/// Drops the Bluetooth link to `address` without turning the PC's Bluetooth off. A DualSense
/// switches itself off when its link drops, exactly like holding its PS button.
pub fn disconnect_bluetooth(address: u64) -> Result<(), String> {
    let mut error = None;
    let radios = RADIO_INTERFACES.iter().flat_map(|guid| {
        let set = DevInfoSet::new(Some(guid), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        set.map(|set| set.interfaces(guid).map(|(path, _)| path).collect::<Vec<_>>()).unwrap_or_default()
    });
    for path in radios {
        let h = unsafe {
            CreateFileW(
                wide(&path).as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        let Some(radio) = Handle::new(h) else {
            error = Some(unsafe { GetLastError() });
            continue;
        };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                radio.raw(),
                IOCTL_BTH_DISCONNECT_DEVICE,
                &address as *const u64 as *const c_void,
                mem::size_of::<u64>() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok != 0 {
            return Ok(());
        }
        error = Some(unsafe { GetLastError() });
    }
    Err(error.map_or_else(|| "no Bluetooth radio found".into(), |e| format!("Bluetooth error {e}")))
}

/// Returns `true` if the HID device delivers an input report within `timeout_ms`. Tells a live
/// Bluetooth DualSense apart from a powered-off "ghost" node without ever blocking longer than that.
pub fn is_streaming(device_path: &str, timeout_ms: u32) -> bool {
    let Ok(device) = HidDevice::open(&wide(device_path), FILE_SHARE_READ | FILE_SHARE_WRITE) else {
        return false;
    };
    let Some(event) = Event::new(true) else { return false };
    let mut buf = vec![0u8; device.input_len.max(128)];
    let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
    ov.hEvent = event.raw();
    let mut n = 0u32;
    unsafe {
        if ReadFile(device.raw(), buf.as_mut_ptr(), buf.len() as u32, &mut n, &mut ov) != 0 {
            return n > 0;
        }
        if GetLastError() != ERROR_IO_PENDING {
            return false;
        }
        if !event.wait(Duration::from_millis(timeout_ms as u64)) {
            CancelIoEx(device.raw(), &ov);
        }
        // Wait for completion (or for the cancel to land) before `ov`/`buf` go out of scope.
        GetOverlappedResult(device.raw(), &ov, &mut n, 1) != 0 && n > 0
    }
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

        // Virtual controller on ViGEmBus or Parsec -> Rejected
        assert_eq!(
            DiscoveredDualSense::matches_dualsense_instance(r"HID\VID_054C&PID_0CE6\1&VIGEMBUS", r"ROOT\VIGEMBUS\0000"),
            None
        );
        assert_eq!(
            DiscoveredDualSense::matches_dualsense_instance(r"HID\VID_054C&PID_0CE6\1&2233", r"PARSEC\VUD\0000"),
            None
        );
    }

    #[test]
    fn test_bluetooth_address_from_parent_id() {
        let parent = r"BTHENUM\{00001124-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0CE6\B&62612BF&0&D0BCC1221794_C00000000";
        assert_eq!(bluetooth_address(parent), Some(0xD0BC_C122_1794));
        assert_eq!(bluetooth_address(r"USB\VID_054C&PID_0CE6\9&545E2E8&0&1"), None);
        assert_eq!(bluetooth_address(""), None);
        // No device has this address: fails cleanly with or without a radio, and touches nothing.
        assert!(disconnect_bluetooth(0x0000_0000_0001).is_err());
    }

    #[test]
    fn test_enumeration_does_not_panic() {
        let _ = enumerate_dualsense_devices();
        let ids = known_dualsense_ids();
        assert!(ids.iter().all(|id| *id == id.to_ascii_uppercase()));
    }
}


