use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::sync::Arc;

use pdh_log::ScopeId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{KernelError, PluginId, ServiceError};

/// A versioned service interface name: `name@major`, e.g. `model@1`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ServiceName(String);

impl ServiceName {
    pub fn new(name: impl Into<String>) -> Result<Self, KernelError> {
        let name = name.into();
        let valid = name.split_once('@').is_some_and(|(base, major)| {
            !base.is_empty()
                && base
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-._".contains(c))
                && !major.is_empty()
                && major.chars().all(|c| c.is_ascii_digit())
        });
        if valid {
            Ok(Self(name))
        } else {
            Err(KernelError::InvalidServiceName(name))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ServiceName {
    type Error = KernelError;
    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl TryFrom<&str> for ServiceName {
    type Error = KernelError;
    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl From<ServiceName> for String {
    fn from(name: ServiceName) -> Self {
        name.0
    }
}

impl fmt::Display for ServiceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for ServiceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A service instance. JSON at the boundary so native, WASM and process
/// plugins share one calling convention.
pub trait ServiceObj: Send + Sync + 'static {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>>;
}

pub type Service = Arc<dyn ServiceObj>;

/// Which plugin build provides a service. The artifact hash makes a rebuilt
/// plugin with an unchanged version show up as a provider change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRef {
    pub plugin: PluginId,
    pub version: String,
    /// Hex blake3 of the loaded artifact; `None` for native plugins.
    pub artifact_hash: Option<String>,
}

pub(crate) struct Provided {
    pub(crate) provider: ProviderRef,
    pub(crate) scope: ScopeId,
    pub(crate) service: Service,
}

pub(crate) struct Change {
    pub(crate) service: ServiceName,
    pub(crate) old: Option<ProviderRef>,
    pub(crate) new: Option<ProviderRef>,
}

/// Active providers by service name, plus the provider changes not yet
/// reported as `service.provider.changed`.
pub(crate) struct ServiceRegistry {
    collections: BTreeSet<ServiceName>,
    providers: BTreeMap<ServiceName, Vec<Provided>>,
    /// Single-provider services touched since the last flush, mapped to the
    /// provider they had before the first touch. Coalesces A -> none -> B
    /// into one A -> B change.
    touched: BTreeMap<ServiceName, Option<ProviderRef>>,
    /// Collection additions and removals since the last flush, in order.
    collection_changes: Vec<(ScopeId, Change)>,
}

impl ServiceRegistry {
    pub(crate) fn new(collections: impl IntoIterator<Item = ServiceName>) -> Self {
        Self {
            collections: collections.into_iter().collect(),
            providers: BTreeMap::new(),
            touched: BTreeMap::new(),
            collection_changes: Vec::new(),
        }
    }

    pub(crate) fn is_collection(&self, name: &ServiceName) -> bool {
        self.collections.contains(name)
    }

    fn current(&self, name: &ServiceName) -> Option<ProviderRef> {
        let first = self.providers.get(name)?.first()?;
        Some(first.provider.clone())
    }

    pub(crate) fn add(&mut self, name: ServiceName, provided: Provided) -> Result<(), KernelError> {
        if self.is_collection(&name) {
            let change = Change {
                service: name.clone(),
                old: None,
                new: Some(provided.provider.clone()),
            };
            self.collection_changes.push((provided.scope, change));
        } else {
            if let Some(existing) = self.current(&name) {
                return Err(KernelError::ServiceConflict {
                    service: name,
                    existing: existing.plugin,
                });
            }
            self.touched.entry(name.clone()).or_insert(None);
        }
        self.providers.entry(name).or_default().push(provided);
        Ok(())
    }

    pub(crate) fn remove(&mut self, name: &ServiceName, scope: ScopeId) {
        let before = self.current(name);
        let Some(list) = self.providers.get_mut(name) else {
            return;
        };
        let Some(pos) = list.iter().position(|p| p.scope == scope) else {
            return;
        };
        let removed = list.remove(pos);
        if list.is_empty() {
            self.providers.remove(name);
        }
        if self.is_collection(name) {
            let change = Change {
                service: name.clone(),
                old: Some(removed.provider),
                new: None,
            };
            self.collection_changes.push((scope, change));
        } else {
            self.touched.entry(name.clone()).or_insert(before);
        }
    }

    pub(crate) fn get(&self, name: &ServiceName) -> Option<Service> {
        let first = self.providers.get(name)?.first()?;
        Some(Arc::clone(&first.service))
    }

    pub(crate) fn all(&self, name: &ServiceName) -> Vec<Service> {
        self.providers
            .get(name)
            .map(|list| list.iter().map(|p| Arc::clone(&p.service)).collect())
            .unwrap_or_default()
    }

    pub(crate) fn has_provider(&self, name: &ServiceName) -> bool {
        self.providers.contains_key(name)
    }

    pub(crate) fn provider_ids(&self, name: &ServiceName) -> Vec<PluginId> {
        self.providers
            .get(name)
            .map(|list| list.iter().map(|p| p.provider.plugin.clone()).collect())
            .unwrap_or_default()
    }

    /// Changes since the last call, single services first.
    pub(crate) fn take_changes(&mut self) -> Vec<Change> {
        let touched = mem::take(&mut self.touched);
        let mut out: Vec<Change> = touched
            .into_iter()
            .filter_map(|(service, old)| {
                let new = self.current(&service);
                (old != new).then_some(Change { service, old, new })
            })
            .collect();
        out.extend(
            mem::take(&mut self.collection_changes)
                .into_iter()
                .map(|(_, c)| c),
        );
        out
    }

    /// Forgets collection changes made by a scope whose apply failed; its
    /// additions were undone, so they never happened as far as the log goes.
    pub(crate) fn discard_scope(&mut self, scope: ScopeId) {
        self.collection_changes.retain(|(s, _)| *s != scope);
    }

    pub(crate) fn snapshot(&self) -> BTreeMap<ServiceName, Vec<PluginId>> {
        self.providers
            .keys()
            .map(|name| (name.clone(), self.provider_ids(name)))
            .collect()
    }
}
