//! The PDH kernel: scopes, the plugin registry, the service registry and the
//! event bus that feeds the session log.
//!
//! It knows nothing about models, tools, sessions or UI. Plugins implement
//! [`Plugin`]; everything they do goes through their [`Context`], is recorded
//! in their scope, and is undone when the scope is disposed. Every bus event
//! is written to the log before it is dispatched.
//!
//! See docs/design.md (Kernel) and docs/adr/0001-kernel-runtime-model.md.

mod bus;
mod context;
mod error;
mod graph;
mod kernel;
mod manifest;
mod scope;
mod service;

pub use bus::Subscription;
pub use context::Context;
pub use error::{BoxError, KernelError, ServiceError};
pub use kernel::{Kernel, KernelBuilder, PluginInfo, PluginState, Snapshot};
pub use manifest::{Manifest, Plugin, PluginId};
pub use pdh_log::{Event, Redactor, ScopeId, SessionId, SinkStats};
pub use scope::ScopeState;
pub use service::{BoxFuture, ProviderRef, Service, ServiceName, ServiceObj};
