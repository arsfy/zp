//! Output truncation shared by the tools.
//!
//! Two independent limits apply (whichever is hit first): a line count and a byte size.
//! Whole lines are kept, except when a single trailing line alone exceeds the byte limit in
//! tail mode.

use serde::{Deserialize, Serialize};

/// Default line limit for tool output.
pub const DEFAULT_MAX_LINES: usize = 2000;
/// Default byte limit for tool output (50 KB).
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;
/// Longest line shown in grep results.
pub const GREP_MAX_LINE_CHARS: usize = 500;

/// Which limit cut the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TruncatedBy {
    /// The line limit.
    Lines,
    /// The byte limit.
    Bytes,
}

/// What truncation did, reported in tool `details`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TruncationInfo {
    /// Whether anything was dropped.
    pub truncated: bool,
    /// The limit that applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_by: Option<TruncatedBy>,
    /// Lines in the input.
    pub total_lines: usize,
    /// Bytes in the input.
    pub total_bytes: usize,
    /// Lines kept.
    pub output_lines: usize,
    /// Bytes kept.
    pub output_bytes: usize,
    /// Tail mode only: the first kept line is the end of a longer line.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub last_line_partial: bool,
    /// Head mode only: the first line alone exceeds the byte limit, so nothing is kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first_line_exceeds_limit: bool,
}

/// Kept text plus what was dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Truncated {
    /// The kept text.
    pub content: String,
    /// Truncation report.
    pub info: TruncationInfo,
}

/// Lines for counting: a trailing newline does not start another line.
fn split_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn untouched(content: &str, lines: usize) -> Truncated {
    Truncated {
        content: content.to_owned(),
        info: TruncationInfo {
            total_lines: lines,
            total_bytes: content.len(),
            output_lines: lines,
            output_bytes: content.len(),
            ..TruncationInfo::default()
        },
    }
}

/// Keeps the first lines (for file reads).
pub fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let lines = split_lines(content);
    if lines.len() <= max_lines && content.len() <= max_bytes {
        return untouched(content, lines.len());
    }
    let mut info = TruncationInfo {
        truncated: true,
        total_lines: lines.len(),
        total_bytes: content.len(),
        ..TruncationInfo::default()
    };
    if lines.first().is_some_and(|line| line.len() > max_bytes) {
        info.truncated_by = Some(TruncatedBy::Bytes);
        info.first_line_exceeds_limit = true;
        return Truncated {
            content: String::new(),
            info,
        };
    }
    let mut kept = 0;
    let mut bytes = 0;
    let mut by = TruncatedBy::Lines;
    for (i, line) in lines.iter().enumerate().take(max_lines) {
        let size = line.len() + usize::from(i > 0);
        if bytes + size > max_bytes {
            by = TruncatedBy::Bytes;
            break;
        }
        kept += 1;
        bytes += size;
    }
    let content = lines[..kept].join("\n");
    info.truncated_by = Some(by);
    info.output_lines = kept;
    info.output_bytes = content.len();
    Truncated { content, info }
}

/// Keeps the last lines (for command output, where errors and results come last).
pub fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let lines = split_lines(content);
    if lines.len() <= max_lines && content.len() <= max_bytes {
        return untouched(content, lines.len());
    }
    let mut info = TruncationInfo {
        truncated: true,
        total_lines: lines.len(),
        total_bytes: content.len(),
        ..TruncationInfo::default()
    };
    let mut kept: Vec<&str> = Vec::new();
    let mut partial = String::new();
    let mut bytes = 0;
    let mut by = TruncatedBy::Lines;
    for line in lines.iter().rev() {
        if kept.len() >= max_lines {
            break;
        }
        let size = line.len() + usize::from(!kept.is_empty());
        if bytes + size > max_bytes {
            by = TruncatedBy::Bytes;
            if kept.is_empty() {
                partial = tail_bytes(line, max_bytes).to_owned();
                info.last_line_partial = true;
            }
            break;
        }
        kept.push(line);
        bytes += size;
    }
    kept.reverse();
    let content = if info.last_line_partial {
        partial
    } else {
        kept.join("\n")
    };
    info.truncated_by = Some(by);
    info.output_lines = if info.last_line_partial {
        1
    } else {
        kept.len()
    };
    info.output_bytes = content.len();
    Truncated { content, info }
}

/// Keeps the first ~40% and last ~60% of `content` (by lines and bytes), replacing the
/// dropped middle with an omission notice. Respects `max_bytes` and UTF-8 boundaries.
pub fn truncate_head_tail(content: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let lines = split_lines(content);
    if lines.len() <= max_lines && content.len() <= max_bytes {
        return untouched(content, lines.len());
    }

    let total_lines = lines.len();
    let total_bytes = content.len();
    let mut info = TruncationInfo {
        truncated: true,
        total_lines,
        total_bytes,
        ..TruncationInfo::default()
    };

    if max_lines == 0 || max_bytes == 0 {
        info.truncated_by = Some(if max_bytes == 0 {
            TruncatedBy::Bytes
        } else {
            TruncatedBy::Lines
        });
        return Truncated {
            content: String::new(),
            info,
        };
    }

    // Reserve room for the middle omission notice: `\n... [omitted N lines, M bytes] ...\n`.
    // Because `omitted_lines <= total_lines` and `omitted_bytes <= total_bytes`, the final
    // notice is guaranteed to be no longer than `notice_reserve`.
    let notice_reserve =
        format!("\n... [omitted {total_lines} lines, {total_bytes} bytes] ...\n").len();

    if max_bytes <= notice_reserve + 2 {
        let kept = head_bytes(content, max_bytes);
        info.truncated_by = Some(TruncatedBy::Bytes);
        info.output_lines = usize::from(!kept.is_empty());
        info.output_bytes = kept.len();
        return Truncated {
            content: kept.to_owned(),
            info,
        };
    }

    let content_byte_budget = max_bytes - notice_reserve;
    let head_byte_budget = (content_byte_budget * 40) / 100;
    let tail_byte_budget = content_byte_budget - head_byte_budget;

    let head_line_budget = if max_lines >= 2 {
        ((max_lines * 40) / 100).clamp(1, max_lines - 1)
    } else {
        0
    };
    let tail_line_budget = max_lines - head_line_budget;

    // Collect whole lines from the head.
    let mut head_count = 0usize;
    let mut head_used_bytes = 0usize;
    let mut byte_limited = false;
    for (i, line) in lines.iter().enumerate().take(head_line_budget) {
        let size = line.len() + usize::from(i > 0);
        if head_used_bytes + size > head_byte_budget {
            byte_limited = true;
            break;
        }
        head_count += 1;
        head_used_bytes += size;
    }

    // Collect whole lines from the tail (strictly after the head lines).
    let mut tail_kept: Vec<&str> = Vec::new();
    let mut tail_used_bytes = 0usize;
    for line in lines[head_count..].iter().rev() {
        if tail_kept.len() >= tail_line_budget {
            break;
        }
        let size = line.len() + usize::from(!tail_kept.is_empty());
        if tail_used_bytes + size > tail_byte_budget {
            byte_limited = true;
            break;
        }
        tail_kept.push(line);
        tail_used_bytes += size;
    }
    tail_kept.reverse();

    // Multi-line whole-line head + tail with an omitted middle.
    if head_count > 0 && !tail_kept.is_empty() && head_count + tail_kept.len() < total_lines {
        let head_str = lines[..head_count].join("\n");
        let tail_str = tail_kept.join("\n");
        let omitted_lines = total_lines - head_count - tail_kept.len();
        let omitted_bytes = total_bytes.saturating_sub(head_str.len() + tail_str.len());
        let notice = format!("\n... [omitted {omitted_lines} lines, {omitted_bytes} bytes] ...\n");
        let out = format!("{head_str}{notice}{tail_str}");
        info.truncated_by = Some(if byte_limited || total_lines <= max_lines {
            TruncatedBy::Bytes
        } else {
            TruncatedBy::Lines
        });
        info.output_lines = head_count + tail_kept.len();
        info.output_bytes = out.len();
        return Truncated { content: out, info };
    }

    // `max_lines == 1` with multiple lines where the final line fits.
    if head_line_budget == 0 && !tail_kept.is_empty() && tail_kept.len() < total_lines {
        let tail_str = tail_kept.join("\n");
        let omitted_lines = total_lines - tail_kept.len();
        let omitted_bytes = total_bytes.saturating_sub(tail_str.len());
        let notice = format!("... [omitted {omitted_lines} lines, {omitted_bytes} bytes] ...\n");
        let out = format!("{notice}{tail_str}");
        info.truncated_by = Some(if byte_limited || total_lines <= max_lines {
            TruncatedBy::Bytes
        } else {
            TruncatedBy::Lines
        });
        info.output_lines = tail_kept.len();
        info.output_bytes = out.len();
        return Truncated { content: out, info };
    }

    // One side kept whole lines while the other side's outermost line exceeded its byte budget.
    if head_count > 0 && tail_kept.is_empty() && head_count < total_lines {
        let head_str = lines[..head_count].join("\n");
        let tail_part = tail_bytes(lines[total_lines - 1], tail_byte_budget);
        let omitted_lines = total_lines - head_count - usize::from(!tail_part.is_empty());
        let omitted_bytes = total_bytes.saturating_sub(head_str.len() + tail_part.len());
        let notice = format!("\n... [omitted {omitted_lines} lines, {omitted_bytes} bytes] ...\n");
        let out = format!("{head_str}{notice}{tail_part}");
        info.truncated_by = Some(TruncatedBy::Bytes);
        info.output_lines = head_count + usize::from(!tail_part.is_empty());
        info.output_bytes = out.len();
        return Truncated { content: out, info };
    }
    if head_count == 0 && !tail_kept.is_empty() && tail_kept.len() < total_lines {
        let head_part = head_bytes(lines[0], head_byte_budget);
        let tail_str = tail_kept.join("\n");
        let omitted_lines = total_lines - tail_kept.len() - usize::from(!head_part.is_empty());
        let omitted_bytes = total_bytes.saturating_sub(head_part.len() + tail_str.len());
        let notice = format!("\n... [omitted {omitted_lines} lines, {omitted_bytes} bytes] ...\n");
        let out = format!("{head_part}{notice}{tail_str}");
        info.truncated_by = Some(TruncatedBy::Bytes);
        info.output_lines = tail_kept.len() + usize::from(!head_part.is_empty());
        info.output_bytes = out.len();
        return Truncated { content: out, info };
    }

    // Byte-level head + tail slicing (e.g. a single huge line or lines individually larger than
    // the byte budget).
    let byte_notice_reserve = format!("\n... [omitted {total_bytes} bytes] ...\n").len();
    let avail = max_bytes.saturating_sub(byte_notice_reserve);
    if avail < 2 {
        let kept = head_bytes(content, max_bytes);
        info.truncated_by = Some(TruncatedBy::Bytes);
        info.output_lines = usize::from(!kept.is_empty());
        info.output_bytes = kept.len();
        return Truncated {
            content: kept.to_owned(),
            info,
        };
    }

    let slice_budget = avail.min(total_bytes.saturating_sub(1));
    let head_slice_budget = ((slice_budget * 40) / 100).max(1);
    let tail_slice_budget = slice_budget.saturating_sub(head_slice_budget);
    let head_part = head_bytes(content, head_slice_budget);
    let remaining = &content[head_part.len()..];
    let tail_part = tail_bytes(remaining, tail_slice_budget);
    let omitted_bytes = total_bytes.saturating_sub(head_part.len() + tail_part.len());
    let notice = format!("\n... [omitted {omitted_bytes} bytes] ...\n");
    let out = format!("{head_part}{notice}{tail_part}");

    info.truncated_by = Some(TruncatedBy::Bytes);
    info.output_lines = if total_lines <= 1 {
        usize::from(!out.is_empty())
    } else {
        (split_lines(head_part).len() + split_lines(tail_part).len()).clamp(1, total_lines)
    };
    info.output_bytes = out.len();
    Truncated { content: out, info }
}

/// The longest prefix of `text` within `max_bytes`, on a character boundary.
fn head_bytes(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The longest suffix of `text` within `max_bytes`, on a character boundary.
fn tail_bytes(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Shortens `line` to `max_chars` characters with a marker. Returns whether it was cut.
pub fn truncate_line(line: &str, max_chars: usize) -> (String, bool) {
    match line.char_indices().nth(max_chars) {
        Some((cut, _)) => (format!("{}... [truncated]", &line[..cut]), true),
        None => (line.to_owned(), false),
    }
}

/// Human-readable size: `512B`, `1.5KB`, `2.0MB`.
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_keeps_whole_lines() {
        let text = "a\nbb\nccc\n";
        assert!(!truncate_head(text, 10, 100).info.truncated);

        let cut = truncate_head(text, 2, 100);
        assert_eq!(cut.content, "a\nbb");
        assert_eq!(cut.info.truncated_by, Some(TruncatedBy::Lines));
        assert_eq!((cut.info.total_lines, cut.info.output_lines), (3, 2));

        let cut = truncate_head(text, 10, 5);
        assert_eq!(cut.content, "a\nbb");
        assert_eq!(cut.info.truncated_by, Some(TruncatedBy::Bytes));

        let cut = truncate_head("toolongline\nx", 10, 4);
        assert!(cut.info.first_line_exceeds_limit && cut.content.is_empty());
    }

    #[test]
    fn tail_keeps_the_end() {
        let cut = truncate_tail("1\n2\n3\n4\n", 2, 100);
        assert_eq!(cut.content, "3\n4");
        assert_eq!(cut.info.output_lines, 2);

        let cut = truncate_tail("short\nééééé", 10, 5);
        assert!(cut.info.last_line_partial);
        assert_eq!(cut.content, "éé");
    }

    #[test]
    fn helpers() {
        assert_eq!(
            truncate_line("abcdef", 3),
            ("abc... [truncated]".into(), true)
        );
        assert_eq!(truncate_line("abc", 3), ("abc".into(), false));
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(1536), "1.5KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0MB");
    }

    #[test]
    fn head_tail_small_input_untouched() {
        let text = "line 1\nline 2\nline 3\n";
        let cut = truncate_head_tail(text, 10, 1000);
        assert!(!cut.info.truncated);
        assert_eq!(cut.info.truncated_by, None);
        assert_eq!(cut.content, text);
        assert_eq!(cut.info.total_lines, 3);
        assert_eq!(cut.info.output_lines, 3);
        assert_eq!(cut.info.total_bytes, text.len());
        assert_eq!(cut.info.output_bytes, text.len());
    }

    #[test]
    fn head_tail_line_limited_keeps_40_60_split() {
        let lines: Vec<String> = (1..=100).map(|i| format!("line {i}")).collect();
        let text = lines.join("\n");
        let cut = truncate_head_tail(&text, 10, 50_000);
        assert!(cut.info.truncated);
        assert_eq!(cut.info.truncated_by, Some(TruncatedBy::Lines));
        assert_eq!(cut.info.total_lines, 100);
        assert_eq!(cut.info.output_lines, 10);
        assert_eq!(cut.info.output_bytes, cut.content.len());
        // 40% head = 4 lines (1..=4), 60% tail = 6 lines (95..=100)
        assert!(cut.content.starts_with("line 1\nline 2\nline 3\nline 4\n"));
        assert!(cut.content.contains("omitted 90 lines"));
        assert!(
            cut.content
                .ends_with("\nline 95\nline 96\nline 97\nline 98\nline 99\nline 100")
        );
        assert!(!cut.content.contains("line 50"));
    }

    #[test]
    fn head_tail_byte_limited_respects_max_bytes() {
        let lines: Vec<String> = (1..=50)
            .map(|i| format!("line-{i:02}-{}", "x".repeat(80)))
            .collect();
        let text = lines.join("\n");
        let max_bytes = 900;
        let cut = truncate_head_tail(&text, 2000, max_bytes);
        assert!(cut.info.truncated);
        assert_eq!(cut.info.truncated_by, Some(TruncatedBy::Bytes));
        assert!(cut.content.len() <= max_bytes, "len={}", cut.content.len());
        assert_eq!(cut.info.output_bytes, cut.content.len());
        assert!(cut.content.starts_with("line-01-"));
        assert!(cut.content.contains("omitted "));
        assert!(cut.content.contains("line-50-"));
        assert!(!cut.content.contains("line-25-"));
    }

    #[test]
    fn head_tail_single_huge_line() {
        let text = format!("START-{}-END", "a".repeat(2000));
        let max_bytes = 150;
        let cut = truncate_head_tail(&text, 100, max_bytes);
        assert!(cut.info.truncated);
        assert_eq!(cut.info.truncated_by, Some(TruncatedBy::Bytes));
        assert!(cut.content.len() <= max_bytes, "len={}", cut.content.len());
        assert_eq!(cut.info.total_lines, 1);
        assert_eq!(cut.info.output_lines, 1);
        assert_eq!(cut.info.output_bytes, cut.content.len());
        assert!(cut.content.starts_with("START-"));
        assert!(cut.content.contains("omitted "));
        assert!(cut.content.ends_with("-END"));
    }

    #[test]
    fn head_tail_multibyte_utf8_never_splits_char() {
        // 3-byte CJK and 4-byte emoji characters across single and multiple lines.
        let single = format!("🚀{}", "日本語".repeat(200));
        for max_bytes in [0, 1, 2, 3, 4, 10, 50, 100, 150, 200] {
            let cut = truncate_head_tail(&single, 100, max_bytes);
            assert!(cut.info.truncated);
            assert!(cut.content.len() <= max_bytes);
            assert_eq!(cut.info.output_bytes, cut.content.len());
            assert!(std::str::from_utf8(cut.content.as_bytes()).is_ok());
        }

        let cut = truncate_head_tail(&single, 100, 160);
        assert!(cut.content.starts_with('🚀'));
        assert!(cut.content.ends_with("日本語"));
        assert!(cut.content.contains("omitted "));

        // Multi-line with one huge UTF-8 head line and short tail lines.
        let mixed = format!("{}\nshort-a\nshort-b", "é".repeat(500));
        let cut = truncate_head_tail(&mixed, 100, 200);
        assert!(cut.info.truncated);
        assert!(cut.content.len() <= 200);
        assert!(cut.content.starts_with('é'));
        assert!(cut.content.ends_with("short-a\nshort-b"));
    }
}
