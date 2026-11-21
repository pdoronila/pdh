//! Compiled components, shared by every [`WasmHost`](crate::WasmHost) in
//! the process and keyed by the artifact's blake3 hash. Components are
//! immutable compiled code and every instantiation gets its own `Store`, so
//! sessions can share them. A rebuilt artifact has a new hash, so hot
//! reload still compiles it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use wasmtime::Engine;
use wasmtime::component::Component;

use crate::LoadError;

/// At most this many compiled components are kept; the oldest goes first.
const CAPACITY: usize = 128;

#[derive(Default)]
struct Slot {
    component: Option<Component>,
    /// Times this artifact was compiled while cached (1 when sharing works).
    compiles: usize,
}

#[derive(Default)]
struct Cache {
    slots: HashMap<[u8; 32], Arc<Mutex<Slot>>>,
    order: VecDeque<[u8; 32]>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn slot(hash: [u8; 32]) -> Arc<Mutex<Slot>> {
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = guard.get_or_insert_with(Cache::default);
    if let Some(slot) = cache.slots.get(&hash) {
        return Arc::clone(slot);
    }
    while cache.slots.len() >= CAPACITY {
        let Some(old) = cache.order.pop_front() else {
            break;
        };
        cache.slots.remove(&old);
    }
    let slot = Arc::new(Mutex::new(Slot::default()));
    cache.slots.insert(hash, Arc::clone(&slot));
    cache.order.push_back(hash);
    slot
}

/// The compiled component for `bytes` (whose hash is `hash`), compiling it
/// only if no host in the process has yet. Concurrent loads of the same
/// artifact wait for one compile; different artifacts compile in parallel.
pub(crate) fn component(
    engine: &Engine,
    hash: [u8; 32],
    bytes: &[u8],
) -> Result<Component, LoadError> {
    let slot = slot(hash);
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(component) = &slot.component {
        return Ok(component.clone());
    }
    let component =
        Component::new(engine, bytes).map_err(|e| LoadError::Compile(format!("{e:#}")))?;
    slot.compiles += 1;
    slot.component = Some(component.clone());
    Ok(component)
}

/// How many compiled components are cached now.
pub fn cached_components() -> usize {
    CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map_or(0, |c| {
            c.slots
                .values()
                .filter(|s| {
                    s.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .component
                        .is_some()
                })
                .count()
        })
}

/// How many times the artifact with this blake3 hash has been compiled
/// since it entered the cache (0 if it is not cached).
pub fn compile_count(hash: &[u8; 32]) -> usize {
    let slot = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|c| c.slots.get(hash).cloned());
    slot.map_or(0, |s| {
        s.lock().unwrap_or_else(PoisonError::into_inner).compiles
    })
}
