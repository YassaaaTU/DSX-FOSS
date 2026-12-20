//! Controller worker: finds the DualSense, hides it from other apps (HidHide), forwards its input to
//! a virtual Xbox 360 / DualShock 4 pad (ViGEmBus) and sends rumble / lightbar back.
//!
//! One thread, fully event-driven: it blocks on the HID read while a controller streams, or on a wake
//! event (device change, settings change, tray command) while idle. It never busy-waits.

use crate::dualsense::{
    player_leds_for_slot, BatteryStatus, DualSenseOutputState, DualSenseState, TransportType, TriggerPreset,
};
use crate::hidhide::HidHideClient;
use crate::pnp::{self, DiscoveredDualSense, HidDevice};
use crate::remote_play;
use crate::updater::{UpdateInfo, DEFAULT_GITHUB_REPO};
use crate::vigem::{EmulationTarget, VirtualController};
use crate::win::Event;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{fs, io, mem};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// Poll interval while no controller is connected (a paired Bluetooth pad that wakes up does not
/// always raise a device-change event).
const IDLE_POLL: Duration = Duration::from_millis(500);
/// With "pin host slot" on, the virtual pad survives a disconnect this long (USB <-> Bluetooth switch).
const SLOT_HOLD_GRACE: Duration = Duration::from_millis(2500);
const STATUS_INTERVAL: Duration = Duration::from_secs(1);
const REMOTE_PLAY_POLL: Duration = Duration::from_millis(500);
/// Longest single wait on the HID read, bounding the reaction time to shutdown and settings changes.
const READ_WAIT: Duration = Duration::from_millis(100);
/// A connected DualSense streams at ~250 Hz; this much silence means it was switched off.
const SILENCE_TIMEOUT: Duration = Duration::from_millis(1200);
const RETRY_BACKOFF: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub emulation_target: EmulationTarget,
    pub trigger_preset: TriggerPreset,
    pub pin_host_slot_for_parsec: bool,
    pub auto_cloak_hidhide: bool,
    pub deadzone: f32,
    pub github_repo: String,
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
            github_repo: DEFAULT_GITHUB_REPO.to_string(),
            auto_pause_for_remote_play: true,
        }
    }
}

impl AppConfig {
    /// `%LOCALAPPDATA%\DSX-FOSS`
    pub fn dir() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("DSX-FOSS"))
    }

    /// Loads `config.json`; missing fields take their defaults, an unreadable file gives defaults.
    pub fn load() -> Self {
        Self::dir()
            .and_then(|dir| fs::read(dir.join("config.json")).ok())
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .unwrap_or_default()
            .sanitized()
    }

    fn sanitized(mut self) -> Self {
        self.deadzone = if self.deadzone.is_finite() { self.deadzone.clamp(0.0, 0.5) } else { 0.05 };
        self
    }

    /// Write-then-rename, so a crash or power loss mid-save never leaves a truncated file.
    pub fn save(&self) -> io::Result<()> {
        let dir = Self::dir().ok_or_else(|| io::Error::other("LOCALAPPDATA is not set"))?;
        fs::create_dir_all(&dir)?;
        let tmp = dir.join("config.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, dir.join("config.json"))
    }
}

// ---------------------------------------------------------------------------------------------
// State shared between the worker and the UI
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeStatus {
    pub connected: bool,
    pub hidhide_active: bool,
    pub vigem_slot: Option<u32>,
    pub remote_play_mode_active: bool,
    pub status_text: String,
}

impl Default for RuntimeStatus {
    fn default() -> Self {
        Self {
            connected: false,
            hidhide_active: false,
            vigem_slot: None,
            remote_play_mode_active: false,
            status_text: "Starting...".into(),
        }
    }
}

/// Poison-tolerant lock: a panic elsewhere must never take the UI or the worker down with it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct SharedControllerState {
    running: AtomicBool,
    reconnect: AtomicBool,
    evict_bounce: AtomicBool,
    remote_play_manual: AtomicBool,
    devices_changed: AtomicBool,
    config_gen: AtomicU32,
    config: Mutex<AppConfig>,
    status: Mutex<RuntimeStatus>,
    update_info: Mutex<UpdateInfo>,
    /// Auto-reset event that cuts the worker's idle wait short.
    wake: Event,
}

impl SharedControllerState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            running: AtomicBool::new(true),
            reconnect: AtomicBool::new(false),
            evict_bounce: AtomicBool::new(false),
            remote_play_manual: AtomicBool::new(false),
            devices_changed: AtomicBool::new(false),
            config_gen: AtomicU32::new(0),
            config: Mutex::new(AppConfig::load()),
            status: Mutex::new(RuntimeStatus::default()),
            update_info: Mutex::new(UpdateInfo::default()),
            wake: Event::new(false).expect("CreateEventW failed"),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Relaxed)
    }

    pub fn shutdown(&self) {
        self.running.store(false, Relaxed);
        self.wake.set();
    }

    /// Closes and reopens the controller. `evict` also restarts its device node so apps that grabbed
    /// it before HidHide was cloaking lose their handle.
    pub fn request_reconnect(&self, evict: bool) {
        if evict {
            self.evict_bounce.store(true, Relaxed);
        }
        self.reconnect.store(true, Relaxed);
        self.wake.set();
    }

    pub fn notify_devices_changed(&self) {
        self.devices_changed.store(true, Relaxed);
        self.wake.set();
    }

    pub fn remote_play_manual(&self) -> bool {
        self.remote_play_manual.load(Relaxed)
    }

    pub fn set_remote_play_manual(&self, on: bool) {
        self.remote_play_manual.store(on, Relaxed);
        self.wake.set();
    }

    pub fn config(&self) -> AppConfig {
        lock(&self.config).clone()
    }

    /// Applies `f` to the settings; if anything changed, saves them and lets the worker pick them up.
    pub fn update_config(&self, f: impl FnOnce(&mut AppConfig)) {
        let mut cfg = lock(&self.config);
        let mut next = cfg.clone();
        f(&mut next);
        let next = next.sanitized();
        if next != *cfg {
            let _ = next.save();
            *cfg = next;
            drop(cfg);
            self.config_gen.fetch_add(1, Relaxed);
            self.wake.set();
        }
    }

    pub fn status(&self) -> RuntimeStatus {
        lock(&self.status).clone()
    }

    /// Stores the status and repaints the UI only if it actually changed.
    fn publish_status(&self, status: RuntimeStatus) {
        let mut cur = lock(&self.status);
        if *cur != status {
            *cur = status;
            drop(cur);
            crate::tray::notify_ui();
        }
    }

    pub fn update_info(&self) -> UpdateInfo {
        lock(&self.update_info).clone()
    }

    pub fn set_update_info(&self, info: UpdateInfo) {
        *lock(&self.update_info) = info;
        crate::tray::notify_ui();
    }
}

// ---------------------------------------------------------------------------------------------
// HidHide cloaking
// ---------------------------------------------------------------------------------------------

/// HidHide state owned by the worker. Best-effort: without HidHide the app still works, games just
/// see the controller twice.
#[derive(Default)]
struct Cloak {
    /// IDs submitted to HidHide since the last release.
    submitted: Vec<String>,
    /// IDs we added to HidHide's persistent blacklist (removed again on release).
    added: Vec<String>,
    /// HidHide's global switch before we turned it on (restored on release).
    prior_active: Option<bool>,
    active: bool,
    whitelisted: bool,
}

impl Cloak {
    /// Hides every DualSense Windows knows about from every app except this one.
    fn engage(&mut self) {
        if !HidHideClient::is_present() {
            self.active = false;
            return;
        }
        if !self.whitelisted {
            // Never cloak without our own whitelist entry: that would hide the controller from us too.
            if HidHideClient::ensure_self_whitelisted_and_sanitize_steam(true).is_err() {
                return;
            }
            self.whitelisted = true;
        }
        let new: Vec<String> = pnp::known_dualsense_ids()
            .into_iter()
            .filter(|id| !self.submitted.contains(id))
            .collect();
        if !new.is_empty() {
            if let Ok(added) = HidHideClient::cloak_multiple_instance_ids(&new) {
                self.added.extend(added);
                self.submitted.extend(new);
            }
        }
        if !self.active {
            if self.prior_active.is_none() {
                self.prior_active = HidHideClient::get_active().ok();
            }
            self.active = HidHideClient::set_active(true).is_ok();
        }
    }

    /// Makes the DualSense visible to every app again and restores HidHide's previous state.
    fn release(&mut self) {
        if !self.added.is_empty() && HidHideClient::uncloak_instance_ids(&self.added).is_ok() {
            self.added.clear();
        }
        if !self.submitted.is_empty() {
            let _ = HidHideClient::clear_session_blacklist();
            self.submitted.clear();
        }
        if self.active {
            let _ = HidHideClient::set_active(self.prior_active.take().unwrap_or(false));
            self.active = false;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------------------------

pub fn spawn_controller_worker(shared: Arc<SharedControllerState>) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("dsx-worker".into())
        .spawn(move || Worker::new(shared).run())
        .expect("failed to start the controller thread")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    /// Read failed or the controller went silent.
    Lost,
    /// Shutdown, reconnect request, settings that need a re-plug, or PS Remote Play.
    Stopped,
}

struct Worker {
    shared: Arc<SharedControllerState>,
    cfg: AppConfig,
    cfg_gen: u32,
    pad: Option<VirtualController>,
    cloak: Cloak,
    disconnected_since: Option<Instant>,
    error: Option<String>,
    /// Re-scan known DualSense IDs and re-assert cloaking on the next loop.
    rescan: bool,
}

impl Worker {
    fn new(shared: Arc<SharedControllerState>) -> Self {
        let cfg_gen = shared.config_gen.load(Relaxed);
        Self {
            cfg: shared.config(),
            cfg_gen,
            shared,
            pad: None,
            cloak: Cloak::default(),
            disconnected_since: None,
            error: None,
            rescan: true,
        }
    }

    fn run(mut self) {
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };

        // Recover from a crash or power loss that happened while PS Remote Play mode had the bus disabled.
        if !self.shared.remote_play_manual()
            && !remote_play::is_remote_play_running()
            && !VirtualController::is_bus_present()
        {
            remote_play::ensure_vigembus_enabled();
        }

        while self.shared.is_running() {
            self.refresh_config();
            if self.remote_play_wanted() {
                self.remote_play_mode();
                self.rescan = true;
                continue;
            }

            self.shared.reconnect.store(false, Relaxed);
            let evict = self.shared.evict_bounce.swap(false, Relaxed);
            self.rescan |= self.shared.devices_changed.swap(false, Relaxed) | evict;

            if !self.cfg.auto_cloak_hidhide {
                self.cloak.release();
            } else if mem::take(&mut self.rescan) {
                self.cloak.engage();
            }

            if self.pad.as_ref().is_some_and(|p| p.target_type() != self.cfg.emulation_target) {
                self.pad = None;
            }

            match self.open_controller(evict) {
                Some((dev, hid)) => {
                    let started = Instant::now();
                    let end = self.run_session(&dev, &hid);
                    drop(hid);
                    // A device that fails right after opening must not turn into a reopen loop.
                    if end == SessionEnd::Lost && started.elapsed() < Duration::from_secs(1) {
                        self.wait(RETRY_BACKOFF);
                    }
                }
                None => self.wait_for_controller(),
            }
        }

        self.pad = None; // Drop unplugs the virtual pad.
        self.cloak.release();
    }

    /// Picks up settings changes; returns the previous settings if they changed.
    fn refresh_config(&mut self) -> Option<AppConfig> {
        let generation = self.shared.config_gen.load(Relaxed);
        if generation == self.cfg_gen {
            return None;
        }
        self.cfg_gen = generation;
        let old = mem::replace(&mut self.cfg, self.shared.config());
        self.rescan |= old.auto_cloak_hidhide != self.cfg.auto_cloak_hidhide;
        Some(old)
    }

    fn remote_play_wanted(&self) -> bool {
        self.shared.remote_play_manual()
            || (self.cfg.auto_pause_for_remote_play && remote_play::is_remote_play_running())
    }

    fn wait(&self, timeout: Duration) {
        self.shared.wake.wait(timeout);
    }

    fn publish(&self, connected: bool, slot: Option<u32>, rp: bool, text: String) {
        self.shared.publish_status(RuntimeStatus {
            connected,
            hidhide_active: self.cloak.active,
            vigem_slot: slot,
            remote_play_mode_active: rp,
            status_text: text,
        });
    }

    /// Opens the first live DualSense and makes sure a virtual pad is plugged in for it.
    fn open_controller(&mut self, evict: bool) -> Option<(DiscoveredDualSense, HidDevice)> {
        self.error = None;
        let candidates = pnp::enumerate_dualsense_devices();
        if candidates.is_empty() {
            return None;
        }
        if self.pad.is_none() && !VirtualController::is_bus_present() {
            self.error = Some("ViGEmBus driver missing - click 'Install Missing Drivers'".into());
            return None;
        }

        let allow_bounce = self.cloak.active;
        let (dev, hid) = candidates
            .into_iter()
            .find_map(|dev| pnp::open_dualsense(&dev, allow_bounce, evict && allow_bounce).ok().map(|h| (dev, h)))?;

        if self.pad.is_none() {
            match VirtualController::connect_and_plug(self.cfg.emulation_target) {
                Ok(pad) => self.pad = Some(pad),
                Err(e) => {
                    self.error = Some(format!("ViGEmBus error: {e}"));
                    return None;
                }
            }
        }
        Some((dev, hid))
    }

    /// No controller: hold or release the virtual pad, report status, and sleep until the next poll.
    fn wait_for_controller(&mut self) {
        let since = *self.disconnected_since.get_or_insert_with(Instant::now);
        let held = since.elapsed();
        if !self.cfg.pin_host_slot_for_parsec || held >= SLOT_HOLD_GRACE {
            self.pad = None;
        }
        if let Some(pad) = &mut self.pad {
            let _ = pad.update_from_dualsense(&DualSenseState::default(), self.cfg.deadzone);
        }

        let slot = self.pad.as_ref().and_then(VirtualController::get_xinput_user_index);
        let text = match (&self.error, slot, &self.pad) {
            (Some(e), _, _) => e.clone(),
            (None, Some(s), _) => format!("Waiting for DualSense (holding Player {} slot)...", s + 1),
            (None, None, Some(_)) => "Waiting for DualSense (holding virtual pad)...".into(),
            (None, None, None) => "Waiting for DualSense controller...".into(),
        };
        self.publish(false, slot, false, text);

        let timeout = match (&self.error, &self.pad) {
            (Some(_), _) => RETRY_BACKOFF,
            (None, Some(_)) => (SLOT_HOLD_GRACE.saturating_sub(held)).clamp(Duration::from_millis(50), IDLE_POLL),
            (None, None) => IDLE_POLL,
        };
        self.wait(timeout);
    }

    fn remote_play_mode(&mut self) {
        self.pad = None;
        self.cloak.release();
        self.publish(false, None, true, "Pausing ViGEmBus for PS Remote Play...".into());

        let suspension = remote_play::suspend_virtual_gamepads_for_remote_play();
        let text = if suspension.reboot_required {
            "PS Remote Play mode: reboot once (Windows still holds ViGEmBus)"
        } else {
            "PS Remote Play mode active (ViGEmBus paused, DualSense free)"
        };
        self.publish(false, None, true, text.into());

        while self.shared.is_running() {
            self.wait(REMOTE_PLAY_POLL);
            self.refresh_config();
            if !self.remote_play_wanted() {
                break;
            }
        }

        self.publish(false, None, false, "Resuming PC mode (re-enabling ViGEmBus)...".into());
        remote_play::restore_virtual_gamepads(&suspension);
        self.disconnected_since = None;
    }

    /// Streams one controller until it disconnects or something needs the worker's attention.
    fn run_session(&mut self, dev: &DiscoveredDualSense, hid: &HidDevice) -> SessionEnd {
        let Some(mut pad) = self.pad.take() else { return SessionEnd::Stopped };
        let (Some(read_event), Some(mut writer)) = (Event::new(true), OutputWriter::new(hid, dev.transport_hint))
        else {
            self.pad = Some(pad);
            return SessionEnd::Stopped;
        };
        self.disconnected_since = None;

        let transport = dev.transport_hint;
        let native_input = if transport == TransportType::Usb { 64 } else { 78 };
        let mut input = vec![0u8; if hid.input_len > 0 { hid.input_len } else { native_input }];

        let mut output = DualSenseOutputState {
            left_trigger: self.cfg.trigger_preset,
            right_trigger: self.cfg.trigger_preset,
            ..Default::default()
        };
        let mut slot = pad.get_xinput_user_index();
        if let Some(s) = slot {
            output.player_leds = player_leds_for_slot(s);
        }
        let mut dirty = true;
        let mut prev_mute = false;
        let mut battery: Option<(u8, BatteryStatus)> = None;
        let min_output_gap = Duration::from_millis(if transport == TransportType::Usb { 8 } else { 16 });
        let mut last_output: Option<Instant> = None;
        let mut last_input = Instant::now();
        let mut next_status = Instant::now();
        let mut next_rp_check = Instant::now() + REMOTE_PLAY_POLL;

        let end = loop {
            if !self.shared.is_running() || self.shared.reconnect.load(Relaxed) {
                break SessionEnd::Stopped;
            }
            if let Some(old) = self.refresh_config() {
                if old.emulation_target != self.cfg.emulation_target
                    || old.auto_cloak_hidhide != self.cfg.auto_cloak_hidhide
                {
                    break SessionEnd::Stopped;
                }
                if old.trigger_preset != self.cfg.trigger_preset {
                    output.left_trigger = self.cfg.trigger_preset;
                    output.right_trigger = self.cfg.trigger_preset;
                    dirty = true;
                }
            }
            // A new DualSense node (second pad, or this pad's other transport) must be hidden at once.
            if self.shared.devices_changed.swap(false, Relaxed) && self.cfg.auto_cloak_hidhide {
                self.cloak.engage();
            }

            match read_report(hid, &read_event, &mut input, READ_WAIT) {
                Read::Data(n) => {
                    if let Ok(state) = DualSenseState::parse_report(&input[..n], transport) {
                        last_input = Instant::now();
                        if state.mute && !prev_mute {
                            output.mic_mute_led ^= 1;
                            dirty = true;
                        }
                        prev_mute = state.mute;
                        battery = Some((state.battery_percent, state.battery_status));
                        let _ = pad.update_from_dualsense(&state, self.cfg.deadzone);
                    }
                }
                Read::Timeout => {}
                Read::Failed => break SessionEnd::Lost,
            }
            if last_input.elapsed() >= SILENCE_TIMEOUT {
                break SessionEnd::Lost;
            }

            // Rumble / lightbar requests from the game. Bounded so a flood can't starve input.
            for _ in 0..8 {
                let Some(fb) = pad.poll_feedback() else { break };
                if (output.left_rumble, output.right_rumble) != (fb.large_motor, fb.small_motor) {
                    output.left_rumble = fb.large_motor;
                    output.right_rumble = fb.small_motor;
                    dirty = true;
                }
                if let Some(rgb) = fb.led_or_lightbar.filter(|&c| c != (0, 0, 0)) {
                    if (output.lightbar_r, output.lightbar_g, output.lightbar_b) != rgb {
                        (output.lightbar_r, output.lightbar_g, output.lightbar_b) = rgb;
                        dirty = true;
                    }
                }
            }

            let now = Instant::now();
            if dirty && last_output.is_none_or(|t| now - t >= min_output_gap) {
                writer.send(&output);
                dirty = false;
                last_output = Some(now);
            }

            if now >= next_status {
                next_status = now + STATUS_INTERVAL;
                let current = pad.get_xinput_user_index();
                if current != slot {
                    slot = current;
                    output.player_leds = slot.map_or(DualSenseOutputState::default().player_leds, player_leds_for_slot);
                    dirty = true;
                }
                self.publish(true, slot, false, connected_text(dev, slot, self.cloak.active, battery));
            }

            if now >= next_rp_check {
                next_rp_check = now + REMOTE_PLAY_POLL;
                if self.remote_play_wanted() {
                    break SessionEnd::Stopped;
                }
            }
        };

        // Leave the controller quiet: no endless rumble, no stiff triggers.
        output.left_rumble = 0;
        output.right_rumble = 0;
        output.left_trigger = TriggerPreset::Off;
        output.right_trigger = TriggerPreset::Off;
        writer.send(&output);

        self.pad = Some(pad);
        end
    }
}

fn connected_text(
    dev: &DiscoveredDualSense,
    slot: Option<u32>,
    cloaked: bool,
    battery: Option<(u8, BatteryStatus)>,
) -> String {
    let model = if dev.is_edge { "DualSense Edge" } else { "DualSense" };
    let link = match dev.transport_hint {
        TransportType::Usb => "USB",
        TransportType::Bluetooth => "Bluetooth",
    };
    let cloak = if cloaked { "Cloaked" } else { "Uncloaked" };
    let target = slot.map_or_else(|| "DS4".to_string(), |s| format!("P{}", s + 1));
    let power = match battery {
        Some((_, BatteryStatus::Full)) => " - Full".to_string(),
        Some((pct, BatteryStatus::Charging)) => format!(" - {pct}% (charging)"),
        Some((pct, _)) => format!(" - {pct}%"),
        None => String::new(),
    };
    format!("{model} ({link}) [{cloak} -> {target}]{power}")
}

// ---------------------------------------------------------------------------------------------
// Overlapped HID I/O
// ---------------------------------------------------------------------------------------------

enum Read {
    Data(usize),
    Timeout,
    Failed,
}

/// One overlapped read, waiting at most `wait`. The request is always reaped before returning, so
/// `buf` and the `OVERLAPPED` never outlive it.
fn read_report(hid: &HidDevice, event: &Event, buf: &mut [u8], wait: Duration) -> Read {
    let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
    ov.hEvent = event.raw();
    let mut n = 0u32;
    unsafe {
        if ReadFile(hid.raw(), buf.as_mut_ptr(), buf.len() as u32, &mut n, &mut ov) != 0 {
            return Read::Data(n as usize);
        }
        if GetLastError() != ERROR_IO_PENDING {
            return Read::Failed;
        }
        if !event.wait(wait) {
            CancelIoEx(hid.raw(), &ov);
        }
        if GetOverlappedResult(hid.raw(), &ov, &mut n, 1) != 0 {
            Read::Data(n as usize)
        } else if GetLastError() == ERROR_OPERATION_ABORTED {
            Read::Timeout
        } else {
            Read::Failed
        }
    }
}

/// Builds output reports into a buffer sized to the device's `OutputReportByteLength` (Windows
/// rejects writes of any other size) and writes them.
struct OutputWriter<'a> {
    hid: &'a HidDevice,
    event: Event,
    buf: Vec<u8>,
    transport: TransportType,
    seq: u8,
}

impl<'a> OutputWriter<'a> {
    fn new(hid: &'a HidDevice, transport: TransportType) -> Option<Self> {
        let native = if transport == TransportType::Usb { 48 } else { 78 };
        Some(Self { hid, event: Event::new(true)?, buf: vec![0; hid.output_len.max(native)], transport, seq: 0 })
    }

    fn send(&mut self, state: &DualSenseOutputState) {
        self.buf.fill(0);
        match self.transport {
            TransportType::Usb => {
                let report = state.build_usb_report();
                self.buf[..report.len()].copy_from_slice(&report);
            }
            TransportType::Bluetooth => {
                let report = state.build_bt_report(self.seq);
                self.seq = (self.seq + 1) & 0x0F;
                self.buf[..report.len()].copy_from_slice(&report);
            }
        }

        let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
        ov.hEvent = self.event.raw();
        let mut written = 0u32;
        unsafe {
            if WriteFile(self.hid.raw(), self.buf.as_ptr(), self.buf.len() as u32, &mut written, &mut ov) == 0
                && GetLastError() == ERROR_IO_PENDING
            {
                if !self.event.wait(Duration::from_millis(30)) {
                    CancelIoEx(self.hid.raw(), &ov);
                }
                GetOverlappedResult(self.hid.raw(), &ov, &mut written, 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_tolerates_missing_and_bad_fields() {
        let cfg: AppConfig = serde_json::from_str(r#"{"emulation_target":"DualShock4","deadzone":0.2}"#).unwrap();
        assert_eq!(cfg.emulation_target, EmulationTarget::DualShock4);
        assert!(cfg.auto_cloak_hidhide && cfg.auto_pause_for_remote_play);
        assert_eq!(cfg.github_repo, DEFAULT_GITHUB_REPO);

        let wild = AppConfig { deadzone: 7.0, ..Default::default() }.sanitized();
        assert_eq!(wild.deadzone, 0.5);
        let neg = AppConfig { deadzone: -1.0, ..Default::default() }.sanitized();
        assert_eq!(neg.deadzone, 0.0);
    }

    #[test]
    fn test_config_roundtrip() {
        let cfg = AppConfig { trigger_preset: TriggerPreset::WeaponClick, deadzone: 0.1, ..Default::default() };
        let back: AppConfig = serde_json::from_slice(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert_eq!(back, cfg);
    }
}
