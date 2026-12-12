//! The global host (ADR 0038): one hidden session per daemon home that
//! draws the `global`-region views — the task list (`pdh.tasks`), the
//! pipelines (`pdh.pipeline`) and the automations (`pdh.automations`, ADR
//! 0041) — so a client sees them with no session of yours open.
//!
//! - **What it mounts:** [`profile`] — `tasks` and `pipeline` in their global
//!   mode (`config.global`), `automations` (it fires schedules and todo
//!   agents), `sessions` (for the factory's reviewer and
//!   pipeline stages), the `settings`-region sections
//!   (`settings`, ADR 0045; `settings-skills`, ADR 0042), and [`NoTurns`] in the `loop` slot: the session
//!   driver needs an `agent-loop@1`, and this one never calls a model.
//! - **Who finds it:** the daemon (`Sessions::global`, `session.global`), by
//!   the `role` file `global` in its session folder, like the main session's
//!   `main`.

use std::path::Path;
use std::sync::Arc;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::Value;

/// The `role` file's text.
pub const ROLE: &str = "global";

/// Its title, for logs and `daemon.info`.
pub const TITLE: &str = "Global";

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

/// The global host's profile: only native plugins, the task list's gate on
/// when `factory` (the `factory` patch is switched on in Settings).
pub fn profile(home: &Path, factory: bool) -> Result<String, String> {
    let home = home.display().to_string();
    let entry = |slot: &str, native: &str, config: Option<toml::Table>| {
        let mut t = toml::Table::new();
        t.insert("slot".into(), toml::Value::String(slot.into()));
        t.insert("native".into(), toml::Value::String(native.into()));
        if let Some(c) = config {
            t.insert("config".into(), toml::Value::Table(c));
        }
        toml::Value::Table(t)
    };
    let config = |factory: Option<bool>| {
        let mut c = toml::Table::new();
        c.insert("home".into(), toml::Value::String(home.clone()));
        c.insert("global".into(), toml::Value::Boolean(true));
        if let Some(f) = factory {
            c.insert("factory".into(), toml::Value::Boolean(f));
        }
        c
    };
    let plugins = vec![
        entry("loop", "global-host", None),
        entry("sessions", "sessions", None),
        entry("tasks", "tasks", Some(config(Some(factory)))),
        entry("pipeline", "pipeline", Some(config(None))),
        entry("automations", "automations", Some(config(None))),
        entry("settings", "settings", Some(config(None))),
        entry("settings-skills", "settings-skills", Some(config(None))),
        entry("spend", "spend", Some(config(None))),
    ];
    let mut doc = toml::Table::new();
    doc.insert("plugin".into(), toml::Value::Array(plugins));
    let text = toml::to_string(&doc).map_err(|e| e.to_string())?;
    Ok(format!(
        "# The global host (ADR 0038), written by the daemon: edits are replaced.\n\n{text}"
    ))
}

/// `pdh.global-host`: the global host's `agent-loop@1`. It takes no turns.
pub struct NoTurns {
    manifest: Manifest,
}

impl Default for NoTurns {
    fn default() -> Self {
        Self {
            manifest: Manifest::new("pdh.global-host", env!("CARGO_PKG_VERSION"))
                .provides(svc("agent-loop@1")),
        }
    }
}

impl Plugin for NoTurns {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(svc("agent-loop@1"), Arc::new(Refuse))?;
        Ok(())
    }
}

struct Refuse;

impl ServiceObj for Refuse {
    fn call<'a>(
        &'a self,
        method: &'a str,
        _args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            Err(ServiceError::Failed(format!(
                "the global host takes no turns ({method}): open a session for that"
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_profile_mounts_only_the_global_natives_with_this_home() {
        let text = profile(Path::new("/h \"q\""), true).unwrap();
        let p: crate::profile::Profile = toml::from_str(&text).unwrap();
        let slots: Vec<(&str, Option<&str>)> = p
            .plugins
            .iter()
            .map(|e| (e.slot.as_str(), e.native.as_deref()))
            .collect();
        assert_eq!(
            slots,
            [
                ("loop", Some("global-host")),
                ("sessions", Some("sessions")),
                ("tasks", Some("tasks")),
                ("pipeline", Some("pipeline")),
                ("automations", Some("automations")),
                ("settings", Some("settings")),
                ("settings-skills", Some("settings-skills")),
                ("spend", Some("spend")),
            ]
        );
        let tasks = p.entry("tasks").unwrap();
        assert_eq!(tasks.config["home"], "/h \"q\"");
        assert_eq!(tasks.config["global"], true);
        assert_eq!(tasks.config["factory"], true);
        assert!(p.plugins.iter().all(|e| e.wasm.is_none()));
        let off = profile(Path::new("/h"), false).unwrap();
        let p: crate::profile::Profile = toml::from_str(&off).unwrap();
        assert_eq!(p.entry("tasks").unwrap().config["factory"], false);
    }
}
