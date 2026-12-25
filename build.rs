//! Embeds the application icon (`assets/icon.ico`), the version resource and the Windows application
//! manifest (Common Controls v6 visual styles, per-monitor-v2 DPI awareness, segment heap, `asInvoker`)
//! into `dsx-foss.exe` through the Windows SDK resource compiler.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    // Load what the long-running app doesn't need on first use: WinHTTP with its TLS stack (update-check
    // helper, driver downloads) and comctl32 (Setup's dialogs).
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:winhttp.dll");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:comctl32.dll");
        println!("cargo:rustc-link-lib=delayimp");
        // Load DLLs from System32 only (LOAD_LIBRARY_SEARCH_SYSTEM32). Windows would look next to the program
        // first, so one planted in the Downloads folder could run in Setup, as administrator.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let [major, minor, patch] = semver_parts(&version);

    let manifest_path = out_dir.join("app.manifest");
    fs::write(
        &manifest_path,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <assemblyIdentity version="{major}.{minor}.{patch}.0" processorArchitecture="*" name="DSX.FOSS" type="win32"/>
  <description>DSX-FOSS DualSense Controller Manager</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application><supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/></application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#
        ),
    )
    .expect("failed to write app.manifest");

    // Resource ID 1: application / tray icon. Resource ID 1 of type 24 (RT_MANIFEST): the manifest.
    // VERSIONINFO: the name and version Explorer, Task Manager and the notification settings show.
    let escape = |p: &Path| p.to_string_lossy().replace('\\', "\\\\");
    let rc_path = out_dir.join("app.rc");
    let res_path = out_dir.join("app.res");
    fs::write(
        &rc_path,
        format!(
            r#"1 ICON "{icon}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "DSX-FOSS"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "dsx-foss"
      VALUE "OriginalFilename", "dsx-foss.exe"
      VALUE "ProductName", "DSX-FOSS"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
            icon = escape(&manifest_dir.join("assets").join("icon.ico")),
            manifest = escape(&manifest_path),
        ),
    )
    .expect("failed to write app.rc");

    let Some(rc_exe) = find_windows_sdk_rc() else {
        println!("cargo:warning=rc.exe (Windows SDK) not found: building without icon, visual styles and DPI manifest");
        return;
    };
    let compiled = Command::new(rc_exe)
        .args(["/nologo", "/fo", &res_path.to_string_lossy(), &rc_path.to_string_lossy()])
        .status()
        .is_ok_and(|s| s.success());
    if compiled && res_path.exists() {
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    } else {
        println!("cargo:warning=rc.exe failed: building without icon, visual styles and DPI manifest");
    }
}

fn semver_parts(version: &str) -> [u32; 3] {
    let mut parts = version.split(['.', '-']).map(|p| p.parse().unwrap_or(0));
    [parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0)]
}

/// Newest `rc.exe` from an installed Windows 10/11 SDK.
fn find_windows_sdk_rc() -> Option<PathBuf> {
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    fs::read_dir(kits_root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path().join("x64").join("rc.exe")))
        .filter(|rc| rc.exists())
        .max()
}
