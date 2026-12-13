//! View trees drawn as styled text lines (ratatui `Line`s): the TUI's Panels
//! tab, and the daemon's text previews (ADR 0042, decision 10), so both show
//! exactly the same drawing. Actions are numbered as in
//! [`crate::view_model::actions`]; `selected` highlights one.

use std::collections::HashMap;

use pdh_protocol::view::{Cell, Field, FieldKind, Node, NodeKind, Paging, sort_rows};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::view_model::{self, Block, Local};

const DIM: Style = Style::new().fg(Color::DarkGray);
/// What is selected; nothing else is drawn on this background
/// ([`selected_line`]).
const SELECTED: Style = Style::new()
    .bg(Color::Cyan)
    .fg(Color::Black)
    .add_modifier(Modifier::BOLD);

/// The line the selected action or field is on, so a client can scroll to
/// it.
pub fn selected_line(lines: &[Line<'_>]) -> Option<usize> {
    lines
        .iter()
        .position(|l| l.spans.iter().any(|s| s.style.bg == SELECTED.bg))
}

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
    /// The field to highlight when `selected` is a form (its submit button
    /// from the number of fields on). Without it, the submit button.
    pub field: Option<usize>,
    /// The views are the global host's: their key fields can be filled in.
    pub own: bool,
    /// The view's name, for field keys.
    pub view: &'a str,
    /// Field values typed but not submitted, by [`Field::key`].
    pub values: Option<&'a HashMap<String, String>>,
    /// Draws `terminal` nodes; without it their text is drawn plainly.
    pub terminal: Option<TerminalFn<'a>>,
    /// Open `details`, chosen tabs and sorts (ADR 0042).
    pub local: Option<&'a Local>,
}

impl<'a> Opts<'a> {
    fn narrower(&self, width: u16) -> Opts<'a> {
        Opts {
            width,
            selected: self.selected,
            field: self.field,
            own: self.own,
            view: self.view,
            values: self.values,
            terminal: self.terminal,
            local: self.local,
        }
    }
}

/// Under this many columns `columns` stack (ADR 0042).
pub const STACK_BELOW: u16 = 80;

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
                    format!("{pad}{}", with_icon(&n.attrs.icon, title)),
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
        NodeKind::Text { text } => {
            let style = match tone {
                "" => Style::new(),
                t => Style::new().fg(tone_color(t)),
            };
            for l in wrap(text, inner) {
                out.push(Line::from(Span::styled(format!("{pad}{l}"), style)));
            }
        }
        NodeKind::Markdown { text } => {
            let style = match tone {
                "" => Style::new(),
                t => Style::new().fg(tone_color(t)),
            };
            for mut l in crate::markdown::text_lines(text, inner, style) {
                l.spans.insert(0, Span::raw(pad.clone()));
                out.push(l);
            }
        }
        NodeKind::Stat { label, value } => out.push(Line::from(vec![
            Span::styled(format!("{pad}{} ", with_icon(&n.attrs.icon, label)), DIM),
            Span::styled(value.clone(), Style::new().bold()),
        ])),
        NodeKind::List { items, paging } => {
            for item in items {
                let mut sub = Vec::new();
                let narrower = opts.narrower(width.saturating_sub(indent as u16 + 2));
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
            more(out, &pad, paging, items.len(), opts, action, disabled);
        }
        NodeKind::Table {
            columns,
            rows,
            paging,
            ..
        } => {
            let texts: Vec<Vec<String>> = rows
                .iter()
                .map(|r| r.cells.iter().map(Cell::text).collect())
                .collect();
            let ncols = columns
                .len()
                .max(texts.iter().map(Vec::len).max().unwrap_or(0));
            let mut widths = vec![0usize; ncols];
            for (i, c) in columns.iter().enumerate() {
                widths[i] = widths[i].max(c.chars().count());
            }
            for r in &texts {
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
            let sort = opts
                .local
                .and_then(|l| l.sorts.get(&view_model::local_key(opts.view, n)));
            let mut head = columns.clone();
            if let Some((c, desc)) = sort
                && let Some(h) = head.get_mut(*c)
            {
                h.push_str(if *desc { " ▼" } else { " ▲" });
            }
            out.push(Line::from(Span::styled(
                format!("{pad}{}", fmt(&head)),
                Style::new().fg(Color::Cyan),
            )));
            // Actions are numbered in the rows' own order, whatever the sort.
            let mut first = Vec::with_capacity(rows.len());
            let mut at = *action;
            for r in rows {
                first.push(at);
                at += usize::from(r.is_action())
                    + r.cells
                        .iter()
                        .map(|c| match c {
                            Cell::Node(c) => view_model::count(c),
                            Cell::Text(_) => 0,
                        })
                        .sum::<usize>();
            }
            let order = match sort {
                Some((c, desc)) => sort_rows(rows, *c, *desc),
                None => (0..rows.len()).collect(),
            };
            for i in order {
                let r = &rows[i];
                let selected = r.is_action() && opts.selected == Some(first[i]);
                let style = if selected {
                    Style::new().bg(Color::Cyan).fg(Color::Black)
                } else if !r.tone.is_empty() {
                    Style::new().fg(tone_color(&r.tone))
                } else {
                    Style::new()
                };
                let mut line = format!("{pad}{}", fmt(&texts[i]));
                if r.is_action() && r.command.is_empty() {
                    line.push_str(" ↗");
                }
                out.push(Line::from(Span::styled(line, style)));
            }
            *action = at;
            more(out, &pad, paging, rows.len(), opts, action, disabled);
        }
        NodeKind::Row { children, .. } => {
            // One line when every child fits on one, else stacked.
            let mut parts = Vec::new();
            let mut a = *action;
            for c in children {
                let mut sub = Vec::new();
                node(
                    &mut sub,
                    c,
                    0,
                    &opts.narrower(inner as u16),
                    &mut a,
                    disabled,
                );
                parts.push(sub);
            }
            let one = parts.iter().all(|p| p.len() <= 1)
                && parts.iter().flatten().map(|l| l.width() + 2).sum::<usize>() <= inner;
            if one {
                let mut spans = vec![Span::raw(pad.clone())];
                for (i, p) in parts.into_iter().flatten().enumerate() {
                    if i > 0 {
                        spans.push(Span::raw("  "));
                    }
                    spans.extend(p.spans);
                }
                out.push(Line::from(spans));
            } else {
                for l in parts.into_iter().flatten() {
                    let mut spans = vec![Span::raw(pad.clone())];
                    spans.extend(l.spans);
                    out.push(Line::from(spans));
                }
            }
            *action = a;
        }
        NodeKind::Columns { children, weights } => {
            if width < STACK_BELOW || children.len() < 2 {
                for c in children {
                    node(out, c, indent, opts, action, disabled);
                }
            } else {
                let gap = 2;
                let room = inner.saturating_sub(gap * (children.len() - 1));
                let total: u32 = (0..children.len())
                    .map(|i| weights.get(i).copied().unwrap_or(1).max(1))
                    .sum();
                let cols: Vec<usize> = (0..children.len())
                    .map(|i| {
                        room * weights.get(i).copied().unwrap_or(1).max(1) as usize / total as usize
                    })
                    .collect();
                let drawn: Vec<Vec<Line<'static>>> = children
                    .iter()
                    .zip(&cols)
                    .map(|(c, w)| {
                        let mut sub = Vec::new();
                        node(
                            &mut sub,
                            c,
                            0,
                            &opts.narrower(*w as u16 + 2),
                            action,
                            disabled,
                        );
                        sub
                    })
                    .collect();
                let height = drawn.iter().map(Vec::len).max().unwrap_or(0);
                for row in 0..height {
                    let mut spans = vec![Span::raw(pad.clone())];
                    for (i, (col, w)) in drawn.iter().zip(&cols).enumerate() {
                        let l = col.get(row).cloned().unwrap_or_default();
                        let used = l.width();
                        spans.extend(l.spans);
                        if i + 1 < drawn.len() {
                            spans.push(Span::raw(" ".repeat(w.saturating_sub(used) + gap)));
                        }
                    }
                    out.push(Line::from(spans));
                }
            }
        }
        NodeKind::Details {
            summary,
            open,
            children,
        } => {
            let key = view_model::local_key(opts.view, n);
            let shown = opts.local.map_or(*open, |l| l.is_open(&key, *open));
            let selected = take(action);
            let style = if selected {
                Style::new().bg(Color::Cyan).fg(Color::Black)
            } else {
                Style::new().bold()
            };
            // Wrapped under its text, the arrow only on the first line.
            let arrow = if shown { "▾" } else { "▸" };
            for (k, l) in wrap(summary, inner.saturating_sub(2).max(1))
                .into_iter()
                .enumerate()
            {
                let lead = if k == 0 { arrow } else { " " };
                out.push(Line::from(Span::styled(format!("{pad}{lead} {l}"), style)));
            }
            for c in children {
                if shown {
                    node(out, c, indent + 2, opts, action, disabled);
                } else {
                    *action += view_model::count(c);
                }
            }
        }
        NodeKind::Tabs { tabs, selected } => {
            let key = view_model::local_key(opts.view, n);
            let chosen = opts
                .local
                .map_or(*selected, |l| l.tab(&key, *selected, tabs.len()))
                .min(tabs.len().saturating_sub(1));
            let mut spans = vec![Span::raw(pad.clone())];
            for (i, t) in tabs.iter().enumerate() {
                let sel = take(action);
                let style = if sel {
                    Style::new().bg(Color::Cyan).fg(Color::Black)
                } else if i == chosen {
                    Style::new()
                        .fg(Color::Cyan)
                        .bold()
                        .add_modifier(Modifier::UNDERLINED)
                } else {
                    DIM
                };
                let badge = if t.badge.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", t.badge)
                };
                spans.push(Span::styled(format!(" {}{badge} ", t.label), style));
                spans.push(Span::styled("│", DIM));
            }
            spans.pop();
            out.push(Line::from(spans));
            for (i, t) in tabs.iter().enumerate() {
                for c in &t.children {
                    if i == chosen {
                        node(out, c, indent + 2, opts, action, disabled);
                    } else {
                        *action += view_model::count(c);
                    }
                }
            }
        }
        NodeKind::Diff {
            text,
            path,
            hunk_actions,
        } => {
            if !path.is_empty() {
                out.push(Line::from(Span::styled(
                    format!("{pad}{path}"),
                    Style::new().bold(),
                )));
            }
            let (head, hunks) = pdh_protocol::view::diff_hunks(text);
            for l in head {
                out.push(diff_line(&pad, l));
            }
            for h in hunks {
                out.push(diff_line(&pad, h.header));
                for l in h.lines {
                    out.push(diff_line(&pad, l));
                }
                if !hunk_actions.is_empty() {
                    let mut spans = vec![Span::raw(format!("{pad}  "))];
                    for a in hunk_actions {
                        let style = if take(action) {
                            Style::new().bg(Color::Cyan).fg(Color::Black)
                        } else if disabled {
                            DIM
                        } else {
                            Style::new().fg(tone_color_or(&a.tone, Color::Cyan))
                        };
                        spans.push(Span::styled(format!("[{}]", a.label), style));
                        spans.push(Span::raw(" "));
                    }
                    out.push(Line::from(spans));
                }
            }
        }
        NodeKind::Code {
            lang,
            text,
            path,
            start_line,
        } => {
            let lang = if lang.is_empty() {
                crate::highlight::lang_of_path(path)
            } else {
                lang.as_str()
            };
            if !path.is_empty() {
                let selected = take(action);
                let style = if selected {
                    Style::new().bg(Color::Cyan).fg(Color::Black)
                } else {
                    Style::new().fg(Color::Cyan)
                };
                let at = if *start_line > 1 {
                    format!("{path}:{start_line}")
                } else {
                    path.clone()
                };
                out.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled(format!("{at} ↗"), style),
                ]));
            }
            let first = (*start_line).max(1) as usize;
            let lines: Vec<&str> = text.lines().collect();
            let digits = (first + lines.len()).to_string().len();
            for (i, spans_of) in crate::highlight::lines(lang, text).into_iter().enumerate() {
                let mut spans = vec![Span::styled(format!("{pad}{:>digits$} │ ", first + i), DIM)];
                for (kind, s) in spans_of {
                    spans.push(Span::styled(s.to_owned(), code_style(kind)));
                }
                out.push(Line::from(spans));
            }
        }
        NodeKind::Chart {
            kind,
            series,
            x_label,
            y_label,
            stacked,
        } => chart(out, &pad, inner, *kind, series, *stacked, x_label, y_label),
        NodeKind::Icon { name } => out.push(Line::from(Span::styled(
            format!("{pad}{}", pdh_protocol::view::icon(name)),
            Style::new().fg(tone_color_or(tone, Color::Reset)),
        ))),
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
            out.push(button(
                &pad,
                &with_icon(&n.attrs.icon, label),
                selected,
                disabled,
                tone,
                link,
            ));
        }
        NodeKind::Form {
            fields,
            submit_label,
            submit_on,
            ..
        } => {
            let value_of = |f: &Field| {
                opts.values
                    .and_then(|v| v.get(&f.key(opts.view)).cloned())
                    .unwrap_or_else(|| f.value.clone())
            };
            let selected = take(action);
            let on = opts.field.filter(|_| selected);
            for (i, f) in fields.iter().enumerate() {
                field(out, &pad, f, &value_of(f), inner, on == Some(i));
                if !f.credential.is_empty() && !opts.own {
                    let why = format!("{pad}  {}", view_model::NOT_OWN);
                    out.push(Line::from(Span::styled(why, DIM)));
                }
            }
            let missing = !view_model::missing_required(fields, value_of).is_empty();
            if view_model::has_submit(fields, *submit_on) {
                out.push(button(
                    &pad,
                    submit_label,
                    selected && on.is_none_or(|i| i >= fields.len()),
                    disabled || missing,
                    tone,
                    false,
                ));
            }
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
            actions,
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
            let text = truncate(&with_icon(&n.attrs.icon, text), room);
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
            if !actions.is_empty() {
                let mut spans = vec![Span::styled(
                    format!(
                        "{pad}{}{nest_pad}⋯ ",
                        " ".repeat(8),
                        nest_pad = "  ".repeat(usize::from(*depth).min(3))
                    ),
                    DIM,
                )];
                for a in actions {
                    let style = if take(action) {
                        Style::new().bg(Color::Cyan).fg(Color::Black)
                    } else if disabled {
                        DIM
                    } else {
                        Style::new().fg(tone_color_or(&a.tone, Color::Cyan))
                    };
                    spans.push(Span::styled(format!("[{}]", a.label), style));
                    spans.push(Span::raw(" "));
                }
                out.push(Line::from(spans));
            }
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
        NodeKind::Scroll {
            children, paging, ..
        } => {
            for c in children {
                node(out, c, indent, opts, action, disabled);
            }
            more(out, &pad, paging, children.len(), opts, action, disabled);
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
                    SELECTED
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

/// A paged node's "N more" control.
fn more(
    out: &mut Vec<Line<'static>>,
    pad: &str,
    paging: &Paging,
    shown: usize,
    opts: &Opts<'_>,
    action: &mut usize,
    disabled: bool,
) {
    if paging.more.is_some() {
        let selected = opts.selected == Some(*action);
        *action += 1;
        out.push(button(
            pad,
            &view_model::more_label(paging, shown),
            selected,
            disabled,
            "quiet",
            false,
        ));
    } else if let Some(n) = paging.hidden(shown) {
        out.push(Line::from(Span::styled(format!("{pad}… {n} more"), DIM)));
    }
}

/// One form field: its label and value as its kind draws it, then its help
/// and error lines.
fn field(
    out: &mut Vec<Line<'static>>,
    pad: &str,
    f: &Field,
    value: &str,
    inner: usize,
    selected: bool,
) {
    let label = format!(
        "{}{}:",
        if f.label.is_empty() {
            &f.name
        } else {
            &f.label
        },
        if f.required { "*" } else { "" }
    );
    let label = [
        Span::raw(pad.to_owned()),
        Span::styled(label, if selected { SELECTED } else { DIM }),
        Span::raw(" "),
    ];
    let line = |rest: Vec<Span<'static>>| {
        let mut spans = label.to_vec();
        spans.extend(rest);
        Line::from(spans)
    };
    let placeholder = |v: &str| -> Span<'static> {
        if v.is_empty() {
            Span::styled(f.placeholder.clone(), DIM)
        } else {
            Span::raw(v.to_owned())
        }
    };
    let mut help_inline = false;
    match f.kind {
        FieldKind::Toggle => {
            let on = matches!(f.typed(value), serde_json::Value::Bool(true));
            let mut l = line(vec![Span::styled(
                if on { "[x]" } else { "[ ]" },
                Style::new().fg(Color::Cyan),
            )]);
            // What it does beside it, where it fits.
            help_inline =
                !f.help.is_empty() && l.width() + 2 + f.help.chars().count() <= pad.len() + inner;
            if help_inline {
                l.push_span(Span::styled(format!("  {}", f.help), DIM));
            }
            out.push(l);
        }
        FieldKind::Select => {
            let shown = f
                .options
                .iter()
                .find(|o| o.value == value)
                .map(|o| Field::option_label(o).to_owned())
                .unwrap_or_else(|| value.to_owned());
            out.push(line(vec![placeholder(&shown), Span::styled(" ▾", DIM)]));
        }
        FieldKind::Secret => {
            let masked = "•".repeat(value.chars().count().min(12));
            out.push(line(vec![placeholder(&masked)]));
        }
        FieldKind::Multiline => {
            out.push(line(Vec::new()));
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
            out.push(line(vec![placeholder(value)]));
        }
    }
    if !f.help.is_empty() && !help_inline {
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

/// `label` with its icon's glyph before it, if it names one.
fn with_icon(icon: &str, label: &str) -> String {
    match pdh_protocol::view::icon(icon) {
        "" => label.to_owned(),
        g => format!("{g} {label}"),
    }
}

fn diff_line(pad: &str, l: &str) -> Line<'static> {
    let style = if l.starts_with('+') && !l.starts_with("+++") {
        Style::new().fg(Color::Green)
    } else if l.starts_with('-') && !l.starts_with("---") {
        Style::new().fg(Color::Red)
    } else if l.starts_with("@@") {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new()
    };
    Line::from(Span::styled(format!("{pad}{l}"), style))
}

/// How a highlighted span looks in a terminal (the TUI's chat and the text
/// render): the GUI's colours, in the 16 a terminal has.
pub fn code_style(kind: crate::highlight::Kind) -> Style {
    use crate::highlight::Kind;
    match kind {
        Kind::Plain => Style::new(),
        Kind::Keyword => Style::new().fg(Color::Magenta),
        Kind::String | Kind::Added => Style::new().fg(Color::Green),
        Kind::Number | Kind::Constant => Style::new().fg(Color::LightYellow),
        Kind::Comment => DIM.italic(),
        Kind::Type => Style::new().fg(Color::Yellow),
        Kind::Function => Style::new().fg(Color::Blue),
        Kind::Property | Kind::Variable | Kind::Removed => Style::new().fg(Color::Red),
        Kind::Punct => DIM,
        Kind::Meta => Style::new().fg(Color::Cyan),
    }
}

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// A chart in block characters (ADR 0042): a sparkline per series for
/// `line` and `sparkline`; for `bar`, a row per x with a bar per series
/// (segments of one bar when `stacked`).
#[allow(clippy::too_many_arguments)]
fn chart(
    out: &mut Vec<Line<'static>>,
    pad: &str,
    inner: usize,
    kind: pdh_protocol::view::ChartKind,
    series: &[pdh_protocol::view::Series],
    stacked: bool,
    x_label: &str,
    y_label: &str,
) {
    use pdh_protocol::view::ChartKind;
    if !y_label.is_empty() {
        out.push(Line::from(Span::styled(format!("{pad}{y_label}"), DIM)));
    }
    let label_w = series
        .iter()
        .map(|s| s.label.chars().count())
        .max()
        .unwrap_or(0);
    match kind {
        ChartKind::Line | ChartKind::Sparkline => {
            for s in series {
                let (lo, hi) = s.points.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
                    (lo.min(p.y), hi.max(p.y))
                });
                let room = inner.saturating_sub(label_w + 2).max(4);
                // The newest points when there are more than columns.
                let pts = &s.points[s.points.len().saturating_sub(room)..];
                let spark: String = pts
                    .iter()
                    .map(|p| {
                        let share = if hi > lo { (p.y - lo) / (hi - lo) } else { 0.5 };
                        BLOCKS[((share * 7.0).round() as usize).min(7)]
                    })
                    .collect();
                let mut spans = vec![Span::raw(pad.to_owned())];
                if !s.label.is_empty() || label_w > 0 {
                    spans.push(Span::styled(format!("{:<label_w$}  ", s.label), DIM));
                }
                spans.push(Span::styled(
                    spark,
                    Style::new().fg(tone_color_or(&s.tone, Color::Cyan)),
                ));
                if kind == ChartKind::Line && !s.points.is_empty() {
                    spans.push(Span::styled(format!("  {} – {}", num(lo), num(hi)), DIM));
                }
                out.push(Line::from(spans));
            }
        }
        ChartKind::Bar => {
            // Every x in first-seen order.
            let mut xs: Vec<&str> = Vec::new();
            for s in series {
                for p in &s.points {
                    if !xs.contains(&p.x.as_str()) {
                        xs.push(&p.x);
                    }
                }
            }
            let y = |s: &pdh_protocol::view::Series, x: &str| {
                s.points
                    .iter()
                    .filter(|p| p.x == x)
                    .map(|p| p.y.max(0.0))
                    .sum::<f64>()
            };
            let max = xs
                .iter()
                .map(|x| {
                    if stacked {
                        series.iter().map(|s| y(s, x)).sum::<f64>()
                    } else {
                        series.iter().map(|s| y(s, x)).fold(0.0, f64::max)
                    }
                })
                .fold(0.0, f64::max);
            let x_w = xs.iter().map(|x| x.chars().count()).max().unwrap_or(0);
            let room = inner.saturating_sub(x_w + 12).max(4);
            let cols = |v: f64| {
                if max > 0.0 {
                    (v / max * room as f64).round() as usize
                } else {
                    0
                }
            };
            for x in &xs {
                if stacked || series.len() == 1 {
                    let mut spans = vec![Span::styled(format!("{pad}{x:<x_w$} "), DIM)];
                    let mut total = 0.0;
                    for s in series {
                        let v = y(s, x);
                        total += v;
                        spans.push(Span::styled(
                            "█".repeat(cols(v)),
                            Style::new().fg(tone_color_or(&s.tone, Color::Cyan)),
                        ));
                    }
                    spans.push(Span::raw(format!(" {}", num(total))));
                    out.push(Line::from(spans));
                } else {
                    for (i, s) in series.iter().enumerate() {
                        let v = y(s, x);
                        let head = if i == 0 {
                            (*x).to_owned()
                        } else {
                            String::new()
                        };
                        out.push(Line::from(vec![
                            Span::styled(format!("{pad}{head:<x_w$} "), DIM),
                            Span::styled(
                                "█".repeat(cols(v)),
                                Style::new().fg(tone_color_or(&s.tone, Color::Cyan)),
                            ),
                            Span::raw(format!(" {} {}", num(v), s.label)),
                        ]));
                    }
                }
            }
        }
    }
    if !x_label.is_empty() {
        out.push(Line::from(Span::styled(format!("{pad}{x_label}"), DIM)));
    }
}

/// A number without a needless fraction: `3`, `2.5`, `0.12`.
fn num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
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
    fn a_long_details_summary_wraps_under_its_text() {
        let text = draw(
            json!({"type": "details", "summary": "word ".repeat(30), "children": []}),
            None,
        );
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() > 1, "{text}");
        assert!(lines[0].starts_with("▸ word"), "{text}");
        assert!(lines[1].starts_with("  word"), "{text}");
        assert!(lines.iter().all(|l| l.chars().count() <= 60), "{text}");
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
