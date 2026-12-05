//! The declarative view tree UI plugins return (docs/adr/0007-view-tree.md).
//!
//! Plugins produce JSON; [`Node::parse`] reads it leniently: a missing field
//! takes its default, and a node type this version doesn't know becomes
//! [`Node::Unsupported`] (rendered as a placeholder) instead of failing the
//! whole tree. Every client renders the same `Node`s natively.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Node {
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
    },
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    /// A unified diff.
    Diff {
        text: String,
    },
    /// A terminal stream: `stream` names it; `text` is its output so far.
    Terminal {
        stream: String,
        #[serde(default)]
        text: String,
    },
    /// `tone`: `primary` (the main action), `danger`, `quiet` (navigation)
    /// or empty (default). Clients without tones ignore it.
    Button {
        label: String,
        command: String,
        #[serde(default)]
        args: Value,
        #[serde(default)]
        tone: String,
    },
    Form {
        #[serde(default)]
        fields: Vec<Field>,
        /// Command run with `{field name: value}` as its args.
        submit: String,
        #[serde(default = "submit_label")]
        submit_label: String,
    },
    /// Horizontal lanes of spans on one time axis (docs/adr/0017): spans
    /// are placed proportionally to `total_ms`.
    Timeline {
        #[serde(default)]
        lanes: Vec<TimelineLane>,
        #[serde(default)]
        total_ms: u64,
    },
    /// One row of a log-like list: a colored `tag` badge, one line of
    /// `text`, an optional `detail` shown when the row is expanded, a
    /// nesting `indent` (0..=3), a gutter `marker` and right-aligned `meta`.
    Entry {
        #[serde(default)]
        tag: String,
        #[serde(default)]
        tone: String,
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
    /// A meter (ADR 0035): `value` of `max`, a `tone` (ok, warn, error),
    /// a short `label` and a longer `detail` (tooltip or second line).
    /// Clients draw a bar; in the `prompt` region the GUI draws a ring.
    Gauge {
        #[serde(default)]
        value: u64,
        #[serde(default)]
        max: u64,
        #[serde(default)]
        tone: String,
        #[serde(default)]
        label: String,
        #[serde(default)]
        detail: String,
    },
    /// A region that scrolls on its own (docs/adr/0033): in a view's
    /// top-level panel, the nodes before it stay fixed above it. `id` keys
    /// its scroll position; `follow` is `end` (stay at the bottom as rows
    /// are added, until the user scrolls up) or `none`. Clients without
    /// scroll regions draw its children inline.
    Scroll {
        #[serde(default)]
        id: String,
        #[serde(default)]
        follow: Follow,
        #[serde(default)]
        children: Vec<Node>,
    },
    /// A node type this client doesn't know.
    Unsupported {
        kind: String,
    },
}

/// How a [`Node::Scroll`] moves as children are added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Follow {
    /// Keep the newest (last) child in view until the user scrolls up.
    End,
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub value: String,
}

/// One lane of a [`Node::Timeline`].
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

/// A badge of a [`Node::Badges`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Badge {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub tone: String,
}

/// A chip of a [`Node::Toolbar`]; `on` highlights it.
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
}

fn submit_label() -> String {
    "Submit".into()
}

impl Node {
    /// Reads a plugin's tree. Never fails: bad nodes become `Unsupported`
    /// (or `Text` for bare strings in lists).
    pub fn parse(value: &Value) -> Node {
        let str_of = |k: &str| value[k].as_str().unwrap_or_default().to_owned();
        let children = |k: &str| -> Vec<Node> {
            value[k]
                .as_array()
                .map(|a| a.iter().map(Node::parse).collect())
                .unwrap_or_default()
        };
        if let Some(s) = value.as_str() {
            return Node::Text { text: s.to_owned() };
        }
        match value["type"].as_str().unwrap_or("") {
            "panel" => Node::Panel {
                title: str_of("title"),
                children: children("children"),
            },
            "text" => Node::Text {
                text: str_of("text"),
            },
            "markdown" => Node::Markdown {
                text: str_of("text"),
            },
            "stat" => Node::Stat {
                label: str_of("label"),
                value: match &value["value"] {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                },
            },
            "list" => Node::List {
                items: children("items"),
            },
            "table" => Node::Table {
                columns: value["columns"]
                    .as_array()
                    .map(|a| a.iter().map(cell).collect())
                    .unwrap_or_default(),
                rows: value["rows"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .map(|r| {
                                r.as_array()
                                    .map(|c| c.iter().map(cell).collect())
                                    .unwrap_or_default()
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "diff" => Node::Diff {
                text: str_of("text"),
            },
            "terminal" => Node::Terminal {
                stream: str_of("stream"),
                text: str_of("text"),
            },
            "button" => Node::Button {
                label: str_of("label"),
                command: str_of("command"),
                args: value.get("args").cloned().unwrap_or(Value::Null),
                tone: str_of("tone"),
            },
            "form" => Node::Form {
                fields: serde_json::from_value(value["fields"].clone()).unwrap_or_default(),
                submit: str_of("submit"),
                submit_label: value["submit_label"]
                    .as_str()
                    .map_or_else(submit_label, str::to_owned),
            },
            "timeline" => Node::Timeline {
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
            "entry" => Node::Entry {
                tag: str_of("tag"),
                tone: str_of("tone"),
                text: cell(&value["text"]),
                detail: cell(&value["detail"]),
                indent: ms(&value["indent"]).min(3) as u8,
                marker: cell(&value["marker"]),
                meta: cell(&value["meta"]),
            },
            "badges" => Node::Badges {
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
            "gauge" => Node::Gauge {
                value: ms(&value["value"]),
                max: ms(&value["max"]),
                tone: cell(&value["tone"]),
                label: cell(&value["label"]),
                detail: cell(&value["detail"]),
            },
            "scroll" => Node::Scroll {
                id: str_of("id"),
                follow: match value["follow"].as_str() {
                    Some("end") => Follow::End,
                    _ => Follow::None,
                },
                children: children("children"),
            },
            "toolbar" => Node::Toolbar {
                items: value["items"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|i| ToolbarItem {
                                label: cell(&i["label"]),
                                command: cell(&i["command"]),
                                args: i.get("args").cloned().unwrap_or(Value::Null),
                                on: i["on"].as_bool().unwrap_or(false),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            other => Node::Unsupported {
                kind: if other.is_empty() {
                    "?".into()
                } else {
                    other.to_owned()
                },
            },
        }
    }

    /// Buttons (and toolbar chips) in render order (for keyboard selection).
    pub fn buttons(&self) -> Vec<(&str, &str, &Value)> {
        let mut out = Vec::new();
        self.walk(&mut |n| match n {
            Node::Button {
                label,
                command,
                args,
                ..
            } => out.push((label.as_str(), command.as_str(), args)),
            Node::Toolbar { items } => out.extend(
                items
                    .iter()
                    .map(|i| (i.label.as_str(), i.command.as_str(), &i.args)),
            ),
            _ => {}
        });
        out
    }

    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Node)) {
        f(self);
        match self {
            Node::Panel { children, .. } | Node::Scroll { children, .. } => {
                children.iter().for_each(|c| c.walk(f))
            }
            Node::List { items } => items.iter().for_each(|c| c.walk(f)),
            _ => {}
        }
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

    #[test]
    fn trajectory_nodes_round_trip() {
        let tree = Node::Panel {
            title: "Trajectory".into(),
            children: vec![
                Node::Toolbar {
                    items: vec![ToolbarItem {
                        label: "All".into(),
                        command: "filter".into(),
                        args: json!({"show": "all"}),
                        on: true,
                    }],
                },
                Node::Timeline {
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
                },
                Node::Entry {
                    tag: "TOOL".into(),
                    tone: "tool".into(),
                    text: "fs.read {}".into(),
                    detail: "full".into(),
                    indent: 1,
                    marker: "Turn 1".into(),
                    meta: "2.6s".into(),
                },
            ],
        };
        let json = serde_json::to_value(&tree).unwrap();
        assert_eq!(Node::parse(&json), tree);
        let back: Node = serde_json::from_value(json).unwrap();
        assert_eq!(back, tree);
        assert_eq!(tree.buttons().len(), 1);
    }

    /// ADR 0033: a scroll region round-trips, parses leniently, and its
    /// buttons count like any other.
    #[test]
    fn scroll_regions_round_trip_and_parse_leniently() {
        let tree = Node::Panel {
            title: "T".into(),
            children: vec![
                Node::Text {
                    text: "fixed".into(),
                },
                Node::Scroll {
                    id: "steps".into(),
                    follow: Follow::End,
                    children: vec![Node::Button {
                        label: "Go".into(),
                        command: "go".into(),
                        args: Value::Null,
                        tone: String::new(),
                    }],
                },
            ],
        };
        let json = serde_json::to_value(&tree).unwrap();
        assert_eq!(json["children"][1]["type"], "scroll");
        assert_eq!(json["children"][1]["follow"], "end");
        assert_eq!(Node::parse(&json), tree);
        let back: Node = serde_json::from_value(json).unwrap();
        assert_eq!(back, tree);
        assert_eq!(tree.buttons().len(), 1, "walk enters the region");
        // Missing or unknown fields take their defaults.
        assert_eq!(
            Node::parse(&json!({"type": "scroll", "follow": "sideways"})),
            Node::Scroll {
                id: String::new(),
                follow: Follow::None,
                children: Vec::new()
            }
        );
        // Clients parse leniently, so a node type they lack becomes a
        // placeholder rather than failing the view (how an older client
        // meets `scroll`).
        assert_eq!(
            Node::parse(&json!({"type": "nope"})),
            Node::Unsupported {
                kind: "nope".into()
            }
        );
    }

    #[test]
    fn gauges_round_trip_and_parse_leniently() {
        let g = Node::Gauge {
            value: 52_000,
            max: 160_000,
            tone: "ok".into(),
            label: "32%".into(),
            detail: "52k of 160k".into(),
        };
        let json = serde_json::to_value(&g).unwrap();
        assert_eq!(json["type"], "gauge");
        assert_eq!(Node::parse(&json), g);
        assert_eq!(serde_json::from_value::<Node>(json).unwrap(), g);
        assert_eq!(
            Node::parse(&json!({ "type": "gauge", "value": "7" })),
            Node::Gauge {
                value: 7,
                max: 0,
                tone: String::new(),
                label: String::new(),
                detail: String::new()
            }
        );
    }

    #[test]
    fn trajectory_nodes_parse_leniently() {
        let n = Node::parse(&json!({"type": "entry", "text": 5, "indent": 9}));
        assert_eq!(
            n,
            Node::Entry {
                tag: String::new(),
                tone: String::new(),
                text: "5".into(),
                detail: String::new(),
                indent: 3,
                marker: String::new(),
                meta: String::new(),
            }
        );
        let n = Node::parse(&json!({"type": "timeline", "total_ms": 12.7,
            "lanes": [{"label": "Tools", "spans": [{"start_ms": "3", "end_ms": 4.5}]}]}));
        let Node::Timeline { lanes, total_ms } = n else {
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
            ),
            Node::Badges {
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
            n,
            Node::Toolbar {
                items: vec![ToolbarItem {
                    label: "x".into(),
                    ..Default::default()
                }]
            }
        );
        assert_eq!(
            Node::parse(&json!({"type": "toolbar"})),
            Node::Toolbar { items: vec![] }
        );
    }
}
