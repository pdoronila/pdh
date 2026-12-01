# 0037: Tasks is a sidebar page; sessions get a todo checklist

Status: accepted (2026-11-30). Amends ADR 0022 (task list), 0032 (todos) and 0034 (GUI layout).

## Context
The `pdh.tasks` global view (ADR 0022/0032) held two things — subagent branches waiting to be merged and the suggestions agents file with `task.propose` (called "todos") — and was a side-panel tab opened by the header's "☑ Tasks · Pipelines" button. `task.add`/`task.done` also filed an agent's own work there. Sessions had no checklist of their own, so an agent's plan for a turn was invisible while it worked.

## Decision
- **Tasks** is the global list: suggestions and branches to merge. It is a centre page, like Archive and Settings, opened from a **☑ Tasks n** button under ◆ Main in the left sidebar (beside **⊟ Archive**, which moves there from the sessions list). The count is the view's title. The page draws the current session's `pdh.tasks` view full-width and has no composer. Tasks, Archive and Settings close each other; Esc, Close or switching to a session leaves the page. Without a session it says "Open a session to see tasks" (superseded by ADR 0038: the page reads the daemon's global host and works with no session open).
- The header loses its Tasks · Pipelines button. **Pipelines stays a side-panel tab** (◧, Cmd-Alt-B).
- In the tasks view, the section of agent suggestions is called **"Suggested · n"** and sits on top. The tool names (`task.propose/update/delete/list`) stay, so tool specs and the mock eval goldens don't change.
- **Todos** is a per-session checklist the agent writes and ticks off, like Claude Code's `TodoWrite`: plugin `plugins/todos` (`pdh.todos`), tool `todo.write {todos: [{content, active_form, status: pending|in_progress|completed}]}`. It replaces the whole list; it refuses an empty content, more than one in_progress item, or more than 50 items. It is stored in the plugin's per-session data folder (`$PDH_HOME/data/pdh.todos/<session>/todos.json`) and announced with `todo.updated {todos}`. Its result is a ☐/◐/☑ checklist. It is shown as:
  - a `main` view "Todos" (the count is its first line): a centre tab beside Chat, Trajectory and Plan, kept apart from the global Tasks page and the side panel (amended the same day: it was first a right-panel tab, which put a session's list in the panel that otherwise holds global things);
  - a one-line strip above the composer while something is unfinished (`◐ <active_form> · d/t ▸`), which opens the Todos tab when clicked;
  - the tool call in the chat.
- `coding` and `main` mount `pdh.todos`, allow `todo.write` and no longer allow `task.add`. The `task.add` code stays so old tasks still render. `profiles/test/mock-coding.toml` is unchanged.

## Why todos are a centre tab, apart from Tasks
Tasks are global and todos belong to one session, so they don't share UI: the checklist sits with the session's other views (Chat, Trajectory, Plan) as a centre tab, and the strip above the composer keeps its progress in sight while the chat shows. The Tasks, Archive and Settings pages also take the centre but are not session tabs.

## As built
- `clients/gui/src/tasks_page.rs`: `TasksState`, `open_tasks`/`close_tasks`, `tasks_title`, `tasks_view`, `pages_closed`, `todo_strip`, `todo_line`. `sidebar.rs` `page_buttons` (debug selectors `open-archive`, `open-tasks`). `panels.rs` `global_views` drops `pdh.tasks`. `layout.rs` `side_tabs` no longer orders Todos (it is a `main` view; the strip calls `open_todos`); `toggle_global` and `global_buttons` are gone.
- Opening a page from the sidebar focuses the window's root, because the composer that had the focus is hidden, and Esc must still reach the window.
- `pdh_client::Transcript.todos` folds the last `todo.updated`.
- The TUI is unchanged.
