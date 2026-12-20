//! Clean-room Sony DualSense (`054C:0CE6`) & DualSense Edge (`054C:0DF2`) HID protocol parser & builder.
//! Based on the public Linux kernel `hid-playstation` driver specification.

use crate::crc32::{sign_bt_output_crc32, validate_bt_input_crc32};
use serde::{Deserialize, Serialize};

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
    /// Every face/shoulder/system button as one bit field (no D-pad), for cheap idle checks.
    pub buttons: u32,

    pub gyro_pitch: i16,
    pub gyro_yaw: i16,
    pub gyro_roll: i16,
    pub accel_x: i16,
    pub accel_y: i16,
    pub accel_z: i16,

    /// IMU sample time in 0.33 µs ticks (wraps).
    pub sensor_timestamp: u32,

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
            buttons: 0,
            gyro_pitch: 0,
            gyro_yaw: 0,
            gyro_roll: 0,
            accel_x: 0,
            accel_y: 0,
            accel_z: 0,
            sensor_timestamp: 0,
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
    /// Parses one input report. `transport` comes from enumeration: report `0x01` means different
    /// things on USB (full 64-byte report) and Bluetooth (10-byte DS4-style compatibility report sent
    /// until the pad is switched to full `0x31` reports).
    pub fn parse_report(buf: &[u8], transport: TransportType) -> Result<Self, ParseError> {
        match (buf.first().copied(), transport) {
            (None, _) => Err(ParseError::TooShort),
            (Some(0x01), TransportType::Usb) if buf.len() >= 11 => Ok(Self::parse_full(&buf[1..])),
            (Some(0x01), TransportType::Bluetooth) if buf.len() >= 10 => Ok(Self::parse_bt_basic(&buf[1..10])),
            (Some(0x31), _) if buf.len() >= 78 => {
                let report_78: &[u8; 78] = buf[..78].try_into().map_err(|_| ParseError::TooShort)?;
                if !validate_bt_input_crc32(report_78) {
                    return Err(ParseError::CrcMismatch);
                }
                // Byte 1 is the Bluetooth header tag; the payload matches USB from byte 2.
                Ok(Self::parse_full(&buf[2..74]))
            }
            (Some(0x01 | 0x31), _) => Err(ParseError::TooShort),
            (Some(other), _) => Err(ParseError::UnknownReportId(other)),
        }
    }

    /// Decodes the three button bytes shared by every report layout.
    #[inline]
    fn set_buttons(&mut self, b0: u8, b1: u8, b2: u8) {
        let hat = b0 & 0x0F;
        self.dpad_hat = if hat > 7 { 8 } else { hat };
        self.dpad_up = matches!(hat, 0 | 1 | 7);
        self.dpad_right = matches!(hat, 1..=3);
        self.dpad_down = matches!(hat, 3..=5);
        self.dpad_left = matches!(hat, 5..=7);

        self.square = b0 & 0x10 != 0;
        self.cross = b0 & 0x20 != 0;
        self.circle = b0 & 0x40 != 0;
        self.triangle = b0 & 0x80 != 0;

        self.l1 = b1 & 0x01 != 0;
        self.r1 = b1 & 0x02 != 0;
        self.l2_btn = b1 & 0x04 != 0;
        self.r2_btn = b1 & 0x08 != 0;
        self.create = b1 & 0x10 != 0;
        self.options = b1 & 0x20 != 0;
        self.l3 = b1 & 0x40 != 0;
        self.r3 = b1 & 0x80 != 0;

        self.ps = b2 & 0x01 != 0;
        self.touchpad_click = b2 & 0x02 != 0;
        self.mute = b2 & 0x04 != 0;
        self.buttons = (b0 >> 4) as u32 | (b1 as u32) << 4 | ((b2 & 0x07) as u32) << 12;
    }

    /// Nobody is touching the controller: no buttons, sticks resting, triggers and touchpad released.
    /// Generous stick margins so a drifting stick still counts as resting.
    pub fn is_idle(&self) -> bool {
        let resting = |v: u8| v.abs_diff(0x80) <= 40;
        self.buttons == 0
            && self.dpad_hat == 8
            && self.l2 < 30
            && self.r2 < 30
            && resting(self.lx)
            && resting(self.ly)
            && resting(self.rx)
            && resting(self.ry)
            && !self.touch_1.active
    }

    /// Bluetooth compatibility report payload: sticks, 3 button bytes (last one carries a 6-bit
    /// counter above PS/touchpad), then L2/R2.
    #[inline]
    fn parse_bt_basic(p: &[u8]) -> Self {
        let mut s = Self { lx: p[0], ly: p[1], rx: p[2], ry: p[3], l2: p[7], r2: p[8], ..Self::default() };
        s.set_buttons(p[4], p[5], p[6] & 0x03);
        s
    }

    /// Full report payload starting at `Left Stick X` (USB byte 1 / Bluetooth `0x31` byte 2),
    /// laid out as Linux `hid-playstation`'s `struct dualsense_input_report`.
    #[inline]
    fn parse_full(p: &[u8]) -> Self {
        let mut s = Self::default();
        if p.len() < 10 {
            return s;
        }
        (s.lx, s.ly, s.rx, s.ry, s.l2, s.r2) = (p[0], p[1], p[2], p[3], p[4], p[5]);
        // p[6] is the report sequence counter.
        s.set_buttons(p[7], p[8], p[9]);

        if p.len() >= 31 {
            let le16 = |i: usize| i16::from_le_bytes([p[i], p[i + 1]]);
            s.gyro_pitch = le16(15);
            s.gyro_yaw = le16(17);
            s.gyro_roll = le16(19);
            s.accel_x = le16(21);
            s.accel_y = le16(23);
            s.accel_z = le16(25);
            s.sensor_timestamp = u32::from_le_bytes([p[27], p[28], p[29], p[30]]);
        }

        if p.len() >= 40 {
            s.touch_1 = Self::parse_touch(&p[32..36]);
            s.touch_2 = Self::parse_touch(&p[36..40]);
        }

        if p.len() >= 53 {
            let bat = p[52];
            s.battery_percent = ((bat & 0x0F) as u16 * 10 + 5).min(100) as u8;
            s.battery_status = match bat >> 4 {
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

/// Lightbar setting. A game's own color (DualShock 4 mode) overrides the color presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lightbar {
    Blue,
    Red,
    Green,
    Purple,
    Orange,
    White,
    Battery,
    Off,
}

impl Lightbar {
    pub fn rgb(self, game: Option<(u8, u8, u8)>, battery_percent: u8) -> (u8, u8, u8) {
        let preset = match self {
            Lightbar::Off => return (0, 0, 0),
            // Red at empty, green at full.
            Lightbar::Battery => {
                let p = battery_percent.min(100) as u16;
                return ((2 * (100 - p)).min(200) as u8, (2 * p).min(200) as u8, 0);
            }
            Lightbar::Blue => (0, 70, 200),
            Lightbar::Red => (200, 0, 0),
            Lightbar::Green => (0, 180, 40),
            Lightbar::Purple => (120, 0, 200),
            Lightbar::Orange => (220, 80, 0),
            Lightbar::White => (150, 150, 150),
        };
        game.unwrap_or(preset)
    }
}

/// Player-indicator LED pattern for a 0-based XInput slot (same patterns as a PS5 / Linux `hid-playstation`).
pub fn player_leds_for_slot(slot: u32) -> u8 {
    const PATTERNS: [u8; 4] = [0b00100, 0b01010, 0b10101, 0b11011];
    PATTERNS.get(slot as usize).copied().unwrap_or(0b11111)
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

    /// Builds the USB Output Report (`0x02`): report ID + 47-byte payload. The caller zero-pads it to
    /// the device's `OutputReportByteLength`, which Windows requires for `WriteFile`.
    pub fn build_usb_report(&self) -> [u8; 48] {
        let mut buf = [0u8; 48];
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

        let state = DualSenseState::parse_report(&usb, TransportType::Usb).unwrap();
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

        let state = DualSenseState::parse_report(&bt, TransportType::Bluetooth).unwrap();
        assert!(state.triangle);
        assert_eq!(state.l2, 255);
        assert_eq!(state.r2, 128);

        // Corrupted CRC is rejected instead of producing phantom input.
        bt[9] ^= 0x01;
        assert_eq!(
            DualSenseState::parse_report(&bt, TransportType::Bluetooth),
            Err(ParseError::CrcMismatch)
        );
    }

    #[test]
    fn test_bt_basic_report_uses_ds4_layout() {
        // Windows zero-pads short reports to InputReportByteLength (78 on Bluetooth).
        let mut bt = [0u8; 78];
        bt[0] = 0x01;
        bt[1] = 0x80; // LX
        bt[2] = 0x00; // LY full up
        bt[3] = 0x80;
        bt[4] = 0x80;
        bt[5] = 0x20 | 0x08; // Cross + neutral hat
        bt[6] = 0x02; // R1
        bt[7] = 0x01 | 0xFC; // PS + counter bits (must not leak into mute)
        bt[8] = 10; // L2
        bt[9] = 250; // R2

        let s = DualSenseState::parse_report(&bt, TransportType::Bluetooth).unwrap();
        assert!(s.cross && s.r1 && s.ps);
        assert!(!s.mute && !s.touchpad_click && !s.dpad_up);
        assert_eq!((s.l2, s.r2, s.ly), (10, 250, 0));

        // The same bytes on USB are the full layout, where byte 5 is the L2 axis.
        let usb = DualSenseState::parse_report(&bt, TransportType::Usb).unwrap();
        assert_eq!(usb.l2, 0x28);
    }

    #[test]
    fn test_output_reports_layout() {
        let out = DualSenseOutputState { left_rumble: 7, right_rumble: 9, ..Default::default() };
        let usb = out.build_usb_report();
        assert_eq!((usb[0], usb[3], usb[4]), (0x02, 9, 7));
        let bt = out.build_bt_report(3);
        assert_eq!((bt[0], bt[1] >> 4), (0x31, 3));
        assert_eq!(compute_seeded_crc32(0xA2, &bt[..74]).to_le_bytes(), bt[74..78]);
        assert_eq!(player_leds_for_slot(0), 0b00100);
        assert_eq!(player_leds_for_slot(9), 0b11111);
    }

    #[test]
    fn test_idle_detection_and_lightbar() {
        let mut usb = [0u8; 64];
        usb[0] = 0x01;
        usb[1..5].copy_from_slice(&[0x80, 0x7A, 0x9C, 0x80]); // slightly drifting sticks
        usb[8] = 0x08; // neutral hat
        usb[33] = 0x80; // touch 1 inactive
        let s = DualSenseState::parse_report(&usb, TransportType::Usb).unwrap();
        assert!(s.is_idle());
        usb[10] = 0x04; // mute button
        assert!(!DualSenseState::parse_report(&usb, TransportType::Usb).unwrap().is_idle());
        usb[10] = 0;
        usb[3] = 0xF0; // right stick pushed
        assert!(!DualSenseState::parse_report(&usb, TransportType::Usb).unwrap().is_idle());

        assert_eq!(Lightbar::Off.rgb(Some((1, 2, 3)), 50), (0, 0, 0));
        assert_eq!(Lightbar::Red.rgb(Some((1, 2, 3)), 50), (1, 2, 3));
        assert_eq!(Lightbar::Battery.rgb(None, 100), (0, 200, 0));
        assert_eq!(Lightbar::Battery.rgb(None, 5), (190, 10, 0));
    }
}
