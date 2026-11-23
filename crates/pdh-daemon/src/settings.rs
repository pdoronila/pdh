//! A session's settings (`sessions/<id>/settings.json`): the profile it was
//! made from, its patches, agent and mode. The session's effective
//! `profile.toml` is always [`compose`]d from them, so changing any of them
//! mid-session (or refreshing after the source profile changed) rewrites
//! the profile and reloads only the slots that differ.
//!
//! Sessions made before settings existed have none; their first change
//! starts from `profile.base.toml` (the profile without the agent), with the
//! patches they were created with still in it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::DaemonError;
use crate::profile::{Layer, Profile};

pub const FILE: &str = "settings.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// The profile file the session was made from; `None` for older
    /// sessions, which build on `profile.base.toml`.
    #[serde(default)]
    pub source: Option<PathBuf>,
    #[serde(default)]
    pub patches: Vec<PathBuf>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default = "ask")]
    pub mode: String,
    #[serde(default)]
    pub safe: bool,
}

fn ask() -> String {
    "ask".into()
}

/// A change to apply (`session.configure`); `None` fields stay.
#[derive(Debug, Clone, Default)]
pub struct Change {
    pub mode: Option<String>,
    pub patches: Option<Vec<PathBuf>>,
    pub agent: Option<String>,
    /// A patch to turn on or off, by name (`rust-hooks`) or path; names are
    /// looked up in [`patch_dirs`].
    pub toggle_patch: Option<String>,
}

/// Where patches are found by name, first wins: `$PDH_HOME/patches`, then
/// `patches/` next to the source profile, then `./profiles/patches`.
pub fn patch_dirs(home: &Path, source: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![home.join("patches")];
    if let Some(dir) = source.and_then(Path::parent) {
        out.push(dir.join("patches"));
        // External agents (Claude Code, Codex, Devin) are patches too.
        out.push(dir.join("agents-external"));
    }
    out.push(PathBuf::from("profiles/patches"));
    out.push(PathBuf::from("profiles/agents-external"));
    out
}

/// A patch file by name or path.
pub fn find_patch(name: &str, dirs: &[PathBuf]) -> Result<PathBuf, DaemonError> {
    let as_path = Path::new(name);
    if as_path.extension().is_some() || as_path.components().count() > 1 {
        return std::path::absolute(as_path).map_err(|e| DaemonError::Profile(e.to_string()));
    }
    dirs.iter()
        .map(|d| d.join(format!("{name}.toml")))
        .find(|p| p.is_file())
        .map(|p| std::path::absolute(&p).unwrap_or(p))
        .ok_or_else(|| DaemonError::Profile(format!("no patch named {name:?}")))
}

impl Settings {
    pub fn load(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// The saved settings, or those of an older session: its current agent
    /// and mode `ask`, on its base profile.
    pub fn load_or_legacy(dir: &Path) -> Result<Self, DaemonError> {
        if let Some(s) = Self::load(dir) {
            return Ok(s);
        }
        let current = Profile::read(&dir.join("profile.toml"))?;
        Ok(Self {
            source: None,
            patches: Vec::new(),
            agent: crate::agent::active(&current).filter(|a| a != "default"),
            mode: ask(),
            safe: false,
        })
    }

    pub fn save(&self, dir: &Path) -> Result<(), DaemonError> {
        let text =
            serde_json::to_string_pretty(self).map_err(|e| DaemonError::Profile(e.to_string()))?;
        std::fs::write(dir.join(FILE), text)
            .map_err(|e| DaemonError::Profile(format!("writing {FILE}: {e}")))
    }

    pub fn apply(&mut self, change: Change, home: &Path) -> Result<(), DaemonError> {
        if let Some(name) = &change.toggle_patch {
            let path = find_patch(name, &patch_dirs(home, self.source.as_deref()))?;
            let same = |p: &PathBuf| p == &path || p.file_stem() == path.file_stem();
            if self.patches.iter().any(same) {
                self.patches.retain(|p| !same(p));
            } else {
                self.patches.push(path);
            }
        }
        if let Some(mode) = change.mode {
            if !crate::mode::MODES.contains(&mode.as_str()) {
                return Err(DaemonError::Profile(format!(
                    "unknown mode {mode:?} (one of {})",
                    crate::mode::MODES.join(", ")
                )));
            }
            self.mode = mode;
        }
        if let Some(patches) = change.patches {
            self.patches = patches;
        }
        if let Some(agent) = change.agent {
            self.agent = Some(agent).filter(|a| a != "default");
        }
        Ok(())
    }

    /// What clients show: `session.settings` and `session.settings.changed`.
    pub fn json(&self) -> Value {
        json!({
            "mode": self.mode,
            "patches": self.patches,
            "agent": self.agent.as_deref().unwrap_or("default"),
            "source": self.source,
        })
    }
}

/// A session's profile built from its settings.
pub struct Built {
    /// Before the agent and mode (`profile.base.toml`).
    pub base: Profile,
    pub effective: Profile,
    pub layers: Vec<Layer>,
    /// The source profile's `default_mode`, for new sessions.
    pub default_mode: Option<String>,
}

/// The session's profile from its settings. `workspace` is where agents are
/// also looked up.
pub fn compose(
    settings: &Settings,
    dir: &Path,
    home: &Path,
    workspace: Option<&Path>,
) -> Result<Built, DaemonError> {
    let source = match &settings.source {
        Some(s) => s.clone(),
        None => {
            let base = dir.join("profile.base.toml");
            if !base.is_file() {
                std::fs::copy(dir.join("profile.toml"), &base)
                    .map_err(|e| DaemonError::Profile(format!("saving the base profile: {e}")))?;
            }
            base
        }
    };
    let composed = crate::profile::compose_with(&source, home, &settings.patches, settings.safe)?;
    let base = composed.profile.clone();
    let mut effective = composed.profile;
    if let Some(name) = &settings.agent {
        let path = crate::agent::locate(name, home, workspace)?;
        crate::agent::apply(&mut effective, &crate::agent::load(&path)?)?;
    }
    crate::mode::apply(&mut effective, &settings.mode)?;
    Ok(Built {
        base,
        effective,
        layers: composed.layers,
        default_mode: composed.default_mode,
    })
}

/// Writes `profile.toml` (and, for sessions with a source, the pre-agent
/// `profile.base.toml`).
pub fn write(dir: &Path, settings: &Settings, built: &Built) -> Result<(), DaemonError> {
    let (base, effective) = (&built.base, &built.effective);
    let text = |p: &Profile| toml::to_string(p).map_err(|e| DaemonError::Profile(e.to_string()));
    if settings.source.is_some() {
        std::fs::write(dir.join("profile.base.toml"), text(base)?)
            .map_err(|e| DaemonError::Profile(format!("writing the base profile: {e}")))?;
    }
    std::fs::write(dir.join("profile.toml"), text(effective)?)
        .map_err(|e| DaemonError::Profile(format!("writing the profile: {e}")))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn changes_apply_and_round_trip() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut s = Settings {
            source: Some("/p/coding.toml".into()),
            patches: vec![],
            agent: None,
            mode: ask(),
            safe: false,
        };
        let home = dir.path();
        s.apply(
            Change {
                mode: Some("plan".into()),
                patches: Some(vec!["/p/patches/yes.toml".into()]),
                agent: Some("selfhost".into()),
                toggle_patch: None,
            },
            home,
        )
        .unwrap();
        assert!(
            s.apply(
                Change {
                    mode: Some("yolo".into()),
                    ..Change::default()
                },
                home
            )
            .is_err()
        );
        // Toggling by name: on from $PDH_HOME/patches, then off again.
        std::fs::create_dir_all(home.join("patches")).unwrap();
        std::fs::write(home.join("patches/hooks.toml"), "").unwrap();
        let toggle = || Change {
            toggle_patch: Some("hooks".into()),
            ..Change::default()
        };
        s.apply(toggle(), home).unwrap();
        assert_eq!(s.patches.len(), 2);
        s.apply(toggle(), home).unwrap();
        assert_eq!(s.patches, [PathBuf::from("/p/patches/yes.toml")]);
        assert!(
            s.apply(
                Change {
                    toggle_patch: Some("nope".into()),
                    ..Change::default()
                },
                home
            )
            .is_err()
        );
        s.save(dir.path()).unwrap();
        let back = Settings::load(dir.path()).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.json()["agent"], "selfhost");
        s.apply(
            Change {
                agent: Some("default".into()),
                ..Change::default()
            },
            home,
        )
        .unwrap();
        assert_eq!(s.agent, None);
    }
}
