//! `service-plugin` adapter (docs/adr/0015): any service whose contract is
//! JSON methods. The component is provided under every name in the
//! manifest's `provide`; `call(method, args)` goes straight to the guest's
//! `service.call`, so the guest owns the method names and their arguments.

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use pdh_wit::service::ServicePlugin;
use serde_json::Value;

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
