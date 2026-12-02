use super::*;
use crate::graphics::{LaunchEnvironment, validate_gpu};

const ARM_SUMMARY: &str = "
Devices:
========
GPU0:
    vendorID     = 0x13b5
    deviceID     = 0xa8670002
    deviceType   = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU
    deviceName   = Mali-G610 (Panfrost)
GPU1:
    vendorID     = 0x10005
    deviceID     = 0x0000
    deviceType   = PHYSICAL_DEVICE_TYPE_CPU
    deviceName   = llvmpipe (LLVM 20.1.0, 128 bits)
GPU2:
    vendorID     = 0x5143
    deviceType   = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU
    deviceName   = incomplete row
";

#[test]
fn without_drm_arm_can_select_vulkan_model_without_truncating_device_id() {
    let devices = merge(Vec::new(), parse_summary(ARM_SUMMARY));
    assert_eq!(devices.len(), 1);
    let gpu = &devices[0];
    assert_eq!(gpu.id, "vulkan:13b5:a8670002");
    assert_eq!(gpu.label, "Mali-G610 (Panfrost) [Vulkan 13b5:a8670002]");
    assert_eq!(gpu.device_id, Some(0xa8670002));
    assert!(gpu.gamescope_supported);
    assert!(!gpu.direct_supported);

    let custom = EnvironmentOverride::Set("/opt/anland/icd.json".to_owned());
    let config = LaunchConfig {
        gpu: Some(gpu.id.clone()),
        environment: [("VK_DRIVER_FILES".to_owned(), custom.clone())].into(),
        ..LaunchConfig::default()
    };
    assert_eq!(validate_gpu(config.gpu.as_deref(), &devices), Ok(()));
    assert_eq!(
        LaunchEnvironment::prepare(&config, false, &devices)
            .unwrap()
            .gamescope_preference(),
        Some("13b5:a8670002")
    );
    assert_eq!(
        crate::graphics::launch_environment(&config, &devices).get("VK_DRIVER_FILES"),
        Some(&custom)
    );
}

#[test]
fn offers_only_automatic_selection_when_vulkan_cannot_distinguish_a_model() {
    let repeated = format!("{ARM_SUMMARY}\n{}", ARM_SUMMARY.replace("GPU0:", "GPU3:"));
    let devices = merge(Vec::new(), parse_summary(&repeated));
    assert_eq!(devices.len(), 1);
    assert!(!devices[0].gamescope_supported);
    assert!(validate_gpu(Some(&devices[0].id), &devices).is_err());
    assert_eq!(validate_gpu(None, &devices), Ok(()));
    assert!(merge(Vec::new(), parse_summary("not a Vulkan summary")).is_empty());
}

#[test]
fn a_platform_drm_node_triggers_vulkan_fallback_even_beside_selectable_pci() {
    let device = |id: &str, pci_address: Option<&str>, model: Option<(u32, u32)>| Device {
        id: id.to_owned(),
        label: id.to_owned(),
        pci_address: pci_address.map(str::to_owned),
        vendor_id: model.map(|(vendor, _)| vendor),
        device_id: model.map(|(_, device)| device),
        gamescope_supported: model.is_some(),
        direct_supported: pci_address.is_some(),
        proprietary_nvidia: false,
    };
    let drm = vec![
        device(
            "pci:0000:01:00.0",
            Some("0000:01:00.0"),
            Some((0x8086, 0xa788)),
        ),
        device("platform:soc/gpu", None, None),
    ];
    assert!(!super::super::needs_vulkan_probe(&drm[..1]));
    assert!(super::super::needs_vulkan_probe(&drm));
    let devices = merge(drm, parse_summary(ARM_SUMMARY));
    assert_eq!(devices.len(), 3);
    assert_eq!(devices[2].id, "vulkan:13b5:a8670002");
    assert!(devices[2].gamescope_supported);
}

#[test]
fn probe_key_tracks_custom_loader_paths_but_not_unrelated_or_device_filter_overrides() {
    let driver = EnvironmentOverride::Set("/opt/custom.json".to_owned());
    let config = LaunchConfig {
        environment: [
            ("VK_DRIVER_FILES".to_owned(), driver.clone()),
            ("LD_LIBRARY_PATH".to_owned(), EnvironmentOverride::Unset),
            (
                "DRI_PRIME".to_owned(),
                EnvironmentOverride::Set("1".to_owned()),
            ),
            ("LANG".to_owned(), EnvironmentOverride::Unset),
        ]
        .into(),
        ..LaunchConfig::default()
    };
    assert_eq!(
        driver_environment(&config),
        [
            ("VK_DRIVER_FILES", driver),
            ("LD_LIBRARY_PATH", EnvironmentOverride::Unset),
        ]
        .into()
    );
}

#[test]
fn pending_discovery_is_shared_and_empty_discovery_becomes_retryable() {
    let now = Instant::now();
    let environment = DriverEnvironment::new();
    let mut entry = CachedProbe {
        environment: environment.clone(),
        result: Arc::new(OnceCell::new()),
    };
    assert!(entry.reusable(&environment, now));

    entry.result = Arc::new(OnceCell::new_with(Some(ProbeResult {
        devices: Vec::new(),
        expires_at: now + EMPTY_TTL,
    })));
    assert!(entry.reusable(&environment, now));
    assert!(!entry.reusable(&environment, now + EMPTY_TTL));
}
