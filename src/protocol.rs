//! Razer 90-byte USB HID Feature Report protocol encoder/decoder.

pub const RAZER_VID: u16 = 0x1532;
pub const FEATURE_BUF_LEN: usize = 91; // 1-byte Report ID (0x00) + 90-byte Razer Report

pub const NOSTORE: u8 = 0x00;
pub const VARSTORE: u8 = 0x01;

pub const STATUS_NEW: u8 = 0x00;
pub const STATUS_BUSY: u8 = 0x01;
pub const STATUS_SUCCESS: u8 = 0x02;
pub const STATUS_TIMEOUT: u8 = 0x04;
pub const STATUS_NOT_SUPPORTED: u8 = 0x05;

pub const MIN_DPI: u16 = 100;
pub const MAX_DPI_STAGES: usize = 5;
pub const MIN_IDLE_SECS: u16 = 60;
pub const MAX_IDLE_SECS: u16 = 900;
pub const MIN_LOW_BAT_RAW: u8 = 0x0C; // ~5%
pub const MAX_LOW_BAT_RAW: u8 = 0x3F; // ~25%

#[derive(Debug, Clone, Copy)]
pub struct DeviceSpec {
    pub pid: u16,
    pub name: &'static str,
    pub max_dpi: u16,
    pub tx_id: u8,
    pub known: bool,
    pub supports_battery: bool,
    pub supports_idle: bool,
    pub supports_low_bat: bool,
}

const KNOWN_DEVICES: &[DeviceSpec] = &[
    DeviceSpec {
        pid: 0x0094,
        name: "Razer Orochi V2 (2.4G)",
        max_dpi: 18_000,
        tx_id: 0x1F,
        known: true,
        supports_battery: true,
        supports_idle: true,
        supports_low_bat: true,
    },
    DeviceSpec {
        pid: 0x00E0,
        name: "Razer Orochi V2 2026 (2.4G)",
        max_dpi: 18_000,
        tx_id: 0x1F,
        known: true,
        supports_battery: true,
        supports_idle: true,
        supports_low_bat: true,
    },
    DeviceSpec {
        pid: 0x00A6,
        name: "Razer Viper V2 Pro (2.4G)",
        max_dpi: 30_000,
        tx_id: 0x1F,
        known: true,
        supports_battery: true,
        supports_idle: true,
        supports_low_bat: true,
    },
    DeviceSpec {
        pid: 0x00B7,
        name: "Razer DeathAdder V3 Pro (2.4G)",
        max_dpi: 30_000,
        tx_id: 0x1F,
        known: true,
        supports_battery: true,
        supports_idle: true,
        supports_low_bat: true,
    },
    DeviceSpec {
        pid: 0x00B8,
        name: "Razer Viper V3 HyperSpeed (2.4G)",
        max_dpi: 30_000,
        tx_id: 0x1F,
        known: true,
        supports_battery: true,
        supports_idle: true,
        supports_low_bat: true,
    },
    DeviceSpec {
        pid: 0x00B9,
        name: "Razer Basilisk V3 X HyperSpeed (2.4G)",
        max_dpi: 18_000,
        tx_id: 0x1F,
        known: true,
        supports_battery: true,
        supports_idle: true,
        supports_low_bat: true,
    },
];

pub fn lookup_device(pid: u16) -> DeviceSpec {
    if let Some(spec) = KNOWN_DEVICES.iter().find(|d| d.pid == pid) {
        return *spec;
    }
    DeviceSpec {
        pid,
        name: "Razer Wireless Mouse",
        max_dpi: 18_000,
        tx_id: 0x1F,
        known: false,
        supports_battery: true,
        supports_idle: true,
        supports_low_bat: true,
    }
}

pub fn device_display_name(spec: &DeviceSpec) -> String {
    if spec.known {
        spec.name.to_string()
    } else {
        format!("Razer Device (PID 0x{:04X})", spec.pid)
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
    pub fn active_pair(&self) -> Option<DpiPair> {
        let idx = self.active_stage.checked_sub(1)? as usize;
        self.stages.get(idx).copied()
    }

    pub fn normalized(&self, max_dpi: u16) -> Self {
        let mut stages: Vec<DpiPair> = self
            .stages
            .iter()
            .take(MAX_DPI_STAGES)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollingRate {
    Hz125,
    Hz500,
    Hz1000,
}

impl PollingRate {
    pub const ALL: [PollingRate; 3] = [Self::Hz125, Self::Hz500, Self::Hz1000];

    pub fn hz(self) -> u16 {
        match self {
            Self::Hz125 => 125,
            Self::Hz500 => 500,
            Self::Hz1000 => 1000,
        }
    }

    pub fn to_wire(self) -> u8 {
        match self {
            Self::Hz125 => 0x08,
            Self::Hz500 => 0x02,
            Self::Hz1000 => 0x01,
        }
    }

    pub fn from_wire(code: u8) -> Option<Self> {
        match code {
            0x08 => Some(Self::Hz125),
            0x02 => Some(Self::Hz500),
            0x01 => Some(Self::Hz1000),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MouseSnapshot {
    pub device_name: String,
    pub pid: u16,
    pub max_dpi: u16,
    pub firmware: String,
    pub serial: String,
    pub battery_pct: Option<u8>,
    pub battery_raw: Option<u8>,
    pub polling_rate: Option<PollingRate>,
    pub current_dpi: Option<DpiPair>,
    pub dpi_stages: Option<DpiStages>,
    pub idle_secs: Option<u16>,
    pub low_battery_raw: Option<u8>,
    pub sleeping: bool,
}

impl MouseSnapshot {
    pub fn empty(spec: &DeviceSpec) -> Self {
        Self {
            device_name: device_display_name(spec),
            pid: spec.pid,
            max_dpi: spec.max_dpi,
            firmware: String::new(),
            serial: String::new(),
            battery_pct: None,
            battery_raw: None,
            polling_rate: None,
            current_dpi: None,
            dpi_stages: None,
            idle_secs: None,
            low_battery_raw: None,
            sleeping: false,
        }
    }
}

/// Build a 91-byte Windows HID Feature Report buffer (Report ID `0x00` + 90-byte Razer Report).
///
/// Layout inside `buf`:
/// - `buf[0]`    = Report ID (`0x00`)
/// - `buf[1]`    = status (`0x00`)
/// - `buf[2]`    = transaction_id
/// - `buf[3..5]` = remaining_packets (`0x00, 0x00`)
/// - `buf[5]`    = protocol_type (`0x00`)
/// - `buf[6]`    = data_size
/// - `buf[7]`    = command_class
/// - `buf[8]`    = command_id
/// - `buf[9..89]` = arguments (80 bytes)
/// - `buf[89]`   = CRC (XOR of `buf[3..89]`, i.e. report bytes `2..88`)
/// - `buf[90]`   = reserved (`0x00`)
pub fn build_feature_report(
    tx_id: u8,
    cmd_class: u8,
    cmd_id: u8,
    data_size: u8,
    args: &[u8],
) -> [u8; FEATURE_BUF_LEN] {
    let mut buf = [0u8; FEATURE_BUF_LEN];
    buf[0] = 0x00;
    buf[1] = 0x00;
    buf[2] = tx_id;
    buf[3] = 0x00;
    buf[4] = 0x00;
    buf[5] = 0x00;
    buf[6] = data_size;
    buf[7] = cmd_class;
    buf[8] = cmd_id;

    let copy_len = args.len().min(80);
    buf[9..9 + copy_len].copy_from_slice(&args[..copy_len]);

    buf[89] = compute_crc(&buf);
    buf
}

/// Compute XOR CRC over 90-byte Razer report indices `2..88` (`buf[3..89]`).
pub fn compute_crc(buf: &[u8; FEATURE_BUF_LEN]) -> u8 {
    let mut crc = 0u8;
    for &b in &buf[3..89] {
        crc ^= b;
    }
    crc
}

pub fn raw_to_percent(raw: u8) -> u8 {
    ((raw as u32 * 100 + 127) / 255).min(100) as u8
}

/// Convert low-battery threshold percentage (`5..=25`) to Razer raw byte (`0x0C..=0x3F`).
pub fn low_bat_pct_to_raw(pct: u8) -> u8 {
    let clamped = pct.clamp(5, 25);
    match clamped {
        5 => 0x0D,
        10 => 0x1A,
        15 => 0x26,
        20 => 0x33,
        25 => 0x3F,
        p => ((p as u32 * 255 + 50) / 100).clamp(MIN_LOW_BAT_RAW as u32, MAX_LOW_BAT_RAW as u32)
            as u8,
    }
}

/// Convert Razer low-battery threshold raw byte to nearest percentage (`5..=25`).
pub fn low_bat_raw_to_pct(raw: u8) -> u8 {
    raw_to_percent(raw).clamp(5, 25)
}

// --- Command builders ---

pub fn cmd_get_firmware(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x00, 0x81, 0x02, &[])
}

pub fn cmd_get_serial(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x00, 0x82, 0x16, &[])
}

pub fn cmd_get_battery(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x07, 0x80, 0x02, &[])
}

pub fn cmd_get_polling_rate(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x00, 0x85, 0x01, &[])
}

pub fn cmd_set_polling_rate(tx_id: u8, rate: PollingRate) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x00, 0x05, 0x01, &[rate.to_wire()])
}

pub fn cmd_get_dpi_xy(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x04, 0x85, 0x07, &[NOSTORE])
}

pub fn cmd_set_dpi_xy(tx_id: u8, pair: DpiPair, max_dpi: u16) -> [u8; FEATURE_BUF_LEN] {
    let p = pair.clamped(max_dpi);
    let args = [
        VARSTORE,
        (p.x >> 8) as u8,
        (p.x & 0xFF) as u8,
        (p.y >> 8) as u8,
        (p.y & 0xFF) as u8,
        0x00,
        0x00,
    ];
    build_feature_report(tx_id, 0x04, 0x05, 0x07, &args)
}

pub fn cmd_get_dpi_stages(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x04, 0x86, 0x26, &[VARSTORE])
}

/// Build `set_dpi_stages` command (Orochi V2 verified 1-based stage IDs `1..=count`).
pub fn cmd_set_dpi_stages(tx_id: u8, stages: &DpiStages, max_dpi: u16) -> [u8; FEATURE_BUF_LEN] {
    let norm = stages.normalized(max_dpi);
    let count = norm.stages.len() as u8;
    let mut args = [0u8; 3 + MAX_DPI_STAGES * 7];
    args[0] = VARSTORE;
    args[1] = norm.active_stage;
    args[2] = count;

    for (i, pair) in norm.stages.iter().enumerate() {
        let off = 3 + i * 7;
        args[off] = (i + 1) as u8; // 1-based stage_id verified on Orochi V2
        args[off + 1] = (pair.x >> 8) as u8;
        args[off + 2] = (pair.x & 0xFF) as u8;
        args[off + 3] = (pair.y >> 8) as u8;
        args[off + 4] = (pair.y & 0xFF) as u8;
        args[off + 5] = 0x00;
        args[off + 6] = 0x00;
    }

    build_feature_report(tx_id, 0x04, 0x06, 0x26, &args)
}

pub fn cmd_get_idle_time(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x07, 0x83, 0x02, &[])
}

pub fn cmd_set_idle_time(tx_id: u8, secs: u16) -> [u8; FEATURE_BUF_LEN] {
    let clamped = secs.clamp(MIN_IDLE_SECS, MAX_IDLE_SECS);
    build_feature_report(
        tx_id,
        0x07,
        0x03,
        0x02,
        &[(clamped >> 8) as u8, (clamped & 0xFF) as u8],
    )
}

pub fn cmd_get_low_battery_threshold(tx_id: u8) -> [u8; FEATURE_BUF_LEN] {
    build_feature_report(tx_id, 0x07, 0x81, 0x01, &[])
}

pub fn cmd_set_low_battery_threshold(tx_id: u8, raw: u8) -> [u8; FEATURE_BUF_LEN] {
    let clamped = raw.clamp(MIN_LOW_BAT_RAW, MAX_LOW_BAT_RAW);
    build_feature_report(tx_id, 0x07, 0x01, 0x01, &[clamped])
}

// --- Response parsers ---

pub fn parse_firmware(resp: &[u8; FEATURE_BUF_LEN]) -> String {
    format!("v{}.{}", resp[9], resp[10])
}

pub fn parse_serial(resp: &[u8; FEATURE_BUF_LEN]) -> String {
    let slice = &resp[9..9 + 22];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).trim().to_string()
}

pub fn parse_battery(resp: &[u8; FEATURE_BUF_LEN]) -> (u8, u8) {
    let raw = resp[10];
    (raw, raw_to_percent(raw))
}

pub fn parse_polling_rate(resp: &[u8; FEATURE_BUF_LEN]) -> Option<PollingRate> {
    PollingRate::from_wire(resp[9])
}

pub fn parse_dpi_xy(resp: &[u8; FEATURE_BUF_LEN]) -> DpiPair {
    let x = ((resp[10] as u16) << 8) | (resp[11] as u16);
    let y = ((resp[12] as u16) << 8) | (resp[13] as u16);
    DpiPair { x, y }
}

pub fn parse_dpi_stages(resp: &[u8; FEATURE_BUF_LEN]) -> Option<DpiStages> {
    let active = resp[10];
    let count = (resp[11] as usize).min(MAX_DPI_STAGES);
    if count == 0 {
        return None;
    }
    let mut stages = Vec::with_capacity(count);
    for i in 0..count {
        let off = 12 + i * 7;
        let x = ((resp[off + 1] as u16) << 8) | (resp[off + 2] as u16);
        let y = ((resp[off + 3] as u16) << 8) | (resp[off + 4] as u16);
        stages.push(DpiPair { x, y });
    }
    let active_stage = active.clamp(1, count as u8);
    Some(DpiStages {
        active_stage,
        stages,
    })
}

pub fn parse_idle_time(resp: &[u8; FEATURE_BUF_LEN]) -> u16 {
    ((resp[9] as u16) << 8) | (resp[10] as u16)
}

pub fn parse_low_battery_threshold(resp: &[u8; FEATURE_BUF_LEN]) -> u8 {
    resp[9]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_xor_of_report_slice() {
        let buf = cmd_get_firmware(0x1F);
        assert_eq!(buf[0], 0x00);
        assert_eq!(buf[2], 0x1F);
        assert_eq!(buf[6], 0x02);
        assert_eq!(buf[7], 0x00);
        assert_eq!(buf[8], 0x81);
        assert_eq!(buf[89], 0x02 ^ 0x00 ^ 0x81);
        assert_eq!(buf[90], 0x00);
    }

    #[test]
    fn dpi_stages_round_trip_is_one_based() {
        let input = DpiStages {
            active_stage: 3,
            stages: vec![
                DpiPair::uniform(400),
                DpiPair::uniform(800),
                DpiPair::uniform(1600),
                DpiPair::uniform(3200),
                DpiPair { x: 6400, y: 4800 },
            ],
        };
        let req = cmd_set_dpi_stages(0x1F, &input, 18_000);
        assert_eq!(req[6], 0x26);
        assert_eq!(req[7], 0x04);
        assert_eq!(req[8], 0x06);
        assert_eq!(req[9], VARSTORE);
        assert_eq!(req[10], 3);
        assert_eq!(req[11], 5);
        // Check 1-based stage IDs
        for i in 0..5 {
            assert_eq!(req[12 + i * 7], (i + 1) as u8);
        }
        // Feed back into parser
        let parsed = parse_dpi_stages(&req).expect("should parse stages");
        assert_eq!(parsed, input);
        assert_eq!(req[89], compute_crc(&req));
    }

    #[test]
    fn polling_rate_wire_mapping() {
        for (rate, byte) in [
            (PollingRate::Hz125, 0x08),
            (PollingRate::Hz500, 0x02),
            (PollingRate::Hz1000, 0x01),
        ] {
            let req = cmd_set_polling_rate(0x1F, rate);
            assert_eq!(req[9], byte);
            assert_eq!(parse_polling_rate(&req), Some(rate));
        }
    }

    #[test]
    fn idle_time_clamping() {
        let low = cmd_set_idle_time(0x1F, 10);
        assert_eq!(parse_idle_time(&low), 60);
        let high = cmd_set_idle_time(0x1F, 5000);
        assert_eq!(parse_idle_time(&high), 900);
        let normal = cmd_set_idle_time(0x1F, 300);
        assert_eq!(parse_idle_time(&normal), 300);
    }

    #[test]
    fn battery_and_threshold_conversion() {
        assert_eq!(raw_to_percent(255), 100);
        assert_eq!(raw_to_percent(0), 0);
        assert_eq!(low_bat_raw_to_pct(0x0D), 5);
        assert_eq!(low_bat_raw_to_pct(0x26), 15);
        assert_eq!(low_bat_raw_to_pct(0x3F), 25);
        assert_eq!(low_bat_pct_to_raw(5), 0x0D);
        assert_eq!(low_bat_pct_to_raw(25), 0x3F);
        // Clamp test
        let clamped = cmd_set_low_battery_threshold(0x1F, 0xFF);
        assert_eq!(clamped[9], MAX_LOW_BAT_RAW);
    }

    #[test]
    fn firmware_and_serial_parsing() {
        let mut resp = [0u8; FEATURE_BUF_LEN];
        resp[9] = 1;
        resp[10] = 2;
        assert_eq!(parse_firmware(&resp), "v1.2");

        let mut sresp = [0u8; FEATURE_BUF_LEN];
        let serial = b"PM2300H00000001";
        sresp[9..9 + serial.len()].copy_from_slice(serial);
        assert_eq!(parse_serial(&sresp), "PM2300H00000001");
    }
}
