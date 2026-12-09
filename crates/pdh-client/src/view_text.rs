//! View trees drawn as styled text lines (ratatui `Line`s): the TUI's Panels
//! tab, and the daemon's text previews (ADR 0042, decision 10), so both show
//! exactly the same drawing. Actions are numbered as in
//! [`crate::view_model::actions`]; `selected` highlights one.

use std::collections::HashMap;

use pdh_protocol::view::{Field, FieldKind, Node, NodeKind};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::view_model::{self, Block};

const DIM: Style = Style::new().fg(Color::DarkGray);

/// Draws a terminal node's text (the TUI renders ANSI through its VT).
pub type TerminalFn<'a> = &'a dyn Fn(&str, u16, u16) -> Vec<Line<'static>>;

/// How to draw one view.
#[derive(Default)]
pub struct Opts<'a> {
    /// Columns available.
    pub width: u16,
    /// The action to highlight (`view_model` order, counted across the
    /// views drawn with the same counter).
    pub selected: Option<usize>,
    /// The view's name, for field keys.
    pub view: &'a str,
    /// Field values typed but not submitted, by [`Field::key`].
    pub values: Option<&'a HashMap<String, String>>,
    /// Draws `terminal` nodes; without it their text is drawn plainly.
    pub terminal: Option<TerminalFn<'a>>,
}

/// Draws `tree`, numbering actions from `*action` on.
pub fn tree(tree: &Node, opts: &Opts<'_>, action: &mut usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    node(&mut out, tree, 0, opts, action, false);
    out
}

/// Lines as plain text, one per line, trailing spaces trimmed.
pub fn plain(lines: &[Line<'_>]) -> String {
    let mut s = String::new();
    for l in lines {
        let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
        s.push_str(text.trim_end());
        s.push('\n');
    }
    s
}

fn node(
    out: &mut Vec<Line<'static>>,
    n: &Node,
    indent: usize,
    opts: &Opts<'_>,
    action: &mut usize,
    disabled: bool,
) {
    let n = n.drawable();
    let disabled = disabled || n.attrs.disabled;
    let tone = n.attrs.tone.as_str();
    let pad = " ".repeat(indent);
    let width = opts.width;
    let inner = (width as usize).saturating_sub(indent + 2).max(10);
    let take = |action: &mut usize| {
        let selected = opts.selected == Some(*action);
        *action += 1;
        selected
    };
    match &n.kind {
        NodeKind::Panel { title, children } => {
            if !title.is_empty() {
                out.push(Line::from(Span::styled(
                    format!("{pad}{title}"),
                    Style::new()
                        .fg(tone_color_or(tone, Color::Cyan))
                        .add_modifier(Modifier::BOLD),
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
                            node(out, c, indent + 2, opts, action, disabled);
                        }
                    }
                    Block::Node(c) => node(out, c, indent + 2, opts, action, disabled),
                }
            }
        }
        NodeKind::Text { text } | NodeKind::Markdown { text } => {
            let style = match tone {
                "" => Style::new(),
                t => Style::new().fg(tone_color(t)),
            };
            for l in wrap(text, inner) {
                out.push(Line::from(Span::styled(format!("{pad}{l}"), style)));
            }
        }
        NodeKind::Stat { label, value } => out.push(Line::from(vec![
            Span::styled(format!("{pad}{label} "), DIM),
            Span::styled(value.clone(), Style::new().bold()),
        ])),
        NodeKind::List { items } => {
            for item in items {
                let mut sub = Vec::new();
                let narrower = Opts {
                    width: width.saturating_sub(indent as u16 + 2),
                    selected: opts.selected,
                    view: opts.view,
                    values: opts.values,
                    terminal: opts.terminal,
                };
                node(&mut sub, item, 0, &narrower, action, disabled);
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
        NodeKind::Table { columns, rows } => {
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
        NodeKind::Diff { text } => {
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
        NodeKind::Terminal { stream, text } => {
            out.push(Line::from(Span::styled(format!("{pad}┌ {stream}"), DIM)));
            let body = match opts.terminal {
                Some(draw) => draw(text, 20, inner as u16),
                None => text
                    .lines()
                    .rev()
                    .take(20)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|l| Line::from(l.to_owned()))
                    .collect(),
            };
            for l in body {
                let mut spans = vec![Span::styled(format!("{pad}│ "), DIM)];
                spans.extend(l.spans);
                out.push(Line::from(spans));
            }
        }
        NodeKind::Button {
            label,
            command,
            open,
            ..
        } => {
            let link = command.is_empty() && open.is_some();
            let selected = take(action);
            out.push(button(&pad, label, selected, disabled, tone, link));
        }
        NodeKind::Form {
            fields,
            submit_label,
            ..
        } => {
            let value_of = |f: &Field| {
                opts.values
                    .and_then(|v| v.get(&f.key(opts.view)).cloned())
                    .unwrap_or_else(|| f.value.clone())
            };
            for f in fields {
                field(out, &pad, f, &value_of(f), inner);
            }
            let missing = !view_model::missing_required(fields, value_of).is_empty();
            let selected = take(action);
            out.push(button(
                &pad,
                submit_label,
                selected,
                disabled || missing,
                tone,
                false,
            ));
        }
        NodeKind::Timeline { lanes, total_ms } => {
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
        NodeKind::Entry {
            tag,
            text,
            indent: depth,
            marker,
            meta,
            command,
            open,
            ..
        } => {
            let selected = if !command.is_empty() || open.is_some() {
                take(action)
            } else {
                false
            };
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
            let text_style = if selected {
                Style::new().bg(Color::Cyan).fg(Color::Black)
            } else if disabled {
                DIM
            } else {
                Style::new()
            };
            let mut spans = vec![
                Span::styled(format!("{pad}{gutter}"), Style::new().fg(Color::Cyan)),
                Span::raw(nest),
                Span::styled(badge, Style::new().fg(tone_color(tone)).bold()),
                Span::raw(" "),
                Span::styled(text, text_style),
            ];
            if !meta.is_empty() {
                spans.push(Span::styled(format!("{}  {meta}", " ".repeat(fill)), DIM));
            }
            out.push(Line::from(spans));
        }
        NodeKind::Gauge {
            value,
            max,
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
        // Text scrolls as a whole; a scroll region's rows are drawn inline,
        // where they sit (ADR 0033).
        NodeKind::Scroll { children, .. } => {
            for c in children {
                node(out, c, indent, opts, action, disabled);
            }
        }
        NodeKind::Badges { items } => {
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
        NodeKind::Toolbar { items } => {
            let mut spans = vec![Span::raw(pad.clone())];
            for item in items {
                let style = if take(action) {
                    Style::new().bg(Color::Cyan).fg(Color::Black).bold()
                } else if disabled {
                    DIM
                } else if item.on {
                    Style::new().fg(Color::Cyan).bold()
                } else {
                    DIM
                };
                let mark = if item.on { "●" } else { "○" };
                spans.push(Span::styled(format!("[{mark} {}]", item.label), style));
                spans.push(Span::raw(" "));
            }
            out.push(Line::from(spans));
        }
        NodeKind::Unsupported { kind } => {
            out.push(Line::from(Span::styled(
                format!("{pad}[unsupported view node: {kind}]"),
                DIM,
            )));
        }
    }
}

/// One form field: its label and value as its kind draws it, then its help
/// and error lines.
fn field(out: &mut Vec<Line<'static>>, pad: &str, f: &Field, value: &str, inner: usize) {
    let label = format!(
        "{pad}{}{}: ",
        if f.label.is_empty() {
            &f.name
        } else {
            &f.label
        },
        if f.required { "*" } else { "" }
    );
    let placeholder = |v: &str| -> Span<'static> {
        if v.is_empty() {
            Span::styled(f.placeholder.clone(), DIM)
        } else {
            Span::raw(v.to_owned())
        }
    };
    match f.kind {
        FieldKind::Toggle => {
            let on = matches!(f.typed(value), serde_json::Value::Bool(true));
            out.push(Line::from(vec![
                Span::styled(label, DIM),
                Span::styled(if on { "[x]" } else { "[ ]" }, Style::new().fg(Color::Cyan)),
            ]));
        }
        FieldKind::Select => {
            let shown = f
                .options
                .iter()
                .find(|o| o.value == value)
                .map(|o| Field::option_label(o).to_owned())
                .unwrap_or_else(|| value.to_owned());
            out.push(Line::from(vec![
                Span::styled(label, DIM),
                placeholder(&shown),
                Span::styled(" ▾", DIM),
            ]));
        }
        FieldKind::Secret => {
            let masked = "•".repeat(value.chars().count().min(12));
            out.push(Line::from(vec![
                Span::styled(label, DIM),
                placeholder(&masked),
            ]));
        }
        FieldKind::Multiline => {
            out.push(Line::from(Span::styled(label, DIM)));
            if value.is_empty() {
                out.push(Line::from(vec![
                    Span::raw(format!("{pad}  ")),
                    placeholder(""),
                ]));
            }
            for l in wrap(value, inner.saturating_sub(2)) {
                if !value.is_empty() {
                    out.push(Line::from(format!("{pad}  {l}")));
                }
            }
        }
        FieldKind::Text | FieldKind::Number | FieldKind::Path => {
            out.push(Line::from(vec![
                Span::styled(label, DIM),
                placeholder(value),
            ]));
        }
    }
    if !f.help.is_empty() {
        out.push(Line::from(Span::styled(format!("{pad}  {}", f.help), DIM)));
    }
    if !f.error.is_empty() {
        out.push(Line::from(Span::styled(
            format!("{pad}  {}", f.error),
            Style::new().fg(Color::Red),
        )));
    }
}

/// The color a view `tone` names (ADR 0017, 0042); unknown tones are dim.
pub fn tone_color(tone: &str) -> Color {
    tone_color_or(tone, Color::DarkGray)
}

fn tone_color_or(tone: &str, default: Color) -> Color {
    match tone {
        "user" => Color::Blue,
        "context" => Color::Magenta,
        "model" | "ok" => Color::Green,
        "tool" | "warn" => Color::Yellow,
        "subagent" | "primary" => Color::LightCyan,
        "error" | "danger" => Color::Red,
        "quiet" => Color::DarkGray,
        _ => default,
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

fn button(
    pad: &str,
    label: &str,
    selected: bool,
    disabled: bool,
    tone: &str,
    link: bool,
) -> Line<'static> {
    let style = if selected {
        Style::new().bg(Color::Cyan).fg(Color::Black).bold()
    } else if disabled {
        DIM
    } else {
        Style::new().fg(tone_color_or(tone, Color::Cyan))
    };
    let label = if link {
        format!("[ {label} ↗ ]")
    } else {
        format!("[ {label} ]")
    };
    Line::from(vec![Span::raw(pad.to_owned()), Span::styled(label, style)])
}

/// Word-wraps `text` to `width` columns (at least 10), hard-breaking long
/// words; paragraphs stay separate.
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn draw(v: serde_json::Value, selected: Option<usize>) -> String {
        let n = Node::parse(&v);
        let opts = Opts {
            width: 60,
            selected,
            view: "v",
            ..Default::default()
        };
        plain(&tree(&n, &opts, &mut 0))
    }

    #[test]
    fn typed_fields_draw_by_kind() {
        let text = draw(
            json!({"type": "form", "submit": "s", "submit_label": "Save", "fields": [
                {"name": "on", "label": "Enabled", "kind": "toggle", "value": "true"},
                {"name": "m", "label": "Mode", "kind": "select", "value": "a",
                 "options": [{"value": "a", "label": "Ask"}]},
                {"name": "k", "label": "Key", "kind": "secret", "value": "abc"},
                {"name": "w", "label": "Who", "required": true, "placeholder": "name",
                 "help": "Who to ping", "error": "Needed"}
            ]}),
            None,
        );
        assert_eq!(
            text,
            "Enabled: [x]\nMode: Ask ▾\nKey: •••\nWho*: name\n  Who to ping\n  Needed\n[ Save ]\n"
        );
    }

    #[test]
    fn unknown_kinds_draw_their_fallback_and_links_are_marked() {
        let text = draw(
            json!({"type": "panel", "children": [
                {"type": "hologram", "fallback": {"type": "text", "text": "flat"}},
                {"type": "hologram"},
                {"type": "button", "label": "Docs", "open": {"kind": "url", "url": "https://x"}}
            ]}),
            Some(0),
        );
        assert_eq!(
            text,
            "  flat\n  [unsupported view node: hologram]\n  [ Docs ↗ ]\n"
        );
    }

    #[test]
    fn entries_with_actions_count_as_actions() {
        let v = json!({"type": "panel", "children": [
            {"type": "entry", "text": "plain"},
            {"type": "entry", "text": "linked", "open": {"kind": "session", "id": "s"}},
            {"type": "button", "label": "B", "command": "b"}
        ]});
        let n = Node::parse(&v);
        let mut count = 0;
        tree(
            &n,
            &Opts {
                width: 60,
                ..Default::default()
            },
            &mut count,
        );
        assert_eq!(count, crate::view_model::view_actions("p", "v", &n).len());
        assert_eq!(count, 2);
    }
}
