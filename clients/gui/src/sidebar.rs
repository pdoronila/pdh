//! The session list: subagents nested under their parents, activity, unread
//! marks, workspace and age; hover to rename and delete
//! (✕ asks "Delete?" first; a second click removes the session and its log).

use gpui::{Context, Focusable, SharedString, div, prelude::*, px};
use pdh_client::pdh_protocol::SessionInfo;
use pdh_client::sessions::{self, Activity};

use crate::bridge::Cmd;
use crate::input::{InputEvent, TextInput};
use crate::theme;
use crate::window::Root;

impl Root {
    pub(crate) fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list =
            div()
                .id("sidebar")
                .w(px(self.ui.sidebar_width))
                .flex_none()
                .h_full()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_px()
                .p_2()
                .bg(theme::surface())
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .px_2()
                        .pb_2()
                        .child(div().text_color(theme::accent()).child("Sessions"))
                        .child(
                            div()
                                .id("sidebar-new")
                                .px_2()
                                .rounded_md()
                                .text_color(theme::dim())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
                                .child("+")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_new_session(window, cx)
                                })),
                        ),
                );
        if self.sessions.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .text_xs()
                    .text_color(theme::dim())
                    .child("No sessions yet. Cmd-N starts one."),
            );
        }
        for s in &self.sessions {
            list = list.child(self.row(s, cx));
        }
        list
    }

    fn row(
        &self,
        s: &pdh_client::pdh_protocol::SessionInfo,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = s.session_id.clone();
        let depth = sessions::depth(&self.sessions, s);
        let activity = sessions::activity(&self.sessions, &self.transcripts, &id);
        let (mark, color) = match activity {
            Activity::Running => ("●", theme::green()),
            Activity::Waiting => ("?", theme::yellow()),
            Activity::Failed => ("✗", theme::red()),
            Activity::Idle => ("○", theme::accent()),
            Activity::Stopped => ("·", theme::dim()),
        };
        let current = self.current.as_deref() == Some(id.as_str());
        let hovered = self.hovered_row.as_deref() == Some(id.as_str());
        let title = s.title.clone().unwrap_or_else(|| "(new session)".into());
        let meta = [
            s.workspace
                .as_ref()
                .and_then(|w| w.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
            s.updated.as_deref().and_then(ago),
            s.forked_from.as_ref().map(|_| "fork".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let unread = self.unread.get(&id).copied();
        let renaming = self
            .renaming
            .as_ref()
            .filter(|(r, _, _)| *r == id)
            .map(|(_, input, _)| input.clone());
        let (hover_id, click_id) = (id.clone(), id.clone());
        div()
            .id(SharedString::from(format!("session-{id}")))
            .flex()
            .gap_2()
            .pl(px(8. + 14. * depth as f32))
            .pr_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .when(current, |d| d.bg(theme::raised()))
            .hover(|st| st.bg(theme::raised()))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_row = Some(hover_id.clone());
                } else {
                    if this.hovered_row.as_deref() == Some(hover_id.as_str()) {
                        this.hovered_row = None;
                    }
                    if this.confirm_delete.as_deref() == Some(hover_id.as_str()) {
                        this.confirm_delete = None;
                    }
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, _, cx| this.switch_to(&click_id, cx)))
            .child(div().pt(px(1.)).text_color(color).child(mark))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(match renaming {
                        Some(input) => div().child(input).into_any_element(),
                        None => div()
                            .truncate()
                            .when(depth > 0, |d| d.text_color(theme::dim()))
                            .child(title)
                            .into_any_element(),
                    })
                    .when(!meta.is_empty(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(theme::dim())
                                .child(meta),
                        )
                    }),
            )
            .children(unread.map(|failed| {
                div()
                    .pt(px(1.))
                    .text_color(if failed {
                        theme::red()
                    } else {
                        theme::accent()
                    })
                    .child("•")
            }))
            .when(hovered && self.renaming.is_none(), |d| {
                let (rename_id, delete_id) = (id.clone(), id.clone());
                let confirming = self.confirm_delete.as_deref() == Some(id.as_str());
                d.child(
                    div()
                        .id(SharedString::from(format!("rename-{id}")))
                        .text_color(theme::dim())
                        .hover(|s| s.text_color(theme::fg()))
                        .child("✎")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.start_rename(&rename_id, window, cx);
                        })),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("delete-{id}")))
                        .when(confirming, |d| d.text_color(theme::red()).child("Delete?"))
                        .when(!confirming, |d| {
                            d.text_color(theme::dim())
                                .hover(|s| s.text_color(theme::red()))
                                .child("✕")
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.delete_clicked(&delete_id, cx);
                        })),
                )
            })
    }

    /// ✕ asks first; clicking "Delete?" deletes.
    pub(crate) fn delete_clicked(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.confirm_delete.as_deref() == Some(id) {
            self.confirm_delete = None;
            self.delete_session(id, cx);
        } else {
            self.confirm_delete = Some(id.to_owned());
            cx.notify();
        }
    }

    /// Deletes a session on the daemon and drops it (and its subagents)
    /// from the list right away, without waiting for the refresh.
    pub(crate) fn delete_session(&mut self, id: &str, cx: &mut Context<Self>) {
        self.send(Cmd::Delete(id.to_owned()));
        let removed = remove_with_subagents(&mut self.sessions, id);
        for gone in &removed {
            self.transcripts.remove(gone);
            self.unread.remove(gone);
            self.agent.remove(gone);
            self.model.remove(gone);
            self.drafts.remove(gone);
            if self.ui.last_session.as_deref() == Some(gone.as_str()) {
                self.ui.last_session = None;
            }
        }
        if self.hovered_row.as_deref() == Some(id) {
            self.hovered_row = None;
        }
        let was_current = self.current.as_ref().is_some_and(|c| removed.contains(c));
        if was_current {
            self.current = None;
            let next = self
                .sessions
                .iter()
                .find(|s| s.parent.is_none())
                .map(|s| s.session_id.clone());
            match next {
                Some(next) => self.switch_to(&next, cx),
                None => self.composer.update(cx, |c, cx| c.set_text("", cx)),
            }
        }
        self.save_ui();
        self.status = "session deleted".into();
        cx.notify();
    }

    fn start_rename(&mut self, id: &str, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let title = sessions::title_of(&self.sessions, id);
        let input = cx.new(|cx| {
            let mut i = TextInput::new("Title", false, cx);
            i.set_text(&title, cx);
            i
        });
        let session = id.to_owned();
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input, e: &InputEvent, window, cx| {
                if let InputEvent::Submit = e {
                    let title = input.read(cx).text().trim().to_owned();
                    this.send(Cmd::Rename {
                        session: session.clone(),
                        title,
                    });
                    this.renaming = None;
                    this.focus_composer(window, cx);
                    cx.notify();
                }
            },
        );
        input.read(cx).focus_handle(cx).focus(window);
        self.renaming = Some((id.to_owned(), input, sub));
        cx.notify();
    }
}

/// Removes `id` and its subagent sessions (any depth) from `list`; the ids
/// removed, `id` first if it was there.
pub(crate) fn remove_with_subagents(list: &mut Vec<SessionInfo>, id: &str) -> Vec<String> {
    let doomed: Vec<String> = list
        .iter()
        .filter(|s| s.session_id == id || sessions::descends_from(list, &s.session_id, id))
        .map(|s| s.session_id.clone())
        .collect();
    list.retain(|s| !doomed.contains(&s.session_id));
    doomed
}

/// "3m", "2h", "5d" since an RFC 3339 time.
fn ago(ts: &str) -> Option<String> {
    let then = chrono::DateTime::parse_from_rfc3339(ts).ok()?;
    let secs = (chrono::Utc::now() - then.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    Some(match secs {
        0..60 => "now".into(),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    })
}

#[cfg(test)]
mod tests {
    use super::{ago, remove_with_subagents};
    use pdh_client::pdh_protocol::{SessionInfo, SessionState};

    fn info(id: &str, parent: Option<&str>) -> SessionInfo {
        SessionInfo {
            session_id: id.into(),
            title: None,
            profile: None,
            workspace: None,
            state: SessionState::Stopped,
            head: None,
            updated: None,
            turns: 0,
            forked_from: None,
            parent: parent.map(str::to_owned),
        }
    }

    #[test]
    fn deleting_a_session_drops_its_subagents_too() {
        let mut list = vec![
            info("a", None),
            info("a1", Some("a")),
            info("a11", Some("a1")),
            info("b", None),
            info("b1", Some("b")),
        ];
        let removed = remove_with_subagents(&mut list, "a");
        assert_eq!(removed, ["a", "a1", "a11"]);
        let left: Vec<_> = list.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(left, ["b", "b1"]);
        // A subagent alone leaves its parent; an unknown id changes nothing.
        assert_eq!(remove_with_subagents(&mut list, "b1"), ["b1"]);
        assert!(remove_with_subagents(&mut list, "zz").is_empty());
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn ages_are_short() {
        let now = chrono::Utc::now();
        assert_eq!(ago(&now.to_rfc3339()).as_deref(), Some("now"));
        let earlier = now - chrono::Duration::minutes(90);
        assert_eq!(ago(&earlier.to_rfc3339()).as_deref(), Some("1h"));
        assert_eq!(ago("not a time"), None);
    }
}
