//! Dark Razer-inspired egui application UI with minimize-to-tray support.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;

use egui::{Align, Color32, CornerRadius, FontId, Layout, Margin, RichText, Stroke, Vec2};
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, ShowWindow, SW_HIDE};

use crate::protocol::{
    low_bat_raw_to_pct, DpiPair, DpiStages, MouseSnapshot, PollingRate, MAX_DPI_STAGES, MIN_DPI,
};
use crate::tray::TrayController;
use crate::win_mouse::{
    read_win_mouse_settings, set_win_enhance_precision, set_win_mouse_speed, WinMouseSettings,
};
use crate::worker::{HidWorker, WorkerCmd};
use crate::WINDOW_TITLE;

// Color palette
const BG_APP: Color32 = Color32::from_rgb(0x0C, 0x0E, 0x11);
const BG_CARD: Color32 = Color32::from_rgb(0x15, 0x19, 0x1F);
const BG_ELEVATED: Color32 = Color32::from_rgb(0x1D, 0x23, 0x2B);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x27, 0x30, 0x3B);
const RAZER_GREEN: Color32 = Color32::from_rgb(0x44, 0xD6, 0x2C);
const RAZER_GREEN_DIM: Color32 = Color32::from_rgb(0x21, 0x4A, 0x1C);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF1, 0xF5, 0xF9);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x94, 0xA3, 0xB8);
const WARN_AMBER: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
const DANGER_RED: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);

const DPI_PRESETS: &[u16] = &[400, 800, 1200, 1600, 2400, 3200, 6400];
const IDLE_PRESETS_MIN: &[u16] = &[1, 3, 5, 10, 15];
const LOW_BAT_PRESETS: &[u8] = &[5, 10, 15, 20, 25];

pub struct RazerLiteApp {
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
    status_message: String,
    status_is_error: bool,

    // Editable DPI draft state
    draft_stages: Option<DpiStages>,
    selected_stage: usize, // 0-based index into draft_stages.stages
    split_xy: bool,

    // Idle time draft (in minutes, 1..=15)
    draft_idle_min: u16,

    // Windows pointer settings
    win_mouse: WinMouseSettings,
    win_mouse_error: Option<String>,

    // Shared with background worker so 60s polling keeps running while hidden in tray.
    auto_refresh_battery: Arc<AtomicBool>,
}

impl RazerLiteApp {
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
            status_message: "正在搜索雷蛇鼠标...".to_string(),
            status_is_error: false,
            draft_stages: None,
            selected_stage: 0,
            split_xy: false,
            draft_idle_min: 5,
            win_mouse,
            win_mouse_error,
            auto_refresh_battery,
        }
    }

    fn sync_draft_from_snapshot(&mut self, snap: &MouseSnapshot) {
        if let Some(ref hw_stages) = snap.dpi_stages {
            self.draft_stages = Some(hw_stages.clone());
            let active_idx = hw_stages.active_stage.saturating_sub(1) as usize;
            self.selected_stage = active_idx.min(hw_stages.stages.len().saturating_sub(1));
            if let Some(p) = hw_stages.stages.get(self.selected_stage) {
                self.split_xy = !p.is_linked();
            }
        }
        if let Some(idle_secs) = snap.idle_secs {
            self.draft_idle_min = ((idle_secs + 30) / 60).clamp(1, 15);
        }
    }

    fn is_dpi_dirty(&self) -> bool {
        match (&self.draft_stages, self.snapshot.as_ref().and_then(|s| s.dpi_stages.as_ref())) {
            (Some(draft), Some(hw)) => draft != hw,
            _ => false,
        }
    }

    fn max_dpi(&self) -> u16 {
        self.snapshot.as_ref().map(|s| s.max_dpi).unwrap_or(18_000)
    }

    fn process_worker_events(&mut self) {
        let events = self.worker.drain_events();
        for evt in events {
            self.connected = evt.connected;
            self.needs_admin = evt.needs_admin;
            self.busy = evt.busy;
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

    fn card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
        egui::Frame::NONE
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(16))
            .show(ui, add_contents)
            .inner
    }

    fn draw_header_card(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        Self::card(ui, |ui| {
            ui.horizontal(|ui| {
                // Brand badge
                let (rect, _) = ui.allocate_exact_size(Vec2::new(42.0, 42.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(10), RAZER_GREEN_DIM);
                ui.painter()
                    .rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.5_f32, RAZER_GREEN), egui::StrokeKind::Inside);
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "R",
                    FontId::proportional(22.0),
                    RAZER_GREEN,
                );

                ui.add_space(10.0);

                ui.vertical(|ui| {
                    let title = if let Some(s) = self.snapshot.as_ref() {
                        s.device_name.as_str()
                    } else if self.needs_admin {
                        "需要管理员权限"
                    } else if self.busy {
                        "正在检测雷蛇鼠标..."
                    } else {
                        "未检测到雷蛇鼠标"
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
                        } else {
                            ("在线 · 2.4G", RAZER_GREEN)
                        };
                        draw_pill(ui, pill_text, pill_color);
                    });

                    let meta = match &self.snapshot {
                        Some(s) => {
                            let fw = if s.firmware.is_empty() { "--" } else { &s.firmware };
                            let ser = if s.serial.is_empty() { "--" } else { &s.serial };
                            format!("PID 0x{:04X}  ·  固件 {}  ·  S/N {}", s.pid, fw, ser)
                        }
                        None if self.needs_admin => {
                            "已检测到雷蛇鼠标，但 Windows 限制普通权限进程读写鼠标 HID 控制接口"
                                .to_string()
                        }
                        None if self.busy => "正在扫描 USB HID 接口...".to_string(),
                        None => "请确认 2.4GHz 接收器已插入 USB 接口".to_string(),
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

                    if self.needs_admin {
                        let elev_btn = egui::Button::new(
                            RichText::new("以管理员身份重启")
                                .size(13.0)
                                .strong()
                                .color(Color32::BLACK),
                        )
                        .fill(RAZER_GREEN)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(132.0, 32.0));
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

            // Battery bar
            if let Some(pct) = self.snapshot.as_ref().and_then(|s| s.battery_pct) {
                ui.add_space(14.0);
                let bat_color = if pct > 50 {
                    RAZER_GREEN
                } else if pct >= 20 {
                    WARN_AMBER
                } else {
                    DANGER_RED
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("电池电量").size(12.5).color(TEXT_SECONDARY));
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
        let max_dpi = self.max_dpi();
        let dirty = self.is_dpi_dirty();
        let hw_current = self.snapshot.as_ref().and_then(|s| s.current_dpi);

        Self::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("DPI 档位管理").size(15.0).strong().color(TEXT_PRIMARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(cur) = hw_current {
                        let txt = if cur.is_linked() {
                            format!("当前 {} DPI", cur.x)
                        } else {
                            format!("当前 {}×{} DPI", cur.x, cur.y)
                        };
                        ui.label(RichText::new(txt).size(15.0).strong().color(RAZER_GREEN));
                    }
                });
            });
            ui.add_space(10.0);

            if self.draft_stages.is_none() {
                ui.label(
                    RichText::new("暂未读取到板载 DPI 档位，请唤醒鼠标后点击右上角“刷新”。")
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

                // Stage count toolbar
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("板载档位数：{}/{}", count, MAX_DPI_STAGES))
                            .size(12.5)
                            .color(TEXT_SECONDARY),
                    );
                    if ui
                        .add_enabled(count < MAX_DPI_STAGES, small_btn("＋ 新增档位"))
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

                // Horizontal stage cards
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
                            RAZER_GREEN_DIM
                        } else if is_selected {
                            Color32::from_rgb(0x21, 0x29, 0x34)
                        } else {
                            BG_ELEVATED
                        };
                        let stroke = if is_active {
                            Stroke::new(1.8_f32, RAZER_GREEN)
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
                            if is_active { RAZER_GREEN } else { TEXT_SECONDARY },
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

                if add_stage && draft.stages.len() < MAX_DPI_STAGES {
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

                // Selected stage editor
                let sel = self.selected_stage.min(draft.stages.len() - 1);
                let mut pair = draft.stages[sel];

                egui::Frame::NONE
                    .fill(BG_ELEVATED)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("编辑 档位 {}", sel + 1))
                                    .size(13.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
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
                                        .step_by(50.0)
                                        .show_value(false),
                                );
                                let dv = ui.add(
                                    egui::DragValue::new(&mut v)
                                        .range(MIN_DPI..=max_dpi)
                                        .speed(50.0),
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
                                        .step_by(50.0)
                                        .show_value(false),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut pair.x)
                                        .range(MIN_DPI..=max_dpi)
                                        .speed(50.0),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Y 轴").size(12.5).color(TEXT_SECONDARY));
                                ui.spacing_mut().slider_width =
                                    (ui.available_width() - 115.0).max(120.0);
                                ui.add(
                                    egui::Slider::new(&mut pair.y, MIN_DPI..=max_dpi)
                                        .step_by(50.0)
                                        .show_value(false),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut pair.y)
                                        .range(MIN_DPI..=max_dpi)
                                        .speed(50.0),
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
                                .fill(if active_preset { RAZER_GREEN } else { BG_CARD })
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

            // Unsaved changes bar
            if dirty {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("● 有未保存的 DPI 修改（提示：双击档位可切换激活档）")
                            .size(12.5)
                            .color(WARN_AMBER),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let apply_btn = egui::Button::new(
                            RichText::new("写入板载内存")
                                .size(13.0)
                                .strong()
                                .color(Color32::BLACK),
                        )
                        .fill(RAZER_GREEN)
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
        let current = self.snapshot.as_ref().and_then(|s| s.polling_rate);
        Self::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("回报率（轮询率）").size(15.0).strong().color(TEXT_PRIMARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("点击立即写入")
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                    );
                });
            });
            ui.add_space(10.0);

            let gap = 10.0;
            let btn_w = ((ui.available_width() - gap * 2.0) / 3.0).max(90.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for rate in PollingRate::ALL {
                    let selected = current == Some(rate);
                    let sub = match rate {
                        PollingRate::Hz125 => "省电 · 8 ms",
                        PollingRate::Hz500 => "均衡 · 2 ms",
                        PollingRate::Hz1000 => "电竞 · 1 ms",
                    };
                    let fill = if selected { RAZER_GREEN_DIM } else { BG_ELEVATED };
                    let stroke = if selected {
                        Stroke::new(1.8_f32, RAZER_GREEN)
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
                        format!("{} Hz", rate.hz()),
                        FontId::proportional(15.5),
                        if selected { RAZER_GREEN } else { TEXT_PRIMARY },
                    );
                    ui.painter().text(
                        egui::pos2(rect.center().x, rect.min.y + 39.0),
                        egui::Align2::CENTER_CENTER,
                        sub,
                        FontId::proportional(11.5),
                        TEXT_SECONDARY,
                    );
                    if resp.clicked() && !selected {
                        self.worker.send(WorkerCmd::SetPollingRate(rate));
                    }
                }
            });
        });
    }

    fn draw_power_card(&mut self, ui: &mut egui::Ui) {
        let hw_idle_secs = self.snapshot.as_ref().and_then(|s| s.idle_secs);
        let hw_low_bat_pct = self
            .snapshot
            .as_ref()
            .and_then(|s| s.low_battery_raw)
            .map(low_bat_raw_to_pct);

        Self::card(ui, |ui| {
            ui.label(RichText::new("电源与节能").size(15.0).strong().color(TEXT_PRIMARY));
            ui.add_space(10.0);

            // Idle sleep timeout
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
                ui.add(egui::Slider::new(&mut self.draft_idle_min, 1..=15).suffix(" 分钟"));
                let apply_btn = egui::Button::new(
                    RichText::new("应用").size(12.5).color(Color32::BLACK),
                )
                .fill(RAZER_GREEN)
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
            ui.horizontal(|ui| {
                for &m in IDLE_PRESETS_MIN {
                    let active = self.draft_idle_min == m;
                    let btn = egui::Button::new(
                        RichText::new(format!("{}分", m)).size(12.0).color(if active {
                            RAZER_GREEN
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(if active { RAZER_GREEN_DIM } else { BG_ELEVATED })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if active { RAZER_GREEN } else { BORDER_SUBTLE },
                    ))
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(48.0, 24.0));
                    if ui.add(btn).clicked() {
                        self.draft_idle_min = m;
                    }
                }
            });

            ui.add_space(14.0);
            ui.separator();
            ui.add_space(10.0);

            // Low battery warning threshold
            ui.horizontal(|ui| {
                ui.label(RichText::new("低电量提醒阈值").size(13.0).color(TEXT_SECONDARY));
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
                            RAZER_GREEN
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(if selected { RAZER_GREEN_DIM } else { BG_ELEVATED })
                    .stroke(Stroke::new(
                        if selected { 1.6_f32 } else { 1.0_f32 },
                        if selected { RAZER_GREEN } else { BORDER_SUBTLE },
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

impl Drop for RazerLiteApp {
    fn drop(&mut self) {
        self.tray.shutdown();
    }
}

impl RazerLiteApp {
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

impl eframe::App for RazerLiteApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ensure_main_hwnd();
        self.process_worker_events();

        // Intercept window close button: hide to system tray instead of exiting.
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
                        "Razer Lite 已最小化到托盘",
                        "鼠标电量会在右下角托盘持续更新，左键点击可恢复窗口。",
                    );
                }
            } else {
                self.tray.shutdown();
            }
        }

        // Bottom status bar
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
                        RAZER_GREEN
                    } else {
                        TEXT_SECONDARY
                    };
                    ui.label(RichText::new(&self.status_message).size(12.0).color(color));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut auto_flag = self.auto_refresh_battery.load(Ordering::Relaxed);
                        if ui
                            .checkbox(&mut auto_flag, "每 60 秒自动刷新电量")
                            .changed()
                        {
                            self.auto_refresh_battery
                                .store(auto_flag, Ordering::Relaxed);
                        }
                        ui.add_space(10.0);
                        ui.checkbox(&mut self.close_to_tray, "关闭时隐藏到托盘");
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
    use std::os::windows::ffi::OsStrExt;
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
    visuals.selection.bg_fill = RAZER_GREEN_DIM;
    visuals.selection.stroke = Stroke::new(1.0_f32, RAZER_GREEN);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x26, 0x2F, 0x3A);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, RAZER_GREEN);
    visuals.widgets.active.bg_fill = RAZER_GREEN_DIM;
    visuals.widgets.active.bg_stroke = Stroke::new(1.2_f32, RAZER_GREEN);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    ctx.set_visuals(visuals);
}
