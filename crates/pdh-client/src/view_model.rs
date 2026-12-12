//! Client-side model of UI plugin views, shared by every renderer (TUI,
//! GPUI): which views exist, and the actions (buttons, form submits) in the
//! order a renderer draws them, so keyboard/mouse selection means the same
//! thing everywhere. Only drawing differs between clients.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use pdh_protocol::SettingsCredential;
use pdh_protocol::view::{Cell, Field, FieldKind, Node, NodeKind, Open, Paging, SubmitOn};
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
    /// A form with `submit_on: "change"`: a toggle or select submits it.
    pub live: bool,
    /// Client-side only (ADR 0042): opens a `details` or picks a tab.
    pub local: Option<LocalAction>,
    /// Inside a closed `details` or an unchosen tab: not drawn now.
    pub hidden: bool,
}

impl Action {
    /// For a form: whether it draws a submit button ([`has_submit`]).
    pub fn has_submit(&self) -> bool {
        let on = if self.live {
            SubmitOn::Change
        } else {
            SubmitOn::default()
        };
        has_submit(&self.fields, on)
    }

    /// Whether triggering it does anything.
    pub fn enabled(&self) -> bool {
        !self.disabled && (!self.command.is_empty() || self.open.is_some() || self.local.is_some())
    }
}

/// An action that only changes what the client shows; keys from
/// [`local_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAction {
    /// Open or close a `details`.
    Toggle(String),
    /// Choose tab `n` of a `tabs`.
    Tab(String, usize),
}

/// The client's own view state (ADR 0042, decision 4): open `details`,
/// chosen tabs and table sorts, by [`local_key`]. Never sent to plugins.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Local {
    /// `details` whose open state was flipped from their `open`.
    pub toggled: BTreeSet<String>,
    pub tabs: HashMap<String, usize>,
    /// Table sorts: column and descending.
    pub sorts: HashMap<String, (usize, bool)>,
}

impl Local {
    pub fn is_open(&self, key: &str, default: bool) -> bool {
        default != self.toggled.contains(key)
    }

    /// The chosen tab of `n`, from `selected` until the user picks one.
    pub fn tab(&self, key: &str, selected: usize, n: usize) -> usize {
        self.tabs
            .get(key)
            .copied()
            .unwrap_or(selected)
            .min(n.saturating_sub(1))
    }

    pub fn apply(&mut self, a: &LocalAction) {
        match a {
            LocalAction::Toggle(k) => {
                if !self.toggled.remove(k) {
                    self.toggled.insert(k.clone());
                }
            }
            LocalAction::Tab(k, i) => {
                self.tabs.insert(k.clone(), *i);
            }
        }
    }

    /// Sorts by column `col`; a second time on the same column reverses.
    pub fn sort(&mut self, key: &str, col: usize) {
        let next = match self.sorts.get(key) {
            Some((c, desc)) if *c == col => (col, !desc),
            _ => (col, false),
        };
        self.sorts.insert(key.to_owned(), next);
    }
}

/// The key of a `details`, `tabs` or `table` in [`Local`]: its view and its
/// `id`, else what it shows (the summary, the tab labels, the columns).
pub fn local_key(view: &str, n: &Node) -> String {
    let what = if !n.attrs.id.is_empty() {
        n.attrs.id.clone()
    } else {
        match &n.kind {
            NodeKind::Details { summary, .. } => format!("details:{summary}"),
            NodeKind::Tabs { tabs, .. } => format!(
                "tabs:{}",
                tabs.iter()
                    .map(|t| t.label.as_str())
                    .collect::<Vec<_>>()
                    .join("|")
            ),
            NodeKind::Table { columns, .. } => format!("table:{}", columns.join("|")),
            _ => String::new(),
        }
    };
    format!("{view}#{what}")
}

/// One view, ready to draw.
#[derive(Debug, Clone, PartialEq)]
pub struct View<'a> {
    pub plugin: &'a str,
    pub view: &'a str,
    pub tree: &'a Node,
}

/// A view's short id (ADR 0044): the plugin alone when it shows one view,
/// else `<plugin>/<view>`. `keys` are every view a session shows.
pub fn view_id<'a>(
    keys: impl IntoIterator<Item = &'a (String, String)>,
    plugin: &str,
    view: &str,
) -> String {
    let same_plugin = keys.into_iter().filter(|(p, _)| p == plugin).count();
    if same_plugin <= 1 {
        plugin.to_owned()
    } else {
        format!("{plugin}/{view}")
    }
}

/// The view `id` names among `keys`: `<plugin>/<view>` exactly, else a
/// plugin with that name (its first view), else a view with that name.
pub fn find_view<'a>(
    keys: impl IntoIterator<Item = &'a (String, String)> + Clone,
    id: &str,
) -> Option<(String, String)> {
    if let Some((plugin, view)) = id.split_once('/')
        && let Some(k) = keys
            .clone()
            .into_iter()
            .find(|(p, v)| p == plugin && v == view)
    {
        return Some(k.clone());
    }
    keys.clone()
        .into_iter()
        .find(|(p, _)| p == id)
        .or_else(|| keys.into_iter().find(|(_, v)| v == id))
        .cloned()
}

pub fn views(all: &BTreeMap<(String, String), Node>) -> Vec<View<'_>> {
    all.iter()
        .map(|((plugin, view), tree)| View { plugin, view, tree })
        .collect()
}

/// Actions of every view, in draw order (views sorted by plugin, then view;
/// within a view, depth-first).
pub fn actions(all: &BTreeMap<(String, String), Node>) -> Vec<Action> {
    actions_local(all, None)
}

/// [`actions`], with `hidden` set from the client's open `details` and
/// chosen tabs (default: as the trees say).
pub fn actions_local(all: &BTreeMap<(String, String), Node>, local: Option<&Local>) -> Vec<Action> {
    let mut out = Vec::new();
    for ((plugin, view), tree) in all {
        let c = Collect {
            plugin,
            view,
            local,
        };
        c.node(tree, false, false, &mut out);
    }
    out
}

/// One view's actions, in draw order. Unknown kinds contribute their
/// `fallback`'s actions, since that is what clients draw.
pub fn view_actions(plugin: &str, view: &str, tree: &Node) -> Vec<Action> {
    let mut out = Vec::new();
    Collect {
        plugin,
        view,
        local: None,
    }
    .node(tree, false, false, &mut out);
    out
}

struct Collect<'a> {
    plugin: &'a str,
    view: &'a str,
    local: Option<&'a Local>,
}

impl Collect<'_> {
    fn node(&self, n: &Node, disabled: bool, hidden: bool, out: &mut Vec<Action>) {
        let (plugin, view) = (self.plugin, self.view);
        let collect = |_: &str, _: &str, c: &Node, disabled: bool, out: &mut Vec<Action>| {
            self.node(c, disabled, hidden, out)
        };
        let n = n.drawable();
        let disabled = disabled || n.attrs.disabled;
        let base = || Action {
            plugin: plugin.to_owned(),
            view: view.to_owned(),
            confirm: n.attrs.confirm.clone(),
            disabled,
            id: n.attrs.id.clone(),
            tooltip: n.attrs.tooltip.clone(),
            hidden,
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
            // Each hunk's actions, hunk by hunk (ADR 0042).
            NodeKind::Diff {
                text,
                path,
                hunk_actions,
            } if !hunk_actions.is_empty() => {
                let (_, hunks) = pdh_protocol::view::diff_hunks(text);
                for h in &hunks {
                    for a in hunk_actions {
                        out.push(Action {
                            label: a.label.clone(),
                            command: a.command.clone(),
                            args: serde_json::json!({ "path": path, "hunk": h.index, "header": h.header }),
                            confirm: a.confirm.clone(),
                            id: if n.attrs.id.is_empty() {
                                String::new()
                            } else {
                                format!("{}.{}.{}", n.attrs.id, h.index, a.label)
                            },
                            ..base()
                        });
                    }
                }
            }
            // Code from a file opens it (at the first line; the GUI opens
            // at the clicked line).
            NodeKind::Code {
                path, start_line, ..
            } if !path.is_empty() => out.push(Action {
                label: format!("Open {path}"),
                open: Some(Open {
                    kind: "file".into(),
                    path: path.clone(),
                    line: Some(u64::from((*start_line).max(1))),
                    ..Default::default()
                }),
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
                actions,
                ..
            } => {
                if !command.is_empty() || open.is_some() {
                    out.push(Action {
                        label: text.clone(),
                        command: command.clone(),
                        args: args.clone(),
                        open: open.clone(),
                        ..base()
                    });
                }
                for a in actions {
                    out.push(Action {
                        label: a.label.clone(),
                        command: a.command.clone(),
                        args: a.args.clone(),
                        open: a.open.clone(),
                        confirm: a.confirm.clone(),
                        id: if n.attrs.id.is_empty() {
                            String::new()
                        } else {
                            format!("{}.{}", n.attrs.id, a.label)
                        },
                        ..base()
                    });
                }
            }
            NodeKind::Form {
                fields,
                submit,
                submit_label,
                submit_on,
            } => out.push(Action {
                label: submit_label.clone(),
                command: submit.clone(),
                args: form_args(fields, |f| f.value.clone()),
                fields: fields.clone(),
                live: *submit_on == pdh_protocol::view::SubmitOn::Change,
                ..base()
            }),
            NodeKind::Panel { children, .. }
            | NodeKind::Row { children, .. }
            | NodeKind::Columns { children, .. } => {
                for c in children {
                    collect(plugin, view, c, disabled, out);
                }
            }
            // Its toggle, then every child's actions, open or not: a client
            // skips a closed one's ([`count`]) so numbering stays the same.
            NodeKind::Details {
                summary,
                children,
                open,
            } => {
                let key = local_key(&format!("{plugin}/{view}"), n);
                let shown = self.local.map_or(*open, |l| l.is_open(&key, *open));
                out.push(Action {
                    label: summary.clone(),
                    local: Some(LocalAction::Toggle(key)),
                    confirm: String::new(),
                    ..base()
                });
                for c in children {
                    self.node(c, disabled, hidden || !shown, out);
                }
            }
            // A pick per tab, then every tab's actions.
            NodeKind::Tabs { tabs, selected } => {
                let key = local_key(&format!("{plugin}/{view}"), n);
                let chosen = self
                    .local
                    .map_or(*selected, |l| l.tab(&key, *selected, tabs.len()));
                for (i, t) in tabs.iter().enumerate() {
                    out.push(Action {
                        label: t.label.clone(),
                        local: Some(LocalAction::Tab(key.clone(), i)),
                        id: if n.attrs.id.is_empty() {
                            String::new()
                        } else {
                            format!("{}.{i}", n.attrs.id)
                        },
                        confirm: String::new(),
                        ..base()
                    });
                }
                for (i, t) in tabs.iter().enumerate() {
                    for c in &t.children {
                        self.node(c, disabled, hidden || i != chosen, out);
                    }
                }
            }
            NodeKind::Scroll {
                children, paging, ..
            }
            | NodeKind::List {
                items: children,
                paging,
            } => {
                for c in children {
                    collect(plugin, view, c, disabled, out);
                }
                more(n, paging, children.len(), &base, out);
            }
            NodeKind::Table { rows, paging, .. } => {
                for r in rows {
                    if r.is_action() {
                        out.push(Action {
                            label: r.cells.first().map(Cell::text).unwrap_or_default(),
                            command: r.command.clone(),
                            args: r.args.clone(),
                            open: r.open.clone(),
                            id: r.key.clone(),
                            ..base()
                        });
                    }
                    for c in &r.cells {
                        if let Cell::Node(c) = c {
                            collect(plugin, view, c, disabled, out);
                        }
                    }
                }
                more(n, paging, rows.len(), &base, out);
            }
            _ => {}
        }
    }
}

/// A paged node's "more" action, last among its actions.
fn more(n: &Node, paging: &Paging, shown: usize, base: &dyn Fn() -> Action, out: &mut Vec<Action>) {
    if let Some(m) = &paging.more {
        out.push(Action {
            label: more_label(paging, shown),
            command: m.command.clone(),
            args: m.args.clone(),
            id: if n.attrs.id.is_empty() {
                String::new()
            } else {
                format!("{}.more", n.attrs.id)
            },
            confirm: String::new(),
            ..base()
        });
    }
}

/// What a "more" control says: its label, "N more" or "More".
pub fn more_label(paging: &Paging, shown: usize) -> String {
    match &paging.more {
        Some(m) if !m.label.is_empty() => m.label.clone(),
        _ => match paging.hidden(shown) {
            Some(n) => format!("{n} more"),
            None => "More".into(),
        },
    }
}

/// How many actions `n` holds (what a client skips for a closed `details`
/// or an unchosen tab, so indexes stay aligned).
pub fn count(n: &Node) -> usize {
    view_actions("", "", n).len()
}

/// A form submit's args: `{name: value}`, each value typed by its field's
/// kind (ADR 0042). `value` gives a field's current text (what the user
/// typed, or the tree's value). A key ([`Field::credential`]) is never
/// among them: see [`form_keys`].
pub fn form_args(fields: &[Field], value: impl Fn(&Field) -> String) -> Value {
    let args: Map<String, Value> = fields
        .iter()
        .filter(|f| f.credential.is_empty())
        .map(|f| (f.name.clone(), f.typed(&value(f))))
        .collect();
    Value::Object(args)
}

/// The keys typed into a form, for `settings.credential`; an empty field
/// changes nothing. `own`: the view is the global host's, which only PDH's
/// own plugins draw. From any other view there are none, so a session's
/// plugin can't replace a key.
pub fn form_keys(
    fields: &[Field],
    own: bool,
    value: impl Fn(&Field) -> String,
) -> Vec<SettingsCredential> {
    fields
        .iter()
        .filter(|f| own && !f.credential.is_empty())
        .filter_map(|f| {
            let key = value(f).trim().to_owned();
            (!key.is_empty()).then(|| SettingsCredential {
                name: f.credential.clone(),
                value: Some(key),
            })
        })
        .collect()
}

/// What a key field says where it can't be filled in.
pub const NOT_OWN: &str = "Only PDH's own pages can save a key.";

/// Whether a form has a submit button: not when its toggles and selects
/// submit as they change and there is nothing to type.
pub fn has_submit(fields: &[Field], submit_on: SubmitOn) -> bool {
    submit_on != SubmitOn::Change
        || fields
            .iter()
            .any(|f| !matches!(f.kind, FieldKind::Toggle | FieldKind::Select))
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

    fn keys(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(p, v)| ((*p).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn view_ids_are_the_plugin_unless_it_shows_several() {
        let k = keys(&[
            ("trajectory", "main"),
            ("pdh.tasks", "a"),
            ("pdh.tasks", "b"),
        ]);
        assert_eq!(view_id(&k, "trajectory", "main"), "trajectory");
        assert_eq!(view_id(&k, "pdh.tasks", "b"), "pdh.tasks/b");
    }

    #[test]
    fn find_view_takes_a_full_id_a_plugin_or_a_view_name() {
        let k = keys(&[
            ("trajectory", "main"),
            ("pdh.tasks", "a"),
            ("pdh.tasks", "b"),
        ]);
        let pair = |p: &str, v: &str| Some((p.to_owned(), v.to_owned()));
        assert_eq!(find_view(&k, "pdh.tasks/b"), pair("pdh.tasks", "b"));
        assert_eq!(find_view(&k, "pdh.tasks"), pair("pdh.tasks", "a"));
        assert_eq!(find_view(&k, "trajectory"), pair("trajectory", "main"));
        assert_eq!(find_view(&k, "b"), pair("pdh.tasks", "b"));
        assert_eq!(find_view(&k, "nope"), None);
        // An id with a slash that names no view still falls back.
        assert_eq!(find_view(&k, "x/y"), None);
    }

    /// ADR 0045: a key is not among a form's values, whoever draws the
    /// form, and goes to the keychain only from PDH's own pages.
    #[test]
    fn a_key_goes_to_the_keychain_and_never_to_the_plugin() {
        let tree = Node::parse(&json!({ "type": "form", "submit": "save", "fields": [
            { "name": "url", "value": "http://x" },
            { "name": "key", "kind": "secret", "credential": "X_API_KEY", "value": "drawn" } ] }));
        let form = view_actions("p", "v", &tree).remove(0);
        assert_eq!(form.args, json!({ "url": "http://x" }));
        let typed = |f: &Field| format!(" {}-typed ", f.name);
        let args = form_args(&form.fields, typed);
        assert_eq!(args, json!({ "url": " url-typed " }));
        let keys = form_keys(&form.fields, true, typed);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].name, "X_API_KEY");
        assert_eq!(keys[0].value.as_deref(), Some("key-typed"));
        assert!(!format!("{keys:?}").contains("typed"));
        assert!(form_keys(&form.fields, false, typed).is_empty());
        assert!(form_keys(&form.fields, true, |_| "  ".into()).is_empty());
    }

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
