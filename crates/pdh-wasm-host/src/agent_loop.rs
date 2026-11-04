//! `loop-plugin` adapter: `run_turn`.

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use pdh_wit::agent_loop::LoopPlugin;
use serde_json::Value;

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{bad_args, failed, guarded, instance, parse_or_string};

impl ServiceObj for Service<LoopPlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        guarded(&self.ctx, self.dispatch(method, args))
    }
}

impl Service<LoopPlugin> {
    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, ServiceError> {
        if method != "run_turn" {
            return Err(ServiceError::UnknownMethod(method.to_owned()));
        }
        let Pre::Loop(pre) = &self.loaded.pre else {
            return Err(bad_args("not a loop plugin"));
        };
        let session = args["session_id"].as_str().unwrap_or_default().to_owned();
        let input = args
            .get("input")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string();
        let mut slot = instance!(self, pre);
        let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
            return Err(bad_args("instance unavailable"));
        };
        let agent = bindings.pdh_core_agent_loop();
        let output = store
            .run_concurrent(async |accessor| agent.call_run_turn(accessor, session, input).await)
            .await
            .map_err(failed("run_turn"))?
            .map_err(failed("run_turn"))?
            .map_err(ServiceError::Failed)?;
        slot.done();
        Ok(parse_or_string(&output))
    }
}
