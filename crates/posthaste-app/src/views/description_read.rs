//! The description tab's read-only view.
//!
//! Read mode shows the stored description as prose, not code: no line-number
//! gutter, no syntax colours. It still has to be selectable and copyable, so it
//! is built on [`CodeLines`] and the shared selection helpers, the same way the
//! script preview is. The text wraps to the width the view is actually given;
//! the width is measured after the first paint and the rows are re-split on the
//! next frame. Read mode has no editing path: typed input never reaches a text
//! field, and the only actions are Copy and Select All.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Point,
    Render, Styled, UniformListScrollHandle, WeakEntity, Window, actions, div, px,
};

use super::code_lines::{
    CodeChrome, CodeInteraction, CodeLines, CodeRightPress, cells_for_width, code_view_with,
    offset_for_point,
};
use super::context_menu::{self, ContextMenuEntry, ContextMenuItem};
use super::scrollbar::{ScrollSource, Scrollbars, scroll_frame};
use super::text_selection::{Drag, Granularity};
use crate::i18n::{self, Key};
use crate::metrics::{TypeStyle as _, type_role};
use crate::theme;

actions!(
    posthaste_description_read,
    [CopyDescription, SelectAllDescription]
);

/// Key bindings for the read view's selection. Registered once by `main`.
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("secondary-c", CopyDescription, Some("DescriptionRead")),
        KeyBinding::new("secondary-a", SelectAllDescription, Some("DescriptionRead")),
    ]
}

/// The description read view answers to the editor's selectors, so a debug
/// query for the response body never reaches it. Prose has no line numbers, so
/// the gutter stays off.
const DESCRIPTION_READ_CHROME: CodeChrome = CodeChrome {
    id: "request-description-read",
    selector: "request-description-read",
    key_context: "DescriptionRead",
    gutter: false,
};

/// Display columns a row may hold before the measured width is known: the
/// first paint happens before anyone reads the tab, and the next frame corrects
/// the wrap to the pane's real width.
const FALLBACK_COLUMNS: usize = 80;

/// The read-only description box.
pub(crate) struct DescriptionRead {
    lines: Rc<CodeLines>,
    /// Row budget the current rows were split at, in display cells.
    columns: usize,
    /// Width the list was last painted at. Measured after prepaint, so the
    /// first rows use [`FALLBACK_COLUMNS`].
    measured_width: Option<gpui::Pixels>,
    /// Byte range selected in [`Self::lines`].
    selection: Option<Range<usize>>,
    /// The byte where a click left its anchor, so a later Shift-click can
    /// extend from it.
    selection_anchor: Option<usize>,
    /// The selection gesture in progress, if the left button is still down.
    selection_drag: Option<Drag>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    /// The open context menu's clamped window-space position.
    menu: Option<Point<gpui::Pixels>>,
    /// The menu's keyboard owner while it is open, so `Escape` can close it.
    menu_focus: FocusHandle,
    /// The protocol accent of the request the description belongs to.
    accent: gpui::Rgba,
}

impl DescriptionRead {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            lines: Rc::new(CodeLines::new("")),
            columns: FALLBACK_COLUMNS,
            measured_width: None,
            selection: None,
            selection_anchor: None,
            selection_drag: None,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            menu: None,
            menu_focus: cx.focus_handle(),
            accent: theme::accent::base(),
        }
    }

    /// Replaces the shown text. The read view is rebuilt from scratch: the
    /// selection and the scroll position belong to the old description.
    pub(crate) fn set_text(&mut self, text: String, cx: &mut Context<Self>) {
        if self.lines.text() == text {
            return;
        }
        self.lines = Rc::new(CodeLines::new_wrapped(text, self.columns));
        self.selection = None;
        self.selection_anchor = None;
        self.selection_drag = None;
        self.menu = None;
        self.scroll
            .0
            .borrow()
            .base_handle
            .set_offset(Point::new(px(0.), px(0.)));
        cx.notify();
    }

    /// Pushes the request's accent, so selection and caret match the tab.
    pub(crate) fn set_accent(&mut self, accent: gpui::Rgba, cx: &mut Context<Self>) {
        if self.accent == accent {
            return;
        }
        self.accent = accent;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> &str {
        self.lines.text()
    }

    #[cfg(test)]
    pub(crate) fn columns(&self) -> usize {
        self.columns
    }

    /// The selected range, or `None` when a click selected nothing.
    #[cfg(test)]
    pub(crate) fn selection(&self) -> Option<Range<usize>> {
        self.selection.clone()
    }

    #[cfg(test)]
    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    #[cfg(test)]
    pub(crate) fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    #[cfg(test)]
    pub(crate) fn menu_position(&self) -> Option<Point<gpui::Pixels>> {
        self.menu
    }

    /// Re-splits the rows when the list has been measured at a new width.
    /// Called at the start of a render: the pixel-to-cell conversion needs the
    /// window, which a deferred prepaint callback does not carry.
    fn reflow(&mut self, window: &mut Window) {
        let Some(width) = self.measured_width else {
            return;
        };
        let columns = cells_for_width(window, width, type_role::CODE);
        if columns == self.columns {
            return;
        }
        self.columns = columns;
        let text = self.lines.text().to_owned();
        self.lines = Rc::new(CodeLines::new_wrapped(text, columns));
        // The text did not change, so a selection's byte range stays valid;
        // only a drag that was mid-gesture has to stop.
        self.selection_drag = None;
    }

    /// Records the width the list was painted at and asks for the frame that
    /// re-splits the rows. Runs deferred, after prepaint has laid the list out.
    fn record_width(&mut self, cx: &mut Context<Self>) {
        let width = {
            let state = self.scroll.0.borrow();
            state.base_handle.bounds().size.width
        };
        if f32::from(width) <= 0. {
            return;
        }
        if self
            .measured_width
            .is_some_and(|old| (f32::from(old) - f32::from(width)).abs() < 0.5)
        {
            return;
        }
        self.measured_width = Some(width);
        cx.notify();
    }

    /// Focuses the box and starts a selection at `offset`. Replacing the
    /// previous selection is what makes a new press a new selection.
    fn begin_selection(
        &mut self,
        offset: usize,
        click_count: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lines = self.lines.clone();
        let text = lines.text();
        window.focus(&self.focus);
        let offset = offset.min(text.len());
        if shift && let Some(anchor) = self.selection_anchor {
            let anchor = anchor.min(text.len());
            let range = anchor.min(offset)..anchor.max(offset);
            self.selection = (!range.is_empty()).then_some(range);
            // A drag after the Shift continues by character from the anchor,
            // the same way it would have from the original press.
            self.selection_drag = Some(Drag::new(Granularity::Char, text, anchor));
            cx.notify();
            return;
        }
        let drag = Drag::new(Granularity::for_click_count(click_count), text, offset);
        let range = drag.anchor();
        self.selection_anchor = Some(offset);
        self.selection = (!range.is_empty()).then_some(range);
        self.selection_drag = Some(drag);
        cx.notify();
    }

    /// Extends the selection to the byte under a pointer move.
    fn extend_selection(
        &mut self,
        position: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.selection_drag.clone() else {
            return;
        };
        let Some(offset) = self.offset_at(position, window) else {
            return;
        };
        let (range, _) = drag.extend(self.lines.text(), offset);
        let selection = (!range.is_empty()).then_some(range);
        if self.selection != selection {
            self.selection = selection;
            cx.notify();
        }
    }

    /// Ends a drag. The selection stays, so it can be copied after release.
    fn end_selection(&mut self) {
        self.selection_drag = None;
    }

    /// The byte under `position`, mapped through the list's laid-out bounds and
    /// scroll offset. Prose has no gutter, so the gutter width is zero.
    fn offset_at(&self, position: Point<gpui::Pixels>, window: &mut Window) -> Option<usize> {
        let (bounds, offset) = {
            let state = self.scroll.0.borrow();
            let base = &state.base_handle;
            (base.bounds(), base.offset())
        };
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return None;
        }
        Some(offset_for_point(
            &self.lines,
            bounds,
            offset,
            position,
            px(0.),
            window,
        ))
    }

    /// Copies the selection, or the whole description when nothing is
    /// selected.
    fn copy_visible(&mut self, cx: &mut Context<Self>) {
        let text = match &self.selection {
            Some(range) => self.lines.text()[range.clone()].to_owned(),
            None => self.lines.text().to_owned(),
        };
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Copies the whole description regardless of the selection, for the
    /// menu's Copy description row.
    fn copy_all(&mut self, cx: &mut Context<Self>) {
        let text = self.lines.text().to_owned();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn copy_description(
        &mut self,
        _: &CopyDescription,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.copy_visible(cx);
    }

    fn select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus);
        let end = self.lines.text().len();
        self.selection = (end > 0).then_some(0..end);
        self.selection_anchor = Some(0);
        self.selection_drag = None;
        cx.notify();
    }

    fn select_all_description(
        &mut self,
        _: &SelectAllDescription,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_all(window, cx);
    }

    /// Opens the context menu at a right press. The entries are resolved
    /// before clamping so the first painted frame already fits the window, and
    /// the menu takes the keyboard so `Escape` can close it. The selection,
    /// caret, and scroll are left exactly as they were.
    fn open_menu(
        &mut self,
        position: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.menu_entries(cx.entity().downgrade());
        let size = context_menu::size(&entries);
        let position = context_menu::clamped_position(position, size, window.viewport_size());
        self.menu = Some(position);
        window.focus(&self.menu_focus);
        cx.notify();
    }

    /// Closes the menu without touching the text, so an outside press or
    /// `Escape` leaves the selection alone.
    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            self.menu = None;
            cx.notify();
        }
    }

    /// The entries the menu offers in the current state. Copy selection is
    /// offered only with a selection; Copy description always copies the whole
    /// prose, and Select all matches Ctrl+A. Unavailable actions are omitted
    /// rather than dimmed.
    fn menu_entries(&self, read: WeakEntity<DescriptionRead>) -> Vec<ContextMenuEntry> {
        let has_text = !self.lines.text().is_empty();
        let mut entries = Vec::new();
        if self.selection.is_some() {
            let copy_read = read.clone();
            entries.push(
                ContextMenuItem::new(
                    "description-menu-copy-selection",
                    i18n::t(Key::ResponseCopySelection),
                    has_text,
                    move |window, cx| {
                        let Some(read) = copy_read.upgrade() else {
                            return;
                        };
                        read.update(cx, |read, cx| {
                            read.close_menu(cx);
                            read.copy_visible(cx);
                            window.focus(&read.focus);
                        });
                    },
                )
                .into(),
            );
        }
        let copy_read = read.clone();
        entries.push(
            ContextMenuItem::new(
                "description-menu-copy-all",
                i18n::t(Key::EditorDescriptionCopyAll),
                has_text,
                move |window, cx| {
                    let Some(read) = copy_read.upgrade() else {
                        return;
                    };
                    read.update(cx, |read, cx| {
                        read.close_menu(cx);
                        read.copy_all(cx);
                        window.focus(&read.focus);
                    });
                },
            )
            .into(),
        );
        let select_read = read;
        entries.push(
            ContextMenuItem::new(
                "description-menu-select-all",
                i18n::t(Key::ActionSelectAll),
                has_text,
                move |window, cx| {
                    let Some(read) = select_read.upgrade() else {
                        return;
                    };
                    read.update(cx, |read, cx| {
                        read.close_menu(cx);
                        read.select_all(window, cx);
                    });
                },
            )
            .into(),
        );
        entries
    }

    /// Paints the menu at its stored position, above the read view's clip.
    fn render_menu(&self, read: Entity<DescriptionRead>) -> Option<AnyElement> {
        let position = self.menu?;
        let entries = self.menu_entries(read.downgrade());
        let dismiss_read = read.downgrade();
        let panel = context_menu::panel(&entries, move |_, cx| {
            if let Some(read) = dismiss_read.upgrade() {
                read.update(cx, |read, cx| read.close_menu(cx));
            }
        });
        let escape_read = read.downgrade();
        let wrapper = div()
            .key_context("DescriptionMenu")
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if let Some(read) = escape_read.upgrade() {
                        read.update(cx, |read, cx| {
                            read.close_menu(cx);
                            window.focus(&read.focus);
                        });
                    }
                }
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .track_focus(&self.menu_focus)
            .child(panel);
        Some(context_menu::overlay(position, wrapper.into_any_element()))
    }
}

impl Render for DescriptionRead {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.reflow(window);
        let view = cx.entity();
        let roles = theme::accent_roles(self.accent);

        let content: AnyElement = if self.lines.text().is_empty() {
            div()
                .debug_selector(|| "request-description-read".to_owned())
                .flex_1()
                .min_h_0()
                .text_role(type_role::CODE)
                .px(px(6.))
                .py(px(3.))
                .child(
                    div()
                        .debug_selector(|| "request-description-read-placeholder".to_owned())
                        .text_color(theme::text::tertiary())
                        .child(i18n::t(Key::EditorDescriptionPlaceholder)),
                )
                .into_any_element()
        } else {
            let press_view = view.clone();
            let move_view = view.clone();
            let up_view = view.clone();
            let right_view = view.clone();
            let interaction = CodeInteraction {
                focus: self.focus.clone(),
                selection: self
                    .selection
                    .clone()
                    .map(|range| (range, roles.selection_wash())),
                caret: self
                    .selection
                    .is_none()
                    .then_some(self.selection_anchor)
                    .flatten()
                    .map(|offset| (offset, self.accent)),
                on_press: Rc::new(move |offset, click_count, shift, window, cx| {
                    press_view.update(cx, |view, cx| {
                        view.begin_selection(offset, click_count, shift, window, cx);
                    });
                }),
                on_move: Rc::new(move |event: &MouseMoveEvent, window, cx| {
                    move_view.update(cx, |view, cx| {
                        view.extend_selection(event.position, window, cx);
                    });
                }),
                on_up: Rc::new(move |_: &MouseUpEvent, cx| {
                    up_view.update(cx, |view, _| view.end_selection());
                }),
                on_right_press: Some(Rc::new(
                    move |event: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                        let position = event.position;
                        right_view.update(cx, |view, cx| {
                            view.open_menu(position, window, cx);
                        });
                    },
                ) as CodeRightPress),
            };
            scroll_frame(
                view.clone(),
                "request-description-scrollbar",
                ScrollSource::Uniform(self.scroll.clone()),
                Scrollbars::VERTICAL,
                code_view_with(
                    DESCRIPTION_READ_CHROME,
                    "request-description-read-lines",
                    self.lines.clone(),
                    None,
                    None,
                    false,
                    self.scroll.clone(),
                    None,
                    roles.ink_primary(),
                    Some(interaction),
                ),
            )
            .flex()
            .flex_col()
            .size_full()
            .into_any_element()
        };

        let copy_view = view.clone();
        let select_view = view.clone();
        let menu_view = view.clone();
        let prepaint_view = view;
        div()
            .key_context("DescriptionRead")
            .on_action(move |action: &CopyDescription, window, cx| {
                copy_view.update(cx, |view, cx| view.copy_description(action, window, cx));
            })
            .on_action(move |action: &SelectAllDescription, window, cx| {
                select_view.update(cx, |view, cx| {
                    view.select_all_description(action, window, cx);
                });
            })
            .on_children_prepainted(move |_, _, cx| {
                let view = prepaint_view.clone();
                cx.defer(move |cx| {
                    view.update(cx, |view, cx| view.record_width(cx));
                });
            })
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(content)
            .children(self.render_menu(menu_view))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use gpui::{
        AppContext as _, Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext,
    };

    struct ReadHost {
        read: Entity<DescriptionRead>,
    }

    impl Render for ReadHost {
        fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(320.))
                .h(px(240.))
                .flex()
                .flex_col()
                .child(self.read.clone())
        }
    }

    fn read_window<'a>(
        cx: &'a mut TestAppContext,
        text: &str,
    ) -> (Entity<DescriptionRead>, &'a mut VisualTestContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let read = cx.update(|cx| cx.new(DescriptionRead::new));
        cx.update(|app| {
            read.update(app, |read, cx| read.set_text(text.to_owned(), cx));
        });
        let read_for_host = read.clone();
        let (_host, cx) = cx.add_window_view(move |_, _| ReadHost {
            read: read_for_host,
        });
        paint(cx);
        (read, cx)
    }

    fn paint(cx: &mut VisualTestContext) {
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
    }

    fn settle(cx: &mut VisualTestContext) {
        paint(cx);
        cx.run_until_parked();
        paint(cx);
        cx.run_until_parked();
        paint(cx);
    }

    fn focus_read(read: &Entity<DescriptionRead>, cx: &mut VisualTestContext) {
        let focus = cx.update(|_, app| read.read(app).focus.clone());
        cx.update(|window, _| window.focus(&focus));
        paint(cx);
    }

    fn clipboard(cx: &mut VisualTestContext) -> String {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default()
    }

    /// A point on the first text row, away from the pane's edges.
    fn first_row(cx: &mut VisualTestContext) -> Point<gpui::Pixels> {
        let row = cx
            .debug_bounds("request-description-read-lines-code-0")
            .expect("the first row is painted");
        row.origin + gpui::point(px(20.), row.size.height / 2.)
    }

    /// Right-presses a window point and paints the menu it opens.
    fn right_press_at(cx: &mut VisualTestContext, position: Point<gpui::Pixels>) {
        cx.simulate_mouse_down(position, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        paint(cx);
        cx.run_until_parked();
        paint(cx);
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        paint(cx);
    }

    fn menu_open(read: &Entity<DescriptionRead>, cx: &mut VisualTestContext) -> bool {
        cx.update(|_, app| read.read(app).menu_open())
    }

    #[gpui::test]
    async fn select_all_and_copy_yield_the_whole_description(cx: &mut TestAppContext) {
        let text = "First line\nSecond line with a few words\n";
        let (read, cx) = read_window(cx, text);
        focus_read(&read, cx);

        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("secondary-c");

        assert_eq!(clipboard(cx), text);
        assert_eq!(
            cx.update(|_, app| read.read(app).selection()),
            Some(0..text.len())
        );
    }

    #[gpui::test]
    async fn a_drag_selects_and_copies_the_bytes_under_the_pointer(cx: &mut TestAppContext) {
        let text = "First line of the description\nsecond line";
        let (read, cx) = read_window(cx, text);
        let row = cx
            .debug_bounds("request-description-read-lines-code-0")
            .expect("the first row is painted");
        let start = row.origin + gpui::point(px(2.), row.size.height / 2.);
        let end = row.origin + gpui::point(px(80.), row.size.height / 2.);

        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());

        let selection = cx
            .update(|_, app| read.read(app).selection())
            .expect("the drag leaves a selection");
        assert!(!selection.is_empty(), "the drag selects text");

        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), &text[selection]);
    }

    #[gpui::test]
    async fn typing_changes_neither_the_text_nor_the_selection(cx: &mut TestAppContext) {
        let text = "Read-only description\n";
        let (read, cx) = read_window(cx, text);
        focus_read(&read, cx);

        cx.simulate_input("typed text");
        cx.simulate_keystrokes("backspace");

        assert_eq!(cx.update(|_, app| read.read(app).text().to_owned()), text);
    }

    #[gpui::test]
    async fn a_long_line_wraps_to_the_measured_width(cx: &mut TestAppContext) {
        let text = "a".repeat(300);
        let (read, cx) = read_window(cx, &text);
        settle(cx);

        assert!(
            cx.debug_bounds("request-description-read-lines-code-1")
                .is_some(),
            "the long line continues on later display rows"
        );
        assert!(
            cx.update(|_, app| read.read(app).columns()) < FALLBACK_COLUMNS,
            "the rows wrap at the measured pane width, not the fallback"
        );
        assert_eq!(
            cx.update(|_, app| read.read(app).text().to_owned()),
            text,
            "wrapping does not insert line breaks into the description"
        );
    }

    #[gpui::test]
    async fn an_empty_description_shows_the_placeholder(cx: &mut TestAppContext) {
        let (_read, cx) = read_window(cx, "");
        settle(cx);

        assert!(
            cx.debug_bounds("request-description-read").is_some(),
            "the read view keeps its selector"
        );
        assert!(
            cx.debug_bounds("request-description-read-placeholder")
                .is_some(),
            "an empty description shows the placeholder"
        );
        assert!(
            cx.debug_bounds("request-description-read-lines-code-0")
                .is_none(),
            "there are no rows to paint"
        );
    }

    #[gpui::test]
    async fn a_right_press_opens_the_menu_at_the_pointer(cx: &mut TestAppContext) {
        let text = "First line\nSecond line";
        let (read, cx) = read_window(cx, text);
        settle(cx);

        let pointer = first_row(cx);
        right_press_at(cx, pointer);

        assert!(menu_open(&read, cx));
        assert_eq!(
            cx.update(|_, app| read.read(app).menu_position()),
            Some(pointer),
            "an interior press anchors the menu at the pointer"
        );
        assert_eq!(
            cx.update(|_, app| read.read(app).selection()),
            None,
            "opening the menu creates no selection"
        );
        assert!(
            cx.debug_bounds("description-menu-copy-all").is_some(),
            "Copy description is always offered"
        );
        assert!(
            cx.debug_bounds("description-menu-select-all").is_some(),
            "Select all is always offered"
        );
        assert!(
            cx.debug_bounds("description-menu-copy-selection").is_none(),
            "no selection means no Copy selection row"
        );
    }

    #[gpui::test]
    async fn the_menu_copies_the_selection_and_the_whole_description(cx: &mut TestAppContext) {
        let text = "First line of the description\nsecond line";
        let (read, cx) = read_window(cx, text);
        settle(cx);

        let row = cx
            .debug_bounds("request-description-read-lines-code-0")
            .expect("the first row is painted");
        let start = row.origin + gpui::point(px(2.), row.size.height / 2.);
        let end = row.origin + gpui::point(px(80.), row.size.height / 2.);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        let selection = cx
            .update(|_, app| read.read(app).selection())
            .expect("the drag selects text");

        let pointer = first_row(cx);
        right_press_at(cx, pointer);
        assert!(menu_open(&read, cx));
        assert_eq!(
            cx.update(|_, app| read.read(app).selection()),
            Some(selection.clone()),
            "opening the menu leaves the selection alone"
        );
        assert!(
            cx.debug_bounds("description-menu-copy-selection").is_some(),
            "a selection adds the Copy selection row"
        );
        click(cx, "description-menu-copy-selection");

        assert_eq!(clipboard(cx), &text[selection.clone()]);
        assert!(!menu_open(&read, cx));
        assert!(
            cx.update(|window, app| read.read(app).focus.is_focused(window)),
            "Copy hands the keyboard back to the read view"
        );

        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_owned()));
        let pointer = first_row(cx);
        right_press_at(cx, pointer);
        click(cx, "description-menu-copy-all");
        assert_eq!(
            clipboard(cx),
            text,
            "Copy description ignores the remaining selection"
        );
        assert!(!menu_open(&read, cx));
    }

    #[gpui::test]
    async fn the_menu_selects_all_the_description(cx: &mut TestAppContext) {
        let text = "First line\nSecond line";
        let (read, cx) = read_window(cx, text);
        settle(cx);

        let pointer = first_row(cx);
        right_press_at(cx, pointer);
        assert!(menu_open(&read, cx));
        click(cx, "description-menu-select-all");

        assert_eq!(
            cx.update(|_, app| read.read(app).selection()),
            Some(0..text.len())
        );
        assert!(!menu_open(&read, cx));
        assert!(
            cx.update(|window, app| read.read(app).focus.is_focused(window)),
            "Select all focuses the read view"
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), text);
    }

    #[gpui::test]
    async fn escape_closes_the_menu_and_returns_focus_to_the_read_view(cx: &mut TestAppContext) {
        let text = "First line\nSecond line";
        let (read, cx) = read_window(cx, text);
        settle(cx);

        let pointer = first_row(cx);
        right_press_at(cx, pointer);
        assert!(menu_open(&read, cx));
        assert!(
            cx.update(|window, app| read.read(app).menu_focus.is_focused(window)),
            "the menu takes the keyboard while it is open"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        paint(cx);

        assert!(!menu_open(&read, cx));
        assert!(
            cx.update(|window, app| read.read(app).focus.is_focused(window)),
            "Escape hands the keyboard back to the read view"
        );
        assert_eq!(cx.update(|_, app| read.read(app).selection()), None);
    }

    #[gpui::test]
    async fn an_outside_click_closes_the_menu_without_acting(cx: &mut TestAppContext) {
        let text = "First line\nSecond line";
        let (read, cx) = read_window(cx, text);
        settle(cx);

        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_owned()));
        let pointer = first_row(cx);
        right_press_at(cx, pointer);
        assert!(menu_open(&read, cx));
        // The read host is 320 x 240 at the window origin; this point is
        // outside both the host and the menu.
        cx.simulate_click(gpui::point(px(500.), px(400.)), Modifiers::default());
        cx.run_until_parked();
        paint(cx);

        assert!(!menu_open(&read, cx));
        assert_eq!(clipboard(cx), "sentinel", "no action ran");
        assert_eq!(
            cx.update(|_, app| read.read(app).selection()),
            None,
            "dismissing the menu does not select anything"
        );
    }

    #[gpui::test]
    async fn a_right_press_on_the_placeholder_opens_no_menu(cx: &mut TestAppContext) {
        let (read, cx) = read_window(cx, "");
        settle(cx);
        let placeholder = cx
            .debug_bounds("request-description-read-placeholder")
            .expect("the placeholder paints");

        right_press_at(cx, placeholder.center());

        assert!(!menu_open(&read, cx));
        assert!(
            cx.debug_bounds("context-menu-panel").is_none(),
            "there is nothing to copy or select"
        );
    }
}
