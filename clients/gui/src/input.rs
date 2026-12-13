//! A text input: wrapped, multi-line (or single-line for dialog fields),
//! with selection, clipboard, undo and IME through GPUI's
//! [`EntityInputHandler`]. The editing rules live in [`crate::edit`].
//!
//! It emits [`InputEvent`]s; the window decides what Enter, Up on the first
//! line and pasted images mean.

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardEntry, ClipboardItem, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, Hsla, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, SharedString, Style, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, WrappedLine, actions, div, fill, point, prelude::*, px,
    relative, size,
};

use crate::edit::Buffer;
use crate::theme;

actions!(
    pdh_input,
    [
        Backspace,
        Delete,
        DeleteWordBack,
        Left,
        Right,
        Up,
        Down,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectWordLeft,
        SelectWordRight,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DocStart,
        DocEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Newline,
        Submit,
        SubmitQueue,
        CharacterPalette,
    ]
);

const CONTEXT: &str = "TextInput";

/// Key bindings for every [`TextInput`].
pub fn bind_keys(cx: &mut App) {
    let c = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, c),
        KeyBinding::new("delete", Delete, c),
        KeyBinding::new("alt-backspace", DeleteWordBack, c),
        KeyBinding::new("left", Left, c),
        KeyBinding::new("right", Right, c),
        KeyBinding::new("up", Up, c),
        KeyBinding::new("down", Down, c),
        KeyBinding::new("alt-left", WordLeft, c),
        KeyBinding::new("alt-right", WordRight, c),
        KeyBinding::new("shift-left", SelectLeft, c),
        KeyBinding::new("shift-right", SelectRight, c),
        KeyBinding::new("shift-up", SelectUp, c),
        KeyBinding::new("shift-down", SelectDown, c),
        KeyBinding::new("alt-shift-left", SelectWordLeft, c),
        KeyBinding::new("alt-shift-right", SelectWordRight, c),
        KeyBinding::new("home", Home, c),
        KeyBinding::new("end", End, c),
        KeyBinding::new("cmd-left", Home, c),
        KeyBinding::new("cmd-right", End, c),
        KeyBinding::new("shift-home", SelectHome, c),
        KeyBinding::new("shift-end", SelectEnd, c),
        KeyBinding::new("cmd-shift-left", SelectHome, c),
        KeyBinding::new("cmd-shift-right", SelectEnd, c),
        KeyBinding::new("cmd-up", DocStart, c),
        KeyBinding::new("cmd-down", DocEnd, c),
        KeyBinding::new("cmd-a", SelectAll, c),
        KeyBinding::new("cmd-c", Copy, c),
        KeyBinding::new("cmd-x", Cut, c),
        KeyBinding::new("cmd-v", Paste, c),
        KeyBinding::new("cmd-z", Undo, c),
        KeyBinding::new("cmd-shift-z", Redo, c),
        KeyBinding::new("enter", Submit, c),
        KeyBinding::new("cmd-enter", SubmitQueue, c),
        KeyBinding::new("shift-enter", Newline, c),
        KeyBinding::new("alt-enter", Newline, c),
        KeyBinding::new("ctrl-cmd-space", CharacterPalette, c),
    ]);
}

#[derive(Debug, Clone)]
pub enum InputEvent {
    /// Enter.
    Submit,
    /// Cmd-Enter: queue instead of steering while a turn runs.
    SubmitQueue,
    Changed,
    /// Up with the cursor on the first row.
    HistoryPrev,
    /// Down with the cursor on the last row.
    HistoryNext,
    /// Cmd-V with an image on the clipboard.
    PasteImage(gpui::Image),
}

pub struct TextInput {
    focus: FocusHandle,
    buf: Buffer,
    placeholder: SharedString,
    multiline: bool,
    marked: Option<Range<usize>>,
    layout: Option<Layout>,
    selecting: bool,
    /// Remembered x for Up/Down through rows of different lengths.
    goal_x: Option<Pixels>,
    /// A secret (an API key): drawn as `*`, and copy and cut do nothing.
    masked: bool,
}

impl EventEmitter<InputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The last painted layout: one wrapped line per hard line.
struct Layout {
    lines: Vec<LaidLine>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
}

struct LaidLine {
    /// Byte offset of the line in the text.
    start: usize,
    /// Top of the line, relative to the input's origin.
    top: Pixels,
    line: WrappedLine,
}

impl TextInput {
    pub fn new(placeholder: &str, multiline: bool, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            buf: Buffer::default(),
            placeholder: placeholder.to_owned().into(),
            multiline,
            marked: None,
            layout: None,
            selecting: false,
            goal_x: None,
            masked: false,
        }
    }

    /// A one-line input for a secret: drawn as `*`, never copied out.
    pub fn secret(placeholder: &str, cx: &mut Context<Self>) -> Self {
        Self {
            masked: true,
            ..Self::new(placeholder, false, cx)
        }
    }

    /// Whether it hides what is typed (a key).
    pub fn is_masked(&self) -> bool {
        self.masked
    }

    pub fn text(&self) -> &str {
        self.buf.text()
    }

    /// Shows `placeholder` when empty (a hint can follow another
    /// setting).
    pub fn set_placeholder(&mut self, placeholder: &str) {
        if self.placeholder.as_ref() != placeholder {
            self.placeholder = placeholder.to_owned().into();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Replaces the text (undoable) and puts the cursor at the end.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buf.set_text(text);
        self.marked = None;
        self.changed(cx);
    }

    pub fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buf.insert(text);
        self.changed(cx);
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.goal_x = None;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn moved(&mut self, cx: &mut Context<Self>) {
        self.goal_x = None;
        cx.notify();
    }

    // ---- layout queries ----------------------------------------------------

    /// Where byte `index` is drawn, relative to the input's origin.
    fn point_for(&self, index: usize) -> Option<Point<Pixels>> {
        let layout = self.layout.as_ref()?;
        let laid = layout.lines.iter().rev().find(|l| l.start <= index)?;
        let local = (index - laid.start).min(laid.line.len());
        let p = laid.line.position_for_index(local, layout.line_height)?;
        Some(point(p.x, p.y + laid.top))
    }

    /// The byte index nearest to a point relative to the input's origin.
    fn index_for(&self, p: Point<Pixels>) -> usize {
        let Some(layout) = self.layout.as_ref() else {
            return 0;
        };
        if self.buf.is_empty() {
            return 0;
        }
        let laid = layout
            .lines
            .iter()
            .rev()
            .find(|l| l.top <= p.y)
            .or(layout.lines.first());
        let Some(laid) = laid else {
            return 0;
        };
        let local = point(p.x, (p.y - laid.top).max(px(0.)));
        let i = laid
            .line
            .closest_index_for_position(local, layout.line_height)
            .unwrap_or_else(|i| i);
        laid.start + i.min(laid.line.len())
    }

    fn vertical(&mut self, down: bool, extend: bool, cx: &mut Context<Self>) {
        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let lh = layout.line_height;
        let total = layout
            .lines
            .last()
            .map(|l| l.top + l.line.size(lh).height)
            .unwrap_or(lh);
        let Some(here) = self.point_for(self.buf.cursor()) else {
            return;
        };
        let y = if down { here.y + lh } else { here.y - lh };
        if y < px(0.) || y >= total {
            if !extend {
                cx.emit(if down {
                    InputEvent::HistoryNext
                } else {
                    InputEvent::HistoryPrev
                });
            }
            let edge = if down { self.buf.text().len() } else { 0 };
            self.buf.move_to(edge, extend);
            cx.notify();
            return;
        }
        let x = *self.goal_x.get_or_insert(here.x);
        let to = self.index_for(point(x, y + lh / 2.));
        self.buf.move_to(to, extend);
        cx.notify();
    }

    // ---- actions -------------------------------------------------------------

    fn backspace(&mut self, _: &Backspace, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.backspace();
        self.changed(cx);
    }
    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.delete();
        self.changed(cx);
    }
    fn delete_word_back(&mut self, _: &DeleteWordBack, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.delete_word_back();
        self.changed(cx);
    }
    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.left(false);
        self.moved(cx);
    }
    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.right(false);
        self.moved(cx);
    }
    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(false, false, cx);
    }
    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(true, false, cx);
    }
    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.word_left(false);
        self.moved(cx);
    }
    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.word_right(false);
        self.moved(cx);
    }
    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.left(true);
        self.moved(cx);
    }
    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.right(true);
        self.moved(cx);
    }
    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(false, true, cx);
    }
    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(true, true, cx);
    }
    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.word_left(true);
        self.moved(cx);
    }
    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.word_right(true);
        self.moved(cx);
    }
    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.home(false);
        self.moved(cx);
    }
    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.end(false);
        self.moved(cx);
    }
    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.home(true);
        self.moved(cx);
    }
    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.end(true);
        self.moved(cx);
    }
    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.move_to(0, false);
        self.moved(cx);
    }
    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        let end = self.buf.text().len();
        self.buf.move_to(end, false);
        self.moved(cx);
    }
    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.buf.select_all();
        self.moved(cx);
    }
    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.buf.selection().is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.buf.selected_text().to_owned(),
            ));
        }
    }
    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.buf.selection().is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.buf.selected_text().to_owned(),
            ));
            self.buf.insert("");
            self.changed(cx);
        }
    }
    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        for entry in item.entries() {
            if let ClipboardEntry::Image(image) = entry {
                cx.emit(InputEvent::PasteImage(image.clone()));
                return;
            }
        }
        if let Some(text) = item.text() {
            let text = if self.multiline {
                text.replace("\r\n", "\n")
            } else {
                text.replace(['\r', '\n'], " ")
            };
            self.buf.insert(&text);
            self.changed(cx);
        }
    }
    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.buf.undo() {
            self.changed(cx);
        }
    }
    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.buf.redo() {
            self.changed(cx);
        }
    }
    fn newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.buf.insert("\n");
            self.changed(cx);
        }
    }
    /// A new line where the cursor is.
    pub fn insert_newline(&mut self, cx: &mut Context<Self>) {
        self.buf.insert("\n");
        self.changed(cx);
    }
    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Submit);
    }
    fn submit_queue(&mut self, _: &SubmitQueue, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::SubmitQueue);
    }
    fn character_palette(
        &mut self,
        _: &CharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn on_mouse_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus);
        let Some(origin) = self.layout.as_ref().map(|l| l.bounds.origin) else {
            return;
        };
        let at = self.index_for(e.position - origin);
        if e.click_count == 2 {
            let start = self.buf.prev_word(self.buf.next_boundary(at));
            let end = self.buf.next_word(start);
            self.buf.select(start..end, false);
        } else if e.click_count >= 3 {
            let start = self.buf.line_start(at);
            let end = self.buf.line_end(at);
            self.buf.select(start..end, false);
        } else {
            self.selecting = true;
            self.buf.move_to(at, e.modifiers.shift);
        }
        self.moved(cx);
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }

    fn on_mouse_move(&mut self, e: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        if let Some(origin) = self.layout.as_ref().map(|l| l.bounds.origin) {
            let at = self.index_for(e.position - origin);
            self.buf.move_to(at, true);
            cx.notify();
        }
    }

    // ---- UTF-16 conversions for the platform input handler -----------------

    fn offset_to_utf16(&self, offset: usize) -> usize {
        self.buf.text()[..offset.min(self.buf.text().len())]
            .encode_utf16()
            .count()
    }

    fn utf16_to_offset(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        for (i, ch) in self.buf.text().char_indices() {
            if utf16 >= offset {
                return i;
            }
            utf16 += ch.len_utf16();
        }
        self.buf.text().len()
    }

    fn range_to_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(r.start)..self.offset_to_utf16(r.end)
    }

    fn range_utf16_to_offset(&self, r: &Range<usize>) -> Range<usize> {
        self.utf16_to_offset(r.start)..self.utf16_to_offset(r.end)
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_utf16_to_offset(&range);
        actual.replace(self.range_to_utf16(&range));
        Some(self.buf.text()[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.buf.selection()),
            reversed: self.buf.reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|r| self.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range
            .map(|r| self.range_utf16_to_offset(&r))
            .or(self.marked.clone());
        self.buf.replace(range, text);
        self.marked = None;
        self.changed(cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        new_selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range
            .map(|r| self.range_utf16_to_offset(&r))
            .or(self.marked.clone())
            .unwrap_or_else(|| self.buf.selection());
        self.buf.replace(Some(range.clone()), text);
        self.marked = (!text.is_empty()).then(|| range.start..range.start + text.len());
        if let Some(sel) = new_selected {
            let sel = self.range_utf16_to_offset(&sel);
            self.buf
                .select(range.start + sel.start..range.start + sel.end, false);
        }
        self.changed(cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_utf16_to_offset(&range);
        let lh = self.layout.as_ref()?.line_height;
        let start = self.point_for(range.start)?;
        let end = self.point_for(range.end)?;
        Some(Bounds::from_corners(
            bounds.origin + start,
            bounds.origin + point(end.x, end.y + lh),
        ))
    }

    fn character_index_for_point(
        &mut self,
        p: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let origin = self.layout.as_ref()?.bounds.origin;
        Some(self.offset_to_utf16(self.index_for(p - origin)))
    }
}

impl Render for TextInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .w_full()
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_back))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::submit_queue))
            .on_action(cx.listener(Self::character_palette))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .child(InputElement { input: cx.entity() })
    }
}

/// Lays out and paints the text, selection and cursor.
struct InputElement {
    input: Entity<TextInput>,
}

struct Prepainted {
    lines: Vec<LaidLine>,
    selection: Vec<PaintQuad>,
    cursor: Option<PaintQuad>,
}

impl IntoElement for InputElement {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

/// The text to draw and its runs (placeholder when empty; IME marking
/// underlined).
fn display(input: &TextInput, window: &Window) -> (SharedString, Vec<TextRun>) {
    let style = window.text_style();
    let (text, color): (SharedString, Hsla) = if input.buf.is_empty() {
        (input.placeholder.clone(), theme::dim())
    } else if input.masked {
        // One `*` per byte, so offsets (cursor, selection) stay the same.
        ("*".repeat(input.buf.text().len()).into(), style.color)
    } else {
        (input.buf.text().to_owned().into(), style.color)
    };
    let run = TextRun {
        len: text.len(),
        font: style.font(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let runs = match input.marked.as_ref().filter(|_| !input.buf.is_empty()) {
        Some(m) => vec![
            TextRun {
                len: m.start,
                ..run.clone()
            },
            TextRun {
                len: m.end - m.start,
                underline: Some(UnderlineStyle {
                    color: Some(color),
                    thickness: px(1.),
                    wavy: false,
                }),
                ..run.clone()
            },
            TextRun {
                len: text.len() - m.end,
                ..run
            },
        ],
        None => vec![run],
    };
    (text, runs)
}

/// One wrapped line per hard line, with byte starts and tops.
fn shape(
    text: &SharedString,
    runs: &[TextRun],
    width: Option<Pixels>,
    window: &mut Window,
) -> Vec<LaidLine> {
    let style = window.text_style();
    let font_size = style.font_size.to_pixels(window.rem_size());
    let lh = window.line_height();
    let shaped = window
        .text_system()
        .shape_text(text.clone(), font_size, runs, width, None)
        .unwrap_or_default();
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let mut top = px(0.);
    shaped
        .into_iter()
        .zip(starts)
        .map(|(line, start)| {
            let laid = LaidLine { start, top, line };
            top += laid.line.size(lh).height;
            laid
        })
        .collect()
}

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let (text, runs) = display(self.input.read(cx), window);
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let id = window.request_measured_layout(style, move |known, available, window, _cx| {
            let width = known.width.or(match available.width {
                gpui::AvailableSpace::Definite(w) => Some(w),
                _ => None,
            });
            let lh = window.line_height();
            let lines = shape(&text, &runs, width, window);
            let height = lines
                .iter()
                .map(|l| l.line.size(lh).height)
                .fold(px(0.), |a, b| a + b)
                .max(lh);
            size(width.unwrap_or(px(0.)), height)
        });
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepainted {
        let input = self.input.read(cx);
        let (text, runs) = display(input, window);
        let selection = input.buf.selection();
        let cursor = input.buf.cursor();
        let empty = input.buf.is_empty();
        let lines = shape(&text, &runs, Some(bounds.size.width), window);
        let lh = window.line_height();
        let at = |index: usize| -> Point<Pixels> {
            if empty {
                return point(px(0.), px(0.));
            }
            let Some(laid) = lines.iter().rev().find(|l| l.start <= index) else {
                return point(px(0.), px(0.));
            };
            let local = (index - laid.start).min(laid.line.len());
            let p = laid.line.position_for_index(local, lh).unwrap_or_default();
            point(p.x, p.y + laid.top)
        };
        let mut quads = Vec::new();
        if !selection.is_empty() {
            let (a, b) = (at(selection.start), at(selection.end));
            let color = theme::selection();
            let row = |x0: Pixels, x1: Pixels, y: Pixels| {
                fill(
                    Bounds::from_corners(
                        bounds.origin + point(x0, y),
                        bounds.origin + point(x1.max(x0 + px(4.)), y + lh),
                    ),
                    color,
                )
            };
            if a.y == b.y {
                quads.push(row(a.x, b.x, a.y));
            } else {
                quads.push(row(a.x, bounds.size.width, a.y));
                let mut y = a.y + lh;
                while y < b.y {
                    quads.push(row(px(0.), bounds.size.width, y));
                    y += lh;
                }
                quads.push(row(px(0.), b.x, b.y));
            }
        }
        let caret = selection.is_empty().then(|| {
            let p = at(cursor);
            fill(
                Bounds::new(bounds.origin + p, size(px(2.), lh)),
                theme::accent(),
            )
        });
        Prepainted {
            lines,
            selection: quads,
            cursor: caret,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepainted: &mut Prepainted,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.input.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for quad in prepainted.selection.drain(..) {
            window.paint_quad(quad);
        }
        let lh = window.line_height();
        for laid in &prepainted.lines {
            let origin = bounds.origin + point(px(0.), laid.top);
            if let Err(error) =
                laid.line
                    .paint(origin, lh, TextAlign::Left, Some(bounds), window, cx)
            {
                tracing_log(&error);
            }
        }
        if focus.is_focused(window)
            && let Some(cursor) = prepainted.cursor.take()
        {
            window.paint_quad(cursor);
        }
        let lines = std::mem::take(&mut prepainted.lines);
        self.input.update(cx, |input, _| {
            input.layout = Some(Layout {
                lines,
                bounds,
                line_height: lh,
            });
        });
    }
}

fn tracing_log(error: &dyn std::fmt::Display) {
    eprintln!("pdh-gui: painting text: {error}");
}
