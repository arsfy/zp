//! Incremental runtime context updates that keep the system prompt prefix cache-stable.

use std::path::PathBuf;

use serde_json::json;
use zp_agent::CustomMessage;

use crate::permissions::PermissionMode;
use crate::plan;
use crate::system_prompt::{
    ContextFile, format_project_context, format_scratch_directory, normalize_path,
};

/// `custom_type` of transcript messages carrying incremental runtime context updates.
pub const CONTEXT_UPDATE_TYPE: &str = "zp.context_update";

/// Exit notice emitted when Plan mode is disabled after the prompt prefix is frozen.
pub const PLAN_MODE_DISABLED_NOTICE: &str =
    "Plan mode is now disabled. Normal tools are restored and you may implement changes.";

/// Mutable runtime state that affects model instructions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DynamicContext {
    /// Working directory.
    pub cwd: PathBuf,
    /// Active permission mode, when a permission gate is attached.
    pub permission_mode: Option<PermissionMode>,
    /// Session-private temporary directory advertised to the model, if any.
    pub scratch_directory: Option<PathBuf>,
    /// Whether the project is trusted to supply repository instructions.
    pub trusted: bool,
    /// Active project and global instruction files.
    pub context_files: Vec<ContextFile>,
    /// Rendered skills listing (see [`crate::resources::Resources::skills_prompt`]).
    pub skills_prompt: String,
    /// Whether Plan mode is enabled.
    pub plan_mode: bool,
}

impl DynamicContext {
    /// Whether any model-relevant field differs between `self` and `next`.
    pub fn has_changes(&self, next: &Self) -> bool {
        self.cwd != next.cwd
            || self.scratch_directory != next.scratch_directory
            || self.permission_mode != next.permission_mode
            || self.trusted != next.trusted
            || self.context_files != next.context_files
            || self.skills_prompt.trim() != next.skills_prompt.trim()
            || self.plan_mode != next.plan_mode
    }

    /// Computes a deterministic XML-tagged [`CustomMessage`] describing only the sections
    /// that changed between `self` and `next`, or `None` when nothing relevant changed.
    pub fn diff_message(&self, next: &Self) -> Option<CustomMessage> {
        let mut sections: Vec<(&'static str, String)> = Vec::new();
        let mut changed: Vec<&'static str> = Vec::new();

        if self.cwd != next.cwd || self.scratch_directory != next.scratch_directory {
            let mut lines = Vec::new();
            if self.cwd != next.cwd {
                lines.push(format!("Working directory: {}", normalize_path(&next.cwd)));
            }
            if self.scratch_directory != next.scratch_directory {
                match &next.scratch_directory {
                    Some(path) => {
                        lines.push(format!(
                            "Session scratch directory: {}",
                            format_scratch_directory(path)
                        ));
                    }
                    None => {
                        lines.push("Session scratch directory: disabled.".to_owned());
                    }
                }
            }
            sections.push(("environment_update", lines.join("\n")));
            changed.push("environment");
        }

        if self.permission_mode != next.permission_mode {
            let body = match next.permission_mode {
                Some(mode) => format!(
                    "Permission mode: {} ({}) — {}",
                    mode.cli_name(),
                    mode.label(),
                    mode.description()
                ),
                None => "Permission mode: unrestricted (no permission gate).".to_owned(),
            };
            sections.push(("permissions_update", body));
            changed.push("permissions");
        }

        if self.trusted != next.trusted || self.context_files != next.context_files {
            let body = if self.context_files != next.context_files {
                match format_project_context(&next.context_files) {
                    Some(text) => text,
                    None if !next.trusted => {
                        "Project trust disabled; project-specific instructions are no longer active."
                            .to_owned()
                    }
                    None => "Project-specific instructions have been cleared.".to_owned(),
                }
            } else if next.trusted {
                "Project trust enabled.".to_owned()
            } else {
                "Project trust disabled; project-specific instructions are inactive.".to_owned()
            };
            sections.push(("project_context_update", body));
            changed.push("projectContext");
        }

        if self.skills_prompt.trim() != next.skills_prompt.trim() {
            let trimmed = next.skills_prompt.trim();
            let body = if trimmed.is_empty() {
                "No skills are currently available.".to_owned()
            } else {
                trimmed.to_owned()
            };
            sections.push(("skills_update", body));
            changed.push("skills");
        }

        if self.plan_mode != next.plan_mode {
            let body = if next.plan_mode {
                plan::INSTRUCTIONS.to_owned()
            } else {
                PLAN_MODE_DISABLED_NOTICE.to_owned()
            };
            sections.push(("plan_mode", body));
            changed.push("planMode");
        }

        if sections.is_empty() {
            return None;
        }

        let body = sections
            .into_iter()
            .map(|(tag, content)| format!("<{tag}>\n{content}\n</{tag}>"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut message = CustomMessage::text(CONTEXT_UPDATE_TYPE, body);
        message.display = false;
        message.details = Some(json!({ "changed": changed }));
        Some(message)
    }
}

/// Tracks the dynamic context reflected in the conversation and any pending update waiting
/// to be emitted as an incremental [`CustomMessage`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptCacheState {
    last_sent: DynamicContext,
    pending: Option<DynamicContext>,
}

impl PromptCacheState {
    /// Creates a tracker initialized with the dynamic context embedded in the initial prompt.
    pub fn new(initial: DynamicContext) -> Self {
        Self {
            last_sent: initial,
            pending: None,
        }
    }

    /// Resets the baseline after rebuilding the system prompt directly (before any assistant
    /// response has established a prompt cache prefix).
    pub fn reset(&mut self, current: DynamicContext) {
        self.last_sent = current;
        self.pending = None;
    }

    /// Records the latest runtime dynamic context. Clears the pending delta if it returns
    /// to the last-sent state.
    pub fn update(&mut self, next: DynamicContext) {
        if self.last_sent.has_changes(&next) {
            self.pending = Some(next);
        } else {
            self.pending = None;
        }
    }

    /// Whether a non-empty incremental context update is waiting to be emitted.
    pub fn has_pending(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|next| self.last_sent.has_changes(next))
    }

    /// The dynamic context currently reflected in the conversation.
    pub fn last_sent(&self) -> &DynamicContext {
        &self.last_sent
    }

    /// The latest pending dynamic context waiting to be emitted, if any.
    pub fn pending(&self) -> Option<&DynamicContext> {
        self.pending.as_ref()
    }

    /// Computes the pending diff without advancing `last_sent` (used for mid-run injection
    /// before the next persisted prompt).
    pub fn peek_update(&self) -> Option<CustomMessage> {
        let next = self.pending.as_ref()?;
        self.last_sent.diff_message(next)
    }

    /// Computes the diff from `last_sent` to `pending`, advances `last_sent`, and returns
    /// the resulting [`CustomMessage`].
    pub fn take_update(&mut self) -> Option<CustomMessage> {
        let next = self.pending.take()?;
        let message = self.last_sent.diff_message(&next);
        self.last_sent = next;
        message
    }

    /// Restores the previous `last_sent` baseline if a prompt run failed before starting,
    /// preserving any newer updates recorded concurrently.
    pub(crate) fn restore_after_failed_start(&mut self, previous_last_sent: DynamicContext) {
        let latest = self
            .pending
            .take()
            .unwrap_or_else(|| self.last_sent.clone());
        self.last_sent = previous_last_sent;
        self.update(latest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zp_ai::UserContent;

    fn base_context() -> DynamicContext {
        DynamicContext {
            cwd: PathBuf::from("/work/app"),
            permission_mode: Some(PermissionMode::Ask),
            scratch_directory: Some(PathBuf::from("/tmp/zp-session-1")),
            trusted: false,
            context_files: Vec::new(),
            skills_prompt: String::new(),
            plan_mode: false,
        }
    }

    fn message_text(message: &CustomMessage) -> String {
        message
            .content
            .iter()
            .filter_map(UserContent::as_text)
            .collect()
    }

    #[test]
    fn unchanged_context_produces_no_diff() {
        let ctx = base_context();
        assert!(!ctx.has_changes(&ctx));
        assert!(ctx.diff_message(&ctx).is_none());

        let mut whitespace_only = ctx.clone();
        whitespace_only.skills_prompt = "   \n\t ".into();
        assert!(!ctx.has_changes(&whitespace_only));
        assert!(ctx.diff_message(&whitespace_only).is_none());
    }

    #[test]
    fn plan_mode_toggle_emits_instructions_and_exit_notice() {
        let base = base_context();
        let mut planning = base.clone();
        planning.plan_mode = true;

        let enter = base.diff_message(&planning).unwrap();
        assert_eq!(enter.custom_type, CONTEXT_UPDATE_TYPE);
        assert!(!enter.display);
        assert_eq!(enter.details, Some(json!({ "changed": ["planMode"] })));
        let enter_text = message_text(&enter);
        assert_eq!(
            enter_text,
            format!("<plan_mode>\n{}\n</plan_mode>", plan::INSTRUCTIONS)
        );

        let leave = planning.diff_message(&base).unwrap();
        assert_eq!(leave.details, Some(json!({ "changed": ["planMode"] })));
        assert_eq!(
            message_text(&leave),
            format!("<plan_mode>\n{PLAN_MODE_DISABLED_NOTICE}\n</plan_mode>")
        );
    }

    #[test]
    fn trust_and_project_context_changes_emit_project_context_update() {
        let base = base_context();
        let mut trusted = base.clone();
        trusted.trusted = true;
        trusted.context_files = vec![ContextFile {
            path: PathBuf::from("/work/app/AGENTS.md"),
            content: "Run cargo test after edits.\n".into(),
        }];

        let msg = base.diff_message(&trusted).unwrap();
        assert_eq!(msg.details, Some(json!({ "changed": ["projectContext"] })));
        let text = message_text(&msg);
        assert!(text.starts_with("<project_context_update>\n"));
        assert!(text.contains(
            "<project_instructions path=\"/work/app/AGENTS.md\">\nRun cargo test after edits.\n</project_instructions>"
        ));
        assert!(text.ends_with("\n</project_context_update>"));

        let revoked = trusted.diff_message(&base).unwrap();
        assert_eq!(
            revoked.details,
            Some(json!({ "changed": ["projectContext"] }))
        );
        assert!(message_text(&revoked).contains("Project trust disabled"));
    }

    #[test]
    fn permissions_and_environment_changes_emit_targeted_sections() {
        let base = base_context();
        let mut next = base.clone();
        next.cwd = PathBuf::from("/work/other");
        next.scratch_directory = None;
        next.permission_mode = Some(PermissionMode::FullAuto);

        let msg = base.diff_message(&next).unwrap();
        assert_eq!(
            msg.details,
            Some(json!({ "changed": ["environment", "permissions"] }))
        );
        let text = message_text(&msg);
        assert!(text.contains("<environment_update>"));
        assert!(text.contains("Working directory: /work/other"));
        assert!(text.contains("Session scratch directory: disabled."));
        assert!(text.contains("<permissions_update>"));
        assert!(text.contains("full-auto"));
        assert!(!text.contains("<plan_mode>"));
        assert!(!text.contains("<skills_update>"));
        assert!(!text.contains("<project_context_update>"));
    }

    #[test]
    fn skills_changes_emit_skills_update() {
        let base = base_context();
        let mut with_skills = base.clone();
        with_skills.skills_prompt =
            "<available_skills><skill>release</skill></available_skills>".into();

        let added = base.diff_message(&with_skills).unwrap();
        assert_eq!(added.details, Some(json!({ "changed": ["skills"] })));
        assert_eq!(
            message_text(&added),
            "<skills_update>\n<available_skills><skill>release</skill></available_skills>\n</skills_update>"
        );

        let cleared = with_skills.diff_message(&base).unwrap();
        assert_eq!(cleared.details, Some(json!({ "changed": ["skills"] })));
        assert_eq!(
            message_text(&cleared),
            "<skills_update>\nNo skills are currently available.\n</skills_update>"
        );
    }

    #[test]
    fn tracker_coalesces_cancels_round_trips_and_advances_baseline() {
        let base = base_context();
        let mut tracker = PromptCacheState::new(base.clone());
        assert!(!tracker.has_pending());
        assert!(tracker.take_update().is_none());

        // Toggling plan mode on then off before sending yields no update.
        let mut planning = base.clone();
        planning.plan_mode = true;
        tracker.update(planning.clone());
        assert!(tracker.has_pending());
        tracker.update(base.clone());
        assert!(!tracker.has_pending());
        assert!(tracker.take_update().is_none());

        // Multiple changes coalesce into one deterministic diff.
        let mut combined = planning;
        combined.permission_mode = Some(PermissionMode::AutoEdit);
        tracker.update(combined.clone());
        assert!(tracker.has_pending());
        assert!(tracker.peek_update().is_some());
        assert!(tracker.has_pending(), "peek must not consume the update");

        let msg = tracker.take_update().unwrap();
        assert_eq!(
            msg.details,
            Some(json!({ "changed": ["permissions", "planMode"] }))
        );
        assert!(!tracker.has_pending());
        assert_eq!(tracker.last_sent(), &combined);
        assert!(tracker.take_update().is_none());

        // Restore after a failed start brings the pending delta back.
        tracker.restore_after_failed_start(base);
        assert!(tracker.has_pending());
        assert_eq!(tracker.pending(), Some(&combined));
    }
}
