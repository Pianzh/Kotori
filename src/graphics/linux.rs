use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::config::LaunchConfig;

use super::Device;

mod vulkan;

pub(super) async fn discover_devices(config: &LaunchConfig) -> Vec<Device> {
    let drm = match tokio::task::spawn_blocking(drm_devices).await {
        Ok(drm) => drm,
        Err(error) => {
            tracing::warn!(%error, "无法读取 DRM 设备");
            Vec::new()
        }
    };
    if needs_vulkan_probe(&drm) {
        return vulkan::merge(drm, vulkan::discover(config).await);
    }
    drm
}

fn needs_vulkan_probe(devices: &[Device]) -> bool {
    !devices.iter().any(|device| device.gamescope_supported)
        || devices.iter().any(|device| device.pci_address.is_none())
}

fn drm_devices() -> Vec<Device> {
    let pci_ids = [
        "/usr/share/hwdata/pci.ids",
        "/usr/share/misc/pci.ids",
        "/usr/share/pci.ids",
    ]
    .iter()
    .find_map(|path| fs::read_to_string(path).ok());
    enumerate(
        Path::new("/sys/class/drm"),
        Path::new("/sys/devices"),
        pci_ids.as_deref(),
    )
}

pub(super) fn enumerate(drm: &Path, sys_devices: &Path, pci_ids: Option<&str>) -> Vec<Device> {
    let Ok(entries) = fs::read_dir(drm) else {
        return Vec::new();
    };
    let mut devices = BTreeMap::new();
    for node in entries.flatten() {
        let name = node.file_name();
        let name = name.to_string_lossy();
        let Some(index) = name.strip_prefix("renderD") else {
            continue;
        };
        if index.parse::<u32>().is_err() {
            continue;
        }
        let Ok(path) = node.path().join("device").canonicalize() else {
            continue;
        };
        let Some(device) = identify(&path, sys_devices, pci_ids) else {
            continue;
        };
        devices.entry(device.id.clone()).or_insert(device);
    }
    let mut devices = devices.into_values().collect::<Vec<_>>();
    let mut models = BTreeMap::new();
    let mut nvidia_count = 0;
    for device in &devices {
        if let Some(pair) = device.vendor_id.zip(device.device_id) {
            *models.entry(pair).or_insert(0) += 1;
        }
        // NVIDIA's offload layer switches by driver, not by PCI address.
        if device.vendor_id == Some(0x10de) {
            nvidia_count += 1;
        }
    }
    for device in &mut devices {
        device.gamescope_supported = device
            .vendor_id
            .zip(device.device_id)
            .is_some_and(|pair| models[&pair] == 1);
        device.direct_supported =
            device.pci_address.is_some() && (!device.proprietary_nvidia || nvidia_count == 1);
    }
    devices
}

fn identify(path: &Path, sys_devices: &Path, pci_ids: Option<&str>) -> Option<Device> {
    let name = path.file_name()?.to_str()?;
    let driver = fs::read_link(path.join("driver")).ok();
    let driver = driver
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    let is_pci = fs::read_link(path.join("subsystem"))
        .is_ok_and(|bus| bus.file_name().is_some_and(|name| name == "pci"));
    let (id, label, pci_address, vendor_id, device_id) = if is_pci {
        let vendor = hex_id(path, "vendor");
        let model = hex_id(path, "device");
        let model_name = vendor
            .zip(model)
            .and_then(|(vendor, model)| pci_name(pci_ids?, vendor, model));
        let label = model_name.or(driver).unwrap_or("PCI GPU");
        (
            format!("pci:{name}"),
            format!("{label} [{name}]"),
            Some(name.to_owned()),
            vendor,
            model,
        )
    } else {
        let physical_path = path.strip_prefix(sys_devices).ok()?.to_str()?;
        let label = driver.map_or_else(|| name.to_owned(), |driver| format!("{driver} [{name}]"));
        (format!("platform:{physical_path}"), label, None, None, None)
    };

    Some(Device {
        id,
        label,
        pci_address,
        vendor_id,
        device_id,
        gamescope_supported: false,
        direct_supported: false,
        proprietary_nvidia: driver == Some("nvidia"),
    })
}

fn hex_id(path: &Path, name: &str) -> Option<u32> {
    let raw = fs::read_to_string(path.join(name)).ok()?;
    u32::from_str_radix(raw.trim().strip_prefix("0x")?, 16).ok()
}

fn pci_name(db: &str, vendor: u32, device: u32) -> Option<&str> {
    let vendor = format!("{vendor:04x}  ");
    let device = format!("\t{device:04x}  ");
    db.lines()
        .skip_while(|line| !line.starts_with(&vendor))
        .skip(1)
        .take_while(|line| line.starts_with(['\t', '#']) || line.is_empty())
        .find_map(|line| line.strip_prefix(&device).map(str::trim))
}
