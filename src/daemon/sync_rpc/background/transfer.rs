use super::*;
use crate::daemon::sync_rpc::scope::{ScopePull, ScopedVersion};
use crate::sync::cloud::PackIdentity;

pub(in crate::daemon::sync_rpc) mod empty_restore;
mod packages;
use packages::{UploadStaging, VerifiedVersion, prepare_upload, read_version};

pub(super) struct Prepared {
    action: Action,
    entry: IndexGame,
    local_digest: String,
    // 下载准备阶段可取消；成功交接至提交阶段后才写本机或云端。
    versions: Option<VerifiedVersions>,
    upload: Option<UploadStaging>,
    scope: Option<RootScope>,
}

struct VerifiedVersions {
    latest: VerifiedVersion,
    baseline: Option<VerifiedVersion>,
}

impl Daemon {
    pub(in crate::daemon::sync_rpc) async fn verify_scoped_version(
        &self,
        runner: &Runner,
        settings: &SyncConfig,
        (key, id): (&str, &str),
        version: ScopedVersion<'_>,
    ) -> Result<(), String> {
        check_cloud_latest(runner, key, version.stamp)
            .await
            .map_err(|(_, error)| error)?;
        let backend = self
            .background_backend(settings)
            .map_err(|(_, error)| error)?;
        let remote = read_version(&backend, key, id, version.stamp, version.digest)
            .await
            .map_err(|(_, error)| error)?;
        remote.matches_scope(version.scope)
    }

    pub(in crate::daemon::sync_rpc) async fn pull_scoped_version(
        &self,
        runner: &Runner,
        settings: &SyncConfig,
        (key, id): (&str, &str),
        version: &ScopedVersion<'_>,
        configured: &[SaveTarget],
        mode: ScopePull<'_>,
    ) -> Result<Vec<SaveTarget>, String> {
        check_cloud_latest(runner, key, version.stamp)
            .await
            .map_err(|(_, error)| error)?;
        let backend = self
            .background_backend(settings)
            .map_err(|(_, error)| error)?;
        let remote = read_version(&backend, key, id, version.stamp, version.digest)
            .await
            .map_err(|(_, error)| error)?;
        remote.matches_scope(version.scope)?;
        let scope = version.scope.ok_or("云端版本缺少根目录白名单")?;
        let targets = scope.restrict_targets(configured)?;
        match mode {
            ScopePull::Verify => {}
            ScopePull::Reconcile(old) => {
                let baseline = read_version(&backend, key, id, &old.stamp, &old.digest)
                    .await
                    .map_err(|(_, error)| error)?;
                baseline.matches_scope(old.save_paths.as_ref())?;
                baseline.matches_local(configured)?;
                check_cloud_latest(runner, key, version.stamp)
                    .await
                    .map_err(|(_, error)| error)?;
                remote.stage_apply(&targets, &baseline)?.apply()?;
            }
        }
        remote.matches_local(&targets)?;
        Ok(targets)
    }

    pub(super) async fn prepare_background(
        &self,
        game: &ScanGame,
        runner: &Runner,
        index: &Option<CloudIndex>,
        settings: &SyncConfig,
    ) -> Result<Prepared, Problem> {
        self.background_idle(game).await?;
        let entry = cloud_entry(game, settings, index.as_ref())?;
        let (stamp, cloud_digest) = known_version(entry)?;
        let targets = game.targets.clone();
        let local = tokio::task::spawn_blocking(move || archive::probe_local(&targets))
            .await
            .map_err(|error| uncertain(format!("检查本机存档失败：{error}")))?
            .map_err(uncertain)?;
        if local.empty {
            let version = self
                .prepare_empty_restore(
                    runner,
                    settings,
                    (&entry.cloud_key, &entry.identity.cloud_id),
                    ScopedVersion {
                        stamp,
                        digest: cloud_digest,
                        scope: entry.save_paths.as_ref(),
                    },
                    &game.targets,
                )
                .await?;
            return Ok(Prepared {
                action: Action::RestoreEmpty,
                entry: entry.clone(),
                local_digest: String::new(),
                versions: Some(VerifiedVersions {
                    latest: version,
                    baseline: None,
                }),
                upload: None,
                scope: None,
            });
        }
        let local_digest = local_digest(&game.targets).await?;
        let baseline = baseline::load(&game.id);
        let scope = RootScope::from_targets(&game.targets).map_err(uncertain)?;
        let cloud_scope = entry.save_paths.as_ref();
        let action = scoped_action(
            &local_digest,
            scope.as_ref(),
            baseline.as_ref(),
            stamp,
            cloud_digest,
            cloud_scope,
        )?;
        let key = &entry.cloud_key;
        let cloud_id = &entry.identity.cloud_id;
        check_cloud_latest(runner, key, stamp).await?;
        if action == Action::Matched
            && game.targets.len() == 1
            && baseline.as_ref().is_some_and(|old| {
                old.stamp == stamp
                    && old.digest == cloud_digest
                    && old.save_paths == entry.save_paths
            })
        {
            return Ok(Prepared {
                action,
                entry: entry.clone(),
                local_digest,
                versions: None,
                upload: None,
                scope,
            });
        }
        let backend = self.background_backend(settings)?;
        let version = read_version(&backend, key, cloud_id, stamp, cloud_digest).await?;
        version.matches_scope(cloud_scope).map_err(uncertain)?;
        let mut saved_baseline = None;
        if let Some(old) = &baseline
            && action != Action::Matched
        {
            if !sync::is_snapshot(&old.stamp) {
                return Err(uncertain("本机基线缺少可验证的云版本"));
            }
            if old.stamp == stamp {
                if old.digest != cloud_digest || old.save_paths != entry.save_paths {
                    return Err(uncertain("同一云版本的内容值与本机基线不一致"));
                }
                if old.save_paths == scope {
                    version
                        .matches_locations(&game.targets)
                        .map_err(uncertain)?;
                }
            } else {
                let old_version = read_version(&backend, key, cloud_id, &old.stamp, &old.digest)
                    .await
                    .map_err(|(_, error)| uncertain(format!("不能在当前目标验证基线：{error}")))?;
                old_version
                    .matches_scope(old.save_paths.as_ref())
                    .map_err(uncertain)?;
                saved_baseline = Some(old_version);
            }
        }
        let targets = game.targets.clone();
        let pull_targets = if action == Action::Pull {
            cloud_scope
                .map(|scope| scope.restrict_targets(&targets))
                .transpose()
                .map_err(uncertain)?
        } else {
            None
        };
        let entry = entry.clone();
        tokio::task::spawn_blocking(move || {
            let upload = match action {
                Action::Matched => {
                    version.matches_local(&targets).map_err(uncertain)?;
                    None
                }
                Action::Pull => {
                    let old = saved_baseline
                        .as_ref()
                        .ok_or_else(|| uncertain("没有可验证的旧基线"))?;
                    old.matches_local(&targets).map_err(uncertain)?;
                    version
                        .check_can_apply(pull_targets.as_deref().unwrap_or(&targets))
                        .map_err(uncertain)?;
                    None
                }
                Action::RestoreEmpty => unreachable!("空存档恢复已提前准备"),
                Action::Upload => {
                    if let Some(old) = &saved_baseline
                        && scope == entry.save_paths
                    {
                        old.matches_version(&version, &targets).map_err(uncertain)?;
                    }
                    Some(prepare_upload(&targets, &local_digest)?)
                }
            };
            Ok(Prepared {
                action,
                entry,
                local_digest,
                versions: Some(VerifiedVersions {
                    latest: version,
                    baseline: saved_baseline,
                }),
                upload,
                scope,
            })
        })
        .await
        .map_err(|error| failed(format!("准备后台同步失败：{error}")))?
    }

    pub(super) async fn commit_background(
        &self,
        game: &ScanGame,
        runner: &Runner,
        index: &mut Option<CloudIndex>,
        settings: &SyncConfig,
        prepared: Prepared,
    ) -> Result<(), Problem> {
        let entry = &prepared.entry;
        let (stamp, cloud_digest) = known_version(entry)?;
        match prepared.action {
            Action::RestoreEmpty => {
                let version = prepared.versions.expect("空存档恢复已校验云版本");
                check_cloud_latest(runner, &entry.cloud_key, stamp).await?;
                self.background_idle(game).await?;
                self.apply_empty_restore(
                    &game.id,
                    &game.targets,
                    None,
                    ScopedVersion {
                        stamp,
                        digest: cloud_digest,
                        scope: entry.save_paths.as_ref(),
                    },
                    version.latest,
                )
                .await
                .map_err(failed)?;
                self.sync.remember_note(
                    &game.id,
                    "后台同步",
                    true,
                    "本机没有存档文件，已取回云端存档",
                );
                Ok(())
            }
            Action::Matched => {
                self.background_idle(game).await?;
                if let Some(versions) = prepared.versions {
                    versions
                        .latest
                        .matches_local(&game.targets)
                        .map_err(uncertain)?;
                    self.save_background_baseline(
                        game,
                        &game.targets,
                        stamp,
                        cloud_digest,
                        "已是最新，无需传输",
                    )
                } else {
                    self.sync
                        .remember_note(&game.id, "后台同步", true, "已是最新，无需传输");
                    Ok(())
                }
            }
            Action::Pull => {
                let versions = prepared.versions.expect("准备阶段已下载待拉取的版本");
                let pull = versions.latest;
                check_cloud_latest(runner, &entry.cloud_key, stamp).await?;
                let baseline = versions.baseline.expect("拉取已验证旧基线");
                baseline.matches_local(&game.targets).map_err(uncertain)?;
                let restricted = entry
                    .save_paths
                    .as_ref()
                    .map(|scope| scope.restrict_targets(&game.targets))
                    .transpose()
                    .map_err(uncertain)?;
                let targets = restricted.as_deref().unwrap_or(&game.targets);
                self.background_idle(game).await?;
                let staged = pull.stage_apply(targets, &baseline).map_err(failed)?;
                self.background_idle(game).await?;
                staged.apply().map_err(failed)?;
                pull.matches_local(targets).map_err(failed)?;
                if let Some(scope) = &entry.save_paths {
                    self.adopt_remote_scope(&game.id, &game.targets, scope)
                        .await
                        .map_err(failed)?;
                }
                self.save_background_baseline(game, targets, stamp, cloud_digest, "已取回云端更新")
            }
            Action::Upload => {
                self.upload_background(game, runner, index, settings, prepared)
                    .await
            }
        }
    }

    fn save_background_baseline(
        &self,
        game: &ScanGame,
        targets: &[SaveTarget],
        stamp: &str,
        digest: &str,
        detail: &str,
    ) -> Result<(), Problem> {
        let mtime = archive::local_mtime_ms(targets).map_err(failed)?;
        let scope = RootScope::from_targets(targets).map_err(failed)?;
        baseline::save(
            &game.id,
            &Baseline::new(stamp, digest, mtime).with_scope(scope),
        )
        .map_err(|error| failed(format!("记录同步基线失败：{error}")))?;
        self.sync.digests.remember(&game.id, digest, mtime);
        self.sync.remember_note(&game.id, "后台同步", true, detail);
        Ok(())
    }

    async fn upload_background(
        &self,
        game: &ScanGame,
        runner: &Runner,
        index: &mut Option<CloudIndex>,
        settings: &SyncConfig,
        prepared: Prepared,
    ) -> Result<(), Problem> {
        let Prepared {
            mut entry,
            local_digest,
            upload,
            scope,
            ..
        } = prepared;
        let staged = upload.expect("上传已准备完整存档包");
        let expected_local = local_digest.as_str();
        let fingerprint = game
            .game
            .exe_fingerprint
            .clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| uncertain("没有已登记的可执行文件指纹，后台不上传"))?;
        let machine_id = self.machine_id().await.map_err(failed)?;
        let identity = PackIdentity {
            cloud_id: entry.identity.cloud_id.clone(),
            machine_id: Some(machine_id.clone()),
            fingerprint: Some(fingerprint),
            locations: game
                .targets
                .iter()
                .map(|target| target.key.clone())
                .collect(),
        };
        let (previous, _) = known_version(&entry)?;
        check_cloud_latest(runner, &entry.cloud_key, previous).await?;
        staged.matches_local(&game.targets)?;

        // 包先独立上传，发布索引之前不准清理旧版本。
        let backend = self.background_backend(settings)?;
        let uploaded = sync::version_stamp(chrono::Utc::now());
        if uploaded.as_str() <= previous {
            return Err(uncertain(
                "本机时钟不能生成比当前云版本更新的版本名，已跳过",
            ));
        }
        self.background_idle(game).await?;
        staged
            .send(
                &backend,
                &entry.cloud_key,
                &uploaded,
                &identity,
                expected_local,
            )
            .await?;
        let versions = cloud_versions(runner, &entry.cloud_key)
            .await
            .map_err(|(_, detail)| failed(format!("已上传，未发布索引：{detail}")))?;
        let Some(latest) = versions.last().filter(|version| version.name == uploaded) else {
            return Err(failed("上传的版本不再是云端最新版本，未发布索引"));
        };
        let older = versions
            .iter()
            .rev()
            .nth(1)
            .map(|version| version.name.as_str());
        if older != Some(previous)
            || uploaded.as_str() <= previous
            || versions
                .iter()
                .filter(|version| version.name == previous)
                .count()
                != 1
        {
            return Err(failed("上传期间发现其他设备发布了版本，未发布索引"));
        }
        entry.set_summary(versions.len(), Some(uploaded.clone()), latest.size);
        entry.set_digest(Some(expected_local.to_owned()));
        entry.save_paths.clone_from(&scope);
        let cloud_id = entry.identity.cloud_id.clone();
        let published = tokio::time::timeout(
            CHECK_TIMEOUT,
            runner.update_index_strict(&machine_id, vec![entry]),
        )
        .await
        .map_err(|_| failed("存档包已上传，但发布云端索引超时"))?
        .map_err(|error| failed(format!("存档包已上传，但发布云端索引失败：{error}")))?;
        self.remember_strict_publication(settings, &published).await;
        let published_upload = published.games.iter().any(|game| {
            !game.gone
                && game.identity.cloud_id == cloud_id
                && game.latest.as_deref() == Some(uploaded.as_str())
                && game.latest_digest.as_deref() == Some(expected_local)
                && game.save_paths == scope
        });
        *index = Some(published);
        if !published_upload {
            return Err(failed("存档包已上传，但合并后的云端索引未指向该版本"));
        }
        if let Err(problem) = staged_local_after_upload(game, expected_local).await {
            self.sync.digests.forget(&game.id);
            baseline::save(
                &game.id,
                &Baseline::new(&uploaded, expected_local, 0).with_scope(scope),
            )
            .map_err(|error| failed(format!("已上传，但记录同步基线失败：{error}")))?;
            return Err(problem);
        }
        self.save_background_baseline(
            game,
            &game.targets,
            &uploaded,
            expected_local,
            "已上传本机更新",
        )
    }

    fn background_backend(&self, settings: &SyncConfig) -> Result<sync::engine::Backend, Problem> {
        sync::engine::Backend::new(settings, self.sync.keyring())
            .map_err(|error| failed(error.to_string()))
    }
}

async fn staged_local_after_upload(game: &ScanGame, expected: &str) -> Result<(), Problem> {
    if local_digest(&game.targets).await? != expected {
        return Err(uncertain(
            "已上传校验过的版本，本机在上传期间产生了新的改动",
        ));
    }
    Ok(())
}

async fn cloud_versions(runner: &Runner, key: &str) -> Result<Vec<sync::VersionInfo>, Problem> {
    tokio::time::timeout(CHECK_TIMEOUT, runner.version_infos_strict(key))
        .await
        .map_err(|_| failed("核对云端最新版本超时"))?
        .map_err(|error| failed(format!("读不到云端版本列表：{error}")))
}

async fn check_cloud_latest(runner: &Runner, key: &str, expected: &str) -> Result<(), Problem> {
    let versions = cloud_versions(runner, key).await?;
    if versions.last().map(|version| version.name.as_str()) != Some(expected)
        || versions
            .iter()
            .filter(|version| version.name == expected)
            .count()
            != 1
    {
        return Err(uncertain("云端实际版本与索引不一致，请重新核对"));
    }
    Ok(())
}
