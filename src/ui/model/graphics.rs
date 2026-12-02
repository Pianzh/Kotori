use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphicsDeviceRow {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub gamescope_supported: bool,
    #[serde(default)]
    pub direct_supported: bool,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct GraphicsSnapshot {
    pub devices: Vec<GraphicsDeviceRow>,
    pub gpu: String,
    pub environment: String,
    pub effective: String,
    pub overrides: String,
}

// A revealed environment value must not end up in diagnostics for a message.
impl std::fmt::Debug for GraphicsSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphicsSnapshot")
            .field("devices", &self.devices.len())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(in crate::ui) struct GraphicsSettings {
    pub snapshot: GraphicsSnapshot,
    pub loaded: bool,
    pub overrides_saved: u32,
    pub saving_overrides: bool,
    pub loading: bool,
    pub busy: bool,
    pub error: Option<String>,
    pub generation: u64,
}

impl GraphicsSettings {
    /// 清掉可能含有明文的页面快照，使旧 daemon 或旧页面的回包失效。
    pub fn clear(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            overrides_saved: self.overrides_saved,
            ..Self::default()
        };
    }
}
