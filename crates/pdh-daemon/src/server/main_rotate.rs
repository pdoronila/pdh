//! Starting a fresh main session (ADR 0023, "Starting a fresh main session"):
//! `session.main.new` retires the current main session (role
//! `main-previous`, archived) and starts a new one whose first context is a
//! short, deterministic handoff: what the old one delegated, what waits on
//! you, its open tasks and todos, and the last few messages. No model call:
//! it is free, instant and predictable, and the old log stays in the Archive.

use std::path::PathBuf;

use pdh_protocol as proto;
use serde_json::json;

use super::sessions::{MAIN_LOCK, Sessions, scan_events};
use crate::DaemonError;

/// The role file of a main session that was replaced.
pub const PREVIOUS_ROLE: &str = "main-previous";

/// The whole digest's cap, in chars.
const MAX_DIGEST: usize = 3_000;
const MAX_SESSIONS: usize = 12;
const MAX_TASKS: usize = 10;
const MAX_USER: usize = 5;
const USER_CHARS: usize = 200;
const ASSISTANT_CHARS: usize = 600;
/// Per-section caps, in chars.
const SESSIONS_CHARS: usize = 1_200;
const TASKS_CHARS: usize = 700;
const CONVERSATION_CHARS: usize = 1_700;

const FOOTER: &str = "Its full log stays readable in the Archive.";

/// A session the old main session handed work to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Delegated {
    pub id: String,
    pub title: Option<String>,
    pub workspace: Option<String>,
    /// What it is doing now (`waiting for you: …`, `thinking`, a tool).
    pub doing: Option<String>,
    /// How its last turn ended.
    pub outcome: Option<String>,
    /// Its last activity (RFC 3339), for the order.
    pub updated: Option<String>,
}

/// What the handoff is built from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HandoffInput {
    pub old_id: String,
    pub delegated: Vec<Delegated>,
    /// Open tasks it added (`title (status)`).
    pub tasks: Vec<String>,
    /// Open todos it proposed.
    pub todos: Vec<String>,
    /// Every `session.user` text, oldest first (handbacks and plan
    /// approvals are skipped here).
    pub user: Vec<String>,
    /// Its last non-empty answer.
    pub assistant: Option<String>,
}

/// The handoff note: short Markdown, at most [`MAX_DIGEST`] chars, empty
/// sections left out.
pub fn handoff_digest(input: &HandoffInput) -> String {
    let header = format!("Handoff from the previous main session ({}):", input.old_id);
    let mut sections: Vec<String> = Vec::new();

    let mut delegated = input.delegated.clone();
    delegated.sort_by(|a, b| b.updated.cmp(&a.updated));
    delegated.truncate(MAX_SESSIONS);
    let waiting = |d: &Delegated| {
        d.doing
            .as_deref()
            .is_some_and(|x| x.starts_with("waiting for you"))
    };
    let line = |d: &Delegated| {
        let state = d
            .doing
            .clone()
            .or_else(|| d.outcome.as_ref().map(|o| format!("last turn {o}")))
            .unwrap_or_else(|| "idle".into());
        let title = d.title.as_deref().unwrap_or("untitled");
        let place = d
            .workspace
            .as_deref()
            .map(|w| format!(" in {w}"))
            .unwrap_or_default();
        one_line(&format!("- \"{title}\" ({}){place}: {state}", d.id), 240)
    };
    let pending: Vec<String> = delegated.iter().filter(|d| waiting(d)).map(line).collect();
    if !pending.is_empty() {
        sections.push(capped(
            "**Waiting for your approval:**",
            &pending,
            SESSIONS_CHARS / 2,
        ));
    }
    let rest: Vec<String> = delegated.iter().filter(|d| !waiting(d)).map(line).collect();
    if !rest.is_empty() {
        sections.push(capped(
            "**Sessions it handed work to:**",
            &rest,
            SESSIONS_CHARS,
        ));
    }

    let bullets = |items: &[String]| -> Vec<String> {
        items
            .iter()
            .take(MAX_TASKS)
            .map(|t| one_line(&format!("- {t}"), 160))
            .collect()
    };
    if !input.tasks.is_empty() {
        sections.push(capped(
            "**Open tasks:**",
            &bullets(&input.tasks),
            TASKS_CHARS,
        ));
    }
    if !input.todos.is_empty() {
        sections.push(capped(
            "**Open todos:**",
            &bullets(&input.todos),
            TASKS_CHARS,
        ));
    }

    let user: Vec<&String> = input.user.iter().filter(|t| written_by_you(t)).collect();
    let mut said: Vec<String> = user
        .iter()
        .skip(user.len().saturating_sub(MAX_USER))
        .map(|t| one_line(&format!("- you: {t}"), USER_CHARS + 7))
        .collect();
    if let Some(answer) = input
        .assistant
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        said.push(one_line(
            &format!("- its last answer: {answer}"),
            ASSISTANT_CHARS + 19,
        ));
    }
    if !said.is_empty() {
        sections.push(capped(
            "**Recent conversation:**",
            &said,
            CONVERSATION_CHARS,
        ));
    }

    let mut out = header;
    let room = MAX_DIGEST.saturating_sub(FOOTER.len() + 2);
    for section in sections {
        let next = out.chars().count() + 2 + section.chars().count();
        if next > room {
            break;
        }
        out.push_str("\n\n");
        out.push_str(&section);
    }
    if out.contains("\n\n") {
        out.push_str("\n\n");
    } else {
        out.push_str("\n\nNothing open was left.\n\n");
    }
    out.push_str(FOOTER);
    out
}

/// A message the person typed: not a delegated session's result coming
/// back, nor codemax's plan approval.
fn written_by_you(text: &str) -> bool {
    let t = text.trim_start();
    !t.is_empty() && !t.starts_with("↩ [Session") && !t.starts_with("The plan is approved")
}

/// `text` on one line, at most `max` chars (an ellipsis when cut).
fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// `title` then as many `lines` as fit in `max` chars, with a "… and n
/// more" when some don't.
fn capped(title: &str, lines: &[String], max: usize) -> String {
    let mut out = title.to_owned();
    for (i, line) in lines.iter().enumerate() {
        if out.chars().count() + 1 + line.chars().count() > max {
            out.push_str(&format!("\n- … and {} more", lines.len() - i));
            break;
        }
        out.push('\n');
        out.push_str(line);
    }
    out
}

impl Sessions {
    /// `session.main.new`: a fresh main session; the current one, if any,
    /// is retired and archived (see the module doc).
    pub async fn main_new(
        &self,
        profile: Option<PathBuf>,
    ) -> Result<proto::MainRotated, proto::RpcError> {
        let _once = MAIN_LOCK.lock().await;
        let Some(old) = self.find_main() else {
            let id = self.create_main(profile).await.map_err(failed)?;
            return Ok(proto::MainRotated {
                session_id: id,
                previous: None,
                handoff: String::new(),
            });
        };
        if let Some(running) = self.get(&old).await
            && (running.turn_running() || !running.pending().is_empty())
        {
            return Err(proto::RpcError::new(
                proto::code::BUSY,
                "the main session is busy; start a new one once its turn ends",
            ));
        }
        let old_dir = self.dir(&old)?;
        let handoff = handoff_digest(&self.handoff_input(&old).await);
        let profile = match profile {
            Some(p) => Some(p),
            None => crate::settings::Settings::load(&old_dir)
                .and_then(|s| s.source)
                .filter(|p| p.is_file()),
        };
        let new = self.create_main(profile).await.map_err(failed)?;
        let new_dir = self.dir(&new)?;
        let write = |path: PathBuf, text: String| {
            std::fs::write(&path, text)
                .map_err(|e| failed(DaemonError::Profile(format!("{}: {e}", path.display()))))
        };
        write(old_dir.join("role"), format!("{PREVIOUS_ROLE}\n"))?;
        write(old_dir.join("next_main"), format!("{new}\n"))?;
        write(new_dir.join("previous_main"), format!("{old}\n"))?;
        if let Err(error) = self.archive(&old, "user").await {
            tracing::warn!(%old, error = %error.message, "the previous main session was not archived");
        }
        match self.resume(&new, Default::default()).await {
            Ok((running, _)) => {
                if let Err(error) = running.session.kernel().emit(
                    "session.note",
                    json!({ "source": "handoff", "text": handoff }),
                ) {
                    tracing::warn!(%new, %error, "the handoff was not noted");
                }
            }
            Err(error) => tracing::warn!(%new, %error, "the new main session did not start"),
        }
        tracing::info!(%old, %new, "started a fresh main session");
        Ok(proto::MainRotated {
            session_id: new,
            previous: Some(old),
            handoff,
        })
    }

    /// What the handoff of main session `old` is built from: its delegated
    /// sessions (from `session.list`, so archived ones are left out), its
    /// open tasks and todos (the task store), and its messages (only the
    /// `session.user`/`session.assistant` events of its log are hydrated).
    async fn handoff_input(&self, old: &str) -> HandoffInput {
        let delegated = self
            .list()
            .await
            .into_iter()
            .filter(|s| s.delegated_by.as_deref() == Some(old))
            .map(|s| Delegated {
                id: s.session_id,
                title: s.title.map(|t| t.trim().to_owned()),
                workspace: s.workspace.map(|w| w.display().to_string()),
                doing: s.doing,
                outcome: s.outcome,
                updated: s.updated,
            })
            .collect();
        let (mut tasks, mut todos) = (Vec::new(), Vec::new());
        for task in crate::tasks::Store::new(&self.config.home).all() {
            if task.session != old {
                continue;
            }
            use crate::tasks::{Kind, Status};
            match (task.kind, task.status) {
                (Kind::Todo, Status::Proposed | Status::Accepted | Status::Researching) => {
                    todos.push(task.title);
                }
                (Kind::Todo, _) => {}
                (_, Status::Pending | Status::Merging) => {
                    tasks.push(format!("{} (in progress)", task.title));
                }
                (_, Status::Done) => tasks.push(format!("{} (done, not merged)", task.title)),
                _ => {}
            }
        }
        let (mut user, mut assistant) = (Vec::new(), None);
        if let Ok(dir) = self.dir(old) {
            let scan = scan_events(&dir.join("session.jsonl"), 0, |e| {
                e.topic == "session.user" || e.topic == "session.assistant"
            });
            for e in scan.map(|s| s.events).unwrap_or_default() {
                let Some(text) = e.payload["text"].as_str() else {
                    continue;
                };
                if e.topic == "session.user" {
                    user.push(text.to_owned());
                } else if !text.trim().is_empty() {
                    assistant = Some(text.to_owned());
                }
            }
        }
        HandoffInput {
            old_id: old.to_owned(),
            delegated,
            tasks,
            todos,
            user,
            assistant,
        }
    }
}

fn failed(error: DaemonError) -> proto::RpcError {
    proto::RpcError::new(proto::code::FAILED, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> HandoffInput {
        HandoffInput {
            old_id: "old-1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn handoff_of_an_empty_main_session_says_so() {
        let text = handoff_digest(&input());
        assert_eq!(
            text,
            "Handoff from the previous main session (old-1):\n\nNothing open was left.\n\n\
             Its full log stays readable in the Archive."
        );
    }

    #[test]
    fn handoff_lists_waiting_sessions_first_and_omits_empty_sections() {
        let mut i = input();
        i.delegated = vec![
            Delegated {
                id: "a".into(),
                title: Some("fix tests".into()),
                workspace: Some("/r/one".into()),
                outcome: Some("finished".into()),
                updated: Some("2026-12-01T10:00:00Z".into()),
                ..Default::default()
            },
            Delegated {
                id: "b".into(),
                title: Some("deploy".into()),
                doing: Some("waiting for you: shell.exec".into()),
                updated: Some("2026-11-30T10:00:00Z".into()),
                ..Default::default()
            },
        ];
        let text = handoff_digest(&i);
        let waiting = text.find("**Waiting for your approval:**").unwrap();
        let rest = text.find("**Sessions it handed work to:**").unwrap();
        assert!(waiting < rest, "{text}");
        assert!(text.contains("- \"deploy\" (b): waiting for you: shell.exec"));
        assert!(text.contains("- \"fix tests\" (a) in /r/one: last turn finished"));
        assert!(!text.contains("Open tasks"));
        assert!(!text.contains("Open todos"));
        assert!(!text.contains("Recent conversation"));
        assert!(!text.contains("Nothing open"));
        assert!(text.ends_with(FOOTER));
    }

    #[test]
    fn handoff_skips_handbacks_and_plan_approvals_and_keeps_the_last_five() {
        let mut i = input();
        i.user = (1..=7).map(|n| format!("ask {n}")).collect();
        i.user
            .push("↩ [Session \"x\" (id) finished turn 1]\nDone".into());
        i.user.push("The plan is approved. Implement it now".into());
        i.assistant = Some("the answer".into());
        let text = handoff_digest(&i);
        assert!(!text.contains("ask 2"), "{text}");
        for n in 3..=7 {
            assert!(text.contains(&format!("- you: ask {n}")), "{text}");
        }
        assert!(!text.contains("↩"));
        assert!(!text.contains("plan is approved"));
        assert!(text.contains("- its last answer: the answer"));
    }

    #[test]
    fn handoff_caps_every_part() {
        let mut i = input();
        i.delegated = (0..30)
            .map(|n| Delegated {
                id: format!("{n:036}"),
                title: Some(format!("s{n}")),
                workspace: Some("/w".repeat(100)),
                outcome: Some("failed".into()),
                updated: Some(format!("2026-12-01T10:{n:02}:00Z")),
                ..Default::default()
            })
            .collect();
        i.tasks = (0..30)
            .map(|n| format!("task {n} {}", "x".repeat(300)))
            .collect();
        i.todos = (0..30).map(|n| format!("todo {n}")).collect();
        i.user = vec!["u".repeat(5_000); 10];
        i.assistant = Some("a".repeat(5_000));
        let text = handoff_digest(&i);
        assert!(text.chars().count() <= MAX_DIGEST, "{}", text.len());
        assert!(text.starts_with("Handoff from the previous main session (old-1):"));
        assert!(text.ends_with(FOOTER));
        for line in text.lines() {
            assert!(line.chars().count() <= ASSISTANT_CHARS + 19, "{line}");
        }
        // Newest first.
        let first = text.lines().find(|l| l.starts_with("- \"")).unwrap();
        assert!(first.starts_with("- \"s29\""), "{first}");
        assert!(!text.contains("todo 10"));
    }

    #[test]
    fn handoff_user_messages_are_cut_to_200_chars() {
        let mut i = input();
        i.user = vec!["y".repeat(1_000)];
        let text = handoff_digest(&i);
        let line = text.lines().find(|l| l.starts_with("- you:")).unwrap();
        assert!(line.chars().count() <= USER_CHARS + 7);
        assert!(line.ends_with('…'));
    }
}
