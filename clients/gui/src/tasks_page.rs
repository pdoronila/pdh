//! The Tasks page (ADR 0037): the global task list (`pdh.tasks`, ADR
//! 0022/0032) — suggestions agents filed and branches waiting to be merged —
//! drawn full-width in place of the chat, opened from the sidebar's
//! "☑ Tasks" button. Like Settings and Archive it has no composer; Esc,
//! Close or switching to a session leaves it. The session's checklist
//! (`pdh.todos`) is a centre tab beside Chat, Trajectory and Plan
//! (ADR 0037), not a right-panel tab.
//!
//! The task list and the Pipelines tab are the daemon's global host's views
//! (ADR 0038): [`GlobalHost`] keeps that hidden session's id and its own
//! transcript, attached for the life of the connection, so both work with
//! no session open. `global` views from ordinary sessions are ignored.

use gpui::{AnyElement, Context, div, prelude::*, px};
use pdh_client::{Region, Transcript};

use crate::theme;
use crate::window::{Root, button, toned_button};

/// The global view the page shows.
pub(crate) const TASKS_PLUGIN: &str = "pdh.tasks";
pub(crate) const TASKS_VIEW: &str = "tasks";

/// The daemon's global host (ADR 0038, `session.global`).
#[derive(Default)]
pub(crate) struct GlobalHost {
    /// Its session id, once the daemon answered.
    pub id: Option<String>,
    /// Its events: the `global` views.
    pub transcript: Transcript,
    /// Attached on this connection (the bridge said so).
    pub attached: bool,
    /// An `AttachGlobal` is on its way.
    pub attaching: bool,
    /// Why the last attach failed: shown on the Tasks page until a retry
    /// (opening the page or a side tab, or its Retry button) succeeds.
    pub error: Option<String>,
    /// A `FindGlobal` retry (after a failed lookup) is on its way.
    pub finding: bool,
}

impl GlobalHost {
    /// Whether `session` is the global host.
    pub(crate) fn is(&self, session: &str) -> bool {
        self.id.as_deref() == Some(session)
    }

    /// Whether the global host draws `plugin`'s `view` (in region
    /// `global`): its buttons go there.
    pub(crate) fn has_view(&self, plugin: &str, view: &str) -> bool {
        let key = (plugin.to_owned(), view.to_owned());
        self.id.is_some()
            && self.transcript.views.contains_key(&key)
            && self
                .transcript
                .view_meta
                .get(&key)
                .map(|m| m.region)
                .unwrap_or_default()
                == Region::Global
    }
}

/// The Tasks page's state.
#[derive(Default)]
pub(crate) struct TasksState {
    /// The page is showing (in place of the chat).
    pub open: bool,
}

impl Root {
    /// The daemon named its global host (after each connect): attach it
    /// from where its transcript left off (from the start if it changed).
    pub(crate) fn global_found(&mut self, id: String) {
        if !self.global.is(&id) {
            self.global = crate::tasks_page::GlobalHost {
                id: Some(id.clone()),
                ..Default::default()
            };
        }
        self.global.finding = false;
        self.attach_global();
    }

    /// `session.global` failed: the Tasks page shows why, and the host is
    /// looked up again on its Retry or when the page or a side tab opens.
    pub(crate) fn global_not_found(&mut self, error: String) {
        if self.global.id.is_some() {
            return;
        }
        self.global.finding = false;
        self.global.error = Some(error);
    }

    /// Attaches the global host unless it is attached or an attach is on
    /// its way: after it was found, and again (a retry) when the Tasks page
    /// or a side tab opens after a failed attach.
    /// With no host yet after a failed lookup, looks it up again instead
    /// (once at a time).
    pub(crate) fn attach_global(&mut self) {
        let Some(id) = self.global.id.clone() else {
            if self.global.error.is_some() && !self.global.finding {
                self.global.finding = true;
                self.send(crate::bridge::Cmd::FindGlobal);
            }
            return;
        };
        if self.global.attached || self.global.attaching {
            return;
        }
        self.global.attaching = true;
        self.send(crate::bridge::Cmd::AttachGlobal {
            session: id,
            from_seq: self.global.transcript.next_seq(),
        });
    }

    /// The bridge's answer to `AttachGlobal`.
    pub(crate) fn global_attached(&mut self, session: String, result: Result<(), String>) {
        if !self.global.is(&session) {
            return;
        }
        self.global.attaching = false;
        match result {
            Ok(()) => {
                self.global.attached = true;
                self.global.error = None;
            }
            Err(e) => {
                self.global.attached = false;
                self.global.error = Some(e);
            }
        }
    }

    pub(crate) fn open_tasks(&mut self, cx: &mut Context<Self>) {
        self.tasks.open = true;
        self.automations.open = false;
        self.attach_global();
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
    /// the sidebar button: the global host's (ADR 0038).
    pub(crate) fn tasks_title(&self) -> String {
        self.region_views(Region::Global)
            .into_iter()
            .find(|(p, v, _)| p == TASKS_PLUGIN && v == TASKS_VIEW)
            .map_or_else(|| "Tasks".to_owned(), |(_, _, t)| t)
    }

    pub(crate) fn tasks_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let body = self.view_body_with(TASKS_PLUGIN, TASKS_VIEW, true, true, cx);
        let content = match (body, &self.global.error) {
            (None, Some(error)) => div()
                .debug_selector(|| "tasks-error".into())
                .flex_1()
                .flex()
                .flex_col()
                .gap_2()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_color(theme::dim())
                        .child(format!("The task list could not load: {error}")),
                )
                .child(
                    button("tasks-retry", "Retry", theme::dim())
                        .debug_selector(|| "tasks-retry".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.attach_global();
                            cx.notify();
                        })),
                )
                .into_any_element(),
            (Some(body), _) => div()
                .id("tasks-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .child(div().w_full().max_w(px(880.)).mx_auto().pb_6().child(body))
                .into_any_element(),
            (None, None) => {
                let text = if !self.global.attached {
                    "Connecting to the daemon's task list…"
                } else {
                    "Loading tasks…"
                };
                div()
                    .debug_selector(|| "tasks-empty".into())
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(theme::dim())
                    .child(
                        // The text as a selector too, so tests tell the two apart.
                        div().debug_selector(|| text.into()).child(text),
                    )
                    .into_any_element()
            }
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
                    .w_full()
                    .max_w(px(880.))
                    .mx_auto()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_lg().child(self.tasks_title()))
                    .child(
                        toned_button("tasks-close", "Close", "quiet")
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
        !self.archive.open && !self.prefs.open && !self.tasks.open && !self.automations.open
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
