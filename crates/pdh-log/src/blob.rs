use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::LogError;

const REF_KEY: &str = "$blob";
/// Nodes smaller than this are never offloaded; a ref is about 90 bytes.
const MIN_OFFLOAD: usize = 256;

/// Content-addressed (blake3) storage for large payload parts, under the
/// session directory: `blobs/<first 2 hex>/<hash>`.
#[derive(Debug, Clone)]
pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    /// The store next to a session log (`<dir>/blobs`).
    pub fn for_log(log_path: &Path) -> Self {
        let dir = log_path.parent().unwrap_or(Path::new(".")).join("blobs");
        Self { dir }
    }

    pub fn path(&self, hash: &str) -> PathBuf {
        let prefix = hash.get(..2).unwrap_or("00");
        self.dir.join(prefix).join(hash)
    }

    /// Stores `bytes` (if not already present) and returns their hash.
    pub fn put(&self, bytes: &[u8]) -> std::io::Result<String> {
        let hash = blake3::hash(bytes).to_hex().to_string();
        let path = self.path(&hash);
        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, &path)?;
        }
        Ok(hash)
    }

    /// Reads a blob, checking it still matches its hash.
    pub fn get(&self, hash: &str) -> Result<Vec<u8>, LogError> {
        let bytes = std::fs::read(self.path(hash)).map_err(|e| LogError::Blob {
            hash: hash.to_owned(),
            problem: e.to_string(),
        })?;
        if blake3::hash(&bytes).to_hex().as_str() != hash {
            return Err(LogError::Blob {
                hash: hash.to_owned(),
                problem: "content does not match its hash".into(),
            });
        }
        Ok(bytes)
    }
}

/// The hash if `value` is a blob reference.
pub fn blob_ref(value: &Value) -> Option<&str> {
    let map = value.as_object()?;
    if map.len() == 2 && map.contains_key("bytes") {
        map.get(REF_KEY)?.as_str()
    } else {
        None
    }
}

fn size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

/// Path to the largest offloadable node under `value` (never the root).
fn largest(value: &Value, path: &mut Vec<Seg>, best: &mut Option<(usize, Vec<Seg>)>) {
    let children: Vec<(Seg, &Value)> = match value {
        Value::Object(map) => map.iter().map(|(k, v)| (Seg::Key(k.clone()), v)).collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| (Seg::Index(i), v))
            .collect(),
        _ => return,
    };
    for (seg, child) in children {
        if blob_ref(child).is_some() {
            continue;
        }
        path.push(seg);
        let n = size(child);
        if n >= MIN_OFFLOAD && best.as_ref().is_none_or(|(b, _)| n > *b) {
            *best = Some((n, path.clone()));
        }
        largest(child, path, best);
        path.pop();
    }
}

#[derive(Clone)]
enum Seg {
    Key(String),
    Index(usize),
}

fn node_mut<'a>(value: &'a mut Value, path: &[Seg]) -> Option<&'a mut Value> {
    path.iter().try_fold(value, |v, seg| match seg {
        Seg::Key(k) => v.as_object_mut()?.get_mut(k),
        Seg::Index(i) => v.as_array_mut()?.get_mut(*i),
    })
}

/// Moves the largest parts of `payload` into `store` until it serializes to
/// at most `threshold` bytes (or nothing big enough is left). Returns the
/// bytes moved.
pub fn offload(payload: &mut Value, threshold: usize, store: &BlobStore) -> std::io::Result<u64> {
    let mut moved = 0u64;
    while size(payload) > threshold {
        let mut best = None;
        largest(payload, &mut Vec::new(), &mut best);
        let Some((n, path)) = best else { break };
        let Some(node) = node_mut(payload, &path) else {
            break;
        };
        let bytes = serde_json::to_vec(node).map_err(std::io::Error::other)?;
        let hash = store.put(&bytes)?;
        *node = json!({ REF_KEY: hash, "bytes": n });
        moved += n as u64;
    }
    Ok(moved)
}

/// Replaces every blob reference in `value` with its content.
pub fn hydrate(value: &mut Value, store: &BlobStore) -> Result<(), LogError> {
    if let Some(hash) = blob_ref(value).map(str::to_owned) {
        let bytes = store.get(&hash)?;
        let mut inner: Value = serde_json::from_slice(&bytes).map_err(|e| LogError::Blob {
            hash: hash.clone(),
            problem: format!("not JSON: {e}"),
        })?;
        hydrate(&mut inner, store)?;
        *value = inner;
        return Ok(());
    }
    match value {
        Value::Array(items) => items.iter_mut().try_for_each(|v| hydrate(v, store)),
        Value::Object(map) => map.values_mut().try_for_each(|v| hydrate(v, store)),
        _ => Ok(()),
    }
}

/// Every blob hash referenced in `value`.
pub fn refs_of(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    refs(value, &mut out);
    out
}

/// Appends every blob hash referenced in `value` to `out`.
pub fn refs(value: &Value, out: &mut Vec<String>) {
    if let Some(hash) = blob_ref(value) {
        out.push(hash.to_owned());
        return;
    }
    match value {
        Value::Array(items) => items.iter().for_each(|v| refs(v, out)),
        Value::Object(map) => map.values().for_each(|v| refs(v, out)),
        _ => {}
    }
}
