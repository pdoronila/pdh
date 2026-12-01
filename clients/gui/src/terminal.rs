//! The terminal side panel (Cmd-J): the session's shell tabs, drawn from
//! `terminal.output` events through a [`pdh_vt`] screen per tab, with
//! keystrokes sent back as `terminal.input` (docs/adr/0020-terminal.md).
//!
//! The tabs are the daemon's, not this window's: the panel only mirrors
//! them. A tab appears on `terminal.opened` (or in a `terminal.list`
//! answer), its screen is the replay of its output, and it goes on
//! `terminal.closed`. Attaching replays the log, so a reopened window
//! rebuilds what each tab shows.

use std::collections::HashMap;
use std::ops::Range;

use gpui::{
    AnyElement, Context, Focusable, FontStyle, FontWeight, HighlightStyle, Hsla, KeyDownEvent,
    MouseButton, ScrollWheelEvent, SharedString, StyledText, UnderlineStyle, Window, div,
    prelude::*, px, rgb,
};
use pdh_vt::{Cell, Color, Row, ScreenHandle, Snapshot};
use serde_json::Value;

use crate::bridge::{Cmd, Update};
use crate::theme;
use crate::window::{Root, icon_button};

/// The panel's width (it is not resizable).
pub const FONT_FAMILY: &str = "Menlo";
pub const FONT_SIZE: f32 = 12.;
/// A cell's height (the line height).
pub const LINE_HEIGHT: f32 = 16.;
/// Padding around the screen.
const PAD: f32 = 8.;
/// What sits above the screen: the window header and the tab bar
/// (approximate; the screen is clipped, so a row too many only hides).
const CHROME_HEIGHT: f32 = crate::layout::HEADER_H + crate::layout::FOOTER_H + 32. + 32.;
/// The smallest grid a tab is resized to.
const MIN_COLS: u16 = 20;
const MIN_ROWS: u16 = 4;

/// One tab of a session, as this window draws it.
pub struct Tab {
    pub id: String,
    pub title: String,
    screen: Option<ScreenHandle>,
    /// The last `terminal.output` seq fed in (per tab; repeats are skipped).
    last_seq: Option<u64>,
    /// The screen as last read (refreshed when output arrived since).
    pub snapshot: Snapshot,
    dirty: bool,
    /// `(cols, rows)`, as the daemon last said.
    pub size: (u16, u16),
    /// The size this window last asked for, so it asks once.
    requested: Option<(u16, u16)>,
    /// Lines scrolled up into the history (0: following the live screen).
    pub back: usize,
}

impl Tab {
    fn new(id: &str, title: String, cols: u16, rows: u16) -> Self {
        let (cols, rows) = (cols.max(1), rows.max(1));
        Self {
            id: id.to_owned(),
            title,
            screen: ScreenHandle::new(rows, cols, pdh_vt::DEFAULT_SCROLLBACK).ok(),
            last_seq: None,
            snapshot: Snapshot::default(),
            dirty: true,
            size: (cols, rows),
            requested: None,
            back: 0,
        }
    }

    fn feed(&mut self, seq: Option<u64>, data: &str) {
        if let (Some(seq), Some(last)) = (seq, self.last_seq)
            && seq <= last
        {
            return;
        }
        if seq.is_some() {
            self.last_seq = seq;
        }
        if let Some(screen) = &self.screen {
            let _ = screen.feed(data.as_bytes().to_vec());
        }
        self.dirty = true;
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        self.size = (cols, rows);
        if let Some(screen) = &self.screen {
            let _ = screen.resize(rows, cols);
        }
        self.dirty = true;
    }

    /// Reads the screen again if output arrived since the last read.
    pub fn refresh(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        // Scrolled up while output arrives: keep the same lines in view (the
        // history grew under them).
        if self.back > 0
            && let Some(s) = &self.screen
            && let Ok(now) = s.snapshot_back_blocking(0)
        {
            self.back += now.history.saturating_sub(self.snapshot.history);
        }
        if let Some(snapshot) = self
            .screen
            .as_ref()
            .and_then(|s| s.snapshot_back_blocking(self.back).ok())
        {
            self.back = snapshot.back;
            self.snapshot = snapshot;
        }
    }

    /// Scrolls `lines` up (positive) or down into the history.
    pub fn scroll(&mut self, lines: isize) {
        let back = self.back as isize + lines;
        self.back = back.clamp(0, self.snapshot.history as isize) as usize;
        self.dirty = true;
    }

    /// The visible screen as plain text, trailing blanks trimmed.
    #[cfg(test)]
    pub fn text(&mut self) -> String {
        self.refresh();
        let mut lines: Vec<String> = self
            .snapshot
            .rows
            .iter()
            .map(|r| r.text().trim_end().to_owned())
            .collect();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines.join("\n")
    }
}

/// A session's tabs and the panel's state for it.
#[derive(Default)]
pub struct Terminals {
    pub tabs: Vec<Tab>,
    pub active: Option<String>,
    /// Why the last call failed (e.g. no terminal plugin), shown in the panel.
    pub note: Option<String>,
    /// `terminal.list` has answered (or failed) at least once.
    pub listed: bool,
    listing: bool,
    /// A `terminal.open` is on its way: its tab becomes the active one.
    pub opening: bool,
    /// The tab `terminal.open` answered with, before its `terminal.opened`.
    pending_active: Option<String>,
    /// Tabs seen so far, for "Terminal N".
    seen: usize,
}

impl Terminals {
    /// Applies a `terminal.*` event; false if it was not one.
    pub fn apply(&mut self, topic: &str, p: &Value) -> bool {
        let Some(tab) = p["tab"].as_str() else {
            return false;
        };
        let size = |v: &Value, d: u16| v.as_u64().map_or(d, |n| n.min(u64::from(u16::MAX)) as u16);
        match topic {
            "terminal.opened" => {
                self.add(
                    tab,
                    p["title"].as_str(),
                    size(&p["cols"], 80),
                    size(&p["rows"], 24),
                );
                let asked = self.pending_active.as_deref() == Some(tab);
                if asked || self.opening || self.active.is_none() {
                    self.active = Some(tab.to_owned());
                }
                if asked || self.opening {
                    self.opening = false;
                    self.pending_active = None;
                }
            }
            "terminal.output" => {
                if let Some(t) = self.tab_mut(tab) {
                    t.feed(p["seq"].as_u64(), p["data"].as_str().unwrap_or_default());
                }
            }
            "terminal.resized" => {
                if let Some(t) = self.tab_mut(tab) {
                    t.resize(size(&p["cols"], t.size.0), size(&p["rows"], t.size.1));
                }
            }
            "terminal.closed" => self.remove(tab),
            _ => return false,
        }
        true
    }

    fn add(&mut self, id: &str, title: Option<&str>, cols: u16, rows: u16) {
        if self.tab_mut(id).is_some() {
            return;
        }
        self.seen += 1;
        let title = title
            .filter(|t| !t.is_empty())
            .map_or_else(|| format!("Terminal {}", self.seen), str::to_owned);
        self.tabs.push(Tab::new(id, title, cols, rows));
    }

    fn remove(&mut self, id: &str) {
        self.tabs.retain(|t| t.id != id);
        if self.active.as_deref() == Some(id) {
            self.active = self.tabs.last().map(|t| t.id.clone());
        }
    }

    /// A `terminal.list` answer: the live tabs, as the daemon has them.
    /// Tabs it no longer has (a restarted daemon's, from the log) go.
    pub fn listed(&mut self, tabs: &[Value]) {
        self.listed = true;
        self.listing = false;
        self.note = None;
        let live: Vec<&Value> = tabs
            .iter()
            .filter(|t| t["alive"].as_bool() != Some(false))
            .collect();
        let ids: Vec<&str> = live.iter().filter_map(|t| t["tab"].as_str()).collect();
        let gone: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| !ids.contains(&t.id.as_str()))
            .map(|t| t.id.clone())
            .collect();
        for id in gone {
            self.remove(&id);
        }
        for t in live {
            let Some(id) = t["tab"].as_str() else {
                continue;
            };
            let n = |k: &str, d: u16| {
                t[k].as_u64()
                    .map_or(d, |n| n.min(u64::from(u16::MAX)) as u16)
            };
            self.add(id, t["title"].as_str(), n("cols", 80), n("rows", 24));
        }
        if self.active.is_none() {
            self.active = self.tabs.first().map(|t| t.id.clone());
        }
    }

    /// `terminal.open` answered with `tab`: show it (now, or once its
    /// `terminal.opened` arrives).
    pub fn open_answered(&mut self, tab: String) {
        self.opening = false;
        self.note = None;
        if self.tabs.iter().any(|x| x.id == tab) {
            self.active = Some(tab);
        } else {
            self.pending_active = Some(tab);
        }
    }

    pub fn tab_mut(&mut self, id: &str) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn active_mut(&mut self) -> Option<&mut Tab> {
        let id = self.active.clone()?;
        self.tab_mut(&id)
    }
}

/// `(cols, rows)` that fit `width` × `height` pixels of `cell_w` × `cell_h`
/// cells, at least [`MIN_COLS`] × [`MIN_ROWS`].
pub fn grid(width: f32, height: f32, cell_w: f32, cell_h: f32) -> (u16, u16) {
    let fit = |len: f32, cell: f32, min: u16| {
        if cell <= 0. || !len.is_finite() {
            return min;
        }
        ((len / cell).floor().clamp(0., f32::from(u16::MAX)) as u16).max(min)
    };
    (fit(width, cell_w, MIN_COLS), fit(height, cell_h, MIN_ROWS))
}

/// Modifier keys held with a key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub cmd: bool,
}

/// What a key-down sends to the shell, as xterm would: `key` is GPUI's key
/// name, `key_char` what it types. `None`: not the terminal's (Cmd
/// shortcuts, bare modifiers).
pub fn key_bytes(key: &str, key_char: Option<&str>, m: Mods) -> Option<String> {
    if m.cmd {
        return None;
    }
    let named = match key {
        "enter" => Some("\r"),
        "backspace" => Some(if m.alt { "\x1b\x7f" } else { "\x7f" }),
        "tab" => Some(if m.shift { "\x1b[Z" } else { "\t" }),
        "escape" => Some("\x1b"),
        "up" => Some("\x1b[A"),
        "down" => Some("\x1b[B"),
        "right" => Some("\x1b[C"),
        "left" => Some("\x1b[D"),
        "home" => Some("\x1b[H"),
        "end" => Some("\x1b[F"),
        "delete" => Some("\x1b[3~"),
        "pageup" => Some("\x1b[5~"),
        "pagedown" => Some("\x1b[6~"),
        _ => None,
    };
    if let Some(s) = named {
        return Some(s.to_owned());
    }
    let key = if key == "space" { " " } else { key };
    if m.ctrl {
        let mut chars = key.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return None;
        };
        let code = match c.to_ascii_lowercase() {
            c @ 'a'..='z' => c as u8 - b'a' + 1,
            ' ' | '@' | '2' => 0,
            '[' => 0x1b,
            '\\' => 0x1c,
            ']' => 0x1d,
            '^' | '6' => 0x1e,
            '_' | '-' => 0x1f,
            _ => return None,
        };
        let s = char::from(code).to_string();
        return Some(if m.alt { format!("\x1b{s}") } else { s });
    }
    if m.alt && key.chars().count() == 1 {
        // Meta: ESC, then the key (macOS would type a composed character).
        return Some(format!("\x1b{key}"));
    }
    match key_char.filter(|c| !c.is_empty()) {
        Some(c) => Some(c.to_owned()),
        None if key.chars().count() == 1 => Some(if m.shift {
            key.to_uppercase()
        } else {
            key.to_owned()
        }),
        None => None,
    }
}

/// A cell colour; `Default` is `default`.
pub fn color(c: Color, default: Hsla) -> Hsla {
    match c {
        Color::Default => default,
        Color::Idx(i) => indexed(i),
        Color::Rgb(r, g, b) => {
            rgb((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)).into()
        }
    }
}

/// The 256-colour palette: the theme's ANSI colours, the 6×6×6 cube, and
/// the grey ramp.
fn indexed(i: u8) -> Hsla {
    const ANSI: [u32; 16] = [
        0x3c3f45, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdcdfe4, 0x5c6370,
        0xef8189, 0xb5e890, 0xf0d197, 0x8cc6f7, 0xd99ee8, 0x7fd0da, 0xffffff,
    ];
    let hex = match i {
        0..=15 => ANSI[usize::from(i)],
        16..=231 => {
            let n = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * u32::from(v) };
            (level(n / 36) << 16) | (level((n / 6) % 6) << 8) | level(n % 6)
        }
        232..=255 => {
            let g = 8 + 10 * u32::from(i - 232);
            (g << 16) | (g << 8) | g
        }
    };
    rgb(hex).into()
}

/// A cell's look: `(fg, bg, bold, italic, underline)`, inverse applied.
type Look = (Hsla, Option<Hsla>, bool, bool, bool);

fn look(cell: &Cell) -> Look {
    let fg = color(cell.fg, theme::fg());
    let bg = (cell.bg != Color::Default).then(|| color(cell.bg, theme::code_bg()));
    let (fg, bg) = if cell.inverse {
        (bg.unwrap_or_else(theme::code_bg), Some(fg))
    } else {
        (fg, bg)
    };
    (fg, bg, cell.bold, cell.italic, cell.underline)
}

fn highlight((fg, bg, bold, italic, underline): Look) -> HighlightStyle {
    HighlightStyle {
        color: Some(fg),
        background_color: bg,
        font_weight: bold.then_some(FontWeight::BOLD),
        font_style: italic.then_some(FontStyle::Italic),
        underline: underline.then(|| UnderlineStyle {
            thickness: px(1.),
            color: Some(fg),
            wavy: false,
        }),
        ..Default::default()
    }
}

/// A row's text and its styled runs; `cursor` is the cursor's column on
/// this row (drawn as a block in `cursor_bg`).
pub fn row_runs(
    row: &Row,
    cursor: Option<u16>,
    cursor_bg: Hsla,
) -> (String, Vec<(Range<usize>, HighlightStyle)>) {
    let mut text = String::new();
    let mut runs: Vec<(Range<usize>, Look)> = Vec::new();
    let mut col: u16 = 0;
    let mut cursor_drawn = false;
    let push = |text: &mut String, s: &str, l: Look, runs: &mut Vec<(Range<usize>, Look)>| {
        let start = text.len();
        text.push_str(s);
        match runs.last_mut() {
            Some((r, last)) if *last == l && r.end == start => r.end = text.len(),
            _ => runs.push((start..text.len(), l)),
        }
    };
    for cell in &row.cells {
        let width = if cell.wide { 2 } else { 1 };
        let s = if cell.text.is_empty() {
            " "
        } else {
            &cell.text
        };
        let mut l = look(cell);
        if cursor.is_some_and(|c| c >= col && c < col + width) {
            l = (theme::bg(), Some(cursor_bg), l.2, l.3, l.4);
            cursor_drawn = true;
        }
        push(&mut text, s, l, &mut runs);
        col += width;
    }
    if let Some(c) = cursor.filter(|_| !cursor_drawn) {
        let plain = (theme::fg(), None, false, false, false);
        while col < c {
            push(&mut text, " ", plain, &mut runs);
            col += 1;
        }
        push(
            &mut text,
            " ",
            (theme::bg(), Some(cursor_bg), false, false, false),
            &mut runs,
        );
    }
    // Trailing default blanks draw nothing.
    while text.ends_with(' ')
        && runs
            .last()
            .is_some_and(|(r, l)| l.1.is_none() && r.end == text.len())
    {
        text.pop();
        if let Some((r, _)) = runs.last_mut() {
            r.end -= 1;
            if r.start == r.end {
                runs.pop();
            }
        }
    }
    let runs = runs.into_iter().map(|(r, l)| (r, highlight(l))).collect();
    (text, runs)
}

/// The width of a monospace cell, measured (or estimated when the font
/// can't be read).
fn cell_width(window: &Window) -> f32 {
    let ts = window.text_system();
    let id = ts.resolve_font(&gpui::font(FONT_FAMILY));
    ts.advance(id, px(FONT_SIZE), 'm')
        .ok()
        .map(|s| f32::from(s.width))
        .filter(|w| *w > 1.)
        .unwrap_or(FONT_SIZE * 0.6)
}

impl Root {
    /// Feeds a session's `terminal.*` event to its tabs.
    pub(crate) fn terminal_event(
        &mut self,
        session: &str,
        event: &pdh_client::pdh_protocol::Event,
    ) {
        if !event.topic.starts_with("terminal.") {
            return;
        }
        self.terminals
            .entry(session.to_owned())
            .or_default()
            .apply(&event.topic, &event.payload);
    }

    /// The bridge's answers to `terminal.*` calls.
    pub(crate) fn terminal_update(&mut self, update: Update) {
        match update {
            Update::TerminalTabs { session, tabs } => {
                self.terminals.entry(session).or_default().listed(&tabs);
                self.ensure_terminal();
            }
            Update::TerminalOpened { session, tab } => {
                self.terminals
                    .entry(session)
                    .or_default()
                    .open_answered(tab);
            }
            Update::TerminalError { session, message } => {
                let t = self.terminals.entry(session).or_default();
                t.opening = false;
                t.listing = false;
                t.listed = true;
                t.note = Some(message);
            }
            Update::TerminalNotRunning { session } => {
                // Asked before the session was loaded: the attach lists
                // its terminals when it succeeds.
                let t = self.terminals.entry(session).or_default();
                t.listing = false;
                t.listed = false;
            }
            _ => {}
        }
    }

    /// The panel is open on a session: learn its tabs, and open one if it
    /// has none.
    pub(crate) fn ensure_terminal(&mut self) {
        let Some(session) = self.current.clone().filter(|_| self.ui.terminal_open) else {
            return;
        };
        let t = self.terminals.entry(session.clone()).or_default();
        if !t.listed {
            if !t.listing {
                t.listing = true;
                self.send(Cmd::TerminalList { session });
            }
            return;
        }
        if t.tabs.is_empty() && !t.opening && t.note.is_none() {
            self.open_terminal_tab();
        }
    }

    /// `+`: a new tab in the current session, sized for the panel.
    pub(crate) fn open_terminal_tab(&mut self) {
        let Some(session) = self.current.clone() else {
            return;
        };
        let (cols, rows) = self.terminal_grid.unzip();
        let t = self.terminals.entry(session.clone()).or_default();
        t.opening = true;
        t.note = None;
        self.send(Cmd::TerminalOpen {
            session,
            cols,
            rows,
        });
    }

    /// Cmd-J, `>_`: the side panel on a Terminal tab (added if missing),
    /// or, if it is showing, the tab removed.
    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_shown() {
            self.ui.terminal_open = false;
            if self.terminal_focus.is_focused(window) {
                self.composer.read(cx).focus_handle(cx).focus(window);
            }
        } else {
            self.ui.terminal_open = true;
            self.ui.panels_open = true;
            self.ui.side_tab = Some(crate::layout::TERMINAL_TAB.into());
            self.terminal_focus.focus(window);
            self.ensure_terminal();
        }
        self.save_ui();
        cx.notify();
    }

    pub(crate) fn terminal_focused(&self, window: &Window) -> bool {
        self.terminal_shown() && self.terminal_focus.is_focused(window)
    }

    /// Types `data` into the current session's active tab.
    pub(crate) fn terminal_type(&mut self, data: String) {
        let Some(session) = self.current.clone() else {
            return;
        };
        let Some(tab) = self.terminals.get(&session).and_then(|t| t.active.clone()) else {
            return;
        };
        // Typing goes back to the live screen.
        if let Some(t) = self
            .terminals
            .get_mut(&session)
            .and_then(|t| t.active_mut())
            && t.back > 0
        {
            t.back = 0;
            t.dirty = true;
        }
        self.send(Cmd::TerminalInput { session, tab, data });
    }

    fn on_terminal_key(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        if k.modifiers.platform {
            if k.key == "v" {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.terminal_type(text);
                }
                cx.stop_propagation();
            }
            return;
        }
        let m = Mods {
            ctrl: k.modifiers.control,
            alt: k.modifiers.alt,
            shift: k.modifiers.shift,
            cmd: k.modifiers.platform,
        };
        if let Some(bytes) = key_bytes(&k.key, k.key_char.as_deref(), m) {
            self.terminal_type(bytes);
            cx.stop_propagation();
        }
    }

    /// The panel: a tab bar, a note if something failed, and the active
    /// tab's screen.
    pub(crate) fn terminal_view(
        &mut self,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let session = self.current.clone().unwrap_or_default();
        let height: f32 = window.viewport_size().height.into();
        let grid = grid(
            width - 2. * PAD - 2.,
            height - CHROME_HEIGHT - 2. * PAD,
            cell_width(window),
            LINE_HEIGHT,
        );
        self.terminal_grid = Some(grid);
        let focused = self.terminal_focus.is_focused(window);
        let t = self.terminals.entry(session.clone()).or_default();
        let mut resize = None;
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut back = 0;
        if let Some(tab) = t.active_mut() {
            if tab.size != grid && tab.requested != Some(grid) {
                tab.requested = Some(grid);
                resize = Some(tab.id.clone());
            }
            tab.refresh();
            back = tab.back;
            let cursor = tab.snapshot.cursor;
            let cursor_bg = if focused {
                theme::accent()
            } else {
                theme::raised()
            };
            for (i, row) in tab.snapshot.rows.iter().enumerate() {
                let here = (cursor.visible && usize::from(cursor.row) == i).then_some(cursor.col);
                let (text, runs) = row_runs(row, here, cursor_bg);
                let text = if text.is_empty() {
                    " ".to_owned()
                } else {
                    text
                };
                rows.push(
                    div()
                        .h(px(LINE_HEIGHT))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(StyledText::new(SharedString::from(text)).with_highlights(runs))
                        .into_any_element(),
                );
            }
        }
        let tabs: Vec<(String, String, bool)> = t
            .tabs
            .iter()
            .map(|x| {
                (
                    x.id.clone(),
                    x.title.clone(),
                    t.active.as_deref() == Some(&x.id),
                )
            })
            .collect();
        let note = t.note.clone();
        if let Some(tab) = resize {
            self.send(Cmd::TerminalResize {
                session: session.clone(),
                tab,
                cols: grid.0,
                rows: grid.1,
            });
        }
        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .children(tabs.iter().enumerate().map(|(i, (id, title, active))| {
                let (select, close) = (id.clone(), id.clone());
                let close_session = session.clone();
                div()
                    .id(SharedString::from(format!("term-tab-{i}")))
                    .debug_selector(move || format!("term-tab-{i}"))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .when(*active, |d| d.bg(theme::raised()).text_color(theme::fg()))
                    .when(!*active, |d| d.text_color(theme::dim()))
                    .hover(|s| s.text_color(theme::fg()))
                    .child(title.clone())
                    .child(
                        div()
                            .id(SharedString::from(format!("term-close-{i}")))
                            .debug_selector(move || format!("term-close-{i}"))
                            .px_1()
                            .rounded_sm()
                            .text_color(theme::dim())
                            .hover(|s| s.bg(theme::border()).text_color(theme::red()))
                            .child("✕")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.send(Cmd::TerminalClose {
                                    session: close_session.clone(),
                                    tab: close.clone(),
                                });
                            })),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(s) = this.current.clone() {
                            this.terminals.entry(s).or_default().active = Some(select.clone());
                        }
                        this.terminal_focus.focus(window);
                        cx.notify();
                    }))
            }))
            .child(
                icon_button("term-new", "+", "New terminal tab")
                    .debug_selector(|| "term-new".into())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_terminal_tab();
                        this.terminal_focus.focus(window);
                        cx.notify();
                    })),
            );
        let empty = tabs.is_empty();
        let body = div()
            .id("terminal-body")
            .debug_selector(|| "terminal-body".into())
            .key_context("Terminal")
            .track_focus(&self.terminal_focus)
            .on_key_down(cx.listener(Self::on_terminal_key))
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                // Up (a positive delta) goes back into the history.
                let dy: f32 = e.delta.pixel_delta(px(LINE_HEIGHT)).y.into();
                let lines = (dy / LINE_HEIGHT).round() as isize;
                if lines == 0 {
                    return;
                }
                if let Some(s) = this.current.clone()
                    && let Some(tab) = this.terminals.get_mut(&s).and_then(|t| t.active_mut())
                {
                    tab.scroll(lines);
                    // Only the panel changed: repaint without the chat.
                    this.tick.update(cx, |_, cx| cx.notify());
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.terminal_focus.focus(window);
                    cx.notify();
                }),
            )
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .p(px(PAD))
            .bg(theme::code_bg())
            .font_family(FONT_FAMILY)
            .text_size(px(FONT_SIZE))
            .line_height(px(LINE_HEIGHT))
            .text_color(theme::fg())
            .when(empty, |d| {
                d.child(
                    div()
                        .font_family(".SystemUIFont")
                        .text_xs()
                        .text_color(theme::dim())
                        .child("No terminal tabs. Press + to open a shell in this session's workspace."),
                )
            })
            .children(rows)
            .relative()
            .when(back > 0, |d| {
                d.child(
                    div()
                        .id("terminal-scrolled")
                        .debug_selector(|| "terminal-scrolled".into())
                        .absolute()
                        .bottom(px(6.))
                        .right(px(10.))
                        .px_2()
                        .rounded_md()
                        .bg(theme::raised())
                        .font_family(".SystemUIFont")
                        .text_xs()
                        .text_color(theme::dim())
                        .child(format!("↑ {back} lines · scroll down or type to return")),
                )
            });
        div()
            .id("terminal-panel")
            .debug_selector(|| "terminal-panel".into())
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .child(bar)
            .children(note.map(|n| {
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(theme::yellow())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(n)
            }))
            .child(body)
            .into_any_element()
    }
}

/// Per-session terminal state, keyed by session id.
pub type BySession = HashMap<String, Terminals>;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;

    use super::*;

    fn none() -> Mods {
        Mods::default()
    }

    #[test]
    fn keys_become_what_a_shell_expects() {
        let ctrl = Mods {
            ctrl: true,
            ..none()
        };
        let shift = Mods {
            shift: true,
            ..none()
        };
        let alt = Mods {
            alt: true,
            ..none()
        };
        let cases: &[(&str, Option<&str>, Mods, Option<&str>)] = &[
            ("a", Some("a"), none(), Some("a")),
            ("a", Some("A"), shift, Some("A")),
            ("space", Some(" "), none(), Some(" ")),
            ("enter", Some("\n"), none(), Some("\r")),
            ("backspace", None, none(), Some("\x7f")),
            ("tab", None, none(), Some("\t")),
            ("tab", None, shift, Some("\x1b[Z")),
            ("escape", None, none(), Some("\x1b")),
            ("up", None, none(), Some("\x1b[A")),
            ("down", None, none(), Some("\x1b[B")),
            ("right", None, none(), Some("\x1b[C")),
            ("left", None, none(), Some("\x1b[D")),
            ("c", None, ctrl, Some("\x03")),
            ("d", None, ctrl, Some("\x04")),
            ("[", None, ctrl, Some("\x1b")),
            ("b", Some("∫"), alt, Some("\x1bb")),
            (
                "v",
                Some("v"),
                Mods {
                    cmd: true,
                    ..none()
                },
                None,
            ),
            ("f1", None, none(), None),
        ];
        for (key, ch, m, want) in cases {
            assert_eq!(
                key_bytes(key, *ch, *m).as_deref(),
                *want,
                "{key} {ch:?} {m:?}"
            );
        }
    }

    #[test]
    fn the_grid_fits_the_panel_and_has_a_floor() {
        assert_eq!(grid(500., 320., 7.2, 16.), (69, 20));
        assert_eq!(grid(10., 10., 7.2, 16.), (MIN_COLS, MIN_ROWS));
        assert_eq!(grid(500., 320., 0., 16.), (MIN_COLS, 20));
        assert_eq!(grid(f32::NAN, 320., 7., 16.), (MIN_COLS, 20));
    }

    #[test]
    fn palette_indices_and_rgb_map_to_colors() {
        assert_eq!(color(Color::Default, theme::fg()), theme::fg());
        assert_eq!(color(Color::Idx(1), theme::fg()), theme::red());
        assert_eq!(color(Color::Idx(16), theme::fg()), Hsla::from(rgb(0)));
        assert_eq!(
            color(Color::Idx(231), theme::fg()),
            Hsla::from(rgb(0xffffff))
        );
        assert_eq!(
            color(Color::Idx(232), theme::fg()),
            Hsla::from(rgb(0x080808))
        );
        assert_eq!(
            color(Color::Rgb(1, 2, 3), theme::fg()),
            Hsla::from(rgb(0x010203))
        );
    }

    fn row(text: &str) -> Row {
        Row {
            cells: text
                .chars()
                .map(|c| Cell {
                    text: if c == ' ' {
                        String::new()
                    } else {
                        c.to_string()
                    },
                    ..Cell::default()
                })
                .collect(),
        }
    }

    #[test]
    fn a_row_draws_its_text_and_the_cursor() {
        let accent = theme::accent();
        let (text, runs) = row_runs(&row("$ ls    "), None, accent);
        assert_eq!(text, "$ ls", "trailing blanks trimmed");
        assert_eq!(runs.len(), 1);
        // The cursor past the text pads to it and draws a block.
        let (text, runs) = row_runs(&row("$ "), Some(4), accent);
        assert_eq!(text, "$    ");
        let last = runs.last().unwrap();
        assert_eq!(last.0, 4..5);
        assert_eq!(last.1.background_color, Some(accent));
        // On a character, that character is the block.
        let (text, runs) = row_runs(&row("abc"), Some(1), accent);
        assert_eq!(text, "abc");
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[1].0, 1..2);
        assert_eq!(runs[1].1.background_color, Some(accent));
    }

    #[test]
    fn events_open_feed_resize_and_close_tabs() {
        let mut t = Terminals::default();
        assert!(t.apply(
            "terminal.opened",
            &json!({ "tab": "t1", "title": "zsh", "cols": 40, "rows": 5 })
        ));
        assert_eq!(t.active.as_deref(), Some("t1"));
        t.apply(
            "terminal.output",
            &json!({ "tab": "t1", "seq": 0, "data": "hello\r\n" }),
        );
        // A repeat of the same seq is not drawn twice.
        t.apply(
            "terminal.output",
            &json!({ "tab": "t1", "seq": 0, "data": "hello\r\n" }),
        );
        t.apply(
            "terminal.output",
            &json!({ "tab": "t1", "seq": 1, "data": "\x1b[32mok\x1b[0m" }),
        );
        let tab = t.active_mut().unwrap();
        assert_eq!(tab.text(), "hello\nok");
        assert_eq!(tab.snapshot.rows[1].cells[0].fg, Color::Idx(2));
        t.apply(
            "terminal.resized",
            &json!({ "tab": "t1", "cols": 60, "rows": 10 }),
        );
        assert_eq!(t.active_mut().unwrap().size, (60, 10));
        // Untitled tabs are numbered.
        t.apply("terminal.opened", &json!({ "tab": "t2" }));
        assert_eq!(t.tabs[1].title, "Terminal 2");
        assert_eq!(t.active.as_deref(), Some("t1"), "the shown tab stays");
        t.apply("terminal.closed", &json!({ "tab": "t1" }));
        assert_eq!(t.active.as_deref(), Some("t2"));
        // A tab this window asked for is shown, whichever arrives first.
        t.open_answered("t3".into());
        t.apply("terminal.opened", &json!({ "tab": "t3" }));
        assert_eq!(t.active.as_deref(), Some("t3"));
        t.apply("terminal.opened", &json!({ "tab": "t4" }));
        t.open_answered("t4".into());
        assert_eq!(t.active.as_deref(), Some("t4"));
        assert!(!t.apply("terminal.input", &json!({ "tab": "t2" })));
        assert!(!t.apply("session.user", &json!({ "text": "x" })));
    }

    #[test]
    fn a_list_answer_keeps_only_the_live_tabs() {
        let mut t = Terminals::default();
        t.apply("terminal.opened", &json!({ "tab": "t1", "title": "old" }));
        t.listed(&[
            json!({ "tab": "t2", "title": "zsh", "cols": 80, "rows": 24, "alive": true }),
            json!({ "tab": "t3", "alive": false }),
        ]);
        let ids: Vec<&str> = t.tabs.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["t2"]);
        assert_eq!(t.active.as_deref(), Some("t2"));
        assert!(t.listed);
    }
}
