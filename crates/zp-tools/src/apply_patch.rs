//! `apply_patch`: Codex-style multi-file patch tool with fuzzy hunk matching and atomic
//! pre-validation.
//!
//! Accepts patches wrapped in `*** Begin Patch` / `*** End Patch` containing any
//! combination of `*** Add File:`, `*** Delete File:`, and `*** Update File:` (with
//! optional `*** Move to:`) hunks. All hunks are validated and computed in memory under
//! sorted per-file locks before anything is written to disk.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zp_agent::{AgentTool, AgentToolResult, ToolContext};

use crate::path::{display, lock_file, resolve, slash};
use crate::read::ensure_loadable;

const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
const END_PATCH_MARKER: &str = "*** End Patch";
const ADD_FILE_MARKER: &str = "*** Add File: ";
const DELETE_FILE_MARKER: &str = "*** Delete File: ";
const UPDATE_FILE_MARKER: &str = "*** Update File: ";
const MOVE_TO_MARKER: &str = "*** Move to: ";
const EOF_MARKER: &str = "*** End of File";
const BOM: &str = "\u{FEFF}";

/// One file operation parsed from a Codex patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchHunk {
    /// Create a new file with `contents`.
    AddFile { path: String, contents: String },
    /// Remove an existing file.
    DeleteFile { path: String },
    /// Modify an existing file, optionally moving/renaming it to `move_path`.
    UpdateFile {
        path: String,
        move_path: Option<String>,
        chunks: Vec<UpdateFileChunk>,
    },
}

/// One `@@` diff chunk inside an [`PatchHunk::UpdateFile`] hunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateFileChunk {
    /// Optional context hint from `@@ <change_context>`.
    pub change_context: Option<String>,
    /// Expected lines in the original file (` ` context and `-` removed lines).
    pub old_lines: Vec<String>,
    /// Replacement lines (` ` context and `+` added lines).
    pub new_lines: Vec<String>,
    /// Whether `*** End of File` anchors this chunk to the end of the file.
    pub is_end_of_file: bool,
}

/// One file mutation emitted in `apply_patch` result `details.changes`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchFileChange {
    /// Absolute path (with `/` separators).
    pub path: String,
    /// Previous content; `None` when the file was created.
    pub before: Option<String>,
    /// New content; `None` when the file was deleted.
    pub after: Option<String>,
}

/// Parses a Codex `apply_patch` document into its file hunks.
pub fn parse_patch(input: &str) -> anyhow::Result<Vec<PatchHunk>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("Invalid patch: expected '{BEGIN_PATCH_MARKER}'");
    }
    let lines: Vec<&str> = trimmed
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if lines.first().map(|line| line.trim()) != Some(BEGIN_PATCH_MARKER) {
        bail!("The first line of the patch must be '{BEGIN_PATCH_MARKER}'");
    }
    if lines.len() < 2 || lines.last().map(|line| line.trim()) != Some(END_PATCH_MARKER) {
        bail!("The last line of the patch must be '{END_PATCH_MARKER}'");
    }

    let body = &lines[1..lines.len() - 1];
    let mut hunks = Vec::new();
    let mut index = 0;

    while index < body.len() {
        let line = body[index].trim();
        if line.is_empty() {
            index += 1;
            continue;
        }
        let (hunk, consumed) = parse_hunk(&body[index..])?;
        hunks.push(hunk);
        index += consumed;
    }

    Ok(hunks)
}

/// Extracts all file paths referenced by a patch (including `*** Move to:` destinations),
/// deduplicated while preserving first-seen order.
pub fn patch_paths(input: &str) -> anyhow::Result<Vec<String>> {
    let hunks = parse_patch(input)?;
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    let mut push = |path: String| {
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    };
    for hunk in hunks {
        match hunk {
            PatchHunk::AddFile { path, .. } | PatchHunk::DeleteFile { path } => push(path),
            PatchHunk::UpdateFile {
                path, move_path, ..
            } => {
                push(path);
                if let Some(dest) = move_path {
                    push(dest);
                }
            }
        }
    }
    Ok(paths)
}

fn is_file_header(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with(ADD_FILE_MARKER)
        || trimmed.starts_with(DELETE_FILE_MARKER)
        || trimmed.starts_with(UPDATE_FILE_MARKER)
}

fn parse_hunk(lines: &[&str]) -> anyhow::Result<(PatchHunk, usize)> {
    let header = lines[0].trim();
    if let Some(raw_path) = header.strip_prefix(ADD_FILE_MARKER) {
        let path = raw_path.trim();
        if path.is_empty() {
            bail!("Empty file path in '{ADD_FILE_MARKER}' header");
        }
        let mut contents = String::new();
        let mut consumed = 1;
        while consumed < lines.len() {
            let line = lines[consumed];
            if is_file_header(line) {
                break;
            }
            if let Some(added) = line.strip_prefix('+') {
                contents.push_str(added);
                contents.push('\n');
                consumed += 1;
            } else if line.trim().is_empty()
                && lines[consumed + 1..]
                    .iter()
                    .find(|next| !next.trim().is_empty())
                    .is_none_or(|next| is_file_header(next))
            {
                // Trailing blank separator before the next file header or end of patch.
                consumed += 1;
            } else {
                bail!("Unexpected line in Add File hunk for '{path}': expected '+' prefix");
            }
        }
        return Ok((
            PatchHunk::AddFile {
                path: path.to_owned(),
                contents,
            },
            consumed,
        ));
    }

    if let Some(raw_path) = header.strip_prefix(DELETE_FILE_MARKER) {
        let path = raw_path.trim();
        if path.is_empty() {
            bail!("Empty file path in '{DELETE_FILE_MARKER}' header");
        }
        return Ok((
            PatchHunk::DeleteFile {
                path: path.to_owned(),
            },
            1,
        ));
    }

    if let Some(raw_path) = header.strip_prefix(UPDATE_FILE_MARKER) {
        let path = raw_path.trim();
        if path.is_empty() {
            bail!("Empty file path in '{UPDATE_FILE_MARKER}' header");
        }
        let mut consumed = 1;
        let move_path = if let Some(raw_dest) = lines
            .get(consumed)
            .and_then(|line| line.trim().strip_prefix(MOVE_TO_MARKER))
        {
            let dest = raw_dest.trim();
            if dest.is_empty() {
                bail!("Empty destination path in '{MOVE_TO_MARKER}' header for '{path}'");
            }
            consumed += 1;
            Some(dest.to_owned())
        } else {
            None
        };

        let mut chunks = Vec::new();
        while consumed < lines.len() {
            if is_file_header(lines[consumed]) {
                break;
            }
            if lines[consumed].trim().is_empty()
                && chunks.is_empty()
                && lines[consumed + 1..]
                    .iter()
                    .find(|next| !next.trim().is_empty())
                    .is_none_or(|next| is_file_header(next))
            {
                consumed += 1;
                break;
            }
            let (chunk, chunk_lines) =
                parse_update_chunk(&lines[consumed..], path, chunks.is_empty())?;
            chunks.push(chunk);
            consumed += chunk_lines;
        }

        if chunks.is_empty() && move_path.is_none() {
            bail!("Update File hunk for '{path}' contains no chunks");
        }

        return Ok((
            PatchHunk::UpdateFile {
                path: path.to_owned(),
                move_path,
                chunks,
            },
            consumed,
        ));
    }

    bail!(
        "Unexpected line while parsing patch: '{header}' \
         (expected '{ADD_FILE_MARKER}', '{DELETE_FILE_MARKER}', or '{UPDATE_FILE_MARKER}')"
    );
}

fn parse_update_chunk(
    lines: &[&str],
    path: &str,
    allow_missing_context: bool,
) -> anyhow::Result<(UpdateFileChunk, usize)> {
    let Some(&first) = lines.first() else {
        bail!("Update chunk for '{path}' is empty");
    };

    let (change_context, start_idx) = if first == "@@" {
        (None, 1)
    } else if let Some(rest) = first.strip_prefix("@@ ") {
        let ctx = rest.trim();
        let ctx = (!ctx.is_empty()).then(|| ctx.to_owned());
        (ctx, 1)
    } else if allow_missing_context
        && (first.is_empty()
            || first.starts_with(' ')
            || first.starts_with('+')
            || first.starts_with('-'))
    {
        (None, 0)
    } else {
        bail!("Expected '@@' chunk header in Update File hunk for '{path}', got '{first}'");
    };

    let mut old_lines = Vec::new();
    let mut new_lines = Vec::new();
    let mut is_end_of_file = false;
    let mut idx = start_idx;

    while idx < lines.len() {
        let line = lines[idx];
        if line.trim() == EOF_MARKER {
            is_end_of_file = true;
            idx += 1;
            break;
        }
        if idx > start_idx && (line == "@@" || line.starts_with("@@ ") || is_file_header(line)) {
            break;
        }
        if line.is_empty() {
            // Models frequently omit the leading space on blank context lines.
            old_lines.push(String::new());
            new_lines.push(String::new());
            idx += 1;
            continue;
        }
        match line.as_bytes()[0] {
            b' ' => {
                let text = &line[1..];
                old_lines.push(text.to_owned());
                new_lines.push(text.to_owned());
                idx += 1;
            }
            b'+' => {
                new_lines.push(line[1..].to_owned());
                idx += 1;
            }
            b'-' => {
                old_lines.push(line[1..].to_owned());
                idx += 1;
            }
            _ => {
                if old_lines.is_empty() && new_lines.is_empty() {
                    bail!(
                        "Unexpected line in Update File chunk for '{path}': '{line}' \
                         (expected ' ', '+', or '-')"
                    );
                }
                if is_file_header(line) {
                    break;
                }
                bail!(
                    "Unexpected line in Update File chunk for '{path}': '{line}' \
                     (expected ' ', '+', '-', '@@', or '{EOF_MARKER}')"
                );
            }
        }
    }

    if old_lines.is_empty() && new_lines.is_empty() {
        bail!("Empty update chunk in '{path}'");
    }

    Ok((
        UpdateFileChunk {
            change_context,
            old_lines,
            new_lines,
            is_end_of_file,
        },
        idx,
    ))
}

/// 4-tier fuzzy sequence search matching Codex's `seek_sequence`:
/// 1. Exact line match
/// 2. Trailing-whitespace-insensitive match (`trim_end`)
/// 3. Leading-and-trailing-whitespace-insensitive match (`trim`)
/// 4. Unicode punctuation & whitespace normalized match
pub(crate) fn seek_sequence(
    lines: &[String],
    pattern: &[String],
    start: usize,
    eof: bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start.min(lines.len()));
    }
    if pattern.len() > lines.len() || start > lines.len() - pattern.len() {
        return None;
    }

    let last_start = lines.len() - pattern.len();
    let search_start = if eof { last_start } else { start };

    // Tier 1: exact match.
    for i in search_start..=last_start {
        if lines[i..i + pattern.len()] == *pattern {
            return Some(i);
        }
    }

    // Tier 2: ignore trailing whitespace.
    for i in search_start..=last_start {
        if lines[i..i + pattern.len()]
            .iter()
            .zip(pattern)
            .all(|(a, b)| a.trim_end() == b.trim_end())
        {
            return Some(i);
        }
    }

    // Tier 3: ignore leading and trailing whitespace.
    for i in search_start..=last_start {
        if lines[i..i + pattern.len()]
            .iter()
            .zip(pattern)
            .all(|(a, b)| a.trim() == b.trim())
        {
            return Some(i);
        }
    }

    // Tier 4: normalize Unicode punctuation/spaces and trim.
    let normalized_pattern: Vec<String> = pattern.iter().map(|s| normalize_unicode(s)).collect();
    for i in search_start..=last_start {
        if lines[i..i + pattern.len()]
            .iter()
            .zip(&normalized_pattern)
            .all(|(a, b)| normalize_unicode(a) == *b)
        {
            return Some(i);
        }
    }

    None
}

fn normalize_unicode(text: &str) -> String {
    text.trim()
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// Applies `chunks` to `raw` file text, preserving original BOM and line endings (`\r\n` vs `\n`).
pub(crate) fn apply_update_chunks(
    raw: &str,
    chunks: &[UpdateFileChunk],
    shown_path: &str,
) -> anyhow::Result<String> {
    if chunks.is_empty() {
        return Ok(raw.to_owned());
    }

    let (bom, content) = match raw.strip_prefix(BOM) {
        Some(rest) => (BOM, rest),
        None => ("", raw),
    };
    let line_ending = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let normalized = content.replace("\r\n", "\n");
    let was_empty = normalized.is_empty();
    let had_trailing_newline = normalized.ends_with('\n');

    let mut original_lines: Vec<String> = normalized.split('\n').map(String::from).collect();
    if original_lines.last().is_some_and(String::is_empty) {
        original_lines.pop();
    }

    let replacements = compute_replacements(&original_lines, chunks, shown_path)?;
    let updated_lines = apply_replacements(original_lines, &replacements);

    if updated_lines.is_empty() {
        return Ok(bom.to_owned());
    }

    let mut body = updated_lines.join(line_ending);
    if had_trailing_newline || was_empty {
        body.push_str(line_ending);
    }
    Ok(format!("{bom}{body}"))
}

fn compute_replacements(
    original_lines: &[String],
    chunks: &[UpdateFileChunk],
    shown_path: &str,
) -> anyhow::Result<Vec<(usize, usize, Vec<String>)>> {
    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::with_capacity(chunks.len());
    let mut line_index: usize = 0;

    for chunk in chunks {
        if let Some(ctx_line) = &chunk.change_context {
            match seek_sequence(
                original_lines,
                std::slice::from_ref(ctx_line),
                line_index,
                false,
            ) {
                Some(idx) => line_index = idx + 1,
                None => bail!("Failed to find context '{ctx_line}' in {shown_path}"),
            }
        }

        if chunk.old_lines.is_empty() {
            let insertion_idx = if chunk.change_context.is_some() && !chunk.is_end_of_file {
                line_index
            } else {
                original_lines.len()
            };
            replacements.push((insertion_idx, 0, chunk.new_lines.clone()));
            continue;
        }

        let mut pattern: &[String] = &chunk.old_lines;
        let mut new_slice: &[String] = &chunk.new_lines;

        let mut found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }
            if !pattern.is_empty() {
                found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
            }
        }

        match found {
            Some(start_idx) => {
                replacements.push((start_idx, pattern.len(), new_slice.to_vec()));
                line_index = start_idx + pattern.len();
            }
            None => {
                bail!(
                    "Failed to find expected lines in {shown_path}:\n{}",
                    chunk.old_lines.join("\n")
                );
            }
        }
    }

    replacements.sort_by_key(|(start_idx, _, _)| *start_idx);
    Ok(replacements)
}

fn apply_replacements(
    mut lines: Vec<String>,
    replacements: &[(usize, usize, Vec<String>)],
) -> Vec<String> {
    for (start_idx, old_len, new_segment) in replacements.iter().rev() {
        lines.splice(
            *start_idx..(*start_idx + *old_len),
            new_segment.iter().cloned(),
        );
    }
    lines
}

/// Applies Codex-style multi-file patches relative to a working directory.
#[derive(Clone, Debug)]
pub struct ApplyPatchTool {
    cwd: PathBuf,
}

impl ApplyPatchTool {
    /// An `apply_patch` tool for `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into() }
    }
}

async fn load_existing_file(path: &Path, shown: &str) -> anyhow::Result<Option<String>> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => ensure_loadable(&metadata, shown)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Could not access {shown}"));
        }
    }
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("Could not read {shown}"))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow!("Could not patch file: {shown} is not valid UTF-8 text"))?;
    Ok(Some(text))
}

impl AgentTool for ApplyPatchTool {
    fn name(&self) -> &str {
        "apply_patch"
    }

    fn description(&self) -> &str {
        "Apply a multi-file patch in Codex format (`*** Begin Patch` ... `*** End Patch`). \
         Supports creating files (`*** Add File: <path>`), deleting files (`*** Delete File: <path>`), \
         and updating or moving files (`*** Update File: <path>`, optional `*** Move to: <new_path>`, \
         and `@@` diff hunks). All hunks are validated before any file is modified on disk."
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some(
            "Apply multi-file additions, updates, moves, and deletions atomically using Codex \
             patch format",
        )
    }

    fn prompt_guidelines(&self) -> &[&str] {
        &[
            "Use apply_patch for coordinated multi-file edits, renames/moves, or deletions in one atomic step.",
            "Wrap patches in `*** Begin Patch` and `*** End Patch`, using `*** Add File:`, `*** Update File:`, `*** Move to:`, and `*** Delete File:` headers.",
        ]
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "patch": {
                    "type": "string",
                    "description": "The full patch text starting with '*** Begin Patch' and ending with '*** End Patch'."
                }
            },
            "required": ["patch"]
        })
    }

    fn prepare_arguments(&self, arguments: Value) -> Value {
        let Value::Object(mut args) = arguments else {
            return arguments;
        };
        if args.get("patch").and_then(Value::as_str).is_none()
            && let Some(input) = args.remove("input")
        {
            args.insert("patch".into(), input);
        }
        Value::Object(args)
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let patch_text = args["patch"]
                .as_str()
                .ok_or_else(|| anyhow!("Missing 'patch' argument"))?;
            let hunks = parse_patch(patch_text)?;
            if hunks.is_empty() {
                bail!("Patch contains no file operations");
            }

            // Collect and sort all referenced paths to acquire per-file locks deadlock-free.
            let mut lock_targets: BTreeSet<(PathBuf, PathBuf)> = BTreeSet::new();
            for hunk in &hunks {
                match hunk {
                    PatchHunk::AddFile { path, .. } | PatchHunk::DeleteFile { path } => {
                        let abs = resolve(&self.cwd, path);
                        let key = std::fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
                        lock_targets.insert((key, abs));
                    }
                    PatchHunk::UpdateFile {
                        path, move_path, ..
                    } => {
                        let abs = resolve(&self.cwd, path);
                        let key = std::fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
                        lock_targets.insert((key, abs));
                        if let Some(dest) = move_path {
                            let dest_abs = resolve(&self.cwd, dest);
                            let dest_key = std::fs::canonicalize(&dest_abs)
                                .unwrap_or_else(|_| dest_abs.clone());
                            lock_targets.insert((dest_key, dest_abs));
                        }
                    }
                }
            }

            let mut _guards = Vec::with_capacity(lock_targets.len());
            for (_, path) in &lock_targets {
                _guards.push(lock_file(path).await);
            }

            if ctx.cancel.is_cancelled() {
                bail!("Operation aborted");
            }

            // Phase 1: Validate every hunk and compute final file states in memory.
            let mut initial: HashMap<PathBuf, Option<String>> = HashMap::new();
            let mut current: HashMap<PathBuf, Option<String>> = HashMap::new();
            let mut touched_order: Vec<PathBuf> = Vec::new();
            let mut touched_set: HashSet<PathBuf> = HashSet::new();
            let mut summary_lines: Vec<String> = Vec::with_capacity(hunks.len());

            let record_touched =
                |path: &Path, order: &mut Vec<PathBuf>, set: &mut HashSet<PathBuf>| {
                    if set.insert(path.to_path_buf()) {
                        order.push(path.to_path_buf());
                    }
                };

            for hunk in hunks {
                match hunk {
                    PatchHunk::AddFile { path, contents } => {
                        let abs = resolve(&self.cwd, &path);
                        let shown = display(&self.cwd, &abs);
                        if !initial.contains_key(&abs) {
                            let disk = load_existing_file(&abs, &shown).await?;
                            initial.insert(abs.clone(), disk.clone());
                            current.insert(abs.clone(), disk);
                        }
                        if current.get(&abs).and_then(Option::as_ref).is_some() {
                            bail!("Cannot add file {shown}: file already exists");
                        }
                        current.insert(abs.clone(), Some(contents));
                        record_touched(&abs, &mut touched_order, &mut touched_set);
                        summary_lines.push(format!("A {shown}"));
                    }
                    PatchHunk::DeleteFile { path } => {
                        let abs = resolve(&self.cwd, &path);
                        let shown = display(&self.cwd, &abs);
                        if !initial.contains_key(&abs) {
                            let disk = load_existing_file(&abs, &shown).await?;
                            initial.insert(abs.clone(), disk.clone());
                            current.insert(abs.clone(), disk);
                        }
                        if current.get(&abs).and_then(Option::as_ref).is_none() {
                            bail!("Cannot delete file {shown}: file does not exist");
                        }
                        current.insert(abs.clone(), None);
                        record_touched(&abs, &mut touched_order, &mut touched_set);
                        summary_lines.push(format!("D {shown}"));
                    }
                    PatchHunk::UpdateFile {
                        path,
                        move_path,
                        chunks,
                    } => {
                        let abs = resolve(&self.cwd, &path);
                        let shown = display(&self.cwd, &abs);
                        if !initial.contains_key(&abs) {
                            let disk = load_existing_file(&abs, &shown).await?;
                            initial.insert(abs.clone(), disk.clone());
                            current.insert(abs.clone(), disk);
                        }
                        let Some(before) = current.get(&abs).and_then(Option::as_ref) else {
                            bail!("Cannot update file {shown}: file does not exist");
                        };
                        let updated = apply_update_chunks(before, &chunks, &shown)?;

                        if let Some(dest_raw) = move_path {
                            let dest_abs = resolve(&self.cwd, &dest_raw);
                            let dest_shown = display(&self.cwd, &dest_abs);
                            if dest_abs != abs {
                                if !initial.contains_key(&dest_abs) {
                                    let disk = load_existing_file(&dest_abs, &dest_shown).await?;
                                    initial.insert(dest_abs.clone(), disk.clone());
                                    current.insert(dest_abs.clone(), disk);
                                }
                                if current.get(&dest_abs).and_then(Option::as_ref).is_some() {
                                    bail!(
                                        "Cannot move {shown} to {dest_shown}: destination already exists"
                                    );
                                }
                                current.insert(abs.clone(), None);
                                current.insert(dest_abs.clone(), Some(updated));
                                record_touched(&abs, &mut touched_order, &mut touched_set);
                                record_touched(&dest_abs, &mut touched_order, &mut touched_set);
                            } else {
                                current.insert(abs.clone(), Some(updated));
                                record_touched(&abs, &mut touched_order, &mut touched_set);
                            }
                            summary_lines.push(format!("M {dest_shown}"));
                        } else {
                            current.insert(abs.clone(), Some(updated));
                            record_touched(&abs, &mut touched_order, &mut touched_set);
                            summary_lines.push(format!("M {shown}"));
                        }
                    }
                }
            }

            if ctx.cancel.is_cancelled() {
                bail!("Operation aborted");
            }

            ctx.update(AgentToolResult::text(format!(
                "Applying patch to {} file(s)…",
                touched_order.len()
            )));

            // Phase 2: Apply validated changes to disk. Write additions/updates first so a
            // write error during a move does not lose the original file, then remove deletions.
            for path in &touched_order {
                if let Some(content) = current.get(path).and_then(Option::as_deref) {
                    let shown = display(&self.cwd, path);
                    if let Some(parent) = path.parent() {
                        tokio::fs::create_dir_all(parent).await.with_context(|| {
                            format!("Could not create {}", display(&self.cwd, parent))
                        })?;
                    }
                    tokio::fs::write(path, content)
                        .await
                        .with_context(|| format!("Could not write {shown}"))?;
                }
            }
            for path in &touched_order {
                if current.get(path).and_then(Option::as_deref).is_none() {
                    let shown = display(&self.cwd, path);
                    match tokio::fs::remove_file(path).await {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error).with_context(|| format!("Could not delete {shown}"));
                        }
                    }
                }
            }

            let changes: Vec<PatchFileChange> = touched_order
                .iter()
                .map(|path| PatchFileChange {
                    path: slash(path),
                    before: initial.get(path).cloned().flatten(),
                    after: current.get(path).cloned().flatten(),
                })
                .collect();

            let mut output = String::from("Success. Updated the following files:\n");
            output.push_str(&summary_lines.join("\n"));

            Ok(AgentToolResult::text(output).with_details(json!({ "changes": changes })))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;
    use zp_agent::validate_arguments;
    use zp_ai::UserContent;

    async fn run_patch(dir: &Path, args: Value) -> anyhow::Result<AgentToolResult> {
        let tool = ApplyPatchTool::new(dir);
        let prepared = tool.prepare_arguments(args);
        let validated =
            validate_arguments(&tool.parameters(), prepared).map_err(|e| anyhow!("{e}"))?;
        tool.execute(
            validated,
            ToolContext::detached("call", CancellationToken::new()),
        )
        .await
    }

    fn result_text(result: &AgentToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(UserContent::as_text)
            .collect()
    }

    #[test]
    fn parses_all_hunk_types_and_extracts_paths() {
        let patch = "\
*** Begin Patch
*** Add File: src/new.rs
+pub fn added() {}
*** Update File: src/old.rs
*** Move to: src/renamed.rs
@@ fn run()
-    old();
+    new();
*** End of File
*** Delete File: src/obsolete.rs
*** End Patch
";
        let hunks = parse_patch(patch).unwrap();
        assert_eq!(hunks.len(), 3);
        assert_eq!(
            hunks[0],
            PatchHunk::AddFile {
                path: "src/new.rs".into(),
                contents: "pub fn added() {}\n".into(),
            }
        );
        assert_eq!(
            hunks[1],
            PatchHunk::UpdateFile {
                path: "src/old.rs".into(),
                move_path: Some("src/renamed.rs".into()),
                chunks: vec![UpdateFileChunk {
                    change_context: Some("fn run()".into()),
                    old_lines: vec!["    old();".into()],
                    new_lines: vec!["    new();".into()],
                    is_end_of_file: true,
                }],
            }
        );
        assert_eq!(
            hunks[2],
            PatchHunk::DeleteFile {
                path: "src/obsolete.rs".into(),
            }
        );
        assert_eq!(
            patch_paths(patch).unwrap(),
            vec![
                "src/new.rs",
                "src/old.rs",
                "src/renamed.rs",
                "src/obsolete.rs"
            ]
        );
    }

    #[test]
    fn parser_rejects_malformed_patches() {
        assert!(parse_patch("").is_err());
        assert!(parse_patch("not a patch").is_err());
        assert!(parse_patch("*** Begin Patch\n*** Add File: a.rs\n+x").is_err());
        assert!(
            parse_patch("*** Begin Patch\n*** Add File: a.rs\nmissing plus\n*** End Patch")
                .is_err()
        );
        assert!(parse_patch("*** Begin Patch\n*** Update File: a.rs\n*** End Patch").is_err());
    }

    #[tokio::test]
    async fn add_update_multi_hunk_delete_and_move() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "fn a() {\n    1\n}\n\nfn b() {\n    2\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("remove.txt"), "bye\n").unwrap();
        std::fs::write(dir.path().join("old_name.rs"), "pub const V: i32 = 1;\n").unwrap();

        let patch = "\
*** Begin Patch
*** Add File: nested/added.rs
+pub fn hello() -> &'static str {
+    \"hi\"
+}
*** Update File: lib.rs
@@ fn a() {
-    1
+    10
@@ fn b() {
-    2
+    20
*** Delete File: remove.txt
*** Update File: old_name.rs
*** Move to: moved/new_name.rs
@@
-pub const V: i32 = 1;
+pub const V: i32 = 2;
*** End Patch
";
        let result = run_patch(dir.path(), json!({ "patch": patch }))
            .await
            .unwrap();
        assert_eq!(
            result_text(&result),
            "Success. Updated the following files:\n\
             A nested/added.rs\n\
             M lib.rs\n\
             D remove.txt\n\
             M moved/new_name.rs"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("nested/added.rs")).unwrap(),
            "pub fn hello() -> &'static str {\n    \"hi\"\n}\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
            "fn a() {\n    10\n}\n\nfn b() {\n    20\n}\n"
        );
        assert!(!dir.path().join("remove.txt").exists());
        assert!(!dir.path().join("old_name.rs").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("moved/new_name.rs")).unwrap(),
            "pub const V: i32 = 2;\n"
        );

        let changes: Vec<PatchFileChange> =
            serde_json::from_value(result.details.unwrap()["changes"].clone()).unwrap();
        assert_eq!(changes.len(), 5);
        assert!(changes[0].before.is_none() && changes[0].after.is_some());
        assert!(changes[1].before.is_some() && changes[1].after.is_some());
        assert_eq!(changes[2].before.as_deref(), Some("bye\n"));
        assert!(changes[2].after.is_none());
        // Move recorded as deletion of old path + creation of new path.
        assert!(changes[3].path.ends_with("old_name.rs"));
        assert_eq!(
            changes[3].before.as_deref(),
            Some("pub const V: i32 = 1;\n")
        );
        assert!(changes[3].after.is_none());
        assert!(changes[4].path.ends_with("moved/new_name.rs"));
        assert!(changes[4].before.is_none());
        assert_eq!(changes[4].after.as_deref(), Some("pub const V: i32 = 2;\n"));
    }

    #[tokio::test]
    async fn end_of_file_anchor_targets_final_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dup.rs"),
            "fn a() {\n    1\n}\nfn b() {\n    1\n}\n",
        )
        .unwrap();
        let patch = "\
*** Begin Patch
*** Update File: dup.rs
@@
-    1
+    99
 }
*** End of File
*** End Patch
";
        run_patch(dir.path(), json!({ "patch": patch }))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("dup.rs")).unwrap(),
            "fn a() {\n    1\n}\nfn b() {\n    99\n}\n"
        );
    }

    #[tokio::test]
    async fn fuzzy_matching_tiers_and_crlf_preservation() {
        let dir = tempfile::tempdir().unwrap();
        // Tier 2: trailing spaces; Tier 3: different leading indentation;
        // Tier 4: smart quotes, em-dash, non-breaking space; CRLF endings.
        let original = "trailing   \r\n    indented()\r\nlet s = \u{201C}hi\u{201D}; // a \u{2014} b\u{00A0}end\r\n";
        std::fs::write(dir.path().join("fuzzy.rs"), original).unwrap();

        let patch = "\
*** Begin Patch
*** Update File: fuzzy.rs
@@
-trailing
+trailing_updated
@@
-indented()
+    indented_updated()
@@
-let s = \"hi\"; // a - b end
+let s = \"bye\"; // a - b end
*** End Patch
";
        run_patch(dir.path(), json!({ "patch": patch }))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("fuzzy.rs")).unwrap(),
            "trailing_updated\r\n    indented_updated()\r\nlet s = \"bye\"; // a - b end\r\n"
        );
    }

    #[tokio::test]
    async fn atomicity_leaves_first_file_untouched_when_second_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("first.txt"), "hello\n").unwrap();
        std::fs::write(dir.path().join("second.txt"), "world\n").unwrap();

        let patch = "\
*** Begin Patch
*** Update File: first.txt
@@
-hello
+CHANGED
*** Add File: brand_new.txt
+should not be created
*** Update File: second.txt
@@
-does_not_exist_in_second
+boom
*** End Patch
";
        let err = run_patch(dir.path(), json!({ "patch": patch }))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Failed to find expected lines"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("first.txt")).unwrap(),
            "hello\n"
        );
        assert!(!dir.path().join("brand_new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("second.txt")).unwrap(),
            "world\n"
        );
    }

    #[tokio::test]
    async fn accepts_input_alias_via_prepare_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let patch = "\
*** Begin Patch
*** Add File: alias.txt
+from input alias
*** End Patch
";
        let result = run_patch(dir.path(), json!({ "input": patch }))
            .await
            .unwrap();
        assert_eq!(
            result_text(&result),
            "Success. Updated the following files:\nA alias.txt"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("alias.txt")).unwrap(),
            "from input alias\n"
        );
    }
}
