//! Background HID worker thread with independent 60s battery polling and tray sync.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::hid_win::{HidError, RazerHidDevice};
use crate::protocol::{low_bat_pct_to_raw, DpiStages, MouseSnapshot, PollingRate};
use crate::tray::{TrayHandle, TrayState};

const AUTO_BATTERY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum WorkerCmd {
    RefreshAll,
    RefreshBattery,
    ApplyDpiStages(DpiStages),
    SetPollingRate(PollingRate),
    SetIdleSecs(u16),
    SetLowBatteryPct(u8),
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct WorkerEvent {
    pub connected: bool,
    pub needs_admin: bool,
    pub snapshot: Option<MouseSnapshot>,
    pub message: String,
    pub is_error: bool,
    pub busy: bool,
}

pub struct HidWorker {
    tx: Sender<WorkerCmd>,
    rx: Receiver<WorkerEvent>,
    join: Option<JoinHandle<()>>,
}

impl HidWorker {
    pub fn spawn(
        ctx: egui::Context,
        tray: TrayHandle,
        auto_refresh: Arc<AtomicBool>,
    ) -> (Self, Sender<WorkerCmd>) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (evt_tx, evt_rx) = mpsc::channel::<WorkerEvent>();
        let external_tx = cmd_tx.clone();

        let join = thread::Builder::new()
            .name("razer-hid-worker".to_string())
            .spawn(move || worker_loop(cmd_rx, evt_tx, ctx, tray, auto_refresh))
            .expect("failed to spawn HID worker thread");

        (
            Self {
                tx: cmd_tx,
                rx: evt_rx,
                join: Some(join),
            },
            external_tx,
        )
    }

    pub fn send(&self, cmd: WorkerCmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn drain_events(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(evt) = self.rx.try_recv() {
            out.push(evt);
        }
        out
    }
}

impl Drop for HidWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCmd::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn snapshot_to_tray(snap: &MouseSnapshot) -> TrayState {
    let dpi_text = snap
        .current_dpi
        .map(|p| {
            if p.is_linked() {
                format!("{} DPI", p.x)
            } else {
                format!("{}×{} DPI", p.x, p.y)
            }
        })
        .unwrap_or_default();
    TrayState {
        connected: true,
        needs_admin: false,
        sleeping: snap.sleeping,
        device_name: snap.device_name.clone(),
        battery_pct: snap.battery_pct,
        dpi_text,
        polling_hz: snap.polling_rate.map(|r| r.hz()),
    }
}

fn emit(tx: &Sender<WorkerEvent>, ctx: &egui::Context, evt: WorkerEvent) {
    let _ = tx.send(evt);
    ctx.request_repaint();
}

fn emit_busy(tx: &Sender<WorkerEvent>, ctx: &egui::Context, msg: impl Into<String>) {
    emit(
        tx,
        ctx,
        WorkerEvent {
            connected: true,
            needs_admin: false,
            snapshot: None,
            message: msg.into(),
            is_error: false,
            busy: true,
        },
    );
}

fn worker_loop(
    rx: Receiver<WorkerCmd>,
    tx: Sender<WorkerEvent>,
    ctx: egui::Context,
    tray: TrayHandle,
    auto_refresh: Arc<AtomicBool>,
) {
    let mut cached_snapshot: Option<MouseSnapshot> = None;
    let mut last_battery_poll = Instant::now();

    loop {
        let cmd = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(c) => c,
            Err(RecvTimeoutError::Timeout) => {
                if auto_refresh.load(Ordering::Relaxed)
                    && last_battery_poll.elapsed() >= AUTO_BATTERY_INTERVAL
                {
                    last_battery_poll = Instant::now();
                    WorkerCmd::RefreshBattery
                } else {
                    continue;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if matches!(cmd, WorkerCmd::Shutdown) {
            break;
        }

        let dev = match RazerHidDevice::open_first() {
            Ok(d) => d,
            Err(e) => {
                let needs_admin = matches!(e, HidError::PermissionDenied { .. });
                cached_snapshot = None;
                tray.update_state(TrayState {
                    connected: false,
                    needs_admin,
                    ..TrayState::default()
                });
                emit(
                    &tx,
                    &ctx,
                    WorkerEvent {
                        connected: false,
                        needs_admin,
                        snapshot: None,
                        message: e.to_string(),
                        is_error: true,
                        busy: false,
                    },
                );
                continue;
            }
        };

        match cmd {
            WorkerCmd::RefreshAll => {
                emit_busy(&tx, &ctx, "正在读取鼠标状态...");
                let mut snap = dev.read_snapshot();
                // Keep last known battery if device was momentarily asleep during refresh.
                if snap.battery_pct.is_none() {
                    if let Some(prev) = &cached_snapshot {
                        snap.battery_pct = prev.battery_pct;
                        snap.battery_raw = prev.battery_raw;
                    }
                }
                let msg = if snap.sleeping {
                    "已连接接收器（部分参数因鼠标休眠未返回，晃动鼠标后重试）".to_string()
                } else {
                    format!(
                        "已连接 {} · 电量 {}%",
                        snap.device_name,
                        snap.battery_pct
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "--".to_string())
                    )
                };
                tray.update_state(snapshot_to_tray(&snap));
                cached_snapshot = Some(snap.clone());
                last_battery_poll = Instant::now();
                emit(
                    &tx,
                    &ctx,
                    WorkerEvent {
                        connected: true,
                        needs_admin: false,
                        snapshot: Some(snap),
                        message: msg,
                        is_error: false,
                        busy: false,
                    },
                );
            }
            WorkerCmd::RefreshBattery => match dev.read_battery() {
                Ok((raw, pct)) => {
                    let snap = if let Some(ref mut cached) = cached_snapshot {
                        cached.battery_raw = Some(raw);
                        cached.battery_pct = Some(pct);
                        cached.sleeping = false;
                        cached.clone()
                    } else {
                        let mut fresh = dev.read_snapshot();
                        fresh.battery_raw = Some(raw);
                        fresh.battery_pct = Some(pct);
                        fresh
                    };
                    tray.update_state(snapshot_to_tray(&snap));
                    cached_snapshot = Some(snap.clone());
                    emit(
                        &tx,
                        &ctx,
                        WorkerEvent {
                            connected: true,
                            needs_admin: false,
                            snapshot: Some(snap),
                            message: format!("电量已自动更新：{}%", pct),
                            is_error: false,
                            busy: false,
                        },
                    );
                }
                Err(HidError::DeviceSleeping) => {
                    if let Some(ref mut cached) = cached_snapshot {
                        cached.sleeping = true;
                        tray.update_state(snapshot_to_tray(cached));
                    }
                }
                Err(_) => {}
            },
            WorkerCmd::ApplyDpiStages(stages) => {
                emit_busy(&tx, &ctx, "正在写入 DPI 档位到板载内存...");
                match dev.set_dpi_stages(&stages) {
                    Ok(()) => {
                        let snap = dev.read_snapshot();
                        let active_text = snap
                            .current_dpi
                            .map(|p| {
                                if p.is_linked() {
                                    format!("{} DPI", p.x)
                                } else {
                                    format!("{}×{} DPI", p.x, p.y)
                                }
                            })
                            .unwrap_or_else(|| "已应用".to_string());
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                message: format!("DPI 档位已写入板载内存（当前 {}）", active_text),
                                is_error: false,
                                busy: false,
                            },
                        );
                    }
                    Err(e) => {
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: cached_snapshot.clone(),
                                message: format!("写入 DPI 失败：{}", e),
                                is_error: true,
                                busy: false,
                            },
                        );
                    }
                }
            }
            WorkerCmd::SetPollingRate(rate) => {
                emit_busy(&tx, &ctx, format!("正在切换回报率至 {} Hz...", rate.hz()));
                match dev.set_polling_rate(rate) {
                    Ok(()) => {
                        let snap = dev.read_snapshot();
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                message: format!("回报率已切换为 {} Hz", rate.hz()),
                                is_error: false,
                                busy: false,
                            },
                        );
                    }
                    Err(e) => {
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: cached_snapshot.clone(),
                                message: format!("设置回报率失败：{}", e),
                                is_error: true,
                                busy: false,
                            },
                        );
                    }
                }
            }
            WorkerCmd::SetIdleSecs(secs) => {
                let mins = secs / 60;
                emit_busy(&tx, &ctx, format!("正在设置休眠时间为 {} 分钟...", mins));
                match dev.set_idle_time(secs) {
                    Ok(()) => {
                        let snap = dev.read_snapshot();
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                message: format!("休眠时间已设置为 {} 分钟 ({}s)", mins, secs),
                                is_error: false,
                                busy: false,
                            },
                        );
                    }
                    Err(e) => {
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: cached_snapshot.clone(),
                                message: format!("设置休眠时间失败：{}", e),
                                is_error: true,
                                busy: false,
                            },
                        );
                    }
                }
            }
            WorkerCmd::SetLowBatteryPct(pct) => {
                let raw = low_bat_pct_to_raw(pct);
                emit_busy(&tx, &ctx, format!("正在设置低电量提醒为 {}%...", pct));
                match dev.set_low_battery_threshold(raw) {
                    Ok(()) => {
                        let snap = dev.read_snapshot();
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                message: format!("低电量提醒阈值已设置为 {}%", pct),
                                is_error: false,
                                busy: false,
                            },
                        );
                    }
                    Err(e) => {
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: cached_snapshot.clone(),
                                message: format!("设置低电量提醒失败：{}", e),
                                is_error: true,
                                busy: false,
                            },
                        );
                    }
                }
            }
            WorkerCmd::Shutdown => break,
        }
    }
}
