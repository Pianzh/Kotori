//! GE-Proton 的初始化、升级和启动参数。

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use super::{RuntimeLaunch, absolute_path, encode_component, executable};
use crate::config::ConfigLock;
use crate::graphics::LaunchEnvironment;

const RECORD: &str = ".kotori-proton-runtime";
const INIT_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) async fn prepare(
    root: &Path,
    game_dir: &Path,
    prefix: PathBuf,
    environment: &LaunchEnvironment,
) -> Result<RuntimeLaunch, String> {
    let root = absolute_path(root);
    let program = executable(&root.join("proton"), "GE-Proton")?;
    let compatdata = prefix
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty() && prefix.ends_with("pfx"))
        .ok_or_else(|| {
            format!(
                "Proton 前缀必须是 compatdata 下的 pfx：{}",
                prefix.display()
            )
        })?;

    let mut init = Command::new(&program);
    environment.apply(&mut init);
    let mut bin = root.join("files/bin");
    let arm_bin = root.join("files/bin-arm64");
    if cfg!(target_arch = "aarch64") && arm_bin.is_dir() && use_arm64(&init) {
        bin = arm_bin;
    } else if !bin.is_dir() {
        bin = root.join("dist/bin");
    }
    let loader = executable(&bin.join("wine"), "GE-Proton 的 wine")?;
    let wineserver = executable(&bin.join("wineserver"), "GE-Proton 的 wineserver")?;

    let game_dir = absolute_path(game_dir);
    let environment = BTreeMap::from([
        (
            "STEAM_COMPAT_DATA_PATH".into(),
            compatdata.as_os_str().into(),
        ),
        (
            "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
            compatdata.join("steam-client").into_os_string(),
        ),
        (
            "STEAM_COMPAT_INSTALL_PATH".into(),
            game_dir.as_os_str().into(),
        ),
        (
            "STEAM_COMPAT_LIBRARY_PATHS".into(),
            game_dir.as_os_str().into(),
        ),
        ("SteamAppId".into(), "0".into()),
        ("SteamGameId".into(), "0".into()),
        ("STEAM_COMPAT_APP_ID".into(), "0".into()),
        ("PROTONPATH".into(), root.as_os_str().into()),
        ("GAMEID".into(), "umu-default".into()),
        ("UMU_ID".into(), "umu-default".into()),
        ("UMU_USE_STEAM".into(), "0".into()),
        ("STORE".into(), OsString::new()),
        ("WINEPREFIX".into(), prefix.as_os_str().into()),
        ("WINESERVER".into(), wineserver.as_os_str().into()),
    ]);
    // getcompatpath 会准备和升级 prefix，再通过 winepath 转换路径。
    // Valve Proton 的 run 会尝试通过 steam.exe 启动，即使调用方只想初始化。
    init.envs(&environment)
        .arg("getcompatpath")
        .arg(compatdata)
        .current_dir(game_dir)
        .stdin(Stdio::null())
        .kill_on_drop(true);

    let compatdata = compatdata.to_path_buf();
    let record = compatdata.join(RECORD);
    let signature = runtime_signature(&root, [&program, &loader, &wineserver])?;
    // 即便调用方取消，初始化和落盘仍留在同一个任务和锁内完成。
    tokio::spawn(initialize(compatdata, record, signature, init))
        .await
        .map_err(|error| format!("GE-Proton 初始化任务异常退出：{error}"))??;
    Ok(RuntimeLaunch {
        program,
        args: vec!["runinprefix".into()],
        environment,
        wineserver,
        prefix,
    })
}

fn use_arm64(command: &Command) -> bool {
    match command
        .as_std()
        .get_envs()
        .find(|(name, _)| *name == "PROTON_USE_ARM64")
    {
        Some((_, value)) => value.is_none_or(|value| value == "1"),
        None => std::env::var_os("PROTON_USE_ARM64").is_none_or(|value| value == "1"),
    }
}

fn runtime_signature(root: &Path, binaries: [&PathBuf; 3]) -> Result<String, String> {
    let mut stamp = Vec::new();
    for binary in binaries {
        let metadata = fs::metadata(binary)
            .map_err(|error| format!("无法读取 GE-Proton 文件 {}：{error}", binary.display()))?;
        stamp.extend_from_slice(binary.as_os_str().as_encoded_bytes());
        // 路径中不会有 NUL，固定宽度字段不会拼出模棱两可的记录。
        stamp.push(0);
        stamp.extend(metadata.ino().to_le_bytes());
        stamp.extend(metadata.dev().to_le_bytes());
        stamp.extend(metadata.len().to_le_bytes());
        stamp.extend(metadata.mtime().to_le_bytes());
        stamp.extend(metadata.mtime_nsec().to_le_bytes());
    }
    if let Some(version) = read_if_exists(&root.join("version"))? {
        stamp.extend(version);
    }
    Ok(encode_component(&stamp))
}

async fn initialize(
    compatdata: PathBuf,
    record: PathBuf,
    signature: String,
    mut init: Command,
) -> Result<(), String> {
    validate_compatdata(&compatdata)?;
    let lock_path = record.clone();
    let _lock = tokio::task::spawn_blocking(move || ConfigLock::acquire(&lock_path))
        .await
        .map_err(|error| format!("Proton 前缀加锁失败：{error}"))?
        .map_err(|error| {
            format!(
                "无法锁定 Proton compatdata {}：{error}",
                compatdata.display()
            )
        })?;
    validate_compatdata(&compatdata)?;
    let drive_c = compatdata.join("pfx/drive_c");
    let previous = read_if_exists(&record)?;
    if previous.is_none()
        && drive_c.is_dir()
        && !compatdata.join("version").is_file()
        && !drive_c.join("users/steamuser").is_dir()
    {
        return Err(format!(
            "已有普通 Wine 前缀 {}，请为 Proton 选择独立的 compatdata",
            compatdata.join("pfx").display()
        ));
    }
    let steam_client = compatdata.join("steam-client");
    fs::create_dir_all(&steam_client).map_err(|error| {
        format!(
            "无法创建 Proton 的 Steam 客户端目录 {}：{error}",
            steam_client.display()
        )
    })?;
    if drive_c.is_dir() && previous.as_deref() == Some(signature.as_bytes()) {
        return Ok(());
    }

    // 先原子记录待初始化。失败、崩溃或残留 pfx 都会在下次重试。
    write_record(&record, b"pending")?;
    let output = tokio::time::timeout(INIT_TIMEOUT, init.output())
        .await
        .map_err(|_| format!("GE-Proton 初始化超时（{}）", compatdata.display()))?
        .map_err(|error| {
            format!(
                "无法启动 GE-Proton 初始化（{}）：{error}",
                compatdata.display()
            )
        })?;
    if !output.status.success() {
        let stderr = &output.stderr[output.stderr.len().saturating_sub(4096)..];
        return Err(format!(
            "GE-Proton 初始化失败（{}，{}）：{}",
            compatdata.display(),
            output.status,
            String::from_utf8_lossy(stderr).trim()
        ));
    }
    validate_compatdata(&compatdata)?;
    if !drive_c.is_dir() {
        return Err(format!("GE-Proton 初始化未生成 {}", drive_c.display()));
    }
    write_record(&record, signature.as_bytes())
}

fn validate_compatdata(compatdata: &Path) -> Result<(), String> {
    for name in [
        "drive_c",
        "dosdevices",
        "system.reg",
        "user.reg",
        "userdef.reg",
    ] {
        let path = compatdata.join(name);
        if metadata_if_exists(&path)?.is_some() {
            return Err(format!(
                "{} 是普通 Wine 前缀，请为 Proton 选择独立的 compatdata 或其 pfx",
                compatdata.display()
            ));
        }
    }
    for name in ["steam-client", "pfx", "pfx/drive_c"] {
        let path = compatdata.join(name);
        if metadata_if_exists(&path)?.is_some_and(|meta| !meta.is_dir()) {
            return Err(format!(
                "Proton 需要独立的目录，路径不可用：{}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn metadata_if_exists(path: &Path) -> Result<Option<fs::Metadata>, String> {
    optional_file(path, fs::symlink_metadata(path))
}

fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>, String> {
    optional_file(path, fs::read(path))
}

fn optional_file<T>(path: &Path, result: io::Result<T>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("无法读取 {}：{error}", path.display())),
    }
}

fn write_record(path: &Path, contents: &[u8]) -> Result<(), String> {
    let temp = path.with_extension(uuid::Uuid::new_v4().to_string());
    let mut file = fs::File::create_new(&temp)
        .map_err(|error| format!("无法创建 Proton 初始化记录 {}：{error}", temp.display()))?;
    let write = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    let result = write.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|error| format!("无法保存 Proton 初始化记录 {}：{error}", path.display()))
}
