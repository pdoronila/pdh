use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use pdh_kernel::Plugin;
use pdh_native::NativeHost;
use pdh_proc_host::SandboxMode;

use crate::DaemonError;
use crate::profile::Entry;

/// Loads an out-of-process plugin (see pdh-proc-host).
///
/// With a sandbox in the profile, a plugin whose manifest allows it
/// (`[sandbox] mode = "preferred" | "required"`) runs inside the session's
/// container for its image: its directory mounted read-only under
/// `/plugins`, the workspace at `/workspace`, network only if the manifest
/// asks for it and the sandbox slot sets `plugin_network = true`. A `host`
/// plugin, or any plugin without a sandbox, runs on the host;
/// `mode = "required"` without a sandbox is an error.
///
/// The entry's granted env names (`env = [...]`) are set in the process,
/// with the session's values (the creating client's) over the daemon's.
pub(crate) async fn load(
    dir: &Path,
    entry: &Entry,
    deps: &NativeHost,
    sandboxes: Option<&Arc<pdh_sandbox::Sandboxes>>,
    plugin_network: bool,
    granted: BTreeMap<String, String>,
) -> Result<Arc<dyn Plugin>, DaemonError> {
    let plugin = pdh_proc_host::load(dir, entry.config.clone())
        .map_err(|e| DaemonError::Process(e.to_string()))?
        .with_env(granted);
    let plugin = match &entry.provide_as {
        Some(name) => plugin.with_provide_as(
            pdh_kernel::ServiceName::new(name)
                .map_err(|e| DaemonError::Profile(format!("slot {}: as: {e}", entry.slot)))?,
            &entry.slot,
        ),
        None => plugin,
    };
    let spec = plugin.sandbox().clone();
    let sandbox = match (spec.mode, sandboxes) {
        (SandboxMode::Host, _) | (SandboxMode::Preferred, None) => None,
        (SandboxMode::Required, None) => {
            return Err(DaemonError::Process(format!(
                "{} requires a sandbox; add a sandbox slot to the profile",
                dir.display()
            )));
        }
        (_, Some(s)) => Some(Arc::clone(s)),
    };
    let Some(sandboxes) = sandbox else {
        return Ok(Arc::new(plugin.with_workspace(&deps.workspace)));
    };
    let mount = pdh_sandbox::plugin_mount(plugin.dir());
    let (id, _) = sandboxes
        .ensure(
            spec.image.as_deref(),
            std::slice::from_ref(&mount),
            spec.network && plugin_network,
        )
        .await
        .map_err(|e| DaemonError::Process(format!("sandbox for {}: {e}", dir.display())))?;
    let backend = Arc::clone(sandboxes.backend());
    let workspace = if backend.isolated() {
        std::path::PathBuf::from(pdh_sandbox::WORKSPACE)
    } else {
        deps.workspace.clone()
    };
    let cwd = mount.guest.clone();
    let launcher: pdh_proc_host::Launcher = Arc::new(move |launch| {
        // The manifest's command as written: a relative program is found in
        // the plugin directory (the container's cwd) or on the image's PATH.
        let mut env = launch.env.clone();
        env.insert("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned());
        backend.command(&id, &launch.command, &cwd, &env, true)
    });
    Ok(Arc::new(
        plugin.with_launcher(launcher).with_workspace(workspace),
    ))
}
