//! The Panels tab: UI plugin view trees drawn with ratatui. Parsing and the
//! action order come from `pdh_client::view_model`, and the drawing from
//! `pdh_client::view_text` (shared with the daemon's previews, ADR 0042);
//! only the tab's frame is here.

use pdh_client::view_model;
use pdh_client::view_text::{self, Opts};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;

use crate::app::{App, Pane};
use crate::vt;

const DIM: Style = Style::new().fg(Color::DarkGray);

/// [`lines`] in `area`, scrolled so the selection shows.
pub fn draw(f: &mut Frame, app: &App, area: Rect) {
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
        out.push(Line::from(Span::styled(
            format!("{} · {}", v.plugin, v.view),
            DIM,
        )));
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
