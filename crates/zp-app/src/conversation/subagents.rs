//! Subagents in the transcript: the subagent calls of one response as a grid of cards in
//! a "Subagents" frame, and a side panel with a tab per opened run that shows what the
//! subagent did (its task, thinking, answers and tool calls) like the main transcript.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, ClipboardItem, Context, DispatchPhase, ElementId,
    FontWeight, IntoElement, MouseButton, Rgba, SharedString, div, prelude::*, px,
};
use zp_agent::AgentMessage;
use zp_ai::{AssistantContent, AssistantMessage, Message, StopReason, ToolCall, ToolResultMessage};
use zp_core::checkpoint::RecordedChange;
use zp_core::subagents::{RunLog, SPAWN_AGENT_TOOL, Status as SubagentStatus, TOOL_NAME};

use super::ConversationView;
use super::disclosure::collapsible;
use super::render::{
    ICON_OPEN_DIFF, ICON_REVERT, INLINE_DIFF_ROWS, OUTPUT_PREVIEW_LINES, ghost_button, icon_button,
    id, styled_file_text, subagent_stats, wrappable_error,
};
use super::transcript::ToolStatus;
use crate::diff_view::{DiffColors, Gutters, render_unified_row};
use crate::markdown::{IdGen, MarkdownStyle, render_markdown};
use crate::store::AppSettings;
use crate::theme::ActiveTheme;
use crate::ui::{TAB_WIDTH, TERMINAL_TAB_WIDTH, disclosure_icon, expand_tabs, ui_font};

/// Width of the side panel with subagent runs.
pub(super) const PANEL_WIDTH: f32 = 460.0;
/// Cards narrower than this wrap to the next row.
const CARD_MIN_WIDTH: f32 = 210.0;

/// How a subagent is doing, for its card and tab.
struct SubagentState {
    label: &'static str,
    color: Rgba,
    /// Queued or running.
    active: bool,
}

impl ConversationView {
    // ----- state ---------------------------------------------------------------------

    /// Shows subagent call `call_id`'s run in the side panel (in a new tab, or its tab).
    pub(crate) fn open_subagent_run(&mut self, call_id: &str, cx: &mut Context<Self>) {
        match self.subagent_tabs.iter().position(|tab| tab == call_id) {
            Some(index) => self.subagent_tab = index,
            None => {
                self.subagent_tabs.push(call_id.to_owned());
                self.subagent_tab = self.subagent_tabs.len() - 1;
            }
        }
        // Start at the newest step.
        self.subagent_scroll.scroll_to_bottom();
        cx.notify();
    }

    /// Closes tab `index` of the side panel (the panel with its last tab).
    pub(crate) fn close_subagent_run(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.subagent_tabs.len() {
            self.subagent_tabs.remove(index);
        }
        if self.subagent_tab >= index && self.subagent_tab > 0 {
            self.subagent_tab -= 1;
        }
        self.subagent_scroll.scroll_to_bottom();
        cx.notify();
    }

    /// Stops queued or running subagent call `call_id`.
    pub(crate) fn cancel_subagent(&self, call_id: &str) {
        if let Some(coding) = &self.coding {
            coding.cancel_subagent(call_id);
        }
    }

    /// The subagent runs open in the side panel and the shown one (tests).
    #[cfg(test)]
    pub fn subagent_panel(&self) -> (Vec<String>, usize) {
        (self.subagent_tabs.clone(), self.subagent_tab)
    }

    /// What subagent call `call_id` did: live while it runs, else its stored transcript
    /// (loaded once).
    pub(crate) fn subagent_run_log(&self, call_id: &str) -> Option<Arc<RunLog>> {
        if let Some(log) = self.loaded_runs.borrow().get(call_id) {
            return Some(log.clone());
        }
        let transcript = self
            .subagent_report(call_id)
            .and_then(|report| report.transcript);
        let log = self
            .coding
            .as_ref()?
            .subagent_run(call_id, transcript.as_deref())?;
        if log.done && transcript.is_some() {
            self.loaded_runs
                .borrow_mut()
                .insert(call_id.to_owned(), log.clone());
        }
        Some(log)
    }

    fn subagent_state(&self, call: &ToolCall, cx: &Context<Self>) -> SubagentState {
        let colors = &cx.theme().colors;
        let status = self.transcript.tool(&call.id).map(|state| state.status);
        let report = self.subagent_report(&call.id).map(|report| report.status);
        let (label, color) = match (status, report) {
            _ if self.has_approval(&call.id) => ("awaiting approval", colors.warning),
            _ if self.is_reviewing(&call.id) => ("reviewing…", colors.accent),
            (_, Some(SubagentStatus::Running)) => ("running…", colors.accent),
            (_, Some(SubagentStatus::Failed)) => ("failed", colors.error),
            (_, Some(SubagentStatus::Queued)) => ("queued", colors.text_muted),
            (_, Some(SubagentStatus::Truncated)) => ("truncated", colors.warning),
            (_, Some(SubagentStatus::Cancelled)) => ("cancelled", colors.text_muted),
            (_, Some(SubagentStatus::TimedOut)) => ("timed out", colors.warning),
            (_, Some(SubagentStatus::RequestLimit)) => ("request limit", colors.warning),
            (None, _) if !self.is_busy() => ("interrupted", colors.text_muted),
            (None, _) => ("pending", colors.text_muted),
            (Some(ToolStatus::Running), _) => ("running…", colors.accent),
            (Some(ToolStatus::Done), _) => ("done", colors.success),
            (Some(ToolStatus::Error), _) => ("failed", colors.error),
        };
        SubagentState {
            label,
            color,
            active: report.is_some_and(SubagentStatus::is_active)
                || status == Some(ToolStatus::Running),
        }
    }

    /// The subagent calls of the response that made `call_id`, in order.
    fn sibling_subagents(&self, call_id: &str) -> Vec<ToolCall> {
        self.transcript
            .row_of_tool(call_id)
            .and_then(|row| self.transcript.assistant(row))
            .map(|message| {
                message
                    .tool_calls()
                    .filter(|call| is_card(&call.name))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A subagent's name: its profile, else its place among the response's subagents.
    fn subagent_name(&self, call_id: &str) -> String {
        if let Some(profile) = self
            .subagent_report(call_id)
            .and_then(|report| report.profile)
        {
            return profile;
        }
        let siblings = self.sibling_subagents(call_id);
        match siblings.iter().position(|call| call.id == call_id) {
            Some(index) if siblings.len() > 1 => format!("Subagent {}", index + 1),
            _ => "Subagent".to_owned(),
        }
    }

    // ----- the cards in the transcript -----------------------------------------------

    /// The subagent calls of the response in row `row`, as cards in a "Subagents" frame,
    /// with any questions for them below.
    pub(super) fn render_subagent_group(
        &self,
        row: usize,
        calls: &[ToolCall],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let states: Vec<SubagentState> = calls
            .iter()
            .map(|call| self.subagent_state(call, cx))
            .collect();
        let running = states.iter().filter(|state| state.active).count();
        let summary = match (calls.len(), running) {
            (1, 0) => String::new(),
            (count, 0) => format!("{count} tasks"),
            (count, running) => format!("{running} of {count} running"),
        };
        let cards = calls
            .iter()
            .zip(states)
            .enumerate()
            .map(|(index, (call, state))| self.render_subagent_card(row, index, call, state, cx))
            .collect::<Vec<_>>();
        let approvals = calls
            .iter()
            .filter_map(|call| {
                let approval = self.render_approval(&call.id, cx)?;
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(colors.warning)
                        .overflow_hidden()
                        .child(
                            div()
                                .px_3()
                                .pt_2()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(self.subagent_name(&call.id)),
                        )
                        .child(approval),
                )
            })
            .collect::<Vec<_>>();
        div()
            .debug_selector(|| "subagents-group".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(px(8.))
            .border_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .text_size(px(12.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Subagents"))
                    .child(div().text_color(colors.text_muted).child(summary)),
            )
            .child(div().flex().flex_wrap().gap_2().children(cards))
            .children(approvals)
            .into_any_element()
    }

    fn render_subagent_card(
        &self,
        row: usize,
        index: usize,
        call: &ToolCall,
        state: SubagentState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let mono = cx.theme().metrics.mono_font.clone();
        let report = self.subagent_report(&call.id);
        let task = call.arguments["task"].as_str().unwrap_or_default().trim();
        let shown = self.subagent_tabs.get(self.subagent_tab) == Some(&call.id);
        let log = self.change_log();
        let changed = !log.tool_changes(&call.id).is_empty();
        let reverted = changed && log.tool_reverted(&call.id);
        let revertible = changed && !reverted && !log.tool_revert_targets(&call.id).is_empty();
        let files = self.subagent_files(&call.id);
        let model = report.as_ref().map(|report| {
            let model = model_label(&report.model, false);
            if report.writes {
                format!("{model} · can edit & run")
            } else {
                model
            }
        });
        // While it works: what it does now; then what the run took.
        let detail: Option<AnyElement> = report.as_ref().and_then(|report| {
            if state.active {
                let now = report
                    .activity
                    .as_ref()
                    .map(|activity| activity.text.clone())
                    .or_else(|| {
                        report
                            .steps
                            .last()
                            .map(|step| format!("{} {}", step.tool, step.target))
                    })?;
                Some(
                    div()
                        .debug_selector(|| "subagent-activity".into())
                        .min_w_0()
                        .truncate()
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .text_color(colors.text_muted)
                        .child(expand_tabs(&now, TAB_WIDTH).into_owned())
                        .into_any_element(),
                )
            } else {
                subagent_stats(report).map(|stats| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(colors.text_muted)
                        .child(stats)
                        .into_any_element()
                })
            }
        });
        let changes = (!files.is_empty()).then(|| {
            let added: usize = files.iter().map(|file| file.added).sum();
            let removed: usize = files.iter().map(|file| file.removed).sum();
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(11.))
                .child(
                    div()
                        .text_color(colors.text_muted)
                        .child(match files.len() {
                            1 => "1 file".to_owned(),
                            count => format!("{count} files"),
                        }),
                )
                .child(div().text_color(colors.success).child(format!("+{added}")))
                .child(div().text_color(colors.error).child(format!("−{removed}")))
                .when(reverted, |line| {
                    line.child(
                        div()
                            .debug_selector(|| "tool-reverted".into())
                            .text_color(colors.text_muted)
                            .child("· reverted"),
                    )
                })
        });
        let dot = div()
            .size(px(7.))
            .flex_shrink_0()
            .rounded_full()
            .bg(state.color);
        let dot = if state.active {
            dot.with_animation(
                ElementId::Name(format!("subagent-dot-{}", call.id).into()),
                Animation::new(Duration::from_millis(1200)).repeat(),
                |dot, t| dot.opacity(0.35 + 0.65 * (t * std::f32::consts::PI).sin()),
            )
            .into_any_element()
        } else {
            dot.into_any_element()
        };
        let call_id = call.id.clone();
        let open_id = call.id.clone();
        div()
            .id(ElementId::Name(format!("subagent-card-{}", call.id).into()))
            .debug_selector(move || format!("subagent-card-{index}"))
            .flex_grow(1.)
            .flex_basis(px(CARD_MIN_WIDTH))
            .min_w(px(CARD_MIN_WIDTH))
            .flex()
            .flex_col()
            .gap_1()
            .px_2p5()
            .py_2()
            .rounded(px(6.))
            .border_1()
            .border_color(if shown { colors.accent } else { colors.border })
            .bg(colors.surface)
            .cursor_pointer()
            .hover(|s| s.bg(colors.surface_hover))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .min_w_0()
                    .child(dot)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.))
                            .child(self.subagent_name(&call.id)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .text_color(state.color)
                            .child(state.label),
                    )
                    .child(div().flex_1())
                    .when(changed, |header| {
                        let id = call.id.clone();
                        header.child(
                            icon_button(
                                ElementId::Name(format!("open-diff-{id}").into()),
                                ICON_OPEN_DIFF,
                                "Open diff",
                                cx,
                            )
                            .debug_selector(|| "tool-open-diff".into())
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.open_subagent_diff(&id, 0, cx);
                                },
                            )),
                        )
                    })
                    .when(revertible, |header| {
                        let id = call.id.clone();
                        header.child(
                            icon_button(
                                ElementId::Name(format!("revert-tool-{id}").into()),
                                ICON_REVERT,
                                "Revert the subagent's changes",
                                cx,
                            )
                            .debug_selector(|| "tool-revert".into())
                            .when(self.is_busy(), |button| {
                                button.opacity(0.4).cursor(gpui::CursorStyle::Arrow)
                            })
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    if !this.is_busy() {
                                        this.revert_tool_call(&id, window, cx);
                                    }
                                },
                            )),
                        )
                    })
                    .when(state.active, |header| {
                        let id = call_id.clone();
                        header.child(
                            ghost_button(
                                ElementId::Name(format!("cancel-subagent-{id}").into()),
                                "Cancel",
                                cx,
                            )
                            .debug_selector(|| "subagent-cancel".into())
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.cancel_subagent(&id);
                                },
                            )),
                        )
                    }),
            )
            .when(!task.is_empty(), |card| {
                card.child(
                    div()
                        .text_size(px(12.))
                        .line_clamp(2)
                        .child(task.to_owned()),
                )
            })
            .children(model.map(|model| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(colors.text_muted)
                    .child(model)
            }))
            .children(detail)
            .children(changes)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_subagent_run(&open_id, cx);
                this.list_state.remeasure_items(row..row + 1);
            }))
            .into_any_element()
    }

    // ----- the side panel ------------------------------------------------------------

    /// The side panel: a tab per opened subagent run, the shown run's summary and what
    /// it did.
    pub(super) fn render_subagent_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let active = self.subagent_tabs.get(self.subagent_tab)?.clone();
        let colors = cx.theme().colors.clone();
        let tabs = self
            .subagent_tabs
            .iter()
            .enumerate()
            .map(|(index, call_id)| {
                let selected = index == self.subagent_tab;
                let call = self
                    .sibling_subagents(call_id)
                    .into_iter()
                    .find(|call| &call.id == call_id);
                let state = call.as_ref().map(|call| self.subagent_state(call, cx));
                let task = call
                    .as_ref()
                    .and_then(|call| call.arguments["task"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                div()
                    .id(id("subagent-tab", index))
                    .debug_selector(move || format!("subagent-tab-{index}"))
                    .group(SharedString::from(format!("subagent-tab-{index}")))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .max_w(px(200.))
                    .pl_2()
                    .pr_1()
                    .border_r_1()
                    .border_color(colors.border)
                    .cursor_pointer()
                    .text_size(px(12.))
                    .when(selected, |tab| tab.bg(colors.background))
                    .when(!selected, |tab| {
                        tab.text_color(colors.text_muted)
                            .hover(|s| s.bg(colors.surface_hover))
                    })
                    .children(state.map(|state| {
                        div()
                            .size(px(6.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(state.color)
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(format!("{} · {task}", self.subagent_name(call_id))),
                    )
                    .child(
                        div()
                            .id(id("close-subagent-tab", index))
                            .debug_selector(move || format!("subagent-tab-close-{index}"))
                            .flex_shrink_0()
                            .w(px(16.))
                            .text_center()
                            .rounded(px(3.))
                            .text_color(colors.text_muted)
                            .hover(|s| s.bg(colors.surface_hover).text_color(colors.text))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_subagent_run(index, cx);
                            })),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.subagent_tab = index;
                        this.subagent_scroll.scroll_to_bottom();
                        cx.notify();
                    }))
            })
            .collect::<Vec<_>>();
        let log = self.subagent_run_log(&active);
        // Follow a live run while the view is at its end.
        if log.as_ref().is_some_and(|log| !log.done) {
            let max = self.subagent_scroll.max_offset().y;
            let offset = -self.subagent_scroll.offset().y;
            if max - offset < px(24.) {
                self.subagent_scroll.scroll_to_bottom();
            }
        }
        let body: Vec<AnyElement> = match &log {
            Some(log) => self.render_run(&active, log, cx),
            None => self.render_run_fallback(&active, cx).into_iter().collect(),
        };
        let selection = self.subagent_selection.clone();
        Some(
            div()
                .id("subagent-panel")
                .debug_selector(|| "subagent-panel".into())
                .key_context("SubagentRun")
                .track_focus(&self.subagent_focus)
                .w(px(PANEL_WIDTH))
                .h_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .bg(colors.surface)
                .border_l_1()
                .border_color(colors.border)
                .on_action(cx.listener(
                    |this, _: &gpui_elements::editable_text::actions::Copy, window, cx| {
                        if this.subagent_selection.is_focused(window)
                            && let Some(text) = this.subagent_selection.selected_text()
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            cx.stop_propagation();
                        }
                    },
                ))
                .child(crate::ui::on_window_mouse(
                    {
                        let selection = selection.clone();
                        move |event, phase, window, _| {
                            if phase == DispatchPhase::Bubble {
                                selection.extend_at(event.position, window);
                            }
                        }
                    },
                    move |event, phase, _, _| {
                        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                            selection.end_drag();
                        }
                    },
                ))
                .child(
                    div()
                        .h(px(34.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .id("subagent-tabs")
                                .h_full()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .overflow_x_scroll()
                                .children(tabs),
                        )
                        .child(
                            ghost_button("close-subagent-panel", "Close", cx)
                                .debug_selector(|| "subagent-panel-close".into())
                                .mx_1()
                                .flex_shrink_0()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.subagent_tabs.clear();
                                    this.subagent_tab = 0;
                                    cx.notify();
                                })),
                        ),
                )
                .child(self.render_run_summary(&active, cx))
                .child(
                    div()
                        .id("subagent-run")
                        .debug_selector(|| "subagent-run".into())
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.subagent_scroll)
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .children(body),
                )
                .into_any_element(),
        )
    }

    /// The shown run's model, what it took and the files it changed.
    fn render_run_summary(&self, call_id: &str, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let report = self.subagent_report(call_id);
        let model = report.as_ref().map(|report| {
            let model = match &report.profile {
                Some(profile) => format!("{profile} · {}", model_label(&report.model, true)),
                None => model_label(&report.model, true),
            };
            if report.writes {
                format!("{model} · can edit files and run commands")
            } else {
                model
            }
        });
        let stats = report.as_ref().and_then(subagent_stats);
        div()
            .debug_selector(|| "subagent-run-summary".into())
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .children(model.map(|model| div().text_color(colors.text_muted).child(model)))
            .children(stats.map(|stats| div().text_color(colors.text_muted).child(stats)))
            .children(self.render_subagent_changed_files(call_id, cx))
            .into_any_element()
    }

    /// A run with no transcript (recorded before transcripts were kept, or lost): its
    /// card's summary and conclusion.
    fn render_run_fallback(&self, call_id: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let row = self.transcript.row_of_tool(call_id)?;
        let call = self
            .sibling_subagents(call_id)
            .into_iter()
            .find(|call| call.id == call_id)?;
        let state = self.transcript.tool(call_id)?;
        let report = self.subagent_report(call_id)?;
        let output = self
            .transcript
            .thread_output(call_id)
            .unwrap_or(&state.output)
            .to_owned();
        Some(self.render_subagent_body(row, &call, &output, &report, cx))
    }

    /// What the subagent did, like the main transcript: its task, then each response
    /// with its thinking, text and tool calls (with their results).
    fn render_run(&self, parent: &str, log: &RunLog, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.theme().colors.clone();
        let results: HashMap<&str, &ToolResultMessage> = log
            .messages
            .iter()
            .filter_map(AgentMessage::as_tool_result)
            .map(|result| (result.tool_call_id.as_str(), result))
            .collect();
        let mut items = Vec::new();
        for (index, message) in log.messages.iter().enumerate() {
            match message {
                AgentMessage::Llm(Message::User(user)) => {
                    let text: String = user
                        .content
                        .iter()
                        .filter_map(zp_ai::UserContent::as_text)
                        .collect::<Vec<_>>()
                        .join("\n");
                    items.push(
                        div()
                            .debug_selector(|| "subagent-run-task".into())
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.))
                            .bg(colors.code_background)
                            .text_size(px(12.))
                            .text_color(colors.text_muted)
                            .whitespace_normal()
                            .child(text.trim().to_owned())
                            .into_any_element(),
                    );
                }
                AgentMessage::Llm(Message::Assistant(response)) => {
                    items.push(
                        self.render_run_response(parent, index, response, &results, log, false, cx),
                    );
                }
                _ => {}
            }
        }
        if let Some(streaming) = &log.streaming {
            items.push(self.render_run_response(
                parent,
                log.messages.len(),
                streaming,
                &results,
                log,
                true,
                cx,
            ));
        } else if !log.done
            && log.running.is_empty()
            && self
                .subagent_report(parent)
                .is_some_and(|report| report.status.is_active())
        {
            items.push(
                div()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .italic()
                    .child("Working…")
                    .into_any_element(),
            );
        }
        items
    }

    #[allow(clippy::too_many_arguments)]
    fn render_run_response(
        &self,
        parent: &str,
        index: usize,
        response: &AssistantMessage,
        results: &HashMap<&str, &ToolResultMessage>,
        log: &RunLog,
        streaming: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let style = MarkdownStyle::from_theme(cx);
        let mut column = div().flex().flex_col().gap_2();
        let last = response.content.len().saturating_sub(1);
        for (block, content) in response.content.iter().enumerate() {
            let growing = streaming && block == last;
            column = match content {
                AssistantContent::Text(text) if text.text.trim().is_empty() => column,
                AssistantContent::Text(text) => {
                    let blocks = self.parsed_markdown(&text.text, growing);
                    let mut ids = IdGen::new(
                        format!("run-md-{parent}-{index}"),
                        (index, block),
                        self.subagent_selection.clone(),
                    );
                    column.child(render_markdown(&blocks, &style, &mut ids))
                }
                AssistantContent::Thinking(thinking) if thinking.thinking.trim().is_empty() => {
                    column
                }
                AssistantContent::Thinking(thinking) => column.child(self.render_run_thinking(
                    &format!("{parent}/{index}/{block}"),
                    thinking.thinking.trim(),
                    growing,
                    cx,
                )),
                AssistantContent::ToolCall(call) => column.child(self.render_run_tool(
                    parent,
                    call,
                    results.get(call.id.as_str()).copied(),
                    log,
                    cx,
                )),
            };
        }
        if !streaming
            && matches!(
                response.stop_reason,
                StopReason::Error | StopReason::Aborted
            )
        {
            let aborted = response.stop_reason == StopReason::Aborted;
            let text = if aborted {
                "Stopped.".into()
            } else {
                let detail = response
                    .error_message
                    .as_deref()
                    .unwrap_or("request failed");
                wrappable_error(&format!("Error: {detail}"))
            };
            column = column.child(
                div()
                    .text_size(px(12.))
                    .whitespace_normal()
                    .text_color(if aborted {
                        colors.text_muted
                    } else {
                        colors.error
                    })
                    .child(text),
            );
        }
        column.into_any_element()
    }

    fn render_run_thinking(
        &self,
        key: &str,
        text: &str,
        live: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let key = format!("run-thinking/{key}");
        let expanded = self
            .run_expanded
            .get(&key)
            .copied()
            .unwrap_or_else(|| AppSettings::transcript(cx).thinking().expanded(live));
        let openness = self.disclosures.openness(key.clone(), expanded, cx);
        let body = collapsible(&openness, || {
            Some(
                div()
                    .pt_1()
                    .pl_3()
                    .border_l_2()
                    .border_color(colors.border)
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .whitespace_normal()
                    .child(expand_tabs(text, TAB_WIDTH).into_owned())
                    .into_any_element(),
            )
        });
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(ElementId::Name(key.clone().into()))
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .italic()
                    .cursor_pointer()
                    .child(disclosure_icon(
                        openness.value,
                        colors.text_muted,
                        (&ui_font(), px(12.)),
                        cx,
                    ))
                    .child(if live { "Thinking…" } else { "Thinking" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_expanded.insert(key.clone(), !expanded);
                        cx.notify();
                    })),
            )
            .children(body)
            .into_any_element()
    }

    /// A tool call of the subagent: its arguments and status, opening to its output or,
    /// for file changes, its diff.
    fn render_run_tool(
        &self,
        parent: &str,
        call: &ToolCall,
        result: Option<&ToolResultMessage>,
        log: &RunLog,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let mono = cx.theme().metrics.mono_font.clone();
        let key = format!("run-tool/{parent}/{}", call.id);
        let partial = log.running.get(&call.id);
        let (status, status_color) = match (result, partial) {
            (Some(result), _) if result.is_error => ("failed", colors.error),
            (Some(_), _) => ("done", colors.success),
            (None, Some(_)) => ("running…", colors.accent),
            (None, None) if !log.done => ("pending", colors.text_muted),
            (None, None) => ("stopped", colors.text_muted),
        };
        let running = result.is_none() && partial.is_some();
        let change = result
            .filter(|result| !result.is_error)
            .and_then(|result| result.details.as_ref())
            .and_then(RecordedChange::from_details);
        let display = AppSettings::transcript(cx);
        let kind = if change.is_some() || matches!(call.name.as_str(), "edit" | "write") {
            display.file_edits()
        } else if call.name == "bash" {
            display.commands()
        } else {
            display.other_tools()
        };
        let failed = result.is_some_and(|result| result.is_error);
        let expanded = self
            .run_expanded
            .get(&key)
            .copied()
            .unwrap_or_else(|| failed || kind.expanded(running));
        let openness = self.disclosures.openness(key.clone(), expanded, cx);
        let body = collapsible(&openness, || {
            if let Some(change) = &change
                && let Ok(diff) = &*self.tool_diff(&key, change)
            {
                let colors = DiffColors::of(cx);
                let hidden = diff.rows.len().saturating_sub(INLINE_DIFF_ROWS);
                return Some(
                    div()
                        .border_t_1()
                        .border_color(cx.theme().colors.border)
                        .bg(cx.theme().colors.code_background)
                        .children(diff.rows.iter().take(INLINE_DIFF_ROWS).map(|row| {
                            render_unified_row(row, &colors, Gutters::estimate(&diff.diff), None)
                        }))
                        .when(hidden > 0, |rows| {
                            rows.child(
                                div()
                                    .px_3()
                                    .py_0p5()
                                    .text_size(px(12.))
                                    .text_color(cx.theme().colors.text_muted)
                                    .child(format!("… {hidden} more lines")),
                            )
                        })
                        .into_any_element(),
                );
            }
            let output: String = match (result, partial) {
                (Some(result), _) => result
                    .content
                    .iter()
                    .filter_map(zp_ai::UserContent::as_text)
                    .collect::<Vec<_>>()
                    .join("\n"),
                (None, Some(partial)) => partial.clone(),
                (None, None) => String::new(),
            };
            Some(run_tool_output(call, &output, result.is_some(), failed, cx))
        });
        let toggle_key = key.clone();
        div()
            .debug_selector(|| "subagent-run-tool".into())
            .flex()
            .flex_col()
            .rounded(px(6.))
            .border_1()
            .border_color(if failed { colors.error } else { colors.border })
            .overflow_hidden()
            .child(
                div()
                    .id(ElementId::Name(key.into()))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2p5()
                    .py_1()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.surface_hover))
                    .child(disclosure_icon(
                        openness.value,
                        colors.text_muted,
                        (&ui_font(), px(12.)),
                        cx,
                    ))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(call.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono)
                            .text_size(px(11.))
                            .text_color(colors.text_muted)
                            .child(
                                expand_tabs(
                                    &zp_tools::describe_call(&call.name, &call.arguments, 160),
                                    TAB_WIDTH,
                                )
                                .into_owned(),
                            ),
                    )
                    .child(match &change {
                        Some(change) => div()
                            .flex_shrink_0()
                            .flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_color(colors.success)
                                    .child(format!("+{}", change.added)),
                            )
                            .child(
                                div()
                                    .text_color(colors.error)
                                    .child(format!("−{}", change.removed)),
                            ),
                        None => div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .text_color(status_color)
                            .child(status),
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_expanded.insert(toggle_key.clone(), !expanded);
                        cx.notify();
                    })),
            )
            .children(body)
            .into_any_element()
    }
}

/// A run's model as shown: another harness's marked as external (`agy/<model>`).
fn model_label(model: &str, full: bool) -> String {
    match model.strip_prefix("agy/") {
        Some(model) => format!("{model} (agy · external)"),
        None if full => model.to_owned(),
        None => crate::ui::model_display_name(model).to_owned(),
    }
}

/// A tool's output in the run: the first (or, for commands, last) lines.
fn run_tool_output(
    call: &ToolCall,
    output: &str,
    finished: bool,
    failed: bool,
    cx: &Context<ConversationView>,
) -> AnyElement {
    let colors = cx.theme().colors.clone();
    let lines: Vec<&str> = output.lines().collect();
    let (shown, note) = if lines.len() <= OUTPUT_PREVIEW_LINES {
        (lines.join("\n"), None)
    } else if call.name == "bash" {
        let hidden = lines.len() - OUTPUT_PREVIEW_LINES;
        (
            lines[hidden..].join("\n"),
            Some(format!("… {hidden} earlier lines")),
        )
    } else {
        (
            lines[..OUTPUT_PREVIEW_LINES].join("\n"),
            Some(format!(
                "… {} more lines",
                lines.len() - OUTPUT_PREVIEW_LINES
            )),
        )
    };
    let tab_width = if call.name == "bash" {
        TERMINAL_TAB_WIDTH
    } else {
        TAB_WIDTH
    };
    let shown = expand_tabs(&shown, tab_width).into_owned();
    let empty = shown.trim().is_empty();
    let read = call.name == "read" && finished && !failed;
    div()
        .px_2p5()
        .py_1p5()
        .border_t_1()
        .border_color(colors.border)
        .bg(colors.code_background)
        .font_family(cx.theme().metrics.mono_font.clone())
        .text_size(px(11.))
        .when(call.name == "bash", |this| {
            this.children(
                note.clone()
                    .map(|note| div().text_color(colors.text_muted).child(note)),
            )
        })
        .child(if empty {
            div()
                .text_color(colors.text_muted)
                .child(if finished { "(no output)" } else { "…" })
        } else if read {
            div().child(styled_file_text(call, shown, cx.theme().is_dark))
        } else {
            div()
                .when(failed, |this| this.text_color(colors.error))
                .child(shown)
        })
        .when(call.name != "bash", |this| {
            this.children(note.map(|note| div().text_color(colors.text_muted).child(note)))
        })
        .into_any_element()
}

/// Only calls that start a task own a card. Later thread operations update it.
pub(super) fn is_card(name: &str) -> bool {
    matches!(name, TOOL_NAME | SPAWN_AGENT_TOOL)
}

/// Whether the transcript row's subagent calls are shown as a group (from the first).
pub(super) fn first_subagent_block(message: &AssistantMessage) -> Option<usize> {
    message.content.iter().position(
        |content| matches!(content, AssistantContent::ToolCall(call) if is_card(&call.name)),
    )
}
