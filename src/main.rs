#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod controller_manager;
mod controls;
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
use vigem::BusState;
use win::{is_elevated, wide, Handle};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::LibraryLoader::{SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows_sys::Win32::System::Threading::CreateMutexW;

fn main() {
    // DLLs come from System32 only, never from this program's folder. build.rs does the same for the ones
    // that Windows loads before this line.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };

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
            Ok(restart) => println!("The drivers are installed.{}", if restart { " Restart Windows to finish." } else { "" }),
            Err(err) => eprintln!("Driver installation error: {err}"),
        }
        return;
    }
    if has("--remote-play-on") || has("--remote-play-off") {
        attach_console();
        if !is_elevated() {
            eprintln!("Run this from a terminal opened as administrator: it changes drivers and services.");
        } else if has("--remote-play-off") {
            remote_play::resume();
            println!("PS Remote Play mode is off.");
        } else if remote_play::pause() {
            println!("PS Remote Play mode is on.");
        } else {
            eprintln!("A game or another app is using ViGEmBus. Close it and try again.");
        }
        return;
    }

    let uninstall = has("--uninstall");
    let install = !uninstall && installer::is_invoked_as_installer(&args);

    // Already running: bring that window forward instead of elevating and starting a second copy.
    if !install && !uninstall && tray::signal_running_instance(tray::CMD_SHOW).is_some() {
        return;
    }

    // Administrator rights let Setup write to Program Files, and DSX-FOSS make Steam and other apps let go
    // of the DualSense and pause ViGEmBus for PS Remote Play.
    if !has("--no-elevate") && !is_elevated() && relaunch_as_administrator(&args) {
        return;
    }

    if install || uninstall {
        let silent = has("/S") || has("--silent");
        // Not elevated here: the UAC prompt was declined.
        let done = is_elevated()
            && if install { installer::run_installer(silent) } else { installer::run_uninstaller(silent) };
        std::process::exit(i32::from(!done));
    }

    let Some(_instance) = acquire_single_instance() else {
        return;
    };

    watchdog::spawn_crash_watchdog();
    let shared = SharedControllerState::new();
    // Debug builds can run the window alone (`DSX_NO_WORKER=1`), leaving controllers and drivers untouched.
    let ui_only = cfg!(debug_assertions) && std::env::var_os("DSX_NO_WORKER").is_some();
    // Before the window checks the drivers: switch on what a crash or an older version left off.
    if !ui_only && !remote_play::is_remote_play_running() {
        remote_play::resume();
    }
    let worker = (!ui_only).then(|| spawn_controller_worker(shared.clone()));
    updater::spawn_background_update_check(shared.clone());

    tray::run_gui_and_tray_loop(shared.clone(), has("--minimized"), worker);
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
    println!("DSX-FOSS {}", updater::CURRENT_VERSION);
    println!("ViGEmBus: {:?}", BusState::check());
    println!("HidHide: {}", match (HidHideClient::is_present(), HidHideClient::get_active()) {
        (false, _) => "Missing",
        (true, Ok(true)) => "Ready, hiding devices",
        (true, _) => "Ready",
    });
    let controllers = pnp::enumerate_dualsense_devices();
    println!("Controllers: {}", controllers.len());
    for c in controllers {
        println!("  {} ({:?}) {}", if c.is_edge { "DualSense Edge" } else { "DualSense" }, c.transport_hint, c.instance_id);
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
