//! Native Windows HID transport for Razer 91-byte Feature Reports.
//!
//! Windows blocks `GENERIC_READ | GENERIC_WRITE` on active system mice, so we
//! open the `MI_00` control interface with `dwDesiredAccess = 0` and
//! `FILE_SHARE_READ | FILE_SHARE_WRITE`, then use `HidD_SetFeature` /
//! `HidD_GetFeature`.

use std::ffi::OsString;
use std::fmt;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::thread;
use std::time::Duration;

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidD_SetFeature, HidP_GetCaps, HIDP_CAPS, HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use crate::protocol::{
    cmd_get_battery, cmd_get_dpi_stages, cmd_get_dpi_xy, cmd_get_firmware, cmd_get_idle_time,
    cmd_get_low_battery_threshold, cmd_get_polling_rate, cmd_get_serial, cmd_set_dpi_stages,
    cmd_set_dpi_xy, cmd_set_idle_time, cmd_set_low_battery_threshold, cmd_set_polling_rate,
    device_display_name, lookup_device, parse_battery, parse_dpi_stages, parse_dpi_xy,
    parse_firmware, parse_idle_time, parse_low_battery_threshold, parse_polling_rate, parse_serial,
    DeviceSpec, DpiStages, MouseSnapshot, PollingRate, FEATURE_BUF_LEN, RAZER_VID, STATUS_BUSY,
    STATUS_NEW, STATUS_NOT_SUPPORTED, STATUS_SUCCESS, STATUS_TIMEOUT,
};

const ERROR_ACCESS_DENIED: u32 = 5;

#[derive(Debug, Clone)]
pub enum HidError {
    NotFound,
    PermissionDenied { device_name: String, pid: u16 },
    Win32(u32),
    DeviceSleeping,
    DeviceRejected(u8),
    InvalidResponse,
}

impl fmt::Display for HidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "未检测到兼容的雷蛇鼠标 2.4G 接收器"),
            Self::PermissionDenied { device_name, pid } => write!(
                f,
                "已检测到 {} (PID 0x{:04X})，但缺少 HID 控制权限，请以管理员身份运行",
                device_name, pid
            ),
            Self::Win32(code) => write!(f, "Windows HID 错误码: {}", code),
            Self::DeviceSleeping => write!(f, "鼠标当前处于休眠或未唤醒状态"),
            Self::DeviceRejected(s) => write!(f, "设备拒绝指令 (状态码 0x{:02X})", s),
            Self::InvalidResponse => write!(f, "设备返回了无效响应"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FoundRazerDevice {
    pub path: Vec<u16>,
    pub path_str: String,
    pub spec: DeviceSpec,
}

#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub devices: Vec<FoundRazerDevice>,
    pub denied_devices: Vec<DeviceSpec>,
}

/// Extract 4-hex-digit USB ID after a tag like `"vid_"` or `"pid_"` (lowercase input).
fn parse_hex_tag(lower: &str, tag: &str) -> Option<u16> {
    let idx = lower.find(tag)?;
    let start = idx + tag.len();
    let hex = lower.get(start..start + 4)?;
    u16::from_str_radix(hex, 16).ok()
}

fn open_feature_handle(path: &[u16]) -> Result<HANDLE, HidError> {
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            0, // Must be 0 for active system mice on Windows
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle == 0 {
        return Err(HidError::Win32(unsafe { GetLastError() }));
    }
    Ok(handle)
}

fn query_feature_report_len(handle: HANDLE) -> Option<u16> {
    let mut preparsed = 0isize;
    let ok = unsafe { HidD_GetPreparsedData(handle, &mut preparsed) };
    if ok == 0 || preparsed == 0 {
        return None;
    }
    let mut caps: HIDP_CAPS = unsafe { std::mem::zeroed() };
    let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
    unsafe { HidD_FreePreparsedData(preparsed) };
    if status == HIDP_STATUS_SUCCESS {
        Some(caps.FeatureReportByteLength)
    } else {
        None
    }
}

/// Scan all connected Razer HID interfaces, distinguishing accessible 91-byte
/// Feature Report endpoints from ones blocked by `ERROR_ACCESS_DENIED (5)`.
pub fn scan_razer_devices() -> ScanResult {
    let mut scan = ScanResult::default();
    let mut hid_guid: GUID = unsafe { std::mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut hid_guid) };

    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            &hid_guid,
            null(),
            0,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if dev_info == INVALID_HANDLE_VALUE || dev_info == 0 {
        return scan;
    }

    let mut index: u32 = 0;
    loop {
        let mut did = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            InterfaceClassGuid: unsafe { std::mem::zeroed() },
            Flags: 0,
            Reserved: 0,
        };
        let has_more = unsafe {
            SetupDiEnumDeviceInterfaces(dev_info, null(), &hid_guid, index, &mut did)
        };
        if has_more == 0 {
            break;
        }
        index += 1;

        let mut required: u32 = 0;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &did,
                null_mut(),
                0,
                &mut required,
                null_mut(),
            )
        };
        if required < 6 {
            continue;
        }

        let mut buf = vec![0u8; required as usize];
        // SP_DEVICE_INTERFACE_DETAIL_DATA_W.cbSize is 8 on 64-bit Windows, 6 on 32-bit
        let cb_size: u32 = if size_of::<usize>() == 8 { 8 } else { 6 };
        buf[0..4].copy_from_slice(&cb_size.to_ne_bytes());

        let ok = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &did,
                buf.as_mut_ptr() as *mut _,
                required,
                &mut required,
                null_mut(),
            )
        };
        if ok == 0 {
            continue;
        }

        // UTF-16 path starts at byte offset 4
        let wide_bytes = &buf[4..];
        let mut wide: Vec<u16> = wide_bytes
            .chunks_exact(2)
            .map(|c| u16::from_ne_bytes([c[0], c[1]]))
            .take_while(|&ch| ch != 0)
            .collect();
        let path_str = OsString::from_wide(&wide).to_string_lossy().into_owned();
        let lower = path_str.to_ascii_lowercase();

        let vid = parse_hex_tag(&lower, "vid_");
        let pid = parse_hex_tag(&lower, "pid_");
        if vid != Some(RAZER_VID) {
            continue;
        }
        let Some(pid) = pid else { continue };

        wide.push(0); // null-terminated for CreateFileW
        let spec = lookup_device(pid);
        let handle = match open_feature_handle(&wide) {
            Ok(h) => h,
            Err(HidError::Win32(ERROR_ACCESS_DENIED)) => {
                if !scan.denied_devices.iter().any(|d| d.pid == pid) {
                    scan.denied_devices.push(spec);
                }
                continue;
            }
            Err(_) => continue,
        };
        let feat_len = query_feature_report_len(handle);
        unsafe { CloseHandle(handle) };

        if feat_len == Some(FEATURE_BUF_LEN as u16) {
            scan.devices.push(FoundRazerDevice {
                path: wide,
                path_str,
                spec,
            });
        }
    }

    unsafe { SetupDiDestroyDeviceInfoList(dev_info) };

    // Prefer known devices first, then lower interface order.
    scan.devices.sort_by_key(|d| (!d.spec.known, d.spec.pid));
    scan.denied_devices.sort_by_key(|d| (!d.known, d.pid));
    scan
}

pub struct RazerHidDevice {
    handle: HANDLE,
    pub spec: DeviceSpec,
}

impl Drop for RazerHidDevice {
    fn drop(&mut self) {
        if self.handle != 0 && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

impl RazerHidDevice {
    pub fn open(found: &FoundRazerDevice) -> Result<Self, HidError> {
        let handle = open_feature_handle(&found.path)?;
        Ok(Self {
            handle,
            spec: found.spec,
        })
    }

    pub fn open_first() -> Result<Self, HidError> {
        let scan = scan_razer_devices();
        if let Some(first) = scan.devices.first() {
            return Self::open(first);
        }
        if let Some(denied) = scan.denied_devices.first() {
            return Err(HidError::PermissionDenied {
                device_name: device_display_name(denied),
                pid: denied.pid,
            });
        }
        Err(HidError::NotFound)
    }

    /// Send a 91-byte Feature Report and poll for the matching response.
    pub fn transact(&self, req: &[u8; FEATURE_BUF_LEN]) -> Result<[u8; FEATURE_BUF_LEN], HidError> {
        let ok = unsafe {
            HidD_SetFeature(
                self.handle,
                req.as_ptr() as *const _,
                FEATURE_BUF_LEN as u32,
            )
        };
        if ok == 0 {
            return Err(HidError::Win32(unsafe { GetLastError() }));
        }

        thread::sleep(Duration::from_millis(30));

        let mut resp = [0u8; FEATURE_BUF_LEN];
        let mut saw_mismatched_success = false;
        for _ in 0..12 {
            resp.fill(0);
            resp[0] = 0x00;
            let got = unsafe {
                HidD_GetFeature(
                    self.handle,
                    resp.as_mut_ptr() as *mut _,
                    FEATURE_BUF_LEN as u32,
                )
            };
            if got == 0 {
                return Err(HidError::Win32(unsafe { GetLastError() }));
            }

            let status = resp[1];
            if status == STATUS_SUCCESS {
                if resp[7] == req[7] && resp[8] == req[8] {
                    return Ok(resp);
                }
                saw_mismatched_success = true;
                thread::sleep(Duration::from_millis(35));
                continue;
            }
            if status == STATUS_BUSY || status == STATUS_NEW {
                thread::sleep(Duration::from_millis(35));
                continue;
            }
            if status == STATUS_TIMEOUT {
                return Err(HidError::DeviceSleeping);
            }
            return Err(HidError::DeviceRejected(status));
        }

        if saw_mismatched_success {
            Err(HidError::InvalidResponse)
        } else {
            Err(HidError::DeviceSleeping)
        }
    }

    /// Execute a command using the device's configured `tx_id`, with fallback
    /// to `0xFF` for unknown Razer devices when `0x04`/`0x05` is returned.
    fn transact_with_fallback<F>(&self, build: F) -> Result<[u8; FEATURE_BUF_LEN], HidError>
    where
        F: Fn(u8) -> [u8; FEATURE_BUF_LEN],
    {
        let primary = build(self.spec.tx_id);
        match self.transact(&primary) {
            Ok(resp) => Ok(resp),
            Err(HidError::DeviceSleeping) | Err(HidError::DeviceRejected(STATUS_NOT_SUPPORTED))
                if !self.spec.known && self.spec.tx_id != 0xFF =>
            {
                let fallback = build(0xFF);
                self.transact(&fallback)
            }
            Err(e) => Err(e),
        }
    }

    pub fn read_snapshot(&self) -> MouseSnapshot {
        let mut snap = MouseSnapshot::empty(&self.spec);
        let mark_sleep = |e: &HidError, sleeping: &mut bool| {
            if matches!(e, HidError::DeviceSleeping) {
                *sleeping = true;
            }
        };

        if let Ok(r) = self.transact_with_fallback(cmd_get_firmware) {
            snap.firmware = parse_firmware(&r);
        } else {
            snap.sleeping = true;
        }

        if let Ok(r) = self.transact_with_fallback(cmd_get_serial) {
            snap.serial = parse_serial(&r);
        }

        if self.spec.supports_battery {
            match self.transact_with_fallback(cmd_get_battery) {
                Ok(r) => {
                    let (raw, pct) = parse_battery(&r);
                    snap.battery_raw = Some(raw);
                    snap.battery_pct = Some(pct);
                }
                Err(e) => mark_sleep(&e, &mut snap.sleeping),
            }
        }

        match self.transact_with_fallback(cmd_get_polling_rate) {
            Ok(r) => snap.polling_rate = parse_polling_rate(&r),
            Err(e) => mark_sleep(&e, &mut snap.sleeping),
        }

        match self.transact_with_fallback(cmd_get_dpi_xy) {
            Ok(r) => snap.current_dpi = Some(parse_dpi_xy(&r)),
            Err(e) => mark_sleep(&e, &mut snap.sleeping),
        }

        match self.transact_with_fallback(cmd_get_dpi_stages) {
            Ok(r) => snap.dpi_stages = parse_dpi_stages(&r),
            Err(e) => mark_sleep(&e, &mut snap.sleeping),
        }

        if self.spec.supports_idle {
            match self.transact_with_fallback(cmd_get_idle_time) {
                Ok(r) => snap.idle_secs = Some(parse_idle_time(&r)),
                Err(e) => mark_sleep(&e, &mut snap.sleeping),
            }
        }

        if self.spec.supports_low_bat {
            match self.transact_with_fallback(cmd_get_low_battery_threshold) {
                Ok(r) => snap.low_battery_raw = Some(parse_low_battery_threshold(&r)),
                Err(e) => mark_sleep(&e, &mut snap.sleeping),
            }
        }

        snap
    }

    pub fn read_battery(&self) -> Result<(u8, u8), HidError> {
        let r = self.transact_with_fallback(cmd_get_battery)?;
        Ok(parse_battery(&r))
    }

    pub fn set_dpi_stages(&self, stages: &DpiStages) -> Result<(), HidError> {
        let norm = stages.normalized(self.spec.max_dpi);
        self.transact_with_fallback(|tx| cmd_set_dpi_stages(tx, &norm, self.spec.max_dpi))?;
        if let Some(active) = norm.active_pair() {
            self.transact_with_fallback(|tx| cmd_set_dpi_xy(tx, active, self.spec.max_dpi))?;
        }
        Ok(())
    }

    pub fn set_polling_rate(&self, rate: PollingRate) -> Result<(), HidError> {
        self.transact_with_fallback(|tx| cmd_set_polling_rate(tx, rate))?;
        Ok(())
    }

    pub fn set_idle_time(&self, secs: u16) -> Result<(), HidError> {
        self.transact_with_fallback(|tx| cmd_set_idle_time(tx, secs))?;
        Ok(())
    }

    pub fn set_low_battery_threshold(&self, raw: u8) -> Result<(), HidError> {
        self.transact_with_fallback(|tx| cmd_set_low_battery_threshold(tx, raw))?;
        Ok(())
    }
}
