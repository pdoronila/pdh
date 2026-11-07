//! `credentials@1` (native): what plugins may ask about secrets beyond the
//! env names their profile entry grants.
//!
//! - `has {names}` → `{NAME: bool}`: whether each name has a value (keychain
//!   or environment), never the values.
//! - `aws {profile?, region?}` → `{access_key_id, secret_access_key,
//!   session_token, expires, region}`: temporary credentials from the AWS
//!   chain (env, profile files, SSO cache, `credential_process`, IMDS), for
//!   `model-bedrock`. Cached until five minutes before they expire. The
//!   secret parts are registered with the redactor first, so they can't
//!   reach the log.
//!
//! Every call logs `credentials.used {method, profile?}`, without values.
//! Config: `aws_profile`, `aws_region` (defaults for `aws`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use pdh_log::Redactor;
use serde_json::{Value, json};

pub struct CredentialsPlugin {
    manifest: Manifest,
    store: Option<pdh_credentials::Credentials>,
    redactor: Arc<Redactor>,
    config: Value,
}

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

impl CredentialsPlugin {
    pub fn new(
        store: Option<pdh_credentials::Credentials>,
        redactor: Arc<Redactor>,
        config: Value,
    ) -> Self {
        Self {
            manifest: Manifest::new("pdh.credentials", env!("CARGO_PKG_VERSION"))
                .provides(svc("credentials@1")),
            store,
            redactor,
            config,
        }
    }
}

impl Plugin for CredentialsPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(
            svc("credentials@1"),
            Arc::new(Service {
                ctx: ctx.clone(),
                store: self.store.clone(),
                redactor: Arc::clone(&self.redactor),
                config: self.config.clone(),
                aws: Mutex::default(),
            }),
        )?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    store: Option<pdh_credentials::Credentials>,
    redactor: Arc<Redactor>,
    config: Value,
    /// (profile, region) → credentials.
    aws: Mutex<HashMap<(String, String), pdh_credentials::AwsCredentials>>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Service {
    async fn aws(&self, args: &Value) -> Result<Value, ServiceError> {
        let pick = |key: &str, cfg: &str| -> String {
            args[key]
                .as_str()
                .or(self.config[cfg].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let (profile, region) = (pick("profile", "aws_profile"), pick("region", "aws_region"));
        let key = (profile.clone(), region.clone());
        let cached = self
            .aws
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned();
        let creds = match cached.filter(|c| c.expires.is_none_or(|e| e > now() + 300)) {
            Some(c) => c,
            None => {
                let c = pdh_credentials::aws(Some(&profile), Some(&region))
                    .await
                    .map_err(|e| ServiceError::Failed(e.to_string()))?;
                self.redactor.add_known(c.secret_access_key.clone());
                if let Some(t) = &c.session_token {
                    self.redactor.add_known(t.clone());
                }
                self.aws
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(key, c.clone());
                c
            }
        };
        let _ = self.ctx.emit(
            "credentials.used",
            json!({ "method": "aws", "profile": profile, "region": creds.region }),
        );
        Ok(json!({
            "access_key_id": creds.access_key_id,
            "secret_access_key": creds.secret_access_key,
            "session_token": creds.session_token,
            "expires": creds.expires,
            "region": creds.region,
        }))
    }

    fn has(&self, args: &Value) -> Value {
        let mut out = serde_json::Map::new();
        for name in args["names"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let stored = self
                .store
                .as_ref()
                .and_then(|s| s.get(name).ok().flatten())
                .is_some();
            out.insert(
                name.to_owned(),
                Value::Bool(stored || std::env::var(name).is_ok()),
            );
        }
        let _ = self.ctx.emit(
            "credentials.used",
            json!({ "method": "has", "names": args["names"] }),
        );
        Value::Object(out)
    }
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "aws" => self.aws(&args).await,
                "has" => Ok(self.has(&args)),
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}
