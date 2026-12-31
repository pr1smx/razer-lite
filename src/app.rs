//! Dark multi-brand egui application UI with minimize-to-tray and GitHub auto-update.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Align, Color32, CornerRadius, FontId, Layout, Margin, RichText, Stroke, Vec2};
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, ShowWindow, SW_HIDE};

use crate::model::{
    format_dpi, polling_latency_label, Brand, DeniedDevice, DetectedDevice, DpiPair, DpiStages,
    MouseSnapshot, MAX_DPI_STAGES, MIN_DPI,
};
use crate::tray::TrayController;
use crate::updater::{
    self, open_url_in_browser, spawn_check_thread, spawn_download_and_apply_thread, UpdateStatus,
    CURRENT_VERSION, RELEASES_PAGE_URL,
};
use crate::win_mouse::{
    read_win_mouse_settings, set_win_enhance_precision, set_win_mouse_speed, WinMouseSettings,
};
use crate::worker::{HidWorker, WorkerCmd};
use crate::WINDOW_TITLE;

// Shared neutral palette
const BG_APP: Color32 = Color32::from_rgb(0x0C, 0x0E, 0x11);
const BG_CARD: Color32 = Color32::from_rgb(0x15, 0x19, 0x1F);
const BG_ELEVATED: Color32 = Color32::from_rgb(0x1D, 0x23, 0x2B);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x27, 0x30, 0x3B);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF1, 0xF5, 0xF9);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x94, 0xA3, 0xB8);
const WARN_AMBER: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
const DANGER_RED: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
const INFO_BLUE: Color32 = Color32::from_rgb(0x38, 0xBD, 0xF8);

const DPI_PRESETS: &[u16] = &[400, 800, 1200, 1600, 2400, 3200, 6400];
const IDLE_PRESETS_MIN_RAZER: &[u16] = &[1, 3, 5, 10, 15];
const IDLE_PRESETS_MIN_CORSAIR: &[u16] = &[1, 5, 10, 15, 30, 60];
const LOW_BAT_PRESETS: &[u8] = &[5, 10, 15, 20, 25];

pub struct MouseLiteApp {
    worker: HidWorker,
    tray: TrayController,
    allow_exit: Arc<AtomicBool>,
    main_hwnd: Arc<AtomicIsize>,
    close_to_tray: bool,
    shown_tray_hint: bool,

    connected: bool,
    needs_admin: bool,
    busy: bool,
    snapshot: Option<MouseSnapshot>,
    available_devices: Vec<DetectedDevice>,
    denied_devices: Vec<DeniedDevice>,
    status_message: String,
    status_is_error: bool,

    // Editable DPI draft state
    draft_stages: Option<DpiStages>,
    selected_stage: usize, // 0-based index into draft_stages.stages
    split_xy: bool,

    // Idle time draft (minutes)
    draft_idle_min: u16,

    // Windows pointer settings
    win_mouse: WinMouseSettings,
    win_mouse_error: Option<String>,

    // Shared with background worker so 60s polling keeps running while hidden in tray.
    auto_refresh_battery: Arc<AtomicBool>,

    // GitHub Releases auto-updater state
    update_status: UpdateStatus,
    update_rx: Option<Receiver<UpdateStatus>>,
    auto_check_at: Option<Instant>,
    update_dismissed: bool,
}

impl MouseLiteApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_dark_theme(&cc.egui_ctx);

        let allow_exit = Arc::new(AtomicBool::new(false));
        let main_hwnd = Arc::new(AtomicIsize::new(0));
        let auto_refresh_battery = Arc::new(AtomicBool::new(true));

        let cmd_sender_slot: Arc<std::sync::Mutex<Option<std::sync::mpsc::Sender<WorkerCmd>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let refresh_slot = Arc::clone(&cmd_sender_slot);

        let tray = TrayController::spawn(
            cc.egui_ctx.clone(),
            Arc::clone(&main_hwnd),
            Arc::clone(&allow_exit),
            move || {
                if let Ok(guard) = refresh_slot.lock() {
                    if let Some(tx) = guard.as_ref() {
                        let _ = tx.send(WorkerCmd::RefreshAll);
                    }
                }
            },
        );

        let (worker, cmd_tx) = HidWorker::spawn(
            cc.egui_ctx.clone(),
            tray.handle(),
            Arc::clone(&auto_refresh_battery),
        );
        if let Ok(mut guard) = cmd_sender_slot.lock() {
            *guard = Some(cmd_tx);
        }
        worker.send(WorkerCmd::RefreshAll);

        let (win_mouse, win_mouse_error) = match read_win_mouse_settings() {
            Ok(s) => (s, None),
            Err(e) => (
                WinMouseSettings {
                    speed: 10,
                    enhance_precision: false,
                },
                Some(e),
            ),
        };

        Self {
            worker,
            tray,
            allow_exit,
            main_hwnd,
            close_to_tray: true,
            shown_tray_hint: false,
            connected: false,
            needs_admin: false,
            busy: true,
            snapshot: None,
            available_devices: Vec::new(),
            denied_devices: Vec::new(),
            status_message: "正在搜索兼容鼠标 (Razer / Corsair)...".to_string(),
            status_is_error: false,
            draft_stages: None,
            selected_stage: 0,
            split_xy: false,
            draft_idle_min: 5,
            win_mouse,
            win_mouse_error,
            auto_refresh_battery,
            update_status: UpdateStatus::Idle,
            update_rx: None,
            auto_check_at: Some(Instant::now() + Duration::from_secs(2)),
            update_dismissed: false,
        }
    }

    fn active_brand(&self) -> Brand {
        self.snapshot
            .as_ref()
            .map(|s| s.brand)
            .unwrap_or(Brand::Razer)
    }

    fn accent(&self) -> Color32 {
        let (r, g, b) = self.active_brand().accent_rgb();
        Color32::from_rgb(r, g, b)
    }

    fn accent_dim(&self) -> Color32 {
        let (r, g, b) = self.active_brand().accent_dim_rgb();
        Color32::from_rgb(r, g, b)
    }

    fn sync_draft_from_snapshot(&mut self, snap: &MouseSnapshot) {
        if let Some(ref hw_stages) = snap.dpi_stages {
            self.draft_stages = Some(hw_stages.clone());
            let active_idx = hw_stages.active_stage.saturating_sub(1) as usize;
            self.selected_stage = active_idx.min(hw_stages.stages.len().saturating_sub(1));
            if let Some(p) = hw_stages.stages.get(self.selected_stage) {
                self.split_xy = !p.is_linked();
            }
        } else {
            self.draft_stages = None;
        }
        if let Some(idle_secs) = snap.idle_secs {
            self.draft_idle_min =
                ((idle_secs + 30) / 60).clamp(snap.capabilities.min_idle_min, snap.capabilities.max_idle_min);
        }
    }

    fn is_dpi_dirty(&self) -> bool {
        match (
            &self.draft_stages,
            self.snapshot.as_ref().and_then(|s| s.dpi_stages.as_ref()),
        ) {
            (Some(draft), Some(hw)) => draft != hw,
            _ => false,
        }
    }

    fn max_dpi(&self) -> u16 {
        self.snapshot
            .as_ref()
            .map(|s| s.capabilities.max_dpi)
            .unwrap_or(18_000)
    }

    fn process_worker_events(&mut self) {
        let events = self.worker.drain_events();
        for evt in events {
            self.connected = evt.connected;
            self.needs_admin = evt.needs_admin;
            self.busy = evt.busy;
            self.available_devices = evt.available_devices;
            self.denied_devices = evt.denied_devices;
            self.status_message = evt.message;
            self.status_is_error = evt.is_error;
            if let Some(snap) = evt.snapshot {
                let is_busy_keep = evt.busy;
                if !is_busy_keep {
                    self.sync_draft_from_snapshot(&snap);
                }
                self.snapshot = Some(snap);
            } else if !evt.connected {
                self.snapshot = None;
                self.draft_stages = None;
            }
        }
    }

    fn start_update_check(&mut self, ctx: &egui::Context, manual: bool) {
        if matches!(
            self.update_status,
            UpdateStatus::Checking | UpdateStatus::Downloading { .. }
        ) {
            return;
        }
        self.auto_check_at = None;
        self.update_status = UpdateStatus::Checking;
        if manual {
            self.update_dismissed = false;
            self.status_message = "正在检查 GitHub 最新版本...".to_string();
            self.status_is_error = false;
        }
        self.update_rx = Some(spawn_check_thread(ctx.clone()));
    }

    fn process_updater_events(&mut self, ctx: &egui::Context) {
        if let Some(at) = self.auto_check_at {
            if Instant::now() >= at {
                self.start_update_check(ctx, false);
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }

        let mut finished = false;
        let mut restart_now = false;
        if let Some(ref rx) = self.update_rx {
            while let Ok(st) = rx.try_recv() {
                match &st {
                    UpdateStatus::UpToDate => {
                        finished = true;
                        self.status_message = format!("当前已是最新版本 v{}", CURRENT_VERSION);
                        self.status_is_error = false;
                    }
                    UpdateStatus::NoReleaseYet => {
                        finished = true;
                    }
                    UpdateStatus::Available(info) => {
                        finished = true;
                        self.update_dismissed = false;
                        self.status_message = format!("发现新版本 v{}，可在顶部点击更新", info.version);
                        self.status_is_error = false;
                    }
                    UpdateStatus::ReadyToRestart => {
                        finished = true;
                        restart_now = true;
                    }
                    UpdateStatus::Error(msg) => {
                        finished = true;
                        self.status_message = format!("更新检查/下载失败：{}", msg);
                        self.status_is_error = true;
                    }
                    _ => {}
                }
                self.update_status = st;
            }
        }
        if finished {
            self.update_rx = None;
        }
        if restart_now {
            self.allow_exit.store(true, Ordering::SeqCst);
            self.tray.shutdown();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
        egui::Frame::NONE
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(16))
            .show(ui, add_contents)
            .inner
    }

    fn draw_update_banner(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if self.update_dismissed {
            return;
        }
        match self.update_status.clone() {
            UpdateStatus::Available(info) => {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x13, 0x22, 0x33))
                    .stroke(Stroke::new(1.0_f32, INFO_BLUE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "发现新版本 v{}（当前 v{}）",
                                        info.version, CURRENT_VERSION
                                    ))
                                    .size(13.5)
                                    .strong()
                                    .color(INFO_BLUE),
                                );
                                let preview = info
                                    .notes
                                    .lines()
                                    .find(|l| !l.trim().is_empty())
                                    .unwrap_or("来自 pr1smx/mouse-lite 的最新 Release 更新");
                                ui.label(
                                    RichText::new(preview).size(11.5).color(TEXT_SECONDARY),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.add(small_btn("稍后")).clicked() {
                                    self.update_dismissed = true;
                                }
                                if ui.add(small_btn("查看详情")).clicked() {
                                    open_url_in_browser(&info.html_url);
                                }
                                if info.asset_url.is_some() {
                                    let upd_btn = egui::Button::new(
                                        RichText::new("立即下载并更新")
                                            .size(12.5)
                                            .strong()
                                            .color(Color32::BLACK),
                                    )
                                    .fill(INFO_BLUE)
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(112.0, 28.0));
                                    if ui.add(upd_btn).clicked() {
                                        self.update_status = UpdateStatus::Downloading {
                                            version: info.version.clone(),
                                            downloaded: 0,
                                            total: info.asset_size,
                                        };
                                        self.update_rx = Some(spawn_download_and_apply_thread(
                                            ctx.clone(),
                                            info.clone(),
                                        ));
                                    }
                                }
                            });
                        });
                    });
            }
            UpdateStatus::Downloading {
                version,
                downloaded,
                total,
            } => {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x13, 0x22, 0x33))
                    .stroke(Stroke::new(1.0_f32, INFO_BLUE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        let mb_done = downloaded as f32 / (1024.0 * 1024.0);
                        let label = match total {
                            Some(t) if t > 0 => format!(
                                "正在下载 v{}：{:.2} / {:.2} MB ({}%)",
                                version,
                                mb_done,
                                t as f32 / (1024.0 * 1024.0),
                                (downloaded * 100 / t).min(100)
                            ),
                            _ => format!("正在下载 v{}：{:.2} MB...", version, mb_done),
                        };
                        ui.label(RichText::new(label).size(12.5).color(INFO_BLUE));
                        if let Some(t) = total {
                            if t > 0 {
                                ui.add_space(4.0);
                                let frac = (downloaded as f32 / t as f32).clamp(0.0, 1.0);
                                ui.add(egui::ProgressBar::new(frac).fill(INFO_BLUE));
                            }
                        }
                    });
            }
            UpdateStatus::Error(err) => {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x2B, 0x16, 0x16))
                    .stroke(Stroke::new(1.0_f32, DANGER_RED))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("自动更新出错：{}", err))
                                    .size(12.0)
                                    .color(DANGER_RED),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.add(small_btn("关闭")).clicked() {
                                    self.update_dismissed = true;
                                }
                                if ui.add(small_btn("打开 GitHub")).clicked() {
                                    open_url_in_browser(RELEASES_PAGE_URL);
                                }
                            });
                        });
                    });
            }
            _ => {}
        }
    }

    fn draw_header_card(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let accent = self.accent();
        let accent_dim = self.accent_dim();
        let show_admin_btn = self.needs_admin || !self.denied_devices.is_empty();

        Self::card(ui, |ui| {
            ui.horizontal(|ui| {
                // Brand badge
                let (rect, _) = ui.allocate_exact_size(Vec2::new(42.0, 42.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(10), accent_dim);
                ui.painter().rect_stroke(
                    rect,
                    CornerRadius::same(10),
                    Stroke::new(1.5_f32, accent),
                    egui::StrokeKind::Inside,
                );
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    self.active_brand().badge_char(),
                    FontId::proportional(22.0),
                    accent,
                );

                ui.add_space(10.0);

                ui.vertical(|ui| {
                    let title = if let Some(s) = self.snapshot.as_ref() {
                        s.device_name.as_str()
                    } else if self.needs_admin {
                        "需要管理员权限"
                    } else if self.busy {
                        "正在检测无线鼠标..."
                    } else {
                        "未检测到兼容鼠标"
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).size(18.0).strong().color(TEXT_PRIMARY));
                        ui.add_space(6.0);
                        let (pill_text, pill_color) = if self.needs_admin {
                            ("权限受限", WARN_AMBER)
                        } else if self.busy && self.snapshot.is_none() {
                            ("检测中", TEXT_SECONDARY)
                        } else if !self.connected {
                            ("未连接", DANGER_RED)
                        } else if self.snapshot.as_ref().is_some_and(|s| s.sleeping) {
                            ("休眠中", WARN_AMBER)
                        } else if self
                            .snapshot
                            .as_ref()
                            .is_some_and(|s| s.battery_status.is_charging())
                        {
                            ("充电中", INFO_BLUE)
                        } else {
                            let label = self
                                .snapshot
                                .as_ref()
                                .map(|s| s.connection_label.as_str())
                                .unwrap_or("2.4G");
                            let txt = if label == "SLIPSTREAM 2.4G" {
                                "在线 · SLIPSTREAM"
                            } else if label == "USB 有线" {
                                "在线 · USB 有线"
                            } else {
                                "在线 · 2.4G"
                            };
                            (txt, accent)
                        };
                        draw_pill(ui, pill_text, pill_color);
                    });

                    let meta = match &self.snapshot {
                        Some(s) => {
                            let fw = if s.firmware.is_empty() {
                                "--"
                            } else {
                                &s.firmware
                            };
                            if s.serial.is_empty() {
                                format!("VID 0x{:04X}  ·  PID 0x{:04X}  ·  固件 {}", s.vid, s.pid, fw)
                            } else {
                                format!(
                                    "VID 0x{:04X}  ·  PID 0x{:04X}  ·  固件 {}  ·  {}",
                                    s.vid, s.pid, fw, s.serial
                                )
                            }
                        }
                        None if self.needs_admin => {
                            "检测到雷蛇鼠标，但 Windows 限制普通权限进程读写其 HID 控制接口"
                                .to_string()
                        }
                        None if self.busy => "正在扫描 Razer 与 Corsair HID 接口...".to_string(),
                        None => "请确认 2.4GHz 接收器已插入 USB 接口或使用数据线连接".to_string(),
                    };
                    ui.label(RichText::new(meta).size(12.0).color(TEXT_SECONDARY));
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let btn_label = if self.busy { "同步中..." } else { "刷新" };
                    let refresh_btn = egui::Button::new(
                        RichText::new(btn_label).size(13.0).color(TEXT_PRIMARY),
                    )
                    .fill(BG_ELEVATED)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(76.0, 32.0));
                    if ui.add_enabled(!self.busy, refresh_btn).clicked() {
                        self.worker.send(WorkerCmd::RefreshAll);
                    }

                    if show_admin_btn {
                        let elev_label = if self.needs_admin {
                            "以管理员身份重启"
                        } else {
                            "提权管理雷蛇"
                        };
                        let elev_btn = egui::Button::new(
                            RichText::new(elev_label)
                                .size(12.5)
                                .strong()
                                .color(Color32::BLACK),
                        )
                        .fill(if self.needs_admin { accent } else { WARN_AMBER })
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(112.0, 32.0));
                        if ui.add(elev_btn).clicked() {
                            match relaunch_as_admin() {
                                Ok(()) => {
                                    self.allow_exit.store(true, Ordering::SeqCst);
                                    self.tray.shutdown();
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                                Err(e) => {
                                    self.status_message = e;
                                    self.status_is_error = true;
                                }
                            }
                        }
                    }
                });
            });

            // Multi-device switcher when more than 1 mouse is accessible
            if self.available_devices.len() > 1 {
                ui.add_space(10.0);
                let active_id = self
                    .snapshot
                    .as_ref()
                    .map(|s| s.device_id.as_str())
                    .unwrap_or("");
                let mut switch_to: Option<String> = None;
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("已连接设备：").size(12.0).color(TEXT_SECONDARY));
                    for dev in &self.available_devices {
                        let selected = dev.device_id == active_id;
                        let (r, g, b) = dev.brand.accent_rgb();
                        let c = Color32::from_rgb(r, g, b);
                        let btn = egui::Button::new(
                            RichText::new(format!("{} {}", dev.brand.badge_char(), dev.name))
                                .size(12.0)
                                .color(if selected { Color32::BLACK } else { TEXT_PRIMARY }),
                        )
                        .fill(if selected { c } else { BG_ELEVATED })
                        .corner_radius(CornerRadius::same(6))
                        .min_size(Vec2::new(0.0, 24.0));
                        if ui.add(btn).clicked() && !selected {
                            switch_to = Some(dev.device_id.clone());
                        }
                    }
                });
                if let Some(id) = switch_to {
                    self.worker.send(WorkerCmd::SelectDevice(id));
                }
            }

            // Battery bar
            if let Some(pct) = self.snapshot.as_ref().and_then(|s| s.battery_pct) {
                let status = self
                    .snapshot
                    .as_ref()
                    .map(|s| s.battery_status)
                    .unwrap_or_default();
                ui.add_space(14.0);
                let bat_color = if status.is_charging() {
                    INFO_BLUE
                } else if pct > 50 {
                    accent
                } else if pct >= 20 {
                    WARN_AMBER
                } else {
                    DANGER_RED
                };
                ui.horizontal(|ui| {
                    let lbl = if status.label_zh().is_empty() {
                        "电池电量".to_string()
                    } else {
                        format!("电池电量 · {}", status.label_zh())
                    };
                    ui.label(RichText::new(lbl).size(12.5).color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{}%", pct))
                                .size(15.0)
                                .strong()
                                .color(bat_color),
                        );
                    });
                });
                ui.add_space(5.0);
                let (bar_rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 9.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(bar_rect, CornerRadius::same(5), BG_ELEVATED);
                let fill_w = (bar_rect.width() * (pct as f32 / 100.0)).max(6.0);
                let fill_rect =
                    egui::Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, bar_rect.height()));
                ui.painter()
                    .rect_filled(fill_rect, CornerRadius::same(5), bat_color);
            }
        });
    }

    fn draw_dpi_card(&mut self, ui: &mut egui::Ui) {
        let accent = self.accent();
        let accent_dim = self.accent_dim();
        let max_dpi = self.max_dpi();
        let max_stages = self
            .snapshot
            .as_ref()
            .map(|s| s.capabilities.max_dpi_stages)
            .unwrap_or(MAX_DPI_STAGES);
        let dpi_step = self
            .snapshot
            .as_ref()
            .map(|s| s.capabilities.dpi_step as f64)
            .unwrap_or(50.0);
        let dirty = self.is_dpi_dirty();
        let hw_current = self.snapshot.as_ref().and_then(|s| s.current_dpi);

        Self::card(ui, |ui| {
            let title = if max_stages > 1 {
                "DPI 档位管理"
            } else {
                "DPI 灵敏度"
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).size(15.0).strong().color(TEXT_PRIMARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(cur) = hw_current {
                        ui.label(
                            RichText::new(format!("当前 {}", format_dpi(cur)))
                                .size(15.0)
                                .strong()
                                .color(accent),
                        );
                    }
                });
            });
            ui.add_space(10.0);

            if self.draft_stages.is_none() {
                ui.label(
                    RichText::new("暂未读取到 DPI 信息，请唤醒鼠标后点击右上角“刷新”。")
                        .size(13.0)
                        .color(TEXT_SECONDARY),
                );
                return;
            }

            let mut set_active_now = false;
            let mut add_stage = false;
            let mut remove_stage = false;

            if let Some(ref mut draft) = self.draft_stages {
                let count = draft.stages.len();
                let active_1based = draft.active_stage;

                if max_stages > 1 {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("板载档位数：{}/{}", count, max_stages))
                                .size(12.5)
                                .color(TEXT_SECONDARY),
                        );
                        if ui
                            .add_enabled(count < max_stages, small_btn("＋ 新增档位"))
                            .clicked()
                        {
                            add_stage = true;
                        }
                        if ui
                            .add_enabled(count > 1, small_btn("－ 删除选中档"))
                            .clicked()
                        {
                            remove_stage = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let is_sel_active = self.selected_stage + 1 == active_1based as usize;
                            if !is_sel_active && ui.add(small_btn("设为当前激活档")).clicked() {
                                set_active_now = true;
                            }
                        });
                    });

                    ui.add_space(8.0);

                    let gap = 8.0;
                    let total_w = ui.available_width();
                    let card_w = ((total_w - gap * (count.saturating_sub(1) as f32)) / count as f32)
                        .max(72.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for i in 0..count {
                            let p = draft.stages[i];
                            let is_selected = i == self.selected_stage;
                            let is_active = (i + 1) == active_1based as usize;

                            let fill = if is_active {
                                accent_dim
                            } else if is_selected {
                                Color32::from_rgb(0x21, 0x29, 0x34)
                            } else {
                                BG_ELEVATED
                            };
                            let stroke = if is_active {
                                Stroke::new(1.8_f32, accent)
                            } else if is_selected {
                                Stroke::new(1.5_f32, Color32::from_rgb(0x64, 0x74, 0x8B))
                            } else {
                                Stroke::new(1.0_f32, BORDER_SUBTLE)
                            };

                            let (rect, resp) =
                                ui.allocate_exact_size(Vec2::new(card_w, 60.0), egui::Sense::click());
                            ui.painter()
                                .rect_filled(rect, CornerRadius::same(8), fill);
                            ui.painter().rect_stroke(
                                rect,
                                CornerRadius::same(8),
                                stroke,
                                egui::StrokeKind::Inside,
                            );

                            let label_top = if is_active {
                                format!("档 {} · 激活", i + 1)
                            } else {
                                format!("档 {}", i + 1)
                            };
                            ui.painter().text(
                                egui::pos2(rect.center().x, rect.min.y + 19.0),
                                egui::Align2::CENTER_CENTER,
                                label_top,
                                FontId::proportional(11.5),
                                if is_active { accent } else { TEXT_SECONDARY },
                            );

                            let val_text = if p.is_linked() {
                                format!("{}", p.x)
                            } else {
                                format!("{}/{}", p.x, p.y)
                            };
                            ui.painter().text(
                                egui::pos2(rect.center().x, rect.min.y + 41.0),
                                egui::Align2::CENTER_CENTER,
                                val_text,
                                FontId::proportional(16.0),
                                TEXT_PRIMARY,
                            );

                            if resp.clicked() {
                                self.selected_stage = i;
                                self.split_xy = !p.is_linked();
                            }
                            if resp.double_clicked() {
                                self.selected_stage = i;
                                draft.active_stage = (i + 1) as u8;
                                self.split_xy = !p.is_linked();
                            }
                        }
                    });

                    ui.add_space(12.0);

                    if add_stage && draft.stages.len() < max_stages {
                        let base = draft
                            .stages
                            .last()
                            .copied()
                            .unwrap_or(DpiPair::uniform(1600));
                        let next_val = (base.x + 400).min(max_dpi);
                        draft.stages.push(DpiPair::uniform(next_val));
                        self.selected_stage = draft.stages.len() - 1;
                        self.split_xy = false;
                    }
                    if remove_stage && draft.stages.len() > 1 {
                        let rm = self.selected_stage.min(draft.stages.len() - 1);
                        draft.stages.remove(rm);
                        let new_len = draft.stages.len();
                        if self.selected_stage >= new_len {
                            self.selected_stage = new_len - 1;
                        }
                        if draft.active_stage as usize > new_len {
                            draft.active_stage = new_len as u8;
                        }
                    }
                    if set_active_now {
                        draft.active_stage = (self.selected_stage + 1) as u8;
                    }
                }

                let sel = self.selected_stage.min(draft.stages.len() - 1);
                let mut pair = draft.stages[sel];

                egui::Frame::NONE
                    .fill(BG_ELEVATED)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let hdr = if max_stages > 1 {
                                format!("编辑 档位 {}", sel + 1)
                            } else {
                                "单档 DPI 调节（M75 AIR 等无 DPI 切换键机型）".to_string()
                            };
                            ui.label(RichText::new(hdr).size(13.0).strong().color(TEXT_PRIMARY));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.checkbox(&mut self.split_xy, "X/Y 轴独立调节").changed()
                                    && !self.split_xy
                                {
                                    pair.y = pair.x;
                                }
                            });
                        });
                        ui.add_space(6.0);

                        if !self.split_xy {
                            let mut v = pair.x;
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("DPI").size(12.5).color(TEXT_SECONDARY));
                                ui.spacing_mut().slider_width =
                                    (ui.available_width() - 115.0).max(120.0);
                                let sl = ui.add(
                                    egui::Slider::new(&mut v, MIN_DPI..=max_dpi)
                                        .step_by(dpi_step)
                                        .show_value(false),
                                );
                                let dv = ui.add(
                                    egui::DragValue::new(&mut v)
                                        .range(MIN_DPI..=max_dpi)
                                        .speed(dpi_step),
                                );
                                if sl.changed() || dv.changed() {
                                    pair = DpiPair::uniform(v);
                                }
                            });
                        } else {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("X 轴").size(12.5).color(TEXT_SECONDARY));
                                ui.spacing_mut().slider_width =
                                    (ui.available_width() - 115.0).max(120.0);
                                ui.add(
                                    egui::Slider::new(&mut pair.x, MIN_DPI..=max_dpi)
                                        .step_by(dpi_step)
                                        .show_value(false),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut pair.x)
                                        .range(MIN_DPI..=max_dpi)
                                        .speed(dpi_step),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Y 轴").size(12.5).color(TEXT_SECONDARY));
                                ui.spacing_mut().slider_width =
                                    (ui.available_width() - 115.0).max(120.0);
                                ui.add(
                                    egui::Slider::new(&mut pair.y, MIN_DPI..=max_dpi)
                                        .step_by(dpi_step)
                                        .show_value(false),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut pair.y)
                                        .range(MIN_DPI..=max_dpi)
                                        .speed(dpi_step),
                                );
                            });
                        }

                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("预设：").size(12.0).color(TEXT_SECONDARY));
                            for &preset in DPI_PRESETS {
                                if preset > max_dpi {
                                    continue;
                                }
                                let active_preset = pair.is_linked() && pair.x == preset;
                                let btn = egui::Button::new(
                                    RichText::new(preset.to_string()).size(12.0).color(
                                        if active_preset {
                                            Color32::BLACK
                                        } else {
                                            TEXT_PRIMARY
                                        },
                                    ),
                                )
                                .fill(if active_preset { accent } else { BG_CARD })
                                .corner_radius(CornerRadius::same(5))
                                .min_size(Vec2::new(48.0, 24.0));
                                if ui.add(btn).clicked() {
                                    pair = DpiPair::uniform(preset);
                                    self.split_xy = false;
                                }
                            }
                        });
                    });

                draft.stages[sel] = pair;
            }

            if dirty {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let hint = if max_stages > 1 {
                        "● 有未保存的 DPI 修改（提示：双击档位可切换激活档）"
                    } else {
                        "● 有未保存的 DPI 修改"
                    };
                    ui.label(RichText::new(hint).size(12.5).color(WARN_AMBER));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let apply_btn = egui::Button::new(
                            RichText::new(if max_stages > 1 {
                                "写入板载内存"
                            } else {
                                "写入鼠标"
                            })
                            .size(13.0)
                            .strong()
                            .color(Color32::BLACK),
                        )
                        .fill(accent)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(112.0, 30.0));
                        if ui.add_enabled(!self.busy, apply_btn).clicked() {
                            if let Some(ref draft) = self.draft_stages {
                                self.worker.send(WorkerCmd::ApplyDpiStages(draft.clone()));
                            }
                        }

                        if ui.add(small_btn("放弃修改")).clicked() {
                            if let Some(hw) = self
                                .snapshot
                                .as_ref()
                                .and_then(|s| s.dpi_stages.clone())
                            {
                                self.draft_stages = Some(hw);
                            }
                        }
                    });
                });
            }
        });
    }

    fn draw_polling_rate_card(&mut self, ui: &mut egui::Ui) {
        let accent = self.accent();
        let accent_dim = self.accent_dim();
        let current = self.snapshot.as_ref().and_then(|s| s.polling_hz);
        let rates = self
            .snapshot
            .as_ref()
            .map(|s| s.capabilities.supported_polling_rates.clone())
            .unwrap_or_else(|| vec![125, 500, 1000]);

        Self::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("回报率（轮询率）")
                        .size(15.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("点击立即写入")
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                    );
                });
            });
            ui.add_space(10.0);

            let gap = 8.0;
            let count = rates.len().max(1);
            let btn_w = ((ui.available_width() - gap * (count.saturating_sub(1) as f32))
                / count as f32)
                .max(76.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for hz in rates {
                    let selected = current == Some(hz);
                    let sub = polling_latency_label(hz);
                    let fill = if selected { accent_dim } else { BG_ELEVATED };
                    let stroke = if selected {
                        Stroke::new(1.8_f32, accent)
                    } else {
                        Stroke::new(1.0_f32, BORDER_SUBTLE)
                    };
                    let sense = if self.connected && !self.busy {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(btn_w, 54.0), sense);
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(8), fill);
                    ui.painter().rect_stroke(
                        rect,
                        CornerRadius::same(8),
                        stroke,
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().text(
                        egui::pos2(rect.center().x, rect.min.y + 20.0),
                        egui::Align2::CENTER_CENTER,
                        format!("{} Hz", hz),
                        FontId::proportional(15.0),
                        if selected { accent } else { TEXT_PRIMARY },
                    );
                    ui.painter().text(
                        egui::pos2(rect.center().x, rect.min.y + 39.0),
                        egui::Align2::CENTER_CENTER,
                        sub,
                        FontId::proportional(11.0),
                        TEXT_SECONDARY,
                    );
                    if resp.clicked() && !selected {
                        self.worker.send(WorkerCmd::SetPollingHz(hz));
                    }
                }
            });
        });
    }

    fn draw_power_card(&mut self, ui: &mut egui::Ui) {
        let accent = self.accent();
        let accent_dim = self.accent_dim();
        let caps = self.snapshot.as_ref().map(|s| s.capabilities.clone());
        let supports_idle = caps.as_ref().map(|c| c.supports_idle).unwrap_or(true);
        let min_idle = caps.as_ref().map(|c| c.min_idle_min).unwrap_or(1);
        let max_idle = caps.as_ref().map(|c| c.max_idle_min).unwrap_or(15);
        let supports_low_bat = caps
            .as_ref()
            .map(|c| c.supports_low_bat_threshold)
            .unwrap_or(true);
        let supports_angle_snap = caps
            .as_ref()
            .map(|c| c.supports_angle_snap)
            .unwrap_or(false);

        let hw_idle_secs = self.snapshot.as_ref().and_then(|s| s.idle_secs);
        let hw_low_bat_pct = self.snapshot.as_ref().and_then(|s| s.low_battery_pct);
        let hw_angle_snap = self.snapshot.as_ref().and_then(|s| s.angle_snap);

        Self::card(ui, |ui| {
            ui.label(
                RichText::new("电源与传感器")
                    .size(15.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(10.0);

            if supports_idle {
                self.draft_idle_min = self.draft_idle_min.clamp(min_idle, max_idle);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("自动休眠时间").size(13.0).color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let cur = hw_idle_secs
                            .map(|s| format!("当前 {} 分钟", (s + 30) / 60))
                            .unwrap_or_else(|| "当前 --".to_string());
                        ui.label(RichText::new(cur).size(12.0).color(TEXT_SECONDARY));
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().slider_width = (ui.available_width() - 180.0).max(120.0);
                    ui.add(
                        egui::Slider::new(&mut self.draft_idle_min, min_idle..=max_idle)
                            .suffix(" 分钟"),
                    );
                    let apply_btn = egui::Button::new(
                        RichText::new("应用").size(12.5).color(Color32::BLACK),
                    )
                    .fill(accent)
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(60.0, 26.0));
                    if ui
                        .add_enabled(self.connected && !self.busy, apply_btn)
                        .clicked()
                    {
                        self.worker
                            .send(WorkerCmd::SetIdleSecs(self.draft_idle_min * 60));
                    }
                });
                ui.add_space(4.0);
                let presets = if max_idle > 15 {
                    IDLE_PRESETS_MIN_CORSAIR
                } else {
                    IDLE_PRESETS_MIN_RAZER
                };
                ui.horizontal_wrapped(|ui| {
                    for &m in presets {
                        if m < min_idle || m > max_idle {
                            continue;
                        }
                        let active = self.draft_idle_min == m;
                        let btn = egui::Button::new(
                            RichText::new(format!("{}分", m)).size(12.0).color(if active {
                                accent
                            } else {
                                TEXT_PRIMARY
                            }),
                        )
                        .fill(if active { accent_dim } else { BG_ELEVATED })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if active { accent } else { BORDER_SUBTLE },
                        ))
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(48.0, 24.0));
                        if ui.add(btn).clicked() {
                            self.draft_idle_min = m;
                        }
                    }
                });
            }

            if supports_low_bat {
                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("低电量提醒阈值")
                            .size(13.0)
                            .color(TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let txt = hw_low_bat_pct
                            .map(|p| format!("当前 {}%", p))
                            .unwrap_or_else(|| "当前 --".to_string());
                        ui.label(RichText::new(txt).size(12.0).color(TEXT_SECONDARY));
                    });
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    for &pct in LOW_BAT_PRESETS {
                        let selected = hw_low_bat_pct
                            .map(|cur| (cur as i16 - pct as i16).abs() <= 2)
                            .unwrap_or(false);
                        let btn = egui::Button::new(
                            RichText::new(format!("{}%", pct)).size(12.5).color(if selected {
                                accent
                            } else {
                                TEXT_PRIMARY
                            }),
                        )
                        .fill(if selected { accent_dim } else { BG_ELEVATED })
                        .stroke(Stroke::new(
                            if selected { 1.6_f32 } else { 1.0_f32 },
                            if selected { accent } else { BORDER_SUBTLE },
                        ))
                        .corner_radius(CornerRadius::same(6))
                        .min_size(Vec2::new(56.0, 28.0));
                        if ui
                            .add_enabled(self.connected && !self.busy, btn)
                            .clicked()
                            && !selected
                        {
                            self.worker.send(WorkerCmd::SetLowBatteryPct(pct));
                        }
                    }
                });
            }

            if supports_angle_snap {
                if supports_idle {
                    ui.add_space(14.0);
                    ui.separator();
                    ui.add_space(10.0);
                }
                let mut enabled = hw_angle_snap.unwrap_or(false);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            self.connected && !self.busy,
                            egui::Checkbox::new(&mut enabled, "直线修正（Angle Snapping）"),
                        )
                        .changed()
                    {
                        self.worker.send(WorkerCmd::SetAngleSnap(enabled));
                    }
                    ui.label(
                        RichText::new("（FPS 玩家建议保持关闭）")
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                    );
                });
            }
        });
    }

    fn draw_win_pointer_card(&mut self, ui: &mut egui::Ui) {
        Self::card(ui, |ui| {
            ui.label(
                RichText::new("Windows 系统指针")
                    .size(15.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(10.0);

            if let Some(ref err) = self.win_mouse_error {
                ui.label(RichText::new(err).size(12.5).color(DANGER_RED));
                return;
            }

            let mut speed = self.win_mouse.speed;
            ui.horizontal(|ui| {
                ui.label(RichText::new("指针速度").size(13.0).color(TEXT_SECONDARY));
                ui.spacing_mut().slider_width = (ui.available_width() - 140.0).max(120.0);
                let sl = ui.add(egui::Slider::new(&mut speed, 1..=20).show_value(false));
                ui.label(
                    RichText::new(format!("{}/20", speed))
                        .size(13.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                if sl.changed() {
                    self.win_mouse.speed = speed;
                    match set_win_mouse_speed(speed) {
                        Ok(()) => {
                            self.status_message = format!("系统指针速度已设为 {}/20", speed);
                            self.status_is_error = false;
                        }
                        Err(e) => {
                            self.status_message = e;
                            self.status_is_error = true;
                        }
                    }
                }
            });

            ui.add_space(6.0);
            let mut accel = self.win_mouse.enhance_precision;
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut accel, "提高指针精确度（Windows 鼠标加速）")
                    .changed()
                {
                    self.win_mouse.enhance_precision = accel;
                    match set_win_enhance_precision(accel) {
                        Ok(()) => {
                            self.status_message = if accel {
                                "已开启 Windows 鼠标加速".to_string()
                            } else {
                                "已关闭 Windows 鼠标加速".to_string()
                            };
                            self.status_is_error = false;
                        }
                        Err(e) => {
                            self.status_message = e;
                            self.status_is_error = true;
                        }
                    }
                }
                ui.label(
                    RichText::new("（FPS 游戏建议关闭）")
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
            });
        });
    }
}

impl Drop for MouseLiteApp {
    fn drop(&mut self) {
        self.tray.shutdown();
    }
}

impl MouseLiteApp {
    fn ensure_main_hwnd(&self) {
        if self.main_hwnd.load(Ordering::SeqCst) == 0 {
            let wide: Vec<u16> = OsStr::new(WINDOW_TITLE)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let hwnd = unsafe { FindWindowW(null(), wide.as_ptr()) };
            if hwnd != 0 {
                self.main_hwnd.store(hwnd, Ordering::SeqCst);
            }
        }
    }
}

impl eframe::App for MouseLiteApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ensure_main_hwnd();
        self.process_worker_events();
        self.process_updater_events(ctx);

        // Keep brand accent synced smoothly with active mouse.
        let accent = self.accent();
        let accent_dim = self.accent_dim();
        let mut visuals = ctx.style().visuals.clone();
        visuals.selection.bg_fill = accent_dim;
        visuals.selection.stroke = Stroke::new(1.0_f32, accent);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, accent);
        visuals.widgets.active.bg_fill = accent_dim;
        visuals.widgets.active.bg_stroke = Stroke::new(1.2_f32, accent);
        ctx.set_visuals(visuals);

        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.allow_exit.load(Ordering::SeqCst) && self.close_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                let hwnd = self.main_hwnd.load(Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe { ShowWindow(hwnd, SW_HIDE) };
                }
                if !self.shown_tray_hint {
                    self.shown_tray_hint = true;
                    self.tray.handle().show_balloon(
                        "Mouse Lite 已最小化到托盘",
                        "鼠标电量会在右下角托盘持续更新，左键点击可恢复窗口。",
                    );
                }
            } else {
                self.tray.shutdown();
            }
        }

        // Bottom status bar with version & auto-update button
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x0A, 0x0C, 0x0F))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let color = if self.status_is_error {
                        DANGER_RED
                    } else if self.busy {
                        accent
                    } else {
                        TEXT_SECONDARY
                    };
                    ui.label(RichText::new(&self.status_message).size(12.0).color(color));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let checking = matches!(
                            self.update_status,
                            UpdateStatus::Checking | UpdateStatus::Downloading { .. }
                        );
                        let upd_label = if matches!(self.update_status, UpdateStatus::Checking) {
                            "检查中...".to_string()
                        } else {
                            format!("v{} · 检查更新", updater::CURRENT_VERSION)
                        };
                        if ui
                            .add_enabled(!checking, small_btn(&upd_label))
                            .clicked()
                        {
                            self.start_update_check(ctx, true);
                        }
                        ui.add_space(6.0);
                        let mut auto_flag = self.auto_refresh_battery.load(Ordering::Relaxed);
                        if ui.checkbox(&mut auto_flag, "60s 自动电量").changed() {
                            self.auto_refresh_battery
                                .store(auto_flag, Ordering::Relaxed);
                        }
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.close_to_tray, "隐藏到托盘");
                    });
                });
            });

        // Main scrollable content
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG_APP)
                    .inner_margin(Margin::same(16)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;
                        self.draw_update_banner(ctx, ui);
                        self.draw_header_card(ctx, ui);
                        self.draw_dpi_card(ui);
                        self.draw_polling_rate_card(ui);
                        self.draw_power_card(ui);
                        self.draw_win_pointer_card(ui);
                    });
            });
    }
}

fn relaunch_as_admin() -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径：{}", e))?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let ret = unsafe {
        ShellExecuteW(
            0,
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if ret <= 32 {
        return Err(format!("以管理员身份启动失败（代码 {}）", ret));
    }
    Ok(())
}

fn draw_pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 34);
    egui::Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, color))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(color));
        });
}

fn small_btn(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(12.0).color(TEXT_PRIMARY))
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(0.0, 26.0))
}

fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_CARD;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    let (r, g, b) = Brand::Razer.accent_rgb();
    let (dr, dg, db) = Brand::Razer.accent_dim_rgb();
    let accent = Color32::from_rgb(r, g, b);
    let dim = Color32::from_rgb(dr, dg, db);
    visuals.selection.bg_fill = dim;
    visuals.selection.stroke = Stroke::new(1.0_f32, accent);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x26, 0x2F, 0x3A);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, accent);
    visuals.widgets.active.bg_fill = dim;
    visuals.widgets.active.bg_stroke = Stroke::new(1.2_f32, accent);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    ctx.set_visuals(visuals);
}
