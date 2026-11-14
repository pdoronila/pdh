//! `command-plugin` adapter: the `command@1` service (docs/adr/0014).
//!
//! `command@1` is a collection: every provider is asked, and each answers
//! only for itself. Methods:
//! - `available {}`: `[{name, aliases, summary, args, category, plugin}]`;
//! - `run {plugin, name, args, context}`: null when `plugin` names another
//!   provider, else `{plugin, result}`;
//! - `complete {prefix, query}`: `[{label, detail, insert, plugin}]`.

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use pdh_wit::command::CommandPlugin;
use serde_json::{Value, json};

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{bad_args, failed, guarded, instance, parse_or_string};

impl ServiceObj for Service<CommandPlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        guarded(&self.ctx, self.dispatch(method, args))
    }
}

impl Service<CommandPlugin> {
    fn id(&self) -> &str {
        self.loaded.manifest.id.as_str()
    }

    /// Tags each object in a JSON array with this plugin's id.
    fn tagged(&self, mut out: Value) -> Value {
        match out.as_array_mut() {
            Some(list) => {
                for item in list.iter_mut().filter_map(Value::as_object_mut) {
                    item.insert("plugin".into(), self.id().into());
                }
                out
            }
            None => json!([]),
        }
    }

    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, ServiceError> {
        let Pre::Command(pre) = &self.loaded.pre else {
            return Err(bad_args("not a command plugin"));
        };
        if method == "run" && args["plugin"].as_str().is_some_and(|p| p != self.id()) {
            return Ok(Value::Null);
        }
        let mut slot = instance!(self, pre);
        let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
            return Err(bad_args("instance unavailable"));
        };
        let commands = bindings.pdh_core_commands();
        let out = match method {
            "available" => {
                let text = store
                    .run_concurrent(async |a| commands.call_available(a).await)
                    .await
                    .map_err(failed("available"))?
                    .map_err(failed("available"))?;
                self.tagged(parse_or_string(&text))
            }
            "run" => {
                let name = args["name"].as_str().unwrap_or_default().to_owned();
                let text = args["args"].as_str().unwrap_or_default().to_owned();
                let context = args
                    .get("context")
                    .cloned()
                    .unwrap_or(json!({}))
                    .to_string();
                let result = store
                    .run_concurrent(async |a| commands.call_run(a, name, text, context).await)
                    .await
                    .map_err(failed("run"))?
                    .map_err(failed("run"))?
                    .map_err(ServiceError::Failed)?;
                json!({ "plugin": self.id(), "result": parse_or_string(&result) })
            }
            "complete" => {
                let prefix = args["prefix"].as_str().unwrap_or_default();
                let query = args["query"].as_str().unwrap_or_default();
                let text = commands
                    .call_complete(&mut *store, prefix, query)
                    .await
                    .map_err(failed("complete"))?;
                self.tagged(parse_or_string(&text))
            }
            other => return Err(ServiceError::UnknownMethod(other.to_owned())),
        };
        slot.done();
        Ok(out)
    }
}
