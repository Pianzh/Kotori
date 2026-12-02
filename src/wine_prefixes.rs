//! kotori 用过的 wine prefix —— 注销 / 关机时的最后一道兜底。
//!
//! 一局游戏收尾时,每个会话都会对**自己那个** prefix 跑一次 `wineserver -k`
//! (见 [`crate::wine::close_prefix`])。那一步只覆盖"还活着、还归 kotori 管"的会话,
//! 而 2026-09-13 真机上卡关机的两个 `winedevice.exe` 说明了缺口在哪:
//!
//! - 它**无视 SIGTERM**,又待在自己的进程组里(`/proc/<pid>/stat` 里的 pgid 就是它自己),
//!   父进程早就没了(`PPid: 1`)⇒ **进程组击杀与进程树击杀都碰不到它**,
//!   唯一收得掉它的是 `wineserver -k`(2026-09-13 用真 wine 验证过:一发 `-k`,
//!   `winedevice.exe` ×2 与 `services.exe`/`plugplay.exe`/`explorer.exe` 一起消失);
//! - 一旦它是**某个已经死掉的 daemon** 留下的(SIGKILL、或者被顶掉),下一个 daemon
//!   根本不知道它存在 ⇒ 没人关它 ⇒ 注销 / 关机时 systemd 只能在这个 scope 上等满
//!   90 秒 `TimeoutStopSec`,用户看到的就是"关机卡住"。
//!
//! 所以这里把用过的 prefix 和启动时的 wineserver **记在数据目录里**。这是运行时状态:
//! 用户不该在 `config.toml` 里看到它,删掉它的代价只是丢掉这道兜底。
//!
//! ⚠ **只在这一条路上清扫**(收到 SIGTERM/SIGINT、把在跑的会话收完之后):
//! 名单里可能有用户自己也在用的 prefix,而"关掉自己用过的 prefix"在注销 / 关机那一刻
//! 正是想要的,在 `daemon.shutdown`(设置页的「停止服务」)那一刻就不是了 ——
//! 那两个出口分得很清(ADR-002 / ADR-017),这里跟它们保持一致。

use std::collections::HashSet;
use std::ffi::OsString;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 名单文件名,放在 [`crate::config::data_dir`] 里。
const FILE_NAME: &str = "wine-prefixes";
// 旧行以绝对 prefix 路径开头。新行加版本标记，JSON 对换行和非 UTF-8 路径无损。
const ENTRY_TAG: &str = "v2\t";

/// 整轮清扫的时间上限。
///
/// 单个 prefix 自己已经有 2 秒上限(`wine::WINESERVER_KILL_TIMEOUT`),但名单会长,
/// 不能让"收尾"变成新的卡住:关机时我们最多花这么久,剩下的交给 systemd 的超时。
const SWEEP_BUDGET: Duration = Duration::from_secs(20);

/// 记下 kotori 用哪个 wineserver 在哪个 prefix 下起过游戏。
///
/// 失败只记日志:记不住的代价是"下次关机可能留个残留",不该影响这一局开始。
#[cfg(unix)]
pub fn record(prefix: &Path, wineserver: Option<&Path>) {
    let dir = crate::config::data_dir();
    if let Err(err) = record_at(&dir, prefix, wineserver) {
        tracing::warn!(
            "记不住 wine prefix {}（{err}）—— 万一这局之后没机会收尾,关机时就没得兜底了",
            prefix.display()
        );
    }
}

/// [`record`] 的显式目录版(测试用它,不会碰到真机的数据目录)。
#[cfg(unix)]
fn record_at(dir: &Path, prefix: &Path, wineserver: Option<&Path>) -> std::io::Result<()> {
    let path = dir.join(FILE_NAME);
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err),
    };
    if entries(&existing).any(|(known_prefix, known_server)| {
        known_prefix == prefix && known_server.as_deref() == wineserver
    }) {
        return Ok(());
    }
    let entry = serde_json::to_string(&(prefix.as_os_str(), wineserver.map(Path::as_os_str)))?;
    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    std::fs::create_dir_all(dir)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(format!("{separator}{ENTRY_TAG}{entry}\n").as_bytes())
}

fn entries(text: &str) -> impl Iterator<Item = (PathBuf, Option<PathBuf>)> + '_ {
    text.lines().filter_map(|line| {
        if let Some(entry) = line.strip_prefix(ENTRY_TAG) {
            let (prefix, wineserver) =
                serde_json::from_str::<(OsString, Option<OsString>)>(entry).ok()?;
            Some((PathBuf::from(prefix), wineserver.map(PathBuf::from)))
        } else {
            let prefix = line.trim();
            (!prefix.is_empty()).then(|| (PathBuf::from(prefix), None))
        }
    })
}

/// 把名单上**还存在**的 prefix 逐个关掉,返回试了几个。
pub async fn close_all() -> usize {
    close_all_with(
        &crate::wine::wineserver_binary(),
        &crate::config::data_dir(),
    )
    .await
}

/// [`close_all`] 的显式版本(测试注入假 `wineserver` 与临时目录)。
pub async fn close_all_with(binary: &Path, dir: &Path) -> usize {
    // 文件不存在、读不了都当作没有条目，这份名单只用于关机兜底。
    let Ok(text) = std::fs::read_to_string(dir.join(FILE_NAME)) else {
        return 0;
    };
    let deadline = Instant::now() + SWEEP_BUDGET;
    let mut tried = 0;
    let mut seen = HashSet::new();
    for (prefix, wineserver) in entries(&text) {
        let wineserver = wineserver.unwrap_or_else(|| binary.to_path_buf());
        // 目录都没了 ⇒ 那儿不可能还有 server 在跑,省一次子进程。
        if !seen.insert((prefix.clone(), wineserver.clone())) || !prefix.is_dir() {
            continue;
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                "wine 残留没清完（{:?} 用尽），剩下的交给 systemd 的超时",
                SWEEP_BUDGET
            );
            break;
        }
        crate::wine::close_prefix_with(&wineserver, &prefix).await;
        tried += 1;
    }
    if tried > 0 {
        tracing::info!("尝试清理 {tried} 组用过的 wine prefix 和 wineserver（关机兜底）");
    }
    tried
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个会自己取名的临时目录,并行测试之间不会撞车。
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kotori-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 假的 `wineserver`:每被调用一次就往 `calls.txt` 追一行。
    fn recording_wineserver(dir: &Path) -> PathBuf {
        let script = dir.join("wineserver");
        crate::secrets::testing::write_executable(
            &script,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--kotori-warmup\" ]; then exit 0; fi\n\
                 echo \"args=$* prefix=$WINEPREFIX\" >> {}\n",
                dir.join("calls.txt").display()
            ),
        );
        script
    }

    #[test]
    #[cfg(unix)]
    fn a_prefix_and_server_pair_is_only_written_down_once() {
        let dir = scratch("prefixes-dedup");
        let prefix = dir.join("prefix");
        let first = dir.join("first/wineserver");
        let second = dir.join("second/wineserver");

        record_at(&dir, &prefix, Some(&first)).unwrap();
        record_at(&dir, &prefix, Some(&first)).unwrap();
        record_at(&dir, &prefix, Some(&second)).unwrap();

        let text = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(
            entries(&text).collect::<Vec<_>>(),
            vec![(prefix.clone(), Some(first)), (prefix, Some(second))]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn recording_a_pair_preserves_an_old_line_and_round_trips_path_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let dir = scratch("prefixes-old");
        let legacy = dir.join("old prefix");
        let prefix = dir.join("新\nprefix\t ");
        let server = dir.join(OsString::from_vec(b"wineserver\xff".to_vec()));
        let file = dir.join(FILE_NAME);
        std::fs::write(&file, legacy.as_os_str().as_encoded_bytes()).unwrap();

        record_at(&dir, &prefix, Some(&server)).unwrap();

        let text = std::fs::read_to_string(file).unwrap();
        assert_eq!(text.lines().next(), legacy.to_str());
        assert_eq!(
            entries(&text).collect::<Vec<_>>(),
            vec![(legacy, None), (prefix, Some(server))]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // 同 wine/tests.rs:假 wineserver 是 shell 脚本,Unix 限定。
    #[cfg(unix)]
    #[tokio::test]
    async fn the_sweep_closes_what_still_exists_and_skips_what_is_gone() {
        let dir = scratch("prefixes-sweep");
        let legacy_dir = dir.join("legacy-runtime");
        let first_dir = dir.join("first-runtime");
        let second_dir = dir.join("second-runtime");
        let legacy_server = recording_wineserver(&legacy_dir);
        let first_server = recording_wineserver(&first_dir);
        let second_server = recording_wineserver(&second_dir);
        let legacy = dir.join("legacy-prefix");
        let live = dir.join("live-prefix");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(dir.join(FILE_NAME), format!("{}\n", legacy.display())).unwrap();
        record_at(&dir, &legacy, Some(&legacy_server)).unwrap();
        record_at(&dir, &live, Some(&first_server)).unwrap();
        record_at(&dir, &live, Some(&second_server)).unwrap();
        record_at(&dir, &dir.join("deleted-prefix"), Some(&first_server)).unwrap();

        let tried = close_all_with(&legacy_server, &dir).await;

        assert_eq!(tried, 3);
        for (runtime_dir, prefix) in [
            (&legacy_dir, &legacy),
            (&first_dir, &live),
            (&second_dir, &live),
        ] {
            let calls = std::fs::read_to_string(runtime_dir.join("calls.txt")).unwrap();
            assert_eq!(calls, format!("args=-k prefix={}\n", prefix.display()));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn an_empty_list_runs_no_helper_at_all() {
        let dir = scratch("prefixes-empty");
        let script = recording_wineserver(&dir);

        assert_eq!(close_all_with(&script, &dir).await, 0);
        assert!(
            !dir.join("calls.txt").exists(),
            "名单是空的时候不该起子进程"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
