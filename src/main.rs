#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod controller_manager;
pub mod crc32;
pub mod driver_setup;
pub mod dualsense;
pub mod hidhide;
pub mod installer;
pub mod pnp;
pub mod remote_play;
pub mod tray;
pub mod updater;
pub mod vigem;
pub mod watchdog;

use controller_manager::{spawn_controller_worker, SharedControllerState};
use hidhide::HidHideClient;
use pnp::enumerate_dualsense_devices;
use std::ptr;
use std::sync::atomic::Ordering;
use vigem::VirtualController;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::CreateMutexW;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // 1. Out-of-process Crash Watchdog Mode (`--watchdog <pid>`)
    if args.len() >= 3 && args[1] == "--watchdog" {
        if let Ok(parent_pid) = args[2].parse::<u32>() {
            watchdog::run_watchdog_wait(parent_pid);
        }
        return;
    }

    // 2. CLI Diagnostic Mode (`--status`)
    if args.iter().any(|a| a == "--status") {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        let hidhide_present = HidHideClient::is_present();
        let hidhide_active = HidHideClient::get_active().unwrap_or(false);
        let vigem_present = VirtualController::is_bus_present();
        let controllers = enumerate_dualsense_devices();

        println!("=== DSX-FOSS System Diagnostics ===");
        println!("HidHide Driver Present : {}", hidhide_present);
        println!("HidHide Cloaking Active: {}", hidhide_active);
        println!("ViGEmBus Driver Present: {}", vigem_present);
        println!("Physical DualSense Count: {}", controllers.len());
        for (i, c) in controllers.iter().enumerate() {
            println!(
                "  [{}] Model={} Transport={:?} InstanceId={}",
                i,
                if c.is_edge {
                    "DualSense Edge"
                } else {
                    "DualSense"
                },
                c.transport_hint,
                c.instance_id
            );
        }
        return;
    }

    // 3. CLI Driver Setup Mode (`--install-drivers`)
    if args.iter().any(|a| a == "--install-drivers") {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        match driver_setup::install_missing_drivers() {
            Ok(msg) => println!("{}", msg),
            Err(err) => eprintln!("Driver installation error: {}", err),
        }
        return;
    }

    // 3b. CLI PS Remote Play Toggle Modes (`--remote-play-on` / `--remote-play-off`)
    if args.iter().any(|a| a == "--remote-play-on") {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        let res = remote_play::suspend_virtual_gamepads_for_remote_play();
        println!(
            "PS Remote Play Mode ON: stopped_services={:?}, disabled_buses={:?}, reboot_required={}",
            res.stopped_services, res.disabled_bus_ids, res.reboot_required
        );
        return;
    }

    if args.iter().any(|a| a == "--remote-play-off") {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        let enabled = remote_play::ensure_vigembus_enabled();
        remote_play::start_service_quiet("Parsec");
        println!(
            "PS Remote Play Mode OFF: vigembus_enabled={}, Parsec start requested.",
            enabled
        );
        return;
    }

    // 4. Uninstaller Mode (`--uninstall`)
    if args.iter().any(|a| a == "--uninstall") {
        let silent = args.iter().any(|a| a == "/S" || a == "--silent");
        installer::run_uninstaller(silent);
        return;
    }

    // 5. Self-Contained Setup / Installer Mode (`--install`, `/S`, or `*-Setup.exe` filename)
    if installer::is_invoked_as_installer(&args) {
        let silent = args.iter().any(|a| a == "/S" || a == "--silent");
        installer::run_installer(silent);
        return;
    }

    // 6. Auto-Elevate to Administrator so PnP device restart (`DICS_PROPCHANGE` / `pnputil`)
    // can evict pre-existing handles held by Steam or browsers (`Gamepad Tester`).
    if !args.iter().any(|a| a == "--no-elevate") && !is_current_process_elevated() {
        if relaunch_as_administrator(&args) {
            return;
        }
    }

    // 7. Single-Instance Guard (Prevents spawning duplicate virtual controllers)
    let mut mutex_name: Vec<u16> = "Local\\DSX_FOSS_SingleInstanceMutex".encode_utf16().collect();
    mutex_name.push(0);
    let h_mutex = unsafe { CreateMutexW(ptr::null(), 1, mutex_name.as_ptr()) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }

    // 8. Spawn Out-of-Process Crash Watchdog (Guarantees HidHide uncloaks if process is killed)
    watchdog::spawn_crash_watchdog();

    // 9. Start High-Priority Controller & Driver Worker Thread + Non-Blocking Update Check
    let shared_state = SharedControllerState::new();
    let worker_handle = spawn_controller_worker(shared_state.clone());

    // 10. Run Native Win32 Minimal GUI & System Tray Loop
    let start_minimized = args.iter().any(|a| a == "--minimized");
    tray::run_gui_and_tray_loop(shared_state.clone(), start_minimized);

    // 11. Clean Shutdown
    shared_state.running.store(false, Ordering::Relaxed);
    let _ = worker_handle.join();
    let _ = HidHideClient::set_active(false);

    if !h_mutex.is_null() {
        unsafe {
            CloseHandle(h_mutex);
        }
    }
}

fn is_current_process_elevated() -> bool {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

fn relaunch_as_administrator(args: &[String]) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut verb: Vec<u16> = "runas".encode_utf16().collect();
    verb.push(0);
    let mut file: Vec<u16> = exe.to_string_lossy().encode_utf16().collect();
    file.push(0);

    let mut pass_args = vec!["--no-elevate".to_string()];
    for a in args.iter().skip(1) {
        pass_args.push(format!("\"{}\"", a));
    }
    let mut params: Vec<u16> = pass_args.join(" ").encode_utf16().collect();
    params.push(0);

    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    (res as isize) > 32
}
