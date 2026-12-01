# 0037: Tasks is a sidebar page; sessions get a todo checklist

Status: accepted (2026-11-30). Amends ADR 0022 (task list), 0032 (todos) and 0034 (GUI layout).

## Context
The `pdh.tasks` global view (ADR 0022/0032) held two things — subagent branches waiting to be merged and the suggestions agents file with `task.propose` (called "todos") — and was a side-panel tab opened by the header's "☑ Tasks · Pipelines" button. `task.add`/`task.done` also filed an agent's own work there. Sessions had no checklist of their own, so an agent's plan for a turn was invisible while it worked.

## Decision
- **Tasks** is the global list: suggestions and branches to merge. It is a centre page, like Archive and Settings, opened from a **☑ Tasks n** button under ◆ Main in the left sidebar (beside **⊟ Archive**, which moves there from the sessions list). The count is the view's title. The page draws the current session's `pdh.tasks` view full-width and has no composer. Tasks, Archive and Settings close each other; Esc, Close or switching to a session leaves the page. Without a session it says "Open a session to see tasks".
- The header loses its Tasks · Pipelines button. **Pipelines stays a side-panel tab** (◧, Cmd-Alt-B).
- In the tasks view, the section of agent suggestions is called **"Suggested · n"** and sits on top. The tool names (`task.propose/update/delete/list`) stay, so tool specs and the mock eval goldens don't change.
- **Todos** is a per-session checklist the agent writes and ticks off, like Claude Code's `TodoWrite`: plugin `plugins/todos` (`pdh.todos`), tool `todo.write {todos: [{content, active_form, status: pending|in_progress|completed}]}`. It replaces the whole list; it refuses an empty content, more than one in_progress item, or more than 50 items. It is stored in the plugin's per-session data folder (`$PDH_HOME/data/pdh.todos/<session>/todos.json`) and announced with `todo.updated {todos}`. Its result is a ☐/◐/☑ checklist. It is shown as:
  - a `right` view "Todos d/t", the first right-panel tab;
  - a one-line strip above the composer while something is unfinished (`◐ <active_form> · d/t ▸`), which opens that tab when clicked;
  - the tool call in the chat.
- `coding` and `main` mount `pdh.todos`, allow `todo.write` and no longer allow `task.add`. The `task.add` code stays so old tasks still render. `profiles/test/mock-coding.toml` is unchanged.

## Why a side tab and not a centre tab for todos
You glance at a checklist while the agent works. A centre tab would replace the chat, so the side panel and the strip keep it next to the conversation. The centre is for things that take over the view: Chat, Trajectory, Plan, and the Tasks, Archive and Settings pages.

## As built
- `clients/gui/src/tasks_page.rs`: `TasksState`, `open_tasks`/`close_tasks`, `tasks_title`, `tasks_view`, `pages_closed`, `todo_strip`, `todo_line`. `sidebar.rs` `page_buttons` (debug selectors `open-archive`, `open-tasks`). `panels.rs` `global_views` drops `pdh.tasks`. `layout.rs` `side_tabs` puts `pdh.todos/todos` first among the right views; `toggle_global` and `global_buttons` are gone.
- Opening a page from the sidebar focuses the window's root, because the composer that had the focus is hidden, and Esc must still reach the window.
- `pdh_client::Transcript.todos` folds the last `todo.updated`.
- The TUI is unchanged.
