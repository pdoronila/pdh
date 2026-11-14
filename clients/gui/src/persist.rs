//! What the window remembers between runs: `$PDH_HOME/gui.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const RECENT_LIMIT: usize = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiState {
    pub sidebar_open: bool,
    pub sidebar_width: f32,
    pub panels_open: bool,
    pub panels_width: f32,
    pub last_session: Option<String>,
    /// Most recent first.
    pub recent_workspaces: Vec<PathBuf>,
    pub last_profile: Option<PathBuf>,
    pub last_agent: Option<String>,
}

impl Default for GuiState {
    fn default() -> Self {
        Self {
            sidebar_open: true,
            sidebar_width: 260.,
            panels_open: true,
            panels_width: 360.,
            last_session: None,
            recent_workspaces: Vec::new(),
            last_profile: None,
            last_agent: None,
        }
    }
}

impl GuiState {
    pub fn path(home: &Path) -> PathBuf {
        home.join("gui.json")
    }

    /// The saved state, or defaults when missing or unreadable.
    pub fn load(home: &Path) -> Self {
        std::fs::read_to_string(Self::path(home))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, home: &Path) {
        let Ok(text) = serde_json::to_string_pretty(self) else {
            return;
        };
        let path = Self::path(home);
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Puts `workspace` first in the recent list.
    pub fn used_workspace(&mut self, workspace: &Path) {
        self.recent_workspaces.retain(|w| w != workspace);
        self.recent_workspaces.insert(0, workspace.to_owned());
        self.recent_workspaces.truncate(RECENT_LIMIT);
    }

    /// Widths kept usable whatever was saved.
    pub fn clamp(&mut self) {
        self.sidebar_width = self.sidebar_width.clamp(180., 480.);
        self.panels_width = self.panels_width.clamp(240., 720.);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn saves_loads_and_keeps_recent_workspaces_unique() {
        let dir = std::env::temp_dir().join(format!("pdh-gui-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(GuiState::load(&dir), GuiState::default());
        let mut s = GuiState::default();
        for w in ["/a", "/b", "/a"] {
            s.used_workspace(Path::new(w));
        }
        assert_eq!(
            s.recent_workspaces,
            [PathBuf::from("/a"), PathBuf::from("/b")]
        );
        s.sidebar_open = false;
        s.save(&dir);
        assert_eq!(GuiState::load(&dir), s);
        // Unknown or missing fields fall back to defaults.
        std::fs::write(
            GuiState::path(&dir),
            r#"{"panels_width": 9999, "extra": 1}"#,
        )
        .unwrap();
        let mut loaded = GuiState::load(&dir);
        loaded.clamp();
        assert_eq!(loaded.panels_width, 720.);
        assert!(loaded.sidebar_open);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
