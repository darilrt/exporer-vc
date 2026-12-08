//! Built-in text editor that `o` opens over the whole window: conventional editing (like gedit),
//! find, undo, and saving. The text model is in `buffer`; this module is the view.

use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, FontWeight, GlobalElementId,
    KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad,
    Pixels, Point, ScrollEvent, ShapedLine, SharedString, Style, Subscription, Task, TextAlign,
    TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, point, prelude::*, px,
    relative, size,
};

use crate::assets::{MONO_FONT, UI_FONT};
use crate::buffer::{self, Buffer, Format, Selection};
use crate::text_input::{self, TextInput};
use crate::theme::Theme;

actions!(
    editor,
    [
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DocumentStart,
        DocumentEnd,
        SelectDocumentStart,
        SelectDocumentEnd,
        PageUp,
        PageDown,
        SelectPageUp,
        SelectPageDown,
        Backspace,
        Delete,
        DeleteWordBack,
        DeleteWordForward,
        Newline,
        Indent,
        Outdent,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Save,
        Find,
        FindNext,
        FindPrevious,
        CloseFind,
        Close,
        RequestQuit,
        SaveAndClose,
        DiscardAndClose,
        CancelClose,
    ]
);

/// The whole editor: saving, finding and closing work from the text and from the find bar.
const VIEW_CONTEXT: &str = "EditorView";
/// The text area: editing keys.
const TEXT_CONTEXT: &str = "Editor";
const FIND_CONTEXT: &str = "EditorFind";
const CLOSE_CONTEXT: &str = "EditorClose";

const CARET_WIDTH: f32 = 2.;
const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 20.;
const GUTTER_PADDING: f32 = 14.;
const TEXT_PADDING: f32 = 10.;
/// Highlighted matches at most; the count says "10000+" above it.
const MATCH_LIMIT: usize = 10_000;
const NOTICE_TIME: Duration = Duration::from_secs(4);

pub fn bind_keys(cx: &mut App) {
    let view = Some(VIEW_CONTEXT);
    let text = Some(TEXT_CONTEXT);
    let find = Some(FIND_CONTEXT);
    let close = Some(CLOSE_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("ctrl-s", Save, view),
        KeyBinding::new("ctrl-f", Find, view),
        KeyBinding::new("f3", FindNext, view),
        KeyBinding::new("shift-f3", FindPrevious, view),
        KeyBinding::new("ctrl-q", RequestQuit, view),
        KeyBinding::new("left", Left, text),
        KeyBinding::new("right", Right, text),
        KeyBinding::new("up", Up, text),
        KeyBinding::new("down", Down, text),
        KeyBinding::new("shift-left", SelectLeft, text),
        KeyBinding::new("shift-right", SelectRight, text),
        KeyBinding::new("shift-up", SelectUp, text),
        KeyBinding::new("shift-down", SelectDown, text),
        KeyBinding::new("ctrl-left", WordLeft, text),
        KeyBinding::new("ctrl-right", WordRight, text),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, text),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, text),
        KeyBinding::new("home", Home, text),
        KeyBinding::new("end", End, text),
        KeyBinding::new("shift-home", SelectHome, text),
        KeyBinding::new("shift-end", SelectEnd, text),
        KeyBinding::new("ctrl-home", DocumentStart, text),
        KeyBinding::new("ctrl-end", DocumentEnd, text),
        KeyBinding::new("ctrl-shift-home", SelectDocumentStart, text),
        KeyBinding::new("ctrl-shift-end", SelectDocumentEnd, text),
        KeyBinding::new("pageup", PageUp, text),
        KeyBinding::new("pagedown", PageDown, text),
        KeyBinding::new("shift-pageup", SelectPageUp, text),
        KeyBinding::new("shift-pagedown", SelectPageDown, text),
        KeyBinding::new("backspace", Backspace, text),
        KeyBinding::new("shift-backspace", Backspace, text),
        KeyBinding::new("delete", Delete, text),
        KeyBinding::new("ctrl-backspace", DeleteWordBack, text),
        KeyBinding::new("ctrl-delete", DeleteWordForward, text),
        KeyBinding::new("enter", Newline, text),
        KeyBinding::new("shift-enter", Newline, text),
        KeyBinding::new("tab", Indent, text),
        KeyBinding::new("shift-tab", Outdent, text),
        KeyBinding::new("ctrl-a", SelectAll, text),
        KeyBinding::new("ctrl-c", Copy, text),
        KeyBinding::new("ctrl-x", Cut, text),
        KeyBinding::new("ctrl-v", Paste, text),
        KeyBinding::new("ctrl-z", Undo, text),
        KeyBinding::new("ctrl-shift-z", Redo, text),
        KeyBinding::new("ctrl-y", Redo, text),
        KeyBinding::new("escape", Close, text),
        KeyBinding::new("enter", FindNext, find),
        KeyBinding::new("shift-enter", FindPrevious, find),
        KeyBinding::new("escape", CloseFind, find),
        KeyBinding::new("enter", SaveAndClose, close),
        KeyBinding::new("s", SaveAndClose, close),
        KeyBinding::new("d", DiscardAndClose, close),
        KeyBinding::new("escape", CancelClose, close),
    ]);
}

/// Emitted when the editor closes; the explorer shows the list again.
pub struct Closed {
    pub path: PathBuf,
}

/// What happens after the question about unsaved changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leaving {
    Close,
    Quit,
}

struct FindBar {
    input: Entity<TextInput>,
    matches: Vec<Range<usize>>,
    _changed: Subscription,
}

/// Where the last frame painted each visible line, for the mouse and the input method.
struct Layout {
    text_bounds: Bounds<Pixels>,
    first_line: usize,
    lines: Vec<(ShapedLine, Vec<(usize, usize)>)>,
    char_width: Pixels,
    visible_lines: usize,
}

pub struct Editor {
    focus: FocusHandle,
    close_focus: FocusHandle,
    path: PathBuf,
    title: SharedString,
    buffer: Buffer,
    /// Text as last read or written, to tell whether there are changes.
    saved: String,
    dirty: bool,
    format: Format,
    /// Modification time when read or last written, to notice changes by others.
    disk_modified: Option<SystemTime>,
    /// The file changed on disk and the user was told: the next save overwrites it.
    overwrite: bool,
    selection: Selection,
    /// Column that `↑`/`↓` aim at, kept across short lines.
    goal_column: Option<usize>,
    /// Text being composed by the input method.
    marked_range: Option<Range<usize>>,
    scroll: Point<Pixels>,
    /// The caret moved: the next frame scrolls to keep it in view.
    autoscroll: bool,
    selecting: bool,
    layout: Option<Layout>,
    find: Option<FindBar>,
    leaving: Option<Leaving>,
    notice: Option<(SharedString, bool)>,
    _notice_timer: Option<Task<()>>,
}

impl EventEmitter<Closed> for Editor {}

impl Editor {
    pub fn new(
        path: PathBuf,
        title: SharedString,
        loaded: buffer::Loaded,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus: cx.focus_handle(),
            close_focus: cx.focus_handle(),
            path,
            title,
            saved: loaded.text.clone(),
            buffer: Buffer::new(loaded.text),
            dirty: false,
            format: loaded.format,
            disk_modified: loaded.modified,
            overwrite: false,
            selection: Selection::default(),
            goal_column: None,
            marked_range: None,
            scroll: Point::default(),
            autoscroll: true,
            selecting: false,
            layout: None,
            find: None,
            leaving: None,
            notice: None,
            _notice_timer: None,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Asks about unsaved changes before quitting; without changes, quits.
    pub fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave(Leaving::Quit, window, cx);
    }

    // Moving.

    fn caret(&self) -> usize {
        self.selection.head
    }

    /// Moves the caret to `offset`; with `select`, the selection grows to it.
    fn move_to(&mut self, offset: usize, select: bool, cx: &mut Context<Self>) {
        let offset = self.buffer.floor_char(offset);
        if select {
            self.selection.head = offset;
        } else {
            self.selection = Selection::caret(offset);
        }
        self.buffer.break_undo_group();
        self.autoscroll = true;
        cx.notify();
    }

    fn horizontal(&mut self, offset: usize, select: bool, cx: &mut Context<Self>) {
        self.goal_column = None;
        self.move_to(offset, select, cx);
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        let target = if self.selection.is_empty() {
            self.buffer.previous_grapheme(self.caret())
        } else {
            self.selection.range().start
        };
        self.horizontal(target, false, cx);
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        let target = if self.selection.is_empty() {
            self.buffer.next_grapheme(self.caret())
        } else {
            self.selection.range().end
        };
        self.horizontal(target, false, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.previous_grapheme(self.caret()), true, cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.next_grapheme(self.caret()), true, cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.previous_word(self.caret()), false, cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.next_word(self.caret()), false, cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.previous_word(self.caret()), true, cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.next_word(self.caret()), true, cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.smart_home(self.caret()), false, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        let end = self
            .buffer
            .line_range(self.buffer.line_of(self.caret()))
            .end;
        self.horizontal(end, false, cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.smart_home(self.caret()), true, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        let end = self
            .buffer
            .line_range(self.buffer.line_of(self.caret()))
            .end;
        self.horizontal(end, true, cx);
    }

    fn document_start(&mut self, _: &DocumentStart, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(0, false, cx);
    }

    fn document_end(&mut self, _: &DocumentEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.horizontal(self.buffer.len(), false, cx);
    }

    fn select_document_start(
        &mut self,
        _: &SelectDocumentStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.horizontal(0, true, cx);
    }

    fn select_document_end(
        &mut self,
        _: &SelectDocumentEnd,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.horizontal(self.buffer.len(), true, cx);
    }

    /// Moves `lines` up (negative) or down, keeping the goal column. Past the first or last line,
    /// goes to the start or end of the text.
    fn vertical(&mut self, lines: isize, select: bool, cx: &mut Context<Self>) {
        if !select && !self.selection.is_empty() && lines.abs() == 1 {
            // Like the left and right arrows, start from the side of the selection it moves to.
            let range = self.selection.range();
            self.selection.head = if lines < 0 { range.start } else { range.end };
        }
        let caret = self.caret();
        let goal = *self
            .goal_column
            .get_or_insert_with(|| self.buffer.display_column(caret));
        let line = self.buffer.line_of(caret) as isize + lines;
        let target = if line < 0 {
            0
        } else if line as usize >= self.buffer.line_count() {
            self.buffer.len()
        } else {
            self.buffer.offset_at_column(line as usize, goal)
        };
        self.move_to(target, select, cx);
    }

    fn page(&self) -> isize {
        self.layout
            .as_ref()
            .map_or(20, |layout| layout.visible_lines.saturating_sub(1).max(1)) as isize
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(-1, false, cx);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(1, false, cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(-1, true, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.vertical(1, true, cx);
    }

    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by_page(-1);
        self.vertical(-self.page(), false, cx);
    }

    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by_page(1);
        self.vertical(self.page(), false, cx);
    }

    fn select_page_up(&mut self, _: &SelectPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by_page(-1);
        self.vertical(-self.page(), true, cx);
    }

    fn select_page_down(&mut self, _: &SelectPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by_page(1);
        self.vertical(self.page(), true, cx);
    }

    /// The view moves by a page along with the caret, so the caret keeps its place on screen.
    fn scroll_by_page(&mut self, direction: isize) {
        let lines = self.page() * direction;
        self.scroll.y = (self.scroll.y + px(LINE_HEIGHT) * lines as f32).max(px(0.));
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selection = Selection {
            anchor: 0,
            head: self.buffer.len(),
        };
        self.goal_column = None;
        cx.notify();
    }

    // Editing.

    /// After every change of the text.
    fn edited(&mut self, caret: usize, cx: &mut Context<Self>) {
        self.selection = Selection::caret(caret);
        self.goal_column = None;
        self.marked_range = None;
        self.dirty = self.buffer.text() != self.saved;
        self.autoscroll = true;
        self.refresh_matches(cx);
        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, _: &mut Window, cx: &mut Context<Self>) {
        let range = if self.selection.is_empty() {
            self.buffer.previous_grapheme(self.caret())..self.caret()
        } else {
            self.selection.range()
        };
        if range.is_empty() {
            return;
        }
        let caret = self.buffer.delete(self.selection, range);
        self.edited(caret, cx);
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        let range = if self.selection.is_empty() {
            self.caret()..self.buffer.next_grapheme(self.caret())
        } else {
            self.selection.range()
        };
        if range.is_empty() {
            return;
        }
        let caret = self.buffer.delete(self.selection, range);
        self.edited(caret, cx);
    }

    fn delete_word_back(&mut self, _: &DeleteWordBack, _: &mut Window, cx: &mut Context<Self>) {
        let range = if self.selection.is_empty() {
            self.buffer.previous_word(self.caret())..self.caret()
        } else {
            self.selection.range()
        };
        if range.is_empty() {
            return;
        }
        let caret = self.buffer.delete(self.selection, range);
        self.edited(caret, cx);
    }

    fn delete_word_forward(
        &mut self,
        _: &DeleteWordForward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = if self.selection.is_empty() {
            self.caret()..self.buffer.next_word(self.caret())
        } else {
            self.selection.range()
        };
        if range.is_empty() {
            return;
        }
        let caret = self.buffer.delete(self.selection, range);
        self.edited(caret, cx);
    }

    fn newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        let caret = self.buffer.newline(self.selection);
        self.edited(caret, cx);
    }

    /// `Tab`: over a selection of several lines, indents them; otherwise inserts the file's
    /// indentation unit.
    fn indent(&mut self, _: &Indent, _: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.selected_lines(self.selection).len() > 1 {
            self.indent_lines(false, cx);
            return;
        }
        let unit = self.buffer.indent_unit();
        let text = if unit == "\t" {
            "\t".to_owned()
        } else {
            // Spaces up to the next multiple of the unit.
            let column = self.buffer.display_column(self.selection.range().start);
            " ".repeat(unit.len() - column % unit.len())
        };
        let caret = self.buffer.insert(self.selection, &text);
        self.edited(caret, cx);
    }

    fn outdent(&mut self, _: &Outdent, _: &mut Window, cx: &mut Context<Self>) {
        self.indent_lines(true, cx);
    }

    fn indent_lines(&mut self, outdent: bool, cx: &mut Context<Self>) {
        let selection = self.buffer.indent_lines(self.selection, outdent);
        let head = selection.head;
        self.edited(head, cx);
        self.selection = selection;
    }

    /// The selection, or the whole current line with its line break when nothing is selected.
    fn copy_range(&self) -> Range<usize> {
        if self.selection.is_empty() {
            let line = self.buffer.line_of(self.caret());
            self.buffer.full_lines(line..line + 1)
        } else {
            self.selection.range()
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.buffer.text()[self.copy_range()].to_owned();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        let range = self.copy_range();
        if range.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(
            self.buffer.text()[range.clone()].to_owned(),
        ));
        let caret = self.buffer.delete(Selection::default(), range);
        self.buffer.break_undo_group();
        self.edited(caret, cx);
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let text = text.replace("\r\n", "\n");
        let caret = self.buffer.insert(self.selection, &text);
        self.edited(caret, cx);
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = self.buffer.undo() {
            self.edited(selection.head, cx);
            self.selection = selection;
        }
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = self.buffer.redo() {
            self.edited(selection.head, cx);
            self.selection = selection;
        }
    }

    // Saving and closing.

    fn show_notice(&mut self, text: impl Into<SharedString>, failed: bool, cx: &mut Context<Self>) {
        self.notice = Some((text.into(), failed));
        self._notice_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE_TIME).await;
            this.update(cx, |this, cx| {
                this.notice = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Writes the file. If it changed on disk since it was read, the first attempt only warns.
    /// Returns whether it was written.
    fn write(&mut self, cx: &mut Context<Self>) -> bool {
        let on_disk = buffer::modified(&self.path);
        if !self.overwrite && on_disk.is_some() && on_disk != self.disk_modified {
            self.overwrite = true;
            self.show_notice(
                "The file changed on disk since it was opened · save again to overwrite it",
                true,
                cx,
            );
            return false;
        }
        match buffer::save(&self.path, self.buffer.text(), self.format) {
            Ok(modified) => {
                self.saved = self.buffer.text().to_owned();
                self.dirty = false;
                self.disk_modified = modified;
                self.overwrite = false;
                self.buffer.break_undo_group();
                self.show_notice("Saved", false, cx);
                true
            }
            Err(error) => {
                let reason = crate::fileops::describe(&error);
                self.show_notice(format!("Could not save: {reason}"), true, cx);
                false
            }
        }
    }

    fn save(&mut self, _: &Save, _: &mut Window, cx: &mut Context<Self>) {
        self.write(cx);
    }

    fn close(&mut self, _: &Close, window: &mut Window, cx: &mut Context<Self>) {
        self.leave(Leaving::Close, window, cx);
    }

    fn quit(&mut self, _: &RequestQuit, window: &mut Window, cx: &mut Context<Self>) {
        self.leave(Leaving::Quit, window, cx);
    }

    /// Leaves right away without changes; otherwise asks.
    fn leave(&mut self, leaving: Leaving, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            self.leaving = Some(leaving);
            window.focus(&self.close_focus, cx);
            cx.notify();
        } else {
            self.finish(leaving, cx);
        }
    }

    fn finish(&mut self, leaving: Leaving, cx: &mut Context<Self>) {
        match leaving {
            Leaving::Close => cx.emit(Closed {
                path: self.path.clone(),
            }),
            Leaving::Quit => cx.quit(),
        }
    }

    fn save_and_close(&mut self, _: &SaveAndClose, window: &mut Window, cx: &mut Context<Self>) {
        let Some(leaving) = self.leaving.take() else {
            return;
        };
        if self.write(cx) {
            self.finish(leaving, cx);
        } else {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn discard_and_close(&mut self, _: &DiscardAndClose, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(leaving) = self.leaving.take() {
            self.finish(leaving, cx);
        }
    }

    fn cancel_close(&mut self, _: &CancelClose, window: &mut Window, cx: &mut Context<Self>) {
        self.leaving = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    // Finding.

    fn find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        let selected = &self.buffer.text()[self.selection.range()];
        let initial =
            (!selected.is_empty() && !selected.contains('\n')).then(|| selected.to_owned());
        let input = match &self.find {
            Some(find) => find.input.clone(),
            None => {
                let input = cx.new(TextInput::new);
                let changed = cx.subscribe(&input, |this, _, _: &text_input::Changed, cx| {
                    this.refresh_matches(cx);
                    // As you type, the selection jumps to the first match from where the search
                    // started.
                    let start = this.selection.range().start;
                    this.select_match(start, true, cx);
                });
                self.find = Some(FindBar {
                    input: input.clone(),
                    matches: Vec::new(),
                    _changed: changed,
                });
                input
            }
        };
        if let Some(text) = initial {
            input.update(cx, |input, cx| input.set_text(text, cx));
        }
        self.refresh_matches(cx);
        window.focus(&input.focus_handle(cx), cx);
        cx.notify();
    }

    fn refresh_matches(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        let pattern = find.input.read(cx).text().to_owned();
        find.matches = self.buffer.find_all(&pattern, MATCH_LIMIT);
    }

    /// Selects the first match that starts at or after `from` (or, backwards, the last one that
    /// starts before it), wrapping around the text.
    fn select_match(&mut self, from: usize, forward: bool, cx: &mut Context<Self>) {
        let Some(find) = &self.find else {
            return;
        };
        let matches = &find.matches;
        if matches.is_empty() {
            return;
        }
        let index = matches.partition_point(|range| range.start < from);
        let found = if forward {
            matches.get(index).unwrap_or(&matches[0])
        } else if index == 0 {
            &matches[matches.len() - 1]
        } else {
            &matches[index - 1]
        };
        self.selection = Selection {
            anchor: found.start,
            head: found.end,
        };
        self.goal_column = None;
        self.buffer.break_undo_group();
        self.autoscroll = true;
        cx.notify();
    }

    fn find_next(&mut self, _: &FindNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            self.find(&Find, window, cx);
            return;
        }
        let from = if self.selection.is_empty() {
            self.caret()
        } else {
            self.selection.range().start + 1
        };
        self.select_match(from, true, cx);
    }

    fn find_previous(&mut self, _: &FindPrevious, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            self.find(&Find, window, cx);
            return;
        }
        self.select_match(self.selection.range().start, false, cx);
    }

    fn close_find(&mut self, _: &CloseFind, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    // Mouse.

    fn offset_for_position(&self, position: Point<Pixels>) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        let bounds = layout.text_bounds;
        let y = position.y - bounds.top() + self.scroll.y;
        let line = (f32::from(y) / LINE_HEIGHT).floor();
        if line < 0. {
            return Some(0);
        }
        let line = line as usize;
        if line >= self.buffer.line_count() {
            return Some(self.buffer.len());
        }
        let x = (position.x - bounds.left() + self.scroll.x).max(px(0.));
        let start = self.buffer.line_range(line).start;
        match line
            .checked_sub(layout.first_line)
            .and_then(|index| layout.lines.get(index))
        {
            Some((shaped, map)) => {
                let shown = shaped.closest_index_for_x(x);
                Some(start + buffer::from_display(map, shown))
            }
            None => {
                let column = (f32::from(x) / f32::from(layout.char_width)).round() as usize;
                Some(self.buffer.offset_at_column(line, column))
            }
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        let Some(offset) = self.offset_for_position(event.position) else {
            return;
        };
        self.goal_column = None;
        self.buffer.break_undo_group();
        match event.click_count {
            2 => {
                let word = self.buffer.word_at(offset);
                self.selection = Selection {
                    anchor: word.start,
                    head: word.end,
                };
            }
            3.. => {
                let line = self.buffer.line_of(offset);
                let range = self.buffer.full_lines(line..line + 1);
                self.selection = Selection {
                    anchor: range.start,
                    head: range.end,
                };
            }
            _ if event.modifiers.shift => self.selection.head = offset,
            _ => self.selection = Selection::caret(offset),
        }
        self.selecting = true;
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if let Some(offset) = self.offset_for_position(event.position) {
            self.selection.head = offset;
            self.autoscroll = true;
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }

    fn scrolled(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(LINE_HEIGHT));
        self.scroll.x = (self.scroll.x - delta.x).max(px(0.));
        self.scroll.y = (self.scroll.y - delta.y).max(px(0.));
        cx.notify();
    }

    // Offsets for the input method, which counts in UTF-16.

    fn offset_to_utf16(&self, offset: usize) -> usize {
        self.buffer.text()[..offset].encode_utf16().count()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        for (index, c) in self.buffer.text().char_indices() {
            if utf16 >= offset {
                return index;
            }
            utf16 += c.len_utf16();
        }
        self.buffer.len()
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    // View.

    fn render_header(&self, t: &Theme) -> impl IntoElement {
        div()
            .flex_none()
            .h(px(38.))
            .px(px(16.))
            .flex()
            .items_center()
            .gap(px(10.))
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(MONO_FONT)
                    .text_color(t.text_bright)
                    .child(self.title.clone()),
            )
            .when(self.dirty, |header| {
                header.child(div().text_color(t.caret).child("●"))
            })
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.5))
                    .text_color(t.text_faint)
                    .child("Ctrl+S save · Ctrl+F find · Esc close"),
            )
    }

    fn render_find(&self, t: &Theme, cx: &Context<Self>) -> Option<impl IntoElement> {
        let find = self.find.as_ref()?;
        let pattern_empty = find.input.read(cx).text().is_empty();
        let count = if pattern_empty {
            String::new()
        } else if find.matches.is_empty() {
            "No matches".to_owned()
        } else {
            let range = self.selection.range();
            let current = find.matches.iter().position(|found| *found == range);
            let total = if find.matches.len() >= MATCH_LIMIT {
                format!("{MATCH_LIMIT}+")
            } else {
                find.matches.len().to_string()
            };
            match current {
                Some(index) => format!("{} of {total}", index + 1),
                None => format!("{total} matches"),
            }
        };
        Some(
            div()
                .key_context(FIND_CONTEXT)
                .on_action(cx.listener(Self::find_next))
                .on_action(cx.listener(Self::find_previous))
                .on_action(cx.listener(Self::close_find))
                .flex_none()
                .h(px(36.))
                .px(px(16.))
                .flex()
                .items_center()
                .gap(px(10.))
                .border_b_1()
                .border_color(t.border)
                .bg(t.raised_bg)
                .child(div().flex_none().text_color(t.search).child("Find"))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(MONO_FONT)
                        .child(find.input.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(if find.matches.is_empty() && !pattern_empty {
                            t.danger
                        } else {
                            t.text_faint
                        })
                        .child(count),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(t.text_faint)
                        .child("Enter next · Shift+Enter previous · Esc close"),
                ),
        )
    }

    fn render_status(&self, t: &Theme) -> impl IntoElement {
        let (line, _) = self.buffer.point(self.caret());
        let column = self.buffer.display_column(self.caret());
        let selected = self.selection.range().len();
        let mut position = format!("Ln {}, Col {}", line + 1, column + 1);
        if selected > 0 {
            let chars = self.buffer.text()[self.selection.range()].chars().count();
            position.push_str(&format!(" ({chars} selected)"));
        }
        let format = if self.format.crlf { "CRLF" } else { "LF" };
        let encoding = if self.format.bom {
            "UTF-8 BOM"
        } else {
            "UTF-8"
        };
        div()
            .flex_none()
            .h(px(30.))
            .px(px(16.))
            .flex()
            .items_center()
            .gap(px(14.))
            .border_t_1()
            .border_color(t.border)
            .text_size(px(11.5))
            .text_color(t.text_faint)
            .child(
                div()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(t.accent)
                    .text_color(t.on_accent)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("EDIT"),
            )
            .child(div().flex_1().min_w_0().truncate().when_some(
                self.notice.as_ref(),
                |notice, (text, failed)| {
                    notice
                        .text_color(if *failed { t.caret } else { t.text_muted })
                        .child(text.clone())
                },
            ))
            .child(div().flex_none().child(position))
            .child(div().flex_none().child(format))
            .child(div().flex_none().child(encoding))
    }

    fn render_close_question(&self, t: &Theme, cx: &Context<Self>) -> Option<impl IntoElement> {
        self.leaving?;
        let name = self.path.file_name().map_or_else(
            || self.title.to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px(px(14.))
                .py(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(t.border_strong)
                .cursor_pointer()
                .child(label)
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .key_context(CLOSE_CONTEXT)
                .track_focus(&self.close_focus)
                .on_action(cx.listener(Self::save_and_close))
                .on_action(cx.listener(Self::discard_and_close))
                .on_action(cx.listener(Self::cancel_close))
                .bg(gpui::rgba(0x00000099))
                .p(px(20.))
                .flex()
                .items_center()
                .justify_center()
                .font_family(UI_FONT)
                .child(
                    div()
                        .w(px(500.))
                        .max_w_full()
                        .p(px(24.))
                        .flex()
                        .flex_col()
                        .gap(px(18.))
                        .rounded(px(12.))
                        .bg(t.raised_bg)
                        .border_1()
                        .border_color(t.border_strong)
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text_bright)
                                .child(format!("Save the changes to {name}?")),
                        )
                        .child(
                            div()
                                .text_color(t.text_muted)
                                .child("If you discard them, they are lost."),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(12.))
                                .child(button("cancel-close", "Cancel (Esc)").on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.cancel_close(&CancelClose, window, cx)
                                    }),
                                ))
                                .child(button("discard-close", "Discard (d)").on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.discard_and_close(&DiscardAndClose, window, cx)
                                    }),
                                ))
                                .child(
                                    button("save-close", "Save (Enter)")
                                        .bg(t.accent)
                                        .border_color(t.accent)
                                        .text_color(t.on_accent)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_and_close(&SaveAndClose, window, cx)
                                        })),
                                ),
                        ),
                ),
        )
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.buffer.text()[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selection.range()),
            reversed: self.selection.head < self.selection.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
    }

    /// Typed text. Control characters are dropped: keys like `Enter` and `Tab` arrive as actions.
    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text: String = new_text.chars().filter(|c| !c.is_control()).collect();
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selection.range());
        if text.is_empty() && range.is_empty() {
            return;
        }
        let selection = Selection {
            anchor: range.start,
            head: range.end,
        };
        let caret = self.buffer.type_text(selection, &text);
        self.edited(caret, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selection.range());
        let selection = Selection {
            anchor: range.start,
            head: range.end,
        };
        let caret = self.buffer.type_text(selection, new_text);
        self.edited(caret, cx);
        self.marked_range =
            (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        if let Some(selected) = new_selected_range_utf16 {
            let start = self.offset_to_utf16(range.start);
            let selected = self.range_from_utf16(&(start + selected.start..start + selected.end));
            self.selection = Selection {
                anchor: selected.start,
                head: selected.end,
            };
        }
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        let (line, column) = self.buffer.point(range.start);
        let (shaped, map) = layout.lines.get(line.checked_sub(layout.first_line)?)?;
        let x = shaped.x_for_index(buffer::to_display(map, column));
        let top = layout.text_bounds.top() + px(LINE_HEIGHT) * line as f32 - self.scroll.y;
        let left = layout.text_bounds.left() + x - self.scroll.x;
        Some(Bounds::new(
            point(left, top),
            size(layout.char_width, px(LINE_HEIGHT)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.offset_for_position(point)?;
        Some(self.offset_to_utf16(offset))
    }
}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        // A focus that went nowhere (a click on the header) comes back to the text.
        if !self.focus.contains_focused(window, cx) && self.leaving.is_none() && self.find.is_none()
        {
            window.focus(&self.focus, cx);
        }
        div()
            .key_context(VIEW_CONTEXT)
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::find))
            .on_action(cx.listener(Self::find_next))
            .on_action(cx.listener(Self::find_previous))
            .on_action(cx.listener(Self::quit))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(t.bg)
            .text_color(t.text)
            .font_family(UI_FONT)
            .text_size(px(13.))
            .child(self.render_header(&t))
            .children(self.render_find(&t, cx))
            .child(
                div()
                    .key_context(TEXT_CONTEXT)
                    .track_focus(&self.focus)
                    .on_action(cx.listener(Self::left))
                    .on_action(cx.listener(Self::right))
                    .on_action(cx.listener(Self::up))
                    .on_action(cx.listener(Self::down))
                    .on_action(cx.listener(Self::select_left))
                    .on_action(cx.listener(Self::select_right))
                    .on_action(cx.listener(Self::select_up))
                    .on_action(cx.listener(Self::select_down))
                    .on_action(cx.listener(Self::word_left))
                    .on_action(cx.listener(Self::word_right))
                    .on_action(cx.listener(Self::select_word_left))
                    .on_action(cx.listener(Self::select_word_right))
                    .on_action(cx.listener(Self::home))
                    .on_action(cx.listener(Self::end))
                    .on_action(cx.listener(Self::select_home))
                    .on_action(cx.listener(Self::select_end))
                    .on_action(cx.listener(Self::document_start))
                    .on_action(cx.listener(Self::document_end))
                    .on_action(cx.listener(Self::select_document_start))
                    .on_action(cx.listener(Self::select_document_end))
                    .on_action(cx.listener(Self::page_up))
                    .on_action(cx.listener(Self::page_down))
                    .on_action(cx.listener(Self::select_page_up))
                    .on_action(cx.listener(Self::select_page_down))
                    .on_action(cx.listener(Self::backspace))
                    .on_action(cx.listener(Self::delete))
                    .on_action(cx.listener(Self::delete_word_back))
                    .on_action(cx.listener(Self::delete_word_forward))
                    .on_action(cx.listener(Self::newline))
                    .on_action(cx.listener(Self::indent))
                    .on_action(cx.listener(Self::outdent))
                    .on_action(cx.listener(Self::select_all))
                    .on_action(cx.listener(Self::copy))
                    .on_action(cx.listener(Self::cut))
                    .on_action(cx.listener(Self::paste))
                    .on_action(cx.listener(Self::undo))
                    .on_action(cx.listener(Self::redo))
                    .on_action(cx.listener(Self::close))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_scroll(cx.listener(Self::scrolled))
                    .cursor(CursorStyle::IBeam)
                    .flex_1()
                    .min_h_0()
                    .font_family(MONO_FONT)
                    .text_size(px(FONT_SIZE))
                    .line_height(px(LINE_HEIGHT))
                    .child(TextArea {
                        editor: cx.entity(),
                    }),
            )
            .child(self.render_status(&t))
            .children(self.render_close_question(&t, cx))
    }
}

/// Paints the line numbers, the visible lines, the selection, the matches and the caret, and
/// receives typed text.
struct TextArea {
    editor: Entity<Editor>,
}

struct TextAreaPrepaint {
    gutter: Bounds<Pixels>,
    text: Bounds<Pixels>,
    numbers: Vec<(ShapedLine, Point<Pixels>)>,
    lines: Vec<Point<Pixels>>,
    backgrounds: Vec<PaintQuad>,
    caret: Option<PaintQuad>,
}

impl Element for TextArea {
    type RequestLayoutState = ();
    type PrepaintState = TextAreaPrepaint;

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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let t = Theme::get(cx);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let run = |len: usize, color| TextRun {
            len,
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shape = |window: &mut Window, text: String, runs: &[TextRun]| {
            window
                .text_system()
                .shape_line(text.into(), font_size, runs, None)
        };
        let char_width = shape(window, "0".into(), &[run(1, t.text)]).width;
        let line_height = px(LINE_HEIGHT);

        let editor = self.editor.read(cx);
        let line_count = editor.buffer.line_count();
        let digits = line_count.to_string().len().max(3);
        let gutter_width = char_width * digits as f32 + px(GUTTER_PADDING * 2.);
        let gutter = Bounds::new(bounds.origin, size(gutter_width, bounds.size.height));
        let text = Bounds::from_corners(
            point(
                bounds.left() + gutter_width + px(TEXT_PADDING),
                bounds.top(),
            ),
            bounds.bottom_right(),
        );
        let visible_lines = (f32::from(bounds.size.height) / LINE_HEIGHT).ceil() as usize;

        // Scroll to the caret if it moved, then keep the scroll within the text.
        let caret = editor.caret();
        let (caret_line, caret_column) = editor.buffer.point(caret);
        let (caret_shown, caret_map) = buffer::expand_tabs(editor.buffer.line(caret_line));
        let caret_x = shape(
            window,
            caret_shown.clone(),
            &[run(caret_shown.len(), t.text)],
        )
        .x_for_index(buffer::to_display(&caret_map, caret_column));
        let mut scroll = editor.scroll;
        let autoscroll = editor.autoscroll;
        let height = bounds.size.height;
        let width = text.size.width;
        if autoscroll {
            let top = line_height * caret_line as f32;
            if top < scroll.y {
                scroll.y = top;
            }
            if top + line_height > scroll.y + height {
                scroll.y = top + line_height - height;
            }
            let margin = char_width * 4.;
            if caret_x < scroll.x + margin {
                scroll.x = (caret_x - margin).max(px(0.));
            }
            if caret_x + px(CARET_WIDTH) + margin > scroll.x + width {
                scroll.x = caret_x + px(CARET_WIDTH) + margin - width;
            }
        }
        let max_y = (line_height * line_count as f32 - height + line_height * 3.).max(px(0.));
        scroll.y = scroll.y.clamp(px(0.), max_y);
        scroll.x = scroll.x.max(px(0.));

        let first_line = (f32::from(scroll.y) / LINE_HEIGHT).floor() as usize;
        let last_line = (first_line + visible_lines + 1).min(line_count);
        let selection = editor.selection.range();
        let marked = editor.marked_range.clone();
        let matches: &[Range<usize>] = editor
            .find
            .as_ref()
            .map_or(&[], |find| find.matches.as_slice());

        let mut lines = Vec::new();
        let mut origins = Vec::new();
        let mut numbers = Vec::new();
        let mut backgrounds = Vec::new();
        let mut caret_quad = None;
        let first_match = matches.partition_point(|found| {
            found.end
                <= editor
                    .buffer
                    .line_range(first_line.min(line_count - 1))
                    .start
        });
        for line in first_line..last_line {
            let range = editor.buffer.line_range(line);
            let top = text.top() + line_height * line as f32 - scroll.y;
            let left = text.left() - scroll.x;
            let (shown, map) = buffer::expand_tabs(&editor.buffer.text()[range.clone()]);
            let runs = match &marked {
                Some(marked) if marked.start >= range.start && marked.end <= range.end => {
                    let start = buffer::to_display(&map, marked.start - range.start);
                    let end = buffer::to_display(&map, marked.end - range.start);
                    let mut underlined = run(end - start, t.text);
                    underlined.underline = Some(UnderlineStyle {
                        color: Some(t.text),
                        thickness: px(1.),
                        wavy: false,
                    });
                    vec![
                        run(start, t.text),
                        underlined,
                        run(shown.len() - end, t.text),
                    ]
                    .into_iter()
                    .filter(|run| run.len > 0)
                    .collect()
                }
                _ => vec![run(shown.len(), t.text)],
            };
            let shaped = shape(window, shown, &runs);
            let x_of =
                |offset: usize| shaped.x_for_index(buffer::to_display(&map, offset - range.start));

            if line == caret_line && selection.is_empty() {
                backgrounds.push(fill(
                    Bounds::new(
                        point(bounds.left(), top),
                        size(bounds.size.width, line_height),
                    ),
                    t.cursor_bg,
                ));
            }
            for found in matches[first_match..]
                .iter()
                .skip_while(|found| found.end < range.start)
                .take_while(|found| found.start <= range.end)
            {
                if found.start >= range.start && found.end <= range.end {
                    backgrounds.push(fill(
                        Bounds::from_corners(
                            point(left + x_of(found.start), top),
                            point(left + x_of(found.end), top + line_height),
                        ),
                        t.match_bg,
                    ));
                }
            }
            if selection.start <= range.end && selection.end >= range.start && !selection.is_empty()
            {
                let start = selection.start.max(range.start);
                let end = selection.end.min(range.end);
                // A selected line break shows as a little extra width.
                let extra = if selection.end > range.end {
                    char_width * 0.6
                } else {
                    px(0.)
                };
                backgrounds.push(fill(
                    Bounds::from_corners(
                        point(left + x_of(start), top),
                        point(left + x_of(end) + extra, top + line_height),
                    ),
                    t.selection,
                ));
            }
            if line == caret_line {
                caret_quad = Some(fill(
                    Bounds::new(
                        point(left + caret_x, top),
                        size(px(CARET_WIDTH), line_height),
                    ),
                    t.caret,
                ));
            }

            let number = (line + 1).to_string();
            let color = if line == caret_line {
                t.text_muted
            } else {
                t.text_faint
            };
            let shaped_number = shape(window, number.clone(), &[run(number.len(), color)]);
            let number_x = gutter.right() - px(GUTTER_PADDING) - shaped_number.width;
            numbers.push((shaped_number, point(number_x, top)));

            origins.push(point(left, top));
            lines.push((shaped, map));
        }

        self.editor.update(cx, |editor, _| {
            editor.scroll = scroll;
            editor.autoscroll = false;
            editor.layout = Some(Layout {
                text_bounds: text,
                first_line,
                lines,
                char_width,
                visible_lines,
            });
        });

        TextAreaPrepaint {
            gutter,
            text,
            numbers,
            lines: origins,
            backgrounds,
            caret: caret_quad,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let t = Theme::get(cx);
        let focus = self.editor.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(prepaint.text, self.editor.clone()),
            cx,
        );
        let line_height = px(LINE_HEIGHT);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in prepaint.backgrounds.drain(..) {
                window.paint_quad(quad);
            }
            window.paint_quad(fill(prepaint.gutter, t.bg));
            window.paint_quad(fill(
                Bounds::new(
                    point(prepaint.gutter.right() - px(1.), bounds.top()),
                    size(px(1.), bounds.size.height),
                ),
                t.border,
            ));
            for (number, origin) in &prepaint.numbers {
                number
                    .paint(*origin, line_height, TextAlign::Left, None, window, cx)
                    .ok();
            }
        });
        let text_mask = Bounds::from_corners(
            point(prepaint.gutter.right(), bounds.top()),
            bounds.bottom_right(),
        );
        let lines: Vec<ShapedLine> = self
            .editor
            .read(cx)
            .layout
            .as_ref()
            .map(|layout| layout.lines.iter().map(|(line, _)| line.clone()).collect())
            .unwrap_or_default();
        window.with_content_mask(Some(ContentMask { bounds: text_mask }), |window| {
            for (line, origin) in lines.iter().zip(&prepaint.lines) {
                line.paint(*origin, line_height, TextAlign::Left, None, window, cx)
                    .ok();
            }
            if focus.is_focused(window)
                && let Some(caret) = prepaint.caret.take()
            {
                window.paint_quad(caret);
            }
        });
    }
}
