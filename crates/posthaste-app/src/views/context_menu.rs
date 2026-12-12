//! Pointer-anchored context menus shared by the surfaces that offer one.
//!
//! A menu is a list of actions painted in the row and tab menus' panel: the
//! same 168 px width, overlay surface, padding, and gaps. The module owns the
//! panel chrome, the deferred placement, and the exact size the caller clamps
//! against, but nothing about the content: callers supply the items and the
//! dismissal callback, and may reuse the panel from any surface.
//!
//! The panel is deliberately focus-neutral. It paints beside the owner in a
//! deferred layer and never takes the keyboard, so opening a field's menu does
//! not blur the field (an inline rename would otherwise commit). Later menus
//! that want keyboard navigation must decide that interaction themselves.

use std::rc::Rc;

use gpui::{
    AnyElement, App, IntoElement, MouseDownEvent, Pixels, Point, SharedString, Size, Window, div,
    prelude::*, px,
};

use crate::metrics::{radius, space};
use crate::theme;
use crate::views::ui::{menu_action, menu_separator};

/// A panel action. It receives the click's window and app, after the panel has
/// stopped the click from reaching the surface underneath.
pub(crate) type MenuAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// The panel's fixed width, matching the row and tab action menus.
const MENU_WIDTH: Pixels = px(168.);
/// One action row's height.
const ITEM_HEIGHT: Pixels = px(24.);
/// A separator's height: one hairline plus the 2 px margins on each side that
/// [`menu_separator`] carries.
const SEPARATOR_HEIGHT: Pixels = px(5.);
/// The gap between two rows.
const ITEM_GAP: Pixels = px(2.);
/// The panel's inset on every side.
const PADDING: Pixels = space::S4;
/// The panel's border, one pixel per side.
const BORDER: Pixels = px(1.);

/// One action in a context menu.
///
/// `action` is called on the click, after the panel stops the click from
/// reaching the surface underneath. Callers capture a weak entity and run the
/// same edit the keyboard shortcut would. An item that is not `enabled` is
/// omitted from the menu rather than painted disabled: a menu lists what it
/// can do, and an entry that cannot run is not one of those things.
///
/// `destructive` paints the item in the danger ink; its height, hit area, and
/// [`size`] contribution are unchanged.
#[derive(Clone)]
pub(crate) struct ContextMenuItem {
    pub(crate) id: SharedString,
    pub(crate) label: SharedString,
    pub(crate) enabled: bool,
    pub(crate) destructive: bool,
    pub(crate) action: MenuAction,
}

impl ContextMenuItem {
    pub(crate) fn new(
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        enabled: bool,
        action: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            enabled,
            destructive: false,
            action: Rc::new(action),
        }
    }

    /// Paints this action in the danger ink, as Delete Row does.
    pub(crate) fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }
}

/// One painted row of a context menu: an action or a hairline between groups.
pub(crate) enum ContextMenuEntry {
    Action(ContextMenuItem),
    Separator,
}

impl From<ContextMenuItem> for ContextMenuEntry {
    fn from(item: ContextMenuItem) -> Self {
        Self::Action(item)
    }
}

/// Wraps a plain action list for the entry-based panel. Menus without groups
/// use this; unavailable actions are still filtered by the panel and by
/// [`size`], so callers may pass a full list.
pub(crate) fn actions(items: &[ContextMenuItem]) -> Vec<ContextMenuEntry> {
    items
        .iter()
        .cloned()
        .map(ContextMenuEntry::Action)
        .collect()
}

/// A menu's open state: the clamped window-space top-left and its actions.
///
/// The position is clamped when the menu opens, so the first painted frame is
/// already inside the window.
pub(crate) struct ContextMenuState {
    pub(crate) position: Point<Pixels>,
    pub(crate) items: Vec<ContextMenuItem>,
}

/// The panel's exact outer size for `entries`.
///
/// The panel uses the same constants, so callers clamp without first measuring
/// a frame. Unavailable actions are omitted, so they take no height; a
/// separator takes its hairline plus its margins.
pub(crate) fn size(entries: &[ContextMenuEntry]) -> Size<Pixels> {
    let mut content = 0.;
    let mut count = 0usize;
    for entry in entries {
        match entry {
            ContextMenuEntry::Action(item) if item.enabled => {
                content += f32::from(ITEM_HEIGHT);
                count += 1;
            }
            ContextMenuEntry::Action(_) => {}
            ContextMenuEntry::Separator => {
                content += f32::from(SEPARATOR_HEIGHT);
                count += 1;
            }
        }
    }
    let count = count.max(1) as f32;
    let gaps = (count - 1.) * f32::from(ITEM_GAP);
    gpui::size(
        MENU_WIDTH,
        px(content + gaps + f32::from(PADDING) * 2. + f32::from(BORDER) * 2.),
    )
}

/// [`size`] for a plain action list.
pub(crate) fn size_actions(items: &[ContextMenuItem]) -> Size<Pixels> {
    size(&actions(items))
}

/// Clamps a pointer-anchored menu's top-left so the whole panel stays inside
/// the window.
///
/// A menu that would overflow the right edge shifts left of the pointer, and
/// one that would overflow the bottom flips above it. Both are clamped at zero.
pub(crate) fn clamped_position(
    pointer: Point<Pixels>,
    menu: Size<Pixels>,
    viewport: Size<Pixels>,
) -> Point<Pixels> {
    let mut x = pointer.x;
    if x + menu.width > viewport.width {
        x -= menu.width;
    }
    x = x.max(px(0.)).min((viewport.width - menu.width).max(px(0.)));

    let mut y = pointer.y;
    if y + menu.height > viewport.height {
        y -= menu.height;
    }
    y = y
        .max(px(0.))
        .min((viewport.height - menu.height).max(px(0.)));

    gpui::point(x, y)
}

/// The painted row for one action, using the shared row chrome.
///
/// The click is stopped here so it cannot reach the surface underneath; a
/// menu that paints one of its items through this row gets the same
/// destructive ink [`ContextMenuItem::destructive`] selects.
pub(crate) fn item_row(item: &ContextMenuItem) -> AnyElement {
    let action = item.action.clone();
    menu_action(
        item.id.clone(),
        item.label.clone(),
        item.destructive,
        move |_, window, cx| {
            cx.stop_propagation();
            action(window, cx);
        },
    )
}

/// The action panel, reusing the row and tab menus' chrome.
///
/// `on_dismiss` runs for a press outside the panel and for `Escape` when the
/// panel owns the keyboard. A press inside is consumed so it cannot reach the
/// owner underneath; actions run from the item's own click handler.
pub(crate) fn panel(
    entries: &[ContextMenuEntry],
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let mut row = div()
        .id("context-menu-panel")
        .debug_selector(|| "context-menu-panel".to_owned())
        .key_context("ContextMenu")
        .w(MENU_WIDTH)
        .p(PADDING)
        .flex()
        .flex_col()
        .gap(ITEM_GAP)
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        .on_click(|_, _, cx| cx.stop_propagation())
        .occlude();

    for entry in entries {
        match entry {
            ContextMenuEntry::Action(item) if item.enabled => {
                row = row.child(item_row(item));
            }
            ContextMenuEntry::Action(_) => {}
            ContextMenuEntry::Separator => row = row.child(menu_separator()),
        }
    }

    let outside = Rc::new(on_dismiss);
    let escape = outside.clone();
    row.on_mouse_down_out(move |_: &MouseDownEvent, window, cx| {
        outside(window, cx);
    })
    .on_key_down(move |event, window, cx| {
        if event.keystroke.key == "escape" {
            cx.stop_propagation();
            escape(window, cx);
        }
    })
    .into_any_element()
}

/// The priority a dialog's field menu paints at: above every dialog, so a
/// menu opened from a field inside a modal is not buried under its own modal.
pub(crate) const DIALOG_MENU_PRIORITY: usize = 200;

/// The deferred, anchored placement for a menu panel.
///
/// Priority 30 matches the variable-assist card: the menu paints above the
/// panes and is not clipped by the field or the scroller it was opened in.
pub(crate) fn overlay(position: Point<Pixels>, panel: AnyElement) -> AnyElement {
    overlay_at(30, position, panel)
}

/// [`overlay`] at an explicit deferred priority, for menus that must paint
/// above layers the default does not.
pub(crate) fn overlay_at(
    priority: usize,
    position: Point<Pixels>,
    panel: AnyElement,
) -> AnyElement {
    gpui::deferred(
        div()
            .absolute()
            .top_0()
            .left_0()
            .child(gpui::anchored().position(position).child(panel)),
    )
    .with_priority(priority)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use gpui::{Context, Modifiers, Render, TestAppContext, VisualTestContext, point};

    struct MenuHost {
        position: Point<Pixels>,
        entries: Vec<ContextMenuEntry>,
        dismissed: Rc<Cell<usize>>,
    }

    impl Render for MenuHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let dismissed = self.dismissed.clone();
            let panel = panel(&self.entries, move |_, _| {
                dismissed.set(dismissed.get() + 1);
            });
            div().size_full().child(overlay(self.position, panel))
        }
    }

    fn items(count: usize) -> Vec<ContextMenuItem> {
        (0..count)
            .map(|index| {
                ContextMenuItem::new(
                    SharedString::from(format!("context-menu-test-{index}")),
                    "Action",
                    true,
                    |_, _| {},
                )
            })
            .collect()
    }

    fn host(position: Point<Pixels>, count: usize) -> MenuHost {
        host_entries(position, actions(&items(count)))
    }

    fn host_entries(position: Point<Pixels>, entries: Vec<ContextMenuEntry>) -> MenuHost {
        MenuHost {
            position,
            entries,
            dismissed: Rc::new(Cell::new(0)),
        }
    }

    fn redraw(cx: &mut VisualTestContext) {
        // gpui 0.2.2 replays a cached prepaint (and skips `debug_selector`
        // re-recording) unless the window is refreshing.
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
    }

    #[gpui::test]
    async fn a_six_item_menu_paints_at_its_computed_size(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| host(point(px(40.), px(30.)), 6));
        redraw(cx);
        redraw(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert_eq!(panel.origin, point(px(40.), px(30.)));
        assert_eq!(panel.size, size(&actions(&items(6))));
    }

    #[gpui::test]
    async fn unavailable_actions_take_no_rows(cx: &mut TestAppContext) {
        let mut mixed = items(6);
        for (index, item) in mixed.iter_mut().enumerate() {
            item.enabled = index % 2 == 0;
        }
        let expected = size_actions(&mixed);
        let (_, cx) =
            cx.add_window_view(|_, _| host_entries(point(px(40.), px(30.)), actions(&mixed)));
        redraw(cx);
        redraw(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert_eq!(
            panel.size, expected,
            "the three unavailable actions are omitted rather than dimmed"
        );
    }

    #[gpui::test]
    async fn separators_take_their_own_height(cx: &mut TestAppContext) {
        let entries = vec![
            ContextMenuEntry::Action(items(1).pop().expect("one action")),
            ContextMenuEntry::Separator,
            ContextMenuEntry::Action(items(1).pop().expect("one action")),
            ContextMenuEntry::Separator,
            ContextMenuEntry::Action(items(1).pop().expect("one action")),
        ];
        let expected = size(&entries);
        let (_, cx) = cx.add_window_view(|_, _| host_entries(point(px(40.), px(30.)), entries));
        redraw(cx);
        redraw(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert_eq!(
            panel.size, expected,
            "the computed size includes both separators' hairlines and margins"
        );
    }

    #[test]
    fn destructive_presentation_is_opt_in() {
        let plain = ContextMenuItem::new("context-menu-test", "Action", true, |_, _| {});
        assert!(!plain.destructive, "a new action is not destructive");
        assert!(
            plain.destructive().destructive,
            "the builder marks the action destructive"
        );
    }

    #[gpui::test]
    async fn a_destructive_entry_keeps_the_panel_metrics(cx: &mut TestAppContext) {
        let mut marked = items(3);
        marked[1] = marked[1].clone().destructive();
        let expected = size(&actions(&items(3)));
        assert_eq!(
            size(&actions(&marked)),
            expected,
            "the danger ink changes no row's height or the panel's size"
        );

        let (_, cx) =
            cx.add_window_view(|_, _| host_entries(point(px(40.), px(30.)), actions(&marked)));
        redraw(cx);
        redraw(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert_eq!(panel.size, expected);
        assert!(
            cx.debug_bounds("context-menu-test-0").is_some(),
            "the normal entry still paints its row"
        );
        assert!(
            cx.debug_bounds("context-menu-test-1").is_some(),
            "the destructive entry paints its row"
        );
    }

    #[gpui::test]
    async fn an_edge_menu_is_clamped_inside_the_viewport(cx: &mut TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, _| host(point(px(0.), px(0.)), 6));
        let viewport = cx.update(|window, _| window.viewport_size());
        let pointer = point(viewport.width - px(2.), viewport.height - px(2.));
        let menu = size(&actions(&items(6)));
        let position = clamped_position(pointer, menu, viewport);
        cx.update(|_, app| {
            host.update(app, |host, cx| {
                host.position = position;
                cx.notify();
            });
        });
        redraw(cx);
        redraw(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert!(panel.left() >= px(0.));
        assert!(panel.top() >= px(0.));
        assert!(panel.right() <= viewport.width);
        assert!(panel.bottom() <= viewport.height);
        assert_eq!(panel.size, menu);
    }

    #[gpui::test]
    async fn clicking_outside_dismisses_and_inside_does_not(cx: &mut TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, _| host(point(px(20.), px(20.)), 1));
        let dismissed = cx.update(|_, app| host.read(app).dismissed.clone());
        redraw(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        cx.simulate_click(panel.center(), Modifiers::default());
        assert_eq!(dismissed.get(), 0, "a press inside the menu is consumed");

        cx.simulate_click(point(px(2.), px(2.)), Modifiers::default());
        assert_eq!(dismissed.get(), 1, "a press outside dismisses the menu");
    }
}
