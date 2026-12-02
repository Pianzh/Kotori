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

#[derive(Clone, Deserialize)]
pub(crate) struct GraphicsVariable {
    pub name: String,
    pub inherited: Option<String>,
    pub effective: Option<String>,
    #[serde(default)]
    pub inherited_present: bool,
    #[serde(default)]
    pub effective_present: bool,
    pub owner: Option<String>,
    pub mode: String,
    pub sensitive: bool,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct GraphicsSnapshot {
    pub devices: Vec<GraphicsDeviceRow>,
    pub gpu: String,
    pub variables: Vec<GraphicsVariable>,
}

// A revealed environment value must not end up in diagnostics for a message.
impl std::fmt::Debug for GraphicsSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphicsSnapshot")
            .field("devices", &self.devices.len())
            .field("variables", &self.variables.len())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(in crate::ui) struct GraphicsSettings {
    pub snapshot: GraphicsSnapshot,
    pub revealed: Option<String>,
    pub revealing: bool,
    pub loading: bool,
    pub busy: bool,
    pub error: Option<String>,
    pub generation: u64,
}

impl GraphicsSettings {
    pub fn hide_value(&mut self) {
        if let Some(key) = self.revealed.take()
            && let Some(row) = self
                .snapshot
                .variables
                .iter_mut()
                .find(|row| row.name == key && row.sensitive)
        {
            row.inherited = None;
            row.effective = None;
        }
    }

    /// 清掉可能含有明文的页面快照，使旧 daemon 或旧页面的回包失效。
    pub fn clear(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }
}
