//! Native Win32 control window and notification-area (tray) icon.
//!
//! The UI thread never polls: the worker posts `WM_APP_REFRESH` when its status changes, and only
//! labels whose text changed are repainted. Slow jobs (driver install, update check, autostart) run on
//! short-lived threads and report back with `WM_APP_JOB_DONE`, so the window never freezes.

use crate::controller_manager::SharedControllerState;
use crate::driver_setup::{install_missing_drivers, DriverHealth};
use crate::dualsense::TriggerPreset;
use crate::installer;
use crate::updater::{check_latest_release_out_of_process, open_url_in_browser, UpdateInfo, CURRENT_VERSION};
use crate::vigem::EmulationTarget;
use crate::win::wide;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, OnceLock};
use std::{mem, ptr};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{CreateFontIndirectW, DeleteObject, COLOR_BTNFACE, FW_SEMIBOLD, HBRUSH, HFONT, LOGFONTW};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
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

const WINDOW_STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
const WINDOW_EX_STYLE: u32 = WS_EX_CONTROLPARENT;
const SS_NOPREFIX: u32 = 0x0080;
const SS_ENDELLIPSIS: u32 = 0x4000;

// Tray menu commands
const IDM_OPEN_GUI: i32 = 1000;
const IDM_RECLOAK: i32 = 1001;
const IDM_TOGGLE_REMOTE_PLAY: i32 = 1004;
const IDM_MODE_BASE: i32 = 1005; // + index into EMULATION_OPTIONS
const IDM_TRIG_BASE: i32 = 1010; // + index into TRIGGER_OPTIONS
const IDM_PIN_PARSEC: i32 = 1020;
const IDM_AUTOSTART: i32 = 1021;
const IDM_CHECK_UPDATES: i32 = 1030;
const IDM_EXIT: i32 = 1099;

// Window controls
const IDC_COMBO_EMULATION: i32 = 2001;
const IDC_COMBO_TRIGGERS: i32 = 2002;
const IDC_COMBO_DEADZONE: i32 = 2003;
const IDC_CHK_HIDHIDE: i32 = 2004;
const IDC_CHK_PARSEC: i32 = 2005;
const IDC_CHK_AUTOSTART: i32 = 2006;
const IDC_BTN_EVICT: i32 = 2007;
const IDC_BTN_DRIVERS: i32 = 2008;
const IDC_BTN_HIDE: i32 = 2009;
const IDC_BTN_QUIT: i32 = 2010;
const IDC_BTN_UPDATE: i32 = 2011;
const IDC_CHK_REMOTE_PLAY: i32 = 2012;
const IDC_BTN_REMOTE_PLAY: i32 = 2013;
const IDC_LBL_CONTROLLER: i32 = 2020;
const IDC_LBL_SHIELD: i32 = 2021;
const IDC_LBL_DRIVERS: i32 = 2022;

const EMULATION_OPTIONS: [(EmulationTarget, &str); 2] = [
    (EmulationTarget::Xbox360, "Xbox 360 (universal, Steam-safe)"),
    (EmulationTarget::DualShock4, "DualShock 4 (native gyro + touchpad)"),
];
const TRIGGER_OPTIONS: [(TriggerPreset, &str); 4] = [
    (TriggerPreset::Off, "Off (standard linear travel)"),
    (TriggerPreset::Rigid, "Rigid resistance (heavy pedal)"),
    (TriggerPreset::WeaponClick, "Weapon click (tactile hair-trigger)"),
    (TriggerPreset::GameCubeClick, "GameCube click (soft + bottom click)"),
];
const DEADZONE_OPTIONS: [(f32, &str); 6] = [
    (0.00, "0% - Raw (no deadzone)"),
    (0.03, "3% - Ultra-low"),
    (0.05, "5% - Default (recommended anti-drift)"),
    (0.08, "8% - Medium anti-drift"),
    (0.12, "12% - High anti-drift"),
    (0.15, "15% - Maximum anti-drift"),
];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Group,
    Label,
    Status,
    StatusBold,
    Combo,
    Check,
    Button,
    ButtonBold,
}

/// One child control, laid out in 96-DPI client coordinates and scaled to the window's DPI.
struct Ctl {
    id: i32,
    kind: Kind,
    text: &'static str,
    rect: (i32, i32, i32, i32),
}

const fn ctl(id: i32, kind: Kind, text: &'static str, x: i32, y: i32, w: i32, h: i32) -> Ctl {
    Ctl { id, kind, text, rect: (x, y, w, h) }
}

const CLIENT_SIZE: (i32, i32) = (540, 516);

// Creation order is the Tab order. `&&` shows a literal `&` on buttons; labels use SS_NOPREFIX.
const CONTROLS: [Ctl; 21] = [
    ctl(2030, Kind::Group, "Live Controller && Driver Status", 12, 8, 516, 98),
    ctl(IDC_LBL_CONTROLLER, Kind::StatusBold, "Controller: scanning for DualSense...", 26, 30, 488, 20),
    ctl(IDC_LBL_SHIELD, Kind::Status, "HidHide: -", 26, 54, 488, 20),
    ctl(IDC_LBL_DRIVERS, Kind::Status, "Drivers: checking ViGEmBus & HidHide...", 26, 78, 488, 20),
    ctl(2031, Kind::Group, "Controller Mapping && Co-Op Settings", 12, 114, 516, 240),
    ctl(2032, Kind::Label, "Emulated controller:", 26, 142, 160, 20),
    ctl(IDC_COMBO_EMULATION, Kind::Combo, "", 192, 138, 322, 200),
    ctl(2033, Kind::Label, "Adaptive triggers:", 26, 176, 160, 20),
    ctl(IDC_COMBO_TRIGGERS, Kind::Combo, "", 192, 172, 322, 200),
    ctl(2034, Kind::Label, "Stick deadzone:", 26, 210, 160, 20),
    ctl(IDC_COMBO_DEADZONE, Kind::Combo, "", 192, 206, 322, 220),
    ctl(IDC_CHK_HIDHIDE, Kind::Check, "Auto-cloak the physical DualSense in HidHide (no double input)", 26, 242, 488, 22),
    ctl(IDC_CHK_PARSEC, Kind::Check, "Parsec couch co-op: pin the Player 1 slot (prevent slot stealing)", 26, 268, 488, 22),
    ctl(IDC_CHK_AUTOSTART, Kind::Check, "Start DSX-FOSS minimized to the tray when I sign in", 26, 294, 488, 22),
    ctl(IDC_CHK_REMOTE_PLAY, Kind::Check, "Auto-pause ViGEmBus for PS Remote Play (prevents its crash)", 26, 320, 488, 22),
    ctl(IDC_BTN_REMOTE_PLAY, Kind::ButtonBold, "PS Remote Play Mode", 12, 364, 516, 32),
    ctl(IDC_BTN_EVICT, Kind::ButtonBold, "Re-Cloak && Evict Steam Now", 12, 402, 254, 30),
    ctl(IDC_BTN_DRIVERS, Kind::Button, "Verify / Install Drivers", 274, 402, 254, 30),
    ctl(IDC_BTN_HIDE, Kind::Button, "Minimize to Tray", 12, 438, 254, 30),
    ctl(IDC_BTN_QUIT, Kind::Button, "Quit && Uncloak Controller", 274, 438, 254, 30),
    ctl(IDC_BTN_UPDATE, Kind::Button, "Check for GitHub Updates", 12, 474, 516, 30),
];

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
    font: Cell<HFONT>,
    bold: Cell<HFONT>,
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
            font: Cell::new(ptr::null_mut()),
            bold: Cell::new(ptr::null_mut()),
            icon_small: Cell::new(ptr::null_mut()),
            icon_big: Cell::new(ptr::null_mut()),
            drivers: Cell::new(DriverHealth { vigem_installed: false, hidhide_installed: false }),
            autostart: Cell::new(false),
            jobs: Cell::new(0),
            msg_taskbar_created: Cell::new(0),
            msg_command: Cell::new(0),
            last_tip: RefCell::new(String::new()),
        }
    };
}

static SHARED: OnceLock<Arc<SharedControllerState>> = OnceLock::new();
static MAIN_HWND: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static REFRESH_PENDING: AtomicBool = AtomicBool::new(false);

fn shared() -> &'static SharedControllerState {
    SHARED.get().expect("UI used before run_gui_and_tray_loop")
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

pub fn run_gui_and_tray_loop(shared_state: Arc<SharedControllerState>, start_minimized: bool) {
    let _ = SHARED.set(shared_state);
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
            hbrBackground: (COLOR_BTNFACE + 1) as usize as HBRUSH,
            lpszMenuName: ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: UI.with(|ui| ui.icon_small.get()),
        };
        RegisterClassExW(&wc);

        let title = wide(&format!("DSX-FOSS v{CURRENT_VERSION} - DualSense Controller Manager"));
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
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let (taskbar_created, command) = UI.with(|ui| (ui.msg_taskbar_created.get(), ui.msg_command.get()));
    match msg {
        WM_CREATE => {
            on_create(hwnd);
            0
        }
        WM_APP_REFRESH => {
            REFRESH_PENDING.store(false, Ordering::Release);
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
        WM_DEVICECHANGE => {
            // Debounce: plugging one device fires a burst of these.
            if wparam == DBT_DEVNODES_CHANGED as usize {
                SetTimer(hwnd, TIMER_DEVICES, 400, None);
            }
            1
        }
        WM_TIMER => {
            match wparam {
                TIMER_DEVICES => {
                    KillTimer(hwnd, TIMER_DEVICES);
                    shared().notify_devices_changed();
                    UI.with(|ui| ui.drivers.set(DriverHealth::check()));
                    refresh(hwnd);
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
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            shared().shutdown();
            MAIN_HWND.store(ptr::null_mut(), Ordering::Release);
            tray_icon(hwnd, NIM_DELETE);
            UI.with(|ui| {
                DeleteObject(ui.font.replace(ptr::null_mut()));
                DeleteObject(ui.bold.replace(ptr::null_mut()));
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
            Kind::Group => ("BUTTON", BS_GROUPBOX as u32),
            Kind::Label | Kind::Status | Kind::StatusBold => ("STATIC", SS_NOPREFIX | SS_ENDELLIPSIS),
            Kind::Combo => ("COMBOBOX", CBS_DROPDOWNLIST as u32 | WS_VSCROLL | WS_TABSTOP),
            Kind::Check => ("BUTTON", BS_AUTOCHECKBOX as u32 | WS_TABSTOP),
            Kind::Button | Kind::ButtonBold => ("BUTTON", BS_PUSHBUTTON as u32 | WS_TABSTOP),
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
    fill(IDC_COMBO_EMULATION, &mut EMULATION_OPTIONS.iter().map(|o| o.1));
    fill(IDC_COMBO_TRIGGERS, &mut TRIGGER_OPTIONS.iter().map(|o| o.1));
    fill(IDC_COMBO_DEADZONE, &mut DEADZONE_OPTIONS.iter().map(|o| o.1));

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

/// Creates DPI-scaled fonts from the system message font and lays the controls out for `dpi`.
unsafe fn apply_dpi(hwnd: HWND, dpi: u32, resize_window: bool) {
    let dpi = if dpi == 0 { 96 } else { dpi };
    let scale = |v: i32| v * dpi as i32 / 96;

    let mut ncm: NONCLIENTMETRICSW = mem::zeroed();
    ncm.cbSize = mem::size_of::<NONCLIENTMETRICSW>() as u32;
    let mut lf: LOGFONTW =
        if SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, ncm.cbSize, &mut ncm as *mut _ as *mut c_void, 0, dpi) != 0 {
            ncm.lfMessageFont
        } else {
            let mut lf: LOGFONTW = mem::zeroed();
            lf.lfHeight = -scale(12);
            for (dst, src) in lf.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
                *dst = src;
            }
            lf
        };
    let font = CreateFontIndirectW(&lf);
    lf.lfWeight = FW_SEMIBOLD as i32;
    let bold = CreateFontIndirectW(&lf);

    for c in &CONTROLS {
        let h = GetDlgItem(hwnd, c.id);
        let (x, y, w, ht) = c.rect;
        MoveWindow(h, scale(x), scale(y), scale(w), scale(ht), 1);
        let f = if matches!(c.kind, Kind::Group | Kind::StatusBold | Kind::ButtonBold) { bold } else { font };
        SendMessageW(h, WM_SETFONT, f as WPARAM, 1);
    }
    UI.with(|ui| {
        DeleteObject(ui.font.replace(font));
        DeleteObject(ui.bold.replace(bold));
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
}

/// Adds, updates or removes the notification-area icon. Returns `false` if Explorer refused.
unsafe fn tray_icon(hwnd: HWND, action: u32) -> bool {
    let mut nid: NOTIFYICONDATAW = mem::zeroed();
    nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    if action != NIM_DELETE {
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = UI.with(|ui| ui.icon_small.get());
        let tip = UI.with(|ui| ui.last_tip.borrow().clone());
        let tip = if tip.is_empty() { "DSX-FOSS".to_string() } else { tip };
        for (dst, src) in nid.szTip.iter_mut().take(127).zip(tip.encode_utf16()) {
            *dst = src;
        }
    }
    Shell_NotifyIconW(action, &nid) != 0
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

/// Copies the settings into the controls.
unsafe fn sync_controls(hwnd: HWND) {
    let cfg = shared().config();
    let select = |id: i32, index: usize| {
        SendMessageW(GetDlgItem(hwnd, id), CB_SETCURSEL, index, 0);
    };
    select(IDC_COMBO_EMULATION, EMULATION_OPTIONS.iter().position(|o| o.0 == cfg.emulation_target).unwrap_or(0));
    select(IDC_COMBO_TRIGGERS, TRIGGER_OPTIONS.iter().position(|o| o.0 == cfg.trigger_preset).unwrap_or(0));
    let nearest = DEADZONE_OPTIONS
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 .0 - cfg.deadzone).abs().total_cmp(&(b.1 .0 - cfg.deadzone).abs()))
        .map_or(2, |(i, _)| i);
    select(IDC_COMBO_DEADZONE, nearest);
    set_checked(hwnd, IDC_CHK_HIDHIDE, cfg.auto_cloak_hidhide);
    set_checked(hwnd, IDC_CHK_PARSEC, cfg.pin_host_slot_for_parsec);
    set_checked(hwnd, IDC_CHK_REMOTE_PLAY, cfg.auto_pause_for_remote_play);
    set_checked(hwnd, IDC_CHK_AUTOSTART, UI.with(|ui| ui.autostart.get()));
}

/// Repaints the status labels and the tray tooltip from the worker's latest status.
unsafe fn refresh(hwnd: HWND) {
    let shared = shared();
    let st = shared.status();

    let tip = format!("DSX-FOSS: {}", st.status_text);
    let tip_changed = UI.with(|ui| {
        let mut last = ui.last_tip.borrow_mut();
        (*last != tip).then(|| *last = tip).is_some()
    });
    if tip_changed {
        tray_icon(hwnd, NIM_MODIFY);
    }
    if IsWindowVisible(hwnd) == 0 {
        return;
    }

    let (drv, jobs) = UI.with(|ui| (ui.drivers.get(), ui.jobs.get()));
    let rp = st.remote_play_mode_active || shared.remote_play_manual();

    set_text(hwnd, IDC_LBL_CONTROLLER, &format!("Controller: {}", st.status_text));
    let cloak = if st.hidhide_active { "ACTIVE (physical pad hidden)" } else { "Standby (not cloaking)" };
    let output = match st.vigem_slot {
        Some(i) => format!("XInput slot {i} (Player {})", i + 1),
        None if st.connected => "DualShock 4 virtual pad".into(),
        None => "Idle".into(),
    };
    set_text(hwnd, IDC_LBL_SHIELD, &format!("HidHide: {cloak}   |   Output: {output}"));
    let state = |ok: bool| if ok { "Installed" } else { "MISSING - install below" };
    let vigem = if st.remote_play_mode_active { "Paused for PS Remote Play" } else { state(drv.vigem_installed) };
    set_text(
        hwnd,
        IDC_LBL_DRIVERS,
        &format!("Drivers: ViGEmBus [{vigem}]   |   HidHide [{}]", state(drv.hidhide_installed)),
    );

    let drivers_label = if jobs & JOB_DRIVERS != 0 {
        "Installing drivers..."
    } else if st.remote_play_mode_active {
        "Drivers Ready (Paused)"
    } else if drv.all_ready() {
        "Drivers Ready (Verify)"
    } else {
        "Install Missing Drivers Now"
    };
    set_text(hwnd, IDC_BTN_DRIVERS, drivers_label);
    set_text(
        hwnd,
        IDC_BTN_REMOTE_PLAY,
        if rp { "Exit PS Remote Play Mode (Resume ViGEmBus)" } else { "PS Remote Play Mode (Pause ViGEmBus && Uncloak)" },
    );

    let update = shared.update_info();
    let update_label = match (&update.latest_tag, update.update_available) {
        (Some(tag), true) => format!("New release {tag} available (you have v{CURRENT_VERSION}) - click to download"),
        _ if jobs & JOB_UPDATE != 0 => "Checking GitHub for updates...".into(),
        _ => format!("DSX-FOSS v{CURRENT_VERSION} - Check for GitHub Updates"),
    };
    set_text(hwnd, IDC_BTN_UPDATE, &update_label);
}

unsafe fn on_command(hwnd: HWND, id: i32, code: u32) {
    let shared = shared();
    match id {
        IDM_OPEN_GUI => show_window(hwnd),
        IDM_RECLOAK | IDC_BTN_EVICT => shared.request_reconnect(true),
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
        IDC_BTN_HIDE | IDCANCEL => {
            ShowWindow(hwnd, SW_HIDE);
        }
        IDM_EXIT | IDC_BTN_QUIT => {
            DestroyWindow(hwnd);
        }
        IDC_COMBO_EMULATION | IDC_COMBO_TRIGGERS | IDC_COMBO_DEADZONE if code == CBN_SELCHANGE => {
            let sel = SendMessageW(GetDlgItem(hwnd, id), CB_GETCURSEL, 0, 0);
            let Ok(sel) = usize::try_from(sel) else { return };
            shared.update_config(|c| match id {
                IDC_COMBO_EMULATION => c.emulation_target = EMULATION_OPTIONS.get(sel).map_or(c.emulation_target, |o| o.0),
                IDC_COMBO_TRIGGERS => c.trigger_preset = TRIGGER_OPTIONS.get(sel).map_or(c.trigger_preset, |o| o.0),
                _ => c.deadzone = DEADZONE_OPTIONS.get(sel).map_or(c.deadzone, |o| o.0),
            });
        }
        IDC_CHK_HIDHIDE => {
            let on = is_checked(hwnd, id);
            shared.update_config(|c| c.auto_cloak_hidhide = on);
        }
        IDC_CHK_PARSEC => {
            let on = is_checked(hwnd, id);
            shared.update_config(|c| c.pin_host_slot_for_parsec = on);
        }
        IDC_CHK_REMOTE_PLAY => {
            let on = is_checked(hwnd, id);
            shared.update_config(|c| c.auto_pause_for_remote_play = on);
        }
        IDC_CHK_AUTOSTART | IDM_AUTOSTART => {
            let enable = if id == IDM_AUTOSTART { !UI.with(|ui| ui.autostart.get()) } else { is_checked(hwnd, id) };
            if !start_job(hwnd, JOB_AUTOSTART, move || Job::Autostart(installer::set_autostart(enable))) {
                sync_controls(hwnd);
            }
        }
        IDC_BTN_REMOTE_PLAY | IDM_TOGGLE_REMOTE_PLAY => {
            // "Exit" always clears the manual request; auto-pause keeps the mode on while Remote Play runs.
            let active = shared.status().remote_play_mode_active || shared.remote_play_manual();
            shared.set_remote_play_manual(!active);
            shared.request_reconnect(false);
            refresh(hwnd);
        }
        IDM_PIN_PARSEC => {
            shared.update_config(|c| c.pin_host_slot_for_parsec = !c.pin_host_slot_for_parsec);
            sync_controls(hwnd);
        }
        _ if (IDM_MODE_BASE..IDM_MODE_BASE + EMULATION_OPTIONS.len() as i32).contains(&id) => {
            let target = EMULATION_OPTIONS[(id - IDM_MODE_BASE) as usize].0;
            shared.update_config(|c| c.emulation_target = target);
            sync_controls(hwnd);
        }
        _ if (IDM_TRIG_BASE..IDM_TRIG_BASE + TRIGGER_OPTIONS.len() as i32).contains(&id) => {
            let preset = TRIGGER_OPTIONS[(id - IDM_TRIG_BASE) as usize].0;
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
    let add = |flags: u32, id: i32, text: &str| {
        AppendMenuW(menu, flags, id as usize, wide(text).as_ptr());
    };
    let check = |on: bool| MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED };
    let separator = || {
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    };

    add(MF_STRING | MF_GRAYED, 0, &st.status_text.replace('&', "&&"));
    separator();
    add(MF_STRING, IDM_OPEN_GUI, "Open DSX-FOSS Control Window");
    SetMenuDefaultItem(menu, IDM_OPEN_GUI as u32, 0);
    add(MF_STRING, IDM_RECLOAK, "Re-Cloak && Evict Steam Handle Now");
    add(check(st.remote_play_mode_active || shared.remote_play_manual()), IDM_TOGGLE_REMOTE_PLAY, "PS Remote Play Mode (Pause ViGEmBus)");
    separator();
    for (i, (target, label)) in EMULATION_OPTIONS.iter().enumerate() {
        add(check(cfg.emulation_target == *target), IDM_MODE_BASE + i as i32, &format!("Emulate: {label}"));
    }
    separator();
    for (i, (preset, label)) in TRIGGER_OPTIONS.iter().enumerate() {
        add(check(cfg.trigger_preset == *preset), IDM_TRIG_BASE + i as i32, &format!("Triggers: {label}"));
    }
    separator();
    add(check(cfg.pin_host_slot_for_parsec), IDM_PIN_PARSEC, "Parsec Co-Op: Pin Player 1 Slot");
    add(
        check(autostart) | if jobs & JOB_AUTOSTART != 0 { MF_GRAYED } else { 0 },
        IDM_AUTOSTART,
        "Start with Windows",
    );
    add(MF_STRING, IDM_CHECK_UPDATES, &format!("Check for Updates (v{CURRENT_VERSION})"));
    separator();
    add(MF_STRING, IDM_EXIT, "Quit && Uncloak Controller");

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    // Required so the menu closes when the user clicks elsewhere (KB135788).
    SetForegroundWindow(hwnd);
    TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN, pt.x, pt.y, 0, hwnd, ptr::null());
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
}
