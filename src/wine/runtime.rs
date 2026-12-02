//! 运行时启动命令，以及 Proton compatdata 的稳定路径。

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

/// 启动器与退出清理共享同一次解析结果。`args` 放在游戏 exe 前面。
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Clone, Debug)]
pub struct RuntimeLaunch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub environment: BTreeMap<String, OsString>,
    pub wineserver: PathBuf,
    pub prefix: PathBuf,
}

#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use crate::config::{Config, GameConfig, WineConfig, WineRuntime, WineRuntimeKind};
#[cfg(unix)]
use crate::graphics::LaunchEnvironment;

#[cfg(unix)]
mod proton;
#[cfg(all(test, unix))]
mod tests;

#[cfg(unix)]
fn selected<'a>(
    wine: &'a WineConfig,
    game: &GameConfig,
) -> Result<Option<&'a WineRuntime>, String> {
    wine.runtime(
        game.wine_runtime
            .as_deref()
            .or(wine.default_runtime.as_deref()),
    )
}

/// 只计算路径。启动、存档预览和同步都可以在 pfx 首次建立之前调用。
/// 显式路径可以直接指向 `pfx`，其余路径按 compatdata 根处理。初始化检查已有的普通 Wine 前缀。
#[cfg(unix)]
pub fn resolve_prefix_for_game(
    game: &GameConfig,
    config: &Config,
) -> Option<(PathBuf, super::PrefixSource)> {
    use super::PrefixSource;
    if game.custom_launcher_enabled {
        return None;
    }
    let runtime = selected(&config.wine, game).ok().flatten()?;
    let binding = runtime
        .prefix
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty());
    let game_prefix = game
        .wine_prefix
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty());
    if runtime.kind == WineRuntimeKind::Wine {
        return game_prefix
            .map(|p| (p.clone(), PrefixSource::Game))
            .or_else(|| binding.map(|p| (p.clone(), PrefixSource::Runtime)));
    }

    if let Some(prefix) = game_prefix.or(binding).or_else(|| {
        config
            .wine
            .prefix
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
    }) {
        let prefix = absolute_path(prefix);
        let pfx = if prefix.ends_with("pfx") {
            prefix
        } else {
            prefix.join("pfx")
        };
        return Some((pfx, PrefixSource::Proton));
    }

    // 有些调用点持有档案的 clone。先找原对象，再按建档时间与原始 exe 路径认回同一条。
    let id = config
        .games
        .iter()
        .find(|(_, entry)| std::ptr::eq(*entry, game))
        .or_else(|| {
            config
                .games
                .iter()
                .filter(|(_, entry)| {
                    entry.created_at == game.created_at && entry.exe_path == game.exe_path
                })
                .min_by_key(|(id, _)| *id)
        })
        .map(|(id, _)| id.as_str());
    let mut base = absolute_path(&crate::config::data_dir()).join("compatdata");
    match id {
        Some(id) => base.push(format!("game-{}", encode_component(id.as_bytes()))),
        None => {
            base.push(format!(
                "unregistered-{}-{}",
                game.created_at.timestamp(),
                game.created_at.timestamp_subsec_nanos(),
            ));
        }
    }
    Some((base.join("pfx"), PrefixSource::Proton))
}

#[cfg(unix)]
fn encode_component(bytes: &[u8]) -> String {
    use blake2::{Blake2b256, Digest};

    // ID 可能来自手写 TOML。固定长度的摘要保留每档独立路径，避免路径分隔符和文件名长度限制。
    Blake2b256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(unix)]
fn absolute_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 使用 [`super::resolve_prefix`] 的结果准备启动。游戏与运行时环境在实际 spawn 前合并，
/// `RuntimeLaunch::environment` 应最后应用，确保运行时和 pfx 与退出清理一致。
#[cfg(unix)]
pub async fn prepare(
    wine: &WineConfig,
    game: &GameConfig,
    game_dir: &Path,
    prefix: PathBuf,
    environment: &LaunchEnvironment,
) -> Result<RuntimeLaunch, String> {
    let runtime = selected(wine, game)?;
    let (program, wineserver) = match runtime {
        Some(runtime) if runtime.kind == WineRuntimeKind::Proton => {
            return proton::prepare(&runtime.path, game_dir, prefix, environment).await;
        }
        Some(runtime) => {
            let program = executable(&runtime.path, "Wine")?;
            let wineserver =
                registered_wineserver(&program, std::env::var_os(super::WINESERVER_ENV))?;
            (program, wineserver)
        }
        None => {
            let program = crate::util::executor::find_binary("wine")
                .ok_or_else(|| "找不到系统 wine，请检查安装和 PATH".to_string())?;
            let configured = super::wineserver_binary();
            let wineserver = which::which(&configured).unwrap_or(configured);
            (program, wineserver)
        }
    };
    let mut environment = BTreeMap::from([("WINEPREFIX".into(), prefix.clone().into_os_string())]);
    if runtime.is_some() {
        environment.insert("WINESERVER".into(), wineserver.clone().into_os_string());
    }
    Ok(RuntimeLaunch {
        program,
        args: Vec::new(),
        environment,
        wineserver,
        prefix,
    })
}

#[cfg(unix)]
fn executable(path: &Path, label: &str) -> Result<PathBuf, String> {
    let path = absolute_path(path);
    which::which(&path)
        .map_err(|error| format!("找不到可执行的 {label}（{}）：{error}", path.display()))
}

#[cfg(unix)]
fn registered_wineserver(program: &Path, configured: Option<OsString>) -> Result<PathBuf, String> {
    let sibling = program.with_file_name("wineserver");
    match executable(&sibling, "Wine 的 wineserver") {
        Ok(binary) => Ok(binary),
        Err(error) => match configured {
            Some(path) => which::which(&path).map_err(|fallback| {
                format!(
                    "{error}；{}（{}）不可执行：{fallback}",
                    super::WINESERVER_ENV,
                    Path::new(&path).display()
                )
            }),
            None => Err(error),
        },
    }
}
