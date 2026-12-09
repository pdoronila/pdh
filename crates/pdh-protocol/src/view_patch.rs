//! View patches (ADR 0042, decision 7): instead of logging a whole view
//! tree on every render, the host diffs it against the last one and emits
//! `ui.view.patched {plugin, view, base, ops}`, where `base` is the seq of
//! the view event (full or patch) the ops apply on top of.
//!
//! Ops address nodes by `id`: `replace {id, node}`, `append {id, node}` (a
//! child at the end of a container) and `remove {id}`. A change under a node
//! without an id is carried by its nearest ancestor that has one; when even
//! the root would have to change, there is no patch and the host sends the
//! whole tree. Plugins don't change: they still return whole trees.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::view::{Node, NodeKind};

/// One patch operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PatchOp {
    /// The node with `id` becomes `node`.
    Replace { id: String, node: Node },
    /// `node` is added as the last child of the container with `id`.
    Append { id: String, node: Node },
    /// The node with `id` goes.
    Remove { id: String },
    /// In the node with `id` as JSON, the value at `path` (object keys and
    /// array indices) becomes `value`.
    Set {
        id: String,
        path: Vec<Value>,
        value: Value,
    },
    /// In the node with `id` as JSON, the array at `path` loses `drop`
    /// items from its front and gains `push` at its end (a growing or
    /// sliding list, such as a timeline's spans).
    Splice {
        id: String,
        path: Vec<Value>,
        #[serde(default)]
        drop: usize,
        #[serde(default)]
        push: Vec<Value>,
    },
}

/// A container's children, if it has a plain list of them.
fn children(n: &Node) -> Option<&Vec<Node>> {
    match &n.kind {
        NodeKind::Panel { children, .. }
        | NodeKind::Row { children, .. }
        | NodeKind::Columns { children, .. }
        | NodeKind::Details { children, .. }
        | NodeKind::Scroll { children, .. } => Some(children),
        NodeKind::List { items, .. } => Some(items),
        _ => None,
    }
}

fn children_mut(n: &mut Node) -> Option<&mut Vec<Node>> {
    match &mut n.kind {
        NodeKind::Panel { children, .. }
        | NodeKind::Row { children, .. }
        | NodeKind::Columns { children, .. }
        | NodeKind::Details { children, .. }
        | NodeKind::Scroll { children, .. } => Some(children),
        NodeKind::List { items, .. } => Some(items),
        _ => None,
    }
}

/// `n` without its children (for comparing everything else). Only called
/// on containers; other kinds come back whole.
fn shell(n: &Node) -> Node {
    let kind = match &n.kind {
        NodeKind::Panel { title, .. } => NodeKind::Panel {
            title: title.clone(),
            children: Vec::new(),
        },
        NodeKind::Row { align, wrap, .. } => NodeKind::Row {
            children: Vec::new(),
            align: align.clone(),
            wrap: *wrap,
        },
        NodeKind::Columns { weights, .. } => NodeKind::Columns {
            children: Vec::new(),
            weights: weights.clone(),
        },
        NodeKind::Details { summary, open, .. } => NodeKind::Details {
            summary: summary.clone(),
            open: *open,
            children: Vec::new(),
        },
        NodeKind::Scroll { follow, paging, .. } => NodeKind::Scroll {
            follow: *follow,
            children: Vec::new(),
            paging: paging.clone(),
        },
        NodeKind::List { paging, .. } => NodeKind::List {
            items: Vec::new(),
            paging: paging.clone(),
        },
        other => other.clone(),
    };
    Node {
        attrs: n.attrs.clone(),
        kind,
    }
}

/// The ops that turn `old` into `new`, or `None` when only the whole tree
/// will do (the root changed, or a change has no node with an id above it).
pub fn diff(old: &Node, new: &Node) -> Option<Vec<PatchOp>> {
    let mut ops = Vec::new();
    diff_node(old, new, &mut ops).then_some(ops)
}

/// Pushes ops for `old` → `new`; false when the change needs an ancestor's
/// replace (this node has no id to address).
fn diff_node(old: &Node, new: &Node, ops: &mut Vec<PatchOp>) -> bool {
    if old == new {
        return true;
    }
    let id = &new.attrs.id;
    let same_shell = || shell(old) == shell(new);
    if let (Some(oc), Some(nc)) = (children(old), children(new))
        && same_shell()
    {
        let before = ops.len();
        if diff_children(id, oc, nc, ops) {
            return true;
        }
        ops.truncate(before);
    }
    if !id.is_empty() && old.attrs.id == *id {
        // Edits inside the node's JSON, when they are smaller than it.
        let (o, n) = (
            serde_json::to_value(old).unwrap_or(Value::Null),
            serde_json::to_value(new).unwrap_or(Value::Null),
        );
        let mut edits = Vec::new();
        json_ops(id, &o, &n, &mut Vec::new(), &mut edits);
        let size = |v: &dyn erased::Size| v.bytes();
        if !edits.is_empty() && size(&edits) < size(&n) {
            ops.extend(edits);
        } else {
            ops.push(PatchOp::Replace {
                id: id.clone(),
                node: new.clone(),
            });
        }
        return true;
    }
    false
}

mod erased {
    /// Serialized size, for choosing the smaller patch.
    pub trait Size {
        fn bytes(&self) -> usize;
    }
    impl<T: serde::Serialize> Size for T {
        fn bytes(&self) -> usize {
            serde_json::to_vec(self).map_or(usize::MAX, |v| v.len())
        }
    }
}

/// `Set` and `Splice` ops turning `old` into `new` (both JSON) under
/// `path` of node `id`.
fn json_ops(id: &str, old: &Value, new: &Value, path: &mut Vec<Value>, ops: &mut Vec<PatchOp>) {
    if old == new {
        return;
    }
    let set = |path: &[Value], ops: &mut Vec<PatchOp>| {
        ops.push(PatchOp::Set {
            id: id.to_owned(),
            path: path.to_vec(),
            value: new.clone(),
        })
    };
    match (old, new) {
        (Value::Object(o), Value::Object(n)) if o.keys().all(|k| n.contains_key(k)) => {
            for (k, v) in n {
                path.push(Value::String(k.clone()));
                match o.get(k) {
                    Some(ov) => json_ops(id, ov, v, path, ops),
                    None => ops.push(PatchOp::Set {
                        id: id.to_owned(),
                        path: path.clone(),
                        value: v.clone(),
                    }),
                }
                path.pop();
            }
        }
        (Value::Array(o), Value::Array(n)) if !n.is_empty() => {
            // Where the new array starts in the old one: dropped from the
            // front, then pushed at the end; the overlap is edited in place.
            let drop = if o.first() == n.first() {
                0
            } else {
                match o.iter().position(|x| Some(x) == n.first()) {
                    Some(k) => k,
                    None if o.len() == n.len() => 0,
                    None => return set(path, ops),
                }
            };
            let kept = o.len() - drop;
            if kept > n.len() {
                return set(path, ops);
            }
            if drop > 0 || n.len() > kept {
                ops.push(PatchOp::Splice {
                    id: id.to_owned(),
                    path: path.clone(),
                    drop,
                    push: n[kept..].to_vec(),
                });
            }
            for (j, v) in n[..kept].iter().enumerate() {
                path.push(Value::from(j));
                json_ops(id, &o[drop + j], v, path, ops);
                path.pop();
            }
        }
        _ => set(path, ops),
    }
}

/// The value at `path` in `v`, to change.
fn at_path<'a>(mut v: &'a mut Value, path: &[Value]) -> Option<&'a mut Value> {
    for p in path {
        v = match p {
            Value::String(k) => v.as_object_mut()?.get_mut(k)?,
            Value::Number(i) => v
                .as_array_mut()?
                .get_mut(usize::try_from(i.as_u64()?).ok()?)?,
            _ => return None,
        };
    }
    Some(v)
}

/// Applies a `Set` or `Splice` to `node` through its JSON.
fn edit_json(node: &mut Node, op: &PatchOp) -> Result<(), String> {
    let mut v = serde_json::to_value(&*node).map_err(|e| e.to_string())?;
    match op {
        PatchOp::Set { path, value, .. } => match path.split_last() {
            None => v = value.clone(),
            Some((last, parent)) => {
                let p = at_path(&mut v, parent).ok_or("no such path")?;
                match (p, last) {
                    (Value::Object(m), Value::String(k)) => {
                        m.insert(k.clone(), value.clone());
                    }
                    (Value::Array(a), Value::Number(i)) => {
                        let i = i.as_u64().and_then(|i| usize::try_from(i).ok());
                        *i.and_then(|i| a.get_mut(i)).ok_or("no such index")? = value.clone();
                    }
                    _ => return Err("no such path".into()),
                }
            }
        },
        PatchOp::Splice {
            path, drop, push, ..
        } => {
            let a = at_path(&mut v, path)
                .and_then(Value::as_array_mut)
                .ok_or("no such array")?;
            if *drop > a.len() {
                return Err("splice drops more than the array has".into());
            }
            a.drain(..*drop);
            a.extend(push.iter().cloned());
        }
        _ => {}
    }
    *node = Node::parse(&v);
    Ok(())
}

fn diff_children(parent: &str, oc: &[Node], nc: &[Node], ops: &mut Vec<PatchOp>) -> bool {
    let keyed = |c: &[Node]| {
        let mut seen = HashSet::new();
        c.iter()
            .all(|n| !n.attrs.id.is_empty() && seen.insert(n.attrs.id.as_str()))
    };
    if keyed(oc) && keyed(nc) {
        let new_ids: HashSet<&str> = nc.iter().map(|n| n.attrs.id.as_str()).collect();
        let old_by_id: HashMap<&str, &Node> = oc.iter().map(|n| (n.attrs.id.as_str(), n)).collect();
        let kept_old: Vec<&str> = oc
            .iter()
            .map(|n| n.attrs.id.as_str())
            .filter(|i| new_ids.contains(i))
            .collect();
        let kept_new: Vec<&str> = nc
            .iter()
            .map(|n| n.attrs.id.as_str())
            .filter(|i| old_by_id.contains_key(i))
            .collect();
        // Kept children keep their order, and new ones only come after
        // them (appends); anything else needs the container replaced.
        if kept_old != kept_new {
            return false;
        }
        let first_new = nc
            .iter()
            .position(|n| !old_by_id.contains_key(n.attrs.id.as_str()))
            .unwrap_or(nc.len());
        if nc[first_new..]
            .iter()
            .any(|n| old_by_id.contains_key(n.attrs.id.as_str()))
        {
            return false;
        }
        if first_new < nc.len() && parent.is_empty() {
            return false;
        }
        for o in oc.iter().filter(|o| !new_ids.contains(o.attrs.id.as_str())) {
            ops.push(PatchOp::Remove {
                id: o.attrs.id.clone(),
            });
        }
        for n in &nc[..first_new] {
            if let Some(o) = old_by_id.get(n.attrs.id.as_str())
                && !diff_node(o, n, ops)
            {
                return false;
            }
        }
        for n in &nc[first_new..] {
            ops.push(PatchOp::Append {
                id: parent.to_owned(),
                node: n.clone(),
            });
        }
        return true;
    }
    // By position: the old children first, changed in place, then appends.
    if nc.len() < oc.len() || (nc.len() > oc.len() && parent.is_empty()) {
        return false;
    }
    for (o, n) in oc.iter().zip(nc) {
        if !diff_node(o, n, ops) {
            return false;
        }
    }
    for n in &nc[oc.len()..] {
        ops.push(PatchOp::Append {
            id: parent.to_owned(),
            node: n.clone(),
        });
    }
    true
}

/// Applies `ops` to `tree` in order. An op naming an id the tree doesn't
/// have fails (the client then asks for a fresh tree).
pub fn apply(tree: &mut Node, ops: &[PatchOp]) -> Result<(), String> {
    for op in ops {
        match op {
            PatchOp::Replace { id, node } => {
                let at = find_mut(tree, id).ok_or_else(|| format!("no node {id:?}"))?;
                *at = node.clone();
            }
            PatchOp::Append { id, node } => {
                let at = find_mut(tree, id).ok_or_else(|| format!("no node {id:?}"))?;
                children_mut(at)
                    .ok_or_else(|| format!("{id:?} has no children"))?
                    .push(node.clone());
            }
            PatchOp::Remove { id } => {
                if !remove(tree, id) {
                    return Err(format!("no node {id:?} to remove"));
                }
            }
            PatchOp::Set { id, .. } | PatchOp::Splice { id, .. } => {
                let at = find_mut(tree, id).ok_or_else(|| format!("no node {id:?}"))?;
                edit_json(at, op).map_err(|e| format!("{id:?}: {e}"))?;
            }
        }
    }
    Ok(())
}

fn find_mut<'a>(n: &'a mut Node, id: &str) -> Option<&'a mut Node> {
    if n.attrs.id == id {
        return Some(n);
    }
    let kids = children_mut(n)?;
    kids.iter_mut().find_map(|c| find_mut(c, id))
}

fn remove(n: &mut Node, id: &str) -> bool {
    let Some(kids) = children_mut(n) else {
        return false;
    };
    if let Some(i) = kids.iter().position(|c| c.attrs.id == id) {
        kids.remove(i);
        return true;
    }
    kids.iter_mut().any(|c| remove(c, id))
}

/// Trees smaller than this always go out whole: a patch saves little.
pub const MIN_PATCH_TREE_BYTES: usize = 4 * 1024;
/// A patch is sent only when it is at most this share of the tree.
pub const MAX_PATCH_SHARE: f64 = 0.5;
/// After this many patches in a row the next render goes out whole.
pub const MAX_PATCHES: usize = 50;

/// What to emit for one render.
#[derive(Debug, Clone, PartialEq)]
pub enum Emit {
    /// `ui.view.updated` with the whole tree.
    Full,
    /// `ui.view.patched {base, ops}`.
    Patch { base: u64, ops: Vec<PatchOp> },
    /// Nothing changed.
    Same,
}

/// The host's side (ADR 0042, decision 7): remembers each view's last tree
/// and the seq it went out as, and decides full or patch for the next.
#[derive(Debug, Default)]
pub struct Patcher {
    views: HashMap<(String, String), Last>,
}

#[derive(Debug)]
struct Last {
    tree: Node,
    seq: u64,
    patches: usize,
}

impl Patcher {
    /// What to emit for `tree`, the new render of `plugin`'s `view`. Call
    /// [`Patcher::sent`] with the seq it went out as.
    pub fn next(&self, plugin: &str, view: &str, tree: &Node) -> Emit {
        let Some(last) = self.views.get(&(plugin.to_owned(), view.to_owned())) else {
            return Emit::Full;
        };
        // Small trees go out whole, even unchanged, as they always have.
        let size = serde_json::to_vec(tree).map_or(0, |v| v.len());
        if size < MIN_PATCH_TREE_BYTES {
            return Emit::Full;
        }
        if last.tree == *tree {
            return Emit::Same;
        }
        if last.patches >= MAX_PATCHES {
            return Emit::Full;
        }
        match diff(&last.tree, tree) {
            Some(ops) => {
                let bytes = serde_json::to_vec(&ops).map_or(usize::MAX, |v| v.len());
                if (bytes as f64) <= size as f64 * MAX_PATCH_SHARE {
                    Emit::Patch {
                        base: last.seq,
                        ops,
                    }
                } else {
                    Emit::Full
                }
            }
            None => Emit::Full,
        }
    }

    /// `tree` went out as event `seq`, whole (`full`) or as a patch.
    pub fn sent(&mut self, plugin: &str, view: &str, tree: Node, seq: u64, full: bool) {
        let key = (plugin.to_owned(), view.to_owned());
        let patches = match self.views.get(&key) {
            Some(l) if !full => l.patches + 1,
            _ => 0,
        };
        self.views.insert(key, Last { tree, seq, patches });
    }

    /// Forgets a view: its next render goes out whole (a client asked to
    /// re-sync).
    pub fn forget(&mut self, plugin: &str, view: &str) {
        self.views.remove(&(plugin.to_owned(), view.to_owned()));
    }
}

/// A `ui.view.patched` payload's ops, parsed.
pub fn ops_of(payload: &Value) -> Option<Vec<PatchOp>> {
    serde_json::from_value(payload.get("ops")?.clone()).ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    fn node(v: Value) -> Node {
        Node::parse(&v)
    }

    fn steps(n: usize, skip: usize) -> Node {
        let rows: Vec<Value> = (skip..n)
            .map(|i| json!({ "type": "entry", "id": format!("r{i}"), "tag": "TOOL", "text": format!("step {i}") }))
            .collect();
        node(json!({ "type": "panel", "title": "T", "children": [
            { "type": "text", "id": "summary", "text": format!("{n} steps") },
            { "type": "scroll", "id": "steps", "children": rows },
        ] }))
    }

    fn round_trip(old: &Node, new: &Node) -> Vec<PatchOp> {
        let ops = diff(old, new).unwrap();
        let wire: Vec<PatchOp> =
            serde_json::from_value(serde_json::to_value(&ops).unwrap()).unwrap();
        let mut t = old.clone();
        apply(&mut t, &wire).unwrap();
        assert_eq!(t, *new);
        ops
    }

    #[test]
    fn appends_replaces_and_removes_by_id() {
        let ops = round_trip(&steps(3, 0), &steps(5, 0));
        assert_eq!(ops.len(), 3, "summary + two appends: {ops:?}");
        // A sliding window: the first rows go, new ones come.
        let ops = round_trip(&steps(5, 0), &steps(7, 2));
        assert!(
            ops.iter()
                .any(|o| matches!(o, PatchOp::Remove { id } if id == "r0")),
            "{ops:?}"
        );
        // A row changed in place.
        let mut changed = steps(5, 0);
        if let NodeKind::Panel { children, .. } = &mut changed.kind
            && let NodeKind::Scroll { children, .. } = &mut children[1].kind
        {
            children[2] =
                node(json!({ "type": "entry", "id": "r2", "tag": "TOOL", "text": "done" }));
        }
        let ops = round_trip(&steps(5, 0), &changed);
        assert!(
            ops.iter().all(|o| matches!(o,
                PatchOp::Replace { id, .. } | PatchOp::Set { id, .. } if id == "r2")),
            "{ops:?}"
        );
    }

    /// A growing, then sliding list inside a leaf node (a timeline's
    /// spans) goes as splices and sets, not the whole node.
    #[test]
    fn leaf_nodes_patch_inside_their_json() {
        let tl = |from: u64, to: u64, total: u64| {
            let spans: Vec<Value> = (from..to)
                .map(|i| json!({ "start_ms": i * 10, "end_ms": i * 10 + 5, "label": format!("call {i}"), "tone": "tool" }))
                .collect();
            node(
                json!({ "type": "panel", "children": [{ "type": "timeline", "id": "tl", "total_ms": total,
                "lanes": [{ "label": "Tools", "spans": spans }] }] }),
            )
        };
        let ops = round_trip(&tl(0, 50, 500), &tl(0, 51, 510));
        assert!(
            ops.iter()
                .any(|o| matches!(o, PatchOp::Splice { drop: 0, push, .. } if push.len() == 1)),
            "{ops:?}"
        );
        let ops = round_trip(&tl(0, 50, 500), &tl(3, 55, 550));
        assert!(
            ops.iter()
                .any(|o| matches!(o, PatchOp::Splice { drop: 3, push, .. } if push.len() == 5)),
            "{ops:?}"
        );
        assert!(
            serde_json::to_string(&ops).unwrap().len()
                < serde_json::to_string(&tl(3, 55, 550)).unwrap().len() / 4
        );
    }

    #[test]
    fn a_change_without_an_id_above_it_needs_the_whole_tree() {
        let a = node(json!({ "type": "panel", "children": [{ "type": "text", "text": "a" }] }));
        let b = node(json!({ "type": "panel", "children": [{ "type": "text", "text": "b" }] }));
        assert_eq!(diff(&a, &b), None);
        // Reordered keyed children: the container is replaced.
        let x = node(json!({ "type": "list", "id": "l", "items": [
            { "type": "text", "id": "1", "text": "1" }, { "type": "text", "id": "2", "text": "2" }] }));
        let y = node(json!({ "type": "list", "id": "l", "items": [
            { "type": "text", "id": "2", "text": "2" }, { "type": "text", "id": "1", "text": "1" }] }));
        let ops = round_trip(&x, &y);
        assert!(
            ops.iter().all(|o| matches!(o,
                PatchOp::Replace { id, .. } | PatchOp::Set { id, .. } | PatchOp::Splice { id, .. } if id == "l")),
            "{ops:?}"
        );
    }

    #[test]
    fn a_patch_on_a_missing_id_fails() {
        let mut t = steps(1, 0);
        let err = apply(&mut t, &[PatchOp::Remove { id: "nope".into() }]);
        assert!(err.is_err());
    }

    #[test]
    fn the_patcher_sends_small_trees_whole_and_big_ones_as_patches() {
        let mut p = Patcher::default();
        assert_eq!(p.next("p", "v", &steps(2, 0)), Emit::Full);
        p.sent("p", "v", steps(2, 0), 10, true);
        assert_eq!(
            p.next("p", "v", &steps(2, 0)),
            Emit::Full,
            "small, even unchanged"
        );
        assert_eq!(p.next("p", "v", &steps(3, 0)), Emit::Full, "small");
        p.sent("p", "v", steps(200, 0), 11, true);
        assert_eq!(p.next("p", "v", &steps(200, 0)), Emit::Same);
        match p.next("p", "v", &steps(201, 0)) {
            Emit::Patch { base, ops } => {
                assert_eq!(base, 11);
                assert_eq!(ops.len(), 2);
            }
            other => panic!("{other:?}"),
        }
        p.forget("p", "v");
        assert_eq!(p.next("p", "v", &steps(201, 0)), Emit::Full);
    }
}
