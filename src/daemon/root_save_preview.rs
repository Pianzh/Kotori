use std::collections::BTreeSet;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use super::Daemon;
use crate::config::{RootSaveRule, normalize_root_save_rules};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RootSavePreview {
    id: String,
    rules: Vec<RootSaveRule>,
}

impl Daemon {
    pub(super) async fn rpc_preview_root_saves(
        &self,
        input: RootSavePreview,
    ) -> Result<Value, String> {
        let game = self
            .config
            .read()
            .await
            .games
            .get(&input.id)
            .cloned()
            .ok_or_else(|| format!("配置中找不到游戏: {}", input.id))?;
        tokio::task::spawn_blocking(move || {
            let game_dir = game.resolved_game_dir()?;
            preview_matches(&game_dir, &input.rules)
        })
        .await
        .map_err(|e| format!("读取本机预览失败：{e}"))?
    }
}

fn preview_matches(game_dir: &Path, rules: &[RootSaveRule]) -> Result<Value, String> {
    let rules = normalize_root_save_rules(rules)?;
    if !game_dir.is_dir() {
        return Err(format!("游戏根目录不可用：{}", game_dir.display()));
    }
    let mut matches = BTreeSet::new();
    for rule in rules {
        matches.extend(crate::sync::enumerate_root_save_rule(game_dir, &rule)?);
    }
    Ok(json!(matches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::fs;

    async fn call(daemon: &Daemon, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let reply = daemon.handle_request(&request.to_string()).await;
        serde_json::from_str(&reply.body).unwrap()
    }

    #[tokio::test]
    async fn root_save_rpc_uses_saved_game_only_and_protects_existing_whitelist() {
        let root = crate::config::test_scratch("root-preview-rpc");
        let config_path = root.join("config.toml");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(a.join("slot")).unwrap();
        fs::create_dir(&b).unwrap();
        for path in [
            "SAVE1.DAT",
            "SAVE042.DAT",
            "SAVE１.DAT",
            "SAVE.DAT",
            "slot/data",
        ] {
            fs::write(a.join(path), b"a").unwrap();
        }
        fs::write(b.join("SAVE99.DAT"), b"b").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&b, a.join("escape")).unwrap();
        let mut config = Config::default();
        for (id, path) in [("a", a), ("b", b)] {
            config.games.insert(
                id.into(),
                serde_json::from_value(json!({
                    "name": id, "game_dir": path, "created_at": chrono::Utc::now()
                }))
                .unwrap(),
            );
        }
        crate::config::save_to(&config_path, &config).unwrap();
        let daemon = Daemon::new(config).with_config_path(config_path.clone());

        let rules = json!([
            {"kind":"numbered", "path":"SAVE{数字}.DAT"},
            {"kind":"folder", "path":"slot"},
            {"kind":"file", "path":"slot/data"}
        ]);
        let method = "game.preview_root_saves";
        let preview = call(&daemon, method, json!({"id": "a", "rules": rules})).await;
        assert_eq!(
            preview["result"],
            json!(["SAVE042.DAT", "SAVE1.DAT", "slot/data"])
        );
        for params in [
            json!({"id":"missing", "rules":rules}),
            json!({"id":"a", "rules":[{"kind":"file", "path":"../b/SAVE99.DAT"}]}),
            json!({"id":"a", "rules":rules, "game_dir":"b"}),
        ] {
            assert!(call(&daemon, method, params).await["error"].is_object());
        }
        assert!(
            crate::config::load_from(&config_path).unwrap().games["a"]
                .save_paths
                .is_empty()
        );
        #[cfg(unix)]
        {
            let outside = json!([{"kind":"file", "path":"escape/SAVE99.DAT"}]);
            let preview = call(&daemon, method, json!({"id":"a", "rules":outside})).await;
            assert!(preview["error"].is_object(), "{preview}");
            let saved = call(
                &daemon,
                "game.update",
                json!({
                    "id":"a", "save_paths":[{"kind":"root_whitelist", "path":".", "rules":outside}]
                }),
            )
            .await;
            assert!(saved["error"].is_object(), "{saved}");
        }

        let location = json!({"kind":"root_whitelist", "path":".", "rules":rules});
        let update = "game.update";
        let mixed = call(
            &daemon,
            update,
            json!({"id":"a", "save_paths":[location, "slot"]}),
        )
        .await;
        assert!(mixed["error"].is_object(), "{mixed}");
        let stored = call(&daemon, update, json!({"id":"a", "save_paths":[location]})).await;
        assert_eq!(stored["result"]["success"], true, "{stored}");
        let old = call(&daemon, update, json!({"id":"a", "save_paths":[]})).await;
        assert!(old["error"].is_object(), "{old}");
        let stale = call(&daemon, update, json!({
            "id":"a", "save_paths":["slot"], "expected_root_rules":[{"kind":"file", "path":"stale"}]
        })).await;
        assert!(stale["error"].is_object(), "{stale}");
        let changed = call(
            &daemon,
            update,
            json!({
                "id":"a", "save_paths":["slot"], "expected_root_rules":rules
            }),
        )
        .await;
        assert_eq!(changed["result"]["success"], true, "{changed}");
        assert_eq!(
            crate::config::load_from(&config_path).unwrap().games["a"].save_paths[0].path,
            "slot"
        );

        let mounted = json!({
            "kind":"absolute", "path":"/old/drive/save", "mount":{"disk":"AAAA-1111", "relative":"Game/save"}
        });
        let response = call(&daemon, update, json!({"id":"b", "save_paths":[mounted]})).await;
        assert_eq!(response["result"]["success"], true, "{response}");
        let edited = json!({"kind":"absolute", "path":"/old/drive/save", "exclude":["*.log"]});
        let response = call(&daemon, update, json!({"id":"b", "save_paths":[edited]})).await;
        assert_eq!(response["result"]["success"], true, "{response}");
        let stored = crate::config::load_from(&config_path).unwrap();
        let save = &stored.games["b"].save_paths[0];
        assert_eq!(save.mount.as_ref().unwrap().disk, "AAAA-1111");
        assert_eq!(save.exclude, ["*.log"]);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn root_save_rpc_checks_components_only_and_failed_writes_keep_old_rules() {
        let root = crate::config::test_scratch("root-save-write");
        let config_path = root.join("config.toml");
        let game = root.join("game");
        fs::create_dir_all(game.join("slots/nested")).unwrap();
        // This file is valid on Unix but makes the real recursive portable scan fail.
        fs::write(game.join("slots/nested/not:portable"), b"save").unwrap();
        std::os::unix::fs::symlink(&root, game.join("outside")).unwrap();
        let mut config = Config::default();
        config.games.insert(
            "demo".into(),
            serde_json::from_value(json!({
                "name":"demo", "game_dir":game, "created_at":chrono::Utc::now()
            }))
            .unwrap(),
        );
        crate::config::save_to(&config_path, &config).unwrap();
        let daemon = Daemon::new(config).with_config_path(config_path.clone());
        let rules = json!([
            {"kind":"folder", "path":"slots"},
            {"kind":"file", "path":"missing/progress.dat"},
            {"kind":"numbered", "path":"missing/SAVE{数字}.DAT"}
        ]);
        let preview = call(
            &daemon,
            "game.preview_root_saves",
            json!({"id":"demo", "rules":rules}),
        )
        .await;
        assert!(
            preview["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not:portable"),
            "{preview}"
        );
        let response = call(
            &daemon,
            "game.update",
            json!({
                "id":"demo", "save_paths":[{"kind":"root_whitelist", "path":".", "rules":rules}]
            }),
        )
        .await;
        assert_eq!(response["result"]["success"], true, "{response}");
        let saved = fs::read(&config_path).unwrap();
        let before = call(&daemon, "game.list", json!({})).await;

        let rejected = call(
            &daemon,
            "game.update",
            json!({
                "id":"demo", "expected_root_rules":rules,
                "save_paths":[{"kind":"root_whitelist", "path":".", "rules":[
                    {"kind":"numbered", "path":"outside/SAVE{数字}.DAT"}
                ]}]
            }),
        )
        .await;
        assert!(
            rejected["error"]["message"]
                .as_str()
                .unwrap()
                .contains("outside"),
            "{rejected}"
        );

        // 阻止最终的原子替换，不依赖临时文件的名称；移开原配置以便核对内容。
        let original = config_path.with_extension("original");
        fs::rename(&config_path, &original).unwrap();
        fs::create_dir(&config_path).unwrap();
        let failed = call(
            &daemon,
            "game.update",
            json!({
                "id":"demo", "expected_root_rules":rules,
                "save_paths":[{"kind":"root_whitelist", "path":".", "rules":[
                    {"kind":"file", "path":"replacement.dat"}
                ]}]
            }),
        )
        .await;
        assert!(
            failed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("保存配置失败"),
            "{failed}"
        );
        assert!(config_path.is_dir());
        assert_eq!(fs::read(&original).unwrap(), saved);
        assert_eq!(call(&daemon, "game.list", json!({})).await, before);
        let _ = fs::remove_dir_all(root);
    }
}
