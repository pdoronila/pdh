//! The session's checklist (world `service-plugin`).
//!
//! `todo.write {todos: [{content, active_form?, status}]}` replaces the whole
//! list each call, like Claude Code's TodoWrite. The list is kept in
//! `/data/<session>/todos.json` (by default under `$PDH_HOME/data/pdh.todos`),
//! every write logs `todo.updated {todos}`, and a "Todos d/t" view in the
//! `main` region (a centre tab beside the chat) shows it.
//!
//! The plugin provides `ui@1` itself (it emits `ui.view.updated`, the way a
//! `ui-plugin`'s host adapter does), so one plugin owns the tool and the view.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::path::{Path, PathBuf};

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const DATA: &str = "/data";
const ID: &str = "pdh.todos";
const VIEW: &str = "todos";
const FILE: &str = "todos.json";
/// The most items one list may have.
pub const MAX_ITEMS: usize = 50;

pub const DESCRIPTION: &str = "Keep a checklist of the steps of the current task, shown to the \
user beside the chat. Use it for work with 3 or more distinct steps, or when the user gives you \
several things to do; skip it for a single trivial task or a quick question. Each call REPLACES \
the whole list: send every item, in the order they should be done. status is pending, \
in_progress or completed; keep exactly one item in_progress while you work, and mark it \
completed right after finishing it (do not batch). active_form is what the in-progress item shows \
while it runs (\"Running the tests\" for \"Run the tests\"); it defaults to content.";

const REMINDER: &str = "Keep one item in progress, and tick it off right after finishing it.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    InProgress,
    Completed,
}

impl Status {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Todo {
    pub content: String,
    pub active_form: String,
    pub status: Status,
}

impl Todo {
    fn to_json(&self) -> Value {
        json!({ "content": self.content, "active_form": self.active_form, "status": self.status.as_str() })
    }

    /// `☐ pending · content`, `◐ in_progress · active_form`, `☑ completed · content`.
    pub fn line(&self) -> String {
        match self.status {
            Status::Pending => format!("☐ pending · {}", self.content),
            Status::InProgress => format!("◐ in_progress · {}", self.active_form),
            Status::Completed => format!("☑ completed · {}", self.content),
        }
    }
}

/// Checks a `todo.write` input and returns the list, or an error the model
/// can act on.
pub fn parse(input: &Value) -> Result<Vec<Todo>, String> {
    let items = input["todos"]
        .as_array()
        .ok_or("`todos` must be an array of {content, active_form, status}")?;
    if items.len() > MAX_ITEMS {
        return Err(format!(
            "too many items ({}); a list holds at most {MAX_ITEMS}",
            items.len()
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let n = i + 1;
        let content = match &item["content"] {
            Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
            Value::String(_) | Value::Null => {
                return Err(format!("item {n}: `content` is empty"));
            }
            _ => return Err(format!("item {n}: `content` must be a string")),
        };
        let active_form = match &item["active_form"] {
            Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
            Value::String(_) | Value::Null => content.clone(),
            _ => return Err(format!("item {n}: `active_form` must be a string")),
        };
        let raw = item["status"].as_str().unwrap_or("pending");
        let status = Status::parse(raw).ok_or_else(|| {
            format!("item {n}: unknown status {raw:?}; use pending, in_progress or completed")
        })?;
        out.push(Todo {
            content,
            active_form,
            status,
        });
    }
    let running = out
        .iter()
        .filter(|t| t.status == Status::InProgress)
        .count();
    if running > 1 {
        return Err(format!(
            "{running} items are in_progress; keep exactly one in progress at a time"
        ));
    }
    Ok(out)
}

pub fn to_json(todos: &[Todo]) -> Value {
    Value::Array(todos.iter().map(Todo::to_json).collect())
}

/// Writes the list to `dir/todos.json`.
pub fn write(dir: &Path, todos: &[Todo]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(&to_json(todos)).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(FILE), text).map_err(|e| e.to_string())
}

/// The list in `dir/todos.json`; empty when there is none (or it is unreadable).
pub fn read(dir: &Path) -> Vec<Todo> {
    let Ok(text) = std::fs::read_to_string(dir.join(FILE)) else {
        return Vec::new();
    };
    let value: Value = serde_json::from_str(&text).unwrap_or_default();
    parse(&json!({ "todos": value })).unwrap_or_default()
}

/// `d/t`: completed items over all of them.
fn counts(todos: &[Todo]) -> String {
    let done = todos
        .iter()
        .filter(|t| t.status == Status::Completed)
        .count();
    format!("{done}/{}", todos.len())
}

pub fn title(todos: &[Todo]) -> String {
    format!("Todos {}", counts(todos))
}

/// The tab's title; the count lives in the top line of the tree.
pub const TAB_TITLE: &str = "Todos";

/// The tool's result: the checklist and a reminder.
pub fn checklist(todos: &[Todo]) -> String {
    let mut out = format!("{}\n\n", title(todos));
    for t in todos {
        out.push_str(&format!("- {}\n", t.line()));
    }
    out.push('\n');
    out.push_str(REMINDER);
    out
}

/// The view tree: a title line, then one line per item.
pub fn tree(todos: &[Todo]) -> Value {
    let mut children = vec![json!({ "type": "text", "text": title(todos) })];
    children.extend(
        todos
            .iter()
            .map(|t| json!({ "type": "text", "text": t.line() })),
    );
    json!({ "type": "panel", "title": "Todos", "children": children })
}

/// The `ui.view.updated` payload for `todos`, unless it equals `last`
/// (then `None`); `last` is updated when it is not.
pub fn changed(last: &mut String, todos: &[Todo]) -> Option<String> {
    let node = tree(todos);
    let text = node.to_string();
    if *last == text {
        return None;
    }
    let payload =
        json!({ "plugin": ID, "view": VIEW, "tree": node, "region": "main", "title": TAB_TITLE })
            .to_string();
    *last = text;
    Some(payload)
}

fn session() -> String {
    let info: Value = serde_json::from_str(&host::session_info()).unwrap_or_default();
    let s = info["session"].as_str().unwrap_or_default();
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        "no-session".into()
    } else {
        s.to_owned()
    }
}

/// The session's folder inside `/data` (`root` in tests).
fn folder(root: &Path, session: &str) -> PathBuf {
    root.join(session)
}

/// The last tree emitted per session, so an unchanged view is not logged
/// again (the map is keyed by session: one process serves every session
/// that mounts the plugin).
static LAST: std::sync::Mutex<std::collections::BTreeMap<String, String>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// `changed` for `session`: the payload to log, unless this session already
/// saw this exact tree (then `None`).
fn deduped(
    last: &mut std::collections::BTreeMap<String, String>,
    session: &str,
    todos: &[Todo],
) -> Option<String> {
    changed(last.entry(session.to_owned()).or_default(), todos)
}

fn publish(todos: &[Todo]) {
    let session = session();
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(payload) = deduped(&mut last, &session, todos) {
        host::emit("ui.view.updated", &payload);
    }
}

fn error(message: String) -> Value {
    json!({ "result": { "status": "error", "message": message } })
}

fn dispatch(method: &str, args: &Value) -> Result<Value, String> {
    let dir = folder(Path::new(DATA), &session());
    Ok(match method {
        "specs" => {
            publish(&read(&dir));
            json!([{
                "name": "todo.write",
                "description": DESCRIPTION,
                "input_schema": { "type": "object", "properties": {
                    "todos": { "type": "array", "description": "The whole list, in order (it replaces the previous one)", "items": {
                        "type": "object",
                        "properties": {
                            "content": { "type": "string", "description": "The step, imperative: \"Run the tests\"" },
                            "active_form": { "type": "string", "description": "Shown while it is in progress: \"Running the tests\"" },
                            "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                        },
                        "required": ["content", "status"]
                    } }
                }, "required": ["todos"] }
            }])
        }
        "invoke" => {
            let todos = match parse(&args["input"]) {
                Ok(t) => t,
                Err(e) => return Ok(error(format!("todo.write refused: {e}"))),
            };
            if let Err(e) = write(&dir, &todos) {
                return Ok(error(format!("could not save the list: {e}")));
            }
            host::emit(
                "todo.updated",
                &json!({ "todos": to_json(&todos) }).to_string(),
            );
            publish(&todos);
            json!({ "result": { "status": "ok", "output": checklist(&todos) } })
        }
        // ui@1
        "views" => {
            publish(&read(&dir));
            json!([VIEW])
        }
        "render" => tree(&read(&dir)),
        "command" => Value::Null,
        "state" => Value::Null,
        // A subscribed event (a reload, a session start): redraw.
        "event" => {
            publish(&read(&dir));
            Value::Null
        }
        other => return Err(format!("unknown method {other}")),
    })
}

struct Todos;

impl Guest for Todos {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        dispatch(&method, &args).map(|v| v.to_string())
    }
}

export!(Todos);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn item(content: &str, status: &str) -> Value {
        json!({ "content": content, "status": status })
    }

    #[test]
    fn todo_write_saves_a_list_that_reads_back() {
        let root = std::env::temp_dir().join(format!("pdh-todos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = folder(&root, "s1");
        assert!(read(&dir).is_empty());
        let input = json!({ "todos": [
            item("Read the code", "completed"),
            { "content": "Run the tests", "active_form": "Running the tests", "status": "IN_PROGRESS" },
            item("Commit", "pending"),
        ] });
        let todos = parse(&input).unwrap();
        write(&dir, &todos).unwrap();
        let back = read(&dir);
        assert_eq!(back, todos);
        assert_eq!(back[1].status, Status::InProgress);
        assert_eq!(back[1].active_form, "Running the tests");
        assert_eq!(back[2].active_form, "Commit");
        // A second write replaces the whole list.
        write(
            &dir,
            &parse(&json!({ "todos": [item("Only", "pending")] })).unwrap(),
        )
        .unwrap();
        assert_eq!(read(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn todo_write_refuses_bad_lists() {
        let empty = parse(&json!({ "todos": [item("  ", "pending")] })).unwrap_err();
        assert!(empty.contains("empty"), "{empty}");
        let two = parse(&json!({ "todos": [item("a", "in_progress"), item("b", "in_progress")] }))
            .unwrap_err();
        assert!(two.contains("one in progress"), "{two}");
        let many: Vec<Value> = (0..=MAX_ITEMS)
            .map(|i| item(&format!("s{i}"), "pending"))
            .collect();
        let many = parse(&json!({ "todos": many })).unwrap_err();
        assert!(many.contains("at most 50"), "{many}");
        let status = parse(&json!({ "todos": [item("a", "doing")] })).unwrap_err();
        assert!(status.contains("unknown status"), "{status}");
        let number =
            parse(&json!({ "todos": [{ "content": 3, "status": "pending" }] })).unwrap_err();
        assert!(number.contains("must be a string"), "{number}");
        assert!(parse(&json!({})).is_err());
        let fifty: Vec<Value> = (0..MAX_ITEMS)
            .map(|i| item(&format!("s{i}"), "pending"))
            .collect();
        assert_eq!(parse(&json!({ "todos": fifty })).unwrap().len(), MAX_ITEMS);
    }

    #[test]
    fn todo_checklist_and_view() {
        let todos = parse(&json!({ "todos": [
            item("Read", "completed"),
            { "content": "Test", "active_form": "Testing", "status": "in_progress" },
            item("Commit", "pending"),
        ] }))
        .unwrap();
        let text = checklist(&todos);
        assert!(text.starts_with("Todos 1/3"), "{text}");
        assert!(text.contains("☑ completed · Read"), "{text}");
        assert!(text.contains("◐ in_progress · Testing"), "{text}");
        assert!(text.contains("☐ pending · Commit"), "{text}");
        assert!(
            text.contains("tick it off right after finishing it"),
            "{text}"
        );
        let t = tree(&todos);
        assert_eq!(t["type"], "panel");
        assert_eq!(t["children"][0]["text"], "Todos 1/3");
        assert_eq!(t["children"].as_array().unwrap().len(), 4);
        assert_eq!(t["children"][3]["text"], "☐ pending · Commit");
        assert_eq!(title(&[]), "Todos 0/0");
    }

    #[test]
    fn todo_view_dedupe_is_per_session() {
        let a = parse(&json!({ "todos": [item("a", "pending")] })).unwrap();
        let b = parse(&json!({ "todos": [item("b", "pending")] })).unwrap();
        let mut last: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        // Same tree, two sessions: each logs once.
        assert!(deduped(&mut last, "s1", &a).is_some());
        assert!(
            deduped(&mut last, "s2", &a).is_some(),
            "a per-session dedupe"
        );
        // The same session again: nothing new.
        assert!(deduped(&mut last, "s1", &a).is_none());
        assert!(deduped(&mut last, "s2", &a).is_none());
        // A different list for one session does not change the other's.
        assert!(deduped(&mut last, "s1", &b).is_some());
        assert!(deduped(&mut last, "s1", &b).is_none());
        assert!(
            deduped(&mut last, "s2", &a).is_none(),
            "s2's entry is still its own"
        );
    }

    #[test]
    fn todo_view_is_published_only_when_it_changes() {
        let todos = parse(&json!({ "todos": [item("a", "pending")] })).unwrap();
        let mut last = String::new();
        let first: Value = serde_json::from_str(&changed(&mut last, &todos).unwrap()).unwrap();
        assert_eq!(first["plugin"], "pdh.todos");
        assert_eq!(first["view"], "todos");
        assert_eq!(first["region"], "main");
        // The tab is named "Todos"; the count is the tree's first line.
        assert_eq!(first["title"], "Todos");
        assert_eq!(first["tree"]["children"][0]["text"], "Todos 0/1");
        assert_eq!(first["tree"]["children"][1]["text"], "☐ pending · a");
        assert!(changed(&mut last, &todos).is_none());
        let done = parse(&json!({ "todos": [item("a", "completed")] })).unwrap();
        let next: Value = serde_json::from_str(&changed(&mut last, &done).unwrap()).unwrap();
        assert_eq!(next["title"], "Todos");
        assert_eq!(next["tree"]["children"][0]["text"], "Todos 1/1");
    }
}
