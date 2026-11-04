use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use pdh_kernel::{Kernel, PluginId};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::manifest::PluginManifest;
use crate::{HostError, LoadedPlugin, WasmHost};

const DEBOUNCE: Duration = Duration::from_millis(250);

/// Keeps a mounted plugin in sync with its directory. Dropping it stops
/// watching; the plugin stays mounted.
pub struct Reloader {
    id: PluginId,
    _watcher: RecommendedWatcher,
    task: JoinHandle<()>,
}

impl Reloader {
    pub fn plugin_id(&self) -> &PluginId {
        &self.id
    }
}

impl Drop for Reloader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WasmHost {
    /// Loads the plugin in `dir`, mounts it, and reloads it whenever the
    /// directory changes.
    pub async fn mount_watched(
        &self,
        kernel: &Kernel,
        dir: &Path,
        config: Value,
    ) -> Result<Reloader, HostError> {
        let loaded = self.load_blocking(dir.to_owned(), config.clone()).await?;
        let id = loaded.manifest().id.clone();
        let hash = loaded.artifact_hash();
        kernel.mount(loaded.into_plugin()).await?;

        let (tx, rx) = mpsc::unbounded_channel();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_ok_and(|e| !e.kind.is_access()) {
                    let _ = tx.send(());
                }
            })?;
        watcher.watch(dir, RecursiveMode::NonRecursive)?;

        let state = Watched {
            host: self.clone(),
            kernel: kernel.clone(),
            dir: dir.to_owned(),
            config,
            id: id.clone(),
            hash,
        };
        let task = tokio::spawn(state.run(rx));
        Ok(Reloader {
            id,
            _watcher: watcher,
            task,
        })
    }

    async fn load_blocking(
        &self,
        dir: PathBuf,
        config: Value,
    ) -> Result<LoadedPlugin, crate::LoadError> {
        let host = self.clone();
        tokio::task::spawn_blocking(move || host.load(&dir, config))
            .await
            .map_err(|e| crate::LoadError::Engine(format!("load task failed: {e}")))?
    }
}

struct Watched {
    host: WasmHost,
    kernel: Kernel,
    dir: PathBuf,
    config: Value,
    id: PluginId,
    hash: [u8; 32],
}

impl Watched {
    async fn run(mut self, mut changes: mpsc::UnboundedReceiver<()>) {
        while changes.recv().await.is_some() {
            // Debounce: wait until the directory has been quiet for 250ms.
            while let Ok(Some(())) = tokio::time::timeout(DEBOUNCE, changes.recv()).await {}
            self.reload().await;
        }
    }

    /// Steps 1-5 of the reload flow (design.md, Hot reload flow). The new
    /// artifact is fully validated before the running version is touched.
    async fn reload(&mut self) {
        let dir = self.dir.display().to_string();
        self.emit("plugin.changed", json!({ "plugin": self.id, "dir": dir }));
        let old_hash = hex::encode(self.hash);
        let loaded = match self
            .host
            .load_blocking(self.dir.clone(), self.config.clone())
            .await
        {
            Ok(loaded) => loaded,
            Err(error) => {
                self.emit(
                    "plugin.reload.failed",
                    json!({
                        "plugin": self.id,
                        "error": error.to_string(),
                        "old_hash": old_hash,
                        "new_hash": artifact_hash(&self.dir),
                    }),
                );
                return;
            }
        };
        let new_hash = loaded.artifact_hash();
        if new_hash == self.hash && loaded.manifest().id == self.id {
            return; // touched, not changed
        }
        let new_id = loaded.manifest().id.clone();
        match self.kernel.replace(&self.id, loaded.into_plugin()).await {
            Ok(state) => {
                self.emit(
                    "plugin.reloaded",
                    json!({
                        "plugin": new_id,
                        "previous": self.id,
                        "old_hash": old_hash,
                        "new_hash": hex::encode(new_hash),
                        "state": state,
                    }),
                );
                self.id = new_id;
                self.hash = new_hash;
            }
            Err(error) => self.emit(
                "plugin.reload.failed",
                json!({
                    "plugin": self.id,
                    "error": error.to_string(),
                    "old_hash": old_hash,
                    "new_hash": hex::encode(new_hash),
                }),
            ),
        }
    }

    fn emit(&self, topic: &str, payload: Value) {
        if let Err(error) = self.kernel.emit(topic, payload) {
            tracing::error!(%error, topic, "failed to log reload event");
        }
    }
}

/// Hash of whatever the manifest currently names as the artifact, for
/// reporting a failed reload.
fn artifact_hash(dir: &Path) -> Option<String> {
    let manifest = PluginManifest::read(dir).ok()?;
    let bytes = std::fs::read(dir.join(manifest.plugin.artifact)).ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}
