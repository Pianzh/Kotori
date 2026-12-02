//! 握手成功后，GUI 才开始载入游戏库和启动后台同步。

use std::future::Future;
use std::io::ErrorKind;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use crate::rpc::{Connection, PROTOCOL_REVISION};

use super::*;

const RPC_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);
const IDLE_RECHECK: Duration =
    crate::sync::runner::SETTLE_DELAY.saturating_add(Duration::from_millis(350));
pub(super) const ROOT_UNSUPPORTED: &str =
    "当前运行的后台服务不支持根目录白名单，请重启为与界面相同的版本后重试";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StartupState {
    Pending,
    Checking,
    Deferred,
    Ready,
    Failed,
}

#[derive(Debug, Clone)]
pub(crate) enum StartupOutcome {
    Ready(Vec<UiGame>),
    Deferred(&'static str),
    Busy,
}

impl App {
    pub(super) fn begin_daemon_startup(&mut self) -> Task<Message> {
        if self.daemon_paused || self.daemon_startup == StartupState::Checking {
            return Task::none();
        }
        self.daemon_startup = StartupState::Checking;
        let socket = self.daemon_socket.clone();
        let paused = self.startup_paused.clone();
        Task::perform(connect(socket, paused), Message::DaemonStartupFinished)
    }

    /// 只有尚待连接或换代的服务才安排下一次握手，成功、暂停、失败都会结束重试。
    pub(super) fn retry_daemon_startup(&mut self) -> Task<Message> {
        if self.daemon_paused
            || !matches!(
                self.daemon_startup,
                StartupState::Pending | StartupState::Deferred
            )
        {
            return Task::none();
        }
        self.retry_attempts = self.retry_attempts.saturating_add(1);
        if self.retry_attempts > MAX_AUTO_RETRIES {
            if self.daemon_startup == StartupState::Deferred {
                self.service_msg = Some(FormMsg::ok("后台服务仍未就绪，稍后可切换页面重试"));
            }
            return Task::none();
        }
        let delay = retry_delay(self.retry_attempts);
        Task::perform(async move { tokio::time::sleep(delay).await }, |_| {
            Message::DaemonStartupRequested
        })
    }

    pub(super) fn set_daemon_paused(&mut self, paused: bool) {
        self.daemon_paused = paused;
        self.startup_paused.store(paused, Ordering::Release);
        if !paused {
            self.daemon_stopped_at = None;
        }
    }

    pub(super) fn send_manual_stop(&mut self, allow_absent: bool) -> Task<Message> {
        let socket = self.daemon_socket.clone();
        self.activity(
            "停止后台服务",
            async move {
                let mut connection = match Connection::open(&socket).await {
                    Ok(connection) => connection,
                    Err(error) if allow_absent && endpoint_missing(&error) => {
                        return Ok("后台服务已停止".into());
                    }
                    Err(error) => return Err(crate::rpc::connection_error(error)),
                };
                shutdown(&mut connection).await?;
                drop(connection);
                wait_for_release(&socket, false).await?;
                Ok("后台服务已停止".into())
            },
            Message::ServiceStopped,
        )
    }

    pub(super) fn daemon_startup_finished(
        &mut self,
        result: Result<StartupOutcome, String>,
    ) -> Task<Message> {
        self.loading = false;
        if self.daemon_paused {
            self.daemon_startup = StartupState::Pending;
            if self.service_busy {
                return self.send_manual_stop(true);
            }
            return Task::none();
        }
        let manual = std::mem::take(&mut self.service_busy);
        match result {
            Ok(StartupOutcome::Ready(games)) => {
                self.daemon_startup = StartupState::Ready;
                self.service_msg = manual.then(|| FormMsg::ok("后台服务已启动"));
                let initial = self.update(Message::GamesLoaded(Ok(games)));
                let tab_data = if self.tab == Tab::Games {
                    Task::none() // 握手已经在同一连接上读过游戏库。
                } else {
                    self.load_tab_data()
                };
                let wine = if matches!(self.tab, Tab::Settings | Tab::Sync) {
                    Task::none()
                } else {
                    Task::perform(load_wine_status(), Message::WineStatusLoaded)
                };
                Task::batch([initial, tab_data, wine])
            }
            Ok(StartupOutcome::Deferred(reason)) => {
                self.daemon_startup = StartupState::Deferred;
                self.service_msg = Some(FormMsg::ok(reason));
                self.retry_daemon_startup()
            }
            Ok(StartupOutcome::Busy) => {
                self.daemon_startup = StartupState::Deferred;
                self.daemon_connected = Some(true);
                self.service_msg = Some(FormMsg::ok(
                    "旧后台服务正在运行游戏或同步存档，稍后重试升级",
                ));
                self.retry_daemon_startup()
            }
            Err(error) => {
                // 等待空闲可以反复观察；已经失败的关停或启动只能由用户再尝试。
                self.daemon_startup = StartupState::Failed;
                self.daemon_connected = Some(false);
                self.service_msg = Some(FormMsg::error(error.clone()));
                self.set_error(error)
            }
        }
    }
}

async fn status(connection: &mut Connection) -> Result<Value, String> {
    tokio::time::timeout(RPC_TIMEOUT, connection.call("daemon.status", None))
        .await
        .map_err(|_| "后台服务版本握手超时")?
}

fn compatible(status: &Value) -> Result<bool, String> {
    if status["running"].as_bool() != Some(true) {
        return Err("后台服务返回了无效状态，无法确认协议版本".into());
    }
    match status.get("protocol_revision") {
        None => Ok(false),
        Some(revision) => revision
            .as_u64()
            .map(|rev| rev >= PROTOCOL_REVISION)
            .ok_or_else(|| "后台服务返回了无效的协议版本".into()),
    }
}

/// 预览/保存使用同一条连接核对能力并操作，避免换实例时把白名单发给旧服务。
pub(super) async fn root_save_call(
    socket: &Path,
    method: &str,
    params: serde_json::Map<String, Value>,
) -> Result<Value, String> {
    compatible_call(socket, method, Some(params), ROOT_UNSUPPORTED).await
}

pub(super) async fn compatible_call(
    socket: &Path,
    method: &str,
    params: Option<serde_json::Map<String, Value>>,
    unsupported: &str,
) -> Result<Value, String> {
    let mut connection = Connection::open(socket)
        .await
        .map_err(crate::rpc::connection_error)?;
    if !compatible(&status(&mut connection).await?)? {
        return Err(unsupported.into());
    }
    connection.call(method, params).await
}

async fn probe(socket: &Path) -> Result<Option<(Connection, Value)>, String> {
    let mut connection = match Connection::open(socket).await {
        Ok(connection) => connection,
        Err(error) if endpoint_missing(&error) => return Ok(None),
        Err(error) => return Err(crate::rpc::connection_error(error)),
    };
    let info = status(&mut connection).await?;
    Ok(Some((connection, info)))
}

fn endpoint_missing(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::ConnectionRefused
    )
}

async fn shutdown(connection: &mut Connection) -> Result<(), String> {
    let response = tokio::time::timeout(SHUTDOWN_TIMEOUT, connection.call("daemon.shutdown", None))
        .await
        .map_err(|_| "关闭后台服务超时")??;
    if response["success"].as_bool() != Some(true) {
        return Err("后台服务没有确认关停".into());
    }
    Ok(())
}

fn has_sync_staging(work_dir: &Path) -> Result<bool, String> {
    let entries = match std::fs::read_dir(work_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "无法确认同步暂存目录 {}：{error}",
                work_dir.display()
            ));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("无法核对同步暂存：{error}"))?;
        if crate::sync::runner::is_sync_staging_dir(&entry)
            .map_err(|error| format!("无法核对同步暂存：{error}"))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn busy(info: &Value, work_dir: &Path) -> Result<bool, String> {
    let sessions = info["sessions"]
        .as_array()
        .ok_or("无法确认旧后台服务是否有游戏在运行")?;
    let background_running = match info.get("background_sync") {
        None => false,
        Some(value) => value["running"]
            .as_bool()
            .ok_or("无法确认旧后台服务的同步状态")?,
    };
    let sync_busy = match info.get("sync_busy") {
        None => false,
        Some(value) => value.as_bool().ok_or("无法确认旧后台服务的同步状态")?,
    };
    if !sessions.is_empty() || background_running || sync_busy || has_sync_staging(work_dir)? {
        return Ok(true);
    }
    // 便携版可能由另一个目录的可执行文件启动，暂存跟随其配置目录。
    if let Some(config_dir) = info["config_path"]
        .as_str()
        .and_then(|path| Path::new(path).parent())
    {
        let portable_work = config_dir.join("data").join("sync");
        if portable_work != work_dir {
            return has_sync_staging(&portable_work);
        }
    }
    Ok(false)
}

async fn boot_daemon(socket: PathBuf) -> Result<(), String> {
    tokio::task::spawn_blocking(move || crate::daemon::ensure_running(&socket))
        .await
        .map_err(|error| format!("启动守护进程的任务失败：{error}"))?
        .map_err(|error| error.to_string())
}

async fn connect(socket: PathBuf, paused: Arc<AtomicBool>) -> Result<StartupOutcome, String> {
    connect_with(
        &socket,
        &crate::sync::runner::default_work_dir(),
        &paused,
        || boot_daemon(socket.clone()),
    )
    .await
}

async fn connect_with<F, Fut>(
    socket: &Path,
    work_dir: &Path,
    paused: &AtomicBool,
    boot: F,
) -> Result<StartupOutcome, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let Some(_lock) = crate::daemon::try_gui_startup_lock(socket)
        .map_err(|error| format!("无法协调后台服务启动：{error}"))?
    else {
        return Ok(StartupOutcome::Deferred(
            "另一个界面正在连接后台服务，稍后会自动重试",
        ));
    };
    let active = |paused: &AtomicBool| !paused.load(Ordering::Acquire);
    let paused_outcome = || Ok(StartupOutcome::Deferred("后台服务自动连接已暂停"));
    if !active(paused) {
        return paused_outcome();
    }
    if let Some((mut connection, info)) = probe(socket).await? {
        if compatible(&info)? {
            return load_library(connection).await;
        }
        // 先让旧服务持续空闲一段时间，覆盖游戏退出后等待落盘的时间。
        // 旧协议没有原子空闲关停，也不能报告还未创建暂存目录的同步任务。
        let deadline = tokio::time::Instant::now() + IDLE_RECHECK;
        let mut latest = info;
        loop {
            if compatible(&latest)? {
                return load_library(connection).await;
            }
            if busy(&latest, work_dir)? {
                return Ok(StartupOutcome::Busy);
            }
            if !active(paused) {
                return paused_outcome();
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(250))).await;
            latest = status(&mut connection).await?;
        }
        if !active(paused) {
            return paused_outcome();
        }
        // 在核对过的连接上关停，端点同时换人时不会关掉替代实例。
        shutdown(&mut connection)
            .await
            .map_err(|error| format!("无法关闭旧后台服务：{error}"))?;
        drop(connection);
        if let Some(connection) = wait_for_release(socket, true).await? {
            return load_library(connection).await;
        }
    }
    if !active(paused) {
        return paused_outcome();
    }
    boot().await?;
    let (connection, info) = probe(socket).await?.ok_or("后台服务启动后无法连通")?;
    if !compatible(&info)? {
        return Err("重连后服务协议仍不兼容，请使用与界面相同版本的后台服务".into());
    }
    load_library(connection).await
}

async fn load_library(mut connection: Connection) -> Result<StartupOutcome, String> {
    let value = tokio::time::timeout(RPC_TIMEOUT, connection.call("game.list", None))
        .await
        .map_err(|_| "读取游戏库超时")??;
    Ok(StartupOutcome::Ready(parse_games(&value)?))
}

#[cfg(all(test, unix))]
mod tests;

async fn wait_for_release(
    socket: &Path,
    accept_replacement: bool,
) -> Result<Option<Connection>, String> {
    tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
        loop {
            let released = crate::daemon::daemon_lock_released(socket)
                .map_err(|error| format!("无法确认旧后台服务已释放端点：{error}"))?;
            match probe(socket).await {
                Ok(Some((connection, info))) if accept_replacement && compatible(&info)? => {
                    return Ok(Some(connection));
                }
                Ok(None) if released => return Ok(None),
                // 旧实例退出时，已接受的连接也可能在下一秒被关闭。
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    })
    .await
    .map_err(|_| "旧后台服务未在限时内释放端点，已停止自动升级")?
}
