//! 检查全局默认 Wine / Proton，不创建或更新 prefix。

use std::path::Path;

use super::distro::Distro;
use super::probes::{self, Ran, first_line};
use super::{Check, Level};
use crate::config::{EnvironmentOverride, LaunchConfig, WineConfig, WineRuntimeKind};

const ID: &str = "wine";
const IMPACT: &str = "用于跟随全局默认运行时的 Windows 游戏";

pub(super) async fn check(distro: &Distro, launch: &LaunchConfig, wine: &WineConfig) -> Check {
    let runtime = match wine.runtime(wine.default_runtime.as_deref()) {
        Ok(Some(runtime)) => runtime,
        Ok(None) => return probes::wine(distro).await,
        Err(error) => return missing("Wine / Proton", error),
    };
    let kind = match runtime.kind {
        WineRuntimeKind::Wine => "Wine",
        WineRuntimeKind::Proton => "Proton",
    };
    let title = format!("{kind} · {}", runtime.name);
    let absolute_path = match std::path::absolute(&runtime.path) {
        Ok(path) => path,
        Err(error) => {
            return missing(
                &title,
                format!("无法解析运行时路径 {}：{error}", runtime.path.display()),
            );
        }
    };
    let path = absolute_path.as_path();
    let detail = match runtime.kind {
        WineRuntimeKind::Wine => {
            if !is_executable(path) {
                return missing_file(&title, path);
            }
            let wineserver = path.with_file_name("wineserver");
            if !is_executable(&wineserver)
                && !std::env::var_os(crate::wine::WINESERVER_ENV)
                    .is_some_and(|path| which::which(path).is_ok())
            {
                return missing_file(&title, &wineserver);
            }
            match probes::run(path, &["--version"]).await {
                Ran::Out(text) => format!("{}（{}）", first_line(&text, "已安装"), path.display()),
                Ran::Timeout => return degraded(&title, path, "的 `--version` 在 5 秒内没有回答"),
                Ran::Failed => return degraded(&title, path, "无法运行 `--version`"),
            }
        }
        // Proton 的入口可能初始化或更新 prefix。环境检查只验证启动所需的文件。
        WineRuntimeKind::Proton => {
            let bin = proton_bin(path, launch);
            let required = [
                path.join("proton"),
                bin.join("wine"),
                bin.join("wineserver"),
            ];
            if let Some(binary) = required.iter().find(|binary| !is_executable(binary)) {
                return missing_file(&title, binary);
            }
            format!("启动所需文件可用（{}）", path.display())
        }
    };
    Check::ready(ID, &title, detail, IMPACT)
}

fn proton_bin(root: &Path, launch: &LaunchConfig) -> std::path::PathBuf {
    let bin = root.join("files/bin");
    let arm_bin = root.join("files/bin-arm64");
    let use_arm64 = || match launch.environment.get("PROTON_USE_ARM64") {
        Some(EnvironmentOverride::Set(value)) => value == "1",
        Some(EnvironmentOverride::Unset) => true,
        None => std::env::var_os("PROTON_USE_ARM64").is_none_or(|value| value == "1"),
    };
    if cfg!(target_arch = "aarch64") && arm_bin.is_dir() && use_arm64() {
        arm_bin
    } else if bin.is_dir() {
        bin
    } else {
        root.join("dist/bin")
    }
}

fn is_executable(path: &Path) -> bool {
    which::which(path).is_ok()
}

fn missing_file(title: &str, path: &Path) -> Check {
    missing(title, format!("找不到可执行文件：{}", path.display()))
}

fn missing(title: &str, detail: String) -> Check {
    let mut check = Check::missing(ID, title, IMPACT, String::new());
    check.detail = detail;
    check
}

fn degraded(title: &str, path: &Path, detail: &str) -> Check {
    Check::degraded(
        ID,
        title,
        Level::Required,
        format!("{}{detail}", path.display()),
        IMPACT,
        String::new(),
    )
}
