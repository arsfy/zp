//! Tool cards in the app: file previews, question cards, answers sent back to the
//! agent, and the task list above the composer.

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use serde_json::json;
use zp_ai::{FauxBlock, FauxProvider, FauxResponse, UserContent};
use zp_core::permissions::PermissionMode;

use crate::conversation::ConversationView;
use crate::conversation::transcript::ToolStatus;
use crate::project::ProjectWindow;
use crate::store::AppStore;
use crate::tests::project_dir;
use crate::tests_conversation::{
    active, idle, open, send, set_permission_mode, setup_models, tab_count, wait_until,
};

/// Text of the agent's tool results, in order.
fn tool_results(conversation: &Entity<ConversationView>, cx: &mut TestAppContext) -> Vec<String> {
    conversation.read_with(cx, |view, _| {
        view.agent_messages()
            .iter()
            .filter_map(zp_agent::AgentMessage::as_tool_result)
            .map(|result| {
                result
                    .content
                    .iter()
                    .filter_map(UserContent::as_text)
                    .collect()
            })
            .collect()
    })
}

/// Waits for an `ask` card and returns its call id.
fn wait_for_questions(conversation: &Entity<ConversationView>, cx: &mut TestAppContext) -> String {
    wait_until(cx, |cx| {
        conversation.read_with(cx, |view, _| !view.pending_questions().is_empty())
    });
    conversation.read_with(cx, |view, _| view.pending_questions()[0].0.clone())
}

fn click(window: WindowHandle<ProjectWindow>, selector: &'static str, cx: &mut TestAppContext) {
    wait_until(cx, |cx| {
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds(selector)
            .is_some()
    });
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let bounds = visual.debug_bounds(selector).unwrap();
    visual.simulate_click(bounds.center(), Modifiers::none());
}

fn request_prompts(faux: &FauxProvider) -> Vec<String> {
    faux.requests()
        .iter()
        .filter_map(|request| {
            request
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    zp_ai::Message::User(user) => Some(
                        user.content
                            .iter()
                            .filter_map(UserContent::as_text)
                            .collect(),
                    ),
                    _ => None,
                })
        })
        .collect()
}

#[gpui::test]
fn plan_mode_reviews_markdown_before_implementation(cx: &mut TestAppContext) {
    const PLAN: &str = "# Improve the parser\n\n1. Update the parser.\n2. Run its tests.";
    let faux = FauxProvider::default();
    let data = setup_models(cx, &[&faux], false);
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    let submit_plan = || FauxResponse::tool_call("submit_plan", json!({"markdown": PLAN}));
    let model_tools =
        |cx: &mut TestAppContext| conversation.read_with(cx, |view, _| view.tool_names());

    send(window, "/plan", cx);
    assert!(model_tools(cx).iter().any(|name| name == "submit_plan"));
    assert!(faux.requests().is_empty());
    click(window, "close-plan", cx);
    assert!(model_tools(cx).iter().any(|name| name == "write"));

    // Even with Full Auto permissions, a planning run cannot write to the workspace.
    faux.push(FauxResponse::tool_call(
        "write",
        json!({"path": "unexpected.txt", "content": "unexpected"}),
    ));
    faux.push(submit_plan());
    send(window, "/plan Investigate the parser", cx);
    wait_until(cx, |cx| {
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("plan-review")
            .is_some()
    });
    assert!(!project.join("unexpected.txt").exists());
    assert_eq!(
        tool_results(&conversation, cx),
        ["Tool write not found", PLAN]
    );
    let requests = faux.requests();
    assert_eq!(requests.len(), 2);
    let (_, plan_prompt) = requests[0]
        .system_prompt
        .as_deref()
        .unwrap()
        .rsplit_once("\n\n<plan_mode>\n")
        .expect("the system prompt includes Plan mode instructions");
    assert_eq!(
        plan_prompt,
        concat!(
            "The user enabled Plan mode. Investigate and design the requested change without implementing it. ",
            "Use the read-only tools to inspect relevant files, and use ask to resolve decisions that materially change the plan. ",
            "Use the user's language. When the plan is ready, call submit_plan by itself with the full Markdown document. ",
            "Include the goal, the proposed steps and affected areas, and how to verify the result. ",
            "Include any decisions or assumptions the implementer needs, so the plan can be executed in a fresh session. ",
            "The app will ask the user what to do next.\n</plan_mode>",
        )
    );
    assert_eq!(
        requests[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["read", "grep", "find", "ls", "ask", "submit_plan"]
    );
    let files: Vec<_> = std::fs::read_dir(data.path().join("plans"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].extension().unwrap(), "md");
    assert_eq!(
        std::fs::read_to_string(&files[0]).unwrap(),
        format!("{PLAN}\n")
    );

    // Normal sends wait for a decision and leave the draft intact.
    send(window, "draft for later", cx);
    assert_eq!(faux.requests().len(), 2);
    faux.push(FauxResponse::text("Implemented"));
    click(window, "execute-plan", cx);
    wait_until(cx, |cx| {
        faux.requests().len() == 3 && !conversation.read_with(cx, |view, _| view.is_running())
    });
    assert_eq!(tab_count(window, cx), 1);
    assert_eq!(
        conversation.read_with(cx, |view, cx| view.draft(cx)),
        "draft for later"
    );
    assert!(model_tools(cx).iter().any(|name| name == "write"));
    let requests = faux.requests();
    let implementation = &requests[2];
    let prompts: Vec<String> = implementation
        .messages
        .iter()
        .filter_map(|message| match message {
            zp_ai::Message::User(user) => Some(
                user.content
                    .iter()
                    .filter_map(UserContent::as_text)
                    .collect(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(prompts[0], "Investigate the parser");
    assert!(
        prompts[1].contains(zp_core::context_updates::PLAN_MODE_DISABLED_NOTICE),
        "exiting plan mode after turn 1 emits an incremental context update: {prompts:?}"
    );
    assert!(prompts[2].ends_with(PLAN));
    assert_eq!(
        implementation.system_prompt, requests[0].system_prompt,
        "system_prompt prefix stays frozen after turn 1 for prompt cache stability"
    );

    faux.push(submit_plan());
    send(window, "/plan Revisit the parser", cx);
    click(window, "cancel-plan", cx);
    cx.run_until_parked();
    assert_eq!(faux.requests().len(), 4);
    assert!(model_tools(cx).iter().any(|name| name == "write"));

    faux.push(submit_plan());
    faux.push(FauxResponse::text("Implemented in a fresh conversation"));
    send(window, "/plan Make a fresh plan", cx);
    click(window, "execute-plan-fresh", cx);
    let fresh = active(window, cx);
    assert_ne!(fresh, conversation);
    idle(&fresh, 2, cx);
    assert_eq!(tab_count(window, cx), 2);
    let requests = faux.requests();
    let implementation = &requests[5];
    let [zp_ai::Message::User(user)] = implementation.messages.as_slice() else {
        panic!("expected the approved plan to be the entire conversation");
    };
    assert!(
        user.content
            .iter()
            .filter_map(UserContent::as_text)
            .collect::<String>()
            .ends_with(PLAN)
    );
    assert!(implementation.tools.iter().any(|tool| tool.name == "write"));
}

#[gpui::test]
fn queued_messages_can_be_edited_and_withdrawn_before_delivery(cx: &mut TestAppContext) {
    let faux = FauxProvider::default();
    faux.push(FauxResponse::tool_call(
        "ask",
        json!({"questions": [
            {"question": "Continue?", "options": [{"label": "Yes"}]}
        ]}),
    ));
    faux.push(FauxResponse::text("First reply complete."));
    faux.push(FauxResponse::text("Edited prompt received."));
    let _data = setup_models(cx, &[&faux], false);
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "first", cx);
    wait_for_questions(&conversation, cx);

    let long_prompt = format!("edit this\n{}", "another word ".repeat(80).trim_end());
    for text in [long_prompt.as_str(), "take this back"] {
        conversation.update(cx, |view, cx| view.set_draft(text, cx));
        click(window, "send-message", cx);
    }
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let long_preview = visual.debug_bounds("queue-preview-0").unwrap();
    let short_preview = visual.debug_bounds("queue-preview-1").unwrap();
    assert_eq!(long_preview.size.height, short_preview.size.height);

    conversation.update(cx, |view, cx| view.set_draft("current draft", cx));
    click(window, "queue-edit-1", cx);
    cx.simulate_input(window.into(), " after editing");
    click(window, "queue-withdraw-1", cx);
    assert_eq!(
        conversation.read_with(cx, |view, cx| view.draft(cx)),
        "current draft\n\ntake this back after editing"
    );

    click(window, "queue-edit-0", cx);
    cx.simulate_input(window.into(), " before sending");
    click(window, "question-option-0-0", cx);
    wait_until(cx, |cx| {
        !conversation.read_with(cx, |view, _| view.is_running()) && faux.requests().len() == 2
    });
    assert_eq!(request_prompts(&faux), ["first", "first"]);

    click(window, "queue-save-edit", cx);
    wait_until(cx, |cx| {
        !conversation.read_with(cx, |view, _| view.is_running()) && faux.requests().len() == 3
    });
    assert_eq!(
        request_prompts(&faux),
        ["first", "first", &format!("{long_prompt} before sending")]
    );
    assert_eq!(
        conversation.read_with(cx, |view, cx| view.draft(cx)),
        "current draft\n\ntake this back after editing"
    );
    assert!(
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("queued-prompts")
            .is_none()
    );
}

#[gpui::test]
fn interrupt_and_send_prioritizes_the_selected_queued_message(cx: &mut TestAppContext) {
    let faux = FauxProvider::default();
    faux.push(FauxResponse::blocks(vec![FauxBlock::WaitForCancellation]));
    faux.push(FauxResponse::text("Urgent reply."));
    faux.push(FauxResponse::text("Earlier reply."));
    let _data = setup_models(cx, &[&faux], false);
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "interrupt this", cx);
    wait_until(cx, |_| faux.requests().len() == 1);
    send(window, "earlier", cx);
    send(window, "urgent", cx);

    click(window, "queue-send-now-1", cx);
    wait_until(cx, |cx| {
        !conversation.read_with(cx, |view, _| view.is_running()) && faux.requests().len() == 3
    });
    assert_eq!(
        request_prompts(&faux),
        ["interrupt this", "urgent", "earlier"]
    );
    assert!(
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("queued-prompts")
            .is_none()
    );
}

#[gpui::test]
fn file_tools_show_read_code_and_edit_content_while_it_streams(cx: &mut TestAppContext) {
    let faux = FauxProvider::default().with_chunk_delay(std::time::Duration::from_millis(200));
    let before = "fn version() -> u32 { 1 }\n";
    let after = "fn version() -> u32 { 2 }\n";
    faux.push(FauxResponse::tool_call("read", json!({"path": "demo.rs"})));
    faux.push(FauxResponse::tool_call(
        "edit",
        json!({"path": "demo.rs", "edits": [{"oldText": before, "newText": after}]}),
    ));
    faux.push(FauxResponse::text("Updated the file."));
    let _data = setup_models(cx, &[&faux], false);
    let (_dir, project) = project_dir();
    let file = project.join("demo.rs");
    std::fs::write(&file, before).unwrap();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "Read the source and bump the version", cx);

    wait_until(cx, |cx| {
        conversation.read_with(cx, |view, _| {
            view.transcript()
                .tool("faux_call_0")
                .is_some_and(|tool| tool.status == ToolStatus::Done)
        })
    });
    conversation.update(cx, |view, cx| view.toggle_tool("faux_call_0", 1, false, cx));
    wait_until(cx, |cx| {
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("tool-read-output")
            .is_some()
    });
    wait_until(cx, |cx| {
        conversation.read_with(cx, |view, _| view.transcript().is_streaming(2))
            && VisualTestContext::from_window(window.into(), cx)
                .debug_bounds("tool-live-file-content")
                .is_some()
    });
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    idle(&conversation, 4, cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), after);
}

#[gpui::test]
fn todo_and_ask_run_without_approval_and_answers_reach_the_agent(cx: &mut TestAppContext) {
    let faux = FauxProvider::default();
    faux.push(FauxResponse::tool_call(
        "todo",
        json!({"todos": [
            {"content": "Pick a style", "status": "in_progress"},
            {"content": "Format the code", "status": "pending"}
        ]}),
    ));
    faux.push(FauxResponse::tool_call(
        "ask",
        json!({"questions": [
            {"question": "Which indent?", "options": [{"label": "Spaces"}, {"label": "Tabs", "description": "One per level"}]},
            {"question": "Anything else?"}
        ]}),
    ));
    faux.push(FauxResponse::text("Formatting with tabs."));
    let data = setup_models(cx, &[&faux], false);
    // Even the strictest mode does not ask about these tools.
    set_permission_mode(&data, PermissionMode::Ask);
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "format it", cx);

    let call = wait_for_questions(&conversation, cx);
    // Questions arrive on their own channel, the todo call's result with the batched agent
    // events, which can lag behind on a busy machine.
    wait_until(cx, |cx| {
        conversation.read_with(cx, |view, _| view.current_todos().is_some())
    });
    conversation.read_with(cx, |view, _| {
        assert_eq!(view.pending_approvals().count(), 0);
        assert!(view.needs_attention());
        let questions = &view.pending_questions()[0].1;
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].options[1].description, "One per level");
        // The task list is shown while the agent works.
        let (_, todos) = view.current_todos().unwrap();
        assert_eq!((todos.completed(), todos.todos.len()), (0, 2));
        assert_eq!(todos.current().unwrap().content, "Pick a style");
    });
    assert!(
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("todo-panel")
            .is_some()
    );

    // With two questions, picking an option does not send yet.
    click(window, "question-option-0-1", cx);
    assert_eq!(
        conversation.read_with(cx, |view, _| view.pending_questions().len()),
        1
    );
    let text = conversation
        .read_with(cx, |view, _| view.question_input(&call, 1))
        .unwrap();
    text.update(cx, |input, cx| input.emplace("Keep line endings", cx));
    click(window, "question-submit", cx);
    idle(&conversation, 4, cx);

    let results = tool_results(&conversation, cx);
    assert!(results[0].starts_with("Task list updated (0/2 done):\n[>] Pick a style"));
    assert_eq!(
        results[1],
        "Q: Which indent?\nA: Tabs\n\nQ: Anything else?\nA: Keep line endings"
    );
    assert!(!conversation.read_with(cx, |view, _| view.needs_attention()));
}

#[gpui::test]
fn completed_tasks_stay_hidden_after_restart_and_new_tasks_reappear(cx: &mut TestAppContext) {
    let faux = FauxProvider::default();
    faux.push(FauxResponse::tool_call(
        "todo",
        json!({"todos": [{"content": "Finish the first task", "status": "completed"}]}),
    ));
    faux.push(FauxResponse::text("Done"));
    faux.push(FauxResponse::text("Still done"));
    faux.push(FauxResponse::tool_call(
        "todo",
        json!({"todos": [{"content": "Start the next task", "status": "in_progress"}]}),
    ));
    faux.push(FauxResponse::text("Started"));
    let data = setup_models(cx, &[&faux], false);
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    let visible = |window: WindowHandle<ProjectWindow>, selector, cx: &mut TestAppContext| {
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds(selector)
            .is_some()
    };

    send(window, "Finish the first task", cx);
    idle(&conversation, 3, cx);
    assert!(visible(window, "todo-panel", cx));
    click(window, "hide-completed-tasks", cx);
    cx.run_until_parked();
    assert!(!visible(window, "todo-panel", cx));

    let session = conversation
        .read_with(cx, |view, _| view.session_file())
        .unwrap();
    cx.update(AppStore::flush);
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    cx.update(|cx| AppStore::init(Some(zp_core::paths::state_file(data.path())), cx));

    let window = open(cx, &project);
    let conversation = active(window, cx);
    conversation.read_with(cx, |view, _| {
        assert_eq!(view.session_file().as_deref(), Some(session.as_path()));
        assert!(view.current_todos().is_none());
    });
    assert!(!visible(window, "todo-panel", cx));

    send(window, "Confirm the first task is done", cx);
    idle(&conversation, 5, cx);
    assert!(!visible(window, "todo-panel", cx));

    send(window, "Start the next task", cx);
    idle(&conversation, 8, cx);
    assert!(visible(window, "todo-panel", cx));
    assert!(!visible(window, "hide-completed-tasks", cx));
}

#[gpui::test]
fn single_choice_answers_on_click_and_skip_dismisses(cx: &mut TestAppContext) {
    let faux = FauxProvider::default();
    let question = json!({"questions": [
        {"question": "Ship it?", "options": [{"label": "Yes"}, {"label": "No"}]}
    ]});
    faux.push(FauxResponse::tool_call("ask", question.clone()));
    faux.push(FauxResponse::tool_call("ask", question));
    faux.push(FauxResponse::text("ok"));
    setup_models(cx, &[&faux], false);
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "release", cx);

    wait_for_questions(&conversation, cx);
    click(window, "question-option-0-0", cx);
    wait_for_questions(&conversation, cx);
    click(window, "question-dismiss", cx);
    idle(&conversation, 4, cx);

    let results = tool_results(&conversation, cx);
    assert_eq!(results[0], "Q: Ship it?\nA: Yes");
    assert!(results[1].starts_with("The user dismissed the questions"));
}

#[gpui::test]
fn a_subagent_card_stays_open_while_it_runs_and_a_cancelled_one_does_not_count_as_failed(
    cx: &mut TestAppContext,
) {
    use zp_core::subagents::{Approval, Report, Status, SubagentSettings};

    let faux = FauxProvider::default();
    faux.push(FauxResponse::tool_call(
        "subagent",
        json!({"task": "Find where add() is tested"}),
    ));
    faux.push(FauxResponse::blocks(vec![
        FauxBlock::Text("Looking for tests of add()".into()),
        FauxBlock::WaitForCancellation,
    ]));
    faux.push(FauxResponse::text("Done"));
    let _data = setup_models(cx, &[&faux], false);
    cx.update(|cx| {
        crate::store::AppSettings::update(cx, |settings| {
            settings.subagents = Some(SubagentSettings {
                enabled: Some(true),
                approval: Some(Approval::Allowlisted),
                ..SubagentSettings::default()
            });
        })
        .unwrap()
    });
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "Delegate it", cx);
    let report = |cx: &mut TestAppContext| {
        conversation.read_with(cx, |view, _| {
            let call = view.transcript().assistant(1)?.tool_calls().next()?.clone();
            let details = view.transcript().tool(&call.id)?.details.clone()?;
            Some((call, Report::from_details(&details)?))
        })
    };
    wait_until(cx, |cx| {
        report(cx).is_some_and(|(_, report)| report.status == Status::Running)
    });
    let (call, _) = report(cx).unwrap();
    assert!(
        conversation.update(cx, |view, cx| view.tool_is_expanded(1, &call, false, cx)),
        "open while running, though other tools are collapsed"
    );
    // What the child is writing shows in the card as it streams.
    wait_until(cx, |cx| {
        report(cx).is_some_and(|(_, report)| report.activity.is_some())
            && VisualTestContext::from_window(window.into(), cx)
                .debug_bounds("subagent-activity")
                .is_some()
    });

    click(window, "subagent-cancel", cx);
    idle(&conversation, 3, cx);
    assert_eq!(report(cx).unwrap().1.status, Status::Cancelled);
    cx.executor()
        .advance_clock(crate::conversation::MIN_EXPANDED);
    assert!(
        !conversation.update(cx, |view, cx| view.tool_is_expanded(1, &call, false, cx)),
        "a cancelled task is not opened like a failure"
    );
}

#[gpui::test]
fn persistent_subagent_card_keeps_streaming_after_parent_returns(cx: &mut TestAppContext) {
    use zp_core::subagents::{Assignment, Profile, SubagentSettings};

    let parent = FauxProvider::default();
    let child = FauxProvider::new("child");
    parent.push(FauxResponse::tool_call(
        "spawn_agent",
        json!({"task": "Investigate"}),
    ));
    parent.push(FauxResponse::text("Started"));
    child.push(FauxResponse::blocks(vec![
        FauxBlock::Text("Investigating the project".into()),
        FauxBlock::WaitForCancellation,
    ]));
    let _data = setup_models(cx, &[&parent, &child], false);
    cx.update(|cx| {
        crate::store::AppSettings::update(cx, |settings| {
            let mut config = SubagentSettings {
                enabled: Some(true),
                assignment: Some(Assignment::TaskProfiles),
                default_profile: Some("worker".into()),
                ..SubagentSettings::default()
            };
            config.profiles.insert(
                "worker".into(),
                Profile {
                    model: child.model().qualified_id(),
                    description: String::new(),
                    thinking: zp_ai::ThinkingLevel::Low,
                    writes: false,
                    harness: None,
                },
            );
            settings.subagents = Some(config);
        })
        .unwrap();
    });
    let (_dir, project) = project_dir();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "Delegate it", cx);
    idle(&conversation, 3, cx);
    let visible = |selector: &'static str, cx: &mut TestAppContext| {
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds(selector)
            .is_some()
    };
    assert!(visible("subagents-group", cx));
    wait_until(cx, |cx| visible("subagent-activity", cx));
    click(window, "subagent-card-0", cx);
    cx.run_until_parked();
    assert!(visible("subagent-run-task", cx));
    let call = conversation.read_with(cx, |view, _| view.subagent_panel().0[0].clone());
    assert!(conversation.read_with(cx, |view, _| {
        view.subagent_run_log(&call).unwrap().streaming.is_some()
    }));
    click(window, "subagent-cancel", cx);
    wait_until(cx, |cx| !visible("subagent-cancel", cx));
    assert!(conversation.read_with(cx, |view, _| {
        view.subagent_run_log(&call).unwrap().streaming.is_none()
    }));
}

#[gpui::test]
fn temporary_files_a_run_created_can_be_measured_and_deleted(cx: &mut TestAppContext) {
    let (_dir, project) = project_dir();
    // A temporary directory other than the one holding the test project.
    let Some(root) = zp_core::temp::scratch_roots(&project).into_iter().next() else {
        return;
    };
    let name = format!(
        "zp-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let made = root.path.join(&name);
    let faux = FauxProvider::default();
    faux.push(FauxResponse::tool_call(
        "bash",
        json!({"command": format!("mkdir -p '{0}' && printf hello > '{0}/out.txt'", made.display())}),
    ));
    faux.push(FauxResponse::text("Done"));
    let _data = setup_models(cx, &[&faux], false);
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "Use a scratch directory", cx);
    idle(&conversation, 3, cx);
    cx.run_until_parked();

    assert_eq!(
        conversation.read_with(cx, |view, _| view.temp_paths(2)),
        Some(vec![made.clone()]),
        "listed under the run's last row"
    );
    assert!(
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("temp-files")
            .is_some()
    );
    click(window, "temp-files-size", cx);
    wait_until(cx, |cx| {
        conversation.read_with(cx, |view, _| view.temp_size(2)) == Some(5)
    });
    click(window, "temp-files-clean", cx);
    wait_until(cx, |_| !made.exists());
    assert!(root.path.exists(), "only what the run created");
}

#[gpui::test]
fn a_subagent_with_write_access_asks_on_its_card_and_its_changes_are_diffed_and_reverted(
    cx: &mut TestAppContext,
) {
    use zp_core::subagents::{Report, SubagentSettings};

    let faux = FauxProvider::default();
    // Following the main model, the parent and the child share the scripted provider.
    faux.push(FauxResponse::tool_call(
        "subagent",
        json!({"task": "Fix the files"}),
    ));
    faux.push(FauxResponse::blocks(vec![
        FauxBlock::ToolCall {
            name: "edit".into(),
            arguments: json!({"path": "a.txt", "edits": [{"oldText": "one", "newText": "ONE"}]}),
        },
        FauxBlock::ToolCall {
            name: "write".into(),
            arguments: json!({"path": "b.txt", "content": "new\n"}),
        },
        FauxBlock::ToolCall {
            name: "bash".into(),
            arguments: json!({"command": "touch made.txt"}),
        },
    ]));
    faux.push(FauxResponse::text("Changed a.txt and b.txt"));
    faux.push(FauxResponse::text("Done"));
    let data = setup_models(cx, &[&faux], false);
    set_permission_mode(&data, PermissionMode::Ask);
    cx.update(|cx| {
        crate::store::AppSettings::update(cx, |settings| {
            settings.subagents = Some(SubagentSettings {
                enabled: Some(true),
                allow_writes: Some(true),
                ..SubagentSettings::default()
            });
        })
        .unwrap()
    });
    let (_dir, project) = project_dir();
    std::fs::write(project.join("a.txt"), "one\n").unwrap();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "Delegate the fix", cx);

    // The child's first change waits for the user on the subagent's card.
    wait_until(cx, |cx| {
        conversation.read_with(cx, |view, _| {
            view.pending_approvals().next().is_some() && view.transcript().assistant(1).is_some()
        })
    });
    let call_id = conversation.read_with(cx, |view, _| {
        view.transcript()
            .assistant(1)
            .unwrap()
            .tool_calls()
            .next()
            .unwrap()
            .id
            .clone()
    });
    let request = conversation.read_with(cx, |view, _| view.pending_approvals().next().cloned());
    let request = request.unwrap();
    assert_eq!(request.tool_call_id, call_id);
    assert_eq!(request.tool_name, "edit");
    // Approving file changes for the session lets the second one through; the command
    // still asks, also on the subagent's card.
    click(window, "approval-approve-session", cx);
    wait_until(cx, |cx| {
        conversation.read_with(cx, |view, _| {
            view.pending_approvals()
                .next()
                .is_some_and(|request| request.tool_name == "bash")
        })
    });
    let request = conversation.read_with(cx, |view, _| view.pending_approvals().next().cloned());
    assert_eq!(request.unwrap().tool_call_id, call_id);
    assert!(std::fs::read_to_string(project.join("b.txt")).is_ok());
    click(window, "approval-approve", cx);
    idle(&conversation, 3, cx);
    assert!(project.join("made.txt").exists());
    assert_eq!(
        std::fs::read_to_string(project.join("a.txt")).unwrap(),
        "ONE\n"
    );
    assert_eq!(
        std::fs::read_to_string(project.join("b.txt")).unwrap(),
        "new\n"
    );
    let report = conversation.read_with(cx, |view, _| {
        Report::from_details(view.transcript().tool(&call_id)?.details.as_ref()?)
    });
    assert!(report.unwrap().writes);

    // Its card opens the run in the side panel, which lists the changed files; each
    // opens the diff view.
    click(window, "subagent-card-0", cx);
    cx.run_until_parked();
    assert_eq!(
        conversation.read_with(cx, |view, _| view.subagent_panel()),
        (vec![call_id.clone()], 0)
    );
    click(window, "subagent-file-1", cx);
    cx.run_until_parked();
    let diff = window
        .update(cx, |view, _, _| view.diff_view())
        .unwrap()
        .expect("the diff view opens");
    diff.read_with(cx, |diff, _| {
        assert_eq!(diff.item().unwrap().display, "b.txt");
        assert_eq!(diff.item().unwrap().after.as_deref(), Some("new\n"));
    });
    cx.dispatch_action(window.into(), crate::actions::CloseDiff);
    cx.run_until_parked();

    // The turn's changes include the subagent's, and reverting its card undoes both.
    assert_eq!(
        conversation.read_with(cx, |view, _| view
            .change_log()
            .files(zp_core::changes::Scope::Session)
            .len()),
        2
    );
    click(window, "tool-revert", cx);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt(), "reverting asks first");
    cx.simulate_prompt_answer("Revert");
    wait_until(cx, |_| !project.join("b.txt").exists());
    assert_eq!(
        std::fs::read_to_string(project.join("a.txt")).unwrap(),
        "one\n"
    );
    assert!(conversation.read_with(cx, |view, _| view.change_log().tool_reverted(&call_id)));
}

#[gpui::test]
fn parallel_subagents_show_as_cards_and_open_their_runs_in_side_tabs(cx: &mut TestAppContext) {
    use zp_core::subagents::{Assignment, Profile, SubagentSettings};

    let faux = FauxProvider::default();
    // Each profile on its own provider, so the parallel children's scripts do not mix.
    let one = FauxProvider::new("one");
    let two = FauxProvider::new("two");
    faux.push(FauxResponse::blocks(vec![
        FauxBlock::ToolCall {
            name: "subagent".into(),
            arguments: json!({"task": "Look at a.txt", "profile": "first"}),
        },
        FauxBlock::ToolCall {
            name: "subagent".into(),
            arguments: json!({"task": "Look at the rest", "profile": "second"}),
        },
    ]));
    faux.push(FauxResponse::text("Both done"));
    one.push(FauxResponse::blocks(vec![
        FauxBlock::Thinking("Read the file first".into()),
        FauxBlock::ToolCall {
            name: "read".into(),
            arguments: json!({"path": "a.txt"}),
        },
    ]));
    one.push(FauxResponse::text("a.txt says hello"));
    two.push(FauxResponse::text("Nothing else here"));
    let _data = setup_models(cx, &[&faux, &one, &two], false);
    cx.update(|cx| {
        crate::store::AppSettings::update(cx, |settings| {
            let profile = |provider: &FauxProvider| Profile {
                model: provider.model().qualified_id(),
                description: String::new(),
                thinking: zp_ai::ThinkingLevel::Low,
                writes: false,
                harness: None,
            };
            let mut subagents = SubagentSettings {
                enabled: Some(true),
                assignment: Some(Assignment::TaskProfiles),
                default_profile: Some("first".into()),
                ..SubagentSettings::default()
            };
            subagents.profiles.insert("first".into(), profile(&one));
            subagents.profiles.insert("second".into(), profile(&two));
            settings.subagents = Some(subagents);
        })
        .unwrap()
    });
    let (_dir, project) = project_dir();
    std::fs::write(project.join("a.txt"), "hello\n").unwrap();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    send(window, "Look around in parallel", cx);
    idle(&conversation, 3, cx);
    let calls: Vec<String> = conversation.read_with(cx, |view, _| {
        view.transcript()
            .assistant(1)
            .unwrap()
            .tool_calls()
            .map(|call| call.id.clone())
            .collect()
    });
    let visible = |selector: &'static str, cx: &mut TestAppContext| {
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds(selector)
            .is_some()
    };
    // One frame with a card per subagent, side by side.
    assert!(visible("subagents-group", cx));
    let bounds = |selector: &'static str, cx: &mut TestAppContext| {
        VisualTestContext::from_window(window.into(), cx)
            .debug_bounds(selector)
            .unwrap()
    };
    let (first, second) = (bounds("subagent-card-0", cx), bounds("subagent-card-1", cx));
    assert_eq!(first.top(), second.top(), "in one row");
    assert!(first.right() <= second.left());
    assert!(!visible("subagent-panel", cx));

    // A card opens its run in a side tab, like the main transcript.
    click(window, "subagent-card-1", cx);
    cx.run_until_parked();
    assert_eq!(
        conversation.read_with(cx, |view, _| view.subagent_panel()),
        (vec![calls[1].clone()], 0)
    );
    assert!(visible("subagent-panel", cx) && visible("subagent-run-task", cx));
    let log = conversation.read_with(cx, |view, _| view.subagent_run_log(&calls[1]));
    let log = log.unwrap();
    assert!(log.done);
    assert_eq!(
        log.messages.last().unwrap().as_assistant().unwrap().text(),
        "Nothing else here"
    );

    // The other card adds a tab; its run shows the thinking and the tool call.
    click(window, "subagent-card-0", cx);
    cx.run_until_parked();
    assert_eq!(
        conversation.read_with(cx, |view, _| view.subagent_panel()),
        (vec![calls[1].clone(), calls[0].clone()], 1)
    );
    assert!(visible("subagent-run-tool", cx));
    let log = conversation.read_with(cx, |view, _| view.subagent_run_log(&calls[0]));
    let read_result = log
        .unwrap()
        .messages
        .iter()
        .filter_map(zp_agent::AgentMessage::as_tool_result)
        .map(|result| result.tool_name.clone())
        .collect::<Vec<_>>();
    assert_eq!(read_result, ["read"]);

    // Tabs switch and close; closing the last closes the panel.
    click(window, "subagent-tab-0", cx);
    cx.run_until_parked();
    assert_eq!(
        conversation.read_with(cx, |view, _| view.subagent_panel().1),
        0
    );
    click(window, "subagent-tab-close-0", cx);
    cx.run_until_parked();
    assert_eq!(
        conversation.read_with(cx, |view, _| view.subagent_panel()),
        (vec![calls[0].clone()], 0)
    );
    click(window, "subagent-panel-close", cx);
    cx.run_until_parked();
    assert!(!visible("subagent-panel", cx));

    // A reopened session shows the stored runs.
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    let window = open(cx, &project);
    let conversation = active(window, cx);
    let log = conversation.read_with(cx, |view, _| view.subagent_run_log(&calls[0]));
    assert_eq!(
        log.unwrap()
            .messages
            .last()
            .unwrap()
            .as_assistant()
            .unwrap()
            .text(),
        "a.txt says hello"
    );
}
