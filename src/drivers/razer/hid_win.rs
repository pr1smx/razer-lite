//! Native Windows HID transport for Razer 91-byte Feature Reports.
//!
//! Windows blocks `GENERIC_READ | GENERIC_WRITE` on active system mice, so we
//! open the `MI_00` control interface with `dwDesiredAccess = 0` and
//! `FILE_SHARE_READ | FILE_SHARE_WRITE`, then use `HidD_SetFeature` /
//! `HidD_GetFeature`.

use std::ffi::OsString;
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

use super::protocol::{
    cmd_get_battery, cmd_get_dpi_stages, cmd_get_dpi_xy, cmd_get_firmware, cmd_get_idle_time,
    cmd_get_low_battery_threshold, cmd_get_polling_rate, cmd_get_serial, cmd_set_dpi_stages,
    cmd_set_dpi_xy, cmd_set_idle_time, cmd_set_low_battery_threshold, cmd_set_polling_rate,
    device_display_name, lookup_device, low_bat_pct_to_raw, low_bat_raw_to_pct, parse_battery,
    parse_dpi_stages, parse_dpi_xy, parse_firmware, parse_idle_time, parse_low_battery_threshold,
    parse_polling_rate, parse_serial, DeviceSpec, PollingRate, FEATURE_BUF_LEN, RAZER_VID,
    STATUS_BUSY, STATUS_NEW, STATUS_NOT_SUPPORTED, STATUS_SUCCESS, STATUS_TIMEOUT,
};
use crate::model::{
    BatteryStatus, Brand, DeviceCapabilities, DpiStages, DriverError, MouseDriver, MouseSnapshot,
    MAX_DPI_STAGES,
};

const ERROR_ACCESS_DENIED: u32 = 5;

#[derive(Debug, Clone)]
pub struct FoundRazerDevice {
    pub device_id: String,
    pub path: Vec<u16>,
    pub spec: DeviceSpec,
}

#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub devices: Vec<FoundRazerDevice>,
    pub denied_devices: Vec<DeviceSpec>,
}

fn parse_hex_tag(lower: &str, tag: &str) -> Option<u16> {
    let idx = lower.find(tag)?;
    let start = idx + tag.len();
    let hex = lower.get(start..start + 4)?;
    u16::from_str_radix(hex, 16).ok()
}

fn open_feature_handle(path: &[u16]) -> Result<HANDLE, DriverError> {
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
        let code = unsafe { GetLastError() };
        if code == ERROR_ACCESS_DENIED {
            return Err(DriverError::PermissionDenied {
                brand: Brand::Razer,
                device_name: "Razer Mouse".to_string(),
                pid: 0,
            });
        }
        return Err(DriverError::Io(format!("Windows HID 错误码: {}", code)));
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

        wide.push(0);
        let spec = lookup_device(pid);
        let handle = match open_feature_handle(&wide) {
            Ok(h) => h,
            Err(DriverError::PermissionDenied { .. }) => {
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
                device_id: format!("razer:{:04x}:{}", pid, lower),
                path: wide,
                spec,
            });
        }
    }

    unsafe { SetupDiDestroyDeviceInfoList(dev_info) };

    scan.devices.sort_by_key(|d| (!d.spec.known, d.spec.pid));
    scan.denied_devices.sort_by_key(|d| (!d.known, d.pid));
    scan
}

pub struct RazerHidDevice {
    handle: HANDLE,
    device_id: String,
    pub spec: DeviceSpec,
}

unsafe impl Send for RazerHidDevice {}

impl Drop for RazerHidDevice {
    fn drop(&mut self) {
        if self.handle != 0 && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

impl RazerHidDevice {
    pub fn open(found: &FoundRazerDevice) -> Result<Self, DriverError> {
        let handle = open_feature_handle(&found.path).map_err(|e| match e {
            DriverError::PermissionDenied { .. } => DriverError::PermissionDenied {
                brand: Brand::Razer,
                device_name: device_display_name(&found.spec),
                pid: found.spec.pid,
            },
            other => other,
        })?;
        Ok(Self {
            handle,
            device_id: found.device_id.clone(),
            spec: found.spec,
        })
    }

    pub fn transact(&self, req: &[u8; FEATURE_BUF_LEN]) -> Result<[u8; FEATURE_BUF_LEN], DriverError> {
        let ok = unsafe {
            HidD_SetFeature(
                self.handle,
                req.as_ptr() as *const _,
                FEATURE_BUF_LEN as u32,
            )
        };
        if ok == 0 {
            return Err(DriverError::Io(format!(
                "HidD_SetFeature 失败 (错误码 {})",
                unsafe { GetLastError() }
            )));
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
                return Err(DriverError::Io(format!(
                    "HidD_GetFeature 失败 (错误码 {})",
                    unsafe { GetLastError() }
                )));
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
                return Err(DriverError::DeviceSleeping);
            }
            return Err(DriverError::DeviceRejected(status));
        }

        if saw_mismatched_success {
            Err(DriverError::InvalidResponse)
        } else {
            Err(DriverError::DeviceSleeping)
        }
    }

    fn transact_with_fallback<F>(&self, build: F) -> Result<[u8; FEATURE_BUF_LEN], DriverError>
    where
        F: Fn(u8) -> [u8; FEATURE_BUF_LEN],
    {
        let primary = build(self.spec.tx_id);
        match self.transact(&primary) {
            Ok(resp) => Ok(resp),
            Err(DriverError::DeviceSleeping) | Err(DriverError::DeviceRejected(STATUS_NOT_SUPPORTED))
                if !self.spec.known && self.spec.tx_id != 0xFF =>
            {
                let fallback = build(0xFF);
                self.transact(&fallback)
            }
            Err(e) => Err(e),
        }
    }
}

impl MouseDriver for RazerHidDevice {
    fn brand(&self) -> Brand {
        Brand::Razer
    }

    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn read_snapshot(&self) -> MouseSnapshot {
        let mut snap = MouseSnapshot {
            brand: Brand::Razer,
            device_id: self.device_id.clone(),
            device_name: device_display_name(&self.spec),
            vid: RAZER_VID,
            pid: self.spec.pid,
            connection_label: "2.4G".to_string(),
            firmware: String::new(),
            serial: String::new(),
            battery_pct: None,
            battery_status: BatteryStatus::Unknown,
            polling_hz: None,
            current_dpi: None,
            dpi_stages: None,
            idle_secs: None,
            low_battery_pct: None,
            angle_snap: None,
            sleeping: false,
            capabilities: DeviceCapabilities::razer_default(
                self.spec.max_dpi,
                self.spec.supports_idle,
                self.spec.supports_low_bat,
            ),
        };

        let mark_sleep = |e: &DriverError, sleeping: &mut bool| {
            if matches!(e, DriverError::DeviceSleeping) {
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
                    let (_raw, pct) = parse_battery(&r);
                    snap.battery_pct = Some(pct);
                    snap.battery_status = BatteryStatus::Discharging;
                }
                Err(e) => mark_sleep(&e, &mut snap.sleeping),
            }
        }

        match self.transact_with_fallback(cmd_get_polling_rate) {
            Ok(r) => snap.polling_hz = parse_polling_rate(&r).map(|p| p.hz()),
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
                Ok(r) => snap.low_battery_pct = Some(low_bat_raw_to_pct(parse_low_battery_threshold(&r))),
                Err(e) => mark_sleep(&e, &mut snap.sleeping),
            }
        }

        snap
    }

    fn read_battery(&self) -> Result<(u8, BatteryStatus), DriverError> {
        let r = self.transact_with_fallback(cmd_get_battery)?;
        let (_raw, pct) = parse_battery(&r);
        Ok((pct, BatteryStatus::Discharging))
    }

    fn set_dpi_stages(&self, stages: &DpiStages) -> Result<(), DriverError> {
        let norm = stages.normalized(self.spec.max_dpi, MAX_DPI_STAGES);
        self.transact_with_fallback(|tx| cmd_set_dpi_stages(tx, &norm, self.spec.max_dpi))?;
        if let Some(active) = norm.active_pair() {
            self.transact_with_fallback(|tx| cmd_set_dpi_xy(tx, active, self.spec.max_dpi))?;
        }
        Ok(())
    }

    fn set_polling_hz(&self, hz: u16) -> Result<(), DriverError> {
        let rate = PollingRate::from_hz(hz).ok_or(DriverError::Unsupported)?;
        self.transact_with_fallback(|tx| cmd_set_polling_rate(tx, rate))?;
        Ok(())
    }

    fn set_idle_secs(&self, secs: u16) -> Result<(), DriverError> {
        self.transact_with_fallback(|tx| cmd_set_idle_time(tx, secs))?;
        Ok(())
    }

    fn set_low_battery_pct(&self, pct: u8) -> Result<(), DriverError> {
        let raw = low_bat_pct_to_raw(pct);
        self.transact_with_fallback(|tx| cmd_set_low_battery_threshold(tx, raw))?;
        Ok(())
    }

    fn set_angle_snap(&self, _enabled: bool) -> Result<(), DriverError> {
        Err(DriverError::Unsupported)
    }
}
