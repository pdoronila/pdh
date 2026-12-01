//! The Tasks page (ADR 0037): the global task list (`pdh.tasks`, ADR
//! 0022/0032) — suggestions agents filed and branches waiting to be merged —
//! drawn full-width in place of the chat, opened from the sidebar's
//! "☑ Tasks" button. Like Settings and Archive it has no composer; Esc,
//! Close or switching to a session leaves it. The session's checklist
//! (`pdh.todos`) is a centre tab beside Chat, Trajectory and Plan
//! (ADR 0037), not a right-panel tab.

use gpui::{AnyElement, Context, div, prelude::*};
use pdh_client::Region;

use crate::theme;
use crate::window::{Root, button};

/// The global view the page shows.
pub(crate) const TASKS_PLUGIN: &str = "pdh.tasks";
pub(crate) const TASKS_VIEW: &str = "tasks";

/// The Tasks page's state.
#[derive(Default)]
pub(crate) struct TasksState {
    /// The page is showing (in place of the chat).
    pub open: bool,
}

impl Root {
    pub(crate) fn open_tasks(&mut self, cx: &mut Context<Self>) {
        self.tasks.open = true;
        if self.prefs.open {
            self.close_settings(cx);
        }
        self.archive.open = false;
        // The page takes the centre: a main tab (Trajectory, Plan) yields.
        self.main_tab = None;
        cx.notify();
    }

    /// A page hides the composer, which had the focus: keys (Esc) go to
    /// the window again.
    pub(crate) fn focus_root(&self, window: &mut gpui::Window) {
        self.focus.focus(window);
    }

    pub(crate) fn close_tasks(&mut self, cx: &mut Context<Self>) {
        self.tasks.open = false;
        cx.notify();
    }

    /// The task list's title ("Tasks 3" when something needs you), for
    /// the sidebar button.
    pub(crate) fn tasks_title(&self) -> String {
        self.region_views(Region::Global)
            .into_iter()
            .find(|(p, v, _)| p == TASKS_PLUGIN && v == TASKS_VIEW)
            .map_or_else(|| "Tasks".to_owned(), |(_, _, t)| t)
    }

    pub(crate) fn tasks_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let content = match self.view_body_with(TASKS_PLUGIN, TASKS_VIEW, true, cx) {
            Some(body) => div()
                .id("tasks-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_3()
                .child(body)
                .into_any_element(),
            None => div()
                .debug_selector(|| "tasks-empty".into())
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::dim())
                .child("Open a session to see tasks")
                .into_any_element(),
        };
        div()
            .id("tasks-page")
            .debug_selector(|| "tasks-page".into())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .px_6()
            .py_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_lg().child(self.tasks_title()))
                    .child(
                        button("tasks-close", "Close", theme::dim())
                            .debug_selector(|| "tasks-close".into())
                            .on_click(cx.listener(|this, _, _, cx| this.close_tasks(cx))),
                    ),
            )
            .child(content)
            .into_any_element()
    }
}

impl Root {
    /// No centre page (Settings, Archive, Tasks) is showing: the session's
    /// prompt is.
    pub(crate) fn pages_closed(&self) -> bool {
        !self.archive.open && !self.prefs.open && !self.tasks.open
    }

    /// The session checklist's one line above the composer (ADR 0037),
    /// while something on it is unfinished: the active item and done/total.
    /// A click opens the centre Todos tab.
    pub(crate) fn todo_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let line = todo_line(&self.transcript()?.todos)?;
        Some(
            div()
                .id("todo-strip")
                .debug_selector(|| "todo-strip".into())
                .flex_none()
                .mx_3()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .text_xs()
                .text_color(theme::dim())
                .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(line)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_todos(cx);
                }))
                .into_any_element(),
        )
    }
}

/// The session's checklist (plugins/todos), a centre tab beside Chat.
const TODOS_PLUGIN: &str = "pdh.todos";
const TODOS_VIEW: &str = "todos";

impl Root {
    /// Opens the Todos centre tab (the strip's click) in the chat's place.
    pub(crate) fn open_todos(&mut self, cx: &mut Context<Self>) {
        let shown = self
            .main_views()
            .iter()
            .any(|(p, v, _)| p == TODOS_PLUGIN && v == TODOS_VIEW);
        if shown {
            self.main_tab = Some((TODOS_PLUGIN.to_owned(), TODOS_VIEW.to_owned()));
            cx.notify();
        }
    }
}

/// The strip's text, or nothing when every item is done (or none exist).
pub(crate) fn todo_line(todos: &[pdh_client::TodoItem]) -> Option<String> {
    use pdh_client::TodoStatus;
    let done = todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    if done == todos.len() {
        return None;
    }
    let total = todos.len();
    let (mark, text) = match todos.iter().find(|t| t.status == TodoStatus::InProgress) {
        Some(t) => ("◐", t.active_form.as_str()),
        None => (
            "☐",
            todos
                .iter()
                .find(|t| t.status != TodoStatus::Completed)
                .map_or("", |t| t.content.as_str()),
        ),
    };
    Some(format!("{mark} {text} · {done}/{total} ▸"))
}

#[cfg(test)]
mod tests {
    use super::todo_line;
    use pdh_client::{TodoItem, TodoStatus};

    fn item(content: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            content: content.into(),
            active_form: format!("{content}ing"),
            status,
        }
    }

    #[test]
    fn todo_line_shows_the_active_item_and_progress() {
        assert_eq!(todo_line(&[]), None);
        let all_done = [item("Test", TodoStatus::Completed)];
        assert_eq!(todo_line(&all_done), None);
        let list = [
            item("Build", TodoStatus::Completed),
            item("Test", TodoStatus::InProgress),
            item("Ship", TodoStatus::Pending),
        ];
        assert_eq!(todo_line(&list).as_deref(), Some("◐ Testing · 1/3 ▸"));
        let idle = [
            item("Build", TodoStatus::Completed),
            item("Ship", TodoStatus::Pending),
        ];
        assert_eq!(todo_line(&idle).as_deref(), Some("☐ Ship · 1/2 ▸"));
    }
}
