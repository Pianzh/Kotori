//! Portable scope of one root-whitelist version. It contains no local paths.

use serde::{Deserialize, Serialize};

use super::SaveTarget;
use crate::config::{RootSaveRule, normalize_root_save_rules};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<SavePath>", into = "Vec<SavePath>")]
pub struct RootScope(Vec<RootSaveRule>);

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SavePath {
    RootWhitelist {
        path: String,
        rules: Vec<RootSaveRule>,
    },
}

impl TryFrom<Vec<SavePath>> for RootScope {
    type Error = String;

    fn try_from(value: Vec<SavePath>) -> Result<Self, Self::Error> {
        let [SavePath::RootWhitelist { path, rules }] = value.as_slice() else {
            return Err("版本的根目录白名单必须是唯一的存档位置".into());
        };
        if path != "." {
            return Err("版本的根目录白名单路径必须为 .".into());
        }
        Self::new(rules)
    }
}

impl From<RootScope> for Vec<SavePath> {
    fn from(scope: RootScope) -> Self {
        vec![SavePath::RootWhitelist {
            path: ".".into(),
            rules: scope.0,
        }]
    }
}

impl RootScope {
    pub fn new(rules: &[RootSaveRule]) -> Result<Self, String> {
        normalize_root_save_rules(rules).map(Self)
    }

    pub fn from_targets(targets: &[SaveTarget]) -> Result<Option<Self>, String> {
        if let [target] = targets {
            return target.root_rules.as_deref().map(Self::new).transpose();
        }
        if targets.iter().any(|target| target.root_rules.is_some()) {
            return Err("根目录白名单必须是唯一的存档位置".into());
        }
        Ok(None)
    }

    pub fn rules(&self) -> &[RootSaveRule] {
        &self.0
    }

    /// Accept only ranges demonstrably contained in the locally authorized scope.
    pub fn is_within(&self, authorized: &Self) -> bool {
        self.0.iter().all(|rule| {
            authorized.0.iter().any(|allowed| {
                rule == allowed
                    || match rule {
                        RootSaveRule::File { path } => allowed.matches_file(path),
                        RootSaveRule::Folder { path } | RootSaveRule::Numbered { path } => {
                            matches!(allowed, RootSaveRule::Folder { .. })
                                && allowed.matches_file(path)
                        }
                    }
            })
        })
    }

    /// Reuse the local root and key while comparing or taking a narrower scope.
    pub fn restrict_targets(&self, targets: &[SaveTarget]) -> Result<Vec<SaveTarget>, String> {
        let Some(current) = Self::from_targets(targets)? else {
            return Err("本机未登记游戏根目录白名单，请先核对存档配置".into());
        };
        if !self.is_within(&current) {
            return Err("云端白名单超出本机登记范围，请先核对存档配置".into());
        }
        let mut restricted = targets.to_vec();
        restricted[0].root_rules = Some(self.0.clone());
        Ok(restricted)
    }
}
