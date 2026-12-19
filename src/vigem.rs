//! Direct pure-Rust client for the `ViGEmBus` kernel driver.
//! Implements both Xbox 360 (`XUSB`) and full Extended DualShock 4 (`DS4_SUBMIT_REPORT_EX` with
//! Gyro, Accelerometer, and Touchpad) based on `nefarius/ViGEmClient/include/ViGEm/km/BusShared.h`.

use crate::dualsense::DualSenseState;
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::mem;
use std::ptr;
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS,
    GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

pub const GUID_DEVINTERFACE_BUSENUM_VIGEM: GUID = GUID {
    data1: 0x96E42B22,
    data2: 0xF5E9,
    data3: 0x42F8,
    data4: [0xB0, 0x43, 0xED, 0x0F, 0x93, 0x2F, 0x01, 0x4F],
};

pub const IOCTL_VIGEM_PLUGIN_TARGET: u32 = 0x2AA004;
pub const IOCTL_VIGEM_UNPLUG_TARGET: u32 = 0x2AA008;
pub const IOCTL_VIGEM_CHECK_VERSION: u32 = 0x2AA00C;
pub const IOCTL_VIGEM_WAIT_DEVICE_READY: u32 = 0x2AA010;

pub const IOCTL_XUSB_REQUEST_NOTIFICATION: u32 = 0x2AE804;
pub const IOCTL_XUSB_SUBMIT_REPORT: u32 = 0x2AA808;
pub const IOCTL_DS4_SUBMIT_REPORT: u32 = 0x2AA80C;
pub const IOCTL_DS4_REQUEST_NOTIFICATION: u32 = 0x2AA810;
pub const IOCTL_XUSB_GET_USER_INDEX: u32 = 0x2AE81C;

pub const TARGET_TYPE_XBOX360_WIRED: i32 = 0;
pub const TARGET_TYPE_DUALSHOCK4_WIRED: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EmulationTarget {
    Xbox360,
    DualShock4,
}

// XUSB Button Bitmasks
pub const XUSB_GAMEPAD_DPAD_UP: u16 = 0x0001;
pub const XUSB_GAMEPAD_DPAD_DOWN: u16 = 0x0002;
pub const XUSB_GAMEPAD_DPAD_LEFT: u16 = 0x0004;
pub const XUSB_GAMEPAD_DPAD_RIGHT: u16 = 0x0008;
pub const XUSB_GAMEPAD_START: u16 = 0x0010;
pub const XUSB_GAMEPAD_BACK: u16 = 0x0020;
pub const XUSB_GAMEPAD_LEFT_THUMB: u16 = 0x0040;
pub const XUSB_GAMEPAD_RIGHT_THUMB: u16 = 0x0080;
pub const XUSB_GAMEPAD_LEFT_SHOULDER: u16 = 0x0100;
pub const XUSB_GAMEPAD_RIGHT_SHOULDER: u16 = 0x0200;
pub const XUSB_GAMEPAD_GUIDE: u16 = 0x0400;
pub const XUSB_GAMEPAD_A: u16 = 0x1000;
pub const XUSB_GAMEPAD_B: u16 = 0x2000;
pub const XUSB_GAMEPAD_X: u16 = 0x4000;
pub const XUSB_GAMEPAD_Y: u16 = 0x8000;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XUsbReport {
    pub w_buttons: u16,
    pub b_left_trigger: u8,
    pub b_right_trigger: u8,
    pub s_thumb_lx: i16,
    pub s_thumb_ly: i16,
    pub s_thumb_rx: i16,
    pub s_thumb_ry: i16,
}

impl XUsbReport {
    pub fn from_dualsense(ds: &DualSenseState, deadzone: f32) -> Self {
        let mut buttons = 0u16;
        if ds.dpad_up {
            buttons |= XUSB_GAMEPAD_DPAD_UP;
        }
        if ds.dpad_down {
            buttons |= XUSB_GAMEPAD_DPAD_DOWN;
        }
        if ds.dpad_left {
            buttons |= XUSB_GAMEPAD_DPAD_LEFT;
        }
        if ds.dpad_right {
            buttons |= XUSB_GAMEPAD_DPAD_RIGHT;
        }
        if ds.options {
            buttons |= XUSB_GAMEPAD_START;
        }
        if ds.create {
            buttons |= XUSB_GAMEPAD_BACK;
        }
        if ds.l3 {
            buttons |= XUSB_GAMEPAD_LEFT_THUMB;
        }
        if ds.r3 {
            buttons |= XUSB_GAMEPAD_RIGHT_THUMB;
        }
        if ds.l1 {
            buttons |= XUSB_GAMEPAD_LEFT_SHOULDER;
        }
        if ds.r1 {
            buttons |= XUSB_GAMEPAD_RIGHT_SHOULDER;
        }
        if ds.ps {
            buttons |= XUSB_GAMEPAD_GUIDE;
        }
        if ds.cross {
            buttons |= XUSB_GAMEPAD_A;
        }
        if ds.circle {
            buttons |= XUSB_GAMEPAD_B;
        }
        if ds.square {
            buttons |= XUSB_GAMEPAD_X;
        }
        if ds.triangle {
            buttons |= XUSB_GAMEPAD_Y;
        }

        let (lx, ly) = DualSenseState::normalize_stick_xinput(ds.lx, ds.ly, deadzone);
        let (rx, ry) = DualSenseState::normalize_stick_xinput(ds.rx, ds.ry, deadzone);

        Self {
            w_buttons: buttons,
            b_left_trigger: ds.l2,
            b_right_trigger: ds.r2,
            s_thumb_lx: lx,
            s_thumb_ly: ly,
            s_thumb_rx: rx,
            s_thumb_ry: ry,
        }
    }
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct DS4Touch {
    pub b_packet_counter: u8,
    pub b_is_up_tracking_num1: u8,
    pub b_touch_data1: [u8; 3],
    pub b_is_up_tracking_num2: u8,
    pub b_touch_data2: [u8; 3],
}

impl Default for DS4Touch {
    fn default() -> Self {
        Self {
            b_packet_counter: 0,
            b_is_up_tracking_num1: 0x80,
            b_touch_data1: [0; 3],
            b_is_up_tracking_num2: 0x80,
            b_touch_data2: [0; 3],
        }
    }
}

/// Complete 63-byte Extended DualShock 4 Report (`DS4_REPORT_EX` in `ViGEm/Common.h`).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct DS4ReportEx {
    pub b_thumb_lx: u8,
    pub b_thumb_ly: u8,
    pub b_thumb_rx: u8,
    pub b_thumb_ry: u8,
    pub w_buttons: u16,
    pub b_special: u8,
    pub b_trigger_l: u8,
    pub b_trigger_r: u8,
    pub w_timestamp: u16,
    pub b_battery_lvl: u8,
    pub w_gyro_x: i16,
    pub w_gyro_y: i16,
    pub w_gyro_z: i16,
    pub w_accel_x: i16,
    pub w_accel_y: i16,
    pub w_accel_z: i16,
    pub _b_unknown1: [u8; 5],
    pub b_battery_lvl_special: u8,
    pub _b_unknown2: [u8; 2],
    pub b_touch_packets_n: u8,
    pub s_current_touch: DS4Touch,
    pub s_previous_touch: [DS4Touch; 2],
    pub _b_union_padding: [u8; 3], // Matches C union `UCHAR ReportBuffer[63]` in `ViGEm/Common.h`
}

impl Default for DS4ReportEx {
    fn default() -> Self {
        Self {
            b_thumb_lx: 0x80,
            b_thumb_ly: 0x80,
            b_thumb_rx: 0x80,
            b_thumb_ry: 0x80,
            w_buttons: 0x0008, // Neutral D-Pad
            b_special: 0,
            b_trigger_l: 0,
            b_trigger_r: 0,
            w_timestamp: 0,
            b_battery_lvl: 0xFF,
            w_gyro_x: 0,
            w_gyro_y: 0,
            w_gyro_z: 0,
            w_accel_x: 0,
            w_accel_y: 0,
            w_accel_z: 0,
            _b_unknown1: [0; 5],
            b_battery_lvl_special: 0x1A,
            _b_unknown2: [0; 2],
            b_touch_packets_n: 1,
            s_current_touch: DS4Touch::default(),
            s_previous_touch: [DS4Touch::default(); 2],
            _b_union_padding: [0; 3],
        }
    }
}

impl DS4ReportEx {
    pub fn from_dualsense(ds: &DualSenseState, deadzone: f32, packet_counter: u8) -> Self {
        let mut r = Self::default();
        let (lx, ly) = DualSenseState::normalize_stick_ds4(ds.lx, ds.ly, deadzone);
        let (rx, ry) = DualSenseState::normalize_stick_ds4(ds.rx, ds.ry, deadzone);
        r.b_thumb_lx = lx;
        r.b_thumb_ly = ly;
        r.b_thumb_rx = rx;
        r.b_thumb_ry = ry;

        let mut btns: u16 = (ds.dpad_hat & 0x0F) as u16;
        if ds.square {
            btns |= 1 << 4;
        }
        if ds.cross {
            btns |= 1 << 5;
        }
        if ds.circle {
            btns |= 1 << 6;
        }
        if ds.triangle {
            btns |= 1 << 7;
        }
        if ds.l1 {
            btns |= 1 << 8;
        }
        if ds.r1 {
            btns |= 1 << 9;
        }
        if ds.l2_btn || ds.l2 > 10 {
            btns |= 1 << 10;
        }
        if ds.r2_btn || ds.r2 > 10 {
            btns |= 1 << 11;
        }
        if ds.create {
            btns |= 1 << 12;
        }
        if ds.options {
            btns |= 1 << 13;
        }
        if ds.l3 {
            btns |= 1 << 14;
        }
        if ds.r3 {
            btns |= 1 << 15;
        }
        r.w_buttons = btns;

        let mut special = 0u8;
        if ds.ps {
            special |= 0x01;
        }
        if ds.touchpad_click {
            special |= 0x02;
        }
        r.b_special = special;
        r.b_trigger_l = ds.l2;
        r.b_trigger_r = ds.r2;

        r.w_gyro_x = ds.gyro_pitch;
        r.w_gyro_y = ds.gyro_yaw;
        r.w_gyro_z = ds.gyro_roll;
        r.w_accel_x = ds.accel_x;
        r.w_accel_y = ds.accel_y;
        r.w_accel_z = ds.accel_z;

        r.s_current_touch.b_packet_counter = packet_counter;
        r.s_current_touch.b_is_up_tracking_num1 =
            if ds.touch_1.active { 0 } else { 0x80 } | (ds.touch_1.id & 0x7F);
        r.s_current_touch.b_touch_data1 = [
            (ds.touch_1.x & 0xFF) as u8,
            (((ds.touch_1.x >> 8) & 0x0F) as u8) | (((ds.touch_1.y & 0x0F) as u8) << 4),
            ((ds.touch_1.y >> 4) & 0xFF) as u8,
        ];
        r.s_current_touch.b_is_up_tracking_num2 =
            if ds.touch_2.active { 0 } else { 0x80 } | (ds.touch_2.id & 0x7F);
        r.s_current_touch.b_touch_data2 = [
            (ds.touch_2.x & 0xFF) as u8,
            (((ds.touch_2.x >> 8) & 0x0F) as u8) | (((ds.touch_2.y & 0x0F) as u8) << 4),
            ((ds.touch_2.y >> 4) & 0xFF) as u8,
        ];

        r
    }
}

#[repr(C)]
struct VigemCheckVersion {
    size: u32,
    version: u32,
}

#[repr(C)]
struct VigemPluginTarget {
    size: u32,
    serial_no: u32,
    target_type: i32,
    vendor_id: u16,
    product_id: u16,
}

#[repr(C)]
struct VigemUnplugTarget {
    size: u32,
    serial_no: u32,
}

#[repr(C)]
struct VigemWaitDeviceReady {
    size: u32,
    serial_no: u32,
}

#[repr(C)]
struct XUsbSubmitReport {
    size: u32,
    serial_no: u32,
    report: XUsbReport,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XUsbRequestNotification {
    size: u32,
    serial_no: u32,
    large_motor: u8,
    small_motor: u8,
    led_number: u8,
}

#[repr(C)]
struct XUsbGetUserIndex {
    size: u32,
    serial_no: u32,
    user_index: u32,
}

#[repr(C, packed)]
struct DS4SubmitReportEx {
    size: u32,
    serial_no: u32,
    report: DS4ReportEx,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DS4RequestNotification {
    size: u32,
    serial_no: u32,
    small_motor: u8,
    large_motor: u8,
    lightbar_r: u8,
    lightbar_g: u8,
    lightbar_b: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForceFeedbackEvent {
    pub large_motor: u8,
    pub small_motor: u8,
    pub led_or_lightbar: Option<(u8, u8, u8)>,
}

pub struct VirtualController {
    bus_handle: HANDLE,
    io_event: HANDLE,
    notify_overlapped: Box<OVERLAPPED>,
    xusb_notify_buf: Box<XUsbRequestNotification>,
    ds4_notify_buf: Box<DS4RequestNotification>,
    notify_pending: bool,
    serial_no: u32,
    target_type: EmulationTarget,
    ds4_packet_counter: u8,
}

unsafe impl Send for VirtualController {}

impl VirtualController {
    /// Discovers the ViGEmBus device interface (`GUID_DEVINTERFACE_BUSENUM_VIGEM`) and connects.
    pub fn connect_and_plug(target_type: EmulationTarget) -> Result<Self, String> {
        let bus_path = Self::find_vigem_bus_path()?;
        let mut path_w: Vec<u16> = bus_path.encode_utf16().collect();
        path_w.push(0);

        let bus_handle = unsafe {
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
        if bus_handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "Failed to open ViGEmBus device handle (error {})",
                unsafe { GetLastError() }
            ));
        }

        let io_event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        let notify_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };

        let mut notify_overlapped: Box<OVERLAPPED> = Box::new(unsafe { mem::zeroed() });
        notify_overlapped.hEvent = notify_event;

        let mut vc = Self {
            bus_handle,
            io_event,
            notify_overlapped,
            xusb_notify_buf: Box::new(XUsbRequestNotification {
                size: mem::size_of::<XUsbRequestNotification>() as u32,
                serial_no: 0,
                large_motor: 0,
                small_motor: 0,
                led_number: 0,
            }),
            ds4_notify_buf: Box::new(DS4RequestNotification {
                size: mem::size_of::<DS4RequestNotification>() as u32,
                serial_no: 0,
                small_motor: 0,
                large_motor: 0,
                lightbar_r: 0,
                lightbar_g: 0,
                lightbar_b: 0,
            }),
            notify_pending: false,
            serial_no: 0,
            target_type,
            ds4_packet_counter: 0,
        };

        // 1. Check ViGEmBus version
        let mut ver = VigemCheckVersion {
            size: mem::size_of::<VigemCheckVersion>() as u32,
            version: 0x0001,
        };
        vc.sync_ioctl(
            IOCTL_VIGEM_CHECK_VERSION,
            &mut ver as *mut _ as *mut c_void,
            ver.size,
            ptr::null_mut(),
            0,
        )?;

        // 2. Plug in target on the lowest available serial slot (1..65535)
        let (t_code, vid, pid) = match target_type {
            EmulationTarget::Xbox360 => (TARGET_TYPE_XBOX360_WIRED, 0x045E, 0x028E),
            EmulationTarget::DualShock4 => (TARGET_TYPE_DUALSHOCK4_WIRED, 0x054C, 0x05C4),
        };

        let mut plugged_serial = 0u32;
        for candidate_serial in 1..=64 {
            let mut plug = VigemPluginTarget {
                size: mem::size_of::<VigemPluginTarget>() as u32,
                serial_no: candidate_serial,
                target_type: t_code,
                vendor_id: vid,
                product_id: pid,
            };
            if vc
                .sync_ioctl(
                    IOCTL_VIGEM_PLUGIN_TARGET,
                    &mut plug as *mut _ as *mut c_void,
                    plug.size,
                    ptr::null_mut(),
                    0,
                )
                .is_ok()
            {
                plugged_serial = candidate_serial;
                break;
            }
        }

        if plugged_serial == 0 {
            return Err("No free ViGEmBus virtual controller slots available".into());
        }
        vc.serial_no = plugged_serial;

        // 3. Wait until virtual device is ready to accept reports
        let mut wait = VigemWaitDeviceReady {
            size: mem::size_of::<VigemWaitDeviceReady>() as u32,
            serial_no: plugged_serial,
        };
        let _ = vc.sync_ioctl(
            IOCTL_VIGEM_WAIT_DEVICE_READY,
            &mut wait as *mut _ as *mut c_void,
            wait.size,
            ptr::null_mut(),
            0,
        );

        // 4. Arm asynchronous force-feedback notification request
        vc.arm_notification();

        Ok(vc)
    }

    pub fn is_bus_present() -> bool {
        Self::find_vigem_bus_path().is_ok()
    }

    fn find_vigem_bus_path() -> Result<String, String> {
        let dev_info = unsafe {
            SetupDiGetClassDevsW(
                &GUID_DEVINTERFACE_BUSENUM_VIGEM,
                ptr::null(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if dev_info == INVALID_HANDLE_VALUE as isize {
            return Err("SetupDiGetClassDevsW failed for ViGEmBus".into());
        }

        let mut iface_data: SP_DEVICE_INTERFACE_DATA = unsafe { mem::zeroed() };
        iface_data.cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;

        let ok = unsafe {
            SetupDiEnumDeviceInterfaces(
                dev_info,
                ptr::null(),
                &GUID_DEVINTERFACE_BUSENUM_VIGEM,
                0,
                &mut iface_data,
            )
        };
        if ok == 0 {
            unsafe {
                SetupDiDestroyDeviceInfoList(dev_info);
            }
            return Err("ViGEmBus driver interface not found. Please install ViGEmBus v1.22.0.".into());
        }

        let mut required_size: u32 = 0;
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

        let mut detail_buf = vec![0u8; required_size as usize];
        let detail_ptr = detail_buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        unsafe {
            // On 64-bit Windows, cbSize of SP_DEVICE_INTERFACE_DETAIL_DATA_W is 8
            (*detail_ptr).cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }

        let ok = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                detail_ptr,
                required_size,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        unsafe {
            SetupDiDestroyDeviceInfoList(dev_info);
        }
        if ok == 0 {
            return Err("SetupDiGetDeviceInterfaceDetailW failed for ViGEmBus".into());
        }

        // DevicePath starts at byte offset 4 (two u16s into the struct)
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
        Ok(String::from_utf16_lossy(&path_u16_slice[..end]))
    }

    fn sync_ioctl(
        &self,
        ioctl: u32,
        in_ptr: *mut c_void,
        in_size: u32,
        out_ptr: *mut c_void,
        out_size: u32,
    ) -> Result<u32, String> {
        let mut overlapped: OVERLAPPED = unsafe { mem::zeroed() };
        overlapped.hEvent = self.io_event;
        let mut transferred: u32 = 0;

        let res = unsafe {
            DeviceIoControl(
                self.bus_handle,
                ioctl,
                in_ptr,
                in_size,
                out_ptr,
                out_size,
                &mut transferred,
                &mut overlapped,
            )
        };
        if res == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(format!("ViGEm IOCTL 0x{:X} failed with error {}", ioctl, err));
            }
        }

        let ok = unsafe {
            GetOverlappedResult(self.bus_handle, &overlapped, &mut transferred, 1)
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            // In ViGEmBus `Ds4Pdo.cpp` / `XusbPdo.cpp`, `WdfIoQueueRetrieveNextRequest(_PendingUsbInRequests)`
            // returns `STATUS_NO_MORE_ENTRIES` (`ERROR_NO_MORE_ITEMS` = 259) when no USB Interrupt IN
            // IRP is currently queued by the OS/game. Official `ViGEmClient.cpp` treats this as success.
            if err == ERROR_NO_MORE_ITEMS
                && (ioctl == IOCTL_XUSB_SUBMIT_REPORT || ioctl == IOCTL_DS4_SUBMIT_REPORT)
            {
                return Ok(0);
            }
            return Err(format!(
                "ViGEm GetOverlappedResult 0x{:X} failed with error {}",
                ioctl, err
            ));
        }

        Ok(transferred)
    }

    pub fn target_type(&self) -> EmulationTarget {
        self.target_type
    }

    /// Queries the 0-based XInput UserIndex (`0` = Player 1, `1` = Player 2, etc.)
    /// when emulating an Xbox 360 controller.
    pub fn get_xinput_user_index(&self) -> Option<u32> {
        if self.target_type != EmulationTarget::Xbox360 || self.serial_no == 0 {
            return None;
        }
        let mut req = XUsbGetUserIndex {
            size: mem::size_of::<XUsbGetUserIndex>() as u32,
            serial_no: self.serial_no,
            user_index: 0,
        };
        let ptr = &mut req as *mut _ as *mut c_void;
        if self
            .sync_ioctl(IOCTL_XUSB_GET_USER_INDEX, ptr, req.size, ptr, req.size)
            .is_ok()
        {
            Some(req.user_index)
        } else {
            None
        }
    }

    /// Submits a parsed `DualSenseState` to the virtual controller with sub-millisecond latency.
    pub fn update_from_dualsense(&mut self, state: &DualSenseState, deadzone: f32) -> Result<(), String> {
        match self.target_type {
            EmulationTarget::Xbox360 => {
                let mut req = XUsbSubmitReport {
                    size: mem::size_of::<XUsbSubmitReport>() as u32,
                    serial_no: self.serial_no,
                    report: XUsbReport::from_dualsense(state, deadzone),
                };
                self.sync_ioctl(
                    IOCTL_XUSB_SUBMIT_REPORT,
                    &mut req as *mut _ as *mut c_void,
                    req.size,
                    ptr::null_mut(),
                    0,
                )?;
            }
            EmulationTarget::DualShock4 => {
                self.ds4_packet_counter = self.ds4_packet_counter.wrapping_add(1);
                let mut req = DS4SubmitReportEx {
                    size: mem::size_of::<DS4SubmitReportEx>() as u32,
                    serial_no: self.serial_no,
                    report: DS4ReportEx::from_dualsense(state, deadzone, self.ds4_packet_counter),
                };
                self.sync_ioctl(
                    IOCTL_DS4_SUBMIT_REPORT,
                    &mut req as *mut _ as *mut c_void,
                    req.size,
                    ptr::null_mut(),
                    0,
                )?;
            }
        }
        Ok(())
    }

    fn arm_notification(&mut self) {
        if self.notify_pending || self.serial_no == 0 {
            return;
        }
        let mut transferred = 0u32;
        match self.target_type {
            EmulationTarget::Xbox360 => {
                self.xusb_notify_buf.size = mem::size_of::<XUsbRequestNotification>() as u32;
                self.xusb_notify_buf.serial_no = self.serial_no;
                let ptr = &mut *self.xusb_notify_buf as *mut _ as *mut c_void;
                let sz = self.xusb_notify_buf.size;
                unsafe {
                    DeviceIoControl(
                        self.bus_handle,
                        IOCTL_XUSB_REQUEST_NOTIFICATION,
                        ptr,
                        sz,
                        ptr,
                        sz,
                        &mut transferred,
                        &mut *self.notify_overlapped,
                    );
                }
                self.notify_pending = true;
            }
            EmulationTarget::DualShock4 => {
                self.ds4_notify_buf.size = mem::size_of::<DS4RequestNotification>() as u32;
                self.ds4_notify_buf.serial_no = self.serial_no;
                let ptr = &mut *self.ds4_notify_buf as *mut _ as *mut c_void;
                let sz = self.ds4_notify_buf.size;
                unsafe {
                    DeviceIoControl(
                        self.bus_handle,
                        IOCTL_DS4_REQUEST_NOTIFICATION,
                        ptr,
                        sz,
                        ptr,
                        sz,
                        &mut transferred,
                        &mut *self.notify_overlapped,
                    );
                }
                self.notify_pending = true;
            }
        }
    }

    /// Non-blocking poll for force-feedback (rumble / LED) updates sent by the active game.
    pub fn poll_feedback(&mut self) -> Option<ForceFeedbackEvent> {
        if !self.notify_pending {
            self.arm_notification();
            return None;
        }

        let mut transferred = 0u32;
        let ok = unsafe {
            GetOverlappedResult(
                self.bus_handle,
                &*self.notify_overlapped,
                &mut transferred,
                0, // Non-blocking check
            )
        };

        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_INCOMPLETE && err != ERROR_IO_PENDING {
                self.notify_pending = false;
                self.arm_notification();
            }
            return None;
        }

        self.notify_pending = false;
        let ev = match self.target_type {
            EmulationTarget::Xbox360 => ForceFeedbackEvent {
                large_motor: self.xusb_notify_buf.large_motor,
                small_motor: self.xusb_notify_buf.small_motor,
                led_or_lightbar: None,
            },
            EmulationTarget::DualShock4 => ForceFeedbackEvent {
                large_motor: self.ds4_notify_buf.large_motor,
                small_motor: self.ds4_notify_buf.small_motor,
                led_or_lightbar: Some((
                    self.ds4_notify_buf.lightbar_r,
                    self.ds4_notify_buf.lightbar_g,
                    self.ds4_notify_buf.lightbar_b,
                )),
            },
        };

        // Re-arm immediately for next rumble update
        self.arm_notification();
        Some(ev)
    }

    pub fn unplug(&mut self) {
        if self.serial_no != 0 {
            if self.notify_pending {
                unsafe {
                    CancelIoEx(self.bus_handle, &*self.notify_overlapped);
                }
                self.notify_pending = false;
            }
            let mut req = VigemUnplugTarget {
                size: mem::size_of::<VigemUnplugTarget>() as u32,
                serial_no: self.serial_no,
            };
            let _ = self.sync_ioctl(
                IOCTL_VIGEM_UNPLUG_TARGET,
                &mut req as *mut _ as *mut c_void,
                req.size,
                ptr::null_mut(),
                0,
            );
            self.serial_no = 0;
        }
    }
}

impl Drop for VirtualController {
    fn drop(&mut self) {
        self.unplug();
        unsafe {
            if !self.io_event.is_null() && self.io_event != INVALID_HANDLE_VALUE {
                CloseHandle(self.io_event);
            }
            if !self.notify_overlapped.hEvent.is_null()
                && self.notify_overlapped.hEvent != INVALID_HANDLE_VALUE
            {
                CloseHandle(self.notify_overlapped.hEvent);
            }
            if !self.bus_handle.is_null() && self.bus_handle != INVALID_HANDLE_VALUE {
                CloseHandle(self.bus_handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vigem_struct_sizes_match_bus_shared_h() {
        assert_eq!(mem::size_of::<XUsbReport>(), 12);
        assert_eq!(mem::size_of::<XUsbSubmitReport>(), 20);
        assert_eq!(mem::size_of::<DS4ReportEx>(), 63);
        assert_eq!(mem::size_of::<DS4SubmitReportEx>(), 71);
        assert_eq!(mem::size_of::<VigemPluginTarget>(), 16);
    }

    #[test]
    fn test_live_vigem_xbox360_and_ds4_lifecycle() {
        if !VirtualController::is_bus_present() {
            return;
        }
        // 1. Test Virtual Xbox 360 Controller + UserIndex + Report Submission
        let mut x360 = VirtualController::connect_and_plug(EmulationTarget::Xbox360)
            .expect("Failed to plug virtual Xbox 360 controller into ViGEmBus");
        let ds_state = DualSenseState::default();
        x360.update_from_dualsense(&ds_state, 0.05)
            .expect("Failed to submit XUsbReport");
        let _slot = x360.get_xinput_user_index();
        x360.unplug();

        // 2. Test Virtual DualShock 4 Controller + Extended 63-byte Report Submission
        let mut ds4 = VirtualController::connect_and_plug(EmulationTarget::DualShock4)
            .expect("Failed to plug virtual DualShock 4 controller into ViGEmBus");
        ds4.update_from_dualsense(&ds_state, 0.05)
            .expect("Failed to submit DS4ReportEx");
        ds4.unplug();
    }
}
