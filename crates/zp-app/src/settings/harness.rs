//! The Third Harness page: other agent harnesses that subagent profiles can run on,
//! added and managed like providers. Only the harness is managed here (its program, how
//! tasks with write access run, its models); profiles that use its models are made on
//! the Subagents page.

use gpui::{
    AnyElement, App, Context, Entity, Focusable as _, FontWeight, MouseButton, Subscription, Task,
    Window, div, prelude::*, px,
};
use gpui_elements::editable_text::EditableTextState;
use zp_core::subagents::Harness;
use zp_core::subagents::agy::{self, AgyModel, AgySettings, AgyWriteMode};

use super::{
    ButtonKind, SettingsWindow, ago, button, input, page_body, radio, section, text_field,
};
use crate::review_model_picker::ExternalModel;
use crate::store::AppSettings;
use crate::theme::ActiveTheme;

/// The add / edit harness dialog.
pub(super) enum HarnessDialog {
    /// Pick a harness to add.
    Choose,
    /// agy's program and how its tasks run.
    Agy {
        command: Entity<EditableTextState>,
        write_mode: AgyWriteMode,
        sandbox: bool,
        /// Adding (else changing) it.
        adding: bool,
    },
}

#[derive(Default)]
pub(super) struct HarnessState {
    dialog: Option<HarnessDialog>,
    /// agy's version, or why checking it failed (models are kept in the settings).
    check: Option<Result<String, String>>,
    checking: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// The models of the set-up harnesses, for model pickers.
pub(crate) fn external_models(cx: &App) -> Vec<ExternalModel> {
    let Some(agy) = AppSettings::get(cx)
        .harnesses
        .agy
        .as_ref()
        .filter(|agy| agy.is_enabled())
    else {
        return Vec::new();
    };
    agy.models
        .iter()
        .map(|model| ExternalModel {
            spec: Harness::Agy.spec(&model.id),
            name: model.name.clone(),
            harness: Harness::Agy.label(),
        })
        .collect()
}

/// The name agy gives `model`, if it was listed.
pub(crate) fn agy_model_name(model: &str, cx: &App) -> Option<String> {
    AppSettings::get(cx)
        .harnesses
        .agy
        .as_ref()?
        .models
        .iter()
        .find(|listed| listed.id == model)
        .map(|listed| listed.name.clone())
}

impl SettingsWindow {
    /// The open harness dialog (tests).
    #[cfg(all(test, unix))]
    pub(crate) fn harness_dialog_open(&self) -> bool {
        self.harnesses.dialog.is_some()
    }

    /// The agy dialog's program field (tests).
    #[cfg(all(test, unix))]
    pub(crate) fn agy_command_field(&self) -> Option<Entity<EditableTextState>> {
        match &self.harnesses.dialog {
            Some(HarnessDialog::Agy { command, .. }) => Some(command.clone()),
            _ => None,
        }
    }

    /// agy's version, or why checking it failed (tests).
    #[cfg(all(test, unix))]
    pub(crate) fn agy_check(&self) -> Option<&Result<String, String>> {
        self.harnesses.check.as_ref()
    }

    /// Shows `version` as agy's (screenshots).
    #[cfg(feature = "visual-tests")]
    pub(crate) fn show_agy_version(&mut self, version: &str, cx: &mut Context<Self>) {
        self.harnesses.check = Some(Ok(version.to_owned()));
        cx.notify();
    }

    pub(crate) fn open_harness_dialog(&mut self, cx: &mut Context<Self>) {
        self.harnesses.dialog = Some(HarnessDialog::Choose);
        cx.notify();
    }

    /// Opens agy's form: to add it, or to change it once added.
    pub(crate) fn open_agy_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = AppSettings::get(cx).harnesses.agy.clone();
        let adding = current.as_ref().is_none_or(|agy| !agy.is_enabled());
        let current = current.unwrap_or_default();
        let command = input(current.command.clone().unwrap_or_default(), cx);
        command.read(cx).focus_handle(cx).focus(window, cx);
        self.harnesses.dialog = Some(HarnessDialog::Agy {
            command,
            write_mode: current.write_mode.unwrap_or_default(),
            sandbox: current.sandbox == Some(true),
            adding,
        });
        cx.notify();
    }

    pub(crate) fn close_harness_dialog(&mut self, cx: &mut Context<Self>) {
        self.harnesses.dialog = None;
        cx.notify();
    }

    fn set_agy_form(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut AgyWriteMode, &mut bool),
    ) {
        if let Some(HarnessDialog::Agy {
            write_mode,
            sandbox,
            ..
        }) = &mut self.harnesses.dialog
        {
            edit(write_mode, sandbox);
            cx.notify();
        }
    }

    /// Saves agy's form and lists its models.
    pub(crate) fn save_agy(&mut self, cx: &mut Context<Self>) {
        let Some(HarnessDialog::Agy {
            command,
            write_mode,
            sandbox,
            ..
        }) = &self.harnesses.dialog
        else {
            return;
        };
        let command = command.read(cx).as_str().trim().to_owned();
        let (write_mode, sandbox) = (*write_mode, *sandbox);
        let result = AppSettings::update(cx, |settings| {
            let agy = settings
                .harnesses
                .agy
                .get_or_insert_with(AgySettings::default);
            if agy.command() != command.as_str().trim() {
                // Another program: its models are listed again.
                agy.models.clear();
                agy.models_listed_at = None;
            }
            agy.enabled = Some(true);
            agy.command = (!command.is_empty() && command != "agy").then_some(command);
            agy.write_mode = Some(write_mode);
            agy.sandbox = sandbox.then_some(true);
        });
        self.report(result, cx);
        if self.notice.is_none() {
            self.harnesses.dialog = None;
            self.harnesses.check = None;
            self.check_agy(cx);
        }
    }

    pub(crate) fn remove_agy(&mut self, cx: &mut Context<Self>) {
        let result = AppSettings::update(cx, |settings| settings.harnesses.agy = None);
        self.harnesses.check = None;
        self.report(result, cx);
    }

    /// Runs `agy --version` and `agy models` in the background, keeping the models.
    pub(crate) fn check_agy(&mut self, cx: &mut Context<Self>) {
        let command = AppSettings::get(cx)
            .harnesses
            .agy
            .clone()
            .unwrap_or_default()
            .command()
            .to_owned();
        let work = cx.background_spawn(async move {
            (
                agy::version(&command).map_err(|error| format!("{error:#}")),
                agy::list_models(&command).map_err(|error| format!("{error:#}")),
            )
        });
        self.harnesses.checking = Some(cx.spawn(async move |this, cx| {
            let (version, models) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.harnesses.checking = None;
                this.harnesses.check = Some(match (version, &models) {
                    (Ok(version), Ok(_)) => Ok(version),
                    (Ok(version), Err(error)) => Err(format!("agy {version}: {error}")),
                    (Err(error), _) => Err(error),
                });
                if let Ok(models) = models {
                    this.keep_agy_models(models, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn keep_agy_models(&mut self, models: Vec<AgyModel>, cx: &mut Context<Self>) {
        let result = AppSettings::update(cx, |settings| {
            if let Some(agy) = &mut settings.harnesses.agy {
                agy.models = models;
                agy.models_listed_at = Some(zp_ai::now_ms());
            }
        });
        self.report(result, cx);
    }

    // ----- rendering -------------------------------------------------------------------

    pub(super) fn render_harnesses(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let agy = AppSettings::get(cx)
            .harnesses
            .agy
            .clone()
            .filter(AgySettings::is_enabled);
        let mut body = page_body()
            .child(
                div()
                    .pt_3()
                    .flex()
                    .items_start()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Configured harnesses"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(colors.text_muted)
                                    .child(
                                        "Other agents' command lines. Choose their models for \
                                         subagent profiles on the Subagents page.",
                                    ),
                            ),
                    )
                    .child(
                        button("add-harness", "Add Harness…", ButtonKind::Primary, cx)
                            .debug_selector(|| "add-harness".into())
                            .on_click(cx.listener(|this, _, _, cx| this.open_harness_dialog(cx))),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .child(
                        "For each task ZP runs the harness in the project and shows its steps \
                         like a subagent's. The harness applies its own permissions to its \
                         tools: ZP's permission mode does not see them, and their file changes \
                         are not recorded for diffs and reverts.",
                    ),
            );
        match agy {
            None => {
                body = body.child(
                    div()
                        .p_4()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(colors.border)
                        .text_color(colors.text_muted)
                        .child(
                            "No harness is set up yet. Click Add Harness… to run subagents \
                             through another agent's command line, such as agy.",
                        ),
                );
            }
            Some(agy) => body = body.child(self.render_agy_card(&agy, cx)),
        }
        body.into_any_element()
    }

    fn render_agy_card(&self, agy: &AgySettings, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let (status, ok) = match &self.harnesses.check {
            _ if self.harnesses.checking.is_some() => ("Checking…".to_owned(), true),
            Some(Ok(version)) => (format!("agy {version}"), true),
            Some(Err(_)) => ("Not working".to_owned(), false),
            None => (String::new(), true),
        };
        let models = match agy.models_listed_at {
            Some(at) => format!(
                "{} model{} · listed {}",
                agy.models.len(),
                if agy.models.len() == 1 { "" } else { "s" },
                ago(at)
            ),
            None => "Models not listed yet".to_owned(),
        };
        let write_mode = agy.write_mode.unwrap_or_default();
        let access = format!(
            "Write access: {}{}",
            write_mode.label(),
            if agy.sandbox == Some(true) {
                " · sandbox"
            } else {
                ""
            }
        );
        let error = match &self.harnesses.check {
            Some(Err(error)) => Some(error.clone()),
            _ => None,
        };
        div()
            .debug_selector(|| "harness-agy".into())
            .flex()
            .flex_col()
            .gap_1p5()
            .p_3()
            .rounded(px(8.))
            .border_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("agy"))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(colors.text_muted)
                            .child(Harness::Agy.description()),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .debug_selector(|| "harness-agy-status".into())
                            .text_size(px(12.))
                            .text_color(if ok { colors.success } else { colors.error })
                            .child(status),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .child(format!("{} · {models}", agy.command())),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .child(access),
            )
            .children(error.map(|error| {
                div()
                    .text_size(px(12.))
                    .text_color(colors.error)
                    .whitespace_normal()
                    .child(error)
            }))
            .child(
                div()
                    .flex()
                    .gap_1p5()
                    .child(
                        button(
                            "refresh-agy",
                            if self.harnesses.checking.is_some() {
                                "Refreshing…"
                            } else {
                                "Check & Refresh Models"
                            },
                            ButtonKind::Normal,
                            cx,
                        )
                        .debug_selector(|| "refresh-agy".into())
                        .on_click(cx.listener(|this, _, _, cx| this.check_agy(cx))),
                    )
                    .child(
                        button("edit-agy", "Edit", ButtonKind::Normal, cx)
                            .debug_selector(|| "edit-agy".into())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_agy_form(window, cx)),
                            ),
                    )
                    .child(
                        button("remove-agy", "Remove", ButtonKind::Danger, cx)
                            .debug_selector(|| "remove-agy".into())
                            .on_click(cx.listener(|this, _, _, cx| this.remove_agy(cx))),
                    ),
            )
            .into_any_element()
    }

    /// The add / edit dialog over the settings window, if open.
    pub(super) fn render_harness_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.harnesses.dialog.as_ref()?;
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let font_size = theme.metrics.font_size;
        let content = match dialog {
            HarnessDialog::Choose => self.render_choose_harness(cx),
            HarnessDialog::Agy {
                command,
                write_mode,
                sandbox,
                adding,
            } => self.render_agy_form(command, *write_mode, *sandbox, *adding, cx),
        };
        Some(
            div()
                .id("harness-dialog-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(72.))
                .bg(gpui::rgba(0x0000_0088))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_harness_dialog(cx)),
                )
                .child(
                    div()
                        .id("harness-dialog")
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .w(px(560.))
                        .max_h(px(600.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_4()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.surface)
                        .shadow_lg()
                        .text_size(font_size)
                        .child(content),
                )
                .into_any_element(),
        )
    }

    fn render_choose_harness(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let added = AppSettings::get(cx)
            .harnesses
            .agy
            .as_ref()
            .is_some_and(AgySettings::is_enabled);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Add a harness"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .child("Another agent whose command line can run subagent tasks."),
            )
            .child(
                div()
                    .id("choose-agy")
                    .debug_selector(|| "choose-agy".into())
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(colors.border)
                    .cursor_pointer()
                    .hover_style(|s| s.bg(colors.surface_hover))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("agy"))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(colors.text_muted)
                            .child(format!(
                                "{} · agy -p … --output-format stream-json",
                                Harness::Agy.description()
                            )),
                    )
                    .when(added, |row| {
                        row.child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.success)
                                .child("added"),
                        )
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.open_agy_form(window, cx))),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .child("More harnesses will be offered here."),
            )
            .child(
                div().flex().justify_end().child(
                    button("cancel-harness", "Cancel", ButtonKind::Normal, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.close_harness_dialog(cx))),
                ),
            )
            .into_any_element()
    }

    fn render_agy_form(
        &self,
        command: &Entity<EditableTextState>,
        write_mode: AgyWriteMode,
        sandbox: bool,
        adding: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(if adding {
                "Add agy"
            } else {
                "agy"
            }))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.text_muted)
                    .child(
                        "Tasks run as `agy -p <task> --model <model> --output-format \
                         stream-json` in the project. Sign in to agy first (run `agy` once).",
                    ),
            )
            .child(section(
                "Command",
                "`agy` from the PATH, or a path to it.",
                cx,
            ))
            .child(text_field(command, "agy", cx))
            .child(section(
                "Write access",
                "For profiles that can edit files and run commands. Read-only profiles run in \
                 agy's headless default, which denies file changes and the commands it would \
                 ask about.",
                cx,
            ))
            .children(
                AgyWriteMode::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(index, mode)| {
                        radio(
                            ("agy-write-mode", index),
                            mode.label(),
                            mode.description(),
                            mode == write_mode,
                            cx,
                        )
                        .debug_selector(move || format!("agy-write-mode-{index}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_agy_form(cx, |write_mode, _| *write_mode = mode)
                        }))
                    }),
            )
            .child(
                div().flex().child(
                    crate::ui::checkbox(
                        "agy-sandbox",
                        "Run in agy's sandbox (--sandbox, terminal restrictions)",
                        sandbox,
                        cx,
                    )
                    .debug_selector(|| "agy-sandbox".into())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_agy_form(cx, |_, sandbox| *sandbox = !*sandbox)
                    })),
                ),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("cancel-agy", "Cancel", ButtonKind::Normal, cx)
                            .on_click(cx.listener(|this, _, _, cx| this.close_harness_dialog(cx))),
                    )
                    .child(
                        button(
                            "save-agy",
                            if adding { "Add" } else { "Save" },
                            ButtonKind::Primary,
                            cx,
                        )
                        .debug_selector(|| "save-agy".into())
                        .on_click(cx.listener(|this, _, _, cx| this.save_agy(cx))),
                    ),
            )
            .into_any_element()
    }
}
