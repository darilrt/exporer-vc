//! Text model of the built-in editor, with no dependency on the UI: the text, its line index,
//! undo history, and reading and writing files.
//!
//! The whole text is one `String` with `\n` line breaks. Offsets are UTF-8 byte offsets that always
//! fall on character boundaries.

use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use unicode_segmentation::UnicodeSegmentation;

/// Files above this size are not opened in the editor.
pub const MAX_SIZE: u64 = 16 * 1024 * 1024;
/// Columns a tab advances to (tab stops).
pub const TAB_WIDTH: usize = 4;
const UTF8_BOM: &str = "\u{feff}";

/// Selection as two offsets: `anchor` stays where it started and `head` is where the caret is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
}

impl Selection {
    pub fn caret(offset: usize) -> Self {
        Self {
            anchor: offset,
            head: offset,
        }
    }

    pub fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// One change: `range` of the text before it was replaced by `inserted`.
#[derive(Clone, Debug)]
struct Edit {
    range: Range<usize>,
    removed: String,
    inserted: String,
    before: Selection,
    after: Selection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    Typing,
    Deleting,
    Other,
}

#[derive(Default)]
struct History {
    /// Each group is undone at once: text typed in a row is one group.
    undo: Vec<Vec<Edit>>,
    redo: Vec<Vec<Edit>>,
    /// Kind of the last edit, while the next one may join its group.
    open: Option<EditKind>,
}

pub struct Buffer {
    text: String,
    /// Offset where each line starts; the first is always 0.
    line_starts: Vec<usize>,
    history: History,
}

impl Buffer {
    pub fn new(text: String) -> Self {
        let mut buffer = Self {
            text,
            line_starts: Vec::new(),
            history: History::default(),
        };
        buffer.index_lines();
        buffer
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Range of line `line` without its `\n`.
    pub fn line_range(&self, line: usize) -> Range<usize> {
        let start = self.line_starts[line];
        let end = self
            .line_starts
            .get(line + 1)
            .map_or(self.text.len(), |next| next - 1);
        start..end
    }

    pub fn line(&self, line: usize) -> &str {
        &self.text[self.line_range(line)]
    }

    /// Line that contains `offset`.
    pub fn line_of(&self, offset: usize) -> usize {
        self.line_starts.partition_point(|&start| start <= offset) - 1
    }

    /// Line and byte offset within the line.
    pub fn point(&self, offset: usize) -> (usize, usize) {
        let line = self.line_of(offset);
        (line, offset - self.line_starts[line])
    }

    /// Column on screen of `offset`, with tabs expanded and counting characters.
    pub fn display_column(&self, offset: usize) -> usize {
        let (line, column) = self.point(offset);
        display_column(&self.line(line)[..column])
    }

    /// Offset in `line` closest to display column `column`.
    pub fn offset_at_column(&self, line: usize, column: usize) -> usize {
        let range = self.line_range(line);
        let text = &self.text[range.clone()];
        let mut current = 0;
        for (index, c) in text.char_indices() {
            let next = advance(current, c);
            if next > column {
                // Lands on the nearer side of the character.
                return range.start
                    + if column - current <= next - column {
                        index
                    } else {
                        index + c.len_utf8()
                    };
            }
            current = next;
        }
        range.end
    }

    fn index_lines(&mut self) {
        self.line_starts.clear();
        self.line_starts.push(0);
        self.line_starts
            .extend(self.text.match_indices('\n').map(|(index, _)| index + 1));
    }

    fn splice(&mut self, range: Range<usize>, text: &str) {
        self.text.replace_range(range, text);
        self.index_lines();
    }

    /// Replaces `range` with `text`, records it for undo and returns the caret after it. Typed text
    /// and deletions in a row join one undo group; `kind` says which one this is.
    fn replace(
        &mut self,
        range: Range<usize>,
        text: &str,
        before: Selection,
        kind: EditKind,
    ) -> usize {
        let removed = self.text[range.clone()].to_owned();
        let caret = range.start + text.len();
        let after = Selection::caret(caret);
        let edit = Edit {
            range: range.clone(),
            removed,
            inserted: text.to_owned(),
            before,
            after,
        };
        let joins = kind != EditKind::Other
            && self.history.open == Some(kind)
            && self
                .history
                .undo
                .last()
                .and_then(|group| group.last())
                .is_some_and(|last| {
                    match kind {
                        // Typing right after the previous text, without starting a new word.
                        EditKind::Typing => {
                            last.after.head == range.start
                                && !(text.starts_with(char::is_whitespace)
                                    && !last.inserted.ends_with(char::is_whitespace))
                        }
                        EditKind::Deleting => {
                            range.end == last.range.start || range.start == last.range.start
                        }
                        EditKind::Other => false,
                    }
                });
        match self.history.undo.last_mut() {
            Some(group) if joins => group.push(edit),
            _ => self.history.undo.push(vec![edit]),
        }
        self.history.redo.clear();
        self.history.open = (kind != EditKind::Other).then_some(kind);
        self.splice(range, text);
        caret
    }

    /// Ends the current undo group: the next edit starts another one.
    pub fn break_undo_group(&mut self) {
        self.history.open = None;
    }

    /// Undoes the last group and returns the selection from before it.
    pub fn undo(&mut self) -> Option<Selection> {
        let group = self.history.undo.pop()?;
        let mut selection = None;
        for edit in group.iter().rev() {
            let range = edit.range.start..edit.range.start + edit.inserted.len();
            self.splice(range, &edit.removed);
            selection = Some(edit.before);
        }
        self.history.redo.push(group);
        self.history.open = None;
        selection
    }

    /// Redoes the last undone group and returns the selection after it.
    pub fn redo(&mut self) -> Option<Selection> {
        let group = self.history.redo.pop()?;
        let mut selection = None;
        for edit in &group {
            self.splice(edit.range.clone(), &edit.inserted);
            selection = Some(edit.after);
        }
        self.history.undo.push(group);
        self.history.open = None;
        selection
    }

    /// Inserts typed text in place of the selection.
    pub fn type_text(&mut self, selection: Selection, text: &str) -> usize {
        let kind = if selection.is_empty() && !text.contains('\n') {
            EditKind::Typing
        } else {
            EditKind::Other
        };
        self.replace(selection.range(), text, selection, kind)
    }

    /// Inserts `text` in place of the selection as one undo step of its own (paste, new line).
    pub fn insert(&mut self, selection: Selection, text: &str) -> usize {
        self.replace(selection.range(), text, selection, EditKind::Other)
    }

    /// Deletes `range`; with `Backspace` and `Delete` in a row, one undo group.
    pub fn delete(&mut self, selection: Selection, range: Range<usize>) -> usize {
        let kind = if selection.is_empty() {
            EditKind::Deleting
        } else {
            EditKind::Other
        };
        self.replace(range, "", selection, kind)
    }

    /// `Enter`: a line break followed by the leading whitespace of the current line.
    pub fn newline(&mut self, selection: Selection) -> usize {
        let range = selection.range();
        let line = self.line(self.line_of(range.start));
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let indent_end = self.line_range(self.line_of(range.start)).start + indent.len();
        // In the middle of the indentation, the new line does not get more than was before the caret.
        let indent = if range.start < indent_end {
            &indent[..range.start - self.line_range(self.line_of(range.start)).start]
        } else {
            &indent
        };
        self.insert(selection, &format!("\n{indent}"))
    }

    /// Indentation unit of the file: a tab if some line starts with one, otherwise four spaces.
    pub fn indent_unit(&self) -> &'static str {
        let tabs = self.text.starts_with('\t') || self.text.contains("\n\t");
        if tabs { "\t" } else { "    " }
    }

    /// Lines the selection touches. A selection that ends at the start of a line does not
    /// include it.
    pub fn selected_lines(&self, selection: Selection) -> Range<usize> {
        let range = selection.range();
        let first = self.line_of(range.start);
        let mut last = self.line_of(range.end);
        if last > first && self.line_range(last).start == range.end {
            last -= 1;
        }
        first..last + 1
    }

    /// `Tab` over several lines and `Shift+Tab`: adds or removes one indentation unit at the start
    /// of each selected line. Returns the new selection, which covers the same lines.
    pub fn indent_lines(&mut self, selection: Selection, outdent: bool) -> Selection {
        let lines = self.selected_lines(selection);
        let unit = self.indent_unit();
        let start = self.line_range(lines.start).start;
        let end = self.line_range(lines.end - 1).end;
        let mut changed = String::with_capacity(end - start + lines.len() * unit.len());
        for (index, line) in lines.clone().enumerate() {
            if index > 0 {
                changed.push('\n');
            }
            let text = self.line(line);
            if outdent {
                changed.push_str(strip_indent(text, unit));
            } else if !text.is_empty() {
                // Empty lines stay empty: no trailing whitespace.
                changed.push_str(unit);
                changed.push_str(text);
            }
        }
        if changed == self.text[start..end] {
            return selection;
        }
        self.replace(start..end, &changed, selection, EditKind::Other);
        let new_end = start + changed.len();
        if selection.is_empty() && lines.len() == 1 {
            // A single line keeps the caret on the same character.
            let delta = changed.len() as isize - (end - start) as isize;
            let head =
                (selection.head as isize + delta).clamp(start as isize, new_end as isize) as usize;
            return Selection::caret(self.floor_char(head));
        }
        Selection {
            anchor: start,
            head: new_end,
        }
    }

    /// Previous character boundary that is a grapheme boundary.
    pub fn previous_grapheme(&self, offset: usize) -> usize {
        let line = self.line_of(offset);
        let start = self.line_range(line).start;
        if offset == start {
            return offset.saturating_sub(1);
        }
        self.text[start..offset]
            .grapheme_indices(true)
            .next_back()
            .map_or(start, |(index, _)| start + index)
    }

    pub fn next_grapheme(&self, offset: usize) -> usize {
        let range = self.line_range(self.line_of(offset));
        if offset == range.end {
            return (offset + 1).min(self.text.len());
        }
        self.text[offset..range.end]
            .grapheme_indices(true)
            .nth(1)
            .map_or(range.end, |(index, _)| offset + index)
    }

    /// Start of the word before `offset` (`Ctrl+←`): skips whitespace and then a run of word
    /// characters or of punctuation.
    pub fn previous_word(&self, offset: usize) -> usize {
        let mut chars = self.text[..offset].char_indices().rev().peekable();
        let mut start = offset;
        while let Some(&(index, c)) = chars.peek() {
            if !c.is_whitespace() || (c == '\n' && start != offset) {
                break;
            }
            start = index;
            chars.next();
            if c == '\n' {
                return start;
            }
        }
        let Some(&(_, first)) = chars.peek() else {
            return start;
        };
        let class = char_class(first);
        while let Some(&(index, c)) = chars.peek() {
            if char_class(c) != class {
                break;
            }
            start = index;
            chars.next();
        }
        start
    }

    /// End of the word after `offset` (`Ctrl+→`).
    pub fn next_word(&self, offset: usize) -> usize {
        let mut chars = self.text[offset..].char_indices().peekable();
        let mut end = offset;
        while let Some(&(index, c)) = chars.peek() {
            if !c.is_whitespace() || (c == '\n' && end != offset) {
                break;
            }
            end = offset + index + c.len_utf8();
            chars.next();
            if c == '\n' {
                return end;
            }
        }
        let Some(&(_, first)) = chars.peek() else {
            return end;
        };
        let class = char_class(first);
        while let Some(&(index, c)) = chars.peek() {
            if char_class(c) != class {
                break;
            }
            end = offset + index + c.len_utf8();
            chars.next();
        }
        end
    }

    /// Word around `offset`, for a double click. Whitespace or punctuation select their own run.
    pub fn word_at(&self, offset: usize) -> Range<usize> {
        let range = self.line_range(self.line_of(offset));
        let line = &self.text[range.clone()];
        let at = offset - range.start;
        let Some(c) = line[at..]
            .chars()
            .next()
            .or_else(|| line[..at].chars().next_back())
        else {
            return offset..offset;
        };
        let class = char_class(c);
        let start = line[..at]
            .char_indices()
            .rev()
            .take_while(|&(_, c)| char_class(c) == class)
            .last()
            .map_or(at, |(index, _)| index);
        let end = line[at..]
            .char_indices()
            .take_while(|&(_, c)| char_class(c) == class)
            .last()
            .map_or(at, |(index, c)| at + index + c.len_utf8());
        range.start + start..range.start + end
    }

    /// `Home`: the first non-blank character of the line, or column 0 if already there.
    pub fn smart_home(&self, offset: usize) -> usize {
        let range = self.line_range(self.line_of(offset));
        let line = &self.text[range.clone()];
        let first = range.start + (line.len() - line.trim_start_matches([' ', '\t']).len());
        if offset == first { range.start } else { first }
    }

    /// Largest character boundary not after `offset`.
    pub fn floor_char(&self, mut offset: usize) -> usize {
        offset = offset.min(self.text.len());
        while !self.text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    }

    /// Range of whole lines covering `lines`, including the final `\n` if there is one.
    pub fn full_lines(&self, lines: Range<usize>) -> Range<usize> {
        let start = self.line_range(lines.start).start;
        let end = self
            .line_starts
            .get(lines.end)
            .copied()
            .unwrap_or(self.text.len());
        start..end
    }

    /// Every match of `pattern` (smartcase, within a line), up to `limit`.
    pub fn find_all(&self, pattern: &str, limit: usize) -> Vec<Range<usize>> {
        let mut found = Vec::new();
        if pattern.is_empty() || pattern.contains('\n') {
            return found;
        }
        for line in 0..self.line_count() {
            let start = self.line_starts[line];
            for range in crate::search::match_ranges(self.line(line), pattern) {
                found.push(start + range.start..start + range.end);
                if found.len() >= limit {
                    return found;
                }
            }
        }
        found
    }
}

/// Words, punctuation and whitespace move and select as separate runs.
#[derive(PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Punctuation,
}

fn char_class(c: char) -> CharClass {
    if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else if c.is_whitespace() {
        CharClass::Space
    } else {
        CharClass::Punctuation
    }
}

fn strip_indent<'a>(line: &'a str, unit: &str) -> &'a str {
    if let Some(rest) = line.strip_prefix('\t') {
        return rest;
    }
    let spaces = line.len() - line.trim_start_matches(' ').len();
    let width = if unit == "\t" { TAB_WIDTH } else { unit.len() };
    &line[spaces.min(width)..]
}

fn advance(column: usize, c: char) -> usize {
    if c == '\t' {
        (column / TAB_WIDTH + 1) * TAB_WIDTH
    } else {
        column + 1
    }
}

/// Columns `text` takes on screen, with tabs expanded.
pub fn display_column(text: &str) -> usize {
    text.chars().fold(0, advance)
}

/// `line` with tabs replaced by spaces up to the next tab stop, and where each offset of `line`
/// lands in it.
pub fn expand_tabs(line: &str) -> (String, Vec<(usize, usize)>) {
    if !line.contains('\t') {
        return (line.to_owned(), Vec::new());
    }
    let mut out = String::with_capacity(line.len() + 8);
    let mut map = Vec::new();
    let mut column = 0;
    for (index, c) in line.char_indices() {
        if c == '\t' {
            map.push((index, out.len()));
            let next = advance(column, c);
            out.extend(std::iter::repeat_n(' ', next - column));
            column = next;
            map.push((index + 1, out.len()));
        } else {
            out.push(c);
            column += 1;
        }
    }
    (out, map)
}

/// Offset in the expanded line for an offset of the original line, given the map of
/// `expand_tabs` (empty if the line has no tabs).
pub fn to_display(map: &[(usize, usize)], offset: usize) -> usize {
    match map.binary_search_by_key(&offset, |&(original, _)| original) {
        Ok(index) => map[index].1,
        Err(0) => offset,
        Err(index) => {
            let (original, display) = map[index - 1];
            display + offset - original
        }
    }
}

/// Inverse of `to_display`. An offset inside the spaces of a tab goes to the nearer side.
pub fn from_display(map: &[(usize, usize)], display: usize) -> usize {
    let mut previous = (0, 0);
    for (index, &(original, shown)) in map.iter().enumerate() {
        if shown > display {
            // Within a tab: `index` is the end of the tab if the previous entry is its start.
            let in_tab = index % 2 == 1;
            if in_tab {
                let (start_original, start_shown) = map[index - 1];
                return if display - start_shown < shown - display {
                    start_original
                } else {
                    original
                };
            }
            return previous.0 + display - previous.1;
        }
        previous = (original, shown);
    }
    previous.0 + display - previous.1
}

/// A file read for the editor.
pub struct Loaded {
    pub text: String,
    pub format: Format,
    pub modified: Option<SystemTime>,
}

/// What the editor keeps to write the file back as it was.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Format {
    pub crlf: bool,
    pub bom: bool,
}

/// Why a file is not opened in the editor.
#[derive(Debug)]
pub enum NotText {
    TooLarge,
    Binary,
    Io(io::Error),
}

/// Reads `path` if it is text: at most `MAX_SIZE`, no NUL bytes and valid UTF-8. Line breaks
/// become `\n`; `format` remembers `\r\n` and the byte order mark.
pub fn load(path: &Path) -> Result<Loaded, NotText> {
    let meta = fs::metadata(path).map_err(NotText::Io)?;
    if meta.len() > MAX_SIZE {
        return Err(NotText::TooLarge);
    }
    let bytes = fs::read(path).map_err(NotText::Io)?;
    if bytes.contains(&0) {
        return Err(NotText::Binary);
    }
    let mut text = String::from_utf8(bytes).map_err(|_| NotText::Binary)?;
    let bom = text.starts_with(UTF8_BOM);
    if bom {
        text.drain(..UTF8_BOM.len());
    }
    let crlf = text.contains("\r\n");
    if crlf {
        text = text.replace("\r\n", "\n");
    }
    Ok(Loaded {
        text,
        format: Format { crlf, bom },
        modified: meta.modified().ok(),
    })
}

/// Last modification time of `path`, to notice changes made by others.
pub fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

/// Writes `text` to `path` with `format`, atomically: to a temporary file in the same folder with
/// the same permissions, then renamed over it. A symbolic link stays a link: its target is
/// written. Returns the new modification time.
pub fn save(path: &Path, text: &str, format: Format) -> io::Result<Option<SystemTime>> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent folder"))?;
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let permissions = fs::metadata(&target).ok().map(|meta| meta.permissions());

    let mut contents = String::with_capacity(text.len() + 3);
    if format.bom {
        contents.push_str(UTF8_BOM);
    }
    if format.crlf {
        contents.push_str(&text.replace('\n', "\r\n"));
    } else {
        contents.push_str(text);
    }

    let temp = temp_path(dir, name.to_string_lossy().as_ref());
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(contents.as_bytes())?;
        if let Some(permissions) = &permissions {
            file.set_permissions(fs::Permissions::from_mode(permissions.mode()))?;
        }
        file.sync_all()?;
        fs::rename(&temp, &target)
    })();
    if written.is_err() {
        fs::remove_file(&temp).ok();
    }
    written?;
    Ok(modified(&target))
}

fn temp_path(dir: &Path, name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos());
    dir.join(format!(".{name}.exporer-{}-{nanos}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    fn caret(offset: usize) -> Selection {
        Selection::caret(offset)
    }

    #[test]
    fn lines_and_points() {
        let buffer = Buffer::new("ab\n\ncd".into());
        assert_eq!(buffer.line_count(), 3);
        assert_eq!(buffer.line(0), "ab");
        assert_eq!(buffer.line(1), "");
        assert_eq!(buffer.line(2), "cd");
        assert_eq!(buffer.point(0), (0, 0));
        assert_eq!(buffer.point(2), (0, 2));
        assert_eq!(buffer.point(3), (1, 0));
        assert_eq!(buffer.point(6), (2, 2));
        let trailing = Buffer::new("a\n".into());
        assert_eq!(trailing.line_count(), 2);
        assert_eq!(trailing.line(1), "");
    }

    #[test]
    fn columns_with_tabs() {
        let buffer = Buffer::new("\tab\na\tb".into());
        assert_eq!(buffer.display_column(1), 4);
        assert_eq!(buffer.display_column(3), 6);
        assert_eq!(buffer.offset_at_column(0, 5), 2);
        assert_eq!(buffer.offset_at_column(0, 1), 0);
        assert_eq!(buffer.offset_at_column(0, 3), 1);
        assert_eq!(buffer.offset_at_column(1, 4), 6);
        assert_eq!(buffer.offset_at_column(1, 99), 7);
    }

    #[test]
    fn tab_expansion_maps_offsets() {
        let (shown, map) = expand_tabs("a\tb");
        assert_eq!(shown, "a   b");
        assert_eq!(to_display(&map, 0), 0);
        assert_eq!(to_display(&map, 1), 1);
        assert_eq!(to_display(&map, 2), 4);
        assert_eq!(to_display(&map, 3), 5);
        assert_eq!(from_display(&map, 1), 1);
        assert_eq!(from_display(&map, 2), 1);
        assert_eq!(from_display(&map, 3), 2);
        assert_eq!(from_display(&map, 4), 2);
        assert_eq!(from_display(&map, 5), 3);
        let (plain, map) = expand_tabs("ñu");
        assert_eq!(plain, "ñu");
        assert_eq!(to_display(&map, 2), 2);
        assert_eq!(from_display(&map, 2), 2);
    }

    #[test]
    fn typing_joins_one_undo_group_per_word() {
        let mut buffer = Buffer::new(String::new());
        let mut at = 0;
        for c in ["h", "i", " ", "y", "o"] {
            at = buffer.type_text(caret(at), c);
        }
        assert_eq!(buffer.text(), "hi yo");
        assert_eq!(buffer.undo(), Some(caret(2)));
        assert_eq!(buffer.text(), "hi");
        assert_eq!(buffer.undo(), Some(caret(0)));
        assert_eq!(buffer.text(), "");
        assert_eq!(buffer.redo(), Some(caret(2)));
        assert_eq!(buffer.redo(), Some(caret(5)));
        assert_eq!(buffer.text(), "hi yo");
        assert_eq!(buffer.redo(), None);
    }

    #[test]
    fn a_break_or_a_jump_starts_a_new_group() {
        let mut buffer = Buffer::new("xy".into());
        buffer.type_text(caret(0), "a");
        buffer.type_text(caret(3), "b");
        assert_eq!(buffer.text(), "axyb");
        buffer.undo();
        assert_eq!(buffer.text(), "axy");
        let at = buffer.type_text(caret(1), "c");
        buffer.break_undo_group();
        buffer.type_text(caret(at), "d");
        buffer.undo();
        assert_eq!(buffer.text(), "acxy");
    }

    #[test]
    fn backspaces_join_and_new_edits_clear_redo() {
        let mut buffer = Buffer::new("abcd".into());
        let mut at = 4;
        for _ in 0..3 {
            let previous = buffer.previous_grapheme(at);
            at = buffer.delete(caret(at), previous..at);
        }
        assert_eq!(buffer.text(), "a");
        assert_eq!(buffer.undo(), Some(caret(4)));
        assert_eq!(buffer.text(), "abcd");
        buffer.undo();
        buffer.redo();
        buffer.type_text(caret(0), "z");
        assert_eq!(buffer.redo(), None);
    }

    #[test]
    fn newline_keeps_indentation() {
        let mut buffer = Buffer::new("    let a;".into());
        let at = buffer.newline(caret(10));
        assert_eq!(buffer.text(), "    let a;\n    ");
        assert_eq!(at, 15);
        let mut buffer = Buffer::new("\tx".into());
        buffer.newline(caret(0));
        assert_eq!(buffer.text(), "\n\tx");
    }

    #[test]
    fn indent_and_outdent_lines() {
        let mut buffer = Buffer::new("a\n\nb\nc".into());
        let selection = Selection { anchor: 0, head: 5 };
        let indented = buffer.indent_lines(selection, false);
        assert_eq!(buffer.text(), "    a\n\n    b\nc");
        assert_eq!(
            indented,
            Selection {
                anchor: 0,
                head: 12
            }
        );
        buffer.indent_lines(indented, true);
        assert_eq!(buffer.text(), "a\n\nb\nc");
        let mut tabs = Buffer::new("\tx\ny".into());
        tabs.indent_lines(Selection { anchor: 0, head: 4 }, false);
        assert_eq!(tabs.text(), "\t\tx\n\ty");
        let mut single = Buffer::new("  ab".into());
        assert_eq!(single.indent_lines(caret(3), true), caret(1));
        assert_eq!(single.text(), "ab");
    }

    #[test]
    fn selected_lines_skip_a_final_line_start() {
        let buffer = Buffer::new("a\nb\nc".into());
        assert_eq!(
            buffer.selected_lines(Selection { anchor: 0, head: 2 }),
            0..1
        );
        assert_eq!(
            buffer.selected_lines(Selection { anchor: 0, head: 3 }),
            0..2
        );
        assert_eq!(buffer.selected_lines(caret(4)), 2..3);
    }

    #[test]
    fn words() {
        let buffer = Buffer::new("foo.bar  baz\nqux".into());
        assert_eq!(buffer.next_word(0), 3);
        assert_eq!(buffer.next_word(3), 4);
        assert_eq!(buffer.next_word(7), 12);
        assert_eq!(buffer.next_word(12), 13);
        assert_eq!(buffer.previous_word(12), 9);
        assert_eq!(buffer.previous_word(9), 4);
        assert_eq!(buffer.previous_word(13), 12);
        assert_eq!(buffer.word_at(5), 4..7);
        assert_eq!(buffer.word_at(7), 7..9);
        assert_eq!(buffer.word_at(12), 9..12);
    }

    #[test]
    fn graphemes_and_home() {
        let buffer = Buffer::new("  añ\nb".into());
        assert_eq!(buffer.next_grapheme(3), 5);
        assert_eq!(buffer.previous_grapheme(5), 3);
        assert_eq!(buffer.next_grapheme(5), 6);
        assert_eq!(buffer.previous_grapheme(6), 5);
        assert_eq!(buffer.smart_home(4), 2);
        assert_eq!(buffer.smart_home(2), 0);
        assert_eq!(buffer.smart_home(0), 2);
    }

    #[test]
    fn find_is_smartcase_and_per_line() {
        let buffer = Buffer::new("Foo foo\nFOO".into());
        assert_eq!(buffer.find_all("foo", 100), vec![0..3, 4..7, 8..11]);
        assert_eq!(buffer.find_all("Foo", 100), vec![0..3]);
        assert_eq!(buffer.find_all("foo", 2).len(), 2);
        assert!(buffer.find_all("", 100).is_empty());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("exporer-buffer-{name}-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_and_save_keep_the_format() {
        let dir = scratch("format");
        let path = dir.join("a.txt");
        fs::write(&path, "\u{feff}one\r\ntwo\r\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.text, "one\ntwo\n");
        assert_eq!(
            loaded.format,
            Format {
                crlf: true,
                bom: true
            }
        );
        save(&path, "uno\ndos\n", loaded.format).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            "\u{feff}uno\r\ndos\r\n".as_bytes()
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_writes_through_links() {
        let dir = scratch("link");
        let target = dir.join("target.txt");
        let link = dir.join("link.txt");
        fs::write(&target, "old").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        save(&link, "new", Format::default()).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn binary_and_large_files_are_not_text() {
        let dir = scratch("binary");
        let binary = dir.join("b.bin");
        fs::write(&binary, [0x89, b'P', b'N', b'G', 0, 1]).unwrap();
        assert!(matches!(load(&binary), Err(NotText::Binary)));
        let latin1 = dir.join("l.txt");
        fs::write(&latin1, [b'a', 0xF1, b'b']).unwrap();
        assert!(matches!(load(&latin1), Err(NotText::Binary)));
        let empty = dir.join("e.txt");
        fs::write(&empty, "").unwrap();
        assert_eq!(load(&empty).unwrap().text, "");
        let large = dir.join("big.txt");
        let file = fs::File::create(&large).unwrap();
        file.set_len(MAX_SIZE + 1).unwrap();
        assert!(matches!(load(&large), Err(NotText::TooLarge)));
        fs::remove_dir_all(&dir).ok();
    }
}
