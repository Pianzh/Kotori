//! `handle_request`:`daemon/mod.rs` 那张方法名 → RPC 的**唯一**分派表。
//!
//! 从 `mod.rs` 整体搬来(纯移动,只加了个 `pub(super)`):那边已经贴着 500 行硬线,
//! 而这一轮要往里加自动追踪与配置来源切换两件事。分派表本身跟守护进程的生命周期
//! 没有关系 —— 它只做"名字对不对、参数够不够、转给哪个 `rpc_*`"。

use serde_json::{Value, json};

use super::protocol::{GamePatch, NewGame, Reply, param_str, respond, rpc_err, rpc_ok};
use super::*;

impl Daemon {
    pub(super) async fn handle_request(&self, raw: &str) -> Reply {
        let req: protocol::rpc::Request = match serde_json::from_str(raw) {
            Ok(req) => req,
            Err(_) => return rpc_err(Value::Null, -32700, "parse error: JSON-RPC 请求格式无效"),
        };
        if req.jsonrpc != "2.0" {
            return rpc_err(
                req.id,
                -32600,
                format!("unsupported jsonrpc version: {:?}", req.jsonrpc),
            );
        }

        let method = req.method.as_str();
        let refresh_cloud_list = method == "sync.cloud_list"
            && req
                .params
                .as_ref()
                .and_then(|params| params.get("refresh"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        // 开局直到会话登记、前台存档操作、配置/凭据修改都不能穿过后台的提交阶段。
        // 前台请求入队时会先撤下后台仍在读数据的准备阶段。
        let _foreground = if matches!(
            method,
            "daemon.shutdown"
                | "config.reload"
                | "config.set_source"
                | "wine.set_prefix"
                | "wine.runtime_set"
                | "game.add"
                | "game.create"
                | "game.update"
                | "game.remove"
                | "game.launch"
                | "sync.set_settings"
                | "sync.set_credentials"
                | "sync.set_credential_storage"
                | "sync.set_kopia_password"
                | "sync.unlock"
                | "sync.set_master_password"
                | "sync.clear_master_password"
                | "sync.lock"
                | "sync.test"
                | "sync.now"
                | "sync.restore"
                | "sync.resolve"
                | "sync.pairing"
                | "sync.pair"
                | "sync.reject"
                | "sync.delete_version"
                | "sync.delete_versions"
                | "sync.delete_identity"
        ) || refresh_cloud_list
        {
            Some(self.background_sync.foreground().await)
        } else {
            None
        };
        // Kopia 要复用同一份 repository.config；旧目标的读取全部结束才能让新目标重连。
        let _target_change = if matches!(
            method,
            "config.reload"
                | "config.set_source"
                | "sync.set_settings"
                | "sync.set_credentials"
                | "sync.set_credential_storage"
                | "sync.set_kopia_password"
                | "sync.unlock"
                | "sync.set_master_password"
                | "sync.clear_master_password"
                | "sync.lock"
        ) {
            let target = self.background_sync.target.write().await;
            // 后台等待者可取消，但已经发出的严格读取会继续工作。
            drop(self.index_download.lock().await);
            Some(target)
        } else {
            None
        };
        let _target_use = if _target_change.is_none()
            && (method == "game.launch"
                || (method.starts_with("sync.")
                    && !matches!(
                        method,
                        "sync.background_start"
                            | "sync.background_focus"
                            | "sync.game_status"
                            | "sync.cloud_cache"
                            | "sync.snapshot"
                    ))) {
            Some(self.background_sync.target.read().await)
        } else {
            None
        };
        let previous_policy = if matches!(method, "config.reload" | "sync.set_settings") {
            Some(self.background_policy().await)
        } else {
            None
        };
        let id = req.id.clone();
        let reply = match method {
            "daemon.status" => respond(id, self.rpc_status().await),
            "daemon.log" => respond(id, self.rpc_daemon_log().await),
            "daemon.shutdown" => {
                self.background_sync.stop();
                Reply {
                    body: rpc_ok(id, json!({ "success": true })).body,
                    shutdown: true,
                }
            }
            "config.reload" => respond(id, self.rpc_reload_config().await),
            "config.set_source" => {
                let portable = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("portable"))
                    .and_then(|v| v.as_bool());
                match portable {
                    Some(portable) => respond(id, self.rpc_config_set_source(portable).await),
                    None => rpc_err(id, -32602, "缺少参数: portable(真假)".to_string()),
                }
            }
            "process.list" => respond(id, self.rpc_process_list().await),
            "wine.status" => respond(id, self.rpc_wine_status().await),
            "wine.runtimes" => rpc_ok(id, self.rpc_wine_runtimes().await),
            "wine.runtime_set" => self.handle_wine_runtime_set(id, req.params).await,
            "env.report" => respond(id, self.rpc_env_report().await),
            "launch.graphics" => self.handle_graphics_read(id, req.params).await,
            "launch.graphics_set" => self.handle_graphics_set(id, req.params).await,
            "launch.graphics_text" => self.handle_graphics_text_read(id, req.params).await,
            "launch.graphics_text_set" => self.handle_graphics_text_set(id, req.params).await,
            #[cfg(unix)]
            "gamescope.status" => respond(id, self.rpc_gamescope_status().await),
            #[cfg(unix)]
            "gamescope.set_path" => match req.params.as_ref().and_then(|p| p.get("path")) {
                Some(path) => respond(id, self.rpc_set_gamescope_path(path).await),
                None => rpc_err(id, -32602, "缺少参数: path".to_string()),
            },
            "wine.set_prefix" => {
                let value = match req.params.as_ref().and_then(|p| p.get("prefix")) {
                    Some(v) => v.clone(),
                    None => return rpc_err(id, -32602, "缺少参数: prefix".to_string()),
                };
                respond(id, self.rpc_set_wine_prefix(value).await)
            }

            "game.list" => respond(id, self.rpc_game_list().await),
            "game.detail" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, self.rpc_game_detail(game_id).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "game.preview_root_saves" => {
                match serde_json::from_value::<super::root_save_preview::RootSavePreview>(
                    Value::Object(req.params.unwrap_or_default()),
                ) {
                    Ok(preview) => respond(id, self.rpc_preview_root_saves(preview).await),
                    Err(e) => rpc_err(id, -32602, format!("参数无效: {e}")),
                }
            }
            "mount.infer" => match param_str(&req.params, "path") {
                Ok(path) => respond(id, self.rpc_mount_infer(Path::new(path)).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "game.add" => match param_str(&req.params, "directory") {
                Ok(directory) => respond(id, self.rpc_game_add(Path::new(directory)).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "game.remove" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, self.rpc_game_remove(game_id).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "game.create" => {
                match serde_json::from_value::<NewGame>(Value::Object(
                    req.params.clone().unwrap_or_default(),
                )) {
                    Ok(new_game) => respond(id, self.rpc_game_create(new_game).await),
                    Err(e) => rpc_err(id, -32602, format!("参数无效: {e}")),
                }
            }
            "game.update" => {
                let game_id = match param_str(&req.params, "id") {
                    Ok(v) => v.to_string(),
                    Err(e) => return rpc_err(id, -32602, e),
                };
                let mut patch_fields = req.params.clone().unwrap_or_default();
                patch_fields.remove("id");
                if patch_fields.is_empty() {
                    return rpc_err(
                        id,
                        -32602,
                        "game.update 需要至少一个要修改的字段".to_string(),
                    );
                }
                match serde_json::from_value::<GamePatch>(Value::Object(patch_fields)) {
                    Ok(patch) => respond(id, self.rpc_game_update(&game_id, patch).await),
                    Err(e) => rpc_err(id, -32602, format!("参数无效: {e}")),
                }
            }
            "game.launch" => match param_str(&req.params, "id") {
                Ok(game_id) => {
                    // `selfcheck: true` = 这个客户端答得上"启动前那一问"
                    // （见 `rpc_game_launch`）。
                    let selfcheck = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("selfcheck"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    respond(id, self.rpc_game_launch(game_id, selfcheck).await)
                }
                Err(e) => rpc_err(id, -32602, e),
            },
            "game.launch_log" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, self.rpc_game_launch_log(game_id).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "game.wait" => match param_str(&req.params, "session_id") {
                Ok(sid) => respond(id, self.rpc_game_wait(sid).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "game.stop" => match param_str(&req.params, "session_id") {
                Ok(sid) => respond(id, self.rpc_game_stop(sid).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "scale.get_status" => match param_str(&req.params, "session_id") {
                Ok(sid) => respond(id, self.rpc_scale_status(sid).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "scale.toggle_fsr" => match param_str(&req.params, "session_id") {
                Ok(sid) => respond(id, self.rpc_scale_toggle_fsr(sid).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "scale.toggle_integer" => match param_str(&req.params, "session_id") {
                Ok(sid) => respond(id, self.rpc_scale_toggle_integer(sid).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "scale.adjust_sharpness" => match param_str(&req.params, "session_id") {
                Ok(sid) => {
                    // ⚠ 不许 `as i32`:2^31 会回绕成负数,方向直接反过来(用户要"大幅调锐",
                    // 实际收到"调软 20 步");类型不对时 `unwrap_or(0)` 又会报"步长不能为 0",
                    // 把错误指到别的地方。越界与类型不对都按"参数无效"报。
                    let delta = match req.params.as_ref().and_then(|p| p.get("delta")) {
                        None => Some(0),
                        Some(value) => value.as_i64().and_then(|v| i32::try_from(v).ok()),
                    };
                    match delta {
                        Some(delta) => {
                            respond(id, self.rpc_scale_adjust_sharpness(sid, delta).await)
                        }
                        None => rpc_err(id, -32602, "锐度步长必须是 32 位整数".to_string()),
                    }
                }
                Err(e) => rpc_err(id, -32602, e),
            },
            "scale.action" => match (
                param_str(&req.params, "session_id"),
                param_str(&req.params, "action"),
            ) {
                (Ok(sid), Ok(action)) => match crate::scale::ScaleAction::from_id(action) {
                    Some(action) => respond(id, self.rpc_scale_action(sid, action).await),
                    None => rpc_err(id, -32602, format!("未知的缩放动作：{action}")),
                },
                (Err(e), _) | (_, Err(e)) => rpc_err(id, -32602, e),
            },
            "sync.status" => respond(id, self.rpc_sync_status().await),
            "sync.game_status" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, self.rpc_sync_game_status(game_id).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "sync.background_start" => respond(id, self.rpc_sync_background_start().await),
            "sync.background_focus" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, self.rpc_sync_background_focus(game_id).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            // 横幅（§6.8 A）：页面进去之后**异步**问一次"三方现在长什么样"。只读，
            // 不读存档内容（本机的内容值只从登记簿里取），云端只读本机缓存那份索引。
            "sync.snapshot" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, self.rpc_sync_snapshot(game_id).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "sync.set_settings" => {
                match serde_json::from_value::<sync_rpc::SettingsPatch>(Value::Object(
                    req.params.clone().unwrap_or_default(),
                )) {
                    Ok(patch) => respond(id, self.rpc_sync_set_settings(patch).await),
                    Err(e) => rpc_err(id, -32602, format!("参数无效: {e}")),
                }
            }
            "sync.set_credentials" => {
                match serde_json::from_value::<sync_rpc::Credentials>(Value::Object(
                    req.params.clone().unwrap_or_default(),
                )) {
                    Ok(credentials) => respond(id, self.rpc_sync_set_credentials(credentials)),
                    Err(_) => rpc_err(id, -32602, "B2 凭据参数无效"),
                }
            }
            "sync.set_kopia_password" => {
                match serde_json::from_value::<sync_rpc::Password>(Value::Object(
                    req.params.clone().unwrap_or_default(),
                )) {
                    Ok(password) => respond(id, self.rpc_sync_set_kopia_password(password)),
                    Err(_) => rpc_err(id, -32602, "仓库密码参数无效"),
                }
            }
            "sync.set_credential_storage" => {
                match serde_json::from_value::<sync_rpc::CredentialStorageRequest>(Value::Object(
                    req.params.clone().unwrap_or_default(),
                )) {
                    Ok(storage) => respond(id, self.rpc_sync_set_credential_storage(storage).await),
                    Err(_) => rpc_err(id, -32602, "凭据存放方式参数无效"),
                }
            }
            "sync.unlock" => {
                match serde_json::from_value::<sync_rpc::Password>(Value::Object(
                    req.params.clone().unwrap_or_default(),
                )) {
                    Ok(password) => respond(id, self.rpc_sync_unlock(password)),
                    Err(_) => rpc_err(id, -32602, "主密码参数无效"),
                }
            }
            "sync.set_master_password" => {
                match serde_json::from_value::<sync_rpc::Password>(Value::Object(
                    req.params.clone().unwrap_or_default(),
                )) {
                    Ok(password) => respond(id, self.rpc_sync_set_master_password(password).await),
                    Err(_) => rpc_err(id, -32602, "主密码参数无效"),
                }
            }
            "sync.clear_master_password" => {
                respond(id, self.rpc_sync_clear_master_password().await)
            }
            "sync.lock" => respond(id, self.rpc_sync_lock()),
            "sync.test" => respond(id, self.rpc_sync_test().await),
            "sync.now" => {
                let game_id = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                respond(id, self.rpc_sync_now(game_id.as_deref()).await)
            }
            "sync.versions" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, self.rpc_sync_versions(game_id).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "sync.cloud_games" => respond(id, self.rpc_sync_cloud_games().await),
            // 云端现在有哪些游戏：读**本机缓存**（一个桶一份的索引），不读身份卡。
            // `refresh: true` 强制联网；浏览已有缓存时不发请求。
            "sync.cloud_list" => respond(id, self.rpc_sync_cloud_list(refresh_cloud_list).await),
            "sync.cloud_cache" => rpc_ok(id, self.rpc_sync_cloud_cache().await),
            // 云端某一款的版本：参数是**云端落点**（`sync.cloud_games` 给的 id），不是
            // 本机 id —— 云端有而本机没有的游戏也要能列出它的版本。
            "sync.cloud_versions" => match param_str(&req.params, "key") {
                Ok(cloud_key) => respond(id, self.rpc_sync_cloud_versions(cloud_key).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            // 冲突弹窗（§6.8 B）：「保留本机（结束后上传）」——**什么都不拉**，只把
            // "本次允许上传"的牌子立起来（用户 2026-10-04 定的后果）。
            "sync.allow_upload" => match param_str(&req.params, "id") {
                Ok(game_id) => respond(id, Ok(self.rpc_sync_allow_upload(game_id))),
                Err(e) => rpc_err(id, -32602, e),
            },
            // 添加游戏时那一问：这个 exe 在云端是哪一款（读索引，只读不写）。
            // 参数是**本机路径**，指纹由 daemon 自己算（不让客户端递）。
            "sync.match" => match param_str(&req.params, "exe") {
                Ok(exe) => respond(id, self.rpc_sync_match(std::path::Path::new(exe)).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            // 启动前自检的对话框：用户选了哪一项（`ok` / `off` / `pair`）。
            "sync.resolve" => match param_str(&req.params, "id") {
                Ok(game_id) => {
                    let choice = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("choice"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let cloud_id = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("cloud_id"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let cloud_key = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("cloud_key"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    respond(
                        id,
                        self.rpc_sync_resolve(
                            game_id,
                            &choice,
                            cloud_id.as_deref(),
                            cloud_key.as_deref(),
                        )
                        .await,
                    )
                }
                Err(e) => rpc_err(id, -32602, e),
            },
            "sync.pairing" => respond(id, self.rpc_sync_pairing().await),
            "sync.pair" => match (
                param_str(&req.params, "id"),
                param_str(&req.params, "cloud_key"),
                param_str(&req.params, "cloud_id"),
            ) {
                (Ok(local), Ok(key), Ok(cloud)) => {
                    respond(id, self.rpc_sync_pair(local, key, cloud).await)
                }
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => rpc_err(id, -32602, e),
            },
            "sync.reject" => match (
                param_str(&req.params, "id"),
                param_str(&req.params, "cloud_id"),
            ) {
                (Ok(local), Ok(cloud)) => respond(id, self.rpc_sync_reject(local, cloud).await),
                (Err(e), _) | (_, Err(e)) => rpc_err(id, -32602, e),
            },
            // 删云端某一版 / 这一款的所有存档 / 整条词条。三者都按**云端落点**收参数：
            // 云端有、本机没有的游戏也要能清（与 `sync.cloud_versions` 同一把尺子）。
            "sync.delete_version" => match (
                param_str(&req.params, "key"),
                param_str(&req.params, "version"),
            ) {
                (Ok(key), Ok(version)) => {
                    respond(id, self.rpc_sync_delete_version(key, version).await)
                }
                (Err(e), _) | (_, Err(e)) => rpc_err(id, -32602, e),
            },
            "sync.delete_versions" => match param_str(&req.params, "key") {
                Ok(key) => respond(id, self.rpc_sync_delete_versions(key).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "sync.delete_identity" => match param_str(&req.params, "key") {
                Ok(key) => respond(id, self.rpc_sync_delete_identity(key).await),
                Err(e) => rpc_err(id, -32602, e),
            },
            "sync.restore" => match param_str(&req.params, "id") {
                Ok(game_id) => {
                    let version = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("version"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    respond(id, self.rpc_sync_restore(game_id, version.as_deref()).await)
                }
                Err(e) => rpc_err(id, -32602, e),
            },
            other => rpc_err(id, -32601, format!("method not found: {other}")),
        };
        if let Some(previous) = previous_policy {
            let policy = self.background_policy().await;
            if previous.signature != policy.signature {
                self.index_download.lock().await.target_changed();
                self.clear_launch_sync_for_target_change();
            }
            self.background_sync.update_policy(&policy);
        }
        if matches!(
            method,
            "sync.set_credentials"
                | "sync.set_kopia_password"
                | "sync.unlock"
                | "sync.set_credential_storage"
                | "sync.set_master_password"
                | "sync.clear_master_password"
                | "sync.lock"
                | "sync.allow_upload"
        ) && serde_json::from_str::<Value>(&reply.body)
            .is_ok_and(|body| body.get("result").is_some())
        {
            self.sync
                .ui_revision
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        reply
    }
}
