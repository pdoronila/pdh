//! Automatic updates (ADR 0046): the daemon looks for a newer PDH release
//! two minutes after it starts and every six hours, and (with Settings →
//! General → Automatic updates on, the default) downloads, verifies and
//! installs it, then hands itself over to the new binary like a self-upgrade
//! (ADR 0013). A release that speaks another protocol is installed but
//! needs a restart. `daemon.update` checks (and installs) on demand.
//!
//! Source builds update through self-hosting instead: [`update::enabled`]
//! is false for them unless `PDH_UPDATE_FORCE` is set.

use std::sync::{Arc, Mutex, PoisonError};

use pdh_protocol as proto;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::Sessions;
use crate::DaemonError;
use crate::update::{self, Install, Staged, UpdateError};

/// The daemon-wide update state.
pub struct UpdateCtl {
    status: Mutex<proto::UpdateStatus>,
    /// One check or install at a time.
    busy: tokio::sync::Mutex<()>,
    /// The release `daemon.update.available` was last logged for.
    announced: Mutex<Option<String>>,
}

impl Default for UpdateCtl {
    fn default() -> Self {
        UpdateCtl {
            status: Mutex::new(proto::UpdateStatus {
                state: "idle".into(),
                current: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            }),
            busy: tokio::sync::Mutex::new(()),
            announced: Mutex::new(None),
        }
    }
}

fn process(e: UpdateError) -> DaemonError {
    DaemonError::Process(e.to_string())
}

impl Sessions {
    /// The update state now.
    pub fn update_status(&self) -> proto::UpdateStatus {
        self.update
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sets the state (and message), keeping the rest; writes
    /// `updates/status.json` (best effort).
    fn set_update(&self, state: &str, message: Option<String>) -> proto::UpdateStatus {
        let status = {
            let mut s = self
                .update
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            s.state = state.into();
            s.message = message;
            s.clone()
        };
        let dir = self.config.home.join("updates");
        if std::fs::create_dir_all(&dir).is_ok()
            && let Ok(text) = serde_json::to_vec_pretty(&status)
        {
            let _ = std::fs::write(dir.join("status.json"), text);
        }
        status
    }

    fn auto_update(&self) -> bool {
        crate::user_settings::UserSettings::load_or_default(&self.config.home)
            .and_then(|s| s.auto_update)
            != Some(false)
    }

    /// Checks now and then (see the module docs) until `stop`.
    pub async fn update_loop(self: Arc<Self>, stop: CancellationToken) {
        if !update::enabled() {
            return;
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(update::FIRST_CHECK) => {}
        }
        loop {
            if let Err(error) = self.update_now(false).await {
                tracing::warn!(%error, "update check");
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(update::CHECK_EVERY) => {}
            }
        }
    }

    /// `daemon.update`: checks for a newer release and, when automatic
    /// updates are on or `install` is set, installs it.
    pub async fn update_now(
        self: &Arc<Self>,
        install: bool,
    ) -> Result<proto::UpdateStatus, DaemonError> {
        let Ok(_busy) = self.update.busy.try_lock() else {
            return Err(DaemonError::Process("already checking for updates".into()));
        };
        if !update::enabled() {
            return Ok(self.set_update(
                "disabled",
                Some("this build updates through self-hosting".into()),
            ));
        }
        self.set_update("checking", None);
        let found = async {
            let client = update::client()?;
            let release = update::latest(&client).await?;
            Ok::<_, UpdateError>((client, release))
        }
        .await;
        let (client, release) = match found {
            Ok(found) => found,
            Err(e) => return Ok(self.set_update("failed", Some(e.to_string()))),
        };
        let latest = release.version().to_string();
        {
            let mut s = self
                .update
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            s.checked = Some(chrono::Utc::now().to_rfc3339());
            s.latest = Some(latest.clone());
        }
        let current = env!("CARGO_PKG_VERSION");
        if !update::newer(current, &latest) {
            return Ok(self.set_update("up_to_date", None));
        }
        self.set_update("available", None);
        let first = {
            let mut announced = self
                .update
                .announced
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let first = announced.as_deref() != Some(latest.as_str());
            *announced = Some(latest.clone());
            first
        };
        if first {
            self.broadcast(
                "daemon.update.available",
                json!({ "version": latest, "notes": release.body }),
            )
            .await;
        }
        if !install && !self.auto_update() {
            return Ok(self.update_status());
        }
        let exe = std::env::current_exe().map_err(|e| DaemonError::Process(e.to_string()))?;
        let found = match Install::detect(&exe, &self.config.home) {
            Ok(found) => found,
            Err(e) => return Ok(self.set_update("failed", Some(e.to_string()))),
        };
        self.set_update("downloading", None);
        let staged = match update::stage(&client, &release, &found, crate::WEB_ENABLED).await {
            Ok(staged) => staged,
            Err(e) => {
                let reason = e.to_string();
                self.broadcast(
                    "daemon.update.failed",
                    json!({ "version": latest, "reason": reason }),
                )
                .await;
                return Ok(self.set_update("failed", Some(reason)));
            }
        };
        self.set_update("installing", None);
        match self.install_release(&found, &staged).await {
            Ok(true) => Ok(self.set_update("installed", Some(format!("PDH {latest} is starting")))),
            Ok(false) => Ok(self.set_update(
                "restart_needed",
                Some(format!(
                    "PDH {latest} is installed; quit and reopen PDH to use it"
                )),
            )),
            Err(e) => {
                let reason = e.to_string();
                self.broadcast(
                    "daemon.update.failed",
                    json!({ "version": latest, "reason": reason }),
                )
                .await;
                Ok(self.set_update("failed", Some(reason)))
            }
        }
    }

    /// Puts `staged` in place and hands the daemon over to it: `Ok(true)`.
    /// A release on another protocol is only installed: `Ok(false)`.
    async fn install_release(
        self: &Arc<Self>,
        install: &Install,
        staged: &Staged,
    ) -> Result<bool, DaemonError> {
        let from = env!("CARGO_PKG_VERSION");
        let version = super::upgrade::binary_version(&staged.pdh()).await?;
        if version["protocol"].as_u64() != Some(u64::from(proto::PROTOCOL_VERSION)) {
            let (i, s) = (install.clone(), staged.clone());
            let applied = tokio::task::spawn_blocking(move || update::apply(&i, &s))
                .await
                .map_err(|e| DaemonError::Process(e.to_string()))?
                .map_err(process)?;
            applied.finish();
            self.broadcast(
                "daemon.update.installed",
                json!({ "from": from, "to": staged.version, "restart": true }),
            )
            .await;
            return Ok(false);
        }
        let me = Arc::clone(self);
        let (install, staged) = (install.clone(), staged.clone());
        self.guarded(json!({ "update": staged.version }), async move {
            me.wait_idle().await?;
            let (i, s) = (install.clone(), staged.clone());
            let applied = tokio::task::spawn_blocking(move || update::apply(&i, &s))
                .await
                .map_err(|e| DaemonError::Process(e.to_string()))?
                .map_err(process)?;
            let exe = install.exe.clone();
            let Some(hash) = crate::eval::file_hash(&exe) else {
                applied.rollback();
                return Err(DaemonError::Process(format!(
                    "cannot read {}",
                    exe.display()
                )));
            };
            me.broadcast(
                "daemon.update.installed",
                json!({ "from": from, "to": staged.version, "restart": false }),
            )
            .await;
            let undo: Box<dyn FnOnce() + Send> = Box::new(move || applied.rollback());
            me.hand_over(&exe, &hash, &version, None, Some(undo)).await
        })
        .await?;
        Ok(true)
    }
}
