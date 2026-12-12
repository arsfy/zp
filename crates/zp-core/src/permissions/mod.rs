//! Permissions for tool calls: which calls run on their own and which need the user.
//!
//! A [`PermissionGate`] sits in the agent's `before_tool_call` hook. For each call it
//! [evaluates](PermissionPolicy::evaluate) the [`PermissionMode`], the project scope and
//! the grants made for the session; calls that need approval go to an [`Approver`] (the
//! GUI's approval card, a terminal prompt), and in auto-review mode first to a review
//! model.

pub mod jev;
pub mod review;
pub mod shell;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use zp_agent::{AgentMessage, ToolCallDecision};
use zp_ai::{Message, Model, Models, UserContent};

/// How much the agent may do without asking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionMode {
    /// Read-only commands and session scratch cleanup run automatically.
    #[default]
    Ask,
    /// File changes, including workspace-local removals, and routine commands run automatically.
    AutoEdit,
    /// Like `AutoEdit`, with a model reviewing other commands that do not require the user.
    AutoReview,
    /// Everything runs.
    FullAuto,
}

impl PermissionMode {
    pub const ALL: [Self; 4] = [Self::Ask, Self::AutoEdit, Self::AutoReview, Self::FullAuto];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask every time",
            Self::AutoEdit => "Auto-approve edits",
            Self::AutoReview => "Auto-review",
            Self::FullAuto => "Full auto",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Ask => {
                "Approve commands and file changes. Read-only commands, echo output and verified session scratch cleanup run automatically"
            }
            Self::AutoEdit => {
                "Auto-approve file changes, echo writes in the project, Python scripts and routine local Git operations"
            }
            Self::AutoReview => {
                "Like auto-approve edits; a review model checks other commands; destructive ones need you"
            }
            Self::FullAuto => "Everything runs without asking",
        }
    }

    /// The command line spelling: `ask`, `auto-edit`, `auto-review`, `full-auto`.
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AutoEdit => "auto-edit",
            Self::AutoReview => "auto-review",
            Self::FullAuto => "full-auto",
        }
    }

    pub fn from_cli_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.cli_name() == name)
    }
}

/// What a tool can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    /// Reads files (`read`, `grep`, `find`, `ls`).
    Read,
    /// Changes files (`write`, `edit`, `apply_patch`).
    Edit,
    /// Runs commands (`bash`, `exec_command`, `write_stdin`).
    Execute,
    /// Talks to the user or tracks progress (`ask`, `todo`); never needs approval.
    Interaction,
    /// Anything else (extensions).
    Other,
}

impl ToolKind {
    pub fn of(tool: &str) -> Self {
        match tool {
            "read" | "grep" | "find" | "ls" => Self::Read,
            "write" | "edit" | "apply_patch" => Self::Edit,
            "bash" | "exec_command" | "write_stdin" => Self::Execute,
            "ask" | "todo" => Self::Interaction,
            _ => Self::Other,
        }
    }
}

/// Why a call needs the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskReason {
    /// The permission mode asks for this kind of call.
    Mode(PermissionMode),
    /// It accesses files outside the project.
    OutsideProject(Vec<PathBuf>),
    /// A destructive or high-risk command.
    Dangerous(String),
    /// The shell classifier could not determine what would run.
    UnverifiedShell,
    /// The review model did not approve it.
    Review(String),
    /// The delegation policy asks before sending a task to a child model.
    Delegation,
}

impl AskReason {
    pub fn describe(&self) -> String {
        match self {
            Self::Mode(mode) => format!("{} is on", mode.label()),
            Self::OutsideProject(paths) => format!(
                "Outside the project: {}",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Dangerous(why) => format!("Potentially destructive: {why}"),
            Self::UnverifiedShell => "Shell command could not be verified".to_owned(),
            Self::Review(why) => format!("Review model: {why}"),
            Self::Delegation => {
                "The task and the files the subagent reads are sent to this model".to_owned()
            }
        }
    }
}

/// What "approve for session" allows from then on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SessionGrant {
    /// Every file change in the project.
    Edits,
    /// Commands starting with this prefix (`cargo test`).
    Command(String),
    /// Files in this directory (outside the project).
    Directory(PathBuf),
    /// Every call of this tool.
    Tool(String),
}

impl SessionGrant {
    pub fn describe(&self) -> String {
        match self {
            Self::Edits => "file changes".to_owned(),
            Self::Command(prefix) => format!("`{prefix}`"),
            Self::Directory(dir) => format!("files in {}", dir.display()),
            Self::Tool(tool) => format!("the {tool} tool"),
        }
    }
}

/// A tool call waiting for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    pub tool_call_id: String,
    pub tool_name: String,
    pub kind: ToolKind,
    /// One line describing the call (`bash cargo test`, `edit src/main.rs`).
    pub summary: String,
    /// The validated arguments.
    pub args: Value,
    /// The full command of a `bash` or `exec_command` call.
    pub command: Option<String>,
    /// Where a delegated call sends its task: the model and its endpoint.
    pub destination: Option<String>,
    /// What the call would do in plain words, from the review model that handed it to
    /// the user.
    pub description: Option<String>,
    pub reasons: Vec<AskReason>,
    /// What "approve for session" would grant; empty when it is not offered (destructive
    /// commands).
    pub grants: Vec<SessionGrant>,
}

/// The user's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Allow, and the request's grants for the rest of the session.
    AllowForSession,
    /// Deny, with a reason for the model.
    Deny(Option<String>),
}

/// Asks the user about tool calls.
pub trait Approver: Send + Sync {
    /// Resolves when the user answers (dropping the request counts as a denial).
    fn approve(&self, request: PermissionRequest) -> BoxFuture<'static, Decision>;

    /// The review model started (`true`) or stopped (`false`) looking at call
    /// `tool_call_id`, which waits meanwhile; the user can be shown it is not running yet.
    fn reviewing(&self, _tool_call_id: &str, _active: bool) {}
}

/// Tells the approver a review stopped, however it ended (also when cancelled).
struct Reviewing<'a> {
    approver: &'a dyn Approver,
    tool_call_id: &'a str,
}

impl<'a> Reviewing<'a> {
    fn start(approver: &'a dyn Approver, tool_call_id: &'a str) -> Self {
        approver.reviewing(tool_call_id, true);
        Self {
            approver,
            tool_call_id,
        }
    }
}

impl Drop for Reviewing<'_> {
    fn drop(&mut self) {
        self.approver.reviewing(self.tool_call_id, false);
    }
}

/// The rules for a project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionPolicy {
    pub mode: PermissionMode,
    /// The project directory (canonical).
    pub root: PathBuf,
    /// Directories outside the project the tools may use without asking.
    pub additional_directories: Vec<PathBuf>,
    /// User skill directories available to read-only tools.
    pub skill_read_directories: Vec<PathBuf>,
    /// Command prefixes that run without asking (unless destructive).
    pub allow_commands: Vec<String>,
    /// The review model (`provider/model`); `None` picks a cheap model of the agent's
    /// provider.
    pub review_model: Option<String>,
    /// How much the review model reasons; clamped to what the model supports.
    pub review_thinking: zp_ai::ThinkingLevel,
    pub review_backend: ReviewBackend,
    pub review_jev: jev::JevSettings,
    /// Temporary directories (canonical) the tools may use as scratch space. Edit modes
    /// allow verified removals there.
    pub temp_directories: Vec<PathBuf>,
}

/// Which service decides calls that reach Auto-review.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReviewBackend {
    #[default]
    Llm,
    Jev,
}

/// Grants made with "approve for session".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub edits: bool,
    pub commands: Vec<String>,
    pub directories: Vec<PathBuf>,
    pub tools: HashSet<String>,
}

impl Grants {
    pub fn add(&mut self, grant: &SessionGrant) {
        match grant {
            SessionGrant::Edits => self.edits = true,
            SessionGrant::Command(prefix) => {
                if !self.commands.contains(prefix) {
                    self.commands.push(prefix.clone());
                }
            }
            SessionGrant::Directory(dir) => {
                if !self.directories.contains(dir) {
                    self.directories.push(dir.clone());
                }
            }
            SessionGrant::Tool(tool) => {
                self.tools.insert(tool.clone());
            }
        }
    }
}

/// The verdict on a call before anyone is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Evaluation {
    Allow,
    /// Ask the review model (auto-review mode); `grants` apply if it escalates.
    Review {
        grants: Vec<SessionGrant>,
    },
    Ask {
        reasons: Vec<AskReason>,
        grants: Vec<SessionGrant>,
    },
}

/// The canonical form of `path`: symlinks of its longest existing ancestor resolved.
fn canonical(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            let mut out = canonical;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// The files a call reads or writes (for scope checks).
pub fn tool_paths(tool: &str, args: &Value, cwd: &Path) -> Vec<PathBuf> {
    let path = |default: Option<&str>| {
        args["path"]
            .as_str()
            .or(default)
            .map(|p| canonical(&zp_tools::resolve_path(cwd, p)))
    };
    match tool {
        "read" | "write" | "edit" => path(None).into_iter().collect(),
        "apply_patch" => args
            .get("patch")
            .or_else(|| args.get("input"))
            .and_then(Value::as_str)
            .and_then(|patch| zp_tools::apply_patch::patch_paths(patch).ok())
            .map(|paths| {
                paths
                    .into_iter()
                    .map(|p| canonical(&zp_tools::resolve_path(cwd, &p)))
                    .collect()
            })
            .unwrap_or_default(),
        "ls" | "grep" | "find" => path(Some(".")).into_iter().collect(),
        "exec_command" => args["workdir"]
            .as_str()
            .filter(|dir| !dir.trim().is_empty())
            .map(|dir| canonical(&zp_tools::resolve_path(cwd, dir)))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

impl PermissionPolicy {
    /// Whether the app has a configured reviewer for this policy.
    pub fn review_is_configured(&self, models: &Models) -> bool {
        match self.review_backend {
            ReviewBackend::Llm => self
                .review_model
                .as_deref()
                .and_then(|spec| models.find(spec))
                .is_some_and(|model| models.resolve_auth(&model.provider).is_some()),
            ReviewBackend::Jev => self.review_jev.endpoint().is_ok(),
        }
    }

    /// Whether `path` (canonical) is inside the project or an allowed directory.
    pub fn in_scope(&self, path: &Path, grants: &Grants) -> bool {
        path.starts_with(&self.root)
            || self
                .additional_directories
                .iter()
                .chain(&self.temp_directories)
                .chain(&grants.directories)
                .any(|dir| path.starts_with(dir))
    }

    /// Decides whether a call may run, needs review or needs the user. The gate adds
    /// its session scratch directory when checking live tool calls.
    pub fn evaluate(&self, tool: &str, args: &Value, grants: &Grants) -> Evaluation {
        self.evaluate_with_scratch(tool, args, grants, None)
    }

    fn evaluate_with_scratch(
        &self,
        tool: &str,
        args: &Value,
        grants: &Grants,
        session_scratch: Option<&Path>,
    ) -> Evaluation {
        let kind = ToolKind::of(tool);
        let mut reasons = Vec::new();
        let mut offer = Vec::new();
        let mut review = false;

        if self.mode != PermissionMode::FullAuto {
            let outside: Vec<PathBuf> = tool_paths(tool, args, &self.root)
                .into_iter()
                .filter(|path| !self.in_scope(path, grants))
                .filter(|path| {
                    kind != ToolKind::Read
                        || !self
                            .skill_read_directories
                            .iter()
                            .any(|dir| path.starts_with(canonical(dir)))
                })
                .collect();
            if !outside.is_empty() {
                for path in &outside {
                    let dir = if (kind == ToolKind::Read || tool == "exec_command") && path.is_dir()
                    {
                        path.clone()
                    } else {
                        path.parent()
                            .map_or_else(|| path.clone(), Path::to_path_buf)
                    };
                    offer.push(SessionGrant::Directory(dir));
                }
                reasons.push(AskReason::OutsideProject(outside));
            }
        }

        match kind {
            ToolKind::Read | ToolKind::Interaction => {}
            ToolKind::Edit => {
                if self.mode == PermissionMode::Ask && !grants.edits {
                    reasons.push(AskReason::Mode(self.mode));
                    offer.push(SessionGrant::Edits);
                }
            }
            ToolKind::Execute => {
                if tool == "write_stdin" {
                    let kill = args["kill"].as_bool().unwrap_or(false);
                    let chars = args["chars"].as_str().unwrap_or_default();
                    if self.mode != PermissionMode::FullAuto
                        && !kill
                        && !chars.is_empty()
                        && !grants.tools.contains(tool)
                    {
                        offer.push(SessionGrant::Tool(tool.to_owned()));
                        match self.mode {
                            PermissionMode::AutoReview => review = true,
                            _ => reasons.push(AskReason::Mode(self.mode)),
                        }
                    }
                } else {
                    let command = args["command"].as_str().unwrap_or_default();
                    if self.mode != PermissionMode::FullAuto {
                        let edits = matches!(
                            self.mode,
                            PermissionMode::AutoEdit | PermissionMode::AutoReview
                        );
                        let mut allowed: Vec<String> = self
                            .allow_commands
                            .iter()
                            .chain(&grants.commands)
                            .cloned()
                            .collect();
                        // Routine Git commands and echo writes in the project are recognized by
                        // `shell::assess`, not by prefix: a prefix would let any Git option or
                        // redirection through.
                        if edits {
                            allowed.extend(["python", "python3"].map(str::to_owned));
                        }
                        match shell::assess(
                            command,
                            &allowed,
                            &self.root,
                            &self.temp_directories,
                            session_scratch,
                            edits,
                        ) {
                            shell::CommandAssessment::Allowed => {}
                            shell::CommandAssessment::Dangerous(why) => {
                                reasons.push(AskReason::Dangerous(why));
                                // Never approved wholesale.
                                return Evaluation::Ask {
                                    reasons,
                                    grants: Vec::new(),
                                };
                            }
                            shell::CommandAssessment::Unverified => {
                                reasons.push(AskReason::UnverifiedShell);
                                return Evaluation::Ask {
                                    reasons,
                                    grants: Vec::new(),
                                };
                            }
                            shell::CommandAssessment::NeedsApproval(prefixes) => {
                                offer.extend(prefixes.into_iter().map(SessionGrant::Command));
                                match self.mode {
                                    PermissionMode::AutoReview => review = true,
                                    _ => reasons.push(AskReason::Mode(self.mode)),
                                }
                            }
                        }
                    }
                }
            }
            ToolKind::Other => {
                if self.mode != PermissionMode::FullAuto && !grants.tools.contains(tool) {
                    offer.push(SessionGrant::Tool(tool.to_owned()));
                    match self.mode {
                        PermissionMode::AutoReview => review = true,
                        _ => reasons.push(AskReason::Mode(self.mode)),
                    }
                }
            }
        }

        if !reasons.is_empty() {
            Evaluation::Ask {
                reasons,
                grants: offer,
            }
        } else if review {
            Evaluation::Review { grants: offer }
        } else {
            Evaluation::Allow
        }
    }
}

/// Applies a [`PermissionPolicy`] to tool calls, asking an [`Approver`] when needed.
pub struct PermissionGate {
    policy: RwLock<PermissionPolicy>,
    scratch: Mutex<Option<tempfile::TempDir>>,
    grants: Mutex<Grants>,
    approver: Arc<dyn Approver>,
    models: Models,
    /// Calls are checked concurrently; the user is asked about one at a time.
    turns: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for PermissionGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermissionGate")
            .field("policy", &self.policy())
            .finish_non_exhaustive()
    }
}

impl PermissionGate {
    /// A gate with `policy`; `models` run reviews.
    pub fn new(policy: PermissionPolicy, approver: Arc<dyn Approver>, models: Models) -> Self {
        Self {
            policy: RwLock::new(policy),
            scratch: Mutex::default(),
            grants: Mutex::default(),
            approver,
            models,
            turns: tokio::sync::Mutex::new(()),
        }
    }

    pub fn policy(&self) -> PermissionPolicy {
        self.policy
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replaces the rules (e.g. the user changed the mode); grants are kept.
    pub fn set_policy(&self, policy: PermissionPolicy) {
        *self.policy.write().unwrap_or_else(PoisonError::into_inner) = policy;
    }

    pub fn set_mode(&self, mode: PermissionMode) {
        self.policy
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .mode = mode;
    }

    pub fn grants(&self) -> Grants {
        self.grants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn scratch_directory(&self) -> Option<PathBuf> {
        self.scratch_for_policy(&self.policy())
    }

    fn scratch_for_policy(&self, policy: &PermissionPolicy) -> Option<PathBuf> {
        if policy.temp_directories.is_empty() {
            return None;
        }
        let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
        if scratch.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix("zp-session-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            *scratch = policy.temp_directories.iter().find_map(|parent| {
                if parent.canonicalize().ok().as_deref() != Some(parent) {
                    return None;
                }
                builder.tempdir_in(parent).ok()
            });
        }
        let path = scratch.as_ref()?.path();
        path.parent()
            .is_some_and(|parent| policy.temp_directories.iter().any(|root| root == parent))
            .then(|| path.to_path_buf())
    }

    fn evaluate_call(
        &self,
        policy: &PermissionPolicy,
        tool: &str,
        args: &Value,
        grants: &Grants,
    ) -> Evaluation {
        let scratch = (matches!(tool, "bash" | "exec_command")
            && policy.mode != PermissionMode::FullAuto)
            .then(|| self.scratch_for_policy(policy))
            .flatten();
        policy.evaluate_with_scratch(tool, args, grants, scratch.as_deref())
    }

    /// Decides about one call: allowed, reviewed, or answered by the user.
    pub async fn check(
        &self,
        call: &zp_ai::ToolCall,
        args: &Value,
        agent_model: Option<&Model>,
        messages: &[AgentMessage],
        cancel: &CancellationToken,
    ) -> ToolCallDecision {
        let policy = self.policy();
        let current_grants = self.grants();
        let evaluation = self.evaluate_call(&policy, &call.name, args, &current_grants);
        let (reasons, grants, description) = match evaluation {
            Evaluation::Allow => return ToolCallDecision::Allow,
            Evaluation::Ask { reasons, grants } => (reasons, grants, None),
            Evaluation::Review { grants } => {
                let intent = last_user_text(messages);
                let _reviewing = Reviewing::start(self.approver.as_ref(), &call.id);
                let review = async {
                    if policy.review_backend == ReviewBackend::Jev {
                        return jev::review_tool_call(
                            &self.models,
                            &policy,
                            intent.as_deref(),
                            &call.name,
                            args,
                        )
                        .await;
                    }
                    let model = policy
                        .review_model
                        .as_deref()
                        .and_then(|spec| self.models.find(spec))
                        .or_else(|| {
                            agent_model.map(|model| crate::title::title_model(&self.models, model))
                        })
                        .ok_or_else(|| anyhow::anyhow!("no review model is available"))?;
                    review::review_tool_call(
                        &self.models,
                        &model,
                        &policy,
                        &current_grants,
                        intent.as_deref(),
                        &call.name,
                        args,
                    )
                    .await
                };
                let verdict = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return aborted(),
                    verdict = review => verdict,
                };
                match verdict {
                    Ok(review::Verdict::Allow(_)) => return ToolCallDecision::Allow,
                    Ok(review::Verdict::Ask { reason, summary }) => {
                        (vec![AskReason::Review(reason)], grants, summary)
                    }
                    Err(error) => (
                        vec![AskReason::Review(format!("review failed ({error:#})"))],
                        grants,
                        None,
                    ),
                }
            }
        };
        let request = PermissionRequest {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            kind: ToolKind::of(&call.name),
            summary: zp_tools::describe_call(&call.name, args, 200),
            args: args.clone(),
            command: args["command"]
                .as_str()
                .filter(|_| matches!(call.name.as_str(), "bash" | "exec_command"))
                .map(str::to_owned),
            destination: None,
            description,
            reasons,
            grants: grants.clone(),
        };
        let Some(_turn) = self.turn(cancel).await else {
            return aborted();
        };
        // A session grant given while this call waited for its turn may cover it now.
        let policy = self.policy();
        if matches!(
            self.evaluate_call(&policy, &call.name, args, &self.grants()),
            Evaluation::Allow
        ) {
            return ToolCallDecision::Allow;
        }
        self.prompt(request, cancel).await
    }

    /// Asks the user about `request`, after any question already waiting.
    pub(crate) async fn ask(
        &self,
        request: PermissionRequest,
        cancel: &CancellationToken,
    ) -> ToolCallDecision {
        let Some(_turn) = self.turn(cancel).await else {
            return aborted();
        };
        self.prompt(request, cancel).await
    }

    /// Waits until no other question is put to the user; `None` when cancelled first.
    async fn turn(&self, cancel: &CancellationToken) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        tokio::select! {
            turn = self.turns.lock() => Some(turn),
            () = cancel.cancelled() => None,
        }
    }

    async fn prompt(
        &self,
        request: PermissionRequest,
        cancel: &CancellationToken,
    ) -> ToolCallDecision {
        let grants = request.grants.clone();
        let decision = tokio::select! {
            decision = self.approver.approve(request) => decision,
            () = cancel.cancelled() => return aborted(),
        };
        match decision {
            Decision::Allow => ToolCallDecision::Allow,
            Decision::AllowForSession => {
                let mut current = self.grants.lock().unwrap_or_else(PoisonError::into_inner);
                for grant in &grants {
                    current.add(grant);
                }
                ToolCallDecision::Allow
            }
            Decision::Deny(reason) => ToolCallDecision::Block {
                reason: Some(match reason.filter(|r| !r.trim().is_empty()) {
                    Some(reason) => format!(
                        "The user denied this tool call. Their reason: {}",
                        reason.trim()
                    ),
                    None => "The user denied this tool call.".to_owned(),
                }),
                terminate: false,
            },
        }
    }
}

fn aborted() -> ToolCallDecision {
    ToolCallDecision::Block {
        reason: Some("Operation aborted".into()),
        terminate: true,
    }
}

/// The text of the last user message (what the agent is working on).
fn last_user_text(messages: &[AgentMessage]) -> Option<String> {
    messages.iter().rev().find_map(|message| match message {
        AgentMessage::Llm(Message::User(user)) => Some(
            user.content
                .iter()
                .filter_map(UserContent::as_text)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(mode: PermissionMode, root: &Path) -> PermissionPolicy {
        PermissionPolicy {
            mode,
            root: root.to_path_buf(),
            allow_commands: vec!["git status".into()],
            ..PermissionPolicy::default()
        }
    }

    #[test]
    fn user_skill_directories_are_in_scope_only_for_reads() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let root = base.join("project");
        let home = base.join("home");
        let data_dir = home.join(".zp");
        let zp_skill = data_dir.join("skills/example/SKILL.md");
        let agents_skill = home.join(".agents/skills/example/SKILL.md");
        let credentials = data_dir.join("auth.json");
        std::fs::create_dir(&root).unwrap();
        for path in [&zp_skill, &agents_skill, &credentials] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "example").unwrap();
        }
        let settings = crate::settings::ProjectSettings::load(Some(&data_dir), &root, false);
        let mut policy = settings.permission_policy(&root, Some(PermissionMode::Ask));
        policy
            .skill_read_directories
            .extend(crate::resources::user_skill_directories(None, Some(&home)));
        let grants = Grants::default();

        for path in [&zp_skill, &agents_skill] {
            for (tool, target) in [
                ("read", path.as_path()),
                ("grep", path.as_path()),
                ("find", path.parent().unwrap()),
                ("ls", path.parent().unwrap()),
            ] {
                assert_eq!(
                    policy.evaluate(tool, &json!({"path": target}), &grants),
                    Evaluation::Allow,
                    "{tool} {target:?}",
                );
            }
            for tool in ["edit", "write"] {
                let (reasons, _) = ask(policy.evaluate(tool, &json!({"path": path}), &grants));
                assert!(matches!(
                    reasons.first(),
                    Some(AskReason::OutsideProject(_))
                ));
            }
        }

        let (reasons, _) = ask(policy.evaluate("read", &json!({"path": credentials}), &grants));
        assert_eq!(
            reasons,
            [AskReason::OutsideProject(vec![credentials.clone()])]
        );

        #[cfg(unix)]
        {
            let link = zp_skill.with_file_name("linked.json");
            std::os::unix::fs::symlink(&credentials, &link).unwrap();
            let (reasons, _) = ask(policy.evaluate("read", &json!({"path": link}), &grants));
            assert_eq!(reasons, [AskReason::OutsideProject(vec![credentials])]);
        }
    }

    #[test]
    fn temporary_directories_are_scratch_space_like_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("project");
        let temp = base.join("scratch");
        let nested_temp = temp.join("service/private-temp");
        let session_scratch = temp.join("session");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(temp.join("build")).unwrap();
        std::fs::create_dir_all(&nested_temp).unwrap();
        std::fs::create_dir_all(&session_scratch).unwrap();
        std::fs::write(temp.join("notes with spaces.txt"), "scratch").unwrap();
        let none = Grants::default();
        let mut policy = policy(PermissionMode::AutoEdit, &root);
        policy.temp_directories = vec![temp.clone(), nested_temp];
        let write = |path: &Path| json!({"path": path, "content": "x"});
        assert_eq!(
            policy.evaluate("write", &write(&temp.join("notes.txt")), &none),
            Evaluation::Allow
        );
        assert_eq!(
            policy.evaluate("read", &json!({"path": temp.join("build")}), &none),
            Evaluation::Allow
        );
        let outside = base.join("x.txt");
        assert!(matches!(
            policy.evaluate("write", &write(&outside), &none),
            Evaluation::Ask { .. }
        ));
        for mode in [
            PermissionMode::Ask,
            PermissionMode::AutoEdit,
            PermissionMode::AutoReview,
        ] {
            policy.mode = mode;
            let evaluate = |command: &str| {
                policy.evaluate_with_scratch(
                    "bash",
                    &json!({"command": command}),
                    &none,
                    Some(&session_scratch),
                )
            };
            if !cfg!(windows) || zp_tools::Shell::detect().name() == "bash" {
                // Use project-relative Bash paths on Windows.
                assert_eq!(
                    evaluate("rm -f ../scratch/session/artifact"),
                    Evaluation::Allow
                );
                for command in [
                    "rm -rf ../scratch/build",
                    "rm -f -- '../scratch/notes with spaces.txt'",
                ] {
                    if mode == PermissionMode::Ask {
                        let (reasons, grants) = ask(evaluate(command));
                        assert!(
                            matches!(&reasons[..], [AskReason::Dangerous(_)]),
                            "{command}"
                        );
                        assert!(grants.is_empty());
                    } else {
                        assert_eq!(evaluate(command), Evaluation::Allow, "{mode:?}: {command}");
                    }
                }
                #[cfg(unix)]
                if mode != PermissionMode::Ask {
                    assert_eq!(
                        evaluate(&format!("rm -rf -- {:?}", temp.join("build"))),
                        Evaluation::Allow,
                    );
                }
            }
            for command in [
                "rm -rf ../scratch",
                "rm -rf ../scratch/service",
                "rm -rf ../scratch/service/private-temp",
                "rm -rf ../scratch/session",
                "rm -f ../scratch/notes.txt ../x.txt",
                "rm -f ../scratch/*.txt",
            ] {
                let (reasons, offers) = ask(evaluate(command));
                assert!(
                    matches!(&reasons[..], [AskReason::Dangerous(_)]),
                    "{mode:?}: {command}"
                );
                assert!(offers.is_empty(), "{command}");
            }
            if mode == PermissionMode::Ask {
                assert!(matches!(
                    evaluate("rm -f local.txt"),
                    Evaluation::Ask { .. }
                ));
                assert!(matches!(
                    evaluate("echo x > ../scratch/notes.txt"),
                    Evaluation::Ask { .. }
                ));
            }
        }
        policy.temp_directories.clear();
        assert!(matches!(
            policy.evaluate("write", &write(&temp.join("notes.txt")), &none),
            Evaluation::Ask { .. }
        ));
        assert!(matches!(
            policy.evaluate(
                "bash",
                &json!({"command": "rm -rf ../scratch/build"}),
                &none
            ),
            Evaluation::Ask { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn removal_checks_the_location_of_the_symlink_entry() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let root = base.join("project");
        let scratch = base.join("temp/session");
        std::fs::create_dir(&root).unwrap();
        let outside = base.join("elsewhere");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("artifact"), "temporary").unwrap();
        symlink(scratch.join("artifact"), root.join("project-link")).unwrap();
        symlink(scratch.join("artifact"), base.join("outside-link")).unwrap();
        symlink(outside, scratch.join("outside-dir-link")).unwrap();

        let mut policy = policy(PermissionMode::Ask, &root);
        policy.temp_directories = vec![base.join("temp")];
        let grants = Grants::default();
        for mode in [PermissionMode::Ask, PermissionMode::AutoEdit] {
            policy.mode = mode;
            let evaluate = |command: &str| {
                policy.evaluate_with_scratch(
                    "bash",
                    &json!({"command": command}),
                    &grants,
                    Some(&scratch),
                )
            };
            for command in [
                "rm -f ../outside-link",
                "rm -rf ../temp/session/outside-dir-link/",
                "rm -f ../temp/session/outside-dir-link/file",
            ] {
                let (reasons, grants) = ask(evaluate(command));
                assert!(
                    matches!(&reasons[..], [AskReason::Dangerous(_)]),
                    "{command}"
                );
                assert!(grants.is_empty());
            }
            assert_eq!(
                evaluate("rm -f ../temp/session/outside-dir-link"),
                Evaluation::Allow
            );
            if mode == PermissionMode::Ask {
                assert!(matches!(
                    evaluate("rm -f project-link"),
                    Evaluation::Ask { .. }
                ));
            } else {
                assert_eq!(evaluate("rm -f project-link"), Evaluation::Allow);
            }
        }
    }

    fn ask(evaluation: Evaluation) -> (Vec<AskReason>, Vec<SessionGrant>) {
        match evaluation {
            Evaluation::Ask { reasons, grants } => (reasons, grants),
            other => panic!("expected ask, got {other:?}"),
        }
    }

    #[test]
    fn modes_scope_and_grants() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(dir.path()).join("project");
        std::fs::create_dir_all(&root).unwrap();
        let none = Grants::default();
        let edit = json!({"path": "src/main.rs", "edits": []});
        let test = json!({"command": "cargo test && git status"});
        let read_outside = json!({"path": "../secrets.txt"});

        let ask_mode = policy(PermissionMode::Ask, &root);
        assert_eq!(
            ask_mode.evaluate("read", &json!({"path": "a"}), &none),
            Evaluation::Allow
        );
        assert_eq!(
            ask(ask_mode.evaluate("edit", &edit, &none)),
            (
                vec![AskReason::Mode(PermissionMode::Ask)],
                vec![SessionGrant::Edits]
            )
        );
        assert_eq!(
            ask(ask_mode.evaluate("bash", &test, &none)).1,
            [SessionGrant::Command("cargo test".into())]
        );
        let (reasons, grants) = ask(ask_mode.evaluate("read", &read_outside, &none));
        assert_eq!(
            reasons,
            [AskReason::OutsideProject(vec![
                canonical(dir.path()).join("secrets.txt")
            ])]
        );
        assert_eq!(grants, [SessionGrant::Directory(canonical(dir.path()))]);
        assert!(matches!(
            ask_mode.evaluate("mcp_search", &json!({}), &none),
            Evaluation::Ask { .. }
        ));

        // Grants cover later calls.
        let mut grants = Grants::default();
        grants.add(&SessionGrant::Edits);
        grants.add(&SessionGrant::Command("cargo test".into()));
        grants.add(&SessionGrant::Directory(canonical(dir.path())));
        assert_eq!(ask_mode.evaluate("edit", &edit, &grants), Evaluation::Allow);
        assert_eq!(ask_mode.evaluate("bash", &test, &grants), Evaluation::Allow);
        assert_eq!(
            ask_mode.evaluate("read", &read_outside, &grants),
            Evaluation::Allow
        );
        // … but not destructive commands, which are never granted wholesale.
        let rm = json!({"command": "cargo test && rm -rf target"});
        assert_eq!(
            ask(ask_mode.evaluate("bash", &rm, &grants)),
            (
                vec![AskReason::Dangerous("deletes files (`rm`)".into())],
                vec![]
            )
        );

        let auto_edit = policy(PermissionMode::AutoEdit, &root);
        assert_eq!(auto_edit.evaluate("edit", &edit, &none), Evaluation::Allow);
        assert!(matches!(
            auto_edit.evaluate("bash", &test, &none),
            Evaluation::Ask { .. }
        ));
        assert_eq!(
            auto_edit.evaluate("bash", &json!({"command": "git status -s"}), &none),
            Evaluation::Allow,
            "allow-listed"
        );
        // Writing outside the project still asks.
        assert!(matches!(
            auto_edit.evaluate(
                "write",
                &json!({"path": "/etc/hosts", "content": ""}),
                &none
            ),
            Evaluation::Ask { .. }
        ));

        let review = policy(PermissionMode::AutoReview, &root);
        assert!(matches!(
            review.evaluate("bash", &test, &none),
            Evaluation::Review { .. }
        ));
        assert_eq!(
            review.evaluate("bash", &rm, &none),
            Evaluation::Review {
                grants: vec![SessionGrant::Command("cargo test".into())]
            }
        );
        assert_eq!(
            ask(auto_edit.evaluate("bash", &rm, &none)),
            (
                vec![AskReason::Mode(PermissionMode::AutoEdit)],
                vec![SessionGrant::Command("cargo test".into())]
            )
        );
        assert_eq!(review.evaluate("edit", &edit, &none), Evaluation::Allow);

        let full = policy(PermissionMode::FullAuto, &root);
        for (tool, args) in [("bash", &rm), ("read", &read_outside), ("edit", &edit)] {
            assert_eq!(full.evaluate(tool, args, &none), Evaluation::Allow);
        }
    }

    #[test]
    fn edit_modes_only_auto_approve_rm_with_known_workspace_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(dir.path()).join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(dir.path().join("outside.txt"), "keep").unwrap();
        std::fs::create_dir_all(root.join(".cache")).unwrap();
        let mut grants = Grants::default();
        grants.add(&SessionGrant::Command("rm".into()));
        grants.add(&SessionGrant::Directory(canonical(dir.path())));

        for mode in [PermissionMode::AutoEdit, PermissionMode::AutoReview] {
            let evaluate = |command: &str| {
                policy(mode, &root).evaluate("bash", &json!({"command": command}), &grants)
            };
            for command in [
                "rm -rf .cache",
                "rm -- 'name with spaces' '-leading-dash'",
                "rm -f missing/child.txt",
                "pwd; rm -f src/../scratch.txt",
                "cd ./src && rm -f scratch.txt && pwd",
                "rm --recursive --force .cache && git status",
            ] {
                assert_eq!(evaluate(command), Evaluation::Allow, "{mode:?}: {command}");
            }
            for command in [
                "rm -rf .",
                "rm -f ../outside.txt",
                "rm -f src/../../outside.txt",
                "rm -f local.txt ../outside.txt",
                "cd .. && rm -f outside.txt",
                "cd ./src; rm -f scratch.txt",
                "rm -f *.txt",
                "rm -f \"$TARGET\"",
                "rm -f ~/scratch.txt",
                "rm -f local.txt > ../outside.txt",
                "echo local.txt | xargs rm -f",
                "rm -f local.txt && git push",
            ] {
                let (reasons, offers) = ask(evaluate(command));
                assert!(
                    matches!(&reasons[..], [AskReason::Dangerous(_)]),
                    "{mode:?}: {command}"
                );
                assert!(offers.is_empty(), "{command}");
            }
        }
    }

    #[test]
    fn navigation_and_listing_are_allowed_in_every_mode_and_omitted_from_grants() {
        let dir = tempfile::tempdir().unwrap();
        let none = Grants::default();
        for mode in PermissionMode::ALL {
            let policy = policy(mode, dir.path());
            for command in [
                "pwd",
                "cd /tmp",
                "cd .. && pwd -P",
                "cd src && git status",
                "ls",
                "ls -la /tmp",
                "/bin/ls",
                "cd src && ls && pwd",
            ] {
                assert_eq!(
                    policy.evaluate("bash", &json!({"command": command}), &none),
                    Evaluation::Allow,
                    "{mode:?}: {command}"
                );
            }
            let evaluation = policy.evaluate(
                "bash",
                &json!({"command": "cd src && ls && pwd && cargo test && git status"}),
                &none,
            );
            let expected = vec![SessionGrant::Command("cargo test".into())];
            match mode {
                PermissionMode::FullAuto => assert_eq!(evaluation, Evaluation::Allow),
                PermissionMode::AutoReview => {
                    assert_eq!(evaluation, Evaluation::Review { grants: expected })
                }
                _ => assert_eq!(ask(evaluation).1, expected),
            }
            if mode != PermissionMode::FullAuto {
                let (reasons, grants) = ask(policy.evaluate(
                    "bash",
                    &json!({"command": "cd src && rm -rf target && pwd"}),
                    &none,
                ));
                assert!(matches!(&reasons[..], [AskReason::Dangerous(_)]));
                assert!(grants.is_empty());
            }
        }
    }

    #[test]
    fn read_only_commands_skip_approval_and_review_in_every_mode() {
        let dir = tempfile::tempdir().unwrap();
        let grants = Grants::default();
        for mode in PermissionMode::ALL {
            let policy = PermissionPolicy {
                mode,
                root: dir.path().to_owned(),
                ..Default::default()
            };
            for command in [
                "head -n 20 file.txt",
                "tail -n 10 file.txt",
                "cat file.txt | grep pattern | sort | uniq -c",
                "rg --files -g '*.rs' && wc -l src/main.rs",
                "find . -type f -name '*.rs'",
                "head < file.txt 2>/dev/null",
            ] {
                assert_eq!(
                    policy.evaluate("bash", &json!({"command": command}), &grants),
                    Evaluation::Allow,
                    "{mode:?}: {command}"
                );
            }
            if !cfg!(windows) || zp_tools::Shell::detect().name() == "bash" {
                for command in [
                    "cd /project && sed -n '286,290p' crates/zp-core/src/permissions/shell.rs",
                    "sed -n '3p' file.txt",
                    "sed -n '20,$p' file.txt",
                ] {
                    assert_eq!(
                        policy.evaluate("bash", &json!({"command": command}), &grants),
                        Evaluation::Allow,
                        "{mode:?}: {command}"
                    );
                }
            }
            if mode != PermissionMode::FullAuto {
                for command in [
                    "head file.txt > output.txt",
                    "sort -o output.txt file.txt",
                    "uniq file.txt output.txt",
                    "find . -exec touch output.txt ';'",
                    "rg --pre=sh pattern",
                    "head file.txt && cargo test",
                    "head file.txt && git push",
                ] {
                    assert_ne!(
                        policy.evaluate("bash", &json!({"command": command}), &grants),
                        Evaluation::Allow,
                        "{mode:?}: {command}"
                    );
                }
            }
        }
    }

    #[test]
    fn unverified_shell_syntax_goes_directly_to_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let grants = Grants::default();
        for mode in [
            PermissionMode::Ask,
            PermissionMode::AutoEdit,
            PermissionMode::AutoReview,
        ] {
            let policy = PermissionPolicy {
                mode,
                root: dir.path().to_owned(),
                allow_commands: vec!["cat".into(), "wc".into(), "printf".into()],
                ..Default::default()
            };
            for command in [
                "< note.txt wc -l",
                "wc -l <(printf hello)",
                "cat <<EOF\n$(printf hello)\nEOF",
            ] {
                assert_eq!(
                    policy.evaluate("bash", &json!({"command": command}), &grants),
                    Evaluation::Ask {
                        reasons: vec![AskReason::UnverifiedShell],
                        grants: Vec::new(),
                    },
                    "{mode:?}: {command}"
                );
            }
        }
    }

    #[test]
    fn echo_and_git_follow_the_edit_mode_rules() {
        let dir = tempfile::tempdir().unwrap();
        let grants = Grants::default();
        for mode in PermissionMode::ALL {
            let policy = PermissionPolicy {
                mode,
                root: dir.path().to_owned(),
                ..Default::default()
            };
            for command in ["echo hello", "echo 'literal > text'", "cd src && echo done"] {
                assert_eq!(
                    policy.evaluate("bash", &json!({"command": command}), &grants),
                    Evaluation::Allow,
                    "{mode:?}: {command}"
                );
            }
            for command in [
                "echo hello > file",
                "echo hello>>file",
                "git status",
                "git add . && git commit -m update",
                "git -C repo diff",
                "git checkout feature",
                "git switch feature",
            ] {
                let evaluation = policy.evaluate("bash", &json!({"command": command}), &grants);
                if mode == PermissionMode::Ask {
                    assert!(matches!(evaluation, Evaluation::Ask { .. }), "{command}");
                } else {
                    assert_eq!(evaluation, Evaluation::Allow, "{mode:?}: {command}");
                }
            }
            for command in [
                "git push",
                "git -C repo push",
                "git reset --hard",
                "git -C repo clean -fd",
                "git restore .",
                "git checkout -- file",
                "git branch -D feature",
                "git stash drop",
            ] {
                let evaluation = policy.evaluate("bash", &json!({"command": command}), &grants);
                if mode == PermissionMode::FullAuto {
                    assert_eq!(evaluation, Evaluation::Allow);
                } else {
                    let (reasons, offers) = ask(evaluation);
                    assert!(
                        matches!(&reasons[..], [AskReason::Dangerous(_)]),
                        "{mode:?}: {command}"
                    );
                    assert!(offers.is_empty());
                }
            }
            if mode != PermissionMode::FullAuto {
                let evaluation = policy.evaluate(
                    "bash",
                    &json!({"command": "echo hello > file && cargo test"}),
                    &grants,
                );
                assert!(matches!(
                    evaluation,
                    Evaluation::Ask { .. } | Evaluation::Review { .. }
                ));
            }
        }
    }

    /// Routine Git and echo writes in the project run in the edit modes; Git that can run
    /// other programs or change settings, and writes outside the project, do not.
    #[test]
    fn edit_modes_only_run_routine_git_and_echo_writes_in_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let root = base.join("project");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let temp = base.join("scratch");
        std::fs::create_dir(&temp).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("outside.txt"), root.join("link")).unwrap();
        let grants = Grants::default();
        let routine = [
            "git status".to_owned(),
            "git add -u && git commit -m 'update'".to_owned(),
            "git -C sub diff".to_owned(),
            "git --no-pager log -5".to_owned(),
            "git config --get user.name".to_owned(),
            "git config --global --get user.email".to_owned(),
            "git config list".to_owned(),
            "git clone https://example.com/repo.git".to_owned(),
            "git fetch origin && git merge origin/main".to_owned(),
            "echo hello > notes.txt".to_owned(),
            "echo hello >> ./sub/notes.txt 2>&1".to_owned(),
            "echo hello > sub/../notes.txt".to_owned(),
            "echo scratch > ../scratch/out.txt".to_owned(),
            #[cfg(unix)]
            format!("echo hello > {:?}", root.join("abs.txt")),
            #[cfg(unix)]
            format!("echo scratch > {:?}", temp.join("out.txt")),
            "echo quiet > /dev/null".to_owned(),
        ];
        let not_routine = [
            // Configuration and options that make Git run any program.
            "git -c alias.p=push p",
            "git -c core.pager='sh -c whoami' log",
            "git --config-env=core.pager=EVIL log",
            "git --exec-path=/tmp/evil status",
            "git --git-dir=/elsewhere/.git status",
            "GIT_PAGER='sh -c whoami' git log",
            "env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.pager git log",
            "git config core.pager 'sh -c whoami'",
            "git config alias.p push",
            "git clone -u 'sh -c whoami' https://example.com/repo.git",
            "git clone --upload-pack='sh -c whoami' https://example.com/repo.git",
            "git clone -c core.hooksPath=/tmp/hooks https://example.com/repo.git",
            "git fetch --upload-pack=evil origin",
            "git diff --output=/etc/motd",
            // History rewriting.
            "git rebase -i HEAD~3",
            "git filter-branch --tree-filter true",
            "git commit --amend -m changed",
            // Writes outside the project.
            "echo x >> ~/.zshrc",
            "echo x > /etc/motd",
            "echo x > ../outside.txt",
            "echo x > $HOME/file",
            "echo x > *.txt",
            "cd /tmp && echo x > file",
            #[cfg(unix)]
            "echo x > link",
        ];
        let dangerous = [
            "git config --global core.editor vim",
            "git config --system core.pager less",
            "git config --file /tmp/config user.name x",
            "git -c alias.x=status push",
        ];
        for mode in PermissionMode::ALL {
            let policy = PermissionPolicy {
                mode,
                root: root.clone(),
                temp_directories: vec![temp.clone()],
                ..PermissionPolicy::default()
            };
            let evaluate =
                |command: &str| policy.evaluate("bash", &json!({ "command": command }), &grants);
            for command in &routine {
                let evaluation = evaluate(command);
                match mode {
                    PermissionMode::Ask => {
                        assert!(matches!(evaluation, Evaluation::Ask { .. }), "{command}");
                    }
                    _ => assert_eq!(evaluation, Evaluation::Allow, "{mode:?}: {command}"),
                }
            }
            for command in not_routine {
                let evaluation = evaluate(command);
                match mode {
                    PermissionMode::FullAuto => assert_eq!(evaluation, Evaluation::Allow),
                    PermissionMode::AutoReview => assert!(
                        matches!(evaluation, Evaluation::Review { .. }),
                        "reviewed: {command}: {evaluation:?}"
                    ),
                    _ => {
                        let (reasons, _) = ask(evaluation);
                        assert!(
                            matches!(&reasons[..], [AskReason::Mode(_)]),
                            "{mode:?}: {command}: {reasons:?}"
                        );
                    }
                }
            }
            for command in dangerous {
                let evaluation = evaluate(command);
                if mode == PermissionMode::FullAuto {
                    assert_eq!(evaluation, Evaluation::Allow);
                } else {
                    let (reasons, offers) = ask(evaluation);
                    assert!(
                        matches!(&reasons[..], [AskReason::Dangerous(_)]),
                        "{mode:?}: {command}: {reasons:?}"
                    );
                    assert!(offers.is_empty());
                }
            }
        }
    }

    #[test]
    fn python_commands_follow_the_edit_mode_rules() {
        let dir = tempfile::tempdir().unwrap();
        let grants = Grants::default();
        for mode in PermissionMode::ALL {
            let policy = policy(mode, dir.path());
            for command in [
                "python script.py",
                "python3 script.py --output result.json",
                "python -c 'print(1)'",
                "python3 -m unittest",
                "/usr/bin/python3 script.py",
                "env PYTHONPATH=src python3 script.py",
                "cd src && python script.py && python3 -c 'print(2)'",
            ] {
                let evaluation = policy.evaluate("bash", &json!({"command": command}), &grants);
                if mode == PermissionMode::Ask {
                    assert!(matches!(evaluation, Evaluation::Ask { .. }), "{command}");
                } else {
                    assert_eq!(evaluation, Evaluation::Allow, "{mode:?}: {command}");
                }
            }
            if mode != PermissionMode::FullAuto {
                for command in [
                    "python3 script.py && git push",
                    "python script.py; rm -rf .",
                ] {
                    let (reasons, offers) =
                        ask(policy.evaluate("bash", &json!({"command": command}), &grants));
                    assert!(
                        matches!(&reasons[..], [AskReason::Dangerous(_)]),
                        "{mode:?}: {command}"
                    );
                    assert!(offers.is_empty());
                }
                let evaluation = policy.evaluate(
                    "bash",
                    &json!({"command": "python3 script.py && cargo test"}),
                    &grants,
                );
                assert!(matches!(
                    evaluation,
                    Evaluation::Ask { .. } | Evaluation::Review { .. }
                ));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_the_project_are_outside() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical(dir.path());
        let root = base.join("project");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(base.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(base.join("missing"), root.join("dangling")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("backslash\\")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("wide\u{2003}space")).unwrap();
        for mode in [PermissionMode::AutoEdit, PermissionMode::AutoReview] {
            let policy = policy(mode, &root);
            let evaluation = policy.evaluate(
                "write",
                &json!({"path": "link/new.txt", "content": "x"}),
                &Grants::default(),
            );
            assert!(
                matches!(&evaluation, Evaluation::Ask { reasons, .. } if matches!(&reasons[0], AskReason::OutsideProject(p) if p[0] == base.join("elsewhere/new.txt"))),
                "{mode:?}: {evaluation:?}"
            );
            for command in [
                "rm -f link/new.txt",
                "rm -f dangling/new.txt",
                "cd ./link && rm -f new.txt",
                r#"rm -f "backslash\/new.txt""#,
                "rm -f wide\u{2003}space/new.txt",
            ] {
                let (reasons, grants) =
                    ask(policy.evaluate("bash", &json!({"command": command}), &Grants::default()));
                assert!(
                    matches!(&reasons[..], [AskReason::Dangerous(_)]),
                    "{command}"
                );
                assert!(grants.is_empty(), "{command}");
            }
            let local = format!("{:?}", root.join("local.txt"));
            assert_eq!(
                policy.evaluate(
                    "bash",
                    &json!({"command": format!("rm -f -- {local}")}),
                    &Grants::default()
                ),
                Evaluation::Allow
            );
        }
    }

    #[test]
    fn modes_round_trip() {
        for mode in PermissionMode::ALL {
            assert_eq!(PermissionMode::from_cli_name(mode.cli_name()), Some(mode));
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(serde_json::from_str::<PermissionMode>(&json).unwrap(), mode);
        }
        assert_eq!(
            serde_json::to_string(&PermissionMode::AutoEdit).unwrap(),
            "\"autoEdit\""
        );
    }
}
