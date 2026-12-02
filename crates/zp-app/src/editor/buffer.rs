//! In-memory text buffer for [`super::Editor`]: line indexing, UTF-8 / UTF-16 offset
//! conversion, tab expansion, smart code indentation, and undo/redo with save-point
//! dirty tracking.

use std::borrow::Cow;
use std::ops::Range;

/// Width of a tab character in columns when rendered.
pub const TAB_STOP: usize = 4;

/// Line ending style preserved when writing back to disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    Crlf,
}

/// 0-based `(row, column)` position in [`TextBuffer`], where `column` is a UTF-8 byte
/// offset within `row`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub row: usize,
    pub column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    InsertChar,
    DeleteBack,
    DeleteForward,
    Other,
}

#[derive(Clone, Debug)]
struct UndoEntry {
    offset: usize,
    removed: String,
    inserted: String,
    selection_before: (usize, usize),
    selection_after: (usize, usize),
    kind: EditKind,
    version_before: u64,
    version_after: u64,
}

/// Editable multi-line text document with undo history and line-start index.
pub struct TextBuffer {
    content: String,
    starts: Vec<usize>,
    line_ending: LineEnding,
    trailing_newline: bool,
    empty_had_newline: bool,
    uses_tabs: bool,
    anchor: usize,
    head: usize,
    /// Visual X target preserved across consecutive vertical movements.
    pub preferred_x: Option<f32>,
    /// UTF-8 byte range of active IME composition, if any.
    marked_range: Option<Range<usize>>,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    next_version: u64,
    version: u64,
    saved_version: u64,
    max_display_cols: usize,
    widest_line: usize,
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self::new("")
    }
}

impl TextBuffer {
    /// Builds a buffer from raw file contents, normalizing line endings to `\n` internally
    /// while remembering the file's original line-ending style and trailing newline.
    pub fn new(raw: &str) -> Self {
        let line_ending = if raw.contains("\r\n") {
            LineEnding::Crlf
        } else {
            LineEnding::Lf
        };
        let normalized: Cow<'_, str> = if raw.contains('\r') {
            Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            Cow::Borrowed(raw)
        };
        let (content, trailing_newline, empty_had_newline) = if normalized == "\n" {
            (String::new(), true, true)
        } else if let Some(stripped) = normalized.strip_suffix('\n') {
            (stripped.to_owned(), true, false)
        } else if normalized.is_empty() {
            (String::new(), true, false)
        } else {
            (normalized.into_owned(), false, false)
        };

        let uses_tabs = content
            .lines()
            .take(128)
            .filter(|l| l.starts_with('\t') || l.starts_with("  "))
            .take(16)
            .filter(|l| l.starts_with('\t'))
            .count()
            > 4;

        let mut this = Self {
            content,
            starts: vec![0],
            line_ending,
            trailing_newline,
            empty_had_newline,
            uses_tabs,
            anchor: 0,
            head: 0,
            preferred_x: None,
            marked_range: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            next_version: 1,
            version: 0,
            saved_version: 0,
            max_display_cols: 0,
            widest_line: 0,
        };
        this.rebuild_lines();
        this
    }

    /// Replaces the entire buffer with new saved file text and resets undo/dirty state.
    pub fn reset(&mut self, raw: &str) {
        *self = Self::new(raw);
    }

    /// The normalized UTF-8 buffer content (lines joined by `\n`, without a trailing
    /// terminator newline).
    pub fn as_str(&self) -> &str {
        &self.content
    }

    /// Serializes the buffer with its original line-ending style and trailing-newline
    /// convention, ready to write to disk or feed into [`zp_core::diff::FullDiff`].
    pub fn to_file_string(&self) -> String {
        if self.content.is_empty() && !self.empty_had_newline {
            return String::new();
        }
        let nl = match self.line_ending {
            LineEnding::Lf => "\n",
            LineEnding::Crlf => "\r\n",
        };
        let mut out = if self.line_ending == LineEnding::Crlf {
            self.content.replace('\n', "\r\n")
        } else {
            self.content.clone()
        };
        if self.trailing_newline {
            out.push_str(nl);
        }
        out
    }

    /// Serializes with `\n` line endings (for fast diffing against normalized `before`).
    pub fn to_lf_file_string(&self) -> String {
        if self.content.is_empty() && !self.empty_had_newline {
            return String::new();
        }
        let mut out = self.content.clone();
        if self.trailing_newline {
            out.push('\n');
        }
        out
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn is_dirty(&self) -> bool {
        self.version != self.saved_version
    }

    pub fn mark_saved(&mut self) {
        self.saved_version = self.version;
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    pub fn max_display_cols(&self) -> usize {
        self.max_display_cols
    }

    pub fn widest_line(&self) -> usize {
        self.widest_line
    }

    /// Text of 0-based `row` without its line ending.
    pub fn line(&self, row: usize) -> &str {
        let Some(&start) = self.starts.get(row) else {
            return "";
        };
        let end = self
            .starts
            .get(row + 1)
            .map_or(self.content.len(), |next| next - 1);
        &self.content[start..end]
    }

    /// Byte range of 0-based `row` in [`Self::as_str`] (excluding `\n`).
    pub fn line_range(&self, row: usize) -> Range<usize> {
        let Some(&start) = self.starts.get(row) else {
            return self.content.len()..self.content.len();
        };
        let end = self
            .starts
            .get(row + 1)
            .map_or(self.content.len(), |next| next - 1);
        start..end
    }

    pub fn offset_to_point(&self, offset: usize) -> TextPoint {
        let clamped = self.clamp_char_boundary(offset);
        let row = self
            .starts
            .partition_point(|&start| start <= clamped)
            .saturating_sub(1);
        TextPoint {
            row,
            column: clamped - self.starts[row],
        }
    }

    pub fn point_to_offset(&self, point: TextPoint) -> usize {
        let row = point.row.min(self.starts.len() - 1);
        let range = self.line_range(row);
        let line = &self.content[range.clone()];
        let col = line.floor_char_boundary(point.column.min(line.len()));
        range.start + col
    }

    pub fn cursor(&self) -> usize {
        self.head
    }

    pub fn cursor_point(&self) -> TextPoint {
        self.offset_to_point(self.head)
    }

    #[allow(dead_code)]
    pub fn anchor(&self) -> usize {
        self.anchor
    }

    pub fn selected_range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    pub fn is_selection_reversed(&self) -> bool {
        self.anchor > self.head
    }

    pub fn selected_text(&self) -> Option<&str> {
        let range = self.selected_range();
        (!range.is_empty()).then(|| &self.content[range])
    }

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    pub fn clear_marked_range(&mut self) {
        self.marked_range = None;
    }

    pub fn set_cursor(&mut self, offset: usize, extend: bool) {
        let offset = self.clamp_char_boundary(offset);
        self.head = offset;
        if !extend {
            self.anchor = offset;
        }
        self.preferred_x = None;
    }

    pub fn set_selection(&mut self, anchor: usize, head: usize) {
        self.anchor = self.clamp_char_boundary(anchor);
        self.head = self.clamp_char_boundary(head);
        self.preferred_x = None;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.head = self.content.len();
        self.preferred_x = None;
    }

    fn clamp_char_boundary(&self, offset: usize) -> usize {
        self.content
            .floor_char_boundary(offset.min(self.content.len()))
    }

    fn rebuild_lines(&mut self) {
        self.starts.clear();
        self.starts.push(0);
        for (idx, _) in self.content.match_indices('\n') {
            self.starts.push(idx + 1);
        }
        let mut max_cols = 0usize;
        let mut widest = 0usize;
        for row in 0..self.starts.len() {
            let cols = display_columns(self.line(row));
            if cols > max_cols {
                max_cols = cols;
                widest = row;
            }
        }
        self.max_display_cols = max_cols;
        self.widest_line = widest;
    }

    // ----- core mutation & undo/redo ---------------------------------------------------

    /// Replaces `range` with `new_text` (normalizing `\r`), records undo history, sets the
    /// cursor to the end of the inserted text, and returns the earliest affected 0-based
    /// line index.
    pub fn edit(&mut self, range: Range<usize>, new_text: &str) -> usize {
        let kind = classify_edit(&range, new_text, self.marked_range.is_some());
        self.apply_edit(range, new_text, kind)
    }

    fn apply_edit(&mut self, range: Range<usize>, raw_new: &str, kind: EditKind) -> usize {
        let start = self.clamp_char_boundary(range.start);
        let end = self.clamp_char_boundary(range.end.max(start));
        let new_text: Cow<'_, str> = if raw_new.contains('\r') {
            Cow::Owned(raw_new.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            Cow::Borrowed(raw_new)
        };

        let affected_line = self.offset_to_point(start).row;
        if start == end && new_text.is_empty() {
            return affected_line;
        }

        let selection_before = (self.anchor, self.head);
        let removed = self.content[start..end].to_owned();
        self.content.replace_range(start..end, &new_text);
        if !self.content.is_empty() {
            self.empty_had_newline = false;
        }
        self.rebuild_lines();

        let new_cursor = start + new_text.len();
        self.anchor = new_cursor;
        self.head = new_cursor;
        self.preferred_x = None;
        self.marked_range = None;

        let version_before = self.version;
        let version_after = self.next_version;
        self.next_version += 1;
        self.version = version_after;
        self.redo_stack.clear();

        let can_coalesce = version_before != self.saved_version
            && match (self.undo_stack.last(), kind) {
                (Some(prev), EditKind::InsertChar) if prev.kind == EditKind::InsertChar => {
                    prev.removed.is_empty()
                        && removed.is_empty()
                        && start == prev.offset + prev.inserted.len()
                }
                (Some(prev), EditKind::DeleteBack) if prev.kind == EditKind::DeleteBack => {
                    prev.inserted.is_empty() && new_text.is_empty() && end == prev.offset
                }
                (Some(prev), EditKind::DeleteForward) if prev.kind == EditKind::DeleteForward => {
                    prev.inserted.is_empty() && new_text.is_empty() && start == prev.offset
                }
                _ => false,
            };

        if can_coalesce && let Some(prev) = self.undo_stack.last_mut() {
            match kind {
                EditKind::InsertChar => prev.inserted.push_str(&new_text),
                EditKind::DeleteBack => {
                    prev.offset = start;
                    prev.removed.insert_str(0, &removed);
                }
                EditKind::DeleteForward => prev.removed.push_str(&removed),
                EditKind::Other => {}
            }
            prev.selection_after = (self.anchor, self.head);
            prev.version_after = version_after;
        } else {
            self.undo_stack.push(UndoEntry {
                offset: start,
                removed,
                inserted: new_text.into_owned(),
                selection_before,
                selection_after: (self.anchor, self.head),
                kind,
                version_before,
                version_after,
            });
        }

        affected_line
    }

    pub fn undo(&mut self) -> Option<usize> {
        let entry = self.undo_stack.pop()?;
        let affected_line = self.offset_to_point(entry.offset).row;
        self.content.replace_range(
            entry.offset..entry.offset + entry.inserted.len(),
            &entry.removed,
        );
        self.rebuild_lines();
        self.anchor = self.clamp_char_boundary(entry.selection_before.0);
        self.head = self.clamp_char_boundary(entry.selection_before.1);
        self.preferred_x = None;
        self.marked_range = None;
        self.version = entry.version_before;
        self.redo_stack.push(entry);
        Some(affected_line)
    }

    pub fn redo(&mut self) -> Option<usize> {
        let entry = self.redo_stack.pop()?;
        let affected_line = self.offset_to_point(entry.offset).row;
        self.content.replace_range(
            entry.offset..entry.offset + entry.removed.len(),
            &entry.inserted,
        );
        self.rebuild_lines();
        self.anchor = self.clamp_char_boundary(entry.selection_after.0);
        self.head = self.clamp_char_boundary(entry.selection_after.1);
        self.preferred_x = None;
        self.marked_range = None;
        self.version = entry.version_after;
        self.undo_stack.push(entry);
        Some(affected_line)
    }

    // ----- high-level editing & navigation ---------------------------------------------

    pub fn insert_newline(&mut self) -> usize {
        let sel = self.selected_range();
        if self.content.is_empty() && !self.empty_had_newline {
            // Pressing Enter on an empty 1-line buffer creates line 1 + line 2.
            return self.apply_edit(0..0, "\n", EditKind::Other);
        }
        let point = self.offset_to_point(sel.start);
        let line = self.line(point.row);
        let prefix = &line[..point.column.min(line.len())];
        let indent_len = prefix
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        let mut inserted = String::with_capacity(1 + indent_len);
        inserted.push('\n');
        inserted.push_str(&prefix[..indent_len]);
        self.apply_edit(sel, &inserted, EditKind::Other)
    }

    pub fn indent(&mut self) -> usize {
        let sel = self.selected_range();
        let start_pt = self.offset_to_point(sel.start);
        let end_pt = self.offset_to_point(sel.end);
        let multi_line = !sel.is_empty() && start_pt.row < end_pt.row;

        if !multi_line {
            let unit: Cow<'static, str> = if self.uses_tabs {
                Cow::Borrowed("\t")
            } else {
                let line = self.line(start_pt.row);
                let vis = display_columns(&line[..start_pt.column]);
                let spaces = TAB_STOP - (vis % TAB_STOP);
                Cow::Owned(" ".repeat(spaces))
            };
            return self.apply_edit(sel, &unit, EditKind::Other);
        }

        let last_row = if end_pt.column == 0 && end_pt.row > start_pt.row {
            end_pt.row - 1
        } else {
            end_pt.row
        };
        let unit = if self.uses_tabs { "\t" } else { "    " };
        let block_start = self.starts[start_pt.row];
        let block_end = self.line_range(last_row).end;
        let mut replacement = String::new();
        for row in start_pt.row..=last_row {
            if row > start_pt.row {
                replacement.push('\n');
            }
            replacement.push_str(unit);
            replacement.push_str(self.line(row));
        }
        let was_reversed = self.anchor > self.head;
        let line = self.apply_edit(block_start..block_end, &replacement, EditKind::Other);
        let new_end = block_start + replacement.len();
        if was_reversed {
            self.set_selection(new_end, block_start);
        } else {
            self.set_selection(block_start, new_end);
        }
        if let Some(last) = self.undo_stack.last_mut() {
            last.selection_after = (self.anchor, self.head);
        }
        line
    }

    pub fn outdent(&mut self) -> usize {
        let sel = self.selected_range();
        let start_pt = self.offset_to_point(sel.start);
        let end_pt = self.offset_to_point(sel.end);
        let last_row = if !sel.is_empty() && end_pt.column == 0 && end_pt.row > start_pt.row {
            end_pt.row - 1
        } else {
            end_pt.row
        };

        let block_start = self.starts[start_pt.row];
        let block_end = self.line_range(last_row).end;
        let mut replacement = String::new();
        let mut removed_first = 0usize;
        let mut removed_total = 0usize;

        for row in start_pt.row..=last_row {
            if row > start_pt.row {
                replacement.push('\n');
            }
            let line = self.line(row);
            let strip = if line.starts_with('\t') {
                1
            } else {
                line.bytes()
                    .take(TAB_STOP)
                    .take_while(|b| *b == b' ')
                    .count()
            };
            if row == start_pt.row {
                removed_first = strip;
            }
            removed_total += strip;
            replacement.push_str(&line[strip..]);
        }

        if removed_total == 0 {
            return start_pt.row;
        }

        let old_sel = (self.anchor, self.head);
        let single_cursor = sel.is_empty();
        let affected = self.apply_edit(block_start..block_end, &replacement, EditKind::Other);
        if single_cursor {
            let new_col = start_pt.column.saturating_sub(removed_first);
            let off = self.point_to_offset(TextPoint {
                row: start_pt.row,
                column: new_col,
            });
            self.set_selection(off, off);
        } else {
            let new_start = sel.start.saturating_sub(removed_first).max(block_start);
            let new_end = (block_start + replacement.len())
                .min(sel.end.saturating_sub(removed_total))
                .max(new_start);
            if old_sel.0 > old_sel.1 {
                self.set_selection(new_end, new_start);
            } else {
                self.set_selection(new_start, new_end);
            }
        }
        if let Some(last) = self.undo_stack.last_mut() {
            last.selection_after = (self.anchor, self.head);
        }
        affected
    }

    pub fn delete_backward(&mut self) -> usize {
        let sel = self.selected_range();
        if !sel.is_empty() {
            return self.apply_edit(sel, "", EditKind::Other);
        }
        if self.head == 0 {
            return 0;
        }
        let prev = self.prev_char_offset(self.head);
        self.apply_edit(prev..self.head, "", EditKind::DeleteBack)
    }

    pub fn delete_forward(&mut self) -> usize {
        let sel = self.selected_range();
        if !sel.is_empty() {
            return self.apply_edit(sel, "", EditKind::Other);
        }
        if self.head >= self.content.len() {
            return self.line_count() - 1;
        }
        let next = self.next_char_offset(self.head);
        self.apply_edit(self.head..next, "", EditKind::DeleteForward)
    }

    pub fn delete_word_backward(&mut self) -> usize {
        let sel = self.selected_range();
        if !sel.is_empty() {
            return self.apply_edit(sel, "", EditKind::Other);
        }
        let prev = self.prev_word_offset(self.head);
        self.apply_edit(prev..self.head, "", EditKind::Other)
    }

    pub fn delete_word_forward(&mut self) -> usize {
        let sel = self.selected_range();
        if !sel.is_empty() {
            return self.apply_edit(sel, "", EditKind::Other);
        }
        let next = self.next_word_offset(self.head);
        self.apply_edit(self.head..next, "", EditKind::Other)
    }

    pub fn delete_to_line_start(&mut self) -> usize {
        let sel = self.selected_range();
        if !sel.is_empty() {
            return self.apply_edit(sel, "", EditKind::Other);
        }
        let pt = self.offset_to_point(self.head);
        let line_start = self.starts[pt.row];
        if self.head == line_start && line_start > 0 {
            self.apply_edit(line_start - 1..self.head, "", EditKind::Other)
        } else {
            self.apply_edit(line_start..self.head, "", EditKind::Other)
        }
    }

    pub fn delete_to_line_end(&mut self) -> usize {
        let sel = self.selected_range();
        if !sel.is_empty() {
            return self.apply_edit(sel, "", EditKind::Other);
        }
        let pt = self.offset_to_point(self.head);
        let line_end = self.line_range(pt.row).end;
        if self.head == line_end && line_end < self.content.len() {
            self.apply_edit(self.head..line_end + 1, "", EditKind::Other)
        } else {
            self.apply_edit(self.head..line_end, "", EditKind::Other)
        }
    }

    pub fn move_left(&mut self, extend: bool) {
        let sel = self.selected_range();
        if !extend && !sel.is_empty() {
            self.set_cursor(sel.start, false);
            return;
        }
        let prev = self.prev_char_offset(self.head);
        self.set_cursor(prev, extend);
    }

    pub fn move_right(&mut self, extend: bool) {
        let sel = self.selected_range();
        if !extend && !sel.is_empty() {
            self.set_cursor(sel.end, false);
            return;
        }
        let next = self.next_char_offset(self.head);
        self.set_cursor(next, extend);
    }

    pub fn move_word_left(&mut self, extend: bool) {
        let target = self.prev_word_offset(self.head);
        self.set_cursor(target, extend);
    }

    pub fn move_word_right(&mut self, extend: bool) {
        let target = self.next_word_offset(self.head);
        self.set_cursor(target, extend);
    }

    /// Smart Home: jumps to first non-whitespace char on the line, or column 0 if already
    /// there.
    pub fn move_line_start(&mut self, extend: bool) {
        let pt = self.offset_to_point(self.head);
        let line = self.line(pt.row);
        let indent = line
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        let target_col = if pt.column == indent { 0 } else { indent };
        let target = self.starts[pt.row] + target_col;
        self.set_cursor(target, extend);
    }

    pub fn move_line_end(&mut self, extend: bool) {
        let pt = self.offset_to_point(self.head);
        let target = self.line_range(pt.row).end;
        self.set_cursor(target, extend);
    }

    pub fn prev_char_offset(&self, offset: usize) -> usize {
        let offset = self.clamp_char_boundary(offset);
        self.content[..offset]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    pub fn next_char_offset(&self, offset: usize) -> usize {
        let offset = self.clamp_char_boundary(offset);
        let mut chars = self.content[offset..].chars();
        match chars.next() {
            Some(c) => offset + c.len_utf8(),
            None => self.content.len(),
        }
    }

    pub fn prev_word_offset(&self, offset: usize) -> usize {
        let offset = self.clamp_char_boundary(offset);
        if offset == 0 {
            return 0;
        }
        let mut iter = self.content[..offset].char_indices().rev().peekable();
        // Skip whitespace (stopping at a newline boundary if we started before it).
        while let Some(&(_, c)) = iter.peek() {
            if c == '\n' {
                if offset == self.starts[self.offset_to_point(offset).row] {
                    return offset - 1;
                }
                break;
            }
            if c.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        let Some((mut boundary, first)) = iter.next() else {
            return 0;
        };
        let group = char_group(first);
        while let Some(&(idx, c)) = iter.peek() {
            if c != '\n' && char_group(c) == group {
                boundary = idx;
                iter.next();
            } else {
                break;
            }
        }
        boundary
    }

    pub fn next_word_offset(&self, offset: usize) -> usize {
        let offset = self.clamp_char_boundary(offset);
        if offset >= self.content.len() {
            return self.content.len();
        }
        let mut iter = self.content[offset..].char_indices().peekable();
        if let Some(&(_, '\n')) = iter.peek() {
            return offset + 1;
        }
        while let Some(&(_, c)) = iter.peek() {
            if c != '\n' && c.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        let Some(&(_, first)) = iter.peek() else {
            return self.content.len();
        };
        if first == '\n' {
            return offset + iter.next().map_or(0, |(i, _)| i);
        }
        let group = char_group(first);
        let mut end = self.content.len();
        for (rel, c) in iter {
            if c == '\n' || char_group(c) != group {
                end = offset + rel;
                break;
            }
        }
        end
    }

    /// Word range containing `offset` (for double-click selection).
    pub fn word_range_at(&self, offset: usize) -> Range<usize> {
        let offset = self.clamp_char_boundary(offset);
        let pt = self.offset_to_point(offset);
        let line_range = self.line_range(pt.row);
        let line = &self.content[line_range.clone()];
        if line.is_empty() {
            return line_range;
        }
        let local = (offset - line_range.start).min(line.len());
        let focus = if local < line.len() {
            line[local..].chars().next().unwrap()
        } else {
            line.chars().next_back().unwrap()
        };
        let group = char_group(focus);
        let start_local = line[..local]
            .char_indices()
            .rev()
            .take_while(|&(_, c)| char_group(c) == group)
            .last()
            .map_or(local, |(idx, _)| idx);
        let end_local = line[local..]
            .char_indices()
            .find(|&(_, c)| char_group(c) != group)
            .map_or(line.len(), |(idx, _)| local + idx);
        line_range.start + start_local..line_range.start + end_local
    }

    /// Full line range for triple-click selection (includes trailing `\n` when not on the
    /// last line).
    pub fn full_line_range(&self, row: usize) -> Range<usize> {
        let range = self.line_range(row);
        if range.end < self.content.len() {
            range.start..range.end + 1
        } else {
            range
        }
    }

    // ----- UTF-16 <-> UTF-8 & IME helpers ----------------------------------------------

    pub fn utf8_to_utf16(&self, utf8_offset: usize) -> usize {
        let clamped = self.clamp_char_boundary(utf8_offset);
        self.content[..clamped].encode_utf16().count()
    }

    pub fn utf16_to_utf8(&self, utf16_offset: usize) -> usize {
        let mut count16 = 0usize;
        for (idx, ch) in self.content.char_indices() {
            if count16 >= utf16_offset {
                return idx;
            }
            count16 += ch.len_utf16();
        }
        self.content.len()
    }

    pub fn utf8_range_to_utf16(&self, range: Range<usize>) -> Range<usize> {
        self.utf8_to_utf16(range.start)..self.utf8_to_utf16(range.end)
    }

    pub fn utf16_range_to_utf8(&self, range: Range<usize>) -> Range<usize> {
        self.utf16_to_utf8(range.start)..self.utf16_to_utf8(range.end)
    }

    pub fn resolve_ime_range(&self, range_utf16: Option<Range<usize>>) -> Range<usize> {
        range_utf16
            .map(|r| self.utf16_range_to_utf8(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range())
    }

    pub fn replace_and_mark(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_utf16: Option<Range<usize>>,
    ) -> usize {
        let range = self.resolve_ime_range(range_utf16);
        let start = range.start;
        let line = self.apply_edit(range, new_text, EditKind::Other);
        let end = start + new_text.len();
        self.marked_range = (!new_text.is_empty()).then_some(start..end);
        if let Some(sel16) = new_selected_utf16 {
            let sub = &self.content[start..end];
            let to_u8 = |u16_off: usize| {
                let mut c16 = 0usize;
                for (i, ch) in sub.char_indices() {
                    if c16 >= u16_off {
                        return start + i;
                    }
                    c16 += ch.len_utf16();
                }
                end
            };
            self.anchor = to_u8(sel16.start);
            self.head = to_u8(sel16.end);
        }
        line
    }
}

fn classify_edit(range: &Range<usize>, new_text: &str, has_marked: bool) -> EditKind {
    if has_marked {
        return EditKind::Other;
    }
    if range.is_empty() && !new_text.is_empty() && !new_text.contains('\n') {
        let mut chars = new_text.chars();
        if chars.next().is_some() && chars.next().is_none() {
            return EditKind::InsertChar;
        }
    }
    EditKind::Other
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharGroup {
    Word,
    Cjk,
    Whitespace,
    Punctuation,
}

fn char_group(c: char) -> CharGroup {
    if c.is_whitespace() {
        CharGroup::Whitespace
    } else if is_cjk(c) {
        CharGroup::Cjk
    } else if c.is_alphanumeric() || c == '_' {
        CharGroup::Word
    } else {
        CharGroup::Punctuation
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFD
    )
}

/// Columns `text` occupies in a monospace font (tabs = 4, CJK/wide/emoji = 2).
pub fn display_columns(text: &str) -> usize {
    text.chars()
        .map(|c| match c as u32 {
            0x09 => TAB_STOP,
            0x1F300..=0x1F64F | 0x1F900..=0x1F9FF => 2,
            _ if is_cjk(c) => 2,
            _ => 1,
        })
        .sum()
}

/// Expands `\t` to 4 spaces for shaping.
pub fn expand_tabs(line: &str) -> Cow<'_, str> {
    if line.contains('\t') {
        Cow::Owned(line.replace('\t', "    "))
    } else {
        Cow::Borrowed(line)
    }
}

/// Maps a UTF-8 byte offset in `line` (with raw `\t`) to its byte offset in
/// [`expand_tabs(line)`].
pub fn buffer_col_to_display(line: &str, buffer_col: usize) -> usize {
    let col = buffer_col.min(line.len());
    if !line.contains('\t') {
        return col;
    }
    let tabs = line[..col].bytes().filter(|&b| b == b'\t').count();
    col + tabs * (TAB_STOP - 1)
}

/// Maps a UTF-8 byte offset in [`expand_tabs(line)`] back to a char-aligned UTF-8 byte
/// offset in `line`.
pub fn display_col_to_buffer(line: &str, display_col: usize) -> usize {
    if !line.contains('\t') {
        return line.floor_char_boundary(display_col.min(line.len()));
    }
    let mut disp = 0usize;
    for (buf_idx, ch) in line.char_indices() {
        let step = if ch == '\t' { TAB_STOP } else { ch.len_utf8() };
        if display_col <= disp {
            return buf_idx;
        }
        if display_col < disp + step {
            return if ch == '\t' && display_col - disp >= TAB_STOP / 2 {
                buf_idx + 1
            } else {
                buf_idx
            };
        }
        disp += step;
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_line_endings_and_trailing_newlines() {
        for sample in ["", "\n", "a\nb\n", "a\nb", "a\n\n", "a\r\nb\r\n"] {
            let buf = TextBuffer::new(sample);
            assert_eq!(buf.to_file_string(), sample, "sample: {sample:?}");
        }
    }

    #[test]
    fn undo_coalescing_breaks_at_save_point_and_tracks_dirty() {
        let mut buf = TextBuffer::new("hello\n");
        assert!(!buf.is_dirty());
        buf.set_cursor(5, false);
        for c in [",", " ", "w"] {
            buf.edit(buf.selected_range(), c);
        }
        assert_eq!(buf.as_str(), "hello, w");
        assert!(buf.is_dirty());

        buf.mark_saved();
        assert!(!buf.is_dirty());

        for c in ["o", "r", "l", "d"] {
            buf.edit(buf.selected_range(), c);
        }
        assert_eq!(buf.as_str(), "hello, world");
        assert!(buf.is_dirty());

        // First undo reverts only edits after the save point, restoring clean status!
        buf.undo();
        assert_eq!(buf.as_str(), "hello, w");
        assert!(!buf.is_dirty());

        // Second undo reverts edits before the save point, becoming dirty again!
        buf.undo();
        assert_eq!(buf.as_str(), "hello");
        assert!(buf.is_dirty());

        buf.redo();
        assert!(!buf.is_dirty());
        buf.redo();
        assert_eq!(buf.to_file_string(), "hello, world\n");
    }

    #[test]
    fn indent_outdent_auto_indent_and_tab_columns() {
        let mut buf = TextBuffer::new("fn main() {\n    let x = 1;\n    let y = 2;\n}\n");
        let start = buf.point_to_offset(TextPoint { row: 1, column: 2 });
        let end = buf.point_to_offset(TextPoint { row: 2, column: 6 });
        buf.set_selection(start, end);
        buf.indent();
        assert_eq!(buf.line(1), "        let x = 1;");
        assert_eq!(buf.line(2), "        let y = 2;");
        buf.outdent();
        assert_eq!(buf.line(1), "    let x = 1;");
        assert_eq!(buf.line(2), "    let y = 2;");

        let eol = buf.line_range(1).end;
        buf.set_cursor(eol, false);
        buf.insert_newline();
        assert_eq!(buf.line(2), "    ");

        let tabbed = "\tlet s = \"你好\";";
        let disp = buffer_col_to_display(tabbed, 1);
        assert_eq!(disp, 4);
        assert_eq!(display_col_to_buffer(tabbed, 1), 0);
        assert_eq!(display_col_to_buffer(tabbed, 3), 1);
        assert_eq!(display_col_to_buffer(tabbed, 4), 1);
    }
}
