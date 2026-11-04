//! `prompt-plugin` adapter: `prompt-section@1.sections {context}`.

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use pdh_wit::prompt::PromptPlugin;
use serde_json::Value;

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{bad_args, failed, instance, parse_or_string};

impl ServiceObj for Service<PromptPlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            if method != "sections" {
                return Err(ServiceError::UnknownMethod(method.to_owned()));
            }
            let Pre::Prompt(pre) = &self.loaded.pre else {
                return Err(bad_args("not a prompt plugin"));
            };
            let context = args
                .get("context")
                .cloned()
                .unwrap_or(Value::Null)
                .to_string();
            let mut slot = instance!(self, pre);
            let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
                return Err(bad_args("instance unavailable"));
            };
            let out = bindings
                .pdh_core_prompt_section()
                .call_sections(&mut *store, &context)
                .await
                .map_err(failed("sections"))?;
            slot.done();
            // Attribute each section to this plugin for the log.
            let mut sections = parse_or_string(&out);
            if let Some(list) = sections.as_array_mut() {
                for s in list.iter_mut().filter_map(Value::as_object_mut) {
                    s.insert("plugin".into(), self.loaded.manifest.id.as_str().into());
                }
            }
            Ok(sections)
        })
    }
}
