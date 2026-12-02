//! Subagents that run on the agy CLI (another agent harness) instead of ZP's own child
//! agent: `agy -p "<task>" --model <id> --output-format stream-json`, its NDJSON steps
//! turned into the same events as a ZP subagent so the card and run panel show them.
//!
//! agy applies its own permissions to its tools (ZP's permission mode does not see
//! them): read-only tasks run in agy's headless default, where file writes and commands
//! it does not approve itself are denied; tasks with write access use the configured
//! [`AgyWriteMode`].

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio_util::sync::CancellationToken;
use zp_agent::{AgentEvent, AgentMessage, AgentToolResult};
use zp_ai::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Message, StopReason, TextContent,
    ThinkingContent, ToolCall, ToolResultMessage, Usage,
};

use crate::UsageTotals;

/// The API name of agy runs in transcripts.
const API: &str = "agy";
/// How much of agy's error output is kept for a failure.
const STDERR_TAIL: usize = 4_000;

/// How agy runs tasks that may change files and run commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgyWriteMode {
    /// `--mode accept-edits`: file changes run; agy asks about other actions, which
    /// headless runs deny.
    #[default]
    AcceptEdits,
    /// `--mode auto`: agy decides.
    Auto,
    /// `--dangerously-skip-permissions`: everything runs.
    SkipPermissions,
}

impl AgyWriteMode {
    pub const ALL: [Self; 3] = [Self::AcceptEdits, Self::Auto, Self::SkipPermissions];

    pub fn label(self) -> &'static str {
        match self {
            Self::AcceptEdits => "Accept edits",
            Self::Auto => "Auto",
            Self::SkipPermissions => "Skip permissions",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::AcceptEdits => {
                "--mode accept-edits: file changes run; other actions agy would ask about are denied"
            }
            Self::Auto => "--mode auto: agy decides what runs",
            Self::SkipPermissions => {
                "--dangerously-skip-permissions: every file change and command runs"
            }
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::AcceptEdits => &["--mode", "accept-edits"],
            Self::Auto => &["--mode", "auto"],
            Self::SkipPermissions => &["--dangerously-skip-permissions"],
        }
    }
}

/// The agy CLI in the personal settings (`harnesses.agy`). Only personal settings
/// configure it: a project cannot choose the program that runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgySettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The program; `agy` (from the `PATH`) when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// How tasks with write access run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_mode: Option<AgyWriteMode>,
    /// Run agy with `--sandbox` (terminal restrictions).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    /// Its models as last listed by `agy models`, for choosing profile models.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<AgyModel>,
    /// When the models were listed (Unix milliseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_listed_at: Option<i64>,
}

impl AgySettings {
    pub fn is_enabled(&self) -> bool {
        self.enabled == Some(true)
    }

    pub fn command(&self) -> &str {
        self.command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .unwrap_or("agy")
    }

    /// What subagent runs use, when agy is enabled.
    pub fn config(&self) -> Option<AgyConfig> {
        self.is_enabled().then(|| AgyConfig {
            command: self.command().to_owned(),
            write_mode: self.write_mode.unwrap_or_default(),
            sandbox: self.sandbox == Some(true),
        })
    }
}

/// How to run agy for subagent tasks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyConfig {
    pub command: String,
    pub write_mode: AgyWriteMode,
    pub sandbox: bool,
}

impl AgyConfig {
    /// The arguments of a task run.
    pub fn args(&self, prompt: &str, model: &str, writes: bool) -> Vec<String> {
        let mut args: Vec<String> = [
            "-p",
            prompt,
            "--model",
            model,
            "--output-format",
            "stream-json",
        ]
        .map(str::to_owned)
        .to_vec();
        if writes {
            args.extend(self.write_mode.args().iter().map(|arg| (*arg).to_owned()));
        }
        if self.sandbox {
            args.push("--sandbox".to_owned());
        }
        args
    }
}

/// A model agy offers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyModel {
    pub id: String,
    pub name: String,
}

/// Parses `agy models`: one `id<TAB>name` line per model, after a status line.
pub fn parse_models(output: &str) -> Vec<AgyModel> {
    output
        .lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            let id = id.trim();
            (!id.is_empty() && !id.contains(' ')).then(|| AgyModel {
                id: id.to_owned(),
                name: name.trim().to_owned(),
            })
        })
        .collect()
}

/// Runs `<command> models` and lists the models (blocking).
pub fn list_models(command: &str) -> anyhow::Result<Vec<AgyModel>> {
    let output = std::process::Command::new(command)
        .arg("models")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not run `{command} models`"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let models = parse_models(&stdout);
    if models.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or("no models listed");
        bail!("{message}");
    }
    Ok(models)
}

/// Runs `<command> --version` (blocking).
pub fn version(command: &str) -> anyhow::Result<String> {
    let output = std::process::Command::new(command)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not run `{command}`"))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || text.is_empty() {
        bail!("`{command} --version` failed");
    }
    Ok(text)
}

/// How an agy run ended.
#[derive(Debug, PartialEq)]
pub(crate) enum AgyEnd {
    /// Its final answer.
    Completed(String),
    Failed(String),
    Cancelled,
    TimedOut,
}

/// What an agy run did.
#[derive(Debug)]
pub(crate) struct AgyOutcome {
    pub end: AgyEnd,
    pub messages: Vec<AgentMessage>,
    pub usage: UsageTotals,
    pub responses: usize,
}

/// Turns agy's `stream-json` lines into agent events and a transcript.
#[derive(Default)]
pub(crate) struct StreamParser {
    model: String,
    messages: Vec<AgentMessage>,
    /// The response being streamed: its step and blocks (thinking or text).
    response: Option<(u64, Vec<AssistantContent>)>,
    /// Tool steps that started, by step.
    tools: Vec<(u64, ToolCall)>,
    usage: UsageTotals,
    responses: usize,
    end: Option<AgyEnd>,
}

impl StreamParser {
    pub(crate) fn new(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            ..Self::default()
        }
    }

    fn skeleton(&self) -> AssistantMessage {
        AssistantMessage::empty(API, API, &self.model)
    }

    /// Folds one line in; returns the events it stands for.
    pub(crate) fn line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        match value["event"].as_str() {
            Some("step_update") => self.step(&value["step_update"]),
            Some("result") => {
                let result = &value["result"];
                let mut events = self.end_response(None);
                self.usage = usage_totals(&result["usage"]);
                self.end = Some(match result["status"].as_str() {
                    Some("SUCCESS") => AgyEnd::Completed(
                        result["response"].as_str().unwrap_or_default().to_owned(),
                    ),
                    status => {
                        AgyEnd::Failed(result["error"].as_str().map(str::to_owned).unwrap_or_else(
                            || format!("agy ended with status {}", status.unwrap_or("unknown")),
                        ))
                    }
                });
                events.extend(self.stop_tools("The run ended"));
                events
            }
            _ => Vec::new(),
        }
    }

    fn step(&mut self, step: &Value) -> Vec<AgentEvent> {
        let index = step["step_index"].as_u64().unwrap_or_default();
        let done = step["state"].as_str() != Some("ACTIVE");
        match step["step_type"].as_str() {
            Some("agent_response") => {
                let mut events = Vec::new();
                if self
                    .response
                    .as_ref()
                    .is_none_or(|(step, _)| *step != index)
                {
                    events.extend(self.end_response(None));
                    self.response = Some((index, Vec::new()));
                    events.push(AgentEvent::MessageStart {
                        message: self.skeleton().into(),
                    });
                }
                for (field, thinking) in [("thinking_delta", true), ("text_delta", false)] {
                    if let Some(delta) = step[field].as_str().filter(|delta| !delta.is_empty()) {
                        events.extend(self.delta(delta, thinking));
                    }
                }
                if done {
                    events.extend(self.end_response(Some(&step["usage"])));
                }
                events
            }
            Some("tool") => self.tool(index, step, done),
            _ => Vec::new(),
        }
    }

    fn delta(&mut self, delta: &str, thinking: bool) -> Vec<AgentEvent> {
        let Some((_, blocks)) = &mut self.response else {
            return Vec::new();
        };
        let mut events = Vec::new();
        let same = match blocks.last() {
            Some(AssistantContent::Thinking(_)) => thinking,
            Some(AssistantContent::Text(_)) => !thinking,
            _ => false,
        };
        if !same {
            let index = blocks.len();
            if thinking {
                blocks.push(AssistantContent::Thinking(ThinkingContent {
                    thinking: String::new(),
                    signature: None,
                    redacted: false,
                }));
                events.push(AgentEvent::MessageUpdate {
                    event: AssistantMessageEvent::ThinkingStart {
                        index,
                        redacted: false,
                    },
                });
            } else {
                blocks.push(AssistantContent::Text(TextContent {
                    text: String::new(),
                }));
                events.push(AgentEvent::MessageUpdate {
                    event: AssistantMessageEvent::TextStart { index },
                });
            }
        }
        let index = blocks.len() - 1;
        match blocks.last_mut() {
            Some(AssistantContent::Thinking(block)) => {
                block.thinking.push_str(delta);
                events.push(AgentEvent::MessageUpdate {
                    event: AssistantMessageEvent::ThinkingDelta {
                        index,
                        delta: delta.to_owned(),
                    },
                });
            }
            Some(AssistantContent::Text(block)) => {
                block.text.push_str(delta);
                events.push(AgentEvent::MessageUpdate {
                    event: AssistantMessageEvent::TextDelta {
                        index,
                        delta: delta.to_owned(),
                    },
                });
            }
            _ => {}
        }
        events
    }

    /// Ends the streamed response, if any: an empty one (agy reports thinking-only
    /// responses without text) is dropped.
    fn end_response(&mut self, usage: Option<&Value>) -> Vec<AgentEvent> {
        let Some((_, content)) = self.response.take() else {
            return Vec::new();
        };
        self.responses += 1;
        if content.is_empty() {
            return Vec::new();
        }
        let mut message = self.skeleton();
        message.content = content;
        message.stop_reason = StopReason::Stop;
        if let Some(usage) = usage {
            message.usage = message_usage(usage);
        }
        let message: AgentMessage = message.into();
        self.messages.push(message.clone());
        vec![AgentEvent::MessageEnd { message }]
    }

    fn tool(&mut self, index: u64, step: &Value, done: bool) -> Vec<AgentEvent> {
        let mut events = self.end_response(None);
        let info = &step["tool_info"];
        let started = self.tools.iter().position(|(step, _)| *step == index);
        let position = match started {
            Some(position) => position,
            None => {
                let call = ToolCall {
                    id: format!("agy-step-{index}"),
                    name: step["tool_name"]
                        .as_str()
                        .or(info["name"].as_str())
                        .unwrap_or("tool")
                        .to_owned(),
                    arguments: info["parameters"].clone(),
                };
                let mut message = self.skeleton();
                message
                    .content
                    .push(AssistantContent::ToolCall(call.clone()));
                message.stop_reason = StopReason::ToolUse;
                let message: AgentMessage = message.into();
                self.messages.push(message.clone());
                events.push(AgentEvent::MessageEnd { message });
                events.push(AgentEvent::ToolExecutionStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    args: call.arguments.clone(),
                });
                self.tools.push((index, call));
                self.tools.len() - 1
            }
        };
        if done {
            let (_, call) = self.tools.remove(position);
            let failed = step["state"].as_str() != Some("DONE");
            let output = match info["error"]["message"].as_str() {
                Some(error) => error.to_owned(),
                None => match &info["output"] {
                    Value::String(text) => text.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                },
            };
            events.extend(self.finish_tool(&call, output, failed));
        }
        events
    }

    fn finish_tool(&mut self, call: &ToolCall, output: String, failed: bool) -> Vec<AgentEvent> {
        let result = if failed {
            AgentToolResult::error(output.clone())
        } else {
            AgentToolResult::text(output.clone())
        };
        let message = AgentMessage::Llm(Message::ToolResult(ToolResultMessage::text(
            call, &output, failed,
        )));
        self.messages.push(message.clone());
        vec![
            AgentEvent::ToolExecutionEnd {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                result,
                is_error: failed,
                duration_ms: None,
            },
            AgentEvent::MessageEnd { message },
        ]
    }

    /// Ends tools still running (the run ended or stopped).
    fn stop_tools(&mut self, why: &str) -> Vec<AgentEvent> {
        let tools = std::mem::take(&mut self.tools);
        tools
            .into_iter()
            .flat_map(|(_, call)| self.finish_tool(&call, why.to_owned(), true))
            .collect()
    }

    /// Ends the run without a result (stopped, or agy exited early).
    pub(crate) fn stop(&mut self, end: AgyEnd) -> Vec<AgentEvent> {
        let mut events = self.end_response(None);
        events.extend(self.stop_tools("Stopped"));
        if self.end.is_none() {
            self.end = Some(end);
        }
        events
    }

    pub(crate) fn finish(self) -> AgyOutcome {
        AgyOutcome {
            end: self
                .end
                .unwrap_or_else(|| AgyEnd::Failed("agy produced no result".to_owned())),
            messages: self.messages,
            usage: self.usage,
            responses: self.responses,
        }
    }
}

fn usage_totals(usage: &Value) -> UsageTotals {
    let count = |field: &str| usage[field].as_u64().unwrap_or_default();
    UsageTotals {
        input: count("input_tokens"),
        output: count("output_tokens") + count("thinking_tokens"),
        cache_read: count("cache_read_tokens"),
        ..UsageTotals::default()
    }
}

fn message_usage(usage: &Value) -> Usage {
    let count = |field: &str| usage[field].as_u64().unwrap_or_default();
    Usage {
        input: count("input_tokens"),
        output: count("output_tokens"),
        cache_read: count("cache_read_tokens"),
        reasoning: count("thinking_tokens"),
        total_tokens: count("total_tokens"),
        ..Usage::default()
    }
}

/// One task for agy.
pub(crate) struct AgyTask<'a> {
    /// The project directory agy runs in.
    pub cwd: &'a Path,
    pub model: &'a str,
    pub prompt: &'a str,
    /// Run with the configured write access.
    pub writes: bool,
    pub timeout: Option<Duration>,
}

/// Runs `task` on agy, passing each event to `observe` as it happens.
pub(crate) async fn run(
    config: &AgyConfig,
    task: AgyTask<'_>,
    cancel: &CancellationToken,
    observe: &(dyn Fn(&AgentEvent) + Send + Sync),
) -> AgyOutcome {
    let AgyTask {
        cwd,
        model,
        prompt,
        writes,
        timeout,
    } = task;
    let mut parser = StreamParser::new(model);
    observe(&AgentEvent::MessageEnd {
        message: AgentMessage::user(prompt),
    });
    parser.messages.push(AgentMessage::user(prompt));
    let child = tokio::process::Command::new(&config.command)
        .args(config.args(prompt, model, writes))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            parser.stop(AgyEnd::Failed(format!(
                "Could not start `{}`: {error}",
                config.command
            )));
            return parser.finish();
        }
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let errors = tokio::spawn(async move {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text).await;
        text
    });
    let mut lines = BufReader::new(stdout).lines();
    let deadline = async {
        match timeout {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let stopped = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break Some(AgyEnd::Cancelled),
            () = &mut deadline => break Some(AgyEnd::TimedOut),
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    for event in parser.line(&line) {
                        observe(&event);
                    }
                }
                Ok(None) | Err(_) => break None,
            },
        }
    };
    if let Some(end) = stopped {
        let _ = child.start_kill();
        for event in parser.stop(end) {
            observe(&event);
        }
        return parser.finish();
    }
    let status = child.wait().await.ok();
    let stderr = errors.await.unwrap_or_default();
    if parser.end.is_none() {
        let stderr = stderr.trim();
        let tail = &stderr[stderr.len().saturating_sub(STDERR_TAIL)..];
        let tail = tail
            .char_indices()
            .find(|(index, _)| tail.is_char_boundary(*index))
            .map_or(tail, |(index, _)| &tail[index..]);
        let why = match (tail.is_empty(), status) {
            (false, _) => tail.to_owned(),
            (true, Some(status)) => format!("agy exited with {status} without a result"),
            (true, None) => "agy exited without a result".to_owned(),
        };
        for event in parser.stop(AgyEnd::Failed(why)) {
            observe(&event);
        }
    }
    parser.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_models_from_agy_models() {
        let models = parse_models(
            "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-sonnet-5-5-low\tClaude Sonnet 5.5 (Low)\n",
        );
        assert_eq!(
            models,
            [
                AgyModel {
                    id: "gemini-4-neon-high".into(),
                    name: "Gemini 4 Neon (High)".into()
                },
                AgyModel {
                    id: "claude-sonnet-5-5-low".into(),
                    name: "Claude Sonnet 5.5 (Low)".into()
                },
            ]
        );
    }

    #[test]
    fn task_arguments_follow_write_access_and_the_sandbox() {
        let config = AgyConfig {
            command: "agy".into(),
            write_mode: AgyWriteMode::AcceptEdits,
            sandbox: true,
        };
        assert_eq!(
            config.args("Do it", "m", false),
            [
                "-p",
                "Do it",
                "--model",
                "m",
                "--output-format",
                "stream-json",
                "--sandbox"
            ]
        );
        let config = AgyConfig {
            write_mode: AgyWriteMode::SkipPermissions,
            sandbox: false,
            ..config
        };
        assert_eq!(
            config.args("Do it", "m", true)[6..],
            ["--dangerously-skip-permissions"]
        );
        let settings = AgySettings::default();
        assert!(settings.config().is_none(), "off by default");
        assert_eq!(settings.command(), "agy");
    }

    /// A run recorded from agy 1.5: a thinking-only response, two tools (one denied),
    /// a streamed answer and the result.
    const RUN: &str = r#"{"event":"init","conversation_id":"c","init":{"cwd":"/tmp","tools":["view_file"],"permission_mode":"request-review"}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":0,"state":"DONE","step_type":"user_input"}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"agent_response","duration_seconds":6.2,"usage":{"input_tokens":10305,"output_tokens":130,"thinking_tokens":55,"cache_read_tokens":0,"total_tokens":10435}}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/tmp/a.txt"}}}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file","duration_seconds":0.3,"tool_info":{"name":"read_file","parameters":{"Path":"/tmp/a.txt"},"output":"1 lines, 6 bytes"}}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":3,"state":"ACTIVE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/tmp/x.txt"}}}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":3,"state":"ERROR","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/tmp/x.txt"},"error":{"type":"TOOL_ERROR","message":"user denied permission for write_file"}}}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":4,"state":"ACTIVE","step_type":"agent_response","text_delta":"The content "}}
{"event":"step_update","step_update":{"conversation_id":"c","step_index":4,"state":"DONE","step_type":"agent_response","text_delta":"is `hello`.\n","usage":{"input_tokens":2441,"output_tokens":44,"thinking_tokens":17,"cache_read_tokens":8256,"total_tokens":2485}}}
{"event":"result","result":{"conversation_id":"c","status":"SUCCESS","response":"The content is `hello`.\n","num_turns":1,"usage":{"input_tokens":12746,"output_tokens":174,"thinking_tokens":72,"cache_read_tokens":8256,"total_tokens":12920}}}"#;

    #[test]
    fn stream_json_becomes_a_transcript_and_events() {
        let mut parser = StreamParser::new("gemini-4-neon-high");
        let mut events = Vec::new();
        for line in RUN.lines() {
            events.extend(parser.line(line));
        }
        let names: Vec<&str> = events.iter().map(AgentEvent::name).collect();
        assert_eq!(
            names,
            [
                "message_start", // the thinking-only response, dropped at its end
                "message_end",   // read_file call
                "tool_execution_start",
                "tool_execution_end",
                "message_end", // its result
                "message_end", // write_file call
                "tool_execution_start",
                "tool_execution_end",
                "message_end", // its (denied) result
                "message_start",
                "message_update",
                "message_update",
                "message_update",
                "message_end",
            ]
        );
        let outcome = parser.finish();
        assert_eq!(
            outcome.end,
            AgyEnd::Completed("The content is `hello`.\n".into())
        );
        assert_eq!(outcome.responses, 2);
        assert_eq!(outcome.usage.input, 12746);
        assert_eq!(outcome.usage.output, 174 + 72);
        assert_eq!(outcome.usage.cache_read, 8256);
        let results: Vec<(bool, String)> = outcome
            .messages
            .iter()
            .filter_map(AgentMessage::as_tool_result)
            .map(|result| {
                (
                    result.is_error,
                    result
                        .content
                        .iter()
                        .filter_map(zp_ai::UserContent::as_text)
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            results,
            [
                (false, "1 lines, 6 bytes".to_owned()),
                (true, "user denied permission for write_file".to_owned())
            ]
        );
        let last = outcome.messages.last().unwrap().as_assistant().unwrap();
        assert_eq!(last.text(), "The content is `hello`.\n");
        assert_eq!(last.usage.cache_read, 8256);
    }

    #[test]
    fn errors_and_early_ends_are_failures() {
        let mut parser = StreamParser::new("x");
        parser.line(r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection"}}"#);
        assert_eq!(
            parser.finish().end,
            AgyEnd::Failed("invalid model selection".into())
        );

        // Stopped while a tool runs: the tool ends, the run is cancelled.
        let mut parser = StreamParser::new("x");
        parser.line(r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"sleep 9"}}}}"#);
        let events = parser.stop(AgyEnd::Cancelled);
        assert_eq!(events[0].name(), "tool_execution_end");
        let outcome = parser.finish();
        assert_eq!(outcome.end, AgyEnd::Cancelled);
        assert!(
            outcome
                .messages
                .last()
                .unwrap()
                .as_tool_result()
                .unwrap()
                .is_error
        );
    }
}
