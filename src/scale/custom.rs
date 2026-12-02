//! Run a custom launcher and follow the actual game independently of its lifetime.

mod target;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use super::direct::{Events, Sessions, register};
use super::{LaunchSpec, ScaleError, ScaleSession, SessionEvent, SessionKind};

const POLL: Duration = Duration::from_millis(150);
const APPEAR_TIMEOUT: Duration = Duration::from_secs(300);
const EXIT_GRACE: Duration = Duration::from_millis(500);
const STOP_GRACE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
enum State {
    Pending,
    Running,
    Finished,
    Failed(String),
}

type StopRequest = oneshot::Sender<Result<(), ScaleError>>;
struct TrackedProcess {
    entry: crate::process::ProcEntry,
    handle: std::io::Result<target::Process>,
    stop_requested: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Supervisor {
    stop: mpsc::Sender<StopRequest>,
    state: watch::Receiver<State>,
}

impl Supervisor {
    pub(crate) fn pending(&self) -> bool {
        matches!(*self.state.borrow(), State::Pending)
    }

    pub(super) async fn stop(&self) -> Result<(), ScaleError> {
        let (reply, receive) = oneshot::channel();
        if self.stop.send(reply).await.is_ok() {
            return receive.await.unwrap_or(Ok(()));
        }
        Ok(())
    }

    pub(super) async fn wait(&self) -> Result<(), ScaleError> {
        let mut state = self.state.clone();
        loop {
            match &*state.borrow_and_update() {
                State::Finished => return Ok(()),
                State::Failed(error) => return Err(ScaleError::StartFailed(error.clone())),
                State::Pending | State::Running => {}
            }
            state
                .changed()
                .await
                .map_err(|_| ScaleError::StartFailed("自定义启动器的监管任务已退出".into()))?;
        }
    }
}

pub(super) async fn start(
    sessions: &Sessions,
    events: &Events,
    spec: &LaunchSpec<'_>,
    launcher: &Path,
) -> Result<ScaleSession, ScaleError> {
    start_with_timeout(sessions, events, spec, launcher, APPEAR_TIMEOUT).await
}

async fn start_with_timeout(
    sessions: &Sessions,
    events: &Events,
    spec: &LaunchSpec<'_>,
    launcher: &Path,
    timeout: Duration,
) -> Result<ScaleSession, ScaleError> {
    let exe = std::fs::canonicalize(spec.exe).map_err(|error| {
        ScaleError::StartFailed(format!("无法解析目标游戏 {}：{error}", spec.exe))
    })?;
    let launcher = std::path::absolute(launcher).map_err(|error| {
        ScaleError::StartFailed(format!(
            "无法解析自定义启动器 {}：{error}",
            launcher.display()
        ))
    })?;
    let name = Path::new(spec.exe)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let matcher = target::Matcher::new(exe.clone(), name.clone(), spec.process_name);

    let mut sessions_guard = sessions.write().await;
    if sessions_guard.values().any(|session| {
        session.game_id.as_deref() == Some(spec.game_id)
            || session
                .exe_path
                .as_ref()
                .is_some_and(|path| crate::util::same_file(path, &exe))
    }) {
        return Err(ScaleError::StartFailed(
            "目标游戏已有会话，请先结束该会话".into(),
        ));
    }
    if !matcher
        .find()
        .map_err(|error| ScaleError::StartFailed(format!("无法检查目标游戏是否已在运行：{error}")))?
        .is_empty()
    {
        return Err(ScaleError::StartFailed(format!(
            "目标游戏已经在运行：{}",
            exe.display()
        )));
    }

    // On Windows std::process handles .bat and .cmd through cmd.exe with OS quoting.
    let mut command = Command::new(&launcher);
    command.current_dir(spec.game_dir);
    if let Some(environment) = spec.environment {
        environment.apply(&mut command);
    }
    #[cfg(unix)]
    if let Some(log) = spec.launch_log {
        log.note(&format!(
            "运行自定义启动器 {}，等待 {}。\n",
            launcher.display(),
            exe.display()
        ));
        log.attach(&mut command);
    }
    let child = command.spawn().map_err(|error| {
        ScaleError::StartFailed(format!(
            "无法执行自定义启动器 {}：{error}",
            launcher.display()
        ))
    })?;

    let (stop, stop_requests) = mpsc::channel(1);
    let (state, current_state) = watch::channel(State::Pending);
    let session = ScaleSession {
        session_id: uuid::Uuid::new_v4().to_string(),
        game_id: Some(spec.game_id.to_owned()),
        gamescope_pid: None,
        profile: spec.profile.clone(),
        output_size: (0, 0),
        runtime_ratio: 1.0,
        started_at: std::time::Instant::now(),
        process_group: None,
        process_name: Some(name),
        exe_path: Some(exe),
        wine_prefix: None,
        #[cfg(unix)]
        wineserver: None,
        watch_only: false,
        direct: true,
        custom: Some(Supervisor {
            stop,
            state: current_state,
        }),
    };
    register(&mut sessions_guard, events, &session);
    tokio::spawn(
        Monitor {
            sessions: sessions.clone(),
            events: events.clone(),
            session: session.clone(),
            launcher,
            matcher,
            state,
            stop_requests,
            #[cfg(unix)]
            launch_log: spec.launch_log.and_then(|log| log.try_clone().ok()),
        }
        .run(child, timeout),
    );
    Ok(session)
}

struct Monitor {
    sessions: Sessions,
    events: Events,
    session: ScaleSession,
    launcher: PathBuf,
    matcher: target::Matcher,
    state: watch::Sender<State>,
    stop_requests: mpsc::Receiver<StopRequest>,
    #[cfg(unix)]
    launch_log: Option<crate::logs::launch::LaunchLog>,
}

enum Completion {
    Ended,
    Cancelled(StopRequest),
    Failed(String),
}

impl Monitor {
    async fn run(mut self, mut child: Child, timeout: Duration) {
        let completion = self.follow(&mut child, timeout).await;
        let (kind, state, message, stop_reply) = match completion {
            Completion::Ended => (
                SessionKind::Ended,
                State::Finished,
                "目标游戏已退出".to_owned(),
                None,
            ),
            Completion::Cancelled(reply) => (
                SessionKind::Cancelled,
                State::Finished,
                "已停止等待目标游戏".to_owned(),
                Some(reply),
            ),
            Completion::Failed(message) => (
                SessionKind::Failed,
                State::Failed(message.clone()),
                message,
                None,
            ),
        };
        self.note(&message, kind == SessionKind::Failed);

        let mut sessions = self.sessions.write().await;
        sessions.remove(&self.session.session_id);
        self.state.send_replace(state);
        let _ = self.events.send(SessionEvent {
            session_id: self.session.session_id,
            game_id: self.session.game_id,
            kind,
        });
        drop(sessions);
        if let Some(reply) = stop_reply {
            let _ = reply.send(Ok(()));
        }
        drop(self.stop_requests);
        // A launcher may still be open after the game exits. Reap it independently.
        let _ = child.wait().await;
    }

    async fn follow(&mut self, child: &mut Child, timeout: Duration) -> Completion {
        let deadline = Instant::now() + timeout;
        let mut poll = tokio::time::interval(POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut launcher_result: Option<Result<ExitStatus, std::io::Error>> = None;
        let mut game_seen = false;
        let mut gone_since = None;
        let mut tracked = HashMap::new();
        let mut force_stop_at = None;
        loop {
            tokio::select! {
                Some(reply) = self.stop_requests.recv() => {
                    let result = self.stop_processes(child, &mut tracked);
                    if result.is_ok() && !game_seen {
                        return Completion::Cancelled(reply);
                    }
                    if tracked.values().any(|entry| entry.stop_requested) {
                        force_stop_at.get_or_insert_with(|| Instant::now() + STOP_GRACE);
                    }
                    let _ = reply.send(result);
                }
                result = child.wait(), if launcher_result.is_none() => {
                    self.note(&format!("启动器已退出（{}）", exit_detail(&result)), false);
                    launcher_result = Some(result);
                }
                _ = poll.tick() => {
                    if force_stop_at.is_some_and(|deadline| Instant::now() >= deadline) {
                        force_stop_at = None;
                        if let Err(error) = self.stop_target(&mut tracked, true) {
                            self.note(&error.to_string(), true);
                        }
                    }
                    match self.matcher.find() {
                        Ok(found) if !found.is_empty() => {
                            gone_since = None;
                            tracked.retain(|pid, _| found.iter().any(|entry| entry.pid == *pid));
                            for entry in &found {
                                tracked.entry(entry.pid).or_insert_with(|| TrackedProcess {
                                    entry: entry.clone(),
                                    handle: self.matcher.hold(entry),
                                    stop_requested: false,
                                });
                            }
                            if !game_seen {
                                game_seen = true;
                                self.note(&format!("已找到目标游戏 {}", self.matcher.path().display()), false);
                            }
                            if let Some(session) = self.sessions.write().await.get_mut(&self.session.session_id) {
                                session.gamescope_pid = Some(found[0].pid as u32);
                                if !matches!(*self.state.borrow(), State::Running) {
                                    self.state.send_replace(State::Running);
                                }
                            }
                        }
                        Ok(_) if game_seen => {
                            if gone_since.get_or_insert_with(Instant::now).elapsed() >= EXIT_GRACE {
                                return Completion::Ended;
                            }
                        }
                        result if Instant::now() >= deadline && !game_seen => {
                            let detail = match result {
                                Err(error) => format!("无法读取进程列表：{error}"),
                                Ok(_) => launcher_result.as_ref().map(exit_detail)
                                    .unwrap_or_else(|| "启动器仍在运行".into()),
                            };
                            return Completion::Failed(format!(
                                "等待 {} 秒后仍未找到目标游戏 {}（{detail}）",
                                timeout.as_secs(), self.matcher.path().display(),
                            ));
                        }
                        Err(error) => {
                            gone_since = None;
                            tracing::debug!("等待游戏进程时无法读取进程列表：{error}");
                        }
                        Ok(_) => {}
                    }
                }
            }
        }
    }

    fn stop_processes(
        &self,
        child: &mut Child,
        tracked: &mut HashMap<i32, TrackedProcess>,
    ) -> Result<(), ScaleError> {
        let failed = |error| ScaleError::StartFailed(format!("无法停止自定义启动会话：{error}"));
        // The owned Child safely identifies the launcher even when it has already exited.
        if child.try_wait().map_err(failed)?.is_none() {
            child.start_kill().map_err(failed)?;
        }
        // Cancel pending tracking without guessing which processes the launcher might have created.
        self.stop_target(tracked, false)
    }

    fn stop_target(
        &self,
        tracked: &mut HashMap<i32, TrackedProcess>,
        force: bool,
    ) -> Result<(), ScaleError> {
        let mut failure = None;
        for process in tracked.values_mut() {
            if force && !process.stop_requested {
                continue;
            }
            match self
                .matcher
                .stop(&process.entry, process.handle.as_ref(), force)
            {
                Ok(()) => process.stop_requested = true,
                Err(error) => {
                    failure = Some(ScaleError::StartFailed(format!(
                        "无法停止目标游戏进程 {}：{error}",
                        process.entry.pid,
                    )));
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn note(&self, message: &str, failed: bool) {
        let sid = &self.session.session_id;
        let launcher = self.launcher.display();
        if failed {
            tracing::warn!("自定义启动器 {launcher}（{sid}）：{message}");
        } else {
            tracing::info!("自定义启动器 {launcher}（{sid}）：{message}");
        }
        #[cfg(unix)]
        if let Some(log) = &self.launch_log {
            log.note(&format!("{message}。\n"));
        }
    }
}

fn exit_detail(result: &Result<ExitStatus, std::io::Error>) -> String {
    match result {
        Ok(status) => format!("启动器退出状态：{status}"),
        Err(error) => format!("读取启动器退出状态失败：{error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn custom_launcher_without_a_target_fails_without_an_ended_event() {
        let scratch =
            std::env::temp_dir().join(format!("kotori-launcher-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&scratch).unwrap();
        let exe = scratch.join("missing-process.exe");
        std::fs::write(&exe, "").unwrap();
        #[cfg(unix)]
        let launchers = [scratch.join("run.script")];
        #[cfg(windows)]
        let launchers = [
            scratch.join("run with spaces.bat"),
            scratch.join("run with spaces.cmd"),
        ];

        for launcher in launchers {
            let marker = scratch.join("zero-args");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(
                    &launcher,
                    "#!/bin/sh\n[ \"$#\" -eq 0 ] && touch zero-args\nexit 17\n",
                )
                .unwrap();
                std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            #[cfg(windows)]
            std::fs::write(
                &launcher,
                "@echo off\r\nif \"%~1\"==\"\" echo zero>zero-args\r\nexit /b 17\r\n",
            )
            .unwrap();

            let sessions = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
            let (events, mut receiver) = tokio::sync::broadcast::channel(4);
            let profile = crate::config::ScaleProfile::default_for();
            let spec = LaunchSpec {
                game_id: "without-target",
                exe: exe.to_str().unwrap(),
                args: &["must-not-be-passed".into()],
                game_dir: &scratch,
                profile: &profile,
                wine_prefix: None,
                environment: None,
                process_name: None,
                watch_only: false,
                direct_launch: false,
                custom_launcher: Some(&launcher),
                #[cfg(unix)]
                launch_log: None,
                #[cfg(unix)]
                gamescope_path: None,
                #[cfg(unix)]
                runtime: None,
            };
            let session =
                start_with_timeout(&sessions, &events, &spec, &launcher, Duration::from_secs(1))
                    .await
                    .unwrap();
            let error = session
                .custom
                .unwrap()
                .wait()
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("仍未找到目标游戏") && error.contains("17"),
                "{error}"
            );
            assert!(marker.is_file());
            assert_eq!(receiver.recv().await.unwrap().kind, SessionKind::Started);
            assert_eq!(receiver.recv().await.unwrap().kind, SessionKind::Failed);
            assert!(sessions.read().await.is_empty());
            std::fs::remove_file(marker).unwrap();
        }
        std::fs::remove_dir_all(scratch).unwrap();
    }
}
