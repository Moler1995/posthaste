//! Editable variable rows for the workspace defaults or one environment.
//!
//! The panel owns the focusable inputs. `AppState` remains the source of truth:
//! every edit emits the collected map through `on_change`, and loading a target
//! never emits.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, Point, Render, Rgba, SharedString, Size,
    StatefulInteractiveElement, Styled, WeakEntity, Window, div, px,
};

use super::context_menu::{self, ContextMenuEntry, ContextMenuItem};
use super::text_input::TextInput;
use crate::i18n::{self, Key};
use crate::metrics::{TypeStyle as _, layout, radius, space, type_role};
use crate::theme;

/// One variable row.
pub struct VariableRow {
    pub id: u64,
    pub key: Entity<TextInput>,
    pub value: Entity<TextInput>,
    key_text: String,
    value_text: String,
}

/// What the open variable menu acts on: one row, or the table's blank space.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VariableMenuTarget {
    Row(u64),
    Blank,
}

/// An open variable menu: its clamped window position and its target.
struct VariableMenuState {
    position: Point<Pixels>,
    target: VariableMenuTarget,
}

/// One action the variable menu offers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VariableMenuAction {
    Duplicate,
    InsertBelow,
    Delete,
    Add,
}

impl VariableMenuAction {
    fn id(self) -> &'static str {
        match self {
            Self::Duplicate => "variable-menu-duplicate",
            Self::InsertBelow => "variable-menu-insert-below",
            Self::Delete => "variable-menu-delete",
            Self::Add => "variable-menu-add",
        }
    }

    fn label(self) -> Key {
        match self {
            Self::Duplicate => Key::VariableMenuDuplicate,
            Self::InsertBelow => Key::VariableMenuInsertBelow,
            Self::Delete => Key::VariableMenuDelete,
            Self::Add => Key::VariableMenuAdd,
        }
    }
}

type ChangeHandler = Box<dyn Fn(BTreeMap<String, String>, &mut Window, &mut App) + 'static>;

/// Key/value rows for whichever variable target the sidebar selected.
pub struct EnvironmentPanel {
    rows: Vec<VariableRow>,
    next_row_id: u64,
    loading: Rc<Cell<bool>>,
    /// Keys defined by the global variable set. Rows using one of these keys
    /// shadow the global value and are marked. Empty for the global panel
    /// itself, which has nothing beneath it to override.
    global_keys: BTreeSet<String>,
    /// Request method hue, shared by every field and the override marker so the
    /// popover reads as part of the open request.
    accent: Rgba,
    on_change: Option<ChangeHandler>,
    /// The open row or blank-space menu, at its clamped window position.
    menu: Option<VariableMenuState>,
    /// The menu's keyboard handle. The panel paints its own menu, so the focus
    /// lives here rather than in a shell host.
    menu_focus: FocusHandle,
    /// Where focus goes when a deletion empties the table; `ShellWidgets`
    /// supplies the sidebar search field's handle.
    fallback_focus: Option<FocusHandle>,
}

impl EnvironmentPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            rows: Vec::new(),
            next_row_id: 0,
            loading: Rc::new(Cell::new(false)),
            global_keys: BTreeSet::new(),
            accent: theme::accent::base(),
            on_change: None,
            menu: None,
            menu_focus: cx.focus_handle(),
            fallback_focus: None,
        }
    }

    /// Supplies the focus target used when a deletion leaves the table empty.
    /// The sidebar search field outlives every panel load, so it is a stable
    /// place to put the keyboard.
    pub fn set_fallback_focus(&mut self, focus: FocusHandle) {
        self.fallback_focus = Some(focus);
    }

    /// Sets the global keys an environment row overrides. Only the environment
    /// panel receives these; the global panel leaves them empty.
    pub fn set_global_keys(&mut self, keys: BTreeSet<String>, cx: &mut Context<Self>) {
        if self.global_keys == keys {
            return;
        }
        self.global_keys = keys;
        cx.notify();
    }

    /// Recolors the rows, including future ones, to the current request method.
    pub fn set_accent(&mut self, accent: Rgba, cx: &mut Context<Self>) {
        if self.accent == accent {
            return;
        }
        self.accent = accent;
        for row in &self.rows {
            row.key.update(cx, |input, cx| input.set_accent(accent, cx));
            row.value
                .update(cx, |input, cx| input.set_accent(accent, cx));
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn accent(&self) -> Rgba {
        self.accent
    }

    /// Installs the callback invoked after every edit. Loading does not call it.
    pub fn set_on_change(
        &mut self,
        handler: impl Fn(BTreeMap<String, String>, &mut Window, &mut App) + 'static,
    ) {
        self.on_change = Some(Box::new(handler));
    }

    /// Replaces the rows with `vars`, ordered by key.
    pub fn load(&mut self, vars: &BTreeMap<String, String>, cx: &mut Context<Self>) {
        self.loading.set(true);
        let rows: Vec<_> = vars
            .iter()
            .map(|(key, value)| self.make_row(key.clone(), value.clone(), cx))
            .collect();
        self.rows = rows;
        self.loading.set(false);
        cx.notify();
    }

    #[cfg(test)]
    pub fn rows(&self) -> &[VariableRow] {
        &self.rows
    }

    #[cfg(test)]
    pub fn global_keys(&self) -> &BTreeSet<String> {
        &self.global_keys
    }

    /// The row the open menu targets, if it is a row menu.
    #[cfg(test)]
    pub fn menu_target(&self) -> Option<u64> {
        match self.menu.as_ref().map(|menu| menu.target) {
            Some(VariableMenuTarget::Row(id)) => Some(id),
            _ => None,
        }
    }

    /// Whether the Add Variable menu is open from the table's blank space.
    #[cfg(test)]
    pub fn blank_menu_open(&self) -> bool {
        matches!(
            self.menu.as_ref().map(|menu| menu.target),
            Some(VariableMenuTarget::Blank)
        )
    }

    /// Whether the open menu holds the keyboard.
    #[cfg(test)]
    pub fn menu_is_focused(&self, window: &Window) -> bool {
        self.menu_focus.is_focused(window)
    }

    /// Focus handles in reading order: each row's name, then its value. The
    /// popover joins the global panel's handles and the environment panel's so
    /// Tab crosses the section boundary in display order.
    pub fn focus_handles(&self, cx: &App) -> Vec<FocusHandle> {
        self.rows
            .iter()
            .flat_map(|row| {
                [
                    row.key.read(cx).focus_handle().clone(),
                    row.value.read(cx).focus_handle().clone(),
                ]
            })
            .collect()
    }

    /// The current rows as a map. Empty keys are ignored and a later row with
    /// the same key replaces an earlier one.
    pub fn variables(&self) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        for row in &self.rows {
            let key = row.key_text.trim();
            if key.is_empty() {
                continue;
            }
            vars.insert(key.to_owned(), row.value_text.clone());
        }
        vars
    }

    pub fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) -> u64 {
        let row = self.make_row(String::new(), String::new(), cx);
        let id = row.id;
        self.insert_variable_at(self.rows.len(), row, window, cx);
        id
    }

    pub fn remove_row(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.rows.retain(|row| row.id != id);
        self.emit_change(window, cx);
        cx.notify();
    }

    /// Inserts `row` at `index`, emits the collected map, and puts the caret in
    /// its key cell. Duplicate, Insert Variable Below, and Add share this so a
    /// new variable is always named immediately.
    fn insert_variable_at(
        &mut self,
        index: usize,
        row: VariableRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key_focus = row.key.read(cx).focus_handle().clone();
        self.rows.insert(index.min(self.rows.len()), row);
        self.emit_change(window, cx);
        window.focus(&key_focus);
        cx.notify();
    }

    /// Removes the row behind Delete Variable and moves focus to the next
    /// row's key, the previous row's, or the fallback when the table empties.
    fn delete_row(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.rows.iter().position(|row| row.id == id) else {
            return;
        };
        let focus = self
            .rows
            .get(index + 1)
            .or_else(|| index.checked_sub(1).and_then(|above| self.rows.get(above)))
            .map(|row| row.key.read(cx).focus_handle().clone());
        self.rows.remove(index);
        self.emit_change(window, cx);
        if let Some(focus) = focus.or_else(|| self.fallback_focus.clone()) {
            window.focus(&focus);
        }
        cx.notify();
    }

    /// Opens the Add Variable menu from the table's blank space. The sidebar
    /// owns the scroll body, so it calls this from its own right-press
    /// listener; the panel owns the rows' presses.
    pub fn open_blank_menu(
        &mut self,
        pointer: Point<Pixels>,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        self.open_menu(VariableMenuTarget::Blank, pointer, viewport, cx)
    }

    /// Opens the menu for `target` at `pointer`, clamped inside the window,
    /// and returns the handle that gives it the keyboard.
    fn open_menu(
        &mut self,
        target: VariableMenuTarget,
        pointer: Point<Pixels>,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        let entries = variable_menu_entries(cx.weak_entity(), target);
        let position =
            context_menu::clamped_position(pointer, context_menu::size(&entries), viewport);
        self.menu = Some(VariableMenuState { position, target });
        cx.notify();
        self.menu_focus.clone()
    }

    /// Clears the menu without touching focus: item actions and outside
    /// presses close before they run, so a stale target acts on nothing.
    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    /// Closes on `Escape`, returning the keyboard to the pressed row's key
    /// cell or, for the table menu, the sidebar search field.
    fn dismiss_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let focus = match menu.target {
            VariableMenuTarget::Row(id) => self
                .rows
                .iter()
                .find(|row| row.id == id)
                .map(|row| row.key.read(cx).focus_handle().clone()),
            VariableMenuTarget::Blank => None,
        }
        .or_else(|| self.fallback_focus.clone());
        if let Some(focus) = focus {
            window.focus(&focus);
        }
        cx.notify();
    }

    fn apply_menu_action(
        &mut self,
        action: VariableMenuAction,
        target: VariableMenuTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (action, target) {
            (VariableMenuAction::Add, _) => {
                self.add_row(window, cx);
            }
            (VariableMenuAction::Duplicate, VariableMenuTarget::Row(id)) => {
                let Some(index) = self.rows.iter().position(|row| row.id == id) else {
                    return;
                };
                let (key, value) = {
                    let row = &self.rows[index];
                    (row.key_text.clone(), row.value_text.clone())
                };
                let row = self.make_row(key, value, cx);
                self.insert_variable_at(index + 1, row, window, cx);
            }
            (VariableMenuAction::InsertBelow, VariableMenuTarget::Row(id)) => {
                let Some(index) = self.rows.iter().position(|row| row.id == id) else {
                    return;
                };
                let row = self.make_row(String::new(), String::new(), cx);
                self.insert_variable_at(index + 1, row, window, cx);
            }
            (VariableMenuAction::Delete, VariableMenuTarget::Row(id)) => {
                self.delete_row(id, window, cx);
            }
            (
                VariableMenuAction::Duplicate
                | VariableMenuAction::InsertBelow
                | VariableMenuAction::Delete,
                VariableMenuTarget::Blank,
            ) => {}
        }
    }

    /// The open menu, deferred at the shared menu priority so the table's
    /// scroller cannot clip it. The wrapper takes the menu's focus for
    /// `Escape`; a right press on the panel itself is inert.
    fn render_menu(&self, panel: &Entity<Self>) -> Option<AnyElement> {
        let state = self.menu.as_ref()?;
        let entries = variable_menu_entries(panel.downgrade(), state.target);
        let dismiss_panel = panel.clone();
        let body = context_menu::panel(&entries, move |_, cx| {
            dismiss_panel.update(cx, |panel, cx| panel.close_menu(cx));
        });
        let escape_panel = panel.clone();
        let wrapper = div()
            .key_context("VariableMenu")
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    escape_panel.update(cx, |panel, cx| panel.dismiss_menu(window, cx));
                }
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .track_focus(&self.menu_focus)
            .child(body);
        Some(context_menu::overlay(
            state.position,
            wrapper.into_any_element(),
        ))
    }

    fn make_row(&mut self, key: String, value: String, cx: &mut Context<Self>) -> VariableRow {
        let id = self.next_row_id;
        self.next_row_id += 1;
        let key_input = self.text_cell(
            key.clone(),
            i18n::t(Key::PlaceholderVariableName),
            id,
            true,
            cx,
        );
        let value_input = self.text_cell(
            value.clone(),
            i18n::t(Key::PlaceholderVariableValue),
            id,
            false,
            cx,
        );
        VariableRow {
            id,
            key: key_input,
            value: value_input,
            key_text: key,
            value_text: value,
        }
    }

    fn text_cell(
        &mut self,
        content: String,
        placeholder: &'static str,
        id: u64,
        is_key: bool,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        let weak = cx.weak_entity();
        let loading = self.loading.clone();
        let accent = self.accent;
        cx.new(move |cx| {
            TextInput::new(content, placeholder, cx)
                .with_accent(accent)
                .on_change(move |text, window, cx| {
                    if loading.get() {
                        return;
                    }
                    if let Some(panel) = weak.upgrade() {
                        panel.update(cx, |panel, cx| {
                            panel.row_changed(id, is_key, text, window, cx);
                        });
                    }
                })
        })
    }

    fn row_changed(
        &mut self,
        id: u64,
        is_key: bool,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == id) {
            if is_key {
                row.key_text = text;
            } else {
                row.value_text = text;
            }
        }
        self.emit_change(window, cx);
        cx.notify();
    }

    fn emit_change(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading.get() {
            return;
        }
        if let Some(handler) = self.on_change.as_ref() {
            handler(self.variables(), window, cx);
        }
    }
}

/// The entries for `target`, with actions that edit the panel behind it. A
/// chosen action closes the menu before it runs, so a stale target cannot act
/// on a panel that has already retargeted.
fn variable_menu_entries(
    panel: WeakEntity<EnvironmentPanel>,
    target: VariableMenuTarget,
) -> Vec<ContextMenuEntry> {
    let actions: &[VariableMenuAction] = match target {
        VariableMenuTarget::Row(_) => &[
            VariableMenuAction::Duplicate,
            VariableMenuAction::InsertBelow,
        ],
        VariableMenuTarget::Blank => &[VariableMenuAction::Add],
    };
    let mut entries: Vec<ContextMenuEntry> = actions
        .iter()
        .map(|&action| menu_item(panel.clone(), target, action))
        .collect();
    if matches!(target, VariableMenuTarget::Row(_)) {
        entries.push(ContextMenuEntry::Separator);
        entries.push(menu_item(panel, target, VariableMenuAction::Delete));
    }
    entries
}

fn menu_item(
    panel: WeakEntity<EnvironmentPanel>,
    target: VariableMenuTarget,
    action: VariableMenuAction,
) -> ContextMenuEntry {
    let item = ContextMenuItem::new(
        action.id(),
        i18n::t(action.label()),
        true,
        move |window, cx| {
            let Some(panel) = panel.upgrade() else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.close_menu(cx);
                panel.apply_menu_action(action, target, window, cx);
            });
        },
    );
    if action == VariableMenuAction::Delete {
        item.destructive().into()
    } else {
        item.into()
    }
}

impl Render for EnvironmentPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = cx.entity();
        let menu = self.render_menu(&panel);

        let rows = self.rows.iter().map(|row| {
            let remove_panel = panel.clone();
            let press_panel = panel.clone();
            let id = row.id;
            // A key that also exists in the global set wins when variables are
            // resolved, so it is marked here instead of leaving the precedence
            // to a send-time surprise.
            let key = row.key_text.trim();
            let overrides = self.global_keys.contains(key);
            div()
                .id(("environment-variable-row", id))
                .debug_selector(move || format!("environment-variable-row-{id}"))
                .flex()
                .items_center()
                .gap(space::S6)
                .h(layout::CONTROL)
                .px(space::S4)
                .rounded(radius::ROW)
                .hover(|style| style.bg(theme::interaction::hover_wash()))
                .child(div().flex_1().min_w(px(0.)).child(row.key.clone()))
                .child(div().flex_1().min_w(px(0.)).child(row.value.clone()))
                // The marker only takes space on the rows that carry it; the
                // inputs grow back to full width everywhere else.
                .children(overrides.then(|| override_marker(key, self.accent)))
                .child(
                    div()
                        .id(("environment-remove-variable", id))
                        .debug_selector(move || format!("environment-remove-variable-{id}"))
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(20.))
                        .h(px(20.))
                        .flex_none()
                        .rounded(radius::ROW)
                        .cursor_pointer()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .hover(|style| {
                            style
                                .bg(theme::status::danger_subtle())
                                .text_color(theme::status::danger())
                        })
                        .child("×")
                        .on_click(move |_, window, cx| {
                            remove_panel.update(cx, |panel, cx| {
                                panel.remove_row(id, window, cx);
                            });
                        }),
                )
                // The key and value fields claim their own right presses for
                // the editing menu, so what reaches the row is its chrome: the
                // remove control, the override marker, and the row's padding.
                .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                    cx.stop_propagation();
                    let pointer = event.position;
                    let viewport = window.viewport_size();
                    let focus = press_panel.update(cx, |panel, cx| {
                        panel.open_menu(VariableMenuTarget::Row(id), pointer, viewport, cx)
                    });
                    window.focus(&focus);
                })
        });

        let has_rows = !self.rows.is_empty();

        // Column names only appear once there is something to scan; with no
        // rows the empty message and the add action share one line instead.
        let headers = has_rows.then(|| {
            div()
                .debug_selector(|| "environment-variable-headers".to_owned())
                .flex()
                .items_center()
                .gap(space::S6)
                .px(space::S4)
                .child(
                    div()
                        .flex_1()
                        .text_role(type_role::SECTION)
                        .text_color(theme::text::tertiary())
                        .child(i18n::t(Key::EnvironmentNameHeader)),
                )
                .child(
                    div()
                        .flex_1()
                        .text_role(type_role::SECTION)
                        .text_color(theme::text::tertiary())
                        .child(i18n::t(Key::EnvironmentValueHeader)),
                )
                .child(div().flex_none().w(px(20.)))
        });

        div()
            .debug_selector(|| "environment-variables".to_owned())
            .flex()
            .flex_col()
            .gap(space::S2)
            .children(headers)
            .children(rows)
            .children((!has_rows).then(|| {
                div()
                    .debug_selector(|| "environment-variables-empty".to_owned())
                    .px(space::S4)
                    .text_role(type_role::META)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::EnvironmentNoVariables))
            }))
            .children(menu)
    }
}

/// A compact symbol on an environment row whose key also exists in the global
/// set. The wording lives in the hover tooltip so the row stays narrow.
fn override_marker(key: &str, accent: Rgba) -> AnyElement {
    let selector = format!("environment-variable-override-{key}");
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .w(type_role::MICRO.line_height())
        .h(type_role::MICRO.line_height())
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius::ROW)
        .bg(theme::accent::subtle_for(accent))
        .text_role(type_role::MICRO)
        .text_color(accent)
        .tooltip(|_, cx| cx.new(|_| OverrideTooltip).into())
        .child("↑")
        .into_any_element()
}

/// Hover text for [`override_marker`].
struct OverrideTooltip;

impl Render for OverrideTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(space::S8)
            .py(space::S6)
            .rounded(radius::ROW)
            .border_1()
            .border_color(theme::border::default())
            .bg(theme::surface::raised())
            .text_role(type_role::MICRO)
            .text_color(theme::text::primary())
            .child(i18n::t(Key::EnvironmentOverridesGlobal))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::point;

    use super::*;

    fn panel_view(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<EnvironmentPanel>, &mut gpui::VisualTestContext) {
        cx.add_window_view(|_, cx| EnvironmentPanel::new(cx))
    }

    fn redraw(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, app| window.draw(app).clear());
        cx.update(|window, app| window.draw(app).clear());
    }

    fn leaked(selector: String) -> &'static str {
        Box::leak(selector.into_boxed_str())
    }

    fn right_press_at(cx: &mut gpui::VisualTestContext, position: Point<Pixels>) {
        cx.simulate_mouse_down(position, MouseButton::Right, gpui::Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Right, gpui::Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
    }

    fn open_row_menu(cx: &mut gpui::VisualTestContext, id: u64) {
        let row = cx
            .debug_bounds(leaked(format!("environment-variable-row-{id}")))
            .expect("the row paints");
        right_press_at(cx, point(row.left() + px(1.), row.center().y));
    }

    fn recorder(
        panel: &Entity<EnvironmentPanel>,
        cx: &mut gpui::VisualTestContext,
    ) -> Rc<RefCell<Vec<BTreeMap<String, String>>>> {
        let changes = Rc::new(RefCell::new(Vec::new()));
        let captured = changes.clone();
        cx.update(|_, app| {
            panel.update(app, |panel, _| {
                panel.set_on_change(move |vars, _, _| captured.borrow_mut().push(vars));
            });
        });
        changes
    }

    fn one_row(panel: &Entity<EnvironmentPanel>, cx: &mut gpui::VisualTestContext) -> u64 {
        let vars = BTreeMap::from([("host".to_owned(), "example.com".to_owned())]);
        let id = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, cx);
                panel.rows()[0].id
            })
        });
        redraw(cx);
        id
    }

    #[gpui::test]
    async fn right_pressing_row_chrome_opens_the_row_menu(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let id = one_row(&panel, cx);
        let row = cx
            .debug_bounds(leaked(format!("environment-variable-row-{id}")))
            .expect("the row paints");

        // The key field starts after the row's 4 px padding; the leftmost
        // pixel is the row's own chrome.
        right_press_at(cx, point(row.left() + px(1.), row.center().y));

        cx.update(|_, app| {
            let panel = panel.read(app);
            assert_eq!(panel.menu_target(), Some(id));
            assert!(!panel.blank_menu_open());
            let row = &panel.rows()[0];
            assert_eq!(
                row.key.read(app).content(),
                "host",
                "the press edits nothing"
            );
            assert_eq!(row.value.read(app).content(), "example.com");
        });
        assert!(cx.debug_bounds("context-menu-panel").is_some());
        assert!(cx.debug_bounds("variable-menu-duplicate").is_some());
        assert!(cx.debug_bounds("variable-menu-insert-below").is_some());
        assert!(cx.debug_bounds("variable-menu-delete").is_some());
    }

    #[gpui::test]
    async fn a_right_press_in_a_variable_field_keeps_its_editing_menu(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, cx) = panel_view(cx);
        let id = one_row(&panel, cx);
        let key = cx.update(|_, app| panel.read(app).rows()[0].key.clone());
        let row = cx
            .debug_bounds(leaked(format!("environment-variable-row-{id}")))
            .expect("the row paints");

        right_press_at(cx, point(row.left() + px(20.), row.center().y));

        assert!(
            cx.update(|_, app| key.read(app).has_context_menu()),
            "the field opens its own editing menu"
        );
        cx.update(|_, app| {
            let panel = panel.read(app);
            assert_eq!(panel.menu_target(), None, "the row menu stays shut");
            assert!(!panel.blank_menu_open());
        });
    }

    #[gpui::test]
    async fn duplicate_variable_copies_the_row_below(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let id = one_row(&panel, cx);
        let changes = recorder(&panel, cx);

        open_row_menu(cx, id);
        click(cx, "variable-menu-duplicate");

        cx.update(|window, app| {
            let panel = panel.read(app);
            assert_eq!(panel.rows().len(), 2, "the copy sits directly below");
            let source = &panel.rows()[0];
            let copy = &panel.rows()[1];
            assert_eq!(source.id, id);
            assert_ne!(copy.id, id, "the copy has its own identity");
            assert_eq!(source.key.read(app).content(), "host");
            assert_eq!(source.value.read(app).content(), "example.com");
            assert_eq!(copy.key.read(app).content(), "host");
            assert_eq!(copy.value.read(app).content(), "example.com");
            assert!(copy.key.read(app).is_focused(window));
            assert_eq!(panel.menu_target(), None, "choosing closes the menu");
            assert!(!panel.blank_menu_open());
        });
        assert_eq!(changes.borrow().len(), 1, "the copy emits one change");
        assert_eq!(
            changes.borrow().last().cloned(),
            Some(BTreeMap::from([(
                "host".to_owned(),
                "example.com".to_owned()
            )]))
        );
    }

    #[gpui::test]
    async fn insert_variable_below_adds_an_empty_row_in_place(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([
            ("alpha".to_owned(), "a".to_owned()),
            ("beta".to_owned(), "b".to_owned()),
        ]);
        let (alpha, beta) = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, cx);
                (panel.rows()[0].id, panel.rows()[1].id)
            })
        });
        redraw(cx);

        open_row_menu(cx, alpha);
        click(cx, "variable-menu-insert-below");

        cx.update(|window, app| {
            let panel = panel.read(app);
            let ids: Vec<u64> = panel.rows().iter().map(|row| row.id).collect();
            assert_eq!(ids.len(), 3);
            assert_eq!(ids[0], alpha);
            assert_eq!(ids[2], beta, "the following rows keep their order");
            let inserted = &panel.rows()[1];
            assert_eq!(inserted.key.read(app).content(), "");
            assert_eq!(inserted.value.read(app).content(), "");
            assert!(inserted.key.read(app).is_focused(window));
        });
    }

    #[gpui::test]
    async fn add_variable_appends_a_row_from_the_blank_menu(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let source = one_row(&panel, cx);
        let changes = recorder(&panel, cx);
        cx.update(|window, app| {
            panel.update(app, |panel, cx| {
                let focus =
                    panel.open_blank_menu(point(px(20.), px(20.)), window.viewport_size(), cx);
                window.focus(&focus);
            });
        });
        redraw(cx);
        assert!(cx.debug_bounds("variable-menu-add").is_some());

        click(cx, "variable-menu-add");

        cx.update(|window, app| {
            let panel = panel.read(app);
            assert_eq!(panel.rows().len(), 2, "the row is appended");
            assert_eq!(panel.rows()[0].id, source, "the existing row is untouched");
            let added = &panel.rows()[1];
            assert_eq!(added.key.read(app).content(), "");
            assert!(added.key.read(app).is_focused(window));
            assert!(!panel.blank_menu_open(), "choosing closes the menu");
        });
        assert_eq!(changes.borrow().len(), 1);
        assert_eq!(changes.borrow().last().cloned(), Some(BTreeMap::new()));
    }

    #[gpui::test]
    async fn delete_variable_focuses_the_next_rows_key(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([
            ("alpha".to_owned(), "a".to_owned()),
            ("beta".to_owned(), "b".to_owned()),
            ("gamma".to_owned(), "g".to_owned()),
        ]);
        let (alpha, beta, gamma) = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, cx);
                (panel.rows()[0].id, panel.rows()[1].id, panel.rows()[2].id)
            })
        });
        redraw(cx);

        open_row_menu(cx, beta);
        click(cx, "variable-menu-delete");

        cx.update(|window, app| {
            let panel = panel.read(app);
            let ids: Vec<u64> = panel.rows().iter().map(|row| row.id).collect();
            assert_eq!(ids, [alpha, gamma], "the pressed row is gone");
            assert!(
                panel.rows()[1].key.read(app).is_focused(window),
                "focus moves to the row below"
            );
        });
    }

    #[gpui::test]
    async fn delete_the_last_variable_focuses_the_previous_rows_key(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([
            ("alpha".to_owned(), "a".to_owned()),
            ("beta".to_owned(), "b".to_owned()),
        ]);
        let (alpha, beta) = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, cx);
                (panel.rows()[0].id, panel.rows()[1].id)
            })
        });
        redraw(cx);

        open_row_menu(cx, beta);
        click(cx, "variable-menu-delete");

        cx.update(|window, app| {
            let panel = panel.read(app);
            assert_eq!(panel.rows().len(), 1);
            assert_eq!(panel.rows()[0].id, alpha);
            assert!(
                panel.rows()[0].key.read(app).is_focused(window),
                "focus moves to the row above when it was last"
            );
        });
    }

    #[gpui::test]
    async fn escape_closes_the_row_menu_and_returns_to_its_key(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let id = one_row(&panel, cx);
        let key = cx.update(|_, app| panel.read(app).rows()[0].key.clone());
        open_row_menu(cx, id);
        assert!(
            cx.update(|window, app| panel.read(app).menu_focus.is_focused(window)),
            "the menu takes the keyboard while open"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);

        cx.update(|window, app| {
            let panel = panel.read(app);
            assert_eq!(panel.menu_target(), None, "Escape closes the menu");
            assert!(
                key.read(app).is_focused(window),
                "focus returns to the pressed row's key"
            );
            assert_eq!(panel.rows()[0].key.read(app).content(), "host");
            assert_eq!(panel.rows()[0].value.read(app).content(), "example.com");
        });
    }

    #[gpui::test]
    async fn outside_presses_close_the_row_menu_and_inside_right_presses_do_not(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, cx) = panel_view(cx);
        let id = one_row(&panel, cx);
        open_row_menu(cx, id);

        let menu = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        right_press_at(cx, menu.center());
        assert_eq!(
            cx.update(|_, app| panel.read(app).menu_target()),
            Some(id),
            "a right press on the menu leaves it open"
        );

        let outside = point(px(2.), px(2.));
        cx.simulate_click(outside, gpui::Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| panel.read(app).menu_target()),
            None,
            "a left press outside closes it"
        );

        open_row_menu(cx, id);
        right_press_at(cx, outside);
        assert_eq!(
            cx.update(|_, app| panel.read(app).menu_target()),
            None,
            "a right press outside also closes it"
        );
    }

    #[gpui::test]
    async fn right_pressing_another_row_retargets_the_menu(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([
            ("alpha".to_owned(), "a".to_owned()),
            ("beta".to_owned(), "b".to_owned()),
        ]);
        let (alpha, beta) = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, cx);
                (panel.rows()[0].id, panel.rows()[1].id)
            })
        });
        redraw(cx);

        open_row_menu(cx, alpha);
        assert_eq!(
            cx.update(|_, app| panel.read(app).menu_target()),
            Some(alpha)
        );

        let row = cx
            .debug_bounds(leaked(format!("environment-variable-row-{beta}")))
            .expect("the other row paints");
        right_press_at(cx, point(row.left() + px(1.), row.center().y));

        cx.update(|_, app| {
            let panel = panel.read(app);
            assert_eq!(panel.menu_target(), Some(beta), "the menu retargets");
            assert!(!panel.blank_menu_open());
            assert_eq!(panel.rows()[0].key.read(app).content(), "alpha");
            assert_eq!(panel.rows()[1].key.read(app).content(), "beta");
        });
    }

    #[gpui::test]
    async fn the_menu_paints_whole_inside_the_window(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([("host".to_owned(), "example.com".to_owned())]);
        let id = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, cx);
                panel.rows()[0].id
            })
        });
        let target = VariableMenuTarget::Row(id);
        let expected =
            cx.update(|_, _| context_menu::size(&variable_menu_entries(panel.downgrade(), target)));
        let viewport = cx.update(|window, _| window.viewport_size());
        // A pointer at the bottom-right forces the menu to flip both ways; the
        // clamped position is where the first painted frame must appear.
        let pointer = point(viewport.width - px(4.), viewport.height - px(4.));
        let position = context_menu::clamped_position(pointer, expected, viewport);
        cx.update(|window, app| {
            panel.update(app, |panel, cx| {
                panel.open_menu(target, pointer, window.viewport_size(), cx);
            });
        });
        redraw(cx);

        let bounds = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints from the panel's own render");
        assert_eq!(bounds.origin, position, "the panel paints where it clamped");
        assert_eq!(bounds.size, expected);
        assert!(bounds.left() >= px(0.) && bounds.top() >= px(0.));
        assert!(bounds.right() <= viewport.width);
        assert!(bounds.bottom() <= viewport.height);
        assert_eq!(
            cx.update(|_, app| panel.read(app).menu.as_ref().map(|menu| menu.position)),
            Some(position)
        );
    }

    #[gpui::test]
    async fn a_new_variable_starts_in_its_key_cell(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let id = cx.update(|window, app| panel.update(app, |panel, cx| panel.add_row(window, cx)));
        cx.run_until_parked();

        assert!(cx.update(|window, app| {
            panel
                .read(app)
                .rows()
                .iter()
                .find(|row| row.id == id)
                .expect("the added row")
                .key
                .read(app)
                .is_focused(window)
        }));
    }

    #[gpui::test]
    async fn add_edit_and_remove_rows_emit_the_collected_map(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let changes: Rc<RefCell<Vec<BTreeMap<String, String>>>> = Rc::new(RefCell::new(Vec::new()));
        let captured = changes.clone();
        cx.update(|_, app| {
            panel.update(app, |panel, _| {
                panel.set_on_change(move |vars, _, _| {
                    captured.borrow_mut().push(vars);
                });
            });
        });

        let id = cx.update(|window, app| panel.update(app, |panel, cx| panel.add_row(window, cx)));
        let (key, value) = cx.update(|_, app| {
            let panel = panel.read(app);
            let row = panel.rows().iter().find(|row| row.id == id).unwrap();
            (row.key.clone(), row.value.clone())
        });
        cx.update(|window, app| {
            key.update(app, |input, cx| input.set_content("base_url", window, cx));
            value.update(app, |input, cx| {
                input.set_content("https://staging.example.com", window, cx)
            });
        });

        assert_eq!(
            changes.borrow().last().cloned(),
            Some(BTreeMap::from([(
                "base_url".to_owned(),
                "https://staging.example.com".to_owned()
            )]))
        );

        cx.update(|window, app| {
            panel.update(app, |panel, cx| panel.remove_row(id, window, cx));
        });
        assert_eq!(changes.borrow().last().cloned(), Some(BTreeMap::new()));
        assert!(cx.update(|_, app| panel.read(app).rows().is_empty()));
    }

    #[gpui::test]
    async fn empty_keys_are_ignored_and_later_duplicates_win(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let first =
            cx.update(|window, app| panel.update(app, |panel, cx| panel.add_row(window, cx)));
        let second =
            cx.update(|window, app| panel.update(app, |panel, cx| panel.add_row(window, cx)));
        let (first_key, first_value, second_key, second_value) = cx.update(|_, app| {
            let panel = panel.read(app);
            let first = panel.rows().iter().find(|row| row.id == first).unwrap();
            let second = panel.rows().iter().find(|row| row.id == second).unwrap();
            (
                first.key.clone(),
                first.value.clone(),
                second.key.clone(),
                second.value.clone(),
            )
        });
        cx.update(|window, app| {
            first_key.update(app, |input, cx| input.set_content("host", window, cx));
            first_value.update(app, |input, cx| input.set_content("first", window, cx));
            second_key.update(app, |input, cx| input.set_content("host", window, cx));
            second_value.update(app, |input, cx| input.set_content("second", window, cx));
        });

        assert_eq!(
            cx.update(|_, app| panel.read(app).variables()),
            BTreeMap::from([("host".to_owned(), "second".to_owned())])
        );

        cx.update(|window, app| {
            let empty = panel.update(app, |panel, cx| panel.add_row(window, cx));
            let row = panel
                .read(app)
                .rows()
                .iter()
                .find(|row| row.id == empty)
                .unwrap();
            let value = row.value.clone();
            let key = row.key.clone();
            key.update(app, |input, cx| input.set_content("", window, cx));
            value.update(app, |input, cx| input.set_content("ignored", window, cx));
        });
        assert!(
            !cx.update(|_, app| panel.read(app).variables())
                .values()
                .any(|value| value == "ignored")
        );
    }

    #[gpui::test]
    async fn loading_is_quiet_and_orders_rows_by_key(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let changes = Rc::new(Cell::new(0_usize));
        let captured = changes.clone();
        cx.update(|_, app| {
            panel.update(app, |panel, _| {
                panel.set_on_change(move |_, _, _| captured.set(captured.get() + 1));
            });
        });

        let vars = BTreeMap::from([
            ("zeta".to_owned(), "z".to_owned()),
            ("alpha".to_owned(), "a".to_owned()),
        ]);
        cx.update(|_, app| {
            panel.update(app, |panel, cx| panel.load(&vars, cx));
        });

        assert_eq!(changes.get(), 0, "loading must not emit a change");
        cx.update(|_, app| {
            let panel = panel.read(app);
            assert_eq!(panel.variables(), vars);
            let keys: Vec<_> = panel
                .rows()
                .iter()
                .map(|row| row.key.read(app).content().to_owned())
                .collect();
            assert_eq!(keys, ["alpha", "zeta"]);
        });
    }
}
