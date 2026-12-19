//! Minimalist Native Win32 GUI Window + System Tray (`Shell_NotifyIconW`).
//! Features our custom embedded DualSense icon (Resource ID 1), live status cards,
//! anti-drift deadzone selector, adaptive trigger selector, Parsec slot pinning,
//! Steam handle eviction, 1-click brand-new PC driver installation, and GitHub release update check.
#![allow(static_mut_refs)]

use crate::controller_manager::SharedControllerState;
use crate::driver_setup::{install_missing_drivers, DriverHealth};
use crate::dualsense::TriggerPreset;
use crate::updater::{check_github_latest_release, open_url_in_browser, CURRENT_VERSION};
use crate::vigem::EmulationTarget;
use std::mem;
use std::ptr;
use std::sync::{atomic::Ordering, Arc};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE,
    DEFAULT_CHARSET, FF_DONTCARE, FW_BOLD, FW_NORMAL, HFONT, OUT_DEFAULT_PRECIS,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadCursorW, LoadIconW, MessageBoxW,
    PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow, SetTimer, SetWindowTextW,
    ShowWindow, TrackPopupMenu, TranslateMessage, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX,
    BS_GROUPBOX, BS_PUSHBUTTON, CBN_SELCHANGE, CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL,
    CB_SETCURSEL, CW_USEDEFAULT, HICON, HMENU, IDC_ARROW, IDI_APPLICATION, MB_ICONINFORMATION,
    MB_ICONWARNING, MB_OK, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG,
    PBT_APMRESUMEAUTOMATIC, SW_HIDE, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_CLOSE,
    WM_COMMAND, WM_CREATE, WM_DESTROY, WM_LBUTTONUP, WM_POWERBROADCAST, WM_RBUTTONUP, WM_SETFONT,
    WM_TIMER, WM_USER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const TIMER_ID_UI_REFRESH: usize = 1;

// Tray & GUI Command IDs
const IDM_OPEN_GUI: usize = 1000;
const IDM_RECLOAK_STEAM: usize = 1001;
const IDM_MODE_X360: usize = 1002;
const IDM_MODE_DS4: usize = 1003;
const IDM_TOGGLE_REMOTE_PLAY: usize = 1004;
const IDM_TRIG_OFF: usize = 1010;
const IDM_TRIG_RIGID: usize = 1011;
const IDM_TRIG_WEAPON: usize = 1012;
const IDM_TRIG_GC: usize = 1013;
const IDM_PIN_PARSEC: usize = 1020;
const IDM_AUTOSTART: usize = 1021;
const IDM_CHECK_UPDATES: usize = 1030;
const IDM_EXIT: usize = 1099;

// GUI Child Control IDs
const IDC_COMBO_EMULATION: usize = 2001;
const IDC_COMBO_TRIGGERS: usize = 2002;
const IDC_COMBO_DEADZONE: usize = 2003;
const IDC_CHK_HIDHIDE: usize = 2004;
const IDC_CHK_PARSEC: usize = 2005;
const IDC_CHK_AUTOSTART: usize = 2006;
const IDC_BTN_EVICT_STEAM: usize = 2007;
const IDC_BTN_DRIVERS: usize = 2008;
const IDC_BTN_HIDE_TRAY: usize = 2009;
const IDC_BTN_QUIT: usize = 2010;
const IDC_BTN_UPDATE: usize = 2011;
const IDC_CHK_REMOTE_PLAY: usize = 2012;
const IDC_BTN_REMOTE_PLAY: usize = 2013;

const DEADZONE_OPTIONS: [(f32, &str); 6] = [
    (0.00, "0% - Raw (No Deadzone)"),
    (0.03, "3% - Ultra-Low"),
    (0.05, "5% - Default (Recommended Anti-Drift)"),
    (0.08, "8% - Medium Anti-Drift"),
    (0.12, "12% - High Anti-Drift"),
    (0.15, "15% - Maximum Anti-Drift"),
];

struct GuiHandles {
    lbl_controller: HWND,
    lbl_shield: HWND,
    lbl_drivers: HWND,
    combo_emulation: HWND,
    combo_triggers: HWND,
    combo_deadzone: HWND,
    chk_hidhide: HWND,
    chk_parsec: HWND,
    chk_autostart: HWND,
    chk_remote_play: HWND,
    btn_remote_play: HWND,
    btn_drivers: HWND,
    btn_update: HWND,
    font_normal: HFONT,
    font_bold: HFONT,
}

static mut GLOBAL_STATE: Option<Arc<SharedControllerState>> = None;
static mut GUI_HANDLES: Option<GuiHandles> = None;
static mut APP_ICON: HICON = ptr::null_mut();

fn to_wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

unsafe fn load_embedded_or_default_icon(h_instance: *mut std::ffi::c_void) -> HICON {
    let custom = LoadIconW(h_instance, 1usize as *const u16);
    if !custom.is_null() {
        custom
    } else {
        LoadIconW(ptr::null_mut(), IDI_APPLICATION)
    }
}

pub fn run_gui_and_tray_loop(shared: Arc<SharedControllerState>, start_minimized: bool) {
    unsafe {
        GLOBAL_STATE = Some(shared.clone());

        let h_instance = GetModuleHandleW(ptr::null());
        APP_ICON = load_embedded_or_default_icon(h_instance);

        let class_name = to_wide("DSX_FOSS_MainWindowClass");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(main_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: h_instance,
            hIcon: APP_ICON,
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as isize as *mut std::ffi::c_void,
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let title = to_wide(&format!(
            "DSX-FOSS v{} — DualSense Controller Manager",
            CURRENT_VERSION
        ));
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            555,
            550,
            ptr::null_mut(),
            ptr::null_mut(),
            h_instance,
            ptr::null(),
        );

        let mut nid = build_notify_icon_data(hwnd, "DSX-FOSS: Active");
        Shell_NotifyIconW(NIM_ADD, &nid);

        SetTimer(hwnd, TIMER_ID_UI_REFRESH, 1000, None);

        let drv = DriverHealth::check();
        if !start_minimized || !drv.all_ready() {
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }

        let mut msg: MSG = mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        nid.uFlags = 0;
        Shell_NotifyIconW(NIM_DELETE, &nid);
        if let Some(gh) = GUI_HANDLES.take() {
            DeleteObject(gh.font_normal);
            DeleteObject(gh.font_bold);
        }
        DestroyWindow(hwnd);
        GLOBAL_STATE = None;
    }
}

unsafe fn build_notify_icon_data(hwnd: HWND, tooltip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = mem::zeroed();
    nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = APP_ICON;

    let tip_w = to_wide(tooltip);
    let max_len = nid.szTip.len() - 1;
    let copy_len = tip_w.len().min(max_len);
    nid.szTip[..copy_len].copy_from_slice(&tip_w[..copy_len]);
    nid.szTip[copy_len] = 0;
    nid
}

unsafe fn create_gui_controls(hwnd: HWND) {
    let h_inst = GetModuleHandleW(ptr::null());
    let font_face = to_wide("Segoe UI");

    let font_normal = CreateFontW(
        -15,
        0,
        0,
        0,
        FW_NORMAL as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        FF_DONTCARE as u32,
        font_face.as_ptr(),
    );
    let font_bold = CreateFontW(
        -15,
        0,
        0,
        0,
        FW_BOLD as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        FF_DONTCARE as u32,
        font_face.as_ptr(),
    );

    let mk_ctrl = |cls: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: usize, bold: bool| -> HWND {
        let c = CreateWindowExW(
            0,
            to_wide(cls).as_ptr(),
            to_wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            x,
            y,
            w,
            h,
            hwnd,
            id as isize as HMENU,
            h_inst,
            ptr::null(),
        );
        let f = if bold { font_bold } else { font_normal };
        SendMessageW(c, WM_SETFONT, f as WPARAM, 1);
        c
    };

    // 1. Live Status GroupBox (Note `&&` escapes `&` in Win32 BUTTON captions)
    mk_ctrl("BUTTON", "Live Controller && Driver Status", BS_GROUPBOX as u32, 16, 12, 506, 98, 0, true);
    let lbl_controller = mk_ctrl("STATIC", "Controller: Scanning for DualSense...", 0, 30, 34, 478, 20, 0, true);
    let lbl_shield = mk_ctrl("STATIC", "Cloak & Slot: Initializing HidHide & ViGEmBus...", 0, 30, 58, 478, 20, 0, false);
    let lbl_drivers = mk_ctrl("STATIC", "System Drivers: Checking ViGEmBus & HidHide...", 0, 30, 80, 478, 20, 0, false);

    // 2. Configuration GroupBox
    mk_ctrl("BUTTON", "Controller Mapping && Co-Op Settings", BS_GROUPBOX as u32, 16, 120, 506, 238, 0, true);

    mk_ctrl("STATIC", "Emulated Controller:", 0, 30, 148, 155, 22, 0, false);
    let combo_emulation = mk_ctrl(
        "COMBOBOX",
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP,
        192,
        144,
        312,
        120,
        IDC_COMBO_EMULATION,
        false,
    );
    SendMessageW(
        combo_emulation,
        CB_ADDSTRING,
        0,
        to_wide("Xbox 360 (Universal & Steam Safe)").as_ptr() as LPARAM,
    );
    SendMessageW(
        combo_emulation,
        CB_ADDSTRING,
        0,
        to_wide("DualShock 4 (Native Gyro & Touchpad)").as_ptr() as LPARAM,
    );

    mk_ctrl("STATIC", "Adaptive Triggers:", 0, 30, 182, 155, 22, 0, false);
    let combo_triggers = mk_ctrl(
        "COMBOBOX",
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP,
        192,
        178,
        312,
        140,
        IDC_COMBO_TRIGGERS,
        false,
    );
    for label in [
        "Off (Standard Linear Travel)",
        "Rigid Resistance (Heavy Pedal)",
        "Weapon Click (Tactile Hair-Trigger)",
        "GameCube Click (Soft + Bottom Click)",
    ] {
        SendMessageW(combo_triggers, CB_ADDSTRING, 0, to_wide(label).as_ptr() as LPARAM);
    }

    mk_ctrl("STATIC", "Stick Deadzone:", 0, 30, 216, 155, 22, 0, false);
    let combo_deadzone = mk_ctrl(
        "COMBOBOX",
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP,
        192,
        212,
        312,
        160,
        IDC_COMBO_DEADZONE,
        false,
    );
    for (_, label) in DEADZONE_OPTIONS {
        SendMessageW(combo_deadzone, CB_ADDSTRING, 0, to_wide(label).as_ptr() as LPARAM);
    }

    let chk_hidhide = mk_ctrl(
        "BUTTON",
        "Auto-Cloak Physical DualSense in HidHide (Zero Double-Input)",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        30,
        248,
        474,
        22,
        IDC_CHK_HIDHIDE,
        false,
    );
    let chk_parsec = mk_ctrl(
        "BUTTON",
        "Parsec Couch Co-Op: Pin Player 1 Slot (Prevent Slot Stealing)",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        30,
        274,
        474,
        22,
        IDC_CHK_PARSEC,
        false,
    );
    let chk_autostart = mk_ctrl(
        "BUTTON",
        "Start DSX-FOSS Minimized to System Tray with Windows",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        30,
        300,
        474,
        22,
        IDC_CHK_AUTOSTART,
        false,
    );
    let chk_remote_play = mk_ctrl(
        "BUTTON",
        "Auto-Pause ViGEmBus for PS Remote Play (Prevent Sony Crash)",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        30,
        326,
        474,
        22,
        IDC_CHK_REMOTE_PLAY,
        false,
    );

    // 3. Action Buttons Row 1, Row 2, Row 3
    let btn_remote_play = mk_ctrl(
        "BUTTON",
        "PS Remote Play Mode (Pause ViGEmBus && Uncloak)",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP,
        16,
        368,
        506,
        30,
        IDC_BTN_REMOTE_PLAY,
        true,
    );
    mk_ctrl(
        "BUTTON",
        "Re-Cloak && Evict Steam Now",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP,
        16,
        404,
        246,
        28,
        IDC_BTN_EVICT_STEAM,
        true,
    );
    let btn_drivers = mk_ctrl(
        "BUTTON",
        "Verify / Install Drivers",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP,
        276,
        404,
        246,
        28,
        IDC_BTN_DRIVERS,
        false,
    );
    mk_ctrl(
        "BUTTON",
        "Minimize to Tray",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP,
        16,
        438,
        246,
        28,
        IDC_BTN_HIDE_TRAY,
        false,
    );
    mk_ctrl(
        "BUTTON",
        "Quit && Uncloak Controller",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP,
        276,
        438,
        246,
        28,
        IDC_BTN_QUIT,
        false,
    );

    // 4. Version & GitHub Release Update Button
    let btn_update = mk_ctrl(
        "BUTTON",
        &format!("DSX-FOSS v{} — Check for GitHub Updates", CURRENT_VERSION),
        (BS_PUSHBUTTON as u32) | WS_TABSTOP,
        16,
        472,
        506,
        26,
        IDC_BTN_UPDATE,
        false,
    );

    GUI_HANDLES = Some(GuiHandles {
        lbl_controller,
        lbl_shield,
        lbl_drivers,
        combo_emulation,
        combo_triggers,
        combo_deadzone,
        chk_hidhide,
        chk_parsec,
        chk_autostart,
        chk_remote_play,
        btn_remote_play,
        btn_drivers,
        btn_update,
        font_normal,
        font_bold,
    });

    sync_controls_from_config();
    refresh_live_status_labels(hwnd);
}

unsafe fn sync_controls_from_config() {
    let (Some(ref st_arc), Some(ref gh)) = (&GLOBAL_STATE, &GUI_HANDLES) else {
        return;
    };
    let cfg = st_arc.config.lock().unwrap().clone();

    let emu_idx = match cfg.emulation_target {
        EmulationTarget::Xbox360 => 0usize,
        EmulationTarget::DualShock4 => 1usize,
    };
    SendMessageW(gh.combo_emulation, CB_SETCURSEL, emu_idx, 0);

    let trig_idx = match cfg.trigger_preset {
        TriggerPreset::Off => 0usize,
        TriggerPreset::Rigid => 1usize,
        TriggerPreset::WeaponClick => 2usize,
        TriggerPreset::GameCubeClick => 3usize,
    };
    SendMessageW(gh.combo_triggers, CB_SETCURSEL, trig_idx, 0);

    let dz_idx = DEADZONE_OPTIONS
        .iter()
        .position(|(val, _)| (val - cfg.deadzone).abs() < 0.01)
        .unwrap_or(2);
    SendMessageW(gh.combo_deadzone, CB_SETCURSEL, dz_idx, 0);

    SendMessageW(
        gh.chk_hidhide,
        BM_SETCHECK,
        if cfg.auto_cloak_hidhide { 1 } else { 0 },
        0,
    );
    SendMessageW(
        gh.chk_parsec,
        BM_SETCHECK,
        if cfg.pin_host_slot_for_parsec { 1 } else { 0 },
        0,
    );
    SendMessageW(
        gh.chk_autostart,
        BM_SETCHECK,
        if is_autostart_enabled() { 1 } else { 0 },
        0,
    );
    SendMessageW(
        gh.chk_remote_play,
        BM_SETCHECK,
        if cfg.auto_pause_for_remote_play { 1 } else { 0 },
        0,
    );
}

unsafe fn refresh_live_status_labels(hwnd: HWND) {
    let (Some(ref st_arc), Some(ref gh)) = (&GLOBAL_STATE, &GUI_HANDLES) else {
        return;
    };

    let st = st_arc.status.lock().unwrap().clone();
    let drv = DriverHealth::check();

    let ctrl_line = format!("Controller: {}", st.status_text);
    SetWindowTextW(gh.lbl_controller, to_wide(&ctrl_line).as_ptr());

    let cloak_state = if st.hidhide_active {
        "ACTIVE (Physical Hidden)"
    } else {
        "Standby (Uncloaked)"
    };
    let slot_state = match st.vigem_slot {
        Some(idx) => format!("XInput Slot {} (Player {})", idx, idx + 1),
        None if st.connected => "DualShock 4 Virtual Pad".to_string(),
        None => "Idle".to_string(),
    };
    let shield_line = format!("HidHide: {}  |  Output: {}", cloak_state, slot_state);
    SetWindowTextW(gh.lbl_shield, to_wide(&shield_line).as_ptr());

    let drv_line = if st.remote_play_mode_active {
        format!(
            "Drivers: ViGEmBus [Paused for PS Remote Play]  |  HidHide [{}]",
            if drv.hidhide_installed {
                "Installed"
            } else {
                "MISSING - Click Install Below!"
            }
        )
    } else {
        format!(
            "Drivers: ViGEmBus [{}]  |  HidHide [{}]",
            if drv.vigem_installed {
                "Installed"
            } else {
                "MISSING - Click Install Below!"
            },
            if drv.hidhide_installed {
                "Installed"
            } else {
                "MISSING - Click Install Below!"
            }
        )
    };
    SetWindowTextW(gh.lbl_drivers, to_wide(&drv_line).as_ptr());

    let btn_drv_label = if st.remote_play_mode_active {
        "Drivers Ready (Paused)"
    } else if drv.all_ready() {
        "Drivers Ready (Verify)"
    } else {
        "Install Missing Drivers Now"
    };
    SetWindowTextW(gh.btn_drivers, to_wide(btn_drv_label).as_ptr());

    let btn_rp_label = if st.remote_play_mode_active {
        "Exit PS Remote Play Mode (Resume ViGEmBus)"
    } else {
        "PS Remote Play Mode (Pause ViGEmBus && Uncloak)"
    };
    SetWindowTextW(gh.btn_remote_play, to_wide(btn_rp_label).as_ptr());

    if let Ok(upd) = st_arc.update_info.lock() {
        if upd.update_available {
            if let Some(ref tag) = upd.latest_tag {
                let lbl = format!(
                    "New Release Available: {} (Current: v{}) — Click to Download!",
                    tag, CURRENT_VERSION
                );
                SetWindowTextW(gh.btn_update, to_wide(&lbl).as_ptr());
            }
        }
    }

    let nid = build_notify_icon_data(hwnd, &format!("DSX-FOSS: {}", st.status_text));
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            create_gui_controls(hwnd);
            0
        }
        WM_CLOSE => {
            if let Some(ref st_arc) = GLOBAL_STATE {
                st_arc.running.store(false, Ordering::Relaxed);
            }
            PostQuitMessage(0);
            0
        }
        WM_TRAYICON => {
            let event = (lparam & 0xFFFF) as u32;
            if event == WM_LBUTTONUP {
                ShowWindow(hwnd, SW_SHOW);
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            } else if event == WM_RBUTTONUP {
                show_context_menu(hwnd);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_ID_UI_REFRESH {
                refresh_live_status_labels(hwnd);
            }
            0
        }
        WM_POWERBROADCAST => {
            if wparam as u32 == PBT_APMRESUMEAUTOMATIC {
                if let Some(ref st_arc) = GLOBAL_STATE {
                    st_arc.force_reconnect.store(true, Ordering::Relaxed);
                }
            }
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            let notify_code = (wparam >> 16) & 0xFFFF;

            if let Some(ref st_arc) = GLOBAL_STATE {
                match id {
                    IDM_OPEN_GUI => {
                        sync_controls_from_config();
                        ShowWindow(hwnd, SW_SHOW);
                        ShowWindow(hwnd, SW_RESTORE);
                        SetForegroundWindow(hwnd);
                    }
                    IDM_RECLOAK_STEAM | IDC_BTN_EVICT_STEAM => {
                        st_arc.force_evict_bounce.store(true, Ordering::Relaxed);
                        st_arc.force_reconnect.store(true, Ordering::Relaxed);
                    }
                    IDC_BTN_DRIVERS => {
                        match install_missing_drivers() {
                            Ok(info) => {
                                MessageBoxW(
                                    hwnd,
                                    to_wide(&info).as_ptr(),
                                    to_wide("DSX-FOSS Driver Manager").as_ptr(),
                                    MB_OK | MB_ICONINFORMATION,
                                );
                            }
                            Err(err) => {
                                MessageBoxW(
                                    hwnd,
                                    to_wide(&err).as_ptr(),
                                    to_wide("DSX-FOSS Driver Setup Error").as_ptr(),
                                    MB_OK | MB_ICONWARNING,
                                );
                            }
                        }
                        st_arc.force_reconnect.store(true, Ordering::Relaxed);
                        refresh_live_status_labels(hwnd);
                    }
                    IDC_BTN_UPDATE | IDM_CHECK_UPDATES => {
                        let existing_url = st_arc
                            .update_info
                            .lock()
                            .ok()
                            .and_then(|u| if u.update_available { u.release_url.clone() } else { None });

                        if let Some(url) = existing_url {
                            open_url_in_browser(&url);
                        } else {
                            let repo = st_arc.config.lock().unwrap().github_repo.clone();
                            match check_github_latest_release(&repo) {
                                Some(info) if info.update_available => {
                                    let tag = info.latest_tag.clone().unwrap_or_default();
                                    let url = info.release_url.clone().unwrap_or_default();
                                    if let Ok(mut st) = st_arc.update_info.lock() {
                                        *st = info;
                                    }
                                    refresh_live_status_labels(hwnd);
                                    open_url_in_browser(&url);
                                    MessageBoxW(
                                        hwnd,
                                        to_wide(&format!(
                                            "New version {} is available! Opening GitHub Releases page...",
                                            tag
                                        ))
                                        .as_ptr(),
                                        to_wide("DSX-FOSS Update Available").as_ptr(),
                                        MB_OK | MB_ICONINFORMATION,
                                    );
                                }
                                Some(_) => {
                                    MessageBoxW(
                                        hwnd,
                                        to_wide(&format!(
                                            "You are running the latest version (v{}).",
                                            CURRENT_VERSION
                                        ))
                                        .as_ptr(),
                                        to_wide("DSX-FOSS Update Check").as_ptr(),
                                        MB_OK | MB_ICONINFORMATION,
                                    );
                                }
                                None => {
                                    MessageBoxW(
                                        hwnd,
                                        to_wide(&format!(
                                            "Could not reach GitHub Releases for '{}' (Offline or repository not published yet).\n\nDSX-FOSS works 100% offline with zero internet required!",
                                            repo
                                        ))
                                        .as_ptr(),
                                        to_wide("DSX-FOSS Update Check").as_ptr(),
                                        MB_OK | MB_ICONINFORMATION,
                                    );
                                }
                            }
                        }
                    }
                    IDC_BTN_HIDE_TRAY => {
                        ShowWindow(hwnd, SW_HIDE);
                    }
                    IDM_EXIT | IDC_BTN_QUIT => {
                        st_arc.running.store(false, Ordering::Relaxed);
                        PostQuitMessage(0);
                    }
                    IDC_COMBO_EMULATION if notify_code == CBN_SELCHANGE as usize => {
                        if let Some(ref gh) = GUI_HANDLES {
                            let sel = SendMessageW(gh.combo_emulation, CB_GETCURSEL, 0, 0);
                            let mut cfg = st_arc.config.lock().unwrap();
                            cfg.emulation_target = if sel == 1 {
                                EmulationTarget::DualShock4
                            } else {
                                EmulationTarget::Xbox360
                            };
                            cfg.save();
                            st_arc.force_reconnect.store(true, Ordering::Relaxed);
                        }
                    }
                    IDC_COMBO_TRIGGERS if notify_code == CBN_SELCHANGE as usize => {
                        if let Some(ref gh) = GUI_HANDLES {
                            let sel = SendMessageW(gh.combo_triggers, CB_GETCURSEL, 0, 0);
                            let mut cfg = st_arc.config.lock().unwrap();
                            cfg.trigger_preset = match sel {
                                1 => TriggerPreset::Rigid,
                                2 => TriggerPreset::WeaponClick,
                                3 => TriggerPreset::GameCubeClick,
                                _ => TriggerPreset::Off,
                            };
                            cfg.save();
                        }
                    }
                    IDC_COMBO_DEADZONE if notify_code == CBN_SELCHANGE as usize => {
                        if let Some(ref gh) = GUI_HANDLES {
                            let sel = SendMessageW(gh.combo_deadzone, CB_GETCURSEL, 0, 0) as usize;
                            if let Some((dz, _)) = DEADZONE_OPTIONS.get(sel) {
                                let mut cfg = st_arc.config.lock().unwrap();
                                cfg.deadzone = *dz;
                                cfg.save();
                            }
                        }
                    }
                    IDC_CHK_HIDHIDE => {
                        if let Some(ref gh) = GUI_HANDLES {
                            let checked = SendMessageW(gh.chk_hidhide, BM_GETCHECK, 0, 0) != 0;
                            let mut cfg = st_arc.config.lock().unwrap();
                            cfg.auto_cloak_hidhide = checked;
                            cfg.save();
                            st_arc.force_reconnect.store(true, Ordering::Relaxed);
                        }
                    }
                    IDC_CHK_PARSEC => {
                        if let Some(ref gh) = GUI_HANDLES {
                            let checked = SendMessageW(gh.chk_parsec, BM_GETCHECK, 0, 0) != 0;
                            let mut cfg = st_arc.config.lock().unwrap();
                            cfg.pin_host_slot_for_parsec = checked;
                            cfg.save();
                        }
                    }
                    IDC_CHK_AUTOSTART => {
                        if let Some(ref gh) = GUI_HANDLES {
                            let checked = SendMessageW(gh.chk_autostart, BM_GETCHECK, 0, 0) != 0;
                            set_autostart_enabled(checked);
                        }
                    }
                    IDC_CHK_REMOTE_PLAY => {
                        if let Some(ref gh) = GUI_HANDLES {
                            let checked = SendMessageW(gh.chk_remote_play, BM_GETCHECK, 0, 0) != 0;
                            let mut cfg = st_arc.config.lock().unwrap();
                            cfg.auto_pause_for_remote_play = checked;
                            cfg.save();
                            st_arc.force_reconnect.store(true, Ordering::Relaxed);
                        }
                    }
                    IDC_BTN_REMOTE_PLAY | IDM_TOGGLE_REMOTE_PLAY => {
                        let prev = st_arc.remote_play_manual.load(Ordering::Relaxed);
                        st_arc.remote_play_manual.store(!prev, Ordering::Relaxed);
                        st_arc.force_reconnect.store(true, Ordering::Relaxed);
                        refresh_live_status_labels(hwnd);
                    }
                    IDM_MODE_X360 => {
                        let mut cfg = st_arc.config.lock().unwrap();
                        cfg.emulation_target = EmulationTarget::Xbox360;
                        cfg.save();
                        drop(cfg);
                        sync_controls_from_config();
                        st_arc.force_reconnect.store(true, Ordering::Relaxed);
                    }
                    IDM_MODE_DS4 => {
                        let mut cfg = st_arc.config.lock().unwrap();
                        cfg.emulation_target = EmulationTarget::DualShock4;
                        cfg.save();
                        drop(cfg);
                        sync_controls_from_config();
                        st_arc.force_reconnect.store(true, Ordering::Relaxed);
                    }
                    IDM_TRIG_OFF | IDM_TRIG_RIGID | IDM_TRIG_WEAPON | IDM_TRIG_GC => {
                        let mut cfg = st_arc.config.lock().unwrap();
                        cfg.trigger_preset = match id {
                            IDM_TRIG_RIGID => TriggerPreset::Rigid,
                            IDM_TRIG_WEAPON => TriggerPreset::WeaponClick,
                            IDM_TRIG_GC => TriggerPreset::GameCubeClick,
                            _ => TriggerPreset::Off,
                        };
                        cfg.save();
                        drop(cfg);
                        sync_controls_from_config();
                    }
                    IDM_PIN_PARSEC => {
                        let mut cfg = st_arc.config.lock().unwrap();
                        cfg.pin_host_slot_for_parsec = !cfg.pin_host_slot_for_parsec;
                        cfg.save();
                        drop(cfg);
                        sync_controls_from_config();
                    }
                    IDM_AUTOSTART => {
                        let enabled = is_autostart_enabled();
                        set_autostart_enabled(!enabled);
                        sync_controls_from_config();
                    }
                    _ => {}
                }
            }
            0
        }
        WM_DESTROY => {
            if let Some(ref st_arc) = GLOBAL_STATE {
                st_arc.running.store(false, Ordering::Relaxed);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Some(ref st_arc) = GLOBAL_STATE else {
        return;
    };

    let hmenu: HMENU = CreatePopupMenu();
    if hmenu.is_null() {
        return;
    }

    let status_line = {
        let st = st_arc.status.lock().unwrap();
        st.status_text.clone()
    };
    let cfg = st_arc.config.lock().unwrap().clone();

    AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, to_wide(&status_line).as_ptr());
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_OPEN_GUI,
        to_wide("Open DSX-FOSS Control Window").as_ptr(),
    );
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_RECLOAK_STEAM,
        to_wide("Re-Cloak & Evict Steam Handle Now").as_ptr(),
    );
    let rp_active = {
        let st = st_arc.status.lock().unwrap();
        st.remote_play_mode_active || st_arc.remote_play_manual.load(Ordering::Relaxed)
    };
    let rp_flags = MF_STRING | if rp_active { MF_CHECKED } else { MF_UNCHECKED };
    AppendMenuW(
        hmenu,
        rp_flags,
        IDM_TOGGLE_REMOTE_PLAY,
        to_wide("PS Remote Play Mode (Pause ViGEmBus)").as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());

    let x360_flags = MF_STRING
        | if cfg.emulation_target == EmulationTarget::Xbox360 {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let ds4_flags = MF_STRING
        | if cfg.emulation_target == EmulationTarget::DualShock4 {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    AppendMenuW(
        hmenu,
        x360_flags,
        IDM_MODE_X360,
        to_wide("Emulate: Xbox 360 (Best Compatibility)").as_ptr(),
    );
    AppendMenuW(
        hmenu,
        ds4_flags,
        IDM_MODE_DS4,
        to_wide("Emulate: DualShock 4 (Gyro & Touchpad)").as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());

    let trig_items = [
        (TriggerPreset::Off, IDM_TRIG_OFF, "Triggers: Off (Standard)"),
        (TriggerPreset::Rigid, IDM_TRIG_RIGID, "Triggers: Rigid Resistance"),
        (
            TriggerPreset::WeaponClick,
            IDM_TRIG_WEAPON,
            "Triggers: Weapon Hair-Trigger",
        ),
        (
            TriggerPreset::GameCubeClick,
            IDM_TRIG_GC,
            "Triggers: GameCube Tactile Click",
        ),
    ];
    for (preset, id, label) in trig_items {
        let flags = MF_STRING
            | if cfg.trigger_preset == preset {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
        AppendMenuW(hmenu, flags, id, to_wide(label).as_ptr());
    }
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());

    let parsec_flags = MF_STRING
        | if cfg.pin_host_slot_for_parsec {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    AppendMenuW(
        hmenu,
        parsec_flags,
        IDM_PIN_PARSEC,
        to_wide("Parsec Co-Op: Pin Player 1 Slot").as_ptr(),
    );

    let autostart_flags = MF_STRING
        | if is_autostart_enabled() {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    AppendMenuW(
        hmenu,
        autostart_flags,
        IDM_AUTOSTART,
        to_wide("Start with Windows").as_ptr(),
    );
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_CHECK_UPDATES,
        to_wide(&format!("Check for Updates (v{})", CURRENT_VERSION)).as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());

    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_EXIT,
        to_wide("Quit & Uncloak Controller").as_ptr(),
    );

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(
        hmenu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        ptr::null(),
    );
    DestroyMenu(hmenu);
}

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "DSX-FOSS";

fn is_autostart_enabled() -> bool {
    unsafe {
        let mut hkey = ptr::null_mut();
        let subkey = to_wide(RUN_KEY_PATH);
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return false;
        }
        let val_name = to_wide(RUN_VALUE_NAME);
        let mut data_len = 0u32;
        let exists = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut data_len,
        ) == 0;
        RegCloseKey(hkey);
        exists
    }
}

pub fn set_autostart_enabled(enable: bool) {
    unsafe {
        let mut hkey = ptr::null_mut();
        let subkey = to_wide(RUN_KEY_PATH);
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey) != 0 {
            return;
        }
        let val_name = to_wide(RUN_VALUE_NAME);
        if enable {
            if let Ok(exe) = std::env::current_exe() {
                let quoted = format!("\"{}\" --minimized", exe.to_string_lossy());
                let data_w = to_wide(&quoted);
                let _ = RegSetValueExW(
                    hkey,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    data_w.as_ptr() as *const u8,
                    (data_w.len() * 2) as u32,
                );
            }
        } else {
            let _ = RegDeleteValueW(hkey, val_name.as_ptr());
        }
        RegCloseKey(hkey);
    }
}
