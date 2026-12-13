//! The declarative view tree UI plugins return (docs/adr/0007-view-tree.md,
//! 0042).
//!
//! Plugins produce JSON; [`Node::parse`] reads it leniently: a missing field
//! takes its default, and a node type this version doesn't know becomes
//! [`NodeKind::Unsupported`] (rendered as its `fallback`, else a placeholder)
//! instead of failing the whole tree. Every client renders the same `Node`s
//! natively.
//!
//! A [`Node`] is its [`NodeKind`] plus [`Attrs`] any node may carry (ADR
//! 0042: `id`, `tone`, `tooltip`, `disabled`, `confirm`, `fallback`). On the
//! wire both are one flat object: `{"type": "button", "id": "merge", ...}`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// One node of a view tree: what it is, plus the attributes every node may
/// carry.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    pub attrs: Attrs,
    pub kind: NodeKind,
}

/// Attributes any node may carry (ADR 0042, decision 1). All optional.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Attrs {
    /// Stable identity within the view: keys client state and addresses
    /// preview steps (and, later, patches).
    pub id: String,
    /// `primary`, `ok`, `warn`, `error`, `danger`, `quiet`, a timeline tone
    /// or empty. Clients ignore tones they don't know.
    pub tone: String,
    /// Hover text (GUI); the TUI shows it on the status line when selected.
    pub tooltip: String,
    /// The node's actions are drawn but don't fire.
    pub disabled: bool,
    /// On anything with an action: asked (yes/no) before it runs.
    pub confirm: String,
    /// What a client that doesn't know this node's kind draws instead.
    pub fallback: Option<Box<Node>>,
    /// An icon from [`ICONS`] drawn before the label of a button, entry,
    /// stat or panel title (ADR 0042, decision 6).
    pub icon: String,
}

impl Attrs {
    fn parse(value: &Value) -> Attrs {
        let str_of = |k: &str| cell(&value[k]);
        Attrs {
            id: str_of("id"),
            tone: str_of("tone"),
            tooltip: str_of("tooltip"),
            disabled: truthy(&value["disabled"]),
            confirm: str_of("confirm"),
            icon: str_of("icon"),
            fallback: value
                .get("fallback")
                .filter(|f| !f.is_null())
                .map(|f| Box::new(Node::parse(f))),
        }
    }

    fn write(&self, m: &mut Map<String, Value>) {
        for (k, v) in [
            ("id", &self.id),
            ("tone", &self.tone),
            ("tooltip", &self.tooltip),
            ("confirm", &self.confirm),
            ("icon", &self.icon),
        ] {
            if !v.is_empty() {
                m.insert(k.into(), Value::String(v.clone()));
            }
        }
        if self.disabled {
            m.insert("disabled".into(), Value::Bool(true));
        }
        if let Some(f) = &self.fallback {
            m.insert("fallback".into(), node_json(f));
        }
    }
}

impl From<NodeKind> for Node {
    fn from(kind: NodeKind) -> Node {
        Node {
            attrs: Attrs::default(),
            kind,
        }
    }
}

impl Node {
    /// A node with no attributes.
    pub fn new(kind: NodeKind) -> Node {
        kind.into()
    }

    /// The same node with `id` set.
    pub fn with_id(mut self, id: impl Into<String>) -> Node {
        self.attrs.id = id.into();
        self
    }

    /// The same node with `tone` set.
    pub fn with_tone(mut self, tone: impl Into<String>) -> Node {
        self.attrs.tone = tone.into();
        self
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        node_json(self).serialize(s)
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Node, D::Error> {
        Ok(Node::parse(&Value::deserialize(d)?))
    }
}

fn node_json(n: &Node) -> Value {
    let mut v = serde_json::to_value(&n.kind).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut v {
        n.attrs.write(m);
    }
    v
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeKind {
    Panel {
        #[serde(default)]
        title: String,
        #[serde(default)]
        children: Vec<Node>,
    },
    Text {
        text: String,
    },
    /// CommonMark; clients may render it as plain wrapped text.
    Markdown {
        text: String,
    },
    Stat {
        label: String,
        value: String,
    },
    List {
        items: Vec<Node>,
        #[serde(flatten)]
        paging: Paging,
    },
    /// Rows are arrays of cells or objects `{key, cells, command, args,
    /// open, tone}` (ADR 0042); a cell is a string or a node. `sortable`
    /// lets the client sort by any column.
    Table {
        columns: Vec<String>,
        rows: Vec<Row>,
        #[serde(default, skip_serializing_if = "is_false")]
        sortable: bool,
        #[serde(flatten)]
        paging: Paging,
    },
    /// Children left to right (ADR 0042); clients stack them when they
    /// don't fit. `align`: start, center, end or between.
    Row {
        #[serde(default)]
        children: Vec<Node>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        align: String,
        #[serde(default, skip_serializing_if = "is_false")]
        wrap: bool,
    },
    /// Side-by-side columns sized by `weights` (default equal); they stack
    /// under a width threshold.
    Columns {
        #[serde(default)]
        children: Vec<Node>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        weights: Vec<u32>,
    },
    /// A collapsible section; `open` is its first state, then the client
    /// keeps it by the node's `id`.
    Details {
        #[serde(default)]
        summary: String,
        #[serde(default, skip_serializing_if = "is_false")]
        open: bool,
        #[serde(default)]
        children: Vec<Node>,
    },
    /// Tabs; the client keeps the choice by the node's `id`, starting at
    /// `selected`.
    Tabs {
        #[serde(default)]
        tabs: Vec<Tab>,
        #[serde(default, skip_serializing_if = "is_zero")]
        selected: usize,
    },
    /// A unified diff (ADR 0042). With `path`, its file; each hunk gets
    /// `hunk_actions`, whose command receives `{path, hunk, header}`.
    Diff {
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        path: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hunk_actions: Vec<HunkAction>,
    },
    /// Source code, highlighted for `lang` (ADR 0042). With `path`, a line
    /// opens the file there (`start_line` is the first line's number).
    Code {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        lang: String,
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        path: String,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        start_line: u32,
    },
    /// A small chart (ADR 0042): bars, lines or a sparkline.
    Chart {
        #[serde(default)]
        kind: ChartKind,
        #[serde(default)]
        series: Vec<Series>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        x_label: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        y_label: String,
        #[serde(default, skip_serializing_if = "is_false")]
        stacked: bool,
    },
    /// An icon from [`ICONS`] on its own.
    Icon {
        name: String,
    },
    /// A terminal stream: `stream` names it; `text` is its output so far.
    Terminal {
        stream: String,
        #[serde(default)]
        text: String,
    },
    /// Runs `command` with `args`, and/or asks the client to `open`
    /// something (ADR 0042). The node's `tone`: `primary` (the main action),
    /// `danger`, `quiet` (navigation) or empty.
    Button {
        label: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        command: String,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        args: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open: Option<Open>,
    },
    Form {
        #[serde(default)]
        fields: Vec<Field>,
        /// Command run with `{field name: value}` as its args.
        submit: String,
        #[serde(default = "submit_label")]
        submit_label: String,
        /// `change`: a toggle or select submits as soon as it changes.
        #[serde(default, skip_serializing_if = "SubmitOn::is_button")]
        submit_on: SubmitOn,
    },
    /// Horizontal lanes of spans on one time axis (docs/adr/0017): spans
    /// are placed proportionally to `total_ms`.
    Timeline {
        #[serde(default)]
        lanes: Vec<TimelineLane>,
        #[serde(default)]
        total_ms: u64,
    },
    /// One row of a log-like list: a colored `tag` badge (the node's
    /// `tone`), one line of `text`, an optional `detail` shown when the row
    /// is expanded, a nesting `indent` (0..=3), a gutter `marker` and
    /// right-aligned `meta`. With a `command` or `open` the row is an
    /// action (ADR 0042).
    Entry {
        #[serde(default)]
        tag: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        detail: String,
        #[serde(default)]
        indent: u8,
        #[serde(default)]
        marker: String,
        #[serde(default)]
        meta: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        command: String,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        args: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open: Option<Open>,
        /// More actions, drawn as a ⋯ menu (ADR 0042).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        actions: Vec<EntryAction>,
    },
    /// A row of toggle chips; each runs a command like a button.
    Toolbar {
        #[serde(default)]
        items: Vec<ToolbarItem>,
    },
    /// A row of colored status badges (✓ build, approve, …); `tone` names
    /// the color: ok, warn, error, or the timeline tones.
    Badges {
        #[serde(default)]
        items: Vec<Badge>,
    },
    /// A meter (ADR 0035): `value` of `max`, the node's `tone` (ok, warn,
    /// error), a short `label` and a longer `detail` (tooltip or second
    /// line). Clients draw a bar; in the `prompt` region the GUI draws a
    /// ring.
    Gauge {
        #[serde(default)]
        value: u64,
        #[serde(default)]
        max: u64,
        #[serde(default)]
        label: String,
        #[serde(default)]
        detail: String,
    },
    /// A region that scrolls on its own (docs/adr/0033): in a view's
    /// top-level panel, the nodes before it stay fixed above it. The node's
    /// `id` keys its scroll position; `follow` is `end` (stay at the bottom
    /// as rows are added, until the user scrolls up) or `none`. Clients
    /// without scroll regions draw its children inline.
    Scroll {
        #[serde(default)]
        follow: Follow,
        #[serde(default)]
        children: Vec<Node>,
        #[serde(flatten)]
        paging: Paging,
    },
    /// A node type this client doesn't know.
    Unsupported {
        kind: String,
    },
}

impl Default for NodeKind {
    fn default() -> Self {
        NodeKind::Text {
            text: String::new(),
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Paging on a `table`, `list` or `scroll` (ADR 0042): `total` rows in
/// all, and the command that renders `more`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Paging {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<More>,
}

impl Paging {
    fn parse(v: &Value) -> Paging {
        Paging {
            total: v["total"].as_u64(),
            more: v["more"]
                .as_object()
                .filter(|m| m.get("command").and_then(Value::as_str).is_some())
                .map(|m| More {
                    command: cell(&m["command"]),
                    args: m.get("args").cloned().unwrap_or(Value::Null),
                    label: m.get("label").map(cell).unwrap_or_default(),
                }),
        }
    }

    /// How many rows are not shown, when `total` says.
    pub fn hidden(&self, shown: usize) -> Option<u64> {
        self.total
            .map(|t| t.saturating_sub(shown as u64))
            .filter(|n| *n > 0)
    }
}

/// The command a "more" control runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct More {
    pub command: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub args: Value,
    /// Default: "N more" (or "More").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

/// A table row (ADR 0042): its cells and, when it is an action, what it
/// runs. `key` identifies it (a preview's `click`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Row {
    pub key: String,
    pub cells: Vec<Cell>,
    pub command: String,
    pub args: Value,
    pub open: Option<Open>,
    pub tone: String,
}

impl Row {
    /// A row of plain strings.
    pub fn plain(cells: impl IntoIterator<Item = impl Into<String>>) -> Row {
        Row {
            cells: cells.into_iter().map(|c| Cell::Text(c.into())).collect(),
            ..Row::default()
        }
    }

    pub fn is_action(&self) -> bool {
        !self.command.is_empty() || self.open.is_some()
    }

    fn parse(v: &Value) -> Row {
        let cells = |a: &Value| -> Vec<Cell> {
            a.as_array()
                .map(|c| c.iter().map(Cell::parse).collect())
                .unwrap_or_default()
        };
        if v.is_array() {
            return Row {
                cells: cells(v),
                ..Row::default()
            };
        }
        Row {
            key: cell(&v["key"]),
            cells: cells(&v["cells"]),
            command: cell(&v["command"]),
            args: v.get("args").cloned().unwrap_or(Value::Null),
            open: Open::parse(&v["open"]),
            tone: cell(&v["tone"]),
        }
    }
}

impl Serialize for Row {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.key.is_empty() && !self.is_action() && self.tone.is_empty() {
            return self.cells.serialize(s);
        }
        let mut m = serde_json::Map::new();
        if !self.key.is_empty() {
            m.insert("key".into(), Value::String(self.key.clone()));
        }
        m.insert(
            "cells".into(),
            serde_json::to_value(&self.cells).unwrap_or(Value::Null),
        );
        if !self.command.is_empty() {
            m.insert("command".into(), Value::String(self.command.clone()));
        }
        if !self.args.is_null() {
            m.insert("args".into(), self.args.clone());
        }
        if let Some(o) = &self.open {
            m.insert(
                "open".into(),
                serde_json::to_value(o).unwrap_or(Value::Null),
            );
        }
        if !self.tone.is_empty() {
            m.insert("tone".into(), Value::String(self.tone.clone()));
        }
        Value::Object(m).serialize(s)
    }
}

/// A table cell: text, or a node (badges, a gauge, a button, toned text).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Cell {
    Text(String),
    Node(Box<Node>),
}

impl Default for Cell {
    fn default() -> Self {
        Cell::Text(String::new())
    }
}

impl Cell {
    fn parse(v: &Value) -> Cell {
        if v.is_object() {
            Cell::Node(Box::new(Node::parse(v)))
        } else {
            Cell::Text(cell(v))
        }
    }

    /// The cell as plain text (a node's label or text), for sorting and
    /// text renders.
    pub fn text(&self) -> String {
        match self {
            Cell::Text(t) => t.clone(),
            Cell::Node(n) => n.drawable().plain_text(),
        }
    }
}

/// One tab of a `tabs` node.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Tab {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub badge: String,
    /// An icon from [`ICONS`] before the label.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    #[serde(default)]
    pub children: Vec<Node>,
}

/// One action offered on each hunk of a [`NodeKind::Diff`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct HunkAction {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tone: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub confirm: String,
}

/// One hunk of a unified diff: its index, `@@` header and lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Hunk<'a> {
    pub index: usize,
    pub header: &'a str,
    pub lines: Vec<&'a str>,
}

/// The lines before the first hunk (file headers), then each hunk.
pub fn diff_hunks(text: &str) -> (Vec<&str>, Vec<Hunk<'_>>) {
    let mut head = Vec::new();
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    for line in text.lines() {
        if line.starts_with("@@") {
            hunks.push(Hunk {
                index: hunks.len(),
                header: line,
                lines: Vec::new(),
            });
        } else if let Some(h) = hunks.last_mut() {
            h.lines.push(line);
        } else {
            head.push(line);
        }
    }
    (head, hunks)
}

/// What a [`NodeKind::Chart`] draws.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartKind {
    #[default]
    Bar,
    Line,
    Sparkline,
}

/// One series of a chart.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Series {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tone: String,
    pub points: Vec<Point>,
}

/// One point: `[x, y]` on the wire; `x` may be a label (`["Mon", 3]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Point {
    /// The x label as given (a number's text, or a string).
    pub x: String,
    pub y: f64,
}

impl Point {
    fn parse(v: &Value) -> Option<Point> {
        let a = v.as_array()?;
        let x = match a.first()? {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        let y = a.get(1)?.as_f64()?;
        y.is_finite().then_some(Point { x, y })
    }
}

impl Serialize for Point {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let x = match self.x.parse::<f64>() {
            Ok(n) if n.is_finite() => serde_json::json!(n),
            _ => Value::String(self.x.clone()),
        };
        serde_json::json!([x, self.y]).serialize(s)
    }
}

/// The icons a view may name (ADR 0042, decision 6): name and the glyph
/// clients draw. Unknown names draw nothing.
pub const ICONS: &[(&str, &str)] = &[
    ("check", "✓"),
    ("x", "✗"),
    ("warn", "⚠"),
    ("info", "ℹ"),
    ("error", "⛔"),
    ("play", "▶"),
    ("pause", "⏸"),
    ("stop", "■"),
    ("file", "🗎"),
    ("folder", "🗀"),
    ("session", "◆"),
    ("branch", "⑂"),
    ("merge", "⤵"),
    ("clock", "⏱"),
    ("gear", "⚙"),
    ("search", "⌕"),
    ("link", "↗"),
    ("plus", "+"),
    ("minus", "−"),
    ("star", "★"),
    ("bolt", "⚡"),
    ("bug", "🐞"),
    ("chart", "▤"),
    ("task", "☑"),
    ("archive", "⊟"),
    ("dot", "•"),
];

/// The glyph for an icon name, or "" for an unknown one.
pub fn icon(name: &str) -> &'static str {
    ICONS
        .iter()
        .find(|(n, _)| *n == name)
        .map_or("", |(_, g)| g)
}

/// One action in an entry's ⋯ menu.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct EntryAction {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub args: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<Open>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tone: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub confirm: String,
}

/// Sorts `rows` by column `col` (numbers numerically, then text), for a
/// `sortable` table; returns the rows' original indexes in the new order.
pub fn sort_rows(rows: &[Row], col: usize, descending: bool) -> Vec<usize> {
    let key = |r: &Row| r.cells.get(col).map(Cell::text).unwrap_or_default();
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| {
        let (x, y) = (key(&rows[a]), key(&rows[b]));
        let num = |s: &str| {
            s.trim()
                .trim_start_matches('$')
                .replace(',', "")
                .parse::<f64>()
                .ok()
        };
        let o = match (num(&x), num(&y)) {
            (Some(p), Some(q)) => p.partial_cmp(&q).unwrap_or(std::cmp::Ordering::Equal),
            _ => x.to_lowercase().cmp(&y.to_lowercase()),
        };
        if descending { o.reverse() } else { o }
    });
    order
}

/// When a form submits (ADR 0042).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitOn {
    /// When its submit button is pressed.
    #[default]
    Button,
    /// As soon as a toggle or select changes (settings rows).
    Change,
}

impl SubmitOn {
    fn is_button(&self) -> bool {
        *self == SubmitOn::Button
    }
}

/// Something a view asks the client to do (ADR 0042, decision 3): open a
/// file, session or view, a URL, fill the composer, copy text, or run an
/// agent CLI's sign-in (PDH's own command for it, by name). Plugins
/// only ask; the client decides, and ignores kinds it doesn't know.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Open {
    /// `file`, `session`, `view`, `url`, `insert`, `copy` or `login`.
    pub kind: String,
    /// `file`: relative paths resolve against the session's workspace.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// `session`: its id. `login`: the CLI (`claude`, `codex`, `devin`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// `view`: the plugin and view to focus.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plugin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub view: String,
    /// `url`: http or https only.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// `insert` and `copy`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
}

impl Open {
    fn parse(v: &Value) -> Option<Open> {
        if !v.is_object() {
            return None;
        }
        Some(Open {
            kind: cell(&v["kind"]),
            path: cell(&v["path"]),
            line: v.get("line").filter(|l| !l.is_null()).map(ms),
            id: cell(&v["id"]),
            plugin: cell(&v["plugin"]),
            view: cell(&v["view"]),
            url: cell(&v["url"]),
            text: cell(&v["text"]),
        })
    }

    /// A short description, for previews and tooltips ("open file
    /// src/lib.rs:12").
    pub fn describe(&self) -> String {
        match self.kind.as_str() {
            "file" => match self.line {
                Some(l) => format!("open file {}:{l}", self.path),
                None => format!("open file {}", self.path),
            },
            "session" => format!("open session {}", self.id),
            "view" => format!("open view {}/{}", self.plugin, self.view),
            "url" => format!("open {}", self.url),
            "insert" => format!("insert into the composer: {}", self.text),
            "copy" => format!("copy: {}", self.text),
            "login" => format!("log in to {}", self.id),
            other => format!("unknown open kind {other:?}"),
        }
    }

    /// A URL clients may open: http or https only.
    pub fn safe_url(&self) -> Option<&str> {
        let u = self.url.trim();
        (u.starts_with("https://") || u.starts_with("http://")).then_some(u)
    }
}

/// How a [`NodeKind::Scroll`] moves as children are added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Follow {
    /// Keep the newest (last) child in view until the user scrolls up.
    End,
    #[default]
    None,
}

/// A form field (ADR 0042, decision 2). `value` is always text on the
/// wire; [`Field::typed`] gives what a submit sends for its kind.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub value: String,
    #[serde(default, skip_serializing_if = "FieldKind::is_text")]
    pub kind: FieldKind,
    /// For `select`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<SelectOption>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    /// A line under the field.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    /// Submit is disabled until it has a value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// Shown under the field in the error tone; set by the plugin's next
    /// render after a submit it rejected.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Keys the client's input state (else `view/name`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// The value is a key for the keychain, saved under this env name (ADR
    /// 0045). The client sends it with `settings.credential` and leaves the
    /// field out of the form's values. Only PDH's own pages (the global
    /// host's) may have one; elsewhere it can't be filled in.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credential: String,
    /// For `number`: what − and + (←/→ in the TUI) add, 1 when unset, and
    /// where they stop. What is typed is the plugin's to check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

/// What kind of input a [`Field`] is. Unknown kinds are `text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    #[default]
    Text,
    Multiline,
    Number,
    Toggle,
    Select,
    /// Drawn masked. Plugins should never render a secret's value back.
    Secret,
    Path,
}

impl FieldKind {
    fn is_text(&self) -> bool {
        *self == FieldKind::Text
    }

    pub fn parse(s: &str) -> FieldKind {
        match s {
            "multiline" => FieldKind::Multiline,
            "number" => FieldKind::Number,
            "toggle" => FieldKind::Toggle,
            "select" => FieldKind::Select,
            "secret" => FieldKind::Secret,
            "path" => FieldKind::Path,
            _ => FieldKind::Text,
        }
    }
}

/// One choice of a `select` field.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SelectOption {
    pub value: String,
    #[serde(default)]
    pub label: String,
}

impl Field {
    fn parse(v: &Value) -> Field {
        Field {
            name: cell(&v["name"]),
            label: cell(&v["label"]),
            value: cell(&v["value"]),
            kind: FieldKind::parse(v["kind"].as_str().unwrap_or("")),
            options: v["options"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|o| match o {
                            Value::Object(_) => SelectOption {
                                value: cell(&o["value"]),
                                label: cell(&o["label"]),
                            },
                            other => SelectOption {
                                value: cell(other),
                                label: String::new(),
                            },
                        })
                        .collect()
                })
                .unwrap_or_default(),
            placeholder: cell(&v["placeholder"]),
            help: cell(&v["help"]),
            required: truthy(&v["required"]),
            error: cell(&v["error"]),
            id: cell(&v["id"]),
            credential: cell(&v["credential"]),
            step: v["step"].as_f64(),
            min: v["min"].as_f64(),
            max: v["max"].as_f64(),
        }
    }

    /// What a submit sends for `raw` (the field's current text): a bool for
    /// a toggle, a number for a number (text when it doesn't parse), text
    /// otherwise.
    pub fn typed(&self, raw: &str) -> Value {
        match self.kind {
            FieldKind::Toggle => Value::Bool(matches!(raw.trim(), "true" | "on" | "1" | "yes")),
            FieldKind::Number => {
                let t = raw.trim();
                t.parse::<i64>()
                    .map(Value::from)
                    .or_else(|_| t.parse::<f64>().map(Value::from))
                    .unwrap_or_else(|_| Value::String(raw.to_owned()))
            }
            _ => Value::String(raw.to_owned()),
        }
    }

    /// A number field's text one step up or down from `raw`. An empty one
    /// goes from the number its placeholder shows (the default), if any.
    pub fn stepped(&self, raw: &str, up: bool) -> String {
        let number = |s: &str| {
            let digits: String = s
                .trim()
                .chars()
                .filter(|c| !matches!(c, '_' | ','))
                .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '-'))
                .collect();
            digits.parse::<f64>().ok()
        };
        let by = self.step.filter(|s| *s > 0.0).unwrap_or(1.0);
        let from = number(raw).or_else(|| number(&self.placeholder));
        let next = match from {
            Some(n) if up => n + by,
            Some(n) => n - by,
            // Nothing to count down from.
            None if !up => return raw.to_owned(),
            None => by,
        };
        let next = next
            .max(self.min.unwrap_or(f64::MIN))
            .min(self.max.unwrap_or(f64::MAX));
        // 0.1 + 0.2 is 0.3 here.
        ((next * 1e6).round() / 1e6).to_string()
    }

    /// A select option's label, or its value.
    pub fn option_label(o: &SelectOption) -> &str {
        if o.label.is_empty() {
            &o.value
        } else {
            &o.label
        }
    }

    /// The key a client keeps this field's input under.
    pub fn key(&self, view: &str) -> String {
        if self.id.is_empty() {
            format!("{view}/{}", self.name)
        } else {
            format!("{view}#{}", self.id)
        }
    }
}

/// One lane of a [`NodeKind::Timeline`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TimelineLane {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub spans: Vec<TimelineSpan>,
}

/// A span on a lane, in ms from the timeline's start. `tone` names a color
/// (user, context, model, tool, subagent, error; clients dim unknown ones).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TimelineSpan {
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub end_ms: u64,
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub label: String,
}

/// A badge of a [`NodeKind::Badges`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Badge {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub tone: String,
}

/// A chip of a [`NodeKind::Toolbar`]; `on` highlights it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolbarItem {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub on: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<Open>,
}

fn submit_label() -> String {
    "Submit".into()
}

impl Node {
    /// Reads a plugin's tree. Never fails: bad nodes become `Unsupported`
    /// (or `Text` for bare strings in lists).
    pub fn parse(value: &Value) -> Node {
        if let Some(s) = value.as_str() {
            return NodeKind::Text { text: s.to_owned() }.into();
        }
        Node {
            attrs: Attrs::parse(value),
            kind: NodeKind::parse(value),
        }
    }

    /// Buttons (and toolbar chips, and entries with an action) in render
    /// order (for keyboard selection): label, command, args.
    pub fn buttons(&self) -> Vec<(&str, &str, &Value)> {
        let mut out = Vec::new();
        self.walk(&mut |n| match &n.kind {
            NodeKind::Button {
                label,
                command,
                args,
                ..
            } => out.push((label.as_str(), command.as_str(), args)),
            NodeKind::Toolbar { items } => out.extend(
                items
                    .iter()
                    .map(|i| (i.label.as_str(), i.command.as_str(), &i.args)),
            ),
            NodeKind::Entry {
                text,
                command,
                args,
                open,
                ..
            } if !command.is_empty() || open.is_some() => {
                out.push((text.as_str(), command.as_str(), args))
            }
            _ => {}
        });
        out
    }

    /// Visits this node and its descendants, depth-first in draw order.
    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Node)) {
        f(self);
        match &self.kind {
            NodeKind::Panel { children, .. }
            | NodeKind::Scroll { children, .. }
            | NodeKind::Row { children, .. }
            | NodeKind::Columns { children, .. }
            | NodeKind::Details { children, .. } => children.iter().for_each(|c| c.walk(f)),
            NodeKind::List { items, .. } => items.iter().for_each(|c| c.walk(f)),
            NodeKind::Tabs { tabs, .. } => tabs
                .iter()
                .flat_map(|t| &t.children)
                .for_each(|c| c.walk(f)),
            NodeKind::Table { rows, .. } => rows.iter().flat_map(|r| &r.cells).for_each(|c| {
                if let Cell::Node(n) = c {
                    n.walk(f)
                }
            }),
            _ => {}
        }
    }

    /// The node's own words (a label, text, value), for cells and sorting.
    pub fn plain_text(&self) -> String {
        match &self.kind {
            NodeKind::Text { text } | NodeKind::Markdown { text } => text.clone(),
            NodeKind::Stat { label, value } => format!("{label} {value}"),
            NodeKind::Button { label, .. } => label.clone(),
            NodeKind::Gauge {
                value, max, label, ..
            } => {
                if label.is_empty() {
                    format!("{value}/{max}")
                } else {
                    label.clone()
                }
            }
            NodeKind::Badges { items } => items
                .iter()
                .map(|b| b.label.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            NodeKind::Entry { text, .. } => text.clone(),
            _ => String::new(),
        }
    }

    /// The first node with this `id`, if any.
    pub fn find(&self, id: &str) -> Option<&Node> {
        let mut found = None;
        self.walk(&mut |n| {
            if found.is_none() && !id.is_empty() && n.attrs.id == id {
                found = Some(n);
            }
        });
        found
    }

    /// The node to draw for a client that doesn't know `kind`: its
    /// `fallback` when it is `Unsupported` and has one, else itself.
    pub fn drawable(&self) -> &Node {
        match (&self.kind, &self.attrs.fallback) {
            (NodeKind::Unsupported { .. }, Some(f)) => f.drawable(),
            _ => self,
        }
    }
}

impl NodeKind {
    fn parse(value: &Value) -> NodeKind {
        let str_of = |k: &str| cell(&value[k]);
        let children = |k: &str| -> Vec<Node> {
            value[k]
                .as_array()
                .map(|a| a.iter().map(Node::parse).collect())
                .unwrap_or_default()
        };
        let args = || value.get("args").cloned().unwrap_or(Value::Null);
        match value["type"].as_str().unwrap_or("") {
            "panel" => NodeKind::Panel {
                title: str_of("title"),
                children: children("children"),
            },
            "text" => NodeKind::Text {
                text: str_of("text"),
            },
            "markdown" => NodeKind::Markdown {
                text: str_of("text"),
            },
            "stat" => NodeKind::Stat {
                label: str_of("label"),
                value: str_of("value"),
            },
            "list" => NodeKind::List {
                items: children("items"),
                paging: Paging::parse(value),
            },
            "table" => NodeKind::Table {
                columns: value["columns"]
                    .as_array()
                    .map(|a| a.iter().map(cell).collect())
                    .unwrap_or_default(),
                rows: value["rows"]
                    .as_array()
                    .map(|rows| rows.iter().map(Row::parse).collect())
                    .unwrap_or_default(),
                sortable: truthy(&value["sortable"]),
                paging: Paging::parse(value),
            },
            "row" => NodeKind::Row {
                children: children("children"),
                align: str_of("align"),
                wrap: truthy(&value["wrap"]),
            },
            "columns" => NodeKind::Columns {
                children: children("children"),
                weights: value["weights"]
                    .as_array()
                    .map(|a| a.iter().map(|w| ms(w).min(100) as u32).collect())
                    .unwrap_or_default(),
            },
            "details" => NodeKind::Details {
                summary: str_of("summary"),
                open: truthy(&value["open"]),
                children: children("children"),
            },
            "tabs" => NodeKind::Tabs {
                tabs: value["tabs"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|t| Tab {
                                label: cell(&t["label"]),
                                badge: cell(&t["badge"]),
                                icon: cell(&t["icon"]),
                                children: t["children"]
                                    .as_array()
                                    .map(|c| c.iter().map(Node::parse).collect())
                                    .unwrap_or_default(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                selected: ms(&value["selected"]) as usize,
            },
            "diff" => NodeKind::Diff {
                text: str_of("text"),
                path: str_of("path"),
                hunk_actions: value["hunk_actions"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|x| HunkAction {
                                label: cell(&x["label"]),
                                command: cell(&x["command"]),
                                tone: cell(&x["tone"]),
                                confirm: cell(&x["confirm"]),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "code" => NodeKind::Code {
                lang: str_of("lang"),
                text: str_of("text"),
                path: str_of("path"),
                start_line: ms(&value["start_line"]).min(u32::MAX as u64) as u32,
            },
            "chart" => NodeKind::Chart {
                kind: match value["kind"].as_str() {
                    Some("line") => ChartKind::Line,
                    Some("sparkline") => ChartKind::Sparkline,
                    _ => ChartKind::Bar,
                },
                series: value["series"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|x| Series {
                                label: cell(&x["label"]),
                                tone: cell(&x["tone"]),
                                points: x["points"]
                                    .as_array()
                                    .map(|p| p.iter().filter_map(Point::parse).collect())
                                    .unwrap_or_default(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                x_label: str_of("x_label"),
                y_label: str_of("y_label"),
                stacked: truthy(&value["stacked"]),
            },
            "icon" => NodeKind::Icon {
                name: str_of("name"),
            },
            "terminal" => NodeKind::Terminal {
                stream: str_of("stream"),
                text: str_of("text"),
            },
            "button" => NodeKind::Button {
                label: str_of("label"),
                command: str_of("command"),
                args: args(),
                open: Open::parse(&value["open"]),
            },
            "form" => NodeKind::Form {
                fields: value["fields"]
                    .as_array()
                    .map(|a| a.iter().map(Field::parse).collect())
                    .unwrap_or_default(),
                submit: str_of("submit"),
                submit_label: value["submit_label"]
                    .as_str()
                    .map_or_else(submit_label, str::to_owned),
                submit_on: match value["submit_on"].as_str() {
                    Some("change") => SubmitOn::Change,
                    _ => SubmitOn::Button,
                },
            },
            "timeline" => NodeKind::Timeline {
                lanes: value["lanes"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|l| TimelineLane {
                                label: cell(&l["label"]),
                                spans: l["spans"]
                                    .as_array()
                                    .map(|s| {
                                        s.iter()
                                            .map(|s| TimelineSpan {
                                                start_ms: ms(&s["start_ms"]),
                                                end_ms: ms(&s["end_ms"]),
                                                tone: cell(&s["tone"]),
                                                label: cell(&s["label"]),
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                total_ms: ms(&value["total_ms"]),
            },
            "entry" => NodeKind::Entry {
                tag: str_of("tag"),
                text: str_of("text"),
                detail: str_of("detail"),
                indent: ms(&value["indent"]).min(3) as u8,
                marker: str_of("marker"),
                meta: str_of("meta"),
                command: str_of("command"),
                args: args(),
                open: Open::parse(&value["open"]),
                actions: value["actions"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|x| EntryAction {
                                label: cell(&x["label"]),
                                command: cell(&x["command"]),
                                args: x.get("args").cloned().unwrap_or(Value::Null),
                                open: Open::parse(&x["open"]),
                                tone: cell(&x["tone"]),
                                confirm: cell(&x["confirm"]),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "badges" => NodeKind::Badges {
                items: value["items"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|i| Badge {
                                label: cell(&i["label"]),
                                tone: cell(&i["tone"]),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "gauge" => NodeKind::Gauge {
                value: ms(&value["value"]),
                max: ms(&value["max"]),
                label: str_of("label"),
                detail: str_of("detail"),
            },
            "scroll" => NodeKind::Scroll {
                follow: match value["follow"].as_str() {
                    Some("end") => Follow::End,
                    _ => Follow::None,
                },
                children: children("children"),
                paging: Paging::parse(value),
            },
            "toolbar" => NodeKind::Toolbar {
                items: value["items"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|i| ToolbarItem {
                                label: cell(&i["label"]),
                                command: cell(&i["command"]),
                                args: i.get("args").cloned().unwrap_or(Value::Null),
                                on: truthy(&i["on"]),
                                open: Open::parse(&i["open"]),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            other => NodeKind::Unsupported {
                kind: if other.is_empty() {
                    "?".into()
                } else {
                    other.to_owned()
                },
            },
        }
    }
}

/// `true`, `"true"`, or a non-zero number.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s == "true",
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    }
}

/// A non-negative integer (floats truncate, strings parse, else 0).
fn ms(v: &Value) -> u64 {
    match v {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn cell(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn button(label: &str, command: &str) -> Node {
        NodeKind::Button {
            label: label.into(),
            command: command.into(),
            args: Value::Null,
            open: None,
        }
        .into()
    }

    #[test]
    fn a_number_steps_from_its_value_or_its_default() {
        let f = |v: Value| Field::parse(&v);
        let days = f(json!({ "name": "d", "kind": "number", "min": 0, "max": 20 }));
        assert_eq!(days.stepped("14", true), "15");
        assert_eq!(days.stepped("0", false), "0");
        assert_eq!(days.stepped("20", true), "20");
        assert_eq!(days.stepped("", true), "1");
        assert_eq!(days.stepped("", false), "", "nothing to count down from");
        let tokens = f(json!({ "name": "t", "step": 10000, "placeholder": "512000 (default)" }));
        assert_eq!(tokens.stepped("", false), "502000");
        assert_eq!(tokens.stepped("1_000,000", true), "1010000");
        assert_eq!(
            f(json!({ "name": "x", "step": 0.1 })).stepped("0.2", true),
            "0.3"
        );
    }

    #[test]
    fn trajectory_nodes_round_trip() {
        let tree: Node = NodeKind::Panel {
            title: "Trajectory".into(),
            children: vec![
                NodeKind::Toolbar {
                    items: vec![ToolbarItem {
                        label: "All".into(),
                        command: "filter".into(),
                        args: json!({"show": "all"}),
                        on: true,
                        open: None,
                    }],
                }
                .into(),
                NodeKind::Timeline {
                    lanes: vec![TimelineLane {
                        label: "Model".into(),
                        spans: vec![TimelineSpan {
                            start_ms: 10,
                            end_ms: 2600,
                            tone: "model".into(),
                            label: "claude".into(),
                        }],
                    }],
                    total_ms: 3000,
                }
                .into(),
                Node::new(NodeKind::Entry {
                    tag: "TOOL".into(),
                    text: "fs.read {}".into(),
                    detail: "full".into(),
                    indent: 1,
                    marker: "Turn 1".into(),
                    meta: "2.6s".into(),
                    command: String::new(),
                    args: Value::Null,
                    open: None,
                    actions: Vec::new(),
                })
                .with_tone("tool"),
            ],
        }
        .into();
        let json = serde_json::to_value(&tree).unwrap();
        assert_eq!(json["children"][2]["tone"], "tool", "tone stays flat");
        assert_eq!(Node::parse(&json), tree);
        let back: Node = serde_json::from_value(json).unwrap();
        assert_eq!(back, tree);
        assert_eq!(tree.buttons().len(), 1);
    }

    /// ADR 0033: a scroll region round-trips, parses leniently, and its
    /// buttons count like any other.
    #[test]
    fn scroll_regions_round_trip_and_parse_leniently() {
        let tree: Node = NodeKind::Panel {
            title: "T".into(),
            children: vec![
                NodeKind::Text {
                    text: "fixed".into(),
                }
                .into(),
                Node::new(NodeKind::Scroll {
                    follow: Follow::End,
                    children: vec![button("Go", "go")],
                    paging: Paging::default(),
                })
                .with_id("steps"),
            ],
        }
        .into();
        let json = serde_json::to_value(&tree).unwrap();
        assert_eq!(json["children"][1]["type"], "scroll");
        assert_eq!(json["children"][1]["follow"], "end");
        assert_eq!(json["children"][1]["id"], "steps");
        assert_eq!(Node::parse(&json), tree);
        let back: Node = serde_json::from_value(json).unwrap();
        assert_eq!(back, tree);
        assert_eq!(tree.buttons().len(), 1, "walk enters the region");
        // Missing or unknown fields take their defaults.
        assert_eq!(
            Node::parse(&json!({"type": "scroll", "follow": "sideways"})).kind,
            NodeKind::Scroll {
                follow: Follow::None,
                children: Vec::new(),
                paging: Paging::default(),
            }
        );
        // Clients parse leniently, so a node type they lack becomes a
        // placeholder rather than failing the view (how an older client
        // meets `scroll`).
        assert_eq!(
            Node::parse(&json!({"type": "nope"})).kind,
            NodeKind::Unsupported {
                kind: "nope".into()
            }
        );
    }

    #[test]
    fn gauges_round_trip_and_parse_leniently() {
        let g = Node::new(NodeKind::Gauge {
            value: 52_000,
            max: 160_000,
            label: "32%".into(),
            detail: "52k of 160k".into(),
        })
        .with_tone("ok");
        let json = serde_json::to_value(&g).unwrap();
        assert_eq!(json["type"], "gauge");
        assert_eq!(json["tone"], "ok");
        assert_eq!(Node::parse(&json), g);
        assert_eq!(serde_json::from_value::<Node>(json).unwrap(), g);
        assert_eq!(
            Node::parse(&json!({ "type": "gauge", "value": "7" })).kind,
            NodeKind::Gauge {
                value: 7,
                max: 0,
                label: String::new(),
                detail: String::new()
            }
        );
    }

    #[test]
    fn trajectory_nodes_parse_leniently() {
        let n = Node::parse(&json!({"type": "entry", "text": 5, "indent": 9}));
        assert_eq!(
            n.kind,
            NodeKind::Entry {
                tag: String::new(),
                text: "5".into(),
                detail: String::new(),
                indent: 3,
                marker: String::new(),
                meta: String::new(),
                command: String::new(),
                args: Value::Null,
                open: None,
                actions: Vec::new(),
            }
        );
        let n = Node::parse(&json!({"type": "timeline", "total_ms": 12.7,
            "lanes": [{"label": "Tools", "spans": [{"start_ms": "3", "end_ms": 4.5}]}]}));
        let NodeKind::Timeline { lanes, total_ms } = n.kind else {
            panic!("not a timeline");
        };
        assert_eq!(total_ms, 12);
        assert_eq!(
            (lanes[0].spans[0].start_ms, lanes[0].spans[0].end_ms),
            (3, 4)
        );
        assert_eq!(
            Node::parse(
                &json!({"type": "badges", "items": [{"label": "✓ build", "tone": "ok"}, {"label": 3}]})
            )
            .kind,
            NodeKind::Badges {
                items: vec![
                    Badge {
                        label: "✓ build".into(),
                        tone: "ok".into()
                    },
                    Badge {
                        label: "3".into(),
                        tone: String::new()
                    },
                ]
            }
        );
        let n = Node::parse(&json!({"type": "toolbar", "items": [{"label": "x"}]}));
        assert_eq!(
            n.kind,
            NodeKind::Toolbar {
                items: vec![ToolbarItem {
                    label: "x".into(),
                    ..Default::default()
                }]
            }
        );
        assert_eq!(
            Node::parse(&json!({"type": "toolbar"})).kind,
            NodeKind::Toolbar { items: vec![] }
        );
    }

    /// ADR 0042, decision 1: any node carries id, tone, tooltip, disabled,
    /// confirm and fallback, flat on the wire, and they round-trip.
    #[test]
    fn attributes_round_trip_flat_on_every_node() {
        let raw = json!({
            "type": "button", "label": "Merge", "command": "merge",
            "id": "merge", "tone": "danger", "tooltip": "Merge into main",
            "disabled": true, "confirm": "Merge into main?",
        });
        let n = Node::parse(&raw);
        assert_eq!(n.attrs.id, "merge");
        assert_eq!(n.attrs.tone, "danger");
        assert_eq!(n.attrs.tooltip, "Merge into main");
        assert!(n.attrs.disabled);
        assert_eq!(n.attrs.confirm, "Merge into main?");
        assert_eq!(serde_json::to_value(&n).unwrap(), raw);
        // Lenient: "true" and 1 are true; junk is false.
        assert!(
            Node::parse(&json!({"type": "text", "disabled": "true"}))
                .attrs
                .disabled
        );
        assert!(
            Node::parse(&json!({"type": "text", "disabled": 1}))
                .attrs
                .disabled
        );
        assert!(
            !Node::parse(&json!({"type": "text", "disabled": "x"}))
                .attrs
                .disabled
        );
        // A text node with no attributes serializes without them.
        let plain =
            serde_json::to_value(Node::parse(&json!({"type": "text", "text": "a"}))).unwrap();
        assert_eq!(plain, json!({"type": "text", "text": "a"}));
        // find() looks ids up anywhere in the tree.
        let tree = Node::parse(&json!({"type": "panel", "children": [
            {"type": "list", "items": [{"type": "text", "text": "deep", "id": "d"}]}
        ]}));
        assert!(matches!(&tree.find("d").unwrap().kind, NodeKind::Text { text } if text == "deep"));
        assert!(tree.find("missing").is_none());
        assert!(tree.find("").is_none());
    }

    /// An unknown kind draws its fallback; without one, the placeholder.
    #[test]
    fn an_unknown_kind_draws_its_fallback() {
        let n =
            Node::parse(&json!({"type": "hologram", "fallback": {"type": "text", "text": "flat"}}));
        assert!(matches!(&n.kind, NodeKind::Unsupported { kind } if kind == "hologram"));
        assert!(matches!(&n.drawable().kind, NodeKind::Text { text } if text == "flat"));
        let back = serde_json::to_value(&n).unwrap();
        assert_eq!(back["fallback"]["text"], "flat");
        let bare = Node::parse(&json!({"type": "hologram"}));
        assert!(matches!(
            &bare.drawable().kind,
            NodeKind::Unsupported { .. }
        ));
        // A known kind ignores its fallback.
        let known = Node::parse(&json!({"type": "text", "text": "a", "fallback": "b"}));
        assert!(matches!(&known.drawable().kind, NodeKind::Text { text } if text == "a"));
    }

    /// ADR 0042, decision 2: typed fields parse leniently, round-trip, and
    /// submit typed values.
    #[test]
    fn typed_fields_parse_round_trip_and_submit_typed_values() {
        let form = Node::parse(
            &json!({"type": "form", "submit": "save", "submit_on": "change",
            "fields": [
                {"name": "on", "kind": "toggle", "value": true},
                {"name": "n", "kind": "number", "value": 3, "required": true},
                {"name": "m", "kind": "select", "value": "b",
                 "options": [{"value": "a", "label": "A"}, "b"]},
                {"name": "k", "kind": "secret", "placeholder": "saved", "help": "Your key"},
                {"name": "body", "kind": "multiline", "error": "Too short", "id": "body"},
                {"name": "who", "kind": "hologram"}
            ]}),
        );
        let NodeKind::Form {
            fields, submit_on, ..
        } = &form.kind
        else {
            panic!("a form");
        };
        assert_eq!(*submit_on, SubmitOn::Change);
        let kinds: Vec<FieldKind> = fields.iter().map(|f| f.kind).collect();
        assert_eq!(
            kinds,
            [
                FieldKind::Toggle,
                FieldKind::Number,
                FieldKind::Select,
                FieldKind::Secret,
                FieldKind::Multiline,
                FieldKind::Text
            ]
        );
        assert_eq!(fields[0].value, "true");
        assert_eq!(fields[0].typed("true"), json!(true));
        assert_eq!(fields[0].typed("false"), json!(false));
        assert_eq!(fields[1].typed("3"), json!(3));
        assert_eq!(fields[1].typed("2.5"), json!(2.5));
        assert_eq!(fields[1].typed("lots"), json!("lots"));
        assert!(fields[1].required);
        assert_eq!(fields[2].options[1].value, "b");
        assert_eq!(Field::option_label(&fields[2].options[0]), "A");
        assert_eq!(Field::option_label(&fields[2].options[1]), "b");
        assert_eq!(fields[3].typed("x"), json!("x"));
        assert_eq!(fields[4].error, "Too short");
        assert_eq!(fields[4].key("v"), "v#body");
        assert_eq!(fields[0].key("v"), "v/on");
        let json = serde_json::to_value(&form).unwrap();
        assert_eq!(Node::parse(&json), form);
        // A plain text field serializes as before (no new keys).
        let plain = serde_json::to_value(Field {
            name: "a".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(plain, json!({"name": "a", "label": "", "value": ""}));
    }

    /// ADR 0042, decision 3: `open` on buttons, chips and entries; a button
    /// with only `open` is a link; entries with an action are buttons.
    #[test]
    fn open_actions_parse_and_describe() {
        let tree = Node::parse(&json!({"type": "panel", "children": [
            {"type": "button", "label": "Source", "open": {"kind": "file", "path": "src/lib.rs", "line": 12}},
            {"type": "toolbar", "items": [{"label": "Docs", "open": {"kind": "url", "url": "https://example.com"}}]},
            {"type": "entry", "text": "stage 1", "open": {"kind": "session", "id": "s1"}},
            {"type": "entry", "text": "no action"},
            {"type": "button", "label": "Bad", "open": "nope"}
        ]}));
        let NodeKind::Panel { children, .. } = &tree.kind else {
            panic!("a panel");
        };
        let NodeKind::Button { open, command, .. } = &children[0].kind else {
            panic!("a button");
        };
        assert!(command.is_empty());
        let open = open.as_ref().unwrap();
        assert_eq!(open.describe(), "open file src/lib.rs:12");
        let NodeKind::Toolbar { items } = &children[1].kind else {
            panic!("a toolbar");
        };
        assert_eq!(
            items[0].open.as_ref().unwrap().safe_url(),
            Some("https://example.com")
        );
        let NodeKind::Button { open, .. } = &children[4].kind else {
            panic!("a button");
        };
        assert!(open.is_none(), "a non-object open is ignored");
        let labels: Vec<&str> = tree.buttons().into_iter().map(|b| b.0).collect();
        assert_eq!(labels, ["Source", "Docs", "stage 1", "Bad"]);
        assert_eq!(Node::parse(&serde_json::to_value(&tree).unwrap()), tree);
        let js = Open {
            kind: "url".into(),
            url: "javascript:alert(1)".into(),
            ..Default::default()
        };
        assert_eq!(js.safe_url(), None);
    }
}
