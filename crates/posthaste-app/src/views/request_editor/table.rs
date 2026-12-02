//! The Params and Headers tabs: the editable key/value tables, their
//! generated read-only rows, and the row actions.

use gpui::MouseDownEvent;

use super::*;
use crate::views::context_menu::{self, ContextMenuEntry, ContextMenuItem};

/// One table tab, read from the editor once per render.
pub(super) struct TableView<'a> {
    pub(super) kind: RowKind,
    pub(super) rows: &'a [Row],
    /// The request's method/protocol hue, shared by the row controls.
    pub(super) accent: Rgba,
    /// The read-only headers the client adds; only the Headers tab has any.
    pub(super) generated: &'a [GeneratedHeader],
    /// A multipart import failure shown under the table.
    pub(super) file_notice: Option<&'a str>,
    /// The workspace generation this view was built from.
    #[allow(dead_code)]
    pub(super) generation: u64,
}

impl<'a> TableView<'a> {
    pub(super) fn build(editor: &'a RequestEditor, kind: RowKind, generation: u64) -> Self {
        Self {
            kind,
            rows: editor.rows(kind),
            accent: theme::protocol_accent(editor.protocol, editor.method),
            generated: if kind == RowKind::Header {
                editor.generated_headers()
            } else {
                &[]
            },
            file_notice: if kind == RowKind::Multipart {
                editor.file_notice.as_deref()
            } else {
                None
            },
            generation,
        }
    }
}

/// One semantic item in a key/value table's context menu, before labels and
/// callbacks.
///
/// [`RequestEditor::table_menu_actions`] is the single statement of what the
/// menu offers for a target: the opener sizes the panel from it, and painting
/// turns it into [`ContextMenuEntry`] values whose callbacks capture the
/// editor. The list therefore never disagrees with the painted panel about how
/// many rows or separators it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TableMenuAction {
    Duplicate,
    InsertBelow,
    /// Enables the row when `enable` is set, disables it otherwise.
    ToggleEnabled {
        enable: bool,
    },
    Separator,
    Delete,
    /// Adds a blank part to the table; `file` asks for a Multipart file part
    /// instead of a text one.
    Add {
        file: bool,
    },
}

impl TableMenuAction {
    /// The catalogue key for this action's label. `kind` only distinguishes
    /// the add actions, because each table names its parts.
    fn label(self, kind: RowKind) -> Key {
        match self {
            Self::Duplicate => Key::EditorDuplicateRow,
            Self::InsertBelow => Key::EditorInsertRowBelow,
            Self::ToggleEnabled { enable: true } => Key::EditorEnableRow,
            Self::ToggleEnabled { enable: false } => Key::EditorDisableRow,
            Self::Separator => unreachable!("a separator has no label"),
            Self::Delete => Key::EditorDeleteRow,
            Self::Add { file: false } => match kind {
                RowKind::Header => Key::EditorAddHeaderItem,
                RowKind::Query => Key::EditorAddParameterItem,
                RowKind::Form => Key::EditorAddRow,
                RowKind::Multipart => Key::EditorAddFieldItem,
            },
            Self::Add { file: true } => Key::EditorAddFileItem,
        }
    }

    /// The debug selector for this action's painted row.
    fn id(self, kind: RowKind) -> &'static str {
        match self {
            Self::Duplicate => "table-menu-duplicate",
            Self::InsertBelow => "table-menu-insert",
            Self::ToggleEnabled { enable: true } => "table-menu-enable",
            Self::ToggleEnabled { enable: false } => "table-menu-disable",
            Self::Separator => unreachable!("a separator has no id"),
            Self::Delete => "table-menu-delete",
            Self::Add { file: false } => match kind {
                RowKind::Header => "table-menu-add-header",
                RowKind::Query => "table-menu-add-parameter",
                RowKind::Form => "table-menu-add-row",
                RowKind::Multipart => "table-menu-add-field",
            },
            Self::Add { file: true } => "table-menu-add-file",
        }
    }
}

impl RequestEditor {
    /// What the table menu offers for `target`, in order.
    ///
    /// A row target lists Duplicate Row, Insert Row Below, Enable Row or
    /// Disable Row (named for the state the click will enter), a separator,
    /// and Delete Row. A blank target lists the add actions the table's own
    /// add button offers: one for Headers, Params, and Form, and Add Field
    /// plus Add File for Multipart. A row id that no longer exists offers
    /// nothing, so a stale target has no action to run.
    pub(super) fn table_menu_actions(&self, target: TableMenuTarget) -> Vec<TableMenuAction> {
        match target {
            TableMenuTarget::Row { kind, id } => self
                .rows(kind)
                .iter()
                .find(|row| row.id == id)
                .map(|row| {
                    vec![
                        TableMenuAction::Duplicate,
                        TableMenuAction::InsertBelow,
                        TableMenuAction::ToggleEnabled {
                            enable: !row.enabled,
                        },
                        TableMenuAction::Separator,
                        TableMenuAction::Delete,
                    ]
                })
                .unwrap_or_default(),
            TableMenuTarget::Blank { kind } => {
                let mut actions = vec![TableMenuAction::Add { file: false }];
                if kind == RowKind::Multipart {
                    actions.push(TableMenuAction::Add { file: true });
                }
                actions
            }
        }
    }

    /// Opens the blank-surface menu for `kind` at `pointer`, clamped so the
    /// whole panel stays inside the window.
    pub(super) fn open_blank_table_menu(
        &mut self,
        kind: RowKind,
        pointer: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = TableMenuTarget::Blank { kind };
        let menu = self.table_menu_size(target);
        let position = context_menu::clamped_position(pointer, menu, window.viewport_size());
        self.open_table_menu(target, position, window, cx);
    }

    /// The panel's exact size for `target`, computed from the same action list
    /// the panel paints. A label never affects the size, so this needs no
    /// callbacks and no first frame to measure.
    pub(super) fn table_menu_size(&self, target: TableMenuTarget) -> gpui::Size<Pixels> {
        let kind = target.kind();
        let entries: Vec<ContextMenuEntry> = self
            .table_menu_actions(target)
            .into_iter()
            .map(|action| match action {
                TableMenuAction::Separator => ContextMenuEntry::Separator,
                action => ContextMenuItem::new(
                    action.id(kind),
                    i18n::t(action.label(kind)),
                    true,
                    |_, _| {},
                )
                .into(),
            })
            .collect();
        context_menu::size(&entries)
    }

    /// Runs one table-menu action for `target`, after the menu has closed.
    ///
    /// Duplicate and Insert delegate to [`Self::duplicate_row`] and
    /// [`Self::insert_row_below`], which focus the new row's key cell. Enable
    /// and Disable call [`Self::toggle_row`] and return the caret to the row
    /// being toggled. Delete calls [`Self::remove_row`] and moves focus to the
    /// row that took its place: the next one, the previous one when it was
    /// last, or the URL field when the table is now empty. A target row whose
    /// id no longer exists changes nothing.
    fn apply_table_menu_action(
        &mut self,
        target: TableMenuTarget,
        action: TableMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (target, action) {
            (TableMenuTarget::Row { kind, id }, TableMenuAction::Duplicate) => {
                self.duplicate_row(kind, id, window, cx);
            }
            (TableMenuTarget::Row { kind, id }, TableMenuAction::InsertBelow) => {
                self.insert_row_below(kind, id, window, cx);
            }
            (TableMenuTarget::Row { kind, id }, TableMenuAction::ToggleEnabled { .. }) => {
                let Some(row) = self.rows(kind).iter().find(|row| row.id == id) else {
                    return;
                };
                let key_focus = row.key.read(cx).focus_handle().clone();
                self.toggle_row(kind, id, window, cx);
                window.focus(&key_focus);
            }
            (TableMenuTarget::Row { kind, id }, TableMenuAction::Delete) => {
                let Some(index) = self.rows(kind).iter().position(|row| row.id == id) else {
                    return;
                };
                self.remove_row(kind, id, window, cx);
                let rows = self.rows(kind);
                let focus = if rows.is_empty() {
                    self.url_input.read(cx).focus_handle().clone()
                } else {
                    // The next row slid into `index`; a deleted last row leaves
                    // `index` past the end, so the previous one takes the
                    // caret instead.
                    rows[index.min(rows.len() - 1)]
                        .key
                        .read(cx)
                        .focus_handle()
                        .clone()
                };
                window.focus(&focus);
            }
            (TableMenuTarget::Blank { kind }, TableMenuAction::Add { file }) => {
                if kind == RowKind::Multipart {
                    self.add_multipart_row(file, window, cx);
                } else {
                    self.add_row(kind, window, cx);
                }
            }
            _ => {}
        }
    }

    /// Returns the caret to where the menu was opened from after `Escape`:
    /// the target row's key cell, or the URL field for a blank-surface menu.
    /// A row that no longer exists leaves focus where it is.
    fn focus_table_menu_target(&self, target: TableMenuTarget, window: &mut Window, cx: &App) {
        let focus = match target {
            TableMenuTarget::Row { kind, id } => self
                .rows(kind)
                .iter()
                .find(|row| row.id == id)
                .map(|row| row.key.read(cx).focus_handle().clone()),
            TableMenuTarget::Blank { .. } => Some(self.url_input.read(cx).focus_handle().clone()),
        };
        if let Some(focus) = focus {
            window.focus(&focus);
        }
    }
}

impl RequestEditor {
    fn render_row(
        &self,
        view: &TableView<'_>,
        row: &Row,
        editor: &Entity<RequestEditor>,
        window: &Window,
        cx: &App,
    ) -> impl IntoElement {
        let kind = view.kind;
        let prefix = kind.selector_prefix();
        let row_id = row.id;
        let toggle_editor = editor.clone();
        let remove_editor = editor.clone();
        let menu_editor = editor.clone();
        let accent = view.accent;
        let roles = theme::accent_roles(accent);
        let toggle_mark = if row.enabled { "✓" } else { "○" };
        // The glyph carries the method hue; the control itself stays quiet so
        // a table of enabled rows does not repeat the Send fill.
        let toggle_color = if row.enabled {
            accent
        } else {
            theme::text::tertiary()
        };
        let key_focused = row.key.read(cx).is_focused(window);
        let value_focused = row.value.read(cx).is_focused(window);
        // Multipart rows carry their part kind in a fixed slot, and a file row
        // offers its own picker in a second fixed slot. Text rows reserve the
        // picker slot empty so every cell below the header keeps one line.
        let kind_badge = (kind == RowKind::Multipart).then(|| {
            let is_file = row.file;
            div()
                .debug_selector(move || format!("multipart-kind-{row_id}"))
                .flex_none()
                .w(px(40.))
                .text_role(type_role::MICRO)
                .text_color(if is_file {
                    theme::text::secondary()
                } else {
                    theme::text::tertiary()
                })
                .child(i18n::t(if is_file {
                    Key::BodyFile
                } else {
                    Key::BodyText
                }))
        });
        let choose_editor = editor.clone();
        let choose_slot: Option<gpui::AnyElement> = (kind == RowKind::Multipart).then(|| {
            if row.file {
                let selector = format!("choose-{prefix}-{row_id}");
                div()
                    .w(px(72.))
                    .flex_none()
                    .child(
                        super::ui::ghost_button_with(
                            SharedString::from(selector.clone()),
                            i18n::t(Key::EditorChooseFile),
                            roles,
                        )
                        .debug_selector(move || selector.clone())
                        .h(px(24.))
                        .px(space::S6)
                        .text_role(type_role::MICRO)
                        .on_click(move |_, window, cx| {
                            choose_editor.update(cx, |editor, cx| {
                                editor.choose_row_file(row_id, window, cx);
                            });
                        }),
                    )
                    .into_any_element()
            } else {
                div().w(px(72.)).flex_none().into_any_element()
            }
        });

        div()
            .id((prefix, row_id))
            .debug_selector(move || format!("request-{prefix}-row-{row_id}"))
            .flex()
            .items_center()
            .gap(space::S6)
            .h(layout::CONTROL)
            .px(space::S4)
            .hover(move |style| style.bg(roles.hover_wash()))
            // The row's own chrome opens the row menu. A key or value cell
            // claims the right press first and stops it, so editing a field
            // still opens the text menu instead.
            .on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    if window.default_prevented() {
                        return;
                    }
                    cx.stop_propagation();
                    let target = TableMenuTarget::Row { kind, id: row_id };
                    menu_editor.update(cx, |editor, cx| {
                        let menu = editor.table_menu_size(target);
                        let position = context_menu::clamped_position(
                            event.position,
                            menu,
                            window.viewport_size(),
                        );
                        editor.open_table_menu(target, position, window, cx);
                    });
                },
            )
            .child(
                div()
                    .id(("toggle", row_id))
                    .debug_selector(move || format!("toggle-{prefix}-{row_id}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(20.))
                    .h(px(20.))
                    .flex_none()
                    .rounded(radius::ROW)
                    .cursor_pointer()
                    .bg(theme::interaction::transparent())
                    .text_role(type_role::MICRO)
                    .text_color(toggle_color)
                    .hover(move |style| style.bg(roles.hover_wash()))
                    .active(move |style| style.bg(roles.pressed_wash()))
                    .child(toggle_mark)
                    .on_click(move |_, window, cx| {
                        toggle_editor.update(cx, |editor, cx| {
                            editor.toggle_row(kind, row_id, window, cx);
                        });
                    }),
            )
            .children(kind_badge)
            .child(field_cell(
                format!("cell-{prefix}-{row_id}-key"),
                &row.key,
                accent,
                key_focused,
            ))
            .child(field_cell(
                format!("cell-{prefix}-{row_id}-value"),
                &row.value,
                accent,
                value_focused,
            ))
            .children(choose_slot)
            .child(
                div()
                    .id(("remove", row_id))
                    .debug_selector(move || format!("remove-{prefix}-{row_id}"))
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
                        remove_editor.update(cx, |editor, cx| {
                            editor.remove_row(kind, row_id, window, cx);
                        });
                    }),
            )
    }
}

/// One table cell. At rest the card's raised surface shows through; the
/// focused cell steps down to the input tone and draws a 1 px method outline as
/// a shadow, so the text does not shift when focus arrives.
fn field_cell(
    selector: String,
    input: &Entity<TextInput>,
    accent: Rgba,
    focused: bool,
) -> gpui::Div {
    let cell = div()
        .debug_selector(move || selector.clone())
        .flex()
        .items_center()
        .flex_1()
        .min_w(px(0.))
        .rounded(radius::ROW);

    if focused {
        cell.bg(theme::surface::input())
            .shadow(vec![gpui::BoxShadow {
                color: accent.into(),
                offset: gpui::point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(1.),
            }])
    } else {
        cell
    }
    .child(input.clone())
}

impl RequestEditor {
    fn add_row_button(&self, editor: &Entity<RequestEditor>, kind: RowKind) -> gpui::AnyElement {
        let roles = theme::accent_roles(theme::protocol_accent(self.protocol, self.method));
        // A multipart body holds two kinds of part, so it offers one action
        // for each instead of making the user turn a row's kind afterwards.
        if kind == RowKind::Multipart {
            let field_editor = editor.clone();
            let file_editor = editor.clone();
            let field_selector = format!("add-{}", kind.selector_prefix());
            return div()
                .flex()
                .gap(space::S8)
                .child(
                    super::ui::quiet_button_with(
                        SharedString::from(field_selector.clone()),
                        i18n::t(Key::EditorAddField),
                        roles,
                    )
                    .debug_selector(move || field_selector.clone())
                    .h(px(24.))
                    .px(space::S8)
                    .text_role(type_role::MICRO)
                    .on_click(move |_, window, cx| {
                        field_editor.update(cx, |editor, cx| {
                            editor.add_multipart_row(false, window, cx);
                        });
                    }),
                )
                .child(
                    super::ui::quiet_button_with(
                        "add-multipart-file",
                        i18n::t(Key::EditorAddFile),
                        roles,
                    )
                    .debug_selector(|| "add-multipart-file".to_owned())
                    .h(px(24.))
                    .px(space::S8)
                    .text_role(type_role::MICRO)
                    .on_click(move |_, window, cx| {
                        file_editor.update(cx, |editor, cx| {
                            editor.add_multipart_row(true, window, cx);
                        });
                    }),
                )
                .into_any_element();
        }

        let editor = editor.clone();
        let label = match kind {
            RowKind::Header => Key::EditorAddHeader,
            RowKind::Query => Key::EditorAddParameter,
            RowKind::Form => Key::EditorAddField,
            RowKind::Multipart => unreachable!("multipart handled above"),
        };
        let selector = format!("add-{}", kind.selector_prefix());
        // Wrapped in a row so the quiet button hugs its label instead of
        // stretching across the table column.
        div()
            .flex()
            .child(
                super::ui::quiet_button_with(
                    SharedString::from(selector.clone()),
                    i18n::t(label),
                    roles,
                )
                .debug_selector(move || selector.clone())
                .h(px(24.))
                .px(space::S8)
                .text_role(type_role::MICRO)
                .on_click(move |_, window, cx| {
                    editor.update(cx, |editor, cx| {
                        editor.add_row(kind, window, cx);
                    });
                }),
            )
            .into_any_element()
    }

    /// The query, header, or form table shown by one tab: one frame-less card
    /// holding the column header and the rows, then the ghost add action.
    pub(super) fn render_table(
        &self,
        view: &TableView<'_>,
        editor: &Entity<RequestEditor>,
        window: &Window,
        cx: &App,
    ) -> gpui::AnyElement {
        let kind = view.kind;
        let rows: Vec<_> = view
            .rows
            .iter()
            .map(|row| self.render_row(view, row, editor, window, cx))
            .collect();
        let selector = match kind {
            RowKind::Header => "request-headers",
            RowKind::Query => "request-query",
            RowKind::Form | RowKind::Multipart => "request-body",
        };
        // Only editable rows draw the card. With no rows there is nothing for
        // the column labels to head and nothing to say, so the table leaves
        // the add action alone instead of showing an empty card.
        let has_rows = !rows.is_empty();
        let generated = (!view.generated.is_empty()).then_some(view.generated);
        let card = has_rows.then(|| {
            div()
                .debug_selector(move || format!("{selector}-card"))
                .flex()
                .flex_col()
                .w_full()
                .bg(theme::surface::raised())
                .rounded(radius::CONTROL)
                // Clips the first and last hover washes to the card's corners,
                // so the card needs no border or interior hairlines.
                .overflow_hidden()
                .child(table_header(kind))
                .child(div().flex().flex_col().children(rows))
        });

        div()
            .debug_selector(move || selector.to_owned())
            .flex()
            .flex_col()
            .gap(space::S8)
            .children(generated.and_then(|headers| self.generated_headers_section(headers)))
            .children(card)
            .child(self.add_row_button(editor, kind))
            .children(view.file_notice.map(|notice| {
                div()
                    .debug_selector(|| "multipart-file-notice".to_owned())
                    .text_role(type_role::META)
                    .text_color(theme::text::tertiary())
                    .child(notice.to_owned())
            }))
            .into_any_element()
    }

    /// The generated header rows the Headers tab shows.
    ///
    /// The upload file's length comes from the cached facts, so painting the
    /// tab checks no file; a path the facts do not describe supplies no length
    /// rather than a fresh metadata call.
    fn generated_headers(&self) -> &[GeneratedHeader] {
        &self.generated
    }

    /// The open table menu, painted at its stored position above the tab
    /// scroller's clip.
    ///
    /// The panel is deferred at the shared menu priority, so a row at the
    /// bottom of a long table still paints its whole menu. It takes the menu's
    /// focus so `Escape` closes it, and a right press on it is inert.
    pub(super) fn render_table_menu(
        &self,
        editor: WeakEntity<RequestEditor>,
    ) -> Option<gpui::AnyElement> {
        let state = self.table_menu?;
        let target = state.target;
        let kind = target.kind();
        let entries: Vec<ContextMenuEntry> = self
            .table_menu_actions(target)
            .into_iter()
            .map(|action| match action {
                TableMenuAction::Separator => ContextMenuEntry::Separator,
                _ => {
                    let run_editor = editor.clone();
                    let item = ContextMenuItem::new(
                        action.id(kind),
                        i18n::t(action.label(kind)),
                        true,
                        move |window, cx| {
                            let Some(editor) = run_editor.upgrade() else {
                                return;
                            };
                            editor.update(cx, |editor, cx| {
                                // The menu is gone from the screen before the
                                // edit lands, so the action cannot act on a
                                // panel that has already retargeted.
                                editor.close_table_menu(cx);
                                editor.apply_table_menu_action(target, action, window, cx);
                            });
                        },
                    );
                    if action == TableMenuAction::Delete {
                        item.destructive().into()
                    } else {
                        item.into()
                    }
                }
            })
            .collect();
        let dismiss_editor = editor.clone();
        let panel = context_menu::panel(&entries, move |_, cx| {
            if let Some(editor) = dismiss_editor.upgrade() {
                editor.update(cx, |editor, cx| editor.close_table_menu(cx));
            }
        });
        let escape_editor = editor;
        let wrapper = div()
            .key_context("TableMenu")
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if let Some(editor) = escape_editor.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.close_table_menu(cx);
                            editor.focus_table_menu_target(target, window, cx);
                        });
                    }
                }
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .track_focus(&self.table_menu_focus)
            .child(panel);
        Some(context_menu::overlay(
            state.position,
            wrapper.into_any_element(),
        ))
    }
}

impl RequestEditor {
    /// The headers the client adds on its own, shown above the editable rows.
    /// They are read-only and never stored in the request; a user row with the
    /// same name replaces one.
    fn generated_headers_section(&self, headers: &[GeneratedHeader]) -> Option<gpui::AnyElement> {
        if headers.is_empty() {
            return None;
        }

        let rows = headers.iter().enumerate().map(|(index, header)| {
            let row_selector = format!("generated-header-row-{index}");
            let name_selector = format!("generated-header-name-{index}");
            let value_selector = format!("generated-header-value-{index}");
            div()
                .id(("generated-header", index))
                .debug_selector(move || row_selector.clone())
                .flex()
                .items_center()
                .gap(space::S6)
                .h(layout::CONTROL)
                .px(space::S4)
                // The empty leading slot keeps the two columns over the
                // editable table's cells.
                .child(div().w(px(20.)).flex_none())
                .child(
                    div()
                        .debug_selector(move || name_selector.clone())
                        .flex_1()
                        .min_w(px(0.))
                        .pl(layout::COLUMN_INSET)
                        .line_clamp(1)
                        .text_ellipsis()
                        .overflow_hidden()
                        .text_role(type_role::CODE_COMPACT)
                        .text_color(theme::text::secondary())
                        .child(header.name.clone()),
                )
                .child(
                    div()
                        .debug_selector(move || value_selector.clone())
                        .flex_1()
                        .min_w(px(0.))
                        .pl(layout::COLUMN_INSET)
                        .line_clamp(1)
                        .text_ellipsis()
                        .overflow_hidden()
                        .text_role(type_role::CODE_COMPACT)
                        .text_color(theme::text::tertiary())
                        .child(header.value.clone()),
                )
                .child(auto_header_tag())
        });

        Some(
            div()
                .debug_selector(|| "generated-headers".to_owned())
                .flex()
                .flex_col()
                .gap(space::S6)
                .child(
                    div()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .child(i18n::t(Key::EditorGeneratedHeaders)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .bg(theme::surface::raised())
                        .rounded(radius::CONTROL)
                        .overflow_hidden()
                        .children(rows),
                )
                .into_any_element(),
        )
    }
}

fn table_header(kind: RowKind) -> gpui::Div {
    let (key_label, value_label) = kind.placeholder();
    let prefix = kind.selector_prefix();
    let key_selector = format!("table-header-{prefix}-key");
    let value_selector = format!("table-header-{prefix}-value");
    div()
        .flex()
        .items_center()
        .gap(space::S6)
        .h(px(24.))
        .px(space::S4)
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .child(div().w(px(20.)).flex_none())
        // Multipart rows put their part kind and, for file rows, a picker
        // between the control slots; the header reserves the same widths so
        // the two columns stay over the cells.
        .children((kind == RowKind::Multipart).then(|| div().w(px(40.)).flex_none()))
        // The labels carry the same 8 px inset as the flat fields below them,
        // so every label and cell value starts at the same x.
        .child(
            div()
                .debug_selector(move || key_selector.clone())
                .flex_1()
                .min_w(px(0.))
                .pl(layout::COLUMN_INSET)
                .child(i18n::t(key_label)),
        )
        .child(
            div()
                .debug_selector(move || value_selector.clone())
                .flex_1()
                .min_w(px(0.))
                .pl(layout::COLUMN_INSET)
                .child(i18n::t(value_label)),
        )
        .children((kind == RowKind::Multipart).then(|| div().w(px(72.)).flex_none()))
        .child(div().w(px(20.)).flex_none())
}

/// Marks a generated header row as read-only.
fn auto_header_tag() -> gpui::Div {
    div()
        .flex_none()
        .h(type_role::MICRO.line_height())
        .px(space::S4)
        .flex()
        .items_center()
        .rounded(radius::ROW)
        .bg(theme::surface::raised_hover())
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .child(i18n::t(Key::EditorAutoTag))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::request_editor::tests::{draw, editor_view, paint_twice};

    /// Adds one row of `kind` and reports whether its key cell took focus.
    fn added_row_key_is_focused(
        editor: &Entity<RequestEditor>,
        kind: RowKind,
        cx: &mut gpui::VisualTestContext,
    ) -> bool {
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| editor.add_row(kind, window, cx))
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            editor
                .read(app)
                .row(kind, id)
                .expect("the added row")
                .key
                .read(app)
                .is_focused(window)
        })
    }

    #[gpui::test]
    async fn adding_a_row_puts_the_caret_in_its_key_cell(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);

        assert!(
            added_row_key_is_focused(&editor, RowKind::Query, cx),
            "a new parameter starts in its key cell"
        );

        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Headers, cx))
        });
        assert!(
            added_row_key_is_focused(&editor, RowKind::Header, cx),
            "a new header starts in its key cell"
        );

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Form, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        assert!(
            added_row_key_is_focused(&editor, RowKind::Form, cx),
            "a new form field starts in its key cell"
        );
    }

    #[gpui::test]
    async fn rows_add_edit_toggle_and_remove(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);

        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        let (key, value) = cx.update(|_, app| {
            let editor = editor.read(app);
            let row = editor.row(RowKind::Header, id).expect("row");
            (row.key.clone(), row.value.clone())
        });
        cx.update(|window, app| {
            key.update(app, |input, cx| input.set_content("Accept", window, cx));
            value.update(app, |input, cx| {
                input.set_content("application/json", window, cx)
            });
        });
        cx.update(|_, app| {
            let headers = &editor.read(app).spec().headers;
            assert_eq!(headers.len(), 1);
            assert_eq!(headers[0].key, "Accept");
            assert_eq!(headers[0].value, "application/json");
            assert!(headers[0].enabled);
        });

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_row(RowKind::Header, id, window, cx)
            });
        });
        cx.update(|_, app| assert!(!editor.read(app).spec().headers[0].enabled));

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.remove_row(RowKind::Header, id, window, cx)
            });
        });
        cx.update(|_, app| assert!(editor.read(app).spec().headers.is_empty()));
    }

    #[gpui::test]
    async fn generated_headers_follow_the_upload_body(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let source = dir.path().join("report.pdf");
        std::fs::write(&source, b"%PDF-1.7").expect("write the picked file");
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_workspace(Some(WorkspaceStore::at(dir.path())), cx);
                editor.url = "http://127.0.0.1:8765/upload".to_owned();
                editor.import_upload(&source, window, cx);
                editor.set_tab(RequestTab::Headers, cx);
            });
        });
        let headers = cx.update(|_, app| editor.read(app).generated_headers().to_vec());
        assert!(
            headers
                .iter()
                .any(|header| header.name == "Content-Type" && header.value == "application/pdf"),
            "a file body shows its inferred type"
        );
        assert!(
            headers
                .iter()
                .any(|header| header.name == "Content-Length" && header.value == "8"),
            "a file body shows its size"
        );
        draw(cx);
        for row in [
            "generated-header-row-0",
            "generated-header-row-1",
            "generated-header-row-2",
            "generated-header-row-3",
            "generated-header-row-4",
        ] {
            assert!(
                cx.debug_bounds(row).is_some(),
                "the file body lists type, length, host, accept, and encoding"
            );
        }
        assert!(cx.debug_bounds("generated-header-row-5").is_none());

        // Multipart keeps the client's boundary even when a row names the
        // content type, and its length is unknown until send.
        let header_id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Multipart, window, cx);
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        let key = cx.update(|_, app| {
            editor
                .read(app)
                .row(RowKind::Header, header_id)
                .expect("header row")
                .key
                .clone()
        });
        cx.update(|window, app| {
            key.update(app, |input, cx| {
                input.set_content("Content-Type", window, cx)
            });
        });
        let headers = cx.update(|_, app| editor.read(app).generated_headers().to_vec());
        let content_type = headers
            .iter()
            .find(|header| header.name == "Content-Type")
            .expect("a multipart content type row");
        assert!(
            content_type.value.contains("boundary"),
            "the boundary is the client's own"
        );
        assert!(
            !headers.iter().any(|header| header.name == "Content-Length"),
            "the multipart length is unknown until send"
        );
        draw(cx);
        assert!(cx.debug_bounds("generated-header-row-2").is_some());
        assert_eq!(
            headers.len(),
            4,
            "a multipart body lists no length row: Content-Type, Host, Accept, Accept-Encoding"
        );
    }

    #[gpui::test]
    async fn table_header_labels_line_up_with_cell_text(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.add_row(RowKind::Header, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear());

        let header = cx
            .debug_bounds("table-header-header-key")
            .expect("the header label should be laid out");
        let cell = cx
            .debug_bounds("cell-header-0-key")
            .expect("the key cell should be laid out");
        // The label pads its text by the column inset; the flat input inside
        // the cell paints the same inset itself, so both boxes start at the
        // column's edge and their text begins COLUMN_INSET further in.
        assert_eq!(
            header.origin.x, cell.origin.x,
            "the header label and the cell share the column slot"
        );
    }

    #[gpui::test]
    async fn the_headers_tab_lists_generated_headers_above_the_editable_rows(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.url = "http://127.0.0.1:8765/items".into();
                editor.body_text = r#"{"ok":true}"#.into();
                editor.body_mode = BodyMode::Json;
                editor.refresh_validation();
                cx.notify();
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear());

        assert!(cx.debug_bounds("generated-headers").is_some());
        for row in [
            "generated-header-row-0",
            "generated-header-row-1",
            "generated-header-row-2",
            "generated-header-row-3",
            "generated-header-row-4",
        ] {
            assert!(
                cx.debug_bounds(row).is_some(),
                "Content-Type, Content-Length, Host, Accept, and Accept-Encoding are listed"
            );
        }
        assert!(
            cx.debug_bounds("generated-header-row-5").is_none(),
            "only the client's own headers are listed"
        );
        assert!(
            cx.debug_bounds("request-headers-card").is_none(),
            "with generated rows and no editable rows there is no editable card"
        );
        assert!(
            cx.debug_bounds("request-headers-empty").is_none(),
            "the tab must not say no headers while generated rows are shown"
        );
        assert!(
            cx.debug_bounds("add-header").is_some(),
            "the add action stays available"
        );
    }

    #[gpui::test]
    async fn empty_tables_leave_only_the_add_action(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| editor.update(app, |editor, cx| editor.set_tab(RequestTab::Params, cx)));
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear());

        for selector in [
            "request-query-card",
            "request-query-empty",
            "table-header-query-key",
        ] {
            assert!(
                cx.debug_bounds(selector).is_none(),
                "an empty query table draws no card; {selector} must be absent"
            );
        }
        assert!(
            cx.debug_bounds("add-query").is_some(),
            "the add action is the only thing left"
        );

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Form, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear());

        for selector in [
            "request-body-card",
            "request-body-empty",
            "table-header-form-key",
        ] {
            assert!(
                cx.debug_bounds(selector).is_none(),
                "an empty form table draws no card; {selector} must be absent"
            );
        }
        assert!(
            cx.debug_bounds("add-form").is_some(),
            "the add action is the only thing left"
        );
    }

    #[gpui::test]
    async fn the_headers_tab_lists_the_auth_credential_as_one_masked_row(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.url = "https://example.com".into();
                editor.auth_kind = AuthKind::Bearer;
                editor.auth_text.token = "secret".into();
                editor.refresh_validation();
                cx.notify();
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear());

        // Host, Accept, Accept-Encoding, then the credential.
        assert!(cx.debug_bounds("generated-header-row-3").is_some());
        assert!(
            cx.debug_bounds("generated-header-row-4").is_none(),
            "one credential row, not one per field"
        );

        // A query API key adds no header row.
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.auth_kind = AuthKind::ApiKey;
                editor.auth_location = ApiKeyLocation::Query;
                editor.auth_text.key = "api_key".into();
                editor.auth_text.value = "secret".into();
                editor.refresh_validation();
                cx.notify();
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear());
        let names = cx.update(|_, app| {
            posthaste_core::http::generated_headers(&editor.read(app).spec(), None)
                .into_iter()
                .map(|header| header.name)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            names,
            ["Host", "Accept", "Accept-Encoding"],
            "a query credential is not a header"
        );
    }

    fn load_spec(
        editor: &Entity<RequestEditor>,
        spec: RequestSpec,
        cx: &mut gpui::VisualTestContext,
    ) {
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.load(&spec, cx));
        });
    }

    fn focus_url(editor: &Entity<RequestEditor>, cx: &mut gpui::VisualTestContext) {
        cx.update(|window, app| {
            window.focus(editor.read(app).url_input().read(app).focus_handle())
        });
    }

    fn url_text(editor: &Entity<RequestEditor>, cx: &mut gpui::VisualTestContext) -> String {
        cx.update(|_, app| editor.read(app).url_input().read(app).content().to_string())
    }

    fn query_spec(base: &str, rows: Vec<KeyValue>) -> RequestSpec {
        let mut spec = RequestSpec::new("query");
        spec.url = base.to_owned();
        spec.query = rows;
        spec
    }

    /// The editor does not paint its own URL field — the pane does — so tests
    /// that type into it paint it beside the Params table.
    struct UrlTableHost {
        editor: Entity<RequestEditor>,
    }

    impl Render for UrlTableHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .child(self.editor.clone())
                .child(self.editor.read(cx).url_input())
        }
    }

    fn url_table_view(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<RequestEditor>, &mut gpui::VisualTestContext) {
        let (host, cx) = cx.add_window_view(|_, cx| {
            let editor = cx.new(RequestEditor::new);
            editor.update(cx, |editor, cx| editor.set_tab(RequestTab::Params, cx));
            UrlTableHost { editor }
        });
        let editor = cx.update(|_, app| host.read(app).editor.clone());
        (editor, cx)
    }

    fn bind_input_keys(cx: &mut gpui::TestAppContext) {
        cx.update(|app| app.bind_keys(crate::views::text_input::key_bindings()));
    }

    #[gpui::test]
    async fn typing_a_query_into_the_url_fills_the_table(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec("https://api.example.com/messages", Vec::new()),
            cx,
        );
        focus_url(&editor, cx);

        cx.simulate_input("?test=1");

        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.spec().url, "https://api.example.com/messages");
            assert_eq!(editor.spec().query, vec![KeyValue::new("test", "1")]);
        });
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/messages?test=1",
            "the field keeps exactly what was typed"
        );
        let keys: Vec<String> = cx.update(|_, app| {
            editor
                .read(app)
                .rows(RowKind::Query)
                .iter()
                .map(|row| row.key_text.clone())
                .collect()
        });
        assert_eq!(keys, vec!["test".to_string()]);
        assert!(
            cx.update(|_, app| editor.read(app).url_error().is_none()),
            "the composed URL is valid, so the field shows no error"
        );
    }

    #[gpui::test]
    async fn duplicate_keys_keep_their_order(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec("https://api.example.com/items", Vec::new()),
            cx,
        );
        focus_url(&editor, cx);

        cx.simulate_input("?tag=a&tag=b");

        assert_eq!(
            cx.update(|_, app| editor.read(app).spec().query.clone()),
            vec![KeyValue::new("tag", "a"), KeyValue::new("tag", "b")]
        );
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?tag=a&tag=b"
        );
    }

    #[gpui::test]
    async fn a_placeholder_stays_verbatim_while_the_url_is_edited(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("term", "{{term}}")],
            ),
            cx,
        );
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?term={{term}}"
        );
        focus_url(&editor, cx);

        cx.simulate_input("&page=2");

        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?term={{term}}&page=2",
            "the placeholder is not encoded"
        );
        assert_eq!(
            cx.update(|_, app| editor.read(app).spec().query.clone()),
            vec![
                KeyValue::new("term", "{{term}}"),
                KeyValue::new("page", "2")
            ]
        );
    }

    #[gpui::test]
    async fn an_empty_key_row_survives_a_url_edit(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("", "draft")],
            ),
            cx,
        );
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items",
            "a row without a key is table-only"
        );
        focus_url(&editor, cx);

        cx.simulate_input("?a=1");

        assert_eq!(
            cx.update(|_, app| editor.read(app).spec().query.clone()),
            vec![KeyValue::new("", "draft"), KeyValue::new("a", "1")],
            "the row the URL cannot express keeps its place"
        );
    }

    #[gpui::test]
    async fn adding_and_naming_a_row_rewrites_the_url(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        load_spec(
            &editor,
            query_spec("https://api.example.com/items", Vec::new()),
            cx,
        );

        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Params, cx);
                editor.add_row(RowKind::Query, window, cx)
            })
        });
        cx.simulate_input("page");
        let value = cx.update(|_, app| {
            editor
                .read(app)
                .row(RowKind::Query, id)
                .expect("the added row")
                .value
                .clone()
        });
        cx.update(|window, app| window.focus(value.read(app).focus_handle()));
        cx.simulate_input("2");

        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?page=2"
        );
    }

    #[gpui::test]
    async fn deleting_from_the_url_removes_its_row(cx: &mut gpui::TestAppContext) {
        bind_input_keys(cx);
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("a", "1"), KeyValue::new("b", "2")],
            ),
            cx,
        );
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1&b=2"
        );
        focus_url(&editor, cx);

        for _ in 0..4 {
            cx.simulate_keystrokes("backspace");
        }

        assert_eq!(
            cx.update(|_, app| editor.read(app).spec().query.clone()),
            vec![KeyValue::new("a", "1")]
        );
    }

    #[gpui::test]
    async fn a_url_edit_keeps_a_disabled_row(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = url_table_view(cx);
        let disabled = KeyValue {
            key: "debug".into(),
            value: "verbose".into(),
            enabled: false,
        };
        load_spec(
            &editor,
            query_spec("https://api.example.com/items", vec![disabled.clone()]),
            cx,
        );
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items",
            "a disabled row is table-only"
        );
        focus_url(&editor, cx);

        cx.simulate_input("?a=1");

        cx.update(|_, app| {
            let query = editor.read(app).spec().query.clone();
            assert_eq!(query.len(), 2);
            // A disabled row is table-only, so the typed row is appended
            // after it and the disabled row keeps both its value and place.
            assert_eq!(query[0], disabled, "the disabled row keeps its place");
            assert_eq!(query[1], KeyValue::new("a", "1"));
        });
    }

    #[gpui::test]
    async fn editing_a_row_rewrites_the_url(cx: &mut gpui::TestAppContext) {
        bind_input_keys(cx);
        let (editor, cx) = editor_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("test", "1")],
            ),
            cx,
        );
        let value = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[0].value.clone());
        cx.update(|window, app| window.focus(value.read(app).focus_handle()));
        // A freshly loaded cell selects all of its text, so typing would replace
        // it. Land the caret after the value first, as a click at the end does.
        cx.simulate_keystrokes("end");

        cx.simulate_input("2");

        assert_eq!(
            cx.update(|_, app| value.read(app).content().to_string()),
            "12",
            "the cell keeps focus while typing"
        );
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?test=12"
        );
        assert_eq!(
            cx.update(|_, app| editor.read(app).spec().url.clone()),
            "https://api.example.com/items"
        );
    }

    #[gpui::test]
    async fn toggling_a_row_updates_the_url_and_restores_its_position(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items",
                vec![
                    KeyValue::new("a", "1"),
                    KeyValue::new("debug", "verbose"),
                    KeyValue::new("b", "2"),
                ],
            ),
            cx,
        );
        let debug_id = cx.update(|_, app| {
            editor
                .read(app)
                .rows(RowKind::Query)
                .iter()
                .find(|row| row.key_text == "debug")
                .map(|row| row.id)
        });
        let debug_id = debug_id.expect("debug row");
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_row(RowKind::Query, debug_id, window, cx)
            })
        });
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1&b=2"
        );

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_row(RowKind::Query, debug_id, window, cx)
            })
        });
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1&debug=verbose&b=2"
        );

        // Removing every row leaves the bare base with no separator behind.
        let ids: Vec<u64> = cx.update(|_, app| {
            editor
                .read(app)
                .rows(RowKind::Query)
                .iter()
                .map(|row| row.id)
                .collect()
        });
        for id in ids {
            cx.update(|window, app| {
                editor.update(app, |editor, cx| {
                    editor.remove_row(RowKind::Query, id, window, cx)
                })
            });
        }
        assert_eq!(url_text(&editor, cx), "https://api.example.com/items");
    }

    #[gpui::test]
    async fn a_fragment_stays_after_the_query(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items#top",
                vec![KeyValue::new("a", "1")],
            ),
            cx,
        );
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1#top"
        );
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.add_row(RowKind::Query, window, cx);
            })
        });
        let id = cx.update(|_, app| {
            editor
                .read(app)
                .rows(RowKind::Query)
                .last()
                .map(|row| row.id)
        });
        let id = id.expect("added row");
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.remove_row(RowKind::Query, id, window, cx)
            })
        });
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1#top"
        );
    }

    #[gpui::test]
    async fn the_focused_url_is_never_rewritten(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("a", "1")],
            ),
            cx,
        );
        focus_url(&editor, cx);
        cx.simulate_input("&b=2");
        let typed = url_text(&editor, cx);

        // A row change re-renders the URL only when the field is not the writer.
        let first = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[0].id);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_row(RowKind::Query, first, window, cx)
            })
        });

        assert_eq!(
            url_text(&editor, cx),
            typed,
            "the focused field is untouched"
        );
    }

    #[gpui::test]
    async fn undo_in_the_url_reverts_the_typing_and_the_row_it_created(
        cx: &mut gpui::TestAppContext,
    ) {
        bind_input_keys(cx);
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec("https://api.example.com/items", Vec::new()),
            cx,
        );
        focus_url(&editor, cx);
        cx.simulate_input("?a=1");
        assert_eq!(url_text(&editor, cx), "https://api.example.com/items?a=1");

        // Leaving the field keeps the field as the writer: identical text is
        // not re-rendered, so the typing history survives the blur.
        let value = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[0].value.clone());
        cx.update(|window, app| window.focus(value.read(app).focus_handle()));
        paint_twice(cx);
        assert_eq!(url_text(&editor, cx), "https://api.example.com/items?a=1");

        focus_url(&editor, cx);
        paint_twice(cx);
        cx.simulate_keystrokes("secondary-z");
        // Undo removes the typed text; the now-empty parsed rows merge away
        // the row it had created.
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items",
            "undo reverts the typing behind the rows"
        );
        assert!(
            cx.update(|_, app| editor.read(app).spec().query.is_empty()),
            "the row the typing created is gone"
        );
    }

    #[gpui::test]
    async fn a_row_edit_keeps_its_caret_while_the_url_rerenders(cx: &mut gpui::TestAppContext) {
        bind_input_keys(cx);
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec("https://api.example.com/items", Vec::new()),
            cx,
        );
        focus_url(&editor, cx);
        cx.simulate_input("?a=1");

        let value = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[0].value.clone());
        cx.update(|window, app| window.focus(value.read(app).focus_handle()));
        paint_twice(cx);
        // Collapse the fresh cell's select-all so the caret sits before the
        // value; a re-render that moved it to the end would type `19` instead.
        cx.simulate_keystrokes("left");
        cx.simulate_input("9");

        assert_eq!(
            cx.update(|_, app| value.read(app).content().to_string()),
            "91",
            "the cell keeps its caret while the URL is rewritten"
        );
        assert_eq!(url_text(&editor, cx), "https://api.example.com/items?a=91");

        cx.simulate_keystrokes("secondary-z");
        assert_eq!(
            cx.update(|_, app| value.read(app).content().to_string()),
            "1",
            "the cell's history survives the re-render"
        );
        assert_eq!(url_text(&editor, cx), "https://api.example.com/items?a=1");
    }

    #[gpui::test]
    async fn an_invalid_base_url_still_reports_its_error(cx: &mut gpui::TestAppContext) {
        bind_input_keys(cx);
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec("https://api.example.com/items", Vec::new()),
            cx,
        );
        focus_url(&editor, cx);

        cx.simulate_input("?a=1");

        assert!(
            cx.update(|_, app| editor.read(app).url_error().is_none()),
            "a valid base with a query is valid"
        );
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("https://");
        assert!(
            cx.update(|_, app| editor.read(app).url_error().is_some()),
            "an invalid base still shows its inline error"
        );
    }

    #[gpui::test]
    async fn a_row_menu_offers_duplicate_insert_toggle_and_delete(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.add_row(RowKind::Header, window, cx)
            })
        });

        let actions = cx.update(|_, app| {
            editor.read(app).table_menu_actions(TableMenuTarget::Row {
                kind: RowKind::Header,
                id,
            })
        });
        assert_eq!(
            actions,
            vec![
                TableMenuAction::Duplicate,
                TableMenuAction::InsertBelow,
                TableMenuAction::ToggleEnabled { enable: false },
                TableMenuAction::Separator,
                TableMenuAction::Delete,
            ],
            "the separator groups Delete Row away from the row edits"
        );
    }

    #[gpui::test]
    async fn the_toggle_names_the_state_the_click_will_enter(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_row(RowKind::Header, id, window, cx)
            });
        });

        let actions = cx.update(|_, app| {
            editor.read(app).table_menu_actions(TableMenuTarget::Row {
                kind: RowKind::Header,
                id,
            })
        });
        assert_eq!(
            actions[2],
            TableMenuAction::ToggleEnabled { enable: true },
            "a disabled row offers Enable Row"
        );
    }

    #[gpui::test]
    async fn a_blank_table_offers_the_add_actions_its_button_offers(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let actions_for = |kind, cx: &mut gpui::VisualTestContext| {
            cx.update(|_, app| {
                editor
                    .read(app)
                    .table_menu_actions(TableMenuTarget::Blank { kind })
            })
        };

        assert_eq!(
            actions_for(RowKind::Header, cx),
            vec![TableMenuAction::Add { file: false }]
        );
        assert_eq!(
            actions_for(RowKind::Query, cx),
            vec![TableMenuAction::Add { file: false }]
        );
        assert_eq!(
            actions_for(RowKind::Form, cx),
            vec![TableMenuAction::Add { file: false }]
        );
        assert_eq!(
            actions_for(RowKind::Multipart, cx),
            vec![
                TableMenuAction::Add { file: false },
                TableMenuAction::Add { file: true },
            ],
            "Multipart offers the same two adds as its two buttons"
        );
    }

    #[gpui::test]
    async fn a_stale_row_target_offers_no_actions(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let actions = cx.update(|_, app| {
            editor.read(app).table_menu_actions(TableMenuTarget::Row {
                kind: RowKind::Header,
                id: 999,
            })
        });
        assert!(
            actions.is_empty(),
            "a row that no longer exists leaves the menu nothing to run"
        );
    }

    #[test]
    fn every_menu_action_names_catalogue_text() {
        let _guard = crate::test_globals::InterfaceGuard::take();
        assert_eq!(
            i18n::t(TableMenuAction::Duplicate.label(RowKind::Header)),
            "Duplicate row"
        );
        assert_eq!(
            i18n::t(TableMenuAction::InsertBelow.label(RowKind::Query)),
            "Insert row below"
        );
        assert_eq!(
            i18n::t(TableMenuAction::ToggleEnabled { enable: true }.label(RowKind::Form)),
            "Enable row"
        );
        assert_eq!(
            i18n::t(TableMenuAction::ToggleEnabled { enable: false }.label(RowKind::Form)),
            "Disable row"
        );
        assert_eq!(
            i18n::t(TableMenuAction::Delete.label(RowKind::Header)),
            "Delete row"
        );
        assert_eq!(
            i18n::t(TableMenuAction::Add { file: false }.label(RowKind::Header)),
            "Add header"
        );
        assert_eq!(
            i18n::t(TableMenuAction::Add { file: false }.label(RowKind::Query)),
            "Add parameter"
        );
        assert_eq!(
            i18n::t(TableMenuAction::Add { file: false }.label(RowKind::Form)),
            "Add row"
        );
        assert_eq!(
            i18n::t(TableMenuAction::Add { file: false }.label(RowKind::Multipart)),
            "Add field"
        );
        assert_eq!(
            i18n::t(TableMenuAction::Add { file: true }.label(RowKind::Multipart)),
            "Add file"
        );
    }

    fn leaked(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    fn right_press(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        right_press_at(cx, bounds.center());
    }

    fn right_press_at(cx: &mut gpui::VisualTestContext, position: Point<Pixels>) {
        cx.simulate_mouse_down(position, MouseButton::Right, gpui::Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Right, gpui::Modifiers::default());
        cx.run_until_parked();
        paint_twice(cx);
    }

    fn close_menu(editor: &Entity<RequestEditor>, cx: &mut gpui::VisualTestContext) {
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.close_table_menu(cx));
        });
    }

    fn menu_target(
        editor: &Entity<RequestEditor>,
        cx: &mut gpui::VisualTestContext,
    ) -> Option<TableMenuTarget> {
        cx.update(|_, app| {
            editor
                .read(app)
                .table_menu_state()
                .map(|state| state.target)
        })
    }

    #[gpui::test]
    async fn row_chrome_and_padding_open_the_row_menu(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        paint_twice(cx);

        for selector in [
            leaked(format!("toggle-header-{id}")),
            leaked(format!("remove-header-{id}")),
        ] {
            close_menu(&editor, cx);
            right_press(cx, selector);
            assert_eq!(
                menu_target(&editor, cx),
                Some(TableMenuTarget::Row {
                    kind: RowKind::Header,
                    id,
                }),
                "a press on {selector} opens the row menu"
            );
        }

        // The row's own padding, left of the toggle.
        close_menu(&editor, cx);
        let row = cx
            .debug_bounds(leaked(format!("request-header-row-{id}")))
            .expect("the row paints");
        right_press_at(cx, point(row.left() + px(1.), row.center().y));
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Row {
                kind: RowKind::Header,
                id,
            }),
            "the row's padding opens the row menu"
        );
    }

    #[gpui::test]
    async fn a_multipart_badge_and_file_slot_open_the_row_menu(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let (text_id, file_id) = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Multipart, window, cx);
                editor.set_tab(RequestTab::Body, cx);
                (
                    editor.add_multipart_row(false, window, cx),
                    editor.add_multipart_row(true, window, cx),
                )
            })
        });
        paint_twice(cx);

        close_menu(&editor, cx);
        right_press(cx, leaked(format!("multipart-kind-{text_id}")));
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Row {
                kind: RowKind::Multipart,
                id: text_id,
            }),
            "the part badge opens the row menu"
        );

        close_menu(&editor, cx);
        right_press(cx, leaked(format!("choose-multipart-{file_id}")));
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Row {
                kind: RowKind::Multipart,
                id: file_id,
            }),
            "the file slot opens the row menu"
        );
    }

    #[gpui::test]
    async fn key_and_value_cells_open_their_editing_menu_not_the_row_menu(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        paint_twice(cx);

        for field in ["key", "value"] {
            right_press(cx, leaked(format!("cell-header-{id}-{field}")));

            assert!(
                !cx.update(|_, app| editor.read(app).table_menu_open()),
                "the {field} cell claims the press, so the row menu stays closed"
            );
            let editing = cx.update(|_, app| {
                let editor = editor.read(app);
                let row = editor.row(RowKind::Header, id).expect("the row");
                let input = if field == "key" { &row.key } else { &row.value };
                input.read(app).has_context_menu()
            });
            assert!(editing, "the {field} cell opens its editing menu instead");
        }
    }

    #[gpui::test]
    async fn the_params_blank_surface_opens_the_add_menu(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        // The empty card needs a row to draw its column header; the add action
        // and the space below the content exist without one.
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.add_row(RowKind::Query, window, cx);
            });
        });
        paint_twice(cx);

        close_menu(&editor, cx);
        right_press(cx, "table-header-query-key");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Query,
            }),
            "the column header opens the blank menu"
        );

        close_menu(&editor, cx);
        right_press(cx, "add-query");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Query,
            }),
            "the add action opens the blank menu"
        );

        close_menu(&editor, cx);
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the scroll region paints");
        right_press_at(cx, point(scroll.center().x, scroll.bottom() - px(4.)));
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Query,
            }),
            "the empty space below the content opens the blank menu"
        );
    }

    #[gpui::test]
    async fn the_headers_blank_surface_includes_generated_rows(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.url = "https://example.com".into();
                editor.refresh_validation();
                cx.notify();
            });
        });
        paint_twice(cx);
        assert!(
            cx.debug_bounds("generated-header-row-0").is_some(),
            "the generated rows paint above the table"
        );

        close_menu(&editor, cx);
        right_press(cx, "generated-header-row-0");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Header,
            }),
            "a generated header row opens the blank menu"
        );

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.add_row(RowKind::Header, window, cx)
            });
        });
        paint_twice(cx);
        close_menu(&editor, cx);
        right_press(cx, "table-header-header-key");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Header,
            }),
            "the column header opens the blank menu"
        );
    }

    #[gpui::test]
    async fn the_body_tables_open_the_active_tables_blank_menu(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Form, window, cx);
                editor.set_tab(RequestTab::Body, cx);
                editor.add_row(RowKind::Form, window, cx);
            });
        });
        paint_twice(cx);

        close_menu(&editor, cx);
        right_press(cx, "table-header-form-key");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Form,
            }),
            "the Form table's column header opens its menu"
        );

        close_menu(&editor, cx);
        right_press(cx, "add-form");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Form,
            }),
            "the Form add action opens its menu"
        );

        // The same region now names Multipart, so the inactive Form table
        // cannot answer for it.
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Multipart, window, cx);
                editor.add_multipart_row(false, window, cx);
            });
        });
        paint_twice(cx);

        close_menu(&editor, cx);
        right_press(cx, "table-header-multipart-key");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Multipart,
            }),
            "the Multipart table's column header opens its menu"
        );

        close_menu(&editor, cx);
        right_press(cx, "add-multipart-file");
        assert_eq!(
            menu_target(&editor, cx),
            Some(TableMenuTarget::Blank {
                kind: RowKind::Multipart,
            }),
            "the Multipart file add action opens the Multipart menu"
        );
    }

    #[gpui::test]
    async fn the_options_and_text_body_open_no_blank_menu(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Options, cx));
        });
        paint_twice(cx);
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the Options tab scrolls");
        right_press_at(cx, point(scroll.center().x, scroll.bottom() - px(4.)));
        assert!(
            !cx.update(|_, app| editor.read(app).table_menu_open()),
            "the Options tab has no table menu"
        );

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Text, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        paint_twice(cx);
        right_press(cx, "request-body");
        assert!(
            !cx.update(|_, app| editor.read(app).table_menu_open()),
            "the body text editor opens no table menu"
        );
    }

    #[gpui::test]
    async fn the_painted_menu_matches_its_computed_size(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        paint_twice(cx);

        let target = TableMenuTarget::Row {
            kind: RowKind::Header,
            id,
        };
        let expected = cx.update(|_, app| editor.read(app).table_menu_size(target));
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.open_table_menu(target, point(px(30.), px(30.)), window, cx);
            });
        });
        paint_twice(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert_eq!(panel.origin, point(px(30.), px(30.)));
        assert_eq!(panel.size, expected);
    }

    #[gpui::test]
    async fn an_edge_menu_keeps_every_edge_inside_the_viewport(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        paint_twice(cx);
        let viewport = cx.update(|window, _| window.viewport_size());
        let pointer = point(viewport.width - px(2.), viewport.height - px(2.));
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.open_blank_table_menu(RowKind::Multipart, pointer, window, cx);
            });
        });
        paint_twice(cx);

        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert!(panel.left() >= px(0.));
        assert!(panel.top() >= px(0.));
        assert!(panel.right() <= viewport.width);
        assert!(panel.bottom() <= viewport.height);
        let expected = cx.update(|_, app| {
            editor.read(app).table_menu_size(TableMenuTarget::Blank {
                kind: RowKind::Multipart,
            })
        });
        assert_eq!(panel.size, expected);
    }

    /// Fills a row's cells as if typed into.
    fn type_row(
        editor: &Entity<RequestEditor>,
        kind: RowKind,
        id: u64,
        key: &str,
        value: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        let (key_cell, value_cell) = cx.update(|_, app| {
            let row = editor.read(app).row(kind, id).expect("the row");
            (row.key.clone(), row.value.clone())
        });
        let key = key.to_owned();
        let value = value.to_owned();
        cx.update(|window, app| {
            key_cell.update(app, |input, cx| input.set_content(key, window, cx));
            value_cell.update(app, |input, cx| input.set_content(value, window, cx));
        });
    }

    /// Clicks one painted menu entry and paints the result.
    fn click_menu(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing menu selector {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        paint_twice(cx);
    }

    /// Whether `id`'s key cell owns the keyboard.
    fn key_focused(
        editor: &Entity<RequestEditor>,
        kind: RowKind,
        id: u64,
        cx: &mut gpui::VisualTestContext,
    ) -> bool {
        cx.update(|window, app| {
            editor
                .read(app)
                .row(kind, id)
                .unwrap_or_else(|| panic!("missing row {id}"))
                .key
                .read(app)
                .is_focused(window)
        })
    }

    #[gpui::test]
    async fn duplicating_a_row_copies_it_below_the_source_in_every_table(
        cx: &mut gpui::TestAppContext,
    ) {
        for kind in [
            RowKind::Header,
            RowKind::Query,
            RowKind::Form,
            RowKind::Multipart,
        ] {
            let (editor, cx) = editor_view(cx);
            let (first, second) = cx.update(|window, app| {
                editor.update(app, |editor, cx| {
                    let first = editor.add_row(kind, window, cx);
                    let second = editor.add_row(kind, window, cx);
                    (first, second)
                })
            });
            type_row(&editor, kind, first, "alpha", "one", cx);

            let copy = cx
                .update(|window, app| {
                    editor.update(app, |editor, cx| {
                        editor.duplicate_row(kind, first, window, cx)
                    })
                })
                .expect("the source row exists");

            cx.update(|_, app| {
                let editor = editor.read(app);
                let rows: Vec<_> = editor
                    .rows(kind)
                    .iter()
                    .map(|row| {
                        (
                            row.id,
                            row.key_text.clone(),
                            row.value_text.clone(),
                            row.enabled,
                        )
                    })
                    .collect();
                assert_eq!(
                    rows,
                    vec![
                        (first, "alpha".to_owned(), "one".to_owned(), true),
                        (copy, "alpha".to_owned(), "one".to_owned(), true),
                        (second, String::new(), String::new(), true),
                    ],
                    "{kind:?}: the copy sits below its source and the rest keep theirs"
                );
                assert_ne!(copy, first, "{kind:?}: the copy has a new identity");
            });

            // Editing the copy leaves the source alone.
            type_row(&editor, kind, copy, "beta", "two", cx);
            cx.update(|_, app| {
                let editor = editor.read(app);
                let source = editor.row(kind, first).expect("the source");
                assert_eq!(source.key_text, "alpha", "{kind:?}");
                assert_eq!(source.value_text, "one", "{kind:?}");
                let edited = editor.row(kind, copy).expect("the copy");
                assert_eq!(edited.key_text, "beta", "{kind:?}");
                assert_eq!(edited.value_text, "two", "{kind:?}");
            });
        }
    }

    #[gpui::test]
    async fn a_disabled_row_duplicates_as_disabled(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                let id = editor.add_row(RowKind::Header, window, cx);
                editor.toggle_row(RowKind::Header, id, window, cx);
                id
            })
        });
        let copy = cx
            .update(|window, app| {
                editor.update(app, |editor, cx| {
                    editor.duplicate_row(RowKind::Header, id, window, cx)
                })
            })
            .expect("the source row exists");
        cx.update(|_, app| {
            let copy = editor
                .read(app)
                .row(RowKind::Header, copy)
                .expect("the copy");
            assert!(!copy.enabled, "a disabled source gives a disabled copy");
        });
    }

    #[gpui::test]
    async fn duplicating_a_multipart_file_part_names_the_same_file(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                let id = editor.add_multipart_row(true, window, cx);
                editor.set_row_value(
                    RowKind::Multipart,
                    id,
                    "docs/report.pdf".to_owned(),
                    window,
                    cx,
                );
                id
            })
        });
        let copy = cx
            .update(|window, app| {
                editor.update(app, |editor, cx| {
                    editor.duplicate_row(RowKind::Multipart, id, window, cx)
                })
            })
            .expect("the source row exists");
        cx.update(|_, app| {
            let editor = editor.read(app);
            let copy = editor.row(RowKind::Multipart, copy).expect("the copy");
            assert!(copy.file, "the copy is a file part");
            assert_eq!(copy.value_text, "docs/report.pdf", "it names the same file");
            let parts = editor.multipart_parts();
            assert_eq!(parts.len(), 2);
            assert!(
                parts.iter().all(|part| matches!(
                    part,
                    MultipartPart::File { path, .. } if path == "docs/report.pdf"
                )),
                "both parts point at the imported file"
            );
        });
    }

    #[gpui::test]
    async fn a_query_duplicate_raises_the_url_as_retyping_would(cx: &mut gpui::TestAppContext) {
        let query_spec = || {
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("a", "1")],
            )
        };

        let (editor, cx) = url_table_view(cx);
        load_spec(&editor, query_spec(), cx);
        let source = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[0].id);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.duplicate_row(RowKind::Query, source, window, cx)
            });
        });
        let duplicated = url_text(&editor, cx);

        let (typed_editor, cx) = url_table_view(cx);
        load_spec(&typed_editor, query_spec(), cx);
        let typed = cx.update(|window, app| {
            typed_editor.update(app, |editor, cx| editor.add_row(RowKind::Query, window, cx))
        });
        type_row(&typed_editor, RowKind::Query, typed, "a", "1", cx);

        assert_eq!(url_text(&typed_editor, cx), duplicated);
        assert_eq!(duplicated, "https://api.example.com/items?a=1&a=1");
    }

    #[gpui::test]
    async fn insert_below_adds_an_empty_enabled_row_in_place(cx: &mut gpui::TestAppContext) {
        for kind in [
            RowKind::Header,
            RowKind::Query,
            RowKind::Form,
            RowKind::Multipart,
        ] {
            let (editor, cx) = editor_view(cx);
            let first = cx.update(|window, app| {
                editor.update(app, |editor, cx| editor.add_row(kind, window, cx))
            });
            let second = cx.update(|window, app| {
                editor.update(app, |editor, cx| editor.add_row(kind, window, cx))
            });
            type_row(&editor, kind, first, "one", "1", cx);
            type_row(&editor, kind, second, "three", "3", cx);

            let inserted = cx
                .update(|window, app| {
                    editor.update(app, |editor, cx| {
                        editor.insert_row_below(kind, first, window, cx)
                    })
                })
                .expect("the anchor row exists");

            cx.update(|_, app| {
                let editor = editor.read(app);
                let keys: Vec<_> = editor
                    .rows(kind)
                    .iter()
                    .map(|row| row.key_text.as_str())
                    .collect();
                assert_eq!(
                    keys,
                    vec!["one", "", "three"],
                    "{kind:?}: the insert sits directly below its anchor"
                );
                let row = editor.row(kind, inserted).expect("the inserted row");
                assert_eq!(row.value_text, "", "{kind:?}: the row starts empty");
                assert!(row.enabled, "{kind:?}: the row starts enabled");
                assert!(!row.file, "{kind:?}: an insert is a text part");
                assert_ne!(inserted, first);
                assert_ne!(inserted, second);
            });
        }
    }

    #[gpui::test]
    async fn an_inserted_query_row_projects_at_its_position(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = url_table_view(cx);
        load_spec(
            &editor,
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("a", "1"), KeyValue::new("b", "2")],
            ),
            cx,
        );
        let first = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[0].id);
        let inserted = cx
            .update(|window, app| {
                editor.update(app, |editor, cx| {
                    editor.insert_row_below(RowKind::Query, first, window, cx)
                })
            })
            .expect("the anchor row exists");
        type_row(&editor, RowKind::Query, inserted, "m", "9", cx);

        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1&m=9&b=2"
        );
    }

    #[gpui::test]
    async fn the_row_menu_runs_the_same_edits_as_the_row_controls(cx: &mut gpui::TestAppContext) {
        // One editor is driven by the painted menu, the other by the controls
        // the menu stands for; both start from the same two named rows.
        let (editor, cx) = editor_view(cx);
        let (first, second) = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                let first = editor.add_row(RowKind::Header, window, cx);
                let second = editor.add_row(RowKind::Header, window, cx);
                (first, second)
            })
        });
        type_row(&editor, RowKind::Header, first, "alpha", "one", cx);
        type_row(&editor, RowKind::Header, second, "gamma", "three", cx);
        paint_twice(cx);

        right_press(cx, leaked(format!("toggle-header-{first}")));
        click_menu(cx, "table-menu-duplicate");
        assert!(
            !cx.update(|_, app| editor.read(app).table_menu_open()),
            "the menu closes before the edit lands"
        );
        let copy = cx.update(|_, app| {
            let rows = editor.read(app).rows(RowKind::Header);
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[1].key_text, "alpha", "the copy follows the source");
            rows[1].id
        });
        assert!(
            key_focused(&editor, RowKind::Header, copy, cx),
            "the duplicated row's key cell takes the caret"
        );

        right_press(cx, leaked(format!("toggle-header-{first}")));
        click_menu(cx, "table-menu-insert");
        let inserted = cx.update(|_, app| {
            let rows = editor.read(app).rows(RowKind::Header);
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[1].key_text, "", "the insert sits below its anchor");
            rows[1].id
        });

        right_press(cx, leaked(format!("toggle-header-{second}")));
        click_menu(cx, "table-menu-disable");
        assert!(key_focused(&editor, RowKind::Header, second, cx));
        assert!(
            !cx.update(|_, app| {
                editor
                    .read(app)
                    .row(RowKind::Header, second)
                    .expect("the row")
                    .enabled
            }),
            "the toggle names the state it enters"
        );

        right_press(cx, leaked(format!("remove-header-{copy}")));
        click_menu(cx, "table-menu-delete");
        assert_eq!(
            cx.update(|_, app| editor.read(app).rows(RowKind::Header).len()),
            3,
            "the copy is gone"
        );
        assert!(
            key_focused(&editor, RowKind::Header, second, cx),
            "delete hands the caret to the following row"
        );

        let menu_spec = cx.update(|_, app| editor.read(app).spec());

        // The same sequence through the direct row operations.
        let (control, cx) = editor_view(cx);
        let (first, second) = cx.update(|window, app| {
            control.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                let first = editor.add_row(RowKind::Header, window, cx);
                let second = editor.add_row(RowKind::Header, window, cx);
                (first, second)
            })
        });
        type_row(&control, RowKind::Header, first, "alpha", "one", cx);
        type_row(&control, RowKind::Header, second, "gamma", "three", cx);
        cx.update(|window, app| {
            control.update(app, |editor, cx| {
                let copy = editor
                    .duplicate_row(RowKind::Header, first, window, cx)
                    .expect("the source row");
                editor
                    .insert_row_below(RowKind::Header, first, window, cx)
                    .expect("the source row");
                editor.toggle_row(RowKind::Header, second, window, cx);
                editor.remove_row(RowKind::Header, copy, window, cx);
            });
        });
        assert_eq!(
            cx.update(|_, app| control.read(app).spec()),
            menu_spec,
            "the menu edits the draft exactly as the controls do"
        );

        // The caret rules for a table emptying from the bottom.
        right_press(cx, leaked(format!("remove-header-{second}")));
        click_menu(cx, "table-menu-delete");
        assert!(
            key_focused(&editor, RowKind::Header, inserted, cx),
            "deleting the last row focuses the previous one"
        );
        right_press(cx, leaked(format!("remove-header-{inserted}")));
        click_menu(cx, "table-menu-delete");
        assert!(key_focused(&editor, RowKind::Header, first, cx));
        right_press(cx, leaked(format!("remove-header-{first}")));
        click_menu(cx, "table-menu-delete");
        assert!(
            cx.update(|window, app| editor.read(app).url_input().read(app).is_focused(window)),
            "an empty table returns the caret to the URL field"
        );
    }

    #[gpui::test]
    async fn the_query_menu_runs_the_same_edits_as_the_row_controls(cx: &mut gpui::TestAppContext) {
        let spec = || {
            query_spec(
                "https://api.example.com/items",
                vec![KeyValue::new("a", "1"), KeyValue::new("b", "2")],
            )
        };

        let (editor, cx) = url_table_view(cx);
        load_spec(&editor, spec(), cx);
        let a = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[0].id);
        let b = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[1].id);
        paint_twice(cx);

        right_press(cx, leaked(format!("toggle-query-{a}")));
        click_menu(cx, "table-menu-duplicate");
        let copy = cx.update(|_, app| editor.read(app).rows(RowKind::Query)[1].id);
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1&a=1&b=2",
            "the duplicate appears at its source's position"
        );

        right_press(cx, leaked(format!("toggle-query-{copy}")));
        click_menu(cx, "table-menu-disable");
        assert_eq!(
            url_text(&editor, cx),
            "https://api.example.com/items?a=1&b=2"
        );
        assert!(key_focused(&editor, RowKind::Query, copy, cx));

        right_press(cx, leaked(format!("remove-query-{a}")));
        click_menu(cx, "table-menu-delete");
        assert_eq!(url_text(&editor, cx), "https://api.example.com/items?b=2");
        assert!(key_focused(&editor, RowKind::Query, b, cx));

        let menu_spec = cx.update(|_, app| editor.read(app).spec());

        let (control, cx) = url_table_view(cx);
        load_spec(&control, spec(), cx);
        cx.update(|window, app| {
            control.update(app, |editor, cx| {
                let copy = editor
                    .duplicate_row(RowKind::Query, a, window, cx)
                    .expect("the source row");
                editor.toggle_row(RowKind::Query, copy, window, cx);
                editor.remove_row(RowKind::Query, a, window, cx);
            });
        });
        assert_eq!(url_text(&control, cx), url_text(&editor, cx));
        assert_eq!(cx.update(|_, app| control.read(app).spec()), menu_spec);
    }

    #[gpui::test]
    async fn the_blank_menu_add_actions_match_the_tables_own_button(cx: &mut gpui::TestAppContext) {
        // Params: the blank menu adds an empty parameter, focused for naming.
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Params, cx));
        });
        paint_twice(cx);
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the Params table scrolls");
        right_press_at(cx, point(scroll.center().x, scroll.bottom() - px(4.)));
        click_menu(cx, "table-menu-add-parameter");
        let added = cx.update(|_, app| {
            let rows = editor.read(app).rows(RowKind::Query);
            assert_eq!(rows.len(), 1);
            (rows[0].id, rows[0].enabled, rows[0].key_text.clone())
        });
        assert_eq!(added.2, "", "the menu adds an empty row");
        assert!(added.1, "the menu adds an enabled row");
        assert!(key_focused(&editor, RowKind::Query, added.0, cx));

        // Form: the blank menu adds through the same path as the add button.
        let (form_editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            form_editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Form, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        paint_twice(cx);
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the Form table scrolls");
        right_press_at(cx, point(scroll.center().x, scroll.bottom() - px(4.)));
        click_menu(cx, "table-menu-add-row");
        let form_spec = cx.update(|_, app| form_editor.read(app).spec());

        let (control, cx) = editor_view(cx);
        cx.update(|window, app| {
            control.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Form, window, cx);
                editor.set_tab(RequestTab::Body, cx);
                editor.add_row(RowKind::Form, window, cx);
            });
        });
        assert_eq!(
            cx.update(|_, app| control.read(app).spec()),
            form_spec,
            "the Form add matches the table's button"
        );
        assert!(
            matches!(&form_spec.body, RequestBody::Form(rows) if rows == &vec![KeyValue::new("", "")]),
            "the form body gained one empty field"
        );

        // Multipart: Add Field and Add File build the parts the buttons do.
        let (multipart_editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            multipart_editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Multipart, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        paint_twice(cx);
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the Multipart table scrolls");
        right_press_at(cx, point(scroll.center().x, scroll.bottom() - px(4.)));
        click_menu(cx, "table-menu-add-field");
        paint_twice(cx);
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the Multipart table still scrolls");
        right_press_at(cx, point(scroll.center().x, scroll.bottom() - px(4.)));
        click_menu(cx, "table-menu-add-file");
        let menu_parts = cx.update(|_, app| multipart_editor.read(app).multipart_parts());
        assert_eq!(menu_parts.len(), 2);
        assert!(
            matches!(menu_parts[0], MultipartPart::Text { .. }),
            "Add Field adds a text part"
        );
        assert!(
            matches!(menu_parts[1], MultipartPart::File { .. }),
            "Add File adds a file part"
        );

        let (control, cx) = editor_view(cx);
        cx.update(|window, app| {
            control.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Multipart, window, cx);
                editor.add_multipart_row(false, window, cx);
                editor.add_multipart_row(true, window, cx);
            });
        });
        assert_eq!(
            cx.update(|_, app| control.read(app).multipart_parts()),
            menu_parts,
            "the Multipart adds match the table's buttons"
        );
    }

    #[gpui::test]
    async fn a_stale_row_target_runs_no_action(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                let id = editor.add_row(RowKind::Header, window, cx);
                editor.remove_row(RowKind::Header, id, window, cx);
                id
            })
        });
        let target = TableMenuTarget::Row {
            kind: RowKind::Header,
            id,
        };
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                for action in [
                    TableMenuAction::Duplicate,
                    TableMenuAction::InsertBelow,
                    TableMenuAction::ToggleEnabled { enable: true },
                    TableMenuAction::Delete,
                ] {
                    editor.apply_table_menu_action(target, action, window, cx);
                }
            });
        });
        assert!(
            cx.update(|_, app| editor.read(app).rows(RowKind::Header).is_empty()),
            "a stale target changes nothing"
        );
    }

    #[gpui::test]
    async fn escape_closes_the_table_menu_and_restores_the_caret(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        type_row(&editor, RowKind::Header, id, "alpha", "one", cx);
        paint_twice(cx);

        right_press(cx, leaked(format!("toggle-header-{id}")));
        assert!(cx.update(|_, app| editor.read(app).table_menu_open()));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        paint_twice(cx);

        cx.update(|_, app| {
            let editor = editor.read(app);
            assert!(!editor.table_menu_open(), "escape closes the menu");
            let row = editor.row(RowKind::Header, id).expect("the row");
            assert_eq!(row.key_text, "alpha", "escape runs no action");
            assert_eq!(row.value_text, "one");
            assert!(row.enabled, "escape does not toggle the row");
        });
        assert!(
            key_focused(&editor, RowKind::Header, id, cx),
            "escape returns the caret to the row's key cell"
        );

        // A blank-surface menu returns the caret to the URL field instead.
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the table scrolls");
        right_press_at(cx, point(scroll.center().x, scroll.bottom() - px(4.)));
        assert!(cx.update(|_, app| editor.read(app).table_menu_open()));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!cx.update(|_, app| editor.read(app).table_menu_open()));
        assert!(
            cx.update(|window, app| editor.read(app).url_input().read(app).is_focused(window)),
            "a blank-surface menu returns the caret to the URL field"
        );
    }

    #[gpui::test]
    async fn outside_presses_close_the_table_menu_and_a_press_on_it_does_not(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let (first, second) = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                let first = editor.add_row(RowKind::Header, window, cx);
                let second = editor.add_row(RowKind::Header, window, cx);
                (first, second)
            })
        });
        paint_twice(cx);

        right_press(cx, leaked(format!("toggle-header-{first}")));
        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        let before = cx
            .update(|_, app| editor.read(app).table_menu_state())
            .expect("the menu is open");

        // A right press on the panel is inert, however it lands between rows.
        right_press_at(cx, panel.center());
        let after = cx
            .update(|_, app| editor.read(app).table_menu_state())
            .expect("the menu stays open");
        assert_eq!(after, before, "a right press on the panel changes nothing");
        assert_eq!(
            cx.update(|_, app| editor.read(app).rows(RowKind::Header).len()),
            2
        );

        // A left press outside closes without acting.
        let scroll = cx
            .debug_bounds("request-tab-scroll")
            .expect("the table scrolls");
        let blank = point(scroll.center().x, scroll.bottom() - px(4.));
        cx.simulate_click(blank, gpui::Modifiers::default());
        cx.run_until_parked();
        paint_twice(cx);
        assert!(!cx.update(|_, app| editor.read(app).table_menu_open()));

        // Right-clicking the same row again keeps the target and repositions.
        right_press(cx, leaked(format!("toggle-header-{first}")));
        let pressed = cx
            .update(|_, app| editor.read(app).table_menu_state())
            .expect("the menu is open");
        let row = cx
            .debug_bounds(leaked(format!("request-header-row-{first}")))
            .expect("the row paints");
        right_press_at(cx, point(row.left() + px(1.), row.center().y));
        let repositioned = cx
            .update(|_, app| editor.read(app).table_menu_state())
            .expect("the menu is open");
        assert_eq!(
            repositioned.target, pressed.target,
            "the row stays the target"
        );
        assert_ne!(
            repositioned.position, pressed.position,
            "the menu follows the pointer"
        );

        // Right-clicking another row closes and retargets it.
        right_press(cx, leaked(format!("toggle-header-{second}")));
        let retargeted = cx
            .update(|_, app| editor.read(app).table_menu_state())
            .expect("the menu is open");
        assert_eq!(
            retargeted.target,
            TableMenuTarget::Row {
                kind: RowKind::Header,
                id: second,
            },
            "another row retargets the menu"
        );
        assert_ne!(retargeted.position, repositioned.position);

        // Blank space switches it to the table's add menu.
        right_press_at(cx, blank);
        let switched = cx
            .update(|_, app| editor.read(app).table_menu_state())
            .expect("the menu is open");
        assert_eq!(
            switched.target,
            TableMenuTarget::Blank {
                kind: RowKind::Header,
            },
            "blank space switches to the table menu"
        );
    }

    #[gpui::test]
    async fn a_right_press_on_a_row_changes_nothing_and_sends_nothing(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        type_row(&editor, RowKind::Header, id, "alpha", "one", cx);
        paint_twice(cx);

        let changes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter = changes.clone();
        cx.update(|_, app| {
            editor.update(app, |editor, _| {
                editor.set_on_change(move |_, _, _| counter.set(counter.get() + 1));
            });
        });

        right_press(cx, leaked(format!("toggle-header-{id}")));

        cx.update(|_, app| {
            let editor = editor.read(app);
            let row = editor.row(RowKind::Header, id).expect("the row");
            assert_eq!(row.key_text, "alpha", "the key text is untouched");
            assert_eq!(row.value_text, "one", "the value text is untouched");
            assert!(row.enabled, "the row is not toggled");
            assert_eq!(editor.tab(), RequestTab::Headers, "the tab is unchanged");
            assert_eq!(
                editor.body_mode,
                BodyMode::None,
                "the body mode is unchanged"
            );
        });
        assert_eq!(
            changes.get(),
            0,
            "opening the menu reports no draft change, so nothing is sent"
        );
        assert!(cx.update(|_, app| editor.read(app).table_menu_open()));
    }

    #[gpui::test]
    async fn switching_tabs_or_loading_closes_the_table_menu_without_a_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let id = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Headers, cx);
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        type_row(&editor, RowKind::Header, id, "alpha", "one", cx);
        paint_twice(cx);

        let changes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter = changes.clone();
        cx.update(|_, app| {
            editor.update(app, |editor, _| {
                editor.set_on_change(move |_, _, _| counter.set(counter.get() + 1));
            });
        });

        right_press(cx, leaked(format!("toggle-header-{id}")));
        assert!(cx.update(|_, app| editor.read(app).table_menu_open()));
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Auth, cx));
        });
        assert!(
            !cx.update(|_, app| editor.read(app).table_menu_open()),
            "leaving the tab closes the menu"
        );
        assert_eq!(changes.get(), 0, "switching tabs reports no change");

        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Headers, cx));
        });
        paint_twice(cx);
        right_press(cx, leaked(format!("toggle-header-{id}")));
        assert!(cx.update(|_, app| editor.read(app).table_menu_open()));

        let stored = RequestSpec::new("another request");
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.load(&stored, cx));
        });
        assert!(
            !cx.update(|_, app| editor.read(app).table_menu_open()),
            "loading another request closes the menu"
        );
        assert_eq!(changes.get(), 0, "loading reports no change");
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert!(editor.rows(RowKind::Header).is_empty());
            assert_eq!(editor.spec().url, stored.url);
        });
    }
}
