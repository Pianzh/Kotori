//! 启动前取回：把云端最新那一版里**比本机新**的文件取回来（`pull`）。
//!
//! ADR-012 的落点。从前这条不变量是 `rclone --update` 保证的——它逐文件比较，
//! 只覆盖更新的那些。改成一版一包之后，rclone 不再看文件，所以这条保证搬到了
//! 我们自己手里：下载最新包、按清单逐文件比较、只铺 `plan.take`。
//!
//! 报价必须诚实：超时或失败要报成"没取完"，**绝不能报成"云端没有存档"**——
//! 后者听起来像是一切正常，用户会以为自己的进度已经在云上了。

use std::collections::HashMap;

use super::staging::Staging;
use super::{GameOutcome, LocationOutcome, PULL_TIMEOUT, Runner};
use crate::sync::archive::{self, Merge};
use crate::sync::cloud::identity_match;

/// 一次启动前取回的结果（PLATFORMS.md §6.5）。
///
/// 只有 [`PullResult::Laid`] 可以更新基线并允许退出上传。
#[derive(Debug)]
pub enum PullResult {
    /// 铺完了（本机存档动过）。
    Laid(GameOutcome),
    /// **一个字节都没铺**：原因在 `outcome.error` 里（给人看的那一句）。
    Refused(GameOutcome),
    /// 版本或包未通过校验，允许重新读取索引，本次尚未写入本机。
    Unverified(GameOutcome),
}

impl PullResult {
    /// 摊平成那一次的结果（两种情况下都有 `GameOutcome`：`Refused` 那一半里带着给人看的
    /// 原因，`Laid` 那一半里带着每个位置做了什么）。
    ///
    /// ⚠ 只给测试用：生产那两个调用方（`daemon::sync_rpc::launch_sync`）必须**先分**这两
    /// 种——"铺过了"要写基线、"没铺"一个字都不许写，只看 `GameOutcome::ok` 分不出来
    /// （"云端还没有这一款"也是 `ok == true`）。
    #[cfg(all(test, unix))]
    pub fn into_outcome(self) -> GameOutcome {
        match self {
            Self::Laid(outcome) | Self::Refused(outcome) | Self::Unverified(outcome) => outcome,
        }
    }
}

impl Runner {
    /// Fetch anything that is *newer* in the cloud, keeping newer local files.
    ///
    /// Used before a launch: a slow network or a broken package must never turn
    /// into "the game did not start", so every failure here is reported, not
    /// raised, and the caller launches anyway.
    ///
    /// ⚠ `local_cloud_id` 是**防错配闸**：云端那一版的身份与本机这一款不一致
    /// （或者两边缺一头）时，这一版**一个文件都不会铺** —— 见 [`identity_match`]。
    /// 这条是踩过的坑的反面：两台机器给两款不同游戏起的名字撞在一起时，静默铺过去
    /// 就是**静默损坏存档**。
    ///
    /// `expected` 是索引授权的版本名和内容值，在落盘前核对远端版本及解包文件。
    pub async fn pull(
        &self,
        game_id: &str,
        name: &str,
        cloud_key: &str,
        targets: &[crate::sync::SaveTarget],
        local_cloud_id: Option<&str>,
        expected: Option<(&str, &str)>,
    ) -> PullResult {
        if let Err(error) = self.ready() {
            return PullResult::Refused(GameOutcome::failed(game_id, name, error.to_string()));
        }

        let stamp = if let Some((stamp, _)) = expected {
            let versions = match self.version_infos_strict(cloud_key).await {
                Ok(versions) => versions,
                Err(error) => {
                    return PullResult::Refused(GameOutcome::failed(
                        game_id,
                        name,
                        error.to_string(),
                    ));
                }
            };
            if versions.last().map(|version| version.name.as_str()) != Some(stamp)
                || versions
                    .iter()
                    .filter(|version| version.name == stamp)
                    .count()
                    != 1
            {
                return PullResult::Unverified(GameOutcome::failed(
                    game_id,
                    name,
                    "远端最新版本与索引不一致，本机存档一个都没动",
                ));
            }
            stamp.to_owned()
        } else {
            match self.latest_package(cloud_key).await {
                Ok(Some(stamp)) => stamp,
                // Nothing has ever been uploaded: not an error, just nothing to do.
                // ⚠ 但"没铺过"这件事必须如实说出去（所以仍然是 `Refused`）：调用方据此
                //   决定不写基线、也不立"本次已对上账"的牌子。
                Ok(None) => {
                    return PullResult::Refused(GameOutcome::from_locations(
                        game_id,
                        name,
                        targets
                            .iter()
                            .map(|target| {
                                LocationOutcome::new(target, "skipped", "云端还没有这个游戏的存档")
                            })
                            .collect(),
                    ));
                }
                Err(error) => {
                    return PullResult::Refused(GameOutcome::failed(
                        game_id,
                        name,
                        error.to_string(),
                    ));
                }
            }
        };

        let staging = match Staging::new(self.work_dir()) {
            Ok(staging) => staging,
            Err(error) => return PullResult::Refused(GameOutcome::failed(game_id, name, error)),
        };
        let manifest = match self
            .fetch_version(cloud_key, &stamp, &staging.unpacked(), PULL_TIMEOUT)
            .await
        {
            Ok(manifest) => manifest,
            Err(error) => {
                return PullResult::Refused(GameOutcome::failed(
                    game_id,
                    name,
                    format!("没能取回云端存档 {stamp}（这一局照常启动）: {error}"),
                ));
            }
        };
        // 闸门在**铺文件之前**：清单已经读出来了，本机还一个字节都没动。
        if let Some(refusal) = identity_match(local_cloud_id, manifest.identity.as_ref()).refusal()
        {
            let outcome = GameOutcome::failed(
                game_id,
                name,
                format!("{refusal}（云端最新那一版是 {stamp}，这一局照常启动）"),
            );
            return if expected.is_some() {
                PullResult::Unverified(outcome)
            } else {
                PullResult::Refused(outcome)
            };
        }
        let scoped = targets.iter().any(|target| target.root_rules.is_some());
        let expected_digest = expected.map(|(_, digest)| digest).or(if scoped {
            manifest.digest.as_deref()
        } else {
            None
        });
        if let Some(digest) = expected_digest
            && let Err(error) = archive::verify_unpacked(&staging.unpacked(), &manifest, digest)
        {
            return PullResult::Unverified(GameOutcome::failed(
                game_id,
                name,
                format!("云端 {stamp} 校验失败：{error}，本机存档一个都没动"),
            ));
        }
        let plan = match archive::plan(&manifest, targets, Merge::Newer) {
            Ok(plan) => plan,
            Err(error) => {
                return PullResult::Refused(GameOutcome::failed(
                    game_id,
                    name,
                    format!("合并判定失败: {error}"),
                ));
            }
        };
        if scoped && plan.take.is_empty() && plan.kept.is_empty() {
            return PullResult::Refused(GameOutcome::from_locations(
                game_id,
                name,
                targets
                    .iter()
                    .map(|target| {
                        LocationOutcome::new(
                            target,
                            "skipped",
                            "云版本中没有匹配根目录白名单的文件",
                        )
                    })
                    .collect(),
            ));
        }
        if let Err(error) = staging.lay_down(targets, &plan) {
            return PullResult::Refused(GameOutcome::failed(
                game_id,
                name,
                format!(
                    "写入本机存档失败: {error}（这之前已经铺下去的文件不会撤回 —— \
                     下一次同步会按「谁新谁旧」重新对齐，不会再把它们盖回去）"
                ),
            ));
        }

        let mut taken: HashMap<&str, usize> = HashMap::new();
        for entry in &plan.take {
            *taken.entry(entry.key.as_str()).or_default() += 1;
        }
        let mut kept: HashMap<&str, usize> = HashMap::new();
        for entry in &plan.kept {
            *kept.entry(entry.key.as_str()).or_default() += 1;
        }

        let outcomes = targets
            .iter()
            .map(|target| {
                if !manifest.has_location(&target.key) {
                    return LocationOutcome::new(target, "skipped", "云端还没有这个位置的存档");
                }
                let taken = taken.get(target.key.as_str()).copied().unwrap_or(0);
                let kept = kept.get(target.key.as_str()).copied().unwrap_or(0);
                if taken > 0 {
                    LocationOutcome::new(
                        target,
                        "pulled",
                        format!("已取回云端较新的 {taken} 个文件（{stamp}）"),
                    )
                } else if kept > 0 {
                    // 这一条是 ADR-012 说出口的地方：本机更新就不动。
                    LocationOutcome::new(
                        target,
                        "kept",
                        format!("本机的 {kept} 个文件更新，保持不动"),
                    )
                } else {
                    LocationOutcome::new(target, "pulled", format!("云端 {stamp} 里这个位置是空的"))
                }
            })
            .collect();

        PullResult::Laid(GameOutcome::from_locations(game_id, name, outcomes))
    }
}

#[cfg(all(test, unix))]
// ⚠ 测试住在同一目录的另一个文件里（与 `index_tests` / `digest_tests` 同一个习惯）：
// `pull.rs` 连着那三百行测试会越过 500 行的线（AGENTS.md）。
#[path = "pull_tests.rs"]
mod pull_tests;
