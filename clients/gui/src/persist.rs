//! What the window remembers between runs: `$PDH_HOME/gui.json`, and
//! the one-shot `$PDH_HOME/gui-handoff.json` a restart into a new build
//! leaves for its successor (drafts, scroll, an open dialog).

use std::collections::HashMap;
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
    /// The side panel's chosen tab (ADR 0034): `terminal` or `plugin/view`.
    pub side_tab: Option<String>,
    pub last_session: Option<String>,
    /// Most recent first.
    pub recent_workspaces: Vec<PathBuf>,
    pub last_profile: Option<PathBuf>,
    pub last_agent: Option<String>,
    /// `[x, y, width, height]` of the window when last saved.
    pub window_bounds: Option<[f32; 4]>,
    /// Restart into a new build by itself when idle (also
    /// `PDH_GUI_AUTO_RESTART=1`).
    pub auto_restart: bool,
    /// The side panel has a Terminal tab (Cmd-J adds and removes it).
    pub terminal_open: bool,
    /// The sidebar's Sessions and Agents sections are folded (ADR 0023).
    pub sessions_collapsed: bool,
    pub agents_collapsed: bool,
    /// Workspaces folded in the sidebar (ADR 0039).
    #[serde(default)]
    pub collapsed_workspaces: std::collections::BTreeSet<PathBuf>,
    /// Sessions showing their subagents (the rest fold them away).
    pub open_sessions: std::collections::BTreeSet<String>,
    /// Desktop notifications when an agent finishes or waits (Settings).
    pub notify: bool,
    /// Settings' "codemax on for new sessions", the dialog's default.
    pub codemax_default: bool,
}

impl Default for GuiState {
    fn default() -> Self {
        Self {
            sidebar_open: true,
            sidebar_width: 260.,
            // The side panel opens on demand (ADR 0034).
            panels_open: false,
            panels_width: 360.,
            side_tab: None,
            last_session: None,
            recent_workspaces: Vec::new(),
            last_profile: None,
            last_agent: None,
            window_bounds: None,
            auto_restart: false,
            terminal_open: false,
            sessions_collapsed: false,
            agents_collapsed: false,
            collapsed_workspaces: Default::default(),
            open_sessions: Default::default(),
            notify: true,
            codemax_default: false,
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
        write_json(&Self::path(home), self);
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

/// Writes `value` to `path` through a temporary file, so a reader never
/// sees half of it.
fn write_json(path: &Path, value: &impl Serialize) {
    let Ok(text) = serde_json::to_string_pretty(value) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// What a restart into a new build hands the next GUI, once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Handoff {
    /// `[x, y, width, height]`.
    pub bounds: Option<[f32; 4]>,
    /// Unsent composer text by session id (the current one included).
    pub drafts: HashMap<String, String>,
    /// The transcript's scroll offset (`ScrollHandle::offset().y`).
    pub scroll_y: f32,
    pub follow: bool,
    /// The New session dialog, if it was open.
    pub dialog: Option<DialogState>,
    /// Views' scroll regions (ADR 0033), by `session/plugin/view#id`.
    pub views: HashMap<String, ViewScrollState>,
    /// Views' open `details`, chosen tabs and sorts (ADR 0042).
    pub view_local: pdh_client::view_model::Local,
}

/// A scroll region's offset and whether it followed the end.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViewScrollState {
    pub scroll_y: f32,
    pub follow: bool,
}

impl Default for Handoff {
    fn default() -> Self {
        Self {
            bounds: None,
            drafts: HashMap::new(),
            scroll_y: 0.,
            follow: true,
            dialog: None,
            views: HashMap::new(),
            view_local: Default::default(),
        }
    }
}

/// The New session dialog's fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DialogState {
    pub workspace: String,
    pub title: String,
    pub profile: Option<PathBuf>,
    pub agent: Option<String>,
    pub patches: Vec<PathBuf>,
    pub codemax: bool,
}

impl Handoff {
    pub fn path(home: &Path) -> PathBuf {
        home.join("gui-handoff.json")
    }

    pub fn save(&self, home: &Path) {
        write_json(&Self::path(home), self);
    }

    /// The handoff left for this run, removing it so it is used once.
    pub fn take(home: &Path) -> Option<Self> {
        let path = Self::path(home);
        let text = std::fs::read_to_string(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        serde_json::from_str(&text).ok()
    }

    /// Drops a handoff that will not be used (the restart failed).
    pub fn discard(home: &Path) {
        let _ = std::fs::remove_file(Self::path(home));
    }
}

/// The last lists the daemon gave, `$PDH_HOME/gui-cache.json`: a cold
/// start draws the sidebar from them before it is connected.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BootCache {
    pub version: u32,
    pub sessions: Vec<pdh_client::pdh_protocol::SessionInfo>,
    pub workspaces: Vec<pdh_client::pdh_protocol::WorkspaceInfo>,
    pub agents: Vec<pdh_client::pdh_protocol::AgentInfo>,
    pub profiles: Vec<pdh_client::pdh_protocol::ProfileInfo>,
}

impl BootCache {
    /// Bumped when what is cached changes meaning; another version is
    /// ignored.
    pub const VERSION: u32 = 1;

    pub fn new() -> Self {
        Self {
            version: Self::VERSION,
            ..Self::default()
        }
    }

    pub fn path(home: &Path) -> PathBuf {
        home.join("gui-cache.json")
    }

    /// The cache, or `None` when missing, unreadable or of another version.
    pub fn load(home: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(Self::path(home)).ok()?;
        let cache: Self = serde_json::from_str(&text).ok()?;
        (cache.version == Self::VERSION).then_some(cache)
    }

    pub fn save(&self, home: &Path) {
        write_json(&Self::path(home), self);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn cache_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pdh-gui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn boot_cache_roundtrips() {
        use pdh_client::pdh_protocol as proto;
        let dir = cache_dir("cache-roundtrip");
        assert_eq!(BootCache::load(&dir), None, "missing");
        let mut cache = BootCache::new();
        cache.sessions.push(proto::SessionInfo {
            session_id: "s1".into(),
            title: Some("Fix it".into()),
            profile: None,
            workspace: Some("/tmp/ws".into()),
            state: proto::SessionState::Idle,
            head: Some(3),
            updated: None,
            turns: 1,
            forked_from: None,
            parent: None,
            doing: None,
            ended: None,
            outcome: None,
            role: None,
            delegated_by: None,
        });
        cache.save(&dir);
        assert_eq!(BootCache::load(&dir), Some(cache.clone()));
        let mut other = cache;
        other.version = BootCache::VERSION + 1;
        other.save(&dir);
        assert_eq!(BootCache::load(&dir), None, "another version");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn boot_cache_corrupt_is_none() {
        let dir = cache_dir("cache-corrupt");
        std::fs::write(BootCache::path(&dir), "{ not json").unwrap();
        assert_eq!(BootCache::load(&dir), None);
        let _ = std::fs::remove_dir_all(dir);
    }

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

    #[test]
    fn an_old_gui_json_without_window_fields_still_loads() {
        let old = r#"{
            "sidebar_open": false,
            "sidebar_width": 300.0,
            "panels_open": true,
            "panels_width": 400.0,
            "last_session": "abc",
            "recent_workspaces": ["/w"],
            "last_profile": null,
            "last_agent": "planner"
        }"#;
        let s: GuiState = serde_json::from_str(old).unwrap();
        assert!(!s.sidebar_open);
        assert_eq!(s.last_session.as_deref(), Some("abc"));
        assert_eq!(s.window_bounds, None);
        assert!(!s.auto_restart);
        let s: GuiState =
            serde_json::from_str(r#"{"window_bounds": [1, 2, 800, 600], "auto_restart": true}"#)
                .unwrap();
        assert_eq!(s.window_bounds, Some([1., 2., 800., 600.]));
        assert!(s.auto_restart);
    }

    #[test]
    fn the_terminal_panel_flag_round_trips_and_defaults_off() {
        // A gui.json from before the terminal panel: closed.
        let s: GuiState = serde_json::from_str(r#"{"sidebar_open": true}"#).unwrap();
        assert!(!s.terminal_open);
        assert!(!GuiState::default().terminal_open);
        let dir = std::env::temp_dir().join(format!("pdh-gui-term-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = GuiState {
            terminal_open: true,
            ..GuiState::default()
        };
        s.save(&dir);
        let loaded = GuiState::load(&dir);
        assert!(loaded.terminal_open);
        assert_eq!(loaded, s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_handoff_round_trips_once() {
        let dir = std::env::temp_dir().join(format!("pdh-gui-handoff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Handoff::take(&dir), None);
        let h = Handoff {
            bounds: Some([10., 20., 1000., 700.]),
            drafts: HashMap::from([
                ("s1".to_owned(), "half a thought".to_owned()),
                ("s2".to_owned(), "another".to_owned()),
            ]),
            scroll_y: -340.5,
            follow: false,
            dialog: Some(DialogState {
                workspace: "/tmp/ws".into(),
                title: "A title".into(),
                profile: Some("/p/coding.toml".into()),
                agent: Some("planner".into()),
                patches: vec!["/p/a.toml".into(), "/p/b.toml".into()],
                codemax: true,
            }),
            views: HashMap::from([(
                "s1/p/v#rows".to_owned(),
                ViewScrollState {
                    scroll_y: -80.,
                    follow: false,
                },
            )]),
            view_local: pdh_client::view_model::Local {
                toggled: ["p/v#more".to_owned()].into(),
                tabs: HashMap::from([("p/v#tabs".to_owned(), 2)]),
                sorts: HashMap::from([("p/v#t".to_owned(), (1, true))]),
            },
        };
        h.save(&dir);
        assert!(Handoff::path(&dir).is_file());
        assert_eq!(Handoff::take(&dir), Some(h));
        assert!(!Handoff::path(&dir).exists(), "taken once");
        assert_eq!(Handoff::take(&dir), None);
        // Partial and old files load with defaults.
        std::fs::write(Handoff::path(&dir), r#"{"drafts": {"s": "x"}, "extra": 1}"#).unwrap();
        let h = Handoff::take(&dir).unwrap();
        assert_eq!(h.drafts["s"], "x");
        assert!(h.follow);
        assert_eq!(h.dialog, None);
        assert!(h.views.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
