//! Rendering of the conversation: transcript rows, tool cards and the composer.

use std::borrow::Cow;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Datelike as _, Local, TimeZone as _};
use gpui::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, ClipboardItem, Context, DispatchPhase,
    Div, ElementId, FontWeight, IntoElement, MouseButton, Render, Rgba, SharedString, StyledText,
    Window, anchored, canvas, deferred, div, ease_out_quint, linear_color_stop, linear_gradient,
    list, point, prelude::*, px, relative, svg,
};
use gpui_elements::editable_text::{text_area, text_input};
use regex::{Captures, Regex};
use serde_json::Value;
use zp_ai::{AssistantContent, StopReason, ToolCall};
use zp_core::changes::{RevertStatus, Scope};
use zp_core::checkpoint::RecordedChange;

use super::disclosure::collapsible;
use super::files::TurnChangeFile;
use super::permissions::permission_mode_color;
use super::progress::format_elapsed;
use super::transcript::{Row, ToolStatus};
use super::{COMPOSER_CARD_RADIUS, ConversationView, Picker};
use crate::actions::KEY_SEND;
use crate::diff_view::{DiffColors, Gutters, render_unified_row};
use crate::markdown::{IdGen, MarkdownStyle, render_markdown};
use crate::selectable_text::SelectableText;
use crate::store::AppSettings;
use crate::theme::ActiveTheme;
use crate::ui::{
    TAB_WIDTH, TERMINAL_TAB_WIDTH, baseline_shift, disclosure_icon, expand_tabs,
    model_display_name, ui_font,
};
use zp_core::settings::BlockDisplay;
use zp_core::subagents::Status as SubagentStatus;

/// Readable width of the transcript and composer.
const CONTENT_WIDTH: f32 = 820.0;
/// Lines of tool output shown in an expanded card.
pub(super) const OUTPUT_PREVIEW_LINES: usize = 30;
/// Limits the work of drawing a streamed file preview, including long single lines.
const LIVE_FILE_PREVIEW_BYTES: usize = 8 * 1024;
/// Lines of a subagent's conclusion shown before "Show all".
const SUBAGENT_PREVIEW_LINES: usize = 24;

pub(super) fn styled_file_text(call: &ToolCall, text: String, dark: bool) -> StyledText {
    let path = call.arguments["path"].as_str();
    let highlights = crate::markdown::highlight::highlight(path, &text, dark);
    let styled = StyledText::new(text);
    match highlights {
        Some(highlights) => styled.with_highlights(highlights.iter().cloned()),
        None => styled,
    }
}

/// Text the model has sent so far, including the original block while it is still
/// supplying the replacement or when the edit removes it.
fn live_file_text(call: &ToolCall) -> Option<(Cow<'_, str>, bool)> {
    if call.name == "write" {
        return call.arguments["content"]
            .as_str()
            .map(|text| (text.into(), false));
    }
    fn replacement(edits: &Value) -> Option<(&str, bool)> {
        let edit = edits
            .as_array()
            .and_then(|edits| edits.last())
            .unwrap_or(edits);
        edit["newText"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| (text, false))
            .or_else(|| edit["oldText"].as_str().map(|text| (text, true)))
    }
    let edits = &call.arguments["edits"];
    if let Some(json) = edits.as_str() {
        let parsed = zp_ai::partial_json::parse_partial_json(json);
        if let Some((text, original)) = parsed.as_ref().and_then(replacement) {
            return Some((text.to_owned().into(), original));
        }
    }
    replacement(edits)
        .or_else(|| replacement(&call.arguments))
        .map(|(text, original)| (text.into(), original))
}

fn live_preview_tail(text: &str) -> (&str, bool) {
    let start = text.ceil_char_boundary(text.len().saturating_sub(LIVE_FILE_PREVIEW_BYTES));
    let text = &text[start..];
    if let Some(earlier) = text
        .rsplitn(OUTPUT_PREVIEW_LINES + 1, '\n')
        .nth(OUTPUT_PREVIEW_LINES)
    {
        return (&text[earlier.len() + 1..], true);
    }
    (text, start > 0)
}

/// What a finished subagent took: time, model requests, tokens and cost, leaving out
/// what is zero.
pub(super) fn subagent_stats(report: &zp_core::subagents::Report) -> Option<String> {
    let usage = &report.usage;
    let tokens = usage.input + usage.output + usage.cache_read + usage.cache_write;
    let mut parts = Vec::new();
    if report.elapsed_ms >= 1000 {
        parts.push(format_elapsed(report.elapsed_ms / 1000));
    }
    match report.model_requests {
        0 => {}
        1 => parts.push("1 model request".to_owned()),
        count => parts.push(format!("{count} model requests")),
    }
    match report.step_count {
        0 => {}
        1 => parts.push("1 tool call".to_owned()),
        count => parts.push(format!("{count} tool calls")),
    }
    if tokens > 0 {
        parts.push(format!("{} tokens", crate::ui::format_tokens(tokens)));
    }
    if usage.cost > 0. {
        parts.push(format!("${:.4}", usage.cost));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Tool calls of a running subagent shown in its card (the latest).
const SUBAGENT_LIVE_STEPS: usize = 3;

/// Diff rows shown under a tool card.
pub(super) const INLINE_DIFF_ROWS: usize = 40;
/// Changed files initially shown in a completed answer.
const TURN_FILE_PREVIEW: usize = 3;
/// Models listed at once in the picker.
pub(super) const PICKER_LIMIT: usize = 200;
/// Start of the toggle key of a compaction summary, followed by its row.
pub(super) const COMPACTION_KEY_PREFIX: &str = "compaction-";

pub(super) fn id(name: impl Into<SharedString>, index: usize) -> ElementId {
    ElementId::NamedInteger(name.into(), index as u64)
}

/// Centers content at the readable width.
fn centered(content: impl IntoElement) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .justify_center()
        .px_4()
        .child(div().w_full().max_w(px(CONTENT_WIDTH)).child(content))
}

/// Gives compact JSON and request IDs soft break points in the displayed error.
pub(super) fn wrappable_error(text: &str) -> SharedString {
    const CHUNK_LENGTH: usize = 12;
    static LONG_RUN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"[!-~]{{{},}}", CHUNK_LENGTH + 1)).unwrap());

    LONG_RUN
        .replace_all(&expand_tabs(text, TAB_WIDTH), |captures: &Captures<'_>| {
            let run = &captures[0];
            let mut wrapped = String::new();
            for start in (0..run.len()).step_by(CHUNK_LENGTH) {
                if start > 0 {
                    wrapped.push('\u{200b}');
                }
                wrapped.push_str(&run[start..(start + CHUNK_LENGTH).min(run.len())]);
            }
            wrapped
        })
        .into_owned()
        .into()
}

/// How far a popover rises, and the session tree slides in, as they open.
const POPOVER_RISE: f32 = 4.;
const TREE_SLIDE: f32 = 24.;

/// The opening of a popover or panel: quick, slowing to a stop.
fn popover_animation() -> Animation {
    Animation::new(Duration::from_millis(150)).with_easing(ease_out_quint())
}

/// Height of the fade above the floating composer.
const COMPOSER_FADE: f32 = 24.0;
/// Height of the line under a message (actions or the working indicator).
const ACTION_SIZE: f32 = 22.0;
const ICON_COPY: &[u8] = include_bytes!("../../../../assets/icons/copy.svg");
const ICON_CHECK: &[u8] = include_bytes!("../../../../assets/icons/check.svg");
const ICON_EDIT: &[u8] = include_bytes!("../../../../assets/icons/pencil.svg");
const ICON_BRANCH: &[u8] = include_bytes!("../../../../assets/icons/git-branch.svg");
const ICON_FORK: &[u8] = include_bytes!("../../../../assets/icons/square-arrow-out-up-right.svg");
pub(super) const ICON_REVERT: &[u8] = include_bytes!("../../../../assets/icons/undo-2.svg");
pub(super) const ICON_OPEN_DIFF: &[u8] = include_bytes!("../../../../assets/icons/maximize-2.svg");
const ICON_DROPDOWN: &[u8] = include_bytes!("../../../../assets/icons/triangle-down.svg");

fn format_message_time(timestamp: i64, now: DateTime<Local>) -> Option<String> {
    let time = Local.timestamp_millis_opt(timestamp).single()?;
    let format = if time.date_naive() == now.date_naive() {
        "%H:%M"
    } else if time.year() == now.year() {
        "%-d %b %H:%M"
    } else {
        "%-d %b %Y %H:%M"
    };
    Some(time.format(format).to_string())
}

fn turn_line_counts(added: usize, removed: usize, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex()
        .flex_shrink_0()
        .gap_1p5()
        .font_family(theme.metrics.mono_font.clone())
        .text_size(px(11.))
        .child(
            div()
                .text_color(theme.colors.success)
                .child(format!("+{added}")),
        )
        .child(
            div()
                .text_color(theme.colors.error)
                .child(format!("−{removed}")),
        )
}

pub(super) fn picker_checkmark(selected: bool, color: Rgba) -> Div {
    div().size(px(12.)).flex_shrink_0().when(selected, |slot| {
        slot.child(svg().data(ICON_CHECK).size_full().text_color(color))
    })
}

/// A small square button showing an icon, with a tooltip.
pub(super) fn icon_button(
    element_id: impl Into<ElementId>,
    icon: &'static [u8],
    label: &'static str,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let colors = cx.theme().colors.clone();
    div()
        .id(element_id)
        .size(px(ACTION_SIZE))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(colors.surface_hover))
        .tooltip(crate::ui::tooltip(label))
        .child(svg().data(icon).size(px(13.)).text_color(colors.text_muted))
}

pub(super) fn ghost_button(
    element_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    ghost_button_with_color(element_id, label, None, cx)
}

fn ghost_button_with_color(
    element_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    color: Option<Rgba>,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let colors = &cx.theme().colors;
    div()
        .id(element_id)
        .px_2()
        .py_0p5()
        .rounded(px(4.))
        .text_size(px(12.))
        .text_color(color.unwrap_or(colors.text_muted))
        .cursor_pointer()
        .hover(|s| {
            s.bg(colors.surface_hover)
                .text_color(color.unwrap_or(colors.text))
        })
        .child(label.into())
}

impl ConversationView {
    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if ix >= self.transcript.len() {
            // Room for the floating composer at the end.
            return div()
                .h(px(self.composer_height.get() + COMPOSER_FADE))
                .into_any_element();
        }
        let row = self.transcript.rows().get(ix);
        let content = match &row {
            Some(Row::User { .. }) if self.editing().is_some_and(|edit| edit.row == ix) => {
                self.render_user_editor(cx)
            }
            Some(Row::User {
                text,
                images,
                files,
                ..
            }) => self.render_user(ix, text, *images, files, cx),
            Some(Row::Assistant { .. }) => self.render_assistant(ix, cx),
            Some(Row::Notice { kind, text, .. }) if kind == zp_session::COMPACTION_SUMMARY_TYPE => {
                let colors = cx.theme().colors.clone();
                let key = format!("{COMPACTION_KEY_PREFIX}{ix}");
                let expanded = self.tool_expanded.get(&key).copied().unwrap_or(false);
                let openness = self.disclosures.openness(key.clone(), expanded, cx);
                let toggle_key = key.clone();
                let summary = collapsible(&openness, || {
                    let blocks = self.parsed_markdown(text, false);
                    let mut ids = IdGen::new(
                        format!("compaction-md-{ix}"),
                        (ix, 0),
                        self.text_selection.clone(),
                    );
                    let markdown =
                        render_markdown(&blocks, &MarkdownStyle::from_theme(cx), &mut ids);
                    Some(
                        div()
                            .px_3()
                            .pb_2()
                            .pt_1()
                            .border_t_1()
                            .border_color(colors.border)
                            .child(markdown)
                            .into_any_element(),
                    )
                });
                div()
                    .flex()
                    .flex_col()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.surface)
                    .child(
                        div()
                            .id(ElementId::Name(key.into()))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1p5()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(colors.text_muted)
                            .hover(|s| s.bg(colors.surface_hover))
                            .child(disclosure_icon(
                                openness.value,
                                colors.text_muted,
                                (&ui_font(), px(12.)),
                                cx,
                            ))
                            .child("Earlier messages were summarized to save context")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_tool(&toggle_key, ix, expanded, cx)
                            })),
                    )
                    .children(summary)
                    .into_any_element()
            }
            Some(Row::Notice { kind, text, .. }) if kind == zp_core::changes::FILE_RESTORE_TYPE => {
                let colors = &cx.theme().colors;
                div()
                    .flex()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .rounded(px(6.))
                    .bg(colors.surface)
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .child(div().text_color(colors.warning).child("↺"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(text.clone()),
                    )
                    .into_any_element()
            }
            Some(Row::Notice { kind, text, .. }) => {
                let colors = &cx.theme().colors;
                div()
                    .px_3()
                    .py_2()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(colors.border)
                    .text_color(colors.text_muted)
                    .italic()
                    .child(format!("[{kind}] {text}"))
                    .into_any_element()
            }
            None => div().into_any_element(),
        };
        let footer = row.and_then(|row| self.render_row_footer(ix, row, cx));
        let row = centered(
            div()
                .py_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(content)
                .children(footer)
                .children(self.render_temp_use(ix, cx))
                .children(self.render_turn_changes(ix, cx)),
        )
        .into_any_element();
        // A block opening or closing: draw it again next frame (rows on screen are
        // remeasured on every draw, so the row follows its height).
        if self.disclosures.take_animating() {
            window.request_animation_frame();
        }
        row
    }

    /// Whether row `ix` ends a turn (the next row is not part of the same answer).
    fn ends_turn(&self, ix: usize) -> bool {
        !matches!(
            self.transcript.rows().get(ix + 1),
            Some(Row::Assistant { .. })
        )
    }

    fn render_turn_changes(&self, row: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let changes = self.turn_changes_for_row(row)?;
        let colors = cx.theme().colors.clone();
        let scope = Scope::Group(changes.group);
        let count = if changes.files.len() == 1 {
            "1 file changed".to_owned()
        } else {
            format!("{} files changed", changes.files.len())
        };
        let header = div()
            .flex()
            .items_center()
            .child(
                div()
                    .id(id("turn-changes-open", row))
                    .debug_selector(|| "turn-changes-open".into())
                    .flex_1()
                    .min_w_0()
                    .min_h(px(38.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.surface_hover))
                    .tooltip(crate::ui::tooltip("View these file changes"))
                    .text_size(px(12.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text)
                            .child(count),
                    )
                    .when_some(changes.status.label(), |summary, label| {
                        summary.child(
                            div()
                                .debug_selector(|| "turn-changes-revert-status".into())
                                .text_color(colors.text_muted)
                                .child(label),
                        )
                    })
                    .child(turn_line_counts(changes.added, changes.removed, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_turn_diff(scope, None, cx);
                    })),
            )
            .when(changes.status != RevertStatus::Reverted, |summary| {
                summary.child(
                    div().px_2().flex_shrink_0().child(
                        icon_button(
                            id("turn-changes-revert", row),
                            ICON_REVERT,
                            "Revert these file changes",
                            cx,
                        )
                        .debug_selector(|| "turn-changes-revert".into())
                        .when(self.is_busy(), |button| {
                            button.opacity(0.4).cursor(gpui::CursorStyle::Arrow)
                        })
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if !this.is_busy() {
                                    this.revert(scope, None, window, cx);
                                }
                            },
                        )),
                    ),
                )
            });
        let expanded = self.turn_files_expanded.contains(&row);
        let hidden = changes.files.len().saturating_sub(TURN_FILE_PREVIEW);
        let mut files = div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(colors.border)
            .py_1()
            .children(
                changes
                    .files
                    .iter()
                    .take(TURN_FILE_PREVIEW)
                    .enumerate()
                    .map(|(index, file)| self.render_turn_file(scope, index, file, cx)),
            );
        if hidden > 0 {
            let label = if expanded {
                "Show fewer files".to_owned()
            } else if hidden == 1 {
                "Show 1 more file".to_owned()
            } else {
                format!("Show {hidden} more files")
            };
            files = files.child(
                div()
                    .id("turn-changes-toggle")
                    .debug_selector(|| "turn-changes-toggle".into())
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_1()
                    .text_size(px(11.))
                    .text_color(colors.text_muted)
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.surface_hover).text_color(colors.text))
                    .child(disclosure_icon(
                        if expanded { 1. } else { 0. },
                        colors.text_muted,
                        (&ui_font(), px(11.)),
                        cx,
                    ))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if expanded {
                            this.turn_files_expanded.remove(&row);
                        } else {
                            this.turn_files_expanded.insert(row);
                            this.list_state.pause_following_tail();
                        }
                        this.list_state.remeasure_items(row..row + 1);
                        cx.notify();
                    })),
            );
        }
        if expanded {
            files = files.children(
                changes
                    .files
                    .iter()
                    .enumerate()
                    .skip(TURN_FILE_PREVIEW)
                    .map(|(index, file)| self.render_turn_file(scope, index, file, cx)),
            );
        }
        Some(
            div()
                .id(id("turn-changes", row))
                .debug_selector(|| "turn-changes-summary".into())
                .mt_2()
                .flex()
                .flex_col()
                .rounded(px(6.))
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .overflow_hidden()
                .child(header)
                .child(files)
                .into_any_element(),
        )
    }

    fn render_turn_file(
        &self,
        scope: Scope,
        index: usize,
        file: &TurnChangeFile,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let colors = &cx.theme().colors;
        let path = file.path.clone();
        let display = self.display_path(&path);
        let (directory, name) = display.rsplit_once('/').unwrap_or(("", &display));
        div()
            .id(id("turn-changes-file", index))
            .debug_selector(move || format!("turn-changes-file-{index}"))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .text_size(px(12.))
            .text_color(colors.text)
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_hover))
            .tooltip(crate::ui::tooltip(display.clone()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w_full()
                            .truncate()
                            .child(name.to_owned()),
                    )
                    .when(!directory.is_empty(), |row| {
                        row.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(colors.text_muted)
                                .child(directory.to_owned()),
                        )
                    }),
            )
            .child(turn_line_counts(file.added, file.removed, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_turn_diff(scope, Some(&path), cx);
            }))
    }

    /// The line under a message with its timestamp, actions and live progress.
    fn render_row_footer(
        &self,
        ix: usize,
        row: &Row,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let last = ix + 1 == self.transcript.len();
        let is_user = match row {
            Row::User { .. } => true,
            Row::Assistant { .. } => false,
            Row::Notice { .. } => return None,
        };
        if !is_user && !self.ends_turn(ix) {
            return None;
        }
        let slot = div().h(px(ACTION_SIZE)).flex().items_center().gap_2();
        if self.editing().is_some_and(|edit| edit.row == ix) {
            return Some(slot.into_any_element());
        }
        let busy = self.is_busy();
        let show_progress = busy && last;
        let time_label = |timestamp| format_message_time(timestamp, Local::now());
        let label = match row {
            Row::User { sent_at, .. } => time_label(*sent_at),
            Row::Assistant {
                completion: Some(completion),
                ..
            } if !show_progress => time_label(completion.timestamp).map(|time| {
                if let Some(seconds) = completion.elapsed_seconds {
                    format!("{time} ({})", format_elapsed(seconds))
                } else {
                    time
                }
            }),
            _ => None,
        }
        .map(|label| {
            div()
                .debug_selector(move || format!("message-time-{ix}"))
                .text_size(px(11.))
                .text_color(cx.theme().colors.text_muted)
                .whitespace_nowrap()
                .child(label)
        });
        if show_progress {
            // Keep the timestamp in a standard-height slot beside the taller indicator.
            return Some(
                slot.h(px(38.))
                    .items_start()
                    .justify_between()
                    .child(self.progress.clone())
                    .children(
                        label.map(|label| {
                            div().h(px(ACTION_SIZE)).flex().items_center().child(label)
                        }),
                    )
                    .into_any_element(),
            );
        }
        let actions = if busy {
            None
        } else {
            self.render_row_actions(ix, row, cx)
        };
        let footer = if is_user {
            slot.justify_end().children(label).children(actions)
        } else {
            slot.children(actions).children(label)
        };
        Some(footer.into_any_element())
    }

    /// Icon buttons for a message: edit or branch, fork, copy.
    fn render_row_actions(
        &self,
        ix: usize,
        row: &Row,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        self.coding.as_ref()?;
        let (text, is_user) = match row {
            Row::User { text, .. } => (text.clone(), true),
            Row::Assistant { .. } => (self.transcript.assistant(ix)?.text(), false),
            Row::Notice { .. } => return None,
        };
        let mut bar = div().flex().items_center().gap_0p5();
        if !text.trim().is_empty() {
            let copied = self.copied_row == Some(ix);
            bar = bar.child(
                icon_button(
                    id("copy", ix),
                    if copied { ICON_CHECK } else { ICON_COPY },
                    if copied { "Copied" } else { "Copy" },
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    this.show_copied(ix, cx);
                })),
            );
        }
        if is_user {
            bar = bar.child(
                icon_button(id("edit", ix), ICON_EDIT, "Edit & Resend", cx).on_click(
                    cx.listener(move |this, _, window, cx| this.edit_and_resend(ix, window, cx)),
                ),
            );
        } else {
            bar = bar.child(
                icon_button(id("branch", ix), ICON_BRANCH, "Branch from here", cx).on_click(
                    cx.listener(move |this, _, window, cx| this.branch_from(ix, window, cx)),
                ),
            );
        }
        bar = bar.child(
            icon_button(id("fork", ix), ICON_FORK, "Fork to new tab", cx)
                .on_click(cx.listener(move |this, _, _, cx| this.fork_from(ix, cx))),
        );
        Some(bar)
    }

    /// A sent message being edited: the full width, with Cancel and Send.
    fn render_user_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(edit) = self.editing() else {
            return div().into_any_element();
        };
        let colors = cx.theme().colors.clone();
        div()
            .key_context("MessageEditor")
            .on_action(cx.listener(|this, _: &crate::actions::SubmitEdit, window, cx| {
                this.submit_edit(window, cx)
            }))
            .on_action(cx.listener(|this, _: &crate::actions::CancelEdit, window, cx| {
                this.cancel_edit(window, cx)
            }))
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .bg(colors.surface)
            .child(
                text_area("message-editor")
                    .state(edit.input.downgrade())
                    .caret_color(gpui::Hsla::from(colors.text))
                    .selection_color(gpui::Hsla::from(colors.accent).opacity(0.35))
                    .w_full()
                    .max_h(px(320.))
                    .overflow_y_scroll(),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.))
                            .text_color(colors.text_muted)
                            .child("Sending starts a new branch from here; the original stays in the session tree."),
                    )
                    .child(
                        ghost_button("edit-cancel", "Cancel", cx).on_click(cx.listener(
                            |this, _, window, cx| this.cancel_edit(window, cx),
                        )),
                    )
                    .child(
                        div()
                            .id("edit-send")
                            .px_3()
                            .py_0p5()
                            .rounded(px(4.))
                            .text_size(px(12.))
                            .bg(colors.accent)
                            .text_color(colors.accent_text)
                            .cursor_pointer()
                            .child("Send")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_edit(window, cx)
                            })),
                    ),
            )
            .into_any_element()
    }

    /// The user's message: a bubble as wide as its text, on the right.
    fn render_user(
        &self,
        row: usize,
        text: &str,
        images: usize,
        files: &[String],
        cx: &App,
    ) -> AnyElement {
        let colors = &cx.theme().colors;
        self.text_selection.begin_document(row, 0);
        let bubble = div()
            .max_w(relative(0.85))
            .flex()
            .flex_col()
            .gap_0p5()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .bg(colors.surface)
            .child(SelectableText::new(
                id("user-text", row),
                (row, 0, 0),
                expand_tabs(text, TAB_WIDTH).into_owned().into(),
                self.text_selection.clone(),
                "\n\n",
            ))
            .when(!files.is_empty(), |this| {
                this.child(
                    div()
                        .text_size(px(11.))
                        .text_color(colors.text_muted)
                        .child(format!("Attached: {}", files.join(", "))),
                )
            })
            .when(images > 0, |this| {
                this.child(
                    div()
                        .text_size(px(11.))
                        .text_color(colors.text_muted)
                        .child(format!("{images} image(s) attached")),
                )
            });
        div()
            .debug_selector(move || format!("user-message-{row}"))
            .flex()
            .justify_end()
            .child(bubble)
            .into_any_element()
    }

    fn render_assistant(&self, row: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(message) = self.transcript.assistant(row) else {
            return div().into_any_element();
        };
        let streaming = self.transcript.is_streaming(row);
        let colors = cx.theme().colors.clone();
        let style = MarkdownStyle::from_theme(cx);
        let mut column = div().flex().flex_col().gap_2();
        // Only the last block of a streaming message still changes.
        let growing = |block: usize| streaming && block + 1 == message.content.len();
        // The response's subagents show together, where the first one was called.
        let first_subagent = super::subagents::first_subagent_block(message);
        for (block, content) in message.content.iter().enumerate() {
            column = match content {
                AssistantContent::ToolCall(call) if super::subagents::is_card(&call.name) => {
                    if Some(block) == first_subagent {
                        let calls: Vec<ToolCall> = message
                            .tool_calls()
                            .filter(|call| super::subagents::is_card(&call.name))
                            .cloned()
                            .collect();
                        column.child(self.render_subagent_group(row, &calls, cx))
                    } else {
                        column
                    }
                }
                AssistantContent::Text(text) if text.text.trim().is_empty() => column,
                AssistantContent::Text(text) => {
                    let blocks = self.parsed_markdown(&text.text, growing(block));
                    let mut ids = IdGen::new(
                        format!("md-{row}-{block}"),
                        (row, block),
                        self.text_selection.clone(),
                    );
                    column.child(render_markdown(&blocks, &style, &mut ids))
                }
                AssistantContent::Thinking(thinking) => column.child(self.render_thinking(
                    row,
                    block,
                    &thinking.thinking,
                    self.transcript.thinking_is_running(row, block),
                    cx,
                )),
                AssistantContent::ToolCall(call) => {
                    let plan = self.transcript.tool(&call.id).filter(|state| {
                        call.name == zp_core::plan::SUBMIT_PLAN && state.status == ToolStatus::Done
                    });
                    if let Some(plan) = plan {
                        let blocks = self.parsed_markdown(&plan.output, false);
                        let mut ids = IdGen::new(
                            format!("plan-md-{row}-{block}"),
                            (row, block),
                            self.text_selection.clone(),
                        );
                        column.child(render_markdown(&blocks, &style, &mut ids))
                    } else {
                        column.child(self.render_tool(row, call, cx))
                    }
                }
            };
        }
        if !streaming && matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
            let aborted = message.stop_reason == StopReason::Aborted;
            let can_retry = self.transcript.failed_response() == Some(row) && !self.running;
            let error = if aborted {
                "Stopped.".into()
            } else {
                let detail = message.error_message.as_deref().unwrap_or("request failed");
                wrappable_error(&format!("Error: {detail}"))
            };
            column = column.child(
                div()
                    .debug_selector(|| "response-error".into())
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if aborted { colors.border } else { colors.error })
                    .child(
                        div()
                            .debug_selector(|| "response-error-text".into())
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(if aborted {
                                colors.text_muted
                            } else {
                                colors.error
                            })
                            .child(error),
                    )
                    .when(can_retry, |this| {
                        this.child(
                            ghost_button(id("retry", row), "Retry", cx)
                                .debug_selector(|| "response-error-retry".into())
                                .flex_shrink_0()
                                .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                        )
                    }),
            );
        }
        column.into_any_element()
    }

    fn render_thinking(
        &self,
        row: usize,
        block: usize,
        text: &str,
        live: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let expanded = self.thinking_is_expanded(row, block, cx);
        let text = text.trim();
        let openness = self
            .disclosures
            .openness(format!("thinking-{row}-{block}"), expanded, cx);
        let body = collapsible(&openness, || {
            (!text.is_empty()).then(|| {
                div()
                    .pt_1()
                    .child(
                        div()
                            .pl_3()
                            .border_l_2()
                            .border_color(colors.border)
                            .text_color(colors.text_muted)
                            .child(gpui::Text::new(
                                id(format!("thinking-text-{row}"), block),
                                expand_tabs(text, TAB_WIDTH).into_owned().into(),
                            )),
                    )
                    .into_any_element()
            })
        });
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(ElementId::NamedInteger(
                        format!("thinking-{row}").into(),
                        block as u64,
                    ))
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(colors.text_muted)
                    .italic()
                    .cursor_pointer()
                    .child(disclosure_icon(
                        openness.value,
                        colors.text_muted,
                        (&ui_font(), cx.theme().metrics.font_size),
                        cx,
                    ))
                    .child(if live { "Thinking…" } else { "Thinking" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_thinking_block(row, block, expanded, cx)
                    })),
            )
            .children(body)
            .into_any_element()
    }

    /// Whether a thinking block is expanded: the user's choice, else the settings.
    pub(crate) fn thinking_is_expanded(&self, row: usize, block: usize, cx: &App) -> bool {
        if let Some(expanded) = self.thinking_expanded.get(&(row, block)) {
            return *expanded;
        }
        self.open_while_in_progress(
            super::HeldBlock::Thinking { row, block },
            AppSettings::transcript(cx).thinking(),
            self.transcript.thinking_is_running(row, block),
            cx,
        )
    }

    /// Whether a block shown `display`-wise is open; `running` while in progress. A block
    /// that opened only because it was in progress stays open for [`super::MIN_EXPANDED`]
    /// at least, so it does not flash open and shut (`schedule_collapses` redraws it).
    fn open_while_in_progress(
        &self,
        block: super::HeldBlock,
        display: zp_core::settings::BlockDisplay,
        running: bool,
        cx: &App,
    ) -> bool {
        // The executor's clock, which the collapse timers run on too.
        let now = cx.background_executor().now();
        let mut held = self.held_open.borrow_mut();
        if running && display.expanded(true) {
            held.entry(block.clone()).or_insert(super::Held {
                since: now,
                collapsing: false,
            });
        }
        let held_open = !running
            && held
                .get(&block)
                .is_some_and(|held| now < held.since + super::MIN_EXPANDED);
        held_open || display.expanded(running)
    }

    /// Whether a tool card is expanded: the user's choice, else failed calls and what the
    /// settings say for its kind (file edit, command, other).
    pub(crate) fn tool_is_expanded(
        &self,
        row: usize,
        call: &ToolCall,
        changed_file: bool,
        cx: &App,
    ) -> bool {
        if let Some(expanded) = self.tool_expanded.get(&call.id) {
            return *expanded;
        }
        let status = self.transcript.tool(&call.id).map(|state| state.status);
        let running = match status {
            Some(ToolStatus::Running) => true,
            // Arguments still streaming in.
            None => self.transcript.is_streaming(row),
            Some(ToolStatus::Done | ToolStatus::Error) => false,
        };
        let display = AppSettings::transcript(cx);
        let subagent = super::subagents::is_card(&call.name);
        let mut kind = if changed_file || matches!(call.name.as_str(), "write" | "edit") {
            display.file_edits()
        } else if call.name == "bash" {
            display.commands()
        } else {
            display.other_tools()
        };
        // A subagent stays open while it works, so its progress shows, whatever the
        // settings say for other tools.
        if subagent && kind == BlockDisplay::Collapsed {
            kind = BlockDisplay::WhileRunning;
        }
        // Failures open, but not a subagent the user cancelled.
        let cancelled = subagent
            && self
                .subagent_report(&call.id)
                .is_some_and(|report| report.status == SubagentStatus::Cancelled);
        if matches!(status, Some(ToolStatus::Error)) && !cancelled {
            return true;
        }
        self.open_while_in_progress(super::HeldBlock::Tool(call.id.clone()), kind, running, cx)
    }

    /// The report of subagent call `id`, while it runs and once it is done.
    pub(super) fn subagent_report(&self, id: &str) -> Option<zp_core::subagents::Report> {
        if let Some(snapshot) = self.transcript.thread_report(id) {
            return Some(
                self.coding
                    .as_ref()
                    .and_then(|coding| coding.subagent_threads())
                    .and_then(|threads| threads.card_report(id))
                    .unwrap_or_else(|| {
                        // A persisted running snapshot has no live worker after restart.
                        let mut report = snapshot.clone();
                        if report.status.is_active() {
                            report.status = SubagentStatus::Cancelled;
                        }
                        report
                    }),
            );
        }
        self.transcript
            .tool(id)?
            .details
            .as_ref()
            .and_then(zp_core::subagents::Report::from_details)
    }

    fn render_tool(&self, row: usize, call: &ToolCall, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let mono = cx.theme().metrics.mono_font.clone();
        let state = self.transcript.tool(&call.id);
        let status = state.map(|state| state.status);
        let is_subagent = super::subagents::is_card(&call.name);
        let subagent = is_subagent
            .then(|| self.subagent_report(&call.id))
            .flatten();
        let subagent_status = subagent.as_ref().map(|report| report.status);
        let change = state
            .filter(|state| state.status == ToolStatus::Done)
            .and_then(|state| state.details.as_ref())
            .and_then(RecordedChange::from_details);
        let log = self.change_log();
        // A subagent allowed to edit records each file it changed under its call.
        let subagent_changed = is_subagent && !log.tool_changes(&call.id).is_empty();
        let reverted = (change.is_some() || subagent_changed) && log.tool_reverted(&call.id);
        let revertible = !reverted
            && (change
                .as_ref()
                .is_some_and(|change| !change.before.same_as(&change.after))
                || (subagent_changed && !log.tool_revert_targets(&call.id).is_empty()));
        let expanded = self.tool_is_expanded(row, call, change.is_some(), cx);
        let openness = self
            .disclosures
            .openness(format!("tool-{}", call.id), expanded, cx);

        let approval = self.render_approval(&call.id, cx);
        let question = self.render_questions(&call.id, cx);
        let (status_text, status_color) = match (status, subagent_status) {
            _ if approval.is_some() => ("awaiting approval", colors.warning),
            _ if question.is_some() => ("waiting for you", colors.accent),
            // Checked by the review model before it runs.
            _ if self.is_reviewing(&call.id) => ("reviewing…", colors.accent),
            (_, Some(SubagentStatus::Queued)) => ("queued", colors.text_muted),
            (_, Some(SubagentStatus::Truncated)) => ("truncated", colors.warning),
            (_, Some(SubagentStatus::Cancelled)) => ("cancelled", colors.text_muted),
            (_, Some(SubagentStatus::TimedOut)) => ("timed out", colors.warning),
            (_, Some(SubagentStatus::RequestLimit)) => ("request limit", colors.warning),
            (None, _) if is_subagent && !self.is_busy() => ("interrupted", colors.text_muted),
            (None, _) => ("pending", colors.text_muted),
            (Some(ToolStatus::Running), _) => ("running…", colors.accent),
            (Some(ToolStatus::Done), _) => ("done", colors.success),
            (Some(ToolStatus::Error), _) => ("failed", colors.error),
        };
        let status_label = if let Some(change) = change.as_ref().filter(|_| approval.is_none()) {
            div()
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
                )
        } else {
            div().text_color(status_color).child(status_text)
        };

        // Name, arguments and status mix fonts and sizes; line their baselines up with the
        // name (fonts place the baseline differently, most visibly on Windows).
        let ui_font = ui_font();
        let name_size = cx.theme().metrics.font_size;
        let small = px(12.);
        let name_text = (&ui_font, name_size);
        let mono_font = gpui::font(mono.clone());
        let mono_shift = baseline_shift(cx, name_text, (&mono_font, small));
        let small_shift = baseline_shift(cx, name_text, (&ui_font, small));

        let call_id = call.id.clone();
        let header = div()
            .id(ElementId::Name(format!("tool-{}", call.id).into()))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .text_size(name_size)
            .cursor_pointer()
            .hover(|s| s.bg(colors.surface_hover))
            .child(disclosure_icon(
                openness.value,
                colors.text_muted,
                name_text,
                cx,
            ))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(call.name.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .relative()
                    .top(mono_shift)
                    .font_family(mono.clone())
                    .text_size(small)
                    .text_color(colors.text_muted)
                    .child(
                        expand_tabs(
                            &zp_tools::describe_call(&call.name, &call.arguments, 160),
                            TAB_WIDTH,
                        )
                        .into_owned(),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .relative()
                    .top(small_shift)
                    .text_size(small)
                    .child(status_label),
            )
            .when_some(
                subagent_status.filter(|status| status.is_active()),
                |header, _| {
                    let id = call.id.clone();
                    header.child(
                        ghost_button(
                            ElementId::Name(format!("cancel-subagent-{id}").into()),
                            "Cancel",
                            cx,
                        )
                        .debug_selector(|| "subagent-cancel".into())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(coding) = &this.coding {
                                coding.cancel_subagent(&id);
                            }
                        })),
                    )
                },
            )
            .when(reverted, |header| {
                header.child(
                    div()
                        .debug_selector(|| "tool-reverted".into())
                        .flex_shrink_0()
                        .relative()
                        .top(small_shift)
                        .text_size(small)
                        .text_color(colors.text_muted)
                        .child("Reverted"),
                )
            })
            .when_some(change.clone(), |header, change| {
                let call_id = call.id.clone();
                header.child(
                    icon_button(
                        ElementId::Name(format!("open-diff-{call_id}").into()),
                        ICON_OPEN_DIFF,
                        "Open diff",
                        cx,
                    )
                    .debug_selector(|| "tool-open-diff".into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_tool_diff(&call_id, &change, cx);
                    })),
                )
            })
            .when(subagent_changed, |header| {
                let call_id = call.id.clone();
                header.child(
                    icon_button(
                        ElementId::Name(format!("open-diff-{call_id}").into()),
                        ICON_OPEN_DIFF,
                        "Open diff",
                        cx,
                    )
                    .debug_selector(|| "tool-open-diff".into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_subagent_diff(&call_id, 0, cx);
                    })),
                )
            })
            .when(revertible, |header| {
                let call_id = call.id.clone();
                header.child(
                    icon_button(
                        ElementId::Name(format!("revert-tool-{call_id}").into()),
                        ICON_REVERT,
                        if is_subagent {
                            "Revert the subagent's changes"
                        } else {
                            "Revert this edit"
                        },
                        cx,
                    )
                    .debug_selector(|| "tool-revert".into())
                    .when(self.is_busy(), |button| {
                        button.opacity(0.4).cursor(gpui::CursorStyle::Arrow)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if !this.is_busy() {
                            this.revert_tool_call(&call_id, window, cx);
                        }
                    })),
                )
            })
            .on_click(
                cx.listener(move |this, _, _, cx| this.toggle_tool(&call_id, row, expanded, cx)),
            );

        let waiting = approval.is_some() || question.is_some();
        let content = collapsible(&openness, || {
            self.render_tool_body(row, call, change.as_ref(), waiting, question.is_some(), cx)
        });

        div()
            .flex()
            .flex_col()
            .rounded(px(6.))
            .border_1()
            .border_color(match (status, subagent_status) {
                (_, Some(SubagentStatus::Cancelled)) => colors.border,
                (
                    _,
                    Some(
                        SubagentStatus::Truncated
                        | SubagentStatus::TimedOut
                        | SubagentStatus::RequestLimit,
                    ),
                ) => colors.warning,
                (Some(ToolStatus::Error), _) => colors.error,
                _ => colors.border,
            })
            .bg(colors.surface)
            .overflow_hidden()
            .when(approval.is_some(), |this| this.border_color(colors.warning))
            .when(question.is_some(), |this| this.border_color(colors.accent))
            .child(header)
            .children(approval)
            .children(question)
            .children(content)
            .into_any_element()
    }

    /// What an open tool card shows under its header: the diff of a file change, the
    /// tool's own details, or its output.
    fn render_tool_body(
        &self,
        row: usize,
        call: &ToolCall,
        change: Option<&RecordedChange>,
        waiting: bool,
        asking: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let colors = cx.theme().colors.clone();
        let mono = cx.theme().metrics.mono_font.clone();
        let state = self.transcript.tool(&call.id);
        let status = state.map(|state| state.status);
        if super::subagents::is_card(&call.name)
            && let Some(state) = state
            && let Some(report) = self.subagent_report(&call.id)
        {
            return Some(self.render_subagent_body(row, call, &state.output, &report, cx));
        }
        if let Some(change) = change {
            return Some(self.render_inline_diff(&call.id, change, cx));
        }
        if !waiting
            && matches!(call.name.as_str(), "edit" | "write")
            && (status == Some(ToolStatus::Running) || status.is_none() && self.is_busy())
        {
            let progress = state.map(|state| state.output.as_str()).unwrap_or_default();
            return Some(Self::render_live_file_change(call, progress, cx));
        }
        let details = state
            .filter(|state| state.status == ToolStatus::Done && !asking)
            .and_then(|state| state.details.as_ref())
            .and_then(|details| self.render_tool_details(&call.name, details, cx));
        if details.is_some() {
            return details;
        }
        (!waiting).then(|| {
            let output = state.map(|state| state.output.as_str()).unwrap_or_default();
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
            let read_output = call.name == "read" && status == Some(ToolStatus::Done);
            let (before, after) = match call.name.as_str() {
                "bash" => (note, None),
                "read" => (None, note),
                _ => (None, None),
            };
            div()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(colors.border)
                .bg(colors.code_background)
                .font_family(mono)
                .text_size(px(12.))
                .when_some(before, |this, note| {
                    this.child(div().text_color(colors.text_muted).child(note))
                })
                .child(if empty {
                    div().text_color(colors.text_muted).child(
                        if matches!(status, Some(ToolStatus::Running)) {
                            "…"
                        } else {
                            "(no output)"
                        },
                    )
                } else if read_output {
                    div()
                        .debug_selector(|| "tool-read-output".into())
                        .child(styled_file_text(call, shown, cx.theme().is_dark))
                } else {
                    div()
                        .when(matches!(status, Some(ToolStatus::Error)), |this| {
                            this.text_color(colors.error)
                        })
                        .child(shown)
                })
                .when_some(after, |this, note| {
                    this.child(div().text_color(colors.text_muted).child(note))
                })
                .into_any_element()
        })
    }

    fn render_live_file_change(call: &ToolCall, progress: &str, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let colors = &theme.colors;
        let status = if !progress.is_empty() {
            progress
        } else if call.name == "edit" {
            "Preparing edit…"
        } else {
            "Preparing write…"
        };
        let preview = live_file_text(call).filter(|(text, _)| !text.is_empty());
        div()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(colors.border)
            .bg(colors.code_background)
            .font_family(theme.metrics.mono_font.clone())
            .text_size(px(12.))
            .child(div().text_color(colors.text_muted).child(status.to_owned()))
            .when_some(preview, |body, (text, original)| {
                let (shown, clipped) = live_preview_tail(&text);
                body.child(
                    div()
                        .debug_selector(|| "tool-live-file-content".into())
                        .pt_1()
                        .when(original, |code| {
                            code.child(div().text_color(colors.text_muted).child("Original text"))
                        })
                        .when(clipped, |code| {
                            code.child(div().text_color(colors.text_muted).child("…"))
                        })
                        .child(expand_tabs(shown, TAB_WIDTH).into_owned()),
                )
            })
            .into_any_element()
    }

    /// A subagent's card: its model and progress while it works; then what the run took
    /// and its conclusion as Markdown (long conclusions start shortened).
    pub(super) fn render_subagent_body(
        &self,
        row: usize,
        call: &ToolCall,
        output: &str,
        report: &zp_core::subagents::Report,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let model = match &report.profile {
            Some(profile) => format!("{profile} · {}", report.model),
            None => report.model.clone(),
        };
        let model = if report.writes {
            format!("{model} · can edit files and run commands")
        } else {
            model
        };
        let body = div()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(colors.border)
            .flex()
            .flex_col()
            .gap_1()
            .text_size(px(12.))
            .child(div().text_color(colors.text_muted).child(model));
        if report.status.is_active() {
            return body
                .child(self.render_subagent_progress(call, output, report, cx))
                .into_any_element();
        }
        // What it looked at, on one line: enough to tell where the conclusion comes from.
        let steps = (!report.steps.is_empty()).then(|| {
            let earlier = report.step_count.saturating_sub(report.steps.len());
            let mut line = report
                .steps
                .iter()
                .map(|step| format!("{} {}", step.tool, step.target))
                .collect::<Vec<_>>()
                .join(" · ");
            if earlier > 0 {
                line = format!("… {line}");
            }
            div()
                .debug_selector(|| "subagent-steps".into())
                .min_w_0()
                .truncate()
                .font_family(cx.theme().metrics.mono_font.clone())
                .text_size(px(11.))
                .text_color(colors.text_muted)
                .child(expand_tabs(&line, TAB_WIDTH).into_owned())
        });
        let changed = self.render_subagent_changed_files(&call.id, cx);
        let body = body
            .children(
                subagent_stats(report)
                    .map(|stats| div().text_color(colors.text_muted).child(stats)),
            )
            .children(steps)
            .children(changed);
        let concluded = matches!(
            report.status,
            SubagentStatus::Completed | SubagentStatus::Truncated
        );
        if !concluded {
            return body
                .child(div().whitespace_normal().child(output.to_owned()))
                .into_any_element();
        }
        let lines = output.lines().count();
        let full = self.full_subagent_results.contains(&call.id);
        let shown = if full || lines <= SUBAGENT_PREVIEW_LINES {
            output.to_owned()
        } else {
            output
                .lines()
                .take(SUBAGENT_PREVIEW_LINES)
                .collect::<Vec<_>>()
                .join("\n")
        };
        // The call's block in the message, so selections across the row stay in order.
        let block = self
            .transcript
            .assistant(row)
            .and_then(|message| {
                message.content.iter().position(
                    |content| matches!(content, AssistantContent::ToolCall(c) if c.id == call.id),
                )
            })
            .unwrap_or_default();
        let blocks = self.parsed_markdown(&shown, false);
        let mut ids = IdGen::new(
            format!("subagent-md-{}", call.id),
            (row, block),
            self.text_selection.clone(),
        );
        let markdown = render_markdown(&blocks, &MarkdownStyle::from_theme(cx), &mut ids);
        let toggle = (lines > SUBAGENT_PREVIEW_LINES).then(|| {
            let id = call.id.clone();
            div()
                .id(ElementId::Name(format!("subagent-more-{}", call.id).into()))
                .debug_selector(|| "subagent-show-more".into())
                .cursor_pointer()
                .text_color(colors.text_muted)
                .hover(|s| s.text_color(colors.text))
                .child(if full {
                    "Show less".to_owned()
                } else {
                    format!("Show all {lines} lines")
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if !this.full_subagent_results.remove(&id) {
                        this.full_subagent_results.insert(id.clone());
                    }
                    this.list_state.remeasure_items(row..row + 1);
                    cx.notify();
                }))
        });
        body.child(
            div()
                .pt_1()
                .text_size(cx.theme().metrics.font_size)
                .child(markdown),
        )
        .children(toggle)
        .into_any_element()
    }

    /// The files subagent call `call_id` changed, each opening the diff view.
    pub(super) fn render_subagent_changed_files(
        &self,
        call_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let colors = cx.theme().colors.clone();
        let files = self.subagent_files(call_id);
        (!files.is_empty()).then(|| {
            let rows = files.into_iter().enumerate().map(|(index, file)| {
                let id = call_id.to_owned();
                div()
                    .id(ElementId::Name(
                        format!("subagent-file-{call_id}-{index}").into(),
                    ))
                    .debug_selector(move || format!("subagent-file-{index}"))
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .cursor_pointer()
                    .hover(|s| s.text_color(colors.text))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(cx.theme().metrics.mono_font.clone())
                            .text_size(px(11.))
                            .child(self.display_path(&file.path)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(colors.success)
                            .child(format!("+{}", file.added)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(colors.error)
                            .child(format!("−{}", file.removed)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_subagent_diff(&id, index, cx);
                    }))
            });
            div()
                .debug_selector(|| "subagent-changed-files".into())
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_color(colors.text_muted).child("Changed files"))
                .children(rows)
        })
    }

    /// What a running subagent is doing, in a few lines: its latest tool calls and the
    /// end of what it is thinking or writing.
    fn render_subagent_progress(
        &self,
        call: &ToolCall,
        output: &str,
        report: &zp_core::subagents::Report,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use zp_core::subagents::{ActivityKind, StepStatus};

        let colors = cx.theme().colors.clone();
        let mono = cx.theme().metrics.mono_font.clone();
        let shown = report.steps.len().min(SUBAGENT_LIVE_STEPS);
        let earlier = report.step_count.saturating_sub(shown);
        let steps = report.steps[report.steps.len() - shown..]
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let (color, running) = match step.status {
                    StepStatus::Running => (colors.accent, true),
                    StepStatus::Done => (colors.text_muted, false),
                    StepStatus::Failed => (colors.error, false),
                    StepStatus::Stopped => (colors.border, false),
                };
                let dot = div().size(px(6.)).flex_shrink_0().rounded_full().bg(color);
                let dot = if running {
                    dot.with_animation(
                        ElementId::Name(format!("subagent-step-{}-{index}", call.id).into()),
                        Animation::new(Duration::from_millis(1200))
                            .repeat()
                            .with_easing(gpui::pulsating_between(0.35, 1.)),
                        |dot, opacity| dot.opacity(opacity),
                    )
                    .into_any_element()
                } else {
                    dot.into_any_element()
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(dot)
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(step.tool.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .text_color(colors.text_muted)
                            .child(expand_tabs(&step.target, TAB_WIDTH).into_owned()),
                    )
            });
        let activity = report.activity.as_ref().map(|activity| {
            let label = match activity.kind {
                ActivityKind::Thinking => "Thinking",
                ActivityKind::Writing => "Writing",
            };
            div()
                .debug_selector(|| "subagent-activity".into())
                .pl_2()
                .border_l_2()
                .border_color(colors.border)
                .text_color(colors.text_muted)
                .italic()
                .line_clamp(2)
                .child(format!("{label}: {}", activity.text))
        });
        let idle = report.steps.is_empty() && activity.is_none();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .when(earlier > 0, |list| {
                list.child(div().text_color(colors.text_muted).child(if earlier == 1 {
                    "1 earlier tool call".to_owned()
                } else {
                    format!("{earlier} earlier tool calls")
                }))
            })
            .children(steps)
            .children(activity)
            .when(idle, |list| {
                list.child(div().text_color(colors.text_muted).child(output.to_owned()))
            })
            .into_any_element()
    }

    /// The diff of a file change under its tool card (the first lines; the rest in the
    /// diff view).
    fn render_inline_diff(
        &self,
        call_id: &str,
        change: &RecordedChange,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let diff_colors = DiffColors::of(cx);
        // The rest of a long diff is one click away (the header's button opens it too).
        let more = |hidden: usize| {
            let call_id = call_id.to_owned();
            let change = change.clone();
            div()
                .id(ElementId::Name(format!("diff-more-{call_id}").into()))
                .debug_selector(|| "tool-diff-more".into())
                .px_3()
                .py_0p5()
                .text_size(px(12.))
                .text_color(colors.text_muted)
                .cursor_pointer()
                .hover(|s| s.text_color(colors.text))
                .child(format!("… {hidden} more lines"))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.open_tool_diff(&call_id, &change, cx)),
                )
        };
        let content = match &*self.tool_diff(call_id, change) {
            Err(error) => div()
                .px_3()
                .py_2()
                .text_size(px(12.))
                .text_color(colors.text_muted)
                .child(format!("The diff is not available: {error}"))
                .into_any_element(),
            Ok(tool_diff) if tool_diff.diff.too_large => div()
                .px_3()
                .py_2()
                .text_size(px(12.))
                .text_color(colors.text_muted)
                .child("The file is too large to compare.")
                .into_any_element(),
            Ok(tool_diff) => {
                let hidden = tool_diff.rows.len().saturating_sub(INLINE_DIFF_ROWS);
                div()
                    .flex()
                    .flex_col()
                    .children(tool_diff.rows.iter().take(INLINE_DIFF_ROWS).map(|row| {
                        render_unified_row(
                            row,
                            &diff_colors,
                            Gutters::estimate(&tool_diff.diff),
                            None,
                        )
                    }))
                    .when(hidden > 0, |rows| rows.child(more(hidden)))
                    .into_any_element()
            }
        };
        div()
            .border_t_1()
            .border_color(colors.border)
            .bg(colors.code_background)
            .child(content)
            .into_any_element()
    }

    // ----- composer --------------------------------------------------------------------

    fn render_model_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let current = self.model().map(|model| model.qualified_id());
        let choices = self.filtered_models(cx);
        let total = choices.len();
        let highlighted = self.model_selected.min(total.saturating_sub(1));
        let items = choices
            .into_iter()
            .take(PICKER_LIMIT)
            .enumerate()
            .map(|(index, choice)| {
                let qualified_id = choice.model.qualified_id();
                let selected = current.as_deref() == Some(qualified_id.as_str());
                let model = choice.model.clone();
                let context = if model.context_window >= 1000 {
                    format!("{}k", model.context_window / 1000)
                } else {
                    String::new()
                };
                div()
                    .id(id("model", index))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(index == highlighted, |this| this.bg(colors.surface_hover))
                    .hover(|s| s.bg(colors.surface_hover))
                    .child(picker_checkmark(selected, colors.text))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(model_display_name(&qualified_id).to_owned()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .text_color(colors.text_muted)
                            .child(format!("{} {context}", choice.provider_name)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_model(model.clone(), window, cx)
                    }))
            });
        let list = div()
            .id("model-list")
            .flex()
            .flex_col()
            .max_h(px(320.))
            .overflow_y_scroll()
            .track_scroll(&self.model_scroll)
            .px_1()
            .pb_1()
            .children(items)
            .when(total == 0, |this| {
                let none_available = self.model_choices(cx).is_empty();
                this.child(div().px_2().py_1().text_color(colors.text_muted).child(
                    if none_available {
                        "No available models"
                    } else {
                        "No matching models"
                    },
                ))
                .when(none_available, |this| {
                    this.child(
                        div()
                            .id("picker-add-key")
                            .mx_2()
                            .mb_1()
                            .cursor_pointer()
                            .text_color(colors.accent)
                            .hover(|s| s.text_color(colors.text))
                            .child("Add a provider…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.picker = None;
                                this.add_api_key(None, cx);
                            })),
                    )
                })
            })
            .when(total > PICKER_LIMIT, |this| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.))
                        .text_color(colors.text_muted)
                        .child(format!("{} more — refine the filter", total - PICKER_LIMIT)),
                )
            });
        self.popover(
            div()
                .w(px(420.))
                .child(
                    div().key_context("ModelPicker").p_2().child(
                        text_input("model-filter")
                            .state(self.model_filter.downgrade())
                            .placeholder("Filter models…")
                            .placeholder_color(gpui::Hsla::from(colors.text_muted))
                            .caret_color(gpui::Hsla::from(colors.text))
                            .px_2()
                            .py_1()
                            .w_full()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(colors.border)
                            .whitespace_nowrap(),
                    ),
                )
                .child(list),
            cx,
        )
    }

    fn render_thinking_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        if self.coding.is_none() {
            return div().into_any_element();
        }
        let current = self.effective_thinking();
        let items = self
            .thinking_levels()
            .into_iter()
            .enumerate()
            .map(|(index, level)| {
                div()
                    .id(id("thinking-level", index))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.surface_hover))
                    .child(picker_checkmark(level == current, colors.text))
                    .child(level.as_str())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_thinking(level, window, cx)
                    }))
            });
        self.popover(div().w(px(160.)).p_1().children(items), cx)
    }

    /// Wraps menu content in a floating panel that opens upward from its anchor.
    /// A menu above a composer button; it fades in and rises slightly as it opens.
    pub(super) fn popover(&self, content: gpui::Div, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        deferred(
            anchored()
                .anchor(Anchor::BottomLeft)
                .offset(point(px(0.), px(-6.)))
                .snap_to_window_with_margin(px(8.))
                .child(
                    content
                        .occlude()
                        .bg(colors.surface)
                        .border_1()
                        .border_color(colors.border)
                        .rounded(px(8.))
                        .shadow_lg()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.picker = None;
                            this.picker_closed_at = Some(std::time::Instant::now());
                            cx.notify();
                        }))
                        .with_animation("popover-open", popover_animation(), |popover, t| {
                            popover
                                .opacity(t)
                                .relative()
                                .top(px(POPOVER_RISE * (1. - t)))
                        }),
                ),
        )
        .priority(1)
        .into_any_element()
    }

    fn render_queued_prompts(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.queued_prompts.is_empty() {
            return None;
        }
        let muted = cx.theme().colors.text_muted;
        Some(
            div()
                .id("queued-prompts")
                .debug_selector(|| "queued-prompts".into())
                .flex()
                .flex_col()
                .gap_0p5()
                .max_h(px(220.))
                .overflow_y_scroll()
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(muted)
                        .child("Queued messages"),
                )
                .children(
                    self.queued_prompts
                        .iter()
                        .enumerate()
                        .map(|(index, prompt)| self.render_queued_prompt(index, prompt, cx)),
                )
                .into_any_element(),
        )
    }

    fn render_queued_prompt(
        &self,
        index: usize,
        prompt: &super::queued::QueuedPrompt,
        cx: &mut Context<Self>,
    ) -> Div {
        let colors = cx.theme().colors.clone();
        let queued_id = prompt.id;
        let row = div().min_w_0().flex_shrink_0().text_size(px(12.));
        let actions = div().flex().flex_shrink_0().items_center().gap_1();
        let attachments = prompt
            .images
            .iter()
            .map(|image| image.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let withdraw = ghost_button(id("queue-withdraw", index), "Withdraw", cx)
            .debug_selector(move || format!("queue-withdraw-{index}"))
            .on_click(
                cx.listener(move |this, _, window, cx| this.withdraw_queued(queued_id, window, cx)),
            );
        if let Some(edit) = self
            .queued_edit
            .as_ref()
            .filter(|edit| edit.id == queued_id)
        {
            row.flex()
                .flex_col()
                .gap_0p5()
                .key_context("MessageEditor")
                .on_action(
                    cx.listener(|this, _: &crate::actions::SubmitEdit, window, cx| {
                        this.save_queued_edit(window, cx);
                    }),
                )
                .on_action(
                    cx.listener(|this, _: &crate::actions::CancelEdit, window, cx| {
                        this.cancel_queued_edit(window, cx);
                    }),
                )
                .child(
                    text_area("queued-message-editor")
                        .state(edit.input.downgrade())
                        .placeholder("Edit queued message…")
                        .caret_color(gpui::Hsla::from(colors.text))
                        .selection_color(gpui::Hsla::from(colors.accent).opacity(0.35))
                        .w_full()
                        .min_h(px(28.))
                        .max_h(px(120.))
                        .overflow_y_scroll(),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(colors.text_muted)
                                .child(attachments),
                        )
                        .child(
                            actions
                                .child(withdraw)
                                .child(ghost_button("queue-cancel-edit", "Cancel", cx).on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.cancel_queued_edit(window, cx)
                                    }),
                                ))
                                .child(
                                    ghost_button("queue-save-edit", "Save", cx)
                                        .debug_selector(|| "queue-save-edit".into())
                                        .text_color(colors.accent)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_queued_edit(window, cx)
                                        })),
                                ),
                        ),
                )
        } else {
            let send_label = if self.running {
                "Interrupt & Send"
            } else {
                "Send Now"
            };
            let mut preview = prompt.text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !attachments.is_empty() {
                if !preview.is_empty() {
                    preview.push_str(" · ");
                }
                preview.push_str(&attachments.split_whitespace().collect::<Vec<_>>().join(" "));
            }
            row.flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .debug_selector(move || format!("queue-preview-{index}"))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(preview),
                )
                .child(
                    actions
                        .when(self.send_next.is_none(), |actions| {
                            actions.child(
                                ghost_button(id("queue-send-now", index), send_label, cx)
                                    .debug_selector(move || format!("queue-send-now-{index}"))
                                    .text_color(colors.accent)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send_queued_now(queued_id, cx)
                                    })),
                            )
                        })
                        .when(
                            self.queued_edit.is_none() && self.send_next != Some(queued_id),
                            |actions| {
                                actions.child(
                                    ghost_button(id("queue-edit", index), "Edit", cx)
                                        .debug_selector(move || format!("queue-edit-{index}"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.edit_queued(queued_id, window, cx)
                                        })),
                                )
                            },
                        )
                        .when(self.send_next == Some(queued_id), |actions| {
                            actions
                                .child(div().text_color(colors.text_muted).child("Sending next…"))
                        })
                        .child(withdraw),
                )
        }
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        if self.coding.is_none() {
            return div().into_any_element();
        }
        let model = self.model();
        let thinking = self.effective_thinking();
        let none_available = self.model_choices(cx).is_empty();
        // The session's model may belong to a provider without a key.
        let model_label = match &model {
            Some(model) if crate::store::AppModels::has_credentials(&model.provider, cx) => {
                model_display_name(&model.qualified_id()).to_owned()
            }
            _ if none_available => "No available models".to_owned(),
            Some(model) => format!("{} · no key", model_display_name(&model.qualified_id())),
            None => "Choose a model".to_owned(),
        };

        let picker_button = |picker: Picker, label: String, cx: &mut Context<Self>| {
            let open = self.picker == Some(picker);
            let button_id = match picker {
                Picker::Model => "model-button",
                Picker::Thinking => "thinking-button",
                Picker::Permissions => "permissions-button",
            };
            let color = match picker {
                Picker::Permissions => permission_mode_color(self.permission_mode(), cx),
                _ => None,
            };
            div()
                .relative()
                // Placed before the button so the popover anchors at its top and opens upward.
                .when(open, |this| {
                    this.child(match picker {
                        Picker::Model => self.render_model_picker(cx),
                        Picker::Thinking => self.render_thinking_picker(cx),
                        Picker::Permissions => self.render_permission_picker(cx),
                    })
                })
                .child(
                    ghost_button_with_color(button_id, label, color, cx)
                        .group(button_id)
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            svg()
                                .data(ICON_DROPDOWN)
                                .size(px(10.))
                                .flex_shrink_0()
                                .text_color(color.unwrap_or(colors.text_muted))
                                .group_hover(button_id, |s| {
                                    s.text_color(color.unwrap_or(colors.text))
                                }),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.toggle_picker(picker, window, cx)
                        })),
                )
        };

        let action = div()
            .flex()
            .items_center()
            .gap_1()
            .when(self.running, |actions| {
                actions.child(
                    ghost_button("stop", "Stop", cx)
                        .text_color(colors.error)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.stop(&crate::actions::StopRun, window, cx)
                        })),
                )
            })
            .when(!self.plan.blocks_prompt(self.running), |actions| {
                actions.child(
                    div()
                        .id("send")
                        .debug_selector(|| "send-message".into())
                        .px_3()
                        .py_0p5()
                        .rounded(px(4.))
                        .text_size(px(12.))
                        .bg(colors.accent)
                        .text_color(colors.accent_text)
                        .cursor_pointer()
                        .child(if self.running { "Queue" } else { "Send" })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.send(&crate::actions::SendMessage, window, cx)
                        })),
                )
            });

        let todos = self.render_todo_panel(cx);
        let notes = div()
                .flex()
                .flex_col()
                .gap_1()
                .children(todos)
                .when_some(self.run_error.clone(), |this, error| {
                    this.child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_size(px(12.))
                            .text_color(colors.error)
                            .child(wrappable_error(&error)),
                    )
                })
                .when_some(self.needs_key(cx), |this, provider| {
                    let registered = cx
                        .try_global::<crate::store::AppModels>()
                        .and_then(|app| app.models.provider(&provider));
                    let name = registered
                        .as_ref()
                        .map_or_else(|| provider.clone(), |p| p.name().to_owned());
                    let (message, action) = match registered.as_ref().map(|p| (p.oauth().is_some(), p.accepts_api_key())) {
                        Some((true, true)) => (
                            format!("{name} needs a sign-in or an API key before ZP can send this message. Connect it, or pick another model."),
                            "Connect…",
                        ),
                        Some((true, false)) => (
                            format!("Sign in to {name} before ZP can send this message, or pick another model."),
                            "Sign In…",
                        ),
                        _ => (
                            format!("{name} needs an API key before ZP can send this message. Add one, or pick another model."),
                            "Add API Key…",
                        ),
                    };
                    this.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(colors.warning)
                            .text_size(px(12.))
                            .child(div().flex_1().child(message))
                            .child(
                                ghost_button("add-api-key", action, cx)
                                    .text_color(colors.accent)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.add_api_key(Some(provider.clone()), cx)
                                    })),
                            ),
                    )
                })
                .when(self.needs_model(), |this| {
                    let (message, button) = if none_available {
                        (
                            "No model is available yet. Add a provider to start the conversation.",
                            "Add a Provider…",
                        )
                    } else {
                        ("Choose a model before ZP can send this message.", "Choose a Model…")
                    };
                    this.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(colors.warning)
                            .text_size(px(12.))
                            .child(div().flex_1().child(message))
                            .child(
                                ghost_button("choose-model", button, cx)
                                    .text_color(colors.accent)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if none_available {
                                            this.add_api_key(None, cx);
                                        } else {
                                            this.toggle_picker(Picker::Model, window, cx);
                                        }
                                    })),
                            ),
                    )
                })
                .when_some(self.info.clone(), |this, info| {
                    this.child(
                        div()
                            .id("composer-info")
                            .flex()
                            .gap_2()
                            .text_size(px(12.))
                            .text_color(colors.text_muted)
                            .child(div().flex_1().whitespace_normal().child(info))
                            .child(
                                div()
                                    .id("dismiss-info")
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(colors.text))
                                    .child("×")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.info = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                })
                .when(self.compacting || self.auto_compacting, |this| {
                    this.child(
                        div()
                            .text_size(px(12.))
                            .text_color(colors.accent)
                            .child("Compacting the conversation…"),
                    )
                })
                .children(self.render_queued_prompts(cx))
                .children(self.render_plan_review(cx));
        let input_width = self.composer_input_width.clone();
        let view = cx.entity().downgrade();
        let measure_input = canvas(
            move |bounds, _, cx| {
                // Inside the 1px border.
                let width = (f32::from(bounds.size.width) - 2.0).max(0.0);
                if (input_width.get() - width).abs() >= 0.5 {
                    input_width.set(width);
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let input = div()
            .relative()
            .child(measure_input)
            .key_context(if self.completion.is_some() {
                "Composer CompletionMenu"
            } else {
                "Composer"
            })
            .capture_action(cx.listener(
                |this, _: &gpui_elements::editable_text::actions::NavUp, window, cx| {
                    if this.recall_prompt(true, window, cx) {
                        cx.stop_propagation();
                    }
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_elements::editable_text::actions::NavDown, window, cx| {
                    if this.recall_prompt(false, window, cx) {
                        cx.stop_propagation();
                    }
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_elements::editable_text::actions::Paste, _, cx| {
                    if this.paste_attachments(cx) {
                        cx.stop_propagation();
                    }
                },
            ))
            .flex()
            .flex_col()
            .rounded(px(COMPOSER_CARD_RADIUS))
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface)
            .when(!self.attachments.is_empty(), |this| {
                this.child(div().flex().flex_wrap().gap_1p5().px_3().pt_2().children(
                    self.attachments.iter().enumerate().map(|(index, image)| {
                        div()
                            .id(("attachment", index))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(colors.code_background)
                            .text_size(px(12.))
                            .child(div().text_color(colors.text_muted).child("Image"))
                            .child(image.name.clone())
                            .child(
                                div()
                                    .id(("remove-attachment", index))
                                    .cursor_pointer()
                                    .text_color(colors.text_muted)
                                    .hover(|s| s.text_color(colors.error))
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_attachment(index, cx)
                                    })),
                            )
                    }),
                ))
            })
            .child(
                text_area("composer-input")
                    .state(self.composer.downgrade())
                    .placeholder(if self.plan.is_closing() {
                        "Stopping planning…"
                    } else if self.has_plan_for_review() {
                        "Choose what to do with the plan…"
                    } else if self.plan.is_enabled() && self.running {
                        "Planning…"
                    } else if self.plan.is_enabled() {
                        "Describe what to plan…"
                    } else if self.running {
                        "Queue a message… (sent after the current step)"
                    } else {
                        "Message ZP… (/ commands, $ skills, @ files)"
                    })
                    .placeholder_color(gpui::Hsla::from(colors.text_muted))
                    .caret_color(gpui::Hsla::from(colors.text))
                    .selection_color(gpui::Hsla::from(colors.accent).opacity(0.35))
                    .caret_blink_interval_500ms()
                    // A fixed width: with `w_full`, layout measured the text at several
                    // widths per frame, and the field kept the wrapping of whichever came
                    // last — flipping between wrapped and not every frame.
                    .map(|this| match self.composer_input_width.get() {
                        width if width > 0.0 => this.w(px(width)),
                        _ => this.w_full(),
                    })
                    .min_h(px(44.))
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .px_3()
                    .pt_2()
                    .pb_1(),
            )
            .child(
                div()
                    .flex()
                    // In a narrow pane the hint and send button wrap below the pickers.
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pb_1p5()
                    .child(picker_button(Picker::Model, model_label, cx))
                    .when(model.as_ref().is_some_and(|m| m.reasoning), |this| {
                        this.child(picker_button(
                            Picker::Thinking,
                            format!("thinking {thinking}"),
                            cx,
                        ))
                    })
                    .child(picker_button(
                        Picker::Permissions,
                        self.permission_mode().label().to_owned(),
                        cx,
                    ))
                    .when(self.plan.is_enabled(), |this| {
                        this.child(self.render_plan_chip(cx))
                    })
                    .child(
                        div()
                            .ml_auto()
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .mr_2()
                                    .text_size(px(11.))
                                    .text_color(colors.text_muted)
                                    .child(if self.running {
                                        "Esc to stop".to_owned()
                                    } else if self.plan.blocks_prompt(false) {
                                        String::new()
                                    } else {
                                        match crate::actions::shortcut_keys("zp::SendMessage", cx) {
                                            Some(keys) if keys == KEY_SEND => format!(
                                                "Shift+{} for newline",
                                                crate::ui::shortcut_label(&keys)
                                            ),
                                            Some(keys) => {
                                                format!(
                                                    "{} to send",
                                                    crate::ui::shortcut_label(&keys)
                                                )
                                            }
                                            None => String::new(),
                                        }
                                    }),
                            )
                            .child(action),
                    ),
            );
        self.floating_composer(notes, input, cx)
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let no_keys = self.coding.is_some()
            && cx
                .try_global::<crate::store::AppModels>()
                .is_some_and(|app| app.models.available_providers().is_empty());
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1()
            .px_6()
            .child(
                div()
                    .text_size(px(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(zp_core::project::project_name(&self.root)),
            )
            .child(
                div()
                    .max_w_full()
                    .truncate()
                    .text_color(colors.text_muted)
                    .child(zp_core::project::tilde_path(&self.root)),
            )
            .when(no_keys, |this| {
                this.child(
                    div()
                        .mt_4()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .text_color(colors.text_muted)
                        .child("No model provider has an API key yet. Pick a model below and add its key, or")
                        .child(
                            div()
                                .id("empty-add-key")
                                .cursor_pointer()
                                .text_color(colors.accent)
                                .hover(|s| s.text_color(colors.text))
                                .child("open Settings → Providers")
                                .on_click(cx.listener(|this, _, _, cx| this.add_api_key(None, cx))),
                        ),
                )
            })
            .when_some(self.unavailable.clone(), |this, reason| {
                this.child(
                    div()
                        .mt_4()
                        .max_w(px(520.))
                        .text_color(colors.warning)
                        .child(reason),
                )
            })
            .into_any_element()
    }
}

impl ConversationView {
    fn render_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let rows = self.tree_rows();
        let items = rows.into_iter().enumerate().map(|(index, row)| {
            let id = row.id.clone();
            div()
                .id(super::render::id("tree-node", index))
                .flex()
                .items_center()
                .gap_1p5()
                .pl(px(8. + row.depth as f32 * 14.))
                .pr_2()
                .py_0p5()
                .rounded(px(4.))
                .cursor_pointer()
                .when(!row.active, |this| this.text_color(colors.text_muted))
                .when(row.current, |this| this.bg(colors.surface_hover))
                .hover(|s| s.bg(colors.surface_hover))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(12.))
                        .text_color(if row.kind == super::tree::NodeKind::User {
                            colors.accent
                        } else {
                            colors.text_muted
                        })
                        .child(if row.kind == super::tree::NodeKind::User {
                            "›"
                        } else {
                            "◆"
                        }),
                )
                .child(div().flex_1().min_w_0().truncate().child(row.label))
                .when_some(row.tag, |this, tag| {
                    this.child(
                        div()
                            .flex_shrink_0()
                            .px_1()
                            .rounded(px(3.))
                            .text_size(px(10.))
                            .bg(colors.code_background)
                            .child(tag),
                    )
                })
                .when(row.branches, |this| {
                    this.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(colors.text_muted)
                            .child("fork"),
                    )
                })
                .on_click(
                    cx.listener(move |this, _, window, cx| this.switch_branch(&id, window, cx)),
                )
        });
        div()
            .id("session-tree")
            .absolute()
            .top_0()
            .bottom_0()
            .w(px(340.))
            .flex()
            .flex_col()
            .bg(colors.surface)
            .border_l_1()
            .border_color(colors.border)
            .occlude()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Session tree"),
                    )
                    .child(
                        ghost_button("close-tree", "Close", cx)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_tree(cx))),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(11.))
                    .text_color(colors.text_muted)
                    .child("Click a message to switch to its newest branch."),
            )
            .child(
                div()
                    .id("session-tree-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_1()
                    .pb_2()
                    .text_size(px(12.))
                    .children(items),
            )
            // Slides in from the right edge as it opens.
            .with_animation("session-tree-open", popover_animation(), |panel, t| {
                panel.right(px(-TREE_SLIDE * (1. - t))).opacity(t)
            })
            .into_any_element()
    }
}

impl Render for ConversationView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.text_selection.begin_frame();
        self.subagent_selection.begin_frame();
        let display = AppSettings::transcript(cx);
        if display != self.display {
            // Blocks may have opened or closed: measure the rows again.
            self.display = display;
            self.list_state.remeasure();
        }
        let transcript = if self.transcript.is_empty() {
            self.render_empty(cx)
        } else {
            list(
                self.list_state.clone(),
                cx.processor(|this, ix, window, cx| this.render_row(ix, window, cx)),
            )
            .size_full()
            .into_any_element()
        };
        div()
            .id("conversation")
            .key_context("Conversation")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(
                |this, _: &gpui_elements::editable_text::actions::Copy, window, cx| {
                    if this.text_selection.is_focused(window)
                        && let Some(text) = this.text_selection.selected_text()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.stop_propagation();
                    }
                },
            ))
            .on_action(cx.listener(
                |this, _: &gpui_elements::editable_text::actions::SelectAll, window, cx| {
                    if this.text_selection.is_focused(window) {
                        this.text_selection.select_all();
                        window.refresh();
                        cx.stop_propagation();
                    }
                },
            ))
            .child(crate::ui::on_window_mouse(
                {
                    let selection = self.text_selection.clone();
                    move |event, phase, window, _| {
                        if phase == DispatchPhase::Bubble {
                            selection.extend_at(event.position, window);
                        }
                    }
                },
                {
                    let selection = self.text_selection.clone();
                    move |event, phase, _, _| {
                        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                            selection.end_drag();
                        }
                    }
                },
            ))
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::stop))
            .on_action(cx.listener(Self::close_picker))
            .on_action(cx.listener(Self::pick_selected_model))
            .on_action(cx.listener(Self::select_next_model))
            .on_action(cx.listener(Self::select_previous_model))
            .on_action(cx.listener(Self::deny_focused_approval))
            .on_action(cx.listener(Self::submit_focused_answers))
            .on_action(
                cx.listener(|this, _: &crate::actions::CompletionNext, _, cx| {
                    this.move_completion(1, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::actions::CompletionPrevious, _, cx| {
                    this.move_completion(-1, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::actions::AcceptCompletion, window, cx| {
                    this.accept_completion(None, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::actions::CloseCompletion, _, cx| {
                    this.close_completion(cx)
                }),
            )
            .on_drop(
                cx.listener(|this, paths: &gpui::ExternalPaths, window, cx| {
                    this.drop_paths(paths, window, cx)
                }),
            )
            .size_full()
            .flex()
            .flex_row()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .pt_2()
                            .child(transcript),
                    )
                    .child(self.render_composer(cx))
                    .when(self.tree_open, |this| this.child(self.render_tree(cx)))
                    .children(self.review_model_picker.clone()),
            )
            // What the opened subagents did, beside the conversation.
            .children(self.render_subagent_panel(cx))
            .map(|this| {
                // The task list opening or closing above the composer.
                if self.disclosures.take_animating() {
                    window.request_animation_frame();
                }
                this
            })
    }
}

impl ConversationView {
    /// The composer sits over the bottom of the transcript on an opaque backdrop (with
    /// a fade above it). Its height is measured so the transcript can end with a spacer
    /// of the same height: nothing is hidden behind it, and the transcript keeps its size
    /// when the composer grows. The completion menu floats above it without taking space.
    fn floating_composer(
        &self,
        notes: gpui::Div,
        input: gpui::Div,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let solid = gpui::Hsla::from(colors.background);
        let clear = solid.opacity(0.);
        let height = self.composer_height.clone();
        let view = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, _, cx| {
                let measured = f32::from(bounds.size.height);
                if (height.get() - measured).abs() >= 0.5 {
                    height.set(measured);
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.refresh_spacer();
                            cx.notify();
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        div()
            .relative()
            .w_full()
            .flex_shrink_0()
            .pb_3()
            .bg(colors.background)
            .child(
                div()
                    .absolute()
                    .top(px(-COMPOSER_FADE))
                    .left_0()
                    .right_0()
                    .h(px(COMPOSER_FADE))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(clear, 0.),
                        linear_color_stop(solid, 1.),
                    )),
            )
            .child(measure)
            .child(centered(
                div().flex().flex_col().gap_1().child(notes).child(input),
            ))
            .when_some(self.render_completion(cx), |this, menu| {
                this.child(
                    div()
                        .absolute()
                        .bottom(relative(1.))
                        .left_0()
                        .right_0()
                        .child(centered(div().pb_1().child(menu))),
                )
            })
            .into_any_element()
    }

    /// The command, skill or file completion menu above the composer.
    fn render_completion(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let completion = self.completion.as_ref()?;
        let colors = cx.theme().colors.clone();
        let mono = cx.theme().metrics.mono_font.clone();
        Some(
            div()
                .id("completion")
                .flex()
                .flex_col()
                .p_1()
                .rounded(px(8.))
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .max_h(px(280.))
                .overflow_y_scroll()
                .track_scroll(&self.completion_scroll)
                .children(completion.items.iter().enumerate().map(|(index, item)| {
                    let selected = index == completion.selected;
                    let options = completion.kind == super::composer::CompletionKind::Option;
                    div()
                        .id(("completion-item", index))
                        .flex()
                        .items_baseline()
                        .gap_3()
                        .px_2()
                        .py_1()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .when(selected, |this| this.bg(colors.surface_hover))
                        .hover(|s| s.bg(colors.surface_hover))
                        .when(options, |this| {
                            this.child(picker_checkmark(item.current, colors.text))
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(mono.clone())
                                .text_size(px(12.))
                                .child(item.label.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(colors.text_muted)
                                .child(item.detail.clone()),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.accept_completion(Some(index), window, cx);
                        }))
                }))
                .child(
                    div()
                        .px_2()
                        .pt_1()
                        .text_size(px(11.))
                        .text_color(colors.text_muted)
                        .child(match completion.kind {
                            super::composer::CompletionKind::Command => {
                                "↑↓ to choose · Tab or Enter to complete · Esc to close"
                            }
                            super::composer::CompletionKind::File => {
                                "↑↓ to choose · Tab or Enter to insert (a folder opens) · Esc to close"
                            }
                            super::composer::CompletionKind::Skill => {
                                "↑↓ to choose · Tab or Enter to insert · Esc to close"
                            }
                            super::composer::CompletionKind::Option => {
                                "Type to filter · ↑↓ to choose · Tab or Enter to select · Esc to close"
                            }
                        }),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use chrono::{Local, TimeZone as _};
    use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext};
    use zp_agent::{AgentEvent, AgentMessage, AgentToolResult};
    use zp_ai::{
        AssistantContent, AssistantMessage, AssistantMessageEvent, FauxProvider, FauxResponse,
        StopReason, ToolCall,
    };

    use crate::tests::project_dir;
    use crate::tests_conversation::{active, idle, open, send, setup_models};

    use super::{format_message_time, wrappable_error};
    use crate::conversation::ReceivedEvent;
    use crate::conversation::disclosure::DURATION;

    #[test]
    fn message_times_use_local_dates_and_include_the_year_when_it_differs() {
        let local = |year, day, hour, minute| {
            Local
                .with_ymd_and_hms(year, 11, day, hour, minute, 0)
                .unwrap()
        };
        let now = local(2026, 19, 20, 0);
        for (time, expected) in [
            (local(2026, 19, 13, 43), "13:43"),
            (local(2026, 18, 15, 25), "18 Nov 15:25"),
            (local(2025, 18, 15, 25), "18 Nov 2025 15:25"),
        ] {
            assert_eq!(
                format_message_time(time.timestamp_millis(), now).as_deref(),
                Some(expected),
            );
        }
    }

    #[gpui::test]
    fn first_user_message_time_stays_aligned_until_thinking_starts(cx: &mut TestAppContext) {
        let faux = FauxProvider::default();
        let _data = setup_models(cx, &[&faux], false);
        let (_dir, project) = project_dir();
        let window = open(cx, &project);
        let conversation = active(window, cx);
        let offset = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            let message = visual.debug_bounds("user-message-0").unwrap();
            let time = visual.debug_bounds("message-time-0").unwrap();
            time.top() - message.bottom()
        };
        let at = Instant::now();
        conversation.update(cx, |view, cx| {
            view.running = true;
            view.apply_events(
                vec![ReceivedEvent::new(
                    at,
                    AgentEvent::MessageEnd {
                        message: AgentMessage::user("Hello"),
                    },
                )],
                cx,
            );
        });
        let waiting = offset(cx);

        conversation.update(cx, |view, cx| {
            let message = AssistantMessage::empty("faux", "faux", "faux-1");
            view.apply_events(
                vec![
                    ReceivedEvent::new(
                        at,
                        AgentEvent::MessageStart {
                            message: message.into(),
                        },
                    ),
                    ReceivedEvent::new(
                        at,
                        AgentEvent::MessageUpdate {
                            event: AssistantMessageEvent::ThinkingStart {
                                index: 0,
                                redacted: false,
                            },
                        },
                    ),
                ],
                cx,
            );
        });
        assert_eq!(waiting, offset(cx));
    }

    #[gpui::test]
    fn tool_cards_slide_open_and_shut(cx: &mut TestAppContext) {
        let faux = FauxProvider::default();
        let _data = setup_models(cx, &[&faux], false);
        let (_dir, project) = project_dir();
        let window = open(cx, &project);
        let conversation = active(window, cx);
        let call = ToolCall {
            id: "command".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "printf 'one\\ntwo\\nthree\\nfour\\n'"}),
        };
        conversation.update(cx, |view, cx| {
            let mut message = AssistantMessage::empty("faux", "faux", "faux-1");
            message
                .content
                .push(AssistantContent::ToolCall(call.clone()));
            message.stop_reason = StopReason::ToolUse;
            let events = [
                AgentEvent::MessageEnd {
                    message: AgentMessage::user("Run it"),
                },
                AgentEvent::MessageEnd {
                    message: message.into(),
                },
                AgentEvent::ToolExecutionEnd {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    result: AgentToolResult::text("one\ntwo\nthree\nfour"),
                    is_error: false,
                    duration_ms: Some(1),
                },
            ];
            let now = Instant::now();
            view.apply_events(
                events
                    .into_iter()
                    .map(|event| ReceivedEvent::new(now, event))
                    .collect(),
                cx,
            );
        });
        let height = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            VisualTestContext::from_window(window.into(), cx)
                .debug_bounds("disclosure-tool-command")
                .map(|bounds| f32::from(bounds.size.height))
        };
        // The frame a moving block asked for, drawn at the clock's current time.
        let next_frame = |cx: &mut TestAppContext| {
            let requested = window
                .update(cx, |_, window, cx| window.simulate_next_frame(cx))
                .unwrap();
            assert!(requested > 0, "a moving block asks for another frame");
            height(cx)
        };
        let toggle = |cx: &mut TestAppContext| {
            conversation.update(cx, |view, cx| {
                let expanded = view.tool_is_expanded(1, &call, false, cx);
                view.toggle_tool(&call.id, 1, expanded, cx);
                expanded
            })
        };

        // Draw the closed card before starting its opening transition.
        assert_eq!(height(cx), None);
        cx.update(|cx| cx.set_reduce_motion(false));
        assert!(!toggle(cx));
        assert_eq!(height(cx), Some(0.), "opening starts closed");
        cx.executor().advance_clock(DURATION / 2);
        let half = next_frame(cx).unwrap();
        cx.executor().advance_clock(DURATION);
        let full = next_frame(cx).unwrap();
        assert!(0. < half && half < full, "{half} of {full}");

        toggle(cx);
        assert_eq!(height(cx), Some(full), "closing starts open");
        cx.executor().advance_clock(DURATION / 2);
        let closing = next_frame(cx).unwrap();
        assert!(0. < closing && closing < full, "{closing} of {full}");
        cx.executor().advance_clock(DURATION);
        assert_eq!(
            next_frame(cx),
            None,
            "closed: the output is no longer drawn"
        );
    }

    #[gpui::test]
    fn thinking_trims_display_edges_without_losing_streamed_separators(cx: &mut TestAppContext) {
        let faux = FauxProvider::default();
        let _data = setup_models(cx, &[&faux], false);
        let (_dir, project) = project_dir();
        let window = open(cx, &project);
        let conversation = active(window, cx);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_accessibility_activation();
        conversation.update(&mut visual, |view, cx| {
            let message = AssistantMessage::empty("faux", "faux", "faux-1");
            let now = Instant::now();
            view.apply_events(
                vec![
                    ReceivedEvent::new(
                        now,
                        AgentEvent::MessageStart {
                            message: message.into(),
                        },
                    ),
                    ReceivedEvent::new(
                        now,
                        AgentEvent::MessageUpdate {
                            event: AssistantMessageEvent::ThinkingStart {
                                index: 0,
                                redacted: false,
                            },
                        },
                    ),
                ],
                cx,
            );
            view.toggle_thinking_block(0, 0, false, cx);
        });

        let leading = " \r\n\t\u{3000}";
        let first = "First thought\n\n  ";
        let second = "Second thought \r\n\t\n\n";
        for (delta, expected) in [
            (leading, None),
            (first, Some("First thought")),
            (second, Some("First thought\n\n  Second thought")),
        ] {
            conversation.update(&mut visual, |view, cx| {
                view.apply_events(
                    vec![ReceivedEvent::new(
                        Instant::now(),
                        AgentEvent::MessageUpdate {
                            event: AssistantMessageEvent::ThinkingDelta {
                                index: 0,
                                delta: delta.into(),
                            },
                        },
                    )],
                    cx,
                );
            });
            visual.run_until_parked();
            let displayed = visual.update(|window, _| {
                let json = window.debug_a11y_tree_json()?;
                let tree: serde_json::Value = serde_json::from_str(&json).ok()?;
                tree.get("nodes")?
                    .as_object()?
                    .values()
                    .filter_map(|node| {
                        node.get("aria")
                            .and_then(|aria| aria.get("value"))
                            .and_then(serde_json::Value::as_str)
                    })
                    .find(|value| *value == leading || value.contains("First thought"))
                    .map(str::to_owned)
            });
            assert_eq!(displayed.as_deref(), expected);
        }
        conversation.read_with(&visual, |view, _| {
            let AssistantContent::Thinking(thinking) =
                &view.transcript().assistant(0).unwrap().content[0]
            else {
                panic!("expected a thinking block");
            };
            assert_eq!(thinking.thinking, format!("{leading}{first}{second}"));
        });
    }

    #[gpui::test]
    fn messages_and_code_support_drag_selection_and_copy(cx: &mut TestAppContext) {
        let faux = FauxProvider::default();
        faux.push(FauxResponse::text(
            "你好，使用 `cargo test` 检查。\n\n```rust\nfn main() {}\n```",
        ));
        let _data = setup_models(cx, &[&faux], false);
        let (_dir, project) = project_dir();
        let window = open(cx, &project);
        let conversation = active(window, cx);
        send(window, "选择这段用户文本", cx);
        idle(&conversation, 2, cx);
        cx.run_until_parked();
        let selection = conversation.read_with(cx, |view, _| view.text_selection.clone());
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let drag = |from: (&str, usize), to: (&str, usize), cx: &mut VisualTestContext| {
            let start = selection
                .point_for_text(from.0, from.1)
                .unwrap_or_else(|| panic!("start text is rendered: {from:?}"));
            let end = selection
                .point_for_text(to.0, to.1)
                .expect("end text is rendered");
            cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
            cx.simulate_keystrokes("secondary-c");
            cx.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap())
        };
        let user = "选择这段用户文本";
        assert_eq!(drag((user, 6), (user, 18), &mut cx), "这段用户");
        let reply = "你好，使用 cargo test 检查。";
        assert_eq!(drag((reply, 27), (reply, 9), &mut cx), "使用 cargo test ");
        let code = "fn main() {}";
        assert_eq!(drag((code, 0), (code, 12), &mut cx), "fn main() {}");
        assert_eq!(
            drag((reply, 0), (code, 12), &mut cx),
            format!("{reply}\n\nfn main() {{}}")
        );

        cx.simulate_keystrokes("secondary-a secondary-c");
        assert_eq!(
            cx.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap()),
            format!("{reply}\n\n{code}")
        );

        conversation.update(&mut cx, |view, cx| {
            view.set_draft("draft stays editable", cx)
        });
        cx.update(|window, cx| conversation.update(cx, |view, cx| view.focus_composer(window, cx)));
        cx.simulate_keystrokes("secondary-a secondary-c");
        assert_eq!(
            cx.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap()),
            "draft stays editable"
        );
    }

    #[gpui::test]
    fn markdown_links_open_only_allowed_schemes_on_click(cx: &mut TestAppContext) {
        let faux = FauxProvider::default();
        faux.push(FauxResponse::text(
            "[bad](javascript:alert(1)) and [good](https://example.com/docs)",
        ));
        let _data = setup_models(cx, &[&faux], false);
        let (_dir, project) = project_dir();
        let window = open(cx, &project);
        let conversation = active(window, cx);
        send(window, "Links please", cx);
        idle(&conversation, 2, cx);
        cx.run_until_parked();
        let selection = conversation.read_with(cx, |view, _| view.text_selection.clone());
        let reply = "bad and good";
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        let bad = selection.point_for_text(reply, 1).unwrap();
        visual.simulate_click(bad, Modifiers::none());
        assert!(cx.opened_url().is_none());
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        let good = selection.point_for_text(reply, 10).unwrap();
        visual.simulate_click(good, Modifiers::none());
        assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/docs"));
    }

    #[test]
    fn api_errors_have_soft_breaks_in_long_runs_and_keep_existing_newlines() {
        let error = "HTTP 400 Bad Request\n请求 ID: 012345abcdef012345abcdef0";
        assert_eq!(
            wrappable_error(error).as_ref(),
            "HTTP 400 Bad Request\n请求 ID: 012345abcdef\u{200b}012345abcdef\u{200b}0"
        );
    }

    #[gpui::test]
    fn long_api_error_leaves_retry_inside_the_card(cx: &mut TestAppContext) {
        let faux = FauxProvider::default();
        faux.push(FauxResponse::Error(format!(
            "HTTP 400 Bad Request: request_id={}",
            "W".repeat(180)
        )));
        faux.push(FauxResponse::text("Success"));
        let _data = setup_models(cx, &[&faux], false);
        let (_dir, project) = project_dir();
        let window = open(cx, &project);
        let conversation = active(window, cx);
        send(window, "Try a request", cx);
        idle(&conversation, 2, cx);
        cx.run_until_parked();

        let mut visual = VisualTestContext::from_window(window.into(), cx);
        let card = visual.debug_bounds("response-error").unwrap();
        let text = visual.debug_bounds("response-error-text").unwrap();
        let retry = visual.debug_bounds("response-error-retry").unwrap();
        assert!(text.right() <= retry.left(), "{text:?} {retry:?}");
        assert!(retry.right() < card.right(), "{retry:?} {card:?}");
        visual.simulate_click(retry.center(), Modifiers::none());
        idle(&conversation, 2, cx);
        assert_eq!(
            conversation.read_with(cx, |view, _| view.transcript().assistant(1).unwrap().text()),
            "Success"
        );
    }
}
