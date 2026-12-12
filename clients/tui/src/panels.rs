//! The Panels tab: UI plugin view trees drawn with ratatui. Parsing and the
//! action order come from `pdh_client::view_model`, and the drawing from
//! `pdh_client::view_text` (shared with the daemon's previews, ADR 0042);
//! only the tab's frame is here.

use pdh_client::view_model;
use pdh_client::view_text::{self, Opts};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;

use crate::app::{App, Pane};
use crate::vt;

const DIM: Style = Style::new().fg(Color::DarkGray);

/// The Settings sections, the one shown marked, over as many lines as they
/// need.
fn sections(app: &App, width: u16) -> Vec<Line<'static>> {
    let (all, at) = app.sections();
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (i, s) in all.iter().enumerate() {
        let title = format!(" {} ", s.title());
        let w = title.chars().count() + 1;
        if used + w > width as usize && !spans.is_empty() {
            out.push(Line::from(std::mem::take(&mut spans)));
            used = 0;
        }
        used += w;
        spans.push(Span::styled(
            title,
            if i == at {
                Style::new().fg(Color::Cyan).bold().underlined()
            } else {
                DIM
            },
        ));
        spans.push(Span::raw(" "));
    }
    out.push(Line::from(spans));
    out
}

/// [`lines`] in `area`, scrolled so the selection shows.
/// Settings has its sections on top.
pub fn draw(f: &mut Frame, app: &App, area: Rect) {
    let mut area = area;
    if app.settings_shown() {
        let head = sections(app, area.width);
        let rows = Layout::vertical([
            Constraint::Length(head.len() as u16 + 1),
            Constraint::Min(1),
        ])
        .split(area);
        f.render_widget(Paragraph::new(Text::from(head)), rows[0]);
        area = rows[1];
        if app.keys_shown() {
            return crate::ui::draw_keys(f, app, area);
        }
    }
    let lines = lines(app, area.width);
    let height = area.height as usize;
    let at = view_text::selected_line(&lines).unwrap_or(0);
    // Some lines under the selection: a field's help, what comes next.
    let first = (at + 1 + height / 4)
        .saturating_sub(height)
        .min(lines.len().saturating_sub(height));
    let shown: Vec<Line<'static>> = lines.into_iter().skip(first).take(height).collect();
    f.render_widget(Paragraph::new(Text::from(shown)), area);
}

/// All views as lines; `selected` indexes `view_model::actions`.
pub fn lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(t) = app.transcript() else {
        return Vec::new();
    };
    let Some(shown) = app.shown_views() else {
        // A view pane whose view this session doesn't show (yet).
        let id = match &app.pane {
            Some(Pane::View { id, .. }) => id.as_str(),
            _ => "",
        };
        let mut have: Vec<String> = t
            .views
            .keys()
            .map(|(p, v)| view_model::view_id(t.views.keys(), p, v))
            .collect();
        have.dedup();
        let have = if have.is_empty() {
            "none yet".to_owned()
        } else {
            have.join(", ")
        };
        return vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("No view {id} here."),
                Style::new().bold(),
            )),
            Line::from(Span::styled(format!("Views: {have}"), DIM)),
        ];
    };
    let views = view_model::views(&shown);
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
    // What is being typed, with its cursor.
    let mut values = app.panel_values.clone();
    if let Some((field, input)) = &app.panel_edit {
        values.insert(field.clone(), input.with_cursor('▏'));
    }
    let mut action = 0usize;
    let terminal = |text: &str, rows: u16, cols: u16| vt::render(text, rows, cols);
    for v in views {
        // Settings names its sections above.
        if !app.settings_shown() {
            out.push(Line::from(Span::styled(
                format!("{} · {}", v.plugin, v.view),
                DIM,
            )));
        }
        let key = format!("{}/{}", v.plugin, v.view);
        let opts = Opts {
            width,
            selected: Some(app.panel_sel),
            field: Some(app.panel_field),
            view: &key,
            values: Some(&values),
            terminal: Some(&terminal),
            local: Some(&app.panel_local),
        };
        out.extend(view_text::tree(v.tree, &opts, &mut action));
        out.push(Line::from(""));
    }
    out
}
