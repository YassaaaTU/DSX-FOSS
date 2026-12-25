//! The control window and the notification-area (tray) icon.
//!
//! The UI thread never polls: the worker posts `WM_APP_REFRESH` when its status changes, and only
//! labels whose text changed are repainted. Slow jobs (driver install, update check, autostart) run on
//! short-lived threads and report back with `WM_APP_JOB_DONE`, so the window never freezes. What the window
//! contains comes from [`controls`], its look from [`theme`]; both follow the system's settings live.

use crate::controller_manager::{AppConfig, Notice, RuntimeStatus, SharedControllerState};
use crate::controls::*;
use crate::driver_setup::{install_missing_drivers, DriverHealth};
use crate::dualsense::{BatteryStatus, TransportType};
use crate::installer;
use crate::theme::{self, Canvas, Fonts, Palette, Style};
use crate::updater::{check_latest_release_out_of_process, open_url_in_browser, UpdateInfo, CURRENT_VERSION};
use crate::vigem::{BusState, EmulationTarget};
use crate::win::wide;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;
use std::{mem, ptr};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, RedrawWindow, HDC, PAINTSTRUCT, RDW_ALLCHILDREN, RDW_INVALIDATE,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    CDDS_PREPAINT, CDIS_FOCUS, CDIS_HOT, CDIS_SELECTED, CDRF_SKIPDEFAULT, NMCUSTOMDRAW, NM_CUSTOMDRAW,
};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, IsWindowEnabled, SetFocus};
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
const TIMER_MOTION: usize = 4;

const WINDOW_STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const WINDOW_EX_STYLE: u32 = WS_EX_CONTROLPARENT;

/// How long a control takes to change its look, in seconds.
const MOTION: f32 = 0.15;

// Tray menu commands
const IDM_OPEN_GUI: i32 = 1000;
const IDM_RECLOAK: i32 = 1001;
const IDM_DISCONNECT: i32 = 1002;
const IDM_TOGGLE_REMOTE_PLAY: i32 = 1004;
const IDM_AUTOSTART: i32 = 1021;
const IDM_CHECK_UPDATES: i32 = 1030;
const IDM_EXIT: i32 = 1099;
const IDM_EMULATION: i32 = 1100; // + index into EMULATION
const IDM_TRIGGERS: i32 = 1200; // + index into TRIGGERS

// ---------------------------------------------------------------------------------------------
// UI-thread state
// ---------------------------------------------------------------------------------------------

const JOB_DRIVERS: u8 = 1;
const JOB_UPDATE: u8 = 2;
const JOB_AUTOSTART: u8 = 4;

enum Job {
    /// Whether Windows has to restart to finish the installation.
    Drivers(Result<bool, String>),
    Update(Option<UpdateInfo>),
    Autostart(Result<(), String>),
}

/// A control's look, which follows its state over a few frames instead of jumping.
#[derive(Clone, Copy)]
struct Motion {
    /// How far it's switched on, under the mouse and pressed, from 0 to 1.
    look: [f32; 3],
    /// When it was last drawn, as long as it's still changing.
    frame: Option<Instant>,
}

/// UI-thread state. Cells only, borrowed for an instant, so message re-entrancy (MessageBox,
/// TrackPopupMenu pump messages) can never trip a borrow.
struct Ui {
    style: Cell<Style>,
    motion: [Cell<Option<Motion>>; CONTROLS.len()],
    connected: Cell<bool>,
    /// The control that had the keyboard focus when the window was last active.
    focus: Cell<HWND>,
    /// The window procedure of standard labels.
    static_proc: Cell<isize>,
    icon_small: Cell<HICON>,
    icon_big: Cell<HICON>,
    drivers: Cell<DriverHealth>,
    drivers_checked: Cell<bool>,
    restart_needed: Cell<bool>,
    update_failed: Cell<bool>,
    autostart: Cell<bool>,
    jobs: Cell<u8>,
    msg_taskbar_created: Cell<u32>,
    msg_command: Cell<u32>,
    last_tip: RefCell<String>,
}

thread_local! {
    static UI: Ui = const {
        Ui {
            style: Cell::new(Style { pal: Palette::LIGHT, fonts: Fonts::NONE, dpi: 96 }),
            motion: [const { Cell::new(None) }; CONTROLS.len()],
            connected: Cell::new(false),
            focus: Cell::new(ptr::null_mut()),
            static_proc: Cell::new(0),
            icon_small: Cell::new(ptr::null_mut()),
            icon_big: Cell::new(ptr::null_mut()),
            drivers: Cell::new(DriverHealth { vigem: BusState::Missing, hidhide_installed: false }),
            drivers_checked: Cell::new(false),
            restart_needed: Cell::new(false),
            update_failed: Cell::new(false),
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
            let style = UI.with(|ui| ui.style.get());
            if let Some(mut canvas) = Canvas::new(hdc, ps.rcPaint, style.pal.behind(false)) {
                draw_cards(&mut canvas, &style);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_NOTIFY => {
            let cd = &*(lparam as *const NMCUSTOMDRAW);
            if cd.hdr.code != NM_CUSTOMDRAW || cd.dwDrawStage != CDDS_PREPAINT {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            draw_control(cd.hdr.hwndFrom, cd.hdc, &cd.rc, cd.uItemState);
            CDRF_SKIPDEFAULT as LRESULT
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
            on_command(hwnd, (wparam & 0xFFFF) as i32);
            0
        }
        WM_APP_JOB_DONE => {
            on_job_done(hwnd, wparam as u8, *Box::from_raw(lparam as *mut Job));
            0
        }
        // Like in a dialog, the control that had the keyboard focus gets it back together with the window.
        WM_ACTIVATE if wparam & 0xFFFF == WA_INACTIVE as usize => {
            UI.with(|ui| ui.focus.set(GetFocus()));
            0
        }
        WM_SETFOCUS => {
            let last = UI.with(|ui| ui.focus.get());
            if !last.is_null() {
                SetFocus(last);
            }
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
                    apply_theme(hwnd);
                }
                TIMER_MOTION => {
                    KillTimer(hwnd, TIMER_MOTION);
                    UI.with(|ui| {
                        for (c, motion) in CONTROLS.iter().zip(&ui.motion) {
                            if motion.get().is_some_and(|m| m.frame.is_some()) {
                                InvalidateRect(GetDlgItem(hwnd, c.id), ptr::null(), 0);
                            }
                        }
                    });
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
            apply_dpi(hwnd, (wparam & 0xFFFF) as u32);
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

/// Labels are standard text controls, as screen readers expect, except that they draw like the rest.
unsafe extern "system" fn label_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let (mut ps, mut rc): (PAINTSTRUCT, RECT) = mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            GetClientRect(hwnd, &mut rc);
            draw_control(hwnd, hdc, &rc, 0);
            EndPaint(hwnd, &ps);
            0
        }
        // A text control would draw its new text right away, in its own way.
        WM_SETTEXT => {
            InvalidateRect(hwnd, ptr::null(), 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => {
            let class_proc: WNDPROC = mem::transmute(UI.with(|ui| ui.static_proc.get()));
            CallWindowProcW(class_proc, hwnd, msg, wparam, lparam)
        }
    }
}

unsafe fn on_create(hwnd: HWND) {
    let hinst = GetModuleHandleW(ptr::null());
    for c in &CONTROLS {
        let (class, style) = match c.kind {
            Kind::Toggle(_) => ("BUTTON", BS_AUTOCHECKBOX as u32 | WS_TABSTOP),
            Kind::Button | Kind::Choice(_) => ("BUTTON", BS_PUSHBUTTON as u32 | WS_TABSTOP),
            _ => ("STATIC", 0),
        };
        let ctrl = CreateWindowExW(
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
        if class == "STATIC" {
            let class_proc = SetWindowLongPtrW(ctrl, GWLP_WNDPROC, label_proc as *const () as isize);
            UI.with(|ui| ui.static_proc.set(class_proc));
        }
    }

    apply_theme(hwnd);
    let dpi = apply_dpi(hwnd, GetDpiForWindow(hwnd));
    let mut rc = RECT { left: 0, top: 0, right: CLIENT_SIZE.0 * dpi / 96, bottom: CLIENT_SIZE.1 * dpi / 96 };
    AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE, 0, WINDOW_EX_STYLE, dpi as u32);
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    SetWindowPos(hwnd, ptr::null_mut(), 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);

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

/// Follows the system's theme, and repaints the window if that changed.
unsafe fn apply_theme(hwnd: HWND) {
    let pal = theme::apply(hwnd);
    let mut style = UI.with(|ui| ui.style.get());
    if style.pal != pal {
        style.pal = pal;
        UI.with(|ui| ui.style.set(style));
        repaint(hwnd);
    }
}

/// Creates fonts for `dpi`, lays the controls out, and returns the DPI in use.
unsafe fn apply_dpi(hwnd: HWND, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    let mut style = UI.with(|ui| ui.style.get());
    style.fonts.delete();
    (style.fonts, style.dpi) = (Fonts::new(dpi), dpi as i32);
    UI.with(|ui| ui.style.set(style));
    for c in &CONTROLS {
        let [l, t, r, b] = c.rect.map(|v| style.px(v));
        MoveWindow(GetDlgItem(hwnd, c.id), l, t, r - l, b - t, 0);
    }
    repaint(hwnd);
    style.dpi
}

unsafe fn repaint(hwnd: HWND) {
    RedrawWindow(hwnd, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN);
}

/// Draws a control. `item_state` has the `CDIS_*` flags of a button.
unsafe fn draw_control(ctrl: HWND, hdc: HDC, rc: &RECT, item_state: u32) {
    let id = GetDlgCtrlID(ctrl);
    let Some(i) = CONTROLS.iter().position(|c| c.id == id) else { return };
    let style = UI.with(|ui| ui.style.get());
    let Some(mut canvas) = Canvas::new(hdc, *rc, style.pal.behind(CONTROLS[i].on_card())) else { return };

    let on = match CONTROLS[i].kind {
        Kind::Icon => UI.with(|ui| ui.connected.get()),
        Kind::Toggle(_) => SendMessageW(ctrl, BM_GETCHECK, 0, 0) != 0,
        _ => false,
    };
    // While its job runs, a button only looks disabled, so that it keeps the keyboard focus.
    let (busy, suggested) = UI.with(|ui| match id {
        IDC_BTN_DRIVERS => {
            let done = ui.drivers.get().all_ready() || ui.restart_needed.get();
            (JOB_DRIVERS, !done && !is_remote_play(&shared().status()))
        }
        IDC_BTN_UPDATE => (JOB_UPDATE, shared().update_info().update_available),
        _ => (0, false),
    });
    let is = |flag: u32| item_state & flag != 0;
    let mut text = [0u16; 512];
    let len = GetWindowTextW(ctrl, text.as_mut_ptr(), text.len() as i32).max(0) as usize;
    let state = State {
        text: &text[..len],
        enabled: IsWindowEnabled(ctrl) != 0 && UI.with(|ui| ui.jobs.get()) & busy == 0,
        // Only after keyboard use, like every native control (UISF_HIDEFOCUS = 1).
        focus: is(CDIS_FOCUS) && SendMessageW(ctrl, WM_QUERYUISTATE, 0, 0) & 1 == 0,
        suggested,
        look: move_look(GetParent(ctrl), i, [on, is(CDIS_HOT), is(CDIS_SELECTED)]),
    };
    CONTROLS[i].draw(&mut canvas, rc, &state, &style);
}

/// Moves control `i` a bit closer to the look it should have, and returns how it looks now. Until it's there,
/// a timer asks for the next frame; an idle window has no timer.
unsafe fn move_look(hwnd: HWND, i: usize, target: [bool; 3]) -> [f32; 3] {
    let target = target.map(|on| on as u8 as f32);
    let Motion { mut look, frame } = UI.with(|ui| ui.motion[i].get()).unwrap_or(Motion { look: target, frame: None });
    if look != target && !theme::motion_enabled() {
        look = target;
    }
    let step = frame.map_or(0.0, |t| t.elapsed().as_secs_f32() / MOTION);
    for (now, target) in look.iter_mut().zip(target) {
        *now += (target - *now).clamp(-step, step);
    }
    let frame = (look != target).then(Instant::now);
    if frame.is_some() {
        SetTimer(hwnd, TIMER_MOTION, USER_TIMER_MINIMUM, None);
    }
    UI.with(|ui| ui.motion[i].set(Some(Motion { look, frame })));
    look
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

/// Enables or disables a control. If it has the keyboard focus, that moves on: Tab wouldn't work from there.
unsafe fn enable(hwnd: HWND, id: i32, on: bool) {
    let h = GetDlgItem(hwnd, id);
    if (IsWindowEnabled(h) != 0) != on {
        if !on && GetFocus() == h {
            SetFocus(GetNextDlgTabItem(hwnd, h, 0));
        }
        EnableWindow(h, on as i32);
    }
}

/// Copies the settings into the controls.
unsafe fn sync_controls(hwnd: HWND) {
    let mut cfg = shared().config();
    for c in &CONTROLS {
        match c.kind {
            Kind::Choice(presets) => {
                let preset = selected(presets, &cfg).map_or("Custom", |i| presets[i].0);
                set_text(hwnd, c.id, &format!("{}\t{preset}", c.text));
            }
            Kind::Toggle(field) => {
                let on = field.map_or_else(|| UI.with(|ui| ui.autostart.get()), |field| *field(&mut cfg));
                SendMessageW(GetDlgItem(hwnd, c.id), BM_SETCHECK, on as usize, 0);
            }
            _ => {}
        }
    }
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
        InvalidateRect(GetDlgItem(hwnd, IDC_STATUS_ICON), ptr::null(), 0);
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
        ("Paused for Remote Play", "Check")
    } else if UI.with(|ui| ui.restart_needed.get()) {
        ("Restart Windows to finish", "Check")
    } else {
        match (drv.vigem, drv.hidhide_installed) {
            (BusState::Ready, true) if UI.with(|ui| ui.drivers_checked.get()) => ("Drivers are working", "Check"),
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
        _ if UI.with(|ui| ui.update_failed.get()) => ("Couldn't reach GitHub".into(), "Try again"),
        (Some(_), false) => (format!("Version {CURRENT_VERSION} is up to date"), "Check for updates"),
        (None, _) => (format!("Version {CURRENT_VERSION}"), "Check for updates"),
    };
    set_text(hwnd, IDC_LBL_VERSION, &version);
    set_text(hwnd, IDC_BTN_UPDATE, button);
}

unsafe fn on_command(hwnd: HWND, id: i32) {
    let shared = shared();
    match id {
        IDM_OPEN_GUI => show_window(hwnd),
        IDM_RECLOAK | IDC_BTN_EVICT => shared.request_reconnect(true),
        IDM_DISCONNECT | IDC_BTN_DISCONNECT => shared.request_disconnect(),
        IDC_BTN_DRIVERS => {
            let health = DriverHealth::check();
            UI.with(|ui| {
                ui.drivers.set(health);
                ui.drivers_checked.set(true);
            });
            if !health.all_ready() {
                start_job(hwnd, JOB_DRIVERS, || Job::Drivers(install_missing_drivers()));
            }
            refresh(hwnd);
        }
        IDC_BTN_UPDATE | IDM_CHECK_UPDATES => {
            let info = shared.update_info();
            if let Some(url) = info.release_url.filter(|_| info.update_available) {
                return open_url_in_browser(&url);
            }
            let repo = shared.config().github_repo;
            start_job(hwnd, JOB_UPDATE, move || Job::Update(check_latest_release_out_of_process(&repo)));
            show_window(hwnd); // The result appears there, also when asked for in the tray menu.
        }
        IDCANCEL => {
            ShowWindow(hwnd, SW_HIDE);
        }
        IDM_EXIT => {
            DestroyWindow(hwnd);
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
        IDM_EMULATION..IDM_TRIGGERS => choose(hwnd, EMULATION, id - IDM_EMULATION),
        IDM_TRIGGERS..1300 => choose(hwnd, TRIGGERS, id - IDM_TRIGGERS),
        _ => match CONTROLS.iter().find(|c| c.id == id).map(|c| &c.kind) {
            Some(Kind::Toggle(Some(field))) => {
                let on = is_checked(hwnd, id);
                shared.update_config(|c| *field(c) = on);
            }
            Some(Kind::Choice(presets)) => open_choices(hwnd, id, presets),
            _ => {}
        },
    }
}

unsafe fn choose(hwnd: HWND, presets: &[Preset], index: i32) {
    if let Some((_, apply)) = usize::try_from(index).ok().and_then(|i| presets.get(i)) {
        shared().update_config(apply);
        sync_controls(hwnd);
    }
}

/// Opens a setting's list of presets below its button.
unsafe fn open_choices(hwnd: HWND, id: i32, presets: &[Preset]) {
    let menu = preset_menu(presets, &shared().config(), 1);
    let mut rc: RECT = mem::zeroed();
    GetWindowRect(GetDlgItem(hwnd, id), &mut rc);
    let style = UI.with(|ui| ui.style.get());
    let [left, top, right, bottom] = choice_button([rc.left, rc.top, rc.right, rc.bottom], &style);
    let keep_free = TPMPARAMS {
        cbSize: mem::size_of::<TPMPARAMS>() as u32,
        rcExclude: RECT { left, top, right, bottom },
    };
    let picked = TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_VERTICAL, left, bottom, hwnd, &keep_free);
    DestroyMenu(menu);
    choose(hwnd, presets, picked - 1);
}

/// A menu of presets with IDs from `first_id` up, the one in use marked.
unsafe fn preset_menu(presets: &[Preset], cfg: &AppConfig, first_id: i32) -> HMENU {
    let (menu, current) = (CreatePopupMenu(), selected(presets, cfg));
    for (i, (name, _)) in presets.iter().enumerate() {
        let mark = if current == Some(i) { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(menu, MF_STRING | mark, first_id as usize + i, wide(name).as_ptr());
    }
    menu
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
            UI.with(|ui| {
                ui.drivers.set(DriverHealth::check());
                ui.restart_needed.set(result == Ok(true));
            });
            shared.notify_devices_changed();
            refresh(hwnd);
            if let Err(text) = result {
                show_error(hwnd, &text);
            }
        }
        Job::Update(info) => {
            UI.with(|ui| ui.update_failed.set(info.is_none()));
            if let Some(info) = info {
                shared.set_update_info(info);
            }
            refresh(hwnd);
        }
        Job::Autostart(result) => {
            UI.with(|ui| ui.autostart.set(installer::autostart_enabled()));
            sync_controls(hwnd);
            if let Err(text) = result {
                show_error(hwnd, &text);
            }
        }
    }
}

unsafe fn show_error(hwnd: HWND, text: &str) {
    MessageBoxW(hwnd, wide(text).as_ptr(), wide("DSX-FOSS").as_ptr(), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND);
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

    let (title, mut status) = status_text(&st);
    if matches!(st, RuntimeStatus::Connected(_)) {
        status = format!("{title}  \u{00B7}  {status}");
    }
    add(menu, MF_STRING | MF_GRAYED, 0, &status.replace('&', "&&"));
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    add(menu, MF_STRING, IDM_OPEN_GUI as usize, "Open DSX-FOSS");
    SetMenuDefaultItem(menu, IDM_OPEN_GUI as u32, 0);
    add(menu, MF_STRING | grayed(!is_bluetooth(&st)), IDM_DISCONNECT as usize, "Disconnect controller");
    add(menu, MF_STRING, IDM_RECLOAK as usize, "Fix: games see two controllers");
    add(menu, check(is_remote_play(&st)), IDM_TOGGLE_REMOTE_PLAY as usize, "PS Remote Play mode");
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    add(menu, MF_POPUP, preset_menu(EMULATION, &cfg, IDM_EMULATION) as usize, "Emulate as");
    add(menu, MF_POPUP, preset_menu(TRIGGERS, &cfg, IDM_TRIGGERS) as usize, "Adaptive triggers");
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    add(menu, check(autostart) | grayed(jobs & JOB_AUTOSTART != 0), IDM_AUTOSTART as usize, "Start with Windows");
    let update = if shared.update_info().update_available { "Download update" } else { "Check for updates" };
    add(menu, MF_STRING, IDM_CHECK_UPDATES as usize, update);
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
