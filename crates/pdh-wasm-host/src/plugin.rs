use std::sync::Arc;

use pdh_kernel::{BoxError, Context, Manifest, Plugin, ServiceObj};
use serde_json::json;
use tokio::sync::Mutex;

use crate::LoadedPlugin;
use crate::load::Pre;

/// A component of any supported world as a kernel plugin. Each mount gets a
/// fresh instance, provided as every service in the manifest's `provide`.
pub(crate) struct WasmPlugin {
    loaded: Arc<LoadedPlugin>,
}

impl WasmPlugin {
    pub(crate) fn new(loaded: LoadedPlugin) -> Self {
        Self {
            loaded: Arc::new(loaded),
        }
    }
}

/// Per-mount state shared by the world adapters.
pub(crate) struct Service<B> {
    pub(crate) loaded: Arc<LoadedPlugin>,
    pub(crate) ctx: Context,
    pub(crate) instance: Mutex<Option<crate::runtime::Instance<B>>>,
    /// UI views' state from clients (`ui@1.state`), by view id.
    pub(crate) view_state: std::sync::Mutex<std::collections::BTreeMap<String, serde_json::Value>>,
    /// Each view's last tree, to send the next as a patch (ADR 0042).
    pub(crate) patcher: std::sync::Mutex<pdh_protocol::view_patch::Patcher>,
    /// The seq of the last event the UI pump is done with.
    pub(crate) handled: tokio::sync::watch::Sender<u64>,
    /// A tool plugin's last `specs` answer, given while an `invoke` holds
    /// its instance.
    pub(crate) specs: std::sync::Mutex<Option<serde_json::Value>>,
    /// Set while a tool plugin's `invoke` holds the instance; only then does
    /// `specs` answer early instead of waiting.
    pub(crate) invoking: std::sync::atomic::AtomicBool,
}

impl<B> Service<B> {
    fn new(loaded: &Arc<LoadedPlugin>, ctx: &Context) -> Self {
        Self {
            loaded: Arc::clone(loaded),
            ctx: ctx.clone(),
            instance: Mutex::new(None),
            view_state: std::sync::Mutex::default(),
            patcher: std::sync::Mutex::default(),
            handled: tokio::sync::watch::Sender::new(0),
            specs: std::sync::Mutex::default(),
            invoking: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl Plugin for WasmPlugin {
    fn manifest(&self) -> &Manifest {
        &self.loaded.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let grants = &self.loaded.grants;
        ctx.emit(
            "plugin.capabilities",
            json!({
                "workspace": grants.workspace.as_ref().map(|(_, perms)| format!("{perms:?}")),
                "net": grants.net.len(),
                "env": grants.env.iter().map(|v| v.name.clone()).collect::<Vec<_>>(),
                "exec": grants.exec,
                "log": grants.log,
                "data": grants.data.is_some(),
            }),
        )?;
        let loaded = &self.loaded;
        let service: Arc<dyn ServiceObj> = match &loaded.pre {
            Pre::Tool(_) => Arc::new(Service::<pdh_wit::tool::ToolPlugin>::new(loaded, ctx)),
            Pre::Model(_) => Arc::new(Service::<pdh_wit::model::ModelPlugin>::new(loaded, ctx)),
            Pre::Policy(_) => Arc::new(Service::<pdh_wit::policy::PolicyPlugin>::new(loaded, ctx)),
            Pre::Loop(_) => Arc::new(Service::<pdh_wit::agent_loop::LoopPlugin>::new(loaded, ctx)),
            Pre::Prompt(_) => Arc::new(Service::<pdh_wit::prompt::PromptPlugin>::new(loaded, ctx)),
            Pre::Command(_) => {
                Arc::new(Service::<pdh_wit::command::CommandPlugin>::new(loaded, ctx))
            }
            Pre::Service(_) => {
                let service =
                    Arc::new(Service::<pdh_wit::service::ServicePlugin>::new(loaded, ctx));
                crate::service::start_events(&service, ctx)?;
                service
            }
            Pre::Ui(_) => {
                let service = Arc::new(Service::<pdh_wit::ui::UiPlugin>::new(loaded, ctx));
                crate::ui::start_pump(&service, ctx)?;
                service
            }
        };
        for name in &loaded.manifest.provide {
            ctx.provide(name.clone(), Arc::clone(&service))?;
        }
        Ok(())
    }
}
