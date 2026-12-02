//! 读写本机 Wine / Proton 注册表，运行时引用与游戏档案共用配置写锁。

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Daemon, protocol};
use crate::config::{SYSTEM_WINE_RUNTIME, WineConfig, WineRuntime, WineRuntimeKind};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum RuntimeChange {
    Save {
        id: Option<String>,
        name: String,
        kind: WineRuntimeKind,
        path: PathBuf,
        #[serde(default, deserialize_with = "protocol::double_option")]
        prefix: Option<Option<String>>,
    },
    Delete {
        id: String,
    },
    Default {
        id: String,
    },
}

fn runtime_view(wine: &WineConfig) -> Value {
    json!({
        "runtimes": wine.runtimes,
        "default_runtime": wine.default_runtime.as_deref().unwrap_or(SYSTEM_WINE_RUNTIME),
    })
}

fn runtime_prefix(text: Option<String>) -> Result<Option<PathBuf>, String> {
    let Some(text) = text.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(text);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err("运行时 prefix 须为完整目录路径，不能含有 ..".into());
    }
    match std::fs::metadata(&path) {
        Ok(meta) if !meta.is_dir() => Err(format!("运行时 prefix 不是目录：{}", path.display())),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("无法读取运行时 prefix：{e}"))
        }
        _ => Ok(Some(path)),
    }
}

impl Daemon {
    pub(super) async fn rpc_wine_runtimes(&self) -> Value {
        runtime_view(&self.config.read().await.wine)
    }

    pub(super) async fn handle_wine_runtime_set(
        &self,
        id: Value,
        params: Option<serde_json::Map<String, Value>>,
    ) -> protocol::Reply {
        let change = match serde_json::from_value(Value::Object(params.unwrap_or_default())) {
            Ok(change) => change,
            Err(error) => return protocol::rpc_err(id, -32602, format!("参数无效: {error}")),
        };
        protocol::respond(id, self.set_wine_runtime(change).await)
    }

    async fn set_wine_runtime(&self, change: RuntimeChange) -> Result<Value, String> {
        self.mutate_config(move |config| {
            let wine = &mut config.wine;
            match change {
                RuntimeChange::Save {
                    id,
                    name,
                    kind,
                    path,
                    prefix,
                } => {
                    let name = name.trim().to_string();
                    if name.is_empty() || name.chars().any(char::is_control) {
                        return Err("运行时名称不能为空或含控制字符".into());
                    }
                    let path_exists = match kind {
                        WineRuntimeKind::Wine => path.is_file(),
                        WineRuntimeKind::Proton => path.is_dir(),
                    };
                    if !path_exists {
                        let expected = match kind {
                            WineRuntimeKind::Wine => "Wine 文件",
                            WineRuntimeKind::Proton => "Proton 目录",
                        };
                        return Err(format!("{expected}不存在：{}", path.display()));
                    }
                    let path = std::path::absolute(&path)
                        .map_err(|error| format!("无法解析运行时路径：{error}"))?;
                    let prefix = prefix.map(runtime_prefix).transpose()?;
                    if let Some(id) = id {
                        let runtime = wine
                            .runtimes
                            .iter_mut()
                            .find(|runtime| runtime.id == id && id != SYSTEM_WINE_RUNTIME)
                            .ok_or_else(|| format!("找不到可编辑的 Wine / Proton 运行时：{id}"))?;
                        runtime.name = name;
                        runtime.kind = kind;
                        runtime.path = path;
                        if let Some(prefix) = prefix {
                            runtime.prefix = prefix;
                        }
                    } else {
                        wine.runtimes.push(WineRuntime {
                            id: uuid::Uuid::new_v4().to_string(),
                            name,
                            kind,
                            path,
                            prefix: prefix.flatten(),
                        });
                    }
                }
                RuntimeChange::Delete { id } => {
                    if wine.runtime(Some(&id))?.is_none() {
                        return Err("系统 Wine 无法删除".into());
                    }
                    if wine.default_runtime.as_deref() == Some(&id) {
                        return Err("此运行时仍是全局默认，请先切换全局默认项".into());
                    }
                    if let Some(game) = config
                        .games
                        .values()
                        .find(|game| game.wine_runtime.as_deref() == Some(&id))
                    {
                        return Err(format!(
                            "「{}」仍在使用此运行时，请先切换该游戏的运行时",
                            game.name
                        ));
                    }
                    wine.runtimes.retain(|runtime| runtime.id != id);
                }
                RuntimeChange::Default { id } => {
                    wine.default_runtime = wine.runtime(Some(&id))?.map(|_| id);
                }
            }
            Ok(runtime_view(wine))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn request(daemon: &Daemon, method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let reply = daemon.handle_request(&request.to_string()).await;
        serde_json::from_str(&reply.body).unwrap()
    }

    #[tokio::test]
    async fn referenced_wine_runtimes_keep_their_id_and_cannot_be_deleted() {
        let dir = crate::config::test_scratch("wine-runtime-registration");
        let path = dir.join("config.toml");
        let daemon = Daemon::new(crate::config::Config::default()).with_config_path(path.clone());
        let proton = dir.join("proton");
        std::fs::create_dir(&proton).unwrap();
        let exe = dir.join("game.exe");
        std::fs::write(&exe, b"game").unwrap();
        let initial = request(&daemon, "wine.runtimes", json!({})).await;
        assert_eq!(
            initial["result"],
            json!({ "runtimes": [], "default_runtime": "system" })
        );

        let added = request(
            &daemon,
            "wine.runtime_set",
            json!({
                "action": "save", "name": "Proton", "kind": "proton", "path": proton, "prefix": dir.join("compatdata"),
            }),
        )
        .await;
        let runtime_id = added["result"]["runtimes"][0]["id"].as_str().unwrap();
        let created = request(
            &daemon,
            "game.create",
            json!({
                "name": "Game", "exe_path": exe, "wine_runtime": runtime_id,
            }),
        )
        .await;
        let game_id = created["result"]["id"].as_str().unwrap();
        let edited = request(&daemon, "wine.runtime_set", json!({
            "action": "save", "id": runtime_id, "name": "Updated Proton", "kind": "proton", "path": proton,
        })).await;
        assert_eq!(
            edited["result"]["runtimes"][0]["id"], runtime_id,
            "{edited}"
        );

        let selected = request(
            &daemon,
            "wine.runtime_set",
            json!({ "action": "default", "id": runtime_id }),
        )
        .await;
        assert_eq!(
            selected["result"]["default_runtime"], runtime_id,
            "{selected}"
        );
        let saved = crate::config::load_from(&path).unwrap();
        assert_eq!(saved.wine.default_runtime.as_deref(), Some(runtime_id));
        assert_eq!(saved.wine.runtimes[0].prefix, Some(dir.join("compatdata")));
        let cleared = request(&daemon, "wine.runtime_set", json!({
            "action": "save", "id": runtime_id, "name":"Updated Proton", "kind":"proton", "path":proton, "prefix":null,
        })).await;
        assert!(
            cleared["result"]["runtimes"][0]["prefix"].is_null(),
            "{cleared}"
        );
        assert!(
            crate::config::load_from(&path).unwrap().wine.runtimes[0]
                .prefix
                .is_none()
        );
        assert_eq!(
            saved.games[game_id].wine_runtime.as_deref(),
            Some(runtime_id)
        );

        let delete = json!({ "action": "delete", "id": runtime_id });
        assert!(
            request(&daemon, "wine.runtime_set", delete.clone())
                .await
                .get("error")
                .is_some()
        );
        let reset = request(
            &daemon,
            "wine.runtime_set",
            json!({ "action": "default", "id": "system" }),
        )
        .await;
        assert_eq!(reset["result"]["default_runtime"], "system", "{reset}");
        assert!(
            request(&daemon, "wine.runtime_set", delete.clone())
                .await
                .get("error")
                .is_some()
        );
        let reset = request(
            &daemon,
            "game.update",
            json!({ "id": game_id, "wine_runtime": null }),
        )
        .await;
        assert_eq!(reset["result"]["success"], true, "{reset}");
        let removed = request(&daemon, "wine.runtime_set", delete).await;
        assert_eq!(removed["result"]["runtimes"], json!([]), "{removed}");
    }

    #[tokio::test]
    async fn custom_launcher_checks_files_only_when_its_inputs_change() {
        let dir = crate::config::test_scratch("custom-launcher-config");
        let daemon =
            Daemon::new(crate::config::Config::default()).with_config_path(dir.join("config.toml"));
        let exe = dir.join("game.exe");
        let launcher = dir.join("any launcher.txt");
        std::fs::write(&exe, b"game").unwrap();
        let created = request(
            &daemon,
            "game.create",
            json!({ "name": "Game", "exe_path": exe }),
        )
        .await;
        let game_id = created["result"]["id"].as_str().unwrap();
        let launch_config =
            json!({ "id": game_id, "custom_launcher_enabled": true, "custom_launcher": launcher });
        let missing = request(&daemon, "game.update", launch_config.clone()).await;
        assert!(missing.get("error").is_some(), "{missing}");
        let detail = request(&daemon, "game.detail", json!({ "id": game_id })).await;
        assert_eq!(
            detail["result"]["custom_launcher_enabled"], false,
            "{detail}"
        );

        std::fs::write(&launcher, b"launcher").unwrap();
        let enabled = request(&daemon, "game.update", launch_config.clone()).await;
        assert_eq!(enabled["result"]["success"], true, "{enabled}");
        let games = request(&daemon, "game.list", json!({})).await;
        assert_eq!(
            games["result"]["games"][0]["custom_launcher"],
            json!(launcher)
        );
        std::fs::remove_file(&exe).unwrap();
        let missing = request(&daemon, "game.update", launch_config).await;
        assert!(missing.get("error").is_some(), "{missing}");
        let sync_only = request(
            &daemon,
            "game.update",
            json!({ "id": game_id, "sync_enabled": false }),
        )
        .await;
        assert_eq!(sync_only["result"]["success"], true, "{sync_only}");
    }
}
