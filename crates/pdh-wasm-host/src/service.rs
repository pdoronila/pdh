//! `service-plugin` adapter (docs/adr/0015): any service whose contract is
//! JSON methods. The component is provided under every name in the
//! manifest's `provide`; `call(method, args)` goes straight to the guest's
//! `service.call`, so the guest owns the method names and their arguments.
//!
//! Events: topics in the manifest's `[events] subscribe` arrive as
//! `call("event", {seq, ts, topic, source, payload})`, live (no history) and
//! one at a time in log order, never the plugin's own. What the guest emits
//! while handling one is caused by it.

use std::sync::Arc;

use pdh_kernel::{BoxError, BoxFuture, Context, Event, ServiceError, ServiceObj};
use pdh_wit::service::ServicePlugin;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{bad_args, failed, guarded, instance, parse_or_string};

impl ServiceObj for Service<ServicePlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        guarded(&self.ctx, self.dispatch(method, args))
    }
}

impl Service<ServicePlugin> {
    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, ServiceError> {
        let Pre::Service(pre) = &self.loaded.pre else {
            return Err(bad_args("not a service plugin"));
        };
        let mut slot = instance!(self, pre);
        let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
            return Err(bad_args("instance unavailable"));
        };
        let service = bindings.pdh_core_service();
        // A caller's `cause` (the tool registry passes one) links what the
        // guest emits during this call.
        store.data_mut().cause = args["cause"].as_u64();
        let method = method.to_owned();
        let args = args.to_string();
        let out = store
            .run_concurrent(async |a| service.call_call(a, method, args).await)
            .await
            .map_err(failed("call"))?
            .map_err(failed("call"))?;
        // A guest error leaves the instance usable.
        slot.done();
        out.map(|text| parse_or_string(&text))
            .map_err(ServiceError::Failed)
    }
}

/// Starts delivering the manifest's `[events] subscribe` topics, if any.
pub(crate) fn start_events(
    service: &Arc<Service<ServicePlugin>>,
    ctx: &Context,
) -> Result<(), BoxError> {
    let globs = service.loaded.file.events.subscribe.clone();
    if globs.is_empty() {
        return Ok(());
    }
    let own = service.loaded.manifest.id.as_str().to_owned();
    let (tx, mut rx) = mpsc::unbounded_channel::<Arc<Event>>();
    // Forward without waiting on the guest, so a slow handler never lags
    // the bus; delivery below drains in order.
    ctx.on("*", move |event| {
        let tx = tx.clone();
        let wanted =
            event.source.id != own && globs.iter().any(|g| crate::ui::glob(g, &event.topic));
        async move {
            if wanted {
                let _ = tx.send(event);
            }
        }
    })?;
    let service = Arc::clone(service);
    ctx.spawn(async move {
        while let Some(event) = rx.recv().await {
            let args = json!({
                "seq": event.seq,
                "ts": event.ts,
                "topic": event.topic,
                "source": event.source.id,
                "payload": event.payload,
                "cause": event.seq,
            });
            if let Err(error) = service.dispatch("event", args).await {
                tracing::warn!(plugin = %service.loaded.manifest.id, topic = %event.topic, %error, "service plugin event");
            }
        }
    })?;
    Ok(())
}
