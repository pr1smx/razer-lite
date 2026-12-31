//! Native Windows HID transport for Corsair Bragi protocol (65-byte Interrupt reports).
//!
//! Uses overlapped I/O with bounded timeouts so reading never hangs when a
//! wireless mouse sleeps or powers off. Opens the vendor-defined `UP=0xFF42, U=0x0001`
//! interface directly with `GENERIC_READ | GENERIC_WRITE`, which does NOT require
//! Administrator privileges on Windows.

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
    HidD_FreePreparsedData, HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps, HIDP_CAPS,
    HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::protocol::{
    build_get_property, build_heartbeat, build_set_property_u32, corsair_display_name,
    hz_to_pollrate_code, is_matching_response, lookup_corsair_device, parse_battery_permille,
    parse_battery_status, parse_firmware_ver, parse_u32_le, pollrate_code_to_hz,
    supported_rates_from_max, target_byte, BRAGI_CMD_GET, BRAGI_CMD_HEARTBEAT, BRAGI_CMD_SET,
    BRAGI_ERR_NOT_SUPPORTED, BRAGI_ERR_OK, BRAGI_MODE_HARDWARE, BRAGI_MODE_SOFTWARE,
    BRAGI_REPORT_LEN, BRAGI_TARGET_ROOT, BRAGI_USAGE_CMD, BRAGI_USAGE_PAGE, CORSAIR_VID,
    PROP_ANGLE_SNAP, PROP_APP_VER, PROP_BATTERY_LEVEL, PROP_BATTERY_STATUS, PROP_DPI_CURRENT,
    PROP_DPI_INDEX, PROP_DPI_X, PROP_DPI_Y, PROP_IDLE_ENABLED, PROP_IDLE_TIMEOUT_ALT_MS,
    PROP_IDLE_TIMEOUT_MS, PROP_MAX_POLLRATE, PROP_MODE, PROP_PID, PROP_POLLRATE,
    PROP_SUBDEVICE_BITFIELD,
};
use crate::model::{
    BatteryStatus, Brand, DeviceCapabilities, DpiPair, DpiStages, DriverError, MouseDriver,
    MouseSnapshot, MIN_DPI,
};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const IO_TIMEOUT_MS: u32 = 600;
const MAX_READ_ATTEMPTS: usize = 10;

#[derive(Debug, Clone)]
pub struct FoundCorsairDevice {
    pub device_id: String,
    pub path: Vec<u16>,
    pub dongle_pid: u16,
    pub effective_pid: u16,
    pub child_id: Option<u8>,
    pub display_name: String,
    pub is_wireless: bool,
    pub sleeping: bool,
}

#[derive(Debug, Clone)]
pub struct DeniedCorsair {
    pub name: String,
    pub pid: u16,
}

#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub devices: Vec<FoundCorsairDevice>,
    pub denied_devices: Vec<DeniedCorsair>,
}

fn parse_hex_tag(lower: &str, tag: &str) -> Option<u16> {
    let idx = lower.find(tag)?;
    let start = idx + tag.len();
    let hex = lower.get(start..start + 4)?;
    u16::from_str_radix(hex, 16).ok()
}

fn open_query_handle(path: &[u16]) -> Result<HANDLE, u32> {
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle == 0 {
        return Err(unsafe { GetLastError() });
    }
    Ok(handle)
}

fn open_rw_overlapped(path: &[u16]) -> Result<HANDLE, u32> {
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle == 0 {
        return Err(unsafe { GetLastError() });
    }
    Ok(handle)
}

fn is_bragi_cmd_interface(handle: HANDLE) -> bool {
    let mut preparsed = 0isize;
    if unsafe { HidD_GetPreparsedData(handle, &mut preparsed) } == 0 || preparsed == 0 {
        return false;
    }
    let mut caps: HIDP_CAPS = unsafe { std::mem::zeroed() };
    let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
    unsafe { HidD_FreePreparsedData(preparsed) };
    status == HIDP_STATUS_SUCCESS
        && caps.UsagePage == BRAGI_USAGE_PAGE
        && caps.Usage == BRAGI_USAGE_CMD
        && caps.InputReportByteLength as usize == BRAGI_REPORT_LEN
        && caps.OutputReportByteLength as usize == BRAGI_REPORT_LEN
}

struct EventGuard(HANDLE);

impl EventGuard {
    fn new() -> Result<Self, DriverError> {
        let ev = unsafe { CreateEventW(null(), 1, 0, null()) };
        if ev == 0 {
            return Err(DriverError::Io("CreateEventW 失败".to_string()));
        }
        Ok(Self(ev))
    }
}

impl Drop for EventGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn overlapped_write(handle: HANDLE, buf: &[u8; BRAGI_REPORT_LEN]) -> Result<(), DriverError> {
    let ev = EventGuard::new()?;
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = ev.0;

    let mut written: u32 = 0;
    let ok = unsafe {
        WriteFile(
            handle,
            buf.as_ptr() as *const _,
            BRAGI_REPORT_LEN as u32,
            &mut written,
            &mut ov,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(DriverError::Io(format!("WriteFile 失败 (错误码 {})", err)));
        }
        let wait = unsafe { WaitForSingleObject(ev.0, IO_TIMEOUT_MS) };
        if wait == WAIT_TIMEOUT {
            unsafe { CancelIo(handle) };
            return Err(DriverError::DeviceSleeping);
        }
        if wait != WAIT_OBJECT_0 {
            unsafe { CancelIo(handle) };
            return Err(DriverError::Io(format!("WriteFile 等待失败 ({})", wait)));
        }
        let got_ok = unsafe { GetOverlappedResult(handle, &ov, &mut written, 0) };
        if got_ok == 0 {
            return Err(DriverError::Io(format!(
                "WriteFile 结果失败 (错误码 {})",
                unsafe { GetLastError() }
            )));
        }
    }
    Ok(())
}

fn overlapped_read(handle: HANDLE) -> Result<[u8; BRAGI_REPORT_LEN], DriverError> {
    let ev = EventGuard::new()?;
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = ev.0;

    let mut buf = [0u8; BRAGI_REPORT_LEN];
    let mut read: u32 = 0;
    let ok = unsafe {
        ReadFile(
            handle,
            buf.as_mut_ptr() as *mut _,
            BRAGI_REPORT_LEN as u32,
            &mut read,
            &mut ov,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(DriverError::Io(format!("ReadFile 失败 (错误码 {})", err)));
        }
        let wait = unsafe { WaitForSingleObject(ev.0, IO_TIMEOUT_MS) };
        if wait == WAIT_TIMEOUT {
            unsafe { CancelIo(handle) };
            return Err(DriverError::DeviceSleeping);
        }
        if wait != WAIT_OBJECT_0 {
            unsafe { CancelIo(handle) };
            return Err(DriverError::Io(format!("ReadFile 等待失败 ({})", wait)));
        }
        let got_ok = unsafe { GetOverlappedResult(handle, &ov, &mut read, 0) };
        if got_ok == 0 {
            return Err(DriverError::Io(format!(
                "ReadFile 结果失败 (错误码 {})",
                unsafe { GetLastError() }
            )));
        }
    }
    if read == 0 {
        return Err(DriverError::InvalidResponse);
    }
    Ok(buf)
}

fn bragi_transact(
    handle: HANDLE,
    target: u8,
    req: &[u8; BRAGI_REPORT_LEN],
    expected_cmd: u8,
) -> Result<[u8; BRAGI_REPORT_LEN], DriverError> {
    overlapped_write(handle, req)?;
    for _ in 0..MAX_READ_ATTEMPTS {
        let resp = overlapped_read(handle)?;
        if is_matching_response(&resp, target, expected_cmd) {
            let err = resp[3];
            if err == BRAGI_ERR_OK {
                return Ok(resp);
            }
            if err == BRAGI_ERR_NOT_SUPPORTED {
                return Err(DriverError::Unsupported);
            }
            return Err(DriverError::DeviceRejected(err));
        }
        // Ignore asynchronous notifications or stale frames.
    }
    Err(DriverError::InvalidResponse)
}

fn get_prop_raw(handle: HANDLE, target: u8, prop: u8) -> Result<[u8; BRAGI_REPORT_LEN], DriverError> {
    let req = build_get_property(target, prop);
    bragi_transact(handle, target, &req, BRAGI_CMD_GET)
}

fn get_prop_u32(handle: HANDLE, target: u8, prop: u8) -> Result<u32, DriverError> {
    let resp = get_prop_raw(handle, target, prop)?;
    Ok(parse_u32_le(&resp))
}

fn set_prop_u32(handle: HANDLE, target: u8, prop: u8, value: u32) -> Result<(), DriverError> {
    let req = build_set_property_u32(target, prop, value);
    bragi_transact(handle, target, &req, BRAGI_CMD_SET)?;
    Ok(())
}

/// Ensure a Bragi endpoint (dongle or child) is in Software Mode (`PROP_MODE = 2`).
/// Corsair M75 AIR rejects all `SET` commands with error `0x03` while in Hardware Mode (`1`).
fn ensure_software_mode(handle: HANDLE, target: u8) -> Result<Option<u32>, DriverError> {
    let prev = get_prop_u32(handle, target, PROP_MODE).ok();
    if prev == Some(BRAGI_MODE_SOFTWARE) {
        return Ok(prev);
    }
    set_prop_u32(handle, target, PROP_MODE, BRAGI_MODE_SOFTWARE)?;
    thread::sleep(Duration::from_millis(25));
    Ok(prev)
}

fn restore_mode_if_hardware(handle: HANDLE, target: u8, prev_mode: Option<u32>) {
    if prev_mode == Some(BRAGI_MODE_HARDWARE) {
        let _ = set_prop_u32(handle, target, PROP_MODE, BRAGI_MODE_HARDWARE);
    }
}

fn send_heartbeat(handle: HANDLE, target: u8) {
    let req = build_heartbeat(target);
    let _ = bragi_transact(handle, target, &req, BRAGI_CMD_HEARTBEAT);
}

/// Discover Corsair Bragi command endpoints and resolve SLIPSTREAM wireless children.
pub fn scan_corsair_devices() -> ScanResult {
    let mut scan = ScanResult::default();
    let mut hid_guid: GUID = unsafe { std::mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut hid_guid) };

    let dev_info = unsafe {
        SetupDiGetClassDevsW(&hid_guid, null(), 0, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE)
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
        if unsafe { SetupDiEnumDeviceInterfaces(dev_info, null(), &hid_guid, index, &mut did) } == 0
        {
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

        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &did,
                buf.as_mut_ptr() as *mut _,
                required,
                &mut required,
                null_mut(),
            )
        } == 0
        {
            continue;
        }

        let mut wide: Vec<u16> = buf[4..]
            .chunks_exact(2)
            .map(|c| u16::from_ne_bytes([c[0], c[1]]))
            .take_while(|&ch| ch != 0)
            .collect();
        let path_str = OsString::from_wide(&wide).to_string_lossy().into_owned();
        let lower = path_str.to_ascii_lowercase();

        if parse_hex_tag(&lower, "vid_") != Some(CORSAIR_VID) {
            continue;
        }
        let Some(usb_pid) = parse_hex_tag(&lower, "pid_") else {
            continue;
        };
        wide.push(0);

        let qh = match open_query_handle(&wide) {
            Ok(h) => h,
            Err(ERROR_ACCESS_DENIED) => {
                continue;
            }
            Err(_) => continue,
        };
        let is_cmd = is_bragi_cmd_interface(qh);
        unsafe { CloseHandle(qh) };
        if !is_cmd {
            continue;
        }

        let rwh = match open_rw_overlapped(&wide) {
            Ok(h) => h,
            Err(ERROR_ACCESS_DENIED) => {
                if !scan.denied_devices.iter().any(|d| d.pid == usb_pid) {
                    scan.denied_devices.push(DeniedCorsair {
                        name: corsair_display_name(usb_pid),
                        pid: usb_pid,
                    });
                }
                continue;
            }
            Err(_) => continue,
        };

        // Check if this is a SLIPSTREAM dongle supporting subdevice bitfield (0x36).
        match get_prop_u32(rwh, BRAGI_TARGET_ROOT, PROP_SUBDEVICE_BITFIELD) {
            Ok(bitfield) => {
                let mut found_child = false;
                for child_id in 1..=7u8 {
                    if (bitfield >> child_id) & 1 == 0 {
                        continue;
                    }
                    let child_target = target_byte(Some(child_id));
                    let child_pid = get_prop_u32(rwh, child_target, PROP_PID)
                        .ok()
                        .filter(|&v| v != 0 && v != 0xFFFF)
                        .map(|v| v as u16)
                        .unwrap_or(usb_pid);
                    found_child = true;
                    scan.devices.push(FoundCorsairDevice {
                        device_id: format!("corsair:{:04x}:c{}", usb_pid, child_id),
                        path: wide.clone(),
                        dongle_pid: usb_pid,
                        effective_pid: child_pid,
                        child_id: Some(child_id),
                        display_name: corsair_display_name(child_pid),
                        is_wireless: true,
                        sleeping: false,
                    });
                }
                if !found_child {
                    scan.devices.push(FoundCorsairDevice {
                        device_id: format!("corsair:{:04x}:dongle", usb_pid),
                        path: wide,
                        dongle_pid: usb_pid,
                        effective_pid: usb_pid,
                        child_id: None,
                        display_name: "Corsair SLIPSTREAM 接收器（鼠标未唤醒）".to_string(),
                        is_wireless: true,
                        sleeping: true,
                    });
                }
            }
            Err(DriverError::Unsupported) => {
                // Wired direct Bragi mouse.
                scan.devices.push(FoundCorsairDevice {
                    device_id: format!("corsair:{:04x}:wired", usb_pid),
                    path: wide,
                    dongle_pid: usb_pid,
                    effective_pid: usb_pid,
                    child_id: None,
                    display_name: corsair_display_name(usb_pid),
                    is_wireless: false,
                    sleeping: false,
                });
            }
            Err(_) => {
                // Still expose it as sleeping/unreachable dongle so UI can report status.
                scan.devices.push(FoundCorsairDevice {
                    device_id: format!("corsair:{:04x}:dongle", usb_pid),
                    path: wide,
                    dongle_pid: usb_pid,
                    effective_pid: usb_pid,
                    child_id: None,
                    display_name: corsair_display_name(usb_pid),
                    is_wireless: true,
                    sleeping: true,
                });
            }
        }

        unsafe { CloseHandle(rwh) };
    }

    unsafe { SetupDiDestroyDeviceInfoList(dev_info) };

    // Prefer awake devices first.
    scan.devices.sort_by_key(|d| (d.sleeping, d.effective_pid));
    scan
}

pub struct CorsairHidDevice {
    handle: HANDLE,
    found: FoundCorsairDevice,
    target: u8,
}

unsafe impl Send for CorsairHidDevice {}

impl Drop for CorsairHidDevice {
    fn drop(&mut self) {
        if self.handle != 0 && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

impl CorsairHidDevice {
    pub fn open(found: &FoundCorsairDevice) -> Result<Self, DriverError> {
        let handle = open_rw_overlapped(&found.path).map_err(|code| {
            if code == ERROR_ACCESS_DENIED {
                DriverError::PermissionDenied {
                    brand: Brand::Corsair,
                    device_name: found.display_name.clone(),
                    pid: found.effective_pid,
                }
            } else {
                DriverError::Io(format!("打开海盗船 HID 设备失败 (错误码 {})", code))
            }
        })?;
        Ok(Self {
            handle,
            found: found.clone(),
            target: target_byte(found.child_id),
        })
    }

    fn read_active_dpi(&self) -> Option<DpiPair> {
        let x = get_prop_u32(self.handle, self.target, PROP_DPI_X)
            .ok()
            .filter(|&v| v >= MIN_DPI as u32 && v <= 50_000);
        let y = get_prop_u32(self.handle, self.target, PROP_DPI_Y)
            .ok()
            .filter(|&v| v >= MIN_DPI as u32 && v <= 50_000);
        match (x, y) {
            (Some(dx), Some(dy)) => Some(DpiPair {
                x: dx as u16,
                y: dy as u16,
            }),
            _ => get_prop_u32(self.handle, self.target, PROP_DPI_CURRENT)
                .ok()
                .filter(|&v| v >= MIN_DPI as u32 && v <= 50_000)
                .map(|v| DpiPair::uniform(v as u16)),
        }
    }

    fn query_supported_polling_rates(&self) -> Vec<u16> {
        let child_max = get_prop_u32(self.handle, self.target, PROP_MAX_POLLRATE).ok();
        let root_max = if self.target != BRAGI_TARGET_ROOT {
            get_prop_u32(self.handle, BRAGI_TARGET_ROOT, PROP_MAX_POLLRATE).ok()
        } else {
            child_max
        };
        let max_code = match (child_max, root_max) {
            (Some(c), Some(r)) => c.min(r),
            (Some(c), None) => c,
            (None, Some(r)) => r,
            (None, None) => 4,
        };
        supported_rates_from_max(max_code)
    }

    fn read_idle_secs(&self) -> (Option<u16>, bool) {
        if let Ok(ms) = get_prop_u32(self.handle, self.target, PROP_IDLE_TIMEOUT_MS) {
            let secs = (ms / 1000).clamp(60, 5940) as u16;
            return (Some(secs), true);
        }
        if let Ok(ms) = get_prop_u32(self.handle, self.target, PROP_IDLE_TIMEOUT_ALT_MS) {
            let secs = (ms / 1000).clamp(60, 5940) as u16;
            return (Some(secs), true);
        }
        (None, false)
    }
}

impl MouseDriver for CorsairHidDevice {
    fn brand(&self) -> Brand {
        Brand::Corsair
    }

    fn device_id(&self) -> &str {
        &self.found.device_id
    }

    fn read_snapshot(&self) -> MouseSnapshot {
        let spec = lookup_corsair_device(self.found.effective_pid);
        let connection_label = if self.found.is_wireless {
            "SLIPSTREAM 2.4G".to_string()
        } else {
            "USB 有线".to_string()
        };

        let mut snap = MouseSnapshot {
            brand: Brand::Corsair,
            device_id: self.found.device_id.clone(),
            device_name: self.found.display_name.clone(),
            vid: CORSAIR_VID,
            pid: self.found.effective_pid,
            connection_label,
            firmware: String::new(),
            serial: if self.found.is_wireless && self.found.dongle_pid != self.found.effective_pid {
                format!("接收器 0x{:04X}", self.found.dongle_pid)
            } else {
                String::new()
            },
            battery_pct: None,
            battery_status: BatteryStatus::Unknown,
            polling_hz: None,
            current_dpi: None,
            dpi_stages: None,
            idle_secs: None,
            low_battery_pct: None,
            angle_snap: None,
            sleeping: self.found.sleeping,
            capabilities: DeviceCapabilities {
                max_dpi: spec.max_dpi,
                dpi_step: 50,
                max_dpi_stages: 1,
                supported_polling_rates: vec![125, 250, 500, 1000],
                supports_idle: false,
                min_idle_min: 1,
                max_idle_min: 60,
                supports_low_bat_threshold: false,
                supports_angle_snap: false,
            },
        };

        if self.found.sleeping {
            return snap;
        }

        match get_prop_raw(self.handle, self.target, PROP_APP_VER) {
            Ok(resp) => snap.firmware = parse_firmware_ver(&resp),
            Err(DriverError::DeviceSleeping) => {
                snap.sleeping = true;
                return snap;
            }
            Err(_) => {}
        }

        if let Ok(permille) = get_prop_u32(self.handle, self.target, PROP_BATTERY_LEVEL) {
            snap.battery_pct = Some(parse_battery_permille(permille));
        }
        if let Ok(st) = get_prop_u32(self.handle, self.target, PROP_BATTERY_STATUS) {
            snap.battery_status = parse_battery_status(st);
        }

        snap.capabilities.supported_polling_rates = self.query_supported_polling_rates();
        let poll_target = if self.found.is_wireless {
            BRAGI_TARGET_ROOT
        } else {
            self.target
        };
        if let Ok(code) = get_prop_u32(self.handle, poll_target, PROP_POLLRATE)
            .or_else(|_| get_prop_u32(self.handle, self.target, PROP_POLLRATE))
        {
            snap.polling_hz = pollrate_code_to_hz(code);
        }

        if let Some(dpi) = self.read_active_dpi() {
            snap.current_dpi = Some(dpi);
            // M75 AIR returns NOT_SUPPORTED on PROP_DPI_INDEX (0x1E) => single-stage DPI mode.
            let _has_stages = get_prop_u32(self.handle, self.target, PROP_DPI_INDEX).is_ok();
            snap.capabilities.max_dpi_stages = 1;
            snap.dpi_stages = Some(DpiStages::single(dpi));
        }

        let (idle_secs, supports_idle) = self.read_idle_secs();
        snap.idle_secs = idle_secs;
        snap.capabilities.supports_idle = supports_idle;

        if let Ok(snap_val) = get_prop_u32(self.handle, self.target, PROP_ANGLE_SNAP) {
            snap.angle_snap = Some(snap_val != 0);
            snap.capabilities.supports_angle_snap = true;
        }

        snap
    }

    fn read_battery(&self) -> Result<(u8, BatteryStatus), DriverError> {
        if self.found.sleeping {
            return Err(DriverError::DeviceSleeping);
        }
        let permille = get_prop_u32(self.handle, self.target, PROP_BATTERY_LEVEL)?;
        let status = get_prop_u32(self.handle, self.target, PROP_BATTERY_STATUS)
            .map(parse_battery_status)
            .unwrap_or(BatteryStatus::Unknown);
        Ok((parse_battery_permille(permille), status))
    }

    fn set_dpi_stages(&self, stages: &DpiStages) -> Result<(), DriverError> {
        if self.found.sleeping {
            return Err(DriverError::DeviceSleeping);
        }
        let spec = lookup_corsair_device(self.found.effective_pid);
        let pair = stages
            .active_pair()
            .or_else(|| stages.stages.first().copied())
            .ok_or(DriverError::InvalidResponse)?
            .clamped(spec.max_dpi);

        // Must enter and stay in Software Mode (`PROP_MODE = 2`) for custom DPI to apply and stay active.
        ensure_software_mode(self.handle, self.target)?;
        set_prop_u32(self.handle, self.target, PROP_DPI_X, pair.x as u32)?;
        set_prop_u32(self.handle, self.target, PROP_DPI_Y, pair.y as u32)?;
        if pair.is_linked() {
            let _ = set_prop_u32(self.handle, self.target, PROP_DPI_CURRENT, pair.x as u32);
        }
        thread::sleep(Duration::from_millis(60));
        Ok(())
    }

    fn set_polling_hz(&self, hz: u16) -> Result<(), DriverError> {
        if self.found.sleeping {
            return Err(DriverError::DeviceSleeping);
        }
        let code = hz_to_pollrate_code(hz).ok_or(DriverError::Unsupported)?;
        // On SLIPSTREAM wireless mice, polling rate lives on the dongle (`0x08`) and triggers USB re-enumeration.
        ensure_software_mode(self.handle, BRAGI_TARGET_ROOT)?;
        let req = build_set_property_u32(BRAGI_TARGET_ROOT, PROP_POLLRATE, code);
        overlapped_write(self.handle, &req)?;
        for _ in 0..MAX_READ_ATTEMPTS {
            match overlapped_read(self.handle) {
                Ok(resp) if is_matching_response(&resp, BRAGI_TARGET_ROOT, BRAGI_CMD_SET) => {
                    let err = resp[3];
                    if err == BRAGI_ERR_OK {
                        return Ok(());
                    }
                    if err == BRAGI_ERR_NOT_SUPPORTED {
                        return Err(DriverError::Unsupported);
                    }
                    return Err(DriverError::DeviceRejected(err));
                }
                Ok(_) => continue,
                // Dongle may immediately reset USB after accepting the polling rate command.
                Err(DriverError::DeviceSleeping) | Err(DriverError::Io(_)) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn set_idle_secs(&self, secs: u16) -> Result<(), DriverError> {
        if self.found.sleeping {
            return Err(DriverError::DeviceSleeping);
        }
        let ms = (secs.clamp(60, 3600) as u32) * 1000;
        let prev_mode = ensure_software_mode(self.handle, self.target)?;
        let _ = set_prop_u32(self.handle, self.target, PROP_IDLE_ENABLED, 1);
        let res = match set_prop_u32(self.handle, self.target, PROP_IDLE_TIMEOUT_MS, ms) {
            Ok(()) => Ok(()),
            Err(DriverError::Unsupported) => {
                set_prop_u32(self.handle, self.target, PROP_IDLE_TIMEOUT_ALT_MS, ms)
            }
            Err(e) => Err(e),
        };
        // Sleep timer persists in hardware flash, so restore Hardware Mode if we weren't already in SW mode.
        restore_mode_if_hardware(self.handle, self.target, prev_mode);
        res
    }

    fn set_low_battery_pct(&self, _pct: u8) -> Result<(), DriverError> {
        Err(DriverError::Unsupported)
    }

    fn set_angle_snap(&self, enabled: bool) -> Result<(), DriverError> {
        if self.found.sleeping {
            return Err(DriverError::DeviceSleeping);
        }
        let prev_mode = ensure_software_mode(self.handle, self.target)?;
        let res = set_prop_u32(
            self.handle,
            self.target,
            PROP_ANGLE_SNAP,
            if enabled { 1 } else { 0 },
        );
        // Angle snapping persists in hardware flash, so restore Hardware Mode if we weren't already in SW mode.
        restore_mode_if_hardware(self.handle, self.target, prev_mode);
        res
    }

    fn keep_alive(&self) {
        if !self.found.sleeping {
            send_heartbeat(self.handle, BRAGI_TARGET_ROOT);
            if self.target != BRAGI_TARGET_ROOT {
                send_heartbeat(self.handle, self.target);
            }
        }
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    #[ignore = "touches live Corsair M75 AIR hardware"]
    fn live_corsair_write_roundtrip() {
        let scan = scan_corsair_devices();
        let found = scan.devices.first().expect("expected connected Corsair device");
        let dev = CorsairHidDevice::open(found).expect("open Corsair device");
        let orig = dev.read_snapshot();
        assert!(!orig.sleeping, "mouse must be awake");

        let orig_dpi = orig.current_dpi.expect("dpi readable");
        let orig_idle = orig.idle_secs.expect("idle readable");
        let orig_snap = orig.angle_snap.expect("angle_snap readable");

        // 1. Sleep timer write + readback + restore
        let test_idle = if orig_idle == 600 { 300 } else { 600 };
        dev.set_idle_secs(test_idle).expect("set_idle_secs failed");
        let after_idle = dev.read_snapshot();
        assert_eq!(after_idle.idle_secs, Some(test_idle), "idle readback mismatch");
        dev.set_idle_secs(orig_idle).expect("restore idle failed");

        // 2. Angle snap write + readback + restore
        dev.set_angle_snap(!orig_snap).expect("set_angle_snap failed");
        let after_snap = dev.read_snapshot();
        assert_eq!(after_snap.angle_snap, Some(!orig_snap), "angle_snap readback mismatch");
        dev.set_angle_snap(orig_snap).expect("restore angle_snap failed");

        // 3. DPI write + readback (in SW mode) + restore
        let test_dpi = if orig_dpi.x == 1200 {
            DpiPair::uniform(1600)
        } else {
            DpiPair::uniform(1200)
        };
        dev.set_dpi_stages(&DpiStages::single(test_dpi))
            .expect("set_dpi_stages failed");
        let after_dpi = dev.read_snapshot();
        assert_eq!(after_dpi.current_dpi, Some(test_dpi), "dpi readback mismatch");
        dev.set_dpi_stages(&DpiStages::single(orig_dpi))
            .expect("restore dpi failed");

        let final_snap = dev.read_snapshot();
        println!(
            "LIVE ROUNDTRIP OK: dpi={:?}, idle={:?}s, angle_snap={:?}, poll={:?}Hz",
            final_snap.current_dpi,
            final_snap.idle_secs,
            final_snap.angle_snap,
            final_snap.polling_hz
        );
    }
}
