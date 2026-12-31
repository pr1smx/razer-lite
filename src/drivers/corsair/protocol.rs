//! Corsair Bragi HID protocol encoder/decoder (SLIPSTREAM 2.4G & wired USB).

use crate::model::BatteryStatus;

pub const CORSAIR_VID: u16 = 0x1B1C;
pub const BRAGI_USAGE_PAGE: u16 = 0xFF42;
pub const BRAGI_USAGE_CMD: u16 = 0x0001;
pub const BRAGI_REPORT_LEN: usize = 65; // 1-byte Report ID (0x00) + 64-byte Bragi payload

pub const BRAGI_TARGET_ROOT: u8 = 0x08;
pub const BRAGI_CMD_SET: u8 = 0x01;
pub const BRAGI_CMD_GET: u8 = 0x02;
pub const BRAGI_CMD_HEARTBEAT: u8 = 0x12;

pub const BRAGI_MODE_HARDWARE: u32 = 1;
pub const BRAGI_MODE_SOFTWARE: u32 = 2;

pub const BRAGI_ERR_OK: u8 = 0x00;
pub const BRAGI_ERR_NOT_SUPPORTED: u8 = 0x05;

// Property IDs (verified live on Corsair M75 AIR Wireless PID 0x1BF2 via dongle 0x1BA6)
pub const PROP_POLLRATE: u8 = 0x01;
pub const PROP_MODE: u8 = 0x03;
pub const PROP_ANGLE_SNAP: u8 = 0x07;
pub const PROP_IDLE_ENABLED: u8 = 0x0D;
pub const PROP_IDLE_TIMEOUT_MS: u8 = 0x0E;
pub const PROP_BATTERY_LEVEL: u8 = 0x0F;
pub const PROP_BATTERY_STATUS: u8 = 0x10;
pub const PROP_PID: u8 = 0x12;
pub const PROP_APP_VER: u8 = 0x13;
pub const PROP_DPI_INDEX: u8 = 0x1E;
pub const PROP_DPI_CURRENT: u8 = 0x20;
pub const PROP_DPI_X: u8 = 0x21;
pub const PROP_DPI_Y: u8 = 0x22;
pub const PROP_SUBDEVICE_BITFIELD: u8 = 0x36;
pub const PROP_IDLE_TIMEOUT_ALT_MS: u8 = 0x37;
pub const PROP_MAX_POLLRATE: u8 = 0x96;

#[derive(Debug, Clone, Copy)]
pub struct CorsairDeviceSpec {
    pub pid: u16,
    pub name: &'static str,
    pub max_dpi: u16,
    pub known: bool,
}

const KNOWN_CORSAIR_DEVICES: &[CorsairDeviceSpec] = &[
    CorsairDeviceSpec {
        pid: 0x1BF2,
        name: "Corsair M75 AIR Wireless",
        max_dpi: 26_000,
        known: true,
    },
    CorsairDeviceSpec {
        pid: 0x1BF1,
        name: "Corsair M75 AIR (Wired)",
        max_dpi: 26_000,
        known: true,
    },
    CorsairDeviceSpec {
        pid: 0x1BA6,
        name: "Corsair SLIPSTREAM Receiver",
        max_dpi: 26_000,
        known: true,
    },
    CorsairDeviceSpec {
        pid: 0x1B93,
        name: "Corsair M65 RGB ULTRA Wireless",
        max_dpi: 26_000,
        known: true,
    },
    CorsairDeviceSpec {
        pid: 0x1B70,
        name: "Corsair DARK CORE RGB PRO",
        max_dpi: 18_000,
        known: true,
    },
    CorsairDeviceSpec {
        pid: 0x1B7E,
        name: "Corsair DARK CORE RGB PRO SE",
        max_dpi: 18_000,
        known: true,
    },
    CorsairDeviceSpec {
        pid: 0x1B66,
        name: "Corsair SABRE RGB PRO Wireless",
        max_dpi: 26_000,
        known: true,
    },
    CorsairDeviceSpec {
        pid: 0x1B9E,
        name: "Corsair KATAR PRO Wireless",
        max_dpi: 10_000,
        known: true,
    },
];

pub fn lookup_corsair_device(pid: u16) -> CorsairDeviceSpec {
    if let Some(spec) = KNOWN_CORSAIR_DEVICES.iter().find(|d| d.pid == pid) {
        return *spec;
    }
    CorsairDeviceSpec {
        pid,
        name: "Corsair Wireless Mouse",
        max_dpi: 26_000,
        known: false,
    }
}

pub fn corsair_display_name(pid: u16) -> String {
    let spec = lookup_corsair_device(pid);
    if spec.known {
        spec.name.to_string()
    } else {
        format!("Corsair Wireless Mouse (PID 0x{:04X})", pid)
    }
}

/// Target byte for Bragi routing: `0x08` for dongle/wired direct, `0x08 | child_id` for wireless child.
pub fn target_byte(child_id: Option<u8>) -> u8 {
    match child_id {
        Some(id) if (1..=7).contains(&id) => BRAGI_TARGET_ROOT | id,
        _ => BRAGI_TARGET_ROOT,
    }
}

/// Build a 65-byte Windows HID output report for `BRAGI_GET`.
pub fn build_get_property(target: u8, prop: u8) -> [u8; BRAGI_REPORT_LEN] {
    let mut buf = [0u8; BRAGI_REPORT_LEN];
    buf[0] = 0x00; // Report ID
    buf[1] = target;
    buf[2] = BRAGI_CMD_GET;
    buf[3] = prop;
    buf[4] = 0x00;
    buf
}

/// Build a 65-byte Windows HID output report for `BRAGI_SET` with 4-byte little-endian payload.
pub fn build_set_property_u32(target: u8, prop: u8, value: u32) -> [u8; BRAGI_REPORT_LEN] {
    let mut buf = [0u8; BRAGI_REPORT_LEN];
    buf[0] = 0x00; // Report ID
    buf[1] = target;
    buf[2] = BRAGI_CMD_SET;
    buf[3] = prop;
    buf[4] = 0x00;
    buf[5..9].copy_from_slice(&value.to_le_bytes());
    buf
}

/// Build a 65-byte Windows HID output report for `BRAGI_HEARTBEAT` (`0x12`).
pub fn build_heartbeat(target: u8) -> [u8; BRAGI_REPORT_LEN] {
    let mut buf = [0u8; BRAGI_REPORT_LEN];
    buf[0] = 0x00; // Report ID
    buf[1] = target;
    buf[2] = BRAGI_CMD_HEARTBEAT;
    buf
}

/// Check if an incoming HID report matches the expected response `(src_child, cmd)`.
pub fn is_matching_response(resp: &[u8; BRAGI_REPORT_LEN], target: u8, expected_cmd: u8) -> bool {
    let expected_src = target & 0x07;
    resp[1] == expected_src && resp[2] == expected_cmd
}

/// Parse little-endian `u32` value from a Bragi response payload (`resp[4..8]`).
pub fn parse_u32_le(resp: &[u8; BRAGI_REPORT_LEN]) -> u32 {
    u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]])
}

/// Parse Bragi firmware version bytes (`v{major}.{minor}.{patch}`).
pub fn parse_firmware_ver(resp: &[u8; BRAGI_REPORT_LEN]) -> String {
    format!("v{}.{}.{}", resp[4], resp[5], resp[6])
}

/// Convert Corsair permille battery reading (`0..=1000`) to percentage (`0..=100`).
pub fn parse_battery_permille(val: u32) -> u8 {
    ((val.min(1000) + 5) / 10).min(100) as u8
}

/// Convert Corsair `PROP_BATTERY_STATUS` code to `BatteryStatus`.
pub fn parse_battery_status(val: u32) -> BatteryStatus {
    match val {
        1 => BatteryStatus::Charging,
        2 => BatteryStatus::Discharging,
        3 => BatteryStatus::Full,
        _ => BatteryStatus::Unknown,
    }
}

/// Convert Corsair Bragi polling rate code to Hz.
pub fn pollrate_code_to_hz(code: u32) -> Option<u16> {
    match code {
        1 => Some(125),
        2 => Some(250),
        3 => Some(500),
        4 => Some(1000),
        5 => Some(2000),
        6 => Some(4000),
        7 => Some(8000),
        _ => None,
    }
}

/// Convert Hz to Corsair Bragi polling rate code.
pub fn hz_to_pollrate_code(hz: u16) -> Option<u32> {
    match hz {
        125 => Some(1),
        250 => Some(2),
        500 => Some(3),
        1000 => Some(4),
        2000 => Some(5),
        4000 => Some(6),
        8000 => Some(7),
        _ => None,
    }
}

/// Build the list of supported polling rates up to `max_code` (inclusive).
pub fn supported_rates_from_max(max_code: u32) -> Vec<u16> {
    let clamped = max_code.clamp(1, 7);
    let mut out = Vec::new();
    for code in 1..=clamped {
        if let Some(hz) = pollrate_code_to_hz(code) {
            out.push(hz);
        }
    }
    if out.is_empty() {
        vec![125, 250, 500, 1000]
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_byte_routes_root_and_children() {
        assert_eq!(target_byte(None), 0x08);
        assert_eq!(target_byte(Some(0)), 0x08);
        assert_eq!(target_byte(Some(1)), 0x09);
        assert_eq!(target_byte(Some(7)), 0x0F);
        assert_eq!(target_byte(Some(8)), 0x08);
    }

    #[test]
    fn build_get_and_set_packets() {
        let get = build_get_property(0x09, PROP_BATTERY_LEVEL);
        assert_eq!(&get[0..5], &[0x00, 0x09, 0x02, 0x0F, 0x00]);

        let set = build_set_property_u32(0x09, PROP_IDLE_TIMEOUT_MS, 900_000);
        assert_eq!(&set[0..5], &[0x00, 0x09, 0x01, 0x0E, 0x00]);
        assert_eq!(&set[5..9], &900_000u32.to_le_bytes());
    }

    #[test]
    fn build_heartbeat_packet() {
        let hb_root = build_heartbeat(BRAGI_TARGET_ROOT);
        assert_eq!(&hb_root[0..4], &[0x00, 0x08, 0x12, 0x00]);
        let hb_child = build_heartbeat(target_byte(Some(1)));
        assert_eq!(&hb_child[0..4], &[0x00, 0x09, 0x12, 0x00]);
    }

    #[test]
    fn response_matching_ignores_async_notifications() {
        let mut resp = [0u8; BRAGI_REPORT_LEN];
        resp[1] = 0x01; // child 1
        resp[2] = BRAGI_CMD_GET;
        assert!(is_matching_response(&resp, 0x09, BRAGI_CMD_GET));
        assert!(!is_matching_response(&resp, 0x08, BRAGI_CMD_GET));
        assert!(!is_matching_response(&resp, 0x09, BRAGI_CMD_SET));
    }

    #[test]
    fn battery_and_firmware_parsing() {
        assert_eq!(parse_battery_permille(810), 81);
        assert_eq!(parse_battery_permille(815), 82);
        assert_eq!(parse_battery_permille(1000), 100);
        assert_eq!(parse_battery_permille(1200), 100);
        assert_eq!(parse_battery_permille(0), 0);

        assert_eq!(parse_battery_status(1), BatteryStatus::Charging);
        assert_eq!(parse_battery_status(2), BatteryStatus::Discharging);
        assert_eq!(parse_battery_status(3), BatteryStatus::Full);
        assert_eq!(parse_battery_status(99), BatteryStatus::Unknown);

        let mut fw = [0u8; BRAGI_REPORT_LEN];
        fw[4] = 5;
        fw[5] = 7;
        fw[6] = 21;
        assert_eq!(parse_firmware_ver(&fw), "v5.7.21");
    }

    #[test]
    fn pollrate_mapping_and_max_list() {
        for (code, hz) in [
            (1, 125),
            (2, 250),
            (3, 500),
            (4, 1000),
            (5, 2000),
            (6, 4000),
            (7, 8000),
        ] {
            assert_eq!(pollrate_code_to_hz(code), Some(hz));
            assert_eq!(hz_to_pollrate_code(hz), Some(code));
        }
        assert_eq!(supported_rates_from_max(5), vec![125, 250, 500, 1000, 2000]);
        assert_eq!(supported_rates_from_max(4), vec![125, 250, 500, 1000]);
    }
}
