//! Dependency graph over manifests. An edge runs from a plugin to every
//! plugin that provides one of its `require`d services.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Manifest, PluginId, ServiceName};

type Edges<'a> = BTreeMap<&'a PluginId, Vec<(&'a ServiceName, &'a PluginId)>>;

fn edges<'a>(nodes: &[&'a Manifest]) -> Edges<'a> {
    nodes
        .iter()
        .map(|m| {
            let out = m
                .require
                .iter()
                .flat_map(|s| {
                    nodes
                        .iter()
                        .filter(move |p| p.provide.contains(s))
                        .map(move |p| (s, &p.id))
                })
                .collect();
            (&m.id, out)
        })
        .collect()
}

/// The first require cycle found, as `[plugin, service, plugin, …, plugin]`.
pub(crate) fn find_cycle(nodes: &[&Manifest]) -> Option<Vec<String>> {
    let edges = edges(nodes);
    let mut done = BTreeSet::new();
    let (mut path, mut via) = (Vec::new(), Vec::new());
    edges
        .keys()
        .find_map(|start| visit(start, &edges, &mut path, &mut via, &mut done))
}

fn visit<'a>(
    node: &'a PluginId,
    edges: &Edges<'a>,
    path: &mut Vec<&'a PluginId>,
    via: &mut Vec<&'a ServiceName>,
    done: &mut BTreeSet<&'a PluginId>,
) -> Option<Vec<String>> {
    if let Some(pos) = path.iter().position(|n| *n == node) {
        let mut cycle = Vec::new();
        for (n, s) in path[pos..].iter().zip(&via[pos..]) {
            cycle.push(n.to_string());
            cycle.push(s.to_string());
        }
        cycle.push(node.to_string());
        return Some(cycle);
    }
    if done.contains(node) {
        return None;
    }
    path.push(node);
    for (service, next) in edges.get(node).into_iter().flatten() {
        via.push(service);
        if let Some(cycle) = visit(next, edges, path, via, done) {
            return Some(cycle);
        }
        via.pop();
    }
    path.pop();
    done.insert(node);
    None
}

/// Providers before their dependents; ties broken by plugin id.
pub(crate) fn topo_order(nodes: &[&Manifest]) -> Vec<PluginId> {
    let edges = edges(nodes);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for node in edges.keys() {
        post_order(node, &edges, &mut seen, &mut out);
    }
    out
}

fn post_order<'a>(
    node: &'a PluginId,
    edges: &Edges<'a>,
    seen: &mut BTreeSet<&'a PluginId>,
    out: &mut Vec<PluginId>,
) {
    if !seen.insert(node) {
        return;
    }
    for (_, next) in edges.get(node).into_iter().flatten() {
        post_order(next, edges, seen, out);
    }
    out.push(node.clone());
}
