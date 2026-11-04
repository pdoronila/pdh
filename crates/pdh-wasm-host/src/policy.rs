//! `policy-plugin` adapter: `decide`.

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use pdh_wit::policy::PolicyPlugin;
use pdh_wit::policy::exports::pdh::core::policy::Decision;
use pdh_wit::types::ToolCall;
use serde_json::{Value, json};

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{bad_args, failed, guarded, instance};

impl ServiceObj for Service<PolicyPlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        guarded(&self.ctx, self.dispatch(method, args))
    }
}

impl Service<PolicyPlugin> {
    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, ServiceError> {
        if method != "decide" {
            return Err(ServiceError::UnknownMethod(method.to_owned()));
        }
        let Pre::Policy(pre) = &self.loaded.pre else {
            return Err(bad_args("not a policy plugin"));
        };
        let call = &args["call"];
        let call = ToolCall {
            call_id: call["call_id"].as_str().unwrap_or_default().to_owned(),
            name: call["name"]
                .as_str()
                .ok_or_else(|| bad_args("decide needs call.name"))?
                .to_owned(),
            input: call
                .get("input")
                .cloned()
                .unwrap_or(Value::Null)
                .to_string(),
        };
        let mut slot = instance!(self, pre);
        let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
            return Err(bad_args("instance unavailable"));
        };
        let policy = bindings.pdh_core_policy();
        let decision = store
            .run_concurrent(async |accessor| policy.call_decide(accessor, call).await)
            .await
            .map_err(failed("decide"))?
            .map_err(failed("decide"))?;
        slot.done();
        Ok(match decision {
            Decision::Allow => json!({ "decision": "allow" }),
            Decision::Deny(reason) => json!({ "decision": "deny", "reason": reason }),
            Decision::Ask(reason) => json!({ "decision": "ask", "reason": reason }),
        })
    }
}
