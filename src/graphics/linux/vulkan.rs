//! 可选的无窗口 Vulkan 枚举。模型 ID 只能用于 gamescope，不能推断 DRM 地址或 PRIME provider。

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::{io::AsyncReadExt, process::Command, sync::OnceCell};

use crate::config::{EnvironmentOverride, LaunchConfig};

use super::super::{Device, GPU_PINS};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_SUMMARY_BYTES: u64 = 64 * 1024;
const SUCCESS_TTL: Duration = Duration::from_secs(30);
const EMPTY_TTL: Duration = Duration::from_secs(3);
// 用户的自定义 ICD 必须可见，但 DRI_PRIME 等筛掉同款卡的变量不能影响碰撞检查。
const DRIVER_VARS: &[&str] = &[
    "VK_DRIVER_FILES",
    "VK_ICD_FILENAMES",
    "VK_ADD_DRIVER_FILES",
    "VK_LOADER_DRIVERS_SELECT",
    "VK_LOADER_DRIVERS_DISABLE",
    "LD_LIBRARY_PATH",
];

type DriverEnvironment = BTreeMap<&'static str, EnvironmentOverride>;

struct CachedProbe {
    environment: DriverEnvironment,
    result: Arc<OnceCell<ProbeResult>>,
}

struct ProbeResult {
    devices: Vec<VulkanDevice>,
    expires_at: Instant,
}

impl CachedProbe {
    fn reusable(&self, environment: &DriverEnvironment, now: Instant) -> bool {
        // 尚未完成时让同配置的调用者等待同一个进程。
        self.environment == *environment
            && self
                .result
                .get()
                .is_none_or(|result| now < result.expires_at)
    }
}

// 配置锁和缓存锁都不跨越探测。失败只短暂缓存，方便装好驱动后重新打开设置。
static CACHE: Mutex<Option<CachedProbe>> = Mutex::new(None);

fn driver_environment(config: &LaunchConfig) -> DriverEnvironment {
    DRIVER_VARS
        .iter()
        .filter_map(|&name| {
            config
                .environment
                .get(name)
                .cloned()
                .map(|value| (name, value))
        })
        .collect()
}

pub(super) async fn discover(config: &LaunchConfig) -> Vec<VulkanDevice> {
    let environment = driver_environment(config);
    let result = {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.reusable(&environment, Instant::now()))
        {
            Arc::clone(&entry.result)
        } else {
            let result = Arc::new(OnceCell::new());
            *cache = Some(CachedProbe {
                environment: environment.clone(),
                result: Arc::clone(&result),
            });
            result
        }
    };
    result
        .get_or_init(|| async {
            let devices = probe(&environment).await;
            let ttl = if devices.is_empty() {
                EMPTY_TTL
            } else {
                SUCCESS_TTL
            };
            ProbeResult {
                devices,
                expires_at: Instant::now() + ttl,
            }
        })
        .await
        .devices
        .clone()
}

async fn probe(environment: &DriverEnvironment) -> Vec<VulkanDevice> {
    let mut command = Command::new("vulkaninfo");
    command
        .arg("--summary")
        .env("LC_ALL", "C")
        .env("ENABLE_GAMESCOPE_WSI", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for &name in GPU_PINS.iter().chain(
        [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "XDG_RUNTIME_DIR",
        ]
        .iter(),
    ) {
        command.env_remove(name);
    }
    for (&name, value) in environment {
        match value {
            EnvironmentOverride::Set(value) => command.env(name, value),
            EnvironmentOverride::Unset => command.env_remove(name),
        };
    }
    let result = tokio::time::timeout(PROBE_TIMEOUT, async {
        let mut child = command.spawn().ok()?;
        let mut stdout = child.stdout.take()?.take(MAX_SUMMARY_BYTES + 1);
        let mut summary = Vec::new();
        stdout.read_to_end(&mut summary).await.ok()?;
        if summary.len() as u64 > MAX_SUMMARY_BYTES || !child.wait().await.ok()?.success() {
            return None;
        }
        Some(parse_summary(&String::from_utf8_lossy(&summary)))
    })
    .await;
    result.ok().flatten().unwrap_or_default()
}

#[derive(Clone)]
pub(super) struct VulkanDevice {
    model: (u32, u32),
    name: String,
}

#[derive(Default)]
struct SummaryEntry<'a> {
    vendor: Option<u32>,
    device: Option<u32>,
    device_type: Option<&'a str>,
    name: Option<&'a str>,
}

impl SummaryEntry<'_> {
    fn finish(self) -> Option<VulkanDevice> {
        let device_type = self.device_type?.strip_prefix("PHYSICAL_DEVICE_TYPE_")?;
        if device_type == "CPU" {
            return None;
        }
        Some(VulkanDevice {
            model: (self.vendor?, self.device?),
            name: self.name.filter(|name| !name.is_empty())?.to_owned(),
        })
    }
}

fn parse_summary(summary: &str) -> Vec<VulkanDevice> {
    let mut devices = Vec::new();
    let mut entry = None::<SummaryEntry<'_>>;
    for line in summary.lines().map(str::trim) {
        if let Some(index) = line
            .strip_prefix("GPU")
            .and_then(|suffix| suffix.strip_suffix(':'))
            && index.parse::<u32>().is_ok()
        {
            devices.extend(
                entry
                    .replace(SummaryEntry::default())
                    .and_then(SummaryEntry::finish),
            );
        } else if let Some(entry) = &mut entry
            && let Some((key, value)) = line.split_once('=')
        {
            let value = value.trim();
            let hex = || u32::from_str_radix(value.strip_prefix("0x")?, 16).ok();
            match key.trim() {
                "vendorID" => entry.vendor = hex(),
                "deviceID" => entry.device = hex(),
                "deviceType" => entry.device_type = Some(value),
                "deviceName" => entry.name = Some(value),
                _ => {}
            }
        }
    }
    devices.extend(entry.and_then(SummaryEntry::finish));
    devices
}

pub(super) fn merge(mut drm: Vec<Device>, vulkan: Vec<VulkanDevice>) -> Vec<Device> {
    let mut models: BTreeMap<_, (_, usize)> = BTreeMap::new();
    for device in vulkan {
        let (_, count) = models.entry(device.model).or_insert((device.name, 0));
        *count += 1;
    }

    for device in &mut drm {
        // 同型号 PCI 卡不能用 Vulkan ordinal 来补救；反过来，Vulkan 可以报告
        // 额外的同型号实例，这时 PCI 行也不能用型号 ID 来选择 gamescope。
        if let Some(model) = device.vendor_id.zip(device.device_id)
            && let Some((_, count)) = models.get(&model)
        {
            device.gamescope_supported &= *count == 1;
        }
    }
    let pci_models: std::collections::BTreeSet<_> = drm
        .iter()
        .filter_map(|device| device.vendor_id.zip(device.device_id))
        .collect();
    for ((vendor, device), (name, count)) in models {
        if pci_models.contains(&(vendor, device)) {
            continue;
        }
        let model = format!("{vendor:04x}:{device:04x}");
        drm.push(Device {
            id: format!("vulkan:{model}"),
            label: format!("{name} [Vulkan {model}]"),
            pci_address: None,
            vendor_id: Some(vendor),
            device_id: Some(device),
            gamescope_supported: count == 1,
            direct_supported: false,
            proprietary_nvidia: false,
        });
    }
    drm
}

#[cfg(test)]
mod tests;
