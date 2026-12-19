//! Build script that programmatically generates `assets/icon.ico` (a custom DualSense
//! vector-rendered multi-resolution Windows icon) and embeds both the icon and the
//! Windows 11 Common Controls v6 + High-DPI manifest into `dsx-foss.exe`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let assets_dir = manifest_dir.join("assets");
    let _ = fs::create_dir_all(&assets_dir);

    let ico_path = assets_dir.join("icon.ico");
    generate_dualsense_ico(&ico_path);

    let manifest_path = out_dir.join("app.manifest");
    fs::write(
        &manifest_path,
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <assemblyIdentity version="0.1.0.0" processorArchitecture="*" name="DSX.FOSS" type="win32"/>
  <description>DSX-FOSS DualSense Controller Mapper</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#,
    )
    .expect("Failed to write app.manifest");

    let rc_path = out_dir.join("app.rc");
    let res_path = out_dir.join("app.res");
    let ico_escaped = ico_path.to_string_lossy().replace('\\', "\\\\");
    let manifest_escaped = manifest_path.to_string_lossy().replace('\\', "\\\\");

    // Resource ID 1 = Main Application & Tray Icon
    // Resource ID 1 (RT_MANIFEST = 24) = Application Manifest
    let rc_content = format!(
        "1 ICON \"{}\"\n1 24 \"{}\"\n",
        ico_escaped, manifest_escaped
    );
    fs::write(&rc_path, rc_content).expect("Failed to write app.rc");

    if let Some(rc_exe) = find_windows_sdk_rc() {
        let status = Command::new(rc_exe)
            .args([
                "/nologo",
                "/fo",
                &res_path.to_string_lossy(),
                &rc_path.to_string_lossy(),
            ])
            .status();
        if let Ok(st) = status {
            if st.success() && res_path.exists() {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            }
        }
    }
}

fn find_windows_sdk_rc() -> Option<PathBuf> {
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(kits_root) {
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("x64").join("rc.exe").exists())
            .collect();
        versions.sort();
        if let Some(latest) = versions.pop() {
            return Some(latest.join("x64").join("rc.exe"));
        }
    }
    None
}

/// Renders a crisp anti-aliased multi-resolution DualSense controller icon (`16x16`, `32x32`, `48x48`, `64x64`).
fn generate_dualsense_ico(path: &Path) {
    let sizes = [16u32, 32, 48, 64];
    let mut images: Vec<Vec<u8>> = Vec::new();

    for &sz in &sizes {
        images.push(render_icon_bmp_dib(sz));
    }

    let mut ico = Vec::new();
    // ICONDIR header
    ico.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // Type = 1 (ICON)
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());

    let mut offset = 6 + (sizes.len() as u32) * 16;
    for (i, &sz) in sizes.iter().enumerate() {
        let data_len = images[i].len() as u32;
        ico.push(if sz >= 256 { 0 } else { sz as u8 }); // Width
        ico.push(if sz >= 256 { 0 } else { sz as u8 }); // Height
        ico.push(0); // Palette count
        ico.push(0); // Reserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // Color planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // Bits per pixel (32-bit BGRA)
        ico.extend_from_slice(&data_len.to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += data_len;
    }

    for img in images {
        ico.extend_from_slice(&img);
    }

    let _ = fs::write(path, ico);
}

/// Renders a single 32-bit BGRA DIB bitmap for an ICO entry using SDF (Signed Distance Field) geometry.
fn render_icon_bmp_dib(size: u32) -> Vec<u8> {
    let mut dib = Vec::new();
    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(size as i32).to_le_bytes());
    dib.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // Height * 2 (XOR + AND mask)
    dib.extend_from_slice(&1u16.to_le_bytes()); // Planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // 32 bpp
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    let xor_bytes = size * size * 4;
    let and_row_stride = ((size + 31) / 32) * 4;
    let and_bytes = and_row_stride * size;
    dib.extend_from_slice(&(xor_bytes + and_bytes).to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    let s = size as f32;
    // Bottom-up rows for BMP DIB
    for y_inv in 0..size {
        let y = (size - 1 - y_inv) as f32;
        for x_i in 0..size {
            let x = x_i as f32;
            // Normalized coordinates [-1.0, 1.0]
            let u = (x + 0.5) / s * 2.0 - 1.0;
            let v = (y + 0.5) / s * 2.0 - 1.0;

            let (r, g, b, a) = sample_dualsense_icon(u, v);
            dib.push(b);
            dib.push(g);
            dib.push(r);
            dib.push(a);
        }
    }

    // AND mask (all 0s since 32-bit alpha channel handles transparency)
    dib.resize(dib.len() + (and_bytes as usize), 0);
    dib
}

fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let out_dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

fn sd_capsule(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, r: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt() - r
}

fn sample_dualsense_icon(u: f32, v: f32) -> (u8, u8, u8, u8) {
    // 1. Outer squircle badge
    let d_badge = sd_rounded_box(u, v, 0.90, 0.90, 0.36);
    if d_badge > 0.06 {
        return (0, 0, 0, 0);
    }
    let badge_alpha = ((0.06 - d_badge) / 0.08).clamp(0.0, 1.0);

    // Rich dark midnight-blue gradient background with glowing cyan/cobalt border
    let mut r = 16.0 + (1.0 - v) * 8.0;
    let mut g = 24.0 + (1.0 - v) * 14.0;
    let mut b = 44.0 + (1.0 - v) * 28.0;

    // Subtle neon blue rim light around squircle border
    let rim = (1.0 - (d_badge + 0.04).abs() * 14.0).clamp(0.0, 1.0);
    r += rim * 10.0;
    g += rim * 130.0;
    b += rim * 230.0;

    // 2. DualSense Controller Silhouette (Center bridge + Left & Right angled grips)
    let d_bridge = sd_rounded_box(u, v + 0.06, 0.42, 0.22, 0.12);
    let d_left_grip = sd_capsule(u, v, -0.34, -0.10, -0.52, 0.44, 0.19);
    let d_right_grip = sd_capsule(u, v, 0.34, -0.10, 0.52, 0.44, 0.19);
    let d_pad_body = d_bridge.min(d_left_grip).min(d_right_grip);

    if d_pad_body < 0.04 {
        let cov = ((0.04 - d_pad_body) / 0.06).clamp(0.0, 1.0);
        // DualSense Ice-White / Silver shell
        let mut cr = 238.0 - v * 18.0;
        let mut cg = 244.0 - v * 15.0;
        let mut cb = 255.0;

        // Lower black grip accent + analog stick domes
        let d_left_stick = ((u + 0.21).powi(2) + (v - 0.08).powi(2)).sqrt() - 0.11;
        let d_right_stick = ((u - 0.21).powi(2) + (v - 0.08).powi(2)).sqrt() - 0.11;
        let d_inner_lower = sd_rounded_box(u, v - 0.18, 0.28, 0.14, 0.08);
        let d_dark_zone = d_left_stick.min(d_right_stick).min(d_inner_lower);

        if d_dark_zone < 0.02 {
            let dcov = ((0.02 - d_dark_zone) / 0.05).clamp(0.0, 1.0);
            cr = cr * (1.0 - dcov) + 22.0 * dcov;
            cg = cg * (1.0 - dcov) + 28.0 * dcov;
            cb = cb * (1.0 - dcov) + 42.0 * dcov;
        }

        // Glowing PlayStation Cyan/Blue Lightbar slit along touchpad edge
        let d_lightbar_l = sd_capsule(u, v, -0.25, -0.24, -0.18, -0.02, 0.032);
        let d_lightbar_r = sd_capsule(u, v, 0.25, -0.24, 0.18, -0.02, 0.032);
        let d_lightbar_top = sd_capsule(u, v, -0.22, -0.25, 0.22, -0.25, 0.028);
        let d_lightbar = d_lightbar_l.min(d_lightbar_r).min(d_lightbar_top);
        if d_lightbar < 0.03 {
            let lcov = ((0.03 - d_lightbar) / 0.05).clamp(0.0, 1.0);
            cr = cr * (1.0 - lcov) + 0.0 * lcov;
            cg = cg * (1.0 - lcov) + 195.0 * lcov;
            cb = cb * (1.0 - lcov) + 255.0 * lcov;
        }

        r = r * (1.0 - cov) + cr * cov;
        g = g * (1.0 - cov) + cg * cov;
        b = b * (1.0 - cov) + cb * cov;
    }

    (
        r.clamp(0.0, 255.0) as u8,
        g.clamp(0.0, 255.0) as u8,
        b.clamp(0.0, 255.0) as u8,
        (badge_alpha * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}
