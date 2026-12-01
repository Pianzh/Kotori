use serde::{Deserialize, Serialize};

const NUMBER: &str = "{数字}";

/// A portable, game-root-relative inclusion rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum RootSaveRule {
    File { path: String },
    Folder { path: String },
    Numbered { path: String },
}

impl RootSaveRule {
    pub fn path(&self) -> &str {
        match self {
            Self::File { path } | Self::Folder { path } | Self::Numbered { path } => path,
        }
    }

    pub fn normalized(&self) -> Result<Self, String> {
        let input = self.path();
        let portable = input.replace('\\', "/");
        let path = portable
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect::<Vec<_>>()
            .join("/");
        if portable.starts_with('/') || !valid_root_file_path(&path) {
            return Err(format!("根目录规则需要有效的游戏目录相对路径：{input}"));
        }
        Ok(match self {
            Self::File { .. } => Self::File { path },
            Self::Folder { .. } => Self::Folder { path },
            Self::Numbered { .. } => {
                let (parent, name) = split_name(&path);
                if parent.contains(NUMBER) || name.matches(NUMBER).count() != 1 {
                    return Err(format!(
                        "编号规则的文件名必须恰好含有一个 {NUMBER}：{input}"
                    ));
                }
                Self::Numbered { path }
            }
        })
    }

    /// Match one canonical portable file path against a normalized rule.
    pub(crate) fn matches_file(&self, relative: &str) -> bool {
        match self {
            Self::File { path } => relative == path,
            Self::Folder { path } => relative
                .strip_prefix(path)
                .is_some_and(|rest| rest.starts_with('/')),
            Self::Numbered { path } => {
                let (rule_dir, rule_name) = split_name(path);
                let (file_dir, name) = split_name(relative);
                let Some((prefix, suffix)) = rule_name.split_once(NUMBER) else {
                    return false;
                };
                rule_dir == file_dir
                    && name
                        .strip_prefix(prefix)
                        .and_then(|rest| rest.strip_suffix(suffix))
                        .is_some_and(|number| {
                            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                        })
            }
        }
    }
}

/// Canonical representation for persistence and scope equality.
pub fn normalize_root_save_rules(rules: &[RootSaveRule]) -> Result<Vec<RootSaveRule>, String> {
    if rules.is_empty() {
        return Err("根目录白名单至少需要一条规则".into());
    }
    let mut normalized = rules
        .iter()
        .map(RootSaveRule::normalized)
        .collect::<Result<Vec<_>, _>>()?;
    normalized.sort_unstable();
    normalized.dedup();
    Ok(normalized)
}

pub(crate) fn split_name(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub(crate) fn valid_root_file_path(path: &str) -> bool {
    path.split('/').all(|part| {
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part
                .chars()
                .any(|ch| ch.is_control() || "\\:<>\"|?*".contains(ch))
        {
            return false;
        }
        // Windows interprets these names as devices, even with an extension.
        let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
        match stem.to_ascii_uppercase().as_str() {
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => false,
            stem => !stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|number| {
                    matches!(
                        number,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                }),
        }
    })
}
