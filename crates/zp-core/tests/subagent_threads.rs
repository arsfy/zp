use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde_json::{Value, json};
use zp_agent::{AgentEvent, AgentMessage};
use zp_ai::{FauxBlock, FauxProvider, FauxResponse, Models, ThinkingLevel};
use zp_core::permissions::{
    Approver, AskReason, Decision, PermissionGate, PermissionMode, PermissionPolicy,
    PermissionRequest,
};
use zp_core::subagents::{
    Approval, Assignment, CLOSE_AGENT_TOOL, Profile, RunLog, SEND_AGENT_INPUT_TOOL,
    SPAWN_AGENT_TOOL, SubagentSettings, THREAD_TOOL_NAMES, ThreadStatus, ThreadSummary,
    WAIT_AGENT_TOOL,
};
use zp_core::{CodingSession, CodingSessionOptions};
use zp_session::Session;

fn profile(model: &FauxProvider) -> Profile {
    Profile {
        model: model.model().qualified_id(),
        description: "Worker profile".into(),
        thinking: ThinkingLevel::Low,
        writes: false,
        harness: None,
    }
}

fn settings() -> SubagentSettings {
    SubagentSettings {
        enabled: Some(true),
        ..SubagentSettings::default()
    }
}

fn coding(
    root: &Path,
    providers: &[&FauxProvider],
    settings: SubagentSettings,
    approver: Option<Arc<dyn Approver>>,
) -> CodingSession {
    coding_in_mode(
        root,
        providers,
        settings,
        approver,
        PermissionMode::FullAuto,
    )
}

fn coding_in_mode(
    root: &Path,
    providers: &[&FauxProvider],
    settings: SubagentSettings,
    approver: Option<Arc<dyn Approver>>,
    mode: PermissionMode,
) -> CodingSession {
    let mut models = Models::new();
    for provider in providers {
        models.set_provider(Arc::new((*provider).clone()));
    }
    let mut options = CodingSessionOptions::new(models.clone(), root, Session::in_memory(root));
    options.model = Some(providers[0].model());
    options.subagents = settings;
    options.permissions = approver.map(|approver| {
        Arc::new(PermissionGate::new(
            PermissionPolicy {
                mode,
                root: root.canonicalize().unwrap(),
                ..PermissionPolicy::default()
            },
            approver,
            models,
        ))
    });
    CodingSession::new(options).unwrap()
}

fn tool_call(name: &str, args: Value) -> FauxResponse {
    FauxResponse::tool_call(name, args)
}

fn tool_results<'a>(messages: &'a [AgentMessage], name: &str) -> Vec<&'a zp_ai::ToolResultMessage> {
    messages
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .filter(|result| result.tool_name == name)
        .collect()
}

fn wait_summaries(result: &zp_ai::ToolResultMessage) -> Vec<ThreadSummary> {
    serde_json::from_value(result.details.as_ref().unwrap()["agents"].clone()).unwrap()
}

fn single_summary(result: &zp_ai::ToolResultMessage) -> ThreadSummary {
    serde_json::from_value(result.details.as_ref().unwrap()["agent"].clone()).unwrap()
}

#[derive(Default)]
struct Deny(Mutex<Vec<PermissionRequest>>);

impl Approver for Deny {
    fn approve(&self, request: PermissionRequest) -> BoxFuture<'static, Decision> {
        self.0.lock().unwrap().push(request);
        Box::pin(async { Decision::Deny(None) })
    }
}

#[tokio::test]
async fn spawn_agent_returns_immediately_while_child_runs_in_background() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("worker".into());
    config.profiles.insert("worker".into(), profile(&child));

    // Child holds open until cancelled, so if spawn_agent blocked it would hang forever.
    child.push(FauxResponse::blocks(vec![FauxBlock::WaitForCancellation]));

    parent.push(tool_call(
        SPAWN_AGENT_TOOL,
        json!({"task": "long running analysis"}),
    ));
    parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-1"})));
    parent.push(FauxResponse::text("Spawned and closed"));

    let session = coding(dir.path(), &[&parent, &child], config, None);
    let spawn_elapsed = Arc::new(Mutex::new((None::<Instant>, None::<Duration>)));
    let _sub = session.agent().subscribe({
        let spawn_elapsed = spawn_elapsed.clone();
        move |event| match event {
            AgentEvent::ToolExecutionStart { tool_name, .. } if tool_name == SPAWN_AGENT_TOOL => {
                spawn_elapsed.lock().unwrap().0 = Some(Instant::now());
            }
            AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == SPAWN_AGENT_TOOL => {
                let mut guard = spawn_elapsed.lock().unwrap();
                if let Some(started) = guard.0 {
                    guard.1 = Some(started.elapsed());
                }
            }
            _ => {}
        }
    });

    let messages = tokio::time::timeout(Duration::from_secs(5), session.prompt("start"))
        .await
        .expect("spawn_agent must not block on WaitForCancellation")
        .unwrap();

    let spawn_results = tool_results(&messages, SPAWN_AGENT_TOOL);
    assert_eq!(spawn_results.len(), 1);
    assert!(!spawn_results[0].is_error);
    let details = spawn_results[0].details.as_ref().unwrap();
    assert_eq!(details["agentId"], "agent-1");
    let summary = single_summary(spawn_results[0]);
    assert_eq!(summary.id, "agent-1");
    assert_eq!(summary.status, ThreadStatus::Running);
    assert_eq!(summary.turns, 1);
    assert_eq!(summary.profile.as_deref(), Some("worker"));
    assert_eq!(summary.model, "child/faux-1");

    let elapsed = spawn_elapsed.lock().unwrap().1.unwrap();
    assert!(
        elapsed < Duration::from_millis(500),
        "spawn_agent should return immediately, took {elapsed:?}"
    );
}

#[tokio::test]
async fn parallel_fan_out_and_wait_all_collects_both_results_without_double_counting_usage() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let worker_a = FauxProvider::new("worker-a").with_chunk_delay(Duration::from_millis(50));
    let worker_b = FauxProvider::new("worker-b").with_chunk_delay(Duration::from_millis(50));

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.profiles.insert("alpha".into(), profile(&worker_a));
    config.profiles.insert("beta".into(), profile(&worker_b));

    worker_a.push(FauxResponse::text("Alpha result"));
    worker_b.push(FauxResponse::text("Beta result"));

    // Fan out two parallel spawns in one turn.
    parent.push(FauxResponse::blocks(vec![
        FauxBlock::ToolCall {
            name: SPAWN_AGENT_TOOL.into(),
            arguments: json!({"task": "check alpha", "profile": "alpha"}),
        },
        FauxBlock::ToolCall {
            name: SPAWN_AGENT_TOOL.into(),
            arguments: json!({"task": "check beta", "profile": "beta"}),
        },
    ]));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1", "agent-2"], "wait_all": true}),
    ));
    // Waiting again and closing should not double-count usage.
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1", "agent-2"], "wait_all": true}),
    ));
    parent.push(FauxResponse::blocks(vec![
        FauxBlock::ToolCall {
            name: CLOSE_AGENT_TOOL.into(),
            arguments: json!({"agent_id": "agent-1"}),
        },
        FauxBlock::ToolCall {
            name: CLOSE_AGENT_TOOL.into(),
            arguments: json!({"agent_id": "agent-2"}),
        },
    ]));
    parent.push(FauxResponse::text("Combined alpha and beta"));

    let session = coding(dir.path(), &[&parent, &worker_a, &worker_b], config, None);
    let messages = session.prompt("fan out").await.unwrap();

    let waits = tool_results(&messages, WAIT_AGENT_TOOL);
    assert_eq!(waits.len(), 2);
    let first_wait = wait_summaries(waits[0]);
    assert_eq!(first_wait.len(), 2);
    assert!(first_wait.iter().all(|s| s.status == ThreadStatus::Idle));
    assert!(first_wait.iter().all(|s| s.turns == 1));
    let outputs: Vec<&str> = first_wait
        .iter()
        .map(|s| s.last_output.as_deref().unwrap())
        .collect();
    assert!(outputs.contains(&"Alpha result"));
    assert!(outputs.contains(&"Beta result"));

    // Second wait should have no incremental deltaUsage.
    assert!(
        waits[1]
            .details
            .as_ref()
            .unwrap()
            .get("deltaUsage")
            .is_none()
    );

    // Parent made 5 requests (10 input each = 50); two children made 1 request each (10 each = 20).
    // Total input must be exactly 70 (no double-counting across second wait or close).
    assert_eq!(session.usage().input, 70);
}

#[tokio::test]
async fn persistent_multi_turn_context_via_send_agent_input() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("worker".into());
    config.profiles.insert("worker".into(), profile(&child));

    child.push(FauxResponse::text("Stored secret word ORBIT"));
    child.push(FauxResponse::text("The secret word from turn 1 is ORBIT"));

    parent.push(tool_call(
        SPAWN_AGENT_TOOL,
        json!({"task": "Remember the secret word: ORBIT"}),
    ));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1"]}),
    ));
    parent.push(tool_call(
        SEND_AGENT_INPUT_TOOL,
        json!({"agent_id": "agent-1", "message": "What was the secret word?"}),
    ));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1"]}),
    ));
    parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-1"})));
    parent.push(FauxResponse::text("Multi-turn complete"));

    let session = coding(dir.path(), &[&parent, &child], config, None);
    let messages = session.prompt("run multi-turn").await.unwrap();

    // Verify turn 2 of the child saw its full turn 1 transcript.
    let child_requests = child.requests();
    assert_eq!(child_requests.len(), 2);
    let turn2_json = serde_json::to_string(&child_requests[1].messages).unwrap();
    assert!(
        turn2_json.contains("ORBIT"),
        "turn 2 must see turn 1 prompt/response: {turn2_json}"
    );
    assert!(
        turn2_json.contains("Stored secret word ORBIT"),
        "turn 2 must see turn 1 assistant output: {turn2_json}"
    );
    assert!(
        turn2_json.contains("What was the secret word?"),
        "turn 2 must include the new follow-up message: {turn2_json}"
    );

    let waits = tool_results(&messages, WAIT_AGENT_TOOL);
    assert_eq!(waits.len(), 2);
    let after_turn1 = &wait_summaries(waits[0])[0];
    assert_eq!(after_turn1.turns, 1);
    assert_eq!(after_turn1.status, ThreadStatus::Idle);
    assert_eq!(
        after_turn1.last_output.as_deref(),
        Some("Stored secret word ORBIT")
    );

    let after_turn2 = &wait_summaries(waits[1])[0];
    assert_eq!(after_turn2.turns, 2);
    assert_eq!(after_turn2.status, ThreadStatus::Idle);
    assert_eq!(
        after_turn2.last_output.as_deref(),
        Some("The secret word from turn 1 is ORBIT")
    );

    // Live run recorder and persisted BlobStore transcript both capture both turns.
    let close_result = tool_results(&messages, CLOSE_AGENT_TOOL)[0];
    let transcript_hash = close_result.details.as_ref().unwrap()["transcript"]
        .as_str()
        .expect("close_agent persists transcript hash");
    let stored = RunLog::load(session.blobs(), transcript_hash).unwrap();
    assert_eq!(stored.messages.len(), 4, "2 user + 2 assistant messages");
    let live = session.subagent_run("agent-1", None).unwrap();
    assert!(live.done);
    assert_eq!(live.messages.len(), 4);
}

#[tokio::test]
async fn mid_run_steering_and_interrupt_via_send_agent_input() {
    // Part 1: non-interrupting steering while child is actively running.
    {
        let dir = tempfile::tempdir().unwrap();
        let parent = FauxProvider::new("parent");
        let child = FauxProvider::new("child").with_chunk_delay(Duration::from_millis(120));

        let mut config = settings();
        config.assignment = Some(Assignment::TaskProfiles);
        config.default_profile = Some("worker".into());
        config.profiles.insert("worker".into(), profile(&child));

        child.push(FauxResponse::text("Initial finding"));
        child.push(FauxResponse::text("Updated finding with steered hint"));

        parent.push(tool_call(SPAWN_AGENT_TOOL, json!({"task": "check alpha"})));
        parent.push(tool_call(
            SEND_AGENT_INPUT_TOOL,
            json!({"agent_id": "agent-1", "message": "also check beta", "interrupt": false}),
        ));
        parent.push(tool_call(
            WAIT_AGENT_TOOL,
            json!({"agent_ids": ["agent-1"]}),
        ));
        parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-1"})));
        parent.push(FauxResponse::text("Steered cleanly"));

        let session = coding(dir.path(), &[&parent, &child], config, None);
        let messages = session.prompt("steer").await.unwrap();

        let send_results = tool_results(&messages, SEND_AGENT_INPUT_TOOL);
        assert_eq!(send_results.len(), 1);
        assert!(!send_results[0].is_error);
        assert_eq!(
            send_results[0].details.as_ref().unwrap()["action"],
            "steered"
        );

        let child_requests = child.requests();
        assert_eq!(child_requests.len(), 2);
        let second_req = serde_json::to_string(&child_requests[1].messages).unwrap();
        assert!(
            second_req.contains("also check beta"),
            "child should receive steered message: {second_req}"
        );

        let wait_summary = &wait_summaries(tool_results(&messages, WAIT_AGENT_TOOL)[0])[0];
        assert_eq!(wait_summary.status, ThreadStatus::Idle);
        assert_eq!(
            wait_summary.last_output.as_deref(),
            Some("Updated finding with steered hint")
        );
    }

    // Part 2: interrupting a blocked turn aborts it and runs the new message immediately.
    {
        let dir = tempfile::tempdir().unwrap();
        let parent = FauxProvider::new("parent");
        let child = FauxProvider::new("child");

        let mut config = settings();
        config.assignment = Some(Assignment::TaskProfiles);
        config.default_profile = Some("worker".into());
        config.profiles.insert("worker".into(), profile(&child));

        // Turn 1 hangs until aborted; Turn 2 responds immediately.
        child.push(FauxResponse::blocks(vec![FauxBlock::WaitForCancellation]));
        child.push(FauxResponse::text("Pivoted to urgent fix"));

        parent.push(tool_call(
            SPAWN_AGENT_TOOL,
            json!({"task": "slow background work"}),
        ));
        parent.push(tool_call(
            SEND_AGENT_INPUT_TOOL,
            json!({"agent_id": "agent-1", "message": "drop that and do urgent fix", "interrupt": true}),
        ));
        parent.push(tool_call(
            WAIT_AGENT_TOOL,
            json!({"agent_ids": ["agent-1"]}),
        ));
        parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-1"})));
        parent.push(FauxResponse::text("Interrupted cleanly"));

        let session = coding(dir.path(), &[&parent, &child], config, None);
        let messages = tokio::time::timeout(Duration::from_secs(5), session.prompt("interrupt"))
            .await
            .expect("interrupt must cancel WaitForCancellation promptly")
            .unwrap();

        let send_results = tool_results(&messages, SEND_AGENT_INPUT_TOOL);
        assert_eq!(
            send_results[0].details.as_ref().unwrap()["action"],
            "interrupted"
        );
        let wait_summary = &wait_summaries(tool_results(&messages, WAIT_AGENT_TOOL)[0])[0];
        assert_eq!(wait_summary.status, ThreadStatus::Idle);
        assert_eq!(wait_summary.turns, 2);
        assert_eq!(
            wait_summary.last_output.as_deref(),
            Some("Pivoted to urgent fix")
        );
    }
}

#[tokio::test]
async fn close_agent_cancels_active_turn_and_rejects_subsequent_send_input() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("worker".into());
    config.profiles.insert("worker".into(), profile(&child));

    child.push(FauxResponse::blocks(vec![FauxBlock::WaitForCancellation]));

    parent.push(tool_call(SPAWN_AGENT_TOOL, json!({"task": "hang forever"})));
    parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-1"})));
    parent.push(tool_call(
        SEND_AGENT_INPUT_TOOL,
        json!({"agent_id": "agent-1", "message": "still there?"}),
    ));
    parent.push(FauxResponse::text("Thread closed and rejected"));

    let session = coding(dir.path(), &[&parent, &child], config, None);
    let messages = tokio::time::timeout(Duration::from_secs(5), session.prompt("close"))
        .await
        .expect("close_agent must cancel active turn")
        .unwrap();

    let close_results = tool_results(&messages, CLOSE_AGENT_TOOL);
    assert_eq!(close_results.len(), 1);
    assert!(!close_results[0].is_error);
    let summary = single_summary(close_results[0]);
    assert_eq!(summary.status, ThreadStatus::Closed);

    let send_results = tool_results(&messages, SEND_AGENT_INPUT_TOOL);
    assert_eq!(send_results.len(), 1);
    assert!(send_results[0].is_error);
    let err_text = send_results[0].content[0].as_text().unwrap();
    assert!(
        err_text.contains("closed"),
        "expected closed thread error, got: {err_text}"
    );
}

#[tokio::test]
async fn approval_ask_gates_spawn_agent_just_like_subagent() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");
    let approver = Arc::new(Deny::default());

    let mut config = settings();
    config.approval = Some(Approval::Ask);
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("worker".into());
    config.profiles.insert("worker".into(), profile(&child));

    parent.push(tool_call(
        SPAWN_AGENT_TOOL,
        json!({"task": "inspect sensitive files"}),
    ));
    parent.push(FauxResponse::text("User declined spawn"));

    let session = coding(
        dir.path(),
        &[&parent, &child],
        config,
        Some(approver.clone()),
    );
    let messages = session.prompt("delegate").await.unwrap();

    let spawn_results = tool_results(&messages, SPAWN_AGENT_TOOL);
    assert_eq!(spawn_results.len(), 1);
    assert!(spawn_results[0].is_error);
    assert!(child.requests().is_empty());

    let requests = approver.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, SPAWN_AGENT_TOOL);
    assert_eq!(requests[0].reasons, vec![AskReason::Delegation]);
    assert!(requests[0].summary.contains("child/faux-1"));
    assert!(requests[0].grants.is_empty());
}

#[tokio::test]
async fn write_enabled_thread_records_changes_incrementally_into_change_log() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "one\n").unwrap();

    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("writer".into());
    config.profiles.insert(
        "writer".into(),
        Profile {
            writes: true,
            ..profile(&child)
        },
    );

    // Turn 1 edits a.txt; Turn 2 writes b.txt.
    child.push(FauxResponse::tool_call(
        "edit",
        json!({"path": "a.txt", "edits": [{"oldText": "one", "newText": "ONE"}]}),
    ));
    child.push(FauxResponse::text("Edited a.txt"));
    child.push(FauxResponse::tool_call(
        "write",
        json!({"path": "b.txt", "content": "two\n"}),
    ));
    child.push(FauxResponse::text("Wrote b.txt"));

    parent.push(tool_call(SPAWN_AGENT_TOOL, json!({"task": "edit a.txt"})));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1"]}),
    ));
    parent.push(tool_call(
        SEND_AGENT_INPUT_TOOL,
        json!({"agent_id": "agent-1", "message": "now create b.txt"}),
    ));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1"]}),
    ));
    parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-1"})));
    parent.push(FauxResponse::text("Both edits applied"));

    let session = coding(&root, &[&parent, &child], config, None);
    let messages = session.prompt("edit files").await.unwrap();

    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "ONE\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("b.txt")).unwrap(),
        "two\n"
    );

    let waits = tool_results(&messages, WAIT_AGENT_TOOL);
    let wait1_changes =
        zp_core::checkpoint::RecordedChange::all_from_details(waits[0].details.as_ref().unwrap());
    let wait2_changes =
        zp_core::checkpoint::RecordedChange::all_from_details(waits[1].details.as_ref().unwrap());
    let close_changes = zp_core::checkpoint::RecordedChange::all_from_details(
        tool_results(&messages, CLOSE_AGENT_TOOL)[0]
            .details
            .as_ref()
            .unwrap(),
    );
    assert_eq!(wait1_changes.len(), 1);
    assert_eq!(wait2_changes.len(), 1);
    assert!(close_changes.is_empty(), "already collected by wait_agent");

    let log = session.change_log();
    let spawn = tool_results(&messages, SPAWN_AGENT_TOOL)[0];
    assert_eq!(log.tool_changes(&spawn.tool_call_id).len(), 2);
    assert_eq!(log.tool_changes(&waits[0].tool_call_id).len(), 1);
    assert_eq!(log.tool_changes(&waits[1].tool_call_id).len(), 1);
    let summary = &wait_summaries(waits[1])[0];
    assert_eq!(summary.changed_files, vec!["a.txt", "b.txt"]);
}

#[tokio::test]
async fn wait_any_and_wait_timeout_behave_as_expected() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let slow = FauxProvider::new("slow");
    let fast = FauxProvider::new("fast");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.profiles.insert("slow".into(), profile(&slow));
    config.profiles.insert("fast".into(), profile(&fast));

    slow.push(FauxResponse::blocks(vec![FauxBlock::WaitForCancellation]));
    fast.push(FauxResponse::text("Fast done"));

    parent.push(FauxResponse::blocks(vec![
        FauxBlock::ToolCall {
            name: SPAWN_AGENT_TOOL.into(),
            arguments: json!({"task": "slow work", "profile": "slow"}),
        },
        FauxBlock::ToolCall {
            name: SPAWN_AGENT_TOOL.into(),
            arguments: json!({"task": "fast work", "profile": "fast"}),
        },
    ]));
    // wait_all=false (default) returns as soon as fast finishes while slow is still running.
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1", "agent-2"], "wait_all": false}),
    ));
    // Waiting specifically on slow with a short timeout reports timedOut=true.
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1"], "wait_all": true, "timeout_ms": 50}),
    ));
    parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-1"})));
    parent.push(tool_call(CLOSE_AGENT_TOOL, json!({"agent_id": "agent-2"})));
    parent.push(FauxResponse::text("Done"));

    let session = coding(dir.path(), &[&parent, &slow, &fast], config, None);
    let messages = tokio::time::timeout(Duration::from_secs(5), session.prompt("race"))
        .await
        .unwrap()
        .unwrap();

    let waits = tool_results(&messages, WAIT_AGENT_TOOL);
    assert_eq!(waits.len(), 2);
    assert_eq!(waits[0].details.as_ref().unwrap()["timedOut"], false);
    let any_summaries = wait_summaries(waits[0]);
    assert!(any_summaries.iter().any(|s| s.status == ThreadStatus::Idle));
    assert!(
        any_summaries
            .iter()
            .any(|s| s.status == ThreadStatus::Running)
    );

    assert_eq!(waits[1].details.as_ref().unwrap()["timedOut"], true);
    let timed_out_summary = &wait_summaries(waits[1])[0];
    assert_eq!(timed_out_summary.status, ThreadStatus::Running);
}

#[tokio::test]
async fn plan_mode_and_disabling_subagents_toggle_thread_tools_and_close_live_threads() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("worker".into());
    config.profiles.insert("worker".into(), profile(&child));

    child.push(FauxResponse::blocks(vec![FauxBlock::WaitForCancellation]));
    parent.push(tool_call(SPAWN_AGENT_TOOL, json!({"task": "stay open"})));
    parent.push(FauxResponse::text("Spawned"));

    let session = coding(dir.path(), &[&parent, &child], config, None);
    let has_all_thread_tools = |session: &CodingSession| {
        let tools = session.agent().tools();
        THREAD_TOOL_NAMES
            .iter()
            .all(|name| tools.iter().any(|tool| tool.name() == *name))
    };
    let has_any_thread_tool = |session: &CodingSession| {
        let tools = session.agent().tools();
        THREAD_TOOL_NAMES
            .iter()
            .any(|name| tools.iter().any(|tool| tool.name() == *name))
    };

    assert!(has_all_thread_tools(&session));
    session.set_plan_mode(true);
    assert!(!has_any_thread_tool(&session));
    session.set_plan_mode(false);
    assert!(has_all_thread_tools(&session));

    // Spawn a thread, leave it running, then disable subagents -> should close it.
    session.prompt("spawn").await.unwrap();
    let manager = session.subagent_threads().unwrap();
    assert_eq!(manager.list_threads().len(), 1);
    assert_eq!(manager.list_threads()[0].status, ThreadStatus::Running);

    session.set_subagents(SubagentSettings::default());
    assert!(!has_any_thread_tool(&session));
    assert_eq!(manager.list_threads()[0].status, ThreadStatus::Closed);
}

#[tokio::test]
async fn dropping_coding_session_closes_live_threads() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("worker".into());
    config.profiles.insert("worker".into(), profile(&child));

    child.push(FauxResponse::blocks(vec![FauxBlock::WaitForCancellation]));
    parent.push(tool_call(SPAWN_AGENT_TOOL, json!({"task": "stay open"})));
    parent.push(FauxResponse::text("Spawned"));

    let session = coding(dir.path(), &[&parent, &child], config, None);
    session.prompt("spawn").await.unwrap();
    let manager = session.subagent_threads().unwrap();
    assert_eq!(manager.list_threads()[0].status, ThreadStatus::Running);

    drop(session);
    assert_eq!(manager.list_threads()[0].status, ThreadStatus::Closed);
}

#[tokio::test]
async fn concurrency_slot_is_released_while_idle_and_max_per_run_applies() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");

    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("worker".into());
    config.profiles.insert("worker".into(), profile(&child));
    config.max_concurrent = Some(1);
    config.max_per_run = Some(2);

    child.push(FauxResponse::text("agent-1 turn 1"));
    child.push(FauxResponse::text("agent-2 turn 1"));
    child.push(FauxResponse::text("agent-1 turn 2"));

    // Spawn agent-1, wait for it to become Idle (slot must be released even though thread is open).
    parent.push(tool_call(SPAWN_AGENT_TOOL, json!({"task": "first"})));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1"]}),
    ));
    // Spawn agent-2 while agent-1 is still open and Idle -> must acquire the released slot.
    parent.push(tool_call(SPAWN_AGENT_TOOL, json!({"task": "second"})));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-2"]}),
    ));
    // Third spawn in the same run exceeds max_per_run=2.
    parent.push(tool_call(
        SPAWN_AGENT_TOOL,
        json!({"task": "third over budget"}),
    ));
    // Meanwhile, sending turn 2 to existing agent-1 still works and re-acquires the slot.
    parent.push(tool_call(
        SEND_AGENT_INPUT_TOOL,
        json!({"agent_id": "agent-1", "message": "follow-up"}),
    ));
    parent.push(tool_call(
        WAIT_AGENT_TOOL,
        json!({"agent_ids": ["agent-1"]}),
    ));
    parent.push(FauxResponse::text("All done"));

    let session = coding(dir.path(), &[&parent, &child], config, None);
    let messages = tokio::time::timeout(Duration::from_secs(5), session.prompt("slots"))
        .await
        .expect("idle threads must release concurrency slots")
        .unwrap();

    let spawns = tool_results(&messages, SPAWN_AGENT_TOOL);
    assert_eq!(spawns.len(), 3);
    assert!(!spawns[0].is_error);
    assert!(!spawns[1].is_error);
    assert!(spawns[2].is_error);
    assert!(
        spawns[2].content[0]
            .as_text()
            .unwrap()
            .contains("task limit")
    );

    let waits = tool_results(&messages, WAIT_AGENT_TOOL);
    assert_eq!(
        wait_summaries(waits[0])[0].last_output.as_deref(),
        Some("agent-1 turn 1")
    );
    assert_eq!(
        wait_summaries(waits[1])[0].last_output.as_deref(),
        Some("agent-2 turn 1")
    );
    assert_eq!(
        wait_summaries(waits[2])[0].last_output.as_deref(),
        Some("agent-1 turn 2")
    );
}
