//! Clean-room Sony DualSense (`054C:0CE6`) & DualSense Edge (`054C:0DF2`) HID protocol parser & builder.
//! Based on the public Linux kernel `hid-playstation` driver specification.

use crate::crc32::{sign_bt_output_crc32, validate_bt_input_crc32};
use serde::{Deserialize, Serialize};

pub const SONY_VID: u16 = 0x054C;
pub const DUALSENSE_PID: u16 = 0x0CE6;
pub const DUALSENSE_EDGE_PID: u16 = 0x0DF2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportType {
    Usb,
    Bluetooth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BatteryStatus {
    Discharging,
    Charging,
    Full,
    Unknown(u8),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchPoint {
    pub active: bool,
    pub id: u8,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualSenseState {
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    pub l2: u8,
    pub r2: u8,

    pub dpad_hat: u8,
    pub dpad_up: bool,
    pub dpad_down: bool,
    pub dpad_left: bool,
    pub dpad_right: bool,

    pub square: bool,
    pub cross: bool,
    pub circle: bool,
    pub triangle: bool,

    pub l1: bool,
    pub r1: bool,
    pub l2_btn: bool,
    pub r2_btn: bool,
    pub create: bool,
    pub options: bool,
    pub l3: bool,
    pub r3: bool,

    pub ps: bool,
    pub touchpad_click: bool,
    pub mute: bool,

    pub gyro_pitch: i16,
    pub gyro_yaw: i16,
    pub gyro_roll: i16,
    pub accel_x: i16,
    pub accel_y: i16,
    pub accel_z: i16,

    pub touch_1: TouchPoint,
    pub touch_2: TouchPoint,

    pub battery_percent: u8,
    pub battery_status: BatteryStatus,
}

impl Default for DualSenseState {
    fn default() -> Self {
        Self {
            lx: 0x80,
            ly: 0x80,
            rx: 0x80,
            ry: 0x80,
            l2: 0,
            r2: 0,
            dpad_hat: 0x08,
            dpad_up: false,
            dpad_down: false,
            dpad_left: false,
            dpad_right: false,
            square: false,
            cross: false,
            circle: false,
            triangle: false,
            l1: false,
            r1: false,
            l2_btn: false,
            r2_btn: false,
            create: false,
            options: false,
            l3: false,
            r3: false,
            ps: false,
            touchpad_click: false,
            mute: false,
            gyro_pitch: 0,
            gyro_yaw: 0,
            gyro_roll: 0,
            accel_x: 0,
            accel_y: 0,
            accel_z: 0,
            touch_1: TouchPoint::default(),
            touch_2: TouchPoint::default(),
            battery_percent: 100,
            battery_status: BatteryStatus::Discharging,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    TooShort,
    UnknownReportId(u8),
    CrcMismatch,
}

impl DualSenseState {
    /// Parses either a USB (`0x01`, 64 bytes) or Bluetooth (`0x31`, 78 bytes or basic `0x01` 10+ bytes) input report.
    pub fn parse_report(buf: &[u8]) -> Result<(Self, TransportType), ParseError> {
        if buf.is_empty() {
            return Err(ParseError::TooShort);
        }

        match buf[0] {
            0x01 => {
                // USB native report (64 bytes) or basic uninitialized Bluetooth report (10+ bytes)
                if buf.len() < 10 {
                    return Err(ParseError::TooShort);
                }
                let state = Self::parse_payload(&buf[1..]);
                Ok((state, TransportType::Usb))
            }
            0x31 => {
                // Full Native Bluetooth report (78 bytes)
                if buf.len() < 78 {
                    return Err(ParseError::TooShort);
                }
                let report_78: &[u8; 78] = buf[..78].try_into().unwrap();
                if !validate_bt_input_crc32(report_78) {
                    return Err(ParseError::CrcMismatch);
                }
                // In BT 0x31, byte 0 is 0x31, byte 1 is the BT header tag, so payload starts at offset 2
                let state = Self::parse_payload(&buf[2..74]);
                Ok((state, TransportType::Bluetooth))
            }
            other => Err(ParseError::UnknownReportId(other)),
        }
    }

    /// Parses the core DualSense payload starting at `Left Stick X` (byte 0 of slice).
    #[inline]
    fn parse_payload(p: &[u8]) -> Self {
        let mut s = Self::default();
        if p.len() < 9 {
            return s;
        }

        s.lx = p[0];
        s.ly = p[1];
        s.rx = p[2];
        s.ry = p[3];
        s.l2 = p[4];
        s.r2 = p[5];
        // p[6] is sequence counter

        let b0 = p[7];
        let hat = b0 & 0x0F;
        s.dpad_hat = if hat > 7 { 8 } else { hat };
        s.dpad_up = matches!(hat, 0 | 1 | 7);
        s.dpad_right = matches!(hat, 1 | 2 | 3);
        s.dpad_down = matches!(hat, 3 | 4 | 5);
        s.dpad_left = matches!(hat, 5 | 6 | 7);

        s.square = (b0 & 0x10) != 0;
        s.cross = (b0 & 0x20) != 0;
        s.circle = (b0 & 0x40) != 0;
        s.triangle = (b0 & 0x80) != 0;

        let b1 = p[8];
        s.l1 = (b1 & 0x01) != 0;
        s.r1 = (b1 & 0x02) != 0;
        s.l2_btn = (b1 & 0x04) != 0;
        s.r2_btn = (b1 & 0x08) != 0;
        s.create = (b1 & 0x10) != 0;
        s.options = (b1 & 0x20) != 0;
        s.l3 = (b1 & 0x40) != 0;
        s.r3 = (b1 & 0x80) != 0;

        if p.len() >= 10 {
            let b2 = p[9];
            s.ps = (b2 & 0x01) != 0;
            s.touchpad_click = (b2 & 0x02) != 0;
            s.mute = (b2 & 0x04) != 0;
        }

        // IMU (Gyroscope + Accelerometer) at payload offset 15..27 (USB bytes 16..28)
        if p.len() >= 27 {
            s.gyro_pitch = i16::from_le_bytes([p[15], p[16]]);
            s.gyro_yaw = i16::from_le_bytes([p[17], p[18]]);
            s.gyro_roll = i16::from_le_bytes([p[19], p[20]]);
            s.accel_x = i16::from_le_bytes([p[21], p[22]]);
            s.accel_y = i16::from_le_bytes([p[23], p[24]]);
            s.accel_z = i16::from_le_bytes([p[25], p[26]]);
        }

        // Touchpad points at payload offset 32..40 (USB bytes 33..41)
        if p.len() >= 40 {
            s.touch_1 = Self::parse_touch(&p[32..36]);
            s.touch_2 = Self::parse_touch(&p[36..40]);
        }

        // Battery at payload offset 52 (USB byte 53, BT byte 54)
        if p.len() >= 53 {
            let bat = p[52];
            let level_nibble = bat & 0x0F;
            let status_nibble = (bat >> 4) & 0x0F;
            s.battery_percent = ((level_nibble as u16 * 10 + 5).min(100)) as u8;
            s.battery_status = match status_nibble {
                0x00 => BatteryStatus::Discharging,
                0x01 => BatteryStatus::Charging,
                0x02 => BatteryStatus::Full,
                other => BatteryStatus::Unknown(other),
            };
        }

        s
    }

    #[inline]
    fn parse_touch(t: &[u8]) -> TouchPoint {
        let active = (t[0] & 0x80) == 0;
        let id = t[0] & 0x7F;
        let x = (t[1] as u16) | (((t[2] & 0x0F) as u16) << 8);
        let y = ((t[2] >> 4) as u16) | ((t[3] as u16) << 4);
        TouchPoint { active, id, x, y }
    }

    /// Converts an 8-bit DualSense stick pair `(raw_x, raw_y)` (where `128` is center and `0` is top/left)
    /// into signed 16-bit XInput coordinates `(i16, i16)` (where `+32767` is top/right) with radial deadzone.
    #[inline]
    pub fn normalize_stick_xinput(raw_x: u8, raw_y: u8, deadzone_ratio: f32) -> (i16, i16) {
        let nx = if raw_x >= 128 {
            (raw_x as f32 - 128.0) / 127.0
        } else {
            (raw_x as f32 - 128.0) / 128.0
        };
        // Invert Y so Up (0) becomes +1.0 for XInput
        let ny = if raw_y >= 128 {
            (128.0 - raw_y as f32) / 127.0
        } else {
            (128.0 - raw_y as f32) / 128.0
        };

        let mag = (nx * nx + ny * ny).sqrt();
        if mag <= deadzone_ratio || mag == 0.0 {
            return (0, 0);
        }

        let scaled_mag = ((mag - deadzone_ratio) / (1.0 - deadzone_ratio)).min(1.0);
        let scale = scaled_mag / mag;
        let out_x = (nx * scale * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        let out_y = (ny * scale * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        (out_x, out_y)
    }

    /// Applies the radial anti-drift deadzone to an 8-bit DualSense stick pair `(raw_x, raw_y)`
    /// and returns a clean 8-bit DualShock 4 stick pair `(u8, u8)` centered at `0x80` (`128`).
    #[inline]
    pub fn normalize_stick_ds4(raw_x: u8, raw_y: u8, deadzone_ratio: f32) -> (u8, u8) {
        let nx = (raw_x as f32 - 128.0) / 127.5;
        let ny = (raw_y as f32 - 128.0) / 127.5;
        let mag = (nx * nx + ny * ny).sqrt();
        if mag <= deadzone_ratio || mag == 0.0 {
            return (0x80, 0x80);
        }
        let scaled_mag = ((mag - deadzone_ratio) / (1.0 - deadzone_ratio)).min(1.0);
        let scale = scaled_mag / mag;
        let out_x = (128.0 + nx * scale * 127.5).round().clamp(0.0, 255.0) as u8;
        let out_y = (128.0 + ny * scale * 127.5).round().clamp(0.0, 255.0) as u8;
        (out_x, out_y)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerPreset {
    Off,
    Rigid,
    WeaponClick,
    GameCubeClick,
}

impl TriggerPreset {
    /// Returns the 11-byte DualSense adaptive trigger effect block.
    pub fn to_bytes(self) -> [u8; 11] {
        match self {
            TriggerPreset::Off => [0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            TriggerPreset::Rigid => [0x01, 30, 180, 0, 0, 0, 0, 0, 0, 0, 0],
            TriggerPreset::WeaponClick => [0x02, 45, 130, 220, 0, 0, 0, 0, 0, 0, 0],
            TriggerPreset::GameCubeClick => [0x02, 145, 215, 255, 0, 0, 0, 0, 0, 0, 0],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualSenseOutputState {
    pub right_rumble: u8, // High-frequency small motor
    pub left_rumble: u8,  // Low-frequency heavy motor
    pub lightbar_r: u8,
    pub lightbar_g: u8,
    pub lightbar_b: u8,
    pub player_leds: u8,  // 0x04 = center LED (Player 1)
    pub mic_mute_led: u8, // 0 = Off, 1 = On, 2 = Pulse
    pub right_trigger: TriggerPreset,
    pub left_trigger: TriggerPreset,
}

impl Default for DualSenseOutputState {
    fn default() -> Self {
        Self {
            right_rumble: 0,
            left_rumble: 0,
            lightbar_r: 0,
            lightbar_g: 70,
            lightbar_b: 200,
            player_leds: 0x04, // Center player 1 LED
            mic_mute_led: 0,
            right_trigger: TriggerPreset::Off,
            left_trigger: TriggerPreset::Off,
        }
    }
}

impl DualSenseOutputState {
    /// Populates the 47-byte core output state structure starting at `valid_flag0`.
    fn write_core_payload(&self, dst: &mut [u8]) {
        // valid_flag0:
        // 0x01 = Compat vibration
        // 0x02 = Haptics select (use standard rumble motors)
        // 0x04 = Right trigger effect
        // 0x08 = Left trigger effect
        dst[0] = 0x01 | 0x02 | 0x04 | 0x08;

        // valid_flag1:
        // 0x01 = Mic mute LED
        // 0x04 = Lightbar RGB
        // 0x10 = Player indicator LEDs
        dst[1] = 0x01 | 0x04 | 0x10;

        dst[2] = self.right_rumble;
        dst[3] = self.left_rumble;

        // Headphone / speaker / mic volumes untouched (0)
        dst[8] = self.mic_mute_led;

        // Right trigger effect at payload[10..21]
        let rt = self.right_trigger.to_bytes();
        dst[10..21].copy_from_slice(&rt);

        // Left trigger effect at payload[21..32]
        let lt = self.left_trigger.to_bytes();
        dst[21..32].copy_from_slice(&lt);

        // valid_flag2 at payload[38] (0x02 = LED brightness)
        dst[38] = 0x02;
        dst[42] = 0x02; // Medium/Low brightness

        // Player LEDs at payload[43]
        dst[43] = self.player_leds & 0x1F;

        // Lightbar R, G, B at payload[44..47]
        dst[44] = self.lightbar_r;
        dst[45] = self.lightbar_g;
        dst[46] = self.lightbar_b;
    }

    /// Builds a 64-byte USB Output Report (`0x02`).
    pub fn build_usb_report(&self) -> [u8; 64] {
        let mut buf = [0u8; 64];
        buf[0] = 0x02;
        self.write_core_payload(&mut buf[1..48]);
        buf
    }

    /// Builds a 78-byte Bluetooth Output Report (`0x31`) with trailing `0xA2`-seeded IEEE CRC-32.
    pub fn build_bt_report(&self, seq: u8) -> [u8; 78] {
        let mut buf = [0u8; 78];
        buf[0] = 0x31;
        buf[1] = ((seq & 0x0F) << 4) | 0x02; // High nibble: seq, Low nibble: 0x02 HID output tag
        self.write_core_payload(&mut buf[2..49]);
        sign_bt_output_crc32(&mut buf);
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crc32::compute_seeded_crc32;

    #[test]
    fn test_usb_report_parsing() {
        let mut usb = [0u8; 64];
        usb[0] = 0x01;
        usb[1] = 0x80; // LX
        usb[2] = 0x00; // LY Full Up
        usb[3] = 0xFF; // RX Full Right
        usb[4] = 0x80; // RY
        usb[5] = 200;  // L2
        usb[6] = 100;  // R2
        usb[8] = 0x20 | 0x02; // Cross + D-Pad Right
        usb[9] = 0x01 | 0x20; // L1 + Options
        usb[10] = 0x01;       // PS Button
        usb[53] = 0x18;       // Charging (1), Level 8 (~85%)

        let (state, transport) = DualSenseState::parse_report(&usb).unwrap();
        assert_eq!(transport, TransportType::Usb);
        assert!(state.cross);
        assert!(state.dpad_right);
        assert!(!state.dpad_up);
        assert!(state.l1);
        assert!(state.options);
        assert!(state.ps);
        assert_eq!(state.l2, 200);
        assert_eq!(state.r2, 100);
        assert_eq!(state.battery_status, BatteryStatus::Charging);
        assert_eq!(state.battery_percent, 85);

        let (lx, ly) = DualSenseState::normalize_stick_xinput(state.lx, state.ly, 0.05);
        assert_eq!(lx, 0);
        assert_eq!(ly, 32767);
    }

    #[test]
    fn test_bt_report_parsing_and_offset_shift() {
        let mut bt = [0u8; 78];
        bt[0] = 0x31;
        bt[1] = 0x02;
        bt[2] = 0x80; // LX (+1 shift compared to USB)
        bt[3] = 0x80; // LY
        bt[4] = 0x80; // RX
        bt[5] = 0x80; // RY
        bt[6] = 255;  // L2
        bt[7] = 128;  // R2
        bt[9] = 0x80; // Triangle (+1 shift compared to USB byte 8)

        let crc = compute_seeded_crc32(0xA1, &bt[..74]).to_le_bytes();
        bt[74..78].copy_from_slice(&crc);

        let (state, transport) = DualSenseState::parse_report(&bt).unwrap();
        assert_eq!(transport, TransportType::Bluetooth);
        assert!(state.triangle);
        assert_eq!(state.l2, 255);
        assert_eq!(state.r2, 128);
    }
}
