//! Split panes: dragging tabs between panes and onto pane edges, split actions, divider
//! resizing, closing panes and restoring the layout.

use std::path::PathBuf;

use gpui::{
    Modifiers, MouseButton, Point, TestAppContext, VisualTestContext, WindowHandle, point, px,
};
use zp_ai::FauxProvider;
use zp_core::panes::{PaneNode, SplitAxis, SplitDirection};

use crate::actions::{NextTab, SplitDown};
use crate::project::ProjectWindow;
use crate::tests::project_dir;
use crate::tests_conversation::{open, setup_models, write_session};

/// The tab titles of each pane, in layout order.
fn pane_titles(window: WindowHandle<ProjectWindow>, cx: &mut TestAppContext) -> Vec<Vec<String>> {
    window
        .update(cx, |view, _, cx| {
            view.pane_layout()
                .panes()
                .into_iter()
                .map(|pane| {
                    view.tabs()
                        .iter()
                        .filter(|tab| tab.pane == pane)
                        .map(|tab| tab.conversation.read(cx).title())
                        .collect()
                })
                .collect()
        })
        .unwrap()
}

fn layout(window: WindowHandle<ProjectWindow>, cx: &mut TestAppContext) -> PaneNode {
    window
        .update(cx, |view, _, _| view.pane_layout().clone())
        .unwrap()
}

fn active_title(window: WindowHandle<ProjectWindow>, cx: &mut TestAppContext) -> String {
    window
        .update(cx, |view, _, cx| {
            view.active_conversation().unwrap().read(cx).title()
        })
        .unwrap()
}

fn tab_of(window: WindowHandle<ProjectWindow>, title: &str, cx: &mut TestAppContext) -> usize {
    window
        .update(cx, |view, _, cx| {
            view.tabs()
                .iter()
                .position(|tab| tab.conversation.read(cx).title() == title)
                .unwrap()
        })
        .unwrap()
}

/// The bounds of the element with debug selector `selector`.
fn bounds(visual: &mut VisualTestContext, selector: String) -> gpui::Bounds<gpui::Pixels> {
    // Debug selectors are looked up by `&'static str`.
    let selector: &'static str = Box::leak(selector.into_boxed_str());
    visual.debug_bounds(selector).unwrap()
}

fn drag(from: Point<gpui::Pixels>, to: Point<gpui::Pixels>, cx: &mut VisualTestContext) {
    let none = Modifiers::none();
    cx.simulate_mouse_down(from, MouseButton::Left, none);
    for step in 1..=5 {
        let t = step as f32 / 5.0;
        let at = point(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
        cx.simulate_mouse_move(at, MouseButton::Left, none);
        cx.run_until_parked();
    }
    cx.simulate_mouse_up(to, MouseButton::Left, none);
    cx.run_until_parked();
}

fn open_with_sessions(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    PathBuf,
    WindowHandle<ProjectWindow>,
) {
    let faux = FauxProvider::default();
    let data = setup_models(cx, &[&faux], false);
    let (dir, project) = project_dir();
    let sessions: Vec<PathBuf> = (0..3)
        .map(|i| write_session(&data, &project, &format!("s{i}")))
        .collect();
    let window = open(cx, &project);
    window
        .update(cx, |view, window, cx| {
            for path in &sessions {
                view.open_session_file(path, false, window, cx);
            }
        })
        .unwrap();
    cx.run_until_parked();
    (data, dir, project, window)
}

#[gpui::test]
fn tabs_are_dragged_into_splits_and_between_panes(cx: &mut TestAppContext) {
    let (_data, _dir, _project, window) = open_with_sessions(cx);
    assert_eq!(pane_titles(window, cx), [["New Chat", "s0", "s1", "s2"]]);

    // Dropping s1 near the right edge of the conversation splits the pane.
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let tab = visual.debug_bounds("tab-2").unwrap();
    let pane = visual.debug_bounds("pane-0").unwrap();
    drag(
        tab.center(),
        point(pane.right() - px(20.), pane.center().y),
        &mut visual,
    );
    assert_eq!(
        pane_titles(window, cx),
        [vec!["New Chat", "s0", "s2"], vec!["s1"]]
    );
    assert!(matches!(
        layout(window, cx),
        PaneNode::Split {
            axis: SplitAxis::Horizontal,
            ..
        }
    ));
    assert_eq!(active_title(window, cx), "s1", "the moved tab is focused");

    // Dropping s0 on s1's tab moves it into that pane, before s1.
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let s0 = tab_of(window, "s0", cx);
    let s1 = tab_of(window, "s1", cx);
    let from = bounds(&mut visual, format!("tab-{s0}"));
    let to = bounds(&mut visual, format!("tab-{s1}"));
    drag(from.center(), to.center(), &mut visual);
    assert_eq!(
        pane_titles(window, cx),
        [vec!["New Chat", "s2"], vec!["s0", "s1"]]
    );

    // Dropping s2 in the middle of the right pane appends it there.
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let s2 = tab_of(window, "s2", cx);
    let from = bounds(&mut visual, format!("tab-{s2}"));
    let right = visual.debug_bounds("pane-1").unwrap();
    drag(from.center(), right.center(), &mut visual);
    assert_eq!(
        pane_titles(window, cx),
        [vec!["New Chat"], vec!["s0", "s1", "s2"]]
    );

    // A pane's only tab cannot split its own pane.
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let from = visual.debug_bounds("tab-0").unwrap();
    let left = visual.debug_bounds("pane-0").unwrap();
    drag(
        from.center(),
        point(left.left() + px(10.), left.center().y),
        &mut visual,
    );
    assert_eq!(
        pane_titles(window, cx),
        [vec!["New Chat"], vec!["s0", "s1", "s2"]]
    );

    // Moving the left pane's last tab away closes that pane.
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let from = visual.debug_bounds("tab-0").unwrap();
    let right = visual.debug_bounds("pane-1").unwrap();
    drag(from.center(), right.center(), &mut visual);
    assert_eq!(pane_titles(window, cx), [["s0", "s1", "s2", "New Chat"]]);
    assert_eq!(layout(window, cx), PaneNode::pane(1));
}

#[gpui::test]
fn split_actions_dividers_closing_and_restoring(cx: &mut TestAppContext) {
    let (_data, _dir, project, window) = open_with_sessions(cx);

    // Split Down opens a new chat below the focused pane.
    cx.dispatch_action(window.into(), SplitDown);
    cx.run_until_parked();
    assert_eq!(
        pane_titles(window, cx),
        [vec!["New Chat", "s0", "s1", "s2"], vec!["New Chat"]]
    );
    assert!(matches!(
        layout(window, cx),
        PaneNode::Split {
            axis: SplitAxis::Vertical,
            ..
        }
    ));
    // s1 moves into a pane to the right of the top pane.
    let s1 = tab_of(window, "s1", cx);
    window
        .update(cx, |view, window, cx| {
            view.split_with_tab(s1, 0, SplitDirection::Right, window, cx)
        })
        .unwrap();
    assert_eq!(
        pane_titles(window, cx),
        [vec!["New Chat", "s0", "s2"], vec!["s1"], vec!["New Chat"]]
    );

    // Tab navigation stays within the focused pane.
    cx.dispatch_action(window.into(), NextTab);
    cx.run_until_parked();
    assert_eq!(active_title(window, cx), "s1");

    // Dragging the divider between the top row and the bottom pane resizes them.
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let handle = visual.debug_bounds("pane-divider-[]-0").unwrap();
    drag(
        handle.center(),
        point(handle.center().x, handle.center().y + px(100.)),
        &mut visual,
    );
    let PaneNode::Split { sizes, .. } = layout(window, cx) else {
        panic!("a split")
    };
    assert!(sizes[0] > 0.55, "{sizes:?}");

    // The layout, each pane's tabs and the active tab survive reopening the project.
    let before = (pane_titles(window, cx), layout(window, cx));
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    let window = open(cx, &project);
    assert_eq!((pane_titles(window, cx), layout(window, cx)), before);
    assert_eq!(active_title(window, cx), "s1");

    // Closing the bottom pane's only tab closes the pane.
    let bottom = window
        .update(cx, |view, _, _| {
            let pane = *view.pane_layout().panes().last().unwrap();
            view.tabs().iter().position(|tab| tab.pane == pane).unwrap()
        })
        .unwrap();
    window
        .update(cx, |view, window, cx| view.close_tab(bottom, window, cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        pane_titles(window, cx),
        [vec!["New Chat", "s0", "s2"], vec!["s1"]]
    );
    assert!(matches!(
        layout(window, cx),
        PaneNode::Split {
            axis: SplitAxis::Horizontal,
            ..
        }
    ));
}
