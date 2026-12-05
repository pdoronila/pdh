//! Client-side model of UI plugin views, shared by every renderer (TUI,
//! GPUI): which views exist, and the actions (buttons, form submits) in the
//! order a renderer draws them, so keyboard/mouse selection means the same
//! thing everywhere. Only drawing differs between clients.

use std::collections::BTreeMap;

use pdh_protocol::view::Node;
use serde_json::{Map, Value};

/// Something the user can trigger in a view (a button, a form submit or a
/// toolbar chip).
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
                ..
            } => out.push(Action {
                plugin: plugin.clone(),
                view: view.clone(),
                label: label.clone(),
                command: command.clone(),
                args: args.clone(),
            }),
            Node::Toolbar { items } => out.extend(items.iter().map(|i| Action {
                plugin: plugin.clone(),
                view: view.clone(),
                label: i.label.clone(),
                command: i.command.clone(),
                args: i.args.clone(),
            })),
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

/// Consecutive `stat` nodes are drawn as one row of tiles, and consecutive
/// `button` nodes as one row of buttons (in order, so action numbering is
/// unchanged).
pub enum Block<'a> {
    Stats(Vec<(&'a str, &'a str)>),
    Buttons(Vec<&'a Node>),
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
        } else if matches!(c, Node::Button { .. }) {
            if let Some(Block::Buttons(row)) = out.last_mut() {
                row.push(c);
                continue;
            }
            out.push(Block::Buttons(vec![c]));
        } else {
            out.push(Block::Node(c));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn consecutive_buttons_form_one_row() {
        let tree = Node::parse(&json!({"type": "panel", "children": [
            {"type": "button", "label": "Start", "command": "start", "tone": "primary"},
            {"type": "button", "label": "Edit", "command": "edit"},
            {"type": "text", "text": "between"},
            {"type": "button", "label": "Open", "command": "open", "tone": "quiet"}
        ]}));
        let Node::Panel { children, .. } = &tree else {
            panic!("a panel");
        };
        let shape: Vec<String> = blocks(children)
            .iter()
            .map(|b| match b {
                Block::Buttons(row) => format!("buttons {}", row.len()),
                Block::Stats(_) => "stats".into(),
                Block::Node(_) => "node".into(),
            })
            .collect();
        assert_eq!(shape, ["buttons 2", "node", "buttons 1"]);
        assert!(matches!(&children[0], Node::Button { tone, .. } if tone == "primary"));
        let mut all = BTreeMap::new();
        all.insert(("p".to_owned(), "v".to_owned()), tree.clone());
        let labels: Vec<_> = actions(&all).into_iter().map(|a| a.label).collect();
        assert_eq!(labels, ["Start", "Edit", "Open"]);
    }

    #[test]
    fn toolbar_chips_are_actions_in_draw_order() {
        let tree = Node::parse(&json!({"type": "panel", "children": [
            {"type": "toolbar", "items": [
                {"label": "All", "command": "filter", "args": {"show": "all"}, "on": true},
                {"label": "Calls", "command": "filter", "args": {"show": "calls"}}
            ]},
            {"type": "button", "label": "Reset", "command": "reset"}
        ]}));
        let mut all = BTreeMap::new();
        all.insert(("p".to_owned(), "v".to_owned()), tree);
        let labels: Vec<_> = actions(&all)
            .into_iter()
            .map(|a| (a.label, a.args))
            .collect();
        assert_eq!(
            labels,
            [
                ("All".to_owned(), json!({"show": "all"})),
                ("Calls".to_owned(), json!({"show": "calls"})),
                ("Reset".to_owned(), Value::Null),
            ]
        );
    }
}
