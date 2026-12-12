//! The native plugins this daemon can load, assembled from each crate's
//! factories (docs/adr/0016). Nothing else in the daemon names one.
//!
//! The daemon's own (`credentials`, `selfhost`, `subagent`, `creator`) need
//! parts of the session no other crate has; the session adds them to the
//! [`NativeHost`] as one [`SessionParts`] extension.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};

use pdh_log::Redactor;
use pdh_native::{Factory, NativeHost, Natives};

use crate::Approvals;

/// Every native plugin the daemon knows.
pub fn natives() -> Natives {
    Natives::default()
        .with(pdh_native::factories())
        .with(pdh_sandbox::factories())
        .with(pdh_terminal::factories())
        .with(factories())
}

/// What the daemon's own native plugins need from their session.
pub(crate) struct SessionParts {
    pub profile_path: PathBuf,
    /// The env the client that created the session passed.
    pub env: BTreeMap<String, String>,
    pub approvals: Approvals,
    pub children: Option<Arc<dyn crate::subagent::Children>>,
    pub upgrader: Option<Arc<dyn crate::selfhost::Upgrader>>,
    pub orchestrator: Option<Arc<dyn crate::orchestrator::Orchestrator>>,
    pub settings: Option<Arc<dyn crate::settings_views::sections::SettingsHost>>,
    pub credentials: Option<pdh_credentials::Credentials>,
    pub redactor: Arc<Redactor>,
    /// The session itself, once it exists (Creator drives it).
    pub session: Arc<OnceLock<Weak<crate::session::Inner>>>,
}

fn parts(host: &NativeHost) -> Result<Arc<SessionParts>, String> {
    host.get::<SessionParts>()
        .ok_or_else(|| "this plugin needs a daemon session".to_owned())
}

fn factories() -> [Factory; 13] {
    [
        // The spend chart as a view (ADR 0042 phase C): global host.
        Factory {
            name: "spend",
            build: |host, _, config| {
                Ok(Arc::new(crate::spend_view::SpendPlugin::new(
                    host.home_for(config),
                )))
            },
        },
        // Settings sections as views (ADR 0042, decision 9): global host.
        Factory {
            name: "settings-skills",
            build: |host, _, config| {
                Ok(Arc::new(crate::settings_views::SkillsPlugin::new(
                    host.home_for(config),
                )))
            },
        },
        // The Settings page's own sections (ADR 0045 phase 4): global host.
        Factory {
            name: "settings",
            build: |host, _, config| {
                let settings = parts(host)?
                    .settings
                    .clone()
                    .ok_or("the Settings sections need the daemon")?;
                Ok(Arc::new(
                    crate::settings_views::sections::SettingsPlugin::new(
                        host.home_for(config),
                        settings,
                    ),
                ))
            },
        },
        // The global host's loop (ADR 0038): takes no turns.
        Factory {
            name: "global-host",
            build: |_, _, _| Ok(Arc::new(crate::global::NoTurns::default())),
        },
        // Automations (ADR 0041): the global host's schedules and todo agents.
        Factory {
            name: "automations",
            build: |host, _, config| {
                let orchestrator = parts(host).ok().and_then(|p| p.orchestrator.clone());
                Ok(Arc::new(crate::automations::AutomationsPlugin::new(
                    host.session_id.clone(),
                    host.home_for(config),
                    orchestrator,
                )))
            },
        },
        Factory {
            name: "pipeline",
            build: |host, _, config| {
                Ok(Arc::new(crate::pipeline::PipelinePlugin::new(
                    host.session_id.clone(),
                    host.workspace.clone(),
                    host.home_for(config),
                    host.log_path.clone(),
                    config,
                )))
            },
        },
        Factory {
            name: "sessions",
            build: |host, _, _| {
                let p = parts(host)?;
                Ok(Arc::new(crate::orchestrator::SessionsPlugin::new(
                    host.session_id.clone(),
                    p.orchestrator.clone(),
                )))
            },
        },
        Factory {
            name: "orchestrator",
            build: |host, _, _| {
                let p = parts(host)?;
                Ok(Arc::new(crate::orchestrator::OrchestratorPlugin::new(
                    host.session_id.clone(),
                    p.orchestrator.clone(),
                )))
            },
        },
        Factory {
            name: "tasks",
            build: |host, _, config| {
                let orchestrator = parts(host).ok().and_then(|p| p.orchestrator.clone());
                Ok(Arc::new(
                    crate::tasks::TasksPlugin::new(
                        host.session_id.clone(),
                        host.workspace.clone(),
                        host.home_for(config),
                    )
                    .factory(config["factory"] == true)
                    .global(config["global"] == true)
                    .orchestrator(orchestrator),
                ))
            },
        },
        Factory {
            name: "credentials",
            build: |host, _, config| {
                let p = parts(host)?;
                Ok(Arc::new(crate::credentials::CredentialsPlugin::new(
                    p.credentials.clone(),
                    Arc::clone(&p.redactor),
                    config.clone(),
                )))
            },
        },
        Factory {
            name: "selfhost",
            build: |host, _, config| {
                if !crate::SELFHOST_ENABLED {
                    return Err(crate::SELFHOST_COMPILED_OUT.into());
                }
                let p = parts(host)?;
                Ok(Arc::new(crate::selfhost::SelfHost::new(
                    crate::selfhost::Config::from_json(config, host.home_for(config)),
                    p.profile_path.clone(),
                    p.upgrader.clone(),
                )))
            },
        },
        Factory {
            name: "subagent",
            build: |host, _, config| {
                let p = parts(host)?;
                let home = host.home_for(config);
                let children = p.children.clone().unwrap_or_else(|| {
                    Arc::new(crate::subagent::LocalChildren { home: home.clone() })
                });
                Ok(Arc::new(crate::subagent::Subagent::new(
                    crate::subagent::ParentInfo {
                        session_id: host.session_id.clone(),
                        workspace: host.workspace.clone(),
                        profile_path: p.profile_path.clone(),
                        env: p.env.clone(),
                        approvals: p.approvals,
                        children,
                        home,
                        saved_step_limit: config["saved_step_limit"] != false,
                        credentials: p.credentials.clone(),
                    },
                )))
            },
        },
        Factory {
            name: "creator",
            build: |host, _, config| {
                let p = parts(host)?;
                let session = p
                    .session
                    .get()
                    .cloned()
                    .ok_or("session not ready for creator")?;
                let evals = config["evals"].as_str().map(PathBuf::from);
                Ok(Arc::new(pdh_creator::Creator::new(
                    Arc::new(crate::session::CreatorBridge {
                        inner: session,
                        home: host.home_for(config),
                        evals_required: config["evals_required"]
                            .as_bool()
                            .unwrap_or(evals.is_some()),
                        evals,
                        evals_dist: config["evals_dist"].as_str().map(PathBuf::from),
                    }),
                    config["target_dir"].as_str().map(PathBuf::from),
                )))
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_native_plugin_has_one_factory() {
        let names = natives().names();
        for name in [
            "tool-registry",
            "host-exec",
            "sandbox-exec",
            "sandbox-*",
            "credentials",
            "selfhost",
            "subagent",
            "creator",
            "terminal",
            "tasks",
            "orchestrator",
            "sessions",
            "pipeline",
            "global-host",
            "automations",
            "settings",
            "settings-skills",
        ] {
            assert_eq!(names.iter().filter(|n| **n == name).count(), 1, "{name}");
        }
    }
}
