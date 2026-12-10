//! Compatibility layer adapting `editable_text` from gpui-ce's Parley text types
//! to official GPUI's `WrappedLine`-based text shaping API.

use std::cmp::Ordering;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Action, App, Bounds, KeyBinding, KeyBindingContextPredicate, Pixels, Point, SharedString, Size,
    TextAlign, Window, WrappedLine, point, px, size,
};
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation;

/// Converts a UTF-8 byte offset in `text` into a UTF-16 code unit offset.
pub fn utf8_to_utf16_offset(text: &str, utf8_offset: usize) -> usize {
    let mut offset = utf8_offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    text[..offset].chars().map(char::len_utf16).sum()
}

/// Converts a UTF-16 code unit offset in `text` into a UTF-8 byte offset.
pub fn utf16_to_utf8_offset(text: &str, utf16_offset: usize) -> usize {
    let mut utf16 = 0;
    for (byte_idx, ch) in text.char_indices() {
        if utf16 >= utf16_offset {
            return byte_idx;
        }
        utf16 += ch.len_utf16();
    }
    text.len()
}

/// Collection of action keystroke bindings that can be materialized for a key context.
#[derive(Default)]
pub struct ActionBindingCollection {
    entries: Vec<(String, Box<dyn Fn() -> Box<dyn Action>>)>,
}

impl ActionBindingCollection {
    pub fn with<A: Action + Default>(mut self, keystrokes: impl Into<String>) -> Self {
        self.entries
            .push((keystrokes.into(), Box::new(|| Box::new(A::default()))));
        self
    }

    pub fn as_keybindings(&self, context: Option<&str>, cx: &App) -> Vec<KeyBinding> {
        let predicate = context.map(|ctx| {
            Rc::new(
                KeyBindingContextPredicate::parse(ctx)
                    .expect("valid key binding context predicate"),
            )
        });
        self.entries
            .iter()
            .map(|(keys, build)| {
                KeyBinding::load(keys, build(), predicate.clone(), false, None, cx)
                    .expect("valid default key binding")
            })
            .collect()
    }
}

/// Unit of text navigation or deletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextBoundary {
    Cluster,
    Word,
    VisualLine,
    HardLine,
    Document,
}

/// Semantic direction for text movement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextDirection {
    Left,
    Right,
    Up,
    Down,
    Start,
    End,
}

impl TextDirection {
    pub fn with_boundary(self, boundary: TextBoundary) -> TextMovement {
        TextMovement {
            direction: self,
            boundary,
        }
    }
}

/// A directional movement paired with a boundary granularity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextMovement {
    pub direction: TextDirection,
    pub boundary: TextBoundary,
}

/// Granularity for pointer-driven group selection (double/triple click).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextSelectionKind {
    Word,
    HardLine,
}

/// Which side of a soft-wrap boundary the caret attaches to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaretAffinity {
    Upstream,
    #[default]
    Downstream,
}

impl From<&str> for CaretAffinity {
    fn from(text: &str) -> Self {
        if text.is_empty() {
            Self::Downstream
        } else {
            Self::Upstream
        }
    }
}

/// A UTF-8 byte index in text paired with soft-wrap affinity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaretPosition {
    pub index: usize,
    pub affinity: CaretAffinity,
}

impl CaretPosition {
    pub fn attached_to_next_cluster(index: usize) -> Self {
        Self {
            index,
            affinity: CaretAffinity::Downstream,
        }
    }

    pub fn attached_to_previous_cluster(index: usize) -> Self {
        Self {
            index,
            affinity: CaretAffinity::Upstream,
        }
    }
}

impl From<(usize, CaretAffinity)> for CaretPosition {
    fn from((index, affinity): (usize, CaretAffinity)) -> Self {
        Self { index, affinity }
    }
}

impl From<usize> for CaretPosition {
    fn from(index: usize) -> Self {
        Self::attached_to_next_cluster(index)
    }
}

/// An anchor + active caret selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaretSelection {
    pub anchor: CaretPosition,
    pub caret: CaretPosition,
}

impl CaretSelection {
    pub fn is_empty(&self) -> bool {
        self.anchor.index == self.caret.index
    }

    pub fn byte_range(&self) -> Range<usize> {
        let start = self.anchor.index.min(self.caret.index);
        let end = self.anchor.index.max(self.caret.index);
        start..end
    }

    pub fn endpoint_ordering(&self) -> Ordering {
        self.anchor.index.cmp(&self.caret.index)
    }

    pub fn with_caret(mut self, caret: CaretPosition) -> Self {
        self.caret = caret;
        self
    }
}

impl From<CaretPosition> for CaretSelection {
    fn from(caret: CaretPosition) -> Self {
        Self {
            anchor: caret,
            caret,
        }
    }
}

impl From<usize> for CaretSelection {
    fn from(index: usize) -> Self {
        CaretPosition::from(index).into()
    }
}

impl From<Range<usize>> for CaretSelection {
    fn from(range: Range<usize>) -> Self {
        Self {
            anchor: CaretPosition::attached_to_next_cluster(range.start),
            caret: CaretPosition::attached_to_previous_cluster(range.end),
        }
    }
}

/// Selection state plus retained horizontal coordinate for vertical arrow navigation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CaretSelectionMovement {
    pub result: CaretSelection,
    pub vertical_navigation_x: Option<Pixels>,
}

impl CaretSelectionMovement {
    pub fn move_or_select_to(&self, caret: CaretPosition, extend: bool) -> Self {
        let result = if extend {
            CaretSelection {
                anchor: self.result.anchor,
                caret,
            }
        } else {
            CaretSelection::from(caret)
        };
        Self {
            result,
            vertical_navigation_x: None,
        }
    }
}

/// Result of moving a single caret position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaretMovementResult {
    pub result: CaretPosition,
}

/// Layout cache key options for `EditableTextElement`.
#[derive(Default, Clone, Copy, PartialEq)]
pub struct TextLayoutOptions {
    pub wrap_width: Option<Pixels>,
    pub line_clamp: Option<usize>,
    pub text_align: TextAlign,
}

/// One visual row inside a shaped multi-line document.
#[derive(Clone, Debug)]
struct VisualLine {
    /// Index into `ShapedText::lines` (hard line index).
    hard_line: usize,
    /// Document-relative UTF-8 byte range covered by this visual line (excluding `\n`).
    doc_range: Range<usize>,
    /// Hard-line-relative UTF-8 byte range covered by this visual line.
    local_range: Range<usize>,
    /// X offset of the start of this visual line in `unwrapped_layout`.
    x_start: Pixels,
    /// X offset of the end of this visual line in `unwrapped_layout`.
    x_end: Pixels,
    /// True if this visual line ends at a soft wrap boundary rather than `\n` or EOF.
    soft_wrapped: bool,
    /// Visual row index (0-based).
    row: usize,
}

/// Multi-line shaped document backed by official GPUI's `WrappedLine`s.
pub struct ShapedText {
    pub text: SharedString,
    lines: SmallVec<[WrappedLine; 1]>,
    visual_lines: Vec<VisualLine>,
    max_width: Pixels,
}

impl ShapedText {
    pub fn new(text: SharedString, lines: SmallVec<[WrappedLine; 1]>) -> Self {
        let mut visual_lines = Vec::new();
        let mut max_width = Pixels::ZERO;
        let mut doc_offset = 0usize;
        let mut row = 0usize;

        for (hard_line, line) in lines.iter().enumerate() {
            let line_len = line.len();
            let boundaries = line.wrap_boundaries();
            let mut local_start = 0usize;
            let mut x_start = Pixels::ZERO;

            for boundary in boundaries {
                let run = &line.unwrapped_layout.runs[boundary.run_ix];
                let glyph = &run.glyphs[boundary.glyph_ix];
                let local_end = glyph.index.clamp(local_start, line_len);
                let x_end = glyph.position.x;
                let width = (x_end - x_start).max(Pixels::ZERO);
                max_width = max_width.max(width);
                visual_lines.push(VisualLine {
                    hard_line,
                    doc_range: (doc_offset + local_start)..(doc_offset + local_end),
                    local_range: local_start..local_end,
                    x_start,
                    x_end,
                    soft_wrapped: true,
                    row,
                });
                local_start = local_end;
                x_start = x_end;
                row += 1;
            }

            let x_end = line.unwrapped_layout.width;
            let width = (x_end - x_start).max(Pixels::ZERO);
            max_width = max_width.max(width);
            visual_lines.push(VisualLine {
                hard_line,
                doc_range: (doc_offset + local_start)..(doc_offset + line_len),
                local_range: local_start..line_len,
                x_start,
                x_end,
                soft_wrapped: false,
                row,
            });
            row += 1;
            doc_offset += line_len + 1; // +1 for '\n'
        }

        if visual_lines.is_empty() {
            visual_lines.push(VisualLine {
                hard_line: 0,
                doc_range: 0..0,
                local_range: 0..0,
                x_start: Pixels::ZERO,
                x_end: Pixels::ZERO,
                soft_wrapped: false,
                row: 0,
            });
        }

        Self {
            text,
            lines,
            visual_lines,
            max_width,
        }
    }

    pub fn line_count(&self) -> usize {
        self.visual_lines.len().max(1)
    }

    pub fn size(&self, line_height: Pixels) -> Size<Pixels> {
        size(self.max_width, line_height * self.line_count() as f32)
    }

    pub fn paint(
        &self,
        origin: Point<Pixels>,
        line_height: Pixels,
        align: TextAlign,
        clip_bounds: Option<Bounds<Pixels>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut line_origin = origin;
        for line in &self.lines {
            let line_size = line.size(line_height);
            let visible = clip_bounds.is_none_or(|clip| {
                line_origin.y + line_size.height >= clip.top() && line_origin.y <= clip.bottom()
            });
            if visible {
                let _ = line.paint(line_origin, line_height, align, None, window, cx);
            }
            line_origin.y += line_size.height;
        }
    }

    pub fn normalized_caret(&self, mut caret: CaretPosition) -> CaretPosition {
        let text = self.text.as_ref();
        caret.index = caret.index.min(text.len());
        while caret.index > 0 && !text.is_char_boundary(caret.index) {
            caret.index -= 1;
        }
        caret
    }

    fn visual_line_for_caret(&self, caret: CaretPosition) -> &VisualLine {
        let caret = self.normalized_caret(caret);
        for (ix, vline) in self.visual_lines.iter().enumerate() {
            if caret.index < vline.doc_range.start {
                return &self.visual_lines[ix.saturating_sub(1)];
            }
            if caret.index < vline.doc_range.end {
                return vline;
            }
            if caret.index == vline.doc_range.end {
                if vline.soft_wrapped && caret.affinity == CaretAffinity::Downstream {
                    if let Some(next) = self.visual_lines.get(ix + 1) {
                        return next;
                    }
                }
                return vline;
            }
        }
        self.visual_lines.last().expect("at least one visual line")
    }

    fn x_for_doc_index(&self, vline: &VisualLine, doc_index: usize) -> Pixels {
        let Some(line) = self.lines.get(vline.hard_line) else {
            return Pixels::ZERO;
        };
        let local_index = doc_index
            .saturating_sub(vline.doc_range.start)
            .saturating_add(vline.local_range.start)
            .min(vline.local_range.end);
        let x = if local_index == vline.local_range.end {
            vline.x_end
        } else {
            line.unwrapped_layout.x_for_index(local_index)
        };
        (x - vline.x_start).max(Pixels::ZERO)
    }

    pub fn visual_position_for_caret(
        &self,
        caret: CaretPosition,
        line_height: Pixels,
    ) -> Option<Point<Pixels>> {
        let caret = self.normalized_caret(caret);
        let vline = self.visual_line_for_caret(caret);
        let x = self.x_for_doc_index(vline, caret.index);
        let y = line_height * vline.row as f32;
        Some(point(x, y))
    }

    pub fn selection_bounds(
        &self,
        range: Range<usize>,
        line_height: Pixels,
    ) -> Vec<Bounds<Pixels>> {
        let len = self.text.len();
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start >= end {
            return Vec::new();
        }

        let mut rects = Vec::new();
        for vline in &self.visual_lines {
            let line_start = vline.doc_range.start;
            let line_end = vline.doc_range.end;
            // Include the newline character at the end of a non-soft-wrapped line if selected.
            let line_end_with_newline = if !vline.soft_wrapped && line_end < len {
                line_end + 1
            } else {
                line_end
            };

            if end <= line_start || start >= line_end_with_newline {
                continue;
            }

            let sel_start = start.max(line_start).min(line_end);
            let sel_end = end.min(line_end);
            let x0 = self.x_for_doc_index(vline, sel_start);
            let mut x1 = self.x_for_doc_index(vline, sel_end);
            if !vline.soft_wrapped && end > line_end {
                // Visual highlight for the selected line break.
                x1 += px(4.);
            }
            if x1 > x0 {
                rects.push(Bounds::new(
                    point(x0, line_height * vline.row as f32),
                    size(x1 - x0, line_height),
                ));
            }
        }
        rects
    }

    pub fn closest_caret_for_pixel_point(
        &self,
        pos: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<CaretPosition, CaretPosition> {
        let row = if line_height <= Pixels::ZERO || pos.y <= Pixels::ZERO {
            0
        } else {
            ((pos.y / line_height).floor() as usize).min(self.visual_lines.len() - 1)
        };
        let vline = &self.visual_lines[row];
        let Some(line) = self.lines.get(vline.hard_line) else {
            return Ok(CaretPosition::default());
        };
        let target_x = vline.x_start + pos.x.max(Pixels::ZERO);
        let local_index = if target_x <= vline.x_start {
            vline.local_range.start
        } else if target_x >= vline.x_end {
            vline.local_range.end
        } else {
            line.unwrapped_layout
                .closest_index_for_x(target_x)
                .clamp(vline.local_range.start, vline.local_range.end)
        };
        let doc_index = vline.doc_range.start + (local_index - vline.local_range.start);
        let affinity = if vline.soft_wrapped && local_index == vline.local_range.end {
            CaretAffinity::Upstream
        } else {
            CaretAffinity::Downstream
        };
        Ok(CaretPosition {
            index: doc_index,
            affinity,
        })
    }

    pub fn closest_byte_index_for_pixel_point(
        &self,
        pos: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        let total_height = line_height * self.visual_lines.len() as f32;
        if line_height <= Pixels::ZERO || pos.y < Pixels::ZERO || pos.y >= total_height {
            let caret = self
                .closest_caret_for_pixel_point(pos, line_height)
                .unwrap_or_else(|c| c);
            return Err(caret.index);
        }
        let row = ((pos.y / line_height).floor() as usize).min(self.visual_lines.len() - 1);
        let vline = &self.visual_lines[row];
        let line_width = (vline.x_end - vline.x_start).max(Pixels::ZERO);
        let caret = self
            .closest_caret_for_pixel_point(pos, line_height)
            .unwrap_or_else(|c| c);
        if pos.x >= Pixels::ZERO && pos.x <= line_width {
            Ok(caret.index)
        } else {
            Err(caret.index)
        }
    }

    pub fn logical_cluster_before(&self, caret: CaretPosition) -> Option<Range<usize>> {
        let caret = self.normalized_caret(caret);
        if caret.index == 0 {
            return None;
        }
        let start = self.text[..caret.index]
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .next_back()
            .unwrap_or(0);
        Some(start..caret.index)
    }

    pub fn logical_cluster_after(&self, caret: CaretPosition) -> Option<Range<usize>> {
        let caret = self.normalized_caret(caret);
        if caret.index >= self.text.len() {
            return None;
        }
        let end = self.text[caret.index..]
            .grapheme_indices(true)
            .nth(1)
            .map(|(i, _)| caret.index + i)
            .unwrap_or(self.text.len());
        Some(caret.index..end)
    }

    fn hard_line_bounds(&self, index: usize) -> Range<usize> {
        let text = self.text.as_ref();
        let idx = index.min(text.len());
        let start = text[..idx].rfind('\n').map_or(0, |pos| pos + 1);
        let end = text[idx..].find('\n').map_or(text.len(), |pos| idx + pos);
        start..end
    }

    pub fn caret_movement(
        &self,
        caret: CaretPosition,
        movement: TextMovement,
        vertical_x: Option<Pixels>,
    ) -> CaretMovementResult {
        let caret = self.normalized_caret(caret);
        let text = self.text.as_ref();
        let len = text.len();

        let result = match (movement.direction, movement.boundary) {
            (TextDirection::Start, TextBoundary::Document) => {
                CaretPosition::attached_to_next_cluster(0)
            }
            (TextDirection::End, TextBoundary::Document) => {
                CaretPosition::attached_to_previous_cluster(len)
            }
            (TextDirection::Left, TextBoundary::Cluster) => {
                let idx = self.logical_cluster_before(caret).map_or(0, |r| r.start);
                CaretPosition::attached_to_next_cluster(idx)
            }
            (TextDirection::Right, TextBoundary::Cluster) => {
                let idx = self.logical_cluster_after(caret).map_or(len, |r| r.end);
                CaretPosition::attached_to_previous_cluster(idx)
            }
            (TextDirection::Left, TextBoundary::Word) => {
                let idx = text[..caret.index]
                    .unicode_word_indices()
                    .next_back()
                    .map_or(0, |(i, _)| i);
                CaretPosition::attached_to_next_cluster(idx)
            }
            (TextDirection::Right, TextBoundary::Word) => {
                let idx = text[caret.index..]
                    .unicode_word_indices()
                    .next()
                    .map_or(len, |(i, w)| caret.index + i + w.len());
                CaretPosition::attached_to_previous_cluster(idx)
            }
            (TextDirection::Start, TextBoundary::HardLine)
            | (TextDirection::Left, TextBoundary::HardLine) => {
                let bounds = self.hard_line_bounds(caret.index);
                CaretPosition::attached_to_next_cluster(bounds.start)
            }
            (TextDirection::End, TextBoundary::HardLine)
            | (TextDirection::Right, TextBoundary::HardLine) => {
                let bounds = self.hard_line_bounds(caret.index);
                CaretPosition::attached_to_previous_cluster(bounds.end)
            }
            (TextDirection::Start, TextBoundary::VisualLine)
            | (TextDirection::Left, TextBoundary::VisualLine) => {
                let vline = self.visual_line_for_caret(caret);
                CaretPosition::attached_to_next_cluster(vline.doc_range.start)
            }
            (TextDirection::End, TextBoundary::VisualLine)
            | (TextDirection::Right, TextBoundary::VisualLine) => {
                let vline = self.visual_line_for_caret(caret);
                CaretPosition {
                    index: vline.doc_range.end,
                    affinity: CaretAffinity::Upstream,
                }
            }
            (TextDirection::Up, _) => {
                let vline = self.visual_line_for_caret(caret);
                if vline.row == 0 {
                    CaretPosition::attached_to_next_cluster(0)
                } else {
                    let target_x =
                        vertical_x.unwrap_or_else(|| self.x_for_doc_index(vline, caret.index));
                    self.caret_in_visual_row(vline.row - 1, target_x)
                }
            }
            (TextDirection::Down, _) => {
                let vline = self.visual_line_for_caret(caret);
                if vline.row + 1 >= self.visual_lines.len() {
                    CaretPosition::attached_to_previous_cluster(len)
                } else {
                    let target_x =
                        vertical_x.unwrap_or_else(|| self.x_for_doc_index(vline, caret.index));
                    self.caret_in_visual_row(vline.row + 1, target_x)
                }
            }
            _ => caret,
        };

        CaretMovementResult { result }
    }

    fn caret_in_visual_row(&self, row: usize, x: Pixels) -> CaretPosition {
        let vline = &self.visual_lines[row];
        let Some(line) = self.lines.get(vline.hard_line) else {
            return CaretPosition::default();
        };
        let target_x = vline.x_start + x.max(Pixels::ZERO);
        let local_index = if target_x <= vline.x_start {
            vline.local_range.start
        } else if target_x >= vline.x_end {
            vline.local_range.end
        } else {
            line.unwrapped_layout
                .closest_index_for_x(target_x)
                .clamp(vline.local_range.start, vline.local_range.end)
        };
        let doc_index = vline.doc_range.start + (local_index - vline.local_range.start);
        let affinity = if vline.soft_wrapped && local_index == vline.local_range.end {
            CaretAffinity::Upstream
        } else {
            CaretAffinity::Downstream
        };
        CaretPosition {
            index: doc_index,
            affinity,
        }
    }

    pub fn selection_movement(
        &self,
        selection: CaretSelection,
        movement: TextMovement,
        extend: bool,
        vertical_navigation_x: Option<Pixels>,
        line_height: Pixels,
    ) -> CaretSelectionMovement {
        let is_vertical = matches!(movement.direction, TextDirection::Up | TextDirection::Down);
        let is_horizontal_collapse = !extend
            && !selection.is_empty()
            && matches!(
                movement.direction,
                TextDirection::Left | TextDirection::Right
            )
            && matches!(movement.boundary, TextBoundary::Cluster);

        if is_horizontal_collapse {
            let range = selection.byte_range();
            let caret = match movement.direction {
                TextDirection::Left => CaretPosition::attached_to_next_cluster(range.start),
                TextDirection::Right => CaretPosition::attached_to_previous_cluster(range.end),
                _ => unreachable!(),
            };
            return CaretSelectionMovement {
                result: CaretSelection::from(caret),
                vertical_navigation_x: None,
            };
        }

        let current_x = if is_vertical {
            vertical_navigation_x.or_else(|| {
                self.visual_position_for_caret(selection.caret, line_height)
                    .map(|p| p.x)
            })
        } else {
            None
        };

        let next_caret = self
            .caret_movement(selection.caret, movement, current_x)
            .result;

        let result = if extend {
            CaretSelection {
                anchor: selection.anchor,
                caret: next_caret,
            }
        } else {
            CaretSelection::from(next_caret)
        };

        CaretSelectionMovement {
            result,
            vertical_navigation_x: if is_vertical { current_x } else { None },
        }
    }

    pub fn selection_from_pixel_point(
        &self,
        pos: Point<Pixels>,
        line_height: Pixels,
        kind: TextSelectionKind,
    ) -> Range<usize> {
        let caret = self
            .closest_caret_for_pixel_point(pos, line_height)
            .unwrap_or_else(|c| c);
        let text = self.text.as_ref();
        match kind {
            TextSelectionKind::Word => {
                let offset = caret.index.min(text.len());
                for (idx, word) in text.unicode_word_indices() {
                    let word_end = idx + word.len();
                    if offset >= idx && offset <= word_end {
                        return idx..word_end;
                    }
                }
                offset..offset
            }
            TextSelectionKind::HardLine => {
                let bounds = self.hard_line_bounds(caret.index);
                let end = if bounds.end < text.len() {
                    bounds.end + 1
                } else {
                    bounds.end
                };
                bounds.start..end
            }
        }
    }
}

/// Checks whether a byte range is valid and lies on UTF-8 char boundaries in `text`.
pub fn str_contains_range(text: &str, range: &Range<usize>) -> bool {
    range.start <= range.end
        && range.end <= text.len()
        && text.is_char_boundary(range.start)
        && text.is_char_boundary(range.end)
}

/// Checks whether two points are within `epsilon` on both axes.
pub fn point_is_nearly_eq(a: Point<Pixels>, b: Point<Pixels>, epsilon: Pixels) -> bool {
    (a.x - b.x).abs() <= epsilon && (a.y - b.y).abs() <= epsilon
}
