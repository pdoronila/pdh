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
use crate::update::{self, Applied, Install, Staged, UpdateError};

/// The daemon-wide update state.
pub struct UpdateCtl {
    status: Mutex<proto::UpdateStatus>,
    /// One check or install at a time.
    busy: tokio::sync::Mutex<()>,
    /// The release `daemon.update.available` was last logged for.
    announced: Mutex<Option<String>>,
    /// A release installed that needs a restart (another protocol): this
    /// daemon still reports the old version, so later checks must not
    /// install it again.
    installed_release: Mutex<Option<String>>,
    /// Tests point the check at a local server (and so enable it).
    #[cfg(test)]
    test_api: Mutex<Option<String>>,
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
            installed_release: Mutex::new(None),
            #[cfg(test)]
            test_api: Mutex::new(None),
        }
    }
}

impl UpdateCtl {
    #[cfg(test)]
    fn api_override(&self) -> Option<String> {
        self.test_api
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(not(test))]
    fn api_override(&self) -> Option<String> {
        None
    }

    fn enabled(&self) -> bool {
        update::enabled() || self.api_override().is_some()
    }

    fn api(&self) -> String {
        self.api_override().unwrap_or_else(update::api_base)
    }
}

fn restart_message(version: &str) -> String {
    format!("PDH {version} is installed; quit and reopen PDH to use it")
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
        if !self.update.enabled() {
            return Ok(self.set_update(
                "disabled",
                Some("this build updates through self-hosting".into()),
            ));
        }
        self.set_update("checking", None);
        let api = self.update.api();
        let found = async {
            let client = update::client()?;
            let release = update::latest(&client, &api).await?;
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
        {
            let mut installed = self
                .update
                .installed_release
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match installed.as_deref() {
                // Installed already, waiting for a restart: not again.
                Some(v) if v == latest => {
                    drop(installed);
                    return Ok(self.set_update("restart_needed", Some(restart_message(&latest))));
                }
                // A later release supersedes it.
                Some(_) => *installed = None,
                None => {}
            }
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
            Ok(false) => {
                *self
                    .update
                    .installed_release
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(latest.clone());
                Ok(self.set_update("restart_needed", Some(restart_message(&latest))))
            }
            // `install_release` logged the failure already (a failed
            // handover as `daemon.update.failed`).
            Err(e) => Ok(self.set_update("failed", Some(e.to_string()))),
        }
    }

    /// Logs `daemon.update.failed` for `version` and passes `e` on.
    async fn update_failed(&self, version: &str, e: DaemonError) -> DaemonError {
        self.broadcast(
            "daemon.update.failed",
            json!({ "version": version, "reason": e.to_string() }),
        )
        .await;
        e
    }

    /// Puts `staged` in place and hands the daemon over to it: `Ok(true)`.
    /// A release on another protocol is only installed: `Ok(false)`.
    async fn install_release(
        self: &Arc<Self>,
        install: &Install,
        staged: &Staged,
    ) -> Result<bool, DaemonError> {
        let from = env!("CARGO_PKG_VERSION");
        let version = match super::upgrade::binary_version(&staged.pdh()).await {
            Ok(version) => version,
            Err(e) => return Err(self.update_failed(&staged.version, e).await),
        };
        if version["protocol"].as_u64() != Some(u64::from(proto::PROTOCOL_VERSION)) {
            let (i, s) = (install.clone(), staged.clone());
            let applied = tokio::task::spawn_blocking(move || update::apply(&i, &s))
                .await
                .map_err(|e| DaemonError::Process(e.to_string()))
                .and_then(|r| r.map_err(process));
            let applied = match applied {
                Ok(applied) => applied,
                Err(e) => return Err(self.update_failed(&staged.version, e).await),
            };
            applied.finish();
            self.broadcast(
                "daemon.update.installed",
                json!({ "from": from, "to": staged.version, "restart": true }),
            )
            .await;
            return Ok(false);
        }
        // What `apply` swapped: rolled back if the handover fails, its file
        // backups dropped once it succeeded.
        let slot: Arc<Mutex<Option<Applied>>> = Arc::new(Mutex::new(None));
        let me = Arc::clone(self);
        let (install, staged) = (install.clone(), staged.clone());
        let held = Arc::clone(&slot);
        // A failure here is logged as `daemon.update.failed`.
        self.guarded(
            "daemon.update.failed",
            json!({ "version": staged.version }),
            async move {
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
                *held.lock().unwrap_or_else(PoisonError::into_inner) = Some(applied);
                let undo: Box<dyn FnOnce() + Send> = Box::new(move || {
                    if let Some(applied) =
                        held.lock().unwrap_or_else(PoisonError::into_inner).take()
                    {
                        applied.rollback();
                    }
                });
                me.hand_over(&exe, &hash, &version, None, Some(undo)).await
            },
        )
        .await?;
        let applied = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(applied) = applied {
            applied.finish();
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    //! `update_now`'s states against a fake GitHub API on 127.0.0.1.
    #![allow(clippy::unwrap_used)]

    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::path::Path;

    use super::*;
    use crate::server::DaemonConfig;

    fn sessions(home: &Path) -> Arc<Sessions> {
        Sessions::shared(DaemonConfig {
            home: home.to_owned(),
            token: "test".into(),
            redaction_key: Some([7; 32]),
            safe: false,
            credentials: None,
        })
    }

    /// Serves `status` with `body` to every request; the API root.
    fn fake_api(status: u16, body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                    if line == "\r\n" {
                        break;
                    }
                    line.clear();
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("http://{addr}")
    }

    fn release(tag: &str) -> String {
        json!({ "tag_name": tag, "draft": false, "prerelease": false, "assets": [], "body": "notes" })
            .to_string()
    }

    /// A daemon whose checks go to an API serving `status`/`body`, with
    /// automatic updates off.
    fn daemon(home: &Path, status: u16, body: String) -> Arc<Sessions> {
        std::fs::write(home.join("settings.toml"), "auto_update = false\n").unwrap();
        let s = sessions(home);
        *s.update.test_api.lock().unwrap() = Some(fake_api(status, body));
        s
    }

    #[tokio::test]
    async fn update_disabled_build_short_circuits() {
        if update::enabled() {
            return; // PDH_UPDATE_FORCE is set around this test run
        }
        let home = tempfile::tempdir().unwrap();
        let s = sessions(home.path());
        let st = s.update_now(true).await.unwrap();
        assert_eq!(st.state, "disabled");
        assert!(st.latest.is_none());
    }

    #[tokio::test]
    async fn update_same_version_is_up_to_date() {
        let home = tempfile::tempdir().unwrap();
        let current = env!("CARGO_PKG_VERSION");
        let s = daemon(home.path(), 200, release(&format!("v{current}")));
        let st = s.update_now(false).await.unwrap();
        assert_eq!(st.state, "up_to_date");
        assert_eq!(st.latest.as_deref(), Some(current));
        assert!(st.checked.is_some());
        let saved: proto::UpdateStatus = serde_json::from_slice(
            &std::fs::read(home.path().join("updates/status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved, st);
    }

    #[tokio::test]
    async fn update_newer_release_is_announced_once_when_auto_is_off() {
        let home = tempfile::tempdir().unwrap();
        let s = daemon(home.path(), 200, release("v999.0.0"));
        let st = s.update_now(false).await.unwrap();
        assert_eq!(st.state, "available");
        assert_eq!(st.latest.as_deref(), Some("999.0.0"));
        assert_eq!(
            s.update.announced.lock().unwrap().as_deref(),
            Some("999.0.0")
        );
        assert_eq!(s.update_now(false).await.unwrap().state, "available");
    }

    #[tokio::test]
    async fn update_restart_needed_release_is_not_installed_again() {
        let home = tempfile::tempdir().unwrap();
        let s = daemon(home.path(), 200, release("v999.0.0"));
        *s.update.installed_release.lock().unwrap() = Some("999.0.0".into());
        // Even an explicit Install stops before downloading or announcing.
        let st = s.update_now(true).await.unwrap();
        assert_eq!(st.state, "restart_needed");
        assert_eq!(
            st.message.as_deref(),
            Some("PDH 999.0.0 is installed; quit and reopen PDH to use it")
        );
        assert!(s.update.announced.lock().unwrap().is_none());
        assert!(!home.path().join("updates/999.0.0").exists());
    }

    #[tokio::test]
    async fn update_a_later_release_supersedes_the_installed_one() {
        let home = tempfile::tempdir().unwrap();
        let s = daemon(home.path(), 200, release("v999.1.0"));
        *s.update.installed_release.lock().unwrap() = Some("999.0.0".into());
        let st = s.update_now(false).await.unwrap();
        assert_eq!(st.state, "available");
        assert!(s.update.installed_release.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn update_api_errors_and_drafts_fail_the_check() {
        let home = tempfile::tempdir().unwrap();
        let s = daemon(home.path(), 500, "{}".into());
        let st = s.update_now(false).await.unwrap();
        assert_eq!(st.state, "failed");
        assert!(st.message.unwrap().contains("500"));

        let home = tempfile::tempdir().unwrap();
        let draft = json!({ "tag_name": "v999.0.0", "draft": true }).to_string();
        let s = daemon(home.path(), 200, draft);
        let st = s.update_now(false).await.unwrap();
        assert_eq!(st.state, "failed");
        assert!(st.message.unwrap().contains("draft"));
    }

    // --- `install_release` ---------------------------------------------

    use std::os::unix::fs::PermissionsExt;

    /// Writes an executable shell script and returns its path.
    fn stub_bin(dir: &Path, name: &str, script: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn write_stub_tree(root: &Path, scripts: &[(&str, &str)]) {
        for (name, script) in scripts {
            stub_bin(&root.join("bin"), name, script);
        }
    }

    fn staged_for(root: &Path) -> Staged {
        Staged {
            version: "0.0.0".into(),
            kind: update::Kind::Tree,
            root: root.to_path_buf(),
        }
    }

    fn install_for(root: &Path, exe: &Path, home: &Path) -> Install {
        Install {
            kind: update::Kind::Tree,
            exe: exe.to_path_buf(),
            root: root.to_path_buf(),
            home: home.to_path_buf(),
        }
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[tokio::test]
    async fn update_restart_needed_install_replaces_bin_and_drops_file_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let install_root = tmp.path().join("install");
        let protocol = proto::PROTOCOL_VERSION;
        let old_pdh = stub_bin(
            &install_root.join("bin"),
            "pdh",
            &format!("#!/bin/sh\nprintf '{{\"version\":\"0.0.0\",\"protocol\":{protocol}}}'\n"),
        );
        stub_bin(
            &install_root.join("bin"),
            "pdh-tui",
            "#!/bin/sh\necho 'old-tui'\n",
        );
        let staged_root = tmp.path().join("staged");
        // A release that speaks another protocol.
        write_stub_tree(
            &staged_root,
            &[
                (
                    "pdh",
                    "#!/bin/sh\nif [ \"$1\" = version ]; then\nprintf '{\"version\":\"0.0.0\",\"protocol\":999}'\nelse\nexit 1\nfi\n",
                ),
                ("pdh-tui", "#!/bin/sh\necho 'new-tui'\n"),
            ],
        );
        let install = install_for(&install_root, &old_pdh, &home);
        let staged = staged_for(&staged_root);
        let s = sessions(&home);
        let restart = s.install_release(&install, &staged).await.unwrap();
        assert!(!restart, "a release on another protocol needs a restart");
        assert_eq!(
            read(&install_root.join("bin/pdh")),
            read(&staged_root.join("bin/pdh"))
        );
        assert_eq!(
            read(&install_root.join("bin/pdh-tui")),
            "#!/bin/sh\necho 'new-tui'\n"
        );
        // Nothing is left behind: apply finished, no .pdh-old/.pdh-new.
        assert!(!install_root.join("bin/.pdh.pdh-old").exists());
        assert!(!install_root.join("bin/.pdh.pdh-new").exists());
        assert!(!install_root.join("bin/.pdh-tui.pdh-old").exists());
        assert!(!install_root.join("bin/.pdh-tui.pdh-new").exists());
    }

    #[tokio::test]
    async fn update_rollback_on_failed_handover() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let install_root = tmp.path().join("install");
        // The old binary agrees the new one speaks the same protocol, and
        // fails on any other argument (so spawn_successor fails).
        let protocol = proto::PROTOCOL_VERSION;
        let stub = format!(
            "#!/bin/sh\nif [ \"$1\" = version ]; then\nprintf '{{\"version\":\"0.0.0\",\"protocol\":{protocol}}}'\nelse\nexit 1\nfi\n"
        );
        let new_stub = format!(
            "#!/bin/sh\n# new\nif [ \"$1\" = version ]; then\nprintf '{{\"version\":\"0.0.0\",\"protocol\":{protocol}}}'\nelse\nexit 1\nfi\n"
        );
        let old_pdh = stub_bin(&install_root.join("bin"), "pdh", &stub);
        stub_bin(
            &install_root.join("bin"),
            "pdh-tui",
            "#!/bin/sh\necho 'old-tui'\n",
        );
        let staged_root = tmp.path().join("staged");
        write_stub_tree(
            &staged_root,
            &[
                ("pdh", &new_stub),
                ("pdh-tui", "#!/bin/sh\necho 'new-tui'\n"),
            ],
        );
        let install = install_for(&install_root, &old_pdh, &home);
        let staged = staged_for(&staged_root);
        let s = sessions(&home);
        let e = s.install_release(&install, &staged).await.unwrap_err();
        assert!(e.to_string().contains("exited"), "{e}");
        // The failed handover rolled the files back.
        assert_eq!(read(&install_root.join("bin/pdh")), stub);
        assert_eq!(
            read(&install_root.join("bin/pdh-tui")),
            "#!/bin/sh\necho 'old-tui'\n"
        );
        assert!(!install_root.join("bin/.pdh.pdh-old").exists());
        assert!(!install_root.join("bin/.pdh.pdh-new").exists());
        assert!(!install_root.join("bin/.pdh-tui.pdh-old").exists());
        assert!(!install_root.join("bin/.pdh-tui.pdh-new").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_failed_handover_logs_daemon_update_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        // A live session (native plugins only) to log the outcome into.
        let source = home.join("source.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"loop\"\nnative = \"global-host\"\n",
        )
        .unwrap();
        let workspace = home.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let s = sessions(&home);
        let id = s
            .create(proto::SessionCreate {
                profile: source,
                workspace,
                env: Default::default(),
                title: None,
                patches: Vec::new(),
                safe: false,
                agent: None,
                codemax: None,
                code_mode: None,
            })
            .await
            .unwrap()
            .session_id;
        // Same protocol, but the successor fails to start.
        let protocol = proto::PROTOCOL_VERSION;
        let stub = |tag: &str| {
            format!(
                "#!/bin/sh\n# {tag}\nif [ \"$1\" = version ]; then\nprintf '{{\"version\":\"0.0.0\",\"protocol\":{protocol}}}'\nelse\nexit 1\nfi\n"
            )
        };
        let install_root = tmp.path().join("install");
        let old_pdh = stub_bin(&install_root.join("bin"), "pdh", &stub("old"));
        let staged_root = tmp.path().join("staged");
        write_stub_tree(&staged_root, &[("pdh", &stub("new"))]);
        let install = install_for(&install_root, &old_pdh, &home);
        s.install_release(&install, &staged_for(&staged_root))
            .await
            .unwrap_err();
        // The session was resumed after the failed handover; its log (the
        // closed run and the resumed one) holds the outcome.
        let running = s.get(&id).await.expect("resumed after the failure");
        running.session.kernel().flush_log().unwrap();
        let topics: Vec<String> = read(&running.log())
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|e| e["topic"].as_str().map(str::to_owned))
            .collect();
        assert!(
            topics.iter().any(|t| t == "daemon.update.failed"),
            "{topics:?}"
        );
        assert!(
            !topics.iter().any(|t| t == "daemon.upgrade.failed"),
            "{topics:?}"
        );
        s.close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn update_finish_after_successful_handover() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let install_root = tmp.path().join("install");
        // The old and the new binary both answer `ready <pid>` on `daemon --takeover`.
        let protocol = proto::PROTOCOL_VERSION;
        let success = format!(
            "#!/bin/sh\nif [ \"$1\" = version ]; then\nprintf '{{\"version\":\"0.0.0\",\"protocol\":{protocol}}}'\nelse\necho 'ready 12345'\nfi\n"
        );
        let new_success = format!(
            "#!/bin/sh\n# new\nif [ \"$1\" = version ]; then\nprintf '{{\"version\":\"0.0.0\",\"protocol\":{protocol}}}'\nelse\necho 'ready 12345'\nfi\n"
        );
        let old_pdh = stub_bin(&install_root.join("bin"), "pdh", &success);
        stub_bin(
            &install_root.join("bin"),
            "pdh-tui",
            "#!/bin/sh\necho 'old-tui'\n",
        );
        let staged_root = tmp.path().join("staged");
        write_stub_tree(
            &staged_root,
            &[
                ("pdh", &new_success),
                ("pdh-tui", "#!/bin/sh\necho 'new-tui'\n"),
            ],
        );
        let install = install_for(&install_root, &old_pdh, &home);
        let staged = staged_for(&staged_root);
        let s = sessions(&home);
        let ok = s.install_release(&install, &staged).await.unwrap();
        assert!(ok, "a same-protocol release hands over");
        assert!(read(&install_root.join("bin/pdh")).contains("# new"));
        assert_eq!(
            read(&install_root.join("bin/pdh")),
            read(&staged_root.join("bin/pdh"))
        );
        assert!(!install_root.join("bin/.pdh.pdh-old").exists());
        assert!(read(&install_root.join("bin/pdh-tui")).contains("new-tui"));
        assert!(!install_root.join("bin/.pdh-tui.pdh-old").exists());
    }

    #[tokio::test]
    async fn update_one_check_at_a_time() {
        let home = tempfile::tempdir().unwrap();
        let s = daemon(home.path(), 200, release("v999.0.0"));
        let busy = s.update.busy.lock().await;
        let e = s.update_now(false).await.unwrap_err();
        assert!(e.to_string().contains("already checking"));
        drop(busy);
        assert_eq!(s.update_now(false).await.unwrap().state, "available");
    }
}
