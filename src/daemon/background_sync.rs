//! 后台同步排队、汇总与前台优先。存档的实际对账在 `sync_rpc::background`。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard, RwLock, watch};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Policy {
    pub enabled: bool,
    pub signature: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Issue {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub detail: String,
}

#[derive(Default)]
struct Queue {
    policy: Option<Policy>,
    stopped: bool,
    generation: u64,
    running: bool,
    focused: Option<String>,
    // 只有完成才移除，进行中的游戏仍在这张表里，重复的 start/focus 不会重排它。
    pending: BTreeSet<String>,
    revision: u64,
    issues: BTreeMap<String, Issue>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ForegroundState {
    pub epoch: u64,
    pending: usize,
}

#[derive(Default)]
pub(super) struct BackgroundSync {
    queue: Mutex<Queue>,
    gate: AsyncMutex<()>,
    foreground: watch::Sender<ForegroundState>,
    focus_changed: watch::Sender<()>,
    pub target: RwLock<()>,
}

pub(super) struct Foreground<'a> {
    _gate: MutexGuard<'a, ()>,
    _reservation: Reservation<'a>,
}

// 等锁的 IPC 任务也算前台；取消请求时自动撤销预留。
struct Reservation<'a>(&'a watch::Sender<ForegroundState>);

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|state| state.pending -= 1);
    }
}

impl BackgroundSync {
    pub(super) fn is_busy(&self) -> bool {
        self.foreground.borrow().pending != 0 || self.queue.lock().unwrap().running
    }

    pub(super) fn status(&self) -> Value {
        let queue = self.queue.lock().unwrap();
        json!({
            "running": queue.running,
            "revision": queue.revision,
            "issues": queue.issues.values().collect::<Vec<_>>(),
        })
    }

    pub(super) fn start(&self, policy: Policy, ids: BTreeSet<String>) -> Option<u64> {
        let mut queue = self.queue.lock().unwrap();
        queue.reset_if_changed(&policy);
        if queue.running || queue.stopped {
            return None;
        }
        let previous = queue.issues.len();
        queue.issues.retain(|id, _| ids.contains(id));
        if queue.issues.len() != previous {
            queue.revision += 1;
        }
        if ids.is_empty() {
            return None;
        }
        queue.generation += 1;
        queue.running = true;
        queue.pending = ids;
        Some(queue.generation)
    }

    pub(super) fn update_policy(&self, policy: &Policy) {
        self.queue.lock().unwrap().reset_if_changed(policy);
    }

    pub(super) fn stop(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.stopped = true;
        queue.running = false;
        queue.pending.clear();
    }

    pub(super) fn focus(&self, id: &str) {
        let mut queue = self.queue.lock().unwrap();
        if queue.focused.as_deref() != Some(id) {
            queue.focused = Some(id.to_owned());
            if queue.pending.contains(id) {
                self.focus_changed.send_replace(());
            }
        }
    }

    pub(super) fn watch_focus(&self) -> watch::Receiver<()> {
        self.focus_changed.subscribe()
    }

    pub(super) fn game_changed(&self, id: &str) {
        let mut queue = self.queue.lock().unwrap();
        if queue.issues.remove(id).is_some() {
            queue.revision += 1;
        }
    }

    pub(super) fn next(&self, generation: u64) -> Option<String> {
        let queue = self.queue.lock().unwrap();
        if !queue.running || queue.generation != generation {
            return None;
        }
        queue
            .focused
            .as_ref()
            .filter(|id| queue.pending.contains(*id))
            .or_else(|| queue.pending.first())
            .cloned()
    }

    pub(super) fn complete(&self, generation: u64, id: &str, issue: Option<Issue>) {
        let mut queue = self.queue.lock().unwrap();
        if !queue.running || queue.generation != generation || !queue.pending.remove(id) {
            return;
        }
        if queue.issues.get(id) != issue.as_ref() {
            match issue {
                Some(issue) => {
                    queue.issues.insert(id.to_owned(), issue);
                }
                None => {
                    queue.issues.remove(id);
                }
            }
            queue.revision += 1;
        }
        queue.running = !queue.pending.is_empty();
        if !queue.running {
            queue.revision += 1;
        }
    }

    pub(super) async fn foreground(&self) -> Foreground<'_> {
        self.foreground.send_modify(|state| {
            state.pending += 1;
            state.epoch += 1;
        });
        let reservation = Reservation(&self.foreground);
        Foreground {
            _gate: self.gate.lock().await,
            _reservation: reservation,
        }
    }

    pub(super) async fn background(
        &self,
    ) -> (MutexGuard<'_, ()>, watch::Receiver<ForegroundState>) {
        let mut foreground = self.foreground.subscribe();
        loop {
            let gate = self.gate.lock().await;
            if foreground.borrow_and_update().pending == 0 {
                return (gate, foreground);
            }
            drop(gate);
            // sender 由 self 持有。
            foreground.changed().await.expect("foreground sender");
        }
    }
}

impl Queue {
    fn reset_if_changed(&mut self, policy: &Policy) {
        if self.policy.as_ref() == Some(policy) {
            return;
        }
        self.policy = Some(policy.clone());
        self.running = false;
        self.pending.clear();
        if !self.issues.is_empty() {
            self.issues.clear();
            self.revision += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(target: &str) -> Policy {
        Policy {
            enabled: true,
            signature: Some(target.to_owned()),
        }
    }

    #[test]
    fn focus_changes_order_without_requeueing_or_erasing_failures() {
        let queue = BackgroundSync::default();
        let ids = BTreeSet::from(["a".to_owned(), "b".to_owned()]);
        let generation = queue.start(policy("one"), ids.clone()).unwrap();
        queue.focus("b");
        assert_eq!(queue.next(generation).as_deref(), Some("b"));
        assert_eq!(queue.start(policy("one"), ids.clone()), None);
        queue.complete(
            generation,
            "b",
            Some(Issue {
                id: "b".into(),
                name: "B".into(),
                kind: "conflict",
                detail: "双方存档有变化".into(),
            }),
        );
        queue.focus("b");
        assert_eq!(queue.next(generation).as_deref(), Some("a"));
        queue.complete(generation, "a", None);
        assert_eq!(queue.status()["running"], false);
        assert_eq!(queue.status()["issues"][0]["id"], "b");
        let next_generation = queue.start(policy("one"), ids).unwrap();
        assert_ne!(next_generation, generation);
        assert_eq!(queue.status()["issues"][0]["id"], "b");
        queue.update_policy(&policy("two"));
        assert_eq!(queue.next(next_generation), None);
        assert_eq!(queue.status()["issues"], json!([]));
    }

    #[tokio::test]
    async fn foreground_is_signalled_before_waiting_for_the_commit_lock() {
        let queue = BackgroundSync::default();
        let (gate, mut reservations) = queue.background().await;
        let mut foreground = std::pin::pin!(queue.foreground());
        assert!(futures_util::poll!(&mut foreground).is_pending());
        assert!(reservations.has_changed().unwrap());
        assert_eq!(reservations.borrow_and_update().pending, 1);
        drop(gate);
        let foreground = foreground.await;
        let mut background = std::pin::pin!(queue.background());
        assert!(futures_util::poll!(&mut background).is_pending());
        drop(foreground);
        let (_gate, reservations) = background.await;
        assert_eq!(reservations.borrow().pending, 0);
    }
}
