//! Windows 11 look for the plain Win32 window, at no runtime cost: follows the system light/dark app
//! theme, accent color and high-contrast mode, uses the Windows 11 fonts when installed, and draws
//! anti-aliased cards and toggle switches with GDI (no GPU context, no extra libraries).

use crate::win::{reg_read_user, wide};
use std::sync::OnceLock;
use std::{mem, ptr};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Registry::{RRF_RT_REG_BINARY, RRF_RT_REG_DWORD};
use windows_sys::Win32::UI::Controls::SetWindowTheme;
use windows_sys::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, NONCLIENTMETRICSW, SPI_GETHIGHCONTRAST, SPI_GETNONCLIENTMETRICS,
};

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// Window colors, as Windows 11's own apps use them (WinUI tokens flattened onto their backgrounds).
#[derive(Clone, Copy, PartialEq)]
pub struct Palette {
    pub dark: bool,
    pub high_contrast: bool,
    pub bg: COLORREF,
    pub card: COLORREF,
    pub stroke: COLORREF,
    /// Lines between rows inside a card.
    pub divider: COLORREF,
    pub text: COLORREF,
    pub text2: COLORREF,
    pub accent: COLORREF,
    pub on_accent: COLORREF,
    /// Toggle switch border and knob when off.
    pub control: COLORREF,
}

impl Palette {
    pub const LIGHT: Self = Self {
        dark: false,
        high_contrast: false,
        bg: rgb(0xF3, 0xF3, 0xF3),
        card: rgb(0xFB, 0xFB, 0xFB),
        stroke: rgb(0xE5, 0xE5, 0xE5),
        divider: rgb(0xEA, 0xEA, 0xEA),
        text: rgb(0x1B, 0x1B, 0x1B),
        text2: rgb(0x5F, 0x5F, 0x5F),
        accent: rgb(0x00, 0x5F, 0xB8),
        on_accent: rgb(0xFF, 0xFF, 0xFF),
        control: rgb(0x86, 0x86, 0x86),
    };
    const DARK: Self = Self {
        dark: true,
        high_contrast: false,
        bg: rgb(0x20, 0x20, 0x20),
        card: rgb(0x2B, 0x2B, 0x2B),
        stroke: rgb(0x1D, 0x1D, 0x1D),
        divider: rgb(0x3A, 0x3A, 0x3A),
        text: rgb(0xFF, 0xFF, 0xFF),
        text2: rgb(0xCF, 0xCF, 0xCF),
        accent: rgb(0x60, 0xCD, 0xFF),
        on_accent: rgb(0x00, 0x00, 0x00),
        control: rgb(0x9F, 0x9F, 0x9F),
    };

    pub fn current() -> Self {
        if high_contrast() {
            let sys = |i| unsafe { GetSysColor(i) };
            let (window, text) = (sys(COLOR_WINDOW), sys(COLOR_WINDOWTEXT));
            return Self {
                dark: false,
                high_contrast: true,
                bg: window,
                card: window,
                stroke: text,
                divider: text,
                text,
                text2: text,
                accent: sys(COLOR_HIGHLIGHT),
                on_accent: sys(COLOR_HIGHLIGHTTEXT),
                control: text,
            };
        }
        let mut pal = if apps_use_dark_theme() { Self::DARK } else { Self::LIGHT };
        // AccentPalette: 8 RGBA entries from lightest to darkest; Windows uses the second-lightest on
        // dark backgrounds and the first darker shade on light ones.
        let mut accent = [0u8; 32];
        if reg_read_user(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent", "AccentPalette", RRF_RT_REG_BINARY, &mut accent)
            == Some(32)
        {
            let i = if pal.dark { 4 } else { 16 };
            pal.accent = rgb(accent[i], accent[i + 1], accent[i + 2]);
        }
        pal
    }
}

fn apps_use_dark_theme() -> bool {
    #[cfg(debug_assertions)]
    if let Ok(theme) = std::env::var("DSX_THEME") {
        return theme == "dark";
    }
    let mut v = [0u8; 4];
    reg_read_user(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "AppsUseLightTheme", RRF_RT_REG_DWORD, &mut v)
        .is_some_and(|_| u32::from_le_bytes(v) == 0)
}

fn high_contrast() -> bool {
    #[repr(C)]
    struct HighContrast {
        size: u32,
        flags: u32,
        scheme: *mut u16,
    }
    let mut hc = HighContrast { size: mem::size_of::<HighContrast>() as u32, flags: 0, scheme: ptr::null_mut() };
    let ok = unsafe { SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.size, (&mut hc as *mut HighContrast).cast(), 0) };
    ok != 0 && hc.flags & 1 != 0 // HCF_HIGHCONTRASTON
}

/// Dark or light title bar, caption color and popup menus to match `pal`.
pub unsafe fn apply_to_window(hwnd: HWND, pal: &Palette) {
    let dark = pal.dark as i32;
    let set = |attr: i32, value: *const u32| DwmSetWindowAttribute(hwnd, attr as u32, value.cast(), 4) == 0;
    let modern = set(DWMWA_USE_IMMERSIVE_DARK_MODE, (&dark as *const i32).cast()); // Windows 10 2004+
    // Windows 11: a caption the same color as the window, like the system's own apps.
    let caption = if pal.high_contrast { DWMWA_COLOR_DEFAULT } else { pal.bg };
    set(DWMWA_CAPTION_COLOR, &caption);

    // Popup menus follow the app theme only through uxtheme's unnamed SetPreferredAppMode (#135) and
    // FlushMenuThemes (#136), stable since Windows 10 1903. Only used where the documented
    // dark title bar above exists.
    let uxtheme = GetModuleHandleW(wide("uxtheme.dll").as_ptr());
    if modern && !uxtheme.is_null() {
        let mode = if pal.high_contrast { 0 } else if pal.dark { 2 } else { 3 }; // default, force dark/light
        if let Some(f) = GetProcAddress(uxtheme, ptr::without_provenance(135)) {
            let set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32 = mem::transmute(f);
            set_preferred_app_mode(mode);
        }
        if let Some(f) = GetProcAddress(uxtheme, ptr::without_provenance(136)) {
            let flush_menu_themes: unsafe extern "system" fn() = mem::transmute(f);
            flush_menu_themes();
        }
    }
}

/// Dark-mode visual styles for a button or combo box (the system's own dark themes).
pub unsafe fn apply_to_control(ctrl: HWND, combo: bool, pal: &Palette) {
    let name = match (pal.dark, combo) {
        (false, _) => None,
        (true, true) => Some(wide("DarkMode_CFD")),
        (true, false) => Some(wide("DarkMode_Explorer")),
    };
    SetWindowTheme(ctrl, name.as_ref().map_or(ptr::null(), |n| n.as_ptr()), ptr::null());
}

// ---------------------------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Fonts {
    pub body: HFONT,
    pub strong: HFONT,
    pub title: HFONT,
    pub icon: HFONT,
}

/// Font faces, picked once: Windows 11 fonts when installed, the system font otherwise.
struct Faces {
    body: Option<&'static str>,
    strong: (Option<&'static str>, i32),
    title: (Option<&'static str>, i32),
    icon: Option<&'static str>,
}

fn faces() -> &'static Faces {
    static FACES: OnceLock<Faces> = OnceLock::new();
    FACES.get_or_init(|| {
        let pick = |names: &[&'static str]| names.iter().copied().find(|n| font_exists(n));
        let strong = match pick(&["Segoe UI Variable Text Semibold", "Segoe UI Semibold"]) {
            Some(face) => (Some(face), FW_NORMAL as i32),
            None => (None, FW_SEMIBOLD as i32),
        };
        Faces {
            body: pick(&["Segoe UI Variable Text"]),
            // GDI truncates face names to 31 characters.
            title: pick(&["Segoe UI Variable Display Semib"]).map_or(strong, |f| (Some(f), FW_NORMAL as i32)),
            strong,
            icon: pick(&["Segoe Fluent Icons", "Segoe MDL2 Assets"]),
        }
    })
}

fn font_exists(face: &str) -> bool {
    unsafe extern "system" fn found(_: *const LOGFONTW, _: *const TEXTMETRICW, _: u32, flag: LPARAM) -> i32 {
        *(flag as *mut bool) = true;
        0
    }
    let mut lf: LOGFONTW = unsafe { mem::zeroed() };
    lf.lfCharSet = DEFAULT_CHARSET;
    copy_face(&mut lf, face);
    let mut exists = false;
    unsafe {
        let hdc = GetDC(ptr::null_mut());
        EnumFontFamiliesExW(hdc, &lf, Some(found), &mut exists as *mut bool as LPARAM, 0);
        ReleaseDC(ptr::null_mut(), hdc);
    }
    exists
}

fn copy_face(lf: &mut LOGFONTW, face: &str) {
    lf.lfFaceName = [0; 32];
    for (dst, src) in lf.lfFaceName.iter_mut().take(31).zip(face.encode_utf16()) {
        *dst = src;
    }
}

impl Fonts {
    pub const NONE: Self =
        Self { body: ptr::null_mut(), strong: ptr::null_mut(), title: ptr::null_mut(), icon: ptr::null_mut() };

    /// Fonts for `dpi`, sized from the system message font so the "Text size" setting applies.
    pub unsafe fn new(dpi: u32) -> Self {
        let mut ncm: NONCLIENTMETRICSW = mem::zeroed();
        ncm.cbSize = mem::size_of::<NONCLIENTMETRICSW>() as u32;
        let base = if SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, ncm.cbSize, (&mut ncm as *mut NONCLIENTMETRICSW).cast(), 0, dpi) != 0 {
            ncm.lfMessageFont
        } else {
            let mut lf: LOGFONTW = mem::zeroed();
            lf.lfHeight = -12 * dpi as i32 / 96;
            copy_face(&mut lf, "Segoe UI");
            lf
        };
        // Windows 11 body text is 14 px where the classic message font is 12 px (at 100 %).
        let body_height = base.lfHeight * 7 / 6;
        let make = |face: Option<&str>, height: i32, weight: i32| {
            let mut lf = base;
            lf.lfHeight = height;
            lf.lfWeight = weight;
            if let Some(face) = face {
                copy_face(&mut lf, face);
            }
            CreateFontIndirectW(&lf)
        };
        let f = faces();
        Self {
            body: make(f.body, body_height, FW_NORMAL as i32),
            strong: make(f.strong.0.or(f.body), body_height, f.strong.1),
            title: make(f.title.0.or(f.body), body_height * 10 / 7, f.title.1),
            icon: match f.icon {
                Some(face) => make(Some(face), body_height * 2, FW_NORMAL as i32),
                None => ptr::null_mut(),
            },
        }
    }

    pub unsafe fn delete(self) {
        for font in [self.body, self.strong, self.title, self.icon] {
            if !font.is_null() {
                DeleteObject(font);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

fn mix(a: COLORREF, b: COLORREF, t: f32) -> COLORREF {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| {
        let (x, y) = (((a >> shift) & 0xFF) as f32, ((b >> shift) & 0xFF) as f32);
        ((x + (y - x) * t).round() as u32) << shift
    };
    ch(0) | ch(8) | ch(16)
}

/// Pixel coverage of a shape at signed distance `d` (negative inside), for anti-aliased edges.
fn coverage(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

pub unsafe fn fill(hdc: HDC, rc: &RECT, color: COLORREF) {
    SetDCBrushColor(hdc, color);
    FillRect(hdc, rc, GetStockObject(DC_BRUSH) as HBRUSH);
}

/// Draws a `w` x `h` block whose pixel colors come from `shade(x, y)` at pixel centers.
unsafe fn raster(hdc: HDC, x: i32, y: i32, w: i32, h: i32, shade: impl Fn(f32, f32) -> COLORREF) {
    if w <= 0 || h <= 0 {
        return;
    }
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for j in 0..h {
        for i in 0..w {
            let c = shade(i as f32 + 0.5, j as f32 + 0.5);
            // COLORREF is 0x00BBGGRR; a 32-bit DIB pixel is 0x00RRGGBB.
            pixels.push((c & 0xFF) << 16 | (c & 0xFF00) | (c >> 16) & 0xFF);
        }
    }
    let mut bmi: BITMAPINFO = mem::zeroed();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // top-down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..mem::zeroed()
    };
    SetDIBitsToDevice(hdc, x, y, w as u32, h as u32, 0, 0, 0, h as u32, pixels.as_ptr().cast(), &bmi, DIB_RGB_COLORS);
}

/// A settings card: rounded corners, 1 px border, the window background behind the corners.
pub unsafe fn card(hdc: HDC, rc: &RECT, radius: i32, pal: &Palette) {
    let r = radius.max(2);
    let (l, t, rt, b) = (rc.left, rc.top, rc.right, rc.bottom);
    let rect = |left, top, right, bottom| RECT { left, top, right, bottom };
    fill(hdc, &rect(l + r, t, rt - r, b), pal.stroke);
    fill(hdc, &rect(l, t + r, rt, b - r), pal.stroke);
    fill(hdc, &rect(l + r, t + 1, rt - r, b - 1), pal.card);
    fill(hdc, &rect(l + 1, t + r, rt - 1, b - r), pal.card);
    let rf = r as f32;
    for (x, y, cx, cy) in [(l, t, rf, rf), (rt - r, t, 0.0, rf), (l, b - r, rf, 0.0), (rt - r, b - r, 0.0, 0.0)] {
        raster(hdc, x, y, r, r, |px, py| {
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
            let edge = mix(pal.bg, pal.stroke, coverage(d - rf));
            mix(edge, pal.card, coverage(d - (rf - 1.0)))
        });
    }
}

/// Outer size of [`toggle`] at `scale` (DPI / 96), including room for the focus ring.
pub fn toggle_size(scale: f32) -> (i32, i32) {
    let m = (3.0 * scale).ceil();
    ((40.0 * scale + 2.0 * m).ceil() as i32, (20.0 * scale + 2.0 * m).ceil() as i32)
}

#[derive(Clone, Copy)]
pub struct SwitchState {
    pub on: bool,
    pub hot: bool,
    pub enabled: bool,
    pub focus: bool,
}

/// A Windows 11 toggle switch drawn at (`x`, `y`) on a card.
pub unsafe fn toggle(hdc: HDC, x: i32, y: i32, scale: f32, state: SwitchState, pal: &Palette) {
    let SwitchState { on, hot, enabled, focus } = state;
    let m = (3.0 * scale).ceil();
    let (w, h) = toggle_size(scale);
    let r = 10.0 * scale;
    let (x0, x1, cy) = (m + r, m + 40.0 * scale - r, m + r);
    let knob_r = if hot && enabled { 7.0 } else { 6.0 } * scale;
    let knob_x = if on { x1 } else { x0 };
    let fade = |c| if enabled { c } else { mix(pal.card, c, 0.4) };
    let (track, knob) = if on { (fade(pal.accent), fade(pal.on_accent)) } else { (fade(pal.control), fade(pal.control)) };
    let line = scale.max(1.0);
    raster(hdc, x, y, w, h, |px, py| {
        let dx = (x0 - px).max(px - x1).max(0.0);
        let dy = py - cy;
        let d = (dx * dx + dy * dy).sqrt() - r;
        let body = if on { coverage(d) } else { coverage(d) - coverage(d + line) };
        let mut c = mix(pal.card, track, body);
        c = mix(c, knob, coverage(((px - knob_x).powi(2) + dy * dy).sqrt() - knob_r));
        if focus {
            c = mix(c, pal.text, coverage(d - m) - coverage(d - (m - 2.0 * scale)));
        }
        c
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_color_math() {
        assert_eq!(mix(rgb(0, 0, 0), rgb(255, 255, 255), 0.5), rgb(128, 128, 128));
        assert_eq!(mix(rgb(10, 20, 30), rgb(40, 50, 60), 1.5), rgb(40, 50, 60));
        assert_eq!((coverage(-2.0), coverage(0.0), coverage(2.0)), (1.0, 0.5, 0.0));
        let pal = Palette::current();
        assert!(pal.high_contrast || pal.bg != pal.text);
    }
}
