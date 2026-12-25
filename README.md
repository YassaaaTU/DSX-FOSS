# DSX-FOSS — DualSense Controller Manager for Windows 11

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform: Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6)](https://github.com/YassaaaTU/DSX-FOSS)
[![Language: Pure Rust](https://img.shields.io/badge/Built%20With-Pure%20Rust-DEA584)](Cargo.toml)

**DSX-FOSS** is a lightweight (~575 KB, ~2 MB of private memory while running), 100% offline-capable, open-source Sony **DualSense (`054C:0CE6`)** and **DualSense Edge (`054C:0DF2`)** controller mapper and virtual gamepad emulator for Windows 10 & 11.

<p align="center">
  <img src="assets/screenshot-dark.png" width="49%" alt="DSX-FOSS Dark Mode">
  <img src="assets/screenshot-light.png" width="49%" alt="DSX-FOSS Light Mode">
</p>

---

## Why DSX-FOSS? (Motivation)

Playing PC games with a Sony DualSense controller on Windows often suffers from four major frustrations:

1. **Launcher & Online Dependencies:** Commercial controller utilities on Steam require the Steam client and/or an internet check just to launch, and older open-source mappers (`DS4Windows`, legacy `DualSenseX`) require heavy `.NET` runtimes and frequently break after Windows updates.
2. **The "Double Controller / Double Input" Bug:** Games see *both* the physical USB/Bluetooth DualSense *and* the emulated Xbox 360 / DualShock 4 controller at the same time—causing menu skips, double button presses, or Player 1 being hijacked by an unmapped device.
3. **Steam Input Hijacking:** HidHide only stops apps from *opening* a controller. When Steam starts before your mapper, `steam.exe` already has the DualSense open and keeps reading it until the controller is unplugged and replugged.
4. **Stick Drift & Couch Co-Op Slot Collisions:** Aging DualSense potentiometers exhibit micro-drift near center, and remote Couch Co-Op guests connecting over **Parsec** can steal XInput Slot 0 (Player 1) if the host controller briefly disconnects.

**DSX-FOSS solves all of these in a single, zero-dependency ~575 KB native Rust executable:**
- **100% Offline & Standalone:** Statically linked (`+crt-static`). No Steam, no internet requirement, no `.NET`, and no `VCRedist` needed.
- **Zero Double-Input (Automatic HidHide Cloaking):** Talks directly to `\\.\HidHide` via kernel IOCTLs, automatically cloaking your physical DualSense and whitelisting only `dsx-foss.exe`.
- **Automatic Steam Eviction:** If another app has the DualSense open from before it was hidden, DSX-FOSS restarts the device, which makes most apps let go. For one that doesn't, such as Steam, it unplugs the controller and plugs it back in, in software. Over Bluetooth that isn't possible, so it tells you to restart the app instead.
- **Out-of-Process Crash Watchdog:** A dedicated lightweight watchdog (`dsx-foss.exe --watchdog <pid>`) waits on the main process kernel handle and guarantees HidHide cloaking is disabled if the app ever crashes or is killed via Task Manager.
- **Built-In Radial Stick Anti-Drift:** True circular deadzone with smooth rescaling (`0%`, `3%`, `5% Default`, `8%`, `12%`, `15%`) that eliminates potentiometer stick drift without creating axial cross-snapping.
- **Parsec Couch Co-Op Slot Pinning:** Pins the host's virtual Xbox 360 / DS4 controller on `ViGEmBus` Slot 0 (Player 1) and explicitly filters out remote Parsec/ViGEm virtual devices (`VID_045E&PID_028E`, `VID_054C&PID_05C4`) so remote friends always land cleanly on Player 2–4.

---

## Features at a Glance

- **Controllers Supported:** Sony DualSense (`054C:0CE6`) & DualSense Edge (`054C:0DF2`) over **USB** and **Bluetooth** (automatic Feature Report `0x05` handshake and IEEE 802.3 CRC-32 signing).
- **Emulation Targets (`\\.\ViGEmBus`):**
  - **Xbox 360 (`XUSB`)** — Universal compatibility across 99% of PC games, with full rumble feedback.
  - **DualShock 4 (`DS4 v1`)** — Native PlayStation button prompts, lightbar, and touchpad click support.
- **Adaptive Trigger Presets:** `Off (Linear)`, `Rigid / Heavy Resistance`, `Weapon Click (FPS)`, and `GameCube Click`.
- **Bluetooth Power Control:** Turn a Bluetooth DualSense off from the window, the tray menu, or by holding **PS + Options** for 2 seconds, without turning off the PC's Bluetooth. Optionally turns the controller off after 5–60 minutes without input.
- **Rumble & Lightbar:** Rumble strength (Off–100%) and lightbar color presets, a battery-level color, or off. In DualShock 4 mode, games can still set their own lightbar color.
- **Low Battery Notification:** A Windows notification when a wireless controller drops to 15% (respects Do Not Disturb).
- **Self-Contained Setup & Driver Provisioning:** Checks for **Nefarius ViGEmBus** and **Nefarius HidHide** on startup and installs them automatically from a local `./drivers` folder (offline) or directly from official Nefarius GitHub releases. Installers must carry a valid Nefarius Authenticode signature or they are refused.
- **Automatic PS Remote Play Coexistence:** Detects `RemotePlay.exe` launching, cleanly releases `ViGEmBus` handles (including `Parsec` / `Nefarius VirtualPad Driver Service`), temporarily pauses virtual gamepad buses and uncloaks the DualSense so Sony's app doesn't crash, and restores everything automatically when PS Remote Play exits.
- **Non-Intrusive Update Notification:** Checks GitHub Releases once, a few seconds after launch, from a short-lived helper process (silently skipped when offline), and lights up a button in the GUI when a newer release is available.
- **Native Windows 11 Look:** Plain Win32 (no web view, no GPU framework), following the system light/dark mode, accent color and high-contrast themes live, with full keyboard navigation. Closing or minimizing the window keeps DSX-FOSS running in the tray (Quit is in the tray menu); the "Minimize and close to tray" setting turns this off.
- **Start with Windows (no UAC prompt):** Autostart is a Task Scheduler sign-in task with highest privileges, so the elevated app starts silently in the tray instead of prompting at every sign-in.

---

## Installation & Quick Start

### Option 1: Shareable Installer (`DSX-FOSS-v1.0.0-Setup.exe`)
1. Download **`DSX-FOSS-v1.0.0-Setup.exe`** from [GitHub Releases](../../releases) (or run `dsx-foss.exe --install`).
2. Run **`DSX-FOSS-v1.0.0-Setup.exe`**. It will:
   - Install DSX-FOSS to `%LOCALAPPDATA%\Programs\DSX-FOSS\dsx-foss.exe`.
   - Create **Start Menu** and **Desktop** shortcuts.
   - Register an uninstaller in **Windows Installed Apps (Add or Remove Programs)**.
   - Verify (and offer to install) the **ViGEmBus** and **HidHide** drivers if missing.
   - Launch DSX-FOSS automatically.

### Option 2: Single-File Portable (`dsx-foss.exe`)
1. Download **`dsx-foss.exe`** and place it in any folder.
2. Double-click **`dsx-foss.exe`**. Settings are saved in `%LOCALAPPDATA%\DSX-FOSS\config.json`.
3. *(Optional Air-Gapped / Offline Driver Bundle)*: Place the official Nefarius installers (for example `ViGEmBus_1.22.0_x64_x86_arm64.exe` and `HidHide_1.5.230_x64.exe`; any `ViGEmBus*.exe` / `HidHide*.exe` works) inside a `./drivers/` subfolder next to `dsx-foss.exe` for 100% offline driver installation on brand-new PCs.

---

## Command-Line Flags

| Flag | Description |
| :--- | :--- |
| *(none)* | Launches the DSX-FOSS Control Window and System Tray icon |
| `--minimized` | Starts DSX-FOSS minimized directly to the Windows System Tray |
| `--no-elevate` | Skips the automatic administrator relaunch (Steam eviction and PS Remote Play mode then need an elevated start) |
| `--install` | Runs the interactive Setup Wizard (installs app, shortcuts, uninstaller, and missing drivers) |
| `--install /S` | Silent unattended installation (compatible with WinGet / deployment scripts) |
| `--uninstall` | Cleanly stops DSX-FOSS, uncloaks all controllers, and removes shortcuts & files |
| `--install-drivers` | Checks and installs missing `ViGEmBus` and `HidHide` drivers |
| `--remote-play-on` | Uncloaks DualSense, stops handle holders, and pauses `ViGEmBus` for PS Remote Play |
| `--remote-play-off` | Re-enables `ViGEmBus` and restarts `Parsec` after PS Remote Play |
| `--status` | Prints live driver and connected DualSense diagnostics to the console |

---

## Building from Source

### Prerequisites
- Windows 10 or Windows 11 (x64)
- [rustup](https://rustup.rs/), which installs the Rust version pinned in `rust-toolchain.toml`, and MSVC Build Tools with the Windows 10/11 SDK

### Build Commands
```powershell
# Run all unit and driver protocol tests
cargo test

# Build optimized ~575 KB static release binary
cargo build --release

# Produce the shareable Setup executable (the remap keeps your user folder's path out of it)
cargo build --release --config "target.x86_64-pc-windows-msvc.rustflags=['--remap-path-prefix=$env:USERPROFILE=~']"
Copy-Item target\release\dsx-foss.exe target\release\DSX-FOSS-v1.0.0-Setup.exe
```

---

## Windows SmartScreen & Free Binary Trustworthiness

DSX-FOSS isn't code-signed, so SmartScreen may warn about a new release until it builds reputation:
1. **GitHub Cryptographic Build Provenance:** Every release is built from its tag by [`.github/workflows/release.yml`](.github/workflows/release.yml), which publishes a `SHA256SUMS.txt` and a Sigstore-signed provenance attestation for every file. Anyone can verify that a download was built from this repository by GitHub Actions:
   ```powershell
   gh attestation verify DSX-FOSS-v1.0.0-Setup.exe --repo YassaaaTU/DSX-FOSS
   ```
2. **Free Microsoft Defender SmartScreen Reputation (Maintainers):** After publishing a new GitHub Release, submit `DSX-FOSS-vX.Y.Z-Setup.exe` and `dsx-foss.exe` through the free [Microsoft Security Intelligence File Submission Portal](https://www.microsoft.com/en-us/wdsi/filesubmission) (select *Software developer* -> *Incorrectly detected as PUA / SmartScreen*). Microsoft typically whitelists the SHA-256 hash globally within 24–48 hours at zero cost.

---

## Automatic Update Tracking

By default, DSX-FOSS checks GitHub Releases for [`YassaaaTU/DSX-FOSS`](https://github.com/YassaaaTU/DSX-FOSS) (configured via `DEFAULT_GITHUB_REPO` in [`src/updater.rs`](src/updater.rs), or overridden via `"github_repo"` in `%LOCALAPPDATA%\DSX-FOSS\config.json`):
```json
{
  "github_repo": "YassaaaTU/DSX-FOSS"
}
```

---

## Author & License

Created by **Yasir Jumaah** ([@YassaaaTU](https://github.com/YassaaaTU) / **DeceasedGhost** / **Yassaaa** / **Anabolikaaa**).

Released under the [MIT License](LICENSE). Free for personal, commercial, and open-source use without restriction.
