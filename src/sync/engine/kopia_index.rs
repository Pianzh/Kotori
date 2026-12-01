//! kopia 那边的索引：一条只装着 `kotori-index.json` 的快照。
//!
//! 与 `kopia_identity.rs` 分开：身份是"哪一款是哪一款"，索引是"云端现在有什么"。
//! 两者的读法不同（索引每次同步都要读一次，身份只在认领时读），混在一起会看不清
//! 谁贵谁便宜。
//!
//! **一个桶一份**：合并快照占 [`INDEX_MAIN`] 这个槽位，每次写入附带的那条增量占自己
//! 名字的槽位。槽位互不覆盖，所以两台机器同时同步也不会互相抹掉（见 `crate::sync::index`）。

use std::path::Path;

use super::super::SyncError;
use super::super::index::{CloudIndex, INDEX_FILE, INDEX_MAIN, IndexBundle};
use super::super::scratch::ScratchDir;
use super::kopia::{COMMAND_TIMEOUT, Kopia};
use super::kopia_args as args;
use super::kopia_index_args as index_args;
use super::parse_index;

impl Kopia {
    /// 把一条索引快照恢复出来读成索引。
    async fn index_from_snapshot(
        &self,
        snapshot_id: &str,
        work_dir: &Path,
        slot: &str,
        cache_dir: Option<&Path>,
    ) -> Result<CloudIndex, SyncError> {
        // 每次 restore 都有自己的目录；同槽位并发或非常规槽位名也不会撞上。
        let scratch = ScratchDir::new(work_dir).map_err(SyncError::Command)?;
        let into = scratch.path().join("index-restore");
        std::fs::create_dir(&into)
            .map_err(|e| SyncError::Command(format!("无法创建 {}: {e}", into.display())))?;
        self.run_stdout(
            &args::restore_args(snapshot_id, &into.to_string_lossy()),
            COMMAND_TIMEOUT,
            cache_dir,
        )
        .await?;

        let path = into.join(INDEX_FILE);
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|e| SyncError::Command(format!("索引快照 {slot} 读不了 {INDEX_FILE}: {e}")))?;
        if !metadata.is_file() {
            return Err(SyncError::Command(format!(
                "索引快照 {slot} 中的 {INDEX_FILE} 不是普通文件"
            )));
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| SyncError::Command(format!("索引快照 {slot} 读不了 {INDEX_FILE}: {e}")))?;
        parse_index(&bytes, slot)
    }

    /// 读云端索引：合并快照 + **还没并进去**的那些增量。
    ///
    /// 一次 `snapshot list`（便宜）+ 每个需要的槽位一次 `restore`（贵，所以只读需要的）。
    pub(super) async fn read_index(&self, work_dir: &Path) -> Result<IndexBundle, SyncError> {
        self.ensure_connected().await?;
        self.read_index_with_cache(work_dir, None).await
    }

    pub(super) async fn read_index_strict(
        &self,
        work_dir: &Path,
    ) -> Result<IndexBundle, SyncError> {
        // Kopia 会缓存仓库的索引列表。严格读用新缓存，避免把旧列表当作云端最新状态。
        let scratch = self.fresh_read_cache(work_dir).await?;
        let cache_dir = scratch.path().join("cache");
        self.read_index_with_cache(scratch.path(), Some(&cache_dir))
            .await
    }

    async fn read_index_with_cache(
        &self,
        work_dir: &Path,
        fresh_cache: Option<&Path>,
    ) -> Result<IndexBundle, SyncError> {
        let strict = fresh_cache.is_some();
        let mut list_args = args::snapshot_list_all_args();
        if strict {
            // 严格读取只需要快照本身；Kopia 计算保留原因时会忽略读取策略的失败。
            list_args.push("--no-retention".to_string());
        }
        let listed = self
            .run_stdout(&list_args, COMMAND_TIMEOUT, fresh_cache)
            .await?;
        let slots = index_args::index_snapshots(&listed, strict).map_err(SyncError::Command)?;

        // 浏览和深扫容忍坏快照，给深扫保留重建入口；严格读取则将错误交给调用方。
        let main = match slots.iter().find(|(slot, _)| slot == INDEX_MAIN) {
            Some((_, id)) => match self
                .index_from_snapshot(id, work_dir, INDEX_MAIN, fresh_cache)
                .await
            {
                Ok(main) => Some(main),
                Err(error) if strict => return Err(error),
                Err(error) => {
                    tracing::warn!("云端索引读不懂，先当没有（深度扫描会重写一份）: {error}");
                    None
                }
            },
            // 桶里还没有索引：这不是错误，是"第一次"（上层据此提示深扫一次）。
            None => None,
        };

        let mut deltas = Vec::new();
        for (slot, id) in slots {
            if slot == INDEX_MAIN {
                continue;
            }
            if let Some(main) = &main
                && !main.needs(&slot)
            {
                continue;
            }
            match self
                .index_from_snapshot(&id, work_dir, &slot, fresh_cache)
                .await
            {
                Ok(index) => deltas.push((slot, index)),
                Err(error) if strict => return Err(error),
                Err(error) => tracing::warn!("索引增量 {slot} 读不了，先跳过: {error}"),
            }
        }
        Ok(IndexBundle { main, deltas })
    }

    /// 写一条增量（**先写它**：槽位唯一，谁也覆盖不了谁）。
    pub(super) async fn write_index_delta(
        &self,
        name: &str,
        index: &CloudIndex,
        work_dir: &Path,
    ) -> Result<(), SyncError> {
        self.write_index_snapshot(name, index, work_dir).await
    }

    /// 重写合并快照（**后写它**）。
    pub(super) async fn write_index_main(
        &self,
        index: &CloudIndex,
        work_dir: &Path,
    ) -> Result<(), SyncError> {
        self.write_index_snapshot(INDEX_MAIN, index, work_dir).await
    }

    /// 把一个索引拍成一条快照。
    async fn write_index_snapshot(
        &self,
        slot: &str,
        index: &CloudIndex,
        work_dir: &Path,
    ) -> Result<(), SyncError> {
        let source = work_dir.join("index").join(sanitize(slot));
        std::fs::create_dir_all(&source)
            .map_err(|e| SyncError::Command(format!("无法创建 {}: {e}", source.display())))?;
        let text = serde_json::to_string_pretty(index)
            .map_err(|e| SyncError::Command(format!("索引序列化失败: {e}")))?;
        // 源路径固定以维持快照分组。先写到独立目录，再替换源文件，避免留下半份索引。
        let scratch = ScratchDir::new(work_dir).map_err(SyncError::Command)?;
        let local = scratch.path().join(INDEX_FILE);
        std::fs::write(&local, text).map_err(|e| SyncError::Command(format!("写不了索引: {e}")))?;
        std::fs::rename(&local, source.join(INDEX_FILE))
            .map_err(|e| SyncError::Command(format!("更新不了索引源文件: {e}")))?;

        self.ensure_connected().await?;
        self.run(
            &index_args::index_snapshot_args(slot, &source.to_string_lossy()),
            COMMAND_TIMEOUT,
        )
        .await?;
        Ok(())
    }
}

/// 槽位名会当目录名用，收成安全的字符（槽位本身就是机器 id + 时间戳，本来就是安全的）。
fn sanitize(slot: &str) -> String {
    slot.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
