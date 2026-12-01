//! 所有自动下载按开始时间共享一个 60 秒窗口，成功和失败均按目标复用。
//! 显式刷新和包校验失败可强刷。索引发布时的合并读取属于写入事务。

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::sync::index_cache::CachedIndex;

const DOWNLOAD_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadMode {
    Automatic,
    Force,
}

#[derive(Clone, Debug)]
pub(super) enum ReadError {
    Failed(String),
    WaitUntil(Instant),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => f.write_str(error),
            Self::WaitUntil(_) => f.write_str("已切换云目标，等待本分钟的自动索引下载间隔结束"),
        }
    }
}

pub(super) type ReadResult = Result<Arc<CachedIndex>, ReadError>;

#[derive(Default)]
pub(super) struct IndexDownload {
    last_start: Option<Instant>,
    result: Option<(String, ReadResult)>,
}

impl IndexDownload {
    pub(super) fn reuse(&self, signature: &str, now: Instant) -> Option<ReadResult> {
        let deadline = self.last_start? + DOWNLOAD_INTERVAL;
        if now >= deadline {
            return None;
        }
        Some(match &self.result {
            Some((target, result)) if target == signature => result.clone(),
            _ => Err(ReadError::WaitUntil(deadline)),
        })
    }

    pub(super) fn start(&mut self, now: Instant) {
        self.last_start = Some(now);
        self.result = None;
    }

    pub(super) fn finish(&mut self, signature: String, result: ReadResult) {
        self.result = Some((signature, result));
    }

    pub(super) fn error(&self, signature: &str) -> Option<String> {
        match &self.result {
            Some((target, Err(error))) if target == signature => Some(error.to_string()),
            _ => None,
        }
    }

    pub(super) fn target_changed(&mut self) {
        self.result = None;
    }

    pub(super) fn index_changed(&mut self, signature: &str, published: Option<CachedIndex>) {
        if let Some((target, result @ Ok(_))) = &mut self.result
            && target == signature
        {
            *result = match published {
                Some(index) => Ok(Arc::new(index)),
                None => Err(ReadError::Failed(
                    "云端存档已改动，等待下一次严格索引读取".into(),
                )),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_and_target_switches_share_the_global_minute() {
        let start = Instant::now();
        let mut download = IndexDownload::default();
        download.start(start);
        download.finish("a".into(), Err(ReadError::Failed("offline".into())));
        download.index_changed("a", Some(CachedIndex::new("a", None)));
        let inside = start + Duration::from_secs(59);
        assert!(
            matches!(download.reuse("a", inside), Some(Err(ReadError::Failed(error))) if error == "offline")
        );
        assert!(
            matches!(download.reuse("b", inside), Some(Err(ReadError::WaitUntil(deadline))) if deadline == start + DOWNLOAD_INTERVAL)
        );
        download.target_changed();
        assert!(matches!(
            download.reuse("a", inside),
            Some(Err(ReadError::WaitUntil(_)))
        ));
        assert!(download.reuse("b", start + DOWNLOAD_INTERVAL).is_none());
    }
}
