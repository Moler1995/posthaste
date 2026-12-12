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
    /// Whether the value stays on this machine. A shared value is written into
    /// the workspace document.
    private: bool,
    /// A private row whose machine-local value is absent. Its empty value cell
    /// is not an empty string; the variable is unset.
    unset: bool,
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

/// Why the panel emitted a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeCause {
    /// A key or value edit, a row added, duplicated, or removed.
    Edit,
    /// The shared/private marker was clicked. The caller must write the
    /// machine-local and workspace documents before the marker may stand.
    Privacy,
}

type ChangeHandler = Box<
    dyn Fn(BTreeMap<String, String>, BTreeSet<String>, ChangeCause, &mut Window, &mut App)
        + 'static,
>;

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
    /// The one private row whose value is currently shown. Masking is
    /// presentation: the value stays in the row's input entity. Loading a
    /// scope, revealing a different row, or pressing Hide clears it.
    revealed: Option<u64>,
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
            revealed: None,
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
        handler: impl Fn(BTreeMap<String, String>, BTreeSet<String>, ChangeCause, &mut Window, &mut App)
        + 'static,
    ) {
        self.on_change = Some(Box::new(handler));
    }

    /// Replaces the rows with `vars` plus every private name, ordered by key.
    ///
    /// A private name whose value is absent locally still gets a row, shown as
    /// unset, so the manager can name it and the user can set it. Any revealed
    /// row is masked again: a reload means the user moved to another scope.
    pub fn load(
        &mut self,
        vars: &BTreeMap<String, String>,
        private: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) {
        self.revealed = None;
        self.loading.set(true);
        let mut names: BTreeSet<&str> = vars.keys().map(String::as_str).collect();
        names.extend(private.iter().map(String::as_str));
        let rows: Vec<_> = names
            .into_iter()
            .map(|name| {
                let is_private = private.contains(name);
                let value = vars.get(name).cloned().unwrap_or_default();
                let unset = is_private && !vars.contains_key(name);
                self.make_row(name.to_owned(), value, is_private, unset, cx)
            })
            .collect();
        self.rows = rows;
        self.loading.set(false);
        cx.notify();
    }

    #[cfg(test)]
    pub fn rows(&self) -> &[VariableRow] {
        &self.rows
    }

    /// The row whose private value is currently shown, if any.
    #[cfg(test)]
    pub fn revealed(&self) -> Option<u64> {
        self.revealed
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

    /// Focus handles in reading order: each row's name, then its value when
    /// the value is editable. A masked private value draws no field at all, so
    /// it is not a Tab stop. The popover joins the global panel's handles and
    /// the environment panel's so Tab crosses the section boundary in display
    /// order.
    pub fn focus_handles(&self, cx: &App) -> Vec<FocusHandle> {
        self.rows
            .iter()
            .flat_map(|row| {
                let key = row.key.read(cx).focus_handle().clone();
                if self.is_masked(row) {
                    vec![key]
                } else {
                    vec![key, row.value.read(cx).focus_handle().clone()]
                }
            })
            .collect()
    }

    /// Whether `row` shows bullets instead of its value. The value's input is
    /// only mounted while the row is revealed.
    fn is_masked(&self, row: &VariableRow) -> bool {
        row.private && self.revealed != Some(row.id)
    }

    /// The current rows as a map. Empty keys are ignored and a later row with
    /// the same key replaces an earlier one. An unset private row contributes
    /// no value: it stays a name to resolve as missing, not an empty value.
    pub fn variables(&self) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        for row in &self.rows {
            let key = row.key_text.trim();
            if key.is_empty() {
                continue;
            }
            if row.unset && row.value_text.is_empty() {
                continue;
            }
            vars.insert(key.to_owned(), row.value_text.clone());
        }
        vars
    }

    /// The names marked private, including an unset name that has no value.
    pub fn private_names(&self) -> BTreeSet<String> {
        self.rows
            .iter()
            .filter(|row| row.private)
            .map(|row| row.key_text.trim())
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .collect()
    }

    pub fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) -> u64 {
        // A new variable is shared by default, like the values that were
        // already in the workspace document; marking it private moves its
        // value to the machine-local document.
        let row = self.make_row(String::new(), String::new(), false, false, cx);
        let id = row.id;
        self.insert_variable_at(self.rows.len(), row, window, cx);
        id
    }

    pub fn remove_row(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.rows.retain(|row| row.id != id);
        if self.revealed == Some(id) {
            self.revealed = None;
        }
        self.emit_change(ChangeCause::Edit, window, cx);
        cx.notify();
    }

    /// Flips one row between shared and private. The caller saves before the
    /// flipped marker is allowed to stand; a failed save loads the rows back.
    fn toggle_private(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.iter_mut().find(|row| row.id == id) else {
            return;
        };
        row.private = !row.private;
        // A shared row holds a value even when the text is empty; only a
        // private row without a stored value is unset.
        if !row.private {
            row.unset = false;
        }
        if self.revealed == Some(id) {
            self.revealed = None;
        }
        self.emit_change(ChangeCause::Privacy, window, cx);
        cx.notify();
    }

    /// Reveals one private row's value and puts the caret in it, ready for the
    /// next keystroke. Revealing another row masks the previous one.
    fn reveal_value(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.iter().find(|row| row.id == id) else {
            return;
        };
        if !row.private {
            return;
        }
        let focus = row.value.read(cx).focus_handle().clone();
        self.revealed = Some(id);
        window.focus(&focus);
        cx.notify();
    }

    /// Masks the revealed value again and returns the keyboard to its key
    /// cell, since the value field stops existing.
    fn hide_value(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.revealed != Some(id) {
            return;
        }
        self.revealed = None;
        if let Some(focus) = self
            .rows
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.key.read(cx).focus_handle().clone())
        {
            window.focus(&focus);
        }
        cx.notify();
    }

    /// Marks `id` as the row the user just picked. Revealing a value is
    /// incidental: picking any other row (its fields or its chrome) masks it.
    fn select_row(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(revealed) = self.revealed
            && revealed != id
        {
            self.revealed = None;
            cx.notify();
        }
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
        self.emit_change(ChangeCause::Edit, window, cx);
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
        if self.revealed == Some(id) {
            self.revealed = None;
        }
        self.emit_change(ChangeCause::Edit, window, cx);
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
                let (key, value, private, unset) = {
                    let row = &self.rows[index];
                    (
                        row.key_text.clone(),
                        row.value_text.clone(),
                        row.private,
                        row.unset,
                    )
                };
                let row = self.make_row(key, value, private, unset, cx);
                self.insert_variable_at(index + 1, row, window, cx);
            }
            (VariableMenuAction::InsertBelow, VariableMenuTarget::Row(id)) => {
                let Some(index) = self.rows.iter().position(|row| row.id == id) else {
                    return;
                };
                let row = self.make_row(String::new(), String::new(), true, false, cx);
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

    fn make_row(
        &mut self,
        key: String,
        value: String,
        private: bool,
        unset: bool,
        cx: &mut Context<Self>,
    ) -> VariableRow {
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
            private,
            unset,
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
                // Typing a value turns an unset private name into a set one;
                // the name itself stays private until the marker is clicked.
                if !row.value_text.is_empty() {
                    row.unset = false;
                }
            }
        }
        self.emit_change(ChangeCause::Edit, window, cx);
        cx.notify();
    }

    fn emit_change(&self, cause: ChangeCause, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading.get() {
            return;
        }
        if let Some(handler) = self.on_change.as_ref() {
            handler(self.variables(), self.private_names(), cause, window, cx);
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
            let privacy_panel = panel.clone();
            let reveal_panel = panel.clone();
            let select_panel = panel.clone();
            let id = row.id;
            let private = row.private;
            let unset = row.unset;
            let revealed = self.revealed == Some(id);
            let masked = private && !revealed;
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
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(space::S4)
                        // A private value draws bullets instead of an input, so
                        // it cannot be selected, edited, or copied until it is
                        // revealed. Both states fill the same column.
                        .child(if masked {
                            masked_value(id, unset)
                        } else {
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(row.value.clone())
                                .into_any_element()
                        })
                        // The control keeps its slot in both states, so showing
                        // or hiding a value does not reflow the row.
                        .children(private.then(|| reveal_control(id, revealed, reveal_panel))),
                )
                // The marker's slot is reserved on every row, so an environment
                // that shadows a global key keeps the same field widths as one
                // that does not.
                .child(override_slot(overrides, key, self.accent))
                // A click-only marker, like the override marker: the row's
                // keyboard order stays key then value.
                .child({
                    let selector = format!("environment-variable-privacy-{id}");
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
                        .cursor_pointer()
                        .text_role(type_role::MICRO)
                        .text_color(if private {
                            self.accent
                        } else {
                            theme::text::tertiary()
                        })
                        .hover(|style| {
                            style
                                .bg(theme::interaction::hover_wash())
                                .text_color(theme::text::primary())
                        })
                        .tooltip(move |_, cx| cx.new(move |_| PrivacyTooltip { private }).into())
                        .child(if private { "●" } else { "○" })
                        .on_click(move |_, window, cx| {
                            privacy_panel.update(cx, |panel, cx| {
                                panel.toggle_private(id, window, cx);
                            });
                        })
                })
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
                // Picking another row's field or chrome masks the revealed
                // value; the revealed row's own fields keep it shown.
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    select_panel.update(cx, |panel, cx| panel.select_row(id, cx));
                })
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
                // One spacer per trailing row control: the override slot, the
                // privacy control, and the remove control.
                .child(div().flex_none().w(type_role::MICRO.line_height()))
                .child(div().flex_none().w(type_role::MICRO.line_height()))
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

/// The bullets shown in place of a private value. The count is fixed so the
/// cell never discloses the value's length.
const MASKED_VALUE: &str = "••••••";

/// A read-only cell in place of a private value's input. An unset private name
/// says so instead of pretending to hold a hidden value.
fn masked_value(id: u64, unset: bool) -> AnyElement {
    let selector = format!("environment-variable-mask-{id}");
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .text_role(type_role::CODE)
        .text_color(if unset {
            theme::text::tertiary()
        } else {
            theme::text::secondary()
        })
        .child(if unset {
            i18n::t(Key::VariableUnset)
        } else {
            MASKED_VALUE
        })
        .into_any_element()
}

/// The Show/Hide action for one private row. It is a row action, not a field:
/// it never joins the keyboard order, and its slot exists in both states so
/// swapping the input in does not reflow the row.
fn reveal_control(id: u64, revealed: bool, panel: Entity<EnvironmentPanel>) -> AnyElement {
    let selector = format!("environment-variable-reveal-{id}");
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .w(px(38.))
        .h(type_role::MICRO.line_height())
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius::ROW)
        .cursor_pointer()
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .hover(|style| {
            style
                .bg(theme::interaction::hover_wash())
                .text_color(theme::text::primary())
        })
        .child(i18n::t(if revealed {
            Key::VariableHideValue
        } else {
            Key::VariableShowValue
        }))
        .on_click(move |_, window, cx| {
            panel.update(cx, |panel, cx| {
                if revealed {
                    panel.hide_value(id, window, cx);
                } else {
                    panel.reveal_value(id, window, cx);
                }
            });
        })
        .into_any_element()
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

/// The row's override column: the marker when the key shadows a global, an
/// equally sized empty slot otherwise. Only the marker carries the debug
/// selector, so a reserved slot is not mistaken for a real mark.
fn override_slot(overrides: bool, key: &str, accent: Rgba) -> AnyElement {
    if overrides {
        override_marker(key, accent)
    } else {
        div()
            .flex_none()
            .w(type_role::MICRO.line_height())
            .into_any_element()
    }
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

/// Hover text for the shared/private marker.
struct PrivacyTooltip {
    private: bool,
}

impl Render for PrivacyTooltip {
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
            .child(i18n::t(if self.private {
                Key::VariablePrivacyPrivate
            } else {
                Key::VariablePrivacyShared
            }))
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
        // Each frame refreshes first: gpui 0.2.2 replays a cached prepaint
        // without re-recording `debug_selector` bounds otherwise.
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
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
                panel.set_on_change(move |vars, _, _, _, _| captured.borrow_mut().push(vars));
            });
        });
        changes
    }

    type Emitted = (BTreeMap<String, String>, BTreeSet<String>, ChangeCause);

    fn state_recorder(
        panel: &Entity<EnvironmentPanel>,
        cx: &mut gpui::VisualTestContext,
    ) -> Rc<RefCell<Vec<Emitted>>> {
        let changes = Rc::new(RefCell::new(Vec::new()));
        let captured = changes.clone();
        cx.update(|_, app| {
            panel.update(app, |panel, _| {
                panel.set_on_change(move |vars, private, cause, _, _| {
                    captured.borrow_mut().push((vars, private, cause));
                });
            });
        });
        changes
    }

    fn one_row(panel: &Entity<EnvironmentPanel>, cx: &mut gpui::VisualTestContext) -> u64 {
        let vars = BTreeMap::from([("host".to_owned(), "example.com".to_owned())]);
        let id = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, &BTreeSet::new(), cx);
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
                panel.load(&vars, &BTreeSet::new(), cx);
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
        // The appended row has no key yet, so the collected map is the one the
        // table already held; every edit emits the whole map.
        assert_eq!(
            changes.borrow().last().cloned(),
            Some(BTreeMap::from([(
                "host".to_owned(),
                "example.com".to_owned()
            )]))
        );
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
                panel.load(&vars, &BTreeSet::new(), cx);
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
                panel.load(&vars, &BTreeSet::new(), cx);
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
                panel.load(&vars, &BTreeSet::new(), cx);
                (panel.rows()[0].id, panel.rows()[1].id)
            })
        });
        redraw(cx);

        // The menu hangs below the row it was opened from, so the press that
        // retargets has to come from the row above it; a press on the row
        // below lands on the open menu, which deliberately ignores it.
        open_row_menu(cx, beta);
        assert_eq!(
            cx.update(|_, app| panel.read(app).menu_target()),
            Some(beta)
        );

        let row = cx
            .debug_bounds(leaked(format!("environment-variable-row-{alpha}")))
            .expect("the other row paints");
        right_press_at(cx, point(row.left() + px(1.), row.center().y));

        cx.update(|_, app| {
            let panel = panel.read(app);
            assert_eq!(panel.menu_target(), Some(alpha), "the menu retargets");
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
                panel.load(&vars, &BTreeSet::new(), cx);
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
                panel.set_on_change(move |vars, _, _, _, _| {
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
                panel.set_on_change(move |_, _, _, _, _| captured.set(captured.get() + 1));
            });
        });

        let vars = BTreeMap::from([
            ("zeta".to_owned(), "z".to_owned()),
            ("alpha".to_owned(), "a".to_owned()),
        ]);
        cx.update(|_, app| {
            panel.update(app, |panel, cx| panel.load(&vars, &BTreeSet::new(), cx));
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

    #[gpui::test]
    async fn the_privacy_marker_flips_a_row_without_joining_the_tab_order(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, cx) = panel_view(cx);
        let id = one_row(&panel, cx);
        let changes = state_recorder(&panel, cx);
        assert_eq!(
            cx.update(|_, app| panel.read(app).focus_handles(app).len()),
            2,
            "the marker is a row action, not a third tab stop"
        );

        click(cx, leaked(format!("environment-variable-privacy-{id}")));

        cx.update(|_, app| {
            let panel = panel.read(app);
            assert!(
                panel.rows()[0].private,
                "the row is private after the click"
            );
            assert_eq!(
                panel.private_names(),
                BTreeSet::from(["host".to_owned()]),
                "only the private row is named"
            );
            assert_eq!(
                panel.focus_handles(app).len(),
                1,
                "a masked value draws no field, and the marker adds none"
            );
        });
        assert_eq!(changes.borrow().len(), 1);
        let (vars, private, cause) = changes.borrow().last().cloned().expect("one change");
        assert_eq!(
            vars,
            BTreeMap::from([("host".to_owned(), "example.com".to_owned())])
        );
        assert_eq!(private, BTreeSet::from(["host".to_owned()]));
        assert_eq!(cause, ChangeCause::Privacy);

        click(cx, leaked(format!("environment-variable-privacy-{id}")));

        cx.update(|_, app| {
            let panel = panel.read(app);
            assert!(!panel.rows()[0].private, "the second click shares it again");
            assert!(panel.private_names().is_empty());
            assert_eq!(
                panel.focus_handles(app).len(),
                2,
                "a shared row exposes its value field again"
            );
        });
        let (_, private, cause) = changes.borrow().last().cloned().expect("one change");
        assert!(private.is_empty());
        assert_eq!(cause, ChangeCause::Privacy);
    }

    #[gpui::test]
    async fn a_new_row_is_shared_and_an_unset_private_name_keeps_its_row(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([("host".to_owned(), "example.com".to_owned())]);
        let private = BTreeSet::from(["TOKEN".to_owned()]);
        cx.update(|_, app| {
            panel.update(app, |panel, cx| panel.load(&vars, &private, cx));
        });
        redraw(cx);
        cx.update(|_, app| {
            let panel = panel.read(app);
            let keys: Vec<_> = panel
                .rows()
                .iter()
                .map(|row| row.key.read(app).content().to_owned())
                .collect();
            assert_eq!(keys, ["TOKEN", "host"], "the unset name keeps its row");
            assert!(
                panel.rows()[0].unset,
                "a private name with no local value is unset"
            );
            assert_eq!(
                panel.rows()[0].value.read(app).content(),
                "",
                "an unset name has no value"
            );
            assert_eq!(
                panel.variables(),
                vars,
                "an unset name contributes no empty value"
            );
            assert_eq!(panel.private_names(), private);
        });

        let id = cx.update(|window, app| panel.update(app, |panel, cx| panel.add_row(window, cx)));
        cx.update(|_, app| {
            let panel = panel.read(app);
            let added = panel.rows().iter().find(|row| row.id == id).expect("row");
            assert!(!added.private, "a new variable starts shared");
        });

        // Typing a value into the unset row sets it without sharing it.
        let value = cx.update(|_, app| {
            let panel = panel.read(app);
            panel.rows()[0].value.clone()
        });
        cx.update(|window, app| {
            value.update(app, |input, cx| input.set_content("s3cret", window, cx));
        });
        cx.update(|_, app| {
            let panel = panel.read(app);
            assert_eq!(
                panel.variables().get("TOKEN").map(String::as_str),
                Some("s3cret")
            );
            assert!(!panel.rows()[0].unset);
            assert!(panel.rows()[0].private);
        });
    }

    #[gpui::test]
    async fn a_private_value_is_masked_until_show_reveals_it(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([("TOKEN".to_owned(), "s3cret".to_owned())]);
        let private = BTreeSet::from(["TOKEN".to_owned()]);
        let id = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, &private, cx);
                panel.rows()[0].id
            })
        });
        redraw(cx);

        let mask = leaked(format!("environment-variable-mask-{id}"));
        let reveal = leaked(format!("environment-variable-reveal-{id}"));
        assert!(
            cx.debug_bounds(mask).is_some(),
            "a private value paints bullets"
        );
        cx.update(|window, app| {
            let panel = panel.read(app);
            assert_eq!(panel.revealed(), None);
            assert_eq!(
                panel.focus_handles(app).len(),
                1,
                "a masked value is not a Tab stop"
            );
            assert!(!panel.rows()[0].value.read(app).is_focused(window));
        });

        click(cx, reveal);

        // gpui 0.2.2 never clears a debug selector once it has been painted,
        // so the swap is asserted through the panel's state, not the bounds.
        cx.update(|window, app| {
            let panel = panel.read(app);
            assert_eq!(panel.revealed(), Some(id));
            assert_eq!(
                panel.focus_handles(app).len(),
                2,
                "a revealed value is editable"
            );
            let row = &panel.rows()[0];
            assert_eq!(row.value.read(app).content(), "s3cret");
            assert!(
                row.value.read(app).is_focused(window),
                "the revealed value takes the caret"
            );
        });

        click(cx, reveal);

        cx.update(|window, app| {
            let panel = panel.read(app);
            assert_eq!(
                panel.revealed(),
                None,
                "Hide swaps the field back to bullets"
            );
            assert!(panel.rows()[0].key.read(app).is_focused(window));
        });
    }

    #[gpui::test]
    async fn one_private_value_is_revealed_at_a_time_and_switching_rows_masks_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([
            ("AY".to_owned(), "a".to_owned()),
            ("BEE".to_owned(), "b".to_owned()),
        ]);
        let private = BTreeSet::from(["AY".to_owned(), "BEE".to_owned()]);
        let (first, second) = cx.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.load(&vars, &private, cx);
                (panel.rows()[0].id, panel.rows()[1].id)
            })
        });
        redraw(cx);

        click(cx, leaked(format!("environment-variable-reveal-{first}")));
        assert_eq!(cx.update(|_, app| panel.read(app).revealed()), Some(first));

        click(cx, leaked(format!("environment-variable-reveal-{second}")));
        cx.update(|_, app| {
            let panel = panel.read(app);
            assert_eq!(
                panel.revealed(),
                Some(second),
                "only one row is revealed at a time"
            );
            assert_eq!(
                panel.focus_handles(app).len(),
                3,
                "two key fields and the revealed value"
            );
        });
        assert!(
            cx.debug_bounds(leaked(format!("environment-variable-mask-{first}")))
                .is_some(),
            "revealing another row masks the first"
        );

        // Picking the first row's chrome also masks the reveal.
        let row = cx
            .debug_bounds(leaked(format!("environment-variable-row-{first}")))
            .expect("the row paints");
        let position = point(row.left() + px(1.), row.center().y);
        cx.simulate_mouse_down(position, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Left, gpui::Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(cx.update(|_, app| panel.read(app).revealed()), None);

        // Reloading a scope masks it again.
        click(cx, leaked(format!("environment-variable-reveal-{second}")));
        assert_eq!(cx.update(|_, app| panel.read(app).revealed()), Some(second));
        cx.update(|_, app| {
            panel.update(app, |panel, cx| panel.load(&vars, &private, cx));
        });
        assert_eq!(
            cx.update(|_, app| panel.read(app).revealed()),
            None,
            "a reload masks the value"
        );
    }

    #[gpui::test]
    async fn copying_a_masked_row_copies_only_the_key(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = panel_view(cx);
        let vars = BTreeMap::from([("TOKEN".to_owned(), "s3cret".to_owned())]);
        let private = BTreeSet::from(["TOKEN".to_owned()]);
        cx.update(|_, app| {
            panel.update(app, |panel, cx| panel.load(&vars, &private, cx));
        });
        redraw(cx);

        // The masked row draws no value field, so the only text on the row a
        // copy action can reach is the key.
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("sentinel".to_owned()));
        cx.update(|window, app| {
            let panel = panel.read(app);
            let key = panel.rows()[0].key.read(app).focus_handle().clone();
            window.focus(&key);
        });
        cx.dispatch_action(crate::views::text_input::Copy);
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some("TOKEN"),
            "copying a masked row yields only its key"
        );
    }
}
