//! File snapshots for diffs and rollbacks.
//!
//! When a tool writes a file, the content before and after the write is stored once in a
//! content-addressed [`BlobStore`] (`~/.zp/checkpoints/objects/<hash>`), and the tool
//! result's `details` keep only the hashes ([`RecordedChange`]). Together with the session
//! tree this gives a checkpoint before every user message: the state of each file at the
//! start of a turn is the `before` of its first change in that turn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use zp_tools::FileChange;

/// Content-addressed text storage (SHA-256), on disk or in memory.
#[derive(Clone)]
pub struct BlobStore {
    inner: Arc<Inner>,
}

enum Inner {
    Dir(PathBuf),
    Memory(Mutex<HashMap<String, Arc<str>>>),
}

impl std::fmt::Debug for BlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &*self.inner {
            Inner::Dir(dir) => f.debug_tuple("BlobStore").field(dir).finish(),
            Inner::Memory(_) => f.write_str("BlobStore(memory)"),
        }
    }
}

impl BlobStore {
    /// A store in `dir` (created on first write).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner::Dir(dir.into())),
        }
    }

    /// The store of a data directory: `<data>/checkpoints/objects`.
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self::at(crate::paths::checkpoints_dir(data_dir).join("objects"))
    }

    /// A store that lives as long as the process (for sessions without a file).
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(Inner::Memory(Mutex::default())),
        }
    }

    /// The hash under which `text` is stored.
    pub fn hash(text: &str) -> String {
        let digest = Sha256::digest(text.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Stores `text` (once) and returns its hash.
    pub fn put(&self, text: &str) -> anyhow::Result<String> {
        let hash = Self::hash(text);
        match &*self.inner {
            Inner::Memory(map) => {
                map.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .entry(hash.clone())
                    .or_insert_with(|| Arc::from(text));
            }
            Inner::Dir(dir) => {
                let path = blob_path(dir, &hash);
                if !path.is_file() {
                    let parent = path.parent().unwrap_or(dir);
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("could not create {}", parent.display()))?;
                    let mut temp = tempfile_in(parent)?;
                    std::io::Write::write_all(&mut temp.1, text.as_bytes())?;
                    drop(temp.1);
                    std::fs::rename(&temp.0, &path).or_else(|error| {
                        let _ = std::fs::remove_file(&temp.0);
                        // Another writer may have stored the same blob meanwhile.
                        if path.is_file() { Ok(()) } else { Err(error) }
                    })?;
                }
            }
        }
        Ok(hash)
    }

    /// The text stored under `hash`.
    pub fn get(&self, hash: &str) -> anyhow::Result<Arc<str>> {
        match &*self.inner {
            Inner::Memory(map) => map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(hash)
                .cloned()
                .with_context(|| format!("snapshot {hash} is missing")),
            Inner::Dir(dir) => {
                anyhow::ensure!(
                    hash.len() > 2 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid snapshot id {hash}"
                );
                let path = blob_path(dir, hash);
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("snapshot {hash} is missing"))?;
                Ok(Arc::from(text))
            }
        }
    }
}

fn blob_path(dir: &Path, hash: &str) -> PathBuf {
    dir.join(&hash[..2]).join(&hash[2..])
}

/// A uniquely named file in `dir`, for atomic writes.
fn tempfile_in(dir: &Path) -> anyhow::Result<(PathBuf, std::fs::File)> {
    for attempt in 0..100u32 {
        let path = dir.join(format!(
            ".tmp-{}-{}-{attempt}",
            std::process::id(),
            zp_ai::now_ms()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("could not create a snapshot file"),
        }
    }
    anyhow::bail!("could not create a snapshot file")
}

/// A version of a file in a recorded change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentRef {
    /// The file did not exist.
    Absent,
    /// Stored in the [`BlobStore`].
    Blob(String),
    /// Kept in the session itself (changes recorded before snapshots existed).
    Inline(Arc<str>),
}

impl ContentRef {
    /// The content (`None` for [`ContentRef::Absent`]).
    pub fn load(&self, store: &BlobStore) -> anyhow::Result<Option<Arc<str>>> {
        match self {
            Self::Absent => Ok(None),
            Self::Blob(hash) => store.get(hash).map(Some),
            Self::Inline(text) => Ok(Some(text.clone())),
        }
    }

    /// Whether this is [`ContentRef::Absent`].
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    /// Whether both refer to the same content (without loading blobs).
    pub fn same_as(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }

    fn identity(&self) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Blob(hash) => Some(hash.clone()),
            Self::Inline(text) => Some(BlobStore::hash(text)),
        }
    }

    fn from_hash(hash: Option<String>) -> Self {
        hash.map_or(Self::Absent, Self::Blob)
    }

    fn hash(&self) -> Option<String> {
        self.identity()
    }
}

/// A file change as recorded in a session: `write`/`edit` tool results and file
/// restores.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedChange {
    /// Absolute path.
    pub path: PathBuf,
    pub before: ContentRef,
    pub after: ContentRef,
    /// Lines added.
    pub added: usize,
    /// Lines removed.
    pub removed: usize,
}

/// The stored form of a [`RecordedChange`] in result `details`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredDetails {
    path: String,
    before_hash: Option<String>,
    after_hash: Option<String>,
    #[serde(default)]
    added: usize,
    #[serde(default)]
    removed: usize,
}

/// An inline file change emitted by a tool (`write`, `edit`, or entries of `apply_patch`),
/// where `after` may be absent/`null` for deletions.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InlineChange {
    path: String,
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    after: Option<String>,
}

fn parse_inline_change(details: &Value) -> Option<InlineChange> {
    let obj = details.as_object()?;
    if obj.contains_key("beforeHash") || obj.contains_key("afterHash") {
        return None;
    }
    if !obj.contains_key("before") && !obj.contains_key("after") {
        return None;
    }
    let change: InlineChange = serde_json::from_value(details.clone()).ok()?;
    if change.before.is_none() && change.after.is_none() {
        return None;
    }
    Some(change)
}

impl RecordedChange {
    /// Stores both versions in `store` and records the change between them.
    pub fn store(
        store: &BlobStore,
        path: impl Into<PathBuf>,
        before: Option<&str>,
        after: Option<&str>,
    ) -> anyhow::Result<Self> {
        let (added, removed) = crate::diff::line_stats(before, after);
        let put = |text: Option<&str>| -> anyhow::Result<ContentRef> {
            Ok(match text {
                Some(text) => ContentRef::Blob(store.put(text)?),
                None => ContentRef::Absent,
            })
        };
        Ok(Self {
            path: path.into(),
            before: put(before)?,
            after: put(after)?,
            added,
            removed,
        })
    }

    /// Reads a change from tool result `details`: the stored form, or an inline change
    /// (including `write` / `edit` [`FileChange`] and `apply_patch` deletion records).
    pub fn from_details(details: &Value) -> Option<Self> {
        if details.get("beforeHash").is_some() || details.get("afterHash").is_some() {
            let stored: StoredDetails = serde_json::from_value(details.clone()).ok()?;
            return Some(Self {
                path: PathBuf::from(stored.path),
                before: ContentRef::from_hash(stored.before_hash),
                after: ContentRef::from_hash(stored.after_hash),
                added: stored.added,
                removed: stored.removed,
            });
        }
        if let Some(change) = FileChange::from_details(details) {
            let (added, removed) = change.line_stats();
            return Some(Self {
                path: PathBuf::from(&change.path),
                before: change.before.map_or(ContentRef::Absent, |text| {
                    ContentRef::Inline(Arc::from(text))
                }),
                after: ContentRef::Inline(Arc::from(change.after)),
                added,
                removed,
            });
        }
        let inline = parse_inline_change(details)?;
        let (added, removed) =
            crate::diff::line_stats(inline.before.as_deref(), inline.after.as_deref());
        Some(Self {
            path: PathBuf::from(inline.path),
            before: inline.before.map_or(ContentRef::Absent, |text| {
                ContentRef::Inline(Arc::from(text))
            }),
            after: inline.after.map_or(ContentRef::Absent, |text| {
                ContentRef::Inline(Arc::from(text))
            }),
            added,
            removed,
        })
    }

    /// The changes recorded in tool result `details`: the `changes` list of a subagent
    /// that edited files, or the single change of a `write` / `edit` result.
    pub fn all_from_details(details: &Value) -> Vec<Self> {
        match details.get("changes").and_then(Value::as_array) {
            Some(changes) => changes.iter().filter_map(Self::from_details).collect(),
            None => Self::from_details(details).into_iter().collect(),
        }
    }

    /// The stored form, as result `details`. Inline contents are referenced by hash, so
    /// only use this for changes created with [`RecordedChange::store`].
    pub fn to_details(&self) -> Value {
        serde_json::to_value(StoredDetails {
            path: self.path.to_string_lossy().replace('\\', "/"),
            before_hash: self.before.hash(),
            after_hash: self.after.hash(),
            added: self.added,
            removed: self.removed,
        })
        .unwrap_or(Value::Null)
    }

    /// Whether the change created the file.
    pub fn is_creation(&self) -> bool {
        self.before.is_absent()
    }

    /// Whether the change deleted the file.
    pub fn is_deletion(&self) -> bool {
        self.after.is_absent()
    }
}

/// Moves the contents of a tool's inline file change details (single [`FileChange`] or
/// multi-file `{"changes": [...]}` array) into `store`; `None` when `details` contain no
/// inline changes.
pub fn store_tool_change(store: &BlobStore, details: &Value) -> Option<anyhow::Result<Value>> {
    if let Some(entries) = details.get("changes").and_then(Value::as_array) {
        if !entries
            .iter()
            .any(|entry| parse_inline_change(entry).is_some())
        {
            return None;
        }
        return Some((|| {
            let mut stored_entries = Vec::with_capacity(entries.len());
            for entry in entries {
                if let Some(inline) = parse_inline_change(entry) {
                    let recorded = RecordedChange::store(
                        store,
                        &inline.path,
                        inline.before.as_deref(),
                        inline.after.as_deref(),
                    )?;
                    stored_entries.push(recorded.to_details());
                } else {
                    stored_entries.push(entry.clone());
                }
            }
            let mut updated = details.clone();
            if let Some(obj) = updated.as_object_mut() {
                obj.insert("changes".into(), Value::Array(stored_entries));
            }
            Ok(updated)
        })());
    }
    let inline = parse_inline_change(details)?;
    Some(
        RecordedChange::store(
            store,
            &inline.path,
            inline.before.as_deref(),
            inline.after.as_deref(),
        )
        .map(|recorded| recorded.to_details()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blobs_on_disk_and_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        for store in [BlobStore::at(dir.path()), BlobStore::in_memory()] {
            let hash = store.put("hello\n").unwrap();
            assert_eq!(hash.len(), 64);
            assert_eq!(store.put("hello\n").unwrap(), hash, "stored once");
            assert_eq!(&*store.get(&hash).unwrap(), "hello\n");
            assert!(store.get(&BlobStore::hash("other")).is_err());
        }
        let hash = BlobStore::hash("hello\n");
        assert!(dir.path().join(&hash[..2]).join(&hash[2..]).is_file());
        assert!(BlobStore::at(dir.path()).get("../../etc").is_err());
    }

    #[test]
    fn changes_round_trip_through_details() {
        let store = BlobStore::in_memory();
        let inline = FileChange {
            path: "/p/a.txt".into(),
            before: Some("a\nb\n".into()),
            after: "a\nc\n".into(),
        }
        .to_details();
        let stored = store_tool_change(&store, &inline).unwrap().unwrap();
        assert!(stored.get("after").is_none(), "contents leave the session");
        assert!(store_tool_change(&store, &stored).is_none());

        let from_inline = RecordedChange::from_details(&inline).unwrap();
        let from_stored = RecordedChange::from_details(&stored).unwrap();
        assert_eq!((from_stored.added, from_stored.removed), (1, 1));
        assert!(from_inline.after.same_as(&from_stored.after));
        assert!(from_inline.before.same_as(&from_stored.before));
        assert_eq!(&*from_stored.after.load(&store).unwrap().unwrap(), "a\nc\n");

        let created = RecordedChange::store(&store, "/p/new", None, Some("x\n")).unwrap();
        let back = RecordedChange::from_details(&created.to_details()).unwrap();
        assert_eq!(back, created);
        assert!(back.is_creation() && !back.is_deletion());
        assert_eq!(back.before.load(&store).unwrap(), None);
    }

    #[test]
    fn inline_deletion_and_multi_file_changes_round_trip() {
        let store = BlobStore::in_memory();
        let inline_delete = serde_json::json!({
            "path": "/p/gone.txt",
            "before": "line 1\nline 2\n",
            "after": null
        });
        let from_inline = RecordedChange::from_details(&inline_delete).unwrap();
        assert!(from_inline.is_deletion());
        assert_eq!((from_inline.added, from_inline.removed), (0, 2));

        let multi = serde_json::json!({
            "changes": [
                {"path": "/p/added.txt", "before": null, "after": "hello\n"},
                {"path": "/p/edited.txt", "before": "old\n", "after": "new\n"},
                {"path": "/p/gone.txt", "before": "bye\n", "after": null}
            ]
        });
        let stored = store_tool_change(&store, &multi).unwrap().unwrap();
        assert!(
            store_tool_change(&store, &stored).is_none(),
            "already stored multi-file changes are not rewritten again"
        );
        let changes = RecordedChange::all_from_details(&stored);
        assert_eq!(changes.len(), 3);
        assert!(changes[0].is_creation());
        assert_eq!(&*changes[0].after.load(&store).unwrap().unwrap(), "hello\n");
        assert_eq!(&*changes[1].before.load(&store).unwrap().unwrap(), "old\n");
        assert_eq!(&*changes[1].after.load(&store).unwrap().unwrap(), "new\n");
        assert!(changes[2].is_deletion());
        assert_eq!(&*changes[2].before.load(&store).unwrap().unwrap(), "bye\n");
        assert_eq!(changes[2].after.load(&store).unwrap(), None);
    }

    #[tokio::test]
    async fn apply_patch_stored_in_changelog_and_reverted_via_restore_plan() {
        use tokio_util::sync::CancellationToken;
        use zp_agent::{AgentMessage, AgentTool as _, ToolContext};
        use zp_ai::{Message, ToolCall, ToolResultMessage};
        use zp_session::Session;
        use zp_tools::ApplyPatchTool;

        use crate::changes::{ChangeLog, Scope};
        use crate::restore::RestorePlan;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("update.txt"), "before\n").unwrap();
        std::fs::write(root.join("delete.txt"), "goodbye\n").unwrap();
        std::fs::write(root.join("old.txt"), "move me\n").unwrap();

        let patch = "\
*** Begin Patch
*** Add File: add.txt
+created
*** Update File: update.txt
@@
-before
+after
*** Delete File: delete.txt
*** Update File: old.txt
*** Move to: sub/new.txt
@@
-move me
+moved and edited
*** End Patch
";
        let tool = ApplyPatchTool::new(root);
        let result = tool
            .execute(
                serde_json::json!({ "patch": patch }),
                ToolContext::detached("patch-1", CancellationToken::new()),
            )
            .await
            .unwrap();

        let store = BlobStore::in_memory();
        let raw_details = result.details.expect("apply_patch emits details");
        let stored_details = store_tool_change(&store, &raw_details)
            .expect("inline changes are stored")
            .unwrap();

        let mut session = Session::in_memory(root);
        session
            .append_message(AgentMessage::user("apply a multi-file patch"))
            .unwrap();
        let call = ToolCall {
            id: "patch-1".into(),
            name: "apply_patch".into(),
            arguments: serde_json::json!({ "patch": patch }),
        };
        let mut tool_msg = ToolResultMessage::text(&call, "ok", false);
        tool_msg.details = Some(stored_details);
        session
            .append_message(AgentMessage::Llm(Message::ToolResult(tool_msg)))
            .unwrap();

        let log = ChangeLog::from_path(&session.branch_path(None));
        assert_eq!(log.tool_changes("patch-1").len(), 5);
        assert_eq!(log.files(Scope::Session).len(), 5);

        let targets = log.revert_targets(Scope::Group(0), None);
        let plan = RestorePlan::prepare(&targets, &store).unwrap();
        assert_eq!(plan.conflicts().count(), 0);
        let applied = plan.apply(false, &store);
        assert!(applied.error.is_none(), "{:?}", applied.error);
        assert!(applied.changed_since_prepare.is_empty());

        // Everything is back to its original pre-patch state!
        assert!(!root.join("add.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("update.txt")).unwrap(),
            "before\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("delete.txt")).unwrap(),
            "goodbye\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("old.txt")).unwrap(),
            "move me\n"
        );
        assert!(!root.join("sub/new.txt").exists());
    }
}
