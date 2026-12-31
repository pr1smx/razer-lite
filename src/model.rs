//! Brand-agnostic mouse data model and driver trait.

use std::fmt;

pub const MIN_DPI: u16 = 100;
pub const MAX_DPI_STAGES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Brand {
    Razer,
    Corsair,
}

impl Brand {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Razer => "Razer",
            Self::Corsair => "Corsair",
        }
    }

    pub fn badge_char(self) -> &'static str {
        match self {
            Self::Razer => "R",
            Self::Corsair => "C",
        }
    }

    pub fn accent_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Razer => (0x44, 0xD6, 0x2C),   // Razer green
            Self::Corsair => (0xFA, 0xCC, 0x15), // Corsair yellow
        }
    }

    pub fn accent_dim_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Razer => (0x21, 0x4A, 0x1C),
            Self::Corsair => (0x4A, 0x3D, 0x12),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatteryStatus {
    #[default]
    Unknown,
    Discharging,
    Charging,
    Full,
}

impl BatteryStatus {
    pub fn is_charging(self) -> bool {
        matches!(self, Self::Charging)
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Discharging => "使用中",
            Self::Charging => "充电中",
            Self::Full => "已充满",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DpiPair {
    pub x: u16,
    pub y: u16,
}

impl DpiPair {
    pub fn uniform(v: u16) -> Self {
        Self { x: v, y: v }
    }

    pub fn is_linked(&self) -> bool {
        self.x == self.y
    }

    pub fn clamped(&self, max_dpi: u16) -> Self {
        Self {
            x: self.x.clamp(MIN_DPI, max_dpi),
            y: self.y.clamp(MIN_DPI, max_dpi),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpiStages {
    /// 1-based index into `stages` (`1..=stages.len()`).
    pub active_stage: u8,
    pub stages: Vec<DpiPair>,
}

impl DpiStages {
    pub fn single(pair: DpiPair) -> Self {
        Self {
            active_stage: 1,
            stages: vec![pair],
        }
    }

    pub fn active_pair(&self) -> Option<DpiPair> {
        let idx = self.active_stage.checked_sub(1)? as usize;
        self.stages.get(idx).copied()
    }

    pub fn normalized(&self, max_dpi: u16, max_stages: usize) -> Self {
        let limit = max_stages.clamp(1, MAX_DPI_STAGES);
        let mut stages: Vec<DpiPair> = self
            .stages
            .iter()
            .take(limit)
            .map(|p| p.clamped(max_dpi))
            .collect();
        if stages.is_empty() {
            stages.push(DpiPair::uniform(800));
        }
        let active_stage = self.active_stage.clamp(1, stages.len() as u8);
        Self {
            active_stage,
            stages,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapabilities {
    pub max_dpi: u16,
    pub dpi_step: u16,
    pub max_dpi_stages: usize,
    pub supported_polling_rates: Vec<u16>,
    pub supports_idle: bool,
    pub min_idle_min: u16,
    pub max_idle_min: u16,
    pub supports_low_bat_threshold: bool,
    pub supports_angle_snap: bool,
}

impl DeviceCapabilities {
    pub fn razer_default(max_dpi: u16, supports_idle: bool, supports_low_bat: bool) -> Self {
        Self {
            max_dpi,
            dpi_step: 50,
            max_dpi_stages: MAX_DPI_STAGES,
            supported_polling_rates: vec![125, 500, 1000],
            supports_idle,
            min_idle_min: 1,
            max_idle_min: 15,
            supports_low_bat_threshold: supports_low_bat,
            supports_angle_snap: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MouseSnapshot {
    pub brand: Brand,
    pub device_id: String,
    pub device_name: String,
    pub vid: u16,
    pub pid: u16,
    pub connection_label: String,
    pub firmware: String,
    pub serial: String,
    pub battery_pct: Option<u8>,
    pub battery_status: BatteryStatus,
    pub polling_hz: Option<u16>,
    pub current_dpi: Option<DpiPair>,
    pub dpi_stages: Option<DpiStages>,
    pub idle_secs: Option<u16>,
    pub low_battery_pct: Option<u8>,
    pub angle_snap: Option<bool>,
    pub sleeping: bool,
    pub capabilities: DeviceCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedDevice {
    pub device_id: String,
    pub brand: Brand,
    pub name: String,
    pub vid: u16,
    pub pid: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeniedDevice {
    pub brand: Brand,
    pub name: String,
    pub pid: u16,
}

#[derive(Debug, Clone)]
pub enum DriverError {
    NotFound,
    PermissionDenied {
        brand: Brand,
        device_name: String,
        pid: u16,
    },
    Io(String),
    DeviceSleeping,
    DeviceRejected(u8),
    InvalidResponse,
    Unsupported,
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "未检测到兼容的无线鼠标或接收器（Razer / Corsair）"),
            Self::PermissionDenied {
                brand,
                device_name,
                pid,
            } => write!(
                f,
                "已检测到 {} {} (PID 0x{:04X})，但缺少 HID 控制权限，请以管理员身份运行",
                brand.display_name(),
                device_name,
                pid
            ),
            Self::Io(msg) => write!(f, "HID 通信错误: {}", msg),
            Self::DeviceSleeping => write!(f, "鼠标当前处于休眠或未唤醒状态"),
            Self::DeviceRejected(code) => write!(f, "设备拒绝指令 (状态码 0x{:02X})", code),
            Self::InvalidResponse => write!(f, "设备返回了无效响应"),
            Self::Unsupported => write!(f, "当前设备不支持此功能"),
        }
    }
}

pub trait MouseDriver: Send {
    fn brand(&self) -> Brand;
    fn device_id(&self) -> &str;
    fn read_snapshot(&self) -> MouseSnapshot;
    fn read_battery(&self) -> Result<(u8, BatteryStatus), DriverError>;
    fn set_dpi_stages(&self, stages: &DpiStages) -> Result<(), DriverError>;
    fn set_polling_hz(&self, hz: u16) -> Result<(), DriverError>;
    fn set_idle_secs(&self, secs: u16) -> Result<(), DriverError>;
    fn set_low_battery_pct(&self, pct: u8) -> Result<(), DriverError>;
    fn set_angle_snap(&self, enabled: bool) -> Result<(), DriverError>;
    fn keep_alive(&self) {}
}

pub fn format_dpi(pair: DpiPair) -> String {
    if pair.is_linked() {
        format!("{} DPI", pair.x)
    } else {
        format!("{}×{} DPI", pair.x, pair.y)
    }
}

pub fn polling_latency_label(hz: u16) -> &'static str {
    match hz {
        125 => "省电 · 8 ms",
        250 => "低耗 · 4 ms",
        500 => "均衡 · 2 ms",
        1000 => "电竞 · 1 ms",
        2000 => "超快 · 0.5 ms",
        4000 => "极速 · 0.25 ms",
        8000 => "旗舰 · 0.125 ms",
        _ => "标准",
    }
}
