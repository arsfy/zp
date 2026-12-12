//! The window of one project: sessions sidebar, conversation tabs, changes panel and
//! status bar.

mod context_popover;
mod panes;
mod session_delete_dialog;
mod sidebar;
mod tabs;
mod terminal_panel;

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, Context, DismissEvent, DragMoveEvent, Entity, FocusHandle, Focusable,
    FontWeight, IntoElement, Pixels, Point, Render, Rgba, SharedString, Subscription, Window,
    anchored, canvas, deferred, div, prelude::*, px, svg,
};
use gpui_elements::editable_text::{EditableTextState, StringStorage, TextChanged, text_input};
use zp_core::app_state::PanelLayout;
use zp_core::panes::{PaneId, PaneNode, SplitDirection};
use zp_core::settings::{PanelSettings, PanelSide};
use zp_session::{Session, SessionManager};

use crate::actions::{
    ActivateTab, CancelRename, ClearSessionSearch, ConfirmRename, NewChat, NextTab, OpenFolder,
    OpenSelectedSession, PROJECT_CONTEXT, PreviousTab, SelectNextSession, SelectPreviousSession,
    SplitDown, SplitLeft, SplitRight, SplitUp, ToggleRightPanel, ToggleSessionTree, ToggleSidebar,
};
use crate::changes_panel::{ChangesMode, ChangesPanel, ChangesPanelEvent};
use crate::context_menu::ContextMenu;
use crate::diff_view::{DiffItem, DiffLayout, DiffView, DiffViewEvent};
use crate::store::{AppPaths, AppSettings, AppStore};
use crate::theme::{ActiveTheme, Theme};
use crate::ui::{CUSTOM_TITLE_BAR, title_bar};
use crate::workspace::{self, Workspaces};

pub use panes::PaneDrop;
pub use tabs::Tab;

const SIDEBAR_WIDTH: (f32, f32) = (160.0, 480.0);
const RIGHT_PANEL_WIDTH: (f32, f32) = (220.0, 640.0);
/// The conversation column never gets narrower than this when resizing panels.
const CENTER_MIN_WIDTH: f32 = 320.0;
/// Width of the invisible grab area centered on a panel's border.
const RESIZE_HANDLE_WIDTH: f32 = 8.0;

const ICON_STATUS_ALERT: &[u8] = include_bytes!("../../../../assets/icons/circle-alert.svg");
const ICON_STATUS_ACTIVITY: &[u8] = include_bytes!("../../../../assets/icons/activity.svg");
const ICON_STATUS_TOKENS: &[u8] = include_bytes!("../../../../assets/icons/zap.svg");
const ICON_STATUS_CACHE: &[u8] = include_bytes!("../../../../assets/icons/database.svg");
const ICON_STATUS_TTFT: &[u8] = include_bytes!("../../../../assets/icons/clock.svg");
const ICON_STATUS_SPEED: &[u8] = include_bytes!("../../../../assets/icons/gauge.svg");
const ICON_STATUS_COST: &[u8] = include_bytes!("../../../../assets/icons/circle-dollar-sign.svg");
const ICON_STATUS_CONTEXT: &[u8] = include_bytes!("../../../../assets/icons/chart-pie.svg");

/// Which panel a resize drag moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelEdge {
    /// The sessions sidebar.
    Sidebar,
    /// The changes panel.
    Right,
}

impl PanelEdge {
    fn other(self) -> Self {
        match self {
            Self::Sidebar => Self::Right,
            Self::Right => Self::Sidebar,
        }
    }

    /// The window edge the panel is docked to.
    fn side(self, sides: &PanelSettings) -> PanelSide {
        match self {
            Self::Sidebar => sides.sessions(),
            Self::Right => sides.changes(),
        }
    }

    fn visible(self, layout: &PanelLayout) -> bool {
        match self {
            Self::Sidebar => layout.sidebar_visible,
            Self::Right => layout.right_panel_visible,
        }
    }

    fn width(self, layout: &PanelLayout) -> f32 {
        match self {
            Self::Sidebar => layout.sidebar_width,
            Self::Right => layout.right_panel_width,
        }
    }

    fn width_mut(self, layout: &mut PanelLayout) -> &mut f32 {
        match self {
            Self::Sidebar => &mut layout.sidebar_width,
            Self::Right => &mut layout.right_panel_width,
        }
    }

    /// Minimum and maximum width.
    fn limits(self) -> (f32, f32) {
        match self {
            Self::Sidebar => SIDEBAR_WIDTH,
            Self::Right => RIGHT_PANEL_WIDTH,
        }
    }

    /// Width of the visible panels between this panel and its window edge. When both
    /// panels share an edge, the sessions sidebar is the outer one.
    fn outer_offset(self, layout: &PanelLayout, sides: &PanelSettings) -> f32 {
        let other = self.other();
        if self == Self::Right && other.visible(layout) && other.side(sides) == self.side(sides) {
            other.width(layout)
        } else {
            0.0
        }
    }
}

/// Drag payload of a panel resize handle.
#[derive(Clone, Copy, Debug)]
struct PanelResize(PanelEdge);

/// Invisible drag preview for resize handles.
struct NoPreview;

impl Render for NoPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// What a rename applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameTarget {
    /// The session of a tab (by its conversation).
    Tab(gpui::EntityId),
    /// A session file not open in any tab.
    Session(PathBuf),
    /// A terminal of the terminal panel.
    Terminal(gpui::EntityId),
}

struct Rename {
    target: RenameTarget,
    input: Entity<EditableTextState>,
    position: Point<Pixels>,
}

struct OpenPalette {
    view: Entity<crate::command_palette::CommandPalette>,
    _events: Vec<Subscription>,
}

struct OpenDiff {
    view: Entity<DiffView>,
    /// The pane it is shown in, over its conversation.
    pane: PaneId,
    _events: Subscription,
}

struct OpenMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    _dismiss: Subscription,
}

/// Root view of a project window.
pub struct ProjectWindow {
    root: PathBuf,
    name: String,
    branch: Option<String>,
    layout: PanelLayout,
    /// Every tab; each pane shows its own tabs in this order.
    tabs: Vec<Tab>,
    /// The active tab: the one shown in the focused pane.
    active: usize,
    /// How the conversation area is split into panes.
    panes: PaneNode,
    /// The conversation each pane shows.
    pane_active: HashMap<PaneId, gpui::EntityId>,
    next_pane: PaneId,
    /// Where a dragged tab would land: a pane and the part of it under the pointer.
    pane_drop: Option<(PaneId, PaneDrop)>,
    sidebar: sidebar::Sidebar,
    menu: Option<OpenMenu>,
    rename: Option<Rename>,
    changes: Entity<ChangesPanel>,
    /// A diff shown instead of the active conversation.
    diff: Option<OpenDiff>,
    diff_layout: DiffLayout,
    /// Whether the trust question is on screen.
    trust_prompt_open: bool,
    /// The trust the MCP servers were started with.
    trusted_mcp: Option<bool>,
    /// Follows the project's MCP servers.
    mcp_task: gpui::Task<()>,
    palette: Option<OpenPalette>,
    context_popover: context_popover::PopoverTransition,
    context_trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The terminal panel's terminals.
    terminals: terminal_panel::Terminals,
    focus_handle: FocusHandle,
    subscriptions: Vec<Subscription>,
}

impl ProjectWindow {
    /// The window title for a project: `name — branch`.
    pub fn title_for(root: &Path) -> String {
        let name = zp_core::project::project_name(root);
        match zp_core::project::git_branch(root) {
            Some(branch) => format!("{name} — {branch}"),
            None => name,
        }
    }

    /// A window restoring the project's tabs.
    pub fn new(root: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::empty(root, window, cx);
        this.restore_tabs(window, cx);
        this.check_trust(window, cx);
        this
    }

    // ----- permissions and trust -----------------------------------------------------

    /// Applies the project's current permission policy and trust to every tab.
    pub(crate) fn apply_permissions(&mut self, cx: &mut Context<Self>) {
        let policy = crate::approvals::project_policy(&self.root, cx);
        let trusted = crate::approvals::is_trusted(&self.root, cx);
        let trust_changed =
            crate::mcp::hub(&self.root, cx).is_some() && self.trusted_mcp != Some(trusted);
        for tab in &self.tabs {
            tab.conversation.update(cx, |view, cx| {
                view.set_permission_policy(policy.clone(), cx);
                view.set_trusted(trusted);
            });
        }
        if trust_changed {
            // The project's own servers, templates and skills only load when trusted.
            self.reload_resources(cx);
        }
        cx.notify();
    }

    /// Starts the project's MCP servers and updates the tabs whenever they change.
    fn watch_mcp(root: &Path, cx: &mut Context<Self>) -> gpui::Task<()> {
        let hub = crate::mcp::start(root, cx);
        let mut changes = hub.subscribe();
        cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                let alive = this.update(cx, |this, cx| {
                    for tab in &this.tabs {
                        tab.conversation
                            .update(cx, |view, cx| view.refresh_tools(cx));
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
    }

    /// Opens (or closes) the command palette.
    pub(crate) fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.take().is_some() {
            self.focus_active(window, cx);
            cx.notify();
            return;
        }
        let view = cx.new(|cx| crate::command_palette::CommandPalette::new(window, cx));
        let events = vec![
            cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
                crate::command_palette::PaletteEvent::Run(action) => {
                    this.palette = None;
                    this.focus_active(window, cx);
                    window.dispatch_action(action.boxed_clone(), cx);
                    cx.notify();
                }
            }),
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.palette = None;
                this.focus_active(window, cx);
                cx.notify();
            }),
        ];
        self.palette = Some(OpenPalette {
            view,
            _events: events,
        });
        cx.notify();
    }

    /// The open command palette (tests).
    #[cfg(test)]
    pub fn palette(&self) -> Option<Entity<crate::command_palette::CommandPalette>> {
        self.palette.as_ref().map(|p| p.view.clone())
    }

    /// `/reload`: re-reads templates, skills and the MCP configuration.
    pub(crate) fn reload_resources(&mut self, cx: &mut Context<Self>) {
        self.trusted_mcp = Some(crate::approvals::is_trusted(&self.root, cx));
        let root = self.root.clone();
        self.mcp_task = Self::watch_mcp(&root, cx);
        for tab in &self.tabs {
            tab.conversation
                .update(cx, |view, cx| view.refresh_resources(cx));
        }
        cx.notify();
    }

    /// Asks whether to trust the project the first time it has instructions or settings.
    fn check_trust(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if AppStore::state(cx).project(&self.root).trusted.is_none()
            && !zp_core::project::trust_files(&self.root).is_empty()
        {
            self.prompt_trust(window, cx);
        }
    }

    /// Whether the project's instructions and settings are ignored.
    fn is_restricted(&self, cx: &App) -> bool {
        AppStore::state(cx).project(&self.root).trusted != Some(true)
            && !zp_core::project::trust_files(&self.root).is_empty()
    }

    /// Asks the user whether to trust the project and applies the answer.
    pub(crate) fn prompt_trust(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.trust_prompt_open {
            return;
        }
        let files: Vec<String> = zp_core::project::trust_files(&self.root)
            .iter()
            .map(|file| {
                file.strip_prefix(&self.root)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| zp_core::project::tilde_path(file))
            })
            .collect();
        let detail = format!(
            "This folder has instructions or settings for AI agents:\n{}\n\nA trusted project's \
             files can tell the agent what to do and change its permissions. If you don't \
             trust the folder's authors, ZP ignores them.",
            files.join("\n")
        );
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            "Do you trust this project?",
            Some(&detail),
            &["Trust Project", "Don't Trust"],
            cx,
        );
        self.trust_prompt_open = true;
        cx.spawn_in(window, async move |this, cx| {
            let trusted = answer.await.ok().map(|answer| answer == 0);
            let _ = this.update(cx, |this, cx| {
                this.trust_prompt_open = false;
                if let Some(trusted) = trusted {
                    let root = this.root.clone();
                    AppStore::update(cx, move |state| {
                        state.project_mut(&root).trusted = Some(trusted);
                    });
                    this.apply_permissions(cx);
                }
            });
        })
        .detach();
    }

    /// A window with one tab showing `session`.
    #[cfg(feature = "visual-tests")]
    pub fn new_with_session(
        root: PathBuf,
        session: Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::empty(root, window, cx);
        this.add_tab(session, false, window, cx);
        this
    }

    fn empty(root: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let layout = AppStore::state(cx).project(&root).layout;

        let geometry_root = root.clone();
        let search = cx.new(|cx| EditableTextState::new(StringStorage::default(), cx));
        let changes = cx.new(|cx| ChangesPanel::new(root.clone(), cx));
        let subscriptions = vec![
            cx.subscribe_in(&changes, window, |this, _, event, window, cx| match event {
                ChangesPanelEvent::OpenDiff { items, index } => {
                    this.open_diff(items.clone(), *index, window, cx)
                }
                ChangesPanelEvent::RepositoryChanged => this.refresh_branch(window, cx),
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                if Theme::sync_with_appearance(window.appearance(), cx) {
                    cx.refresh_windows();
                }
            }),
            cx.observe_window_bounds(window, move |_, window, cx| {
                let geometry = workspace::capture_geometry(window, cx);
                AppStore::update(cx, |state| {
                    state.project_mut(&geometry_root).window = Some(geometry);
                });
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.refresh(window, cx);
                }
            }),
            cx.subscribe(&search, |this, _, _: &TextChanged, cx| {
                this.sidebar.on_search_changed();
                cx.notify();
            }),
            cx.on_release(|this, cx| {
                crate::mcp::stop(&this.root, cx);
                Workspaces::project_closed(&this.root, cx);
            }),
        ];

        let mcp_task = Self::watch_mcp(&root, cx);
        let trusted_mcp = Some(crate::approvals::is_trusted(&root, cx));
        let mut this = Self {
            mcp_task,
            name: zp_core::project::project_name(&root),
            branch: None,
            root,
            layout,
            tabs: Vec::new(),
            active: 0,
            panes: PaneNode::default(),
            pane_active: HashMap::new(),
            next_pane: 1,
            pane_drop: None,
            sidebar: sidebar::Sidebar::new(search),
            menu: None,
            rename: None,
            changes,
            diff: None,
            diff_layout: DiffLayout::Unified,
            trust_prompt_open: false,
            trusted_mcp,
            palette: None,
            context_popover: context_popover::PopoverTransition::default(),
            context_trigger_bounds: Rc::new(Cell::new(None)),
            terminals: Default::default(),
            focus_handle,
            subscriptions,
        };
        if this.layout.terminal_visible {
            this.ensure_terminal(window, cx);
        }
        this.refresh_branch(window, cx);
        this.load_sessions(cx);
        this.changes.update(cx, |panel, cx| {
            panel.set_visible(this.layout.right_panel_visible, cx)
        });
        this
    }

    /// The project directory.
    #[cfg(test)]
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn has_running_work(&self, cx: &App) -> bool {
        self.terminals.has_tabs()
            || self
                .tabs
                .iter()
                .any(|tab| tab.conversation.read(cx).is_busy())
    }

    pub fn has_update_interruptions(&self, cx: &App) -> bool {
        self.has_running_work(cx)
            || self
                .diff
                .as_ref()
                .is_some_and(|diff| diff.view.read(cx).has_unsaved_changes(cx))
            || self
                .tabs
                .iter()
                .any(|tab| !tab.conversation.read(cx).draft(cx).is_empty())
    }

    /// Saves the current workspace before replacing the window's root view.
    pub(crate) fn prepare_folder_switch(&mut self, cx: &mut App) -> PathBuf {
        self.save_tabs(cx);
        for tab in &self.tabs {
            if tab.conversation.read(cx).is_busy() {
                tab.conversation
                    .update(cx, |view, cx| view.stop_for_folder_switch(cx));
            }
        }
        self.subscriptions.clear();
        self.tabs.clear();
        self.terminals = Default::default();
        crate::mcp::stop(&self.root, cx);
        self.root.clone()
    }

    /// The current panel layout.
    #[cfg(test)]
    pub fn layout(&self) -> &PanelLayout {
        &self.layout
    }

    /// Re-reads the branch (updating the title) and the session list.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_branch(window, cx);
        self.load_sessions(cx);
        if self.layout.right_panel_visible && self.changes.read(cx).mode() == ChangesMode::Git {
            self.changes.update(cx, |panel, cx| panel.refresh_git(cx));
        }
        cx.notify();
    }

    /// Re-reads the branch, updating the title.
    fn refresh_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let branch = zp_core::project::git_branch(&self.root);
        if branch != self.branch || self.branch.is_none() {
            self.branch = branch;
            window.set_window_title(&Self::title_for(&self.root));
        }
        cx.notify();
    }

    /// The changes panel (tests).
    #[cfg(any(test, feature = "visual-tests"))]
    pub fn changes_panel(&self) -> &Entity<ChangesPanel> {
        &self.changes
    }

    /// The diff shown instead of the conversation (tests).
    #[cfg(test)]
    pub fn diff_view(&self) -> Option<Entity<DiffView>> {
        self.diff.as_ref().map(|diff| diff.view.clone())
    }

    /// Shows `items` in a diff view over the conversation, asking first if the currently
    /// open diff has unsaved edits.
    pub(crate) fn open_diff(
        &mut self,
        items: Vec<DiffItem>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(open) = &self.diff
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
                            this.show_diff_now(items, index, window, cx);
                        });
                    }),
                );
            });
            return;
        }
        self.show_diff_now(items, index, window, cx);
    }

    fn show_diff_now(
        &mut self,
        items: Vec<DiffItem>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let layout = self.diff_layout;
        let view = cx.new(|cx| DiffView::new(items, index, layout, cx));
        let events = cx.subscribe_in(&view, window, |this, view, event, window, cx| match event {
            DiffViewEvent::Close => {
                this.diff_layout = view.read(cx).layout();
                this.close_diff(window, cx);
            }
            DiffViewEvent::Saved => {
                this.changes.update(cx, |panel, cx| {
                    panel.refresh(cx);
                    panel.refresh_git(cx);
                });
            }
        });
        view.read(cx).focus_handle(cx).focus(window, cx);
        self.diff = Some(OpenDiff {
            view,
            pane: self.focused_pane(),
            _events: events,
        });
        cx.notify();
    }

    pub(crate) fn close_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(diff) = self.diff.take() {
            self.diff_layout = diff.view.read(cx).layout();
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    fn save_layout(&self, cx: &mut App) {
        let root = self.root.clone();
        let layout = self.layout.clone();
        AppStore::update(cx, move |state| state.project_mut(&root).layout = layout);
    }

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.layout.sidebar_visible = !self.layout.sidebar_visible;
        self.save_layout(cx);
        cx.notify();
    }

    fn toggle_right_panel(&mut self, _: &ToggleRightPanel, _: &mut Window, cx: &mut Context<Self>) {
        self.layout.right_panel_visible = !self.layout.right_panel_visible;
        self.changes.update(cx, |panel, cx| {
            panel.set_visible(self.layout.right_panel_visible, cx)
        });
        self.save_layout(cx);
        cx.notify();
    }

    fn toggle_session_tree(
        &mut self,
        _: &ToggleSessionTree,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(conversation) = self.active_conversation() {
            conversation.update(cx, |view, cx| view.toggle_tree(cx));
        }
    }

    fn on_resize_drag(
        &mut self,
        event: &DragMoveEvent<PanelResize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let PanelResize(edge) = *event.drag(cx);
        resize_layout(
            &mut self.layout,
            &AppSettings::panels(cx),
            edge,
            event.event.position.x.as_f32(),
            window.viewport_size().width.as_f32(),
        );
        self.save_layout(cx);
        cx.notify();
    }

    // ----- menus and rename ----------------------------------------------------------

    /// Shows `menu` at `position` (window coordinates).
    fn show_menu(
        &mut self,
        menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let dismiss = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.menu = None;
            cx.notify();
        });
        self.menu = Some(OpenMenu {
            menu,
            position,
            _dismiss: dismiss,
        });
        cx.notify();
    }

    /// The open context menu (tests).
    #[cfg(test)]
    pub fn context_menu(&self) -> Option<Entity<ContextMenu>> {
        self.menu.as_ref().map(|open| open.menu.clone())
    }

    /// Starts renaming `target`, prefilled with `current`.
    fn start_rename(
        &mut self,
        target: RenameTarget,
        current: &str,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = current.to_owned();
        let input = cx.new(|cx| EditableTextState::new(StringStorage::from(current), cx));
        input.update(cx, |input, cx| input.select_document(cx));
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.rename = Some(Rename {
            target,
            input,
            position,
        });
        cx.notify();
    }

    /// The rename in progress (tests): its target and input.
    #[cfg(test)]
    pub fn rename_input(&self) -> Option<(RenameTarget, Entity<EditableTextState>)> {
        self.rename
            .as_ref()
            .map(|rename| (rename.target.clone(), rename.input.clone()))
    }

    pub(crate) fn confirm_rename(
        &mut self,
        _: &ConfirmRename,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rename) = self.rename.take() else {
            return;
        };
        let name = rename.input.read(cx).as_str().trim().to_owned();
        let name = (!name.is_empty()).then_some(name);
        if let RenameTarget::Terminal(id) = rename.target {
            self.rename_terminal(id, name, window, cx);
            return;
        }
        let result = match rename.target {
            RenameTarget::Terminal(_) => Ok(()),
            RenameTarget::Tab(id) => {
                match self.tabs.iter().find(|t| t.conversation.entity_id() == id) {
                    Some(tab) => tab
                        .conversation
                        .update(cx, |view, cx| view.rename(name, cx)),
                    None => Ok(()),
                }
            }
            RenameTarget::Session(path) => match self.tab_for_file(&path, cx) {
                Some(index) => {
                    let conversation = self.tabs[index].conversation.clone();
                    conversation.update(cx, |view, cx| view.rename(name, cx))
                }
                None => Session::open(&path)
                    .and_then(|mut session| session.append_session_info(name).map(|_| ())),
            },
        };
        if let Err(error) = result {
            workspace::report_error("Could not rename the session", &error, cx);
        }
        self.load_sessions(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    fn cancel_rename(&mut self, _: &CancelRename, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.rename.take().map(|rename| rename.target);
        if matches!(target, Some(RenameTarget::Terminal(_))) {
            self.focus_terminal(window, cx);
        } else {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut App) {
        match self.active_conversation() {
            Some(conversation) => {
                let focus = conversation.read(cx).composer_focus(cx);
                focus.focus(window, cx);
            }
            None => self.focus_handle.focus(window, cx),
        }
    }

    // ----- rendering ---------------------------------------------------------------

    /// The grab area for resizing a panel, centered on its border like Zed's: nothing
    /// is drawn, the cursor changes, and pressing anywhere on the border line starts the
    /// resize. Laid over the whole panel row (after the center column), so neither the
    /// panel nor the center covers it.
    fn resize_handle(&self, edge: PanelEdge, sides: &PanelSettings) -> impl IntoElement {
        let half = RESIZE_HANDLE_WIDTH / 2.0;
        // The panel's border is its innermost pixel column.
        let border = edge.outer_offset(&self.layout, sides) + edge.width(&self.layout);
        let inset = px(border - 0.5 - half);
        div()
            .id(match edge {
                PanelEdge::Sidebar => "resize-sidebar",
                PanelEdge::Right => "resize-right-panel",
            })
            .absolute()
            .top_0()
            .bottom_0()
            .w(px(RESIZE_HANDLE_WIDTH))
            .map(|this| match edge.side(sides) {
                PanelSide::Left => this.left(inset),
                PanelSide::Right => this.right(inset),
            })
            .cursor_col_resize()
            .on_drag(PanelResize(edge), |_, _, _, cx| cx.new(|_| NoPreview))
    }

    fn render_center(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("center")
            .flex_1()
            .min_w(px(CENTER_MIN_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .on_drag_move(cx.listener(Self::on_terminal_resize))
            .on_drag_move(cx.listener(Self::on_terminal_list_resize))
            .when(!self.terminal_maximized(), |this| {
                this.child(div().flex_1().min_h_0().child(self.render_panes(cx)))
            })
            .children(self.render_terminal_panel(cx))
    }

    fn render_right_panel(&self, side: PanelSide, cx: &App) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        div()
            .id("right-panel")
            .w(px(self.layout.right_panel_width))
            .h_full()
            .flex_shrink_0()
            .bg(colors.surface)
            .map(|this| match side {
                PanelSide::Left => this.border_r_1(),
                PanelSide::Right => this.border_l_1(),
            })
            .border_color(colors.border)
            .child(self.changes.clone())
    }

    fn render_panel(
        &self,
        edge: PanelEdge,
        sides: &PanelSettings,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let side = edge.side(sides);
        match edge {
            PanelEdge::Sidebar => self.render_sidebar(side, cx).into_any_element(),
            PanelEdge::Right => self.render_right_panel(side, cx).into_any_element(),
        }
    }

    fn render_title_bar(&self, cx: &App) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        title_bar("title-bar")
            .gap_2()
            .pr_0p5()
            .bg(colors.surface)
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.name.clone()),
                    )
                    .when_some(self.branch.clone(), |this, branch| {
                        this.child(
                            div()
                                .truncate()
                                .text_color(colors.text_muted)
                                .child(format!("⎇ {branch}")),
                        )
                    }),
            )
            .child(crate::ui::title_bar_controls(cx))
    }

    fn render_sidebar_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = &cx.theme().colors;
        let open = self.layout.sidebar_visible;
        let on_right = AppSettings::panels(cx).sessions() == PanelSide::Right;
        let icon = if open {
            colors.status_bar_active_icon
        } else {
            colors.text_muted
        };
        let hover = colors.surface_hover;
        div()
            .id("status-sessions")
            .debug_selector(|| "status-sessions".into())
            .role(gpui::accesskit::Role::Button)
            .aria_label("Session list")
            .aria_expanded(open)
            .size(px(20.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .tooltip(crate::ui::tooltip(if open {
                "Hide Session List"
            } else {
                "Show Session List"
            }))
            .child(
                div()
                    .w(px(13.))
                    .h(px(11.))
                    .rounded(px(2.))
                    .border_1()
                    .border_color(icon)
                    .flex()
                    .when(on_right, |this| this.justify_end())
                    .child(
                        div()
                            .w(px(4.))
                            .h_full()
                            .map(|this| {
                                if on_right {
                                    this.border_l_1()
                                } else {
                                    this.border_r_1()
                                }
                            })
                            .border_color(icon),
                    ),
            )
            .on_click(
                cx.listener(|this, _, window, cx| this.toggle_sidebar(&ToggleSidebar, window, cx)),
            )
    }

    fn render_status_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        let status = self.active_conversation().map(|c| c.read(cx).status());
        let running_tabs = self
            .tabs
            .iter()
            .filter(|tab| tab.conversation.read(cx).is_running())
            .count();
        let changed_files = self.changes.read(cx).file_count();
        let waiting = self
            .tabs
            .iter()
            .filter(|tab| tab.conversation.read(cx).needs_attention())
            .count();
        let restricted = self.is_restricted(cx);
        let mut right: Vec<AnyElement> = Vec::new();
        let item = |icon: &'static [u8], label: String, color: Rgba| -> AnyElement {
            status_bar_item(icon, label, color).into_any_element()
        };
        if waiting > 0 {
            right.push(item(
                ICON_STATUS_ALERT,
                format!(
                    "{waiting} tab{} awaiting approval",
                    if waiting == 1 { "" } else { "s" }
                ),
                colors.warning,
            ));
        }
        if running_tabs > 1 {
            right.push(item(
                ICON_STATUS_ACTIVITY,
                format!("{running_tabs} tabs running"),
                colors.status_bar_active_icon,
            ));
        } else if status.as_ref().is_some_and(|s| s.running) {
            right.push(item(
                ICON_STATUS_ACTIVITY,
                "running".to_owned(),
                colors.status_bar_active_icon,
            ));
        }
        // The model and reasoning level are shown under the composer.
        if let Some((status, model)) = status
            .as_ref()
            .and_then(|s| s.model.clone().map(|m| (s, m)))
        {
            let usage = &status.usage;
            let estimate = if status.output_estimated { "~" } else { "" };
            let input = usage.input + usage.cache_read + usage.cache_write;
            right.push(item(
                ICON_STATUS_TOKENS,
                format!("{estimate}{} tokens", format_tokens(input + usage.output)),
                colors.text_muted,
            ));
            if let Some(rate) = status.cache_read_rate {
                right.push(item(
                    ICON_STATUS_CACHE,
                    format!("cache {:.1}%", rate * 100.0),
                    colors.text_muted,
                ));
            }
            if let Some(ttft) = status.ttft {
                let latency = if ttft.as_secs() == 0 {
                    format!("{}ms", ttft.as_millis())
                } else {
                    format!("{:.2}s", ttft.as_secs_f64())
                };
                right.push(item(
                    ICON_STATUS_TTFT,
                    format!("TTFT {latency}"),
                    colors.text_muted,
                ));
            }
            if let Some(speed) = status.tokens_per_second {
                right.push(item(
                    ICON_STATUS_SPEED,
                    format!("{estimate}{speed:.0} tok/s"),
                    colors.text_muted,
                ));
            }
            right.push(item(
                ICON_STATUS_COST,
                format!("{estimate}${:.4}", usage.cost),
                colors.text_muted,
            ));
            if model.context_window > 0 {
                let context_tokens = |tokens| match tokens {
                    1_000..1_000_000 => format!("{:.0}k", tokens as f64 / 1_000.0),
                    _ => format_tokens(tokens),
                };
                let (openness, moving) = self.context_popover.progress(cx);
                let visible = openness > 0.0 || moving;
                let closing = !self.context_popover.is_open() && moving;
                let details = visible
                    .then(|| {
                        self.active_conversation()
                            .and_then(|c| c.read(cx).context_cache_details())
                    })
                    .flatten();
                let active_button = self.context_popover.is_open() && details.is_some();
                let color = if active_button {
                    colors.text
                } else {
                    colors.text_muted
                };
                let trigger_bounds = self.context_trigger_bounds.clone();
                right.push(
                    div()
                        .id("status-context")
                        .debug_selector(|| "status-context".into())
                        .relative()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .rounded(px(4.))
                        .px_1()
                        .py_0p5()
                        .cursor_pointer()
                        .when(active_button, |this| this.bg(colors.surface_hover))
                        .hover(move |s| s.bg(colors.surface_hover))
                        .tooltip(crate::ui::tooltip("Context & Cache Details"))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_context_popover(cx)))
                        .child(
                            div().absolute().inset_0().child(
                                canvas(
                                    move |bounds, _, _| {
                                        trigger_bounds.set(Some(bounds));
                                    },
                                    |_, _, _, _| {},
                                )
                                .size_full(),
                            ),
                        )
                        .child(status_bar_item(
                            ICON_STATUS_CONTEXT,
                            format!(
                                "{}/{} ({:.1}%)",
                                context_tokens(usage.last_context_tokens),
                                context_tokens(model.context_window),
                                usage.last_context_tokens as f64 * 100.0
                                    / model.context_window as f64
                            ),
                            color,
                        ))
                        .when_some(details, |this, details| {
                            this.child(div().absolute().top_0().right_0().child(
                                self.render_context_popover(
                                    &details, openness, closing, window, cx,
                                ),
                            ))
                        })
                        .into_any_element(),
                );
            }
        }
        div()
            .id("status-bar")
            .h(px(30.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .pl_1p5()
            .pr_3()
            .py_0p5()
            .text_size(px(12.))
            .text_color(colors.text_muted)
            .bg(colors.status_bar)
            .border_t_1()
            .border_color(colors.status_bar_border)
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .child(self.render_sidebar_button(cx))
                            .child(self.render_terminal_button(cx))
                            .child(
                                div()
                                    .id("status-changes")
                                    .debug_selector(|| "status-changes".into())
                                    .size(px(20.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(colors.surface_hover))
                                    .tooltip(crate::ui::tooltip(format!(
                                        "Changes ({changed_files} file{} changed)",
                                        if changed_files == 1 { "" } else { "s" }
                                    )))
                                    .child(
                                        svg()
                                            .data(include_bytes!("../../../../assets/icons/git-branch.svg"))
                                            .size(px(13.))
                                            .text_color(if self.layout.right_panel_visible {
                                                colors.status_bar_active_icon
                                            } else {
                                                colors.text_muted
                                            }),
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_right_panel(&ToggleRightPanel, window, cx)
                                    })),
                            ),
                    )
                    .child(
                        self.branch
                            .as_ref()
                            .map(|branch| format!("⎇ {branch}"))
                            .unwrap_or_default(),
                    )
                    .when(restricted, |this| {
                        this.child(
                            div()
                                .id("status-restricted")
                                .cursor_pointer()
                                .text_color(colors.warning)
                                .hover(|s| s.text_color(colors.text))
                                .child("Restricted Mode")
                                .tooltip(crate::ui::tooltip(
                                    "The project's instructions and settings are ignored. Click to review.",
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.prompt_trust(window, cx)
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_center()
                            .gap_3()
                            .children(right),
                    )
                    // Without a custom title row, its controls live here.
                    .when(!CUSTOM_TITLE_BAR, |this| {
                        this.child(crate::ui::status_bar_controls(cx))
                    }),
            )
    }

    fn render_overlays(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.theme().colors.clone();
        let mut overlays = Vec::new();
        if let Some(open) = &self.menu {
            overlays.push(
                deferred(
                    anchored()
                        .position(open.position)
                        .snap_to_window_with_margin(px(8.))
                        .child(open.menu.clone()),
                )
                .priority(2)
                .into_any_element(),
            );
        }
        if let Some(rename) = &self.rename {
            overlays.push(
                deferred(
                    anchored()
                        .position(rename.position)
                        .snap_to_window_with_margin(px(8.))
                        .child(
                            div()
                                .occlude()
                                .w(px(300.))
                                .p_2()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .bg(colors.surface)
                                .border_1()
                                .border_color(colors.border)
                                .rounded(px(6.))
                                .shadow_lg()
                                .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                                    this.cancel_rename(&CancelRename, window, cx)
                                }))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.text_muted)
                                        .child("Rename session — Enter to save, Esc to cancel"),
                                )
                                .child(
                                    div().key_context("RenameInput").child(
                                        text_input("rename-input")
                                            .state(rename.input.downgrade())
                                            .caret_color(gpui::Hsla::from(colors.text))
                                            .px_2()
                                            .py_1()
                                            .w_full()
                                            .rounded(px(4.))
                                            .border_1()
                                            .border_color(colors.accent)
                                            .whitespace_nowrap(),
                                    ),
                                ),
                        ),
                )
                .priority(2)
                .into_any_element(),
            );
        }
        overlays
    }
}

use crate::ui::format_tokens;

fn status_bar_item(
    icon: &'static [u8],
    label: impl Into<SharedString>,
    color: Rgba,
) -> impl IntoElement {
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap_1()
        .text_color(color)
        .child(svg().data(icon).size(px(13.)).text_color(color))
        .child(label.into())
}

/// The session manager of the data directory, if any.
fn session_manager(cx: &App) -> Option<SessionManager> {
    AppPaths::sessions_dir(cx).map(SessionManager::new)
}

/// A new session for `root`, saved under the data directory (in memory without one).
pub(crate) fn new_session(root: &Path, cx: &App) -> Session {
    match session_manager(cx) {
        Some(manager) => manager.create(root),
        None => Session::in_memory(root),
    }
}

/// Sets a panel width from the pointer position (in window coordinates), keeping the
/// center column usable. `sides` tells which window edge each panel is docked to.
pub fn resize_layout(
    layout: &mut PanelLayout,
    sides: &PanelSettings,
    edge: PanelEdge,
    pointer_x: f32,
    window_width: f32,
) {
    let other = edge.other();
    let other_width = if other.visible(layout) {
        other.width(layout)
    } else {
        0.0
    };
    let offset = edge.outer_offset(layout, sides);
    let width = match edge.side(sides) {
        PanelSide::Left => pointer_x - offset,
        PanelSide::Right => window_width - pointer_x - offset,
    };
    let (min, max) = edge.limits();
    let max = (window_width - other_width - CENTER_MIN_WIDTH).min(max);
    *edge.width_mut(layout) = width.min(max).max(min);
}

impl Focusable for ProjectWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ProjectWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sides = AppSettings::panels(cx);
        // Panels in order from the window edge inward: the sessions sidebar is outermost
        // when both share an edge.
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for edge in [PanelEdge::Sidebar, PanelEdge::Right] {
            if edge.visible(&self.layout) {
                match edge.side(&sides) {
                    PanelSide::Left => left.push(edge),
                    PanelSide::Right => right.push(edge),
                }
            }
        }
        right.reverse();
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let font_size = theme.metrics.font_size;
        div()
            .id("project-window")
            .key_context(PROJECT_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &OpenFolder, window, cx| {
                workspace::prompt_open_folder(Some(window.window_handle()), cx);
            }))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::toggle_right_panel))
            .on_action(cx.listener(Self::toggle_session_tree))
            .on_action(cx.listener(|this, _: &NewChat, window, cx| this.new_tab(window, cx)))
            .on_action(cx.listener(|this, action: &ActivateTab, window, cx| {
                this.activate_nth_tab(action.0, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitLeft, window, cx| {
                this.split_new_chat(SplitDirection::Left, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split_new_chat(SplitDirection::Right, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitUp, window, cx| {
                this.split_new_chat(SplitDirection::Up, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split_new_chat(SplitDirection::Down, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle_tab(1, window, cx)))
            .on_action(
                cx.listener(|this, _: &PreviousTab, window, cx| this.cycle_tab(-1, window, cx)),
            )
            .on_action(cx.listener(Self::close_active_tab))
            .on_action(cx.listener(|this, _: &SelectNextSession, window, cx| {
                this.move_session_selection(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectPreviousSession, window, cx| {
                this.move_session_selection(-1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenSelectedSession, window, cx| {
                this.open_selected_session(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ClearSessionSearch, window, cx| {
                this.clear_session_search(window, cx)
            }))
            .on_action(cx.listener(Self::confirm_rename))
            .on_action(
                cx.listener(|this, _: &crate::actions::CommandPalette, window, cx| {
                    this.toggle_palette(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::actions::CompactConversation, _, cx| {
                    if let Some(conversation) = this.active_conversation().cloned() {
                        conversation.update(cx, |view, cx| view.compact(None, cx));
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::actions::ReloadResources, _, cx| {
                    this.reload_resources(cx)
                }),
            )
            .on_action(cx.listener(Self::cancel_rename))
            .on_drag_move(cx.listener(Self::on_resize_drag))
            .on_action(
                cx.listener(|this, _: &crate::actions::ToggleTerminal, window, cx| {
                    this.toggle_terminal(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::actions::NewTerminal, window, cx| {
                    this.new_terminal(window, cx)
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.background)
            .text_color(colors.text)
            .font(crate::ui::ui_font())
            .text_size(font_size)
            .when(CUSTOM_TITLE_BAR, |this| {
                this.child(self.render_title_bar(cx))
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .children(left.iter().map(|edge| self.render_panel(*edge, &sides, cx)))
                    .child(self.render_center(cx))
                    .children(
                        right
                            .iter()
                            .map(|edge| self.render_panel(*edge, &sides, cx)),
                    )
                    // Last, so they sit above both neighbors of each border.
                    .children(
                        left.iter()
                            .chain(&right)
                            .map(|edge| self.resize_handle(*edge, &sides)),
                    ),
            )
            .child(self.render_status_bar(window, cx))
            .children(self.render_overlays(cx))
            .when_some(
                self.palette.as_ref().map(|p| p.view.clone()),
                |this, palette| {
                    this.child(
                        deferred(
                            div()
                                .absolute()
                                .top(px(56.))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(palette),
                        )
                        .priority(3),
                    )
                },
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_resizing_is_clamped() {
        let sides = PanelSettings::default();
        let mut layout = PanelLayout {
            right_panel_visible: true,
            ..PanelLayout::default()
        };
        resize_layout(&mut layout, &sides, PanelEdge::Sidebar, 300.0, 1400.0);
        assert_eq!(layout.sidebar_width, 300.0);
        resize_layout(&mut layout, &sides, PanelEdge::Sidebar, 20.0, 1400.0);
        assert_eq!(layout.sidebar_width, SIDEBAR_WIDTH.0);
        resize_layout(&mut layout, &sides, PanelEdge::Sidebar, 2000.0, 1400.0);
        assert_eq!(layout.sidebar_width, SIDEBAR_WIDTH.1);
        // The right panel is measured from the right edge.
        resize_layout(&mut layout, &sides, PanelEdge::Right, 1000.0, 1400.0);
        assert_eq!(layout.right_panel_width, 400.0);
        // The center keeps its minimum width in a narrow window.
        resize_layout(&mut layout, &sides, PanelEdge::Right, 100.0, 1100.0);
        assert_eq!(
            layout.right_panel_width,
            1100.0 - SIDEBAR_WIDTH.1 - CENTER_MIN_WIDTH
        );
        // In a window too narrow for both, panels keep their minimum width.
        resize_layout(&mut layout, &sides, PanelEdge::Right, 100.0, 900.0);
        assert_eq!(layout.right_panel_width, RIGHT_PANEL_WIDTH.0);
    }

    #[test]
    fn panels_resize_from_the_edge_they_are_docked_to() {
        let mut layout = PanelLayout {
            right_panel_visible: true,
            ..PanelLayout::default()
        };
        // Swapped: the sessions sidebar on the right, the changes panel on the left.
        let swapped = PanelSettings {
            sessions: Some(PanelSide::Right),
            changes: Some(PanelSide::Left),
        };
        resize_layout(&mut layout, &swapped, PanelEdge::Sidebar, 1100.0, 1400.0);
        assert_eq!(layout.sidebar_width, 300.0);
        resize_layout(&mut layout, &swapped, PanelEdge::Right, 350.0, 1400.0);
        assert_eq!(layout.right_panel_width, 350.0);

        // Both on the left: the changes panel sits inside the sessions sidebar.
        let left = PanelSettings {
            sessions: Some(PanelSide::Left),
            changes: Some(PanelSide::Left),
        };
        layout.sidebar_width = 240.0;
        resize_layout(&mut layout, &left, PanelEdge::Right, 640.0, 1400.0);
        assert_eq!(layout.right_panel_width, 400.0);
        // Hiding the sessions sidebar moves the changes panel to the edge.
        layout.sidebar_visible = false;
        resize_layout(&mut layout, &left, PanelEdge::Right, 300.0, 1400.0);
        assert_eq!(layout.right_panel_width, 300.0);

        // Both on the right: the sessions sidebar is outermost.
        let right = PanelSettings {
            sessions: Some(PanelSide::Right),
            changes: Some(PanelSide::Right),
        };
        layout.sidebar_visible = true;
        resize_layout(&mut layout, &right, PanelEdge::Right, 800.0, 1400.0);
        assert_eq!(layout.right_panel_width, 1400.0 - 240.0 - 800.0);
    }
}
