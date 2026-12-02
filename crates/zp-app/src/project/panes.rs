//! Split panes of conversation tabs, like Zed's: each pane has its own tab bar, tabs are
//! dragged between panes, and dropping a tab on a pane's edge splits it.

use std::collections::HashSet;

use gpui::{
    AnyElement, ColorExt as _, Context, DragMoveEvent, Entity, EntityId, IntoElement, SharedString,
    Window, div, prelude::*, px, relative, rgb_to_hsla,
};
use zp_core::panes::{PaneId, PaneNode, SplitAxis, SplitDirection};

use super::tabs::DraggedTab;
use super::{NoPreview, ProjectWindow};
use crate::conversation::ConversationView;
use crate::theme::ActiveTheme;

/// Panes are not resized below this many pixels.
const MIN_PANE_SIZE: f32 = 160.0;
/// Width of the invisible grab area centered on a divider between panes.
const DIVIDER_HANDLE: f32 = 8.0;
/// Share of a pane's width or height, from each edge, where dropping a tab splits it.
const EDGE_DROP_ZONE: f32 = 0.25;

/// Where a dragged tab would land in a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneDrop {
    /// Into the pane, as its last tab.
    Center,
    /// Into a new pane on that side.
    Split(SplitDirection),
}

/// Drag payload of a divider between panes.
#[derive(Clone, Debug)]
struct PaneDivider {
    /// The split, as child indices from the root.
    path: Vec<usize>,
    /// The divider follows child `divider`.
    divider: usize,
}

/// Where in a pane a drop at (`x`, `y`), as shares of its size, lands.
pub fn drop_zone(x: f32, y: f32) -> PaneDrop {
    let edges = [
        (x, SplitDirection::Left),
        (1.0 - x, SplitDirection::Right),
        (y, SplitDirection::Up),
        (1.0 - y, SplitDirection::Down),
    ];
    let (distance, direction) = edges
        .into_iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .expect("four edges");
    if distance < EDGE_DROP_ZONE {
        PaneDrop::Split(direction)
    } else {
        PaneDrop::Center
    }
}

impl ProjectWindow {
    /// The pane layout (tests).
    #[cfg(test)]
    pub fn pane_layout(&self) -> &PaneNode {
        &self.panes
    }

    /// The pane with the active tab.
    pub(crate) fn focused_pane(&self) -> PaneId {
        self.tabs
            .get(self.active)
            .map(|tab| tab.pane)
            .filter(|pane| self.panes.contains(*pane))
            .unwrap_or_else(|| self.panes.panes()[0])
    }

    /// Indices of `pane`'s tabs, in order.
    pub(crate) fn pane_tabs(&self, pane: PaneId) -> Vec<usize> {
        (0..self.tabs.len())
            .filter(|&index| self.tabs[index].pane == pane)
            .collect()
    }

    /// Index of the tab `pane` shows.
    pub(crate) fn pane_active_index(&self, pane: PaneId) -> Option<usize> {
        self.pane_active
            .get(&pane)
            .and_then(|id| self.tab_index(*id))
            .filter(|&index| self.tabs[index].pane == pane)
            .or_else(|| self.pane_tabs(pane).first().copied())
    }

    /// Index of the tab of conversation `id`.
    pub(crate) fn tab_index(&self, id: EntityId) -> Option<usize> {
        self.tabs
            .iter()
            .position(|tab| tab.conversation.entity_id() == id)
    }

    /// Whether some pane shows `conversation`.
    pub(crate) fn is_shown(&self, conversation: &Entity<ConversationView>) -> bool {
        self.index_of(conversation)
            .is_some_and(|index| self.pane_active_index(self.tabs[index].pane) == Some(index))
    }

    pub(super) fn new_pane_id(&mut self) -> PaneId {
        let id = self.next_pane;
        self.next_pane += 1;
        id
    }

    /// Closes `pane` (which has no tabs left) and returns the pane next to it.
    pub(super) fn remove_pane(&mut self, pane: PaneId) -> PaneId {
        let order = self.panes.panes();
        let position = order.iter().position(|&p| p == pane).unwrap_or(0);
        self.panes.remove(pane);
        self.pane_active.remove(&pane);
        if self.diff.as_ref().is_some_and(|diff| diff.pane == pane) {
            self.diff = None;
        }
        let remaining = self.panes.panes();
        let neighbor = order[..position]
            .iter()
            .rev()
            .chain(&order[position + 1..])
            .find(|p| remaining.contains(p));
        neighbor.copied().unwrap_or(remaining[0])
    }

    /// Makes the pane layout and the tabs agree: tabs of unknown panes go to the first
    /// pane, panes without tabs close, and every pane shows one of its tabs.
    pub(super) fn reconcile_panes(&mut self) {
        let mut panes = self.panes.panes();
        if panes.is_empty() {
            self.panes = PaneNode::default();
            panes = self.panes.panes();
        }
        for tab in &mut self.tabs {
            if !panes.contains(&tab.pane) {
                tab.pane = panes[0];
            }
        }
        let used: HashSet<PaneId> = self.tabs.iter().map(|tab| tab.pane).collect();
        if !self.panes.retain(&|pane| used.contains(&pane)) {
            self.panes = PaneNode::pane(self.tabs.first().map_or(panes[0], |tab| tab.pane));
        }
        let panes = self.panes.panes();
        let tabs = &self.tabs;
        self.pane_active.retain(|pane, id| {
            tabs.iter()
                .any(|tab| tab.pane == *pane && tab.conversation.entity_id() == *id)
        });
        for &pane in &panes {
            if !self.pane_active.contains_key(&pane)
                && let Some(tab) = self.tabs.iter().find(|tab| tab.pane == pane)
            {
                self.pane_active.insert(pane, tab.conversation.entity_id());
            }
        }
        let next = panes.iter().max().map_or(0, |max| max + 1);
        self.next_pane = self.next_pane.max(next);
    }

    /// Makes `pane` the focused one (on a click into it), without moving the keyboard
    /// focus.
    fn focus_pane(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        if self.focused_pane() != pane
            && let Some(index) = self.pane_active_index(pane)
        {
            self.select_tab(index, cx);
        }
    }

    fn update_pane_drop(
        &mut self,
        pane: PaneId,
        event: &DragMoveEvent<DraggedTab>,
        cx: &mut Context<Self>,
    ) {
        let bounds = event.bounds;
        let position = event.event.position;
        if !bounds.contains(&position) {
            if self.pane_drop.is_some_and(|(p, _)| p == pane) {
                self.pane_drop = None;
                cx.notify();
            }
            return;
        }
        let x = (position.x - bounds.left()) / bounds.size.width;
        let y = (position.y - bounds.top()) / bounds.size.height;
        let dragged = event.drag(cx).id;
        // A pane's only tab cannot split it.
        let only_tab = self
            .tab_index(dragged)
            .is_some_and(|index| self.tabs[index].pane == pane && self.pane_tabs(pane).len() < 2);
        let zone = if only_tab {
            PaneDrop::Center
        } else {
            drop_zone(x, y)
        };
        if self.pane_drop != Some((pane, zone)) {
            self.pane_drop = Some((pane, zone));
            cx.notify();
        }
    }

    /// Drops a dragged tab on `pane`'s content: into the pane, or a new pane on the side
    /// it was dropped on.
    pub(crate) fn drop_tab_on_pane(
        &mut self,
        pane: PaneId,
        dragged: EntityId,
        zone: PaneDrop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pane_drop = None;
        let Some(from) = self.tab_index(dragged) else {
            return;
        };
        match zone {
            PaneDrop::Center if self.tabs[from].pane == pane => self.activate_tab(from, window, cx),
            PaneDrop::Center => self.move_tab_to_pane(from, pane, None, window, cx),
            PaneDrop::Split(direction) => self.split_with_tab(from, pane, direction, window, cx),
        }
        cx.notify();
    }

    // ----- rendering ---------------------------------------------------------------

    /// The conversation panes, filling the center column above the terminal.
    pub(super) fn render_panes(&self, cx: &mut Context<Self>) -> AnyElement {
        self.render_pane_node(&self.panes, Vec::new(), cx)
    }

    fn render_pane_node(
        &self,
        node: &PaneNode,
        path: Vec<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (axis, children, sizes) = match node {
            PaneNode::Pane { id } => return self.render_pane(*id, cx).into_any_element(),
            PaneNode::Split {
                axis,
                children,
                sizes,
            } => (*axis, children, sizes),
        };
        let colors = cx.theme().colors.clone();
        let horizontal = axis == SplitAxis::Horizontal;
        let id = SharedString::from(format!("pane-split-{path:?}"));
        let mut dividers = Vec::new();
        let mut offset = 0.0;
        for (divider, size) in sizes
            .iter()
            .enumerate()
            .take(children.len().saturating_sub(1))
        {
            offset += size;
            let drag = PaneDivider {
                path: path.clone(),
                divider,
            };
            let handle_id = SharedString::from(format!("pane-divider-{path:?}-{divider}"));
            dividers.push(
                div()
                    .absolute()
                    .map(|this| {
                        if horizontal {
                            this.top_0().bottom_0().left(relative(offset)).w(px(0.))
                        } else {
                            this.left_0().right_0().top(relative(offset)).h(px(0.))
                        }
                    })
                    .child(
                        div()
                            .id(handle_id.clone())
                            .debug_selector(move || handle_id.to_string())
                            .absolute()
                            .map(|this| {
                                if horizontal {
                                    this.top_0()
                                        .bottom_0()
                                        .left(px(-DIVIDER_HANDLE / 2.0))
                                        .w(px(DIVIDER_HANDLE))
                                        .cursor_col_resize()
                                } else {
                                    this.left_0()
                                        .right_0()
                                        .top(px(-DIVIDER_HANDLE / 2.0))
                                        .h(px(DIVIDER_HANDLE))
                                        .cursor_row_resize()
                                }
                            })
                            .on_drag(drag, |_, _, _, cx| cx.new(|_| NoPreview)),
                    ),
            );
        }
        let resize_path = path.clone();
        div()
            .id(id)
            .relative()
            .size_full()
            .flex()
            .map(|this| {
                if horizontal {
                    this.flex_row()
                } else {
                    this.flex_col()
                }
            })
            .children(children.iter().enumerate().map(|(index, child)| {
                let mut child_path = path.clone();
                child_path.push(index);
                div()
                    .flex_basis(px(0.))
                    .flex_grow(sizes.get(index).copied().unwrap_or(1.0))
                    .flex_shrink(1.0)
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .when(index > 0, |this| {
                        if horizontal {
                            this.border_l_1()
                        } else {
                            this.border_t_1()
                        }
                        .border_color(colors.border)
                    })
                    .child(self.render_pane_node(child, child_path, cx))
            }))
            .children(dividers)
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<PaneDivider>, _, cx| {
                    let drag = event.drag(cx).clone();
                    if drag.path != resize_path {
                        return;
                    }
                    let bounds = event.bounds;
                    let position = event.event.position;
                    let (along, length) = if horizontal {
                        (position.x - bounds.left(), bounds.size.width)
                    } else {
                        (position.y - bounds.top(), bounds.size.height)
                    };
                    let length = length.as_f32();
                    if length <= 0.0 {
                        return;
                    }
                    let min = (MIN_PANE_SIZE / length).min(0.5);
                    this.panes
                        .resize(&resize_path, drag.divider, along.as_f32() / length, min);
                    this.save_tabs(cx);
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    fn render_pane(&self, pane: PaneId, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        let content: Option<AnyElement> = match &self.diff {
            Some(diff) if diff.pane == pane => Some(diff.view.clone().into_any_element()),
            _ => self
                .pane_active_index(pane)
                .map(|index| self.tabs[index].conversation.clone().into_any_element()),
        };
        let drop = self
            .pane_drop
            .filter(|(p, _)| *p == pane && cx.has_active_drag())
            .map(|(_, zone)| zone);
        let highlight = drop.map(|zone| {
            div()
                .absolute()
                .bg(rgb_to_hsla(colors.accent).opacity(0.18))
                .border_2()
                .border_color(rgb_to_hsla(colors.accent).opacity(0.6))
                .map(|this| match zone {
                    PaneDrop::Center => this.top_0().bottom_0().left_0().right_0(),
                    PaneDrop::Split(SplitDirection::Left) => {
                        this.top_0().bottom_0().left_0().w(relative(0.5))
                    }
                    PaneDrop::Split(SplitDirection::Right) => {
                        this.top_0().bottom_0().right_0().w(relative(0.5))
                    }
                    PaneDrop::Split(SplitDirection::Up) => {
                        this.left_0().right_0().top_0().h(relative(0.5))
                    }
                    PaneDrop::Split(SplitDirection::Down) => {
                        this.left_0().right_0().bottom_0().h(relative(0.5))
                    }
                })
        });
        div()
            .id(("pane", pane as usize))
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .capture_any_mouse_down(cx.listener(move |this, _, _, cx| this.focus_pane(pane, cx)))
            .child(self.render_tab_bar(pane, cx))
            .child(
                div()
                    .id(("pane-content", pane as usize))
                    .debug_selector(move || format!("pane-{pane}"))
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .children(content)
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                            this.update_pane_drop(pane, event, cx)
                        },
                    ))
                    .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                        let zone = this
                            .pane_drop
                            .filter(|(p, _)| *p == pane)
                            .map_or(PaneDrop::Center, |(_, zone)| zone);
                        this.drop_tab_on_pane(pane, dragged.id, zone, window, cx)
                    }))
                    .children(highlight),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_near_an_edge_split_and_the_middle_moves_into_the_pane() {
        assert_eq!(drop_zone(0.5, 0.5), PaneDrop::Center);
        assert_eq!(drop_zone(0.1, 0.5), PaneDrop::Split(SplitDirection::Left));
        assert_eq!(drop_zone(0.9, 0.4), PaneDrop::Split(SplitDirection::Right));
        assert_eq!(drop_zone(0.5, 0.05), PaneDrop::Split(SplitDirection::Up));
        assert_eq!(drop_zone(0.3, 0.95), PaneDrop::Split(SplitDirection::Down));
        // Near a corner, the closer edge wins.
        assert_eq!(drop_zone(0.1, 0.05), PaneDrop::Split(SplitDirection::Up));
    }
}
