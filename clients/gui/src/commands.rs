//! Composer commands and completions from the session's `command@1`
//! plugins (docs/adr/0014): `/` lists commands, `@` asks for completions,
//! and a command's result is carried out here (send, insert, note, or an
//! action a person could take). A mode action followed by a submit (a
//! plan's Approve, `/plan task`) goes out as one `session.mode_submit`, so
//! the text is never sent when the mode didn't change.

use gpui::{AnyElement, ClipboardItem, Context, SharedString, div, prelude::*, px};
use pdh_client::Item;
use pdh_client::pdh_protocol as proto;
use serde_json::{Value, json};

use crate::bridge::{Cmd, STALE_GUI};
use crate::markdown;
use crate::theme;
use crate::window::{Picker, Root};

/// What the composer's text is asking for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// `/name` with no space yet.
    Slash(String),
    /// A last word starting with `@`.
    Mention(String),
}

/// A key the popover handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopoverKey {
    Up,
    Down,
    Accept,
    Close,
}

/// One popover row.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub label: String,
    pub detail: String,
    pub accept: Accept,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Accept {
    /// Run `/name` now (no arguments expected).
    Run(String),
    /// Put this text in the composer (a command that takes arguments).
    Fill(String),
    /// Replace the last word with this.
    ReplaceWord(String),
}

/// The mode a `{action: {kind: "mode", mode}}` result asks for.
fn mode_action(result: &Value) -> Option<&str> {
    let action = result.get("action")?;
    (action["kind"] == "mode")
        .then(|| action["mode"].as_str())
        .flatten()
}

/// The trigger in `text`, if any.
pub fn trigger(text: &str) -> Option<Trigger> {
    if let Some(rest) = text.strip_prefix('/')
        && !rest.contains(char::is_whitespace)
    {
        return Some(Trigger::Slash(rest.to_owned()));
    }
    let word = text.rsplit(char::is_whitespace).next()?;
    word.strip_prefix('@')
        .map(|q| Trigger::Mention(q.to_owned()))
}

/// `/name args` split; None if `text` is not a command line.
pub fn parse(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix('/')?;
    if rest.starts_with('/') || rest.is_empty() {
        return None;
    }
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    Some((name.to_owned(), args.trim().to_owned()))
}

/// The commands matching `query`, best first: name prefix, then alias
/// prefix, then substring.
pub fn matching(commands: &[proto::CommandInfo], query: &str) -> Vec<Choice> {
    let q = query.to_lowercase();
    let mut scored: Vec<(u8, &proto::CommandInfo)> = commands
        .iter()
        .filter_map(|c| {
            let rank = if c.name.starts_with(&q) {
                0
            } else if c.aliases.iter().any(|a| a.starts_with(&q)) {
                1
            } else if c.name.contains(&q) || c.summary.to_lowercase().contains(&q) {
                2
            } else {
                return None;
            };
            Some((rank, c))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name.cmp(&b.1.name)));
    scored
        .into_iter()
        .map(|(_, c)| Choice {
            label: if c.args.is_empty() {
                format!("/{}", c.name)
            } else {
                format!("/{} {}", c.name, c.args)
            },
            detail: c.summary.clone(),
            accept: if c.args.is_empty() {
                Accept::Run(c.name.clone())
            } else {
                Accept::Fill(format!("/{} ", c.name))
            },
        })
        .collect()
}

impl Root {
    /// The popover rows for the composer's current text.
    pub(crate) fn choices(&self, text: &str) -> Vec<Choice> {
        if self.popover_closed.as_deref() == Some(text) {
            return Vec::new();
        }
        match trigger(text) {
            Some(Trigger::Slash(q)) if self.commands_for == self.current => {
                matching(&self.commands, &q)
            }
            Some(Trigger::Mention(q)) if self.completion_query.as_deref() == Some(q.as_str()) => {
                self.completions
                    .iter()
                    .map(|c| Choice {
                        label: c.label.clone(),
                        detail: c.detail.clone(),
                        accept: Accept::ReplaceWord(c.insert.clone()),
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Asks for what the new text needs (the command list once per
    /// session, completions per query).
    pub(crate) fn composer_changed(&mut self, text: &str) {
        self.popover_sel = 0;
        let Some(session) = self.current.clone() else {
            return;
        };
        match trigger(text) {
            Some(Trigger::Slash(_)) if self.commands_for.as_deref() != Some(session.as_str()) => {
                self.send(Cmd::ListCommands { session });
            }
            Some(Trigger::Mention(q)) if self.completion_query.as_deref() != Some(q.as_str()) => {
                self.send(Cmd::Complete {
                    session,
                    prefix: "@".into(),
                    query: q,
                });
            }
            _ => {}
        }
    }

    /// Takes a popover row.
    pub(crate) fn accept(&mut self, choice: &Choice, cx: &mut Context<Self>) {
        match &choice.accept {
            Accept::Run(name) => {
                self.composer.update(cx, |c, cx| c.set_text("", cx));
                self.run_command(name.clone(), String::new());
            }
            Accept::Fill(text) => {
                let text = text.clone();
                self.composer.update(cx, |c, cx| c.set_text(&text, cx));
            }
            Accept::ReplaceWord(insert) => {
                let text = self.composer.read(cx).text().to_owned();
                let cut = text.rfind(char::is_whitespace).map_or(0, |i| i + 1);
                let new = format!("{}{insert}", &text[..cut]);
                self.composer.update(cx, |c, cx| c.set_text(&new, cx));
            }
        }
        cx.notify();
    }

    /// Whether `name` (or an alias) is a known command of this session.
    pub(crate) fn knows(&self, name: &str) -> bool {
        self.commands_for == self.current
            && self
                .commands
                .iter()
                .any(|c| c.name == name || c.aliases.iter().any(|a| a == name))
    }

    pub(crate) fn run_command(&mut self, name: String, args: String) {
        let Some(session) = self.current.clone() else {
            return;
        };
        let context = self.command_context();
        self.status = format!("/{name}");
        self.send(Cmd::RunCommand {
            session,
            name,
            args,
            context,
        });
    }

    /// What commands get to know: the turns and the last answer.
    fn command_context(&self) -> Value {
        let Some(t) = self.transcript() else {
            return json!({});
        };
        let turns: Vec<Value> = t
            .turns
            .iter()
            .filter(|t| t.number > 0)
            .map(|t| json!({ "number": t.number, "user": t.user }))
            .collect();
        let last_answer = t
            .turns
            .iter()
            .rev()
            .flat_map(|t| t.items.iter().rev())
            .find_map(|i| match i {
                Item::Text { text, .. } if !text.is_empty() => Some(text.clone()),
                _ => None,
            });
        let current = self.current.as_deref().unwrap_or_default();
        json!({
            "session": current,
            "turns": turns,
            "last_answer": last_answer,
            "agent": self.agent.get(current),
            "model": self.model.get(current),
        })
    }

    /// Carries out a command's result.
    pub(crate) fn command_result(&mut self, result: Value, cx: &mut Context<Self>) {
        // A list of results is carried out in order; "this mode, then
        // send this" is one step.
        if let Value::Array(list) = result {
            let mut items = list.into_iter().peekable();
            while let Some(r) = items.next() {
                let text = items.peek().and_then(|n| n["submit"].as_str());
                if let (Some(mode), Some(text)) = (mode_action(&r), text) {
                    let (mode, text) = (mode.to_owned(), text.to_owned());
                    items.next();
                    self.mode_submit(mode, text, cx);
                    continue;
                }
                self.command_result(r, cx);
            }
            cx.notify();
            return;
        }
        if let Some(text) = result["submit"].as_str() {
            let text = text.to_owned();
            self.composer.update(cx, |c, cx| c.set_text(&text, cx));
            // While a turn runs, a command's message waits its turn.
            self.submit_as(proto::When::Queue, cx);
        } else if let Some(text) = result["insert"].as_str() {
            let text = text.to_owned();
            self.composer.update(cx, |c, cx| c.set_text(&text, cx));
        } else if let Some(note) = result["note"].as_str() {
            self.note = Some(note.to_owned());
        } else if let Some(action) = result.get("action") {
            self.command_action(action, cx);
        }
        cx.notify();
    }

    /// Sets the mode, then sends `text`. The text waits in the composer
    /// until the daemon took it (`Update::Submitted`), so a failure loses
    /// nothing.
    fn mode_submit(&mut self, mode: String, text: String, cx: &mut Context<Self>) {
        let Some(session) = self.current.clone() else {
            return;
        };
        self.composer.update(cx, |c, cx| c.set_text(&text, cx));
        self.status = format!("mode → {mode}, sending…");
        self.send(Cmd::ModeSubmit {
            session,
            mode,
            text,
        });
    }

    fn command_action(&mut self, a: &Value, cx: &mut Context<Self>) {
        let text = |k: &str| a[k].as_str().map(str::to_owned);
        // A task's session (ADR 0022), also from the Tasks page with no
        // session open (ADR 0038).
        if a["kind"] == "open-session" {
            if let Some(id) = text("session") {
                self.switch_to(&id, cx);
            }
            return;
        }
        let Some(session) = self.current.clone() else {
            return;
        };
        match a["kind"].as_str().unwrap_or_default() {
            "new" | "clear" => {
                // Same workspace and profile as this session.
                let info = self.info(&session).cloned();
                match info.and_then(|s| Some((s.profile?, s.workspace?))) {
                    Some((profile, workspace)) => {
                        self.send(Cmd::Create {
                            profile,
                            workspace,
                            agent: self.agent.get(&session).cloned(),
                            title: text("title"),
                            patches: Vec::new(),
                            codemax: self.settings.get(&session).map(|s| s.codemax),
                            code_mode: self.settings.get(&session).map(|s| s.code_mode),
                        });
                        self.status = "starting a new session…".into();
                    }
                    None => self.status = "use + New: this session's profile is unknown".into(),
                }
            }
            "fork" => {
                let turn = a["turn"].as_u64().unwrap_or(0);
                self.after_fork = Some((text("submit"), text("insert")));
                self.send(Cmd::Fork { session, turn });
                self.status = format!("forking at turn {turn}…");
            }
            "rename" => {
                if let Some(title) = text("title") {
                    self.send(Cmd::Rename { session, title });
                }
            }
            "agent" => match text("name") {
                Some(name) => self.send(Cmd::SetAgent { session, name }),
                None => {
                    self.picker = Some(Picker::Agent);
                    self.send(Cmd::ListAgents {
                        session: Some(session),
                    });
                }
            },
            "model" => match text("provider") {
                Some(provider) => self.send(Cmd::SetModel {
                    session,
                    provider,
                    model: text("model"),
                }),
                None => {
                    self.picker = Some(Picker::Model);
                    self.send(Cmd::ListModels { session });
                }
            },
            "cancel" => self.stop(),
            "copy" => {
                if let Some(t) = text("text") {
                    cx.write_to_clipboard(ClipboardItem::new_string(t));
                    self.status = "copied".into();
                }
            }
            "panel" => {
                self.ui.panels_open = !self.ui.panels_open;
                self.save_ui();
            }
            "mode" => match text("mode") {
                Some(mode) => self.send(Cmd::Configure {
                    session,
                    mode: Some(mode),
                    toggle_patch: None,
                    refresh: false,
                    codemax: None,
                    code_mode: None,
                }),
                None => self.cycle_mode(),
            },
            "patch" => match text("name") {
                Some(name) => self.send(Cmd::Configure {
                    session,
                    mode: None,
                    toggle_patch: Some(name),
                    refresh: false,
                    codemax: None,
                    code_mode: None,
                }),
                // Agents pick their patches (ADR 0034): no picker.
                None => {
                    self.note = Some(
                        "Agents pick their own patches now (`patches = [...]` in the agent). \
                         `/patch <name>` still switches one for this session."
                            .into(),
                    );
                }
            },
            "refresh" => self.send(Cmd::Configure {
                session,
                mode: None,
                toggle_patch: None,
                refresh: true,
                codemax: None,
                code_mode: None,
            }),
            // `/codemode [on|off]` (ADR 0030); no `on` switches it.
            "code_mode" => self.set_code_mode(a["on"].as_bool()),
            "open" => {
                if let Some(path) = text("path") {
                    cx.open_with_system(std::path::Path::new(&path));
                    self.status = format!("opened {path}");
                }
            }
            other => {
                self.status = format!("unknown command action {other:?}");
                self.note = Some(format!(
                    "This window doesn't understand the `{other}` action. {STALE_GUI}"
                ));
            }
        }
    }

    /// Tab while the popover is open (the other keys arrive as composer
    /// events or actions, see [`Self::popover_step`]). True if used.
    pub(crate) fn popover_keys(&mut self, k: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if k.key != "tab" || k.modifiers.platform || k.modifiers.control || k.modifiers.alt {
            return false;
        }
        self.popover_step(PopoverKey::Accept, cx)
    }

    /// Moves, accepts or closes the popover. False when no popover is open,
    /// so the key keeps its usual meaning.
    pub(crate) fn popover_step(&mut self, key: PopoverKey, cx: &mut Context<Self>) -> bool {
        let text = self.composer.read(cx).text().to_owned();
        let choices = self.choices(&text);
        if choices.is_empty() {
            return false;
        }
        let last = choices.len() - 1;
        match key {
            PopoverKey::Up => self.popover_sel = self.popover_sel.min(last).saturating_sub(1),
            PopoverKey::Down => self.popover_sel = (self.popover_sel + 1).min(last),
            PopoverKey::Accept => {
                let choice = choices[self.popover_sel.min(last)].clone();
                self.accept(&choice, cx);
            }
            PopoverKey::Close => self.popover_closed = Some(text),
        }
        cx.notify();
        true
    }

    /// The popover above the composer, if the text calls for one.
    pub(crate) fn popover_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let text = self.composer.read(cx).text().to_owned();
        let choices = self.choices(&text);
        if choices.is_empty() {
            return None;
        }
        let sel = self.popover_sel.min(choices.len() - 1);
        let mut list = div()
            .id("popover")
            .mx_3()
            .max_h(px(260.))
            .overflow_y_scroll()
            .p_1()
            .rounded_md()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col();
        for (i, choice) in choices.into_iter().enumerate() {
            let c = choice.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("choice-{i}")))
                    .flex()
                    .gap_3()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(i == sel, |d| d.bg(theme::surface()))
                    .hover(|s| s.bg(theme::surface()))
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme::accent())
                            .child(choice.label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme::dim())
                            .child(choice.detail),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.accept(&c, cx))),
            );
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(list)
                .child(
                    div()
                        .mx_3()
                        .text_xs()
                        .text_color(theme::dim())
                        .child("↑↓ choose · Tab or Enter accept · Esc close"),
                )
                .into_any_element(),
        )
    }

    /// A command's note (e.g. `/help`), above the composer until closed.
    pub(crate) fn note_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let note = self.note.as_ref()?;
        Some(
            div()
                .mx_3()
                .mb_1()
                .p_3()
                .rounded_md()
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(markdown::render(note, "note")),
                )
                .child(
                    div()
                        .id("note-close")
                        .flex_none()
                        .text_color(theme::dim())
                        .cursor_pointer()
                        .child("✕")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.note = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(name: &str, aliases: &[&str], args: &str) -> proto::CommandInfo {
        proto::CommandInfo {
            name: name.into(),
            aliases: aliases.iter().map(|a| (*a).to_owned()).collect(),
            summary: format!("{name} things"),
            args: args.into(),
            category: String::new(),
            plugin: "p".into(),
        }
    }

    #[test]
    fn triggers_and_parsing() {
        assert_eq!(trigger("/ret"), Some(Trigger::Slash("ret".into())));
        assert_eq!(trigger("/title x"), None);
        assert_eq!(
            trigger("look at @src/ma"),
            Some(Trigger::Mention("src/ma".into()))
        );
        assert_eq!(trigger("mail me@"), None, "only a word that starts with @");
        assert_eq!(trigger("hello"), None);
        assert_eq!(
            parse("/title  Calc fix "),
            Some(("title".into(), "Calc fix".into()))
        );
        assert_eq!(parse("//not a command"), None);
        assert_eq!(parse("plain"), None);
    }

    #[test]
    fn commands_match_names_then_aliases_then_text() {
        let list = [
            cmd("retry", &[], ""),
            cmd("title", &["rename"], "<title>"),
            cmd("review", &[], "[focus]"),
        ];
        let names: Vec<String> = matching(&list, "re").into_iter().map(|c| c.label).collect();
        assert_eq!(names, ["/retry", "/review [focus]", "/title <title>"]);
        let title = &matching(&list, "ti")[0];
        assert_eq!(
            title.accept,
            Accept::Fill("/title ".into()),
            "takes arguments: fill"
        );
        assert_eq!(
            matching(&list, "retry")[0].accept,
            Accept::Run("retry".into())
        );
    }
}
