//! Loads WASM component plugins into the PDH kernel and hot-reloads them.
//!
//! A plugin directory holds `pdh-plugin.toml`, the component artifact and an
//! optional config JSON Schema. [`WasmHost::load`] validates all of it and
//! type-checks the component's exports without running any guest code; the
//! result becomes a kernel [`pdh_kernel::Plugin`]. [`WasmHost::mount_watched`]
//! mounts it and reloads it whenever the directory changes.
//!
//! Guest imports (`pdh:core/host`) are served through the plugin's kernel
//! `Context`, so everything a guest does is scoped and logged. WASI access is
//! denied unless the manifest's `[capabilities]` grant it.
//!
//! See docs/adr/0002-wasm-host.md.

mod agent_loop;
mod cache;
mod caps;
mod commands;
mod engine;
mod error;
mod load;
mod manifest;
mod model;
mod plugin;
mod policy;
mod prompt;
mod reload;
mod runtime;
mod service;
mod ssrf;
mod state;
mod tool;
mod ui;

pub use cache::{cached_components, compile_count};
pub use caps::{EnvVar, Grants, NetRule};
pub use engine::{CACHE_ENV, HostConfig, WasmHost};
pub use error::{HostError, LoadError};
pub use load::{History, HistoryRead, LoadOptions, LoadedPlugin, LogRead, LogSource, SessionLog};
pub use manifest::{
    Capabilities, EventsSection, Kind, Limits, PluginManifest, UiSection, ViewMeta, World,
};
pub use reload::Reloader;
pub use ssrf::{ResolveFuture, Resolver, SharedResolver, SystemResolver, is_public};
