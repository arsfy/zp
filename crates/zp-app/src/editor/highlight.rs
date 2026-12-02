//! Incremental, checkpointed syntax highlighting for [`super::Editor`].
//!
//! Unlike streaming Markdown blocks (which only append), code editor edits happen anywhere
//! in a file. Keeping a parser checkpoint every 64 lines lets edits in the middle of a
//! file re-highlight only from the nearest preceding checkpoint down to the bottom of the
//! viewport, synchronously and without a plain-text flash frame.

use std::ops::Range;

use gpui::{Font, FontStyle, HighlightStyle, Hsla, TextRun};
use syntect::highlighting::{HighlightIterator, HighlightState, Highlighter};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference};

use super::buffer::{TextBuffer, buffer_col_to_display};
use crate::markdown::highlight::{
    MAX_HIGHLIGHTED_BYTES, SYNTAXES, syntax_for, theme, to_highlight,
};

const CHECKPOINT_STRIDE: usize = 64;

pub type LineHighlights = Vec<(Range<usize>, HighlightStyle)>;

/// Incremental line-by-line highlighter for an editable [`TextBuffer`].
pub struct EditorHighlighter {
    syntax: Option<&'static SyntaxReference>,
    dark: bool,
    /// Checkpoint `k` holds `(ParseState, HighlightState)` right before line
    /// `k * CHECKPOINT_STRIDE`.
    checkpoints: Vec<(ParseState, HighlightState)>,
    lines: Vec<LineHighlights>,
    valid_lines: usize,
}

impl EditorHighlighter {
    pub fn new(path_hint: Option<&str>, dark: bool) -> Self {
        Self {
            syntax: path_hint.and_then(syntax_for),
            dark,
            checkpoints: Vec::new(),
            lines: Vec::new(),
            valid_lines: 0,
        }
    }

    pub fn set_path(&mut self, path_hint: Option<&str>) {
        let next = path_hint.and_then(syntax_for);
        let changed = match (self.syntax, next) {
            (Some(a), Some(b)) => a.name != b.name,
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.syntax = next;
            self.reset();
        }
    }

    pub fn invalidate_from(&mut self, line: usize) {
        self.valid_lines = self.valid_lines.min(line);
        let keep_checkpoints = (self.valid_lines / CHECKPOINT_STRIDE) + 1;
        if self.checkpoints.len() > keep_checkpoints {
            self.checkpoints.truncate(keep_checkpoints);
        }
    }

    pub fn reset(&mut self) {
        self.checkpoints.clear();
        self.lines.clear();
        self.valid_lines = 0;
    }

    /// Ensures lines `0..=up_to_line` are highlighted for `dark`.
    pub fn prepare(&mut self, buffer: &TextBuffer, up_to_line: usize, dark: bool) {
        if self.dark != dark {
            self.dark = dark;
            self.reset();
        }
        let Some(syntax) = self.syntax else {
            return;
        };
        if buffer.as_str().len() > MAX_HIGHLIGHTED_BYTES {
            self.lines.clear();
            self.valid_lines = 0;
            return;
        }

        let total = buffer.line_count();
        let target = (up_to_line + 1).min(total);
        if self.valid_lines >= target && self.lines.len() >= target {
            return;
        }

        let theme = theme(self.dark);
        let highlighter = Highlighter::new(theme);
        let default_fg = theme.settings.foreground;

        if self.checkpoints.is_empty() {
            self.checkpoints.push((
                ParseState::new(syntax),
                HighlightState::new(&highlighter, ScopeStack::new()),
            ));
        }

        let cp_idx = (self.valid_lines / CHECKPOINT_STRIDE).min(self.checkpoints.len() - 1);
        let start_line = cp_idx * CHECKPOINT_STRIDE;
        self.checkpoints.truncate(cp_idx + 1);
        let (mut parse, mut state) = self.checkpoints[cp_idx].clone();

        if self.lines.len() < target {
            self.lines.resize_with(target, Vec::new);
        }

        let mut line_buf = String::with_capacity(128);
        for row in start_line..target {
            if row > start_line && row.is_multiple_of(CHECKPOINT_STRIDE) {
                self.checkpoints.push((parse.clone(), state.clone()));
            }
            let raw = buffer.line(row);
            line_buf.clear();
            line_buf.push_str(raw);
            line_buf.push('\n');

            let spans = &mut self.lines[row];
            spans.clear();

            if let Ok(ops) = parse.parse_line(&line_buf, &SYNTAXES) {
                let mut byte_pos = 0usize;
                for (style, piece) in
                    HighlightIterator::new(&mut state, &ops, &line_buf, &highlighter)
                {
                    let from = byte_pos.min(raw.len());
                    byte_pos += piece.len();
                    let to = byte_pos.min(raw.len());
                    if from < to
                        && !raw[from..to].trim().is_empty()
                        && let Some(hl) = to_highlight(style, default_fg)
                    {
                        let disp_from = buffer_col_to_display(raw, from);
                        let disp_to = buffer_col_to_display(raw, to);
                        if disp_from < disp_to {
                            spans.push((disp_from..disp_to, hl));
                        }
                    }
                }
            }
        }

        if target.is_multiple_of(CHECKPOINT_STRIDE)
            && self.checkpoints.len() == target / CHECKPOINT_STRIDE
        {
            self.checkpoints.push((parse, state));
        }
        self.valid_lines = target;
    }

    pub fn line(&self, row: usize) -> &[(Range<usize>, HighlightStyle)] {
        if row < self.valid_lines {
            self.lines.get(row).map_or(&[], Vec::as_slice)
        } else {
            &[]
        }
    }
}

/// Precomputed per-line highlights for a read-only snapshot (`before` side of a diff).
pub struct SnapshotHighlights {
    dark: bool,
    lines: Vec<LineHighlights>,
}

impl SnapshotHighlights {
    pub fn compute(path_hint: Option<&str>, raw_text: &str, dark: bool) -> Option<Self> {
        let syntax = syntax_for(path_hint?)?;
        if raw_text.len() > MAX_HIGHLIGHTED_BYTES {
            return None;
        }
        let normalized = if raw_text.contains('\r') {
            std::borrow::Cow::Owned(raw_text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            std::borrow::Cow::Borrowed(raw_text)
        };
        let theme = theme(dark);
        let highlighter = Highlighter::new(theme);
        let default_fg = theme.settings.foreground;
        let mut parse = ParseState::new(syntax);
        let mut state = HighlightState::new(&highlighter, ScopeStack::new());
        let mut lines = Vec::new();

        for line_with_nl in syntect::util::LinesWithEndings::from(normalized.as_ref()) {
            let raw = line_with_nl.strip_suffix('\n').unwrap_or(line_with_nl);
            let mut spans = Vec::new();
            if let Ok(ops) = parse.parse_line(line_with_nl, &SYNTAXES) {
                let mut byte_pos = 0usize;
                for (style, piece) in
                    HighlightIterator::new(&mut state, &ops, line_with_nl, &highlighter)
                {
                    let from = byte_pos.min(raw.len());
                    byte_pos += piece.len();
                    let to = byte_pos.min(raw.len());
                    if from < to
                        && !raw[from..to].trim().is_empty()
                        && let Some(hl) = to_highlight(style, default_fg)
                    {
                        let disp_from = buffer_col_to_display(raw, from);
                        let disp_to = buffer_col_to_display(raw, to);
                        if disp_from < disp_to {
                            spans.push((disp_from..disp_to, hl));
                        }
                    }
                }
            }
            lines.push(spans);
        }

        Some(Self { dark, lines })
    }

    pub fn is_dark(&self) -> bool {
        self.dark
    }

    /// 1-based line highlights.
    pub fn line(&self, one_based: usize) -> &[(Range<usize>, HighlightStyle)] {
        one_based
            .checked_sub(1)
            .and_then(|ix| self.lines.get(ix))
            .map_or(&[], Vec::as_slice)
    }
}

/// Converts a display line and sorted non-overlapping highlight spans into [`TextRun`]s
/// for [`gpui::WindowTextSystem::shape_line`].
pub fn build_text_runs(
    display_len: usize,
    base_font: &Font,
    default_color: Hsla,
    highlights: &[(Range<usize>, HighlightStyle)],
) -> Vec<TextRun> {
    if display_len == 0 {
        return vec![TextRun {
            len: 0,
            font: base_font.clone(),
            color: default_color,
            background_color: None,
            underline: None,
            strikethrough: None,
            letter_spacing: None,
        }];
    }
    if highlights.is_empty() {
        return vec![TextRun {
            len: display_len,
            font: base_font.clone(),
            color: default_color,
            background_color: None,
            underline: None,
            strikethrough: None,
            letter_spacing: None,
        }];
    }

    let mut runs = Vec::with_capacity(highlights.len() * 2 + 1);
    let mut cursor = 0usize;
    for (range, hl) in highlights {
        let start = range.start.min(display_len);
        let end = range.end.min(display_len);
        if end <= cursor || start >= end {
            continue;
        }
        let start = start.max(cursor);
        if start > cursor {
            runs.push(TextRun {
                len: start - cursor,
                font: base_font.clone(),
                color: default_color,
                background_color: None,
                underline: None,
                strikethrough: None,
                letter_spacing: None,
            });
        }
        let mut font = base_font.clone();
        if let Some(weight) = hl.font_weight {
            font.weight = weight;
        }
        if let Some(FontStyle::Italic) = hl.font_style {
            font.style = FontStyle::Italic;
        }
        runs.push(TextRun {
            len: end - start,
            font,
            color: hl.color.unwrap_or(default_color),
            background_color: hl.background_color,
            underline: hl.underline,
            strikethrough: hl.strikethrough,
            letter_spacing: None,
        });
        cursor = end;
    }
    if cursor < display_len {
        runs.push(TextRun {
            len: display_len - cursor,
            font: base_font.clone(),
            color: default_color,
            background_color: None,
            underline: None,
            strikethrough: None,
            letter_spacing: None,
        });
    }
    runs
}
