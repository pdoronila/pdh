use std::path::Path;
use std::sync::Arc;

use pdh_kernel::Plugin;
use pdh_native::NativeDeps;

use crate::DaemonError;
use crate::profile::Entry;

/// Loads an out-of-process plugin (see pdh-proc-host).
pub(crate) async fn load(
    dir: &Path,
    entry: &Entry,
    _deps: &NativeDeps,
) -> Result<Arc<dyn Plugin>, DaemonError> {
    let plugin = pdh_proc_host::load(dir, entry.config.clone())
        .map_err(|e| DaemonError::Process(e.to_string()))?;
    Ok(Arc::new(plugin))
}
