//! Client-side model of UI plugin views, shared by every renderer (TUI,
//! GPUI): which views exist, and the actions (buttons, form submits) in the
//! order a renderer draws them, so keyboard/mouse selection means the same
//! thing everywhere. Only drawing differs between clients.

use std::collections::BTreeMap;

use pdh_protocol::view::{Field, FieldKind, Node, NodeKind, Open};
use serde_json::{Map, Value};

/// Something the user can trigger in a view (a button, a form submit, a
/// toolbar chip or an entry with an action).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Action {
    pub plugin: String,
    pub view: String,
    pub label: String,
    /// Run with `args` through `ui.command`; empty for a pure `open`.
    pub command: String,
    pub args: Value,
    /// What the client is asked to do (ADR 0042), after the command if both.
    pub open: Option<Open>,
    /// Asked (yes/no) before the action runs; empty means don't ask.
    pub confirm: String,
    /// Drawn, but doesn't fire. Kept in the list so numbering is stable.
    pub disabled: bool,
    /// The node's `id`, if it has one.
    pub id: String,
    /// The node's `tooltip`, if it has one.
    pub tooltip: String,
    /// For a form submit: its fields (the args are their values as drawn).
    pub fields: Vec<Field>,
}

impl Action {
    /// Whether triggering it does anything.
    pub fn enabled(&self) -> bool {
        !self.disabled && (!self.command.is_empty() || self.open.is_some())
    }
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
        out.extend(view_actions(plugin, view, tree));
    }
    out
}

/// One view's actions, in draw order. Unknown kinds contribute their
/// `fallback`'s actions, since that is what clients draw.
pub fn view_actions(plugin: &str, view: &str, tree: &Node) -> Vec<Action> {
    let mut out = Vec::new();
    collect(plugin, view, tree, false, &mut out);
    out
}

fn collect(plugin: &str, view: &str, n: &Node, disabled: bool, out: &mut Vec<Action>) {
    let n = n.drawable();
    let disabled = disabled || n.attrs.disabled;
    let base = || Action {
        plugin: plugin.to_owned(),
        view: view.to_owned(),
        confirm: n.attrs.confirm.clone(),
        disabled,
        id: n.attrs.id.clone(),
        tooltip: n.attrs.tooltip.clone(),
        ..Default::default()
    };
    match &n.kind {
        NodeKind::Button {
            label,
            command,
            args,
            open,
        } => out.push(Action {
            label: label.clone(),
            command: command.clone(),
            args: args.clone(),
            open: open.clone(),
            ..base()
        }),
        NodeKind::Toolbar { items } => out.extend(items.iter().map(|i| Action {
            label: i.label.clone(),
            command: i.command.clone(),
            args: i.args.clone(),
            open: i.open.clone(),
            ..base()
        })),
        NodeKind::Entry {
            text,
            command,
            args,
            open,
            ..
        } if !command.is_empty() || open.is_some() => out.push(Action {
            label: text.clone(),
            command: command.clone(),
            args: args.clone(),
            open: open.clone(),
            ..base()
        }),
        NodeKind::Form {
            fields,
            submit,
            submit_label,
            ..
        } => out.push(Action {
            label: submit_label.clone(),
            command: submit.clone(),
            args: form_args(fields, |f| f.value.clone()),
            fields: fields.clone(),
            ..base()
        }),
        NodeKind::Panel { children, .. } | NodeKind::Scroll { children, .. } => {
            for c in children {
                collect(plugin, view, c, disabled, out);
            }
        }
        NodeKind::List { items } => {
            for c in items {
                collect(plugin, view, c, disabled, out);
            }
        }
        _ => {}
    }
}

/// A form submit's args: `{name: value}`, each value typed by its field's
/// kind (ADR 0042). `value` gives a field's current text (what the user
/// typed, or the tree's value).
pub fn form_args(fields: &[Field], value: impl Fn(&Field) -> String) -> Value {
    let args: Map<String, Value> = fields
        .iter()
        .map(|f| (f.name.clone(), f.typed(&value(f))))
        .collect();
    Value::Object(args)
}

/// The labels of required fields that are still empty (submit stays
/// disabled while there are any). A toggle always has a value.
pub fn missing_required(fields: &[Field], value: impl Fn(&Field) -> String) -> Vec<String> {
    fields
        .iter()
        .filter(|f| f.required && f.kind != FieldKind::Toggle && value(f).trim().is_empty())
        .map(|f| {
            if f.label.is_empty() {
                f.name.clone()
            } else {
                f.label.clone()
            }
        })
        .collect()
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
        let c = c.drawable();
        if let NodeKind::Stat { label, value } = &c.kind {
            if let Some(Block::Stats(row)) = out.last_mut() {
                row.push((label, value));
                continue;
            }
            out.push(Block::Stats(vec![(label, value)]));
        } else if matches!(c.kind, NodeKind::Button { .. }) {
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
        let NodeKind::Panel { children, .. } = &tree.kind else {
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
        assert_eq!(children[0].attrs.tone, "primary");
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

    /// ADR 0042: disabled actions keep their place but don't fire; a
    /// disabled panel disables what it holds; `open` and `confirm` come
    /// through; an unknown kind contributes its fallback's actions; forms
    /// submit typed values and name missing required fields.
    #[test]
    fn actions_carry_open_confirm_and_disabled_in_draw_order() {
        let tree = Node::parse(&json!({"type": "panel", "children": [
            {"type": "button", "label": "Merge", "command": "merge", "confirm": "Merge?", "id": "m"},
            {"type": "button", "label": "Wait", "command": "x", "disabled": true},
            {"type": "panel", "disabled": true, "children": [
                {"type": "button", "label": "Inner", "command": "y"}
            ]},
            {"type": "button", "label": "Copy", "open": {"kind": "copy", "text": "hi"}},
            {"type": "entry", "text": "Stage", "open": {"kind": "session", "id": "s"}},
            {"type": "hologram", "fallback": {"type": "button", "label": "Flat", "command": "f"}},
            {"type": "form", "submit": "save", "fields": [
                {"name": "on", "kind": "toggle", "value": "true"},
                {"name": "n", "kind": "number", "value": "4"},
                {"name": "who", "label": "Who", "required": true}
            ]}
        ]}));
        let acts = view_actions("p", "v", &tree);
        let labels: Vec<&str> = acts.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(
            labels,
            ["Merge", "Wait", "Inner", "Copy", "Stage", "Flat", "Submit"]
        );
        assert_eq!(acts[0].confirm, "Merge?");
        assert_eq!(acts[0].id, "m");
        assert!(acts[0].enabled());
        assert!(!acts[1].enabled() && acts[1].disabled);
        assert!(acts[2].disabled, "a disabled panel disables its buttons");
        assert_eq!(acts[3].open.as_ref().unwrap().kind, "copy");
        assert!(acts[3].enabled() && acts[3].command.is_empty());
        assert_eq!(acts[4].open.as_ref().unwrap().id, "s");
        assert_eq!(acts[5].command, "f");
        assert_eq!(acts[6].args, json!({"on": true, "n": 4, "who": ""}));
        assert_eq!(
            missing_required(&acts[6].fields, |f| f.value.clone()),
            ["Who"]
        );
        assert!(missing_required(&acts[6].fields, |_| "x".into()).is_empty());
        let mut all = BTreeMap::new();
        all.insert(("p".to_owned(), "v".to_owned()), tree);
        assert_eq!(actions(&all), acts);
    }
}
