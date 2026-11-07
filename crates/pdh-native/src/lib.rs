//! Kernel-adjacent native plugins: trusted code that needs host access or
//! sits on every tool call.
//!
//! - [`ToolRegistry`] (`tool-registry@1`): the single dispatch path for tool
//!   calls. Runs `policy@1`, waits for approvals, routes to the `tool@1`
//!   provider and logs the whole lifecycle.
//! - [`SessionStore`] (`session-store@1`): the transcript, folded from the
//!   session log so it survives remounts and restarts.
//! - [`HostExec`] (`exec@1`): runs shell commands in the workspace with no
//!   sandbox, streaming output to the log. Replaced by `sandbox@1` later.
//!
//! - [`compactor::Compactor`] (`compactor@1`): replaces old messages in the
//!   model's view with a summary near the context window.
//! - [`hooks::Hooks`] (`hook@1`): user shell commands bound to tool calls
//!   and turn ends, annotating or blocking.
//!
//! See docs/adr/0003-minimal-agent.md for the service contracts.

pub mod compactor;
mod exec;
pub mod hooks;
pub mod prompt;
mod registry;
pub mod router;
mod session;
pub mod skills;

use std::path::PathBuf;
use std::sync::Arc;

pub use exec::HostExec;
use pdh_kernel::{Kernel, Plugin, ServiceName};
pub use registry::{RecordedCall, ToolRegistry, recorded_calls};
pub use session::{SessionStore, View, fold_messages};

/// What native plugins may need from the daemon.
#[derive(Clone)]
pub struct NativeDeps {
    pub kernel: Kernel,
    pub log_path: PathBuf,
    pub workspace: PathBuf,
}

/// A native plugin by profile name, or `None` if unknown.
pub fn by_name(
    name: &str,
    deps: &NativeDeps,
    config: &serde_json::Value,
) -> Option<Arc<dyn Plugin>> {
    Some(match name {
        "tool-registry" => Arc::new(ToolRegistry::new().with_config(config)),
        "session-store" => Arc::new(SessionStore::new(
            deps.kernel.clone(),
            deps.log_path.clone(),
        )),
        "host-exec" => Arc::new(HostExec::new(deps.workspace.clone())),
        "prompt-assembler" => {
            Arc::new(prompt::PromptAssembler::new(deps.workspace.clone(), config))
        }
        "skills" => Arc::new(skills::Skills::new(config)),
        "hooks" => Arc::new(hooks::Hooks::new(config)),
        "router" => Arc::new(router::Router::new(
            deps.kernel.clone(),
            deps.log_path.clone(),
            config,
        )),
        "compactor-summarize" => Arc::new(compactor::Compactor::new(
            compactor::Strategy::Summarize,
            config,
        )),
        "compactor-truncate" => Arc::new(compactor::Compactor::new(
            compactor::Strategy::Truncate,
            config,
        )),
        _ => return None,
    })
}

/// Collection services the agent plugins rely on; declare them on the kernel.
pub fn collections() -> Vec<ServiceName> {
    vec![
        svc("tool@1"),
        svc("ui@1"),
        svc("prompt-section@1"),
        svc("skill@1"),
        svc("model-provider@1"),
    ]
}

pub(crate) fn svc(name: &'static str) -> ServiceName {
    // Only called with literals below; a typo is caught by the tests.
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}
