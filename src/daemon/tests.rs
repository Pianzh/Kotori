//! `daemon` 的单测：请求分发与 socket 认领。
//!
//! 从 `daemon/mod.rs` 拆出来（那边本来 700 多行）。

use super::*;

/// 「切到便携 / 切到默认」那一族（配置与凭据一起搬）单独一个文件。
mod config_source;

/// 挂载引用（盘号 + 相对目录）在写接口上的语义。
mod mounts;

fn daemon() -> Daemon {
    Daemon::new(Config::default())
}

/// IPC 的调试日志只留"方法名 + 参数的键名":凭据类请求的参数就是明文密钥,而 daemon.log
/// 是追加打开、永不轮转的(便携安装时就在 exe 旁边),`RUST_LOG=debug` 还正是官方支持的用法。
#[test]
fn the_ipc_debug_line_keeps_the_keys_and_drops_the_values() {
    let summary = summarize_request(
        r#"{"jsonrpc":"2.0","id":1,"method":"sync.set_master_password","params":{"password":"hunter2","force":true}}"#,
    );
    assert!(summary.contains("sync.set_master_password"), "{summary}");
    assert!(
        summary.contains("password"),
        "键名要留着,不然日志没用: {summary}"
    );
    assert!(!summary.contains("hunter2"), "密码进了日志: {summary}");
    assert!(!summary.contains("true"), "参数值不该出现: {summary}");

    assert_eq!(summarize_request(r#"{"method":"status"}"#), "status");
    assert_eq!(summarize_request("不是 json"), "<不是合法的 JSON>");
}

#[tokio::test]
async fn unknown_method_is_reported_as_method_not_found() {
    let reply = daemon()
        .handle_request(r#"{"jsonrpc":"2.0","id":7,"method":"nope"}"#)
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(value["error"]["code"], -32601);
    assert_eq!(value["id"], 7);
    assert!(!reply.shutdown);
}

#[tokio::test]
async fn malformed_json_is_a_parse_error() {
    let reply = daemon().handle_request("{not json").await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(value["error"]["code"], -32700);
}

/// 名字会成为 id,再变成云端路径的一段 —— 超长名字必须在**建档案**这一步就被拦住,
/// 而不是等打包完整、上传时才失败(那已经是几分钟之后,而且错误信息还指不到名字上)。
#[tokio::test]
async fn a_game_name_that_is_too_long_is_refused() {
    let long = "x".repeat(1000);
    let reply = daemon()
        .handle_request(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"game.create","params":{{"name":"{long}","exe_path":"/bin/true"}}}}"#
        ))
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("名称太长"),
        "{value}"
    );
}

/// 一个**配置写在临时目录里**的 daemon。
///
/// `daemon()` 用默认配置路径，凡是会走到 `mutate_config` 的测试都不能用它 ——
/// 那会去锁、去写 `~/.config/kotori/config.toml`（真机上就是用户的配置）。
fn daemon_in_scratch(tag: &str) -> Daemon {
    let dir = crate::config::test_scratch(tag);
    Daemon::new(Config::default()).with_config_path(dir.join("config.toml"))
}

/// 名字会被原样抄进错误消息、日志与界面 —— 控制字符一律拒（BB-05）。
#[tokio::test]
async fn a_game_name_with_control_characters_is_refused() {
    for name in [r"a\u0007b", r"a\u001bb", r"a\nb", r"a\tb"] {
        let reply = daemon()
            .handle_request(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"game.create","params":{{"name":"{name}","exe_path":"/bin/true"}}}}"#
            ))
            .await;
        let value: Value = serde_json::from_str(&reply.body).unwrap();
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("控制字符"),
            "{name}: {value}"
        );
    }
}

/// 改名那个入口不许绕过同一把关（两个入口两套标准正是审计反复指出的毛病）。
#[tokio::test]
async fn renaming_a_game_to_a_control_character_name_is_refused() {
    let daemon = daemon_in_scratch("rename-control-char");
    // ⚠ 用**测试二进制自己的路径**当 exe，而不是写死 `/bin/true`：那个在 Windows 上
    // 不存在，`game.create` 会先被"可执行文件不存在"拒掉，这条测试就永远看不到
    // 它要测的那一关（第一次推上去就是这么红的）。JSON 由 `json!` 生成，Windows
    // 路径里的反斜杠也不必手工转义。
    let exe = std::env::current_exe().expect("测试二进制该有路径");
    let created = daemon
        .handle_request(
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "game.create",
                "params": { "name": "ok", "exe_path": exe.to_string_lossy() },
            })
            .to_string(),
        )
        .await;
    let value: Value = serde_json::from_str(&created.body).unwrap();
    let id = value["result"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("建档案该成功: {value}"))
        .to_string();

    let reply = daemon
        .handle_request(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"game.update","params":{{"id":"{id}","name":"a\u0007b"}}}}"#
        ))
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("控制字符"),
        "{value}"
    );
}

/// 2^31 从前会被 `as i32` 回绕成负数:用户要"大幅调锐",实际收到"调软 20 步"。
#[tokio::test]
async fn a_sharpness_delta_that_does_not_fit_is_invalid_params() {
    for delta in ["2147483648", "-2147483649"] {
        let reply = daemon()
            .handle_request(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"scale.adjust_sharpness","params":{{"session_id":"ghost","delta":{delta}}}}}"#
            ))
            .await;
        let value: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(value["error"]["code"], -32602, "{delta}: {value}");
    }
}
#[tokio::test]
async fn wrong_jsonrpc_version_is_rejected() {
    let reply = daemon()
        .handle_request(r#"{"jsonrpc":"1.0","id":1,"method":"game.list"}"#)
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(value["error"]["code"], -32600);
}

#[tokio::test]
async fn missing_params_are_invalid_params() {
    let reply = daemon()
        .handle_request(r#"{"jsonrpc":"2.0","id":1,"method":"game.launch"}"#)
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(value["error"]["code"], -32602);
    assert!(value["error"]["message"].as_str().unwrap().contains("id"));
}

/// wine prefix 会变成 `WINEPREFIX`,而环境变量里的相对路径是按**谁在什么时候启动
/// wine** 的工作目录解析的 —— 写相对路径等于指到哪算哪（BB-03）。
#[tokio::test]
async fn a_relative_wine_prefix_is_refused() {
    for prefix in ["../etc/evil", "prefix", "./wine", "/tmp/../etc/evil"] {
        let reply = daemon_in_scratch("wine-prefix")
            .handle_request(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"wine.set_prefix","params":{{"prefix":"{prefix}"}}}}"#
            ))
            .await;
        let value: Value = serde_json::from_str(&reply.body).unwrap();
        let message = value["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("完整路径") || message.contains("不能有 .."),
            "{prefix} 该被拒绝并且说清原因: {value}"
        );
    }

    // 清空（`null` / 空串）照旧是合法的:那是"由 kotori 自己探测"。
    // ⚠ 这条路会真的写配置(`mutate_config`),所以必须用临时目录里那一份。
    let daemon = daemon_in_scratch("wine-prefix-clear");
    for params in ["null", "\"\""] {
        let reply = daemon
            .handle_request(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"wine.set_prefix","params":{{"prefix":{params}}}}}"#
            ))
            .await;
        let value: Value = serde_json::from_str(&reply.body).unwrap();
        assert!(value["error"].is_null(), "清空该成功: {value}");
    }
}

#[tokio::test]
async fn shutdown_reply_is_flagged() {
    let reply = daemon()
        .handle_request(r#"{"jsonrpc":"2.0","id":1,"method":"daemon.shutdown"}"#)
        .await;
    assert!(reply.shutdown);
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(value["result"]["success"], true);
}

#[tokio::test]
async fn game_list_exposes_the_full_scale_profile() {
    // Regression test: a hand-picked subset silently dropped sharpness,
    // fullscreen and framerate, so saving from the UI overwrote them.
    let mut config = Config::default();
    let profile = crate::config::ScaleProfile {
        algorithm: crate::config::ScaleAlgorithm::Nis { sharpness: 4 },
        framerate_limit: Some(60),
        force_fullscreen: false,
        // 显式填过的输出尺寸(留空＝自动,所以这里必须自己给),顺手一起验证
        // 它不会在 RPC 上被丢掉。
        output_width: Some(1920),
        output_height: Some(1080),
        ..crate::config::ScaleProfile::default_for()
    };
    config.games.insert(
        "demo".into(),
        crate::config::GameConfig {
            cloud_id: None,
            game_dir_mount: None,
            exe_mount: None,
            exe_fingerprint: None,
            cloud_dir: None,
            cloud_rejected: Vec::new(),
            sync_enabled: true,
            cloud_conclusion: None,
            name: "demo".into(),
            game_dir: "/games/demo".into(),
            exe_path: "/games/demo/game.exe".into(),
            launch_args: Vec::new(),
            save_paths: Vec::new(),
            wine_prefix: None,
            wine_runtime: None,
            custom_launcher: None,
            custom_launcher_enabled: false,
            auto_watch: false,
            direct_launch: false,
            process_name: None,
            scale_profile: profile,
            created_at: chrono::Utc::now(),
        },
    );

    let reply = Daemon::new(config)
        .handle_request(r#"{"jsonrpc":"2.0","id":1,"method":"game.list"}"#)
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();

    let game = &value["result"]["games"][0];
    assert_eq!(game["id"], "demo");
    assert_eq!(game["scale_profile"]["algorithm"]["Nis"]["sharpness"], 4);
    assert_eq!(game["scale_profile"]["framerate_limit"], 60);
    assert_eq!(game["scale_profile"]["force_fullscreen"], false);
    assert_eq!(game["scale_profile"]["output_width"], 1920);
}

#[tokio::test]
async fn games_are_sorted_by_name() {
    let mut config = Config::default();
    for name in ["zeta", "alpha", "mid"] {
        config.games.insert(
            name.into(),
            crate::config::GameConfig {
                cloud_id: None,
                game_dir_mount: None,
                exe_mount: None,
                exe_fingerprint: None,
                cloud_dir: None,
                cloud_rejected: Vec::new(),
                sync_enabled: true,
                cloud_conclusion: None,
                name: name.into(),
                game_dir: "/g".into(),
                exe_path: "/g/game.exe".into(),
                launch_args: Vec::new(),
                save_paths: Vec::new(),
                wine_prefix: None,
                wine_runtime: None,
                custom_launcher: None,
                custom_launcher_enabled: false,
                auto_watch: false,
                direct_launch: false,
                process_name: None,
                scale_profile: crate::config::ScaleProfile::default_for(),
                created_at: chrono::Utc::now(),
            },
        );
    }

    let reply = Daemon::new(config)
        .handle_request(r#"{"jsonrpc":"2.0","id":1,"method":"game.list"}"#)
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    let names: Vec<&str> = value["result"]["games"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "mid", "zeta"]);
}

/// 同名两条也要有**唯一确定**的顺序(用户 2026-09-18:「按 name 排序我认为应该是错的,
/// 你没有考虑 name 相同的极端状态」)。
///
/// 光按 `name` 排时,同名那两条谁在前由 `HashMap` 的遍历顺序决定 —— 它随插入历史与
/// 每次启动的随机种子变,于是"列表顺序"这件事就没有一个说法。id 是唯一的,拿它当
/// 第二关键字才得到全序;这条测试把同名的顺序钉在 id 的字母序上。
#[tokio::test]
async fn games_with_the_same_name_still_have_one_order() {
    let mut config = Config::default();
    for id in ["zzz", "aaa", "mmm"] {
        config.games.insert(
            id.into(),
            crate::config::GameConfig {
                cloud_id: None,
                game_dir_mount: None,
                exe_mount: None,
                exe_fingerprint: None,
                cloud_dir: None,
                cloud_rejected: Vec::new(),
                sync_enabled: true,
                cloud_conclusion: None,
                name: "同名".into(),
                game_dir: "/g".into(),
                exe_path: "/g/game.exe".into(),
                launch_args: Vec::new(),
                save_paths: Vec::new(),
                wine_prefix: None,
                wine_runtime: None,
                custom_launcher: None,
                custom_launcher_enabled: false,
                auto_watch: false,
                direct_launch: false,
                process_name: None,
                scale_profile: crate::config::ScaleProfile::default_for(),
                created_at: chrono::Utc::now(),
            },
        );
    }

    let reply = Daemon::new(config)
        .handle_request(r#"{"jsonrpc":"2.0","id":1,"method":"game.list"}"#)
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    let ids: Vec<&str> = value["result"]["games"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["aaa", "mmm", "zzz"]);
}

#[tokio::test]
async fn status_reports_no_sessions_initially() {
    let reply = daemon()
        .handle_request(r#"{"jsonrpc":"2.0","id":1,"method":"daemon.status"}"#)
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(value["result"]["running"], true);
    assert_eq!(
        value["result"]["protocol_revision"],
        crate::rpc::PROTOCOL_REVISION
    );
    assert_eq!(value["result"]["sessions"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn status_on_unknown_session_lists_nothing_new() {
    // `scale.get_status` for a dead session must fail loudly instead of
    // reporting stale data from a cached copy.
    let reply = daemon()
            .handle_request(
                r#"{"jsonrpc":"2.0","id":1,"method":"scale.get_status","params":{"session_id":"ghost"}}"#,
            )
            .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("找不到会话")
    );
}

/// 同一条规矩用在游戏上：`GameConfig` 的每个键，`GamePatch` 要么收得下、要么在例外
/// 清单里**写明为什么**。
///
/// 和 `sync_rpc::tests` 里那条是一对（那边是 `[sync]`）。为什么要这样测：`GamePatch`
/// 也是按字段合并的，而 `deny_unknown_fields` 让"缺字段"从静默变成报错 —— 界面新加
/// 一项而这里没跟上时，这条会红。
///
/// ⚠ 它管不了"字段收了、应用那一步忘了写"那种：那得看值有没有真的变（游戏那边由
/// `tests/ipc_e2e` 的 `library_entries_are_managed_over_ipc` 覆盖，`[sync]` 那边是
/// `every_sync_setting_can_actually_be_changed`）。
///
/// 例外只有三个，都是故意的：
///   * `created_at` —— daemon 建游戏时自己写的时间戳，没有"让客户端改创建时间"这回事；
///   * `scale_profile` —— patch 里叫 `profile`（那个键只改缩放档案）；
///   * `cloud_id` / `cloud_dir` —— 云端身份与它的落点，由 daemon 在**第一次上传**时
///     定下来，之后粘住。它们不该由客户端随手写：那等于把"两款游戏对不对得上""版本
///     放进哪个目录"交给手滑（将来配对要走专门的 RPC）；
///   * `exe_fingerprint` —— 由 daemon 拿 exe 现算（添加时算、缺了补齐）。让客户端写
///     等于允许伪造"这就是同一款"的提议，而这个提议正是自动绑定的依据；
///   * `cloud_rejected` —— 用户点过「不是同一款」的账，由配对的 RPC 记（`sync.reject`），
///     客户端直接写它等于绕过那条路。
#[test]
fn every_game_config_key_is_either_patchable_or_a_known_exception() {
    const EXCEPTIONS: [&str; 7] = [
        "created_at",
        "scale_profile",
        "cloud_id",
        "cloud_dir",
        "cloud_rejected",
        "exe_fingerprint",
        // 「配对结论」不是界面直接编辑的：它由启动前自检/`sync.resolve` 写
        // （`ok:<目标签名>` / `off:<目标签名>`，见 `sync::signature`）。
        "cloud_conclusion",
    ];
    /// config 与 patch 里名字不一样的那几个：`(config 里的, patch 里的)`。
    const RENAMED: [(&str, &str); 1] = [("scale_profile", "profile")];

    let config = serde_json::to_value(crate::config::GameConfig {
        cloud_id: None,
        game_dir_mount: None,
        exe_mount: None,
        exe_fingerprint: None,
        cloud_dir: None,
        cloud_rejected: Vec::new(),
        sync_enabled: true,
        cloud_conclusion: None,
        name: "x".into(),
        game_dir: "/g".into(),
        exe_path: "/g/x.exe".into(),
        launch_args: Vec::new(),
        save_paths: Vec::new(),
        wine_prefix: None,
        wine_runtime: None,
        custom_launcher: None,
        custom_launcher_enabled: false,
        auto_watch: false,
        direct_launch: false,
        process_name: None,
        scale_profile: crate::config::ScaleProfile::default_for(),
        created_at: chrono::Utc::now(),
    })
    .unwrap();

    for (key, sample) in config.as_object().expect("GameConfig 该是个表") {
        if EXCEPTIONS.contains(&key.as_str()) {
            continue;
        }
        let name = RENAMED
            .iter()
            .find(|(from, _)| from == key)
            .map_or(key.as_str(), |(_, to)| *to);
        let mut body = serde_json::Map::new();
        body.insert(name.to_string(), sample.clone());
        serde_json::from_value::<protocol::GamePatch>(Value::Object(body)).unwrap_or_else(|e| {
            panic!("daemon 收不下 GameConfig 的 `{key}`（patch 里叫 `{name}`）：{e}")
        });
    }
}

/// daemon 改一笔配置之前必须**先看一眼磁盘**:`kotori add` 在没有 daemon 时会
/// 直接往这个文件里写(BUG-16),拿内存里那份旧配置整份覆盖的话,刚加进去的游戏
/// 就被悄悄抹掉了。
#[tokio::test]
async fn a_write_rereads_the_file_so_a_cli_add_is_not_overwritten() {
    let dir = crate::config::test_scratch("daemon-reread");
    let path = dir.join("config.toml");
    let config: Config = toml::from_str(
        r#"
[games.probe]
name = "探针"
exe_path = "/games/probe/game.exe"
"#,
    )
    .unwrap();
    crate::config::save_to(&path, &config).unwrap();
    let daemon = Daemon::new(config).with_config_path(path.clone());

    // "另一个进程"往文件里加了一款:只动磁盘,daemon 内存里没有它。
    let mut on_disk = crate::config::load_from(&path).unwrap();
    let extra: Config = toml::from_str(
        r#"
[games.cli-added]
name = "命令行加的"
exe_path = "/games/cli/game.exe"
"#,
    )
    .unwrap();
    on_disk.games.extend(extra.games);
    crate::config::save_to(&path, &on_disk).unwrap();

    let reply = daemon
        .handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"game.update","params":{"id":"probe","name":"改过名"}}"#,
        )
        .await;
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(value.get("error").is_none(), "{value}");

    let after = crate::config::load_from(&path).unwrap();
    assert!(
        after.games.contains_key("cli-added"),
        "daemon 把 CLI 加的那一款覆盖掉了:{after:?}"
    );
    assert_eq!(after.games["probe"].name, "改过名", "自己那一笔也得落下去");
    let _ = std::fs::remove_dir_all(&dir);
}
