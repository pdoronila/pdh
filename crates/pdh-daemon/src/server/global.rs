//! The global host (ADR 0038): the daemon's own hidden session that draws
//! the `global`-region views (the task list, pipelines) for clients with no
//! session open. See [`crate::global`] for what it mounts.
//!
//! One per home, found by its `role` file (`global`), created on the first
//! `session.global` and resumed when the daemon starts. It is not listed,
//! searched or archived, takes no turns, and can't be closed or deleted.

use std::path::Path;

use pdh_log::SessionId;
use pdh_protocol as proto;
use tokio::sync::Mutex as AsyncMutex;

use super::sessions::{read_note, uuid_of};
use super::Sessions;
use crate::DaemonError;

impl Sessions {
    /// The global host's id, created (or resumed) on the call.
    pub async fn global(&self) -> Result<proto::GlobalSession, DaemonError> {
        static ONE_AT_A_TIME: AsyncMutex<()> = AsyncMutex::const_new(());
        let _once = ONE_AT_A_TIME.lock().await;
        let text = self.global_profile()?;
        if let Some(id) = self.find_global() {
            if self.get(&id).await.is_none() {
                // Stopped (a restart): it resumes with this build's profile.
                let profile = self.sessions_dir().join(&id).join("profile.toml");
                std::fs::write(&profile, &text)
                    .map_err(|e| DaemonError::Profile(format!("{}: {e}", profile.display())))?;
                self.resume(&id, Default::default()).await?;
            }
            return Ok(proto::GlobalSession {
                session_id: id,
                created: false,
            });
        }
        let id = SessionId::new();
        let key = id.0.to_string();
        let dir = self.sessions_dir().join(&key);
        let workspace = self.config.home.join(crate::global::ROLE);
        let made = (|| {
            std::fs::create_dir_all(&dir)?;
            std::fs::create_dir_all(&workspace)?;
            std::fs::write(dir.join("profile.toml"), &text)?;
            std::fs::write(dir.join("title"), crate::global::TITLE)?;
            std::fs::write(dir.join("role"), format!("{}\n", crate::global::ROLE))
        })();
        if let Err(e) = made {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(DaemonError::Profile(format!("{}: {e}", dir.display())));
        }
        if let Err(error) = self
            .start(id, &dir, &workspace, false, Default::default(), None)
            .await
        {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(error);
        }
        tracing::info!(id = %key, "global host created");
        Ok(proto::GlobalSession {
            session_id: key,
            created: true,
        })
    }

    /// The global host's id, if this home has one (the oldest, if several).
    pub(super) fn find_global(&self) -> Option<String> {
        let mut found: Vec<(std::time::SystemTime, String)> =
            std::fs::read_dir(self.sessions_dir())
                .ok()?
                .flatten()
                .filter(|e| is_global_dir(&e.path()))
                .filter(|e| e.path().join("session.jsonl").is_file())
                .filter_map(|e| {
                    let made = e.metadata().and_then(|m| m.created()).ok()?;
                    Some((made, e.file_name().to_string_lossy().into_owned()))
                })
                .collect();
        found.sort();
        found.into_iter().next().map(|(_, id)| id)
    }

    /// Whether `id` is the global host.
    pub fn is_global(&self, id: &str) -> bool {
        uuid_of(id).is_ok() && is_global_dir(&self.sessions_dir().join(id))
    }

    /// Refuses `what` on the global host.
    pub(super) fn refuse_global(&self, id: &str, what: &str) -> Result<(), proto::RpcError> {
        if self.is_global(id) {
            return Err(proto::RpcError::new(
                proto::code::FAILED,
                format!("the global host (ADR 0038) can't be {what}"),
            ));
        }
        Ok(())
    }

    /// Rewrites a running global host's profile when Settings changed it
    /// (the factory switched on or off): the session reloads the slot.
    pub(super) async fn refresh_global(&self) {
        let Some(id) = self.find_global() else {
            return;
        };
        if self.get(&id).await.is_none() {
            return;
        }
        let Ok(text) = self.global_profile() else {
            return;
        };
        let path = self.sessions_dir().join(&id).join("profile.toml");
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str())
            && let Err(error) = std::fs::write(&path, &text)
        {
            tracing::warn!(%error, "global host: could not update its profile");
        }
    }

    /// Its profile now: the task list's gate follows the `factory` patch
    /// in Settings (off under `--safe`).
    fn global_profile(&self) -> Result<String, DaemonError> {
        let factory = !self.config.safe
            && crate::user_settings::UserSettings::load_or_default(&self.config.home)
                .unwrap_or_default()
                .patches
                .iter()
                .any(|p| Path::new(p).file_stem().is_some_and(|s| s == "factory"));
        crate::global::profile(&self.config.home, factory).map_err(DaemonError::Profile)
    }
}

/// A session folder whose `role` file says `global`.
pub(super) fn is_global_dir(dir: &Path) -> bool {
    read_note(dir, "role").as_deref() == Some(crate::global::ROLE)
}
