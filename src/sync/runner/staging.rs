//! 临时工作区：下载一个包、解开它、把该覆盖的文件铺回存档目录。
//!
//! 单独成文件，是因为它是"临时文件"这件事的唯一落点：目录在数据目录下建，
//! `Drop` 时自己删掉（成功失败都删）。**不放在存档目录旁边**——那儿多出来的
//! 临时文件会被下一次打包收进包里。

use std::path::{Path, PathBuf};

use super::super::archive::{self, MergePlan};
use super::super::scratch::ScratchDir;
use crate::sync::SaveTarget;

/// One operation's scratch directory. Removes itself on drop.
pub(super) struct Staging(ScratchDir);

impl Staging {
    /// Create a fresh scratch directory under `root`.
    pub(super) fn new(root: &Path) -> Result<Self, String> {
        Ok(Self(ScratchDir::new(root)?))
    }

    /// Where the engine builds this version's artifact (a zip, or a directory
    /// tree for kopia). The engine decides the shape; this only hands it a
    /// fresh empty directory that goes away with the `Staging`.
    pub(super) fn root(&self) -> &Path {
        self.0.path()
    }

    /// Where the package is unpacked to.
    pub(super) fn unpacked(&self) -> PathBuf {
        self.root().join("unpacked")
    }

    /// Lay the files the plan says to take down over the local save directory.
    ///
    /// Returns how many files were written. Only `plan.take` is touched: with
    /// [`archive::Merge::Newer`] that is exactly the set the cloud has a newer
    /// copy of, so a local save the user just made cannot be overwritten here.
    pub(super) fn lay_down(
        &self,
        targets: &[SaveTarget],
        plan: &MergePlan,
    ) -> Result<usize, String> {
        let root = self.unpacked();
        if targets.iter().any(|target| target.root_rules.is_some()) {
            for entry in &plan.take {
                let source = archive::unpacked_file_path(&root, &entry.name())?;
                if !std::fs::metadata(&source).is_ok_and(|meta| meta.len() == entry.size) {
                    return Err(format!("云版本缺少完整文件：{}", entry.name()));
                }
            }
        }
        let mut written = 0;
        for entry in &plan.take {
            // 包里有、这台机器没配置的位置：`plan` 已经把这类条目挡在外面了，
            // 这里再查一次只是因为目标目录得从 `targets` 里找。
            let Some(target) = targets.iter().find(|target| target.key == entry.key) else {
                continue;
            };
            // 纵深防御（SC-04）：`unpack` 已经用 `safe_rel` 挡过一遍，但这里是"真的往
            // 用户盘上写"的最后一站。将来任何一条绕过 `plan`、直接拿清单条目落的路径
            // 都不该让这一步变成任意文件写 —— 尤其是 Windows 上盘符会替换基路径。
            if !archive::safe_rel(&entry.path) {
                tracing::warn!("包里有一条不安全的路径，跳过: {}", entry.path);
                continue;
            }
            let Some(destination) = target.restore_destination(&entry.path)? else {
                continue;
            };
            let source = archive::unpacked_file_path(&root, &entry.name())?;
            if target.root_rules.is_some() {
                lay_whitelisted_file(target, entry, &source, &destination)?;
                written += 1;
                continue;
            }
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("无法创建 {}: {e}", parent.display()))?;
            }
            std::fs::copy(&source, &destination)
                .map_err(|e| format!("无法写入 {}: {e}", destination.display()))?;
            // `fs::copy` 不保证带上修改时间，而"谁新"全靠它——把清单里的值盖回去。
            archive::apply_mtime(&destination, entry.mtime_ms)?;
            written += 1;
        }
        Ok(written)
    }
}

fn lay_whitelisted_file(
    target: &SaveTarget,
    entry: &archive::Entry,
    source: &Path,
    destination: &Path,
) -> Result<(), String> {
    use std::fs;

    let parent = destination.parent().ok_or("存档文件没有父目录")?;
    crate::sync::root_whitelist::create_directories(parent)?;
    if target.restore_destination(&entry.path)?.as_deref() != Some(destination) {
        return Err(format!("存档位置已变化：{}", destination.display()));
    }
    let temp = parent.join(format!(".kotori-new-{}", uuid::Uuid::new_v4().simple()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| format!("无法创建 {}: {e}", temp.display()))?;
    let written = (|| {
        let mut source =
            fs::File::open(source).map_err(|e| format!("无法读取 {}: {e}", source.display()))?;
        let size = std::io::copy(&mut source, &mut file)
            .map_err(|e| format!("无法写入 {}: {e}", temp.display()))?;
        if size != entry.size {
            return Err(format!("云版本缺少完整文件：{}", entry.name()));
        }
        archive::set_mtime(&file, entry.mtime_ms)
    })();
    drop(file);
    let result = written.and_then(|()| {
        if target.restore_destination(&entry.path)?.as_deref() != Some(destination) {
            return Err(format!("存档位置已变化：{}", destination.display()));
        }
        fs::rename(&temp, destination)
            .map_err(|e| format!("无法写入 {}: {e}", destination.display()))
    });
    if result.is_err() && target.restore_destination(&entry.path).is_ok() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// 清掉**上一次**留下的残骸，返回删掉几个。
///
/// [`ScratchDir`] 靠 `Drop` 删自己，而 `Drop` 在**进程被杀、崩溃、断电**时不会跑 ——
/// `stage-*` 于是会一直躺在工作目录里。Linux 上 `/tmp` 有 systemd-tmpfiles 之类帮忙
/// 收，但这些目录在**数据目录**下，没有谁管；Windows 上 `%TEMP%` 本身也不像 Linux
/// 那样自动清理。一个包小的几 MB、大的上百 MB，攒着就是白占磁盘。
///
/// **只在 daemon 启动时调用**，这一点是安全的：daemon 有单实例锁（见
/// [`crate::daemon::ipc`]），拿到锁就意味着没有别的实例在跑；而同步只发生在 daemon
/// 里（CLI 的 `kotori sync` 也是发 RPC 过来的）。删不掉的（Windows 上句柄还没放开、
/// 权限不对）直接跳过，不纠缠。
pub(crate) fn sweep_stale(work_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(work_dir) else {
        // 目录还不存在 = 从来没同步过，没什么可清的。
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        if is_sync_staging_dir(&entry).unwrap_or(false)
            && std::fs::remove_dir_all(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// 暂存使用 `stage-` 加 `Uuid::simple()` 的 32 位十六进制；同名文件和链接不算。
pub(crate) fn is_sync_staging_dir(entry: &std::fs::DirEntry) -> std::io::Result<bool> {
    let name = entry.file_name();
    let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix("stage-")) else {
        return Ok(false);
    };
    if suffix.len() != 32 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(false);
    }
    match entry.file_type() {
        Ok(file_type) => Ok(file_type.is_dir()),
        // 同步刚完成时，迭代到的目录可能已经被清掉。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用完就删的临时目录（单测惯例，同 `executables.rs` 里那个）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kotori-staging-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 上次崩溃留下的 `stage-<32 位 hex>` 要被清掉，而**不是我们造的东西一个都不许碰** ——
    /// 连形状不对的 `stage-xxx` 也算"不是我们的"：这里删的是整棵子树，光看前缀太宽。
    #[test]
    fn stale_stage_directories_are_swept_and_others_are_left_alone() {
        let dir = TempDir::new("sweep");
        let ours = format!("stage-{}", uuid::Uuid::new_v4().simple());
        let also_ours = "stage-0123456789abcdef0123456789abcdef";
        std::fs::create_dir_all(dir.0.join(&ours)).unwrap();
        std::fs::create_dir_all(dir.0.join(also_ours)).unwrap();
        // 形状不对的：不是我们造的。
        std::fs::create_dir_all(dir.0.join("stage-tmp")).unwrap();
        // 将来这个目录里可能放别的东西（比如某个引擎自己的缓存）：那不是我们的。
        std::fs::create_dir_all(dir.0.join("kopia-cache")).unwrap();

        assert_eq!(sweep_stale(&dir.0), 2);
        assert!(!dir.0.join(&ours).exists());
        assert!(!dir.0.join(also_ours).exists());
        assert!(dir.0.join("stage-tmp").exists(), "形状不对的不许碰");
        assert!(dir.0.join("kopia-cache").exists(), "不是我们造的不许碰");
    }

    /// 从来没同步过的机器：目录都不存在，不该被当成错误。
    #[test]
    fn sweeping_a_directory_that_was_never_created_is_not_an_error() {
        let missing = std::env::temp_dir().join(format!(
            "kotori-staging-missing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        assert_eq!(sweep_stale(&missing), 0);
    }
}
