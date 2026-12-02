//! 本机图形设备与启动环境。选择 ID 不依赖 DRM 节点或 Vulkan 枚举序号。

use std::collections::BTreeMap;

use serde::Serialize;
use tokio::process::Command;

use crate::config::{EnvironmentOverride, LaunchConfig};

#[cfg(target_os = "linux")]
mod linux;

#[derive(Debug, Serialize)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub pci_address: Option<String>,
    pub vendor_id: Option<u32>,
    pub device_id: Option<u32>,
    /// gamescope 能用唯一 Vulkan 型号 ID 表达选择；实际呈现能力仍由驱动决定。
    pub gamescope_supported: bool,
    /// Linux Wine 直启有可用的 Mesa 地址或 NVIDIA PRIME 偏好。
    pub direct_supported: bool,
    #[cfg(target_os = "linux")]
    #[serde(skip)]
    proprietary_nvidia: bool,
}

/// PCI 设备直接读取 DRM；平台设备可补充可用 Vulkan 驱动报告的型号。
pub async fn discover_devices(config: &LaunchConfig) -> Vec<Device> {
    #[cfg(target_os = "linux")]
    return linux::discover_devices(config).await;
    #[cfg(not(target_os = "linux"))]
    {
        let _ = config;
        Vec::new()
    }
}

pub fn validate_gpu(id: Option<&str>, devices: &[Device]) -> Result<(), String> {
    if let Some(id) = id {
        selectable_device(id, devices)?;
    }
    Ok(())
}

fn selectable_device<'a>(id: &str, devices: &'a [Device]) -> Result<&'a Device, String> {
    let device = devices
        .iter()
        .find(|device| device.id == id)
        .ok_or_else(|| format!("找不到显卡 {id}，请重新选择显卡或设为自动"))?;
    if !device.gamescope_supported && !device.direct_supported {
        return Err(format!("无法可靠指定显卡 {}，请使用自动选择", device.label));
    }
    Ok(device)
}

// 这些变量可以隐藏 Vulkan 驱动、强制 NVIDIA offload，或覆盖基于 PCI 地址的 Mesa 选择。
// 只在显式选择真正生效时清除，自动模式完整继承用户环境。
#[cfg(target_os = "linux")]
const GPU_PINS: &[&str] = &[
    "VK_DRIVER_FILES",
    "VK_ICD_FILENAMES",
    "VK_ADD_DRIVER_FILES",
    "VK_LOADER_DRIVERS_SELECT",
    "VK_LOADER_DRIVERS_DISABLE",
    "__EGL_VENDOR_LIBRARY_FILENAMES",
    "__EGL_VENDOR_LIBRARY_DIRS",
    "__NV_PRIME_RENDER_OFFLOAD",
    "__NV_PRIME_RENDER_OFFLOAD_PROVIDER",
    "__GLX_VENDOR_LIBRARY_NAME",
    "__VK_LAYER_NV_optimus",
    "DISABLE_LAYER_NV_OPTIMUS_1",
    "DRI_PRIME",
    "MESA_VK_DEVICE_SELECT",
    "MESA_VK_DEVICE_SELECT_FORCE_DEFAULT_DEVICE",
    "NODEVICE_SELECT",
];

#[cfg(target_os = "linux")]
enum GpuSelection {
    Gamescope(String),
    Mesa(String),
    Nvidia,
}

pub struct LaunchEnvironment {
    overrides: BTreeMap<String, EnvironmentOverride>,
    #[cfg(target_os = "linux")]
    gpu: Option<GpuSelection>,
}

// LaunchSpec 的调试输出不能带出任意环境值（可能包含凭据）。
impl std::fmt::Debug for LaunchEnvironment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LaunchEnvironment")
            .finish_non_exhaustive()
    }
}

/// 设置页中的环境预览：Linux 对应 gamescope 启动，Windows 对应原生直启。
pub fn launch_environment(
    config: &LaunchConfig,
    devices: &[Device],
) -> BTreeMap<String, EnvironmentOverride> {
    let direct = cfg!(windows);
    LaunchEnvironment::prepare(config, direct, devices)
        .map_or_else(|_| base_overrides(config, direct), |plan| plan.overrides)
}

fn base_overrides(config: &LaunchConfig, direct: bool) -> BTreeMap<String, EnvironmentOverride> {
    let mut overrides = defaults(direct);
    overrides.extend(config.environment.clone());
    overrides
}

fn defaults(direct: bool) -> BTreeMap<String, EnvironmentOverride> {
    let mut overrides = BTreeMap::new();
    // 绕开 nested Wayland + NVIDIA 的 gamescope WSI explicit-sync 崩溃
    // （ValveSoftware/gamescope#1662）；不开该层时 DXVK 经 Xwayland 呈现。
    // 手动设置（包括取消）与继承值优先于这个兼容性默认值。
    if cfg!(unix) && !direct && std::env::var_os("ENABLE_GAMESCOPE_WSI").is_none() {
        overrides.insert(
            "ENABLE_GAMESCOPE_WSI".into(),
            EnvironmentOverride::Set("0".into()),
        );
    }
    overrides
}

impl LaunchEnvironment {
    /// 外部启动器自行决定如何运行游戏，沿用用户保存的子进程环境覆盖。
    pub fn custom_launcher(config: &LaunchConfig) -> Result<Self, String> {
        config.validate_environment()?;
        Ok(Self {
            overrides: config.environment.clone(),
            #[cfg(target_os = "linux")]
            gpu: None,
        })
    }

    pub fn prepare(
        config: &LaunchConfig,
        direct: bool,
        devices: &[Device],
    ) -> Result<Self, String> {
        config.validate_environment()?;
        #[cfg(not(target_os = "linux"))]
        let _ = devices;
        #[cfg(target_os = "linux")]
        let gpu = config
            .gpu
            .as_deref()
            .map(|id| Self::select_gpu(id, direct, devices))
            .transpose()?
            .flatten();
        let plan = Self {
            overrides: defaults(direct),
            #[cfg(target_os = "linux")]
            gpu,
        };
        #[cfg(target_os = "linux")]
        let plan = plan.with_gpu_overrides();
        let mut plan = plan;
        // 手动配置最后生效；例如 ARM 的 Vulkan ICD 可能只在显式路径下可见。
        plan.overrides.extend(config.environment.clone());
        Ok(plan)
    }

    #[cfg(target_os = "linux")]
    fn select_gpu(
        id: &str,
        direct: bool,
        devices: &[Device],
    ) -> Result<Option<GpuSelection>, String> {
        let device = selectable_device(id, devices)?;
        if direct {
            if !device.direct_supported {
                tracing::warn!(
                    gpu = id,
                    "直接启动无法可靠固定此显卡，沿用系统和环境变量的选择"
                );
                return Ok(None);
            }
            if device.proprietary_nvidia {
                return Ok(Some(GpuSelection::Nvidia));
            }
            if let Some(address) = &device.pci_address {
                return Ok(Some(GpuSelection::Mesa(format!(
                    "pci-{}",
                    address.replace([':', '.'], "_")
                ))));
            }
        } else if device.gamescope_supported
            && let (Some(vendor), Some(model)) = (device.vendor_id, device.device_id)
        {
            return Ok(Some(GpuSelection::Gamescope(format!(
                "{vendor:04x}:{model:04x}"
            ))));
        }
        Err(format!(
            "gamescope 无法区分同型号显卡或缺少 Vulkan 设备 ID：{}；请改用自动选择",
            device.label
        ))
    }

    #[cfg(unix)]
    pub fn gamescope_preference(&self) -> Option<&str> {
        #[cfg(target_os = "linux")]
        if let Some(GpuSelection::Gamescope(preference)) = &self.gpu {
            return Some(preference);
        }
        None
    }

    pub fn apply(&self, command: &mut Command) {
        for (name, value) in &self.overrides {
            match value {
                EnvironmentOverride::Set(value) => command.env(name, value),
                EnvironmentOverride::Unset => command.env_remove(name),
            };
        }
    }

    #[cfg(target_os = "linux")]
    fn with_gpu_overrides(mut self) -> Self {
        if let Some(gpu) = &self.gpu {
            for name in GPU_PINS {
                self.overrides
                    .insert((*name).into(), EnvironmentOverride::Unset);
            }
            let mut set = |name: &str, value: &str| {
                self.overrides
                    .insert(name.into(), EnvironmentOverride::Set(value.into()));
            };
            match gpu {
                GpuSelection::Gamescope(_) => {}
                GpuSelection::Mesa(tag) => {
                    // 不加 !：Mesa 的 OpenGL loader 会逐字比较该地址标签。
                    set("DRI_PRIME", tag);
                }
                GpuSelection::Nvidia => {
                    set("__NV_PRIME_RENDER_OFFLOAD", "1");
                    set("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
                    set("__VK_LAYER_NV_optimus", "NVIDIA_only");
                }
            }
        }
        self
    }
}

#[cfg(test)]
mod tests;
