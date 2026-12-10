//! Conversation tabs: each tab is an independent conversation with its own agent, so
//! several can run at once (background tabs keep running).

use std::path::Path;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Context, Entity, IntoElement, MouseButton,
    PromptLevel, Render, SharedString, Subscription, Window, div, prelude::*, px,
};
use zp_core::app_state::TabState;
use zp_core::panes::{PaneId, PaneNode, SplitDirection};
use zp_session::Session;

use super::{ProjectWindow, RenameTarget, new_session};
use crate::actions::CloseTab;
use crate::context_menu::ContextMenu;
use crate::conversation::{ConversationEvent, ConversationView};
use crate::store::AppStore;
use crate::theme::ActiveTheme;

/// One conversation tab.
pub struct Tab {
    pub conversation: Entity<ConversationView>,
    /// Pinned tabs stay at the front.
    pub pinned: bool,
    /// A preview tab (single click in the sidebar) is replaced by the next preview.
    pub preview: bool,
    /// Finished in the background since it was last shown.
    pub unread: bool,
    /// The pane showing the tab.
    pub pane: PaneId,
    _events: Subscription,
}

/// Drag payload for moving tabs within and between panes.
#[derive(Clone)]
pub(super) struct DraggedTab {
    /// The tab's conversation.
    pub(super) id: gpui::EntityId,
    title: SharedString,
}

struct TabGhost(SharedString);

impl Render for TabGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = &cx.theme().colors;
        div()
            .px_3()
            .py_1()
            .rounded(px(4.))
            .bg(colors.surface_hover)
            .border_1()
            .border_color(colors.accent)
            .text_color(colors.text)
            .child(self.0.clone())
    }
}

impl ProjectWindow {
    #[cfg(feature = "visual-tests")]
    pub fn tabs_mut(&mut self) -> &mut [Tab] {
        &mut self.tabs
    }

    /// The tabs (tests).
    #[cfg(test)]
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    /// Index of the active tab.
    #[cfg(test)]
    pub fn active_index(&self) -> usize {
        self.active
    }

    /// The conversation of the active tab.
    pub fn active_conversation(&self) -> Option<&Entity<ConversationView>> {
        self.tabs.get(self.active).map(|tab| &tab.conversation)
    }

    /// The tab showing session file `path`.
    pub(crate) fn tab_for_file(&self, path: &Path, cx: &App) -> Option<usize> {
        self.tabs
            .iter()
            .position(|tab| tab.conversation.read(cx).session_file().as_deref() == Some(path))
    }

    pub(super) fn index_of(&self, conversation: &Entity<ConversationView>) -> Option<usize> {
        self.tabs
            .iter()
            .position(|tab| &tab.conversation == conversation)
    }

    fn make_tab(
        &mut self,
        session: Session,
        preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Tab {
        let root = self.root.clone();
        let conversation = cx.new(|cx| ConversationView::new(root, session, window, cx));
        let events = cx.subscribe_in(
            &conversation,
            window,
            |this, conversation, event, window, cx| {
                let Some(index) = this.index_of(conversation) else {
                    return;
                };
                match event {
                    ConversationEvent::StatusChanged => {}
                    ConversationEvent::PermissionModeChanged(mode) => {
                        let (root, mode) = (this.root.clone(), *mode);
                        AppStore::update(cx, move |state| {
                            state.project_mut(&root).permission_mode = Some(mode);
                        });
                        this.apply_permissions(cx);
                    }
                    ConversationEvent::RunFinished => {
                        if !this.is_shown(conversation) {
                            this.tabs[index].unread = true;
                        }
                        let view = conversation.read(cx);
                        let body = match view.failure() {
                            Some(error) => format!("Failed: {}", zp_tools::shorten(&error, 120)),
                            None if view.has_plan_for_review() => {
                                "Plan ready for review".to_owned()
                            }
                            None => "Finished".to_owned(),
                        };
                        this.notify_background(conversation, body, window, cx);
                        this.save_tabs(cx);
                        this.load_sessions(cx);
                        this.refresh_branch(window, cx);
                    }
                    ConversationEvent::SessionCreated | ConversationEvent::TitleChanged => {
                        this.load_sessions(cx)
                    }
                    ConversationEvent::Activity => {
                        if this.tabs[index].preview {
                            this.tabs[index].preview = false;
                            this.save_tabs(cx);
                        }
                    }
                    ConversationEvent::Forked(handoff) => {
                        if let Some(session) = handoff.borrow_mut().take() {
                            this.add_tab(session, false, window, cx);
                            this.load_sessions(cx);
                        }
                    }
                    ConversationEvent::ExecutePlanFresh { session, prompt } => {
                        if let Some(session) = session.borrow_mut().take() {
                            let index = this.add_tab(session, false, window, cx);
                            this.tabs[index].conversation.update(cx, |view, cx| {
                                view.execute_approved_plan(prompt.clone(), window, cx);
                            });
                        }
                    }
                    ConversationEvent::FilesChanged => {}
                    ConversationEvent::FilesRestored => {
                        if index == this.active {
                            this.close_diff(window, cx);
                        }
                        this.save_tabs(cx);
                        this.load_sessions(cx);
                    }
                    ConversationEvent::ApprovalRequested(summary) => {
                        let body = format!("Needs approval: {}", zp_tools::shorten(summary, 120));
                        this.notify_background(conversation, body, window, cx);
                    }
                    ConversationEvent::QuestionAsked(question) => {
                        let body = format!("Question: {}", zp_tools::shorten(question, 120));
                        this.notify_background(conversation, body, window, cx);
                    }
                    ConversationEvent::Command(command) => {
                        use crate::conversation::composer::WindowCommand;
                        match command {
                            WindowCommand::NewChat => this.new_tab(window, cx),
                            WindowCommand::Settings => crate::settings::SettingsWindow::open(cx),
                            WindowCommand::Mcp => {
                                crate::settings::SettingsWindow::open_at(
                                    crate::settings::Page::Mcp,
                                    cx,
                                )
                                .detach();
                            }
                            WindowCommand::Reload => this.reload_resources(cx),
                        }
                    }
                    ConversationEvent::OpenDiff { items, index } => {
                        this.open_diff(items.clone(), *index, window, cx)
                    }
                }
                cx.notify();
            },
        );
        Tab {
            conversation,
            pinned: false,
            preview,
            unread: false,
            pane: self.focused_pane(),
            _events: events,
        }
    }

    /// Opens `session` in a new tab of the focused pane and activates it.
    pub(crate) fn add_tab(
        &mut self,
        session: Session,
        preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let pane = self.focused_pane();
        self.add_tab_in(session, preview, pane, window, cx)
    }

    /// Opens `session` in a new tab at the end of `pane` and activates it.
    pub(crate) fn add_tab_in(
        &mut self,
        session: Session,
        preview: bool,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let mut tab = self.make_tab(session, preview, window, cx);
        tab.pane = pane;
        let index = self
            .tabs
            .iter()
            .rposition(|tab| tab.pane == pane)
            .map_or(self.tabs.len(), |last| last + 1);
        self.tabs.insert(index, tab);
        self.activate_tab(index, window, cx);
        index
    }

    /// A system notification about `conversation`, unless the user is looking at it.
    fn notify_background(
        &self,
        conversation: &Entity<ConversationView>,
        body: String,
        window: &mut Window,
        cx: &mut App,
    ) {
        let visible = window.is_window_active() && self.is_shown(conversation);
        if visible {
            return;
        }
        let title = format!("{} — {}", self.name, conversation.read(cx).title());
        crate::notifications::notify(window, conversation.entity_id(), title, body, cx);
    }

    /// Shows the tab of `conversation` (from a notification).
    pub(crate) fn activate_conversation(
        &mut self,
        conversation: gpui::EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.conversation.entity_id() == conversation)
        {
            self.activate_tab(index, window, cx);
            window.activate_window();
        }
    }

    /// A new empty chat.
    pub(crate) fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = new_session(&self.root, cx);
        self.add_tab(session, false, window, cx);
    }

    /// Shows tab `index` in its pane, focuses that pane and its composer, and closes a
    /// diff shown over the pane.
    pub(crate) fn activate_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let pane = tab.pane;
        if let Some(open) = &self.diff
            && open.pane == pane
            && open.view.read(cx).has_unsaved_changes(cx)
        {
            let existing = open.view.clone();
            let weak = cx.entity().downgrade();
            existing.update(cx, |diff, cx| {
                diff.confirm_unsaved(
                    window,
                    cx,
                    Box::new(move |_, window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if this.diff.as_ref().is_some_and(|d| d.pane == pane) {
                                this.diff = None;
                            }
                            if index < this.tabs.len() {
                                let conversation = this.select_tab(index, cx);
                                let focus = conversation.read(cx).composer_focus(cx);
                                focus.focus(window, cx);
                                cx.notify();
                            }
                        });
                    }),
                );
            });
            return;
        }
        if self.diff.as_ref().is_some_and(|diff| diff.pane == pane) {
            self.diff = None;
        }
        let conversation = self.select_tab(index, cx);
        let focus = conversation.read(cx).composer_focus(cx);
        focus.focus(window, cx);
    }

    /// Makes tab `index` the shown tab of its pane and the window's active tab, without
    /// moving the keyboard focus.
    pub(super) fn select_tab(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Entity<ConversationView> {
        let tab = &mut self.tabs[index];
        tab.unread = false;
        self.active = index;
        let conversation = tab.conversation.clone();
        self.pane_active.insert(tab.pane, conversation.entity_id());
        self.changes.update(cx, |panel, cx| {
            panel.set_conversation(Some(conversation.clone()), cx)
        });
        self.sidebar.selected = conversation.read(cx).session_file();
        self.save_tabs(cx);
        cx.notify();
        conversation
    }

    /// Activates the tab `delta` places away in the focused pane, wrapping around.
    pub(crate) fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = self.pane_tabs(self.focused_pane());
        let count = tabs.len() as isize;
        if count == 0 {
            return;
        }
        let current = tabs.iter().position(|&i| i == self.active).unwrap_or(0) as isize;
        let index = tabs[(current + delta).rem_euclid(count) as usize];
        self.activate_tab(index, window, cx);
    }

    /// Activates the `n`th tab of the focused pane (`usize::MAX` for the last).
    pub(crate) fn activate_nth_tab(
        &mut self,
        n: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = self.pane_tabs(self.focused_pane());
        if let Some(&index) = tabs.get(n.min(tabs.len().saturating_sub(1))) {
            self.activate_tab(index, window, cx);
        }
    }

    /// Opens session file `path`, reusing its tab if open. A preview replaces the
    /// current preview tab.
    pub(crate) fn open_session_file(
        &mut self,
        path: &Path,
        preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.tab_for_file(path, cx) {
            if !preview {
                self.tabs[index].preview = false;
            }
            self.activate_tab(index, window, cx);
            return;
        }
        let session = match Session::open(path) {
            Ok(session) => session,
            Err(error) => {
                crate::workspace::report_error("Could not open session", &error, cx);
                return;
            }
        };
        let reusable = self
            .tabs
            .iter()
            .position(|tab| tab.preview && !tab.conversation.read(cx).is_running());
        match reusable.filter(|_| preview) {
            Some(index) => {
                let mut tab = self.make_tab(session, true, window, cx);
                tab.pane = self.tabs[index].pane;
                self.tabs[index] = tab;
                self.activate_tab(index, window, cx);
            }
            None => {
                self.add_tab(session, preview, window, cx);
            }
        }
    }

    /// Closes tab `index`, asking first if its agent is running.
    pub(crate) fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab_then(index, window, cx, |_, _, _| {});
    }

    /// Closes tab `index`, then runs `then`. A running agent is stopped after asking;
    /// if the user keeps it running, the tab stays and `then` does not run.
    pub(crate) fn close_tab_then(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let conversation = tab.conversation.clone();
        if !conversation.read(cx).is_running() {
            self.remove_tab(index, window, cx);
            then(self, window, cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "The agent in this tab is still running.",
            Some("Closing the tab stops it."),
            &["Stop and Close", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                conversation.update(cx, |view, cx| view.abort(cx));
                if let Some(index) = this.index_of(&conversation) {
                    this.remove_tab(index, window, cx);
                }
                then(this, window, cx);
            });
        })
        .detach();
    }

    /// Removes tab `index`. Its pane then shows the tab that took its place (or the one
    /// before, for the last); a pane left without tabs closes.
    fn remove_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        let focused = self
            .tabs
            .get(self.active)
            .map(|tab| tab.conversation.clone());
        let pane = self.tabs[index].pane;
        let position = self
            .pane_tabs(pane)
            .iter()
            .position(|&i| i == index)
            .unwrap_or(0);
        let removed = self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.panes = PaneNode::pane(pane);
            self.pane_active.clear();
            self.new_tab(window, cx);
            return;
        }
        let remaining = self.pane_tabs(pane);
        let mut fallback_pane = pane;
        if remaining.is_empty() {
            fallback_pane = self.remove_pane(pane);
        } else if self.pane_active.get(&pane) == Some(&removed.conversation.entity_id()) {
            let next = remaining[position.min(remaining.len() - 1)];
            self.pane_active
                .insert(pane, self.tabs[next].conversation.entity_id());
        }
        let target = focused
            .filter(|focused| *focused != removed.conversation)
            .and_then(|focused| self.index_of(&focused))
            .or_else(|| self.pane_active_index(fallback_pane))
            .unwrap_or(0);
        self.activate_tab(target, window, cx);
    }

    /// `secondary-w`: closes the active tab; closing the only, empty chat closes the
    /// window.
    pub(crate) fn close_active_tab(
        &mut self,
        _: &CloseTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let only_empty = self.tabs.len() == 1
            && self.tabs[0].conversation.read(cx).is_empty()
            && !self.tabs[0].conversation.read(cx).is_running();
        if only_empty || self.tabs.is_empty() {
            window.remove_window();
        } else {
            self.close_tab(self.active, window, cx);
        }
    }

    /// Closes every tab of `keep`'s pane except `keep`, pinned and running ones.
    pub(crate) fn close_other_tabs(
        &mut self,
        keep: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keep_entity = self.tabs[keep].conversation.clone();
        let pane = self.tabs[keep].pane;
        let active_entity = self.tabs[self.active].conversation.clone();
        self.tabs.retain(|tab| {
            tab.pane != pane
                || tab.conversation == keep_entity
                || tab.pinned
                || tab.conversation.read(cx).is_running()
        });
        if self
            .pane_active
            .get(&pane)
            .is_none_or(|id| !self.tabs.iter().any(|t| t.conversation.entity_id() == *id))
        {
            self.pane_active.insert(pane, keep_entity.entity_id());
        }
        let index = self
            .index_of(&active_entity)
            .or_else(|| self.index_of(&keep_entity))
            .unwrap_or(0);
        self.activate_tab(index, window, cx);
    }

    /// Moves a tab to the place of tab `to`, into that tab's pane, keeping pinned tabs in
    /// front of the others.
    pub(crate) fn move_tab(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from >= self.tabs.len() || from == to {
            return;
        }
        let pane = self
            .tabs
            .get(to)
            .map_or(self.tabs[from].pane, |tab| tab.pane);
        self.place_tab(from, pane, Some(to));
        self.save_tabs(cx);
        cx.notify();
    }

    /// Moves tab `from` into `pane`, at the place of tab `to` or after the pane's last tab,
    /// and shows it there. A pane left without tabs closes. Keeps the active tab.
    pub(super) fn place_tab(&mut self, from: usize, pane: PaneId, to: Option<usize>) {
        let focused = self.tabs[self.active].conversation.clone();
        let source = self.tabs[from].pane;
        let mut tab = self.tabs.remove(from);
        let entity = tab.conversation.entity_id();
        tab.pane = pane;
        let at = match to {
            // Between panes, the tab goes before the one it was dropped on.
            Some(to) if source != pane && from < to => to - 1,
            Some(to) => to.min(self.tabs.len()),
            None => self
                .tabs
                .iter()
                .rposition(|tab| tab.pane == pane)
                .map_or(self.tabs.len(), |last| last + 1),
        };
        self.tabs.insert(at.min(self.tabs.len()), tab);
        self.tabs.sort_by_key(|tab| !tab.pinned);
        if source != pane {
            self.pane_active.insert(pane, entity);
            let left = self.pane_tabs(source);
            if left.is_empty() {
                self.remove_pane(source);
            } else if self.pane_active.get(&source) == Some(&entity) {
                self.pane_active
                    .insert(source, self.tabs[left[0]].conversation.entity_id());
            }
        }
        self.active = self.index_of(&focused).unwrap_or(0);
    }

    /// Moves tab `from` into `pane` (at the place of tab `to`, or last) and activates it.
    pub(super) fn move_tab_to_pane(
        &mut self,
        from: usize,
        pane: PaneId,
        to: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if from >= self.tabs.len() {
            return;
        }
        let conversation = self.tabs[from].conversation.clone();
        self.place_tab(from, pane, to);
        if let Some(index) = self.index_of(&conversation) {
            self.activate_tab(index, window, cx);
        }
    }

    /// Moves tab `from` into a new pane on `direction`'s side of `target`. Splitting a
    /// pane with its only tab does nothing.
    pub(crate) fn split_with_tab(
        &mut self,
        from: usize,
        target: PaneId,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if from >= self.tabs.len()
            || (self.tabs[from].pane == target && self.pane_tabs(target).len() < 2)
        {
            return;
        }
        let pane = self.new_pane_id();
        if self.panes.split(target, pane, direction) {
            self.move_tab_to_pane(from, pane, None, window, cx);
        }
    }

    /// Opens a new chat in a new pane on `direction`'s side of the focused pane.
    pub(crate) fn split_new_chat(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.focused_pane();
        let pane = self.new_pane_id();
        if self.panes.split(target, pane, direction) {
            let session = new_session(&self.root, cx);
            self.add_tab_in(session, false, pane, window, cx);
        }
    }

    pub(crate) fn toggle_pin(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        tab.pinned = !tab.pinned;
        tab.preview = false;
        let active = self.tabs[self.active].conversation.clone();
        self.tabs.sort_by_key(|tab| !tab.pinned);
        self.active = self.index_of(&active).unwrap_or(0);
        self.save_tabs(cx);
        cx.notify();
    }

    /// Persists the tabs of this project.
    pub(crate) fn save_tabs(&self, cx: &mut App) {
        let tabs: Vec<TabState> = self
            .tabs
            .iter()
            .map(|tab| {
                let view = tab.conversation.read(cx);
                TabState {
                    draft: view.draft(cx),
                    leaf_includes_restores: true,
                    session: view.session_file(),
                    leaf: view.leaf_id(),
                    pinned: tab.pinned,
                    pane: tab.pane,
                    pane_active: self.pane_active.get(&tab.pane)
                        == Some(&tab.conversation.entity_id()),
                }
            })
            .collect();
        let root = self.root.clone();
        let active = self.active;
        let panes = matches!(self.panes, PaneNode::Split { .. }).then(|| self.panes.clone());
        AppStore::update(cx, move |state| {
            let project = state.project_mut(&root);
            project.tabs = tabs;
            project.active_tab = active;
            project.panes = panes;
        });
    }

    /// Reopens the tabs saved for this project (or one new chat).
    pub(crate) fn restore_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = AppStore::state(cx).project(&self.root);
        let mut seen = std::collections::HashSet::new();
        for state in saved.tabs {
            let session = match &state.session {
                Some(path) if !seen.insert(path.clone()) => continue,
                Some(path) => match Session::open(path) {
                    Ok(session) => session,
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "could not reopen tab");
                        continue;
                    }
                },
                // Keep every draft, but restore at most one empty unsaved chat per pane.
                None if state.draft.is_empty()
                    && self.tabs.iter().any(|t| {
                        t.pane == state.pane
                            && t.conversation.read(cx).session_file().is_none()
                            && t.conversation.read(cx).draft(cx).is_empty()
                    }) =>
                {
                    continue;
                }
                None => new_session(&self.root, cx),
            };
            let mut tab = self.make_tab(session, false, window, cx);
            tab.pinned = state.pinned;
            tab.pane = state.pane;
            if state.pane_active {
                self.pane_active
                    .insert(state.pane, tab.conversation.entity_id());
            }
            if !state.draft.is_empty() {
                tab.conversation
                    .update(cx, |view, cx| view.set_draft(&state.draft, cx));
            }
            if let Some(leaf) = &state.leaf {
                tab.conversation.update(cx, |view, cx| {
                    view.restore_leaf(leaf, !state.leaf_includes_restores, cx)
                });
            }
            self.tabs.push(tab);
        }
        if self.tabs.is_empty() {
            let session = new_session(&self.root, cx);
            let tab = self.make_tab(session, false, window, cx);
            self.tabs.push(tab);
        }
        self.tabs.sort_by_key(|tab| !tab.pinned);
        self.panes = saved.panes.unwrap_or_default();
        self.reconcile_panes();
        let active = saved.active_tab.min(self.tabs.len() - 1);
        self.activate_tab(active, window, cx);
    }

    // ----- rendering ---------------------------------------------------------------

    pub(crate) fn tab_menu(
        &mut self,
        index: usize,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        let pinned = self.tabs[index].pinned;
        let entity_id = self.tabs[index].conversation.entity_id();
        let title = self.tabs[index].conversation.read(cx).title();
        let pane = self.tabs[index].pane;
        // Moving a pane's only tab into a split of that pane would leave it empty.
        let can_split = self.pane_tabs(pane).len() > 1;
        let menu = ContextMenu::new(window, cx, |menu| {
            let pin = this.clone();
            let rename = this.clone();
            let duplicate = this.clone();
            let close = this.clone();
            let others = this.clone();
            let menu = menu
                .item(if pinned { "Unpin" } else { "Pin" }, move |_, cx| {
                    let _ = pin.update(cx, |this, cx| {
                        if let Some(i) = this
                            .tabs
                            .iter()
                            .position(|t| t.conversation.entity_id() == entity_id)
                        {
                            this.toggle_pin(i, cx);
                        }
                    });
                })
                .item("Rename…", move |window, cx| {
                    let title = title.clone();
                    let _ = rename.update(cx, |this, cx| {
                        this.start_rename(
                            RenameTarget::Tab(entity_id),
                            &title,
                            position,
                            window,
                            cx,
                        )
                    });
                })
                .item("Duplicate", move |window, cx| {
                    let _ =
                        duplicate.update(cx, |this, cx| this.duplicate_tab(entity_id, window, cx));
                });
            let menu = if can_split {
                SplitDirection::ALL
                    .into_iter()
                    .fold(menu.separator(), |menu, direction| {
                        let split = this.clone();
                        menu.item(format!("Split {}", direction.label()), move |window, cx| {
                            let _ = split.update(cx, |this, cx| {
                                if let Some(i) = this
                                    .tabs
                                    .iter()
                                    .position(|t| t.conversation.entity_id() == entity_id)
                                {
                                    let pane = this.tabs[i].pane;
                                    this.split_with_tab(i, pane, direction, window, cx);
                                }
                            });
                        })
                    })
            } else {
                menu
            };
            menu.separator()
                .item("Close", move |window, cx| {
                    let _ = close.update(cx, |this, cx| {
                        if let Some(i) = this
                            .tabs
                            .iter()
                            .position(|t| t.conversation.entity_id() == entity_id)
                        {
                            this.close_tab(i, window, cx);
                        }
                    });
                })
                .item("Close Others", move |window, cx| {
                    let _ = others.update(cx, |this, cx| {
                        if let Some(i) = this
                            .tabs
                            .iter()
                            .position(|t| t.conversation.entity_id() == entity_id)
                        {
                            this.close_other_tabs(i, window, cx);
                        }
                    });
                })
        });
        self.show_menu(menu, position, cx);
    }

    /// Opens a copy of a tab's current branch in a new tab.
    pub(crate) fn duplicate_tab(
        &mut self,
        entity_id: gpui::EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self
            .tabs
            .iter()
            .find(|t| t.conversation.entity_id() == entity_id)
        else {
            return;
        };
        match tab.conversation.read(cx).fork_current(cx) {
            Ok(session) => {
                self.add_tab(session, false, window, cx);
                self.load_sessions(cx);
            }
            Err(error) => crate::workspace::report_error("Could not duplicate", &error, cx),
        }
    }

    fn render_tab_status(&self, index: usize, cx: &App) -> Option<AnyElement> {
        let colors = &cx.theme().colors;
        let tab = &self.tabs[index];
        let view = tab.conversation.read(cx);
        let dot = |color| div().size(px(7.)).rounded_full().bg(color).flex_shrink_0();
        if view.needs_attention() {
            // Waiting for an approval: the most urgent state.
            Some(dot(colors.warning).into_any_element())
        } else if view.is_running() || view.is_compacting() {
            Some(
                dot(colors.accent)
                    .with_animation(
                        ("tab-running", index),
                        Animation::new(Duration::from_millis(1200)).repeat(),
                        |dot, t| dot.opacity(0.35 + 0.65 * (t * std::f32::consts::PI).sin()),
                    )
                    .into_any_element(),
            )
        } else if view.has_failed() {
            Some(dot(colors.error).into_any_element())
        } else if tab.unread {
            Some(dot(colors.accent).into_any_element())
        } else {
            None
        }
    }

    /// The tab bar of `pane`.
    pub(crate) fn render_tab_bar(&self, pane: PaneId, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        let shown = self.pane_active_index(pane);
        // With several panes, the focused one's tab is marked.
        let focused = matches!(self.panes, PaneNode::Split { .. }) && self.focused_pane() == pane;
        let tabs = self.pane_tabs(pane).into_iter().map(|index| {
            let tab = &self.tabs[index];
            let active = Some(index) == shown;
            let title: SharedString = tab.conversation.read(cx).title().into();
            let group = SharedString::from(format!("tab-{index}"));
            let side_width = px(if tab.pinned { 48. } else { 16. });
            div()
                .id(("tab", index))
                .debug_selector(move || format!("tab-{index}"))
                .group(group.clone())
                .h_full()
                .flex()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .min_w(px(80.))
                .max_w(px(220.))
                .px_1p5()
                .border_r_1()
                .border_color(colors.border)
                .cursor_pointer()
                .relative()
                .when(active, |this| this.bg(colors.background))
                .when(active && focused, |this| {
                    this.child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(px(2.))
                            .bg(colors.accent),
                    )
                })
                .when(!active, |this| {
                    this.border_b_1()
                        .text_color(colors.text_muted)
                        .hover(|s| s.bg(colors.surface_hover))
                })
                .child(
                    div()
                        .w(side_width)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .when(tab.pinned, |this| {
                            this.child(
                                div()
                                    .px_1()
                                    .rounded(px(3.))
                                    .text_size(px(10.))
                                    .text_color(colors.text_muted)
                                    .bg(colors.code_background)
                                    .child("pinned"),
                            )
                        })
                        .children(self.render_tab_status(index, cx)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_center()
                        .truncate()
                        .when(tab.preview, |this| this.italic())
                        .child(title.clone()),
                )
                .when(!tab.pinned, |this| {
                    this.child(
                        div()
                            .id(("close-tab", index))
                            .flex_shrink_0()
                            .w(px(16.))
                            .text_center()
                            .rounded(px(3.))
                            .text_color(colors.text_muted)
                            .invisible()
                            .group_hover(group, |s| s.visible())
                            .hover(|s| s.bg(colors.surface_hover).text_color(colors.text))
                            .child("×")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab(index, window, cx)
                            })),
                    )
                })
                .when(tab.pinned, |this| {
                    this.child(div().w(side_width).flex_shrink_0())
                })
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if event.click_count() >= 2
                            && let Some(tab) = this.tabs.get_mut(index)
                        {
                            tab.preview = false;
                        }
                        this.activate_tab(index, window, cx)
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| this.close_tab(index, window, cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.tab_menu(index, event.position, window, cx)
                    }),
                )
                .on_drag(
                    DraggedTab {
                        id: tab.conversation.entity_id(),
                        title: title.clone(),
                    },
                    |dragged, _, _, cx| cx.new(|_| TabGhost(dragged.title.clone())),
                )
                .drag_over::<DraggedTab>(move |style, _, _, _| {
                    style.border_l_2().border_color(gpui::blue())
                })
                .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                    this.pane_drop = None;
                    let Some(from) = this.tab_index(dragged.id) else {
                        return;
                    };
                    if this.tabs[from].pane == pane {
                        this.move_tab(from, index, cx);
                    } else {
                        this.move_tab_to_pane(from, pane, Some(index), window, cx);
                    }
                }))
        });
        let shown_conversation = shown.map(|index| self.tabs[index].conversation.clone());
        let tree_open = shown_conversation
            .as_ref()
            .is_some_and(|c| c.read(cx).is_tree_open());
        div()
            .id(("tab-bar", pane as usize))
            .relative()
            .h(px(36.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .bg(colors.surface)
            // The active tab paints over this line to join the conversation below.
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .w_full()
                    .h(px(1.))
                    .bg(colors.border),
            )
            .child(
                div()
                    .id("tabs")
                    .h_full()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .overflow_x_scroll()
                    .children(tabs),
            )
            .child(
                div()
                    .id("new-tab")
                    .w(px(32.))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(colors.text_muted)
                    .cursor_pointer()
                    .hover(|s| s.text_color(colors.text))
                    .child("+")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let session = new_session(&this.root, cx);
                        this.add_tab_in(session, false, pane, window, cx);
                    })),
            )
            .child(div().flex_1().h_full())
            // Dropping on the bar outside the tabs puts the tab last in this pane.
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                this.pane_drop = None;
                if let Some(from) = this.tab_index(dragged.id) {
                    this.move_tab_to_pane(from, pane, None, window, cx);
                }
            }))
            .child(
                div()
                    .id("tree-toggle")
                    .mb_1()
                    .mr_2()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .text_size(px(12.))
                    .cursor_pointer()
                    .text_color(if tree_open {
                        colors.text
                    } else {
                        colors.text_muted
                    })
                    .when(tree_open, |this| this.bg(colors.surface_hover))
                    .hover(|s| s.text_color(colors.text))
                    .child("Tree")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if let Some(conversation) = &shown_conversation {
                            conversation.update(cx, |view, cx| view.toggle_tree(cx));
                        }
                    })),
            )
    }
}
