//! `ui-plugin` adapter: the `ui@1` service and the event pump.
//!
//! On mount the pump subscribes to the bus, replays the session's history
//! into `on-event`, then feeds live events (deduplicated by seq). Whenever
//! the plugin says its views changed, it re-renders them (debounced) and
//! emits `ui.view.updated {plugin, view, tree}`; clients render the tree.
//!
//! `ui@1` methods: `views`, `render {view, state}`,
//! `command {plugin, name, args}` and `state {plugin, view, state}` (both
//! ignored, returning null, when `plugin` names another UI plugin, so a
//! client can call every provider). `state` stores a view's client state
//! (a selected file, an expanded row), shared by the session's clients, and
//! re-renders with it. `handled {seq}` answers once the pump is done with
//! that event (a preview renders what came of it). Each `ui.view.updated`
//! carries the view's `region` and `title` from the manifest's `[ui.views]`
//! (docs/adr/0014).

use std::sync::Arc;
use std::time::Duration;

use pdh_kernel::{BoxError, BoxFuture, Context, Event, ServiceError, ServiceObj};
use pdh_wit::ui::UiPlugin;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use pdh_protocol::view_patch::Emit;

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{bad_args, failed, instance, parse_or_string};

/// Re-render at most this often.
const DEBOUNCE: Duration = Duration::from_millis(250);

/// How long `handled` waits for the pump.
const HANDLE_WAIT: Duration = Duration::from_secs(10);

impl ServiceObj for Service<UiPlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "views" => Ok(json!(self.views().await?)),
                "render" => {
                    let view = args["view"].as_str().unwrap_or_default();
                    self.render(view, args.get("state").cloned().unwrap_or(json!({})))
                        .await
                }
                "state" => {
                    if args["plugin"]
                        .as_str()
                        .is_some_and(|p| p != self.loaded.manifest.id.as_str())
                    {
                        return Ok(Value::Null);
                    }
                    let view = args["view"].as_str().unwrap_or_default().to_owned();
                    let state = args.get("state").cloned().unwrap_or(json!({}));
                    self.view_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(view, state);
                    publish(self).await;
                    Ok(json!({ "plugin": self.loaded.manifest.id }))
                }
                // Events reach the plugin in the background: wait for one.
                "handled" => {
                    let seq = args["seq"].as_u64().unwrap_or(0);
                    let mut handled = self.handled.subscribe();
                    tokio::time::timeout(HANDLE_WAIT, handled.wait_for(|h| *h >= seq))
                        .await
                        .map_err(|_| {
                            ServiceError::Failed(format!("event {seq} was not handled in time"))
                        })?
                        .map_err(|e| ServiceError::Failed(e.to_string()))?;
                    Ok(Value::Null)
                }
                // A client missed a patch (ADR 0042): the next render of
                // the view (all views without one) goes out whole.
                "resync" => {
                    if args["plugin"]
                        .as_str()
                        .is_some_and(|p| p != self.loaded.manifest.id.as_str())
                    {
                        return Ok(Value::Null);
                    }
                    {
                        let mut patcher = self
                            .patcher
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        match args["view"].as_str().filter(|v| !v.is_empty()) {
                            Some(view) => patcher.forget(self.loaded.manifest.id.as_str(), view),
                            None => *patcher = Default::default(),
                        }
                    }
                    publish(self).await;
                    Ok(json!({ "plugin": self.loaded.manifest.id }))
                }
                "command" => {
                    if args["plugin"]
                        .as_str()
                        .is_some_and(|p| p != self.loaded.manifest.id.as_str())
                    {
                        return Ok(Value::Null);
                    }
                    let name = args["name"].as_str().unwrap_or_default().to_owned();
                    let result = self
                        .command(&name, args.get("args").cloned().unwrap_or(json!({})))
                        .await?;
                    // A command may change state: re-render now.
                    publish(self).await;
                    Ok(json!({ "plugin": self.loaded.manifest.id, "result": result }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

macro_rules! ui_call {
    ($self:expr, $name:literal, |$ui:ident, $store:ident| $body:expr) => {{
        let Pre::Ui(pre) = &$self.loaded.pre else {
            return Err(bad_args("not a ui plugin"));
        };
        let mut slot = instance!($self, pre);
        let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
            return Err(bad_args("instance unavailable"));
        };
        let $ui = bindings.pdh_core_ui_contribution();
        let $store = &mut *store;
        let out = $body.await.map_err(failed($name))?;
        slot.done();
        out
    }};
}

impl Service<UiPlugin> {
    async fn views(&self) -> Result<Vec<String>, ServiceError> {
        Ok(ui_call!(self, "views", |ui, store| ui.call_views(store)))
    }

    async fn subscriptions(&self) -> Result<Vec<String>, ServiceError> {
        Ok(ui_call!(self, "subscriptions", |ui, store| ui
            .call_subscriptions(store)))
    }

    async fn on_event(&self, event: &Event) -> Result<bool, ServiceError> {
        let json = json!({
            "seq": event.seq,
            "ts": event.ts,
            "topic": event.topic,
            "source": event.source.id,
            "payload": event.payload,
        })
        .to_string();
        Ok(ui_call!(self, "on-event", |ui, store| ui.call_on_event(store, &json)))
    }

    async fn render(&self, view: &str, state: Value) -> Result<Value, ServiceError> {
        let state = state.to_string();
        let tree = ui_call!(self, "render", |ui, store| ui
            .call_render(store, view, &state));
        Ok(parse_or_string(&tree))
    }

    async fn command(&self, name: &str, args: Value) -> Result<Value, ServiceError> {
        let args = args.to_string();
        let out = ui_call!(self, "command", |ui, store| ui
            .call_command(store, name, &args));
        out.map(|s| parse_or_string(&s))
            .map_err(ServiceError::Failed)
    }
}

/// Renders every view and emits `ui.view.updated` for each.
async fn publish(service: &Service<UiPlugin>) {
    let views = match service.views().await {
        Ok(v) => v,
        Err(error) => {
            tracing::warn!(%error, "ui plugin views");
            return;
        }
    };
    for view in views {
        let state = service
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&view)
            .cloned()
            .unwrap_or(json!({}));
        let meta = service.loaded.file.ui.views.get(&view);
        let region = meta
            .and_then(|m| m.region.clone())
            .unwrap_or_else(|| "right".into());
        let title = meta
            .and_then(|m| m.title.clone())
            .unwrap_or_else(|| view.clone());
        match service.render(&view, state).await {
            Ok(tree) => {
                let plugin = service.loaded.manifest.id.as_str();
                let node = pdh_protocol::view::Node::parse(&tree);
                let next = service
                    .patcher
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .next(plugin, &view, &node);
                // Big trees go out as patches against the last (ADR 0042,
                // decision 7); small or reshaped ones whole.
                let (sent, full) = match next {
                    Emit::Same => continue,
                    Emit::Full => (
                        service.ctx.emit(
                            "ui.view.updated",
                            json!({ "plugin": plugin, "view": view, "tree": tree, "region": region, "title": title }),
                        ),
                        true,
                    ),
                    Emit::Patch { base, ops } => (
                        service.ctx.emit(
                            "ui.view.patched",
                            json!({ "plugin": plugin, "view": view, "base": base, "ops": ops, "region": region, "title": title }),
                        ),
                        false,
                    ),
                };
                if let Ok(seq) = sent {
                    service
                        .patcher
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .sent(plugin, &view, node, seq, full);
                }
            }
            Err(error) => {
                let _ = service.ctx.emit(
                    "ui.view.failed",
                    json!({ "plugin": service.loaded.manifest.id, "view": view, "error": error.to_string() }),
                );
            }
        }
    }
}

pub(crate) fn start_pump(service: &Arc<Service<UiPlugin>>, ctx: &Context) -> Result<(), BoxError> {
    // Subscribe before reading history so nothing falls in between.
    let (tx, mut live) = mpsc::unbounded_channel::<Arc<Event>>();
    ctx.on("*", move |event| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(event);
        }
    })?;
    let dirty = Arc::new(Notify::new());

    let renderer = Arc::clone(service);
    let wake = Arc::clone(&dirty);
    ctx.spawn(async move {
        loop {
            wake.notified().await;
            tokio::time::sleep(DEBOUNCE).await;
            publish(&renderer).await;
        }
    })?;

    let pump = Arc::clone(service);
    let history = pump.loaded.options.history.clone();
    ctx.spawn(async move {
        let globs = match pump.subscriptions().await {
            Ok(g) => g,
            Err(error) => {
                tracing::warn!(%error, "ui plugin subscriptions");
                return;
            }
        };
        let own = pump.loaded.manifest.id.as_str().to_owned();
        let wanted = {
            let own = own.clone();
            let globs = globs.clone();
            move |e: &Event| e.source.id != own && globs.iter().any(|g| glob(g, &e.topic))
        };
        let mut last: Option<u64> = None;
        if let Some(history) = history {
            let clock = std::time::Instant::now();
            // Only the topics it subscribes to are read whole (ADR 0036).
            let keep = wanted.clone();
            let read = tokio::task::spawn_blocking(move || (history.0)(&keep))
                .await
                .unwrap_or_default();
            for e in &read.events {
                if let Err(error) = pump.on_event(e).await {
                    tracing::warn!(%error, "ui plugin on-event (history)");
                }
            }
            last = read.last;
            tracing::debug!(plugin = %own, events = read.events.len(), ms = clock.elapsed().as_millis() as u64, "ui plugin: history replayed");
        }
        // Always publish once: the initial (or rebuilt) views.
        publish(&pump).await;
        while let Some(event) = live.recv().await {
            if last.is_none_or(|l| event.seq > l) && wanted(&event) {
                match pump.on_event(&event).await {
                    Ok(true) => dirty.notify_one(),
                    Ok(false) => {}
                    Err(error) => tracing::warn!(%error, "ui plugin on-event"),
                }
            }
            pump.handled.send_replace(event.seq);
        }
    })?;
    Ok(())
}

/// `*` matches any run of characters.
pub(crate) fn glob(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((prefix, rest)) => {
            let Some(tail) = text.strip_prefix(prefix) else {
                return false;
            };
            if rest.is_empty() {
                return true;
            }
            (0..=tail.len()).any(|i| tail.is_char_boundary(i) && glob(rest, &tail[i..]))
        }
    }
}
