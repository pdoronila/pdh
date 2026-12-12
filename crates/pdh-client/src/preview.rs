//! Previews of a view (ADR 0042, decision 10): the tree checked by a
//! linter (layer 1), drawn as text at a width (layer 2), and driven by
//! scripted steps. What runs a plugin (a trial kernel) is the caller's: a
//! [`Driver`] turns each step into the command or event to send, keeping
//! what a client keeps (typed values, open `details`, chosen tabs) and
//! recording `open`s instead of performing them.

use std::collections::{BTreeSet, HashMap};

use pdh_protocol::view::{Field, FieldKind, Node, NodeKind, Open, SubmitOn};
use serde::Serialize;
use serde_json::{Value, json};

use crate::view_model::{self, Local, LocalAction};
use crate::view_text;

/// A tree's size over which the linter warns (serialized bytes).
pub const SIZE_CAP: usize = 256 * 1024;

/// One thing the linter found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// Where: node types from the root, e.g. `panel > form > field name`.
    pub path: String,
    /// The node's `id`, when it has one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub message: String,
}

/// What the linter finds in `tree`.
pub fn lint(tree: &Node) -> Vec<Problem> {
    let mut out = Vec::new();
    let mut ids = BTreeSet::new();
    lint_node(tree, "", &mut ids, &mut out);
    let size = serde_json::to_vec(tree).map(|b| b.len()).unwrap_or(0);
    if size > SIZE_CAP {
        out.push(Problem {
            path: String::new(),
            id: String::new(),
            message: format!("the tree is {size} bytes, over the {SIZE_CAP}-byte cap"),
        });
    }
    out
}

fn kind_name(n: &Node) -> String {
    match &n.kind {
        NodeKind::Unsupported { kind } => kind.clone(),
        _ => serde_json::to_value(&n.kind)
            .ok()
            .and_then(|v| v["type"].as_str().map(str::to_owned))
            .unwrap_or_default(),
    }
}

fn lint_node(n: &Node, parent: &str, ids: &mut BTreeSet<String>, out: &mut Vec<Problem>) {
    let path = if parent.is_empty() {
        kind_name(n)
    } else {
        format!("{parent} > {}", kind_name(n))
    };
    let mut problem = |message: String| {
        out.push(Problem {
            path: path.clone(),
            id: n.attrs.id.clone(),
            message,
        })
    };
    if !n.attrs.id.is_empty() && !ids.insert(n.attrs.id.clone()) {
        problem(format!("duplicate id {:?}", n.attrs.id));
    }
    let action = matches!(
        &n.kind,
        NodeKind::Button { .. } | NodeKind::Form { .. } | NodeKind::Toolbar { .. }
    ) || matches!(&n.kind, NodeKind::Entry { command, open, .. } if !command.is_empty() || open.is_some());
    if !n.attrs.confirm.is_empty() && !action {
        problem("`confirm` on a node that runs nothing".into());
    }
    if !n.attrs.icon.is_empty() && pdh_protocol::view::icon(&n.attrs.icon).is_empty() {
        problem(format!("unknown icon {:?}", n.attrs.icon));
    }
    match &n.kind {
        NodeKind::Unsupported { kind } => match &n.attrs.fallback {
            Some(f) => lint_node(f, &format!("{path} (fallback)"), ids, out),
            None => problem(format!(
                "unknown node type {kind:?} has no `fallback`; clients draw a placeholder"
            )),
        },
        NodeKind::Button {
            label,
            command,
            open,
            ..
        } => {
            if label.trim().is_empty() {
                problem("button without a label".into());
            }
            if command.is_empty() && open.is_none() {
                problem(format!("button {label:?} has neither `command` nor `open`"));
            }
            if let Some(o) = open {
                lint_open(o, &mut problem);
            }
        }
        NodeKind::Toolbar { items } => {
            for i in items {
                if i.command.is_empty() && i.open.is_none() {
                    problem(format!(
                        "toolbar item {:?} has neither `command` nor `open`",
                        i.label
                    ));
                }
                if let Some(o) = &i.open {
                    lint_open(o, &mut problem);
                }
            }
        }
        NodeKind::Entry {
            indent,
            open,
            actions,
            ..
        } => {
            if *indent > 3 {
                problem(format!("entry indent {indent} is over 3"));
            }
            if let Some(o) = open {
                lint_open(o, &mut problem);
            }
            for a in actions {
                if a.command.is_empty() && a.open.is_none() {
                    problem(format!(
                        "entry action {:?} has neither `command` nor `open`",
                        a.label
                    ));
                }
                if let Some(o) = &a.open {
                    lint_open(o, &mut problem);
                }
            }
        }
        NodeKind::Form { fields, submit, .. } => {
            if fields.is_empty() {
                problem("form without fields".into());
            }
            if submit.is_empty() {
                problem("form without a `submit` command".into());
            }
            let mut names = BTreeSet::new();
            for f in fields {
                let at = format!("field {:?}", f.name);
                if f.name.is_empty() {
                    problem("field without a `name`".into());
                } else if !names.insert(f.name.clone()) {
                    problem(format!("{at}: duplicate name"));
                }
                if !f.id.is_empty() && !ids.insert(f.id.clone()) {
                    problem(format!("{at}: duplicate id {:?}", f.id));
                }
                if !f.credential.is_empty() {
                    problem(format!("{at}: `credential` is for PDH's own pages"));
                    if f.kind != FieldKind::Secret {
                        problem(format!("{at}: a `credential` that isn't a secret field"));
                    }
                }
                match f.kind {
                    FieldKind::Select if f.options.is_empty() => {
                        problem(format!("{at}: select without `options`"));
                    }
                    FieldKind::Select
                        if !f.value.is_empty() && !f.options.iter().any(|o| o.value == f.value) =>
                    {
                        problem(format!("{at}: value {:?} is not an option", f.value));
                    }
                    FieldKind::Number
                        if !f.value.trim().is_empty() && f.value.trim().parse::<f64>().is_err() =>
                    {
                        problem(format!("{at}: value {:?} is not a number", f.value));
                    }
                    _ => {}
                }
            }
        }
        NodeKind::Table {
            columns,
            rows,
            paging,
            ..
        } => {
            if let Some((i, r)) = rows
                .iter()
                .enumerate()
                .find(|(_, r)| r.cells.len() != columns.len())
            {
                problem(format!(
                    "row {i} has {} cells for {} columns",
                    r.cells.len(),
                    columns.len()
                ));
            }
            let mut keys = BTreeSet::new();
            for (i, r) in rows.iter().enumerate() {
                if !r.key.is_empty() && !keys.insert(r.key.as_str()) {
                    problem(format!("row {i}: duplicate key {:?}", r.key));
                }
                if let Some(o) = &r.open {
                    lint_open(o, &mut problem);
                }
            }
            lint_paging(paging, rows.len(), &mut problem);
        }
        NodeKind::List { items, paging } => lint_paging(paging, items.len(), &mut problem),
        NodeKind::Scroll {
            children, paging, ..
        } => lint_paging(paging, children.len(), &mut problem),
        NodeKind::Tabs { tabs, selected } => {
            if tabs.is_empty() {
                problem("tabs without any tab".into());
            } else if *selected >= tabs.len() {
                problem(format!(
                    "selected tab {selected} of {} (the first is 0)",
                    tabs.len()
                ));
            }
        }
        NodeKind::Details { summary, .. } if summary.trim().is_empty() => {
            problem("details without a summary".into());
        }
        NodeKind::Columns { children, weights }
            if !weights.is_empty() && weights.len() != children.len() =>
        {
            problem(format!(
                "{} weights for {} columns",
                weights.len(),
                children.len()
            ));
        }
        NodeKind::Icon { name } if pdh_protocol::view::icon(name).is_empty() => {
            problem(format!("unknown icon {name:?}"));
        }
        NodeKind::Chart { series, .. } => {
            if series.iter().all(|s| s.points.is_empty()) {
                problem("chart with no points draws nothing".into());
            }
        }
        NodeKind::Diff {
            text,
            path,
            hunk_actions,
        } if !hunk_actions.is_empty() => {
            if path.is_empty() {
                problem("`hunk_actions` without a `path`: the command can't tell the file".into());
            }
            if pdh_protocol::view::diff_hunks(text).1.is_empty() {
                problem("`hunk_actions` on a diff with no `@@` hunks".into());
            }
            for a in hunk_actions.iter().filter(|a| a.command.is_empty()) {
                problem(format!("hunk action {:?} has no command", a.label));
            }
        }
        NodeKind::Gauge { value, max, .. } => {
            if *max == 0 {
                problem("gauge with `max` 0 draws nothing".into());
            } else if value > max {
                problem(format!("gauge value {value} is over its max {max}"));
            }
        }
        _ => {}
    }
    match &n.kind {
        NodeKind::Panel { children, .. }
        | NodeKind::Scroll { children, .. }
        | NodeKind::Row { children, .. }
        | NodeKind::Columns { children, .. }
        | NodeKind::Details { children, .. } => {
            for c in children {
                lint_node(c, &path, ids, out);
            }
        }
        NodeKind::List { items, .. } => {
            for c in items {
                lint_node(c, &path, ids, out);
            }
        }
        NodeKind::Tabs { tabs, .. } => {
            for t in tabs {
                for c in &t.children {
                    lint_node(c, &format!("{path} [{}]", t.label), ids, out);
                }
            }
        }
        NodeKind::Table { rows, .. } => {
            for c in rows.iter().flat_map(|r| &r.cells) {
                if let pdh_protocol::view::Cell::Node(c) = c {
                    lint_node(c, &format!("{path} cell"), ids, out);
                }
            }
        }
        _ => {}
    }
}

fn lint_paging(p: &pdh_protocol::view::Paging, shown: usize, problem: &mut impl FnMut(String)) {
    if let Some(t) = p.total
        && t < shown as u64
    {
        problem(format!("total {t} is less than the {shown} rows shown"));
    }
    if let Some(m) = &p.more
        && m.command.is_empty()
    {
        problem("`more` without a command".into());
    }
}

fn lint_open(o: &Open, problem: &mut impl FnMut(String)) {
    let missing = match o.kind.as_str() {
        "file" => o.path.is_empty().then_some("`path`"),
        "login" => {
            if crate::settings::login_command(&o.id).is_none() {
                problem(format!("open login {:?} is not a CLI PDH knows", o.id));
            }
            None
        }
        "session" => o.id.is_empty().then_some("`id`"),
        "view" => (o.plugin.is_empty() || o.view.is_empty()).then_some("`plugin` and `view`"),
        "url" => {
            if o.safe_url().is_none() {
                problem(format!("open url {:?} is not http(s)", o.url));
            }
            None
        }
        "insert" | "copy" => o.text.is_empty().then_some("`text`"),
        other => {
            problem(format!(
                "open kind {other:?} is not one of file, session, view, url, insert, copy, login"
            ));
            None
        }
    };
    if let Some(m) = missing {
        problem(format!("open {} needs {m}", o.kind));
    }
}

/// `tree` drawn as plain text at `width` columns, with typed but not
/// submitted `values` (by [`Field::key`] for `view`).
pub fn text(
    tree: &Node,
    view: &str,
    width: u16,
    values: &HashMap<String, String>,
    local: &Local,
) -> String {
    let opts = view_text::Opts {
        width,
        field: None,
        own: false,
        selected: None,
        view,
        values: Some(values),
        terminal: None,
        local: Some(local),
    };
    view_text::plain(&view_text::tree(tree, &opts, &mut 0))
}

/// One scripted step (ADR 0042, decision 10).
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Click(String),
    Type { id: String, text: String },
    Toggle(String),
    Select { id: String, value: String },
    Submit(String),
    Expand(String),
    Tab { id: String, index: usize },
    Event { topic: String, payload: Value },
    Capture(String),
}

impl Step {
    /// Reads `{click: id}`, `{type: {id, text}}`, … ; `Err` names what is
    /// wrong with it.
    pub fn parse(v: &Value) -> Result<Step, String> {
        let s = |v: &Value| v.as_str().map(str::to_owned);
        let obj = v.as_object().ok_or("a step is an object")?;
        let (k, a) = obj
            .iter()
            .next()
            .filter(|_| obj.len() == 1)
            .ok_or("a step has exactly one key")?;
        let need = |what: &str| format!("{k} needs {what}");
        Ok(match k.as_str() {
            "click" => Step::Click(s(a).ok_or_else(|| need("an id"))?),
            "toggle" => Step::Toggle(s(a).ok_or_else(|| need("an id"))?),
            "submit" => Step::Submit(s(a).ok_or_else(|| need("an id"))?),
            "expand" => Step::Expand(s(a).ok_or_else(|| need("an id"))?),
            "capture" => Step::Capture(s(a).unwrap_or_default()),
            "type" => Step::Type {
                id: s(&a["id"]).ok_or_else(|| need("`id`"))?,
                text: s(&a["text"]).unwrap_or_default(),
            },
            "select" => Step::Select {
                id: s(&a["id"]).ok_or_else(|| need("`id`"))?,
                value: s(&a["value"]).ok_or_else(|| need("`value`"))?,
            },
            "tab" => Step::Tab {
                id: s(&a["id"]).ok_or_else(|| need("`id`"))?,
                index: a["index"].as_u64().unwrap_or(0) as usize,
            },
            "event" => Step::Event {
                topic: s(&a["topic"]).ok_or_else(|| need("`topic`"))?,
                payload: a.get("payload").cloned().unwrap_or(Value::Null),
            },
            other => return Err(format!("unknown step {other:?}")),
        })
    }
}

/// What the caller does for a step.
#[derive(Debug, Clone, PartialEq)]
pub enum Run {
    /// Nothing: the step changed client-side state only (or failed).
    Nothing,
    /// Call the plugin's command, then render again.
    Command { name: String, args: Value },
    /// Feed the event into the plugin, then render again.
    Event { topic: String, payload: Value },
    /// Record the view as it is now.
    Capture(String),
}

/// A step's report.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub run: Run,
    /// What happened besides (a `confirm` answered yes, an `open` that
    /// would have happened).
    pub notes: Vec<String>,
    /// The step matched no node, or the node can't take it.
    pub error: Option<String>,
    /// The `open` it would have performed.
    pub open: Option<String>,
}

impl Done {
    fn run(run: Run) -> Done {
        Done {
            run,
            notes: Vec::new(),
            error: None,
            open: None,
        }
    }

    fn error(e: String) -> Done {
        Done {
            error: Some(e),
            ..Done::run(Run::Nothing)
        }
    }

    /// The report as JSON (`{step, ok, command?, open?, notes?, error?}`).
    pub fn to_json(&self, step: &Value) -> Value {
        let mut v = json!({ "step": step, "ok": self.error.is_none() });
        match &self.run {
            Run::Command { name, args } => v["command"] = json!({ "name": name, "args": args }),
            Run::Event { topic, .. } => v["event"] = json!(topic),
            Run::Capture(label) => v["capture"] = json!(label),
            Run::Nothing => {}
        }
        if let Some(o) = &self.open {
            v["open"] = json!(o);
        }
        if !self.notes.is_empty() {
            v["notes"] = json!(self.notes);
        }
        if let Some(e) = &self.error {
            v["error"] = json!(e);
        }
        v
    }
}

/// Client-side state across a preview's steps.
#[derive(Debug, Default)]
pub struct Driver {
    /// Typed values by [`Field::key`].
    pub values: HashMap<String, String>,
    /// Open `details`, chosen tabs (ADR 0042, decision 4).
    pub local: Local,
}

/// A form found by a step: its node and the field the step names.
struct FormHit<'a> {
    node: &'a Node,
    fields: &'a [Field],
    submit: &'a str,
    submit_on: SubmitOn,
    field: Option<&'a Field>,
}

fn find_form<'a>(tree: &'a Node, id: &str) -> Option<FormHit<'a>> {
    let mut hit = None;
    tree.walk(&mut |n: &'a Node| {
        let n = n.drawable();
        if hit.is_some() {
            return;
        }
        let NodeKind::Form {
            fields,
            submit,
            submit_on,
            ..
        } = &n.kind
        else {
            return;
        };
        let field = fields.iter().find(|f| {
            (!f.id.is_empty() && f.id == id)
                || f.name == id
                || (!n.attrs.id.is_empty() && format!("{}.{}", n.attrs.id, f.name) == id)
        });
        if field.is_some() || (!n.attrs.id.is_empty() && n.attrs.id == id) {
            hit = Some(FormHit {
                node: n,
                fields,
                submit,
                submit_on: *submit_on,
                field,
            });
        }
    });
    hit
}

impl Driver {
    /// A field's current value: typed, else the tree's.
    pub fn value(&self, view: &str, f: &Field) -> String {
        self.values
            .get(&f.key(view))
            .cloned()
            .unwrap_or_else(|| f.value.clone())
    }

    /// Applies `step` to `tree` (the view `plugin/view` as last rendered)
    /// and says what to run.
    pub fn step(&mut self, view: &str, tree: &Node, step: &Step) -> Done {
        match step {
            Step::Capture(label) => Done::run(Run::Capture(label.clone())),
            Step::Event { topic, payload } => Done::run(Run::Event {
                topic: topic.clone(),
                payload: payload.clone(),
            }),
            Step::Click(id) => self.click(view, tree, id),
            Step::Submit(id) => match find_form(tree, id) {
                Some(hit) => self.submit(view, &hit),
                None => Done::error(format!("no form with id {id:?}")),
            },
            Step::Type { id, text } => match find_form(tree, id) {
                Some(FormHit { field: Some(f), .. }) => {
                    if matches!(f.kind, FieldKind::Toggle | FieldKind::Select) {
                        return Done::error(format!(
                            "field {id:?} is a {:?}; use toggle or select",
                            f.kind
                        ));
                    }
                    self.values.insert(f.key(view), text.clone());
                    Done::run(Run::Nothing)
                }
                _ => Done::error(format!("no form field {id:?}")),
            },
            Step::Toggle(id) => match find_form(tree, id) {
                Some(hit @ FormHit { field: Some(f), .. }) if f.kind == FieldKind::Toggle => {
                    let on = f.typed(&self.value(view, f)) == Value::Bool(true);
                    self.values
                        .insert(f.key(view), if on { "false" } else { "true" }.into());
                    self.changed(view, &hit)
                }
                Some(FormHit { field: Some(_), .. }) => {
                    Done::error(format!("field {id:?} is not a toggle"))
                }
                _ => Done::error(format!("no toggle field {id:?}")),
            },
            Step::Select { id, value } => match find_form(tree, id) {
                Some(hit @ FormHit { field: Some(f), .. }) if f.kind == FieldKind::Select => {
                    if !f.options.iter().any(|o| &o.value == value) {
                        return Done::error(format!("{value:?} is not an option of {id:?}"));
                    }
                    self.values.insert(f.key(view), value.clone());
                    self.changed(view, &hit)
                }
                Some(FormHit { field: Some(_), .. }) => {
                    Done::error(format!("field {id:?} is not a select"))
                }
                _ => Done::error(format!("no select field {id:?}")),
            },
            Step::Expand(id) => match tree.find(id) {
                Some(n) if matches!(n.kind, NodeKind::Details { .. }) => {
                    self.local
                        .apply(&LocalAction::Toggle(view_model::local_key(view, n)));
                    Done::run(Run::Nothing)
                }
                Some(_) => Done::error(format!("{id:?} is not a details")),
                None => Done::error(format!("no node with id {id:?}")),
            },
            Step::Tab { id, index } => match tree.find(id) {
                Some(
                    n @ Node {
                        kind: NodeKind::Tabs { tabs, .. },
                        ..
                    },
                ) => {
                    if *index >= tabs.len() {
                        return Done::error(format!("{id:?} has {} tabs", tabs.len()));
                    }
                    self.local
                        .apply(&LocalAction::Tab(view_model::local_key(view, n), *index));
                    Done::run(Run::Nothing)
                }
                Some(_) => Done::error(format!("{id:?} is not a tabs")),
                None => Done::error(format!("no node with id {id:?}")),
            },
        }
    }

    /// A toggle or select changed: forms with `submit_on: change` submit.
    fn changed(&self, view: &str, hit: &FormHit<'_>) -> Done {
        if hit.submit_on == SubmitOn::Change {
            self.submit(view, hit)
        } else {
            Done::run(Run::Nothing)
        }
    }

    fn submit(&self, view: &str, hit: &FormHit<'_>) -> Done {
        let n = hit.node;
        if n.attrs.disabled {
            return Done::error("the form is disabled".into());
        }
        let missing = view_model::missing_required(hit.fields, |f| self.value(view, f));
        if !missing.is_empty() {
            return Done::error(format!("required: {}", missing.join(", ")));
        }
        let mut done = Done::run(Run::Command {
            name: hit.submit.to_owned(),
            args: view_model::form_args(hit.fields, |f| self.value(view, f)),
        });
        if !n.attrs.confirm.is_empty() {
            done.notes
                .push(format!("confirmed {:?} (answered yes)", n.attrs.confirm));
        }
        done
    }

    fn click(&mut self, view: &str, tree: &Node, id: &str) -> Done {
        let (plugin, name) = view.split_once('/').unwrap_or(("", view));
        let actions = view_model::view_actions(plugin, name, tree);
        let Some(a) = actions.iter().find(|a| a.id == id).or_else(|| {
            // Toolbar items have no id of their own: `<toolbar id>.<label>`.
            actions
                .iter()
                .find(|a| !a.id.is_empty() && format!("{}.{}", a.id, a.label) == id)
        }) else {
            if let Some(hit) = find_form(tree, id).filter(|h| h.field.is_none()) {
                return self.submit(view, &hit);
            }
            return match tree.find(id) {
                Some(_) => Done::error(format!("node {id:?} has no action")),
                None => Done::error(format!("no node with id {id:?}")),
            };
        };
        if a.disabled {
            return Done::error(format!("{id:?} is disabled"));
        }
        if let Some(l) = &a.local {
            self.local.apply(l);
            return Done::run(Run::Nothing);
        }
        if !a.fields.is_empty()
            && let Some(hit) = find_form(tree, id)
        {
            return self.submit(view, &hit);
        }
        let mut done = Done::run(if a.command.is_empty() {
            Run::Nothing
        } else {
            Run::Command {
                name: a.command.clone(),
                args: a.args.clone(),
            }
        });
        if !a.confirm.is_empty() {
            done.notes
                .push(format!("confirmed {:?} (answered yes)", a.confirm));
        }
        if let Some(o) = &a.open {
            done.open = Some(format!("would {}", o.describe()));
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gallery() -> (String, Node) {
        let v: Value = serde_json::from_str(include_str!("../../../fixtures/views/gallery.json"))
            .expect("gallery");
        (
            format!(
                "{}/{}",
                v["plugin"].as_str().unwrap_or_default(),
                v["view"].as_str().unwrap_or_default()
            ),
            Node::parse(&v["tree"]),
        )
    }

    #[test]
    fn the_gallery_lints_to_its_one_deliberate_problem() {
        let (_, tree) = gallery();
        let problems = lint(&tree);
        assert_eq!(problems.len(), 1, "{problems:#?}");
        assert!(
            problems[0]
                .message
                .contains("\"sparkline\" has no `fallback`")
        );
    }

    #[test]
    fn a_broken_tree_lints() {
        let tree = Node::parse(&json!({ "type": "panel", "children": [
            { "type": "button", "label": "x", "id": "a" },
            { "type": "text", "text": "t", "id": "a", "confirm": "sure?" },
            { "type": "form", "submit": "", "fields": [
                { "name": "s", "kind": "select" }, { "name": "s" },
                { "name": "n", "kind": "number", "value": "abc" } ] },
            { "type": "button", "label": "y", "open": { "kind": "url", "url": "javascript:x" } },
            { "type": "table", "columns": ["a", "b"], "rows": [["1"]] },
            { "type": "gauge", "value": 1, "max": 0 } ] }));
        let msgs: Vec<String> = lint(&tree).into_iter().map(|p| p.message).collect();
        for want in [
            "neither `command` nor `open`",
            "duplicate id \"a\"",
            "`confirm` on a node that runs nothing",
            "without a `submit`",
            "select without `options`",
            "duplicate name",
            "not a number",
            "not http(s)",
            "row 0 has 1 cells",
            "`max` 0",
        ] {
            assert!(msgs.iter().any(|m| m.contains(want)), "{want}: {msgs:#?}");
        }
    }

    #[test]
    fn layout_and_collection_steps_drive_the_gallery() {
        let (view, tree) = gallery();
        let mut d = Driver::default();
        let step = |v: Value| Step::parse(&v).unwrap();
        let text = |d: &Driver| text(&tree, &view, 100, &d.values, &d.local);
        assert!(!text(&d).contains("hidden until opened"));
        assert!(text(&d).contains("the first tab"));
        let done = d.step(&view, &tree, &step(json!({ "expand": "details" })));
        assert_eq!(done.error, None);
        assert!(text(&d).contains("hidden until opened"));
        d.step(
            &view,
            &tree,
            &step(json!({ "tab": { "id": "tabs", "index": 1 } })),
        );
        assert!(text(&d).contains("the second tab") && !text(&d).contains("the first tab"));
        // Clicking a tab by `<id>.<n>` and the details by its id works too.
        d.step(&view, &tree, &step(json!({ "click": "tabs.0" })));
        assert!(text(&d).contains("the first tab"));
        d.step(&view, &tree, &step(json!({ "click": "details" })));
        assert!(!text(&d).contains("hidden until opened"));
        // Rows by key, paging, and an entry's ⋯ actions.
        let done = d.step(&view, &tree, &step(json!({ "click": "r1" })));
        assert!(
            matches!(&done.run, Run::Command { args, .. } if args["row"] == "r1"),
            "{done:?}"
        );
        let done = d.step(&view, &tree, &step(json!({ "click": "r2" })));
        assert_eq!(done.open.as_deref(), Some("would open session s2"));
        let done = d.step(&view, &tree, &step(json!({ "click": "runs.more" })));
        assert!(matches!(&done.run, Run::Command { args, .. } if args["which"] == "more"));
        let done = d.step(&view, &tree, &step(json!({ "click": "todo.Delete" })));
        assert_eq!(
            done.notes,
            ["confirmed \"Delete the todo?\" (answered yes)"]
        );
        let done = d.step(&view, &tree, &step(json!({ "expand": "tabs" })));
        assert_eq!(done.error.as_deref(), Some("\"tabs\" is not a details"));
    }

    #[test]
    fn the_text_render_numbers_actions_as_view_model_does() {
        let (view, tree) = gallery();
        let (plugin, name) = view.split_once('/').unwrap();
        let all = view_model::view_actions(plugin, name, &tree);
        for local in [Local::default(), {
            let mut l = Local::default();
            l.apply(&LocalAction::Toggle(view_model::local_key(
                &view,
                tree.find("details").unwrap(),
            )));
            l.sort(&view_model::local_key(&view, tree.find("runs").unwrap()), 1);
            l
        }] {
            for width in [60, 120] {
                let opts = view_text::Opts {
                    width,
                    view: &view,
                    local: Some(&local),
                    ..Default::default()
                };
                let mut n = 0;
                view_text::tree(&tree, &opts, &mut n);
                assert_eq!(n, all.len(), "width {width}");
            }
        }
    }

    #[test]
    fn actions_inside_closed_details_and_other_tabs_are_hidden() {
        let (view, tree) = gallery();
        let (plugin, name) = view.split_once('/').unwrap();
        let all = std::collections::BTreeMap::from([(
            (plugin.to_owned(), name.to_owned()),
            tree.clone(),
        )]);
        let hidden = |local: &Local| -> Vec<String> {
            view_model::actions_local(&all, Some(local))
                .into_iter()
                .filter(|a| a.hidden)
                .map(|a| a.label)
                .collect()
        };
        let mut local = Local::default();
        assert_eq!(hidden(&local), ["Inside", "In tab"]);
        local.apply(&LocalAction::Toggle(view_model::local_key(
            &view,
            tree.find("details").unwrap(),
        )));
        local.apply(&LocalAction::Tab(
            view_model::local_key(&view, tree.find("tabs").unwrap()),
            1,
        ));
        assert!(hidden(&local).is_empty());
    }

    #[test]
    fn steps_drive_the_gallery() {
        let (view, tree) = gallery();
        let mut d = Driver::default();
        let step = |v: Value| Step::parse(&v).unwrap();
        // Typing then submitting gives typed args.
        let done = d.step(&view, &tree, &step(json!({ "submit": "form" })));
        assert_eq!(done.error.as_deref(), Some("required: Name"));
        d.step(
            &view,
            &tree,
            &step(json!({ "type": { "id": "name", "text": "Ada" } })),
        );
        let done = d.step(&view, &tree, &step(json!({ "click": "form" })));
        let Run::Command { name, args } = done.run else {
            panic!("{done:?}")
        };
        assert_eq!(
            (name.as_str(), &args["name"], &args["count"]),
            ("echo", &json!("Ada"), &json!(3))
        );
        assert!(text(&tree, &view, 80, &d.values, &d.local).contains("Ada"));
        // A toggle in a submit_on: change form submits at once.
        let done = d.step(&view, &tree, &step(json!({ "toggle": "auto" })));
        assert!(
            matches!(&done.run, Run::Command { args, .. } if args["auto"] == true),
            "{done:?}"
        );
        // confirm is answered yes; open is recorded, not performed.
        let done = d.step(&view, &tree, &step(json!({ "click": "delete" })));
        assert!(matches!(&done.run, Run::Command { name, .. } if name == "echo"));
        assert_eq!(done.notes, ["confirmed \"Delete it?\" (answered yes)"]);
        let done = d.step(&view, &tree, &step(json!({ "click": "open-file" })));
        assert_eq!(done.run, Run::Nothing);
        assert_eq!(done.open.as_deref(), Some("would open file README.md:3"));
        // Disabled and missing ids are reported.
        let done = d.step(&view, &tree, &step(json!({ "click": "disabled" })));
        assert!(done.error.is_some_and(|e| e.contains("disabled")));
        let done = d.step(&view, &tree, &step(json!({ "click": "nope" })));
        assert_eq!(done.error.as_deref(), Some("no node with id \"nope\""));
        assert!(Step::parse(&json!({ "fly": 1 })).is_err());
    }
}
