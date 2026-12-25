//! Plug-and-Play side of the DualSense: finding and opening it, making other apps let go of it, and
//! turning it off over Bluetooth.

use crate::dualsense::TransportType;
use crate::win::{from_wide, wide, Event, Handle, SHARED};
use std::ffi::c_void;
use std::time::Duration;
use std::{mem, ptr, thread};
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Disable_DevNode, CM_Enable_DevNode, CM_Get_DevNode_Registry_PropertyW, CM_Get_Device_IDW, CM_Get_Parent,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW, CM_DISABLE_UI_NOT_OK, CM_DRP_ADDRESS,
    CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidP_GetCaps, HIDP_CAPS, HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Devices::Usb::{
    GUID_DEVINTERFACE_USB_HUB, IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX, IOCTL_USB_HUB_CYCLE_PORT,
    USB_CYCLE_PORT_PARAMS, USB_NODE_CONNECTION_INFORMATION_EX,
};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_IO_PENDING, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, FILE_FLAG_OVERLAPPED};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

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
    /// Its device node, valid while it's connected.
    node: u32,
    device_path: String,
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
            Some(DiscoveredDualSense {
                node: dev.DevInst,
                device_path,
                instance_id,
                parent_instance_id,
                is_edge,
                transport_hint,
            })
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

fn parent(node: u32) -> Option<u32> {
    let mut parent = 0;
    (unsafe { CM_Get_Parent(&mut parent, node, 0) } == CR_SUCCESS).then_some(parent)
}

fn parent_instance_id(node: u32) -> Option<String> {
    let mut buf = [0u16; 256];
    let ok = unsafe { CM_Get_Device_IDW(parent(node)?, buf.as_mut_ptr(), buf.len() as u32, 0) } == CR_SUCCESS;
    ok.then(|| from_wide(&buf))
}

/// Restarts a controller's device, for which every app has to let go of it. Windows 11 itself (Explorer
/// and DWM) does, since it opens every gamepad that isn't hidden. An app that doesn't, such as Steam, makes
/// Windows refuse the restart after about 5 s; then nothing changes and this returns `false`.
pub fn restart(dev: &DiscoveredDualSense) -> bool {
    unsafe {
        CM_Disable_DevNode(dev.node, CM_DISABLE_UI_NOT_OK) == CR_SUCCESS
            && CM_Enable_DevNode(dev.node, 0) == CR_SUCCESS
    }
}

/// Unplugs a USB controller and plugs it back in, in software. Every app loses it, and if HidHide hides it
/// none can open it when it returns, about a second later. Needs administrator rights.
pub fn replug(dev: &DiscoveredDualSense) -> bool {
    let Some((hub, port)) = usb_port(dev) else { return false };
    let mut params = USB_CYCLE_PORT_PARAMS { ConnectionIndex: port, StatusReturned: 0 };
    let done = unsafe { hub.ioctl(IOCTL_USB_HUB_CYCLE_PORT, &{ params }, &mut params) }.is_ok();
    // The old device lingers for a moment; wait it out (2 s at most) so it isn't taken for the new one.
    for _ in 0..200 {
        if !done || Handle::open_device(&dev.device_path, SHARED, 0).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    done
}

/// The hub that a USB controller is plugged into and the number of its port there.
fn usb_port(dev: &DiscoveredDualSense) -> Option<(Handle, u32)> {
    let set = DevInfoSet::new(Some(&GUID_DEVINTERFACE_USB_HUB), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE)?;
    let hubs: Vec<_> = set.interfaces(&GUID_DEVINTERFACE_USB_HUB).collect();
    // The HID device belongs to the USB device in a port of the closest hub above it.
    let mut node = dev.node;
    let hub = loop {
        let parent = parent(node)?;
        if let Some((path, _)) = hubs.iter().find(|(_, hub)| hub.DevInst == parent) {
            break Handle::open_device(path, SHARED, 0).ok()?;
        }
        node = parent;
    };
    let (mut port, mut len) = (0u32, mem::size_of::<u32>() as u32);
    let port_ptr = (&mut port as *mut u32).cast();
    if unsafe { CM_Get_DevNode_Registry_PropertyW(node, CM_DRP_ADDRESS, ptr::null_mut(), port_ptr, &mut len, 0) } != CR_SUCCESS {
        return None;
    }
    // Ask the hub what is in that port, so that no other device can ever get cut off.
    let mut info: USB_NODE_CONNECTION_INFORMATION_EX = unsafe { mem::zeroed() };
    info.ConnectionIndex = port;
    unsafe { hub.ioctl(IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX, &{ info }, &mut info) }.ok()?;
    let (vid, pid) = (info.DeviceDescriptor.idVendor, info.DeviceDescriptor.idProduct);
    (vid == 0x054C && matches!(pid, 0x0CE6 | 0x0DF2)).then_some((hub, port))
}

/// An open overlapped HID handle plus the report sizes Windows requires for `ReadFile`/`WriteFile`.
pub struct HidDevice {
    handle: Handle,
    /// Whether no other app has the controller open.
    pub exclusive: bool,
    pub input_len: usize,
    pub output_len: usize,
    pub feature_len: usize,
}

impl HidDevice {
    /// `exclusive` succeeds only if no other app has the controller open, and keeps it that way.
    pub fn open(dev: &DiscoveredDualSense, exclusive: bool) -> Option<Self> {
        let share_mode = if exclusive { 0 } else { SHARED };
        let handle = Handle::open_device(&dev.device_path, share_mode, FILE_FLAG_OVERLAPPED).ok()?;
        let (input_len, output_len, feature_len) = report_lengths(handle.raw()).unwrap_or((0, 0, 0));
        Some(Self { handle, exclusive, input_len, output_len, feature_len })
    }

    pub fn raw(&self) -> HANDLE {
        self.handle.raw()
    }

    /// Reading the calibration feature report (`0x05`) switches a Bluetooth DualSense from the 10-byte
    /// compatibility report (`0x01`) to the full 78-byte report (`0x31`) with IMU, touchpad and battery.
    pub fn request_full_bluetooth_reports(&self) {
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
        let result = Handle::open_device(&path, SHARED, 0)
            .and_then(|radio| unsafe { radio.ioctl(IOCTL_BTH_DISCONNECT_DEVICE, &address, &mut ()) });
        match result {
            Ok(_) => return Ok(()),
            Err(e) => error = Some(e),
        }
    }
    Err(error.map_or_else(|| "no Bluetooth radio found".into(), |e| format!("Bluetooth error {e}")))
}

/// Whether the controller sends an input report within 220 ms. Windows 11 keeps paired Bluetooth pads
/// "present" while they are switched off.
pub fn is_streaming(dev: &DiscoveredDualSense) -> bool {
    let Some(device) = HidDevice::open(dev, false) else { return false };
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
        if !event.wait(Duration::from_millis(220)) {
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
    fn test_live_usb_port_lookup() {
        for dev in enumerate_dualsense_devices().iter().filter(|dev| dev.transport_hint == TransportType::Usb) {
            assert!(usb_port(dev).is_some(), "no USB port found for {}", dev.instance_id);
        }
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


