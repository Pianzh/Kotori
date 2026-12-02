//! 启动环境 IPC：旧版逐项读取/修改，以及文本快照与覆盖差异。

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{EnvironmentOverride, LaunchConfig};
use crate::graphics;

use super::Daemon;
use super::protocol::{Reply, respond, rpc_err, rpc_ok};

mod text;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum GraphicsChange {
    Gpu {
        gpu: String,
    },
    Variable {
        name: String,
        mode: VariableMode,
        value: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum VariableMode {
    Inherit,
    Set,
    Unset,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum GraphicsTextChange {
    Gpu { gpu: String },
    Overrides { baseline: String, draft: String },
}

enum Change {
    Gpu(String),
    Variable {
        name: String,
        override_value: Option<EnvironmentOverride>,
    },
    Overrides(text::Edits),
}

enum Snapshot<'a> {
    Variables(Option<&'a str>),
    Text,
}

impl Snapshot<'_> {
    fn render(self, launch: &LaunchConfig, devices: &[graphics::Device]) -> Value {
        match self {
            Self::Variables(reveal) => graphics_snapshot(launch, devices, reveal),
            Self::Text => text::snapshot(launch, devices),
        }
    }
}

#[derive(Serialize)]
struct Variable<'a> {
    name: String,
    inherited: Option<&'a str>,
    effective: Option<&'a str>,
    inherited_present: bool,
    effective_present: bool,
    mode: &'static str,
    sensitive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<&'static str>,
}

impl Daemon {
    pub(super) async fn handle_graphics_read(
        &self,
        id: Value,
        params: Option<Map<String, Value>>,
    ) -> Reply {
        let params = params.unwrap_or_default();
        let reveal = match params.get("reveal") {
            None if params.is_empty() => None,
            Some(Value::String(name)) if params.len() == 1 => Some(name.as_str()),
            _ => return rpc_err(id, -32602, "只接受可选的 reveal 字符串"),
        };
        rpc_ok(id, self.rpc_graphics(Snapshot::Variables(reveal)).await)
    }

    pub(super) async fn handle_graphics_set(
        &self,
        id: Value,
        params: Option<Map<String, Value>>,
    ) -> Reply {
        let Ok(change) = serde_json::from_value(Value::Object(params.unwrap_or_default())) else {
            return rpc_err(id, -32602, "每次只能修改 GPU 或一个环境变量，请检查参数");
        };
        if let GraphicsChange::Variable { name, mode, value } = &change
            && (name.is_empty()
                || name.contains(['=', '\0'])
                || (matches!(mode, VariableMode::Set) && value.contains('\0')))
        {
            return rpc_err(id, -32602, "环境变量名无效，或环境变量值含有 NUL");
        }
        let change = match change {
            GraphicsChange::Gpu { gpu } => Change::Gpu(gpu),
            GraphicsChange::Variable { name, mode, value } => Change::Variable {
                name,
                override_value: match mode {
                    VariableMode::Inherit => None,
                    VariableMode::Set => Some(EnvironmentOverride::Set(value)),
                    VariableMode::Unset => Some(EnvironmentOverride::Unset),
                },
            },
        };
        respond(
            id,
            self.rpc_graphics_set(change, Snapshot::Variables(None))
                .await,
        )
    }

    pub(super) async fn handle_graphics_text_read(
        &self,
        id: Value,
        params: Option<Map<String, Value>>,
    ) -> Reply {
        if params.is_some_and(|params| !params.is_empty()) {
            return rpc_err(id, -32602, "启动环境文本快照无需参数");
        }
        rpc_ok(id, self.rpc_graphics(Snapshot::Text).await)
    }

    pub(super) async fn handle_graphics_text_set(
        &self,
        id: Value,
        params: Option<Map<String, Value>>,
    ) -> Reply {
        let Ok(change) = serde_json::from_value(Value::Object(params.unwrap_or_default())) else {
            return rpc_err(id, -32602, "只接受 GPU，或同时提供覆盖文本的基线与草稿");
        };
        let change = match change {
            GraphicsTextChange::Gpu { gpu } => Change::Gpu(gpu),
            GraphicsTextChange::Overrides { baseline, draft } => {
                match text::Edits::parse(&baseline, &draft) {
                    Ok(edits) if edits.is_empty() => {
                        return rpc_ok(id, self.rpc_graphics(Snapshot::Text).await);
                    }
                    Ok(edits) => Change::Overrides(edits),
                    Err(error) => return rpc_err(id, -32602, error),
                }
            }
        };
        respond(id, self.rpc_graphics_set(change, Snapshot::Text).await)
    }

    async fn rpc_graphics(&self, snapshot: Snapshot<'_>) -> Value {
        let launch = self.config.read().await.launch.clone();
        let devices = graphics::discover_devices(&launch).await;
        snapshot.render(&launch, &devices)
    }

    async fn rpc_graphics_set(
        &self,
        change: Change,
        snapshot: Snapshot<'_>,
    ) -> Result<Value, String> {
        let change = match change {
            Change::Gpu(gpu) if !gpu.is_empty() => {
                return self.rpc_graphics_select_gpu(gpu, snapshot).await;
            }
            change => change,
        };

        let launch = {
            let _foreground = self.background_sync.foreground().await;
            self.mutate_config(|config| {
                let launch = &mut config.launch;
                match change {
                    Change::Gpu(_) => launch.gpu = None,
                    Change::Variable {
                        name,
                        override_value,
                    } => {
                        let key = env_key(&name);
                        launch.environment.retain(|name, _| env_key(name) != key);
                        if let Some(override_value) = override_value {
                            launch.environment.insert(name, override_value);
                        }
                        launch.validate_environment()?;
                    }
                    Change::Overrides(edits) => edits.apply(launch)?,
                }
                Ok(launch.clone())
            })
            .await?
        };

        // 驱动路径可能刚改过；用已保存的环境探测，且不占用写锁。
        let devices = graphics::discover_devices(&launch).await;
        Ok(snapshot.render(&launch, &devices))
    }

    async fn rpc_graphics_select_gpu(
        &self,
        gpu: String,
        snapshot: Snapshot<'_>,
    ) -> Result<Value, String> {
        let launch = self.config.read().await.launch.clone();
        let devices = graphics::discover_devices(&launch).await;
        graphics::validate_gpu(Some(&gpu), &devices)
            .map_err(|_| "无法指定所选 GPU，请刷新后重新选择或使用系统默认 GPU".to_owned())?;

        let launch = {
            let _foreground = self.background_sync.foreground().await;
            self.mutate_config(|config| {
                if config.launch.environment != launch.environment {
                    return Err("游戏启动环境在显卡探测期间已修改，请刷新后重新选择 GPU".into());
                }
                config.launch.gpu = Some(gpu);
                Ok(config.launch.clone())
            })
            .await?
        };
        Ok(snapshot.render(&launch, &devices))
    }
}

fn graphics_snapshot(
    launch: &LaunchConfig,
    devices: &[graphics::Device],
    reveal: Option<&str>,
) -> Value {
    // `effective` 预览该平台的默认启动路径；Wine prefix 仍要按具体游戏解析。
    let applied = graphics::launch_environment(launch, devices);
    let inherited: BTreeMap<_, _> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            Some((env_key(&name), (name, value)))
        })
        .collect();
    let overrides: BTreeMap<_, _> = launch
        .environment
        .iter()
        .map(|(name, value)| (env_key(name), value))
        .collect();
    let mut names: BTreeMap<String, &str> = inherited
        .iter()
        .map(|(key, (name, _))| (key.clone(), name.as_str()))
        .collect();
    for name in applied.keys().chain(launch.environment.keys()) {
        names.entry(env_key(name)).or_insert(name);
    }
    #[cfg(unix)]
    for name in ["WINEPREFIX", "ENABLE_GAMESCOPE_WSI"] {
        names.entry(name.to_owned()).or_insert(name);
    }

    let applied: BTreeMap<_, _> = applied
        .iter()
        .map(|(name, value)| (env_key(name), value))
        .collect();
    let reveal = reveal.map(env_key);
    let variables: Vec<_> = names
        .into_iter()
        .map(|(key, name)| {
            let inherited = inherited
                .get(&key)
                .map(|(_, value)| OsString::as_os_str(value));
            let override_value = overrides.get(&key).copied();
            let applied = applied.get(&key).copied();
            let effective = match applied {
                Some(EnvironmentOverride::Set(value)) => Some(OsStr::new(value)),
                Some(EnvironmentOverride::Unset) => None,
                None => inherited,
            };
            let mode = match override_value {
                Some(EnvironmentOverride::Set(_)) => "set",
                Some(EnvironmentOverride::Unset) => "unset",
                None => "inherit",
            };
            let owner = match key.as_str() {
                "WINEPREFIX" if cfg!(unix) => Some("wine_prefix"),
                "ENABLE_GAMESCOPE_WSI" if cfg!(unix) => Some("gamescope"),
                _ if applied != override_value => Some("gpu"),
                _ => None,
            };
            let sensitive = !known_public_variable(&key);
            let show = !sensitive || reveal.as_ref() == Some(&key);
            Variable {
                name: name.to_owned(),
                inherited: inherited.filter(|_| show).and_then(OsStr::to_str),
                effective: effective.filter(|_| show).and_then(OsStr::to_str),
                inherited_present: inherited.is_some(),
                effective_present: effective.is_some(),
                mode,
                sensitive,
                owner,
            }
        })
        .collect();
    json!({
        "devices": devices,
        "gpu": launch.gpu.as_deref().unwrap_or_default(),
        "variables": variables,
    })
}

fn env_key(name: &str) -> String {
    #[cfg(windows)]
    return name.to_uppercase();
    #[cfg(not(windows))]
    name.to_owned()
}

// 未知名字一律掩码：凭据的命名没有统一规则，不能靠猜 token/password 等后缀。
fn known_public_variable(name: &str) -> bool {
    matches!(
        name,
        "DISPLAY"
            | "WAYLAND_DISPLAY"
            | "XDG_SESSION_TYPE"
            | "XDG_CURRENT_DESKTOP"
            | "XDG_RUNTIME_DIR"
            | "KDE_FULL_SESSION"
            | "PATH"
            | "LANG"
            | "LC_ALL"
            | "WINEPREFIX"
            | "ENABLE_GAMESCOPE_WSI"
            | "DRI_PRIME"
            | "VK_ICD_FILENAMES"
            | "VK_DRIVER_FILES"
            | "VK_ADD_DRIVER_FILES"
            | "__EGL_VENDOR_LIBRARY_FILENAMES"
            | "__EGL_VENDOR_LIBRARY_DIRS"
            | "MESA_VK_DEVICE_SELECT"
            | "MESA_VK_DEVICE_SELECT_FORCE_DEFAULT_DEVICE"
            | "__NV_PRIME_RENDER_OFFLOAD"
            | "__GLX_VENDOR_LIBRARY_NAME"
            | "__VK_LAYER_NV_optimus"
            | "__NV_PRIME_RENDER_OFFLOAD_PROVIDER"
    )
}
