//! 云同步向 daemon 发的一切请求:状态、设置、凭据、立即同步、恢复、云端清单。
//!
//! 从 `tasks.rs` 拆出来:那个文件是"所有 RPC"的长列表,而云同步这一族(尤其是凭据
//! 与那三把钥匙)本来就是一整块 —— 拆开之后两边都读得完。这里改的仍然是同一层:
//! `use super::*` 拿到的东西与在父模块里一模一样。

use super::*;

/// 横幅（§6.8 A）：三方现在各是什么。**只读**，不读存档内容（本机的内容值只从 daemon
/// 的登记簿里取），云端只读本机缓存；后台对账通过 `sync.background_focus` 提交。
///
/// ⚠ 它挂在"进页面"那一下，**异步**跑：页面先画出来、横幅先写「正在核对…」（用户
/// 2026-10-04 明确要求：不要点进去之前先算，那会卡住页面）。
pub(in crate::ui) async fn sync_snapshot(
    socket: &Path,
    game_id: &str,
) -> Result<SyncSnapshot, String> {
    let params = crate::rpc::params([("id", Value::String(game_id.to_string()))]);
    let value = crate::rpc::call(socket, "sync.snapshot", Some(params)).await?;
    parse_sync_snapshot(&value)
}

/// 「保留本机（结束后上传）」那颗按钮（§6.8 B ②）：**什么都不拉**，只让 daemon 把
/// "本次允许上传"的牌子立起来 —— 退出上传那道闸门（§6.6 闸门 b）随后就放行。
pub(in crate::ui) async fn allow_upload(socket: &Path, game_id: &str) -> Result<(), String> {
    let params = crate::rpc::params([("id", Value::String(game_id.to_string()))]);
    crate::rpc::call(socket, "sync.allow_upload", Some(params)).await?;
    Ok(())
}

/// Read the cloud-sync status. Secrets are never returned by the daemon, so
/// this can be held in the UI without any caution.
pub(in crate::ui) async fn load_sync_status() -> Result<SyncStatus, String> {
    let socket = crate::config::socket_path();
    let value = crate::rpc::call(&socket, "sync.status", None).await?;
    parse_sync_status(&value)
}

/// Persist the sync settings. The daemon validates and may refuse (an
/// impossible prefix, say), so its message is surfaced verbatim.
pub(in crate::ui) async fn save_sync_settings(
    socket: &Path,
    patch: serde_json::Map<String, Value>,
) -> Result<(), String> {
    crate::rpc::call(socket, "sync.set_settings", Some(patch)).await?;
    Ok(())
}

/// 只提交"用哪个引擎"这一个字段。
///
/// 引擎是个二选一的开关，点下去就该生效 —— 不该跟 bucket 那些字段一起等「保存设置」。
/// `sync.set_settings` 是**按字段合并**的（`SettingsPatch` 全是 `Option`），所以这里
/// 只发 engine 一个键，用户还没保存的其它编辑一个都不会被带上，也不会被当成已保存。
pub(in crate::ui) async fn save_sync_engine(socket: &Path, engine: &str) -> Result<bool, String> {
    let value = crate::rpc::call(
        socket,
        "sync.set_settings",
        Some(crate::rpc::params([(
            "engine",
            Value::String(engine.to_string()),
        )])),
    )
    .await?;
    Ok(engine_changed(&value))
}

/// 只改「启用云同步」这一个字段（`sync.set_settings` 的字段都是 `Option`，支持部分更新）。
///
/// ⚠ 与「保存设置」分开是刻意的：那颗总开关点下去就**立刻生效**（用户 2026-09-28 报的
/// "开关前后端不对应"—— 界面显示"已启用"而后端还是 `false`，退出游戏自然不上传），
/// 而且**不能让用户改了一半的桶名被顺手写下去**。旁边那两颗引擎按钮走的是同一条路
/// （见 [`save_sync_engine`]）。
pub(in crate::ui) async fn save_sync_enabled(socket: &Path, enabled: bool) -> Result<(), String> {
    crate::rpc::call(
        socket,
        "sync.set_settings",
        Some(crate::rpc::params([("enabled", Value::Bool(enabled))])),
    )
    .await?;
    Ok(())
}

/// daemon 在 `sync.set_settings` 的回包里说"这次换引擎了"。
///
/// 值得单独一个函数，是因为它带的是**一句必须说出口的警告**：换了引擎之后，另一个
/// 引擎传上去的版本不会显示出来（数据还在桶里，只是这边读不出来），而这件事**不会
/// 报错**。丢掉它，用户就只能自己发现"我的存档怎么不见了"—— 这一条从前是被
/// `Ok(())` 整个吞掉的。
fn engine_changed(value: &Value) -> bool {
    value
        .get("engine_changed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub(in crate::ui) async fn save_sync_credentials(
    socket: &Path,
    key_id: &str,
    app_key: &str,
) -> Result<(), String> {
    crate::rpc::call(
        socket,
        "sync.set_credentials",
        Some(crate::rpc::params([
            ("key_id", Value::String(key_id.to_string())),
            ("app_key", Value::String(app_key.to_string())),
        ])),
    )
    .await?;
    Ok(())
}

/// 设置（或清除）kopia 仓库密码。留空 = 清除 = 回到默认的 `kotori`。
///
/// 返回 `true` 表示"现在用的是默认密码"——这句话必须让用户看见：默认密码意味着
/// 任何拿到桶的人都能解开仓库。
pub(in crate::ui) async fn save_kopia_password(
    socket: &Path,
    password: &str,
) -> Result<bool, String> {
    let value = crate::rpc::call(
        socket,
        "sync.set_kopia_password",
        Some(crate::rpc::params([(
            "password",
            Value::String(password.to_string()),
        )])),
    )
    .await?;
    Ok(value
        .get("using_default")
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

/// Unlock the master-password file. The password goes over IPC to our own
/// daemon and is never written anywhere.
pub(in crate::ui) async fn unlock_credentials(socket: &Path, password: &str) -> Result<(), String> {
    crate::rpc::call(
        socket,
        "sync.unlock",
        Some(crate::rpc::params([(
            "password",
            Value::String(password.to_string()),
        )])),
    )
    .await?;
    Ok(())
}

/// 锁上凭据文件:派生出来的密钥从内存里丢掉,再想看凭据就得重新输主密码。
pub(in crate::ui) async fn lock_credentials(socket: &Path) -> Result<(), String> {
    crate::rpc::call(socket, "sync.lock", None).await?;
    Ok(())
}

/// 删掉主密码凭据文件。里面的凭据一起消失 —— 忘了主密码时这是唯一的出路,
/// 所以它不需要先解锁(见 `rpc_sync_clear_master_password`)。
pub(in crate::ui) async fn clear_master_file(socket: &Path) -> Result<Option<String>, String> {
    let value = crate::rpc::call(socket, "sync.clear_master_password", None).await?;
    Ok(value
        .get("warning")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

pub(in crate::ui) async fn set_credential_storage(
    socket: &Path,
    storage: &str,
    start_empty: bool,
) -> Result<FormMsg, String> {
    let value = crate::rpc::call(
        socket,
        "sync.set_credential_storage",
        Some(credential_storage_patch(storage, start_empty)),
    )
    .await?;
    Ok(match value.get("warning").and_then(Value::as_str) {
        Some(warning) => FormMsg::error(warning),
        None => FormMsg::ok("凭据存放方式已更新"),
    })
}

pub(in crate::ui) fn credential_storage_patch(
    storage: &str,
    start_empty: bool,
) -> serde_json::Map<String, Value> {
    let mut patch = crate::rpc::params([("credential_storage", Value::String(storage.into()))]);
    if start_empty {
        patch.insert("start_empty".into(), Value::Bool(true));
    }
    patch
}

/// Seal the current credentials into a master-password file, and say where it
/// landed.
///
/// ⚠ 返回 [`FormMsg`] 而不是一句话（B13）：daemon 在明文文件没能删掉时会带回
/// `plain_warning`（B2），那种"成功了、但明文还留在盘上"必须显示成**警告**，
/// 而不是一条绿色的"已保存"。
pub(in crate::ui) async fn set_master_password(
    socket: &Path,
    password: &str,
) -> Result<FormMsg, String> {
    let value = crate::rpc::call(
        socket,
        "sync.set_master_password",
        Some(crate::rpc::params([(
            "password",
            Value::String(password.to_string()),
        )])),
    )
    .await?;
    let path = str_field(&value, "path");
    Ok(match value.get("plain_warning").and_then(Value::as_str) {
        Some(warning) => FormMsg::error(format!("凭据已加密保存到 {path}；⚠ {warning}")),
        None => FormMsg::ok(format!("凭据已加密保存到 {path}")),
    })
}

pub(in crate::ui) async fn sync_test(socket: &Path) -> Result<String, String> {
    let value = crate::rpc::call(socket, "sync.test", None).await?;
    Ok(str_field(&value, "remote"))
}

/// 把这一款绑到云端某一条身份上（`sync.resolve { choice:"pair" }`）。
///
/// `cloud` 给 `None` 就是**新建**：daemon 把这一款本机记的身份清掉，下次上传时新建一条
/// （云端旧的那条不会删，随时能再绑回来）。两个入口共用：单游戏页的「更改绑定…」与
/// 「新建云端身份…」（后者在界面上先要一次确认，用户 2026-09-24）。
pub(in crate::ui) async fn resolve_pairing(
    socket: &Path,
    id: String,
    cloud: Option<(String, String)>,
) -> Result<(), String> {
    let mut pairs: Vec<(&str, Value)> = vec![
        ("id", Value::String(id)),
        ("choice", Value::String("pair".to_string())),
    ];
    if let Some((cloud_id, cloud_key)) = cloud {
        pairs.push(("cloud_id", Value::String(cloud_id)));
        pairs.push(("cloud_key", Value::String(cloud_key)));
    }
    crate::rpc::call(socket, "sync.resolve", Some(crate::rpc::params(pairs))).await?;
    Ok(())
}

/// 打开/关掉这一款的云同步（`game.update { sync_enabled }`）。
///
/// 用户 2026-09-24 要的界面入口：以前**只有**"启动前那一问"能关掉它，关了就再也打不开。
/// 只发这一个字段 —— `game.update` 是按字段合并的，别的编辑一个都不会被带上。
pub(in crate::ui) async fn set_game_sync_enabled(
    socket: &Path,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    let params = crate::rpc::params([
        ("id", Value::String(id)),
        ("sync_enabled", Value::Bool(enabled)),
    ]);
    crate::rpc::call(socket, "game.update", Some(params)).await?;
    Ok(())
}

/// 云端现在有哪些游戏 —— 读**本机缓存里那份索引**（一个桶一份），不遍历身份卡。
///
/// `refresh = false`（默认）几乎不打网络：只有缓存过了一小时、或者本地还没有缓存时才会
/// 去云端（daemon 自己会顺手把缓存刷上）。`refresh = true` 是「云端存档」页那颗刷新按钮。
/// 回包里还带着"这份清单什么时候拿到的"（用户 2026-09-23 要显示它）。
pub(in crate::ui) async fn cloud_list(
    socket: &Path,
    refresh: bool,
) -> Result<CloudListReply, String> {
    let params = crate::rpc::params([("refresh", Value::Bool(refresh))]);
    let value = crate::rpc::call(socket, "sync.cloud_list", Some(params)).await?;
    parse_cloud_list(&value)
}

/// **深度扫描**：读所有身份卡、重建索引、顺手把指纹唯一命中的绑上（`sync.pairing`），
/// 然后再读一次索引给界面。
///
/// 这条路很慢（kopia 那边读一张卡就是一次 `restore`），所以只挂在用户主动按的那颗
/// 按钮上；平时刷新走 [`cloud_list`]。
pub(in crate::ui) async fn cloud_scan(socket: &Path) -> Result<CloudListReply, String> {
    crate::rpc::call(socket, "sync.pairing", None).await?;
    // 深扫刚把云端索引整份重写过，daemon 也顺手换了本机缓存 —— 所以这一读是本地读。
    cloud_list(socket, false).await
}

/// 云端某一款有哪几版（名字 + 大小 + 时间）。参数是**云端落点**，不是本机 id。
pub(in crate::ui) async fn cloud_versions(
    socket: &Path,
    cloud_key: String,
) -> Result<Vec<CloudVersionRow>, String> {
    let params = crate::rpc::params([("key", Value::String(cloud_key))]);
    let value = crate::rpc::call(socket, "sync.cloud_versions", Some(params)).await?;
    parse_cloud_versions(&value)
}

/// **添加页**那一问（`sync.match`）：这个 exe 在云端是哪一款。
///
/// 指纹由 daemon 现算（不让客户端递 —— 它是自动绑定的唯一依据），读的是**索引**
/// （一次读，不遍历身份卡）。回包里有两个"负面事实"要分清：`indexed == false` 是桶里
/// 还没建过索引，`refresh_error` 是这次刷新失败了 —— 两者都与"云端没有这一款"不是一句话
/// （用户 2026-09-28 在 Windows 上踩的就是后者：桶名填错，索引根本读不到）。
pub(in crate::ui) async fn match_exe(socket: &Path, exe: String) -> Result<MatchReply, String> {
    let params = crate::rpc::params([("exe", Value::String(exe))]);
    let value = crate::rpc::call(socket, "sync.match", Some(params)).await?;
    parse_cloud_match(&value)
}

/// 添加成功之后**顺手认领**云端那一条（`sync.pair`）。
///
/// 与 [`sync_pair`] 的差别只有一个：那个是配对页用的（绑完还要重扫一遍云端），这里
/// 刚拿到索引里那一行，没有任何东西需要重扫 —— 一次落盘就够。
pub(in crate::ui) async fn pair_game(
    socket: &Path,
    game_id: String,
    cloud_key: String,
    cloud_id: String,
) -> Result<(), String> {
    let params = crate::rpc::params([
        ("id", Value::String(game_id)),
        ("cloud_key", Value::String(cloud_key)),
        ("cloud_id", Value::String(cloud_id)),
    ]);
    crate::rpc::call(socket, "sync.pair", Some(params)).await?;
    Ok(())
}

/// Upload now, and turn the daemon's per-location report into one line.
pub(in crate::ui) async fn sync_now(
    socket: &Path,
    game_id: Option<String>,
) -> Result<FormMsg, String> {
    let params = crate::rpc::params(game_id.map(|id| ("id", Value::String(id))));
    let value = crate::rpc::call(socket, "sync.now", Some(params)).await?;
    Ok(describe_sync_outcome(&value))
}

pub(in crate::ui) async fn sync_restore(
    socket: &Path,
    game_id: &str,
    version: Option<&str>,
) -> Result<FormMsg, String> {
    let mut params = crate::rpc::params([("id", Value::String(game_id.to_string()))]);
    if let Some(version) = version {
        params.insert("version".into(), Value::String(version.to_string()));
    }
    let value = crate::rpc::call(socket, "sync.restore", Some(params)).await?;
    Ok(describe_sync_outcome(&value["game"]))
}

/// 删掉云端某一款的**某一版**。
///
/// 参数是**云端落点**（与 [`cloud_versions`] 同一把尺子），不是本机 id —— 云端有、本机
/// 没有的游戏也要能删它的版本。回包里带着"还剩几版"，所以那句话由这里拼好交给界面。
pub(in crate::ui) async fn sync_delete_version(
    socket: &Path,
    cloud_key: String,
    version: String,
) -> Result<String, String> {
    let params = crate::rpc::params([
        ("key", Value::String(cloud_key)),
        ("version", Value::String(version)),
    ]);
    let value = crate::rpc::call(socket, "sync.delete_version", Some(params)).await?;
    let left = value.get("left").and_then(Value::as_u64).unwrap_or(0);
    Ok(format!("已删掉云端那一版，这一款还剩 {left} 版"))
}

/// 清空云端某一款的**所有存档**（身份留着，下次同步还传到同一条）。
pub(in crate::ui) async fn sync_clear_versions(
    socket: &Path,
    cloud_key: String,
) -> Result<String, String> {
    let params = crate::rpc::params([("key", Value::String(cloud_key))]);
    let value = crate::rpc::call(socket, "sync.delete_versions", Some(params)).await?;
    let removed = value.get("removed").and_then(Value::as_u64).unwrap_or(0);
    Ok(format!(
        "已清空这一款的云端存档（删掉 {removed} 版），身份留着"
    ))
}

/// 把某一款从云端**抹掉**：身份连它的全部存档一起（不留孤儿数据）。
///
/// 那句话里特意说清"本机还绑着它" —— 这一步只动云端，本机的绑定一个字都没改（用户
/// 2026-09-25 拍的是"连存档一起删"，没说要顺带解绑）。
pub(in crate::ui) async fn sync_forget_identity(
    socket: &Path,
    cloud_key: String,
) -> Result<String, String> {
    let params = crate::rpc::params([("key", Value::String(cloud_key))]);
    let value = crate::rpc::call(socket, "sync.delete_identity", Some(params)).await?;
    let removed = value.get("removed").and_then(Value::as_u64).unwrap_or(0);
    Ok(format!(
        "已把这一款从云端抹掉（{removed} 版存档连身份一起）；本机还绑着它，下次同步会按原来的身份在云端新建"
    ))
}
