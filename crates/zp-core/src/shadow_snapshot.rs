//! Lightweight worktree snapshots using a temporary Git shadow index.
//!
//! Captures workspace file modifications caused by shell/execution tools (such as `bash`,
//! `exec_command`, or `write_stdin`) that bypass `write`/`edit`, by writing the worktree
//! state into a git tree object via a temporary `GIT_INDEX_FILE` (`git add -A` +
//! `git write-tree`). The user's real `.git/index`, `HEAD`, and working tree are never
//! modified.
//!
//! Comparing two tree SHAs produces [`RecordedChange`] records stored in a [`BlobStore`],
//! allowing [`ChangeLog`](crate::changes::ChangeLog) and
//! [`RestorePlan`](crate::restore::RestorePlan) to show diffs and revert shell-induced
//! edits alongside `write`/`edit` changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, bail};

use crate::checkpoint::{BlobStore, RecordedChange};

/// Maximum blob size (2 MiB) captured into the [`BlobStore`] from a shadow diff.
/// Larger files are skipped to avoid storing huge generated/data blobs.
pub const MAX_SNAPSHOT_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// A read-only snapshot of a git repository's worktree captured into a git tree object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    /// Canonicalized repository root (without the Windows `\\?\` prefix).
    pub repo_root: PathBuf,
    /// Git tree object SHA representing the worktree state at capture time.
    pub tree_sha: String,
}

impl WorkspaceSnapshot {
    /// Captures the current worktree state (tracked and untracked non-ignored files) of
    /// the git repository containing `cwd`.
    ///
    /// Returns `Ok(None)` when `cwd` is not inside a git repository or when `git` is
    /// unavailable. Never modifies the repository's real `.git/index`, `HEAD`, or
    /// working tree.
    pub async fn capture(cwd: &Path) -> anyhow::Result<Option<Self>> {
        let cwd = cwd.to_path_buf();
        tokio::task::spawn_blocking(move || capture_blocking(&cwd))
            .await
            .context("shadow snapshot task failed")?
    }
}

/// Diffs two worktree tree SHAs in `repo_root` and stores changed UTF-8 text files into
/// `store` as [`RecordedChange`] records.
///
/// Binary files, non-UTF-8 files, non-regular entries (symlinks, submodules), mode-only
/// changes, and files larger than [`MAX_SNAPSHOT_FILE_BYTES`] are skipped.
pub async fn diff_snapshots(
    repo_root: &Path,
    before_tree: &str,
    after_tree: &str,
    store: &BlobStore,
) -> anyhow::Result<Vec<RecordedChange>> {
    if before_tree == after_tree {
        return Ok(Vec::new());
    }
    let repo_root = repo_root.to_path_buf();
    let before_tree = before_tree.to_owned();
    let after_tree = after_tree.to_owned();
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        diff_snapshots_blocking(&repo_root, &before_tree, &after_tree, &store)
    })
    .await
    .context("shadow snapshot diff task failed")?
}

/// Thread-safe tracker that captures pre- and post-execution [`WorkspaceSnapshot`]s
/// around shell/execution tool calls and optionally across entire turns.
#[derive(Clone, Debug)]
pub struct ShadowTurnTracker {
    cwd: PathBuf,
    pending: Arc<Mutex<HashMap<String, WorkspaceSnapshot>>>,
}

impl ShadowTurnTracker {
    /// Creates a tracker scoped to workspace directory `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            pending: Arc::default(),
        }
    }

    /// The workspace directory this tracker snapshots.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Captures and stores a pre-execution snapshot for `tool_call_id`.
    ///
    /// No-ops gracefully when `cwd` is not a git repository or if snapshotting fails.
    pub async fn capture_before(&self, tool_call_id: &str) {
        match WorkspaceSnapshot::capture(&self.cwd).await {
            Ok(Some(snapshot)) => {
                self.pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(tool_call_id.to_owned(), snapshot);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    tool_call_id,
                    "could not capture pre-execution workspace snapshot"
                );
            }
        }
    }

    /// Captures a post-execution snapshot for `tool_call_id`, diffs it against the stored
    /// pre-execution snapshot, removes the pending entry, and returns the recorded changes.
    ///
    /// Returns an empty list if no pre-execution snapshot was recorded, no text files
    /// changed, `cwd` is not a git repository, or an error occurred.
    pub async fn finish_after(&self, tool_call_id: &str, store: &BlobStore) -> Vec<RecordedChange> {
        let before = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(tool_call_id);
        let Some(before) = before else {
            return Vec::new();
        };
        let after = match WorkspaceSnapshot::capture(&self.cwd).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return Vec::new(),
            Err(error) => {
                tracing::warn!(
                    %error,
                    tool_call_id,
                    "could not capture post-execution workspace snapshot"
                );
                return Vec::new();
            }
        };
        if before.repo_root != after.repo_root {
            tracing::warn!(
                tool_call_id,
                before = %before.repo_root.display(),
                after = %after.repo_root.display(),
                "repository root changed during execution; skipping shadow diff"
            );
            return Vec::new();
        }
        match diff_snapshots(&after.repo_root, &before.tree_sha, &after.tree_sha, store).await {
            Ok(changes) => changes,
            Err(error) => {
                tracing::warn!(
                    %error,
                    tool_call_id,
                    "could not diff workspace snapshots"
                );
                Vec::new()
            }
        }
    }

    /// Whether a pre-execution snapshot is currently pending for `tool_call_id`.
    pub fn has_pending(&self, tool_call_id: &str) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(tool_call_id)
    }

    /// Drops any pending pre-execution snapshot for `tool_call_id`.
    pub fn discard(&self, tool_call_id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(tool_call_id);
    }

    /// Captures a turn-level [`WorkspaceSnapshot`] for callers diffing across a whole turn.
    pub async fn capture_turn_snapshot(&self) -> anyhow::Result<Option<WorkspaceSnapshot>> {
        WorkspaceSnapshot::capture(&self.cwd).await
    }

    /// Diffs two turn-level snapshots and stores the changed text files into `store`.
    pub async fn diff_turn_snapshots(
        &self,
        before: &WorkspaceSnapshot,
        after: &WorkspaceSnapshot,
        store: &BlobStore,
    ) -> anyhow::Result<Vec<RecordedChange>> {
        if before.repo_root != after.repo_root {
            bail!(
                "cannot diff snapshots from different repositories ({} vs {})",
                before.repo_root.display(),
                after.repo_root.display()
            );
        }
        diff_snapshots(&after.repo_root, &before.tree_sha, &after.tree_sha, store).await
    }
}

/// Builds a non-interactive git command rooted in `dir`.
fn shadow_git_command(dir: &Path, index_file: Option<&Path>, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_EDITOR", "true")
        .env("LC_ALL", "C");
    if let Some(index_file) = index_file {
        command.env("GIT_INDEX_FILE", index_file);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn run_git_checked(
    dir: &Path,
    index_file: Option<&Path>,
    args: &[&str],
) -> anyhow::Result<Vec<u8>> {
    let output = shadow_git_command(dir, index_file, args)
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let message = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            message
        );
    }
    Ok(output.stdout)
}

/// Resolves the repository's real index file path, if it exists on disk.
fn real_index_path(repo_root: &Path) -> Option<PathBuf> {
    let output = shadow_git_command(repo_root, None, &["rev-parse", "--git-path", "index"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    let resolved = if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    };
    resolved.is_file().then_some(resolved)
}

fn write_shadow_tree(repo_root: &Path, shadow_index: &Path) -> anyhow::Result<String> {
    // Disable autocrlf/safecrlf so snapshot blobs preserve exact worktree bytes.
    run_git_checked(
        repo_root,
        Some(shadow_index),
        &[
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "add",
            "-A",
            "--",
            ".",
        ],
    )?;
    let stdout = run_git_checked(repo_root, Some(shadow_index), &["write-tree"])?;
    let sha = String::from_utf8(stdout)
        .context("git write-tree returned non-UTF-8 output")?
        .trim()
        .to_owned();
    anyhow::ensure!(!sha.is_empty(), "git write-tree returned an empty tree SHA");
    Ok(sha)
}

fn capture_blocking(cwd: &Path) -> anyhow::Result<Option<WorkspaceSnapshot>> {
    if !cwd.is_dir() {
        return Ok(None);
    }
    let Some(repo_root) = crate::git::repo_root(cwd) else {
        return Ok(None);
    };

    // Keep the shadow index inside an owned TempDir so git creates it cleanly (a 0-byte
    // NamedTempFile is rejected by git as a corrupt index) and TempDir cleans up both the
    // index and any lockfile reliably on drop.
    let temp_dir = tempfile::tempdir().context("could not create shadow index directory")?;
    let shadow_index = temp_dir.path().join("index");

    // Seed from the real index when present to reuse git's stat cache and preserve any
    // tracked-but-ignored files, without ever writing to the real index.
    let seeded = real_index_path(&repo_root)
        .is_some_and(|real_index| std::fs::copy(&real_index, &shadow_index).is_ok());

    let tree_sha = match write_shadow_tree(&repo_root, &shadow_index) {
        Ok(sha) => sha,
        Err(_) if seeded => {
            // Fall back to a fresh empty shadow index (e.g. if the real index had
            // unmerged conflict entries).
            let _ = std::fs::remove_file(&shadow_index);
            write_shadow_tree(&repo_root, &shadow_index)?
        }
        Err(error) => return Err(error),
    };

    Ok(Some(WorkspaceSnapshot {
        repo_root,
        tree_sha,
    }))
}

#[derive(Debug)]
struct DiffEntry {
    old_mode: String,
    new_mode: String,
    old_oid: String,
    new_oid: String,
    rel_path: String,
}

fn is_regular_file_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

fn is_absent_side(mode: &str, oid: &str) -> bool {
    mode == "000000" || oid.bytes().all(|b| b == b'0')
}

/// Parses `git diff-tree -r --no-renames --raw -z` output.
fn parse_diff_tree_raw(bytes: &[u8]) -> Vec<DiffEntry> {
    let mut entries = Vec::new();
    let mut fields = bytes.split(|&b| b == 0);
    while let Some(header_bytes) = fields.next() {
        if header_bytes.is_empty() {
            continue;
        }
        let Ok(header) = std::str::from_utf8(header_bytes) else {
            let _ = fields.next();
            continue;
        };
        let Some(header) = header.strip_prefix(':') else {
            continue;
        };
        let parts: Vec<&str> = header.split(' ').collect();
        if parts.len() < 5 {
            continue;
        }
        let (old_mode, new_mode, old_oid, new_oid, status) =
            (parts[0], parts[1], parts[2], parts[3], parts[4]);
        let Some(path_bytes) = fields.next() else {
            break;
        };
        // Defensive: `--no-renames` avoids R/C statuses, but skip extra path if ever seen.
        if status.starts_with('R') || status.starts_with('C') {
            let _ = fields.next();
            continue;
        }
        let Ok(rel_path) = std::str::from_utf8(path_bytes) else {
            continue;
        };
        if rel_path.is_empty() {
            continue;
        }
        entries.push(DiffEntry {
            old_mode: old_mode.to_owned(),
            new_mode: new_mode.to_owned(),
            old_oid: old_oid.to_owned(),
            new_oid: new_oid.to_owned(),
            rel_path: rel_path.to_owned(),
        });
    }
    entries
}

enum BlobContent {
    Text(String),
    Skip,
}

fn read_text_blob(repo_root: &Path, oid: &str) -> anyhow::Result<BlobContent> {
    let size_out = run_git_checked(repo_root, None, &["cat-file", "-s", oid])?;
    let size: u64 = String::from_utf8_lossy(&size_out)
        .trim()
        .parse()
        .unwrap_or(u64::MAX);
    if size > MAX_SNAPSHOT_FILE_BYTES {
        return Ok(BlobContent::Skip);
    }
    let bytes = run_git_checked(repo_root, None, &["cat-file", "-p", oid])?;
    if bytes.len() as u64 > MAX_SNAPSHOT_FILE_BYTES || bytes.contains(&0) {
        return Ok(BlobContent::Skip);
    }
    match String::from_utf8(bytes) {
        Ok(text) => Ok(BlobContent::Text(text)),
        Err(_) => Ok(BlobContent::Skip),
    }
}

fn join_repo_path(root: &Path, rel_path: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in rel_path.split('/') {
        if !segment.is_empty() {
            path.push(segment);
        }
    }
    path
}

fn diff_snapshots_blocking(
    repo_root: &Path,
    before_tree: &str,
    after_tree: &str,
    store: &BlobStore,
) -> anyhow::Result<Vec<RecordedChange>> {
    if before_tree == after_tree {
        return Ok(Vec::new());
    }
    let root = crate::project::normalize_project_path(repo_root)
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let stdout = run_git_checked(
        &root,
        None,
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--raw",
            "-z",
            before_tree,
            after_tree,
        ],
    )?;

    let mut changes = Vec::new();
    for entry in parse_diff_tree_raw(&stdout) {
        let old_absent = is_absent_side(&entry.old_mode, &entry.old_oid);
        let new_absent = is_absent_side(&entry.new_mode, &entry.new_oid);

        // Only track regular file content changes; skip symlinks, submodules, etc.
        if (!old_absent && !is_regular_file_mode(&entry.old_mode))
            || (!new_absent && !is_regular_file_mode(&entry.new_mode))
        {
            continue;
        }
        // Skip mode-only changes (e.g. `chmod +x`) where content did not change.
        if !old_absent && !new_absent && entry.old_oid == entry.new_oid {
            continue;
        }

        let before = if old_absent {
            None
        } else {
            match read_text_blob(&root, &entry.old_oid)? {
                BlobContent::Text(text) => Some(text),
                BlobContent::Skip => continue,
            }
        };
        let after = if new_absent {
            None
        } else {
            match read_text_blob(&root, &entry.new_oid)? {
                BlobContent::Text(text) => Some(text),
                BlobContent::Skip => continue,
            }
        };
        if before == after {
            continue;
        }
        let abs_path = join_repo_path(&root, &entry.rel_path);
        let recorded = RecordedChange::store(store, abs_path, before.as_deref(), after.as_deref())?;
        changes.push(recorded);
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{repo, run};

    #[tokio::test]
    async fn non_git_directory_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(WorkspaceSnapshot::capture(dir.path()).await.unwrap(), None);

        let tracker = ShadowTurnTracker::new(dir.path());
        tracker.capture_before("call-1").await;
        assert!(!tracker.has_pending("call-1"));
        let store = BlobStore::in_memory();
        assert!(tracker.finish_after("call-1", &store).await.is_empty());
    }

    #[tokio::test]
    async fn captures_add_modify_and_delete_in_committed_repo() {
        let (_dir, root) = repo();
        std::fs::write(root.join("modify.txt"), "line1\nline2\n").unwrap();
        std::fs::write(root.join("delete.txt"), "goodbye\n").unwrap();
        run(&root, &["add", "."]);
        run(&root, &["commit", "-q", "-m", "initial"]);

        let store = BlobStore::in_memory();
        let before = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();
        assert_eq!(before.repo_root, root);

        // Apply shell-like filesystem mutations: add, modify, delete.
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/added.txt"), "hello\nworld\n").unwrap();
        std::fs::write(root.join("modify.txt"), "line1\nchanged\nline3\n").unwrap();
        std::fs::remove_file(root.join("delete.txt")).unwrap();

        let after = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();
        assert_ne!(before.tree_sha, after.tree_sha);

        let changes = diff_snapshots(&root, &before.tree_sha, &after.tree_sha, &store)
            .await
            .unwrap();
        assert_eq!(changes.len(), 3);

        let deleted = changes
            .iter()
            .find(|c| c.path == root.join("delete.txt"))
            .expect("deleted file recorded");
        assert!(deleted.is_deletion());
        assert_eq!(
            deleted.before.load(&store).unwrap().as_deref(),
            Some("goodbye\n")
        );
        assert_eq!(deleted.after.load(&store).unwrap(), None);

        let modified = changes
            .iter()
            .find(|c| c.path == root.join("modify.txt"))
            .expect("modified file recorded");
        assert!(!modified.is_creation() && !modified.is_deletion());
        assert_eq!(
            modified.before.load(&store).unwrap().as_deref(),
            Some("line1\nline2\n")
        );
        assert_eq!(
            modified.after.load(&store).unwrap().as_deref(),
            Some("line1\nchanged\nline3\n")
        );
        assert_eq!((modified.added, modified.removed), (2, 1));

        let added = changes
            .iter()
            .find(|c| c.path == root.join("nested").join("added.txt"))
            .expect("added file recorded");
        assert!(added.is_creation());
        assert_eq!(added.before.load(&store).unwrap(), None);
        assert_eq!(
            added.after.load(&store).unwrap().as_deref(),
            Some("hello\nworld\n")
        );
    }

    #[tokio::test]
    async fn handles_unborn_repo_without_commits() {
        let (_dir, root) = repo();
        let store = BlobStore::in_memory();

        let before = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();
        std::fs::write(root.join("first.txt"), "brand new\n").unwrap();
        let after = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();

        let changes = diff_snapshots(&root, &before.tree_sha, &after.tree_sha, &store)
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, root.join("first.txt"));
        assert!(changes[0].is_creation());
        assert_eq!(
            changes[0].after.load(&store).unwrap().as_deref(),
            Some("brand new\n")
        );
    }

    #[tokio::test]
    async fn gitignored_files_are_ignored() {
        let (_dir, root) = repo();
        std::fs::write(root.join(".gitignore"), "*.log\nbuild/\n").unwrap();
        run(&root, &["add", ".gitignore"]);
        run(&root, &["commit", "-q", "-m", "gitignore"]);

        let store = BlobStore::in_memory();
        let before = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();

        std::fs::write(root.join("debug.log"), "noisy log\n").unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("build/out.txt"), "artifact\n").unwrap();
        std::fs::write(root.join("kept.txt"), "tracked-worthy\n").unwrap();

        let after = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();
        let changes = diff_snapshots(&root, &before.tree_sha, &after.tree_sha, &store)
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, root.join("kept.txt"));
    }

    #[tokio::test]
    async fn real_git_status_and_staged_index_remain_untouched() {
        let (_dir, root) = repo();
        std::fs::write(root.join("tracked.txt"), "base\n").unwrap();
        run(&root, &["add", "tracked.txt"]);
        run(&root, &["commit", "-q", "-m", "base"]);

        // Stage one version, write a different unstaged version, and add an untracked file.
        std::fs::write(root.join("tracked.txt"), "staged version\n").unwrap();
        run(&root, &["add", "tracked.txt"]);
        std::fs::write(root.join("tracked.txt"), "unstaged version\n").unwrap();
        std::fs::write(root.join("untracked.txt"), "hello\n").unwrap();

        let status_before = run(&root, &["status", "--porcelain=v1"]);
        let cached_before = run(&root, &["diff", "--cached"]);
        let head_before = run(&root, &["rev-parse", "HEAD"]);

        let store = BlobStore::in_memory();
        let tracker = ShadowTurnTracker::new(&root);
        tracker.capture_before("bash-1").await;
        std::fs::write(root.join("untracked.txt"), "hello edited\n").unwrap();
        let changes = tracker.finish_after("bash-1", &store).await;

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, root.join("untracked.txt"));
        assert_eq!(
            changes[0].before.load(&store).unwrap().as_deref(),
            Some("hello\n")
        );
        assert_eq!(
            changes[0].after.load(&store).unwrap().as_deref(),
            Some("hello edited\n")
        );

        // User's real git status, staged diff, and HEAD must be completely unchanged.
        assert_eq!(run(&root, &["status", "--porcelain=v1"]), status_before);
        assert_eq!(run(&root, &["diff", "--cached"]), cached_before);
        assert_eq!(run(&root, &["rev-parse", "HEAD"]), head_before);
    }

    #[tokio::test]
    async fn binary_non_utf8_and_oversized_files_are_skipped() {
        let (_dir, root) = repo();
        std::fs::write(root.join("text.txt"), "before\n").unwrap();
        run(&root, &["add", "."]);
        run(&root, &["commit", "-q", "-m", "init"]);

        let store = BlobStore::in_memory();
        let before = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();

        std::fs::write(root.join("binary.bin"), [0x00, 0x01, 0x02, 0xff]).unwrap();
        std::fs::write(root.join("bad_utf8.txt"), [0xff, 0xfe, 0xfd]).unwrap();
        std::fs::write(
            root.join("huge.txt"),
            vec![b'a'; (MAX_SNAPSHOT_FILE_BYTES as usize) + 64],
        )
        .unwrap();
        std::fs::write(root.join("text.txt"), "after\n").unwrap();

        let after = WorkspaceSnapshot::capture(&root).await.unwrap().unwrap();
        let changes = diff_snapshots(&root, &before.tree_sha, &after.tree_sha, &store)
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, root.join("text.txt"));
        assert_eq!(
            changes[0].after.load(&store).unwrap().as_deref(),
            Some("after\n")
        );
    }

    #[tokio::test]
    async fn turn_level_helpers_diff_across_multiple_steps() {
        let (_dir, root) = repo();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        run(&root, &["add", "."]);
        run(&root, &["commit", "-q", "-m", "init"]);

        let store = BlobStore::in_memory();
        let tracker = ShadowTurnTracker::new(&root);
        let turn_start = tracker.capture_turn_snapshot().await.unwrap().unwrap();

        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        std::fs::write(root.join("b.txt"), "created\n").unwrap();
        std::fs::write(root.join("a.txt"), "three\n").unwrap();

        let turn_end = tracker.capture_turn_snapshot().await.unwrap().unwrap();
        let changes = tracker
            .diff_turn_snapshots(&turn_start, &turn_end, &store)
            .await
            .unwrap();
        assert_eq!(changes.len(), 2);

        let a = changes
            .iter()
            .find(|c| c.path == root.join("a.txt"))
            .unwrap();
        assert_eq!(a.before.load(&store).unwrap().as_deref(), Some("one\n"));
        assert_eq!(a.after.load(&store).unwrap().as_deref(), Some("three\n"));

        let b = changes
            .iter()
            .find(|c| c.path == root.join("b.txt"))
            .unwrap();
        assert!(b.is_creation());
        assert_eq!(b.after.load(&store).unwrap().as_deref(), Some("created\n"));
    }
}
