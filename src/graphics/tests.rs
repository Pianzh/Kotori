use super::*;
use std::ffi::OsStr;

fn value<'a>(command: &'a Command, key: &str) -> Option<Option<&'a OsStr>> {
    command
        .as_std()
        .get_envs()
        .find_map(|(name, value)| (name == key).then_some(value))
}

#[test]
fn no_gpu_preserves_inheritance_and_applies_explicit_set_and_unset() {
    let config = LaunchConfig {
        environment: [
            ("SET_EMPTY".into(), EnvironmentOverride::Set(String::new())),
            ("TO_REMOVE".into(), EnvironmentOverride::Unset),
            (
                "VK_ICD_FILENAMES".into(),
                EnvironmentOverride::Set("manual.json".into()),
            ),
        ]
        .into(),
        ..LaunchConfig::default()
    };
    for direct in [false, true] {
        let plan = LaunchEnvironment::prepare(&config, direct, &[]).unwrap();
        let mut command = Command::new("dummy");
        plan.apply(&mut command);
        assert_eq!(value(&command, "PATH"), None);
        assert_eq!(value(&command, "SET_EMPTY"), Some(Some(OsStr::new(""))));
        assert_eq!(value(&command, "TO_REMOVE"), Some(None));
        assert_eq!(
            value(&command, "VK_ICD_FILENAMES"),
            Some(Some(OsStr::new("manual.json")))
        );
        assert_eq!(value(&command, "__EGL_VENDOR_LIBRARY_FILENAMES"), None);
        if direct {
            assert_eq!(value(&command, "ENABLE_GAMESCOPE_WSI"), None);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, path::Path};

    fn link_node(drm: &Path, node: &str, path: &Path) {
        fs::create_dir_all(drm.join(node)).unwrap();
        symlink(path, drm.join(node).join("device")).unwrap();
    }

    fn pci(drm: &Path, sys_devices: &Path, id: &str, node: &str, driver: &str) {
        let path = sys_devices.join(id);
        fs::create_dir_all(&path).unwrap();
        symlink("/sys/bus/pci", path.join("subsystem")).unwrap();
        symlink(
            format!("/sys/bus/pci/drivers/{driver}"),
            path.join("driver"),
        )
        .unwrap();
        let (vendor, device) = if driver == "nvidia" {
            ("0x10de", "0x28e0")
        } else {
            ("0x8086", "0x46a6")
        };
        fs::write(path.join("vendor"), vendor).unwrap();
        fs::write(path.join("device"), device).unwrap();
        link_node(drm, node, &path);
    }

    #[test]
    fn drm_enumeration_uses_physical_identity_for_duplicate_models_and_arm_devices() {
        let root = crate::config::test_scratch("graphics");
        let drm = root.join("drm");
        let sys_devices = root.join("devices");
        assert!(linux::enumerate(&drm, &sys_devices, None).is_empty());
        pci(&drm, &sys_devices, "0000:02:00.0", "renderD129", "i915");
        pci(&drm, &sys_devices, "0000:01:00.0", "renderD130", "i915");
        link_node(&drm, "renderD131", &sys_devices.join("0000:01:00.0"));
        let arm_gpu = sys_devices.join("platform/soc/ffe40000.gpu");
        fs::create_dir_all(&arm_gpu).unwrap();
        symlink("/sys/bus/platform/drivers/panfrost", arm_gpu.join("driver")).unwrap();
        link_node(&drm, "renderD128", &arm_gpu);
        link_node(&drm, "card0-HDMI-1", &sys_devices);
        let db = "8086  Intel Corporation\n\t46a6  Alder Lake Graphics\n";
        let devices = linux::enumerate(&drm, &sys_devices, Some(db));
        assert_eq!(devices.len(), 3);
        let first = &devices[0];
        assert_eq!(first.id, "pci:0000:01:00.0");
        assert_eq!(first.label, "Alder Lake Graphics [0000:01:00.0]");
        assert!(!first.gamescope_supported);
        assert!(LaunchEnvironment::select_gpu(&first.id, false, &devices).is_err());
        assert!(
            matches!(LaunchEnvironment::select_gpu(&first.id, true, &devices).unwrap(), Some(GpuSelection::Mesa(tag)) if tag == "pci-0000_01_00_0")
        );
        assert!(
            matches!(LaunchEnvironment::select_gpu(&devices[1].id, true, &devices).unwrap(), Some(GpuSelection::Mesa(tag)) if tag == "pci-0000_02_00_0")
        );
        assert_eq!(devices[2].id, "platform:platform/soc/ffe40000.gpu");
        assert!(!devices[2].gamescope_supported && !devices[2].direct_supported);
        assert!(selectable_device(&devices[2].id, &devices).is_err());
        assert!(selectable_device("pci:0000:03:00.0", &devices).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_gpu_clears_inherited_pins_but_keeps_manual_environment_in_child() {
        let root = crate::config::test_scratch("graphics-pins");
        let drm = root.join("drm");
        let sys_devices = root.join("devices");
        pci(&drm, &sys_devices, "0000:01:00.0", "renderD128", "nvidia");
        pci(&drm, &sys_devices, "0000:02:00.0", "renderD129", "i915");
        let devices = linux::enumerate(&drm, &sys_devices, None);
        let wsi = "ENABLE_GAMESCOPE_WSI";
        let mut config = LaunchConfig {
            environment: [
                (
                    "VK_DRIVER_FILES".into(),
                    EnvironmentOverride::Set("/opt/drivers/custom_icd.json".into()),
                ),
                (
                    "__GLX_VENDOR_LIBRARY_NAME".into(),
                    EnvironmentOverride::Unset,
                ),
                (wsi.into(), EnvironmentOverride::Set("1".into())),
            ]
            .into(),
            ..LaunchConfig::default()
        };
        for (id, preference) in [
            ("pci:0000:01:00.0", "10de:28e0"),
            ("pci:0000:02:00.0", "8086:46a6"),
        ] {
            config.gpu = Some(id.into());
            let plan = LaunchEnvironment::prepare(&config, false, &devices).unwrap();
            let mut command = Command::new("gamescope");
            command.env("VK_ICD_FILENAMES", "nvidia_icd.json");
            command.env("__EGL_VENDOR_LIBRARY_FILENAMES", "50_mesa.json");
            plan.apply(&mut command);
            assert_eq!(plan.gamescope_preference(), Some(preference));
            assert_eq!(value(&command, "VK_ICD_FILENAMES"), Some(None));
            assert_eq!(
                value(&command, "__EGL_VENDOR_LIBRARY_FILENAMES"),
                Some(None)
            );
            assert_eq!(value(&command, wsi), Some(Some(OsStr::new("1"))));
            assert_eq!(
                value(&command, "VK_DRIVER_FILES"),
                Some(Some(OsStr::new("/opt/drivers/custom_icd.json")))
            );
        }
        config.gpu = Some("pci:0000:01:00.0".into());
        let direct = LaunchEnvironment::prepare(&config, true, &devices).unwrap();
        assert_eq!(
            direct.overrides.get("__VK_LAYER_NV_optimus"),
            Some(&EnvironmentOverride::Set("NVIDIA_only".into()))
        );
        assert_eq!(
            direct.overrides.get("__EGL_VENDOR_LIBRARY_FILENAMES"),
            Some(&EnvironmentOverride::Unset)
        );
        assert_eq!(direct.gamescope_preference(), None);
        assert_eq!(
            direct.overrides.get("__GLX_VENDOR_LIBRARY_NAME"),
            Some(&EnvironmentOverride::Unset),
        );

        pci(&drm, &sys_devices, "0000:03:00.0", "renderD130", "nvidia");
        let devices = linux::enumerate(&drm, &sys_devices, None);
        assert!(LaunchEnvironment::select_gpu("pci:0000:01:00.0", false, &devices).is_err());
        assert!(LaunchEnvironment::select_gpu("pci:0000:01:00.0", true, &devices).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
