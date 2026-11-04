//! Client-side model of UI plugin views, shared by every renderer (TUI,
//! GPUI): which views exist, and the actions (buttons, form submits) in the
//! order a renderer draws them, so keyboard/mouse selection means the same
//! thing everywhere. Only drawing differs between clients.

use std::collections::BTreeMap;

use pdh_protocol::view::Node;
use serde_json::{Map, Value};

/// Something the user can trigger in a view.
#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    pub plugin: String,
    pub view: String,
    pub label: String,
    pub command: String,
    pub args: Value,
}

/// One view, ready to draw.
#[derive(Debug, Clone, PartialEq)]
pub struct View<'a> {
    pub plugin: &'a str,
    pub view: &'a str,
    pub tree: &'a Node,
}

pub fn views(all: &BTreeMap<(String, String), Node>) -> Vec<View<'_>> {
    all.iter()
        .map(|((plugin, view), tree)| View { plugin, view, tree })
        .collect()
}

/// Actions of every view, in draw order (views sorted by plugin, then view;
/// within a view, depth-first).
pub fn actions(all: &BTreeMap<(String, String), Node>) -> Vec<Action> {
    let mut out = Vec::new();
    for ((plugin, view), tree) in all {
        tree.walk(&mut |n| match n {
            Node::Button {
                label,
                command,
                args,
            } => out.push(Action {
                plugin: plugin.clone(),
                view: view.clone(),
                label: label.clone(),
                command: command.clone(),
                args: args.clone(),
            }),
            Node::Form {
                fields,
                submit,
                submit_label,
            } => {
                let args: Map<String, Value> = fields
                    .iter()
                    .map(|f| (f.name.clone(), Value::String(f.value.clone())))
                    .collect();
                out.push(Action {
                    plugin: plugin.clone(),
                    view: view.clone(),
                    label: submit_label.clone(),
                    command: submit.clone(),
                    args: Value::Object(args),
                });
            }
            _ => {}
        });
    }
    out
}

/// Consecutive `stat` nodes are drawn as one row of tiles.
pub enum Block<'a> {
    Stats(Vec<(&'a str, &'a str)>),
    Node(&'a Node),
}

pub fn blocks(children: &[Node]) -> Vec<Block<'_>> {
    let mut out: Vec<Block<'_>> = Vec::new();
    for c in children {
        if let Node::Stat { label, value } = c {
            if let Some(Block::Stats(row)) = out.last_mut() {
                row.push((label, value));
                continue;
            }
            out.push(Block::Stats(vec![(label, value)]));
        } else {
            out.push(Block::Node(c));
        }
    }
    out
}
