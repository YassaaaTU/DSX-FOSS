# DSX-FOSS — DualSense Controller Manager for Windows 11

[![CI](https://github.com/YassaaaTU/DSX-FOSS/actions/workflows/ci.yml/badge.svg)](https://github.com/YassaaaTU/DSX-FOSS/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform: Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6)](https://github.com/YassaaaTU/DSX-FOSS/releases/latest)
[![Language: Pure Rust](https://img.shields.io/badge/Built%20With-Pure%20Rust-DEA584)](Cargo.toml)

**DSX-FOSS** lets you play PC games with a Sony **DualSense** or **DualSense Edge** (Edge was not tested, I only have the normal DualSense controller). It turns the controller into a virtual Xbox 360 or DualShock 4 controller and hides the real one, so that games see exactly one. It's a single native program of ~580 KB that needs ~3 MB of memory in the tray, and it works without Steam, an account or an internet connection.

<p align="center">
  <img src="assets/screenshot-dark.png" width="49%" alt="The DSX-FOSS window in dark mode">
  <img src="assets/screenshot-light.png" width="49%" alt="The DSX-FOSS window in light mode">
</p>

---

>[!WARNING]
> This project was built with the help of AI agents as a development tool because the Rust language is new to me. I have reviewed and tested the code, but if you find a bug, please report it on GitHub.
> 
> If this is not acceptable to you, please consider using [DSX](https://dualsensex.com/) instead as this was inspired by tools like DSX and DS4Windows.

> [!NOTE]
> This is a free and open-source project. If you find it useful, please consider supporting it by giving it a star on GitHub.

## Why DSX-FOSS?

Using a DualSense on Windows often comes with one of these problems:

1. **Heavy or online-only tools:** Many controller tools need the Steam client, an internet check or a .NET runtime.
2. **Double controllers:** Games see both the real DualSense *and* the emulated controller, so menus skip, buttons press twice, or Player 1 is the wrong one.
3. **Steam holds on to the controller:** HidHide only stops apps from *opening* a controller. If Steam started first, it already has the DualSense open and keeps reading it until you unplug the controller.
4. **Stick drift and stolen player slots:** Worn sticks drift near the center, and remote **Parsec** guests can take the Player 1 slot when your controller disconnects for a moment.

DSX-FOSS takes care of all four.

---

## Features

- **Controllers:** DualSense (`054C:0CE6`) and DualSense Edge (`054C:0DF2`), over USB and Bluetooth.
- **Emulation:** An **Xbox 360** controller, which nearly every game supports, or a **DualShock 4** with PlayStation button prompts, gyro and touchpad click. Both with rumble.
- **One controller in games:** HidHide hides the real controller from every app except DSX-FOSS. If DSX-FOSS crashes or gets killed, a small watchdog process makes the controller visible again.
- **Makes Steam let go:** If another app opened the controller before it was hidden, DSX-FOSS restarts the device, which makes most apps let go. For one that doesn't, such as Steam, it unplugs the controller and plugs it back in, in software. Over Bluetooth that isn't possible, so it tells you to restart the app instead.
- **No stick drift:** A radial deadzone from 0 to 15% (5% by default) that rescales smoothly, without snapping to the axes.
- **Adaptive triggers, rumble and lightbar:** Trigger presets (rigid, weapon click, GameCube click), rumble strength, and a lightbar in a color you choose, showing the battery level, or off.
- **Bluetooth power:** Turn the controller off from the window or the tray menu, by holding **PS + Options** for 2 seconds, or automatically after 5 to 60 minutes without input. A notification tells you when its battery drops to 15%.
- **Parsec co-op:** Your controller keeps the Player 1 slot, and the virtual controllers of remote guests are left alone, so they join as players 2 to 4.
- **PS Remote Play:** Sony's app closes itself while virtual controller drivers run. DSX-FOSS pauses them when PS Remote Play starts and brings everything back when it closes.
- **Native Windows 11 look:** Plain Win32 with the Mica backdrop, no web view and no UI framework. It follows your light or dark mode, accent color, contrast theme and animation setting, and works with the keyboard and screen readers.
- **Starts with Windows:** Silently in the tray, without a UAC prompt at every sign-in.

---

## Installation

Get the files from the [latest release](https://github.com/YassaaaTU/DSX-FOSS/releases/latest):

- **Setup (recommended):** Run `DSX-FOSS-v1.0.1-Setup.exe`. It installs DSX-FOSS in `C:\Program Files`, adds shortcuts and an entry in Windows' *Installed apps*, and installs the two drivers it needs if they're missing: [ViGEmBus](https://github.com/nefarius/ViGEmBus) and [HidHide](https://github.com/nefarius/HidHide).
- **Portable:** Put `dsx-foss.exe` in any folder and run it. If a driver is missing, the window offers to install it.
- **On a PC without internet:** Put the official driver installers (`ViGEmBus*.exe` and `HidHide*.exe`) in a folder named `drivers` next to Setup or `dsx-foss.exe`. They're used instead of a download.

Closing the window keeps DSX-FOSS running in the tray; to quit, right-click its tray icon. Settings are saved in `%LOCALAPPDATA%\DSX-FOSS\config.json`.

### Is the download safe?

DSX-FOSS isn't code-signed, so Windows SmartScreen may warn about a new release. You don't have to take our word for it:

- **Built in public:** GitHub Actions builds every release from its tag with [`release.yml`](.github/workflows/release.yml) and attaches checksums and a signed proof of origin. With the [GitHub CLI](https://cli.github.com/), you can check that a file really comes from this repository:
  ```powershell
  gh attestation verify DSX-FOSS-v1.0.1-Setup.exe --repo YassaaaTU/DSX-FOSS
  ```
- **Drivers:** Driver installers run only if they carry a valid signature from their maker, Nefarius.
- **Administrator rights:** DSX-FOSS asks for them because it can't restart a controller or pause a driver without them. Setup puts it where no other program can replace it without those rights; a portable copy doesn't have that protection.
- **Privacy:** It collects nothing. It only goes online to download a missing driver and, once after each start, to ask GitHub for the latest release. To turn that check off, set `"github_repo"` to `""` in `config.json`.

---

## Command Line

| Option | What it does |
| :--- | :--- |
| *(none)* | Opens the window, or shows it if DSX-FOSS is already running |
| `--minimized` | Starts in the tray |
| `--no-elevate` | Doesn't ask for administrator rights; making Steam let go and pausing for PS Remote Play don't work then |
| `--status` | Prints the version, the state of both drivers and the connected controllers |
| `--install-drivers` | Installs ViGEmBus and HidHide if they're missing |
| `--remote-play-on`, `--remote-play-off` | Pauses the virtual controller drivers for PS Remote Play and brings them back; needs a terminal opened as administrator |
| `--install`, `--uninstall` | Installs or removes DSX-FOSS, like Setup and *Installed apps*; add `/S` to do it without questions |

---

## Building from Source

You need Windows 10 or 11 (x64), [rustup](https://rustup.rs/), which installs the Rust version pinned in `rust-toolchain.toml`, and the MSVC Build Tools with the Windows SDK.

```powershell
cargo test
cargo build --release
```

Setup is the same program under another name. To share a build of your own, keep the path of your user folder out of it:

```powershell
cargo build --release --config "target.x86_64-pc-windows-msvc.rustflags=['--remap-path-prefix=$env:USERPROFILE=~']"
Copy-Item target\release\dsx-foss.exe target\release\DSX-FOSS-v1.0.1-Setup.exe
```

---

## Author & License

Created by **Yasir Jumaah** ([@YassaaaTU](https://github.com/YassaaaTU) / **DeceasedGhost** / **Yassaaa** / **Anabolikaaa**), and released under the [MIT License](LICENSE).

DSX-FOSS relies on [ViGEmBus](https://github.com/nefarius/ViGEmBus) and [HidHide](https://github.com/nefarius/HidHide) by Nefarius. It isn't affiliated with Sony, Microsoft, Valve, Parsec or the makers of DSX; all product names belong to their owners.
