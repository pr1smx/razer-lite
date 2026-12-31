//! Background HID worker thread with multi-brand device management,
//! Corsair DPI persistence & keep-alive heartbeat, polling-rate re-enumeration
//! handling, independent 60s battery polling, and system tray sync.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::drivers::{open_device, scan_all_devices, FoundDevice};
use crate::model::{
    format_dpi, Brand, DeniedDevice, DetectedDevice, DpiPair, DpiStages, DriverError,
    MouseSnapshot,
};
use crate::tray::{TrayHandle, TrayState};

const AUTO_BATTERY_INTERVAL: Duration = Duration::from_secs(60);
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum WorkerCmd {
    RefreshAll,
    RefreshBattery,
    KeepAlive,
    SelectDevice(String),
    ApplyDpiStages(DpiStages),
    SetPollingHz(u16),
    SetIdleSecs(u16),
    SetLowBatteryPct(u8),
    SetAngleSnap(bool),
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct WorkerEvent {
    pub connected: bool,
    pub needs_admin: bool,
    pub snapshot: Option<MouseSnapshot>,
    pub available_devices: Vec<DetectedDevice>,
    pub denied_devices: Vec<DeniedDevice>,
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
            .name("mouse-hid-worker".to_string())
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

fn corsair_dpi_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("MouseLite").join("corsair_dpi.json"))
}

fn load_corsair_dpi_map() -> HashMap<String, (u16, u16)> {
    let Some(path) = corsair_dpi_config_path() else {
        return HashMap::new();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_corsair_dpi_map(map: &HashMap<String, (u16, u16)>) {
    let Some(path) = corsair_dpi_config_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(map) {
        let _ = fs::write(path, json);
    }
}

fn snapshot_to_tray(snap: &MouseSnapshot) -> TrayState {
    TrayState {
        connected: true,
        needs_admin: false,
        sleeping: snap.sleeping,
        charging: snap.battery_status.is_charging(),
        device_name: snap.device_name.clone(),
        battery_pct: snap.battery_pct,
        dpi_text: snap.current_dpi.map(format_dpi).unwrap_or_default(),
        polling_hz: snap.polling_hz,
    }
}

fn emit(tx: &Sender<WorkerEvent>, ctx: &egui::Context, evt: WorkerEvent) {
    let _ = tx.send(evt);
    ctx.request_repaint();
}

fn emit_busy(
    tx: &Sender<WorkerEvent>,
    ctx: &egui::Context,
    available: &[DetectedDevice],
    denied: &[DeniedDevice],
    msg: impl Into<String>,
) {
    emit(
        tx,
        ctx,
        WorkerEvent {
            connected: !available.is_empty(),
            needs_admin: available.is_empty() && !denied.is_empty(),
            snapshot: None,
            available_devices: available.to_vec(),
            denied_devices: denied.to_vec(),
            message: msg.into(),
            is_error: false,
            busy: true,
        },
    );
}

fn pick_device<'a>(
    devices: &'a [FoundDevice],
    selected_id: Option<&str>,
) -> Option<&'a FoundDevice> {
    if let Some(id) = selected_id {
        if let Some(found) = devices.iter().find(|d| d.device_id() == id) {
            return Some(found);
        }
    }
    devices.first()
}

fn reapply_saved_corsair_dpi_if_needed(
    dev: &dyn crate::model::MouseDriver,
    snap: &mut MouseSnapshot,
    dpi_map: &HashMap<String, (u16, u16)>,
) {
    if dev.brand() != Brand::Corsair || snap.sleeping {
        return;
    }
    let Some(&(sx, sy)) = dpi_map.get(dev.device_id()) else {
        return;
    };
    let saved = DpiPair { x: sx, y: sy };
    if snap.current_dpi == Some(saved) {
        return;
    }
    if dev.set_dpi_stages(&DpiStages::single(saved)).is_ok() {
        snap.current_dpi = Some(saved);
        snap.dpi_stages = Some(DpiStages::single(saved));
    }
}

fn worker_loop(
    rx: Receiver<WorkerCmd>,
    tx: Sender<WorkerEvent>,
    ctx: egui::Context,
    tray: TrayHandle,
    auto_refresh: Arc<AtomicBool>,
) {
    let mut cached_snapshot: Option<MouseSnapshot> = None;
    let mut selected_device_id: Option<String> = None;
    let mut corsair_dpi_map = load_corsair_dpi_map();
    let mut last_battery_poll = Instant::now();
    let mut last_keep_alive = Instant::now();

    loop {
        let cmd = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(c) => c,
            Err(RecvTimeoutError::Timeout) => {
                if auto_refresh.load(Ordering::Relaxed)
                    && last_battery_poll.elapsed() >= AUTO_BATTERY_INTERVAL
                {
                    last_battery_poll = Instant::now();
                    last_keep_alive = Instant::now();
                    WorkerCmd::RefreshBattery
                } else if last_keep_alive.elapsed() >= KEEP_ALIVE_INTERVAL
                    && cached_snapshot
                        .as_ref()
                        .is_some_and(|s| s.brand == Brand::Corsair && !s.sleeping)
                {
                    last_keep_alive = Instant::now();
                    WorkerCmd::KeepAlive
                } else {
                    continue;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if matches!(cmd, WorkerCmd::Shutdown) {
            break;
        }

        if let WorkerCmd::SelectDevice(ref id) = cmd {
            selected_device_id = Some(id.clone());
        }

        let scan = scan_all_devices();
        let available: Vec<DetectedDevice> = scan.devices.iter().map(|d| d.summary()).collect();
        let denied = scan.denied.clone();
        let last_available = available.clone();
        let last_denied = denied.clone();

        let Some(target) = pick_device(&scan.devices, selected_device_id.as_deref()) else {
            let (needs_admin, message) = if let Some(d) = denied.first() {
                (
                    true,
                    format!(
                        "已检测到 {} {} (PID 0x{:04X})，但缺少 HID 控制权限，请点击右上角以管理员身份重启",
                        d.brand.display_name(),
                        d.name,
                        d.pid
                    ),
                )
            } else {
                (false, DriverError::NotFound.to_string())
            };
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
                    available_devices: available,
                    denied_devices: denied,
                    message,
                    is_error: true,
                    busy: false,
                },
            );
            continue;
        };

        selected_device_id = Some(target.device_id().to_string());

        let dev = match open_device(target) {
            Ok(d) => d,
            Err(e) => {
                let needs_admin = matches!(e, DriverError::PermissionDenied { .. });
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
                        available_devices: available,
                        denied_devices: denied,
                        message: e.to_string(),
                        is_error: true,
                        busy: false,
                    },
                );
                continue;
            }
        };

        match cmd {
            WorkerCmd::KeepAlive => {
                if dev.brand() == Brand::Corsair {
                    dev.keep_alive();
                }
            }
            WorkerCmd::RefreshAll | WorkerCmd::SelectDevice(_) => {
                emit_busy(&tx, &ctx, &last_available, &last_denied, "正在读取鼠标状态...");
                let mut snap = dev.read_snapshot();
                reapply_saved_corsair_dpi_if_needed(dev.as_ref(), &mut snap, &corsair_dpi_map);
                if snap.battery_pct.is_none() {
                    if let Some(prev) = &cached_snapshot {
                        if prev.device_id == snap.device_id {
                            snap.battery_pct = prev.battery_pct;
                            snap.battery_status = prev.battery_status;
                        }
                    }
                }
                let msg = if snap.sleeping {
                    format!(
                        "已连接 {}（鼠标休眠中，晃动鼠标后点刷新）",
                        snap.device_name
                    )
                } else {
                    let bat_txt = snap
                        .battery_pct
                        .map(|p| {
                            if snap.battery_status.is_charging() {
                                format!("{}% 充电中", p)
                            } else {
                                format!("{}%", p)
                            }
                        })
                        .unwrap_or_else(|| "--".to_string());
                    format!("已连接 {} · 电量 {}", snap.device_name, bat_txt)
                };
                tray.update_state(snapshot_to_tray(&snap));
                cached_snapshot = Some(snap.clone());
                last_battery_poll = Instant::now();
                last_keep_alive = Instant::now();
                emit(
                    &tx,
                    &ctx,
                    WorkerEvent {
                        connected: true,
                        needs_admin: false,
                        snapshot: Some(snap),
                        available_devices: available,
                        denied_devices: denied,
                        message: msg,
                        is_error: false,
                        busy: false,
                    },
                );
            }
            WorkerCmd::RefreshBattery => match dev.read_battery() {
                Ok((pct, status)) => {
                    if dev.brand() == Brand::Corsair {
                        dev.keep_alive();
                    }
                    let mut snap = if let Some(ref mut cached) = cached_snapshot {
                        if cached.device_id == dev.device_id() {
                            cached.battery_pct = Some(pct);
                            cached.battery_status = status;
                            cached.sleeping = false;
                            cached.clone()
                        } else {
                            let mut fresh = dev.read_snapshot();
                            fresh.battery_pct = Some(pct);
                            fresh.battery_status = status;
                            fresh
                        }
                    } else {
                        let mut fresh = dev.read_snapshot();
                        fresh.battery_pct = Some(pct);
                        fresh.battery_status = status;
                        fresh
                    };
                    reapply_saved_corsair_dpi_if_needed(dev.as_ref(), &mut snap, &corsair_dpi_map);
                    tray.update_state(snapshot_to_tray(&snap));
                    cached_snapshot = Some(snap.clone());
                    let msg = if status.is_charging() {
                        format!("电量已自动更新：{}%（充电中）", pct)
                    } else {
                        format!("电量已自动更新：{}%", pct)
                    };
                    emit(
                        &tx,
                        &ctx,
                        WorkerEvent {
                            connected: true,
                            needs_admin: false,
                            snapshot: Some(snap),
                            available_devices: available,
                            denied_devices: denied,
                            message: msg,
                            is_error: false,
                            busy: false,
                        },
                    );
                }
                Err(DriverError::DeviceSleeping) => {
                    if let Some(ref mut cached) = cached_snapshot {
                        cached.sleeping = true;
                        tray.update_state(snapshot_to_tray(cached));
                    }
                }
                Err(_) => {}
            },
            WorkerCmd::ApplyDpiStages(stages) => {
                emit_busy(&tx, &ctx, &last_available, &last_denied, "正在写入 DPI 设置到鼠标...");
                match dev.set_dpi_stages(&stages) {
                    Ok(()) => {
                        if dev.brand() == Brand::Corsair {
                            if let Some(pair) =
                                stages.active_pair().or_else(|| stages.stages.first().copied())
                            {
                                corsair_dpi_map.insert(dev.device_id().to_string(), (pair.x, pair.y));
                                save_corsair_dpi_map(&corsair_dpi_map);
                            }
                        }
                        let snap = dev.read_snapshot();
                        let active_text = snap
                            .current_dpi
                            .map(format_dpi)
                            .unwrap_or_else(|| "已应用".to_string());
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        last_keep_alive = Instant::now();
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                available_devices: available,
                                denied_devices: denied,
                                message: format!("DPI 已写入鼠标（当前 {}）", active_text),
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
                                available_devices: available,
                                denied_devices: denied,
                                message: format!("写入 DPI 失败：{}", e),
                                is_error: true,
                                busy: false,
                            },
                        );
                    }
                }
            }
            WorkerCmd::SetPollingHz(hz) => {
                emit_busy(
                    &tx,
                    &ctx,
                    &last_available,
                    &last_denied,
                    format!("正在切换回报率至 {} Hz...", hz),
                );
                let is_corsair = dev.brand() == Brand::Corsair;
                let dev_id = dev.device_id().to_string();
                let set_res = dev.set_polling_hz(hz);
                if set_res.is_ok() {
                    let fresh_snap = if is_corsair {
                        // Drop old HID handle immediately because Corsair dongle re-enumerates USB.
                        drop(dev);
                        thread::sleep(Duration::from_millis(700));
                        let mut reconnected = None;
                        for _ in 0..8 {
                            let rescan = scan_all_devices();
                            if let Some(found) = pick_device(&rescan.devices, Some(&dev_id)) {
                                if let Ok(new_dev) = open_device(found) {
                                    let mut snap = new_dev.read_snapshot();
                                    if !snap.sleeping && snap.polling_hz.is_some() {
                                        reapply_saved_corsair_dpi_if_needed(
                                            new_dev.as_ref(),
                                            &mut snap,
                                            &corsair_dpi_map,
                                        );
                                        reconnected = Some(snap);
                                        break;
                                    }
                                }
                            }
                            thread::sleep(Duration::from_millis(400));
                        }
                        reconnected
                    } else {
                        Some(dev.read_snapshot())
                    };

                    if let Some(snap) = fresh_snap {
                        let shown_hz = snap.polling_hz.unwrap_or(hz);
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        last_keep_alive = Instant::now();
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                available_devices: available,
                                denied_devices: denied,
                                message: format!("回报率已切换为 {} Hz", shown_hz),
                                is_error: false,
                                busy: false,
                            },
                        );
                    } else {
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: cached_snapshot.clone(),
                                available_devices: available,
                                denied_devices: denied,
                                message: format!(
                                    "回报率已切换为 {} Hz（接收器正在重连，请稍后点刷新）",
                                    hz
                                ),
                                is_error: false,
                                busy: false,
                            },
                        );
                    }
                } else if let Err(e) = set_res {
                    emit(
                        &tx,
                        &ctx,
                        WorkerEvent {
                            connected: true,
                            needs_admin: false,
                            snapshot: cached_snapshot.clone(),
                            available_devices: available,
                            denied_devices: denied,
                            message: format!("设置回报率失败：{}", e),
                            is_error: true,
                            busy: false,
                        },
                    );
                }
            }
            WorkerCmd::SetIdleSecs(secs) => {
                let mins = (secs + 30) / 60;
                emit_busy(
                    &tx,
                    &ctx,
                    &last_available,
                    &last_denied,
                    format!("正在设置休眠时间为 {} 分钟...", mins),
                );
                match dev.set_idle_secs(secs) {
                    Ok(()) => {
                        let mut snap = dev.read_snapshot();
                        reapply_saved_corsair_dpi_if_needed(dev.as_ref(), &mut snap, &corsair_dpi_map);
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                available_devices: available,
                                denied_devices: denied,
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
                                available_devices: available,
                                denied_devices: denied,
                                message: format!("设置休眠时间失败：{}", e),
                                is_error: true,
                                busy: false,
                            },
                        );
                    }
                }
            }
            WorkerCmd::SetLowBatteryPct(pct) => {
                emit_busy(
                    &tx,
                    &ctx,
                    &last_available,
                    &last_denied,
                    format!("正在设置低电量提醒为 {}%...", pct),
                );
                match dev.set_low_battery_pct(pct) {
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
                                available_devices: available,
                                denied_devices: denied,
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
                                available_devices: available,
                                denied_devices: denied,
                                message: format!("设置低电量提醒失败：{}", e),
                                is_error: true,
                                busy: false,
                            },
                        );
                    }
                }
            }
            WorkerCmd::SetAngleSnap(enabled) => {
                let label = if enabled { "开启" } else { "关闭" };
                emit_busy(
                    &tx,
                    &ctx,
                    &last_available,
                    &last_denied,
                    format!("正在{}直线修正...", label),
                );
                match dev.set_angle_snap(enabled) {
                    Ok(()) => {
                        let mut snap = dev.read_snapshot();
                        reapply_saved_corsair_dpi_if_needed(dev.as_ref(), &mut snap, &corsair_dpi_map);
                        tray.update_state(snapshot_to_tray(&snap));
                        cached_snapshot = Some(snap.clone());
                        emit(
                            &tx,
                            &ctx,
                            WorkerEvent {
                                connected: true,
                                needs_admin: false,
                                snapshot: Some(snap),
                                available_devices: available,
                                denied_devices: denied,
                                message: format!("直线修正（Angle Snapping）已{}", label),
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
                                available_devices: available,
                                denied_devices: denied,
                                message: format!("设置直线修正失败：{}", e),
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
