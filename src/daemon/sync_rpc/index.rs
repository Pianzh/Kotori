//! 云端索引：一个桶一份的"云端现在有什么"（设计与护栏见 `crate::sync::index`）。
//!
//! 这个模块做五件事：
//!
//!   1. **上传之后**严格发布动过的那一条索引；
//!   2. **深度扫描之后**整份重建（[`Daemon::rebuild_index`]，配对扫描顺带做，因为那时
//!      所有身份卡都在手上）；
//!   3. 读出来给「云端存档」页（[`Daemon::rpc_sync_cloud_list`]）；
//!   4. 与本机配置对照：哪一条已配对、哪一条本机没有；
//!   5. 浏览优先读磁盘缓存（[`Daemon::cloud_index_view`]）。自动对账与缓存刷新共享
//!      [`Daemon::strict_index`] 的进程内严格结果，两者的失败处理各自独立。
//!
//! 上传需要确认索引指向本次版本和内容值。深扫与删除仍使用各自的索引维护流程。

use std::collections::HashMap;

use serde_json::{Value, json};

use super::rows;
use super::{CHECK_TIMEOUT, Daemon, Runner};
use crate::config::SyncConfig;
use crate::daemon::index_download::{ReadError, ReadMode};
use crate::sync::cloud::{CloudGame, GameIdentity};
use crate::sync::index::{CloudIndex, IndexGame};
use crate::sync::index_cache::{self, CachedIndex};

mod strict_read;

/// 读出来的一份索引 —— 以及它是不是本机缓存里的那一份。
///
/// ⚠ `index: None` 有两层意思，靠 `from_cache` 分开：从缓存来的 `None` 是**确定的**
/// "桶里还没有索引"（拿的时候问过了），联网回来的 `None` 是刚刚问到的同一件事。
/// 界面上那句话都成立："点一次深扫/刷新就有"。
pub(in crate::daemon) struct IndexView {
    pub index: Option<CloudIndex>,
    /// `true` = 这一份来自本机缓存（**这一趟没有打网络**）。
    pub from_cache: bool,
    /// 缓存是什么时候拿下来的（[`crate::sync::index::stamp`] 形状，界面转人话）。
    pub cached_at: String,
    /// 最近一次**刷新**（不管哪条路）失败的原因；`None` = 上一次是好的。
    ///
    /// 用户 2026-09-23 要的："后台失败要让界面知道" —— 界面据此在那句"本机缓存 · X"旁边
    /// 补一句为什么它旧了。
    pub refresh_error: Option<String>,
}

impl Daemon {
    /// 本机缓存里那份索引（按当前目标签名）。读不懂/对不上都当没有（见 `index_cache`）。
    pub(super) fn cached_index(&self, signature: &str) -> Option<CachedIndex> {
        index_cache::read_at(&crate::config::data_dir(), signature)
    }

    /// 把刚拿到的这一份记进本机缓存。**尽力而为**：写不进去只记日志。
    ///
    /// 写入时机都在"我们刚知道最新内容"这一刻：上传成功、深扫之后、联网读到之后
    /// （见 [`Daemon::cloud_index_view`] 与 [`Daemon::refresh_cached_index`]）。
    /// 写下缓存，并把**这一份**（连同它自己的 `cached_at`）交回去。
    ///
    /// 交回去是为了"一次采样，一处真相"：调用方要拿那个时间去回答用户，而它若是自己
    /// 再采一次，就会比文件里的晚 1ms —— "第一次响应里的时间"与"第二次读缓存拿到的"
    /// 于是对不上（`tests/ipc_e2e/sync_index.rs` 上红了五轮的就是它）。
    pub(super) fn remember_index(&self, signature: &str, index: Option<CloudIndex>) -> CachedIndex {
        let cached = CachedIndex::new(signature, index);
        if let Err(error) = index_cache::write_at(&crate::config::data_dir(), &cached) {
            tracing::warn!("云端索引缓存没写成（不影响别的）: {error}");
        } else {
            self.ui_revisions
                .index
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        cached
    }

    pub(super) fn refresh_error(&self, signature: &str) -> Option<String> {
        self.index_download.try_lock().ok()?.error(signature)
    }

    /// 读云端索引：**只看本机缓存**；只有用户按刷新、或者本地**还没有**缓存时才去云端。
    ///
    /// 这就是用户 2026-09-23 要的那件事（把那份 JSON 下载到本地，之后在本地查），
    /// 加 2026-09-24 钉死的那条口径："只有按刷新键和每小时自动同步才会从云端更新本地
    /// 索引，其他所有查询都只查本地索引，最大化减少网络请求次数"。所以：
    ///   * 手上有缓存就直接给，**不看它多旧**（界面上写着它是几点的），零网络；
    ///   * 本地还没有缓存 ⇒ 下载一次（否则这一页永远是空的）；
    ///   * 下载失败时**若有旧缓存就照给**，并把原因带上去（页面照旧能用，只是写着"旧"）。
    pub(in crate::daemon) async fn cloud_index_view(
        &self,
        refresh: bool,
    ) -> Result<IndexView, String> {
        let settings = self.config.read().await.sync.clone();
        let signature = crate::sync::signature::of(&settings)
            .ok_or_else(|| "云同步还没配齐：先填 bucket".to_string())?;
        let cached = self.cached_index(&signature);

        // 手上有缓存、又不是用户按的刷新：直接给 —— **过期也不联网**，要新内容请按刷新。
        if !refresh && let Some(cached) = &cached {
            return Ok(IndexView {
                index: cached.index.clone(),
                from_cache: true,
                cached_at: cached.cached_at.clone(),
                refresh_error: self.refresh_error(&signature),
            });
        }

        let mode = if refresh {
            ReadMode::Force
        } else {
            ReadMode::Automatic
        };
        match self.strict_index(&settings, mode).await {
            Ok(index) => Ok(IndexView {
                index: index.index.clone(),
                from_cache: false,
                cached_at: index.cached_at.clone(),
                refresh_error: None,
            }),
            // 读不成但手上有旧的：**给旧的 + 说清为什么旧**。让整页报错才是更坏的体验
            // （用户要的是"能看见"，而这份索引旧一点并不会做错事）。
            Err(error) if cached.is_some() => {
                tracing::warn!("读云端索引失败（先给本机缓存）: {error}");
                let cached = cached.expect("上面判过 is_some");
                Ok(IndexView {
                    index: cached.index,
                    from_cache: true,
                    cached_at: cached.cached_at,
                    refresh_error: Some(error.to_string()),
                })
            }
            // 连旧缓存都没有：如实报错（界面那句是"没问成"，不是"云端没有"）。
            Err(error) => Err(error.to_string()),
        }
    }

    /// 云端那一款的版本**变了**（删了一版 / 清空了 / 整条词条被删）：把索引改对。
    ///
    /// 与上传发布的区别：那条路要**本机 id**，它从头造一条 entry
    /// （得读配置里的 `cloud_id` / `name`）。而删除是按**云端落点**做的 —— 云端有、本机
    /// 没有的游戏也要能删，那种款配置里压根没有对应条目，但索引里本来就有它，所以直接
    /// 改那一行。`gone = true` 是"词条已经没了"，那一整条要从列表里消失。
    ///
    /// 索引里没有它（还没建过索引）就什么都不做：深扫时自然会看到现在的样子。
    pub(super) async fn note_versions(
        &self,
        runner: &Runner,
        cloud_key: &str,
        versions: usize,
        latest: Option<String>,
        size: u64,
        gone: bool,
    ) {
        let index = match runner.read_index().await {
            Ok(Some(index)) => index,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!("{cloud_key}: 索引没读上: {error}");
                return;
            }
        };
        let Some(existing) = index.games.iter().find(|game| game.cloud_key == cloud_key) else {
            return;
        };
        let mut entry = existing.clone();
        entry.set_summary(versions, latest, size);
        entry.gone = gone;
        let machine_id = match self.machine_id().await {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!("{cloud_key}: 索引没记上（拿不到机器 id）: {error}");
                return;
            }
        };
        match runner.update_index(&machine_id, vec![entry]).await {
            // ⚠ 桶里那份索引写好了还不够：本机这份**缓存**才是「云端存档」页真正读的东西
            //（一小时内不联网，见 `cloud_index_view`）。不顺手换掉它，删完退回列表看到的
            // 还是旧版数，得等缓存过期才变 —— 用户会以为根本没删掉。
            Ok(index) => self.remember_index_for_current_target(&index).await,
            Err(error) => tracing::warn!("{cloud_key}: 索引没记上: {error}"),
        }
    }

    /// 索引里这一款的身份 id（按**云端落点**查）。
    ///
    /// 删词条要用它：kopia 那边删卡认的是 `cloud_id`，而调用方手上只有落点。
    /// 索引里没有就是没有 —— 那种情况该先去刷新一次云端清单。
    pub(super) async fn cloud_id_of_key(&self, runner: &Runner, cloud_key: &str) -> Option<String> {
        let index = runner.read_index().await.ok()??;
        index
            .games
            .iter()
            .find(|game| game.cloud_key == cloud_key && !game.gone)
            .map(|game| game.identity.cloud_id.clone())
    }

    /// 联网读一次索引、只更新缓存。**不扫身份卡、不碰配对表**。
    ///
    /// 三个调用点：上面那条读路径（本地还没有缓存）、每小时的循环、改完同步设置之后
    /// （见 `crate::daemon::index_refresh`）。没配齐或拿不到凭据时安静跳过 —— 没配云同步的
    /// 人不该被这个循环刷屏。
    pub(in crate::daemon) async fn refresh_cached_index(&self, why: &str) {
        loop {
            let target = self.background_sync.target.read().await;
            let settings = self.config.read().await.sync.clone();
            if !settings.enabled
                || !settings.background_auto_sync
                || crate::sync::signature::of(&settings).is_none()
            {
                return;
            }
            match self.strict_index(&settings, ReadMode::Automatic).await {
                Ok(_) => return,
                Err(ReadError::WaitUntil(deadline)) => {
                    drop(target);
                    tokio::time::sleep_until(deadline).await;
                }
                Err(error) => {
                    tracing::warn!("云端索引刷新失败（{why}）: {error}");
                    return;
                }
            }
        }
    }
}

impl Daemon {
    /// 用当前同步设置算出签名，把这份索引记进本机缓存（上传成功/深扫之后用）。
    ///
    /// 算不出签名（没配 bucket）就什么都不做 —— 那时也没有"这个目标的缓存"可言。
    async fn remember_index_for_current_target(&self, index: &CloudIndex) {
        let settings = self.config.read().await.sync.clone();
        if let Some(signature) = crate::sync::signature::of(&settings) {
            self.remember_index(&signature, Some(index.clone()));
            self.index_download
                .lock()
                .await
                .index_changed(&signature, None);
        }
    }

    /// 深度扫描之后整份重建索引：身份卡是真相，索引照它重写一份。
    ///
    /// 顺带把每款的版本数问出来（rclone 是每款列一次目录、kopia 一次列全部）——
    /// 这条路本来就是"慢路"，多这一下不改变什么。
    pub(super) async fn rebuild_index(&self, runner: &Runner, cards: &[(String, GameIdentity)]) {
        let summaries: HashMap<String, CloudGame> = match runner.cloud_games().await {
            Ok(games) => games
                .into_iter()
                .map(|game| (game.id.clone(), game))
                .collect(),
            Err(error) => {
                tracing::warn!("索引重建: 列版本摘要失败（先记 0）: {error}");
                HashMap::new()
            }
        };
        let changes: Vec<IndexGame> = cards
            .iter()
            .map(|(key, identity)| {
                let mut game = IndexGame::from_identity(key, identity.clone());
                if let Some(summary) = summaries.get(key) {
                    game.set_summary(summary.versions, summary.latest.clone(), summary.size);
                }
                game
            })
            .collect();
        if changes.is_empty() {
            return;
        }
        let machine_id = match self.machine_id().await {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!("索引重建失败（拿不到机器 id）: {error}");
                return;
            }
        };
        match runner.update_index(&machine_id, changes).await {
            Ok(index) => {
                // 深扫之后索引是照身份卡整份重写的 —— 顺手把本机缓存也换成这一份。
                self.remember_index_for_current_target(&index).await;
                tracing::info!("云端索引已重建：{} 款", index.len());
            }
            Err(error) => tracing::warn!("索引重建失败: {error}"),
        }
    }

    /// `sync.cloud_list`：云端现在有哪些游戏（读**本机缓存**，不读身份卡）。
    ///
    /// 回包里每一行都带上"本机哪一条与它配对" —— 那是本地信息（比对 `cloud_id`）。
    /// `refresh: true` 是「云端存档」页那颗刷新按钮（强制联网）；其余情况走缓存，缓存过了一
    /// 小时才顺手刷一次（见 [`Daemon::cloud_index_view`]）。另外回包带上这份清单是**什么时候
    /// 拿到的**（`cached_at`）与上次刷新失败的原因（`refresh_error`）—— 用户 2026-09-23：
    /// 界面要显示时间，后台失败也要让他知道。
    ///
    /// `indexed: false` 表示桶里还没建过索引（老桶、或索引被删了），此时 `games` 是空的，
    /// 界面该提示去点「深度扫描云端」。
    pub(in crate::daemon) async fn rpc_sync_cloud_list(
        &self,
        refresh: bool,
    ) -> Result<Value, String> {
        let view = self.cloud_index_view(refresh).await?;
        Ok(self.cloud_list_json(view).await)
    }

    pub(in crate::daemon) async fn rpc_sync_cloud_cache(&self) -> Value {
        let settings = self.config.read().await.sync.clone();
        let signature = crate::sync::signature::of(&settings);
        let cached = signature.as_deref().and_then(|key| self.cached_index(key));
        let refresh_error = signature.as_deref().and_then(|key| self.refresh_error(key));
        let (index, cached_at) = cached
            .map(|cached| (cached.index, cached.cached_at))
            .unwrap_or_default();
        self.cloud_list_json(IndexView {
            index,
            cached_at,
            from_cache: true,
            refresh_error,
        })
        .await
    }

    async fn cloud_list_json(&self, view: IndexView) -> Value {
        let index = view.index;

        // 本机这一侧：哪个身份被哪一条档案认了（本地查表，不碰网络）。
        let (paired, rejected) = {
            let config = self.config.read().await;
            rows::locals(&config)
        };

        let indexed = index.is_some();
        let games: Vec<Value> = index
            .unwrap_or_default()
            .games
            .iter()
            // 词条被删掉的整条跳过（见 `IndexGame::gone`）：不跳的话，删完那一款会以
            // "还没有存档"的空壳留在列表里，看着像没删干净。
            .filter(|game| !game.gone)
            .map(|game| {
                let cloud_id = game.identity.cloud_id.clone();
                // 本机明确否过这一条（配对表那笔账）：界面上要能说"你之前说了不是它"。
                rows::game_json(game, paired.get(&cloud_id), rejected.contains(&cloud_id))
            })
            .collect();

        json!({
            "indexed": indexed,
            "from_cache": view.from_cache,
            "cached_at": view.cached_at,
            "refresh_error": view.refresh_error,
            "games": games,
        })
    }
}
