//! `pdh sessions` and `pdh views` (ADR 0044, decision 7): sessions and the
//! views they show, as rows for scripts (`--json`) or a table. The rows
//! are built here from what the daemon answers; `main.rs` does the calls.

use pdh_client::Transcript;
use pdh_client::pdh_protocol::{SessionInfo, SessionState, WorkspaceInfo};
use pdh_client::view_model;
use serde_json::{Value, json};

/// One row per session: the `SessionInfo` fields plus `workspace_name`
/// and `waiting`. Top-level sessions only unless `all`; main first, then
/// the most recently updated.
pub fn session_rows(
    sessions: &[SessionInfo],
    workspaces: &[WorkspaceInfo],
    all: bool,
) -> Vec<Value> {
    let mut named: Vec<(Option<String>, SessionInfo)> = Vec::new();
    for (workspace, members) in pdh_client::sessions::by_workspace(sessions, workspaces) {
        for s in members {
            named.push((workspace.as_ref().map(|w| w.name.clone()), s));
        }
    }
    named.retain(|(_, s)| all || s.parent.is_none());
    named.sort_by(|(_, a), (_, b)| {
        let main = |s: &SessionInfo| s.role.as_deref() != Some("main");
        main(a)
            .cmp(&main(b))
            .then_with(|| b.updated.cmp(&a.updated))
    });
    named
        .into_iter()
        .map(|(workspace_name, s)| {
            let waiting = s.state == SessionState::Waiting
                || s.doing
                    .as_deref()
                    .is_some_and(|d| d.starts_with("waiting for you"));
            let mut row = serde_json::to_value(&s).unwrap_or(Value::Null);
            if let Some(obj) = row.as_object_mut() {
                obj.insert("workspace_name".into(), json!(workspace_name));
                obj.insert("waiting".into(), json!(waiting));
            }
            row
        })
        .collect()
}

/// One row per view `t` shows: `id` (`pdh tui --pane view <id>`),
/// `plugin`, `view`, `region`, `title`, `global` and `pane`, the `pdh tui`
/// arguments that open it.
pub fn view_rows(t: &Transcript, global: bool) -> Vec<Value> {
    t.views
        .keys()
        .map(|(plugin, view)| {
            let id = view_model::view_id(t.views.keys(), plugin, view);
            let meta = t.view_meta.get(&(plugin.clone(), view.clone()));
            let mut pane = vec!["--pane".to_owned(), "view".to_owned(), id.clone()];
            if global {
                pane.push("--global".into());
            }
            json!({
                "id": id,
                "plugin": plugin,
                "view": view,
                "region": meta.map_or("right", |m| m.region.name()),
                "title": meta.map_or_else(|| view.clone(), |m| m.title.clone()),
                "global": global,
                "pane": pane,
            })
        })
        .collect()
}

fn cell(row: &Value, key: &str) -> String {
    match &row[key] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

/// Rows as a plain table: `columns` are (header, key).
pub fn table(rows: &[Value], columns: &[(&str, &str)]) -> String {
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| columns.iter().map(|(_, k)| cell(r, k)).collect())
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(i, (h, _))| {
            cells
                .iter()
                .map(|c| c[i].chars().count())
                .chain([h.len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |values: Vec<String>| {
        values
            .iter()
            .zip(&widths)
            .map(|(v, w)| format!("{v:<w$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_owned()
    };
    let mut out = vec![line(columns.iter().map(|(h, _)| (*h).to_owned()).collect())];
    out.extend(cells.into_iter().map(line));
    out.join("\n")
}

pub const SESSION_COLUMNS: [(&str, &str); 5] = [
    ("SESSION", "session_id"),
    ("TITLE", "title"),
    ("WORKSPACE", "workspace_name"),
    ("STATE", "state"),
    ("DOING", "doing"),
];

pub const VIEW_COLUMNS: [(&str, &str); 4] = [
    ("ID", "id"),
    ("TITLE", "title"),
    ("REGION", "region"),
    ("GLOBAL", "global"),
];

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use pdh_client::pdh_protocol::Event;

    fn info(id: &str, updated: &str) -> SessionInfo {
        serde_json::from_value(json!({
            "session_id": id, "title": id, "profile": null, "workspace": "/w",
            "state": "idle", "head": null, "updated": updated, "turns": 1
        }))
        .unwrap()
    }

    #[test]
    fn session_rows_put_main_first_then_newest_and_name_the_workspace() {
        let mut main = info("m", "2026-01-01T00:00:00Z");
        main.role = Some("main".into());
        let old = info("old", "2026-01-02T00:00:00Z");
        let mut new = info("new", "2026-01-03T00:00:00Z");
        new.doing = Some("waiting for you: shell.exec".into());
        let mut child = info("child", "2026-01-04T00:00:00Z");
        child.parent = Some("new".into());
        let ws: WorkspaceInfo = serde_json::from_value(json!({
            "name": "proj", "path": "/w", "added": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        let list = [old, main, new, child];
        let rows = session_rows(&list, std::slice::from_ref(&ws), false);
        let ids: Vec<&str> = rows
            .iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["m", "new", "old"]);
        assert_eq!(rows[1]["workspace_name"], "proj");
        assert_eq!(rows[1]["waiting"], true);
        assert_eq!(rows[2]["waiting"], false);
        assert_eq!(session_rows(&list, &[ws], true).len(), 4);
    }

    fn view_event(seq: u64, plugin: &str, view: &str, region: &str) -> Event {
        // A real event from the fixture session, made a view update.
        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/sessions/phase3-mock/session.jsonl"),
        )
        .unwrap();
        let mut e: Event = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        e.seq = seq;
        e.topic = "ui.view.updated".into();
        e.payload = json!({"plugin": plugin, "view": view, "region": region,
                           "title": format!("{view} title"), "tree": {"type": "text", "text": "x"}});
        e
    }

    #[test]
    fn view_rows_carry_the_id_and_the_pane_arguments() {
        let events = [
            view_event(1, "trajectory", "main", "main"),
            view_event(2, "pdh.tasks", "a", "global"),
            view_event(3, "pdh.tasks", "b", "global"),
        ];
        let t = Transcript::from_events(&events);
        let rows = view_rows(&t, true);
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["pdh.tasks/a", "pdh.tasks/b", "trajectory"]);
        assert_eq!(rows[2]["region"], "main");
        assert_eq!(rows[2]["title"], "main title");
        assert_eq!(
            rows[2]["pane"],
            json!(["--pane", "view", "trajectory", "--global"])
        );
        let text = table(&rows, &VIEW_COLUMNS);
        assert!(text.starts_with("ID"), "{text}");
        assert!(text.contains("pdh.tasks/b  b title"), "{text}");
    }
}
