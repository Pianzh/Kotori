use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use super::LaunchConfig;

#[derive(Clone, PartialEq, Eq)]
pub enum EnvironmentOverride {
    Set(String),
    Unset,
}

impl std::fmt::Debug for EnvironmentOverride {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Set(_) => "Set([redacted])",
            Self::Unset => "Unset",
        })
    }
}

impl Serialize for EnvironmentOverride {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Set(value) => serializer.serialize_str(value),
            // TOML 没有 null；false 与空字符串各有自己的含义。
            Self::Unset => serializer.serialize_bool(false),
        }
    }
}

impl<'de> Deserialize<'de> for EnvironmentOverride {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Value(String),
            Flag(bool),
            Null,
        }

        match Input::deserialize(deserializer)? {
            Input::Value(value) => Ok(Self::Set(value)),
            Input::Flag(false) | Input::Null => Ok(Self::Unset),
            Input::Flag(true) => Err(de::Error::custom("取消环境变量请使用 false")),
        }
    }
}

impl LaunchConfig {
    pub fn validate_environment(&self) -> Result<(), String> {
        #[cfg(windows)]
        let mut names = std::collections::HashSet::new();
        for (name, value) in &self.environment {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(format!("无效的环境变量名：{name:?}"));
            }
            // Prefix resolution also drives save paths and wineserver teardown.
            if cfg!(unix) && name == "WINEPREFIX" {
                return Err("请在 Wine 前缀设置或游戏的 Wine 前缀字段中修改 WINEPREFIX".into());
            }
            #[cfg(windows)]
            if !names.insert(name.to_uppercase()) {
                return Err(format!("Windows 环境变量名不区分大小写：{name:?}"));
            }
            if let EnvironmentOverride::Set(value) = value
                && value.contains('\0')
            {
                return Err(format!("环境变量 {name:?} 的值不能含有 NUL"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_environment_round_trips_without_losing_empty_values_or_unsets() {
        let old: LaunchConfig = toml::from_str("gamescope_path = '/usr/bin/gamescope'").unwrap();
        assert_eq!(old.gpu, None);
        assert!(old.environment.is_empty());

        let config: LaunchConfig = toml::from_str(
            "gpu = 'pci:0000:01:00.0'\n[environment]\nSET = 'a=b'\nEMPTY = ''\nREMOVE = false",
        )
        .unwrap();
        let persisted = toml::to_string(&config).unwrap();
        let loaded: LaunchConfig = toml::from_str(&persisted).unwrap();
        assert_eq!(config.gpu, loaded.gpu);
        assert_eq!(config.environment, loaded.environment);
        assert_eq!(loaded.environment["REMOVE"], EnvironmentOverride::Unset);
        assert_eq!(
            loaded.environment["EMPTY"],
            EnvironmentOverride::Set(String::new())
        );
        assert_eq!(
            serde_json::from_str::<EnvironmentOverride>("null").unwrap(),
            EnvironmentOverride::Unset
        );
        assert!(toml::from_str::<LaunchConfig>("[environment]\nREMOVE = true").is_err());
    }

    #[test]
    fn environment_rejects_keys_and_values_the_os_cannot_spawn_with() {
        for (key, value) in [("", "v"), ("BAD=KEY", "v"), ("KEY", "x\0y")] {
            let config = LaunchConfig {
                environment: [(key.into(), EnvironmentOverride::Set(value.into()))].into(),
                ..LaunchConfig::default()
            };
            assert!(config.validate_environment().is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn environment_cannot_change_or_remove_the_resolved_wine_prefix() {
        for value in [
            EnvironmentOverride::Set("/wrong".into()),
            EnvironmentOverride::Unset,
        ] {
            let config = LaunchConfig {
                environment: [("WINEPREFIX".into(), value)].into(),
                ..LaunchConfig::default()
            };
            assert!(
                config
                    .validate_environment()
                    .unwrap_err()
                    .contains("Wine 前缀")
            );
        }
    }
}
