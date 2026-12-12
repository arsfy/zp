//! Upward popover card showing real-time context breakdown and prompt cache efficiency.

use std::time::{Duration, Instant};

use gpui::{
    Anchor, AnyElement, App, Context, Div, FontWeight, Hsla, IntoElement, MouseDownEvent, Rgba,
    SharedString, Window, point, prelude::*, px, relative, rgb, svg,
};

use super::ProjectWindow;
use crate::conversation::context_details::{ContextCacheDetails, format_commas};
use crate::theme::ActiveTheme;
use crate::ui::format_tokens;

const ICON_CHART: &[u8] = include_bytes!("../../../../assets/icons/chart-column.svg");
const POPOVER_WIDTH: f32 = 440.0;
const POPOVER_RISE: f32 = 6.0;
pub(super) const POPOVER_DURATION: Duration = Duration::from_millis(140);

/// Animated openness state (0..=1) supporting smooth open, close, and mid-way reversal.
#[derive(Default)]
pub(super) struct PopoverTransition {
    open: bool,
    from: f32,
    since: Option<Instant>,
}

impl PopoverTransition {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn set_open(&mut self, open: bool, cx: &App) {
        if self.open == open {
            return;
        }
        let now = cx.background_executor().now();
        self.from = self.linear_position(now);
        self.open = open;
        self.since = (!cx.reduce_motion()).then_some(now);
    }

    fn linear_position(&mut self, now: Instant) -> f32 {
        let target = if self.open { 1.0 } else { 0.0 };
        let Some(since) = self.since else {
            return target;
        };
        let total = POPOVER_DURATION.mul_f32((target - self.from).abs());
        let elapsed = now.saturating_duration_since(since);
        if total.is_zero() || elapsed >= total {
            self.since = None;
            return target;
        }
        let t = elapsed.as_secs_f32() / total.as_secs_f32();
        self.from + (target - self.from) * t
    }

    /// Returns `(eased_openness, is_moving)`.
    pub(super) fn progress(&mut self, cx: &App) -> (f32, bool) {
        let now = cx.background_executor().now();
        let pos = self.linear_position(now);
        let moving = self.since.is_some();
        (smoothstep(pos), moving)
    }
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl ProjectWindow {
    pub(super) fn toggle_context_popover(&mut self, cx: &mut Context<Self>) {
        let next = !self.context_popover.is_open();
        self.context_popover.set_open(next, cx);
        cx.notify();
    }

    pub(super) fn render_context_popover(
        &self,
        details: &ContextCacheDetails,
        openness: f32,
        closing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let is_dark = cx.theme().is_dark;

        let system_color = rgb(if is_dark { 0x9b6dff } else { 0x7c4dff });
        let chat_color = rgb(if is_dark { 0x4b8bff } else { 0x2f6feb });
        let files_color = rgb(if is_dark { 0x36b599 } else { 0x1a9e7c });
        let latest_color = rgb(if is_dark { 0xe8883c } else { 0xd97324 });
        let track_color = if is_dark {
            rgb(0x2d323e)
        } else {
            rgb(0xe3e6ec)
        };

        let status_dot = if details.cache_read_tokens > 0 {
            colors.success
        } else if details.assistant_turns > 0 {
            colors.warning
        } else {
            colors.text_muted
        };

        let hit_color = if details.cache_read_tokens == 0 {
            colors.warning
        } else if details.cache_hit_rate < 0.4 {
            colors.text
        } else {
            colors.success
        };

        let window_badge = format!(
            "{} Context Window",
            format_context_tokens(details.context_window)
        );

        let card = gpui::div()
            .id("context-details-popover")
            .debug_selector(|| "context-details-popover".into())
            .w(px(POPOVER_WIDTH))
            .bg(colors.surface)
            .border_1()
            .border_color(colors.border)
            .rounded(px(10.))
            .shadow_lg()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .opacity(openness)
            .relative()
            .top(px(POPOVER_RISE * (1.0 - openness)))
            .when(!closing, |this| {
                this.occlude().on_mouse_down_out(cx.listener(
                    |this, event: &MouseDownEvent, _, cx| {
                        if this
                            .context_trigger_bounds
                            .get()
                            .is_some_and(|bounds| bounds.contains(&event.position))
                        {
                            return;
                        }
                        this.context_popover.set_open(false, cx);
                        cx.notify();
                    },
                ))
            })
            .child(render_header(&window_badge, status_dot, &colors))
            .child(divider(colors.border))
            .child(render_composition(
                details,
                system_color,
                chat_color,
                files_color,
                latest_color,
                track_color,
                &colors,
            ))
            .child(divider(colors.border))
            .child(render_cache_performance(details, hit_color, &colors))
            .child(divider(colors.border))
            .child(render_totals_and_cost(details, &colors));

        if openness < 1.0 && openness > 0.0 || closing {
            window.request_animation_frame();
        }

        gpui::deferred(
            gpui::anchored()
                .anchor(Anchor::BottomRight)
                .offset(point(px(0.), px(-8.)))
                .snap_to_window_with_margin(px(8.))
                .child(card),
        )
        .priority(2)
        .into_any_element()
    }
}

fn format_context_tokens(tokens: u64) -> String {
    match tokens {
        1_000..1_000_000 => format!("{:.0}k", tokens as f64 / 1_000.0),
        _ => format_tokens(tokens),
    }
}

fn divider(color: Rgba) -> Div {
    gpui::div().h(px(1.)).w_full().bg(color)
}

fn render_header(window_badge: &str, status_dot: Rgba, colors: &crate::theme::ThemeColors) -> Div {
    gpui::div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            gpui::div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    gpui::div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            svg()
                                .data(ICON_CHART)
                                .size(px(14.))
                                .text_color(colors.text_muted),
                        )
                        .child(
                            gpui::div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child("Context & Cache Details"),
                        )
                        .child(gpui::div().size(px(7.)).rounded_full().bg(status_dot)),
                )
                .child(
                    gpui::div()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(colors.code_background)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(11.))
                        .text_color(colors.text_muted)
                        .child(window_badge.to_owned()),
                ),
        )
        .child(
            gpui::div()
                .text_size(px(12.))
                .text_color(colors.text_muted)
                .child("Real-time context breakdown and prompt caching efficiency"),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_composition(
    details: &ContextCacheDetails,
    system_color: Rgba,
    chat_color: Rgba,
    files_color: Rgba,
    latest_color: Rgba,
    track_color: Rgba,
    colors: &crate::theme::ThemeColors,
) -> Div {
    let active_segments: Vec<(u64, Rgba)> = if details.context_window == 0 {
        Vec::new()
    } else {
        [
            (details.system_tokens, system_color),
            (details.chat_history_tokens, chat_color),
            (details.files_and_code_tokens, files_color),
            (details.latest_response_tokens, latest_color),
        ]
        .into_iter()
        .filter(|(tokens, _)| *tokens > 0)
        .collect()
    };
    let segment_count = active_segments.len();
    let full_bar = details.available_tokens == 0 && details.used_tokens > 0;
    let segments = active_segments
        .into_iter()
        .enumerate()
        .map(|(index, (tokens, color))| {
            let fraction = details.fraction_of_window(tokens);
            gpui::div()
                .h_full()
                .w(relative(fraction))
                .min_w(px(3.))
                .bg(color)
                // GPUI overflow_hidden clips to the bounding rectangle rather than rounded corners,
                // so edge segments carry the track's outer corner radius directly.
                .when(index == 0, |this| this.rounded_l(px(4.)))
                .when(index + 1 == segment_count && full_bar, |this| {
                    this.rounded_r(px(4.))
                })
        });

    let legend_item = |label: &str, tokens: u64, color: Rgba, suffix: &str| -> Div {
        let pct = details.percent_of_window(tokens);
        gpui::div()
            .flex()
            .items_center()
            .gap_1p5()
            .child(gpui::div().size(px(7.)).rounded_full().bg(color))
            .child(
                gpui::div()
                    .text_size(px(11.5))
                    .text_color(colors.text_muted)
                    .child(format!(
                        "{label}: {}{} ({pct:.1}%)",
                        format_tokens(tokens),
                        suffix
                    )),
            )
    };

    gpui::div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            gpui::div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    gpui::div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child("Context Composition"),
                )
                .child(
                    gpui::div()
                        .text_size(px(12.))
                        .text_color(colors.text_muted)
                        .child(format!(
                            "{} / {} tokens · {:.1}% used",
                            format_commas(details.used_tokens),
                            format_commas(details.context_window),
                            details.used_percent
                        )),
                ),
        )
        .child(
            gpui::div()
                .w_full()
                .h(px(10.))
                .rounded(px(4.))
                .bg(track_color)
                .overflow_hidden()
                .flex()
                .flex_row()
                .gap(px(1.))
                .children(segments),
        )
        .child(
            gpui::div()
                .flex()
                .flex_wrap()
                .gap_x_4()
                .gap_y_1p5()
                .child(legend_item(
                    "System",
                    details.system_tokens,
                    system_color,
                    "",
                ))
                .child(legend_item(
                    "Chat History",
                    details.chat_history_tokens,
                    chat_color,
                    "",
                ))
                .child(legend_item(
                    "Files & Code",
                    details.files_and_code_tokens,
                    files_color,
                    "",
                ))
                .child(legend_item(
                    "Latest Response",
                    details.latest_response_tokens,
                    latest_color,
                    "",
                ))
                .child(legend_item(
                    "Available",
                    details.available_tokens,
                    track_color,
                    " tokens",
                )),
        )
}

fn render_cache_performance(
    details: &ContextCacheDetails,
    hit_color: Rgba,
    colors: &crate::theme::ThemeColors,
) -> Div {
    let written_value = if details.cache_write_tokens > 0 {
        format!(
            "{} tokens ({})",
            format_tokens(details.cache_write_tokens),
            details.cache_write_label
        )
    } else {
        "0 tokens".to_owned()
    };
    let savings_color = if details.estimated_savings > 0.0 {
        colors.success
    } else {
        colors.text
    };

    gpui::div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            gpui::div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    gpui::div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child("Cache Performance"),
                )
                .child(
                    gpui::div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hit_color)
                        .child(details.cache_status_label()),
                ),
        )
        .child(
            gpui::div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(leader_row(
                    "Cache Read / Hit",
                    format!(
                        "{} tokens ({:.1}%)",
                        format_tokens(details.cache_read_tokens),
                        details.cache_read_percent
                    ),
                    colors.text,
                    colors,
                ))
                .child(leader_row(
                    "Cache Written",
                    written_value,
                    colors.text,
                    colors,
                ))
                .child(leader_row(
                    "Estimated Savings",
                    format!(
                        "${:.4} ({:.1}% saved)",
                        details.estimated_savings, details.savings_percent
                    ),
                    savings_color,
                    colors,
                )),
        )
        .child(
            gpui::div()
                .text_size(px(11.5))
                .text_color(colors.text_muted)
                .child(details.cache_footnote()),
        )
}

fn leader_row(
    label: &'static str,
    value: impl Into<SharedString>,
    value_color: Rgba,
    colors: &crate::theme::ThemeColors,
) -> Div {
    let leader_color = Hsla::from(colors.border).opacity(0.75);
    gpui::div()
        .flex()
        .items_center()
        .gap_2()
        .text_size(px(12.))
        .child(gpui::div().text_color(colors.text_muted).child(label))
        .child(
            gpui::div()
                .flex_1()
                .min_w(px(12.))
                .h(px(1.))
                .bg(leader_color),
        )
        .child(gpui::div().text_color(value_color).child(value.into()))
}

fn render_totals_and_cost(
    details: &ContextCacheDetails,
    colors: &crate::theme::ThemeColors,
) -> Div {
    gpui::div()
        .flex()
        .gap_4()
        .child(
            gpui::div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    gpui::div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child("Tokens & Cost"),
                )
                .child(
                    gpui::div()
                        .text_size(px(12.))
                        .text_color(colors.text)
                        .child(format!("Tokens ({})", format_tokens(details.total_tokens))),
                )
                .child(
                    gpui::div()
                        .text_size(px(11.5))
                        .text_color(colors.text_muted)
                        .child(format!(
                            "Input: {} · Output: {}",
                            format_tokens(details.total_input_tokens),
                            format_tokens(details.total_output_tokens)
                        )),
                ),
        )
        .child(
            gpui::div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    gpui::div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child("Estimated Cost"),
                )
                .child(
                    gpui::div()
                        .text_size(px(12.))
                        .text_color(colors.text)
                        .child(format!("${:.4}", details.total_cost)),
                )
                .child(
                    gpui::div()
                        .text_size(px(11.5))
                        .text_color(colors.text_muted)
                        .child(format!(
                            "Input: ${:.4} · Output: ${:.4}",
                            details.input_cost, details.output_cost
                        )),
                ),
        )
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    #[gpui::test]
    fn popover_transition_animates_open_and_close(cx: &mut TestAppContext) {
        let mut transition = PopoverTransition::default();
        assert_eq!(cx.update(|cx| transition.progress(cx)), (0.0, false));

        cx.update(|cx| transition.set_open(true, cx));
        assert_eq!(cx.update(|cx| transition.progress(cx)), (0.0, true));

        cx.executor().advance_clock(POPOVER_DURATION / 2);
        let (mid, moving) = cx.update(|cx| transition.progress(cx));
        assert!(moving && (mid - 0.5).abs() < 1e-3, "mid={mid}");

        cx.executor().advance_clock(POPOVER_DURATION / 2);
        assert_eq!(cx.update(|cx| transition.progress(cx)), (1.0, false));

        // Closing animates smoothly back down to 0.
        cx.update(|cx| transition.set_open(false, cx));
        let (start_close, moving) = cx.update(|cx| transition.progress(cx));
        assert!(moving && (start_close - 1.0).abs() < 1e-3);

        cx.executor().advance_clock(POPOVER_DURATION / 2);
        let (mid_close, moving) = cx.update(|cx| transition.progress(cx));
        assert!(
            moving && (mid_close - 0.5).abs() < 1e-3,
            "mid_close={mid_close}"
        );

        cx.executor().advance_clock(POPOVER_DURATION / 2);
        assert_eq!(cx.update(|cx| transition.progress(cx)), (0.0, false));
    }
}
