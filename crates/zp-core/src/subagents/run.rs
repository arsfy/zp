//! What a subagent did, for showing its run like the main agent's: live while it works,
//! and from the session's file store once it is done.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use zp_agent::{AgentEvent, AgentMessage};
use zp_ai::{AssistantMessage, StreamAccumulator, UserContent};

use crate::checkpoint::BlobStore;

/// A subagent's run: its transcript (the task prompt, responses and tool results) and,
/// while it works, the response being streamed and the output of running tools.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunLog {
    pub messages: Vec<AgentMessage>,
    /// The response being streamed.
    pub streaming: Option<AssistantMessage>,
    /// The latest output of tools still running, by call ID.
    pub running: HashMap<String, String>,
    /// The run ended (nothing more will be added).
    pub done: bool,
}

impl RunLog {
    /// A finished run's transcript, from the file store (see `Report::transcript`).
    pub fn load(blobs: &BlobStore, hash: &str) -> anyhow::Result<Self> {
        let text = blobs.get(hash)?;
        Ok(Self {
            messages: serde_json::from_str(&text)?,
            done: true,
            ..Self::default()
        })
    }

    /// Stores a finished run's messages; returns the hash to keep in the report.
    pub(crate) fn store(blobs: &BlobStore, messages: &[AgentMessage]) -> anyhow::Result<String> {
        blobs.put(&serde_json::to_string(messages)?)
    }
}

/// A run as it happens, folded from the child's events.
#[derive(Default)]
struct LiveRun {
    log: RunLog,
    accumulator: Option<StreamAccumulator>,
    /// The log as last read, until something changes.
    snapshot: Option<Arc<RunLog>>,
}

impl LiveRun {
    fn apply(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageStart {
                message: AgentMessage::Llm(zp_ai::Message::Assistant(message)),
            } => self.accumulator = Some(StreamAccumulator::new(message.clone())),
            AgentEvent::MessageUpdate { event } => match &mut self.accumulator {
                Some(accumulator) => accumulator.apply(event),
                None => return,
            },
            AgentEvent::MessageEnd { message } => {
                if message.as_assistant().is_some() {
                    self.accumulator = None;
                }
                self.log.messages.push(message.clone());
            }
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                self.log.running.insert(tool_call_id.clone(), String::new());
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
                ..
            } => {
                let text = partial_result
                    .content
                    .iter()
                    .filter_map(UserContent::as_text)
                    .collect();
                self.log.running.insert(tool_call_id.clone(), text);
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                self.log.running.remove(tool_call_id);
            }
            _ => return,
        }
        self.snapshot = None;
    }

    fn finish(&mut self) {
        self.accumulator = None;
        self.log.running.clear();
        self.log.done = true;
        self.snapshot = None;
    }

    fn snapshot(&mut self) -> Arc<RunLog> {
        if let Some(snapshot) = &self.snapshot {
            return snapshot.clone();
        }
        let mut log = self.log.clone();
        log.streaming = self
            .accumulator
            .as_ref()
            .map(|accumulator| accumulator.message().clone());
        let snapshot = Arc::new(log);
        self.snapshot = Some(snapshot.clone());
        snapshot
    }
}

/// The runs of a session's subagents, by the parent's `subagent` call ID.
#[derive(Clone, Default)]
pub struct SubagentRuns(Arc<Mutex<HashMap<String, Arc<Mutex<LiveRun>>>>>);

impl std::fmt::Debug for SubagentRuns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentRuns").finish_non_exhaustive()
    }
}

impl SubagentRuns {
    /// The run of call `call_id` as it is now, if it ran in this process.
    pub fn get(&self, call_id: &str) -> Option<Arc<RunLog>> {
        let run = self.lock().get(call_id).cloned()?;
        let snapshot = run
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot();
        Some(snapshot)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Mutex<LiveRun>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts recording call `call_id`'s run; the handle folds the child's events in.
    pub(crate) fn start(&self, call_id: &str) -> RunRecorder {
        let run = Arc::new(Mutex::new(LiveRun::default()));
        self.lock().insert(call_id.to_owned(), run.clone());
        RunRecorder(run)
    }
}

/// Records one run.
#[derive(Clone)]
pub(crate) struct RunRecorder(Arc<Mutex<LiveRun>>);

impl RunRecorder {
    pub(crate) fn apply(&self, event: &AgentEvent) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply(event);
    }

    pub(crate) fn finish(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zp_ai::{AssistantContent, AssistantMessageEvent, TextContent};

    #[test]
    fn a_live_run_shows_finished_messages_the_streaming_response_and_running_tools() {
        let runs = SubagentRuns::default();
        let recorder = runs.start("call");
        let prompt = AgentMessage::user("Task");
        recorder.apply(&AgentEvent::MessageEnd {
            message: prompt.clone(),
        });
        let skeleton = AssistantMessage::empty("api", "provider", "model");
        recorder.apply(&AgentEvent::MessageStart {
            message: skeleton.clone().into(),
        });
        recorder.apply(&AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::TextStart { index: 0 },
        });
        recorder.apply(&AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::TextDelta {
                index: 0,
                delta: "Look".into(),
            },
        });
        let log = runs.get("call").unwrap();
        assert_eq!(log.messages, std::slice::from_ref(&prompt));
        assert_eq!(log.streaming.as_ref().unwrap().text(), "Look");
        // Unchanged: the same snapshot.
        assert!(Arc::ptr_eq(&log, &runs.get("call").unwrap()));

        let mut done = skeleton;
        done.content.push(AssistantContent::Text(TextContent {
            text: "Looked".into(),
        }));
        recorder.apply(&AgentEvent::MessageEnd {
            message: done.clone().into(),
        });
        recorder.apply(&AgentEvent::ToolExecutionStart {
            tool_call_id: "t".into(),
            tool_name: "bash".into(),
            args: serde_json::Value::Null,
        });
        let log = runs.get("call").unwrap();
        assert!(log.streaming.is_none());
        assert_eq!(log.messages.len(), 2);
        assert_eq!(log.running.get("t").map(String::as_str), Some(""));
        recorder.finish();
        let log = runs.get("call").unwrap();
        assert!(log.done && log.running.is_empty());
        assert!(runs.get("other").is_none());

        // Stored and loaded back once done.
        let blobs = BlobStore::in_memory();
        let hash = RunLog::store(&blobs, &log.messages).unwrap();
        assert_eq!(RunLog::load(&blobs, &hash).unwrap().messages, log.messages);
    }
}
