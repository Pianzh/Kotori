use std::path::{Path, PathBuf};

/// 一次同步操作独用的临时目录，退出时清理。
pub(super) struct ScratchDir(PathBuf);

impl ScratchDir {
    pub(super) fn new(root: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(root)
            .map_err(|e| format!("无法创建临时目录 {}: {e}", root.display()))?;
        let path = root.join(format!("stage-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&path)
            .map_err(|e| format!("无法创建临时目录 {}: {e}", path.display()))?;
        Ok(Self(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
