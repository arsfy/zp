//! Line diffs of text files, as unified hunks or side-by-side rows.

use std::time::Duration;

use similar::{ChangeTag, TextDiff};

/// Lines of unchanged context around each change in a hunk.
pub const DEFAULT_CONTEXT: usize = 3;

/// Inputs larger than this are not diffed line by line (summarized instead).
pub const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;

/// Gives up on a minimal diff after this long (the result is still correct, just
/// coarser).
const DIFF_DEADLINE: Duration = Duration::from_millis(500);

/// What a diff line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

/// One line of a hunk. Line numbers are 1-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// Line number in the old version (context and removed lines).
    pub old: Option<usize>,
    /// Line number in the new version (context and added lines).
    pub new: Option<usize>,
    /// The text, without the line ending.
    pub text: String,
}

/// A run of changes with surrounding context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// First old line (1-based; 0 for an empty old side).
    pub old_start: usize,
    pub old_len: usize,
    /// First new line (1-based; 0 for an empty new side).
    pub new_start: usize,
    pub new_len: usize,
    pub lines: Vec<DiffLine>,
}

impl Hunk {
    /// `@@ -a,b +c,d @@`.
    pub fn header(&self) -> String {
        format!(
            "@@ -{},{} +{},{} @@",
            self.old_start, self.old_len, self.new_start, self.new_len
        )
    }
}

/// One side of a side-by-side row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideLine {
    pub number: usize,
    pub kind: LineKind,
    pub text: String,
}

/// A row of a side-by-side diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitRow {
    /// Start of a hunk (index into [`FileDiff::hunks`]).
    Header(usize),
    /// Old and new lines side by side; a side is empty where lines were only added or
    /// only removed.
    Lines {
        left: Option<SideLine>,
        right: Option<SideLine>,
    },
}

/// The difference between two versions of a text file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileDiff {
    pub hunks: Vec<Hunk>,
    /// Lines added.
    pub added: usize,
    /// Lines removed.
    pub removed: usize,
    /// The inputs were too large to diff by line.
    pub too_large: bool,
}

impl FileDiff {
    /// Diffs `before` (`None`: the file did not exist) against `after` (`None`: deleted).
    pub fn compute(before: Option<&str>, after: Option<&str>, context: usize) -> Self {
        let old = before.unwrap_or_default();
        let new = after.unwrap_or_default();
        if old.len() + new.len() > MAX_DIFF_BYTES {
            return Self {
                too_large: true,
                ..Self::default()
            };
        }
        let diff = TextDiff::configure()
            .timeout(DIFF_DEADLINE)
            .diff_lines(old, new);
        let mut result = Self::default();
        for group in diff.grouped_ops(context) {
            let (Some(first), Some(last)) = (group.first(), group.last()) else {
                continue;
            };
            let old_range = first.old_range().start..last.old_range().end;
            let new_range = first.new_range().start..last.new_range().end;
            let mut hunk = Hunk {
                old_start: if old_range.is_empty() {
                    old_range.start
                } else {
                    old_range.start + 1
                },
                old_len: old_range.len(),
                new_start: if new_range.is_empty() {
                    new_range.start
                } else {
                    new_range.start + 1
                },
                new_len: new_range.len(),
                lines: Vec::new(),
            };
            for op in &group {
                for change in diff.iter_changes(op) {
                    let kind = match change.tag() {
                        ChangeTag::Equal => LineKind::Context,
                        ChangeTag::Insert => {
                            result.added += 1;
                            LineKind::Added
                        }
                        ChangeTag::Delete => {
                            result.removed += 1;
                            LineKind::Removed
                        }
                    };
                    hunk.lines.push(DiffLine {
                        kind,
                        old: change.old_index().map(|i| i + 1),
                        new: change.new_index().map(|i| i + 1),
                        text: strip_newline(change.value()).to_owned(),
                    });
                }
            }
            result.hunks.push(hunk);
        }
        result
    }

    /// Whether the versions are identical.
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty() && !self.too_large
    }

    /// Number of lines over all hunks.
    pub fn line_count(&self) -> usize {
        self.hunks.iter().map(|hunk| hunk.lines.len()).sum()
    }

    /// Side-by-side rows: context on both sides, removed lines paired with the added
    /// lines that replace them.
    pub fn split_rows(&self) -> Vec<SplitRow> {
        let mut rows = Vec::new();
        for (index, hunk) in self.hunks.iter().enumerate() {
            rows.push(SplitRow::Header(index));
            let mut removed: Vec<SideLine> = Vec::new();
            let mut added: Vec<SideLine> = Vec::new();
            let flush = |rows: &mut Vec<SplitRow>,
                         removed: &mut Vec<SideLine>,
                         added: &mut Vec<SideLine>| {
                let count = removed.len().max(added.len());
                let mut left = removed.drain(..);
                let mut right = added.drain(..);
                for _ in 0..count {
                    rows.push(SplitRow::Lines {
                        left: left.next(),
                        right: right.next(),
                    });
                }
            };
            for line in &hunk.lines {
                match line.kind {
                    LineKind::Removed => removed.push(SideLine {
                        number: line.old.unwrap_or_default(),
                        kind: LineKind::Removed,
                        text: line.text.clone(),
                    }),
                    LineKind::Added => added.push(SideLine {
                        number: line.new.unwrap_or_default(),
                        kind: LineKind::Added,
                        text: line.text.clone(),
                    }),
                    LineKind::Context => {
                        flush(&mut rows, &mut removed, &mut added);
                        rows.push(SplitRow::Lines {
                            left: Some(SideLine {
                                number: line.old.unwrap_or_default(),
                                kind: LineKind::Context,
                                text: line.text.clone(),
                            }),
                            right: Some(SideLine {
                                number: line.new.unwrap_or_default(),
                                kind: LineKind::Context,
                                text: line.text.clone(),
                            }),
                        });
                    }
                }
            }
            flush(&mut rows, &mut removed, &mut added);
        }
        rows
    }

    /// The diff as unified-diff text (without file headers).
    pub fn unified_text(&self) -> String {
        let mut out = String::new();
        for hunk in &self.hunks {
            out.push_str(&hunk.header());
            out.push('\n');
            for line in &hunk.lines {
                out.push(match line.kind {
                    LineKind::Context => ' ',
                    LineKind::Added => '+',
                    LineKind::Removed => '-',
                });
                out.push_str(&line.text);
                out.push('\n');
            }
        }
        out
    }
}

/// `(added, removed)` line counts between two versions.
pub fn line_stats(before: Option<&str>, after: Option<&str>) -> (usize, usize) {
    let diff = FileDiff::compute(before, after, 0);
    (diff.added, diff.removed)
}

/// One row of a full-file unified diff, backing an editable buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FullUnifiedRow {
    /// A removed line from `before` (1-based `old_line`), shown read-only inline.
    Removed { old_line: usize, text: String },
    /// A live line of the editable `after` buffer (1-based `new_line`).
    Editable {
        old_line: Option<usize>,
        new_line: usize,
        kind: LineKind,
    },
}

/// One row of a full-file side-by-side diff, backing an editable right-hand buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullSplitRow {
    /// Left (`before`) line, or `None` when filler space aligns added lines on the right.
    pub left: Option<SideLine>,
    /// Right (`after`) 1-based buffer line and its diff kind, or `None` when filler space
    /// aligns removed lines on the left.
    pub right: Option<(usize, LineKind)>,
    /// 0-based `after` buffer line to snap the cursor to if the user clicks a right-side filler.
    pub snap_new_line: usize,
}

/// Full-document diff between `before` and an editable `after` buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FullDiff {
    pub unified: Vec<FullUnifiedRow>,
    pub split: Vec<FullSplitRow>,
    /// Maps 0-based `after` buffer line -> index in `unified`.
    pub unified_line_row: Vec<usize>,
    /// Maps 0-based `after` buffer line -> index in `split`.
    pub split_line_row: Vec<usize>,
    pub first_unified_change: Option<usize>,
    pub first_split_change: Option<usize>,
    pub added: usize,
    pub removed: usize,
    pub max_old_line: usize,
    pub max_new_line: usize,
}

impl FullDiff {
    /// Computes full-file unified and side-by-side alignments between `before` and `after`.
    /// `buffer_lines` is the number of editable lines in the buffer (at least 1).
    pub fn compute(before: Option<&str>, after: &str, buffer_lines: usize) -> Self {
        let old = before.unwrap_or_default();
        let buffer_lines = buffer_lines.max(1);
        let diff = TextDiff::configure()
            .timeout(DIFF_DEADLINE)
            .diff_lines(old, after);

        let mut out = Self {
            unified_line_row: vec![0; buffer_lines],
            split_line_row: vec![0; buffer_lines],
            max_new_line: buffer_lines,
            ..Self::default()
        };

        let mut pending_removed: Vec<SideLine> = Vec::new();
        let mut pending_added: Vec<usize> = Vec::new();
        let mut next_new_zero = 0usize;

        let flush_split = |out: &mut Self,
                           removed: &mut Vec<SideLine>,
                           added: &mut Vec<usize>,
                           snap_line: usize| {
            let count = removed.len().max(added.len());
            if count == 0 {
                return;
            }
            if out.first_split_change.is_none() {
                out.first_split_change = Some(out.split.len());
            }
            let last_added = added.last().copied().map(|n| n - 1);
            let mut left_iter = removed.drain(..);
            let mut right_iter = added.drain(..);
            for _ in 0..count {
                let left = left_iter.next();
                let right_num = right_iter.next();
                let row_ix = out.split.len();
                if let Some(new_num) = right_num
                    && let Some(slot) = out.split_line_row.get_mut(new_num - 1)
                {
                    *slot = row_ix;
                }
                let snap = right_num
                    .map(|n| n - 1)
                    .or(last_added)
                    .unwrap_or(snap_line)
                    .min(buffer_lines - 1);
                out.split.push(FullSplitRow {
                    left,
                    right: right_num.map(|n| (n, LineKind::Added)),
                    snap_new_line: snap,
                });
            }
        };

        for change in diff.iter_all_changes() {
            match change.tag() {
                ChangeTag::Delete => {
                    out.removed += 1;
                    let old_line = change.old_index().unwrap_or(0) + 1;
                    out.max_old_line = out.max_old_line.max(old_line);
                    let text = strip_newline(change.value()).to_owned();
                    if out.first_unified_change.is_none() {
                        out.first_unified_change = Some(out.unified.len());
                    }
                    out.unified.push(FullUnifiedRow::Removed {
                        old_line,
                        text: text.clone(),
                    });
                    pending_removed.push(SideLine {
                        number: old_line,
                        kind: LineKind::Removed,
                        text,
                    });
                }
                ChangeTag::Insert => {
                    out.added += 1;
                    let new_zero = change.new_index().unwrap_or(next_new_zero);
                    next_new_zero = new_zero + 1;
                    let new_line = new_zero + 1;
                    if out.first_unified_change.is_none() {
                        out.first_unified_change = Some(out.unified.len());
                    }
                    let u_ix = out.unified.len();
                    if let Some(slot) = out.unified_line_row.get_mut(new_zero) {
                        *slot = u_ix;
                    }
                    out.unified.push(FullUnifiedRow::Editable {
                        old_line: None,
                        new_line,
                        kind: LineKind::Added,
                    });
                    pending_added.push(new_line);
                }
                ChangeTag::Equal => {
                    let old_line = change.old_index().unwrap_or(0) + 1;
                    let new_zero = change.new_index().unwrap_or(next_new_zero);
                    next_new_zero = new_zero + 1;
                    let new_line = new_zero + 1;
                    out.max_old_line = out.max_old_line.max(old_line);

                    flush_split(&mut out, &mut pending_removed, &mut pending_added, new_zero);

                    let u_ix = out.unified.len();
                    if let Some(slot) = out.unified_line_row.get_mut(new_zero) {
                        *slot = u_ix;
                    }
                    out.unified.push(FullUnifiedRow::Editable {
                        old_line: Some(old_line),
                        new_line,
                        kind: LineKind::Context,
                    });

                    let s_ix = out.split.len();
                    if let Some(slot) = out.split_line_row.get_mut(new_zero) {
                        *slot = s_ix;
                    }
                    out.split.push(FullSplitRow {
                        left: Some(SideLine {
                            number: old_line,
                            kind: LineKind::Context,
                            text: strip_newline(change.value()).to_owned(),
                        }),
                        right: Some((new_line, LineKind::Context)),
                        snap_new_line: new_zero,
                    });
                }
            }
        }

        // If `after` was completely empty (0 bytes) or has trailing empty lines beyond `after`,
        // ensure every editable buffer line `next_new_zero..buffer_lines` is represented.
        if next_new_zero < buffer_lines {
            for new_zero in next_new_zero..buffer_lines {
                let new_line = new_zero + 1;
                let u_ix = out.unified.len();
                out.unified_line_row[new_zero] = u_ix;
                out.unified.push(FullUnifiedRow::Editable {
                    old_line: None,
                    new_line,
                    kind: LineKind::Context,
                });
                // Pair the empty buffer line with the first pending deletion in split view if any.
                if !pending_removed.is_empty() && pending_added.is_empty() && new_zero == 0 {
                    let first_left = pending_removed.remove(0);
                    if out.first_split_change.is_none() {
                        out.first_split_change = Some(out.split.len());
                    }
                    let s_ix = out.split.len();
                    out.split_line_row[0] = s_ix;
                    out.split.push(FullSplitRow {
                        left: Some(first_left),
                        right: Some((1, LineKind::Context)),
                        snap_new_line: 0,
                    });
                } else {
                    flush_split(
                        &mut out,
                        &mut pending_removed,
                        &mut pending_added,
                        new_zero.saturating_sub(1),
                    );
                    let s_ix = out.split.len();
                    out.split_line_row[new_zero] = s_ix;
                    out.split.push(FullSplitRow {
                        left: None,
                        right: Some((new_line, LineKind::Context)),
                        snap_new_line: new_zero,
                    });
                }
            }
        }

        flush_split(
            &mut out,
            &mut pending_removed,
            &mut pending_added,
            buffer_lines - 1,
        );

        out
    }
}

fn strip_newline(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hunks_and_counts() {
        let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let after = "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nk\n";
        let diff = FileDiff::compute(Some(before), Some(after), 1);
        assert_eq!((diff.added, diff.removed), (2, 1));
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(diff.hunks[0].header(), "@@ -1,3 +1,3 @@");
        assert_eq!(
            diff.unified_text(),
            "@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -10,1 +10,2 @@\n j\n+k\n"
        );
        let kinds: Vec<LineKind> = diff.hunks[0].lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [
                LineKind::Context,
                LineKind::Removed,
                LineKind::Added,
                LineKind::Context
            ]
        );
        assert_eq!(diff.hunks[0].lines[2].new, Some(2));
        assert_eq!(diff.hunks[0].lines[1].old, Some(2));
    }

    #[test]
    fn created_deleted_and_identical() {
        let created = FileDiff::compute(None, Some("x\ny"), 3);
        assert_eq!((created.added, created.removed), (2, 0));
        assert_eq!(created.hunks[0].header(), "@@ -0,0 +1,2 @@");
        let deleted = FileDiff::compute(Some("x\n"), None, 3);
        assert_eq!((deleted.added, deleted.removed), (0, 1));
        assert!(FileDiff::compute(Some("same\n"), Some("same\n"), 3).is_empty());
        assert_eq!(line_stats(Some("a\r\nb\r\n"), Some("a\r\nc\r\n")), (1, 1));
    }

    #[test]
    fn split_rows_pair_replacements() {
        let diff = FileDiff::compute(Some("a\nb\nc\nd\n"), Some("a\nB1\nB2\nd\n"), 3);
        let rows = diff.split_rows();
        let side = |s: &Option<SideLine>| s.as_ref().map(|l| (l.number, l.text.clone()));
        let shape: Vec<_> = rows
            .iter()
            .map(|row| match row {
                SplitRow::Header(i) => (Some((*i, "@@".to_owned())), None),
                SplitRow::Lines { left, right } => (side(left), side(right)),
            })
            .collect();
        assert_eq!(
            shape,
            [
                (Some((0, "@@".into())), None),
                (Some((1, "a".into())), Some((1, "a".into()))),
                (Some((2, "b".into())), Some((2, "B1".into()))),
                (Some((3, "c".into())), Some((3, "B2".into()))),
                (Some((4, "d".into())), Some((4, "d".into()))),
            ]
        );
        // More additions than removals leave the left side empty.
        let diff = FileDiff::compute(Some("a\n"), Some("a\nb\nc\n"), 0);
        let rows = diff.split_rows();
        assert!(
            matches!(&rows[1], SplitRow::Lines { left: None, right: Some(r) } if r.text == "b")
        );
    }

    #[test]
    fn full_diff_maps_every_editable_line_including_empty_and_identical() {
        let full = FullDiff::compute(Some("a\nb\nc\n"), "a\nB1\nB2\nc\n", 4);
        assert_eq!((full.added, full.removed), (2, 1));
        assert_eq!(full.unified_line_row, [0, 2, 3, 4]);
        assert_eq!(full.split_line_row, [0, 1, 2, 3]);
        assert_eq!(full.first_unified_change, Some(1));
        assert_eq!(full.first_split_change, Some(1));

        // Identical files still expose all editable lines.
        let same = FullDiff::compute(Some("x\ny\n"), "x\ny\n", 2);
        assert_eq!((same.added, same.removed), (0, 0));
        assert_eq!(same.unified.len(), 2);
        assert_eq!(same.split.len(), 2);
        assert_eq!(same.first_unified_change, None);

        // Clearing the entire buffer still keeps line 1 editable alongside removed lines.
        let cleared = FullDiff::compute(Some("old1\nold2\n"), "", 1);
        assert_eq!((cleared.added, cleared.removed), (0, 2));
        assert_eq!(cleared.unified.len(), 3);
        assert_eq!(cleared.unified_line_row, [2]);
        assert_eq!(cleared.split.len(), 2);
        assert_eq!(cleared.split_line_row, [0]);
    }
}
