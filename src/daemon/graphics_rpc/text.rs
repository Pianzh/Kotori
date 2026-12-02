//! 启动环境的纯文本快照及覆盖差异。解析错误只报告行号和原因。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write;

use serde_json::{Value, json};

use crate::config::{EnvironmentOverride, LaunchConfig};
use crate::graphics;

use super::env_key;

pub(super) fn snapshot(launch: &LaunchConfig, devices: &[graphics::Device]) -> Value {
    let mut inherited: Vec<_> = std::env::vars_os().collect();
    inherited.sort_unstable();
    let environment = format_environment(inherited.iter());
    // 仅预览需要对齐平台环境变量名规则；真实环境逐项保留原始拼写和值。
    let mut effective: BTreeMap<_, _> = inherited
        .into_iter()
        .map(|(name, value)| {
            let key = name
                .to_str()
                .map_or_else(|| name.clone(), |name| env_key(name).into());
            (key, (name, value))
        })
        .collect();
    for (name, value) in graphics::launch_environment(launch, devices) {
        let key = OsString::from(env_key(&name));
        match value {
            EnvironmentOverride::Set(value) => effective.insert(key, (name.into(), value.into())),
            EnvironmentOverride::Unset => effective.remove(&key),
        };
    }
    // 真实 Wine 前缀由游戏决定，不能用 daemon 继承的值冒充启动预览。
    #[cfg(unix)]
    effective.remove(OsStr::new("WINEPREFIX"));

    let mut overrides = String::new();
    for (name, value) in &launch.environment {
        let name = format_field(OsStr::new(name), true);
        match value {
            EnvironmentOverride::Set(value) => {
                let value = format_field(OsStr::new(value), false);
                let _ = writeln!(overrides, "{name}={value}");
            }
            EnvironmentOverride::Unset => {
                let _ = writeln!(overrides, "unset {name}");
            }
        }
    }
    json!({
        "devices": devices,
        "gpu": launch.gpu.as_deref().unwrap_or_default(),
        "environment": environment,
        "effective": format_environment(effective.values()),
        "overrides": overrides,
    })
}

fn format_environment<'a>(
    environment: impl IntoIterator<Item = &'a (OsString, OsString)>,
) -> String {
    let mut text = String::new();
    for (name, value) in environment {
        let name = format_field(name, true);
        let value = format_field(value, false);
        let _ = writeln!(text, "{name}={value}");
    }
    text
}

fn format_field(field: &OsStr, name: bool) -> String {
    let Some(text) = field.to_str() else {
        return format_non_utf8(field);
    };
    if text.starts_with('"')
        || is_encoded(text)
        || text.chars().any(char::is_control)
        || (name && (text.contains('=') || text.starts_with("unset ")))
    {
        serde_json::to_string(text).expect("字符串的 JSON 序列化不会失败")
    } else {
        text.to_owned()
    }
}

// 只读快照保留操作系统原始字节或 UTF-16 编码单元；TOML 覆盖使用 Unicode。
fn format_non_utf8(field: &OsStr) -> String {
    #[cfg(windows)]
    use std::os::windows::ffi::OsStrExt;
    #[cfg(windows)]
    let mut encoded = String::from("w\"");
    #[cfg(windows)]
    for unit in field.encode_wide() {
        let _ = write!(encoded, "{unit:04x}");
    }
    #[cfg(not(windows))]
    let mut encoded = String::from("b\"");
    #[cfg(not(windows))]
    for byte in field.as_encoded_bytes() {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded.push('"');
    encoded
}

fn is_encoded(text: &str) -> bool {
    text.starts_with("b\"") || text.starts_with("w\"")
}

struct OverrideLine {
    name: String,
    value: EnvironmentOverride,
    line: usize,
}

impl OverrideLine {
    fn entry(&self) -> (&str, &EnvironmentOverride) {
        (&self.name, &self.value)
    }
}

pub(super) struct Edits(Vec<Edit>);

struct Edit {
    key: String,
    baseline: Option<OverrideLine>,
    draft: Option<OverrideLine>,
}

impl Edits {
    pub(super) fn parse(baseline: &str, draft: &str) -> Result<Self, String> {
        let mut baseline = parse_overrides(baseline).map_err(|error| format!("基线{error}"))?;
        let mut draft = parse_overrides(draft).map_err(|error| format!("草稿{error}"))?;
        let keys: BTreeSet<_> = baseline.keys().chain(draft.keys()).cloned().collect();
        let edits = keys
            .into_iter()
            .filter_map(|key| {
                let baseline = baseline.remove(&key);
                let draft = draft.remove(&key);
                (baseline.as_ref().map(OverrideLine::entry)
                    != draft.as_ref().map(OverrideLine::entry))
                .then_some(Edit {
                    key,
                    baseline,
                    draft,
                })
            })
            .collect();
        Ok(Self(edits))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn apply(self, launch: &mut LaunchConfig) -> Result<(), String> {
        let names: BTreeMap<_, _> = launch
            .environment
            .keys()
            .map(|name| (env_key(name), name.clone()))
            .collect();
        for edit in self.0 {
            let name = names.get(&edit.key);
            let current = name.and_then(|name| {
                launch
                    .environment
                    .get(name)
                    .map(|value| (name.as_str(), value))
            });
            if current == edit.draft.as_ref().map(OverrideLine::entry) {
                continue;
            }
            if current != edit.baseline.as_ref().map(OverrideLine::entry) {
                let (document, row) = if let Some(row) = &edit.draft {
                    ("草稿", row)
                } else {
                    (
                        "基线",
                        edit.baseline.as_ref().expect("删除项必须存在于基线"),
                    )
                };
                return Err(format!(
                    "{document}第 {} 行的环境变量已被其他客户端修改，请刷新后重试",
                    row.line
                ));
            }
            if let Some(name) = name {
                launch.environment.remove(name);
            }
            if let Some(OverrideLine { name, value, .. }) = edit.draft {
                launch.environment.insert(name, value);
            }
        }
        launch.validate_environment()
    }
}

fn parse_overrides(text: &str) -> Result<BTreeMap<String, OverrideLine>, String> {
    let mut overrides = BTreeMap::new();
    for (index, row) in text.lines().enumerate() {
        if row.trim().is_empty() {
            continue;
        }
        let line = index + 1;
        let (name, value) = parse_line(row).map_err(|error| format!("第 {line} 行：{error}"))?;
        let key = env_key(&name);
        if overrides
            .insert(key, OverrideLine { name, value, line })
            .is_some()
        {
            return Err(format!("第 {line} 行：环境变量名重复"));
        }
    }
    Ok(overrides)
}

fn parse_line(row: &str) -> Result<(String, EnvironmentOverride), &'static str> {
    let (name, value) = if let Some(name) = row.strip_prefix("unset ") {
        (parse_field(name)?, EnvironmentOverride::Unset)
    } else {
        let (name, value) = row.split_once('=').ok_or("请使用 KEY=VALUE 或 unset KEY")?;
        (
            parse_field(name)?,
            EnvironmentOverride::Set(parse_field(value)?),
        )
    };
    if name.is_empty() || name.contains(['=', '\0']) {
        return Err("无效的环境变量名");
    }
    if cfg!(unix) && name == "WINEPREFIX" {
        return Err("请在 Wine 前缀设置或游戏的 Wine 前缀字段中修改 WINEPREFIX");
    }
    if let EnvironmentOverride::Set(value) = &value
        && value.contains('\0')
    {
        return Err("环境变量值不能含有 NUL");
    }
    Ok((name, value))
}

fn parse_field(text: &str) -> Result<String, &'static str> {
    if text.starts_with('"') {
        serde_json::from_str(text).map_err(|_| "引号中的内容必须是有效的 JSON 字符串")
    } else if is_encoded(text) {
        Err("覆盖字段不支持只读快照中的非 Unicode 编码")
    } else {
        Ok(text.to_owned())
    }
}
