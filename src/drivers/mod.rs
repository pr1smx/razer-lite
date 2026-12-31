//! Multi-brand mouse driver registry and auto-discovery.

pub mod corsair;
pub mod razer;

use crate::model::{DeniedDevice, DetectedDevice, DriverError, MouseDriver};

#[derive(Debug, Clone)]
pub enum FoundDevice {
    Corsair(corsair::hid_win::FoundCorsairDevice),
    Razer(razer::hid_win::FoundRazerDevice),
}

impl FoundDevice {
    pub fn summary(&self) -> DetectedDevice {
        match self {
            Self::Corsair(d) => DetectedDevice {
                device_id: d.device_id.clone(),
                brand: crate::model::Brand::Corsair,
                name: d.display_name.clone(),
                vid: corsair::protocol::CORSAIR_VID,
                pid: d.effective_pid,
            },
            Self::Razer(d) => DetectedDevice {
                device_id: d.device_id.clone(),
                brand: crate::model::Brand::Razer,
                name: razer::protocol::device_display_name(&d.spec),
                vid: razer::protocol::RAZER_VID,
                pid: d.spec.pid,
            },
        }
    }

    pub fn device_id(&self) -> &str {
        match self {
            Self::Corsair(d) => &d.device_id,
            Self::Razer(d) => &d.device_id,
        }
    }
}

#[derive(Debug, Default)]
pub struct ScanSummary {
    pub devices: Vec<FoundDevice>,
    pub denied: Vec<DeniedDevice>,
}

/// Scan Corsair (no admin needed) and Razer devices across Windows HID interfaces.
pub fn scan_all_devices() -> ScanSummary {
    let mut summary = ScanSummary::default();

    let corsair_scan = corsair::hid_win::scan_corsair_devices();
    for d in corsair_scan.devices {
        summary.devices.push(FoundDevice::Corsair(d));
    }
    for d in corsair_scan.denied_devices {
        summary.denied.push(DeniedDevice {
            brand: crate::model::Brand::Corsair,
            name: d.name,
            pid: d.pid,
        });
    }

    let razer_scan = razer::hid_win::scan_razer_devices();
    for d in razer_scan.devices {
        summary.devices.push(FoundDevice::Razer(d));
    }
    for d in razer_scan.denied_devices {
        summary.denied.push(DeniedDevice {
            brand: crate::model::Brand::Razer,
            name: razer::protocol::device_display_name(&d),
            pid: d.pid,
        });
    }

    summary
}

pub fn open_device(found: &FoundDevice) -> Result<Box<dyn MouseDriver>, DriverError> {
    match found {
        FoundDevice::Corsair(d) => Ok(Box::new(corsair::hid_win::CorsairHidDevice::open(d)?)),
        FoundDevice::Razer(d) => Ok(Box::new(razer::hid_win::RazerHidDevice::open(d)?)),
    }
}
