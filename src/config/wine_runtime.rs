//! 本机 Wine / Proton 注册表与运行时选择。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const SYSTEM_WINE_RUNTIME: &str = "system";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WineConfig {
    /// Wine prefix used when a game does not name its own. `None` means
    /// auto-detect (see [`crate::wine::resolve_prefix`]).
    #[serde(default)]
    pub prefix: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<WineRuntime>,
}

impl WineConfig {
    /// `None` and `system` select system Wine. A missing registered ID is an error.
    pub fn runtime(&self, id: Option<&str>) -> Result<Option<&WineRuntime>, String> {
        match id {
            None | Some(SYSTEM_WINE_RUNTIME) => Ok(None),
            Some(id) => self
                .runtimes
                .iter()
                .find(|runtime| runtime.id == id)
                .map(Some)
                .ok_or_else(|| format!("找不到 Wine / Proton 运行时：{id}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WineRuntime {
    pub id: String,
    pub name: String,
    pub kind: WineRuntimeKind,
    pub path: PathBuf,
    /// 省略时沿用 `[wine].prefix` 及原有自动选择规则。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WineRuntimeKind {
    Wine,
    Proton,
}
