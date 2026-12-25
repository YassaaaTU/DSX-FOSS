//! Native Win32 control window and notification-area (tray) icon.
//!
//! The UI thread never polls: the worker posts `WM_APP_REFRESH` when its status changes, and only
//! labels whose text changed are repainted. Slow jobs (driver install, update check, autostart) run on
//! short-lived threads and report back with `WM_APP_JOB_DONE`, so the window never freezes. Colors,
//! fonts, cards and toggle switches come from [`theme`] and follow the system theme live.

use crate::controller_manager::{Notice, RuntimeStatus, SharedControllerState};
use crate::driver_setup::{install_missing_drivers, DriverHealth};
use crate::dualsense::{BatteryStatus, Lightbar, TransportType, TriggerPreset};
use crate::installer;
use crate::theme::{self, Fonts, Palette};
use crate::updater::{check_latest_release_out_of_process, open_url_in_browser, UpdateInfo, CURRENT_VERSION};
use crate::vigem::{BusState, EmulationTarget};
use crate::win::wide;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::{mem, ptr};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, InvalidateRect, RedrawWindow, SelectObject, SetBkColor,
    SetBkMode, SetTextColor, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HBRUSH, HDC,
    PAINTSTRUCT, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    BST_CHECKED, CDDS_PREPAINT, CDIS_FOCUS, CDIS_HOT, CDRF_SKIPDEFAULT, NMCUSTOMDRAW,
    NMHDR, NM_CUSTOMDRAW,
};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS_NAME: &str = "DSX_FOSS_MainWindowClass";
/// Registered message other instances use to reach this one (see [`signal_running_instance`]).
const CMD_MESSAGE: &str = "DSX_FOSS_Command";
pub const CMD_SHOW: usize = 1;
pub const CMD_QUIT: usize = 2;

// WM_APP range: WM_USER + n collides with dialog messages such as DM_SETDEFID under IsDialogMessage.
const WM_TRAYICON: u32 = WM_APP + 1;
const WM_APP_REFRESH: u32 = WM_APP + 2;
const WM_APP_JOB_DONE: u32 = WM_APP + 3;

const TIMER_DEVICES: usize = 1;
const TIMER_TRAY_RETRY: usize = 2;
const TIMER_THEME: usize = 3;

const WINDOW_STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const WINDOW_EX_STYLE: u32 = WS_EX_CONTROLPARENT;
const SS_CENTER: u32 = 0x0001;
const SS_NOPREFIX: u32 = 0x0080;
const SS_CENTERIMAGE: u32 = 0x0200;
const SS_ENDELLIPSIS: u32 = 0x4000;

// Tray menu commands
const IDM_OPEN_GUI: i32 = 1000;
const IDM_RECLOAK: i32 = 1001;
const IDM_DISCONNECT: i32 = 1002;
const IDM_TOGGLE_REMOTE_PLAY: i32 = 1004;
const IDM_MODE_BASE: i32 = 1005; // + index into EMULATION
const IDM_TRIG_BASE: i32 = 1010; // + index into TRIGGERS
const IDM_AUTOSTART: i32 = 1021;
const IDM_CHECK_UPDATES: i32 = 1030;
const IDM_EXIT: i32 = 1099;

// Window controls
const IDC_COMBO_EMULATION: i32 = 2001;
const IDC_COMBO_TRIGGERS: i32 = 2002;
const IDC_COMBO_DEADZONE: i32 = 2003;
const IDC_TGL_HIDHIDE: i32 = 2004;
const IDC_TGL_PARSEC: i32 = 2005;
const IDC_TGL_AUTOSTART: i32 = 2006;
const IDC_BTN_EVICT: i32 = 2007;
const IDC_BTN_DRIVERS: i32 = 2008;
const IDC_BTN_UPDATE: i32 = 2011;
const IDC_TGL_REMOTE_PLAY: i32 = 2012;
const IDC_BTN_REMOTE_PLAY: i32 = 2013;
const IDC_BTN_DISCONNECT: i32 = 2014;
const IDC_COMBO_RUMBLE: i32 = 2015;
const IDC_COMBO_LIGHTBAR: i32 = 2016;
const IDC_COMBO_IDLE: i32 = 2017;
const IDC_TGL_COMBO_OFF: i32 = 2018;
const IDC_TGL_LOW_BATTERY: i32 = 2019;
const IDC_TGL_CLOSE_TO_TRAY: i32 = 2020;
const IDC_ICON: i32 = 2040;
const IDC_TITLE: i32 = 2041;
const IDC_SUBTITLE: i32 = 2042;
const IDC_LBL_REMOTE_PLAY: i32 = 2043;
const IDC_LBL_DRIVERS: i32 = 2044;
const IDC_LBL_VERSION: i32 = 2045;

const EMULATION: [(EmulationTarget, &str); 2] =
    [(EmulationTarget::Xbox360, "Xbox 360"), (EmulationTarget::DualShock4, "DualShock 4")];
const TRIGGERS: [(TriggerPreset, &str); 4] = [
    (TriggerPreset::Off, "Off"),
    (TriggerPreset::Rigid, "Rigid"),
    (TriggerPreset::WeaponClick, "Weapon click"),
    (TriggerPreset::GameCubeClick, "GameCube click"),
];
const DEADZONES: [(f32, &str); 6] =
    [(0.00, "0% (raw)"), (0.03, "3%"), (0.05, "5% (default)"), (0.08, "8%"), (0.12, "12%"), (0.15, "15%")];
const RUMBLE: [(u8, &str); 5] = [(0, "Off"), (25, "25%"), (50, "50%"), (75, "75%"), (100, "100%")];
const LIGHTBAR: [(Lightbar, &str); 8] = [
    (Lightbar::Blue, "Blue"),
    (Lightbar::Red, "Red"),
    (Lightbar::Green, "Green"),
    (Lightbar::Purple, "Purple"),
    (Lightbar::Orange, "Orange"),
    (Lightbar::White, "White"),
    (Lightbar::Battery, "Battery level"),
    (Lightbar::Off, "Off"),
];
const IDLE: [(u16, &str); 6] = [
    (0, "Never"),
    (5, "After 5 minutes"),
    (10, "After 10 minutes"),
    (15, "After 15 minutes"),
    (30, "After 30 minutes"),
    (60, "After 1 hour"),
];

// ---------------------------------------------------------------------------------------------
// Layout (96-DPI client coordinates, scaled to the window's DPI)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Icon,
    Title,
    Subtitle,
    Section,
    Label,
    Combo,
    Toggle,
    Button,
}

struct Ctl {
    id: i32,
    kind: Kind,
    text: &'static str,
    rect: (i32, i32, i32, i32),
}

const CLIENT_SIZE: (i32, i32) = (820, 524);
const ROW: i32 = 40;
const PAD: i32 = 16;
const COL_W: i32 = 380;
const COMBO_W: i32 = 184;
const BUTTON_W: i32 = 132;
const CARD_RADIUS: i32 = 8;
/// `(x, y, rows)` of each card.
const CARDS: [(i32, i32, i32); 4] = [(20, 104, 5), (20, 344, 3), (420, 104, 5), (420, 344, 4)];

const fn ctl(id: i32, kind: Kind, text: &'static str, x: i32, y: i32, w: i32, h: i32) -> Ctl {
    Ctl { id, kind, text, rect: (x, y, w, h) }
}
const fn section(id: i32, card: usize, text: &'static str) -> Ctl {
    ctl(id, Kind::Section, text, CARDS[card].0, CARDS[card].1 - 26, COL_W, 22)
}
const fn label(id: i32, card: usize, row: i32, control_w: i32, text: &'static str) -> Ctl {
    let (x, y, _) = CARDS[card];
    ctl(id, Kind::Label, text, x + PAD, y + row * ROW + 2, COL_W - 2 * PAD - control_w - 8, ROW - 4)
}
/// Combo boxes are centered in their row once their real height is known.
const fn combo(id: i32, card: usize, row: i32) -> Ctl {
    let (x, y, _) = CARDS[card];
    ctl(id, Kind::Combo, "", x + COL_W - PAD - COMBO_W, y + row * ROW, COMBO_W, ROW)
}
/// A toggle spans its whole row: the label on the left, the switch on the right.
const fn toggle(id: i32, card: usize, row: i32, text: &'static str) -> Ctl {
    let (x, y, _) = CARDS[card];
    ctl(id, Kind::Toggle, text, x + PAD, y + row * ROW + 2, COL_W - 2 * PAD + 3, ROW - 4)
}
const fn button(id: i32, card: usize, row: i32, text: &'static str) -> Ctl {
    let (x, y, _) = CARDS[card];
    ctl(id, Kind::Button, text, x + COL_W - PAD - BUTTON_W, y + row * ROW + 5, BUTTON_W, 30)
}

// Creation order is the Tab order. A label created right before its combo box names it for screen
// readers. Headings and constant labels get IDs from 2050 up.
const CONTROLS: [Ctl; 35] = [
    ctl(IDC_ICON, Kind::Icon, "\u{E7FC}", 20, 18, 40, 44),
    ctl(IDC_TITLE, Kind::Title, "No controller", 70, 14, 560, 30),
    ctl(IDC_SUBTITLE, Kind::Subtitle, "", 70, 44, 560, 22),
    ctl(IDC_BTN_DISCONNECT, Kind::Button, "Disconnect", CLIENT_SIZE.0 - 20 - BUTTON_W, 24, BUTTON_W, 32),
    section(2060, 0, "Controller"),
    label(2051, 0, 0, COMBO_W, "Emulate as"),
    combo(IDC_COMBO_EMULATION, 0, 0),
    label(2052, 0, 1, COMBO_W, "Adaptive triggers"),
    combo(IDC_COMBO_TRIGGERS, 0, 1),
    label(2053, 0, 2, COMBO_W, "Stick deadzone"),
    combo(IDC_COMBO_DEADZONE, 0, 2),
    label(2054, 0, 3, COMBO_W, "Rumble strength"),
    combo(IDC_COMBO_RUMBLE, 0, 3),
    label(2055, 0, 4, COMBO_W, "Lightbar"),
    combo(IDC_COMBO_LIGHTBAR, 0, 4),
    section(2061, 1, "Bluetooth"),
    label(2056, 1, 0, COMBO_W, "Turn off when idle"),
    combo(IDC_COMBO_IDLE, 1, 0),
    toggle(IDC_TGL_COMBO_OFF, 1, 1, "Hold PS + Options to turn off"),
    toggle(IDC_TGL_LOW_BATTERY, 1, 2, "Low battery notification"),
    section(2062, 2, "General"),
    toggle(IDC_TGL_HIDHIDE, 2, 0, "Hide controller from other apps"),
    toggle(IDC_TGL_PARSEC, 2, 1, "Keep Player 1 slot (Parsec co-op)"),
    toggle(IDC_TGL_REMOTE_PLAY, 2, 2, "Pause for PS Remote Play"),
    toggle(IDC_TGL_AUTOSTART, 2, 3, "Start with Windows"),
    toggle(IDC_TGL_CLOSE_TO_TRAY, 2, 4, "Minimize and close to tray"),
    section(2063, 3, "Tools"),
    label(2057, 3, 0, BUTTON_W, "Games see two controllers?"),
    button(IDC_BTN_EVICT, 3, 0, "Fix now"),
    label(IDC_LBL_REMOTE_PLAY, 3, 1, BUTTON_W, "PS Remote Play mode"),
    button(IDC_BTN_REMOTE_PLAY, 3, 1, "Turn on"),
    label(IDC_LBL_DRIVERS, 3, 2, BUTTON_W, "Drivers"),
    button(IDC_BTN_DRIVERS, 3, 2, "Check"),
    label(IDC_LBL_VERSION, 3, 3, BUTTON_W, "Version"),
    button(IDC_BTN_UPDATE, 3, 3, "Check for updates"),
];

fn kind_of(id: i32) -> Kind {
    CONTROLS.iter().find(|c| c.id == id).map_or(Kind::Label, |c| c.kind)
}

// ---------------------------------------------------------------------------------------------
// UI-thread state
// ---------------------------------------------------------------------------------------------

const JOB_DRIVERS: u8 = 1;
const JOB_UPDATE: u8 = 2;
const JOB_AUTOSTART: u8 = 4;

enum Job {
    Drivers(Result<String, String>),
    Update(Option<UpdateInfo>),
    Autostart(Result<(), String>),
}

/// UI-thread state. Cells only, borrowed for an instant, so message re-entrancy (MessageBox,
/// TrackPopupMenu pump messages) can never trip a borrow.
struct Ui {
    fonts: Cell<Fonts>,
    palette: Cell<Palette>,
    bg_brush: Cell<HBRUSH>,
    card_brush: Cell<HBRUSH>,
    dpi: Cell<u32>,
    connected: Cell<bool>,
    icon_small: Cell<HICON>,
    icon_big: Cell<HICON>,
    drivers: Cell<DriverHealth>,
    autostart: Cell<bool>,
    jobs: Cell<u8>,
    msg_taskbar_created: Cell<u32>,
    msg_command: Cell<u32>,
    last_tip: RefCell<String>,
}

thread_local! {
    static UI: Ui = const {
        Ui {
            fonts: Cell::new(Fonts::NONE),
            palette: Cell::new(Palette::LIGHT),
            bg_brush: Cell::new(ptr::null_mut()),
            card_brush: Cell::new(ptr::null_mut()),
            dpi: Cell::new(96),
            connected: Cell::new(false),
            icon_small: Cell::new(ptr::null_mut()),
            icon_big: Cell::new(ptr::null_mut()),
            drivers: Cell::new(DriverHealth { vigem: BusState::Missing, hidhide_installed: false }),
            autostart: Cell::new(false),
            jobs: Cell::new(0),
            msg_taskbar_created: Cell::new(0),
            msg_command: Cell::new(0),
            last_tip: RefCell::new(String::new()),
        }
    };
}

static SHARED: OnceLock<Arc<SharedControllerState>> = OnceLock::new();
static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static MAIN_HWND: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static REFRESH_PENDING: AtomicBool = AtomicBool::new(false);
static DRIVERS_DIRTY: AtomicBool = AtomicBool::new(false);

fn shared() -> &'static SharedControllerState {
    SHARED.get().expect("UI used before run_gui_and_tray_loop")
}

/// Signals the worker to stop and waits until it unplugs the virtual pad and restores drivers/HidHide.
fn stop_worker() {
    shared().shutdown();
    if let Some(worker) = WORKER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = worker.join();
    }
}

/// Asks the UI thread to repaint the status. Callable from any thread; coalesces bursts.
pub fn notify_ui() {
    let hwnd = MAIN_HWND.load(Ordering::Acquire);
    if !hwnd.is_null()
        && !REFRESH_PENDING.swap(true, Ordering::AcqRel)
        && unsafe { PostMessageW(hwnd, WM_APP_REFRESH, 0, 0) } == 0
    {
        REFRESH_PENDING.store(false, Ordering::Release);
    }
}

/// Asks the UI thread to re-query driver health on the next refresh.
pub fn notify_drivers_changed() {
    DRIVERS_DIRTY.store(true, Ordering::Release);
    notify_ui();
}

/// Sends a command (`CMD_SHOW` / `CMD_QUIT`) to an already-running instance and returns its process ID.
pub fn signal_running_instance(cmd: usize) -> Option<u32> {
    unsafe {
        let hwnd = FindWindowW(wide(CLASS_NAME).as_ptr(), ptr::null());
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        AllowSetForegroundWindow(pid);
        let msg = RegisterWindowMessageW(wide(CMD_MESSAGE).as_ptr());
        (PostMessageW(hwnd, msg, cmd, 0) != 0).then_some(pid)
    }
}

pub fn run_gui_and_tray_loop(
    shared_state: Arc<SharedControllerState>,
    start_minimized: bool,
    worker: Option<JoinHandle<()>>,
) {
    let _ = SHARED.set(shared_state);
    *WORKER.lock().unwrap_or_else(|e| e.into_inner()) = worker;
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let load_icon = |metric| {
            let size = GetSystemMetrics(metric);
            LoadImageW(hinst, ptr::without_provenance(1), IMAGE_ICON, size, size, LR_SHARED) as HICON
        };
        UI.with(|ui| {
            ui.icon_small.set(load_icon(SM_CXSMICON));
            ui.icon_big.set(load_icon(SM_CXICON));
            ui.drivers.set(DriverHealth::check());
            ui.autostart.set(installer::autostart_enabled());
            ui.msg_taskbar_created.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
            ui.msg_command.set(RegisterWindowMessageW(wide(CMD_MESSAGE).as_ptr()));
        });

        let class = wide(CLASS_NAME);
        let wc = WNDCLASSEXW {
            cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: UI.with(|ui| ui.icon_big.get()),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: ptr::null_mut(), // painted in WM_PAINT
            lpszMenuName: ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: UI.with(|ui| ui.icon_small.get()),
        };
        RegisterClassExW(&wc);

        let title = wide("DSX-FOSS");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE,
            class.as_ptr(),
            title.as_ptr(),
            WINDOW_STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        if !start_minimized || !UI.with(|ui| ui.drivers.get()).all_ready() {
            show_window(hwnd);
        }
        if installer::legacy_autostart_present() {
            start_job(hwnd, JOB_AUTOSTART, || Job::Autostart(installer::set_autostart(true)));
        }

        let mut msg: MSG = mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    stop_worker();
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let (taskbar_created, command) = UI.with(|ui| (ui.msg_taskbar_created.get(), ui.msg_command.get()));
    match msg {
        WM_CREATE => {
            on_create(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint(hwnd, hdc);
            EndPaint(hwnd, &ps);
            0
        }
        // Themed controls draw their parent's background behind rounded corners through this.
        WM_PRINTCLIENT => {
            paint(hwnd, wparam as HDC);
            0
        }
        WM_CTLCOLORSTATIC => ctl_color_static(wparam as HDC, lparam as HWND),
        WM_CTLCOLORLISTBOX if UI.with(|ui| ui.palette.get().dark) => {
            let pal = UI.with(|ui| ui.palette.get());
            SetTextColor(wparam as HDC, pal.text);
            SetBkColor(wparam as HDC, pal.card);
            UI.with(|ui| ui.card_brush.get()) as LRESULT
        }
        WM_NOTIFY => {
            let hdr = &*(lparam as *const NMHDR);
            if hdr.code == NM_CUSTOMDRAW && kind_of(hdr.idFrom as i32) == Kind::Toggle {
                let cd = &*(lparam as *const NMCUSTOMDRAW);
                if cd.dwDrawStage == CDDS_PREPAINT {
                    draw_toggle_row(cd);
                    return CDRF_SKIPDEFAULT as LRESULT;
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_REFRESH => {
            REFRESH_PENDING.store(false, Ordering::Release);
            if DRIVERS_DIRTY.swap(false, Ordering::AcqRel) {
                UI.with(|ui| ui.drivers.set(DriverHealth::check()));
            }
            refresh(hwnd);
            0
        }
        WM_TRAYICON => {
            match lparam as u32 & 0xFFFF {
                WM_LBUTTONUP => show_window(hwnd),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            on_command(hwnd, (wparam & 0xFFFF) as i32, ((wparam >> 16) & 0xFFFF) as u32);
            0
        }
        WM_APP_JOB_DONE => {
            on_job_done(hwnd, wparam as u8, *Box::from_raw(lparam as *mut Job));
            0
        }
        // With "Minimize and close to tray" on, minimizing hides the window instead of leaving a
        // taskbar button. The title-bar button is caught before its animation; the taskbar
        // button, Win+Down and Win+M minimize without SC_MINIMIZE, so hide after those too.
        WM_SYSCOMMAND if wparam & 0xFFF0 == SC_MINIMIZE as usize && to_tray() => {
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_SIZE if wparam == SIZE_MINIMIZED as usize && to_tray() => {
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_DEVICECHANGE => {
            // Debounce: plugging one device fires a burst of these.
            if wparam == DBT_DEVNODES_CHANGED as usize {
                SetTimer(hwnd, TIMER_DEVICES, 400, None);
            }
            1
        }
        // Light/dark, accent or high-contrast change: these arrive in bursts, so apply once.
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_DWMCOLORIZATIONCOLORCHANGED => {
            SetTimer(hwnd, TIMER_THEME, 100, None);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            match wparam {
                TIMER_DEVICES => {
                    KillTimer(hwnd, TIMER_DEVICES);
                    shared().notify_devices_changed();
                    UI.with(|ui| ui.drivers.set(DriverHealth::check()));
                    refresh(hwnd);
                }
                TIMER_THEME => {
                    KillTimer(hwnd, TIMER_THEME);
                    apply_theme(hwnd, false);
                }
                TIMER_TRAY_RETRY if tray_icon(hwnd, NIM_ADD) => {
                    KillTimer(hwnd, TIMER_TRAY_RETRY);
                }
                _ => {}
            }
            0
        }
        WM_POWERBROADCAST => {
            if wparam == PBT_APMRESUMEAUTOMATIC as usize {
                shared().request_reconnect(false);
            }
            1
        }
        WM_DPICHANGED => {
            apply_dpi(hwnd, (wparam & 0xFFFF) as u32, false);
            let rc = &*(lparam as *const RECT);
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                rc.left,
                rc.top,
                rc.right - rc.left,
                rc.bottom - rc.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            0
        }
        // The X button and Alt+F4. Quit stays in the tray menu.
        WM_CLOSE => {
            if to_tray() {
                ShowWindow(hwnd, SW_HIDE);
            } else {
                DestroyWindow(hwnd);
            }
            0
        }
        // Sign-out, restart, shutdown, or an installer closing apps. Windows may end the process as soon
        // as this returns, so restore the drivers and HidHide first.
        WM_ENDSESSION if wparam != 0 => {
            stop_worker();
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            shared().shutdown();
            MAIN_HWND.store(ptr::null_mut(), Ordering::Release);
            tray_icon(hwnd, NIM_DELETE);
            UI.with(|ui| {
                ui.fonts.replace(Fonts::NONE).delete();
                DeleteObject(ui.bg_brush.replace(ptr::null_mut()));
                DeleteObject(ui.card_brush.replace(ptr::null_mut()));
            });
            PostQuitMessage(0);
            0
        }
        _ if msg != 0 && msg == taskbar_created => {
            // Explorer restarted: our icon is gone.
            tray_icon(hwnd, NIM_ADD);
            0
        }
        _ if msg != 0 && msg == command => {
            match wparam {
                CMD_SHOW => show_window(hwnd),
                CMD_QUIT => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn on_create(hwnd: HWND) {
    let hinst = GetModuleHandleW(ptr::null());
    for c in &CONTROLS {
        let (class, style) = match c.kind {
            Kind::Icon => ("STATIC", SS_NOPREFIX | SS_CENTER | SS_CENTERIMAGE),
            Kind::Title | Kind::Subtitle | Kind::Section => ("STATIC", SS_NOPREFIX | SS_ENDELLIPSIS),
            Kind::Label => ("STATIC", SS_NOPREFIX | SS_ENDELLIPSIS | SS_CENTERIMAGE),
            Kind::Combo => ("COMBOBOX", CBS_DROPDOWNLIST as u32 | WS_VSCROLL | WS_TABSTOP),
            Kind::Toggle => ("BUTTON", BS_AUTOCHECKBOX as u32 | WS_TABSTOP),
            Kind::Button => ("BUTTON", BS_PUSHBUTTON as u32 | WS_TABSTOP),
        };
        CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(c.text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            0,
            0,
            hwnd,
            c.id as isize as HMENU,
            hinst,
            ptr::null(),
        );
    }
    let fill = |id: i32, items: &mut dyn Iterator<Item = &str>| {
        let combo = GetDlgItem(hwnd, id);
        for item in items {
            SendMessageW(combo, CB_ADDSTRING, 0, wide(item).as_ptr() as LPARAM);
        }
    };
    fill(IDC_COMBO_EMULATION, &mut EMULATION.iter().map(|o| o.1));
    fill(IDC_COMBO_TRIGGERS, &mut TRIGGERS.iter().map(|o| o.1));
    fill(IDC_COMBO_DEADZONE, &mut DEADZONES.iter().map(|o| o.1));
    fill(IDC_COMBO_RUMBLE, &mut RUMBLE.iter().map(|o| o.1));
    fill(IDC_COMBO_LIGHTBAR, &mut LIGHTBAR.iter().map(|o| o.1));
    fill(IDC_COMBO_IDLE, &mut IDLE.iter().map(|o| o.1));

    apply_theme(hwnd, true);
    apply_dpi(hwnd, GetDpiForWindow(hwnd), true);

    // The app usually runs elevated; let Explorer and non-elevated instances still reach us (UIPI).
    UI.with(|ui| {
        for m in [ui.msg_taskbar_created.get(), ui.msg_command.get()] {
            ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, ptr::null_mut());
        }
    });
    MAIN_HWND.store(hwnd, Ordering::Release);
    if !tray_icon(hwnd, NIM_ADD) {
        // Explorer is not ready yet (early sign-in): keep trying.
        SetTimer(hwnd, TIMER_TRAY_RETRY, 2000, None);
    }
    sync_controls(hwnd);
    refresh(hwnd);
}

/// Re-reads the system theme; if it changed (or `force`), recolors the window and its controls.
unsafe fn apply_theme(hwnd: HWND, force: bool) {
    let pal = Palette::current();
    if !force && UI.with(|ui| ui.palette.get()) == pal {
        return;
    }
    UI.with(|ui| {
        ui.palette.set(pal);
        DeleteObject(ui.bg_brush.replace(CreateSolidBrush(pal.bg)));
        DeleteObject(ui.card_brush.replace(CreateSolidBrush(pal.card)));
    });
    theme::apply_to_window(hwnd, &pal);
    for c in CONTROLS.iter().filter(|c| matches!(c.kind, Kind::Combo | Kind::Toggle | Kind::Button)) {
        theme::apply_to_control(GetDlgItem(hwnd, c.id), c.kind == Kind::Combo, &pal);
    }
    RedrawWindow(hwnd, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_FRAME);
}

/// Creates fonts for `dpi` and lays the controls out.
unsafe fn apply_dpi(hwnd: HWND, dpi: u32, resize_window: bool) {
    let dpi = if dpi == 0 { 96 } else { dpi };
    let scale = |v: i32| v * dpi as i32 / 96;
    let fonts = Fonts::new(dpi);

    for c in &CONTROLS {
        let h = GetDlgItem(hwnd, c.id);
        let (x, y, w, ht) = c.rect;
        let font = match c.kind {
            Kind::Icon if !fonts.icon.is_null() => fonts.icon,
            Kind::Title => fonts.title,
            Kind::Section => fonts.strong,
            _ => fonts.body,
        };
        SendMessageW(h, WM_SETFONT, font as WPARAM, 0);
        if c.kind == Kind::Combo {
            // Taller selection field (Windows 11 controls are ~32 px), centered in its row.
            SendMessageW(h, CB_SETITEMHEIGHT, usize::MAX, scale(22) as LPARAM);
            MoveWindow(h, scale(x), scale(y), scale(w), scale(300), 0);
            let mut rc: RECT = mem::zeroed();
            GetWindowRect(h, &mut rc);
            let top = scale(y) + (scale(ht) - (rc.bottom - rc.top)) / 2;
            MoveWindow(h, scale(x), top, scale(w), scale(300), 1);
        } else {
            MoveWindow(h, scale(x), scale(y), scale(w), scale(ht), 1);
        }
    }
    if fonts.icon.is_null() {
        SetWindowTextW(GetDlgItem(hwnd, IDC_ICON), wide("").as_ptr());
    }
    UI.with(|ui| {
        ui.fonts.replace(fonts).delete();
        ui.dpi.set(dpi);
    });

    if resize_window {
        let mut rc = RECT { left: 0, top: 0, right: scale(CLIENT_SIZE.0), bottom: scale(CLIENT_SIZE.1) };
        AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE, 0, WINDOW_EX_STYLE, dpi);
        SetWindowPos(
            hwnd,
            ptr::null_mut(),
            0,
            0,
            rc.right - rc.left,
            rc.bottom - rc.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    InvalidateRect(hwnd, ptr::null(), 1);
}

/// Window background, cards and the dividers between their rows.
unsafe fn paint(hwnd: HWND, hdc: HDC) {
    let (pal, dpi) = UI.with(|ui| (ui.palette.get(), ui.dpi.get() as i32));
    let s = |v: i32| v * dpi / 96;
    let mut client: RECT = mem::zeroed();
    GetClientRect(hwnd, &mut client);
    theme::fill(hdc, &client, pal.bg);
    for (x, y, rows) in CARDS {
        let rc = RECT { left: s(x), top: s(y), right: s(x + COL_W), bottom: s(y + rows * ROW) };
        theme::card(hdc, &rc, s(CARD_RADIUS), &pal);
        for i in 1..rows {
            let top = s(y + i * ROW);
            let line = RECT { left: s(x + PAD), top, right: s(x + COL_W - PAD), bottom: top + s(1).max(1) };
            theme::fill(hdc, &line, pal.divider);
        }
    }
}

/// Text color and background for labels: on a card or on the window.
unsafe fn ctl_color_static(hdc: HDC, ctrl: HWND) -> LRESULT {
    let (pal, bg, card, connected) =
        UI.with(|ui| (ui.palette.get(), ui.bg_brush.get(), ui.card_brush.get(), ui.connected.get()));
    let kind = kind_of(GetDlgCtrlID(ctrl));
    let on_card = kind == Kind::Label;
    let color = match kind {
        Kind::Subtitle => pal.text2,
        Kind::Icon if !connected => pal.text2,
        Kind::Icon => pal.accent,
        _ => pal.text,
    };
    SetTextColor(hdc, color);
    SetBkColor(hdc, if on_card { pal.card } else { pal.bg });
    (if on_card { card } else { bg }) as LRESULT
}

/// Draws a toggle row: its label, and a switch at the right edge.
unsafe fn draw_toggle_row(cd: &NMCUSTOMDRAW) {
    let (pal, fonts, dpi) = UI.with(|ui| (ui.palette.get(), ui.fonts.get(), ui.dpi.get()));
    let ctrl = cd.hdr.hwndFrom;
    let hdc = cd.hdc;
    let scale = dpi as f32 / 96.0;
    let enabled = IsWindowEnabled(ctrl) != 0;
    let on = SendMessageW(ctrl, BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
    // Focus ring only after keyboard use, like every native control (UISF_HIDEFOCUS = 1).
    let focus = cd.uItemState & CDIS_FOCUS != 0 && SendMessageW(ctrl, WM_QUERYUISTATE, 0, 0) & 1 == 0;

    theme::fill(hdc, &cd.rc, pal.card);
    let (sw, sh) = theme::toggle_size(scale);
    let mut text = [0u16; 128];
    let n = GetWindowTextW(ctrl, text.as_mut_ptr(), text.len() as i32).max(0);
    let mut rc = cd.rc;
    rc.right -= sw + (8.0 * scale) as i32;
    let old = SelectObject(hdc, fonts.body);
    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, if enabled { pal.text } else { pal.text2 });
    DrawTextW(hdc, text.as_ptr(), n, &mut rc, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
    SelectObject(hdc, old);

    let y = cd.rc.top + (cd.rc.bottom - cd.rc.top - sh) / 2;
    let state = theme::SwitchState { on, hot: cd.uItemState & CDIS_HOT != 0, enabled, focus };
    theme::toggle(hdc, cd.rc.right - sw, y, scale, state, &pal);
}

/// Adds, updates or removes the notification-area icon. Returns `false` if Explorer refused.
unsafe fn tray_icon(hwnd: HWND, action: u32) -> bool {
    let mut nid = notify_data(hwnd);
    if action != NIM_DELETE {
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = UI.with(|ui| ui.icon_small.get());
        let tip = UI.with(|ui| ui.last_tip.borrow().clone());
        copy_wide(&mut nid.szTip, if tip.is_empty() { "DSX-FOSS" } else { &tip });
    }
    Shell_NotifyIconW(action, &nid) != 0
}

/// Shows a Windows notification from the tray icon (respects Do Not Disturb / quiet hours).
unsafe fn show_notice(hwnd: HWND, notice: &Notice) {
    let mut nid = notify_data(hwnd);
    nid.uFlags = NIF_INFO;
    copy_wide(&mut nid.szInfoTitle, &notice.title);
    copy_wide(&mut nid.szInfo, &notice.text);
    nid.dwInfoFlags = if notice.warning { NIIF_WARNING } else { NIIF_INFO } | NIIF_RESPECT_QUIET_TIME;
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = mem::zeroed();
    nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid
}

/// Copies `s` into a fixed UTF-16 buffer, truncated, always NUL-terminated.
fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    let mut len = 0;
    for (d, c) in dst[..n].iter_mut().zip(s.encode_utf16()) {
        *d = c;
        len += 1;
    }
    dst[len] = 0;
}

fn to_tray() -> bool {
    shared().config().close_to_tray
}

unsafe fn show_window(hwnd: HWND) {
    sync_controls(hwnd);
    if IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    } else {
        ShowWindow(hwnd, SW_SHOW);
    }
    SetForegroundWindow(hwnd);
    refresh(hwnd);
}

/// Sets a control's text only if it differs, so unchanged labels never flicker or repaint.
unsafe fn set_text(hwnd: HWND, id: i32, text: &str) {
    let h = GetDlgItem(hwnd, id);
    let new = wide(text);
    let mut cur = [0u16; 512];
    let n = GetWindowTextW(h, cur.as_mut_ptr(), cur.len() as i32).max(0) as usize;
    if cur[..n] != new[..new.len() - 1] {
        SetWindowTextW(h, new.as_ptr());
    }
}

unsafe fn is_checked(hwnd: HWND, id: i32) -> bool {
    SendMessageW(GetDlgItem(hwnd, id), BM_GETCHECK, 0, 0) != 0
}

unsafe fn set_checked(hwnd: HWND, id: i32, on: bool) {
    SendMessageW(GetDlgItem(hwnd, id), BM_SETCHECK, on as usize, 0);
}

unsafe fn enable(hwnd: HWND, id: i32, on: bool) {
    let h = GetDlgItem(hwnd, id);
    if (IsWindowEnabled(h) != 0) != on {
        EnableWindow(h, on as i32);
    }
}

/// Index of the option nearest to `value` (settings files may hold values between the presets).
fn nearest<T: Copy>(options: &[(T, &str)], value: f32, as_f32: impl Fn(T) -> f32) -> usize {
    (0..options.len())
        .min_by(|&a, &b| (as_f32(options[a].0) - value).abs().total_cmp(&(as_f32(options[b].0) - value).abs()))
        .unwrap_or(0)
}

/// Copies the settings into the controls.
unsafe fn sync_controls(hwnd: HWND) {
    let cfg = shared().config();
    let select = |id: i32, index: usize| {
        SendMessageW(GetDlgItem(hwnd, id), CB_SETCURSEL, index, 0);
    };
    select(IDC_COMBO_EMULATION, EMULATION.iter().position(|o| o.0 == cfg.emulation_target).unwrap_or(0));
    select(IDC_COMBO_TRIGGERS, TRIGGERS.iter().position(|o| o.0 == cfg.trigger_preset).unwrap_or(0));
    select(IDC_COMBO_DEADZONE, nearest(&DEADZONES, cfg.deadzone, |v| v));
    select(IDC_COMBO_RUMBLE, nearest(&RUMBLE, cfg.rumble_percent as f32, |v| v as f32));
    select(IDC_COMBO_LIGHTBAR, LIGHTBAR.iter().position(|o| o.0 == cfg.lightbar).unwrap_or(0));
    select(IDC_COMBO_IDLE, nearest(&IDLE, cfg.idle_off_minutes as f32, |v| v as f32));
    set_checked(hwnd, IDC_TGL_COMBO_OFF, cfg.ps_options_off);
    set_checked(hwnd, IDC_TGL_LOW_BATTERY, cfg.low_battery_alert);
    set_checked(hwnd, IDC_TGL_HIDHIDE, cfg.auto_cloak_hidhide);
    set_checked(hwnd, IDC_TGL_PARSEC, cfg.pin_host_slot_for_parsec);
    set_checked(hwnd, IDC_TGL_REMOTE_PLAY, cfg.auto_pause_for_remote_play);
    set_checked(hwnd, IDC_TGL_AUTOSTART, UI.with(|ui| ui.autostart.get()));
    set_checked(hwnd, IDC_TGL_CLOSE_TO_TRAY, cfg.close_to_tray);
}

/// Title and one-line summary for the header and the tray icon's tooltip.
fn status_text(st: &RuntimeStatus) -> (&'static str, String) {
    let pad = match st {
        RuntimeStatus::Connected(pad) => pad,
        RuntimeStatus::Waiting(text) => return ("No controller", text.clone()),
        RuntimeStatus::RemotePlay(text) => return ("PS Remote Play mode", text.clone()),
    };
    let mut parts = vec![match pad.transport {
        TransportType::Usb => "USB".to_string(),
        TransportType::Bluetooth => "Bluetooth".to_string(),
    }];
    match pad.battery {
        Some((_, BatteryStatus::Full)) => parts.push("Fully charged".into()),
        Some((pct, BatteryStatus::Charging)) => parts.push(format!("Charging, {pct}%")),
        Some((pct, _)) => parts.push(format!("Battery {pct}%")),
        None => {}
    }
    parts.push(match (pad.target, pad.slot) {
        (EmulationTarget::DualShock4, _) => "DualShock 4".into(),
        (EmulationTarget::Xbox360, Some(slot)) => format!("Player {}", slot + 1),
        (EmulationTarget::Xbox360, None) => "Xbox 360".into(),
    });
    let access = match (pad.hidden, pad.shared) {
        (true, false) => "Hidden from other apps",
        (true, true) => "Another app still has it open",
        (false, _) => "Visible to all apps",
    };
    parts.push(access.into());
    (if pad.edge { "DualSense Edge" } else { "DualSense" }, parts.join("  \u{00B7}  "))
}

fn is_bluetooth(st: &RuntimeStatus) -> bool {
    matches!(st, RuntimeStatus::Connected(pad) if pad.transport == TransportType::Bluetooth)
}

/// Whether PS Remote Play mode is on, by request or because PS Remote Play runs.
fn is_remote_play(st: &RuntimeStatus) -> bool {
    shared().remote_play_manual() || matches!(st, RuntimeStatus::RemotePlay(_))
}

/// Repaints the status from the worker's latest status and shows any pending notification.
unsafe fn refresh(hwnd: HWND) {
    let shared = shared();
    let st = shared.status();

    let (title, subtitle) = status_text(&st);
    let tip = format!("DSX-FOSS: {title}\n{subtitle}");
    let tip_changed = UI.with(|ui| {
        let mut last = ui.last_tip.borrow_mut();
        (*last != tip).then(|| *last = tip).is_some()
    });
    if tip_changed {
        tray_icon(hwnd, NIM_MODIFY);
    }
    if let Some(notice) = shared.take_notice() {
        show_notice(hwnd, &notice);
    }
    if IsWindowVisible(hwnd) == 0 {
        return;
    }

    set_text(hwnd, IDC_TITLE, title);
    set_text(hwnd, IDC_SUBTITLE, &subtitle);
    let connected = matches!(st, RuntimeStatus::Connected(_));
    if UI.with(|ui| ui.connected.replace(connected)) != connected {
        InvalidateRect(GetDlgItem(hwnd, IDC_ICON), ptr::null(), 1);
    }
    enable(hwnd, IDC_BTN_DISCONNECT, is_bluetooth(&st));

    let (drv, jobs) = UI.with(|ui| (ui.drivers.get(), ui.jobs.get()));
    let rp = is_remote_play(&st);
    set_text(hwnd, IDC_LBL_REMOTE_PLAY, if rp { "PS Remote Play mode is on" } else { "PS Remote Play mode" });
    set_text(hwnd, IDC_BTN_REMOTE_PLAY, if rp { "Turn off" } else { "Turn on" });

    let (drivers, button) = if jobs & JOB_DRIVERS != 0 {
        if drv.vigem == BusState::Disabled && drv.hidhide_installed {
            ("Enabling driver...", "Enabling...")
        } else {
            ("Installing drivers...", "Installing...")
        }
    } else if rp {
        ("Drivers paused for Remote Play", "Check")
    } else {
        match (drv.vigem, drv.hidhide_installed) {
            (BusState::Ready, true) => ("Drivers installed", "Check"),
            (BusState::Disabled, true) => ("ViGEmBus driver disabled", "Enable"),
            (BusState::Missing, true) => ("ViGEmBus driver missing", "Install"),
            (BusState::Ready, false) => ("HidHide driver missing", "Install"),
            (BusState::Disabled | BusState::Missing, false) => ("Drivers missing", "Install"),
        }
    };
    set_text(hwnd, IDC_LBL_DRIVERS, drivers);
    set_text(hwnd, IDC_BTN_DRIVERS, button);

    let update = shared.update_info();
    let (version, button) = match (&update.latest_tag, update.update_available) {
        (Some(tag), true) => (format!("Version {} is available", tag.trim_start_matches('v')), "Download"),
        _ if jobs & JOB_UPDATE != 0 => ("Checking for updates...".into(), "Checking..."),
        _ => (format!("Version {CURRENT_VERSION}"), "Check for updates"),
    };
    set_text(hwnd, IDC_LBL_VERSION, &version);
    set_text(hwnd, IDC_BTN_UPDATE, button);
    enable(hwnd, IDC_BTN_UPDATE, jobs & JOB_UPDATE == 0);
}

unsafe fn on_command(hwnd: HWND, id: i32, code: u32) {
    let shared = shared();
    match id {
        IDM_OPEN_GUI => show_window(hwnd),
        IDM_RECLOAK | IDC_BTN_EVICT => shared.request_reconnect(true),
        IDM_DISCONNECT | IDC_BTN_DISCONNECT => shared.request_disconnect(),
        IDC_BTN_DRIVERS => {
            if start_job(hwnd, JOB_DRIVERS, || Job::Drivers(install_missing_drivers())) {
                EnableWindow(GetDlgItem(hwnd, IDC_BTN_DRIVERS), 0);
                refresh(hwnd);
            }
        }
        IDC_BTN_UPDATE | IDM_CHECK_UPDATES => {
            let info = shared.update_info();
            match info.release_url.filter(|_| info.update_available) {
                Some(url) => open_url_in_browser(&url),
                None => {
                    let repo = shared.config().github_repo;
                    if start_job(hwnd, JOB_UPDATE, move || Job::Update(check_latest_release_out_of_process(&repo))) {
                        refresh(hwnd);
                    }
                }
            }
        }
        IDCANCEL => {
            ShowWindow(hwnd, SW_HIDE);
        }
        IDM_EXIT => {
            DestroyWindow(hwnd);
        }
        IDC_COMBO_EMULATION | IDC_COMBO_TRIGGERS | IDC_COMBO_DEADZONE | IDC_COMBO_RUMBLE | IDC_COMBO_LIGHTBAR
        | IDC_COMBO_IDLE
            if code == CBN_SELCHANGE =>
        {
            let Ok(i) = usize::try_from(SendMessageW(GetDlgItem(hwnd, id), CB_GETCURSEL, 0, 0)) else { return };
            shared.update_config(|c| match id {
                IDC_COMBO_EMULATION => c.emulation_target = EMULATION.get(i).map_or(c.emulation_target, |o| o.0),
                IDC_COMBO_TRIGGERS => c.trigger_preset = TRIGGERS.get(i).map_or(c.trigger_preset, |o| o.0),
                IDC_COMBO_DEADZONE => c.deadzone = DEADZONES.get(i).map_or(c.deadzone, |o| o.0),
                IDC_COMBO_RUMBLE => c.rumble_percent = RUMBLE.get(i).map_or(c.rumble_percent, |o| o.0),
                IDC_COMBO_LIGHTBAR => c.lightbar = LIGHTBAR.get(i).map_or(c.lightbar, |o| o.0),
                _ => c.idle_off_minutes = IDLE.get(i).map_or(c.idle_off_minutes, |o| o.0),
            });
        }
        IDC_TGL_HIDHIDE | IDC_TGL_PARSEC | IDC_TGL_REMOTE_PLAY | IDC_TGL_COMBO_OFF | IDC_TGL_LOW_BATTERY
        | IDC_TGL_CLOSE_TO_TRAY => {
            let on = is_checked(hwnd, id);
            shared.update_config(|c| match id {
                IDC_TGL_HIDHIDE => c.auto_cloak_hidhide = on,
                IDC_TGL_PARSEC => c.pin_host_slot_for_parsec = on,
                IDC_TGL_REMOTE_PLAY => c.auto_pause_for_remote_play = on,
                IDC_TGL_COMBO_OFF => c.ps_options_off = on,
                IDC_TGL_LOW_BATTERY => c.low_battery_alert = on,
                _ => c.close_to_tray = on,
            });
        }
        IDC_TGL_AUTOSTART | IDM_AUTOSTART => {
            let enable = if id == IDM_AUTOSTART { !UI.with(|ui| ui.autostart.get()) } else { is_checked(hwnd, id) };
            if !start_job(hwnd, JOB_AUTOSTART, move || Job::Autostart(installer::set_autostart(enable))) {
                sync_controls(hwnd);
            }
        }
        IDC_BTN_REMOTE_PLAY | IDM_TOGGLE_REMOTE_PLAY => {
            // "Turn off" always clears the manual request; auto-pause keeps the mode on while Remote Play runs.
            shared.set_remote_play_manual(!is_remote_play(&shared.status()));
            shared.request_reconnect(false);
            refresh(hwnd);
        }
        _ if (IDM_MODE_BASE..IDM_MODE_BASE + EMULATION.len() as i32).contains(&id) => {
            let target = EMULATION[(id - IDM_MODE_BASE) as usize].0;
            shared.update_config(|c| c.emulation_target = target);
            sync_controls(hwnd);
        }
        _ if (IDM_TRIG_BASE..IDM_TRIG_BASE + TRIGGERS.len() as i32).contains(&id) => {
            let preset = TRIGGERS[(id - IDM_TRIG_BASE) as usize].0;
            shared.update_config(|c| c.trigger_preset = preset);
            sync_controls(hwnd);
        }
        _ => {}
    }
}

/// Runs `work` on a background thread; its result comes back as `WM_APP_JOB_DONE`.
/// Returns `false` if the same kind of job is already running.
fn start_job(hwnd: HWND, bit: u8, work: impl FnOnce() -> Job + Send + 'static) -> bool {
    if UI.with(|ui| ui.jobs.get()) & bit != 0 {
        return false;
    }
    let target = hwnd as usize;
    let spawned = std::thread::Builder::new().name("dsx-job".into()).spawn(move || {
        let job = Box::into_raw(Box::new(work()));
        if unsafe { PostMessageW(target as HWND, WM_APP_JOB_DONE, bit as WPARAM, job as LPARAM) } == 0 {
            drop(unsafe { Box::from_raw(job) });
        }
    });
    if spawned.is_ok() {
        UI.with(|ui| ui.jobs.set(ui.jobs.get() | bit));
    }
    spawned.is_ok()
}

unsafe fn on_job_done(hwnd: HWND, bit: u8, job: Job) {
    UI.with(|ui| ui.jobs.set(ui.jobs.get() & !bit));
    let shared = shared();
    match job {
        Job::Drivers(result) => {
            UI.with(|ui| ui.drivers.set(DriverHealth::check()));
            shared.notify_devices_changed();
            EnableWindow(GetDlgItem(hwnd, IDC_BTN_DRIVERS), 1);
            refresh(hwnd);
            match result {
                Ok(text) => message(hwnd, &text, "DSX-FOSS Driver Manager", false),
                Err(text) => message(hwnd, &text, "DSX-FOSS Driver Setup Error", true),
            }
        }
        Job::Update(None) => {
            refresh(hwnd);
            let repo = shared.config().github_repo;
            message(
                hwnd,
                &format!(
                    "Could not reach GitHub Releases for '{repo}' (offline, or nothing published yet).\n\n\
                     DSX-FOSS works fully offline; no internet connection is required."
                ),
                "DSX-FOSS Update Check",
                false,
            );
        }
        Job::Update(Some(info)) => {
            let (available, tag, url) = (info.update_available, info.latest_tag.clone(), info.release_url.clone());
            shared.set_update_info(info);
            refresh(hwnd);
            if available {
                if let Some(url) = url {
                    open_url_in_browser(&url);
                }
                let tag = tag.unwrap_or_default();
                message(hwnd, &format!("Version {tag} is available. Opening the GitHub release page..."), "DSX-FOSS Update Available", false);
            } else {
                message(hwnd, &format!("You are running the latest version (v{CURRENT_VERSION})."), "DSX-FOSS Update Check", false);
            }
        }
        Job::Autostart(result) => {
            UI.with(|ui| ui.autostart.set(installer::autostart_enabled()));
            sync_controls(hwnd);
            if let Err(text) = result {
                message(hwnd, &text, "DSX-FOSS Autostart", true);
            }
        }
    }
}

unsafe fn message(hwnd: HWND, text: &str, title: &str, warning: bool) {
    let icon = if warning { MB_ICONWARNING } else { MB_ICONINFORMATION };
    MessageBoxW(hwnd, wide(text).as_ptr(), wide(title).as_ptr(), MB_OK | icon | MB_SETFOREGROUND);
}

unsafe fn show_menu(hwnd: HWND) {
    let shared = shared();
    let cfg = shared.config();
    let st = shared.status();
    let (autostart, jobs) = UI.with(|ui| (ui.autostart.get(), ui.jobs.get()));
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let add = |menu: HMENU, flags: u32, id: usize, text: &str| {
        AppendMenuW(menu, flags, id, wide(text).as_ptr());
    };
    let check = |on: bool| MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED };
    let grayed = |off: bool| if off { MF_GRAYED } else { 0 };
    let submenu = |options: &mut dyn Iterator<Item = (bool, &str)>, base: i32| {
        let sub = CreatePopupMenu();
        for (i, (on, label)) in options.enumerate() {
            add(sub, check(on), (base + i as i32) as usize, label);
        }
        sub
    };

    let (title, mut status) = status_text(&st);
    if matches!(st, RuntimeStatus::Connected(_)) {
        status = format!("{title}  \u{00B7}  {status}");
    }
    add(menu, MF_STRING | MF_GRAYED, 0, &status.replace('&', "&&"));
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    add(menu, MF_STRING, IDM_OPEN_GUI as usize, "Open DSX-FOSS");
    SetMenuDefaultItem(menu, IDM_OPEN_GUI as u32, 0);
    add(menu, MF_STRING | grayed(!is_bluetooth(&st)), IDM_DISCONNECT as usize, "Disconnect controller");
    add(menu, MF_STRING, IDM_RECLOAK as usize, "Hide controller again (evict Steam)");
    add(menu, check(is_remote_play(&st)), IDM_TOGGLE_REMOTE_PLAY as usize, "PS Remote Play mode");
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    let emulation = submenu(&mut EMULATION.iter().map(|(t, l)| (cfg.emulation_target == *t, *l)), IDM_MODE_BASE);
    add(menu, MF_POPUP, emulation as usize, "Emulate as");
    let triggers = submenu(&mut TRIGGERS.iter().map(|(p, l)| (cfg.trigger_preset == *p, *l)), IDM_TRIG_BASE);
    add(menu, MF_POPUP, triggers as usize, "Adaptive triggers");
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    add(menu, check(autostart) | grayed(jobs & JOB_AUTOSTART != 0), IDM_AUTOSTART as usize, "Start with Windows");
    add(menu, MF_STRING, IDM_CHECK_UPDATES as usize, "Check for updates");
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    add(menu, MF_STRING, IDM_EXIT as usize, "Quit");

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    // Required so the menu closes when the user clicks elsewhere (KB135788).
    SetForegroundWindow(hwnd);
    TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN, pt.x, pt.y, 0, hwnd, ptr::null());
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu); // also destroys the submenus
}
