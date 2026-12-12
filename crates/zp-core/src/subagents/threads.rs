//! Persistent managed subagent threads with async lifecycle and communication tools:
//! `spawn_agent`, `send_agent_input`, `wait_agent`, and `close_agent`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, bail};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use zp_agent::{
    Agent, AgentMessage, AgentTool, AgentToolResult, BeforeToolCall, Subscription,
    ToolCallDecision, ToolContext,
};
use zp_ai::{Models, StopReason};

use crate::UsageTotals;
use crate::checkpoint::{BlobStore, RecordedChange};
use crate::permissions::PermissionGate;

use super::run::{RunLog, RunRecorder, SubagentRuns};
use super::settings::{Approval, SubagentSettings};
use super::{
    BuiltChildAgent, Live, MAX_CONTEXT_BYTES, MAX_RESULT_BYTES, Report, Runner, Status,
    TRUNCATED_NOTE, Task, apply_profile_schema, ask_delegation_approval, build_native_child_agent,
    resolve_task,
};

pub const SPAWN_AGENT_TOOL: &str = "spawn_agent";
pub const SEND_AGENT_INPUT_TOOL: &str = "send_agent_input";
pub const WAIT_AGENT_TOOL: &str = "wait_agent";
pub const CLOSE_AGENT_TOOL: &str = "close_agent";

pub const THREAD_TOOL_NAMES: [&str; 4] = [
    SPAWN_AGENT_TOOL,
    SEND_AGENT_INPUT_TOOL,
    WAIT_AGENT_TOOL,
    CLOSE_AGENT_TOOL,
];

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 60_000;
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Lifecycle status of a persistent subagent thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThreadStatus {
    Running,
    Idle,
    Completed,
    Failed,
    Cancelled,
    Closed,
}

impl ThreadStatus {
    pub fn card_status(self) -> Status {
        match self {
            Self::Running => Status::Running,
            Self::Failed => Status::Failed,
            Self::Cancelled => Status::Cancelled,
            Self::Idle | Self::Completed | Self::Closed => Status::Completed,
        }
    }

    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn is_closed(self) -> bool {
        matches!(self, Self::Closed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Closed => "closed",
        }
    }
}

/// Serializable status snapshot of a persistent subagent thread.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummary {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub model: String,
    pub status: ThreadStatus,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub writes: bool,
    pub turns: usize,
    pub usage: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
}

/// Reads incremental subagent thread usage from a `wait_agent` or `close_agent` tool result's
/// `details`, so [`UsageTotals::add_message`] never double-counts across repeated waits.
pub fn thread_delta_usage_from_details(details: &Value) -> Option<UsageTotals> {
    serde_json::from_value(details.get("deltaUsage")?.clone()).ok()
}

#[derive(Default)]
struct PreparedSpawns {
    run_id: u64,
    count: usize,
    entries: HashMap<String, Task>,
}

struct ThreadState {
    status: ThreadStatus,
    turns: usize,
    usage: UsageTotals,
    reported_usage: UsageTotals,
    reported_changes: usize,
    last_output: Option<String>,
    error: Option<String>,
    generation: u64,
    turn_cancel: Option<CancellationToken>,
    task_handle: Option<JoinHandle<()>>,
    subscription: Option<Subscription>,
    transcript: Option<String>,
}

struct ManagedThread {
    spawn_call: String,
    progress: Arc<Mutex<Live>>,
    id: String,
    ordinal: usize,
    root: PathBuf,
    profile: Option<String>,
    model: String,
    writes: bool,
    agent: Agent,
    requests: Arc<AtomicUsize>,
    recorder: RunRecorder,
    changes: Arc<Mutex<Vec<RecordedChange>>>,
    notify: Arc<Notify>,
    state: Mutex<ThreadState>,
}

impl ManagedThread {
    fn lock_state(&self) -> MutexGuard<'_, ThreadState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_running(&self) -> bool {
        self.lock_state().status.is_running()
    }

    fn changed_files(&self) -> Vec<String> {
        let changes = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for change in changes.iter() {
            let display = zp_tools::display_path(&self.root, &change.path);
            if seen.insert(display.clone()) {
                files.push(display);
            }
        }
        files
    }

    fn summary_from_state(&self, state: &ThreadState) -> ThreadSummary {
        ThreadSummary {
            id: self.id.clone(),
            profile: self.profile.clone(),
            model: self.model.clone(),
            status: state.status,
            writes: self.writes,
            turns: state.turns,
            usage: state.usage.clone(),
            last_output: state.last_output.clone(),
            error: state.error.clone(),
            changed_files: self.changed_files(),
        }
    }

    fn summary(&self) -> ThreadSummary {
        let state = self.lock_state();
        self.summary_from_state(&state)
    }

    /// Collects newly accumulated usage and file changes since the previous collection,
    /// returning the current [`ThreadSummary`] along with the uncollected deltas.
    fn collect_snapshot(&self) -> (ThreadSummary, UsageTotals, Vec<Value>) {
        let mut state = self.lock_state();
        // Refresh usage from the child's completed messages if it is not closed.
        if !state.status.is_closed() {
            let latest = compute_usage(&self.agent.messages());
            if latest.input >= state.usage.input && latest.output >= state.usage.output {
                state.usage = latest;
            }
        }
        let delta_usage = usage_delta(&state.usage, &state.reported_usage);
        state.reported_usage = state.usage.clone();

        let new_changes = {
            let changes = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
            let start = state.reported_changes.min(changes.len());
            // One wait may collect changes from several cards.
            let slice = changes[start..]
                .iter()
                .map(|change| {
                    let mut details = change.to_details();
                    details["spawnCallId"] = json!(self.spawn_call);
                    details
                })
                .collect();
            state.reported_changes = changes.len();
            slice
        };

        let summary = self.summary_from_state(&state);
        (summary, delta_usage, new_changes)
    }
}

/// Registry and lifecycle coordinator for persistent subagent threads.
pub struct SubagentThreadManager {
    root: PathBuf,
    models: Models,
    settings: SubagentSettings,
    permissions: Option<Arc<PermissionGate>>,
    blobs: BlobStore,
    edit_lock: Arc<tokio::sync::Mutex<()>>,
    runs: SubagentRuns,
    slots: Arc<Semaphore>,
    threads: Mutex<HashMap<String, Arc<ManagedThread>>>,
    next_id: AtomicUsize,
    prepared: Mutex<PreparedSpawns>,
    state_notify: Arc<Notify>,
}

impl SubagentThreadManager {
    pub fn new(
        root: PathBuf,
        models: Models,
        settings: SubagentSettings,
        permissions: Option<Arc<PermissionGate>>,
        blobs: BlobStore,
        edit_lock: Arc<tokio::sync::Mutex<()>>,
        runs: SubagentRuns,
    ) -> Self {
        Self {
            root,
            models,
            slots: Arc::new(Semaphore::new(settings.max_concurrent())),
            settings,
            permissions,
            blobs,
            edit_lock,
            runs,
            threads: Mutex::default(),
            next_id: AtomicUsize::new(1),
            prepared: Mutex::default(),
            state_notify: Arc::new(Notify::new()),
        }
    }

    pub fn settings(&self) -> &SubagentSettings {
        &self.settings
    }

    fn lock_prepared(&self) -> MutexGuard<'_, PreparedSpawns> {
        self.prepared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_threads(&self) -> MutexGuard<'_, HashMap<String, Arc<ManagedThread>>> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Validates `spawn_agent` arguments, enforces `max_per_run` and `Approval::Ask`, and
    /// stashes the resolved task for [`Self::spawn`].
    pub async fn prepare_spawn(
        &self,
        call: BeforeToolCall<'_>,
        cancel: &CancellationToken,
    ) -> ToolCallDecision {
        let task = match resolve_task(&self.root, &self.models, &self.settings, call) {
            Ok(task) => task,
            Err(error) => return ToolCallDecision::block(error.to_string()),
        };
        if matches!(task.runner, Runner::Agy { .. }) {
            return ToolCallDecision::block(
                "Persistent subagent threads do not support the agy harness; use subagent or a native model profile",
            );
        }
        {
            let mut prepared = self.lock_prepared();
            if prepared.run_id != call.run.id {
                *prepared = PreparedSpawns {
                    run_id: call.run.id,
                    ..PreparedSpawns::default()
                };
            }
            if prepared.count >= self.settings.max_per_run() {
                return ToolCallDecision::block("This run has reached its subagent task limit");
            }
            if prepared.entries.contains_key(&call.tool_call.id) {
                return ToolCallDecision::block("Duplicate subagent spawn tool call ID");
            }
            prepared.count += 1;
        }

        if self.settings.approval() == Approval::Ask {
            let decision = ask_delegation_approval(
                self.permissions.as_ref(),
                SPAWN_AGENT_TOOL,
                &task,
                call,
                cancel,
            )
            .await;
            if decision != ToolCallDecision::Allow {
                return decision;
            }
        }
        if cancel.is_cancelled() {
            return ToolCallDecision::block("Subagent spawn was cancelled");
        }
        self.lock_prepared()
            .entries
            .insert(call.tool_call.id.clone(), task);
        ToolCallDecision::Allow
    }

    /// Spawns a persistent child `Agent`, kicks off its initial prompt in a background task,
    /// and returns immediately with the new `agent_id` and `running` status.
    pub async fn spawn(
        &self,
        call_id: &str,
        _args: Value,
        ctx: ToolContext,
    ) -> anyhow::Result<AgentToolResult> {
        let run_id = ctx
            .run
            .as_ref()
            .context("Subagents require a parent agent run")?
            .id;
        let task = {
            let mut prepared = self.lock_prepared();
            (prepared.run_id == run_id)
                .then_some(&mut prepared.entries)
                .and_then(|entries| entries.remove(call_id))
                .context("Subagent spawn was not prepared")?
        };
        let ordinal = self.next_id.fetch_add(1, Ordering::Relaxed);
        let agent_id = format!("agent-{ordinal}");
        let model_label = task.runner.label();
        let changes: Arc<Mutex<Vec<RecordedChange>>> = Arc::default();
        let BuiltChildAgent {
            agent,
            requests,
            initial_prompt,
        } = build_native_child_agent(
            &self.models,
            &self.settings,
            self.permissions.as_ref(),
            &self.blobs,
            &self.edit_lock,
            &task,
            call_id,
            changes.clone(),
        );
        let recorder = self.runs.start(call_id);
        let progress = Arc::new(Mutex::new(Live::new(Report::queued(&task))));
        let updates = progress.clone();
        let record_handle = recorder.clone();
        let subscription = agent.subscribe(move |event| {
            record_handle.apply(event);
            let mut live = updates.lock().unwrap_or_else(PoisonError::into_inner);
            live.apply(event);
            if matches!(event, zp_agent::AgentEvent::MessageEnd { message } if message.as_assistant().is_some()) {
                live.report.model_requests += 1;
            }
        });
        let turn_cancel = CancellationToken::new();

        let thread = Arc::new(ManagedThread {
            spawn_call: call_id.to_owned(),
            progress,
            id: agent_id.clone(),
            ordinal,
            root: task.scope.root.clone(),
            profile: task.profile.clone(),
            model: model_label,
            writes: task.writes,
            agent,
            requests,
            recorder,
            changes,
            notify: Arc::new(Notify::new()),
            state: Mutex::new(ThreadState {
                status: ThreadStatus::Running,
                turns: 1,
                usage: UsageTotals::default(),
                reported_usage: UsageTotals::default(),
                reported_changes: 0,
                last_output: None,
                error: None,
                generation: 1,
                turn_cancel: Some(turn_cancel.clone()),
                task_handle: None,
                subscription: Some(subscription),
                transcript: None,
            }),
        });

        self.lock_threads().insert(agent_id.clone(), thread.clone());

        let handle = self.launch_turn(thread.clone(), initial_prompt, 1, turn_cancel);
        {
            let mut state = thread.lock_state();
            if state.generation == 1 && !state.status.is_closed() {
                state.task_handle = Some(handle);
            }
        }

        let summary = thread.summary();
        let text = format!(
            "Spawned subagent thread {} ({}) [{}]",
            summary.id,
            summary.model,
            summary.status.as_str()
        );
        let details = json!({
            "agentId": summary.id,
            "agent": summary,
        });
        Ok(AgentToolResult::text(text).with_details(details))
    }

    /// Sends follow-up input to an idle/settled thread or steers/interrupts a running thread.
    pub async fn send_input(
        &self,
        agent_id: &str,
        message: &str,
        interrupt: bool,
    ) -> anyhow::Result<AgentToolResult> {
        let trimmed = message.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_CONTEXT_BYTES {
            bail!("Provide a message of 1–{MAX_CONTEXT_BYTES} bytes");
        }
        let thread = self
            .lock_threads()
            .get(agent_id)
            .cloned()
            .with_context(|| format!("Unknown subagent thread: {agent_id}"))?;

        enum Action {
            Steer,
            Interrupt {
                old_cancel: Option<CancellationToken>,
                old_handle: Option<JoinHandle<()>>,
            },
            StartNew {
                old_handle: Option<JoinHandle<()>>,
            },
        }

        let action = {
            let mut state = thread.lock_state();
            if state.status.is_closed() {
                bail!("Subagent thread {agent_id} is closed");
            }
            if state.status.is_running() {
                if !interrupt {
                    // Enqueue steering while holding `state` so the background task's
                    // completion check cannot race and drop the steering message.
                    thread.agent.steer(trimmed);
                    Action::Steer
                } else {
                    state.generation += 1;
                    state.error = None;
                    let old_cancel = state.turn_cancel.take();
                    let old_handle = state.task_handle.take();
                    Action::Interrupt {
                        old_cancel,
                        old_handle,
                    }
                }
            } else {
                let old_handle = state.task_handle.take();
                Action::StartNew { old_handle }
            }
        };

        let action_label = match action {
            Action::Steer => "steered",
            Action::Interrupt {
                old_cancel,
                old_handle,
            } => {
                if let Some(cancel) = old_cancel {
                    cancel.cancel();
                }
                thread.agent.abort();
                thread.agent.clear_queues();
                settle_turn(&thread.agent, old_handle).await;
                self.start_follow_up_turn(&thread, trimmed.to_owned())?;
                "interrupted"
            }
            Action::StartNew { old_handle } => {
                settle_turn(&thread.agent, old_handle).await;
                self.start_follow_up_turn(&thread, trimmed.to_owned())?;
                "prompted"
            }
        };

        let summary = thread.summary();
        let text = format!(
            "Sent input to {} ({action_label}); status: {}",
            summary.id,
            summary.status.as_str()
        );
        let details = json!({
            "agentId": summary.id,
            "action": action_label,
            "agent": summary,
        });
        Ok(AgentToolResult::text(text).with_details(details))
    }

    fn start_follow_up_turn(
        &self,
        thread: &Arc<ManagedThread>,
        prompt: String,
    ) -> anyhow::Result<()> {
        let turn_cancel = CancellationToken::new();
        let generation = {
            let mut state = thread.lock_state();
            if state.status.is_closed() {
                bail!("Subagent thread {} is closed", thread.id);
            }
            state.status = ThreadStatus::Running;
            state.turns += 1;
            state.error = None;
            state.generation += 1;
            state.turn_cancel = Some(turn_cancel.clone());
            state.generation
        };
        let handle = self.launch_turn(thread.clone(), prompt, generation, turn_cancel);
        {
            let mut state = thread.lock_state();
            if state.generation == generation && !state.status.is_closed() {
                state.task_handle = Some(handle);
            }
        }
        Ok(())
    }

    fn launch_turn(
        &self,
        thread: Arc<ManagedThread>,
        prompt: String,
        generation: u64,
        turn_cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let slots = self.slots.clone();
        let state_notify = self.state_notify.clone();
        let timeout_seconds = self.settings.timeout_seconds();
        let request_limit = self.settings.max_model_requests_per_task();

        tokio::spawn(async move {
            // Acquire concurrency slot only while actively running a turn.
            let _permit = tokio::select! {
                biased;
                () = turn_cancel.cancelled() => {
                    finish_turn_state(
                        &thread,
                        &state_notify,
                        generation,
                        ThreadStatus::Cancelled,
                        None,
                        Some("Subagent turn cancelled".to_owned()),
                    );
                    return;
                }
                permit = slots.acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => {
                        finish_turn_state(
                            &thread,
                            &state_notify,
                            generation,
                            ThreadStatus::Failed,
                            None,
                            Some("Subagent scheduler is closed".to_owned()),
                        );
                        return;
                    }
                },
            };

            // Reset per-turn model request counter once we have a slot.
            thread.requests.store(0, Ordering::Relaxed);
            let timed_out = Arc::new(AtomicBool::new(false));
            let timeout_task = timeout_seconds.map(|seconds| {
                let cancel = turn_cancel.clone();
                let agent = thread.agent.clone();
                let timed_out = timed_out.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    timed_out.store(true, Ordering::Relaxed);
                    cancel.cancel();
                    agent.abort();
                })
            });

            let mut outcome = thread
                .agent
                .prompt_with_cancel(prompt, turn_cancel.clone())
                .await;

            // Drain any steering message that arrived right as the turn returned,
            // before transitioning status out of Running.
            let (status, last_output, error) = loop {
                if let Ok(mut added) = outcome {
                    let should_continue = {
                        let state = thread.lock_state();
                        !state.status.is_closed()
                            && state.generation == generation
                            && !turn_cancel.is_cancelled()
                            && thread.agent.has_queued_messages()
                    };
                    if should_continue {
                        match thread.agent.continue_run().await {
                            Ok(more) => {
                                added.extend(more);
                                outcome = Ok(added);
                                continue;
                            }
                            Err(err) => {
                                outcome = Err(err);
                                continue;
                            }
                        }
                    }
                    let request_count = thread.requests.load(Ordering::Relaxed);
                    break classify_turn_outcome(
                        Ok(added),
                        timed_out.load(Ordering::Relaxed),
                        turn_cancel.is_cancelled(),
                        request_limit,
                        request_count,
                    );
                } else {
                    let request_count = thread.requests.load(Ordering::Relaxed);
                    break classify_turn_outcome(
                        outcome,
                        timed_out.load(Ordering::Relaxed),
                        turn_cancel.is_cancelled(),
                        request_limit,
                        request_count,
                    );
                }
            };

            if let Some(handle) = timeout_task {
                handle.abort();
            }
            drop(_permit);

            finish_turn_state(
                &thread,
                &state_notify,
                generation,
                status,
                last_output,
                error,
            );
        })
    }

    /// Waits for either ANY (`wait_all == false`) or ALL (`wait_all == true`) specified
    /// threads to leave the `Running` state, or until `timeout_ms` elapses or `cancel` fires.
    pub async fn wait(
        &self,
        agent_ids: &[String],
        wait_all: bool,
        timeout_ms: Option<u64>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<AgentToolResult> {
        if agent_ids.is_empty() {
            bail!("Provide at least one agent_id to wait on");
        }
        let targets: Vec<Arc<ManagedThread>> = {
            let threads = self.lock_threads();
            let mut resolved = Vec::with_capacity(agent_ids.len());
            for id in agent_ids {
                let thread = threads
                    .get(id)
                    .cloned()
                    .with_context(|| format!("Unknown subagent thread: {id}"))?;
                resolved.push(thread);
            }
            resolved
        };

        let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS).max(1));
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);

        let mut timed_out = false;
        let mut cancelled = false;
        loop {
            let notified = self.state_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let ready = if wait_all {
                targets.iter().all(|thread| !thread.is_running())
            } else {
                targets.iter().any(|thread| !thread.is_running())
            };
            if ready {
                break;
            }
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }

            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                () = &mut deadline => {
                    timed_out = true;
                    break;
                }
                () = notified => {}
            }
        }

        let mut summaries = Vec::with_capacity(targets.len());
        let mut total_delta = UsageTotals::default();
        let mut all_changes = Vec::new();
        for thread in &targets {
            let (summary, delta, changes) = thread.collect_snapshot();
            total_delta.add_subagent(&delta);
            all_changes.extend(changes);
            summaries.push(summary);
        }

        let mut details = json!({
            "agents": summaries,
            "timedOut": timed_out,
        });
        if !is_usage_empty(&total_delta) {
            details["deltaUsage"] = serde_json::to_value(&total_delta).unwrap_or(Value::Null);
        }
        if !all_changes.is_empty() {
            details["changes"] = Value::Array(all_changes);
        }

        if cancelled {
            return Ok(AgentToolResult::error("Wait cancelled").with_details(details));
        }

        let text = format_wait_text(&summaries, timed_out);
        Ok(AgentToolResult::text(text).with_details(details))
    }

    /// Cancels any active turn on `agent_id`, marks it `Closed`, persists its full transcript
    /// to `BlobStore`, frees active resources, and returns the final summary + uncollected changes.
    pub async fn close(&self, agent_id: &str) -> anyhow::Result<AgentToolResult> {
        let thread = self
            .lock_threads()
            .get(agent_id)
            .cloned()
            .with_context(|| format!("Unknown subagent thread: {agent_id}"))?;

        let (already_closed, old_cancel, old_handle) = {
            let mut state = thread.lock_state();
            if state.status.is_closed() {
                (true, None, None)
            } else {
                state.status = ThreadStatus::Closed;
                state.generation += 1;
                let cancel = state.turn_cancel.take();
                let handle = state.task_handle.take();
                (false, cancel, handle)
            }
        };

        if !already_closed {
            if let Some(cancel) = old_cancel {
                cancel.cancel();
            }
            thread.agent.abort();
            thread.agent.clear_queues();
            thread.notify.notify_waiters();
            self.state_notify.notify_waiters();

            settle_turn(&thread.agent, old_handle).await;

            thread.recorder.finish();
            let messages = thread.agent.messages();
            let final_usage = compute_usage(&messages);
            let transcript = RunLog::store(&self.blobs, &messages)
                .inspect_err(|error| {
                    tracing::warn!(%error, agent_id, "could not store subagent thread transcript");
                })
                .ok();
            let _ = thread.agent.reset();

            let mut state = thread.lock_state();
            if final_usage.input >= state.usage.input && final_usage.output >= state.usage.output {
                state.usage = final_usage;
            }
            state.subscription = None;
            state.transcript = transcript;
        }

        let (summary, delta_usage, new_changes) = thread.collect_snapshot();
        let transcript = thread.lock_state().transcript.clone();

        let mut details = json!({
            "agentId": summary.id,
            "agent": summary,
        });
        if let Some(transcript) = transcript {
            details["transcript"] = json!(transcript);
        }
        if !is_usage_empty(&delta_usage) {
            details["deltaUsage"] = serde_json::to_value(&delta_usage).unwrap_or(Value::Null);
        }
        if !new_changes.is_empty() {
            details["changes"] = Value::Array(new_changes);
        }

        let text = format_close_text(&summary);
        Ok(AgentToolResult::text(text).with_details(details))
    }

    /// Synchronously cancels and closes all live threads (e.g. when a `CodingSession` drops
    /// or its subagent policy changes).
    pub fn close_all(&self) {
        let threads: Vec<Arc<ManagedThread>> = self.lock_threads().values().cloned().collect();
        for thread in threads {
            let (old_cancel, old_handle) = {
                let mut state = thread.lock_state();
                state.status = ThreadStatus::Closed;
                state.generation += 1;
                state.subscription = None;
                (state.turn_cancel.take(), state.task_handle.take())
            };
            if let Some(cancel) = old_cancel {
                cancel.cancel();
            }
            thread.agent.abort();
            thread.agent.clear_queues();
            if let Some(handle) = old_handle {
                handle.abort();
            }
            thread.recorder.finish();
            thread.notify.notify_waiters();
        }
        self.state_notify.notify_waiters();
    }

    /// Resolve the short thread id only within this manager. Card and run keys are
    /// the original spawn calls, which remain distinct across session reloads.
    pub(crate) fn spawn_call(&self, agent_id: &str) -> Option<String> {
        self.lock_threads()
            .get(agent_id)
            .map(|thread| thread.spawn_call.clone())
    }

    fn by_spawn(&self, call_id: &str) -> Option<Arc<ManagedThread>> {
        self.lock_threads()
            .values()
            .find(|t| t.spawn_call == call_id)
            .cloned()
    }

    pub(crate) fn cancel_turn(&self, call_id: &str) {
        if let Some(thread) = self.by_spawn(call_id) {
            let cancel = thread.lock_state().turn_cancel.clone();
            if let Some(cancel) = cancel {
                cancel.cancel();
                thread.agent.abort();
            }
        }
    }

    /// Current card progress without consuming usage or change deltas.
    pub fn card_report(&self, call_id: &str) -> Option<Report> {
        let thread = self.by_spawn(call_id)?;
        let state = thread.lock_state();
        let live = thread
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut report = live.report.clone();
        report.status = state.status.card_status();
        report.usage.clone_from(&state.usage);
        report.transcript.clone_from(&state.transcript);
        if report.status.is_active() {
            report.activity = live.activity();
        }
        Some(report)
    }

    /// Snapshots of all threads created by this manager, ordered by creation.
    pub fn list_threads(&self) -> Vec<ThreadSummary> {
        let mut threads: Vec<Arc<ManagedThread>> = self.lock_threads().values().cloned().collect();
        threads.sort_by_key(|thread| thread.ordinal);
        threads.iter().map(|thread| thread.summary()).collect()
    }

    /// Snapshot of a single thread by ID.
    pub fn thread_summary(&self, agent_id: &str) -> Option<ThreadSummary> {
        let thread = self.lock_threads().get(agent_id).cloned()?;
        Some(thread.summary())
    }
}

async fn settle_turn(agent: &Agent, handle: Option<JoinHandle<()>>) {
    if let Some(handle) = handle {
        let mut handle = handle;
        if tokio::time::timeout(SETTLE_TIMEOUT, &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
    }
    let _ = tokio::time::timeout(SETTLE_TIMEOUT, agent.wait_for_idle()).await;
}

fn finish_turn_state(
    thread: &ManagedThread,
    state_notify: &Notify,
    generation: u64,
    status: ThreadStatus,
    last_output: Option<String>,
    error: Option<String>,
) {
    let usage = compute_usage(&thread.agent.messages());
    {
        let mut state = thread.lock_state();
        if state.status.is_closed() || state.generation != generation {
            return;
        }
        state.status = status;
        if usage.input >= state.usage.input && usage.output >= state.usage.output {
            state.usage = usage;
        }
        if last_output.is_some() {
            state.last_output = last_output;
        }
        state.error = error;
        state.turn_cancel = None;
        state.task_handle = None;
    }
    thread.notify.notify_waiters();
    state_notify.notify_waiters();
}

fn classify_turn_outcome(
    outcome: Result<Vec<AgentMessage>, zp_agent::AgentError>,
    timed_out: bool,
    cancelled: bool,
    request_limit: Option<usize>,
    request_count: usize,
) -> (ThreadStatus, Option<String>, Option<String>) {
    if timed_out {
        return (
            ThreadStatus::Failed,
            None,
            Some("Subagent turn timed out".to_owned()),
        );
    }
    if cancelled {
        return (
            ThreadStatus::Cancelled,
            None,
            Some("Subagent turn cancelled".to_owned()),
        );
    }
    let added = match outcome {
        Ok(added) => added,
        Err(error) => return (ThreadStatus::Failed, None, Some(error.to_string())),
    };
    if request_limit.is_some_and(|limit| request_count > limit) {
        return (
            ThreadStatus::Failed,
            None,
            Some("Subagent model request limit reached".to_owned()),
        );
    }
    let last = added
        .iter()
        .rev()
        .find_map(|message| message.as_assistant());
    match last {
        Some(message) if message.stop_reason == StopReason::Aborted => (
            ThreadStatus::Cancelled,
            None,
            Some("Subagent turn cancelled".to_owned()),
        ),
        Some(message) if message.stop_reason == StopReason::Error => (
            ThreadStatus::Failed,
            None,
            Some(
                message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "Subagent model request failed".to_owned()),
            ),
        ),
        Some(message) if message.stop_reason == StopReason::Length => {
            let text =
                zp_tools::truncate_head(&message.text(), usize::MAX, MAX_RESULT_BYTES).content;
            if text.trim().is_empty() {
                (
                    ThreadStatus::Failed,
                    None,
                    Some("Subagent reached its output token limit before concluding".to_owned()),
                )
            } else {
                (
                    ThreadStatus::Idle,
                    Some(format!("{}\n\n{TRUNCATED_NOTE}", text.trim_end())),
                    None,
                )
            }
        }
        Some(message) => {
            let text =
                zp_tools::truncate_head(&message.text(), usize::MAX, MAX_RESULT_BYTES).content;
            let output = (!text.trim().is_empty()).then_some(text);
            (ThreadStatus::Idle, output, None)
        }
        None => (
            ThreadStatus::Failed,
            None,
            Some("Subagent returned no conclusion".to_owned()),
        ),
    }
}

fn compute_usage(messages: &[AgentMessage]) -> UsageTotals {
    let mut usage = UsageTotals::default();
    for message in messages.iter().filter_map(AgentMessage::as_assistant) {
        usage.add(&message.usage);
    }
    usage
}

fn usage_delta(current: &UsageTotals, reported: &UsageTotals) -> UsageTotals {
    UsageTotals {
        input: current.input.saturating_sub(reported.input),
        output: current.output.saturating_sub(reported.output),
        cache_read: current.cache_read.saturating_sub(reported.cache_read),
        cache_write: current.cache_write.saturating_sub(reported.cache_write),
        cost: (current.cost - reported.cost).max(0.0),
        last_context_tokens: 0,
    }
}

fn is_usage_empty(usage: &UsageTotals) -> bool {
    usage.input == 0
        && usage.output == 0
        && usage.cache_read == 0
        && usage.cache_write == 0
        && usage.cost == 0.0
}

fn format_summary_block(summary: &ThreadSummary) -> String {
    let mut out = format!(
        "[{}] status={} model={} turns={}",
        summary.id,
        summary.status.as_str(),
        summary.model,
        summary.turns
    );
    if let Some(error) = &summary.error {
        out.push_str(&format!("\nerror: {error}"));
    }
    if let Some(output) = &summary.last_output {
        out.push_str(&format!("\n{output}"));
    }
    if !summary.changed_files.is_empty() {
        out.push_str(&format!(
            "\nchanged_files: {}",
            summary.changed_files.join(", ")
        ));
    }
    out
}

fn format_wait_text(summaries: &[ThreadSummary], timed_out: bool) -> String {
    let mut blocks: Vec<String> = summaries.iter().map(format_summary_block).collect();
    if timed_out {
        blocks.push("Wait timed out before all requested agents settled.".to_owned());
    }
    blocks.join("\n\n")
}

fn format_close_text(summary: &ThreadSummary) -> String {
    format!("Closed subagent thread.\n{}", format_summary_block(summary))
}

// ----- AgentTool implementations ---------------------------------------------------

/// Returns the 4 persistent subagent thread tools sharing `manager`.
pub fn thread_tools(manager: Arc<SubagentThreadManager>) -> Vec<Arc<dyn AgentTool>> {
    vec![
        Arc::new(SpawnAgentTool::new(manager.clone())),
        Arc::new(SendAgentInputTool::new(manager.clone())),
        Arc::new(WaitAgentTool::new(manager.clone())),
        Arc::new(CloseAgentTool::new(manager)),
    ]
}

pub struct SpawnAgentTool {
    manager: Arc<SubagentThreadManager>,
    description: String,
}

impl SpawnAgentTool {
    pub fn new(manager: Arc<SubagentThreadManager>) -> Self {
        let description = if manager.settings().any_writes() {
            "Spawn a persistent background subagent thread and return its agent_id immediately \
             (non-blocking). Call multiple times to fan out parallel work, then use wait_agent \
             to collect outputs, send_agent_input for follow-up turns or steering, and \
             close_agent when finished. Subagents with write access can change workspace files \
             and run commands under your permission mode."
        } else {
            "Spawn a persistent read-only background subagent thread and return its agent_id \
             immediately (non-blocking). Call multiple times for parallel research, then use \
             wait_agent to collect outputs, send_agent_input for follow-up turns or steering, \
             and close_agent when finished."
        };
        Self {
            manager,
            description: description.to_owned(),
        }
    }
}

impl AgentTool for SpawnAgentTool {
    fn name(&self) -> &str {
        SPAWN_AGENT_TOOL
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some(
            "Spawn a persistent background subagent thread (non-blocking); returns an agent_id for wait_agent, send_agent_input, and close_agent",
        )
    }

    fn parameters(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "task": {"type": "string", "description": "A self-contained initial task for the persistent subagent thread"},
                "context": {"type": "string", "description": "Optional context needed for this task"},
                "paths": {"type": "array", "items": {"type": "string"}, "maxItems": 16,
                    "description": "Optional workspace files or directories to restrict what the child's file tools can read (and change, with write access); commands run in the workspace root"}
            },
            "required": ["task"]
        });
        apply_profile_schema(&mut schema, self.manager.settings(), false);
        schema
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let call_id = ctx.tool_call_id.clone();
            self.manager.spawn(&call_id, args, ctx).await
        })
    }
}

pub struct SendAgentInputTool {
    manager: Arc<SubagentThreadManager>,
}

impl SendAgentInputTool {
    pub fn new(manager: Arc<SubagentThreadManager>) -> Self {
        Self { manager }
    }
}

impl AgentTool for SendAgentInputTool {
    fn name(&self) -> &str {
        SEND_AGENT_INPUT_TOOL
    }

    fn description(&self) -> &str {
        "Send a follow-up prompt or mid-run steering/interrupt message to a persistent subagent \
         thread created by spawn_agent. When the thread is idle, this starts a new background \
         turn reusing its full prior transcript. When the thread is running, interrupt=false \
         steers it cleanly and interrupt=true aborts the current turn before starting a new one."
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some("Send follow-up input, steering, or an interrupt to a persistent subagent thread")
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "agent_id": {"type": "string", "description": "The ID of the subagent thread returned by spawn_agent"},
                "message": {"type": "string", "description": "The follow-up prompt or steering instruction to send"},
                "interrupt": {"type": "boolean", "description": "If true while running, abort the active turn before starting a new turn with this message (default false)"}
            },
            "required": ["agent_id", "message"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        _ctx: ToolContext,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let agent_id = args["agent_id"].as_str().context("Provide agent_id")?;
            let message = args["message"].as_str().context("Provide message")?;
            let interrupt = args["interrupt"].as_bool().unwrap_or(false);
            self.manager.send_input(agent_id, message, interrupt).await
        })
    }
}

pub struct WaitAgentTool {
    manager: Arc<SubagentThreadManager>,
}

impl WaitAgentTool {
    pub fn new(manager: Arc<SubagentThreadManager>) -> Self {
        Self { manager }
    }
}

impl AgentTool for WaitAgentTool {
    fn name(&self) -> &str {
        WAIT_AGENT_TOOL
    }

    fn description(&self) -> &str {
        "Wait until any (default) or all (wait_all=true) specified subagent threads finish \
         their running turn, or until timeout_ms elapses. Returns each thread's status, output, \
         usage, and any newly changed files."
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some("Wait for one or more spawned subagent threads to finish and collect their outputs")
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "agent_ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "description": "One or more subagent thread IDs to wait on"
                },
                "wait_all": {
                    "type": "boolean",
                    "description": "If true, wait until all specified agents leave the running state; if false (default), return as soon as any settles"
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum wait time in milliseconds (default 60000)"
                }
            },
            "required": ["agent_ids"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let ids = args["agent_ids"]
                .as_array()
                .context("Provide agent_ids")?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .context("Each agent_id must be a string")
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let wait_all = args["wait_all"].as_bool().unwrap_or(false);
            let timeout_ms = args["timeout_ms"].as_u64();
            self.manager
                .wait(&ids, wait_all, timeout_ms, &ctx.cancel)
                .await
        })
    }
}

pub struct CloseAgentTool {
    manager: Arc<SubagentThreadManager>,
}

impl CloseAgentTool {
    pub fn new(manager: Arc<SubagentThreadManager>) -> Self {
        Self { manager }
    }
}

impl AgentTool for CloseAgentTool {
    fn name(&self) -> &str {
        CLOSE_AGENT_TOOL
    }

    fn description(&self) -> &str {
        "Close a persistent subagent thread, cancelling any active turn, persisting its full \
         transcript, freeing resources, and returning its final summary and any uncollected changes."
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some(
            "Close a persistent subagent thread, cancelling active work and persisting its transcript",
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "agent_id": {"type": "string", "description": "The ID of the subagent thread to close"}
            },
            "required": ["agent_id"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        _ctx: ToolContext,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let agent_id = args["agent_id"].as_str().context("Provide agent_id")?;
            self.manager.close(agent_id).await
        })
    }
}
