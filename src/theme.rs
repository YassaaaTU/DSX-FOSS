//! Windows 11 look for a plain Win32 window: its Mica backdrop, light and dark colors, accent color, contrast
//! themes, fonts and icons, and a small canvas for smooth shapes and text. No GPU context, no extra libraries.

use crate::win::{reg_read_user, wide};
use std::sync::OnceLock;
use std::{mem, ptr};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMWA_CAPTION_COLOR,
    DWMWA_COLOR_DEFAULT, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Registry::{RRF_RT_REG_BINARY, RRF_RT_REG_DWORD};
use windows_sys::Win32::UI::Controls::{
    BeginBufferedPaint, CloseThemeData, DrawThemeTextEx, EndBufferedPaint, GetBufferedPaintBits, OpenThemeData,
    BPBF_TOPDOWNDIB, DTTOPTS, DTT_COMPOSITED, DTT_TEXTCOLOR, HTHEME, MARGINS,
};
use windows_sys::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, NONCLIENTMETRICSW, SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST, SPI_GETNONCLIENTMETRICS,
};

/// `0xAARRGGBB`, not premultiplied, like the color values in WinUI's theme files.
pub type Color = u32;

/// Window colors, from WinUI's theme files. Translucent ones let the backdrop through.
#[derive(Clone, Copy, PartialEq)]
pub struct Palette {
    pub dark: bool,
    pub high_contrast: bool,
    /// Window background. Fully transparent where Mica shows.
    pub window: Color,
    pub card: Color,
    pub card_line: Color,
    /// Lines between rows inside a card.
    pub divider: Color,
    pub text: Color,
    pub text2: Color,
    pub text_off: Color,
    /// Buttons at rest, under the mouse, and pressed.
    pub button: [Color; 3],
    pub button_line: Color,
    /// Makes a button look raised: light on its top edge if dark, shade on its bottom edge if light.
    pub button_edge: Color,
    /// Toggle switches that are off.
    pub switch: Color,
    pub switch_line: Color,
    pub accent: Color,
    pub on_accent: Color,
}

impl Palette {
    pub const LIGHT: Self = Self {
        dark: false,
        high_contrast: false,
        window: 0xFFF3_F3F3,
        card: 0xB3FF_FFFF,
        card_line: 0x0F00_0000,
        divider: 0x0F00_0000,
        text: 0xFF1B_1B1B,
        text2: 0xFF5F_5F5F,
        text_off: 0xFFA0_A0A0,
        button: [0xB3FF_FFFF, 0x80F9_F9F9, 0x4DF9_F9F9],
        button_line: 0x0F00_0000,
        button_edge: 0x1A00_0000,
        switch: 0x0600_0000,
        switch_line: 0x7200_0000,
        accent: 0xFF00_5FB8,
        on_accent: 0xFFFF_FFFF,
    };
    const DARK: Self = Self {
        dark: true,
        high_contrast: false,
        window: 0xFF20_2020,
        card: 0x0DFF_FFFF,
        card_line: 0x1900_0000,
        divider: 0x15FF_FFFF,
        text: 0xFFFF_FFFF,
        text2: 0xFFCF_CFCF,
        text_off: 0xFF78_7878,
        button: [0x0FFF_FFFF, 0x15FF_FFFF, 0x08FF_FFFF],
        button_line: 0x12FF_FFFF,
        button_edge: 0x08FF_FFFF,
        switch: 0x1900_0000,
        switch_line: 0x8BFF_FFFF,
        accent: 0xFF60_CDFF,
        on_accent: 0xFF00_0000,
    };

    fn current() -> Self {
        if high_contrast() {
            let sys = |i| 0xFF00_0000 | swap_red_blue(unsafe { GetSysColor(i) });
            let (window, text, button) = (sys(COLOR_WINDOW), sys(COLOR_WINDOWTEXT), sys(COLOR_BTNFACE));
            return Self {
                dark: false,
                high_contrast: true,
                window,
                card: window,
                card_line: text,
                divider: text,
                text,
                text2: text,
                text_off: sys(COLOR_GRAYTEXT),
                button: [button; 3],
                button_line: text,
                button_edge: 0,
                switch: window,
                switch_line: text,
                accent: sys(COLOR_HIGHLIGHT),
                on_accent: sys(COLOR_HIGHLIGHTTEXT),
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
            pal.accent = u32::from_be_bytes([0xFF, accent[i], accent[i + 1], accent[i + 2]]);
        }
        pal
    }

    /// The pixels behind a control, on a card or directly on the window.
    pub fn behind(&self, on_card: bool) -> u32 {
        if on_card { blend(self.window, self.card, 1.0) } else { self.window }
    }
}

/// Converts between a [`Color`] and GDI's `COLORREF`, which has red and blue the other way round.
fn swap_red_blue(c: u32) -> COLORREF {
    (c & 0xFF) << 16 | c & 0xFF00 | (c >> 16) & 0xFF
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

/// Whether Windows' "Animation effects" setting is on.
pub fn motion_enabled() -> bool {
    let mut on = 0i32;
    unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&mut on as *mut i32).cast(), 0) == 0 || on != 0 }
}

/// Reads the system's look, applies it to the title bar, the backdrop and popup menus, and returns the
/// colors for everything else.
pub unsafe fn apply(hwnd: HWND) -> Palette {
    let mut pal = Palette::current();
    let set = |attr: i32, value: u32| DwmSetWindowAttribute(hwnd, attr as u32, (&value as *const u32).cast(), 4) == 0;
    let modern = set(DWMWA_USE_IMMERSIVE_DARK_MODE, pal.dark as u32); // Windows 10 2004+

    // Windows 11 22H2+: Mica, a tint of the wallpaper. DWM draws it behind the title bar and wherever the
    // window, which counts as frame then, is transparent.
    let backdrop = if pal.high_contrast { DWMSBT_NONE } else { DWMSBT_MAINWINDOW };
    let mica = set(DWMWA_SYSTEMBACKDROP_TYPE, backdrop as u32) && !pal.high_contrast;
    let frame = if mica { -1 } else { 0 };
    let margins = MARGINS { cxLeftWidth: frame, cxRightWidth: frame, cyTopHeight: frame, cyBottomHeight: frame };
    DwmExtendFrameIntoClientArea(hwnd, &margins);
    // Windows 11 21H2: at least a title bar in the window's color.
    set(DWMWA_CAPTION_COLOR, if mica || pal.high_contrast { DWMWA_COLOR_DEFAULT } else { swap_red_blue(pal.window) });
    if mica {
        pal.window = 0;
    }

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
    pal
}

/// How the window looks: colors, fonts and scale.
#[derive(Clone, Copy)]
pub struct Style {
    pub pal: Palette,
    pub fonts: Fonts,
    pub dpi: i32,
}

impl Style {
    /// Scales a length at 96 DPI to the window's DPI, in whole pixels.
    pub fn px(&self, v: i32) -> i32 {
        v * self.dpi / 96
    }

    /// The same for details that may end between two pixels.
    pub fn scale(&self, v: f32) -> f32 {
        v * self.dpi as f32 / 96.0
    }
}

// ---------------------------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Fonts {
    pub body: HFONT,
    pub strong: HFONT,
    pub title: HFONT,
    /// Null without an icon font.
    pub icon: HFONT,
    pub big_icon: HFONT,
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
    pub const NONE: Self = Self {
        body: ptr::null_mut(),
        strong: ptr::null_mut(),
        title: ptr::null_mut(),
        icon: ptr::null_mut(),
        big_icon: ptr::null_mut(),
    };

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
            icon: f.icon.map_or(ptr::null_mut(), |face| make(Some(face), body_height * 8 / 7, FW_NORMAL as i32)),
            big_icon: f.icon.map_or(ptr::null_mut(), |face| make(Some(face), body_height * 2, FW_NORMAL as i32)),
        }
    }

    pub unsafe fn delete(self) {
        for font in [self.body, self.strong, self.title, self.icon, self.big_icon] {
            if !font.is_null() {
                DeleteObject(font);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

/// The color `t` of the way from `a` to `b`.
pub fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| {
        let (x, y) = ((a >> shift & 0xFF) as f32, (b >> shift & 0xFF) as f32);
        ((x + (y - x) * t + 0.5) as u32) << shift
    };
    ch(0) | ch(8) | ch(16) | ch(24)
}

/// Puts `color` over a premultiplied pixel, as far as `coverage` (0 to 1) says.
fn blend(pixel: u32, color: Color, coverage: f32) -> u32 {
    if coverage <= 0.0 || color >> 24 == 0 {
        return pixel;
    }
    // Premultiplied, the opaque part of `color` has full alpha, so all four channels work alike.
    mix(pixel, color | 0xFF00_0000, (color >> 24) as f32 / 255.0 * coverage)
}

/// Pixel coverage of a shape at signed distance `d` (negative inside), for anti-aliased edges.
fn coverage(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

/// An off-screen picture of a part of the window. Dropping it copies it to the screen in one step, so nothing
/// flickers, together with its transparency, which plain GDI drawing would lose.
pub struct Canvas {
    buffer: isize,
    text_theme: HTHEME,
    hdc: HDC,
    pixels: *mut u32,
    stride: i32,
    area: RECT,
}

impl Canvas {
    /// Starts a picture of `area` in `target`, filled with `background`, a premultiplied pixel.
    pub unsafe fn new(target: HDC, area: RECT, background: u32) -> Option<Self> {
        let (mut hdc, mut pixels, mut stride) = (ptr::null_mut(), ptr::null_mut(), 0);
        let buffer = BeginBufferedPaint(target, &area, BPBF_TOPDOWNDIB, ptr::null(), &mut hdc);
        if buffer == 0 {
            return None;
        }
        let text_theme = OpenThemeData(ptr::null_mut(), wide("CompositedWindow::Window").as_ptr());
        let mut canvas = Self { buffer, text_theme, hdc, pixels: ptr::null_mut(), stride, area };
        if GetBufferedPaintBits(buffer, &mut pixels, &mut stride) != 0 {
            return None;
        }
        (canvas.pixels, canvas.stride) = (pixels.cast(), stride);
        for y in area.top..area.bottom {
            canvas.row(y).fill(background);
        }
        Some(canvas)
    }

    fn row(&mut self, y: i32) -> &mut [u32] {
        let start = (y - self.area.top) as usize * self.stride as usize;
        let width = (self.area.right - self.area.left) as usize;
        // Safety: the buffer holds `stride` pixels for each line of `area`, and callers stay inside it.
        unsafe { std::slice::from_raw_parts_mut(self.pixels.add(start), width) }
    }

    /// A rounded rectangle whose outline, `width` wide, lies inside its edge. With half its height as the
    /// radius it's a pill or a circle.
    pub fn shape(&mut self, [l, t, r, b]: [f32; 4], radius: f32, fill: Color, line: Color, width: f32) {
        let RECT { left, top, right, bottom } = self.area;
        let (cx, cy) = ((l + r) / 2.0, (t + b) / 2.0);
        let (half_w, half_h) = ((r - l) / 2.0 - radius, (b - t) / 2.0 - radius);
        // Between the rounded corners, all pixels of a line are alike.
        let straight = (l + radius).ceil() as i32..(r - radius).floor() as i32;
        let paint = |pixel, (inside, outline)| blend(blend(pixel, fill, inside), line, outline);
        for y in (t.floor() as i32).max(top)..(b.ceil() as i32).min(bottom) {
            let dy = (y as f32 + 0.5 - cy).abs() - half_h;
            let at = |x: i32| {
                let dx = (x as f32 + 0.5 - cx).abs() - half_w;
                let (ox, oy) = (dx.max(0.0), dy.max(0.0));
                let d = (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - radius;
                let inside = coverage(d + width);
                (inside, coverage(d) - inside)
            };
            let middle = at(straight.start);
            let (mut before, mut after) = (0, paint(0, middle));
            let row = self.row(y);
            for x in (l.floor() as i32).max(left)..(r.ceil() as i32).min(right) {
                let pixel = &mut row[(x - left) as usize];
                if !straight.contains(&x) {
                    *pixel = paint(*pixel, at(x));
                    continue;
                }
                if *pixel != before {
                    (before, after) = (*pixel, paint(*pixel, middle));
                }
                *pixel = after;
            }
        }
    }

    /// One line of text, centered vertically, that ends in "..." where it doesn't fit.
    pub fn text(&mut self, text: &[u16], mut rc: RECT, font: HFONT, color: Color, align: DRAW_TEXT_FORMAT) {
        if text.is_empty() {
            return; // uxtheme reads the first character regardless, and an empty slice has no memory.
        }
        let flags = align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;
        unsafe {
            let mut opts: DTTOPTS = mem::zeroed();
            opts.dwSize = mem::size_of::<DTTOPTS>() as u32;
            opts.dwFlags = DTT_COMPOSITED | DTT_TEXTCOLOR;
            opts.crText = swap_red_blue(color);
            let old = SelectObject(self.hdc, font);
            DrawThemeTextEx(self.text_theme, self.hdc, 0, 0, text.as_ptr(), text.len() as i32, flags, &mut rc, &opts);
            SelectObject(self.hdc, old);
            GdiFlush(); // Shapes drawn next write to the same pixels directly.
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            EndBufferedPaint(self.buffer, 1);
            CloseThemeData(self.text_theme);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_color_math() {
        assert_eq!(mix(0xFF00_0000, 0xFFFF_FFFF, 0.5), 0xFF80_8080);
        assert_eq!(mix(0x0A14_1E28, 0x3228_1E14, 1.5), 0x3228_1E14);
        assert_eq!((coverage(-2.0), coverage(0.0), coverage(2.0)), (1.0, 0.5, 0.0));
        assert_eq!(blend(0, 0x80FF_0000, 1.0), 0x8080_0000, "premultiplied over nothing");
        assert_eq!(blend(0xFF20_2020, 0xFF12_3456, 1.0), 0xFF12_3456, "opaque covers");
        assert_eq!(blend(0xFF20_2020, 0x0DFF_FFFF, 1.0), 0xFF2B_2B2B, "a card on the solid window color");
        let pal = Palette::current();
        assert!(pal.high_contrast || pal.window != pal.text);
    }
}
