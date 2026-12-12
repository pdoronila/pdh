//! Rendering: a pure function of [`App`].

use pdh_client::sessions::Row as ListRow;
use pdh_client::{Item, ToolCall, Transcript, TurnStatus};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table,
    TableState, Tabs, Wrap,
};

use crate::app::{Activity, App, Focus, Modal, Pane, Pick, Tab, WINDOW, short};
use crate::vt;

const DIM: Style = Style::new().fg(Color::DarkGray);
const ACCENT: Color = Color::Cyan;

pub fn draw(f: &mut Frame, app: &App) {
    if let Some(pane) = &app.pane {
        return draw_pane(f, app, pane);
    }
    let area = f.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),
            Constraint::Length(composer_height(app)),
            Constraint::Length(1),
        ])
        .split(area);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(30), Constraint::Min(30)])
        .split(rows[0]);
    // Sessions above, Agents below (ADR 0023).
    let agent_rows =
        pdh_client::agents::agents(&app.ctl.sessions, &app.ctl.transcripts, chrono::Utc::now());
    let agents_height = (agent_rows.len() as u16 * 2 + 2).clamp(3, 14);
    let side = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(agents_height)])
        .split(cols[0]);
    sessions(f, app, side[0]);
    agents(f, app, &agent_rows, side[1]);
    main(f, app, cols[1]);
    composer(f, app, rows[1]);
    status(f, app, rows[2]);
    if let Some(modal) = &app.modal {
        draw_modal(f, app, modal, area);
    } else if let Some((session, approval)) = app.approval_in() {
        let from = (app.current.as_deref() != Some(session)).then(|| app.title_of(session));
        approval_modal(f, approval, from.as_deref(), area);
    }
}

/// `--pane` (ADR 0044): one view or the log, full-screen, over one status
/// line. No composer, no session list, no approval prompts.
fn draw_pane(f: &mut Frame, app: &App, pane: &Pane) {
    match pane {
        Pane::Sidebar => return draw_sidebar(f, app),
        Pane::Chat => return draw_chat(f, app),
        Pane::Daemon => return draw_daemon(f, app),
        Pane::Settings => return draw_settings(f, app),
        Pane::View { .. } | Pane::Log => {}
    }
    let area = f.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(area);
    let session = if app.pane_global() {
        "global".to_owned()
    } else {
        app.current
            .as_deref()
            .map(|id| app.title_of(id))
            .unwrap_or_else(|| "no session".into())
    };
    let what = match pane {
        Pane::View { id, .. } => id.clone(),
        _ => "log".into(),
    };
    let outer = block(&format!("{what} · {session}"), true);
    let body = outer.inner(rows[0]);
    f.render_widget(outer, rows[0]);
    match (pane, app.transcript()) {
        (_, None) => f.render_widget(
            Paragraph::new(if app.connected {
                "Waiting for the session…"
            } else {
                "Connecting to the daemon…"
            })
            .style(DIM),
            body,
        ),
        (Pane::View { .. }, Some(_)) => {
            let lines = crate::panels::lines(app, body.width);
            f.render_widget(Paragraph::new(Text::from(lines)), body);
        }
        (_, Some(_)) => log(f, app, body),
    }
    let conn = if app.connected {
        Span::styled(" ● ", Style::new().fg(Color::Green))
    } else {
        Span::styled(" ○ ", Style::new().fg(Color::Red))
    };
    let keys = match pane {
        Pane::View { .. } => " ↑↓ select · Enter run · Ctrl-Q quit ",
        _ => " ↑↓ move · / filter · Ctrl-Q quit ",
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            conn,
            Span::styled(app.status.clone(), Style::new().fg(Color::Yellow)),
            Span::styled(keys, DIM),
        ])),
        rows[1],
    );
    if let Some(modal) = &app.modal {
        draw_modal(f, app, modal, area);
    }
}

/// `--pane daemon`: the GUI's connection light and its popover.
fn draw_daemon(f: &mut Frame, app: &App) {
    use pdh_client::health::Health;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(f.area());
    let outer = block("daemon", true);
    let body = outer.inner(rows[0]);
    f.render_widget(outer, rows[0]);
    let (health, why) = app.daemon_pane.health(app.connected);
    let color = match health {
        Health::Ok => Color::Green,
        Health::Warn => Color::Yellow,
        Health::Down => Color::Red,
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(" ● ", Style::new().fg(color)),
        Span::styled(health.label(), Style::new().bold()),
    ])];
    lines.extend(
        why.into_iter()
            .map(|w| Line::from(Span::styled(format!("   · {w}"), DIM))),
    );
    lines.push(Line::from(""));
    for (k, v) in app.daemon_pane.rows() {
        lines.push(Line::from(vec![
            Span::styled(format!("   {k:<14}"), DIM),
            Span::raw(v),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        if app.daemon_pane.armed {
            "   Press R again to restart the daemon. Any other key cancels."
        } else {
            "   R restarts the daemon: running turns stop; sessions resume in the new one."
        },
        if app.daemon_pane.armed {
            Style::new().fg(Color::Yellow)
        } else {
            DIM
        },
    )));
    f.render_widget(Paragraph::new(Text::from(lines)), body);
    pane_status(f, app, rows[1], " R restart · Ctrl-Q quit ");
}

/// `--pane settings`: the GUI's Settings page as rows; Enter changes the
/// ones a key can (switches, plugins, patches) or opens a section's pane.
fn draw_settings(f: &mut Frame, app: &App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(f.area());
    let outer = block("settings", true);
    let body = outer.inner(rows[0]);
    f.render_widget(outer, rows[0]);
    let Some(page) = &app.settings_page else {
        let text = if app.connected {
            "Reading Settings…"
        } else {
            "Connecting to the daemon…"
        };
        f.render_widget(Paragraph::new(text).style(DIM), body);
        pane_status(f, app, rows[1], " Ctrl-Q quit ");
        return;
    };
    let settings = crate::native::settings_rows(page);
    let mut lines: Vec<Line> = Vec::new();
    let mut selected_line = 0;
    let mut section = "";
    for (i, r) in settings.iter().enumerate() {
        if r.section != section {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                format!(" {}", r.section),
                Style::new().fg(ACCENT).bold(),
            )));
            section = r.section;
        }
        let sel = i == app.settings_sel;
        if sel {
            selected_line = lines.len();
        }
        let value_style = match r.value.as_str() {
            "on" | "logged in" | "key saved" | "custom · key saved" => {
                Style::new().fg(Color::Green)
            }
            "off" | "not logged in" | "no key" | "not installed" => Style::new().fg(Color::Yellow),
            _ => Style::new(),
        };
        let marker = if sel { "▸ " } else { "  " };
        let label_style = if sel {
            Style::new().add_modifier(Modifier::REVERSED)
        } else if r.act.is_some() {
            Style::new()
        } else {
            DIM
        };
        let mut spans = vec![
            Span::raw(format!(" {marker}")),
            Span::styled(format!("{:<38}", r.label), label_style),
            Span::raw(" "),
            Span::styled(r.value.clone(), value_style),
        ];
        if let Some(note) = &r.note {
            spans.push(Span::styled(format!("   {note}"), DIM));
        }
        lines.push(Line::from(spans));
    }
    let height = body.height as usize;
    let scroll = selected_line.saturating_sub(height.saturating_sub(3));
    f.render_widget(
        Paragraph::new(Text::from(lines)).scroll((scroll as u16, 0)),
        body,
    );
    pane_status(
        f,
        app,
        rows[1],
        " ↑↓ select · Enter change/open · r reload · Ctrl-Q quit ",
    );
}

/// `--pane sidebar` (ADR 0044): the sessions and the agents; Enter picks
/// the group's session.
fn draw_sidebar(f: &mut Frame, app: &App) {
    let area = f.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(area);
    let agent_rows =
        pdh_client::agents::agents(&app.ctl.sessions, &app.ctl.transcripts, chrono::Utc::now());
    let agents_height = (agent_rows.len() as u16 * 2 + 2).clamp(3, rows[0].height / 2);
    let side = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(agents_height)])
        .split(rows[0]);
    sessions(f, app, side[0]);
    agents(f, app, &agent_rows, side[1]);
    pane_status(
        f,
        app,
        rows[1],
        " Enter open · Space fold · n new · r rename · a archive · d delete · w workspace · / search ",
    );
    if let Some(modal) = &app.modal {
        draw_modal(f, app, modal, area);
    }
}

/// `--pane chat` (ADR 0044): the transcript, approvals and the composer.
fn draw_chat(f: &mut Frame, app: &App) {
    let area = f.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),
            Constraint::Length(composer_height(app)),
            Constraint::Length(1),
        ])
        .split(area);
    let outer = block(
        &app.current
            .as_deref()
            .map(|id| app.title_of(id))
            .unwrap_or_else(|| "PDH".into()),
        app.focus == Focus::Main,
    );
    let body = outer.inner(rows[0]);
    f.render_widget(outer, rows[0]);
    match app.transcript() {
        Some(t) => transcript(f, app, t, body),
        None => f.render_widget(
            Paragraph::new(if app.connected {
                "No session yet: pick one in the sidebar, or Ctrl-N."
            } else {
                "Connecting to the daemon…"
            })
            .style(DIM),
            body,
        ),
    }
    composer(f, app, rows[1]);
    status(f, app, rows[2]);
    if let Some(modal) = &app.modal {
        draw_modal(f, app, modal, area);
    } else if let Some((session, approval)) = app.approval_in() {
        let from = (app.current.as_deref() != Some(session)).then(|| app.title_of(session));
        approval_modal(f, approval, from.as_deref(), area);
    }
}

/// A pane's one-line status: the connection, the message, its keys.
fn pane_status(f: &mut Frame, app: &App, area: Rect, keys: &'static str) {
    let conn = if app.connected {
        Span::styled(" ● ", Style::new().fg(Color::Green))
    } else {
        Span::styled(" ○ ", Style::new().fg(Color::Red))
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            conn,
            Span::styled(app.status.clone(), Style::new().fg(Color::Yellow)),
            Span::styled(keys, DIM),
        ])),
        area,
    );
}

fn block(title: &str, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            Style::new().fg(ACCENT)
        } else {
            DIM
        })
        .title(Span::styled(
            format!(" {title} "),
            if focused {
                Style::new().fg(ACCENT).bold()
            } else {
                Style::new().bold()
            },
        ))
}

fn sessions(f: &mut Frame, app: &App, area: Rect) {
    let (rows, at) = app.rows();
    let items: Vec<ListItem> = rows.iter().map(|r| session_row(app, r)).collect();
    let mut state = ListState::default();
    state.select(Some(at));
    let list = List::new(items)
        .block(block("Sessions", app.focus == Focus::Sessions))
        .highlight_style(Style::new().bg(Color::Rgb(40, 44, 52)));
    f.render_stateful_widget(list, area, &mut state);
}

/// ◆ Main, a workspace's heading, or a session on two lines.
fn session_row(app: &App, row: &ListRow) -> ListItem<'static> {
    let (s, depth, fold) = match row {
        ListRow::Main(None) => {
            return ListItem::new(Line::from(vec![
                Span::styled("◆ ", Style::new().fg(Color::Cyan)),
                Span::raw("Main"),
            ]));
        }
        ListRow::Workspace {
            workspace,
            rows,
            folded,
        } => {
            let name = workspace.as_ref().map_or("Other", |w| &w.name);
            let count = match rows {
                0 => String::new(),
                n => format!("  {n}"),
            };
            return ListItem::new(Line::from(vec![
                Span::styled(if *folded { "▸ " } else { "▾ " }, DIM),
                Span::styled(name.to_owned(), Style::new().fg(ACCENT)),
                Span::styled(count, DIM),
            ]));
        }
        ListRow::Main(Some(s)) => (s, 0, None),
        ListRow::Session {
            info,
            depth,
            subagents,
            open,
        } => {
            let fold =
                (*subagents > 0).then(|| format!(" {} {subagents}", if *open { "▾" } else { "▸" }));
            (info, *depth, fold)
        }
    };
    let is_main = matches!(row, ListRow::Main(_));
    let (mark, color) = match (
        app.activity(&s.session_id),
        app.ctl.unread.get(&s.session_id),
    ) {
        (Activity::Running, _) => ("●", Color::Green),
        (Activity::Waiting, _) => ("?", Color::Yellow),
        (_, Some(true)) | (Activity::Failed, _) => ("✗", Color::Red),
        (_, Some(false)) => ("✓", Color::Green),
        (Activity::Idle, None) if is_main => ("◆", Color::Cyan),
        (Activity::Idle, None) => ("○", Color::Cyan),
        (Activity::Stopped, None) => ("·", Color::DarkGray),
    };
    let title = if is_main {
        "Main".to_owned()
    } else {
        s.title.clone().unwrap_or_else(|| "(new session)".into())
    };
    let current = app.current.as_deref() == Some(s.session_id.as_str());
    let indent = match depth {
        0 => String::new(),
        d => format!("{}└ ", "  ".repeat(d - 1)),
    };
    let mut line = vec![
        Span::styled(indent.clone(), DIM),
        Span::styled(format!("{mark} "), Style::new().fg(color)),
        Span::styled(
            title,
            if current {
                Style::new().bold()
            } else {
                Style::new()
            },
        ),
    ];
    if s.forked_from.is_some() {
        line.push(Span::styled(" ⑂", DIM));
    }
    line.extend(fold.map(|f| Span::styled(f, DIM)));
    let meta = format!(
        "  {}{} · {} turn{}",
        " ".repeat(indent.chars().count()),
        short(&s.session_id),
        s.turns,
        if s.turns == 1 { "" } else { "s" }
    );
    ListItem::new(vec![Line::from(line), Line::from(Span::styled(meta, DIM))])
}

/// What is working now and what finished recently, with what each is doing.
fn agents(f: &mut Frame, app: &App, rows: &[pdh_client::agents::AgentRow], area: Rect) {
    use pdh_client::agents::State;
    let now = chrono::Utc::now();
    let items: Vec<ListItem> = if rows.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "none right now",
            DIM,
        )))]
    } else {
        rows.iter()
            .map(|a| {
                let (mark, color) = match a.state {
                    State::Working => ("●", Color::Green),
                    State::Waiting => ("?", Color::Yellow),
                    State::Done => ("✓", Color::Cyan),
                    State::Failed => ("✗", Color::Red),
                };
                let current = app.current.as_deref() == Some(a.session_id.as_str());
                let detail = [
                    a.from.as_ref().map(|f| format!("from {f}")),
                    a.doing.clone(),
                    a.since.map(|t| pdh_client::agents::age(t, now)),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(format!("{mark} "), Style::new().fg(color)),
                        Span::styled(
                            a.title.clone(),
                            if current {
                                Style::new().bold()
                            } else {
                                Style::new()
                            },
                        ),
                    ]),
                    Line::from(Span::styled(format!("  {detail}"), DIM)),
                ])
            })
            .collect()
    };
    f.render_widget(List::new(items).block(block("Agents", false)), area);
}

fn main(f: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::Main;
    let outer = block(
        &app.current
            .as_deref()
            .map(|id| app.title_of(id))
            .unwrap_or_else(|| "PDH".into()),
        focused,
    );
    let inner = outer.inner(area);
    f.render_widget(outer, area);
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(inner);
    let titles: Vec<Line> = Tab::ALL.iter().map(|t| Line::from(t.title())).collect();
    let selected = Tab::ALL.iter().position(|t| *t == app.tab).unwrap_or(0);
    f.render_widget(
        Tabs::new(titles)
            .select(selected)
            .highlight_style(Style::new().fg(ACCENT).bold().underlined())
            .divider(Span::styled("│", DIM)),
        parts[0],
    );
    let body = parts[1];
    let Some(t) = app.transcript() else {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from("No session attached.").bold(),
                Line::from(""),
                Line::from("Ctrl-N  start a session"),
                Line::from("Tab     move between sessions, view and composer"),
                Line::from("F1      all keys"),
            ])
            .style(DIM),
            body,
        );
        return;
    };
    match app.tab {
        Tab::Transcript => transcript(f, app, t, body),
        Tab::Panels => {
            let lines = crate::panels::lines(app, body.width);
            f.render_widget(Paragraph::new(Text::from(lines)), body);
        }
        Tab::Plugins => plugins(f, app, t, body),
        Tab::Log => log(f, app, body),
    }
}

/// The transcript as lines, plus the line index where each pick starts.
pub fn transcript_lines(app: &App, t: &Transcript, width: u16) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut starts = Vec::new();
    let picks = app.picks();
    let selected = picks.get(app.pick);
    let width = width.max(20);
    if let Some(of) = &t.forked_from {
        lines.push(Line::from(Span::styled(
            format!("⑂ forked from {}", short(of)),
            DIM,
        )));
    }
    // Only the newest steps are drawn (ADR 0036); `starts` follows
    // `App::picks`, which windows the same way.
    let shown = app.shown();
    if shown.hidden > 0 {
        starts.push(lines.len());
        let mut line = Line::from(Span::styled(
            format!(
                "▴ {} earlier {} · Enter to show {} more",
                shown.hidden,
                if shown.hidden == 1 { "step" } else { "steps" },
                shown.hidden.min(WINDOW)
            ),
            DIM,
        ));
        if selected == Some(&Pick::Earlier) && app.focus == Focus::Main {
            line = line.style(Style::new().bg(Color::Rgb(40, 44, 52)));
        }
        lines.push(line);
    }
    for (ti, turn) in t.turns.iter().enumerate().skip(shown.first) {
        let skip = if ti == shown.first { shown.skip } else { 0 };
        if turn.number > 0 {
            starts.push(lines.len());
            let sel = selected == Some(&Pick::Turn(ti));
            let mut spans = vec![Span::styled("› ", Style::new().fg(ACCENT).bold())];
            spans.push(Span::styled(first_line(&turn.user), Style::new().bold()));
            if turn.images > 0 {
                spans.push(Span::styled(format!("  [image ×{}]", turn.images), DIM));
            }
            let mut line = Line::from(spans);
            if sel && app.focus == Focus::Main {
                line = line.style(Style::new().bg(Color::Rgb(40, 44, 52)));
            }
            lines.push(line);
            for extra in turn.user.lines().skip(1) {
                lines.push(Line::from(format!("  {extra}")));
            }
        }
        if skip > 0 {
            lines.push(Line::from(Span::styled(
                format!(
                    "  … {skip} earlier step{} of this turn {} not shown",
                    if skip == 1 { "" } else { "s" },
                    if skip == 1 { "is" } else { "are" }
                ),
                DIM,
            )));
        }
        for item in turn.items.iter().skip(skip) {
            match item {
                Item::Text {
                    text,
                    thinking,
                    streaming,
                    ..
                } => {
                    if !thinking.is_empty() {
                        for l in wrap(thinking, width as usize - 2) {
                            lines.push(Line::from(Span::styled(
                                format!("  {l}"),
                                Style::new().fg(Color::DarkGray).italic(),
                            )));
                        }
                    }
                    let mut body = wrap(text, width as usize);
                    if *streaming {
                        match body.last_mut() {
                            Some(last) => last.push('▍'),
                            None => body.push("▍".into()),
                        }
                    }
                    lines.extend(body.into_iter().map(Line::from));
                }
                Item::Tool(call) => {
                    tool_lines(&mut lines, &mut starts, app, selected, call, 0, width);
                }
                Item::Note(n) => lines.push(Line::from(Span::styled(n.clone(), DIM))),
                Item::Codemax(n) => lines.push(Line::from(Span::styled(
                    format!("── {n} ──"),
                    Style::new().fg(Color::Yellow),
                ))),
                Item::Steer(n) => lines.push(Line::from(vec![
                    Span::styled("↪ you: ", Style::new().add_modifier(Modifier::BOLD)),
                    Span::raw(n.clone()),
                ])),
            }
        }
        if turn.number > 0 {
            let (text, style) = match &turn.status {
                TurnStatus::Running => (String::new(), DIM),
                TurnStatus::Finished => {
                    let secs = turn
                        .finished
                        .map(|f| (f - turn.started).num_milliseconds() as f64 / 1000.0)
                        .unwrap_or(0.0);
                    (format!("── turn {} · {secs:.1}s ──", turn.number), DIM)
                }
                TurnStatus::Incomplete(message) => (
                    format!("── turn {} incomplete: {message} ──", turn.number),
                    Style::new().fg(Color::Yellow),
                ),
                TurnStatus::Failed(e) => (
                    format!("── turn {} failed: {e} ──", turn.number),
                    Style::new().fg(Color::Red),
                ),
                TurnStatus::Cancelled => (
                    format!("── turn {} cancelled ──", turn.number),
                    Style::new().fg(Color::Yellow),
                ),
            };
            if !text.is_empty() {
                lines.push(Line::from(Span::styled(text, style)));
            }
            lines.push(Line::from(""));
        }
    }
    (lines, starts)
}

/// Script lines shown under an expanded `code.run`.
const SCRIPT_LINES: usize = 20;

/// A call's lines at `depth` (nested calls of a script are one deeper).
/// Pushes where each pick starts: the call, then (expanded) its children,
/// in the order [`App::picks`] lists them.
fn tool_lines(
    lines: &mut Vec<Line<'static>>,
    starts: &mut Vec<usize>,
    app: &App,
    selected: Option<&Pick>,
    call: &ToolCall,
    depth: usize,
    width: u16,
) {
    starts.push(lines.len());
    let open = app.expanded.contains(&call.call_id);
    let sel = selected == Some(&Pick::Call(call.call_id.clone())) && app.focus == Focus::Main;
    let pad = "  ".repeat(depth);
    let inner = (width as usize).saturating_sub(6 + pad.len()).max(10);
    let (mark, color) = match call.status.as_deref() {
        None if call.approval.as_ref().is_some_and(|a| a.approved.is_none()) => {
            ("?", Color::Yellow)
        }
        None => ("…", Color::Cyan),
        Some("ok") => ("✓", Color::Green),
        Some("cancelled") => ("⊘", Color::Yellow),
        Some(_) => ("✗", Color::Red),
    };
    let arrow = if open { "▾" } else { "▸" };
    let script = call.script();
    let summary = match script {
        Some(_) => call.calls_label(),
        None => call.summary(),
    };
    let summary = truncate(&summary, (width as usize).saturating_sub(30 + pad.len()));
    let mut spans = vec![
        Span::styled(format!("{pad}{arrow} "), DIM),
        Span::styled(call.name.clone(), Style::new().fg(Color::Magenta).bold()),
        Span::raw(format!(" {summary}  ")),
        Span::styled(mark.to_string(), Style::new().fg(color).bold()),
    ];
    if let Some(status) = call.status.as_deref().filter(|s| *s != "ok") {
        spans.push(Span::styled(format!(" {status}"), Style::new().fg(color)));
    }
    if let Some(ms) = call.duration_ms() {
        spans.push(Span::styled(format!(" {}", duration(ms)), DIM));
    }
    if call.replayed {
        spans.push(Span::styled(" (replayed)", DIM));
    }
    let mut line = Line::from(spans);
    if sel {
        line = line.style(Style::new().bg(Color::Rgb(40, 44, 52)));
    }
    lines.push(line);
    let indent = |s: String| format!("{pad}    {s}");
    if !open {
        // Collapsed shell output: its last line, if still running.
        if call.status.is_none()
            && let Some(last) = call.output.lines().last()
        {
            lines.push(Line::from(Span::styled(
                indent(truncate(last, inner + 2)),
                DIM,
            )));
        }
        return;
    }
    if let Some((decision, reason)) = &call.policy {
        lines.push(Line::from(Span::styled(
            indent(format!(
                "policy: {decision}{}",
                reason
                    .as_deref()
                    .map(|r| format!(" — {r}"))
                    .unwrap_or_default()
            )),
            DIM,
        )));
    }
    if let Some(a) = &call.approval {
        let state = match a.approved {
            Some(true) => "approved",
            Some(false) => "denied",
            None => "waiting",
        };
        lines.push(Line::from(Span::styled(
            indent(format!("approval: {state}")),
            DIM,
        )));
    }
    match script {
        // A script call: its script (capped), then the calls it made.
        Some(script) => {
            let all: Vec<String> = script.lines().map(str::to_owned).collect();
            for l in all.iter().take(SCRIPT_LINES) {
                lines.push(Line::from(Span::styled(
                    indent(truncate(l, inner)),
                    Style::new().fg(Color::Gray),
                )));
            }
            if all.len() > SCRIPT_LINES {
                lines.push(Line::from(Span::styled(
                    indent(format!("… {} more lines", all.len() - SCRIPT_LINES)),
                    DIM,
                )));
            }
        }
        None => {
            for l in wrap(&pretty(&call.input), inner).into_iter().take(20) {
                lines.push(Line::from(Span::styled(
                    indent(l),
                    Style::new().fg(Color::Gray),
                )));
            }
        }
    }
    // The calls it made, whatever its input: App::picks lists them while
    // the call is expanded, so they are drawn under the same rule.
    for child in &call.children {
        tool_lines(lines, starts, app, selected, child, depth + 1, width);
    }
    if !call.output.is_empty() {
        lines.push(Line::from(Span::styled(indent("┌ output".into()), DIM)));
        for l in vt::render(&call.output, 30, inner as u16) {
            let mut spans = vec![Span::styled(indent("│ ".into()), DIM)];
            spans.extend(l.spans);
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(Span::styled(indent("└".into()), DIM)));
    } else if !call.result.is_null() {
        let text = match &call.result {
            serde_json::Value::String(s) => s.clone(),
            other => pretty(other),
        };
        for l in wrap(&text, inner).into_iter().take(30) {
            lines.push(Line::from(Span::styled(indent(l), DIM)));
        }
    }
}

fn transcript(f: &mut Frame, app: &App, t: &Transcript, area: Rect) {
    let (lines, starts) = transcript_lines(app, t, area.width);
    let height = area.height as usize;
    let total = lines.len();
    // Bottom-anchored, scrolled up by `scroll`; in Main focus keep the
    // selected pick visible.
    let mut top = total.saturating_sub(height + app.scroll as usize);
    if app.focus == Focus::Main
        && let Some(&start) = starts.get(app.pick)
    {
        if start < top {
            top = start;
        } else if start >= top + height {
            top = start + 1 - height;
        }
    }
    let visible: Vec<Line> = lines.into_iter().skip(top).take(height).collect();
    f.render_widget(Paragraph::new(Text::from(visible)), area);
}

fn plugins(f: &mut Frame, app: &App, t: &Transcript, area: Rect) {
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(8)])
        .split(area);
    let header = Row::new(["slot", "plugin", "state", "version", "hash", "provides"])
        .style(Style::new().bold().fg(ACCENT));
    let rows: Vec<Row> = app
        .plugins
        .iter()
        .map(|p| {
            let state_color = match p.state.as_str() {
                "active" => Color::Green,
                "pending" => Color::Yellow,
                "failed" => Color::Red,
                _ => Color::Gray,
            };
            Row::new(vec![
                Cell::from(p.slot.clone().unwrap_or_else(|| "-".into())),
                Cell::from(p.plugin.clone()),
                Cell::from(Span::styled(p.state.clone(), Style::new().fg(state_color))),
                Cell::from(p.version.clone()),
                Cell::from(
                    p.artifact_hash
                        .as_deref()
                        .map(|h| h[..h.len().min(12)].to_owned())
                        .unwrap_or_default(),
                ),
                Cell::from(p.provides.join(", ")),
            ])
        })
        .collect();
    let mut state = TableState::default();
    if !app.plugins.is_empty() {
        state.select(Some(app.plugin_sel.min(app.plugins.len() - 1)));
    }
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(26),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(13),
            Constraint::Min(10),
        ],
    )
    .header(header)
    .row_highlight_style(Style::new().bg(Color::Rgb(40, 44, 52)));
    f.render_stateful_widget(table, parts[0], &mut state);
    let activity: Vec<Line> = t
        .plugin_log
        .iter()
        .rev()
        .take(parts[1].height.saturating_sub(1) as usize)
        .rev()
        .map(|(seq, line)| {
            Line::from(vec![
                Span::styled(format!("{seq:>6} "), DIM),
                Span::raw(line.clone()),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(activity).block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(DIM)
                .title(Span::styled(
                    " activity (live) · r reload · u unload · e edit config · l load ",
                    DIM,
                )),
        ),
        parts[1],
    );
}

fn log(f: &mut Frame, app: &App, area: Rect) {
    let events = app.log_events();
    let parts = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);
    let height = parts[0].height as usize;
    let sel = app.log_sel.min(events.len().saturating_sub(1));
    let top = sel.saturating_sub(height.saturating_sub(1));
    let first_ts = events.first().map(|e| e.ts);
    let lines: Vec<Line> = events
        .iter()
        .enumerate()
        .skip(top)
        .take(height)
        .map(|(i, e)| {
            let rel = first_ts.map(|t| (e.ts - t).num_milliseconds()).unwrap_or(0);
            let style = if i == sel {
                Style::new().bg(Color::Rgb(40, 44, 52))
            } else {
                Style::new()
            };
            Line::from(vec![
                Span::styled(format!("{:>6} ", e.seq), DIM),
                Span::styled(format!("{:>8} ", duration(rel)), DIM),
                Span::styled(e.topic.clone(), topic_style(&e.topic)),
                Span::styled(format!("  {}", e.source.id), DIM),
            ])
            .style(style)
        })
        .collect();
    let title = if app.log_filter.is_empty() {
        " events · / filter ".to_owned()
    } else {
        format!(" events matching {} ", app.log_filter)
    };
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(DIM)
                .title(Span::styled(title, DIM)),
        ),
        parts[0],
    );
    let Some(event) = events.get(sel) else {
        return;
    };
    // Detail: the event, and the call it belongs to as a tree.
    let mut detail: Vec<Line> = vec![
        Line::from(Span::styled(
            event.topic.clone(),
            topic_style(&event.topic).bold(),
        )),
        Line::from(Span::styled(
            format!(
                "seq {} · cause {:?} · {}",
                event.seq,
                event.cause,
                event.ts.format("%H:%M:%S%.3f")
            ),
            DIM,
        )),
    ];
    if let Some(call_id) = event.payload["call_id"].as_str() {
        detail.push(Line::from(""));
        detail.push(Line::from(Span::styled(
            format!("call {call_id}"),
            Style::new().bold(),
        )));
        let start = events
            .iter()
            .find(|e| e.payload["call_id"].as_str() == Some(call_id))
            .map(|e| e.ts);
        for e in events
            .iter()
            .filter(|e| e.payload["call_id"].as_str() == Some(call_id))
        {
            let rel = start.map(|s| (e.ts - s).num_milliseconds()).unwrap_or(0);
            let marker = if e.seq == event.seq { "▶" } else { "├" };
            let mut extra = String::new();
            for key in ["decision", "status", "approved"] {
                if let Some(v) = e.payload.get(key).filter(|v| !v.is_null()) {
                    extra.push_str(&format!(" {key}={v}"));
                }
            }
            detail.push(Line::from(vec![
                Span::styled(format!("{marker} +{:<7} ", duration(rel)), DIM),
                Span::styled(
                    e.topic.trim_start_matches("tool.call.").to_owned(),
                    topic_style(&e.topic),
                ),
                Span::raw(extra),
            ]));
        }
    }
    detail.push(Line::from(""));
    for l in pretty(&event.payload).lines().take(200) {
        detail.push(Line::from(Span::raw(l.to_owned())));
    }
    f.render_widget(Paragraph::new(detail).wrap(Wrap { trim: false }), parts[1]);
}

fn topic_style(topic: &str) -> Style {
    let color = match topic.split('.').next().unwrap_or("") {
        "tool" => Color::Magenta,
        "model" => Color::Blue,
        "session" => Color::Cyan,
        "plugin" | "service" | "profile" => Color::Yellow,
        _ => Color::Gray,
    };
    Style::new().fg(color)
}

fn composer_height(app: &App) -> u16 {
    let lines = app.composer.text().lines().count().max(1) as u16;
    (lines + 2 + u16::from(!app.images.is_empty())).min(10)
}

fn composer(f: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::Composer;
    let name = app
        .current
        .as_deref()
        .map(|c| clip(&app.title_of(c), 30))
        .unwrap_or_default();
    let subs = app.busy_subagents();
    let waiting_on = match subs.as_slice() {
        [] => String::new(),
        [one] => format!(" · subagent {} working", clip(one, 20)),
        many => format!(" · {} subagents working", many.len()),
    };
    let title = match app.current.as_deref().map(|c| app.activity(c)) {
        Some(Activity::Waiting) => format!("{name}: waiting for approval{waiting_on}"),
        Some(Activity::Running) => format!(
            "{name}: turn running{waiting_on} · Enter steers · Ctrl-L queues · Ctrl-C cancels"
        ),
        Some(Activity::Failed) => {
            format!("{name}: last turn failed{waiting_on} · Enter send · Ctrl-J newline")
        }
        Some(_) if !subs.is_empty() => {
            format!("{name}: done{waiting_on} · Enter send · Ctrl-J newline")
        }
        Some(_) => {
            format!("{name}: done · message · Enter send · Ctrl-J newline · Ctrl-V paste image")
        }
        None => "message · Enter send · Ctrl-J newline · Ctrl-V paste image".to_owned(),
    };
    let b = block(&title, focused);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let mut lines: Vec<Line> = Vec::new();
    if !app.images.is_empty() {
        let tags: Vec<String> = app
            .images
            .iter()
            .enumerate()
            .map(|(i, img)| format!("[image {}: {} KB]", i + 1, img.data.len() * 3 / 4 / 1024))
            .collect();
        lines.push(Line::from(Span::styled(
            tags.join(" "),
            Style::new().fg(Color::Yellow),
        )));
    }
    for l in app.composer.text().split('\n') {
        lines.push(Line::from(l.to_owned()));
    }
    f.render_widget(Paragraph::new(lines), inner);
    if focused && app.modal.is_none() && app.approval().is_none() {
        let (row, col) = app.composer.cursor_pos();
        let row = row as u16 + u16::from(!app.images.is_empty());
        f.set_cursor_position((inner.x + col as u16, inner.y + row));
    }
}

fn status(f: &mut Frame, app: &App, area: Rect) {
    let conn = if app.connected {
        Span::styled(" ● daemon ", Style::new().fg(Color::Green))
    } else {
        Span::styled(" ○ reconnecting ", Style::new().fg(Color::Red))
    };
    let help = Span::styled(
        " Tab focus · Ctrl-T tab · Ctrl-N new · Ctrl-F search · f fork · F1 keys · Ctrl-Q quit ",
        DIM,
    );
    let msg = Span::styled(format!(" {}", app.status), Style::new().fg(Color::Yellow));
    let mut spans = vec![conn];
    if let Some(cur) = app.current.as_deref() {
        let agent = app.ctl.agent(cur).unwrap_or("default");
        let mode = app.ctl.mode(cur);
        let model = app
            .ctl
            .model(cur)
            .map_or(String::new(), |m| format!(" · {m}"));
        spans.push(Span::styled(
            format!(" [{mode}] {agent}{model} "),
            Style::new().fg(Color::Cyan),
        ));
        if app.ctl.codemax(cur) {
            let driver = app
                .ctl
                .transcripts
                .get(cur)
                .map(|t| t.codemax.clone())
                .unwrap_or_default();
            spans.push(Span::styled(
                format!("[{}] ", crate::app::codemax_status(mode, &driver)),
                Style::new().fg(Color::Yellow),
            ));
        }
        if app.ctl.code_mode(cur) {
            spans.push(Span::styled("[code mode] ", Style::new().fg(Color::Yellow)));
        }
        if let Some((text, tone)) = app.ctl.transcripts.get(cur).and_then(context_meter) {
            let color = match tone.as_str() {
                "error" => Color::Red,
                "warn" => Color::Yellow,
                _ => Color::DarkGray,
            };
            spans.push(Span::styled(format!("[{text}] "), Style::new().fg(color)));
        }
        let queued = app.ctl.transcripts.get(cur).map_or(0, |t| t.queued.len());
        if queued > 0 {
            spans.push(Span::styled(
                format!("[{queued} queued] "),
                Style::new().fg(Color::Magenta),
            ));
        }
    }
    spans.push(msg);
    spans.push(help);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn approval_modal(f: &mut Frame, a: &pdh_client::Approval, from: Option<&str>, area: Rect) {
    let who = match from {
        Some(sub) => format!("Subagent {sub} wants to run "),
        None => "The agent wants to run ".to_owned(),
    };
    let mut lines = vec![
        Line::from(vec![
            Span::raw(who),
            Span::styled(a.name.clone(), Style::new().fg(Color::Magenta).bold()),
        ]),
        Line::from(""),
    ];
    for l in pretty(&a.input).lines().take(5) {
        lines.push(Line::from(Span::styled(
            format!("  {l}"),
            Style::new().fg(Color::Gray),
        )));
    }
    // A call made by a code.run script (ADR 0030).
    let nested = a.parent.is_some();
    if let Some(first) = a.script_first_line() {
        lines.push(Line::from(Span::styled(
            format!("from script `{}`", truncate(first, 60)),
            DIM,
        )));
    }
    if let Some(reason) = &a.reason {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(format!("policy: {reason}"), DIM)));
    }
    if a.guarded {
        lines.push(Line::from(Span::styled(
            "This changes PDH itself; only you can approve it.",
            Style::new().fg(Color::Yellow).bold(),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(" y ", Style::new().bg(Color::Green).fg(Color::Black).bold()),
        Span::raw(" approve   "),
        Span::styled(" n ", Style::new().bg(Color::Red).fg(Color::Black).bold()),
        Span::raw(" deny   "),
    ]));
    if let Some(last) = lines.last_mut()
        && nested
    {
        last.spans.push(Span::styled(
            " s ",
            Style::new().bg(Color::Red).fg(Color::Black).bold(),
        ));
        last.spans.push(Span::raw(" deny and stop   "));
    }
    if let Some(last) = lines.last_mut() {
        last.spans.push(Span::styled(
            " Esc ",
            Style::new().bg(Color::DarkGray).fg(Color::Black),
        ));
        last.spans.push(Span::raw(" later"));
    }
    // Tall enough for every line (a nested call's script line, a policy
    // reason, the guard note), so the key line is never cut off.
    let r = centered(area, 70, (lines.len() as u16 + 2).max(12));
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block("Approval needed", true).border_style(Style::new().fg(Color::Yellow))),
        r,
    );
}

fn draw_modal(f: &mut Frame, app: &App, modal: &Modal, area: Rect) {
    match modal {
        Modal::Help => {
            let r = centered(area, 76, 31);
            f.render_widget(Clear, r);
            let keys = [
                ("Tab / Shift-Tab", "move focus: sessions · view · composer"),
                ("Ctrl-T", "next tab: transcript · plugins · log"),
                ("Ctrl-N", "new session"),
                ("Ctrl-F", "search all sessions"),
                ("Ctrl-C", "cancel the turn (twice: quit)"),
                ("Ctrl-Q", "quit"),
                ("", ""),
                (
                    "composer",
                    "Enter send · Ctrl-J newline · Ctrl-V paste image",
                ),
                ("", "paste an image file path to attach it"),
                (
                    "mid-turn",
                    "Enter steers · Ctrl-L queues · /queue · /send n · /unqueue n",
                ),
                (
                    "transcript",
                    "j/k select · Enter expand · f fork at turn · g/Home then Enter: show earlier",
                ),
                (
                    "sessions",
                    "j/k · Enter open · Space fold · n new · r rename · x stop",
                ),
                (
                    "",
                    "a archive · d delete / remove · w add workspace · / search",
                ),
                ("plugins", "r reload · u unload · e edit config · l load"),
                ("log", "j/k · / filter by topic glob · g/G ends"),
                (
                    "in Rex",
                    "/pane sidebar|chat|log|shell|daemon|settings|tasks|todos|…: open a pane",
                ),
                (
                    "approval",
                    "y approve · n deny · s deny and stop a script · Esc later",
                ),
            ];
            let lines: Vec<Line> = keys
                .iter()
                .map(|(k, v)| {
                    Line::from(vec![
                        Span::styled(format!("{k:>16}  "), Style::new().fg(ACCENT)),
                        Span::raw(*v),
                    ])
                })
                .collect();
            f.render_widget(Paragraph::new(lines).block(block("Keys", true)), r);
        }
        Modal::NewSession {
            profile,
            workspace,
            field,
        } => {
            let r = centered(area, 70, 9);
            f.render_widget(Clear, r);
            let field_line = |label: &str, value: &str, active: bool| {
                Line::from(vec![
                    Span::styled(
                        format!("{label:>10}: "),
                        if active {
                            Style::new().fg(ACCENT).bold()
                        } else {
                            DIM
                        },
                    ),
                    Span::raw(value.to_owned()),
                ])
            };
            let lines = vec![
                field_line("profile", profile.text(), *field == 0),
                field_line("workspace", workspace.text(), *field == 1),
                Line::from(""),
                Line::from(Span::styled(
                    "profile: a name (minimal, mock, …) or a path",
                    DIM,
                )),
                Line::from(Span::styled(
                    "Tab switch field · Enter start · Esc cancel",
                    DIM,
                )),
            ];
            let b = block("New session", true);
            let inner = b.inner(r);
            f.render_widget(Paragraph::new(lines).block(b), r);
            let (input, row) = if *field == 0 {
                (profile, 0)
            } else {
                (workspace, 1)
            };
            f.set_cursor_position((inner.x + 12 + input.cursor_pos().1 as u16, inner.y + row));
        }
        Modal::AddWorkspace {
            folder,
            name,
            field,
        } => {
            let r = centered(area, 70, 7);
            f.render_widget(Clear, r);
            let line = |label: &str, input: &str, active: bool| {
                let style = if active {
                    Style::new().fg(ACCENT).bold()
                } else {
                    DIM
                };
                Line::from(vec![
                    Span::styled(format!("{label:>10}: "), style),
                    Span::raw(input.to_owned()),
                ])
            };
            let b = block("Add workspace", true);
            let inner = b.inner(r);
            let lines = vec![
                line("folder", folder.text(), *field == 0),
                line("name", name.text(), *field == 1),
                Line::from(""),
                Line::from(Span::styled(
                    "no name: the folder's · Tab switch · Enter add · Esc cancel",
                    DIM,
                )),
            ];
            f.render_widget(Paragraph::new(lines).block(b), r);
            let input = if *field == 0 { folder } else { name };
            f.set_cursor_position((
                inner.x + 12 + input.cursor_pos().1 as u16,
                inner.y + *field as u16,
            ));
        }
        Modal::Rename { input, .. } => {
            let r = centered(area, 60, 4);
            f.render_widget(Clear, r);
            let b = block("Rename", true);
            let inner = b.inner(r);
            let lines = vec![
                Line::from(input.text().to_owned()),
                Line::from(Span::styled("Enter rename · Esc cancel", DIM)),
            ];
            f.render_widget(Paragraph::new(lines).block(b), r);
            f.set_cursor_position((inner.x + input.cursor_pos().1 as u16, inner.y));
        }
        Modal::Confirm { question, .. } => {
            let r = centered(area, 60, 6);
            f.render_widget(Clear, r);
            let lines = vec![
                Line::from(question.clone()),
                Line::from(Span::styled("y yes · any other key no", DIM)),
            ];
            let p = Paragraph::new(lines).wrap(Wrap { trim: true });
            f.render_widget(p.block(block("Sure?", true)), r);
        }
        Modal::Search { query, selected } => {
            let r = centered(area, 90, 24);
            f.render_widget(Clear, r);
            let search = &app.ctl.search;
            let hint = if search.running {
                "searching…".to_owned()
            } else if search.query.is_empty() {
                "Enter searches titles, folders and what was said, archived sessions too".into()
            } else {
                match search.found.len() {
                    0 => format!("nothing found for \"{}\"", search.query),
                    n => format!("{n} session(s) · ↑↓ choose · Enter open"),
                }
            };
            let mut lines = vec![
                Line::from(vec![
                    Span::styled("search: ", Style::new().fg(ACCENT).bold()),
                    Span::raw(query.text().to_owned()),
                ]),
                Line::from(Span::styled(hint, DIM)),
            ];
            let b = block("Search sessions", true);
            let inner = b.inner(r);
            // Two lines a row; the chosen one stays in sight.
            let fits = (usize::from(inner.height).saturating_sub(2) / 2).max(1);
            let first = (selected + 1).saturating_sub(fits);
            for (i, found) in search.found.iter().enumerate().skip(first).take(fits) {
                let style = if i == *selected {
                    Style::new().bg(Color::Rgb(40, 44, 52))
                } else {
                    Style::new()
                };
                let meta = [
                    found.archived.then(|| "archived".to_owned()),
                    found.folder.clone(),
                    (found.hits.len() > 1).then(|| format!("{} matches", found.hits.len())),
                ];
                let meta = meta.into_iter().flatten().collect::<Vec<_>>().join(" · ");
                let said = found.hits.first().map(|h| h.snippet.replace('\n', " "));
                lines.push(
                    Line::from(vec![
                        Span::styled(truncate(&found.title, 50), Style::new().fg(ACCENT)),
                        Span::styled(format!("  {meta}"), DIM),
                    ])
                    .style(style),
                );
                let said = truncate(said.as_deref().unwrap_or_default().trim(), 84);
                lines.push(Line::from(Span::styled(format!("  {said}"), DIM)).style(style));
            }
            f.render_widget(Paragraph::new(lines).block(b), r);
            f.set_cursor_position((inner.x + 8 + query.cursor_pos().1 as u16, inner.y));
        }
        Modal::LoadPlugin { input } => {
            let r = centered(area, 80, 6);
            f.render_widget(Clear, r);
            let b = block("Load plugin", true);
            let inner = b.inner(r);
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(input.text().to_owned()),
                    Line::from(""),
                    Line::from(Span::styled(
                        "<slot> wasm:<dir> | process:<dir> | native:<name>",
                        DIM,
                    )),
                ])
                .block(b),
                r,
            );
            f.set_cursor_position((inner.x + input.cursor_pos().1 as u16, inner.y));
        }
        Modal::LogFilter { input } => {
            let r = centered(area, 60, 5);
            f.render_widget(Clear, r);
            let b = block("Filter events by topic", true);
            let inner = b.inner(r);
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(input.text().to_owned()),
                    Line::from(Span::styled(
                        "globs, space-separated: tool.call.* plugin.*",
                        DIM,
                    )),
                ])
                .block(b),
                r,
            );
            f.set_cursor_position((inner.x + input.cursor_pos().1 as u16, inner.y));
        }
    }
}

// ---- text helpers -----------------------------------------------------------

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or_default().to_owned()
}

fn truncate(s: &str, max: usize) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() > max {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    } else {
        s
    }
}

fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn duration(ms: i64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms / 1000) % 60)
    }
}

/// Word-wraps `text` to `width` columns (by chars).
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(10);
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let wl = word.chars().count();
            let ll = line.chars().count();
            if ll > 0 && ll + 1 + wl > width {
                out.push(std::mem::take(&mut line));
            }
            if wl > width {
                // Hard-break long words.
                let mut chars: Vec<char> = word.chars().collect();
                while chars.len() > width {
                    let rest = chars.split_off(width);
                    out.push(chars.iter().collect());
                    chars = rest;
                }
                line = chars.iter().collect();
                continue;
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        out.push(line);
    }
    while out.last().is_some_and(String::is_empty) && out.len() > 1 {
        out.pop();
    }
    out
}

/// `s` cut to at most `max` characters, with an ellipsis.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// "ctx 52k/160k" from the session's `prompt`-region gauge (ADR 0035), with
/// its tone.
fn context_meter(t: &pdh_client::Transcript) -> Option<(String, String)> {
    use pdh_client::pdh_protocol::view::NodeKind;
    let short = |n: u64| {
        if n >= 10_000 {
            format!("{}k", n / 1000)
        } else if n >= 1000 {
            format!("{:.1}k", n as f64 / 1e3)
        } else {
            n.to_string()
        }
    };
    t.views.iter().find_map(|(key, node)| {
        let prompt = t
            .view_meta
            .get(key)
            .is_some_and(|m| m.region == pdh_client::Region::Prompt);
        match &node.kind {
            NodeKind::Gauge { value, max, .. } if prompt && *max > 0 => Some((
                format!("ctx {}/{}", short(*value), short(*max)),
                node.attrs.tone.clone(),
            )),
            _ => None,
        }
    })
}
