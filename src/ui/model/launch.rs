//! 设置页的运行时登记和单游戏的启动文件。

use super::FormMsg;
use serde::Deserialize;
use serde_json::{Value, json};

pub(in crate::ui) const SYSTEM_WINE: &str = "system";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GameLaunchSetup {
    pub wine_runtime: String,
    pub custom_launcher: String,
    pub custom_launcher_enabled: bool,
}

impl GameLaunchSetup {
    pub(in crate::ui) fn from_json(value: &Value) -> Self {
        Self {
            wine_runtime: value["wine_runtime"].as_str().unwrap_or_default().into(),
            custom_launcher: value["custom_launcher"].as_str().unwrap_or_default().into(),
            custom_launcher_enabled: value["custom_launcher_enabled"].as_bool().unwrap_or(false),
        }
    }

    pub(in crate::ui) fn append_patch(
        &self,
        original: &Self,
        params: &mut Vec<(&'static str, Value)>,
    ) {
        let nullable = |text: &str| {
            if text.is_empty() {
                Value::Null
            } else {
                json!(text)
            }
        };
        if cfg!(unix) && self.wine_runtime != original.wine_runtime {
            params.push(("wine_runtime", nullable(&self.wine_runtime)));
        }
        if self.custom_launcher != original.custom_launcher {
            params.push(("custom_launcher", nullable(&self.custom_launcher)));
        }
        if self.custom_launcher_enabled != original.custom_launcher_enabled {
            params.push((
                "custom_launcher_enabled",
                json!(self.custom_launcher_enabled),
            ));
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(in crate::ui) enum WineRuntimeKind {
    #[default]
    Wine,
    Proton,
}

impl WineRuntimeKind {
    pub(in crate::ui) fn label(self) -> &'static str {
        match self {
            Self::Wine => "Wine",
            Self::Proton => "Proton",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub(in crate::ui) struct WineRuntime {
    pub id: String,
    pub name: String,
    pub kind: WineRuntimeKind,
    pub path: String,
    pub prefix: Option<String>,
}

impl WineRuntime {
    pub(in crate::ui) fn save_params(&self) -> serde_json::Map<String, Value> {
        let prefix = self
            .prefix
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty());
        let mut params = crate::rpc::params([
            ("action", json!("save")),
            ("name", json!(self.name.trim())),
            ("kind", json!(self.kind.label().to_ascii_lowercase())),
            ("path", json!(self.path)),
            ("prefix", json!(prefix)),
        ]);
        if !self.id.is_empty() {
            params.insert("id".into(), json!(self.id));
        }
        params
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct WineRuntimeCatalog {
    pub(in crate::ui) runtimes: Vec<WineRuntime>,
    pub(in crate::ui) default_runtime: String,
}

impl WineRuntimeCatalog {
    pub(in crate::ui) fn default_id(&self) -> &str {
        if self.default_runtime.is_empty() {
            SYSTEM_WINE
        } else {
            &self.default_runtime
        }
    }

    pub(in crate::ui) fn runtime(&self, id: &str) -> Option<&WineRuntime> {
        self.runtimes.iter().find(|item| item.id == id)
    }
}

#[derive(Debug, Default)]
pub(in crate::ui) struct WineRuntimeForm {
    pub catalog: Option<WineRuntimeCatalog>,
    pub draft: Option<WineRuntime>,
    pub busy: bool,
    pub generation: u64,
    pub editor_generation: u64,
    pub message: Option<FormMsg>,
}

#[derive(Debug, Clone)]
pub(crate) enum WineRuntimeEdit {
    Reload,
    Loaded(u64, Result<WineRuntimeCatalog, String>),
    Changed(u64, bool, Result<WineRuntimeCatalog, String>),
    Open(String),
    Cancel,
    Name(String),
    Kind(bool),
    Path(String),
    Prefix(String),
    Save,
    Delete(String),
    Default(String),
}

#[derive(Debug, Clone)]
pub(crate) enum GameLaunchEdit {
    WineRuntime(String),
    CustomLauncher(String),
    CustomLauncherEnabled(bool),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_prefix_accepts_old_replies_and_saves_an_explicit_path_or_null() {
        let catalog: WineRuntimeCatalog = serde_json::from_value(json!({
            "runtimes": [
                { "id": "old", "name": "Old Wine", "kind": "wine", "path": "/opt/wine" },
                { "id": "unset", "name": "New Wine", "kind": "wine", "path": "/opt/wine", "prefix": null },
                { "id": "configured", "name": "GE-Proton", "kind": "proton", "path": "/opt/proton", "prefix": "/compat/game/pfx" },
            ],
            "default_runtime": "system",
        })).unwrap();
        for id in ["old", "unset"] {
            let runtime = catalog.runtime(id).unwrap();
            assert_eq!(runtime.prefix, None);
            assert_eq!(runtime.save_params().get("prefix"), Some(&Value::Null));
        }

        let mut runtime = catalog.runtime("configured").unwrap().clone();
        assert_eq!(runtime.prefix.as_deref(), Some("/compat/game/pfx"));
        assert_eq!(runtime.save_params()["prefix"], "/compat/game/pfx");
        runtime.prefix = Some(" /compat/another game ".into());
        assert_eq!(runtime.save_params()["prefix"], "/compat/another game");
        runtime.prefix = Some("   ".into());
        let clear = runtime.save_params();
        assert_eq!(clear["id"], "configured");
        assert_eq!(clear.get("prefix"), Some(&Value::Null));
    }

    #[test]
    fn launch_fields_send_only_changes_and_clear_optional_values_with_null() {
        let stored = GameLaunchSetup::from_json(&json!({
            "wine_runtime": "system",
            "custom_launcher": "/game/start.cmd",
            "custom_launcher_enabled": true,
        }));
        let mut params = Vec::new();
        stored.append_patch(&stored, &mut params);
        assert!(params.is_empty());

        let reset = GameLaunchSetup::from_json(&json!({}));
        reset.append_patch(&stored, &mut params);
        let patch = Value::Object(crate::rpc::params(params));
        assert_eq!(patch.get("custom_launcher"), Some(&Value::Null));
        assert_eq!(patch["custom_launcher_enabled"], false);
        assert_eq!(
            patch.get("wine_runtime"),
            cfg!(unix).then_some(&Value::Null)
        );

        let mut params = Vec::new();
        let disabled = GameLaunchSetup {
            custom_launcher_enabled: false,
            ..stored.clone()
        };
        disabled.append_patch(&stored, &mut params);
        assert_eq!(params, [("custom_launcher_enabled", json!(false))]);
    }
}
