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
    Button {
        label: String,
        command: String,
        #[serde(default)]
        args: Value,
    },
    Form {
        #[serde(default)]
        fields: Vec<Field>,
        /// Command run with `{field name: value}` as its args.
        submit: String,
        #[serde(default = "submit_label")]
        submit_label: String,
    },
    /// A node type this client doesn't know.
    Unsupported {
        kind: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub value: String,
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
            },
            "form" => Node::Form {
                fields: serde_json::from_value(value["fields"].clone()).unwrap_or_default(),
                submit: str_of("submit"),
                submit_label: value["submit_label"]
                    .as_str()
                    .map_or_else(submit_label, str::to_owned),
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

    /// Buttons in render order (for keyboard selection).
    pub fn buttons(&self) -> Vec<(&str, &str, &Value)> {
        let mut out = Vec::new();
        self.walk(&mut |n| {
            if let Node::Button {
                label,
                command,
                args,
            } = n
            {
                out.push((label.as_str(), command.as_str(), args));
            }
        });
        out
    }

    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Node)) {
        f(self);
        match self {
            Node::Panel { children, .. } => children.iter().for_each(|c| c.walk(f)),
            Node::List { items } => items.iter().for_each(|c| c.walk(f)),
            _ => {}
        }
    }
}

fn cell(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
