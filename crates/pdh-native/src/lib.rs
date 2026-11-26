//! Kernel-adjacent native plugins: trusted code that needs host access or
//! sits on every tool call.
//!
//! - [`ToolRegistry`] (`tool-registry@1`): the single dispatch path for tool
//!   calls. Runs `policy@1`, waits for approvals, routes to the `tool@1`
//!   provider and logs the whole lifecycle.
//! - [`HostExec`] (`exec@1`): runs shell commands in the workspace with no
//!   sandbox, streaming output to the log. Replaced by `sandbox@1` later.
//!
//! The session store, router, compactor, prompt assembler, skills and hooks
//! moved to WASM service plugins (docs/adr/0015).
//!
//! See docs/adr/0003-minimal-agent.md for the service contracts.
//!

//! Native plugins are built by [`Factory`]s: each crate that has some
//! exports its own (`pdh_native::factories()`, `pdh_sandbox::factories()`,
//! the daemon's), and the daemon looks a profile's `native = "<name>"` up in
//! the [`Natives`] it assembles. The daemon knows no plugin by name; what a
//! factory needs from the session comes from the [`NativeHost`], by type.

mod catalog;
mod exec;
mod registry;

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub use exec::{GroupKill, HostExec, own_process_group};
use pdh_kernel::{Kernel, Plugin, ServiceName};
pub use registry::{RecordedCall, ToolRegistry, recorded_calls};
use serde_json::Value;

/// What a session offers its native plugins: the common parts, plus typed
/// extensions a session adds for the plugins that need them (the sandboxes,
/// the keychain, a way to start child sessions, ...).
#[derive(Clone)]
pub struct NativeHost {
    pub kernel: Kernel,
    pub log_path: PathBuf,
    pub workspace: PathBuf,
    pub session_id: String,
    /// `$PDH_HOME`; a slot's `config.home` overrides it.
    pub home: PathBuf,
    extensions: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl NativeHost {
    pub fn new(
        kernel: Kernel,
        log_path: PathBuf,
        workspace: PathBuf,
        session_id: String,
        home: PathBuf,
    ) -> Self {
        Self {
            kernel,
            log_path,
            workspace,
            session_id,
            home,
            extensions: HashMap::new(),
        }
    }

    /// Adds an extension, replacing one of the same type.
    pub fn with<T: Any + Send + Sync>(mut self, value: Arc<T>) -> Self {
        self.extensions.insert(TypeId::of::<T>(), value);
        self
    }

    /// The extension of type `T`, if the session added one.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.extensions
            .get(&TypeId::of::<T>())
            .cloned()
            .and_then(|v| v.downcast::<T>().ok())
    }

    /// `config.home`, else [`NativeHost::home`].
    pub fn home_for(&self, config: &Value) -> PathBuf {
        config["home"]
            .as_str()
            .map_or_else(|| self.home.clone(), PathBuf::from)
    }
}

/// Builds a native plugin from its profile name and config.
pub type Build = fn(&NativeHost, &str, &Value) -> Result<Arc<dyn Plugin>, String>;

/// One native plugin (or a family: a `name` ending in `*` matches by prefix,
/// as `sandbox-*` does).
#[derive(Clone, Copy)]
pub struct Factory {
    pub name: &'static str,
    pub build: Build,
}

impl Factory {
    fn matches(&self, name: &str) -> bool {
        match self.name.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => self.name == name,
        }
    }
}

/// The native plugins a daemon knows, by profile name. Exact names win over
/// prefixes.
#[derive(Clone, Default)]
pub struct Natives(Vec<Factory>);

impl Natives {
    pub fn with(mut self, factories: impl IntoIterator<Item = Factory>) -> Self {
        self.0.extend(factories);
        self
    }

    /// Builds `name`, or `None` if no factory has it.
    pub fn build(
        &self,
        host: &NativeHost,
        name: &str,
        config: &Value,
    ) -> Option<Result<Arc<dyn Plugin>, String>> {
        let exact = self.0.iter().find(|f| f.name == name);
        exact
            .or_else(|| self.0.iter().find(|f| f.matches(name)))
            .map(|f| (f.build)(host, name, config))
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.0.iter().map(|f| f.name).collect()
    }
}

/// Recorded tool calls a replayed session's registry answers from
/// (`pdh replay`).
pub struct Replay(pub Vec<RecordedCall>);

/// This crate's native plugins: `tool-registry` (replaying when the session
/// has a [`Replay`]) and `host-exec`.
pub fn factories() -> [Factory; 2] {
    [
        Factory {
            name: "tool-registry",
            build: |host, _, config| {
                let registry = match host.get::<Replay>() {
                    Some(replay) => ToolRegistry::replaying(replay.0.clone()),
                    None => ToolRegistry::new(),
                };
                Ok(Arc::new(registry.with_config(config)))
            },
        },
        Factory {
            name: "host-exec",
            build: |host, _, _| Ok(Arc::new(HostExec::new(host.workspace.clone()))),
        },
    ]
}

/// Collection services the agent plugins rely on; declare them on the kernel.
pub fn collections() -> Vec<ServiceName> {
    vec![
        svc("tool@1"),
        svc("ui@1"),
        svc("prompt-section@1"),
        svc("skill@1"),
        svc("model-provider@1"),
        // Web search backends, one plugin per provider (ADR 0028).
        svc("web-search-provider@1"),
        // Page fetchers (jina, firecrawl), one plugin each (ADR 0028).
        svc("web-fetcher@1"),
        // Composer commands: commands-core and any plugin's own
        // (`/pipeline`), ADR 0014.
        svc("command@1"),
    ]
}

pub(crate) fn svc(name: &'static str) -> ServiceName {
    // Only called with literals below; a typo is caught by the tests.
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}
