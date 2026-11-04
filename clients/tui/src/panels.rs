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
        Node::Unsupported { kind } => {
            out.push(Line::from(Span::styled(
                format!("{pad}[unsupported view node: {kind}]"),
                DIM,
            )));
        }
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
