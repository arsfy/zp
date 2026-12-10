//! Reusable GPUI code editor, supporting both standalone file editing (`Plain`) and
//! inline / side-by-side Git diff editing (`UnifiedDiff` / `SplitDiff`).

pub mod buffer;
pub mod highlight;

use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, CaretPosition, ClipboardItem, ColorExt as _, ContentMask, Context, CursorStyle,
    DispatchPhase, Edges, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, Font, HitboxBehavior, Hsla, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, Render, ScrollDelta, ScrollWheelEvent,
    ShapedLine, SharedString, TextAlign, TextSelectionKind, UTF16Selection, UnderlineStyle, Window,
    canvas, div, point, prelude::*, px, rgb_to_hsla, size,
};
use gpui_elements::editable_text::actions as text_actions;
use zp_core::diff::{FullDiff, FullUnifiedRow, LineKind};

use self::buffer::{
    TextBuffer, TextPoint, buffer_col_to_display, display_col_to_buffer, display_columns,
    expand_tabs,
};
use self::highlight::{EditorHighlighter, SnapshotHighlights, build_text_runs};
use crate::actions::{
    EditorOutdent, EditorPageDown, EditorPageUp, EditorSelectLineEnd, EditorSelectLineStart,
    EditorSelectPageDown, EditorSelectPageUp, SaveFile,
};
use crate::theme::ActiveTheme;

/// Height of one editor row in pixels.
pub const ROW_HEIGHT: f32 = 20.;
/// Monospace font size of editor text.
pub const FONT_SIZE: f32 = 12.;
/// Width of the `+` / `-` sign column in diff modes.
const SIGN_WIDTH: f32 = 16.;
/// Horizontal padding before text in standalone plain mode.
const PLAIN_TEXT_PAD: f32 = 8.;
/// Space after the widest line so horizontal scrolling leaves breathing room.
const TEXT_END_PADDING: f32 = 24.;
/// Caret blink interval.
const BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// Maximum delay between clicks to count as double / triple click.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

fn shaped_x_for_byte(shaped: &ShapedLine, byte_idx: usize) -> Pixels {
    shaped
        .platform_layout
        .caret_bounds(
            CaretPosition::attached_to_next_cluster(byte_idx.min(shaped.len())),
            px(ROW_HEIGHT),
        )
        .map_or(Pixels::ZERO, |b| b.origin.x)
}

fn shaped_closest_byte_for_x(shaped: &ShapedLine, x: Pixels) -> usize {
    match shaped
        .platform_layout
        .caret_from_pixel_point(point(x, px(0.)), px(ROW_HEIGHT))
    {
        Ok(c) | Err(c) => c.index,
    }
}

fn content_mask(bounds: Bounds<Pixels>) -> ContentMask<Pixels> {
    ContentMask {
        bounds,
        fade_out: Edges::default(),
    }
}

/// How [`Editor`] presents its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorPresentation {
    /// Standalone single-buffer file editor.
    Plain,
    /// Unified inline diff (`before` deletions interleaved read-only above live buffer lines).
    UnifiedDiff,
    /// Side-by-side diff (left read-only `before`, right editable buffer).
    SplitDiff,
}

/// Events emitted by [`Editor`].
pub enum EditorEvent {
    /// Buffer text or dirty state changed.
    Changed,
    /// User invoked Save (`Cmd/Ctrl+S`).
    SaveRequested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragMode {
    None,
    Char,
    Word { anchor_range: (usize, usize) },
    Line { anchor_row: usize },
    Aux,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuxSide {
    UnifiedRemoved,
    SplitLeft,
}

/// Read-only selection on non-editable diff lines (removed rows in Unified, or the left
/// `before` pane in Split) so users can still copy old code directly out of a diff.
#[derive(Clone, Debug)]
struct AuxSelection {
    side: AuxSide,
    /// `(display_row, display_byte_offset)`
    anchor: (usize, usize),
    head: (usize, usize),
}

impl AuxSelection {
    fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Clone)]
struct PaintedRow {
    display_row: usize,
    buffer_line: Option<usize>,
    aux_side: Option<AuxSide>,
    #[cfg(test)]
    raw_text: String,
    #[cfg(test)]
    display_text: SharedString,
    code_origin_x: Pixels,
    shaped: ShapedLine,
}

#[derive(Default)]
struct FrameGeometry {
    bounds: Bounds<Pixels>,
    right_code_bounds: Bounds<Pixels>,
    left_pane_bounds: Option<Bounds<Pixels>>,
    left_code_bounds: Option<Bounds<Pixels>>,
    content_width: Pixels,
    left_content_width: Pixels,
    content_height: Pixels,
    rows: Vec<PaintedRow>,
}

/// A GPUI code editor view.
pub struct Editor {
    path: Option<PathBuf>,
    display_name: String,
    buffer: TextBuffer,
    before: Option<Arc<str>>,
    before_max_cols: usize,
    before_highlights: Option<SnapshotHighlights>,
    highlighter: EditorHighlighter,
    presentation: EditorPresentation,
    read_only: bool,
    full_diff: FullDiff,
    diff_version: Option<u64>,
    scroll: Point<Pixels>,
    left_scroll_x: Pixels,
    pending_scroll_to_first_change: bool,
    pending_reveal_cursor: bool,
    aux_selection: Option<AuxSelection>,
    drag_mode: DragMode,
    last_click: Option<(Instant, Point<Pixels>, usize)>,
    focus_handle: FocusHandle,
    was_focused: bool,
    caret_visible: bool,
    blink_generation: usize,
    geometry: Rc<RefCell<FrameGeometry>>,
}

impl EventEmitter<EditorEvent> for Editor {}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Editor {
    /// Creates a standalone file editor (`Plain` presentation).
    #[allow(dead_code)]
    pub fn new_file(path: Option<PathBuf>, content: &str, cx: &mut Context<Self>) -> Self {
        Self::build(path, None, content, EditorPresentation::Plain, false, cx)
    }

    /// Creates a diff editor comparing `before` against editable `after`.
    pub fn new_diff(
        path: Option<PathBuf>,
        before: Option<Arc<str>>,
        after: &str,
        presentation: EditorPresentation,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(path, before, after, presentation, read_only, cx)
    }

    fn build(
        path: Option<PathBuf>,
        before: Option<Arc<str>>,
        after: &str,
        presentation: EditorPresentation,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let display_name = path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dark = cx.theme().is_dark;
        let highlighter = EditorHighlighter::new(
            (!display_name.is_empty()).then_some(display_name.as_str()),
            dark,
        );
        let mut this = Self {
            path,
            display_name,
            buffer: TextBuffer::new(after),
            before: None,
            before_max_cols: 0,
            before_highlights: None,
            highlighter,
            presentation,
            read_only,
            full_diff: FullDiff::default(),
            diff_version: None,
            scroll: Point::default(),
            left_scroll_x: Pixels::ZERO,
            pending_scroll_to_first_change: presentation != EditorPresentation::Plain,
            pending_reveal_cursor: false,
            aux_selection: None,
            drag_mode: DragMode::None,
            last_click: None,
            focus_handle: cx.focus_handle(),
            was_focused: false,
            caret_visible: true,
            blink_generation: 0,
            geometry: Rc::new(RefCell::new(FrameGeometry::default())),
        };
        this.set_before_internal(before, dark);
        this.recompute_diff_if_needed();
        this
    }

    /// Loads another document / diff into this editor, resetting scroll, undo, and dirty
    /// state.
    pub fn load_document(
        &mut self,
        path: Option<PathBuf>,
        before: Option<Arc<str>>,
        after: &str,
        presentation: EditorPresentation,
        read_only: bool,
        cx: &mut Context<Self>,
    ) {
        self.path = path;
        self.display_name = self
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.buffer.reset(after);
        self.highlighter
            .set_path((!self.display_name.is_empty()).then_some(self.display_name.as_str()));
        self.highlighter.reset();
        self.presentation = presentation;
        self.read_only = read_only;
        self.diff_version = None;
        self.scroll = Point::default();
        self.left_scroll_x = Pixels::ZERO;
        self.pending_scroll_to_first_change = presentation != EditorPresentation::Plain;
        self.pending_reveal_cursor = false;
        self.aux_selection = None;
        self.drag_mode = DragMode::None;
        let dark = cx.theme().is_dark;
        self.set_before_internal(before, dark);
        self.recompute_diff_if_needed();
        cx.notify();
    }

    fn set_before_internal(&mut self, before: Option<Arc<str>>, dark: bool) {
        self.before_max_cols = before
            .as_deref()
            .map(|text| text.lines().map(display_columns).max().unwrap_or(0))
            .unwrap_or(0);
        self.before_highlights = before.as_deref().and_then(|text| {
            SnapshotHighlights::compute(
                (!self.display_name.is_empty()).then_some(self.display_name.as_str()),
                text,
                dark,
            )
        });
        self.before = before;
        self.diff_version = None;
    }

    pub fn set_presentation(&mut self, presentation: EditorPresentation, cx: &mut Context<Self>) {
        if self.presentation == presentation {
            return;
        }
        // Keep roughly the same buffer line at the top of the viewport across layout switches.
        let top_row = (self.scroll.y / px(ROW_HEIGHT)).max(0.) as usize;
        let anchor_line = self.buffer_line_near_display_row(top_row);
        self.presentation = presentation;
        self.aux_selection = None;
        self.recompute_diff_if_needed();
        let new_display_row = self.display_row_for_buffer_line(anchor_line);
        self.scroll.y = px(ROW_HEIGHT) * new_display_row as f32;
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn presentation(&self) -> EditorPresentation {
        self.presentation
    }

    #[allow(dead_code)]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn is_dirty(&self) -> bool {
        self.buffer.is_dirty()
    }

    pub fn mark_saved(&mut self, cx: &mut Context<Self>) {
        self.buffer.mark_saved();
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    pub fn text_for_saving(&self) -> String {
        self.buffer.to_file_string()
    }

    #[allow(dead_code)]
    pub fn buffer(&self) -> &TextBuffer {
        &self.buffer
    }

    #[allow(dead_code)]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// `(added, removed)` line counts against `before`.
    pub fn diff_stats(&self) -> (usize, usize) {
        (self.full_diff.added, self.full_diff.removed)
    }

    /// Total display rows in the current presentation.
    pub fn display_row_count(&self) -> usize {
        match self.presentation {
            EditorPresentation::Plain => self.buffer.line_count(),
            EditorPresentation::UnifiedDiff => self.full_diff.unified.len(),
            EditorPresentation::SplitDiff => self.full_diff.split.len(),
        }
    }

    /// Cursor `(1-based line, 1-based column)` for status indicators.
    pub fn cursor_line_col(&self) -> (usize, usize) {
        let pt = self.buffer.cursor_point();
        let line = self.buffer.line(pt.row);
        let col = line[..pt.column.min(line.len())].chars().count() + 1;
        (pt.row + 1, col)
    }

    /// Horizontal scroll state `(-scroll_x, viewport_width, content_width)` (tests).
    #[cfg(test)]
    pub fn horizontal_scroll(&self) -> (Pixels, Pixels, Pixels) {
        let g = self.geometry.borrow();
        (-self.scroll.x, g.bounds.size.width, g.content_width)
    }

    /// Screen point of UTF-8 `offset` within a drawn line matching `text` (tests).
    #[cfg(test)]
    pub fn point_for_text(&self, text: &str, offset: usize) -> Option<Point<Pixels>> {
        let g = self.geometry.borrow();
        let row = g
            .rows
            .iter()
            .find(|r| r.display_text.as_ref() == text || r.raw_text == text)?;
        let x = shaped_x_for_byte(&row.shaped, offset);
        let y = g.bounds.top() + px(ROW_HEIGHT) * row.display_row as f32 - self.scroll.y
            + px(ROW_HEIGHT * 0.5);
        Some(point(row.code_origin_x + x, y))
    }

    fn recompute_diff_if_needed(&mut self) {
        if self.presentation == EditorPresentation::Plain {
            return;
        }
        if self.diff_version == Some(self.buffer.version()) {
            return;
        }
        let after = self.buffer.to_lf_file_string();
        self.full_diff =
            FullDiff::compute(self.before.as_deref(), &after, self.buffer.line_count());
        self.diff_version = Some(self.buffer.version());
    }

    fn display_row_for_buffer_line(&self, line: usize) -> usize {
        let clamped = line.min(self.buffer.line_count().saturating_sub(1));
        match self.presentation {
            EditorPresentation::Plain => clamped,
            EditorPresentation::UnifiedDiff => self
                .full_diff
                .unified_line_row
                .get(clamped)
                .copied()
                .unwrap_or(clamped),
            EditorPresentation::SplitDiff => self
                .full_diff
                .split_line_row
                .get(clamped)
                .copied()
                .unwrap_or(clamped),
        }
    }

    fn buffer_line_near_display_row(&self, display_row: usize) -> usize {
        match self.presentation {
            EditorPresentation::Plain => display_row.min(self.buffer.line_count() - 1),
            EditorPresentation::UnifiedDiff => {
                if self.full_diff.unified.is_empty() {
                    return 0;
                }
                let start = display_row.min(self.full_diff.unified.len() - 1);
                for row in &self.full_diff.unified[start..] {
                    if let FullUnifiedRow::Editable { new_line, .. } = row {
                        return new_line - 1;
                    }
                }
                for row in self.full_diff.unified[..start].iter().rev() {
                    if let FullUnifiedRow::Editable { new_line, .. } = row {
                        return new_line - 1;
                    }
                }
                0
            }
            EditorPresentation::SplitDiff => self
                .full_diff
                .split
                .get(display_row)
                .map_or_else(|| self.buffer.line_count() - 1, |r| r.snap_new_line),
        }
    }

    fn after_buffer_mutation(&mut self, earliest_line: usize, cx: &mut Context<Self>) {
        self.highlighter.invalidate_from(earliest_line);
        self.aux_selection = None;
        self.recompute_diff_if_needed();
        self.pending_reveal_cursor = true;
        self.reset_caret_blink(cx);
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    fn after_cursor_move(&mut self, cx: &mut Context<Self>) {
        self.aux_selection = None;
        self.pending_reveal_cursor = true;
        self.reset_caret_blink(cx);
        cx.notify();
    }

    fn reset_caret_blink(&mut self, cx: &mut Context<Self>) {
        self.caret_visible = true;
        if cfg!(feature = "visual-tests") {
            return;
        }
        self.blink_generation = self.blink_generation.wrapping_add(1);
        if !self.was_focused {
            return;
        }
        let generation = self.blink_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BLINK_INTERVAL).await;
            let _ = this.update(cx, |this, cx| {
                if this.blink_generation != generation || !this.was_focused {
                    return;
                }
                this.caret_visible = !this.caret_visible;
                cx.notify();
                this.schedule_next_blink(cx);
            });
        })
        .detach();
    }

    fn schedule_next_blink(&mut self, cx: &mut Context<Self>) {
        if cfg!(feature = "visual-tests") || !self.was_focused {
            return;
        }
        let generation = self.blink_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BLINK_INTERVAL).await;
            let _ = this.update(cx, |this, cx| {
                if this.blink_generation != generation || !this.was_focused {
                    return;
                }
                this.caret_visible = !this.caret_visible;
                cx.notify();
                this.schedule_next_blink(cx);
            });
        })
        .detach();
    }

    fn shape_buffer_line_plain(&self, row: usize, window: &Window, cx: &App) -> ShapedLine {
        let raw = self.buffer.line(row);
        let expanded = expand_tabs(raw);
        let base_font = crate::ui::mono_font(cx.theme().metrics.mono_font.clone());
        let color = rgb_to_hsla(cx.theme().colors.text);
        let runs = build_text_runs(expanded.len(), &base_font, color, &[]);
        window
            .text_system()
            .shape_line(expanded.into_owned().into(), px(FONT_SIZE), &runs)
    }

    fn cursor_x_on_line(&self, pt: TextPoint, window: &Window, cx: &App) -> f32 {
        let shaped = self.shape_buffer_line_plain(pt.row, window, cx);
        let disp_col = buffer_col_to_display(self.buffer.line(pt.row), pt.column);
        f32::from(shaped_x_for_byte(&shaped, disp_col))
    }

    fn move_vertical(
        &mut self,
        delta_lines: isize,
        extend: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let pt = self.buffer.cursor_point();
        let target_x = self
            .buffer
            .preferred_x
            .unwrap_or_else(|| self.cursor_x_on_line(pt, window, cx));
        let max_row = (self.buffer.line_count() - 1) as isize;
        let next_row = (pt.row as isize + delta_lines).clamp(0, max_row) as usize;
        let shaped = self.shape_buffer_line_plain(next_row, window, cx);
        let disp_col = shaped_closest_byte_for_x(&shaped, px(target_x));
        let buf_col = display_col_to_buffer(self.buffer.line(next_row), disp_col);
        let offset = self.buffer.point_to_offset(TextPoint {
            row: next_row,
            column: buf_col,
        });
        self.buffer.set_cursor(offset, extend);
        self.buffer.preferred_x = Some(target_x);
        self.after_cursor_move(cx);
    }

    fn page_lines(&self) -> isize {
        let h = f32::from(self.geometry.borrow().bounds.size.height);
        ((h / ROW_HEIGHT).floor() as isize - 2).max(1)
    }

    // ----- mouse & scroll handling -----------------------------------------------------

    fn on_scroll(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let (dx, dy) = match event.delta {
            ScrollDelta::Pixels(p) => (-p.x, -p.y),
            ScrollDelta::Lines(l) => (-px(l.x * 24.), -px(l.y * ROW_HEIGHT * 3.)),
        };
        let g = self.geometry.borrow();
        let max_y = (g.content_height - g.bounds.size.height).max(Pixels::ZERO);
        let over_left = g
            .left_pane_bounds
            .is_some_and(|b| b.contains(&event.position));
        let max_right_x = if self.presentation == EditorPresentation::SplitDiff {
            (g.content_width - g.right_code_bounds.size.width).max(Pixels::ZERO)
        } else {
            (g.content_width - g.bounds.size.width).max(Pixels::ZERO)
        };
        let max_left_x = g.left_code_bounds.map_or(Pixels::ZERO, |b| {
            (g.left_content_width - b.size.width).max(Pixels::ZERO)
        });
        drop(g);

        let next_y = (self.scroll.y + dy).clamp(Pixels::ZERO, max_y);
        if over_left {
            let next_lx = (self.left_scroll_x + dx).clamp(Pixels::ZERO, max_left_x);
            if next_y != self.scroll.y || next_lx != self.left_scroll_x {
                self.scroll.y = next_y;
                self.left_scroll_x = next_lx;
                cx.notify();
            }
        } else {
            let next_x = (self.scroll.x + dx).clamp(Pixels::ZERO, max_right_x);
            if next_y != self.scroll.y || next_x != self.scroll.x {
                self.scroll.y = next_y;
                self.scroll.x = next_x;
                cx.notify();
            }
        }
    }

    fn hit_test_aux(
        &self,
        side: AuxSide,
        position: Point<Pixels>,
        window: &Window,
        cx: &App,
    ) -> (usize, usize) {
        let g = self.geometry.borrow();
        let total = self.display_row_count().max(1);
        let rel_y = (position.y - g.bounds.top() + self.scroll.y).max(Pixels::ZERO);
        let row_ix = ((f32::from(rel_y) / ROW_HEIGHT).floor() as usize).min(total - 1);

        if let Some(painted) = g
            .rows
            .iter()
            .find(|r| r.display_row == row_ix && r.aux_side == Some(side))
        {
            let rel_x = (position.x - painted.code_origin_x).max(Pixels::ZERO);
            let disp_col = shaped_closest_byte_for_x(&painted.shaped, rel_x);
            return (row_ix, disp_col);
        }

        // Fallback if dragged slightly outside the painted viewport.
        let raw = self.aux_row_raw_text(side, row_ix).unwrap_or_default();
        let expanded = expand_tabs(&raw);
        let base_font = crate::ui::mono_font(cx.theme().metrics.mono_font.clone());
        let runs = build_text_runs(
            expanded.len(),
            &base_font,
            rgb_to_hsla(cx.theme().colors.text),
            &[],
        );
        let shaped =
            window
                .text_system()
                .shape_line(expanded.into_owned().into(), px(FONT_SIZE), &runs);
        let origin_x = match side {
            AuxSide::SplitLeft => g
                .left_code_bounds
                .map_or(g.bounds.left(), |b| b.left() - self.left_scroll_x),
            AuxSide::UnifiedRemoved => g.right_code_bounds.left() - self.scroll.x,
        };
        let rel_x = (position.x - origin_x).max(Pixels::ZERO);
        let disp_col = shaped_closest_byte_for_x(&shaped, rel_x);
        (row_ix, disp_col)
    }

    fn aux_row_raw_text(&self, side: AuxSide, display_row: usize) -> Option<String> {
        match side {
            AuxSide::UnifiedRemoved => match self.full_diff.unified.get(display_row)? {
                FullUnifiedRow::Removed { text, .. } => Some(text.clone()),
                FullUnifiedRow::Editable { .. } => None,
            },
            AuxSide::SplitLeft => self
                .full_diff
                .split
                .get(display_row)?
                .left
                .as_ref()
                .map(|l| l.text.clone()),
        }
    }

    fn selected_aux_text(&self) -> Option<String> {
        let aux = self.aux_selection.as_ref()?;
        if aux.is_empty() {
            return None;
        }
        let ((start_row, start_col), (end_row, end_col)) = aux.ordered();
        let mut out = String::new();
        let mut first = true;
        for row_ix in start_row..=end_row {
            let Some(raw) = self.aux_row_raw_text(aux.side, row_ix) else {
                continue;
            };
            let expanded = expand_tabs(&raw);
            let from = if row_ix == start_row {
                expanded.floor_char_boundary(start_col.min(expanded.len()))
            } else {
                0
            };
            let to = if row_ix == end_row {
                expanded.floor_char_boundary(end_col.min(expanded.len()))
            } else {
                expanded.len()
            };
            if !first {
                out.push('\n');
            }
            first = false;
            if from < to {
                out.push_str(&expanded[from..to]);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    fn hit_test_buffer(
        &self,
        position: Point<Pixels>,
        window: &Window,
        cx: &App,
    ) -> (usize, usize) {
        let g = self.geometry.borrow();
        let total = self.display_row_count().max(1);
        let rel_y = (position.y - g.bounds.top() + self.scroll.y).max(Pixels::ZERO);
        let display_row = ((f32::from(rel_y) / ROW_HEIGHT).floor() as usize).min(total - 1);
        let buf_row = self.buffer_line_near_display_row(display_row);

        let code_origin_x = g.right_code_bounds.left() - self.scroll.x;
        let rel_x = (position.x - code_origin_x).max(Pixels::ZERO);

        let disp_col = if let Some(painted) = g.rows.iter().find(|r| r.buffer_line == Some(buf_row))
        {
            shaped_closest_byte_for_x(&painted.shaped, rel_x)
        } else {
            let shaped = self.shape_buffer_line_plain(buf_row, window, cx);
            shaped_closest_byte_for_x(&shaped, rel_x)
        };
        let raw_line = self.buffer.line(buf_row);
        let buf_col = display_col_to_buffer(raw_line, disp_col);
        (
            buf_row,
            self.buffer.point_to_offset(TextPoint {
                row: buf_row,
                column: buf_col,
            }),
        )
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left {
            return;
        }
        window.focus(&self.focus_handle, cx);

        let now = Instant::now();
        let click_count = match self.last_click {
            Some((prev_time, prev_pos, count))
                if now.duration_since(prev_time) <= MULTI_CLICK_WINDOW
                    && (event.position.x - prev_pos.x).abs() <= px(6.)
                    && (event.position.y - prev_pos.y).abs() <= px(6.) =>
            {
                (count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some((now, event.position, click_count));

        let g_left = self.geometry.borrow().left_pane_bounds;
        if let Some(left_bounds) = g_left
            && left_bounds.contains(&event.position)
        {
            let pos = self.hit_test_aux(AuxSide::SplitLeft, event.position, window, cx);
            if event.modifiers.shift
                && let Some(aux) = &mut self.aux_selection
                && aux.side == AuxSide::SplitLeft
            {
                aux.head = pos;
            } else {
                self.aux_selection = Some(AuxSelection {
                    side: AuxSide::SplitLeft,
                    anchor: pos,
                    head: pos,
                });
            }
            self.drag_mode = DragMode::Aux;
            cx.notify();
            return;
        }

        // Check if clicking a read-only `Removed` row in UnifiedDiff.
        if self.presentation == EditorPresentation::UnifiedDiff {
            let rel_y = (event.position.y - self.geometry.borrow().bounds.top() + self.scroll.y)
                .max(Pixels::ZERO);
            let d_row = (f32::from(rel_y) / ROW_HEIGHT).floor() as usize;
            if matches!(
                self.full_diff.unified.get(d_row),
                Some(FullUnifiedRow::Removed { .. })
            ) {
                let pos = self.hit_test_aux(AuxSide::UnifiedRemoved, event.position, window, cx);
                let near_line = self.buffer_line_near_display_row(d_row);
                let snap_off = self.buffer.point_to_offset(TextPoint {
                    row: near_line,
                    column: 0,
                });
                self.buffer.set_cursor(snap_off, false);
                self.aux_selection = Some(AuxSelection {
                    side: AuxSide::UnifiedRemoved,
                    anchor: pos,
                    head: pos,
                });
                self.drag_mode = DragMode::Aux;
                self.reset_caret_blink(cx);
                cx.notify();
                return;
            }
        }

        let (buf_row, offset) = self.hit_test_buffer(event.position, window, cx);
        self.aux_selection = None;

        match click_count {
            2 => {
                let range = self.buffer.word_range_at(offset);
                self.buffer.set_selection(range.start, range.end);
                self.drag_mode = DragMode::Word {
                    anchor_range: (range.start, range.end),
                };
            }
            3 => {
                let range = self.buffer.full_line_range(buf_row);
                self.buffer.set_selection(range.start, range.end);
                self.drag_mode = DragMode::Line {
                    anchor_row: buf_row,
                };
            }
            _ => {
                self.buffer.set_cursor(offset, event.modifiers.shift);
                self.drag_mode = DragMode::Char;
            }
        }
        self.reset_caret_blink(cx);
        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag_mode == DragMode::None || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        match self.drag_mode {
            DragMode::None => {}
            DragMode::Aux => {
                if let Some(side) = self.aux_selection.as_ref().map(|a| a.side) {
                    let pos = self.hit_test_aux(side, event.position, window, cx);
                    if let Some(aux) = &mut self.aux_selection
                        && aux.head != pos
                    {
                        aux.head = pos;
                        cx.notify();
                    }
                }
            }
            DragMode::Char => {
                let (_, offset) = self.hit_test_buffer(event.position, window, cx);
                if offset != self.buffer.cursor() {
                    self.buffer.set_cursor(offset, true);
                    self.pending_reveal_cursor = true;
                    cx.notify();
                }
            }
            DragMode::Word {
                anchor_range: (a_start, a_end),
            } => {
                let (_, offset) = self.hit_test_buffer(event.position, window, cx);
                let target = self.buffer.word_range_at(offset);
                let (new_anchor, new_head) = if target.start < a_start {
                    (a_end, target.start)
                } else {
                    (a_start, target.end)
                };
                self.buffer.set_selection(new_anchor, new_head);
                cx.notify();
            }
            DragMode::Line { anchor_row } => {
                let (row, _) = self.hit_test_buffer(event.position, window, cx);
                let a_range = self.buffer.full_line_range(anchor_row);
                let t_range = self.buffer.full_line_range(row);
                if row < anchor_row {
                    self.buffer.set_selection(a_range.end, t_range.start);
                } else {
                    self.buffer.set_selection(a_range.start, t_range.end);
                }
                cx.notify();
            }
        }
    }

    fn handle_mouse_up(&mut self, event: &MouseUpEvent) {
        if event.button == MouseButton::Left {
            self.drag_mode = DragMode::None;
        }
    }

    // ----- action handlers -------------------------------------------------------------

    fn action_enter(&mut self, _: &text_actions::Enter, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let line = self.buffer.insert_newline();
        self.after_buffer_mutation(line, cx);
    }

    fn action_tab(&mut self, _: &text_actions::Tab, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let line = self.buffer.indent();
        self.after_buffer_mutation(line, cx);
    }

    fn action_outdent(&mut self, _: &EditorOutdent, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let line = self.buffer.outdent();
        self.after_buffer_mutation(line, cx);
    }

    fn action_delete_left(
        &mut self,
        _: &text_actions::DeleteLeft,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line = self.buffer.delete_backward();
        self.after_buffer_mutation(line, cx);
    }

    fn action_delete_right(
        &mut self,
        _: &text_actions::DeleteRight,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line = self.buffer.delete_forward();
        self.after_buffer_mutation(line, cx);
    }

    fn action_delete_word_left(
        &mut self,
        _: &text_actions::DeleteWordLeft,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line = self.buffer.delete_word_backward();
        self.after_buffer_mutation(line, cx);
    }

    fn action_delete_word_right(
        &mut self,
        _: &text_actions::DeleteWordRight,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line = self.buffer.delete_word_forward();
        self.after_buffer_mutation(line, cx);
    }

    fn action_delete_line_start(
        &mut self,
        _: &text_actions::DeleteToLineStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line = self.buffer.delete_to_line_start();
        self.after_buffer_mutation(line, cx);
    }

    fn action_delete_line_end(
        &mut self,
        _: &text_actions::DeleteToLineEnd,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line = self.buffer.delete_to_line_end();
        self.after_buffer_mutation(line, cx);
    }

    fn action_copy(&mut self, _: &text_actions::Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_aux_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return;
        }
        if let Some(text) = self.buffer.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        }
    }

    fn action_cut(&mut self, _: &text_actions::Cut, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            if let Some(text) = self.buffer.selected_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
            }
            return;
        }
        if let Some(text) = self.buffer.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
            let sel = self.buffer.selected_range();
            let line = self.buffer.edit(sel, "");
            self.after_buffer_mutation(line, cx);
        }
    }

    fn action_paste(&mut self, _: &text_actions::Paste, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let sel = self.buffer.selected_range();
        let line = self.buffer.edit(sel, &text);
        self.after_buffer_mutation(line, cx);
    }

    fn action_undo(&mut self, _: &text_actions::Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(line) = self.buffer.undo() {
            self.after_buffer_mutation(line, cx);
        }
    }

    fn action_redo(&mut self, _: &text_actions::Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(line) = self.buffer.redo() {
            self.after_buffer_mutation(line, cx);
        }
    }

    fn action_select_all(
        &mut self,
        _: &text_actions::SelectAll,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.aux_selection = None;
        self.buffer.select_all();
        cx.notify();
    }

    fn action_save(&mut self, _: &SaveFile, _: &mut Window, cx: &mut Context<Self>) {
        if !self.read_only {
            cx.emit(EditorEvent::SaveRequested);
            cx.propagate();
        }
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.buffer.utf16_range_to_utf8(range_utf16);
        adjusted_range.replace(self.buffer.utf8_range_to_utf16(range.clone()));
        Some(self.buffer.as_str()[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let sel = self.buffer.selected_range();
        Some(UTF16Selection {
            range: self.buffer.utf8_range_to_utf16(sel),
            reversed: self.buffer.is_selection_reversed(),
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.buffer
            .marked_range()
            .map(|r| self.buffer.utf8_range_to_utf16(r))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.clear_marked_range();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = self.buffer.resolve_ime_range(range_utf16);
        let line = self.buffer.edit(range, text);
        self.after_buffer_mutation(line, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line = self
            .buffer
            .replace_and_mark(range_utf16, new_text, new_selected_range);
        self.after_buffer_mutation(line, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.buffer.utf16_range_to_utf8(range_utf16);
        let pt = self.buffer.offset_to_point(range.start);
        let shaped = self.shape_buffer_line_plain(pt.row, window, cx);
        let disp_col = buffer_col_to_display(self.buffer.line(pt.row), pt.column);
        let x = shaped_x_for_byte(&shaped, disp_col);

        let g = self.geometry.borrow();
        let code_left = if g.right_code_bounds.size.width > Pixels::ZERO {
            g.right_code_bounds.left()
        } else {
            element_bounds.left() + px(48.)
        };
        let display_row = self.display_row_for_buffer_line(pt.row);
        let origin = point(
            code_left - self.scroll.x + x,
            element_bounds.top() + px(ROW_HEIGHT) * display_row as f32 - self.scroll.y,
        );
        Some(Bounds::new(origin, size(px(2.), px(ROW_HEIGHT))))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let (_, utf8_offset) = self.hit_test_buffer(position, window, cx);
        Some(self.buffer.utf8_to_utf16(utf8_offset))
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.recompute_diff_if_needed();
        let is_focused = self.focus_handle.is_focused(window);
        if is_focused != self.was_focused {
            self.was_focused = is_focused;
            if is_focused {
                self.reset_caret_blink(cx);
            } else {
                self.blink_generation = self.blink_generation.wrapping_add(1);
            }
        }

        let dark = cx.theme().is_dark;
        if self
            .before_highlights
            .as_ref()
            .is_some_and(|h| h.is_dark() != dark)
        {
            self.before_highlights = self.before.as_deref().and_then(|text| {
                SnapshotHighlights::compute(
                    (!self.display_name.is_empty()).then_some(self.display_name.as_str()),
                    text,
                    dark,
                )
            });
        }

        let entity = cx.entity();
        let focus_handle = self.focus_handle.clone();
        let geometry = self.geometry.clone();

        div()
            .id("code-editor")
            .key_context("Editor EditableText")
            .track_focus(&focus_handle)
            .size_full()
            .overflow_hidden()
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                this.on_scroll(event, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.handle_mouse_down(event, window, cx);
                }),
            )
            .on_action(cx.listener(Self::action_enter))
            .on_action(cx.listener(Self::action_tab))
            .on_action(cx.listener(Self::action_outdent))
            .on_action(cx.listener(Self::action_delete_left))
            .on_action(cx.listener(Self::action_delete_right))
            .on_action(cx.listener(Self::action_delete_word_left))
            .on_action(cx.listener(Self::action_delete_word_right))
            .on_action(cx.listener(Self::action_delete_line_start))
            .on_action(cx.listener(Self::action_delete_line_end))
            .on_action(cx.listener(Self::action_copy))
            .on_action(cx.listener(Self::action_cut))
            .on_action(cx.listener(Self::action_paste))
            .on_action(cx.listener(Self::action_undo))
            .on_action(cx.listener(Self::action_redo))
            .on_action(cx.listener(Self::action_select_all))
            .on_action(cx.listener(Self::action_save))
            .on_action(
                cx.listener(|_, _: &text_actions::ShowCharacterPalette, window, _| {
                    window.show_character_palette();
                }),
            )
            .on_action(cx.listener(|this, _: &text_actions::NavLeft, _, cx| {
                this.buffer.move_left(false);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::NavRight, _, cx| {
                this.buffer.move_right(false);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::SelectLeft, _, cx| {
                this.buffer.move_left(true);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::SelectRight, _, cx| {
                this.buffer.move_right(true);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::NavWordLeft, _, cx| {
                this.buffer.move_word_left(false);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::NavWordRight, _, cx| {
                this.buffer.move_word_right(false);
                this.after_cursor_move(cx);
            }))
            .on_action(
                cx.listener(|this, _: &text_actions::SelectWordLeft, _, cx| {
                    this.buffer.move_word_left(true);
                    this.after_cursor_move(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &text_actions::SelectWordRight, _, cx| {
                    this.buffer.move_word_right(true);
                    this.after_cursor_move(cx);
                }),
            )
            .on_action(cx.listener(|this, _: &text_actions::NavLineStart, _, cx| {
                this.buffer.move_line_start(false);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::NavLineEnd, _, cx| {
                this.buffer.move_line_end(false);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &EditorSelectLineStart, _, cx| {
                this.buffer.move_line_start(true);
                this.after_cursor_move(cx);
            }))
            .on_action(cx.listener(|this, _: &EditorSelectLineEnd, _, cx| {
                this.buffer.move_line_end(true);
                this.after_cursor_move(cx);
            }))
            .on_action(
                cx.listener(|this, _: &text_actions::NavDocumentStart, _, cx| {
                    this.buffer.set_cursor(0, false);
                    this.after_cursor_move(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &text_actions::NavDocumentEnd, _, cx| {
                    this.buffer.set_cursor(this.buffer.as_str().len(), false);
                    this.after_cursor_move(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &text_actions::SelectDocumentStart, _, cx| {
                    this.buffer.set_cursor(0, true);
                    this.after_cursor_move(cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &text_actions::SelectDocumentEnd, _, cx| {
                    this.buffer.set_cursor(this.buffer.as_str().len(), true);
                    this.after_cursor_move(cx);
                }),
            )
            .on_action(cx.listener(|this, _: &text_actions::NavUp, window, cx| {
                this.move_vertical(-1, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::NavDown, window, cx| {
                this.move_vertical(1, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &text_actions::SelectUp, window, cx| {
                this.move_vertical(-1, true, window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &text_actions::SelectDown, window, cx| {
                    this.move_vertical(1, true, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &EditorPageUp, window, cx| {
                let step = -this.page_lines();
                this.move_vertical(step, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorPageDown, window, cx| {
                let step = this.page_lines();
                this.move_vertical(step, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorSelectPageUp, window, cx| {
                let step = -this.page_lines();
                this.move_vertical(step, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorSelectPageDown, window, cx| {
                let step = this.page_lines();
                this.move_vertical(step, true, window, cx);
            }))
            .child(
                canvas(
                    move |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                    move |bounds, hitbox, window, cx| {
                        window.set_cursor_style(CursorStyle::IBeam, &hitbox);
                        window.handle_input(
                            &focus_handle,
                            ElementInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                        {
                            let view_drag = entity.clone();
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase, window, cx| {
                                    if phase == DispatchPhase::Bubble {
                                        view_drag.update(cx, |this, cx| {
                                            this.handle_mouse_move(event, window, cx);
                                        });
                                    }
                                },
                            );
                            let view_up = entity.clone();
                            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                                if phase == DispatchPhase::Bubble {
                                    view_up.update(cx, |this, _| this.handle_mouse_up(event));
                                }
                            });
                        }

                        entity.update(cx, |this, cx| {
                            this.paint_canvas(bounds, is_focused, window, cx);
                        });
                        let _ = &geometry;
                    },
                )
                .size_full(),
            )
    }
}

impl Editor {
    fn paint_canvas(
        &mut self,
        bounds: Bounds<Pixels>,
        is_focused: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = cx.theme().clone();
        let colors = &theme.colors;
        let dark = theme.is_dark;
        let mono_name = theme.metrics.mono_font.clone();
        let base_font = crate::ui::mono_font(mono_name.clone());
        let digit = window
            .text_system()
            .advance(
                window.text_system().resolve_font(&base_font),
                px(FONT_SIZE),
                '0',
            )
            .map_or(px(7.5), |s| s.width);

        let text_hsla = rgb_to_hsla(colors.text);
        let muted_hsla = rgb_to_hsla(colors.text_muted);
        let added_fg = rgb_to_hsla(colors.success);
        let removed_fg = rgb_to_hsla(colors.error);
        let added_bg = rgb_to_hsla(colors.success.opacity(0.14));
        let removed_bg = rgb_to_hsla(colors.error.opacity(0.14));
        let filler_bg = rgb_to_hsla(colors.text_muted.opacity(0.06));
        let active_line_bg = rgb_to_hsla(colors.surface_hover.opacity(0.45));
        let selection_bg = rgb_to_hsla(colors.accent.opacity(0.28));
        let caret_color = rgb_to_hsla(colors.accent);
        let divider_color = rgb_to_hsla(colors.border);
        let gutter_bg = rgb_to_hsla(colors.background);

        let num_width = |max_num: usize| {
            let digits = max_num.max(1).to_string().len();
            digit * digits as f32 + px(16.)
        };

        let total_rows = self.display_row_count().max(1);
        let content_height = px(ROW_HEIGHT) * total_rows as f32;

        // Initial jump to first diff hunk if outside initial viewport.
        if self.pending_scroll_to_first_change {
            self.pending_scroll_to_first_change = false;
            let first = match self.presentation {
                EditorPresentation::Plain => None,
                EditorPresentation::UnifiedDiff => self.full_diff.first_unified_change,
                EditorPresentation::SplitDiff => self.full_diff.first_split_change,
            };
            if let Some(first_row) = first {
                let row_y = px(ROW_HEIGHT) * first_row as f32;
                if row_y + px(ROW_HEIGHT * 2.) > bounds.size.height {
                    self.scroll.y = (px(ROW_HEIGHT) * first_row.saturating_sub(3) as f32)
                        .min((content_height - bounds.size.height).max(Pixels::ZERO));
                }
            }
        }

        // Measure the widest buffer line so horizontal scrolling fits exact glyph advances.
        let widest_shaped_w = self
            .shape_buffer_line_plain(self.buffer.widest_line(), window, cx)
            .width();
        let estimated_max_w = digit * self.buffer.max_display_cols() as f32;
        let max_right_text_w = widest_shaped_w.max(estimated_max_w);
        let max_left_text_w = digit * self.before_max_cols as f32;

        // Compute horizontal layout per presentation.
        let (
            left_pane_bounds,
            left_code_bounds,
            left_gutter_w,
            right_pane_bounds,
            right_code_bounds,
            unified_old_w,
            right_new_w,
            content_width,
            left_content_width,
        ) = match self.presentation {
            EditorPresentation::Plain => {
                let g_w = num_width(self.buffer.line_count());
                let code_left = bounds.left() + g_w;
                let code_bounds = Bounds::new(
                    point(code_left, bounds.top()),
                    size(
                        (bounds.size.width - g_w).max(Pixels::ZERO),
                        bounds.size.height,
                    ),
                );
                let total_w = g_w + px(PLAIN_TEXT_PAD) + max_right_text_w + px(TEXT_END_PADDING);
                (
                    None,
                    None,
                    Pixels::ZERO,
                    bounds,
                    code_bounds,
                    None,
                    g_w,
                    total_w.max(bounds.size.width),
                    Pixels::ZERO,
                )
            }
            EditorPresentation::UnifiedDiff => {
                let old_w = (self.full_diff.max_old_line > 0)
                    .then(|| num_width(self.full_diff.max_old_line));
                let new_w = num_width(self.buffer.line_count());
                let pinned = old_w.unwrap_or_default() + new_w + px(SIGN_WIDTH);
                let code_bounds = Bounds::new(
                    point(bounds.left() + pinned, bounds.top()),
                    size(
                        (bounds.size.width - pinned).max(Pixels::ZERO),
                        bounds.size.height,
                    ),
                );
                let max_any = max_right_text_w.max(max_left_text_w);
                let total_w = pinned + max_any + px(TEXT_END_PADDING);
                (
                    None,
                    None,
                    Pixels::ZERO,
                    bounds,
                    code_bounds,
                    old_w,
                    new_w,
                    total_w.max(bounds.size.width),
                    Pixels::ZERO,
                )
            }
            EditorPresentation::SplitDiff => {
                let half_w = ((bounds.size.width - px(1.)) * 0.5).max(Pixels::ZERO);
                let left_pane = Bounds::new(bounds.origin, size(half_w, bounds.size.height));
                let right_left = bounds.left() + half_w + px(1.);
                let right_pane = Bounds::new(
                    point(right_left, bounds.top()),
                    size(
                        (bounds.right() - right_left).max(Pixels::ZERO),
                        bounds.size.height,
                    ),
                );
                let l_gw = num_width(self.full_diff.max_old_line.max(1));
                let r_gw = num_width(self.buffer.line_count());
                let l_pinned = l_gw + px(SIGN_WIDTH);
                let r_pinned = r_gw + px(SIGN_WIDTH);
                let l_code = Bounds::new(
                    point(left_pane.left() + l_pinned, bounds.top()),
                    size(
                        (left_pane.size.width - l_pinned).max(Pixels::ZERO),
                        bounds.size.height,
                    ),
                );
                let r_code = Bounds::new(
                    point(right_pane.left() + r_pinned, bounds.top()),
                    size(
                        (right_pane.size.width - r_pinned).max(Pixels::ZERO),
                        bounds.size.height,
                    ),
                );
                let r_total = max_right_text_w + px(TEXT_END_PADDING);
                let l_total = max_left_text_w + px(TEXT_END_PADDING);
                (
                    Some(left_pane),
                    Some(l_code),
                    l_gw,
                    right_pane,
                    r_code,
                    None,
                    r_gw,
                    r_total.max(r_code.size.width),
                    l_total.max(l_code.size.width),
                )
            }
        };

        // Reveal cursor when requested.
        let cursor_pt = self.buffer.cursor_point();
        let cursor_display_row = self.display_row_for_buffer_line(cursor_pt.row);
        if self.pending_reveal_cursor {
            self.pending_reveal_cursor = false;
            let row_top = px(ROW_HEIGHT) * cursor_display_row as f32;
            let row_bottom = row_top + px(ROW_HEIGHT);
            if row_top < self.scroll.y {
                self.scroll.y = row_top;
            } else if row_bottom > self.scroll.y + bounds.size.height {
                self.scroll.y = (row_bottom - bounds.size.height).max(Pixels::ZERO);
            }

            let cx_px = px(self.cursor_x_on_line(cursor_pt, window, cx));
            let pad = if self.presentation == EditorPresentation::Plain {
                px(PLAIN_TEXT_PAD)
            } else {
                Pixels::ZERO
            };
            let cursor_doc_x = pad + cx_px;
            let view_w = right_code_bounds.size.width;
            if view_w > px(32.) {
                if cursor_doc_x < self.scroll.x + pad {
                    self.scroll.x = (cursor_doc_x - pad - px(16.)).max(Pixels::ZERO);
                } else if cursor_doc_x + px(20.) > self.scroll.x + view_w {
                    self.scroll.x = cursor_doc_x + px(24.) - view_w;
                }
            }
        }

        // Clamp scroll offsets to current bounds.
        let max_scroll_y = (content_height - bounds.size.height).max(Pixels::ZERO);
        let max_scroll_x = if self.presentation == EditorPresentation::SplitDiff {
            (content_width - right_code_bounds.size.width).max(Pixels::ZERO)
        } else {
            (content_width - bounds.size.width).max(Pixels::ZERO)
        };
        let max_left_scroll_x = left_code_bounds.map_or(Pixels::ZERO, |b| {
            (left_content_width - b.size.width).max(Pixels::ZERO)
        });
        self.scroll.y = self.scroll.y.clamp(Pixels::ZERO, max_scroll_y);
        self.scroll.x = self.scroll.x.clamp(Pixels::ZERO, max_scroll_x);
        self.left_scroll_x = self.left_scroll_x.clamp(Pixels::ZERO, max_left_scroll_x);

        let first_visible = ((f32::from(self.scroll.y) / ROW_HEIGHT).floor() as usize)
            .min(total_rows.saturating_sub(1));
        let visible_capacity = (f32::from(bounds.size.height) / ROW_HEIGHT).ceil() as usize + 2;
        let end_visible = (first_visible + visible_capacity).min(total_rows);

        // Prepare incremental syntax highlights up to the bottom visible buffer line.
        let max_visible_buf_line = self.buffer_line_near_display_row(end_visible.saturating_sub(1));
        self.highlighter
            .prepare(&self.buffer, max_visible_buf_line, dark);

        let mut painted_rows = Vec::with_capacity((end_visible - first_visible) * 2);
        let sel_range = self.buffer.selected_range();
        let marked_range = self.buffer.marked_range();
        let mut caret_screen_bounds = None;

        // Helper closure to paint a right-aligned line number in a gutter.
        let paint_gutter_num = |num: Option<usize>,
                                x: Pixels,
                                width: Pixels,
                                y: Pixels,
                                window: &mut Window,
                                cx: &mut App| {
            let Some(n) = num else { return };
            let s: SharedString = n.to_string().into();
            let runs = build_text_runs(s.len(), &base_font, muted_hsla, &[]);
            let shaped = window.text_system().shape_line(s, px(FONT_SIZE), &runs);
            let num_x = (x + width - px(8.) - shaped.width()).max(x + px(2.));
            let _ = shaped.paint(
                point(num_x, y),
                px(ROW_HEIGHT),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        };

        let paint_sign = |sign: &'static str,
                          color: Hsla,
                          x: Pixels,
                          y: Pixels,
                          window: &mut Window,
                          cx: &mut App| {
            if sign == " " {
                return;
            }
            let s: SharedString = sign.into();
            let runs = build_text_runs(s.len(), &base_font, color, &[]);
            let shaped = window.text_system().shape_line(s, px(FONT_SIZE), &runs);
            let _ = shaped.paint(
                point(x + px(2.), y),
                px(ROW_HEIGHT),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        };

        window.with_content_mask(Some(content_mask(bounds)), |window| {
            for row_ix in first_visible..end_visible {
                let row_y = bounds.top() + px(ROW_HEIGHT) * row_ix as f32 - self.scroll.y;

                match self.presentation {
                    EditorPresentation::Plain => {
                        let buf_line = row_ix;
                        let is_active =
                            !self.read_only && sel_range.is_empty() && cursor_pt.row == buf_line;
                        if is_active {
                            window.paint_quad(
                                PaintQuad::new(Bounds::new(
                                    point(bounds.left(), row_y),
                                    size(bounds.size.width, px(ROW_HEIGHT)),
                                ))
                                .background(active_line_bg),
                            );
                        }
                        paint_gutter_num(
                            Some(buf_line + 1),
                            bounds.left(),
                            right_new_w,
                            row_y,
                            window,
                            cx,
                        );
                        let code_origin_x =
                            right_code_bounds.left() + px(PLAIN_TEXT_PAD) - self.scroll.x;
                        let painted = self.paint_buffer_line(
                            row_ix,
                            buf_line,
                            code_origin_x,
                            row_y,
                            right_code_bounds,
                            &base_font,
                            text_hsla,
                            selection_bg,
                            caret_color,
                            is_focused,
                            &sel_range,
                            marked_range.as_ref(),
                            &mut caret_screen_bounds,
                            window,
                            cx,
                        );
                        painted_rows.push(painted);
                    }
                    EditorPresentation::UnifiedDiff => match &self.full_diff.unified[row_ix] {
                        FullUnifiedRow::Removed { old_line, text } => {
                            let old_num = *old_line;
                            let raw_text = text.clone();
                            let row_rect = Bounds::new(
                                point(bounds.left(), row_y),
                                size(bounds.size.width, px(ROW_HEIGHT)),
                            );
                            window.paint_quad(PaintQuad::new(row_rect).background(removed_bg));

                            let mut gx = bounds.left();
                            if let Some(ow) = unified_old_w {
                                paint_gutter_num(Some(old_num), gx, ow, row_y, window, cx);
                                gx += ow;
                            }
                            gx += right_new_w;
                            paint_sign("-", removed_fg, gx, row_y, window, cx);

                            let code_origin_x = right_code_bounds.left() - self.scroll.x;
                            let expanded: SharedString = expand_tabs(&raw_text).into_owned().into();
                            let hl = self
                                .before_highlights
                                .as_ref()
                                .map_or(&[][..], |h| h.line(old_num));
                            let runs = build_text_runs(expanded.len(), &base_font, text_hsla, hl);
                            let shaped = window.text_system().shape_line(
                                expanded.clone(),
                                px(FONT_SIZE),
                                &runs,
                            );

                            window.with_content_mask(
                                Some(content_mask(right_code_bounds)),
                                |window| {
                                    self.paint_aux_row_selection(
                                        AuxSide::UnifiedRemoved,
                                        row_ix,
                                        &shaped,
                                        code_origin_x,
                                        row_y,
                                        selection_bg,
                                        window,
                                    );
                                    let _ = shaped.paint(
                                        point(code_origin_x, row_y),
                                        px(ROW_HEIGHT),
                                        TextAlign::Left,
                                        None,
                                        window,
                                        cx,
                                    );
                                },
                            );
                            painted_rows.push(PaintedRow {
                                display_row: row_ix,
                                buffer_line: None,
                                aux_side: Some(AuxSide::UnifiedRemoved),
                                #[cfg(test)]
                                raw_text,
                                #[cfg(test)]
                                display_text: expanded,
                                code_origin_x,
                                shaped,
                            });
                        }
                        FullUnifiedRow::Editable {
                            old_line,
                            new_line,
                            kind,
                        } => {
                            let buf_line = *new_line - 1;
                            let old_num = *old_line;
                            let kind = *kind;
                            let row_rect = Bounds::new(
                                point(bounds.left(), row_y),
                                size(bounds.size.width, px(ROW_HEIGHT)),
                            );
                            if kind == LineKind::Added {
                                window.paint_quad(PaintQuad::new(row_rect).background(added_bg));
                            } else if !self.read_only
                                && sel_range.is_empty()
                                && self.aux_selection.is_none()
                                && cursor_pt.row == buf_line
                            {
                                window.paint_quad(
                                    PaintQuad::new(row_rect).background(active_line_bg),
                                );
                            }

                            let mut gx = bounds.left();
                            if let Some(ow) = unified_old_w {
                                paint_gutter_num(old_num, gx, ow, row_y, window, cx);
                                gx += ow;
                            }
                            paint_gutter_num(Some(*new_line), gx, right_new_w, row_y, window, cx);
                            gx += right_new_w;
                            if kind == LineKind::Added {
                                paint_sign("+", added_fg, gx, row_y, window, cx);
                            }

                            let code_origin_x = right_code_bounds.left() - self.scroll.x;
                            let painted = self.paint_buffer_line(
                                row_ix,
                                buf_line,
                                code_origin_x,
                                row_y,
                                right_code_bounds,
                                &base_font,
                                text_hsla,
                                selection_bg,
                                caret_color,
                                is_focused,
                                &sel_range,
                                marked_range.as_ref(),
                                &mut caret_screen_bounds,
                                window,
                                cx,
                            );
                            painted_rows.push(painted);
                        }
                    },
                    EditorPresentation::SplitDiff => {
                        let split_row = self.full_diff.split[row_ix].clone();
                        let left_pane = left_pane_bounds.unwrap();
                        let left_code = left_code_bounds.unwrap();

                        // Left (`before`, read-only) side.
                        let left_rect = Bounds::new(
                            point(left_pane.left(), row_y),
                            size(left_pane.size.width, px(ROW_HEIGHT)),
                        );
                        match &split_row.left {
                            None => {
                                window.paint_quad(PaintQuad::new(left_rect).background(filler_bg));
                            }
                            Some(side) => {
                                if side.kind == LineKind::Removed {
                                    window.paint_quad(
                                        PaintQuad::new(left_rect).background(removed_bg),
                                    );
                                }
                                paint_gutter_num(
                                    Some(side.number),
                                    left_pane.left(),
                                    left_gutter_w,
                                    row_y,
                                    window,
                                    cx,
                                );
                                if side.kind == LineKind::Removed {
                                    paint_sign(
                                        "-",
                                        removed_fg,
                                        left_pane.left() + left_gutter_w,
                                        row_y,
                                        window,
                                        cx,
                                    );
                                }
                                let l_origin_x = left_code.left() - self.left_scroll_x;
                                let expanded: SharedString =
                                    expand_tabs(&side.text).into_owned().into();
                                let hl = self
                                    .before_highlights
                                    .as_ref()
                                    .map_or(&[][..], |h| h.line(side.number));
                                let runs =
                                    build_text_runs(expanded.len(), &base_font, text_hsla, hl);
                                let shaped = window.text_system().shape_line(
                                    expanded.clone(),
                                    px(FONT_SIZE),
                                    &runs,
                                );
                                window.with_content_mask(Some(content_mask(left_code)), |window| {
                                    self.paint_aux_row_selection(
                                        AuxSide::SplitLeft,
                                        row_ix,
                                        &shaped,
                                        l_origin_x,
                                        row_y,
                                        selection_bg,
                                        window,
                                    );
                                    let _ = shaped.paint(
                                        point(l_origin_x, row_y),
                                        px(ROW_HEIGHT),
                                        TextAlign::Left,
                                        None,
                                        window,
                                        cx,
                                    );
                                });
                                painted_rows.push(PaintedRow {
                                    display_row: row_ix,
                                    buffer_line: None,
                                    aux_side: Some(AuxSide::SplitLeft),
                                    #[cfg(test)]
                                    raw_text: side.text.clone(),
                                    #[cfg(test)]
                                    display_text: expanded,
                                    code_origin_x: l_origin_x,
                                    shaped,
                                });
                            }
                        }

                        // Right (`after`, editable) side.
                        let right_rect = Bounds::new(
                            point(right_pane_bounds.left(), row_y),
                            size(right_pane_bounds.size.width, px(ROW_HEIGHT)),
                        );
                        match split_row.right {
                            None => {
                                window.paint_quad(PaintQuad::new(right_rect).background(filler_bg));
                            }
                            Some((new_num, kind)) => {
                                let buf_line = new_num - 1;
                                if kind == LineKind::Added {
                                    window.paint_quad(
                                        PaintQuad::new(right_rect).background(added_bg),
                                    );
                                } else if !self.read_only
                                    && sel_range.is_empty()
                                    && self.aux_selection.is_none()
                                    && cursor_pt.row == buf_line
                                {
                                    window.paint_quad(
                                        PaintQuad::new(right_rect).background(active_line_bg),
                                    );
                                }
                                paint_gutter_num(
                                    Some(new_num),
                                    right_pane_bounds.left(),
                                    right_new_w,
                                    row_y,
                                    window,
                                    cx,
                                );
                                if kind == LineKind::Added {
                                    paint_sign(
                                        "+",
                                        added_fg,
                                        right_pane_bounds.left() + right_new_w,
                                        row_y,
                                        window,
                                        cx,
                                    );
                                }
                                let r_origin_x = right_code_bounds.left() - self.scroll.x;
                                let painted = self.paint_buffer_line(
                                    row_ix,
                                    buf_line,
                                    r_origin_x,
                                    row_y,
                                    right_code_bounds,
                                    &base_font,
                                    text_hsla,
                                    selection_bg,
                                    caret_color,
                                    is_focused,
                                    &sel_range,
                                    marked_range.as_ref(),
                                    &mut caret_screen_bounds,
                                    window,
                                    cx,
                                );
                                painted_rows.push(painted);
                            }
                        }
                    }
                }
            }

            // Center divider in SplitDiff.
            if let Some(left_pane) = left_pane_bounds {
                window.paint_quad(
                    PaintQuad::new(Bounds::new(
                        point(left_pane.right(), bounds.top()),
                        size(px(1.), bounds.size.height),
                    ))
                    .background(divider_color),
                );
            } else {
                // Subtle gutter separator in Plain mode.
                if self.presentation == EditorPresentation::Plain {
                    window.paint_quad(
                        PaintQuad::new(Bounds::new(
                            point(right_code_bounds.left(), bounds.top()),
                            size(px(1.), bounds.size.height),
                        ))
                        .background(divider_color.opacity(0.4)),
                    );
                }
                let _ = gutter_bg;
            }

            // Vertical scrollbar thumb when content exceeds viewport height.
            if content_height > bounds.size.height + px(1.) && bounds.size.height > px(24.) {
                let ratio = f32::from(bounds.size.height) / f32::from(content_height);
                let thumb_h = (bounds.size.height * ratio).max(px(24.));
                let track_travel = bounds.size.height - thumb_h;
                let scroll_progress = if max_scroll_y > Pixels::ZERO {
                    f32::from(self.scroll.y) / f32::from(max_scroll_y)
                } else {
                    0.
                };
                let thumb_y = bounds.top() + track_travel * scroll_progress;
                window.paint_quad(
                    PaintQuad::new(Bounds::new(
                        point(bounds.right() - px(7.), thumb_y),
                        size(px(5.), thumb_h),
                    ))
                    .corner_radii(gpui::Corners::all(px(2.5)))
                    .background(muted_hsla.opacity(0.32)),
                );
            }
        });

        let _ = caret_screen_bounds;
        *self.geometry.borrow_mut() = FrameGeometry {
            bounds,
            right_code_bounds,
            left_pane_bounds,
            left_code_bounds,
            content_width,
            left_content_width,
            content_height,
            rows: painted_rows,
        };
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_buffer_line(
        &self,
        display_row: usize,
        buf_line: usize,
        code_origin_x: Pixels,
        row_y: Pixels,
        clip_bounds: Bounds<Pixels>,
        base_font: &Font,
        text_hsla: Hsla,
        selection_bg: Hsla,
        caret_color: Hsla,
        is_focused: bool,
        sel_range: &Range<usize>,
        marked_range: Option<&Range<usize>>,
        caret_out: &mut Option<Bounds<Pixels>>,
        window: &mut Window,
        cx: &mut App,
    ) -> PaintedRow {
        let line_byte_range = self.buffer.line_range(buf_line);
        let raw_text = self.buffer.line(buf_line).to_owned();
        let expanded: SharedString = expand_tabs(&raw_text).into_owned().into();
        let hl = self.highlighter.line(buf_line);
        let runs = build_text_runs(expanded.len(), base_font, text_hsla, hl);
        let shaped = window
            .text_system()
            .shape_line(expanded.clone(), px(FONT_SIZE), &runs);

        window.with_content_mask(Some(content_mask(clip_bounds)), |window| {
            // Paint buffer selection overlapping this line.
            if !sel_range.is_empty() && self.aux_selection.is_none() {
                let line_end_with_nl = if buf_line + 1 < self.buffer.line_count() {
                    line_byte_range.end + 1
                } else {
                    line_byte_range.end
                };
                if sel_range.start < line_end_with_nl && sel_range.end > line_byte_range.start {
                    let local_start = sel_range
                        .start
                        .saturating_sub(line_byte_range.start)
                        .min(raw_text.len());
                    let local_end = sel_range
                        .end
                        .saturating_sub(line_byte_range.start)
                        .min(raw_text.len());
                    let disp_start = buffer_col_to_display(&raw_text, local_start);
                    let disp_end = buffer_col_to_display(&raw_text, local_end);
                    let x0 = shaped_x_for_byte(&shaped, disp_start);
                    let mut x1 = shaped_x_for_byte(&shaped, disp_end);
                    if sel_range.end > line_byte_range.end {
                        x1 += px(6.);
                    }
                    if x1 > x0 {
                        window.paint_quad(
                            PaintQuad::new(Bounds::new(
                                point(code_origin_x + x0, row_y),
                                size(x1 - x0, px(ROW_HEIGHT)),
                            ))
                            .background(selection_bg),
                        );
                    }
                }
            }

            let _ = shaped.paint(
                point(code_origin_x, row_y),
                px(ROW_HEIGHT),
                TextAlign::Left,
                None,
                window,
                cx,
            );

            // Paint IME marked composition underline if active on this line.
            if let Some(marked) = marked_range
                && marked.start < line_byte_range.end
                && marked.end > line_byte_range.start
            {
                let m_start = buffer_col_to_display(
                    &raw_text,
                    marked.start.saturating_sub(line_byte_range.start),
                );
                let m_end = buffer_col_to_display(
                    &raw_text,
                    marked
                        .end
                        .saturating_sub(line_byte_range.start)
                        .min(raw_text.len()),
                );
                let mx0 = shaped_x_for_byte(&shaped, m_start);
                let mx1 = shaped_x_for_byte(&shaped, m_end);
                if mx1 > mx0 {
                    let _ = UnderlineStyle {
                        thickness: px(1.),
                        color: Some(text_hsla),
                        wavy: false,
                    };
                    window.paint_quad(
                        PaintQuad::new(Bounds::new(
                            point(code_origin_x + mx0, row_y + px(ROW_HEIGHT - 2.)),
                            size(mx1 - mx0, px(1.5)),
                        ))
                        .background(caret_color),
                    );
                }
            }

            // Paint blinking caret if cursor is on this line.
            let cursor_pt = self.buffer.cursor_point();
            if !self.read_only && self.aux_selection.is_none() && cursor_pt.row == buf_line {
                let disp_col = buffer_col_to_display(&raw_text, cursor_pt.column);
                let cx_off = shaped_x_for_byte(&shaped, disp_col);
                let c_bounds = Bounds::new(
                    point(code_origin_x + cx_off, row_y + px(2.)),
                    size(px(2.), px(ROW_HEIGHT - 4.)),
                );
                *caret_out = Some(c_bounds);
                if is_focused && self.caret_visible {
                    window.paint_quad(PaintQuad::new(c_bounds).background(caret_color));
                } else if !is_focused {
                    window.paint_quad(
                        PaintQuad::new(Bounds::new(
                            point(code_origin_x + cx_off, row_y + px(2.)),
                            size(px(1.5), px(ROW_HEIGHT - 4.)),
                        ))
                        .background(caret_color.opacity(0.35)),
                    );
                }
            }
        });

        let _ = TextSelectionKind::Word;
        PaintedRow {
            display_row,
            buffer_line: Some(buf_line),
            aux_side: None,
            #[cfg(test)]
            raw_text,
            #[cfg(test)]
            display_text: expanded,
            code_origin_x,
            shaped,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_aux_row_selection(
        &self,
        side: AuxSide,
        display_row: usize,
        shaped: &ShapedLine,
        code_origin_x: Pixels,
        row_y: Pixels,
        selection_bg: Hsla,
        window: &mut Window,
    ) {
        let Some(aux) = &self.aux_selection else {
            return;
        };
        if aux.side != side || aux.is_empty() {
            return;
        }
        let ((s_row, s_col), (e_row, e_col)) = aux.ordered();
        if display_row < s_row || display_row > e_row {
            return;
        }
        let c0 = if display_row == s_row {
            s_col.min(shaped.len())
        } else {
            0
        };
        let c1 = if display_row == e_row {
            e_col.min(shaped.len())
        } else {
            shaped.len()
        };
        let x0 = shaped_x_for_byte(shaped, c0);
        let mut x1 = shaped_x_for_byte(shaped, c1);
        if display_row < e_row {
            x1 += px(6.);
        }
        if x1 > x0 {
            window.paint_quad(
                PaintQuad::new(Bounds::new(
                    point(code_origin_x + x0, row_y),
                    size(x1 - x0, px(ROW_HEIGHT)),
                ))
                .background(selection_bg),
            );
        }
    }
}
