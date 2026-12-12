//! Breakdown of active context composition and prompt cache performance for the
//! status bar context popover.

use zp_agent::{AgentMessage, AgentTool};
use zp_ai::{AssistantContent, AssistantMessage, Message, Model, StopReason, Usage, UserContent};
use zp_core::{CodingSession, UsageTotals};
use zp_session::SessionEntry;

const IMAGE_CHARS: usize = 4_800;

/// Context window breakdown, prompt-cache efficiency, and token/cost totals.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextCacheDetails {
    pub context_window: u64,
    pub used_tokens: u64,
    pub used_percent: f64,
    pub system_tokens: u64,
    pub chat_history_tokens: u64,
    pub files_and_code_tokens: u64,
    pub latest_response_tokens: u64,
    pub available_tokens: u64,
    pub cache_hit_rate: f64,
    pub cache_read_tokens: u64,
    pub cache_read_percent: f64,
    pub cache_write_tokens: u64,
    pub cache_write_label: &'static str,
    pub estimated_savings: f64,
    pub savings_percent: f64,
    pub assistant_turns: usize,
    pub prefix_frozen: bool,
    pub total_tokens: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cost: f64,
    pub input_cost: f64,
    pub output_cost: f64,
}

impl ContextCacheDetails {
    /// Percentage of `context_window` occupied by `tokens` (0..100).
    pub fn percent_of_window(&self, tokens: u64) -> f64 {
        if self.context_window == 0 {
            0.0
        } else {
            tokens as f64 * 100.0 / self.context_window as f64
        }
    }

    /// Fraction of `context_window` occupied by `tokens` (0.0..=1.0).
    pub fn fraction_of_window(&self, tokens: u64) -> f32 {
        if self.context_window == 0 {
            0.0
        } else {
            (tokens as f64 / self.context_window as f64).clamp(0.0, 1.0) as f32
        }
    }

    /// Human-readable cache status badge text.
    pub fn cache_status_label(&self) -> String {
        let pct = self.cache_hit_rate * 100.0;
        let state = if self.cache_read_tokens == 0 {
            "Cold Cache"
        } else if pct < 40.0 {
            "Partial Cache"
        } else {
            "Warm Cache"
        };
        format!("{pct:.1}% Hit Rate ({state})")
    }

    /// Contextual explanation shown below the cache metrics.
    pub fn cache_footnote(&self) -> &'static str {
        if self.assistant_turns == 0 {
            "No requests sent yet. Cache metrics appear after the first turn."
        } else if self.assistant_turns == 1 && self.cache_read_tokens == 0 {
            "First message in conversation. Subsequent turns will reuse cache."
        } else if self.prefix_frozen && self.cache_read_tokens > 0 {
            "Prompt prefix is stable and actively reusing cached context."
        } else if self.cache_read_tokens > 0 {
            "Prompt caching active across recent turns."
        } else {
            "Provider did not report cache hits for recent turns."
        }
    }
}

/// Formats an integer with thousands separators (`128000` -> `"128,000"`).
pub fn format_commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn user_content_chars(content: &[UserContent]) -> usize {
    content
        .iter()
        .map(|block| match block {
            UserContent::Text(text) => text.text.len(),
            UserContent::Image(_) => IMAGE_CHARS,
        })
        .sum()
}

fn assistant_text_chars(assistant: &AssistantMessage) -> usize {
    assistant
        .content
        .iter()
        .map(|block| match block {
            AssistantContent::Text(text) => text.text.len(),
            AssistantContent::Thinking(thinking) => thinking.thinking.len(),
            AssistantContent::ToolCall(_) => 0,
        })
        .sum()
}

fn assistant_tool_call_chars(assistant: &AssistantMessage) -> usize {
    assistant
        .content
        .iter()
        .map(|block| match block {
            AssistantContent::ToolCall(call) => call.name.len() + call.arguments.to_string().len(),
            _ => 0,
        })
        .sum()
}

/// Computes context composition, cache performance, and cost breakdown from a session.
pub fn compute_context_details(
    coding: &CodingSession,
    model: &Model,
    usage: &UsageTotals,
    streaming: Option<&AssistantMessage>,
    streaming_usage: Option<&Usage>,
) -> ContextCacheDetails {
    let system_prompt = coding.system_prompt();
    let tools = coding.agent().tools();
    let messages = coding.agent().messages();
    let session = coding.session();
    let entries = session.entries();
    let prefix_frozen = coding.is_prompt_prefix_frozen();

    compute_from_parts(
        &system_prompt,
        &tools,
        &messages,
        entries,
        model,
        usage,
        streaming,
        streaming_usage,
        prefix_frozen,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_from_parts(
    system_prompt: &str,
    tools: &[std::sync::Arc<dyn AgentTool>],
    messages: &[AgentMessage],
    entries: &[SessionEntry],
    model: &Model,
    usage: &UsageTotals,
    streaming: Option<&AssistantMessage>,
    streaming_usage: Option<&Usage>,
    prefix_frozen: bool,
) -> ContextCacheDetails {
    let system_chars = system_prompt.len()
        + tools
            .iter()
            .map(|tool| {
                let decl = tool.declaration();
                decl.name.len() + decl.description.len() + decl.parameters.to_string().len()
            })
            .sum::<usize>();
    let raw_system = system_chars.div_ceil(4) as u64;

    let latest_assistant_idx = if streaming.is_some() {
        None
    } else {
        messages.iter().rposition(|message| {
            message.as_assistant().is_some_and(|assistant| {
                !matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                )
            })
        })
    };

    let mut raw_chat = 0u64;
    let mut raw_files = 0u64;
    let mut raw_latest = 0u64;

    for (idx, message) in messages.iter().enumerate() {
        match message {
            AgentMessage::Llm(Message::User(user)) => {
                raw_chat += user_content_chars(&user.content).div_ceil(4) as u64;
            }
            AgentMessage::Custom(custom) => {
                raw_chat += user_content_chars(&custom.content).div_ceil(4) as u64;
            }
            AgentMessage::Llm(Message::ToolResult(result)) => {
                raw_files += user_content_chars(&result.content).div_ceil(4) as u64;
            }
            AgentMessage::Llm(Message::Assistant(assistant)) => {
                if matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                ) {
                    continue;
                }
                raw_files += assistant_tool_call_chars(assistant).div_ceil(4) as u64;
                let text_tokens = assistant_text_chars(assistant).div_ceil(4) as u64;
                if latest_assistant_idx == Some(idx) {
                    raw_latest += text_tokens;
                } else {
                    raw_chat += text_tokens;
                }
            }
        }
    }

    if let Some(streaming_msg) = streaming {
        raw_files += assistant_tool_call_chars(streaming_msg).div_ceil(4) as u64;
        raw_latest += assistant_text_chars(streaming_msg).div_ceil(4) as u64;
    }

    let raw_total = raw_system + raw_chat + raw_files + raw_latest;
    let used_tokens = if usage.last_context_tokens > 0 {
        usage.last_context_tokens
    } else {
        raw_total
    };

    let (system_tokens, chat_history_tokens, files_and_code_tokens, latest_response_tokens) =
        reconcile_buckets([raw_system, raw_chat, raw_files, raw_latest], used_tokens);

    let context_window = model.context_window;
    let available_tokens = context_window.saturating_sub(used_tokens);
    let used_percent = if context_window > 0 {
        used_tokens as f64 * 100.0 / context_window as f64
    } else {
        0.0
    };

    // Per-side cost & cache savings across completed entries + in-flight streaming usage.
    let mut input_cost = 0.0f64;
    let mut output_cost = 0.0f64;
    let mut cache_read_cost = 0.0f64;
    let mut assistant_turns = 0usize;

    for entry in entries {
        if let Some(assistant) = entry.message().and_then(AgentMessage::as_assistant) {
            accumulate_usage(
                &assistant.usage,
                &mut input_cost,
                &mut output_cost,
                &mut cache_read_cost,
                &mut assistant_turns,
            );
        }
    }
    if let Some(partial) = streaming_usage {
        accumulate_usage(
            partial,
            &mut input_cost,
            &mut output_cost,
            &mut cache_read_cost,
            &mut assistant_turns,
        );
    }

    // If subagents added extra cost beyond main-model entries, attribute remainder to input+output
    // proportionally (or input when breakdown is zero) so Input + Output matches total_cost.
    let accounted = input_cost + output_cost;
    if usage.cost > accounted {
        let extra = usage.cost - accounted;
        if accounted > 0.0 {
            input_cost += extra * (input_cost / accounted);
            output_cost += extra * (output_cost / accounted);
        } else {
            input_cost += extra;
        }
    }

    let total_input_tokens = usage.input + usage.cache_read + usage.cache_write;
    let total_output_tokens = usage.output;
    let total_tokens = total_input_tokens + total_output_tokens;
    let cache_read_tokens = usage.cache_read;
    let cache_write_tokens = usage.cache_write;

    let cache_read_percent = if total_input_tokens > 0 {
        cache_read_tokens as f64 * 100.0 / total_input_tokens as f64
    } else {
        0.0
    };
    let cache_hit_rate = cache_read_percent / 100.0;

    let cache_write_label = if cache_write_tokens == 0 {
        "None"
    } else if cache_read_tokens == 0 {
        "New Prompt"
    } else {
        "Cache Write"
    };

    let full_uncached_cost = cache_read_tokens as f64 * (model.cost.input / 1_000_000.0);
    let actual_read_cost = if cache_read_cost > 0.0 {
        cache_read_cost
    } else {
        cache_read_tokens as f64 * (model.cost.cache_read / 1_000_000.0)
    };
    let estimated_savings = (full_uncached_cost - actual_read_cost).max(0.0);
    let baseline_cost = usage.cost + estimated_savings;
    let savings_percent = if baseline_cost > 0.0 {
        estimated_savings * 100.0 / baseline_cost
    } else {
        0.0
    };

    ContextCacheDetails {
        context_window,
        used_tokens,
        used_percent,
        system_tokens,
        chat_history_tokens,
        files_and_code_tokens,
        latest_response_tokens,
        available_tokens,
        cache_hit_rate,
        cache_read_tokens,
        cache_read_percent,
        cache_write_tokens,
        cache_write_label,
        estimated_savings,
        savings_percent,
        assistant_turns,
        prefix_frozen,
        total_tokens,
        total_input_tokens,
        total_output_tokens,
        total_cost: usage.cost,
        input_cost,
        output_cost,
    }
}

fn accumulate_usage(
    usage: &Usage,
    input_cost: &mut f64,
    output_cost: &mut f64,
    cache_read_cost: &mut f64,
    assistant_turns: &mut usize,
) {
    if usage.total_input() > 0 || usage.output > 0 {
        *assistant_turns += 1;
    }
    *input_cost += usage.cost.input + usage.cost.cache_read + usage.cost.cache_write;
    *output_cost += usage.cost.output;
    *cache_read_cost += usage.cost.cache_read;
}

/// Scales raw estimated buckets so their integer sum matches `target_total` exactly.
fn reconcile_buckets(raw: [u64; 4], target_total: u64) -> (u64, u64, u64, u64) {
    let sum: u64 = raw.iter().sum();
    if target_total == 0 || sum == 0 {
        return (0, 0, 0, 0);
    }
    if sum == target_total {
        return (raw[0], raw[1], raw[2], raw[3]);
    }
    let mut scaled = [0u64; 4];
    let mut assigned = 0u64;
    let mut max_idx = 0usize;
    for (idx, &val) in raw.iter().enumerate() {
        if val > raw[max_idx] {
            max_idx = idx;
        }
        let share = ((val as u128 * target_total as u128) / sum as u128) as u64;
        scaled[idx] = share;
        assigned += share;
    }
    scaled[max_idx] += target_total.saturating_sub(assigned);
    (scaled[0], scaled[1], scaled[2], scaled[3])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use zp_ai::{TextContent, ToolCall, ToolResultMessage};
    use zp_session::Session;

    #[test]
    fn formats_commas_cleanly() {
        assert_eq!(format_commas(0), "0");
        assert_eq!(format_commas(999), "999");
        assert_eq!(format_commas(6_000), "6,000");
        assert_eq!(format_commas(128_000), "128,000");
        assert_eq!(format_commas(1_234_567), "1,234,567");
    }

    #[test]
    fn computes_composition_cache_savings_and_cost_split() {
        let mut model = zp_ai::FauxProvider::default().model();
        model.context_window = 128_000;
        model.cost.input = 3.0;
        model.cost.output = 15.0;
        model.cost.cache_read = 0.3;
        model.cost.cache_write = 3.75;

        let mut session = Session::in_memory(Path::new("/work"));
        session
            .append_message(AgentMessage::user("x".repeat(400)))
            .unwrap();

        let call = ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        };
        let mut first = AssistantMessage::empty(model.api.as_str(), &model.provider, &model.id);
        first.content.push(AssistantContent::ToolCall(call.clone()));
        first.usage.input = 2_000;
        first.usage.output = 100;
        first.usage.cache_write = 1_000;
        first.usage.update_total();
        model.calculate_cost(&mut first.usage);
        session.append_message(first.into()).unwrap();

        session
            .append_message(AgentMessage::Llm(Message::ToolResult(
                ToolResultMessage::text(&call, "r".repeat(1_200), false),
            )))
            .unwrap();

        let mut second = AssistantMessage::empty(model.api.as_str(), &model.provider, &model.id);
        second.content.push(AssistantContent::Text(TextContent {
            text: "y".repeat(800),
        }));
        second.usage.input = 1_000;
        second.usage.cache_read = 3_000;
        second.usage.output = 200;
        second.usage.update_total();
        model.calculate_cost(&mut second.usage);
        session.append_message(second.into()).unwrap();

        let mut totals = UsageTotals::from_entries(session.entries());
        totals.last_context_tokens = 4_200;
        let messages = session.context().messages;

        let details = compute_from_parts(
            &"s".repeat(1_600),
            &[],
            &messages,
            session.entries(),
            &model,
            &totals,
            None,
            None,
            true,
        );

        assert_eq!(details.context_window, 128_000);
        assert_eq!(details.used_tokens, 4_200);
        assert_eq!(
            details.system_tokens
                + details.chat_history_tokens
                + details.files_and_code_tokens
                + details.latest_response_tokens,
            4_200
        );
        assert_eq!(details.available_tokens, 128_000 - 4_200);
        assert!(details.system_tokens > 0);
        assert!(details.chat_history_tokens > 0);
        assert!(details.files_and_code_tokens > 0);
        assert!(details.latest_response_tokens > 0);

        // Cache stats: total input = 2000 + 1000 + 1000 + 3000 = 7000; read = 3000.
        assert_eq!(details.total_input_tokens, 7_000);
        assert_eq!(details.total_output_tokens, 300);
        assert_eq!(details.total_tokens, 7_300);
        assert_eq!(details.cache_read_tokens, 3_000);
        assert_eq!(details.cache_write_tokens, 1_000);
        assert_eq!(details.cache_write_label, "Cache Write");
        assert!(details.estimated_savings > 0.0);
        assert!(details.savings_percent > 0.0);
        assert_eq!(details.assistant_turns, 2);
        assert!(details.prefix_frozen);
        assert!((details.input_cost + details.output_cost - details.total_cost).abs() < 1e-9);
    }
}
