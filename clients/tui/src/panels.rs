//! The Panels tab: UI plugin view trees drawn with ratatui. Parsing and the
//! action order come from `pdh_client::view_model`, shared with the native
//! client; only the drawing is here.

use pdh_client::pdh_protocol::view::Node;
use pdh_client::view_model::{self, Block};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::App;
use crate::{ui, vt};

const DIM: Style = Style::new().fg(Color::DarkGray);

/// All views as lines; `selected` indexes `view_model::actions`.
pub fn lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(t) = app.transcript() else {
        return Vec::new();
    };
    let views = view_model::views(&t.views);
    if views.is_empty() {
        return vec![
            Line::from(""),
            Line::from(Span::styled("No panels.", Style::new().bold())),
            Line::from(Span::styled(
                "UI plugins (world ui-plugin) show up here; add one to the profile, e.g. plugins-dist/cost-panel.",
                DIM,
            )),
        ];
    }
    let mut out = Vec::new();
    let mut action = 0usize;
    for v in views {
        out.push(Line::from(Span::styled(
            format!("{} · {}", v.plugin, v.view),
            DIM,
        )));
        node(&mut out, v.tree, 0, width, app.panel_sel, &mut action);
        out.push(Line::from(""));
    }
    out
}

fn node(
    out: &mut Vec<Line<'static>>,
    n: &Node,
    indent: usize,
    width: u16,
    sel: usize,
    action: &mut usize,
) {
    let pad = " ".repeat(indent);
    let inner = (width as usize).saturating_sub(indent + 2).max(10);
    match n {
        Node::Panel { title, children } => {
            if !title.is_empty() {
                out.push(Line::from(Span::styled(
                    format!("{pad}{title}"),
                    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )));
            }
            for b in view_model::blocks(children) {
                match b {
                    Block::Stats(row) => {
                        let mut spans = vec![Span::raw(format!("{pad}  "))];
                        for (i, (label, value)) in row.iter().enumerate() {
                            if i > 0 {
                                spans.push(Span::styled("  │  ", DIM));
                            }
                            spans.push(Span::styled(format!("{label} "), DIM));
                            spans.push(Span::styled((*value).to_owned(), Style::new().bold()));
                        }
                        out.push(Line::from(spans));
                    }
                    Block::Buttons(row) => {
                        for c in row {
                            node(out, c, indent + 2, width, sel, action);
                        }
                    }
                    Block::Node(c) => node(out, c, indent + 2, width, sel, action),
                }
            }
        }
        Node::Text { text } | Node::Markdown { text } => {
            for l in ui::wrap(text, inner) {
                out.push(Line::from(format!("{pad}{l}")));
            }
        }
        Node::Stat { label, value } => out.push(Line::from(vec![
            Span::styled(format!("{pad}{label} "), DIM),
            Span::styled(value.clone(), Style::new().bold()),
        ])),
        Node::List { items } => {
            for item in items {
                let mut sub = Vec::new();
                node(
                    &mut sub,
                    item,
                    0,
                    width.saturating_sub(indent as u16 + 2),
                    sel,
                    action,
                );
                for (i, l) in sub.into_iter().enumerate() {
                    let mut spans = vec![Span::raw(format!(
                        "{pad}{}",
                        if i == 0 { "• " } else { "  " }
                    ))];
                    spans.extend(l.spans);
                    out.push(Line::from(spans));
                }
            }
        }
        Node::Table { columns, rows } => {
            let n = columns
                .len()
                .max(rows.iter().map(Vec::len).max().unwrap_or(0));
            let mut widths = vec![0usize; n];
            for (i, c) in columns.iter().enumerate() {
                widths[i] = widths[i].max(c.chars().count());
            }
            for r in rows {
                for (i, c) in r.iter().enumerate() {
                    widths[i] = widths[i].max(c.chars().count());
                }
            }
            let fmt = |cells: &[String]| {
                cells
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{c:<w$}", w = widths[i]))
                    .collect::<Vec<_>>()
                    .join("  ")
            };
            out.push(Line::from(Span::styled(
                format!("{pad}{}", fmt(columns)),
                Style::new().fg(Color::Cyan),
            )));
            for r in rows {
                out.push(Line::from(format!("{pad}{}", fmt(r))));
            }
        }
        Node::Diff { text } => {
            for l in text.lines() {
                let style = if l.starts_with('+') && !l.starts_with("+++") {
                    Style::new().fg(Color::Green)
                } else if l.starts_with('-') && !l.starts_with("---") {
                    Style::new().fg(Color::Red)
                } else if l.starts_with("@@") {
                    Style::new().fg(Color::Cyan)
                } else {
                    Style::new()
                };
                out.push(Line::from(Span::styled(format!("{pad}{l}"), style)));
            }
        }
        Node::Terminal { stream, text } => {
            out.push(Line::from(Span::styled(format!("{pad}┌ {stream}"), DIM)));
            for l in vt::render(text, 20, inner as u16) {
                let mut spans = vec![Span::styled(format!("{pad}│ "), DIM)];
                spans.extend(l.spans);
                out.push(Line::from(spans));
            }
        }
        Node::Button { label, .. } => {
            out.push(button(&pad, label, *action == sel));
            *action += 1;
        }
        Node::Form {
            fields,
            submit_label,
            ..
        } => {
            for f in fields {
                out.push(Line::from(vec![
                    Span::styled(
                        format!(
                            "{pad}{}: ",
                            if f.label.is_empty() {
                                &f.name
                            } else {
                                &f.label
                            }
                        ),
                        DIM,
                    ),
                    Span::raw(f.value.clone()),
                ]));
            }
            out.push(button(&pad, submit_label, *action == sel));
            *action += 1;
        }
        Node::Timeline { lanes, total_ms } => {
            let total = (*total_ms).max(1);
            let cols = inner.saturating_sub(8).max(10);
            for lane in lanes {
                let mut cells: Vec<Option<&str>> = vec![None; cols];
                for s in &lane.spans {
                    let a = (s.start_ms.min(total) as u128 * cols as u128 / total as u128) as usize;
                    let b = (s.end_ms.min(total) as u128 * cols as u128).div_ceil(total as u128)
                        as usize;
                    for c in cells
                        .iter_mut()
                        .take(b.max(a + 1).min(cols))
                        .skip(a.min(cols - 1))
                    {
                        *c = Some(s.tone.as_str());
                    }
                }
                let mut spans = vec![Span::styled(
                    format!("{pad}{:<7} ", truncate(&lane.label, 7)),
                    DIM,
                )];
                spans.extend(cells.into_iter().map(|c| match c {
                    Some(tone) => Span::styled("█", Style::new().fg(tone_color(tone))),
                    None => Span::styled("·", DIM),
                }));
                out.push(Line::from(spans));
            }
            out.push(Line::from(Span::styled(
                format!(
                    "{pad}{:<8}0{:>w$}",
                    "",
                    duration(*total_ms),
                    w = cols.saturating_sub(1)
                ),
                DIM,
            )));
        }
        Node::Entry {
            tag,
            tone,
            text,
            indent: depth,
            marker,
            meta,
            ..
        } => {
            let gutter = format!("{:<8}", truncate(marker, 8));
            let nest = "  ".repeat(usize::from(*depth).min(3));
            let badge = format!("[{tag}]");
            let room = inner
                .saturating_sub(gutter.chars().count() + nest.len() + badge.chars().count() + 1)
                .saturating_sub(if meta.is_empty() {
                    0
                } else {
                    meta.chars().count() + 2
                })
                .max(8);
            let text = truncate(text, room);
            let fill = room.saturating_sub(text.chars().count());
            let mut spans = vec![
                Span::styled(format!("{pad}{gutter}"), Style::new().fg(Color::Cyan)),
                Span::raw(nest),
                Span::styled(badge, Style::new().fg(tone_color(tone)).bold()),
                Span::raw(format!(" {text}")),
            ];
            if !meta.is_empty() {
                spans.push(Span::styled(format!("{}  {meta}", " ".repeat(fill)), DIM));
            }
            out.push(Line::from(spans));
        }
        Node::Gauge {
            value,
            max,
            tone,
            label,
            detail,
        } => {
            let share = if *max > 0 {
                (*value as f64 / *max as f64).min(1.0)
            } else {
                0.0
            };
            let width = 20usize;
            let filled = (share * width as f64).round() as usize;
            let bar = format!("{}{}", "█".repeat(filled), "░".repeat(width - filled));
            out.push(Line::from(vec![
                Span::raw(pad.clone()),
                Span::styled(bar, Style::new().fg(tone_color(tone))),
                Span::raw(format!(" {label}")),
                Span::styled(format!("  {detail}"), DIM),
            ]));
        }
        // The TUI scrolls the whole tab; a scroll region's rows are drawn
        // inline, where they sit (ADR 0033).
        Node::Scroll { children, .. } => {
            for c in children {
                node(out, c, indent, width, sel, action);
            }
        }
        Node::Badges { items } => {
            let mut spans = vec![Span::raw(pad.clone())];
            for b in items {
                spans.push(Span::styled(
                    format!("[{}]", b.label),
                    Style::new().fg(tone_color(&b.tone)).bold(),
                ));
                spans.push(Span::raw(" "));
            }
            out.push(Line::from(spans));
        }
        Node::Toolbar { items } => {
            let mut spans = vec![Span::raw(pad.clone())];
            for item in items {
                let style = if *action == sel {
                    Style::new().bg(Color::Cyan).fg(Color::Black).bold()
                } else if item.on {
                    Style::new().fg(Color::Cyan).bold()
                } else {
                    DIM
                };
                let mark = if item.on { "●" } else { "○" };
                spans.push(Span::styled(format!("[{mark} {}]", item.label), style));
                spans.push(Span::raw(" "));
                *action += 1;
            }
            out.push(Line::from(spans));
        }
        Node::Unsupported { kind } => {
            out.push(Line::from(Span::styled(
                format!("{pad}[unsupported view node: {kind}]"),
                DIM,
            )));
        }
    }
}

/// The color a view `tone` names (ADR 0017); unknown tones are dim.
fn tone_color(tone: &str) -> Color {
    match tone {
        "user" => Color::Blue,
        "context" => Color::Magenta,
        "model" => Color::Green,
        "tool" => Color::Yellow,
        "subagent" => Color::LightCyan,
        "error" => Color::Red,
        "ok" => Color::Green,
        "warn" => Color::Yellow,
        _ => Color::DarkGray,
    }
}

fn truncate(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or_default();
    if line.chars().count() > max {
        let mut out: String = line.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    } else {
        line.to_owned()
    }
}

fn duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{:.1}s", ms as f64 / 1_000.0),
        _ => format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1_000),
    }
}

fn button(pad: &str, label: &str, selected: bool) -> Line<'static> {
    let style = if selected {
        Style::new().bg(Color::Cyan).fg(Color::Black).bold()
    } else {
        Style::new().fg(Color::Cyan)
    };
    Line::from(vec![
        Span::raw(pad.to_owned()),
        Span::styled(format!("[ {label} ]"), style),
    ])
}
