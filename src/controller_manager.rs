//! High-priority controller worker loop.
//! Coordinates PnP DualSense discovery, HidHide cloaking, Steam handle eviction,
//! zero-allocation Overlapped HID Read/Write, Bluetooth CRC-32 validation, and ViGEmBus slot pinning.

use crate::dualsense::{
    BatteryStatus, DualSenseOutputState, DualSenseState, TransportType, TriggerPreset,
};
use crate::hidhide::HidHideClient;
use crate::pnp::{cloak_evict_steam_and_open_dualsense, enumerate_dualsense_devices};
use crate::updater::{UpdateInfo, DEFAULT_GITHUB_REPO};
use crate::vigem::{EmulationTarget, VirtualController};
use serde::{Deserialize, Serialize};
use std::mem;
use std::ptr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_DEVICE_NOT_CONNECTED, ERROR_GEN_FAILURE, ERROR_IO_PENDING,
    HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetThreadPriority, WaitForSingleObject,
    THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

fn default_github_repo() -> String {
    DEFAULT_GITHUB_REPO.to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub emulation_target: EmulationTarget,
    pub trigger_preset: TriggerPreset,
    pub pin_host_slot_for_parsec: bool,
    pub auto_cloak_hidhide: bool,
    pub deadzone: f32,
    #[serde(default = "default_github_repo")]
    pub github_repo: String,
    #[serde(default = "default_true")]
    pub auto_pause_for_remote_play: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            emulation_target: EmulationTarget::Xbox360,
            trigger_preset: TriggerPreset::Off,
            pin_host_slot_for_parsec: true,
            auto_cloak_hidhide: true,
            deadzone: 0.05,
            github_repo: default_github_repo(),
            auto_pause_for_remote_play: true,
        }
    }
}

impl AppConfig {
    fn config_file_path() -> Option<std::path::PathBuf> {
        std::env::var_os("LOCALAPPDATA").map(|dir| {
            let mut p = std::path::PathBuf::from(dir);
            p.push("DSX-FOSS");
            let _ = std::fs::create_dir_all(&p);
            p.push("config.json");
            p
        })
    }

    pub fn load() -> Self {
        if let Some(path) = Self::config_file_path() {
            if let Ok(data) = std::fs::read_to_string(path) {
                if let Ok(cfg) = serde_json::from_str::<Self>(&data) {
                    return cfg;
                }
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        if let Some(path) = Self::config_file_path() {
            if let Ok(json) = serde_json::to_string_pretty(self) {
                let _ = std::fs::write(path, json);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeStatus {
    pub connected: bool,
    pub is_edge: bool,
    pub transport: TransportType,
    pub battery_percent: u8,
    pub battery_status: BatteryStatus,
    pub hidhide_active: bool,
    pub vigem_slot: Option<u32>,
    pub cloaked_instances: Vec<String>,
    pub remote_play_mode_active: bool,
    pub status_text: String,
}

impl Default for RuntimeStatus {
    fn default() -> Self {
        Self {
            connected: false,
            is_edge: false,
            transport: TransportType::Usb,
            battery_percent: 0,
            battery_status: BatteryStatus::Discharging,
            hidhide_active: false,
            vigem_slot: None,
            cloaked_instances: Vec::new(),
            remote_play_mode_active: false,
            status_text: "Waiting for DualSense controller...".into(),
        }
    }
}

pub struct SharedControllerState {
    pub running: AtomicBool,
    pub force_reconnect: AtomicBool,
    pub force_evict_bounce: AtomicBool,
    pub remote_play_manual: AtomicBool,
    pub config: Mutex<AppConfig>,
    pub status: Mutex<RuntimeStatus>,
    pub update_info: Arc<Mutex<UpdateInfo>>,
}

impl SharedControllerState {
    pub fn new() -> Arc<Self> {
        let cfg = AppConfig::load();
        let update_info = Arc::new(Mutex::new(UpdateInfo::default()));
        crate::updater::spawn_background_update_check(cfg.github_repo.clone(), update_info.clone());

        Arc::new(Self {
            running: AtomicBool::new(true),
            force_reconnect: AtomicBool::new(false),
            force_evict_bounce: AtomicBool::new(false),
            remote_play_manual: AtomicBool::new(false),
            config: Mutex::new(cfg),
            status: Mutex::new(RuntimeStatus::default()),
            update_info,
        })
    }
}

pub fn spawn_controller_worker(shared: Arc<SharedControllerState>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }

        if !shared.remote_play_manual.load(Ordering::Relaxed)
            && !crate::remote_play::is_remote_play_running()
            && !VirtualController::is_bus_present()
        {
            crate::remote_play::ensure_vigembus_enabled();
        }

        let mut virtual_pad: Option<VirtualController> = None;
        let mut cloaked_ids: Vec<String> = Vec::new();
        let mut disconnected_since: Option<Instant> = None;

        while shared.running.load(Ordering::Relaxed) {
            shared.force_reconnect.store(false, Ordering::Relaxed);
            let force_bounce = shared.force_evict_bounce.swap(false, Ordering::Relaxed);

            let cfg = shared.config.lock().unwrap().clone();

            let want_remote_play = shared.remote_play_manual.load(Ordering::Relaxed)
                || (cfg.auto_pause_for_remote_play && crate::remote_play::is_remote_play_running());
            if want_remote_play {
                if let Some(mut vp) = virtual_pad.take() {
                    vp.unplug();
                }
                let _ = HidHideClient::uncloak_instance_ids(&cloaked_ids);
                let _ = HidHideClient::set_active(false);

                let suspension = crate::remote_play::suspend_virtual_gamepads_for_remote_play();
                {
                    let mut st = shared.status.lock().unwrap();
                    st.connected = false;
                    st.remote_play_mode_active = true;
                    st.hidhide_active = false;
                    st.vigem_slot = None;
                    st.status_text = if suspension.reboot_required {
                        "PS Remote Play Mode: Reboot Once (ViGEmBus Locked by OS)".into()
                    } else {
                        "PS Remote Play Mode Active (ViGEmBus Paused, DualSense Free)".into()
                    };
                }

                while shared.running.load(Ordering::Relaxed) {
                    let auto_enabled = shared.config.lock().unwrap().auto_pause_for_remote_play;
                    let still_wanted = shared.remote_play_manual.load(Ordering::Relaxed)
                        || (auto_enabled && crate::remote_play::is_remote_play_running());
                    if !still_wanted {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(400));
                }

                crate::remote_play::restore_virtual_gamepads(&suspension);
                {
                    let mut st = shared.status.lock().unwrap();
                    st.remote_play_mode_active = false;
                    st.status_text = "Resuming PC Mode (Re-enabling ViGEmBus)...".into();
                }
                disconnected_since = None;
                continue;
            }

            // Pre-cloak ALL known DualSense Instance IDs (USB + Bluetooth) immediately
            // so Chrome/Steam are blocked at 0.0ms when the controller plugs in or switches to BT
            if cfg.auto_cloak_hidhide && HidHideClient::is_present() {
                for id in crate::pnp::sync_all_dualsense_to_hidhide_blacklist() {
                    if !cloaked_ids.iter().any(|c| c.eq_ignore_ascii_case(&id)) {
                        cloaked_ids.push(id);
                    }
                }
            } else if !cfg.auto_cloak_hidhide && HidHideClient::is_present() {
                let _ = HidHideClient::set_active(false);
            }

            if let Some(ref mut vp) = virtual_pad {
                if vp.target_type() != cfg.emulation_target {
                    vp.unplug();
                    virtual_pad = None;
                }
            }

            let discovered = enumerate_dualsense_devices();
            let mut active_connection = None;

            for candidate in &discovered {
                if !cloaked_ids
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(&candidate.instance_id))
                {
                    cloaked_ids.push(candidate.instance_id.clone());
                }

                if let Ok((hid_handle, _mac)) = cloak_evict_steam_and_open_dualsense(
                    candidate,
                    cfg.auto_cloak_hidhide,
                    force_bounce,
                ) {
                    active_connection = Some((candidate.clone(), hid_handle));
                    break;
                }
            }

            let Some((primary, hid_handle)) = active_connection else {
                // No live DualSense is currently awake/connected
                let now = Instant::now();
                let since = *disconnected_since.get_or_insert(now);
                let grace_expired = since.elapsed() >= Duration::from_millis(2500);

                if !cfg.pin_host_slot_for_parsec || grace_expired {
                    if let Some(mut vp) = virtual_pad.take() {
                        vp.unplug();
                    }
                } else if let Some(ref mut vp) = virtual_pad {
                    let _ = vp.update_from_dualsense(&DualSenseState::default(), cfg.deadzone);
                }

                {
                    let mut st = shared.status.lock().unwrap();
                    st.connected = false;
                    st.hidhide_active = HidHideClient::get_active().unwrap_or(false);
                    st.vigem_slot = virtual_pad.as_ref().and_then(|v| v.get_xinput_user_index());
                    st.status_text = if let Some(slot) = st.vigem_slot {
                        format!(
                            "Waiting for DualSense (Holding Player {} Slot...)",
                            slot + 1
                        )
                    } else {
                        "Waiting for DualSense controller...".into()
                    };
                }

                for _ in 0..5 {
                    if !shared.running.load(Ordering::Relaxed)
                        || shared.force_reconnect.load(Ordering::Relaxed)
                        || shared.remote_play_manual.load(Ordering::Relaxed)
                        || (cfg.auto_pause_for_remote_play
                            && crate::remote_play::is_remote_play_running())
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            };

            disconnected_since = None;

            // Connect VirtualController on ViGEmBus now that a live DualSense is open
            if virtual_pad.is_none() {
                match VirtualController::connect_and_plug(cfg.emulation_target) {
                    Ok(vp) => virtual_pad = Some(vp),
                    Err(e) => {
                        unsafe {
                            CloseHandle(hid_handle);
                        }
                        let mut st = shared.status.lock().unwrap();
                        st.status_text = format!("ViGEmBus Error: {}", e);
                        std::thread::sleep(Duration::from_millis(1000));
                        continue;
                    }
                }
            }

            run_active_hid_session(
                &shared,
                hid_handle,
                primary.is_edge,
                primary.transport_hint,
                virtual_pad.as_mut().unwrap(),
            );

            unsafe {
                CloseHandle(hid_handle);
            }
        }

        // Clean shutdown: unplug virtual controller and uncloak physical DualSense in HidHide
        if let Some(mut vp) = virtual_pad.take() {
            vp.unplug();
        }
        let _ = HidHideClient::uncloak_instance_ids(&cloaked_ids);
        let _ = HidHideClient::set_active(false);
    })
}

fn run_active_hid_session(
    shared: &Arc<SharedControllerState>,
    hid_handle: HANDLE,
    is_edge: bool,
    initial_transport: TransportType,
    virtual_pad: &mut VirtualController,
) {
    let read_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    let write_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };

    let mut read_buf = [0u8; 128];
    let mut active_transport = initial_transport;
    let mut output_state = DualSenseOutputState::default();
    let mut output_dirty = true;
    let mut bt_seq = 0u8;
    let mut prev_mute_pressed = false;
    let mut last_output_sent = Instant::now() - Duration::from_secs(1);
    let mut last_status_update = Instant::now() - Duration::from_secs(1);
    let mut last_packet_received = Instant::now();
    let mut last_remote_play_check = Instant::now();

    {
        let cfg = shared.config.lock().unwrap();
        output_state.left_trigger = cfg.trigger_preset;
        output_state.right_trigger = cfg.trigger_preset;
    }

    while shared.running.load(Ordering::Relaxed) && !shared.force_reconnect.load(Ordering::Relaxed)
    {
        // 1. Overlapped ReadFile with 50ms timeout
        let mut read_ov: OVERLAPPED = unsafe { mem::zeroed() };
        read_ov.hEvent = read_event;
        let mut bytes_read = 0u32;

        let read_ok = unsafe {
            ReadFile(
                hid_handle,
                read_buf.as_mut_ptr(),
                read_buf.len() as u32,
                &mut bytes_read,
                &mut read_ov,
            )
        };

        if read_ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_DEVICE_NOT_CONNECTED || err == ERROR_GEN_FAILURE {
                break; // Controller unplugged
            }
            if err == ERROR_IO_PENDING {
                let wait_res = unsafe { WaitForSingleObject(read_event, 50) };
                if wait_res != WAIT_OBJECT_0 {
                    // Timeout: cancel pending I/O safely before stack frame ends
                    unsafe {
                        CancelIoEx(hid_handle, &read_ov);
                        let _ = GetOverlappedResult(hid_handle, &read_ov, &mut bytes_read, 1);
                    }
                    bytes_read = 0;
                } else {
                    let ok = unsafe {
                        GetOverlappedResult(hid_handle, &read_ov, &mut bytes_read, 0)
                    };
                    if ok == 0 {
                        let g_err = unsafe { GetLastError() };
                        if g_err == ERROR_DEVICE_NOT_CONNECTED || g_err == ERROR_GEN_FAILURE {
                            break;
                        }
                        bytes_read = 0;
                    }
                }
            }
        }

        // 2. Parse Input Report & Submit to ViGEmBus
        if bytes_read > 0 {
            last_packet_received = Instant::now();
            if let Ok((ds_state, detected_transport)) =
                DualSenseState::parse_report(&read_buf[..bytes_read as usize])
            {
                active_transport = detected_transport;

                let (deadzone, desired_target, desired_triggers) = {
                    let cfg = shared.config.lock().unwrap();
                    (cfg.deadzone, cfg.emulation_target, cfg.trigger_preset)
                };

                if desired_target != virtual_pad.target_type() {
                    // User switched Xbox 360 <-> DS4 mode in tray menu
                    shared.force_reconnect.store(true, Ordering::Relaxed);
                    break;
                }

                if output_state.left_trigger != desired_triggers
                    || output_state.right_trigger != desired_triggers
                {
                    output_state.left_trigger = desired_triggers;
                    output_state.right_trigger = desired_triggers;
                    output_dirty = true;
                }

                // Toggle Mute LED on hardware mute button press
                if ds_state.mute && !prev_mute_pressed {
                    output_state.mic_mute_led = if output_state.mic_mute_led == 0 { 1 } else { 0 };
                    output_dirty = true;
                }
                prev_mute_pressed = ds_state.mute;

                let _ = virtual_pad.update_from_dualsense(&ds_state, deadzone);

                // Periodically update tray status (every 500ms)
                if last_status_update.elapsed() >= Duration::from_millis(500) {
                    last_status_update = Instant::now();
                    let hidhide_on = HidHideClient::get_active().unwrap_or(false);
                    let slot = virtual_pad.get_xinput_user_index();
                    let mut st = shared.status.lock().unwrap();
                    st.connected = true;
                    st.is_edge = is_edge;
                    st.transport = active_transport;
                    st.battery_percent = ds_state.battery_percent;
                    st.battery_status = ds_state.battery_status;
                    st.hidhide_active = hidhide_on;
                    st.vigem_slot = slot;
                    let model = if is_edge { "DualSense Edge" } else { "DualSense" };
                    let conn = match active_transport {
                        TransportType::Usb => "USB Wired",
                        TransportType::Bluetooth => "Bluetooth Wireless",
                    };
                    let cloak_badge = if hidhide_on { "Cloaked" } else { "Uncloaked" };
                    let slot_badge = slot
                        .map(|s| format!("P{}", s + 1))
                        .unwrap_or_else(|| "DS4".into());
                    st.status_text = format!(
                        "{} ({}) [{} -> {}] - {}%",
                        model, conn, cloak_badge, slot_badge, ds_state.battery_percent
                    );
                }
            }
        } else if last_packet_received.elapsed() >= Duration::from_millis(1200) {
            // Bluetooth controller powered off or disconnected (Windows BTHENUM keeps node Present)
            break;
        }

        // 3. Poll ViGEmBus for Rumble / Lightbar Feedback
        while let Some(fb) = virtual_pad.poll_feedback() {
            if output_state.left_rumble != fb.large_motor
                || output_state.right_rumble != fb.small_motor
            {
                output_state.left_rumble = fb.large_motor;
                output_state.right_rumble = fb.small_motor;
                output_dirty = true;
            }
            if let Some((r, g, b)) = fb.led_or_lightbar {
                if (r != 0 || g != 0 || b != 0)
                    && (output_state.lightbar_r != r
                        || output_state.lightbar_g != g
                        || output_state.lightbar_b != b)
                {
                    output_state.lightbar_r = r;
                    output_state.lightbar_g = g;
                    output_state.lightbar_b = b;
                    output_dirty = true;
                }
            }
        }

        // 4. Rate-Limited Output Report Dispatch (Max 100Hz USB / 60Hz BT)
        let min_interval = match active_transport {
            TransportType::Usb => Duration::from_millis(10),
            TransportType::Bluetooth => Duration::from_millis(16),
        };
        if output_dirty && last_output_sent.elapsed() >= min_interval {
            send_output_report(hid_handle, write_event, active_transport, &output_state, &mut bt_seq);
            output_dirty = false;
            last_output_sent = Instant::now();
        }

        // 5. Fast Check for PS Remote Play Launch or Manual Toggle (every 500ms)
        if last_remote_play_check.elapsed() >= Duration::from_millis(500) {
            last_remote_play_check = Instant::now();
            let auto_rp = shared.config.lock().unwrap().auto_pause_for_remote_play;
            if shared.remote_play_manual.load(Ordering::Relaxed)
                || (auto_rp && crate::remote_play::is_remote_play_running())
            {
                break;
            }
        }
    }

    // Turn off rumble before closing handle so controller doesn't vibrate endlessly
    output_state.left_rumble = 0;
    output_state.right_rumble = 0;
    output_state.left_trigger = TriggerPreset::Off;
    output_state.right_trigger = TriggerPreset::Off;
    send_output_report(hid_handle, write_event, active_transport, &output_state, &mut bt_seq);

    unsafe {
        if !read_event.is_null() && read_event != INVALID_HANDLE_VALUE {
            CloseHandle(read_event);
        }
        if !write_event.is_null() && write_event != INVALID_HANDLE_VALUE {
            CloseHandle(write_event);
        }
    }
}

fn send_output_report(
    hid_handle: HANDLE,
    write_event: HANDLE,
    transport: TransportType,
    state: &DualSenseOutputState,
    bt_seq: &mut u8,
) {
    let mut write_ov: OVERLAPPED = unsafe { mem::zeroed() };
    write_ov.hEvent = write_event;
    let mut written = 0u32;

    match transport {
        TransportType::Usb => {
            let pkt = state.build_usb_report();
            let res = unsafe {
                WriteFile(
                    hid_handle,
                    pkt.as_ptr(),
                    pkt.len() as u32,
                    &mut written,
                    &mut write_ov,
                )
            };
            if res == 0 && unsafe { GetLastError() } == ERROR_IO_PENDING {
                if unsafe { WaitForSingleObject(write_event, 20) } != WAIT_OBJECT_0 {
                    unsafe {
                        CancelIoEx(hid_handle, &write_ov);
                        let _ = GetOverlappedResult(hid_handle, &write_ov, &mut written, 1);
                    }
                }
            }
        }
        TransportType::Bluetooth => {
            let pkt = state.build_bt_report(*bt_seq);
            *bt_seq = bt_seq.wrapping_add(1) & 0x0F;
            let res = unsafe {
                WriteFile(
                    hid_handle,
                    pkt.as_ptr(),
                    pkt.len() as u32,
                    &mut written,
                    &mut write_ov,
                )
            };
            if res == 0 && unsafe { GetLastError() } == ERROR_IO_PENDING {
                if unsafe { WaitForSingleObject(write_event, 25) } != WAIT_OBJECT_0 {
                    unsafe {
                        CancelIoEx(hid_handle, &write_ov);
                        let _ = GetOverlappedResult(hid_handle, &write_ov, &mut written, 1);
                    }
                }
            }
        }
    }
}
