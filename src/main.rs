#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod drivers;
mod model;
mod tray;
mod updater;
mod win_mouse;
mod worker;

use std::fs;
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily, IconData, ViewportBuilder};

pub const WINDOW_TITLE: &str = "Mouse Lite — 轻量无线鼠标控制台";

fn run_probe() -> i32 {
    let scan = drivers::scan_all_devices();
    if scan.devices.is_empty() && scan.denied.is_empty() {
        eprintln!("No compatible Razer or Corsair HID mouse/receiver found.");
        return 1;
    }

    for denied in &scan.denied {
        println!(
            "[DENIED] {} {} (PID 0x{:04X}) — access denied (Win32 error 5). Run as Administrator to control it.",
            denied.brand.display_name(),
            denied.name,
            denied.pid
        );
    }

    let mut had_error = false;
    for found in &scan.devices {
        let summary = found.summary();
        println!(
            "Found: [{}] {} (VID 0x{:04X} PID 0x{:04X})",
            summary.brand.display_name(),
            summary.name,
            summary.vid,
            summary.pid
        );
        match drivers::open_device(found) {
            Ok(dev) => {
                let snap = dev.read_snapshot();
                println!("  Device     : {}", snap.device_name);
                println!("  Connection : {}", snap.connection_label);
                println!("  Firmware   : {}", if snap.firmware.is_empty() { "N/A" } else { &snap.firmware });
                if !snap.serial.is_empty() {
                    println!("  Info/SN    : {}", snap.serial);
                }
                println!(
                    "  Battery    : {} ({:?})",
                    snap.battery_pct
                        .map(|p| format!("{}%", p))
                        .unwrap_or_else(|| "N/A".to_string()),
                    snap.battery_status
                );
                println!(
                    "  Polling    : {} (supported: {:?})",
                    snap.polling_hz
                        .map(|h| format!("{} Hz", h))
                        .unwrap_or_else(|| "N/A".to_string()),
                    snap.capabilities.supported_polling_rates
                );
                println!(
                    "  DPI        : {}",
                    snap.current_dpi
                        .map(|p| format!("X={} Y={}", p.x, p.y))
                        .unwrap_or_else(|| "N/A".to_string())
                );
                if let Some(stages) = &snap.dpi_stages {
                    println!(
                        "  Stages     : active={} count={} (max {})",
                        stages.active_stage,
                        stages.stages.len(),
                        snap.capabilities.max_dpi_stages
                    );
                    for (i, p) in stages.stages.iter().enumerate() {
                        println!("    Stage {}: X={} Y={}", i + 1, p.x, p.y);
                    }
                } else {
                    println!("  Stages     : N/A");
                }
                println!(
                    "  IdleTime   : {}",
                    snap.idle_secs
                        .map(|s| format!("{}s ({} min)", s, (s + 30) / 60))
                        .unwrap_or_else(|| "N/A".to_string())
                );
                if snap.capabilities.supports_low_bat_threshold {
                    println!(
                        "  LowBat     : {}",
                        snap.low_battery_pct
                            .map(|p| format!("{}%", p))
                            .unwrap_or_else(|| "N/A".to_string())
                    );
                }
                if snap.capabilities.supports_angle_snap {
                    println!(
                        "  AngleSnap  : {}",
                        snap.angle_snap
                            .map(|b| if b { "ON" } else { "OFF" })
                            .unwrap_or("N/A")
                    );
                }
                println!("  Sleeping   : {}", snap.sleeping);
            }
            Err(e) => {
                eprintln!("  Open failed: {}", e);
                had_error = true;
            }
        }
    }

    if scan.devices.is_empty() && !scan.denied.is_empty() {
        3
    } else if had_error {
        2
    } else {
        0
    }
}

fn load_chinese_font(ctx: &egui::Context) {
    const CANDIDATES: &[&str] = &[
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];

    for path in CANDIDATES {
        if let Ok(bytes) = fs::read(path) {
            let mut fonts = FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk".to_string(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_string());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, "cjk".to_string());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

fn build_app_icon() -> IconData {
    const S: usize = 32;
    let mut rgba = vec![0u8; S * S * 4];
    for y in 0..S {
        for x in 0..S {
            let fx = (x as f32 + 0.5) - S as f32 / 2.0;
            let fy = (y as f32 + 0.5) - S as f32 / 2.0;
            let dist = (fx * fx + fy * fy).sqrt();
            let idx = (y * S + x) * 4;

            if dist <= 15.0 {
                let (r, g, b) = if (dist - 13.5).abs() < 1.1 {
                    (0x44, 0xD6, 0x2C)
                } else if fx.abs() < 1.5 && fy > -7.5 && fy < -1.5 {
                    (0x44, 0xD6, 0x2C)
                } else if (fx / 6.8).powi(2) + (fy / 9.0).powi(2) <= 1.0
                    && (fx / 5.4).powi(2) + (fy / 7.6).powi(2) >= 1.0
                {
                    (0x44, 0xD6, 0x2C)
                } else {
                    (0x0F, 0x13, 0x18)
                };
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = 255;
            }
        }
    }
    IconData {
        rgba,
        width: S as u32,
        height: S as u32,
    }
}

fn main() -> eframe::Result<()> {
    updater::cleanup_old_binary();

    if std::env::args().any(|a| a == "--probe") {
        std::process::exit(run_probe());
    }

    let viewport = ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size([760.0, 820.0])
        .with_min_inner_size([640.0, 620.0])
        .with_icon(build_app_icon());

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Mouse Lite",
        options,
        Box::new(|cc| {
            load_chinese_font(&cc.egui_ctx);
            Ok(Box::new(app::MouseLiteApp::new(cc)))
        }),
    )
}
