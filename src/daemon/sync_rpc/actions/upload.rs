use super::*;
use crate::daemon::index_download::ReadMode;
use crate::sync::baseline;
use crate::sync::root_scope::RootScope;
use crate::sync::{SaveTarget, VersionInfo, cloud::GameIdentity, index::IndexGame, runner::Runner};

#[cfg(all(test, unix))]
mod tests;

pub(super) enum UploadMode {
    Manual,
    Exit,
    ScopedExit { previous: Option<String> },
}

struct Publication {
    entry: IndexGame,
    scope: Option<RootScope>,
    preserve_history: bool,
    mode: UploadMode,
}

impl Daemon {
    pub(super) async fn upload_game(
        &self,
        runner: &Runner,
        settings: &SyncConfig,
        game_id: &str,
        name: &str,
        targets: &[SaveTarget],
        mode: UploadMode,
    ) -> GameOutcome {
        // 手动上传可以初始化新仓库，退出上传此前已经过严格读闸门。
        let prior_index = if matches!(mode, UploadMode::Manual) {
            match tokio::time::timeout(CHECK_TIMEOUT, runner.prepare_upload()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return GameOutcome::failed(game_id, name, error.to_string()),
                Err(_) => return GameOutcome::failed(game_id, name, "准备上传仓库超时"),
            }
            match self.strict_index(settings, ReadMode::Force).await {
                Ok(view) => Some(view),
                Err(error) => {
                    return GameOutcome::failed(
                        game_id,
                        name,
                        format!("云端索引无法确认：{error}"),
                    );
                }
            }
        } else {
            None
        };
        let packed = match self.pack_identity(runner, game_id, name, targets).await {
            Ok(packed) => packed,
            Err(error) => return GameOutcome::failed(game_id, name, error),
        };
        if let UploadMode::ScopedExit {
            previous: Some(previous),
        } = &mode
        {
            let checked = tokio::time::timeout(
                CHECK_TIMEOUT,
                runner.version_infos_strict(&packed.cloud_key),
            )
            .await;
            if !matches!(checked, Ok(Ok(versions)) if versions.last().is_some_and(|version| &version.name == previous)
                && versions.iter().filter(|version| &version.name == previous).count() == 1)
            {
                return GameOutcome::failed(
                    game_id,
                    name,
                    "云端版本列表已变化或无法确认，未上传本机存档",
                );
            }
        }
        let machine_id = packed.machine.machine_id.clone();
        let mut identity = GameIdentity::new(&packed.identity.cloud_id, name);
        identity.merge_machine(packed.machine);
        let entry = IndexGame::from_identity(&packed.cloud_key, identity);
        let scope = match RootScope::from_targets(targets) {
            Ok(scope) => scope,
            Err(error) => return GameOutcome::failed(game_id, name, error),
        };
        // A scope edit itself must leave the previous packages intact.
        let old = baseline::load(game_id);
        let published = prior_index
            .as_ref()
            .and_then(|view| view.index.as_ref())
            .and_then(|index| {
                index
                    .games
                    .iter()
                    .find(|known| !known.gone && known.identity.cloud_id == entry.identity.cloud_id)
            });
        let preserve_history = published.map_or_else(
            || {
                old.as_ref()
                    .map_or(scope.is_some(), |old| old.save_paths != scope)
            },
            |published| published.save_paths != scope,
        );
        let publication = Publication {
            entry,
            scope,
            preserve_history,
            mode,
        };
        let outcome = runner
            .upload(
                game_id,
                name,
                &packed.cloud_key,
                targets,
                Some(&packed.identity),
                async |stamp, digest| {
                    let result = self
                        .publish_upload(runner, settings, &machine_id, publication, stamp, digest)
                        .await;
                    if result.is_err() {
                        self.invalidate_upload_index(settings).await;
                    }
                    result
                },
            )
            .await;
        self.note_uploaded_baseline(game_id, &outcome, targets);
        outcome
    }

    async fn publish_upload(
        &self,
        runner: &Runner,
        settings: &SyncConfig,
        machine_id: &str,
        publication: Publication,
        stamp: &str,
        digest: &str,
    ) -> Result<(), String> {
        let Publication {
            mut entry,
            scope,
            preserve_history,
            mode,
        } = publication;
        let versions = uploaded_versions(runner, &entry.cloud_key, stamp).await?;
        if let UploadMode::ScopedExit { previous } = mode {
            let predecessor = versions
                .iter()
                .rev()
                .nth(1)
                .map(|version| version.name.as_str());
            if predecessor != previous.as_deref()
                || previous.as_ref().is_some_and(|old| {
                    versions
                        .iter()
                        .filter(|version| &version.name == old)
                        .count()
                        != 1
                })
            {
                return Err("上传期间发现其他设备改变了云端版本，未发布索引".into());
            }
        }
        set_uploaded_summary(&mut entry, &versions, stamp, digest);
        entry.save_paths = scope;
        self.publish_upload_entry(runner, settings, machine_id, &entry)
            .await?;
        if preserve_history {
            return Ok(());
        }

        // 清理仅使用发布时看见的版本。新包已经有可用的索引，随后只需更新清理后的版数。
        let stamps: Vec<_> = versions.into_iter().map(|version| version.name).collect();
        if sync::prune_plan(&stamps, settings.keep_versions).is_empty() {
            return Ok(());
        }
        if let Err(error) = runner.prune(&entry.cloud_key, &stamps).await {
            tracing::warn!("{}: 清理旧版本失败：{error}", entry.cloud_key);
        }
        let refresh = async {
            let versions = uploaded_versions(runner, &entry.cloud_key, stamp).await?;
            if versions.len() != entry.versions {
                set_uploaded_summary(&mut entry, &versions, stamp, digest);
                self.publish_upload_entry(runner, settings, machine_id, &entry)
                    .await?;
            }
            Ok::<(), String>(())
        }
        .await;
        if let Err(error) = refresh {
            self.invalidate_upload_index(settings).await;
            tracing::warn!("{}: 清理后更新云端版本数失败：{error}", entry.cloud_key);
        }
        Ok(())
    }

    async fn publish_upload_entry(
        &self,
        runner: &Runner,
        settings: &SyncConfig,
        machine_id: &str,
        entry: &IndexGame,
    ) -> Result<(), String> {
        let index = tokio::time::timeout(
            CHECK_TIMEOUT,
            runner.update_index_strict(machine_id, vec![entry.clone()]),
        )
        .await
        .map_err(|_| "发布云端索引超时".to_string())?
        .map_err(|error| error.to_string())?;
        if !index.games.iter().any(|game| {
            !game.gone
                && game.cloud_key == entry.cloud_key
                && game.identity.cloud_id == entry.identity.cloud_id
                && game.latest == entry.latest
                && game.latest_digest == entry.latest_digest
                && game.save_paths == entry.save_paths
        }) {
            return Err("合并后的云端索引未指向本次上传的版本和内容值".into());
        }
        self.remember_strict_publication(settings, &index).await;
        Ok(())
    }

    async fn invalidate_upload_index(&self, settings: &SyncConfig) {
        if let Some(signature) = sync::signature::of(settings) {
            self.index_download
                .lock()
                .await
                .index_changed(&signature, None);
        }
    }
}

async fn uploaded_versions(
    runner: &Runner,
    key: &str,
    stamp: &str,
) -> Result<Vec<VersionInfo>, String> {
    let versions = tokio::time::timeout(CHECK_TIMEOUT, runner.version_infos_strict(key))
        .await
        .map_err(|_| "核对云端版本超时".to_string())?
        .map_err(|error| error.to_string())?;
    if versions.last().is_none_or(|version| version.name != stamp)
        || versions
            .iter()
            .filter(|version| version.name == stamp)
            .count()
            != 1
    {
        return Err("本次上传的版本不是云端唯一的最新版本".into());
    }
    Ok(versions)
}

fn set_uploaded_summary(
    entry: &mut IndexGame,
    versions: &[VersionInfo],
    stamp: &str,
    digest: &str,
) {
    let size = versions.last().map_or(0, |version| version.size);
    entry.set_summary(versions.len(), Some(stamp.to_owned()), size);
    entry.set_digest(Some(digest.to_owned()));
}
