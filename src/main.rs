#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod hid_win;
mod protocol;
mod tray;
mod win_mouse;
mod worker;

use std::fs;
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily, IconData, ViewportBuilder};

pub const WINDOW_TITLE: &str = "Razer Lite — 轻量雷蛇鼠标控制台";

fn run_probe() -> i32 {
    let scan = hid_win::scan_razer_devices();
    if scan.devices.is_empty() {
        if let Some(denied) = scan.denied_devices.first() {
            eprintln!(
                "Found {} (PID 0x{:04X}), but access was denied (Win32 error 5). Please run as Administrator.",
                protocol::device_display_name(denied),
                denied.pid
            );
            return 3;
        }
        eprintln!("No compatible Razer HID Feature (91-byte) device found.");
        return 1;
    }

    for found in &scan.devices {
        println!(
            "Found: {} (PID 0x{:04X}) -> {}",
            protocol::device_display_name(&found.spec),
            found.spec.pid,
            found.path_str
        );
        match hid_win::RazerHidDevice::open(found) {
            Ok(dev) => {
                let snap = dev.read_snapshot();
                println!("  Device   : {}", snap.device_name);
                println!("  Firmware : {}", snap.firmware);
                println!("  Serial   : {}", snap.serial);
                println!(
                    "  Battery  : {} (raw {:?})",
                    snap.battery_pct
                        .map(|p| format!("{}%", p))
                        .unwrap_or_else(|| "N/A".to_string()),
                    snap.battery_raw
                );
                println!(
                    "  Polling  : {}",
                    snap.polling_rate
                        .map(|r| format!("{} Hz", r.hz()))
                        .unwrap_or_else(|| "N/A".to_string())
                );
                println!(
                    "  DPI      : {}",
                    snap.current_dpi
                        .map(|p| format!("X={} Y={}", p.x, p.y))
                        .unwrap_or_else(|| "N/A".to_string())
                );
                if let Some(stages) = &snap.dpi_stages {
                    println!(
                        "  Stages   : active={} count={}",
                        stages.active_stage,
                        stages.stages.len()
                    );
                    for (i, p) in stages.stages.iter().enumerate() {
                        println!("    Stage {}: X={} Y={}", i + 1, p.x, p.y);
                    }
                } else {
                    println!("  Stages   : N/A");
                }
                println!(
                    "  IdleTime : {}",
                    snap.idle_secs
                        .map(|s| format!("{}s ({} min)", s, (s + 30) / 60))
                        .unwrap_or_else(|| "N/A".to_string())
                );
                println!(
                    "  LowBat   : {}",
                    snap.low_battery_raw
                        .map(|r| format!("0x{:02X} ({}%)", r, protocol::low_bat_raw_to_pct(r)))
                        .unwrap_or_else(|| "N/A".to_string())
                );
                println!("  Sleeping : {}", snap.sleeping);
            }
            Err(e) => {
                eprintln!("  Open failed: {}", e);
                return 2;
            }
        }
    }
    0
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
                // Dark rounded background
                let (r, g, b) = if (dist - 13.5).abs() < 1.1 {
                    // Neon Razer green ring
                    (0x44, 0xD6, 0x2C)
                } else if fx.abs() < 1.5 && fy > -7.5 && fy < -1.5 {
                    // Mouse scroll wheel glow
                    (0x44, 0xD6, 0x2C)
                } else if (fx / 6.8).powi(2) + (fy / 9.0).powi(2) <= 1.0
                    && (fx / 5.4).powi(2) + (fy / 7.6).powi(2) >= 1.0
                {
                    // Minimal mouse silhouette outline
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
    if std::env::args().any(|a| a == "--probe") {
        std::process::exit(run_probe());
    }

    let viewport = ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size([740.0, 800.0])
        .with_min_inner_size([640.0, 620.0])
        .with_icon(build_app_icon());

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Razer Lite",
        options,
        Box::new(|cc| {
            load_chinese_font(&cc.egui_ctx);
            Ok(Box::new(app::RazerLiteApp::new(cc)))
        }),
    )
}
