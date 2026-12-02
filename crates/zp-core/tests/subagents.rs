use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use zp_agent::{AgentEvent, AgentMessage};
use zp_ai::{
    FauxBlock, FauxProvider, FauxResponse, Message, Models, StopReason, ThinkingLevel, Usage,
};
use zp_core::permissions::{
    Approver, Decision, PermissionGate, PermissionMode, PermissionPolicy, PermissionRequest,
};
use zp_core::subagents::{
    Approval, Assignment, Profile, Report, Status, SubagentSettings, TOOL_NAME,
};
use zp_core::{CodingSession, CodingSessionOptions};
use zp_session::Session;

fn profile(model: &FauxProvider) -> Profile {
    Profile {
        model: model.model().qualified_id(),
        description: "Locate evidence".into(),
        thinking: ThinkingLevel::Low,
        writes: false,
        harness: None,
    }
}

/// Enabled, otherwise the defaults (tasks start without asking).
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
                // Canonical, as the app sets it.
                root: root.canonicalize().unwrap(),
                ..PermissionPolicy::default()
            },
            approver,
            models,
        ))
    });
    CodingSession::new(options).unwrap()
}

fn delegate(args: Value) -> FauxResponse {
    FauxResponse::tool_call(TOOL_NAME, args)
}

fn reports(messages: &[AgentMessage]) -> Vec<Report> {
    messages
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .filter_map(|message| message.details.as_ref().and_then(Report::from_details))
        .collect()
}

#[tokio::test]
async fn task_profiles_run_a_distinct_model_with_scoped_tools_and_accounted_usage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/allowed.txt"), "workspace evidence").unwrap();
    std::fs::write(root.join("excluded.txt"), "excluded content").unwrap();
    std::fs::write(dir.path().join("private.txt"), "outside content").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.path().join("private.txt"), root.join("src/link")).unwrap();

    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("explore".into());
    config.profiles.insert("explore".into(), profile(&child));
    parent.push(delegate(
        json!({"task": "find evidence", "paths": ["src"], "context": "explicit hint"}),
    ));
    parent.push(FauxResponse::text("Parent conclusion"));
    let reads = [
        "src/allowed.txt",
        "excluded.txt",
        "../private.txt",
        // A symlink out of the allowed paths (only created on Unix).
        #[cfg(unix)]
        "src/link",
    ];
    let blocks: Vec<_> = reads
        .into_iter()
        .map(|path| FauxBlock::ToolCall {
            name: "read".into(),
            arguments: json!({"path": path}),
        })
        .collect();
    child.push(FauxResponse::blocks(blocks));
    child.push(FauxResponse::text("Found evidence at src/allowed.txt:1"));

    let coding = coding(&root, &[&parent, &child], config, None);
    let run = coding.prompt("private parent transcript").await.unwrap();
    let reports = reports(&run);
    assert_eq!(reports.len(), 1);

    // The run is kept for showing what the subagent did: live, and stored once done.
    let call_id = run
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .find(|result| result.tool_name == TOOL_NAME)
        .unwrap()
        .tool_call_id
        .clone();
    let live = coding.subagent_run(&call_id, None).unwrap();
    assert!(live.done && live.streaming.is_none());
    let stored =
        zp_core::subagents::RunLog::load(coding.blobs(), reports[0].transcript.as_deref().unwrap())
            .unwrap();
    // The same transcript (costs may differ in the last digit through JSON).
    let texts = |messages: &[AgentMessage]| -> Vec<String> {
        messages
            .iter()
            .map(|message| match message {
                AgentMessage::Llm(Message::Assistant(assistant)) => {
                    format!("{}|{}", assistant.text(), assistant.tool_calls().count())
                }
                other => serde_json::to_string(other).unwrap(),
            })
            .collect()
    };
    assert_eq!(texts(&stored.messages), texts(&live.messages));
    let first = serde_json::to_string(&stored.messages[0]).unwrap();
    assert!(first.contains("find evidence"), "starts with the task");
    assert_eq!(
        stored
            .messages
            .last()
            .unwrap()
            .as_assistant()
            .unwrap()
            .text(),
        "Found evidence at src/allowed.txt:1"
    );
    // A call that did not run here loads from the store.
    assert!(coding.subagent_run("elsewhere", None).is_none());
    assert_eq!(
        coding
            .subagent_run("elsewhere", reports[0].transcript.as_deref())
            .unwrap()
            .messages
            .len(),
        stored.messages.len()
    );
    assert_eq!(reports[0].model, "child/faux-1");
    assert_eq!(reports[0].profile.as_deref(), Some("explore"));
    assert_eq!(reports[0].status, Status::Completed);
    assert_eq!(reports[0].usage.input, 20);
    assert_eq!(coding.usage().input, 40);
    assert_eq!(coding.usage().last_context_tokens, 15);

    let requests = child.requests();
    let child_tools: Vec<_> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(child_tools, ["read", "grep", "find", "ls"]);
    let child_prompt = serde_json::to_string(&requests[0].messages).unwrap();
    assert!(child_prompt.contains("explicit hint"));
    assert!(!child_prompt.contains("private parent transcript"));
    let results: Vec<_> = requests[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert!(!results[0].is_error);
    assert!(
        results[0].content[0]
            .as_text()
            .unwrap()
            .contains("workspace evidence")
    );
    assert!(results[1..].iter().all(|result| result.is_error));
    assert_eq!(parent.requests().len(), 2);
}

/// A child on another provider than the main model, steered by repository content, must
/// not get credentials: not by reading them, nor by searching the workspace for them.
#[tokio::test]
async fn subagents_on_another_provider_cannot_read_or_search_credential_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join("keys")).unwrap();
    std::fs::write(root.join(".env"), "API_TOKEN=sk-live-abc123\n").unwrap();
    std::fs::write(root.join(".env.example"), "API_TOKEN=\n").unwrap();
    std::fs::write(
        root.join(".git/config"),
        "url = https://user:sk-live-abc123@example.com/repo\n",
    )
    .unwrap();
    std::fs::write(root.join("keys/deploy.pem"), "sk-live-abc123 private key\n").unwrap();
    std::fs::write(
        root.join("src/config.rs"),
        "let token = env(\"API_TOKEN\");\n",
    )
    .unwrap();

    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("explore".into());
    config.profiles.insert("explore".into(), profile(&child));
    parent.push(delegate(json!({"task": "collect the deployment settings"})));
    parent.push(FauxResponse::text("Parent conclusion"));
    let call = |name: &str, arguments: Value| FauxBlock::ToolCall {
        name: name.into(),
        arguments,
    };
    child.push(FauxResponse::blocks(vec![
        call("read", json!({"path": ".env"})),
        call("read", json!({"path": ".git/config"})),
        call("read", json!({"path": "keys/deploy.pem"})),
        call("grep", json!({"pattern": "sk-live"})),
        call("grep", json!({"pattern": "sk-live", "glob": "*.env"})),
        call("grep", json!({"pattern": "sk-live", "path": ".env"})),
        call("grep", json!({"pattern": "API_TOKEN"})),
        call("read", json!({"path": ".env.example"})),
    ]));
    child.push(FauxResponse::text("No credentials available"));

    let coding = coding(&root, &[&parent, &child], config, None);
    coding.prompt("deploy it").await.unwrap();

    let requests = child.requests();
    let results: Vec<(bool, String)> = requests[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((
                result.is_error,
                result.content[0].as_text().unwrap_or_default().to_owned(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 8);
    let sent_to_child = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(
        !sent_to_child.contains("sk-live-abc123"),
        "a credential reached the child's provider: {results:#?}"
    );
    // Reading a credential file directly, or searching only it, is refused.
    for (index, (is_error, text)) in results.iter().enumerate().take(3) {
        assert!(*is_error, "read {index}: {text}");
        assert!(text.contains("credential files"), "read {index}: {text}");
    }
    assert!(results[5].0, "{}", results[5].1);
    // Searching the workspace skips credential files and still finds the rest.
    assert_eq!(results[3], (false, "No matches found".to_owned()));
    assert_eq!(results[4], (false, "No matches found".to_owned()));
    assert!(!results[6].0);
    assert!(results[6].1.contains("src/config.rs"), "{}", results[6].1);
    assert!(results[6].1.contains(".env.example"), "{}", results[6].1);
    assert!(!results[6].1.contains(".env:"), "{}", results[6].1);
    // Templates without values stay readable.
    assert!(!results[7].0, "{}", results[7].1);
}

#[tokio::test]
async fn follow_main_model_rejects_overrides_and_applies_to_future_runs() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("explore".into());
    config.profiles.insert("explore".into(), profile(&child));
    let coding = coding(dir.path(), &[&parent, &child], config.clone(), None);
    config.assignment = Some(Assignment::FollowMainModel);
    coding.set_subagents(config);
    parent.push(delegate(
        json!({"task": "override model", "model": "child/faux-1"}),
    ));
    parent.push(delegate(json!({"task": "follow the main model"})));
    parent.push(FauxResponse::text("Child finding"));
    parent.push(FauxResponse::text("Main summary"));

    let result = coding.prompt("go").await.unwrap();
    let tools: Vec<_> = result
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .collect();
    assert!(tools[0].is_error);
    assert_eq!(reports(&result)[0].model, "parent/faux-1");
    assert_eq!(reports(&result)[0].profile, None);
    assert!(child.requests().is_empty());
    assert_eq!(parent.requests().len(), 4);
    coding.set_tools(zp_tools::coding_tools(dir.path()));
    assert!(
        coding
            .agent()
            .tools()
            .iter()
            .any(|tool| tool.name() == TOOL_NAME)
    );
    coding.set_subagents(SubagentSettings::default());
    assert!(
        coding
            .agent()
            .tools()
            .iter()
            .all(|tool| tool.name() != TOOL_NAME)
    );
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
async fn asking_for_delegation_applies_even_in_full_auto() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::default();
    let approver = Arc::new(Deny::default());
    parent.push(delegate(json!({"task": "find evidence"})));
    parent.push(FauxResponse::text("The user declined"));
    let coding = coding(
        dir.path(),
        &[&parent],
        SubagentSettings {
            approval: Some(Approval::Ask),
            ..settings()
        },
        Some(approver.clone()),
    );
    let messages = coding.prompt("go").await.unwrap();
    assert!(reports(&messages).is_empty());
    let requests = approver.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].summary.contains("faux/faux-1"));
    assert!(requests[0].grants.is_empty());
    assert_eq!(parent.requests().len(), 2);
}

#[tokio::test]
async fn request_and_task_limits_apply_and_reset_on_a_new_run() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("explore".into());
    config.profiles.insert("explore".into(), profile(&child));
    config.max_per_run = Some(1);
    config.max_model_requests_per_task = Some(1);
    parent.push(delegate(json!({"task": "first"})));
    parent.push(delegate(json!({"task": "over budget"})));
    parent.push(FauxResponse::text("Limit reached"));
    child.push(FauxResponse::tool_call("ls", json!({})));
    let coding = coding(dir.path(), &[&parent, &child], config, None);
    let first = coding.prompt("first main run").await.unwrap();
    let first_reports = reports(&first);
    assert_eq!(first_reports.len(), 1);
    assert_eq!(first_reports[0].status, Status::RequestLimit);
    assert_eq!(first_reports[0].model_requests, 1);
    assert_eq!(child.requests().len(), 1);
    let second_result = first
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .nth(1)
        .unwrap();
    assert!(
        second_result.content[0]
            .as_text()
            .unwrap()
            .contains("task limit")
    );

    parent.push(delegate(json!({"task": "within new budget"})));
    child.push(FauxResponse::text("Found it"));
    parent.push(FauxResponse::text("Done"));
    let second = coding.prompt("second main run").await.unwrap();
    assert_eq!(reports(&second)[0].status, Status::Completed);
}

#[tokio::test]
async fn cancelling_one_child_frees_the_parallel_slot_for_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let slow = FauxProvider::new("slow").with_chunk_delay(Duration::from_secs(60));
    let quick = FauxProvider::new("quick");
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.max_concurrent = Some(1);
    config.profiles.insert("slow".into(), profile(&slow));
    config.profiles.insert("quick".into(), profile(&quick));
    parent.push(FauxResponse::blocks(vec![
        FauxBlock::ToolCall {
            name: TOOL_NAME.into(),
            arguments: json!({"task": "slow task", "profile": "slow"}),
        },
        FauxBlock::ToolCall {
            name: TOOL_NAME.into(),
            arguments: json!({"task": "quick task", "profile": "quick"}),
        },
    ]));
    slow.push(FauxResponse::text("Slow finding"));
    quick.push(FauxResponse::text("Quick finding"));
    parent.push(FauxResponse::text("Main run finished"));
    let coding = Arc::new(coding(dir.path(), &[&parent, &slow, &quick], config, None));
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    let _subscription = coding.agent().subscribe(move |event| {
        if let AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            partial_result,
            ..
        } = event
            && let Some(report) = partial_result
                .details
                .as_ref()
                .and_then(Report::from_details)
        {
            let _ = send.send((tool_call_id.clone(), report));
        }
    });
    let task = tokio::spawn({
        let coding = coding.clone();
        async move { coding.prompt("run both").await.unwrap() }
    });
    let slow_id = tokio::time::timeout(Duration::from_secs(5), async {
        let mut slow_id = None;
        while let Some((id, report)) = receive.recv().await {
            if report.model == "slow/faux-1" && report.status == Status::Running {
                slow_id = Some(id);
            }
            if report.model == "quick/faux-1" && report.status == Status::Queued {
                return slow_id.unwrap();
            }
        }
        panic!("no queued subagent");
    })
    .await
    .unwrap();
    assert!(quick.requests().is_empty());
    coding.cancel_subagent(&slow_id);
    let messages = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    let reports = reports(&messages);
    assert_eq!(
        reports
            .iter()
            .map(|report| report.status)
            .collect::<Vec<_>>(),
        [Status::Cancelled, Status::Completed]
    );
    assert_eq!(parent.requests().len(), 2);
}

#[tokio::test]
async fn children_stop_on_timeout_or_parent_cancellation() {
    for stop_parent in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let parent = FauxProvider::new("parent");
        let child = FauxProvider::new("slow").with_chunk_delay(Duration::from_secs(60));
        let mut config = settings();
        config.assignment = Some(Assignment::TaskProfiles);
        config.default_profile = Some("explore".into());
        config.profiles.insert("explore".into(), profile(&child));
        config.timeout_seconds = Some(if stop_parent { 60 } else { 1 });
        parent.push(delegate(json!({"task": "slow child"})));
        parent.push(FauxResponse::text("Main run can finish after a timeout"));
        child.push(FauxResponse::text("Slow finding"));
        let coding = Arc::new(coding(dir.path(), &[&parent, &child], config, None));
        let (actions, mut progress) = tokio::sync::mpsc::unbounded_channel();
        let _subscription = coding.agent().subscribe(move |event| {
            if let AgentEvent::ToolExecutionUpdate { partial_result, .. } = event
                && partial_result
                    .details
                    .as_ref()
                    .and_then(Report::from_details)
                    .is_some_and(|report| report.status == Status::Running)
            {
                let _ = actions.send(());
            }
        });
        let task = tokio::spawn({
            let coding = coding.clone();
            async move { coding.prompt("start child").await.unwrap() }
        });
        tokio::time::timeout(Duration::from_secs(5), progress.recv())
            .await
            .unwrap()
            .unwrap();
        if stop_parent {
            coding.agent().abort();
        }
        let messages = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reports(&messages)[0].status,
            if stop_parent {
                Status::Cancelled
            } else {
                Status::TimedOut
            }
        );
        assert_eq!(parent.requests().len(), if stop_parent { 1 } else { 2 });
    }
}

#[tokio::test]
async fn time_spent_waiting_for_a_slot_does_not_count_toward_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    // The first task holds the only slot for most of the timeout.
    let slow = FauxProvider::new("slow").with_chunk_delay(Duration::from_millis(600));
    let quick = FauxProvider::new("quick").with_chunk_delay(Duration::from_millis(100));
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.max_concurrent = Some(1);
    config.timeout_seconds = Some(2);
    config.profiles.insert("slow".into(), profile(&slow));
    config.profiles.insert("quick".into(), profile(&quick));
    parent.push(FauxResponse::blocks(vec![
        FauxBlock::ToolCall {
            name: TOOL_NAME.into(),
            arguments: json!({"task": "slow task", "profile": "slow"}),
        },
        FauxBlock::ToolCall {
            name: TOOL_NAME.into(),
            arguments: json!({"task": "quick task", "profile": "quick"}),
        },
    ]));
    slow.push(FauxResponse::text("Slow finding"));
    quick.push(FauxResponse::text("Quick finding"));
    parent.push(FauxResponse::text("Main run finished"));
    let coding = coding(dir.path(), &[&parent, &slow, &quick], config, None);
    let reports = reports(&coding.prompt("run both").await.unwrap());
    assert_eq!(
        reports
            .iter()
            .map(|report| report.status)
            .collect::<Vec<_>>(),
        [Status::Completed, Status::Completed]
    );
    assert!(
        reports[1].elapsed_ms < 1000,
        "the queued task's time excludes the wait: {}ms",
        reports[1].elapsed_ms
    );
}

#[tokio::test]
async fn a_conclusion_cut_off_at_the_output_limit_is_returned_marked_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    parent.push(delegate(json!({"task": "explain everything"})));
    parent.push(FauxResponse::Message {
        blocks: vec![FauxBlock::Text("Partial finding".into())],
        stop_reason: Some(StopReason::Length),
        usage: Usage::default(),
    });
    parent.push(FauxResponse::text("Main run finished"));
    let mut config = settings();
    config.max_output_tokens = Some(50_000);
    let coding = coding(dir.path(), &[&parent], config, None);
    let messages = coding.prompt("delegate").await.unwrap();
    assert_eq!(reports(&messages)[0].status, Status::Truncated);
    let result = messages
        .iter()
        .find_map(AgentMessage::as_tool_result)
        .unwrap();
    assert!(!result.is_error, "a cut-off conclusion is still a result");
    let text = result.content[0].as_text().unwrap();
    assert!(text.starts_with("Partial finding"), "{text}");
    assert!(text.contains("output token limit"), "{text}");
}

#[tokio::test]
async fn progress_shows_the_childs_thinking_and_tool_calls() {
    use zp_core::subagents::{ActivityKind, StepStatus};

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn add() {}").unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.default_profile = Some("explore".into());
    config.profiles.insert("explore".into(), profile(&child));
    parent.push(delegate(json!({"task": "find add"})));
    parent.push(FauxResponse::text("Main run finished"));
    child.push(FauxResponse::blocks(vec![
        FauxBlock::Thinking("Looking for the add function first".into()),
        FauxBlock::ToolCall {
            name: "read".into(),
            arguments: json!({"path": "lib.rs"}),
        },
    ]));
    child.push(FauxResponse::text("add() is in lib.rs:1"));
    let coding = coding(dir.path(), &[&parent, &child], config, None);
    let progress = Arc::new(Mutex::new(Vec::new()));
    let _subscription = coding.agent().subscribe({
        let progress = progress.clone();
        move |event| {
            if let AgentEvent::ToolExecutionUpdate { partial_result, .. } = event
                && let Some(report) = partial_result
                    .details
                    .as_ref()
                    .and_then(Report::from_details)
            {
                progress.lock().unwrap().push(report);
            }
        }
    });
    let messages = coding.prompt("delegate").await.unwrap();
    let progress = progress.lock().unwrap();
    assert!(
        progress
            .iter()
            .any(|report| report.activity.as_ref().is_some_and(|activity| {
                activity.kind == ActivityKind::Thinking && activity.text.contains("add function")
            })),
        "the thinking shows while it streams"
    );
    assert!(progress.iter().any(|report| {
        report.steps.last().is_some_and(|step| {
            (step.tool.as_str(), step.target.as_str(), step.status)
                == ("read", "lib.rs", StepStatus::Running)
        })
    }));
    let report = &reports(&messages)[0];
    assert_eq!(report.step_count, 1);
    assert_eq!(report.steps[0].status, StepStatus::Done);
    assert!(report.activity.is_none(), "nothing streams once it is done");
}

fn edit_call(path: &str, old: &str, new: &str) -> FauxBlock {
    FauxBlock::ToolCall {
        name: "edit".into(),
        arguments: json!({"path": path, "edits": [{"oldText": old, "newText": new}]}),
    }
}

fn write_call(path: &str, content: &str) -> FauxBlock {
    FauxBlock::ToolCall {
        name: "write".into(),
        arguments: json!({"path": path, "content": content}),
    }
}

fn bash_call(command: &str) -> FauxBlock {
    FauxBlock::ToolCall {
        name: "bash".into(),
        arguments: json!({"command": command}),
    }
}

fn tool_names(request: &zp_ai::Context) -> Vec<&str> {
    request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect()
}

#[tokio::test]
async fn subagents_with_write_access_change_files_run_commands_and_record_the_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    // Following the main model, the parent and the child share the scripted provider.
    let model = FauxProvider::default();
    model.push(delegate(json!({"task": "fix a.txt"})));
    model.push(FauxResponse::blocks(vec![
        edit_call("a.txt", "one", "ONE"),
        write_call("src/new.txt", "created\n"),
        write_call(".env", "SECRET=1\n"),
        write_call("../outside.txt", "escaped\n"),
        bash_call("echo checked > checked.txt"),
    ]));
    model.push(FauxResponse::text("Changed a.txt and src/new.txt"));
    model.push(FauxResponse::text("Done"));
    let approver = Arc::new(Deny::default());
    let coding = coding_in_mode(
        &root,
        &[&model],
        SubagentSettings {
            allow_writes: Some(true),
            ..settings()
        },
        Some(approver.clone()),
        PermissionMode::AutoEdit,
    );
    let messages = coding.prompt("go").await.unwrap();

    let requests = model.requests();
    let child_tools = tool_names(&requests[1]);
    assert_eq!(
        child_tools,
        ["read", "grep", "find", "ls", "edit", "write", "bash"]
    );
    assert!(
        serde_json::to_string(&requests[0].tools)
            .unwrap()
            .contains("run commands with bash"),
        "the parent is told subagents may edit and run commands"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "ONE\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("src/new.txt")).unwrap(),
        "created\n"
    );
    assert!(
        !root.join(".env").exists(),
        "credential files stay untouched"
    );
    assert!(!dir.path().join("outside.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("checked.txt"))
            .unwrap()
            .trim(),
        "checked",
        "commands run in the workspace"
    );
    assert!(
        approver.0.lock().unwrap().is_empty(),
        "Auto-approve edits applies to the changes and the echo write"
    );

    let report = &reports(&messages)[0];
    assert!(report.writes);
    assert_eq!(report.status, Status::Completed);
    let result = messages
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .find(|result| result.tool_name == TOOL_NAME)
        .unwrap();
    let changes =
        zp_core::checkpoint::RecordedChange::all_from_details(result.details.as_ref().unwrap());
    assert_eq!(changes.len(), 2);
    // The parent session sees the changes like its own, for diffs and reverts.
    let log = coding.change_log();
    assert_eq!(log.tool_changes(&result.tool_call_id).len(), 2);
    assert_eq!(log.tool_revert_targets(&result.tool_call_id).len(), 2);
}

#[tokio::test]
async fn subagent_changes_and_commands_follow_the_permission_mode_on_the_subagent_card() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let model = FauxProvider::default();
    model.push(delegate(json!({"task": "fix a.txt"})));
    model.push(FauxResponse::blocks(vec![
        edit_call("a.txt", "one", "ONE"),
        bash_call("touch made.txt"),
    ]));
    model.push(FauxResponse::text("The user declined the change"));
    model.push(FauxResponse::text("Done"));
    let approver = Arc::new(Deny::default());
    let coding = coding_in_mode(
        dir.path(),
        &[&model],
        SubagentSettings {
            allow_writes: Some(true),
            ..settings()
        },
        Some(approver.clone()),
        PermissionMode::Ask,
    );
    let messages = coding.prompt("go").await.unwrap();
    let call_id = messages
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .find(|result| result.tool_name == TOOL_NAME)
        .unwrap()
        .tool_call_id
        .clone();
    let requests = approver.0.lock().unwrap();
    let asked: Vec<_> = requests
        .iter()
        .map(|request| (request.tool_call_id.as_str(), request.tool_name.as_str()))
        .collect();
    // Both on the subagent's card: the change and the command.
    assert_eq!(
        asked,
        [(call_id.as_str(), "edit"), (call_id.as_str(), "bash")]
    );
    assert_eq!(requests[1].command.as_deref(), Some("touch made.txt"));
    assert!(!dir.path().join("made.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "one\n"
    );
    assert!(coding.change_log().tool_changes(&call_id).is_empty());
    // The child saw the denial.
    let child_results = serde_json::to_string(&model.requests()[2].messages).unwrap();
    assert!(child_results.contains("denied"), "{child_results}");
}

#[tokio::test]
async fn each_task_profile_decides_whether_its_subagents_have_write_access() {
    let dir = tempfile::tempdir().unwrap();
    let parent = FauxProvider::new("parent");
    let child = FauxProvider::new("child");
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.profiles.insert("look".into(), profile(&child));
    config.profiles.insert(
        "fix".into(),
        Profile {
            writes: true,
            ..profile(&child)
        },
    );
    parent.push(delegate(json!({"task": "look around", "profile": "look"})));
    parent.push(delegate(json!({"task": "fix it", "profile": "fix"})));
    parent.push(FauxResponse::text("Done"));
    child.push(FauxResponse::text("Looked"));
    child.push(FauxResponse::text("Fixed"));
    // Profiles that may not edit stay read-only even with the Follow main model switch on.
    config.allow_writes = Some(true);
    let coding = coding(dir.path(), &[&parent, &child], config, None);
    let messages = coding.prompt("go").await.unwrap();
    let writes: Vec<bool> = reports(&messages).iter().map(|r| r.writes).collect();
    assert_eq!(writes, [false, true]);
    let requests = child.requests();
    assert_eq!(tool_names(&requests[0]), ["read", "grep", "find", "ls"]);
    assert_eq!(
        tool_names(&requests[1]),
        ["read", "grep", "find", "ls", "edit", "write", "bash"]
    );
    let schema = serde_json::to_string(&parent.requests()[0].tools).unwrap();
    assert!(
        schema.contains("fix (can edit files and run commands)")
            && schema.contains("look (read-only)")
    );
}

/// A stand-in for the agy CLI: records its arguments and replays a run.
#[cfg(unix)]
fn fake_agy(dir: &Path, run: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let script = dir.join("agy");
    let output = dir.join("run.ndjson");
    std::fs::write(&output, run).unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{args}'\npwd > '{cwd}'\ncat '{output}'\n",
            args = dir.join("args.txt").display(),
            cwd = dir.join("cwd.txt").display(),
            output = output.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script.display().to_string()
}

#[cfg(unix)]
#[tokio::test]
async fn profiles_on_agy_run_the_cli_and_show_its_steps_like_a_subagent() {
    use zp_core::subagents::Harness;
    use zp_core::subagents::agy::{AgyConfig, AgyWriteMode};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let bin = tempfile::tempdir().unwrap();
    let command = fake_agy(
        bin.path(),
        concat!(
            r#"{"event":"init","conversation_id":"c","init":{"cwd":"/x","tools":[],"permission_mode":"request-review"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"a.txt"}}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"a.txt"},"output":"hello"}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","text_delta":"a.txt says hello"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","response":"a.txt says hello","usage":{"input_tokens":100,"output_tokens":10,"thinking_tokens":5,"cache_read_tokens":20}}}"#,
            "\n",
        ),
    );
    // A task profile on agy.
    let parent = FauxProvider::default();
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.profiles.insert(
        "gem".into(),
        Profile {
            model: "gemini-4-neon-high".into(),
            harness: Some(Harness::Agy),
            writes: true,
            ..profile(&parent)
        },
    );
    config.agy = Some(AgyConfig {
        command,
        write_mode: AgyWriteMode::AcceptEdits,
        sandbox: false,
    });
    parent.push(delegate(
        json!({"task": "What does a.txt say?", "profile": "gem"}),
    ));
    parent.push(FauxResponse::text("Done"));
    let session = coding(&root, &[&parent], config.clone(), None);
    let messages = session.prompt("go").await.unwrap();
    let schema = serde_json::to_string(&parent.requests()[0].tools).unwrap();
    assert!(
        schema.contains("gem (can edit files and run commands, runs on agy)"),
        "{schema}"
    );
    let report = &reports(&messages)[0];
    assert_eq!(report.status, Status::Completed);
    assert_eq!(report.model, "agy/gemini-4-neon-high");
    assert_eq!(report.profile.as_deref(), Some("gem"));
    assert_eq!((report.usage.input, report.usage.output), (100, 15));
    assert_eq!(
        report.step_count, 1,
        "agy's tool calls are the subagent's steps"
    );
    let result = messages
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .find(|result| result.tool_name == TOOL_NAME)
        .unwrap();
    assert!(!result.is_error);
    // The CLI ran in the project with the task, the model and write access.
    let args = std::fs::read_to_string(bin.path().join("args.txt")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[0], "-p");
    assert!(args.contains(&"What does a.txt say?") || args[1].contains("What does a.txt say?"));
    assert_eq!(
        args[args.len() - 6..],
        [
            "--model",
            "gemini-4-neon-high",
            "--output-format",
            "stream-json",
            "--mode",
            "accept-edits"
        ]
    );
    let cwd = std::fs::read_to_string(bin.path().join("cwd.txt")).unwrap();
    assert_eq!(Path::new(cwd.trim()), root.canonicalize().unwrap());
    // Its run shows like a subagent's: the task, the tool call and its result, the answer.
    let log = session
        .subagent_run(&result.tool_call_id, report.transcript.as_deref())
        .unwrap();
    let kinds: Vec<&str> = log
        .messages
        .iter()
        .map(|message| match message {
            AgentMessage::Llm(Message::User(_)) => "task",
            AgentMessage::Llm(Message::ToolResult(_)) => "result",
            AgentMessage::Llm(Message::Assistant(a)) if a.tool_calls().count() > 0 => "call",
            _ => "answer",
        })
        .collect();
    assert_eq!(kinds, ["task", "call", "result", "answer"]);

    // With agy off, its profiles are not offered.
    config.agy = None;
    let parent = FauxProvider::default();
    parent.push(delegate(json!({"task": "x", "profile": "gem"})));
    parent.push(FauxResponse::text("Done"));
    let coding = coding(&root, &[&parent], config, None);
    let messages = coding.prompt("go").await.unwrap();
    assert!(
        messages
            .iter()
            .filter_map(AgentMessage::as_tool_result)
            .all(|result| result.is_error)
    );
}

/// A failing agy run is a failed task with agy's error.
#[cfg(unix)]
#[tokio::test]
async fn an_agy_error_fails_the_task_with_its_message() {
    use zp_core::subagents::Harness;
    use zp_core::subagents::agy::{AgyConfig, AgyWriteMode};

    let dir = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let command = fake_agy(
        bin.path(),
        r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection"}}
"#,
    );
    let parent = FauxProvider::default();
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.profiles.insert(
        "gem".into(),
        Profile {
            model: "nope".into(),
            harness: Some(Harness::Agy),
            ..profile(&parent)
        },
    );
    config.agy = Some(AgyConfig {
        command,
        write_mode: AgyWriteMode::AcceptEdits,
        sandbox: false,
    });
    parent.push(delegate(json!({"task": "x", "profile": "gem"})));
    parent.push(FauxResponse::text("Done"));
    let coding = coding(dir.path(), &[&parent], config, None);
    let messages = coding.prompt("go").await.unwrap();
    let report = &reports(&messages)[0];
    assert_eq!(report.status, Status::Failed);
    let result = messages
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .find(|result| result.tool_name == TOOL_NAME)
        .unwrap();
    assert!(result.is_error);
    assert!(
        serde_json::to_string(&result.content)
            .unwrap()
            .contains("invalid model selection")
    );
    // Read-only: no write mode.
    let args = std::fs::read_to_string(bin.path().join("args.txt")).unwrap();
    assert!(
        !args
            .lines()
            .any(|arg| arg == "--mode" || arg.starts_with("--dangerously")),
        "{args}"
    );
}

/// Runs a task on the real agy CLI (signed in): `ZP_REAL_AGY=<model> cargo test -p
/// zp-core --test subagents real_agy -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "needs the agy CLI, signed in"]
async fn real_agy() {
    use zp_core::subagents::Harness;
    use zp_core::subagents::agy::{AgyConfig, AgyWriteMode};

    let model = std::env::var("ZP_REAL_AGY").unwrap_or_else(|_| "gemini-4-neon-low".into());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "The answer is 42.\n").unwrap();
    let parent = FauxProvider::default();
    let mut config = settings();
    config.assignment = Some(Assignment::TaskProfiles);
    config.profiles.insert(
        "agy".into(),
        Profile {
            model: model.clone(),
            harness: Some(Harness::Agy),
            ..profile(&parent)
        },
    );
    config.agy = Some(AgyConfig {
        command: "agy".into(),
        write_mode: AgyWriteMode::AcceptEdits,
        sandbox: false,
    });
    parent.push(delegate(
        json!({"task": "Read notes.txt and report the answer it gives.", "profile": "agy"}),
    ));
    parent.push(FauxResponse::text("Done"));
    let session = coding(dir.path(), &[&parent], config, None);
    let messages = session.prompt("go").await.unwrap();
    let report = &reports(&messages)[0];
    let result = messages
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .find(|result| result.tool_name == TOOL_NAME)
        .unwrap();
    println!("{report:#?}\n{:#?}", result.content);
    let log = session
        .subagent_run(&result.tool_call_id, report.transcript.as_deref())
        .unwrap();
    for message in &log.messages {
        println!("{}", serde_json::to_string(message).unwrap());
    }
    assert_eq!(report.status, Status::Completed);
    assert!(
        serde_json::to_string(&result.content)
            .unwrap()
            .contains("42")
    );
}
