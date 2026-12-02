//! 写入口:新建一条档案与按字段改一条档案。daemon 是配置的唯一写者,这两个 RPC 是
//! UI 落盘的唯一两条路(扫描那条在 [`super::game_rpc`] 的 `game.add` 里)。

use serde_json::{Value, json};

use super::protocol::{GamePatch, NewGame};
use super::*;

/// 游戏名的上限（按字符）。名字会变成 id，再变成云端路径的一段 —— 见 `rpc_game_create`。
const MAX_GAME_NAME_CHARS: usize = 128;

fn launcher_path(path: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    path.filter(|path| !path.as_os_str().is_empty())
        .map(|path| {
            if !path.is_file() {
                return Err(format!("自定义启动文件不存在：{}", path.display()));
            }
            std::path::absolute(path)
                .map_err(|error| format!("无法解析自定义启动文件路径：{error}"))
        })
        .transpose()
}

fn validate_root_save_patch(
    stored: &[crate::config::SavePath],
    incoming: &[crate::config::SavePath],
    expected: Option<&[crate::config::RootSaveRule]>,
) -> Result<(), String> {
    use crate::config::SavePathKind::RootWhitelist;

    let mut has_root = false;
    for path in incoming {
        has_root |= path.root_rules()?.is_some();
    }
    if has_root && incoming.len() != 1 {
        return Err("根目录白名单必须是唯一的存档位置。".into());
    }
    let existing = stored.iter().find(|path| path.kind == RootWhitelist);
    match (existing, expected) {
        (None, None) => Ok(()),
        (Some(path), Some(rules))
            if path.root_rules()? == Some(crate::config::normalize_root_save_rules(rules)?) =>
        {
            Ok(())
        }
        _ => Err(
            "当前根目录白名单已变化，或客户端不支持编辑白名单。请用新版客户端重新打开游戏设置。"
                .into(),
        ),
    }
}

impl Daemon {
    /// Create a library entry from explicit user input (the manual add path —
    /// no scanning heuristics involved).
    pub(super) async fn rpc_game_create(&self, new_game: NewGame) -> Result<Value, String> {
        let name = new_game.name.trim().to_string();
        if name.is_empty() {
            return Err("名称不能为空".to_string());
        }
        // ⚠ 名字会变成 id,而 id 会**原样**进云端路径(`games/<id>`)与桶里的对象名。
        // 一个 5000 字符的名字会直接顶穿 S3/rclone 单段上限,同步必失败,而且失败得很晚
        // (打包都做完了)。这里按**字符**数拦,与 UI 的 `chars().count()` 同一把尺子。
        if name.chars().count() > MAX_GAME_NAME_CHARS {
            return Err(format!("名称太长（最多 {MAX_GAME_NAME_CHARS} 个字符）"));
        }
        // ⚠ 控制字符一律拒（BB-05）：名字会被原样抄进**每一条**与它相关的错误消息
        // （`可执行文件已经属于「…」`）、日志行与界面。一个 `\x07` 在终端里响铃、
        // 一个 `\x1b` 能吞掉后面半行、一个换行能把一条日志拆成两条 —— 这些都不是
        // 用户想要的"名字"，而是让排障材料失真的东西。制表符与换行也算：路径里能
        // 放它们，名字里没有任何理由要。
        if let Some(bad) = name.chars().find(|c| c.is_control()) {
            return Err(format!("名称里不能有控制字符（U+{:04X}）", u32::from(bad)));
        }
        for mount in [&new_game.game_dir_mount, &new_game.exe_mount]
            .into_iter()
            .flatten()
        {
            mount.validate()?;
        }
        // 带了挂载引用就**不要求路径此刻存在**:盘可能插在别的机器上、也可能还没插
        // (用户 2026-09-25:"大不了就是报错打不开,这是正常的")。没有引用时照旧要求
        // 它在 —— 否则一个拼错的路径会静悄悄建出一条永远打不开的档案。
        if new_game.exe_mount.is_none() && !new_game.exe_path.is_file() {
            return Err(format!("可执行文件不存在: {}", new_game.exe_path.display()));
        }

        let game_dir = match new_game.game_dir.clone() {
            Some(dir) if !dir.as_os_str().is_empty() => {
                if new_game.game_dir_mount.is_none() && !dir.is_dir() {
                    return Err(format!("游戏目录不存在: {}", dir.display()));
                }
                dir
            }
            // Default to where the exe lives.
            _ => new_game
                .exe_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
        };

        self.mutate_config(move |config| {
            config.wine.runtime(new_game.wine_runtime.as_deref())?;
            // ⚠ **同一个 exe 只许有一条档案**(用户 2026-09-20 改的主意:从前是
            // 「警告但不阻止」,他后来认定它会给云同步留下说不清的坑 —— 版本历史
            // 按档案分开存、两条档案观测同一个进程。"能保证不出问题"之前,挡住更省事)。
            if let Some(error) = crate::game::exe_conflict_error(config, &new_game.exe_path, None) {
                return Err(error);
            }
            // 同名冲突在 `generate_unique_game_id` 里已经用后缀解决了 —— 同一款游戏
            // 改名建两条是合法需求,报错只会把它挡在门外。id 在写锁内生成,两个并发
            // create 不会抢到同一个。
            let id = crate::game::generate_unique_game_id(config, &name);
            if id.is_empty() {
                return Err("这个名称无法生成合法的游戏 ID，请换一个".to_string());
            }
            // 用户"把路径交上来"的这一刻顺手捕获一次（用户 2026-09-25 定的：
            // **捕获只发生一次**，就绑在这个动作上）；他自己填了引用就以他填的为准。
            let table = crate::mount::MountTable::read();
            let game_dir_mount = new_game
                .game_dir_mount
                .clone()
                .or_else(|| table.infer(&game_dir));
            let exe_mount = new_game
                .exe_mount
                .clone()
                .or_else(|| table.infer(&new_game.exe_path));
            // 引用是唯一主存储：命中引用之后绝对路径就不参与了（只是个占位符）。
            let stored_dir = if game_dir_mount.is_some() {
                PathBuf::new()
            } else {
                game_dir.clone()
            };
            let stored_exe = if exe_mount.is_some() {
                PathBuf::new()
            } else {
                new_game.exe_path.clone()
            };
            let game = crate::config::GameConfig {
                cloud_id: None,
                game_dir_mount,
                exe_mount,
                // 指纹与 `game::game_entry`（扫描那条路）同一个算法：见
                // `sync::fingerprint`。读不到（盘不在）就是 `None`，等配对扫描
                // 或者第一次上传时再补（`fill_fingerprints`）。
                exe_fingerprint: crate::sync::fingerprint::of_file(&new_game.exe_path),
                cloud_dir: None,
                cloud_rejected: Vec::new(),
                sync_enabled: true,
                cloud_conclusion: None,
                name: name.clone(),
                game_dir: stored_dir,
                exe_path: stored_exe,
                launch_args: Vec::new(),
                save_paths: Vec::new(),
                wine_prefix: None,
                wine_runtime: new_game.wine_runtime,
                custom_launcher: launcher_path(new_game.custom_launcher)?,
                custom_launcher_enabled: new_game.custom_launcher_enabled,
                // 默认开着自动追踪:用户自己起来的那一局也不漏(见 `GameConfig::auto_watch`)。
                auto_watch: true,
                direct_launch: false,
                process_name: None,
                scale_profile: crate::config::ScaleProfile::default_for(),
                created_at: chrono::Utc::now(),
            };
            if game.custom_launcher_enabled {
                let exe = game.resolved_exe_with(&table)?;
                game.validate_custom_launcher(&exe)?;
            }
            config.games.insert(id.clone(), game);
            tracing::info!("game.create: {id}");
            Ok(json!({ "id": id, "name": name }))
        })
        .await
    }

    /// Patch the mutable fields of a game. This is the only way a client
    /// persists game settings (the daemon is the single writer of the config).
    pub(super) async fn rpc_game_update(
        &self,
        id: &str,
        mut patch: GamePatch,
    ) -> Result<Value, String> {
        self.mutate_config(|config| {
            // Save paths are validated by resolving them, which needs an
            // immutable view of the game *and* the config; take that before
            // mutating anything.
            if let Some(save_paths) = &mut patch.save_paths {
                let snapshot = config
                    .games
                    .get(id)
                    .cloned()
                    .ok_or_else(|| format!("配置中找不到游戏: {id}"))?;
                let mut candidate = snapshot;
                validate_root_save_patch(
                    &candidate.save_paths,
                    save_paths,
                    patch.expected_root_rules.as_deref(),
                )?;
                candidate.reconcile_save_paths(save_paths);
                if let Some(dir) = &patch.game_dir {
                    candidate.game_dir = dir.clone();
                    if !dir.as_os_str().is_empty() {
                        candidate.game_dir_mount = None;
                    }
                }
                // 同一包里显式给的引用也要在快照上生效，否则"只改引用、不改路径"
                // 那一次会拿旧引用去解析存档位置。
                if let Some(mount) = &patch.game_dir_mount {
                    candidate.game_dir_mount = mount.clone();
                    if mount.is_some() {
                        candidate.game_dir.clear();
                    }
                }
                // 无单独的游戏目录时，存档位置以这次更新的 exe 所在目录为准。
                if let Some(exe) = &patch.exe_path {
                    candidate.exe_path = exe.clone();
                    candidate.exe_mount = None;
                }
                if let Some(mount) = &patch.exe_mount {
                    candidate.exe_mount = mount.clone();
                    if mount.is_some() {
                        candidate.exe_path.clear();
                    }
                }
                // 有挂载引用时按它解析：盘没挂载就明确报错，而不是用一个假目录骗过验证。
                let game_dir = candidate.resolved_game_dir()?;
                if let [save] = save_paths.as_slice()
                    && let Some(rules) = save.root_rules()?
                {
                    for rule in rules {
                        crate::sync::root_whitelist::check_root_save_rule_path(&game_dir, &rule)?;
                    }
                } else {
                    let (root, _) = crate::wine::SaveRoot::for_platform(&candidate, config);
                    for save in save_paths {
                        if save.mount.is_none() {
                            crate::wine::resolve_save_path(&root, &game_dir, save)?;
                        }
                    }
                }
            }

            // ⚠ **一个 exe 只许有一条档案**（用户 2026-09-20 定的规矩；`game.create` 那道
            // 硬拒绝的同一条）：**换 exe 这条路也要挡一次** —— 两条档案指着同一个文件，云端
            // 的版本历史会分家、观测同一个进程时分不清谁在跑。`Some(id)` 把自己排除掉，
            // "路径没变"的那次更新照旧合法（指纹还会重算）。
            //
            // 引用优先于路径（与下面"同一包里两者都给时，引用赢"的口径一致）；引用此刻
            // 解析不出来（盘不在）就不拦 —— 那种情况下指纹也只会记成"还不知道"，没有
            // 认错人的风险。id 不存在时不在这儿抢跑，交给下面那句报"找不到游戏"。
            let claimed = patch
                .exe_mount
                .clone()
                .flatten()
                .and_then(|mount| mount.resolve().ok())
                .or_else(|| {
                    patch
                        .exe_path
                        .clone()
                        .filter(|path| !path.as_os_str().is_empty())
                });
            if config.games.contains_key(id)
                && let Some(exe) = claimed
                && let Some(error) = crate::game::exe_conflict_error(config, &exe, Some(id))
            {
                return Err(error);
            }

            if let Some(runtime) = &patch.wine_runtime {
                config.wine.runtime(runtime.as_deref())?;
            }
            let game = config
                .games
                .get_mut(id)
                .ok_or_else(|| format!("配置中找不到游戏: {id}"))?;

            if let Some(name) = &patch.name {
                if name.trim().is_empty() {
                    return Err("名称不能为空".to_string());
                }
                // 与 `game.create` 同一把尺子（BB-05）：改名的入口不许绕过控制字符
                // 与长度那一关 —— 名字会变成 id、进云端路径，两个入口两套标准正是
                // 审计反复指出的毛病。
                if name.chars().count() > MAX_GAME_NAME_CHARS {
                    return Err(format!("名称太长（最多 {MAX_GAME_NAME_CHARS} 个字符）"));
                }
                if let Some(bad) = name.chars().find(|c| c.is_control()) {
                    return Err(format!("名称里不能有控制字符（U+{:04X}）", u32::from(bad)));
                }
                game.name = name.clone();
            }

            // ⚠ 下面这一族的口径（用户 2026-09-25 定）：**引用是唯一主存储**，命中
            // 引用之后绝对路径就清空（它只是个占位符，绝不拿去解析）；而**自动捕获
            // 只发生在"用户把路径交上来"的这一刻** —— 改了路径就顺手识别一次盘，
            // 用户清空过的引用不会被后台重新填回来（见 `Daemon::run` 里的注释）。
            //
            // `has_reference` = 这一栏里**真的给了一个引用**：那种情况下路径不必存在，
            // 用户说什么就是什么。`stated` = 用户对这一栏**表过态**（给了引用，或者用
            // `null` 明说"不用了"）—— 表过态就不再自动捕获，否则用户亲手清掉的引用会
            // 在同一笔保存里被重新填回来。

            if let Some(dir) = &patch.game_dir {
                let stated = patch.game_dir_mount.is_some();
                let has_reference = matches!(patch.game_dir_mount, Some(Some(_)));
                if dir.as_os_str().is_empty() && !has_reference && game.game_dir_mount.is_none() {
                    return Err("游戏目录和挂载引用至少需要填写一项".into());
                }
                if !dir.as_os_str().is_empty() && !has_reference && !dir.is_dir() {
                    return Err(format!("游戏目录不存在: {}", dir.display()));
                }
                game.game_dir = dir.clone();
                if !dir.as_os_str().is_empty() {
                    game.game_dir_mount = None;
                    if !stated {
                        game.game_dir_mount = crate::mount::MountTable::read().infer(dir);
                    }
                    if game.game_dir_mount.is_some() {
                        game.game_dir = PathBuf::new();
                    }
                }
            }

            if let Some(exe) = &patch.exe_path {
                let stated = patch.exe_mount.is_some();
                let has_reference = matches!(patch.exe_mount, Some(Some(_)));
                if !exe.is_file() && !has_reference {
                    return Err(format!("可执行文件不存在: {}", exe.display()));
                }
                // exe 是这一款要跑的那个可执行文件 —— 指纹的三个时刻之一，**每次用户
                // 交上来都重算**（路径没变也要算：就地换了版本、打了补丁都该认出来）。
                // 算不出就如实记成"还不知道"，**不留上一次的答案** —— 一个过期的指纹
                // 会把这一款绑到别的云端身份上，那是唯一不可逆的错误。
                //
                // `cloud_id` / `cloud_dir` 一个字都不动：身份是"这一款在云端是谁"，
                // 粘住的，只有用户能改（配对界面）。换了版本也还是同一款游戏。
                game.exe_fingerprint = crate::sync::fingerprint::of_file(exe);
                game.exe_path = exe.clone();
                game.exe_mount = None;
                if !stated {
                    game.exe_mount = crate::mount::MountTable::read().infer(exe);
                }
                if game.exe_mount.is_some() {
                    game.exe_path = PathBuf::new();
                }
            }

            // 显式给的引用放在路径之后：同一包里两者都给时，引用赢（用户就是那么填的）。
            if let Some(mount) = &patch.game_dir_mount {
                match mount {
                    Some(mount) => {
                        mount.validate()?;
                        game.game_dir_mount = Some(mount.clone());
                        game.game_dir = PathBuf::new();
                    }
                    None => game.game_dir_mount = None,
                }
            }

            if let Some(mount) = &patch.exe_mount {
                match mount {
                    Some(mount) => {
                        mount.validate()?;
                        game.exe_mount = Some(mount.clone());
                        game.exe_path = PathBuf::new();
                        // 盘此刻在的话顺手把指纹补上；不在就如实记成"还不知道"。
                        game.exe_fingerprint = mount
                            .resolve()
                            .ok()
                            .and_then(|exe| crate::sync::fingerprint::of_file(&exe));
                    }
                    None => game.exe_mount = None,
                }
            }

            if let Some(args) = &patch.launch_args {
                game.launch_args = args.clone();
            }

            if let Some(save_paths) = &patch.save_paths {
                game.save_paths = save_paths.clone();
            }

            // `null` clears an optional field; an absent key leaves it alone.
            if let Some(prefix) = &patch.wine_prefix {
                game.wine_prefix = prefix.clone();
            }
            if let Some(runtime) = patch.wine_runtime {
                game.wine_runtime = runtime;
            }
            let changes_launcher_inputs = patch.custom_launcher.is_some()
                || patch.custom_launcher_enabled.is_some()
                || patch.exe_path.is_some()
                || patch.exe_mount.is_some();
            if let Some(path) = patch.custom_launcher {
                game.custom_launcher = launcher_path(path)?;
            }
            if let Some(enabled) = patch.custom_launcher_enabled {
                game.custom_launcher_enabled = enabled;
            }
            if game.custom_launcher_enabled && changes_launcher_inputs {
                let exe = game.resolved_exe()?;
                game.validate_custom_launcher(&exe)?;
            }
            if let Some(process_name) = &patch.process_name {
                game.process_name = process_name.clone().filter(|name| !name.trim().is_empty());
            }

            if let Some(auto_watch) = patch.auto_watch {
                game.auto_watch = auto_watch;
            }

            // 每款一个的云同步开关（见 `GameConfig::sync_enabled`）。
            if let Some(sync_enabled) = patch.sync_enabled {
                // ⚠ **开得起来的前提是有存档位置**（用户 2026-09-26 定的规则：身份是身份，
                // 路径是路径）。没有路径就没有东西可同步 —— 那条路上一次上传都不会发生，
                // 而"启动前那一问"也就不该为一个注定同步不了的东西弹出来。界面把开关置灰
                // （见 `ui::render::detail`），这里再兜一次：绕过界面也开不起来。
                if sync_enabled && game.save_paths.is_empty() {
                    return Err(format!(
                        "「{}」还没有配置存档位置，开不了云同步（先在「存档位置」里填好）",
                        game.name
                    ));
                }
                game.sync_enabled = sync_enabled;
                // **手动重新打开 = 重新开始**（用户 2026-09-24："之后我不论开关云同步都不会
                // 再次弹窗，这也是问题"）：把上次那份结论（已确认 / 已拒绝）清掉，下一次启动
                // 会重新自检 —— 指纹还认得出就静默认领，认不出才再问一次。
                if sync_enabled {
                    game.cloud_conclusion = None;
                }
            }

            if let Some(direct_launch) = patch.direct_launch {
                game.direct_launch = direct_launch;
            }

            if let Some(profile) = &patch.profile {
                let mut parsed = profile.clone();
                parsed.normalize();
                parsed.validate()?;
                game.scale_profile = parsed;
            }

            tracing::info!("game.update: {id}");
            Ok(json!({ "success": true }))
        })
        .await
    }
}
