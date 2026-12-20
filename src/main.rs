#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod controller_manager;
mod crc32;
mod driver_setup;
mod dualsense;
mod hidhide;
mod installer;
mod pnp;
mod remote_play;
mod theme;
mod tray;
mod updater;
mod vigem;
mod watchdog;
mod win;

use controller_manager::{spawn_controller_worker, SharedControllerState};
use hidhide::HidHideClient;
use std::ptr;
use vigem::VirtualController;
use win::{is_elevated, wide, Handle};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::Threading::CreateMutexW;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);

    // Crash watchdog companion process (`--watchdog <pid>`).
    if args.first().is_some_and(|a| a == "--watchdog") {
        if let Some(pid) = args.get(1).and_then(|p| p.parse().ok()) {
            watchdog::run_watchdog_wait(pid);
        }
        return;
    }

    // Update-check helper process (`--check-update <owner/repo>`), see `updater`.
    if args.first().is_some_and(|a| a == "--check-update") {
        std::process::exit(updater::run_check_update_cli(args.get(1).map_or("", String::as_str)));
    }

    // Command-line tools.
    if has("--status") {
        attach_console();
        print_status();
        return;
    }
    if has("--install-drivers") {
        attach_console();
        match driver_setup::install_missing_drivers() {
            Ok(msg) => println!("{msg}"),
            Err(err) => eprintln!("Driver installation error: {err}"),
        }
        return;
    }
    if has("--remote-play-on") || has("--remote-play-off") {
        attach_console();
        if !is_elevated() {
            eprintln!("Note: run this from an elevated terminal; changing drivers and services needs administrator rights.");
        }
        if has("--remote-play-on") {
            let res = remote_play::suspend_virtual_gamepads_for_remote_play();
            println!(
                "PS Remote Play mode ON: stopped_services={:?}, disabled_buses={:?}, reboot_required={}",
                res.stopped_services, res.disabled_bus_ids, res.reboot_required
            );
        } else {
            let enabled = remote_play::ensure_vigembus_enabled();
            remote_play::start_service_quiet("Parsec");
            println!("PS Remote Play mode OFF: vigembus_enabled={enabled}, Parsec start requested.");
        }
        return;
    }

    let silent = has("/S") || has("--silent");
    let uninstall = has("--uninstall");
    if !uninstall && installer::is_invoked_as_installer(&args) {
        installer::run_installer(silent);
        return;
    }

    // Already running: bring that window forward instead of elevating and starting a second copy.
    if !uninstall && tray::signal_running_instance(tray::CMD_SHOW).is_some() {
        return;
    }

    // Administrator rights let DSX-FOSS restart the DualSense's device node to evict handles held by
    // Steam or browsers, and pause ViGEmBus for PS Remote Play.
    if !has("--no-elevate") && !is_elevated() && relaunch_as_administrator(&args) {
        return;
    }

    if uninstall {
        installer::run_uninstaller(silent);
        return;
    }

    let Some(_instance) = acquire_single_instance() else {
        return;
    };

    watchdog::spawn_crash_watchdog();
    let shared = SharedControllerState::new();
    // Debug builds can run the window alone (`DSX_NO_WORKER=1`), leaving controllers and drivers untouched.
    let ui_only = cfg!(debug_assertions) && std::env::var_os("DSX_NO_WORKER").is_some();
    let worker = (!ui_only).then(|| spawn_controller_worker(shared.clone()));
    updater::spawn_background_update_check(shared.clone());

    tray::run_gui_and_tray_loop(shared.clone(), has("--minimized"));

    // The worker unplugs the virtual pad and releases HidHide before it returns.
    shared.shutdown();
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}

/// Holds the single-instance mutex for the life of the process. `None` if another instance runs;
/// an elevated instance's mutex is not even openable from a non-elevated one (`ERROR_ACCESS_DENIED`).
fn acquire_single_instance() -> Option<Handle> {
    let name = wide(r"Local\DSX_FOSS_SingleInstanceMutex");
    let handle = Handle::new(unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) });
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    handle.filter(|_| !already_exists)
}

fn attach_console() {
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

fn print_status() {
    let controllers = pnp::enumerate_dualsense_devices();
    println!("=== DSX-FOSS System Diagnostics ===");
    println!("HidHide Driver Present : {}", HidHideClient::is_present());
    println!("HidHide Cloaking Active: {}", HidHideClient::get_active().unwrap_or(false));
    println!("ViGEmBus Driver Present: {}", VirtualController::is_bus_present());
    println!("Physical DualSense Count: {}", controllers.len());
    for (i, c) in controllers.iter().enumerate() {
        println!(
            "  [{i}] Model={} Transport={:?} InstanceId={}",
            if c.is_edge { "DualSense Edge" } else { "DualSense" },
            c.transport_hint,
            c.instance_id
        );
    }
}

fn relaunch_as_administrator(args: &[String]) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let params: Vec<String> = std::iter::once("--no-elevate".to_string())
        .chain(args.iter().map(|a| format!("\"{}\"", a.replace('"', ""))))
        .collect();
    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            wide("runas").as_ptr(),
            wide(&exe.to_string_lossy()).as_ptr(),
            wide(&params.join(" ")).as_ptr(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    res as isize > 32
}
