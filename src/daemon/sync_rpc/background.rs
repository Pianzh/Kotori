//! 一轮后台扫描共享严格读取的索引；每款独立对账，只有明确的单边更新才提交。

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::{CHECK_TIMEOUT, Daemon, Runner};
use crate::config::{GameConfig, SyncConfig};
use crate::daemon::background_sync::{Issue, Policy};
use crate::daemon::index_download::{ReadError, ReadMode};
use crate::scale::ScaleEngine;
use crate::sync::archive;
use crate::sync::baseline::{self, Baseline};
use crate::sync::decision::{self, CloudState, Decision, LocalState};
use crate::sync::index::{CloudIndex, IndexGame};
use crate::sync::root_scope::RootScope;
use crate::sync::signature::{self, Conclusion};
use crate::sync::{self, SaveTarget};

pub(super) mod transfer;

pub(super) struct ScanGame {
    id: String,
    game: GameConfig,
    targets: Vec<SaveTarget>,
}

pub(super) type Problem = (&'static str, String);

fn uncertain(detail: impl Into<String>) -> Problem {
    ("uncertain", detail.into())
}

fn failed(detail: impl Into<String>) -> Problem {
    ("failed", detail.into())
}

fn participates(game: &GameConfig) -> bool {
    game.sync_enabled && !game.save_paths.is_empty()
}

fn policy(settings: &SyncConfig) -> Policy {
    Policy {
        enabled: settings.enabled && settings.background_auto_sync,
        signature: signature::of(settings),
    }
}

impl Daemon {
    pub(in crate::daemon) async fn background_policy(&self) -> Policy {
        policy(&self.config.read().await.sync)
    }

    pub(in crate::daemon) async fn rpc_sync_background_start(&self) -> Result<Value, String> {
        let generation = {
            let config = self.config.read().await;
            let policy = policy(&config.sync);
            if !policy.enabled {
                return Ok(json!({ "queued": false }));
            }
            let ids: BTreeSet<_> = config
                .games
                .iter()
                .filter(|(_, game)| participates(game))
                .map(|(id, _)| id.clone())
                .collect();
            self.background_sync.start(policy, ids)
        };
        if let Some(generation) = generation {
            let daemon = self.clone_shares();
            tokio::spawn(async move { daemon.run_background_scan(generation).await });
        }
        Ok(json!({ "queued": generation.is_some() }))
    }

    pub(in crate::daemon) async fn rpc_sync_background_focus(
        &self,
        id: &str,
    ) -> Result<Value, String> {
        let config = self.config.read().await;
        let game = config
            .games
            .get(id)
            .ok_or_else(|| format!("配置中找不到游戏: {id}"))?;
        let prioritized = policy(&config.sync).enabled && participates(game);
        if prioritized {
            self.background_sync.focus(id);
        }
        Ok(json!({ "prioritized": prioritized }))
    }

    async fn run_background_scan(&self, generation: u64) {
        let mut scan = None;
        let mut epoch = None;
        // 给打开时紧随 start 到达的 focus 和用户点击留一个调度窗口。
        tokio::task::yield_now().await;
        loop {
            let (_gate, mut foreground) = self.background_sync.background().await;
            let _target = self.background_sync.target.read().await;
            let Some(id) = self.background_sync.next(generation) else {
                return;
            };
            let current_epoch = foreground.borrow().epoch;
            if epoch != Some(current_epoch) {
                // 前台可能改过配对、目标或云版本；提交不得再依据前台之前的索引。
                scan = None;
                epoch = Some(current_epoch);
            }
            let settings = self.config.read().await.sync.clone();
            let active_policy = policy(&settings);
            if !active_policy.enabled {
                self.background_sync.update_policy(&active_policy);
                return;
            }
            if scan.is_none() {
                let result = tokio::select! {
                    biased;
                    _ = foreground.changed() => continue,
                    result = self.read_background_index(&settings) => result,
                };
                if let Err(ReadError::WaitUntil(deadline)) = result {
                    drop(_target);
                    drop(_gate);
                    tokio::time::sleep_until(deadline).await;
                    continue;
                }
                scan = Some(result.map_err(|error| failed(format!("读取云端索引失败：{error}"))));
            }
            // 刚才联网期间，选中的款可能变了。
            let mut focus = self.background_sync.watch_focus();
            let id = self.background_sync.next(generation).unwrap_or(id);
            if foreground.has_changed().unwrap_or(true) {
                continue;
            }
            let (game, targets) = {
                let config = self.config.read().await;
                match config.games.get(&id).filter(|game| participates(game)) {
                    Some(game) => {
                        let duplicate = game.cloud_id.as_ref().is_some_and(|cloud_id| {
                            config.games.iter().any(|(other_id, other)| {
                                other_id != &id && other.cloud_id.as_ref() == Some(cloud_id)
                            })
                        });
                        let targets = if duplicate {
                            Err("多个本机档案绑定了同一个云端身份，后台已跳过".into())
                        } else {
                            sync::targets(game, &config)
                        };
                        (game.clone(), targets)
                    }
                    None => {
                        self.background_sync.complete(generation, &id, None);
                        continue;
                    }
                }
            };
            let result = match scan.as_mut().unwrap() {
                Err(problem) => Err(problem.clone()),
                Ok((runner, index)) => match targets {
                    Err(error) => Err(uncertain(error)),
                    Ok(targets) => {
                        let game = ScanGame {
                            id: id.clone(),
                            game: game.clone(),
                            targets,
                        };
                        let prepared = tokio::select! {
                            biased;
                            _ = foreground.changed() => continue,
                            _ = focus.changed() => continue,
                            result = self.prepare_background(&game, runner, index, &settings) => result,
                        };
                        if foreground.has_changed().unwrap_or(true) {
                            continue;
                        }
                        if self.background_sync.next(generation).as_deref() != Some(id.as_str()) {
                            continue;
                        }
                        match prepared {
                            Ok(prepared) => {
                                self.commit_background(&game, runner, index, &settings, prepared)
                                    .await
                            }
                            Err(problem) => Err(problem),
                        }
                    }
                },
            };
            let issue = result.err().map(|(kind, detail)| {
                tracing::info!(game_id = %id, "后台同步跳过或失败（{kind}）：{detail}");
                Issue {
                    id: id.clone(),
                    name: game.name,
                    kind,
                    detail,
                }
            });
            self.background_sync.complete(generation, &id, issue);
        }
    }

    async fn read_background_index(
        &self,
        settings: &SyncConfig,
    ) -> Result<(Runner, Option<CloudIndex>), ReadError> {
        let index = self.strict_index(settings, ReadMode::Automatic).await?;
        let runner = self.sync_runner(settings).map_err(ReadError::Failed)?;
        Ok((runner, index.index.clone()))
    }

    async fn background_idle(&self, game: &ScanGame) -> Result<(), Problem> {
        if self
            .engine
            .list_sessions()
            .await
            .iter()
            .any(|session| session.game_id.as_deref() == Some(game.id.as_str()))
        {
            return Err(("running", "游戏正在运行，已跳过".into()));
        }
        // 外部启动也要防；仅使用配置中的进程名，不读取 exe 或检查安装目录。
        let mut names = BTreeSet::new();
        if let Some(name) = game.game.watch_name() {
            names.insert(name);
        }
        let exe = game
            .game
            .exe_mount
            .as_ref()
            .map_or(game.game.exe_path.as_path(), |p| &p.relative);
        if let Some(name) = exe.file_name() {
            names.insert(name.to_string_lossy().into_owned());
        }
        if names.is_empty() {
            return Err(uncertain("没有可用于检查运行状态的进程名"));
        }
        let processes = tokio::task::spawn_blocking(crate::process::snapshot)
            .await
            .map_err(|error| uncertain(format!("读取进程列表失败：{error}")))?
            .map_err(|error| uncertain(format!("读取进程列表失败：{error}")))?;
        if processes
            .iter()
            .any(|process| names.iter().any(|name| process.matches(name)))
        {
            return Err(("running", "发现同名游戏进程，已跳过".into()));
        }
        Ok(())
    }
}

fn cloud_entry<'a>(
    game: &ScanGame,
    settings: &SyncConfig,
    index: Option<&'a CloudIndex>,
) -> Result<&'a IndexGame, Problem> {
    let Some(cloud_id) = game.game.cloud_id.as_deref().filter(|id| !id.is_empty()) else {
        return Err(uncertain("尚未绑定云端存档，后台不创建首版"));
    };
    let conclusion = game.game.cloud_conclusion.as_deref();
    // 旧版手动上传只写身份与落点，无结论时还要核验包及当前目标里的基线。
    if conclusion.is_some()
        && !matches!(
            conclusion.and_then(Conclusion::parse),
            Some(Conclusion::Confirmed(bound)) if Some(bound) == signature::of(settings).as_deref()
        )
    {
        return Err(uncertain("尚未确认当前云目标上的配对"));
    }
    let cloud_key = game.game.cloud_dir.as_deref().unwrap_or(&game.id);
    let Some(index) = index else {
        return Err(uncertain("云端没有索引，后台不创建首版"));
    };
    let mut entries = index.games.iter().filter(|entry| {
        !entry.gone && (entry.identity.cloud_id == cloud_id || entry.cloud_key == cloud_key)
    });
    let Some(entry) = entries.next() else {
        return Err(uncertain("索引中没有绑定的云端存档，后台不创建首版"));
    };
    if entry.identity.cloud_id != cloud_id
        || entry.cloud_key != cloud_key
        || entries.next().is_some()
    {
        return Err(uncertain("云端存档绑定或落点不一致"));
    }
    Ok(entry)
}

fn known_version(entry: &IndexGame) -> Result<(&str, &str), Problem> {
    let stamp = entry
        .latest
        .as_deref()
        .filter(|stamp| sync::is_snapshot(stamp))
        .ok_or_else(|| uncertain("没有可确认的云端版本，后台不创建首版"))?;
    let digest = entry
        .latest_digest
        .as_deref()
        .filter(|digest| {
            digest.len() == archive::DIGEST_HEX_LEN && digest.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .ok_or_else(|| uncertain("云端版本缺少可校验的内容值"))?;
    Ok((stamp, digest))
}

async fn local_digest(targets: &[SaveTarget]) -> Result<String, Problem> {
    let targets = targets.to_vec();
    tokio::task::spawn_blocking(move || {
        check_directories(&targets)?;
        let digest = archive::local_digest(&targets).map_err(uncertain)?;
        check_directories(&targets)?;
        Ok(digest)
    })
    .await
    .map_err(|error| uncertain(format!("计算本机存档内容值失败：{error}")))?
}

fn check_directories(targets: &[SaveTarget]) -> Result<(), Problem> {
    let mut roots = Vec::with_capacity(targets.len());
    for target in targets {
        match std::fs::metadata(&target.local) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(uncertain(format!(
                    "存档位置不是目录：{}",
                    target.local.display()
                )));
            }
            Err(error) => {
                return Err(uncertain(format!(
                    "存档目录不可读：{}（{error}）",
                    target.local.display()
                )));
            }
        }
        let root = target.local.canonicalize().map_err(|error| {
            uncertain(format!(
                "无法确定存档目录 {} 的实际位置：{error}",
                target.local.display()
            ))
        })?;
        if roots
            .iter()
            .any(|other: &std::path::PathBuf| root.starts_with(other) || other.starts_with(&root))
        {
            return Err(uncertain("本机存档目录互相重叠，后台已跳过"));
        }
        roots.push(root);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Matched,
    Pull,
    RestoreEmpty,
    Upload,
}

fn decide(local: &str, old: Option<&Baseline>, remote: &str) -> Result<Action, Problem> {
    if local == remote {
        return Ok(Action::Matched);
    }
    let Some(old) = old else {
        return Err(("conflict", "本机与云端内容不同，且没有共同基线".into()));
    };
    if local == old.digest {
        Ok(Action::Pull)
    } else if remote == old.digest {
        Ok(Action::Upload)
    } else {
        Err(("conflict", "本机与云端均偏离基线，需要手动处理".into()))
    }
}

fn scoped_action(
    local: &str,
    local_scope: Option<&RootScope>,
    old: Option<&Baseline>,
    stamp: &str,
    remote: &str,
    remote_scope: Option<&RootScope>,
) -> Result<Action, Problem> {
    if local_scope.is_none()
        && remote_scope.is_none()
        && old.is_none_or(|old| old.save_paths.is_none())
    {
        return decide(local, old, remote);
    }
    match decision::decide_scoped(
        &LocalState {
            mtime_ms: 0,
            digest: Some(local),
        },
        local_scope,
        old,
        &CloudState::Known {
            stamp,
            digest: Some(remote),
        },
        remote_scope,
    ) {
        Decision::Nothing | Decision::AdoptBaseline { .. } => Ok(Action::Matched),
        Decision::Pull { .. } => Ok(Action::Pull),
        Decision::UploadLater => Ok(Action::Upload),
        Decision::NoSync { reason } => Err(uncertain(reason)),
        _ => Err((
            "conflict",
            "本机与云端存档内容或白名单冲突，需要手动处理".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_changed_side_can_trigger_a_transfer() {
        let old = Baseline::new("20261129T000000Z", "common", i64::MAX);
        assert_eq!(decide("common", Some(&old), "other"), Ok(Action::Pull));
        assert_eq!(decide("other", Some(&old), "common"), Ok(Action::Upload));
        assert_eq!(decide("same", None, "same"), Ok(Action::Matched));
        assert_eq!(decide("same", Some(&old), "same"), Ok(Action::Matched));
        assert_eq!(
            decide("local", Some(&old), "remote").unwrap_err().0,
            "conflict"
        );
        assert_eq!(decide("local", None, "remote").unwrap_err().0, "conflict");
    }

    #[test]
    fn no_usable_published_version_cannot_authorize_an_upload() {
        let mut entry =
            IndexGame::from_identity("demo", sync::cloud::GameIdentity::new("id", "Demo"));
        assert!(known_version(&entry).is_err());
        entry.latest = Some("20261129T000000Z".into());
        assert!(known_version(&entry).is_err());
        entry.latest_digest = Some("0".repeat(archive::DIGEST_HEX_LEN));
        assert!(known_version(&entry).is_ok());
    }

    #[tokio::test]
    async fn disabled_background_does_not_queue_or_prioritize_a_participating_game() {
        use super::super::tests::{call, demo_config};

        let mut config = demo_config();
        config.sync.background_auto_sync = false;
        let daemon = Daemon::with_keyring(config, crate::secrets::Keyring::memory());
        let start = call(&daemon, "sync.background_start", "").await;
        assert_eq!(start["result"]["queued"], false, "{start}");
        let focus = call(&daemon, "sync.background_focus", r#"{"id":"demo"}"#).await;
        assert_eq!(focus["result"]["prioritized"], false, "{focus}");
        let bad = call(&daemon, "sync.background_focus", "{}").await;
        assert_eq!(bad["error"]["code"], -32602);
        assert_eq!(daemon.background_sync.status()["running"], false);
    }
}
