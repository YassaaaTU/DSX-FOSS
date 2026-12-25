//! What the window contains: each control, the setting it changes, where it goes and how it looks.
//!
//! They're standard Win32 buttons and labels, so the keyboard and screen readers work as usual. Only
//! their looks are drawn here, after Windows 11's own controls.

use crate::controller_manager::AppConfig;
use crate::dualsense::{Lightbar, TriggerPreset};
use crate::theme::{mix, Canvas, Color, Style};
use crate::vigem::EmulationTarget;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{DT_CENTER, DT_LEFT, DT_RIGHT};

pub const IDC_STATUS_ICON: i32 = 2001;
pub const IDC_TITLE: i32 = 2002;
pub const IDC_SUBTITLE: i32 = 2003;
pub const IDC_BTN_DISCONNECT: i32 = 2004;
pub const IDC_TGL_AUTOSTART: i32 = 2005;
pub const IDC_BTN_EVICT: i32 = 2006;
pub const IDC_LBL_REMOTE_PLAY: i32 = 2007;
pub const IDC_BTN_REMOTE_PLAY: i32 = 2008;
pub const IDC_LBL_DRIVERS: i32 = 2009;
pub const IDC_BTN_DRIVERS: i32 = 2010;
pub const IDC_LBL_VERSION: i32 = 2011;
pub const IDC_BTN_UPDATE: i32 = 2012;

// ---------------------------------------------------------------------------------------------
// Settings with a list of presets
// ---------------------------------------------------------------------------------------------

/// A preset's name, and how it changes the settings.
pub type Preset = (&'static str, fn(&mut AppConfig));

pub const EMULATION: &[Preset] = &[
    ("Xbox 360", |c| c.emulation_target = EmulationTarget::Xbox360),
    ("DualShock 4", |c| c.emulation_target = EmulationTarget::DualShock4),
];
pub const TRIGGERS: &[Preset] = &[
    ("Off", |c| c.trigger_preset = TriggerPreset::Off),
    ("Rigid", |c| c.trigger_preset = TriggerPreset::Rigid),
    ("Weapon click", |c| c.trigger_preset = TriggerPreset::WeaponClick),
    ("GameCube click", |c| c.trigger_preset = TriggerPreset::GameCubeClick),
];
const DEADZONE: &[Preset] = &[
    ("0% (raw)", |c| c.deadzone = 0.0),
    ("3%", |c| c.deadzone = 0.03),
    ("5% (default)", |c| c.deadzone = 0.05),
    ("8%", |c| c.deadzone = 0.08),
    ("12%", |c| c.deadzone = 0.12),
    ("15%", |c| c.deadzone = 0.15),
];
const RUMBLE: &[Preset] = &[
    ("Off", |c| c.rumble_percent = 0),
    ("25%", |c| c.rumble_percent = 25),
    ("50%", |c| c.rumble_percent = 50),
    ("75%", |c| c.rumble_percent = 75),
    ("100%", |c| c.rumble_percent = 100),
];
const LIGHTBAR: &[Preset] = &[
    ("Blue", |c| c.lightbar = Lightbar::Blue),
    ("Red", |c| c.lightbar = Lightbar::Red),
    ("Green", |c| c.lightbar = Lightbar::Green),
    ("Purple", |c| c.lightbar = Lightbar::Purple),
    ("Orange", |c| c.lightbar = Lightbar::Orange),
    ("White", |c| c.lightbar = Lightbar::White),
    ("Battery level", |c| c.lightbar = Lightbar::Battery),
    ("Off", |c| c.lightbar = Lightbar::Off),
];
const IDLE: &[Preset] = &[
    ("Never", |c| c.idle_off_minutes = 0),
    ("After 5 minutes", |c| c.idle_off_minutes = 5),
    ("After 10 minutes", |c| c.idle_off_minutes = 10),
    ("After 15 minutes", |c| c.idle_off_minutes = 15),
    ("After 30 minutes", |c| c.idle_off_minutes = 30),
    ("After 1 hour", |c| c.idle_off_minutes = 60),
];

/// Which preset the settings hold: the one that wouldn't change them. `None` if the file was edited by hand.
pub fn selected(presets: &[Preset], cfg: &AppConfig) -> Option<usize> {
    presets.iter().position(|(_, apply)| {
        let mut next = cfg.clone();
        apply(&mut next);
        next == *cfg
    })
}

// ---------------------------------------------------------------------------------------------
// Layout (96-DPI client coordinates)
// ---------------------------------------------------------------------------------------------

pub enum Kind {
    Icon,
    Title,
    Subtitle,
    Section,
    /// The text of a row that has a [`Kind::Button`].
    Label,
    Button,
    /// A row with a switch, and the setting it changes unless that isn't in the settings file.
    Toggle(Option<fn(&mut AppConfig) -> &mut bool>),
    /// A row with a button that opens a menu. Its text is the name, a tab and the chosen preset.
    Choice(&'static [Preset]),
}

pub struct Ctl {
    pub id: i32,
    pub kind: Kind,
    /// From the icon font. All of them are in Windows 10's font too.
    glyph: &'static str,
    pub text: &'static str,
    /// Left, top, right and bottom.
    pub rect: [i32; 4],
}

pub const CLIENT_SIZE: (i32, i32) = (820, 524);
const COL_W: i32 = 380;
const ROW: i32 = 40;
const PAD: i32 = 16;
/// Room around buttons and switches for the keyboard focus ring.
const RING: i32 = 3;
const CHOICE_W: i32 = 160;
const BUTTON_W: i32 = 132;
/// `(x, y, rows)` of each card.
const CARDS: [(i32, i32, i32); 4] = [(20, 104, 5), (20, 344, 4), (420, 104, 5), (420, 344, 4)];

const fn section(id: i32, card: usize, text: &'static str) -> Ctl {
    let (x, y, _) = CARDS[card];
    Ctl { id, kind: Kind::Section, glyph: "", text, rect: [x, y - 28, x + COL_W, y - 4] }
}
/// A control in a card's row that starts `left` from the row's left end and stops `right` from its right end.
const fn in_row(id: i32, kind: Kind, card: usize, row: i32, (left, right): (i32, i32), glyph: &'static str, text: &'static str) -> Ctl {
    let (x, y, _) = CARDS[card];
    let (top, right) = (y + row * ROW + 1, x + COL_W - PAD - right);
    Ctl { id, kind, glyph, text, rect: [x + PAD + left, top, right, top + ROW - 2] }
}
const fn row(id: i32, card: usize, row: i32, kind: Kind, glyph: &'static str, text: &'static str) -> Ctl {
    in_row(id, kind, card, row, (0, -RING), glyph, text)
}
const fn label(id: i32, card: usize, row: i32, glyph: &'static str, text: &'static str) -> Ctl {
    in_row(id, Kind::Label, card, row, (0, BUTTON_W + RING), glyph, text)
}
const fn button(id: i32, card: usize, row: i32, text: &'static str) -> Ctl {
    in_row(id, Kind::Button, card, row, (COL_W - 2 * PAD - BUTTON_W - RING, -RING), "", text)
}

/// In Tab order. Controls that nothing else refers to have IDs from 2020 up.
pub static CONTROLS: [Ctl; 30] = [
    Ctl { id: IDC_STATUS_ICON, kind: Kind::Icon, glyph: "\u{E7FC}", text: "", rect: [20, 18, 68, 66] },
    Ctl { id: IDC_TITLE, kind: Kind::Title, glyph: "", text: "No controller", rect: [84, 15, 800, 43] },
    Ctl { id: IDC_SUBTITLE, kind: Kind::Subtitle, glyph: "", text: "", rect: [84, 43, 800, 65] },
    section(2020, 0, "Controller"),
    row(2021, 0, 0, Kind::Choice(EMULATION), "\u{E8AB}", "Emulate as"),
    row(2022, 0, 1, Kind::Choice(TRIGGERS), "\u{E815}", "Adaptive triggers"),
    row(2023, 0, 2, Kind::Choice(DEADZONE), "\u{E81D}", "Stick deadzone"),
    row(2024, 0, 3, Kind::Choice(RUMBLE), "\u{E877}", "Rumble strength"),
    row(2025, 0, 4, Kind::Choice(LIGHTBAR), "\u{EA80}", "Lightbar"),
    section(2026, 1, "Bluetooth"),
    row(2027, 1, 0, Kind::Choice(IDLE), "\u{E823}", "Turn off when idle"),
    row(2028, 1, 1, Kind::Toggle(Some(|c| &mut c.ps_options_off)), "\u{E7E8}", "Hold PS + Options to turn off"),
    row(2029, 1, 2, Kind::Toggle(Some(|c| &mut c.low_battery_alert)), "\u{EA8F}", "Low battery notification"),
    label(2030, 1, 3, "\u{E702}", "Turn off now"),
    button(IDC_BTN_DISCONNECT, 1, 3, "Disconnect"),
    section(2031, 2, "General"),
    row(2032, 2, 0, Kind::Toggle(Some(|c| &mut c.auto_cloak_hidhide)), "\u{ED1A}", "Hide controller from other apps"),
    row(2033, 2, 1, Kind::Toggle(Some(|c| &mut c.pin_host_slot_for_parsec)), "\u{E718}", "Keep Player 1 slot (Parsec co-op)"),
    row(2034, 2, 2, Kind::Toggle(Some(|c| &mut c.auto_pause_for_remote_play)), "\u{E769}", "Pause for PS Remote Play"),
    row(IDC_TGL_AUTOSTART, 2, 3, Kind::Toggle(None), "\u{E770}", "Start with Windows"),
    row(2035, 2, 4, Kind::Toggle(Some(|c| &mut c.close_to_tray)), "\u{E90E}", "Minimize and close to tray"),
    section(2036, 3, "Tools"),
    label(2037, 3, 0, "\u{E8C8}", "Games see two controllers?"),
    button(IDC_BTN_EVICT, 3, 0, "Fix now"),
    label(IDC_LBL_REMOTE_PLAY, 3, 1, "\u{EC15}", "PS Remote Play mode"),
    button(IDC_BTN_REMOTE_PLAY, 3, 1, "Turn on"),
    label(IDC_LBL_DRIVERS, 3, 2, "\u{E950}", "Drivers"),
    button(IDC_BTN_DRIVERS, 3, 2, "Check"),
    label(IDC_LBL_VERSION, 3, 3, "\u{E895}", "Version"),
    button(IDC_BTN_UPDATE, 3, 3, "Check for updates"),
];

// ---------------------------------------------------------------------------------------------
// Looks
// ---------------------------------------------------------------------------------------------

/// A control's state while it's drawn.
pub struct State<'a> {
    pub text: &'a [u16],
    pub enabled: bool,
    /// Show the keyboard focus ring.
    pub focus: bool,
    /// Use the accent color: this is the button to press now.
    pub suggested: bool,
    /// How far it's switched on, under the mouse and pressed, from 0 to 1.
    pub look: [f32; 3],
}

/// The cards, and the lines between their rows.
pub fn draw_cards(canvas: &mut Canvas, style: &Style) {
    let line = style.px(1) as f32;
    for (x, y, rows) in CARDS {
        let [l, t, r, b] = [x, y, x + COL_W, y + rows * ROW].map(|v| style.px(v) as f32);
        canvas.shape([l, t, r, b], style.scale(8.0), style.pal.card, style.pal.card_line, line);
        for i in 1..rows {
            let y = style.px(y + i * ROW) as f32;
            canvas.shape([l + line, y, r - line, y + line], 0.0, style.pal.divider, 0, 0.0);
        }
    }
}

impl Ctl {
    /// Whether it lies on a card rather than on the window's background.
    pub fn on_card(&self) -> bool {
        matches!(self.kind, Kind::Label | Kind::Button | Kind::Toggle(_) | Kind::Choice(_))
    }

    /// Draws the control into `rc`, on a background that's already there.
    pub fn draw(&self, canvas: &mut Canvas, rc: &RECT, state: &State, style: &Style) {
        let Style { pal, fonts, .. } = style;
        let glyph: Vec<u16> = self.glyph.encode_utf16().collect();
        let bounds = [rc.left, rc.top, rc.right, rc.bottom];
        match self.kind {
            Kind::Title => canvas.text(state.text, *rc, fonts.title, pal.text, DT_LEFT),
            Kind::Subtitle => canvas.text(state.text, *rc, fonts.body, pal.text2, DT_LEFT),
            Kind::Section => canvas.text(state.text, *rc, fonts.strong, pal.text, DT_LEFT),
            Kind::Icon => {
                let on = state.look[0];
                let (fill, line) = (mix(pal.button[0], pal.accent, on), mix(pal.button_line, pal.accent, on));
                canvas.shape(bounds.map(|v| v as f32), style.scale(8.0), fill, line, style.scale(1.0));
                canvas.text(&glyph, *rc, fonts.big_icon, mix(pal.text2, pal.on_accent, on), DT_CENTER);
            }
            Kind::Button => {
                let ring = style.px(RING);
                let [l, t, r, b] = bounds;
                let color = face(canvas, [l + ring, t + ring, r - ring, b - ring], state, style);
                canvas.text(state.text, *rc, fonts.body, color, DT_CENTER);
            }
            // Rows: an icon and a name, then perhaps a value or a switch at the right end.
            Kind::Label | Kind::Toggle(_) | Kind::Choice(_) => {
                let mut name = *rc;
                if !fonts.icon.is_null() {
                    canvas.text(&glyph, name, fonts.icon, pal.text, DT_LEFT);
                    name.left += style.px(28);
                }
                let mut parts = state.text.splitn(2, |&c| c == b'\t' as u16);
                canvas.text(parts.next().unwrap_or_default(), name, fonts.body, pal.text, DT_LEFT);
                if let Kind::Toggle(_) = self.kind {
                    name.right = switch(canvas, bounds, state, style) - style.px(10);
                    let on = if state.look[0] > 0.5 { "On" } else { "Off" };
                    canvas.text(&on.encode_utf16().collect::<Vec<_>>(), name, fonts.body, pal.text, DT_RIGHT);
                }
                if let Some(value) = parts.next() {
                    let button @ [left, _, right, _] = choice_button(bounds, style);
                    let color = face(canvas, button, state, style);
                    let mut rc = RECT { left: left + style.px(11), right: right - style.px(10), ..*rc };
                    if !fonts.icon.is_null() {
                        canvas.text(&[0xE972], rc, fonts.icon, pal.text2, DT_RIGHT); // chevron
                        rc.right -= style.px(22);
                    }
                    canvas.text(value, rc, fonts.body, color, DT_LEFT);
                }
            }
        }
    }
}

/// The part of a [`Kind::Choice`] row at `bounds` that looks like a button.
pub fn choice_button([_, t, r, b]: [i32; 4], style: &Style) -> [i32; 4] {
    let ring = style.px(RING);
    [r - ring - style.px(CHOICE_W), t + ring, r - ring, b - ring]
}

/// A button's surface. Returns the color for what's written on it.
fn face(canvas: &mut Canvas, bounds: [i32; 4], state: &State, style: &Style) -> Color {
    let pal = &style.pal;
    let [_, hot, pressed] = state.look;
    let accent = state.suggested && state.enabled;
    let faces = if accent { accents(pal.accent) } else { pal.button };
    let fill = if state.enabled { mix(mix(faces[0], faces[1], hot), faces[2], pressed) } else { faces[2] };
    let (line, text) = match state.enabled {
        true if accent => (fill, pal.on_accent),
        true if pal.high_contrast => (mix(pal.button_line, pal.accent, hot), pal.text),
        true => (pal.button_line, mix(pal.text, pal.text2, pressed)),
        false => (pal.button_line, pal.text_off),
    };
    let rect @ [l, t, r, b] = bounds.map(|v| v as f32);
    let (radius, width) = (style.scale(4.0), style.scale(1.0));
    canvas.shape(rect, radius, fill, line, width);
    if state.enabled {
        let (t, b) = if pal.dark && !accent { (t, t + width) } else { (b - width, b) };
        canvas.shape([l + radius, t, r - radius, b], 0.0, mix(pal.button_edge, 0, pressed), 0, 0.0);
    }
    focus_ring(canvas, rect, radius, state, style);
    text
}

/// A toggle switch at the right end of `bounds`. Returns where it starts.
fn switch(canvas: &mut Canvas, bounds: [i32; 4], state: &State, style: &Style) -> i32 {
    let pal = &style.pal;
    let [on, hot, pressed] = state.look;
    let (w, h, right) = (style.px(40), style.px(20), bounds[2] - style.px(RING));
    let (left, top) = (right - w, (bounds[1] + bounds[3] - h) / 2);
    let rect @ [l, t, r, _] = [left, top, right, top + h].map(|v| v as f32);
    let radius = h as f32 / 2.0;
    let accent = accents(pal.accent);
    let accent = mix(mix(accent[0], accent[1], hot), accent[2], pressed);
    let (fill, line) = (mix(pal.switch, accent, on), mix(pal.switch_line, accent, on));
    canvas.shape(rect, radius, fill, line, style.scale(1.0));

    // The knob is 12 px wide, 14 under the mouse and 17 while pressed. It speeds up and slows down gently.
    let slide = on * on * (3.0 - 2.0 * on);
    let (knob, stretch) = (style.scale(6.0 + hot.max(pressed)), style.scale(1.5 * pressed));
    let x = l + radius + (r - l - 2.0 * radius) * slide + stretch * (1.0 - 2.0 * slide);
    let knob_rect = [x - knob - stretch, t + radius - knob, x + knob + stretch, t + radius + knob];
    canvas.shape(knob_rect, knob, mix(pal.text2, pal.on_accent, on), 0, 0.0);
    focus_ring(canvas, rect, radius, state, style);
    left
}

/// The accent color at rest, under the mouse and pressed.
fn accents(accent: Color) -> [Color; 3] {
    [accent, accent & 0x00FF_FFFF | 0xE600_0000, accent & 0x00FF_FFFF | 0xCC00_0000]
}

fn focus_ring(canvas: &mut Canvas, [l, t, r, b]: [f32; 4], radius: f32, state: &State, style: &Style) {
    if state.focus {
        let ring = style.px(RING) as f32;
        canvas.shape([l - ring, t - ring, r + ring, b + ring], radius + ring, 0, style.pal.text, style.scale(2.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_table_is_consistent() {
        for (i, c) in CONTROLS.iter().enumerate() {
            assert!(CONTROLS[..i].iter().all(|other| other.id != c.id), "ID {} is used twice", c.id);
            let [l, t, r, b] = c.rect;
            assert!(l < r && t < b && l >= 0 && t >= 0 && r <= CLIENT_SIZE.0 && b <= CLIENT_SIZE.1, "{}", c.text);
        }
    }

    #[test]
    fn test_presets_and_toggles_change_their_setting() {
        let defaults = AppConfig::default();
        for c in &CONTROLS {
            match c.kind {
                Kind::Choice(presets) => {
                    assert!(selected(presets, &defaults).is_some(), "{}: no preset has the default", c.text);
                    for (i, (name, apply)) in presets.iter().enumerate() {
                        let mut cfg = defaults.clone();
                        apply(&mut cfg);
                        assert_eq!(cfg.clone().sanitized(), cfg, "{}: {name} isn't a valid value", c.text);
                        assert_eq!(selected(presets, &cfg), Some(i), "{}: {name}", c.text);
                    }
                }
                Kind::Toggle(Some(field)) => {
                    let mut cfg = defaults.clone();
                    *field(&mut cfg) ^= true;
                    assert_ne!(cfg, defaults, "{}", c.text);
                }
                _ => {}
            }
        }
        let by_hand = AppConfig { deadzone: 0.07, ..defaults };
        assert_eq!(selected(DEADZONE, &by_hand), None);
    }
}
