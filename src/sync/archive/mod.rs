//! 一版一包：把某个游戏的全部存档位置打成一个 zip，以及从包里取回来。
//!
//! 云端布局是 `<游戏id>/<stamp>.zip`，**一个包就是一个时间点的完整存档**——
//! 不是差量。这一条是所有"回退一定回得去"的底气：恢复不需要在好几个目录之间
//! 拼凑，铺一个包就是那一刻。
//!
//! 四条规则：
//!   * 每个存档位置在包内占一个顶层目录：`<key>/<相对路径>`；
//!   * 包根一份 [`MANIFEST`]，记下每个文件的 `size` 与 `mtime_ms`、这一版的 `digest`
//!     （内容值，见 [`digest`]），还有这一版包含哪些存档位置（位置存在但一个文件
//!     都没有，也要能被认出来）；
//!   * 判"谁新"**只看清单里的这几个数**：`size` / `mtime_ms` / `digest`。zip 条目
//!     自带的时间戳只有 2 秒精度，而且解包方不一定照它落盘，所以它不参与任何判断
//!     （见 `unpack`）；
//!   * 完整性交给 zip 自带的 CRC32，不额外做内容哈希——哈希是"以后想要内容级
//!     校验再加"的东西，现在加它等于多一个依赖、多一遍全量读盘。
//!
//! 这里全是纯本地函数：不碰 rclone、不碰网络、不用密钥，所以可以整段单测。
//! 文件分工：`pack` 只管"怎么装进去"，`unpack` 只管"怎么拿出来、该不该覆盖"，
//! 类型与常量留在本文件。

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::sync::cloud::PackIdentity;
use crate::sync::root_scope::RootScope;

// ⚠ 这一行是 `archive` 的**对外接口**（PLATFORMS.md §6.1 的那两个值 + 纯函数版
// 算法）。眼下只有打包与测试在用它，而调用它的那些步骤（判定、启动前的核对、横幅）
// 还没接上来 —— 所以先压住"没人用"的警告，等 §6.10 的第 4～9 步接上就该删掉这行。
#[allow(unused_imports, dead_code)]
mod digest;
mod gather;
mod local_state;
pub(crate) use local_state::probe_local;
mod materialize;
mod pack;
#[cfg(test)]
mod tests;
mod unpack;
mod verify;

pub(crate) use digest::backup_digest;
#[allow(unused_imports)]
pub use digest::{DIGEST_HEX_LEN, digest_of, file_hashes, local_digest, local_mtime_ms};
pub use materialize::materialize;
pub use pack::{PackReport, pack};
pub use unpack::{MergePlan, extract, plan, read_dir_manifest};
pub(crate) use verify::{FileHashes, unpacked_file_path, verify_unpacked};

/// 包根那份清单的文件名。
pub const MANIFEST: &str = "kotori-manifest.json";
/// 清单格式版本。将来改结构时靠它认新旧，而不是猜。
///
/// 2 = 清单里多了 `identity`（云端身份，见 [`crate::sync::cloud::PackIdentity`]）。
/// 3 = 清单里多了 `digest`（这一版的内容值，见 [`digest`] 与 PLATFORMS.md §6.1(e)）。
/// 读到一个比自己新的格式就**当场拒绝**（见 `unpack`）：宁可说"这个包我读不了"，
/// 也不要按老规矩去猜新字段的意思。
pub const FORMAT: u32 = 4;
const DIRECTORY_FORMAT: u32 = 3;

/// How a transfer treats a file that already exists at the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Merge {
    /// 以包为准，整份铺回去。这是**手动恢复**：用户点了"恢复"，就是他说了算
    /// （ADR-012 的原意）。
    Replace,
    /// 只覆盖**比本机新**的文件，本机更新过的、以及包上没有的文件一律不动。
    /// 这是启动前的自动取回：上一次上传失败（没网、机器崩了）时，本机的存档
    /// 才是最新的，自动流程绝不许吃掉用户刚打出来的进度。
    Newer,
}

/// 一个包的清单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// 打包时刻（UTC、秒精度）。只给人看，不参与任何判断。
    pub created: String,
    /// 这一版包含哪些存档位置。**空目录也算包含**，所以它不能从 `entries` 推。
    /// `#[serde(default)]` 是为了还能读没有这个字段的包。
    #[serde(default)]
    pub locations: Vec<String>,
    /// 这一版是谁传的（见 [`crate::sync::cloud`]）。
    ///
    /// **缺省 = 这一版没有身份**（格式 1 的老包，或者上传时还不知道身份）：
    /// 取回之前会因此被拒绝，而不会被当成"大概就是同一款吧"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PackIdentity>,
    /// 这一版的**内容值**（[`digest`]，PLATFORMS.md §6.1(a)）：判"本机与云端是不是
    /// 同一版"的最终依据。
    ///
    /// **缺省 = 这个包没带内容值**（格式 2 及更早的老包）：那时只能按老规矩当"不知道"
    /// （判定表第 3 格），绝不拿 `size` + `mtime_ms` 猜一个出来。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Root-whitelist versions require format 4 so older clients refuse to restore them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_paths: Option<RootScope>,
    pub entries: Vec<Entry>,
}

/// 清单里的一个文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// 存档位置的 key（`save_key` 的产物）。
    pub key: String,
    /// 相对该存档位置的路径，总是用 `/` 分隔。
    pub path: String,
    pub size: u64,
    /// 修改时间，Unix 毫秒。
    pub mtime_ms: i64,
}

impl Manifest {
    /// 这一版包含的存档位置。老包没有 `locations` 字段时从条目里推。
    pub fn locations(&self) -> BTreeSet<&str> {
        if !self.locations.is_empty() {
            return self.locations.iter().map(String::as_str).collect();
        }
        self.entries.iter().map(|e| e.key.as_str()).collect()
    }

    /// 这个存档位置在这一版里吗（哪怕它一个文件都没有）。
    pub fn has_location(&self, key: &str) -> bool {
        self.locations().contains(key)
    }
}

impl Entry {
    /// 条目在包内的完整路径（也是解包后相对临时目录的路径）。
    pub fn name(&self) -> String {
        format!("{}/{}", self.key, self.path)
    }
}

/// 文件在磁盘上的修改时间，Unix 毫秒；拿不到就记 0。
///
/// 判"谁新"靠它，所以它必须比 zip 的时间戳可靠：zip 存的是 DOS 时间（2 秒
/// 精度、还要受时区影响），而这里直接读文件系统给的答案。
pub(super) fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 把毫秒时间戳盖回一个刚解包出来的文件。
pub(crate) fn set_mtime(file: &std::fs::File, ms: i64) -> Result<(), String> {
    if ms <= 0 {
        return Ok(());
    }
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64);
    file.set_modified(time)
        .map_err(|e| format!("设置修改时间失败: {e}"))
}

/// 把清单里的修改时间盖到一个文件上。
///
/// 解包后要盖（zip 自带的时间戳只有 2 秒精度），从临时目录复制到存档目录之后
/// 还要再盖一次（`fs::copy` 不保证带时间）——"谁新"全靠这个数。
pub fn apply_mtime(path: &Path, ms: i64) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("无法打开 {} 改时间: {e}", path.display()))?;
    set_mtime(&file, ms)
}

/// 包内路径必须是干净的相对路径。
///
/// 包是我们自己打的，但恢复一个别人给的、或者被改过的包时，`../../.bashrc`
/// 这种名字必须在这里就被拦住——`local.join(entry.path)` 一旦逃出存档目录，
/// 覆盖的就不只是存档了。
///
/// ⚠ 还要挡 **Windows 盘符**（SC-04）：`C:/Windows/x` 每一段都"干净"，但
/// `PathBuf::push` 遇到盘符前缀会**整条替换基路径**，于是 `存档目录.join("C:/…")`
/// 就是 `C:/…` —— zip-slip 的全部后果，只差一个斜杠方向。Linux 上跑不出来，因为
/// 那边 `C:` 只是普通文件名的一部分。
pub(super) fn safe_rel(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && !has_drive_prefix(path)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && (!cfg!(windows) || crate::config::valid_root_file_path(path))
}

/// 第一段是不是盘符（`C:` / `d:`）。
///
/// 只认**开头那一个 ASCII 字母 + 冒号**：`save:01.dat` 这类正常文件名不受影响，
/// 而 `c:foo` 这种相对盘符路径同样会触发 Windows 的前缀解析，一起拒掉。
fn has_drive_prefix(path: &str) -> bool {
    let mut chars = path.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic()) && chars.next() == Some(':')
}

/// 包内"存档位置的 key"必须是**单段**、而且只用我们自己产出的字符
/// (`sync::save_key` 只产出 `[a-z0-9_-]`)。
///
/// 不校验其实也不会出事:现在 `plan` 是拿 key 去匹配本机的存档位置,恶意 key 匹配不上就
/// 被 `continue` 掉了。但那份安全是**跨模块的隐式约定** —— 任何一次 `save_key` 放宽、
/// 或者任何一条绕过 `plan`、直接用 `entry.name()`(它把 key 与 path 拼成源路径)的新路径,
/// 都会立刻变成任意文件读写,再经下一次上传把内容泄露到桶里。
pub(super) fn safe_key(key: &str) -> bool {
    !key.is_empty()
        && !key.contains(['/', '\\'])
        && !key.contains('\0')
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}
