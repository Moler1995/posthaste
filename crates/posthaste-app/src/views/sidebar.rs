//! Collections sidebar.
//!
//! Renders the loaded workspace, the selected collection's requests, inline
//! rename editors, delete confirmations, and storage status.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

#[cfg(not(target_os = "macos"))]
use gpui::img;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Div, Entity, ExternalPaths, FocusHandle,
    InteractiveElement, IntoElement, KeyBinding, ListSizingBehavior, MouseButton, ParentElement,
    Pixels, Point, Render, ScrollStrategy, SharedString, Stateful, StatefulInteractiveElement,
    Styled, TextAlign, UniformListDecoration, UniformListScrollHandle, Window, actions, div, list,
    px, relative, svg, uniform_list,
};

use posthaste_core::history::{HistoryEntry, HistoryId};
use posthaste_core::model::{FolderId, HttpMethod, RequestId, RequestProtocol};

use crate::app::{
    AppState, ExportFormat, RequestSaveState, SidebarDrag, SidebarDragDwell, SidebarDragEdge,
};
use crate::assets;
use crate::history::{HistoryState, format_timestamp_ms};
use crate::i18n::{self, Key, MessageKey, counted};
use crate::metrics::{TypeStyle as _, layout, radius, space, type_role};
use crate::theme;
use crate::views::context_menu::{self, ContextMenuEntry, ContextMenuItem};
use crate::views::environment_panel::EnvironmentPanel;
use crate::views::navigation::{NavFolder, NavRequest, NavigationModel, SidebarItem, SidebarRows};
use crate::views::response_pane::{format_duration, format_duration_exact};
use crate::views::scrollbar::{ScrollSource, Scrollbars, scroll_frame};
use crate::views::text_area::TextArea;
use crate::views::text_input::TextInput;
use crate::views::ui::{
    accent_button, drop_highlight, menu_action, menu_action_disabled, menu_separator,
    overlay_button,
};
#[cfg(not(target_os = "macos"))]
use crate::views::workspace_menu;
use crate::workspace::{
    BulkDeletePlan, BulkRowMenu, DeleteTarget, MoveDestination, MovePickerState, MoveTarget,
    RenameTarget, RowMenuTarget, SidebarSelection, WorkspaceState,
};

#[cfg(test)]
thread_local! {
    /// Curl-import target lists built. Test-only, so a closed panel can prove
    /// it cloned no collection ids or names. Thread-local because the tests of
    /// one binary run in parallel and each window renders on its test's thread.
    pub(crate) static CURL_IMPORT_TARGET_LISTS_BUILT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

actions!(
    posthaste_sidebar,
    [FocusNextVariable, FocusPreviousVariable]
);

/// Key bindings for Tab traversal inside the variables popover. The popover
/// declares the matching context and handles the actions.
pub(crate) fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("tab", FocusNextVariable, Some("VariablesPanel")),
        KeyBinding::new("shift-tab", FocusPreviousVariable, Some("VariablesPanel")),
    ]
}

pub fn render(
    state: Entity<AppState>,
    widgets: &crate::shell_widgets::ShellWidgets,
    app: &AppState,
    width: Pixels,
    cx: &App,
) -> impl IntoElement {
    let shell = widgets.shell.clone();
    // macOS renders the workspace control in the caption row instead.
    #[cfg(target_os = "macos")]
    let _ = cx;
    // The card pads 12 px on each side, so anchored overlays can span at most
    // the card's content width before running past its edge.
    let content_width = width - px(24.);
    let workspace = app.workspace();
    let history = app.history();
    let collections_menu_focus = widgets.collections_menu_focus.clone();
    let collections_menu_open = widgets.collections_menu_open();
    let importing = app.importing();
    let curl_import_open = widgets.curl_import_open();
    let curl_import_has_text = app.curl_import_has_text();
    let curl_import_name = widgets.curl_import_name().cloned();
    let curl_import_request_name = widgets.curl_import_request_name().cloned();
    let curl_import_text = widgets.curl_import_text().cloned();
    let curl_import_target = app.curl_import_target().map(str::to_owned);
    let curl_import_target_menu_open = app.curl_import_target_menu_open();
    // The brand row names the open workspace and opens its menu; the footer's
    // settings control carries the standing write failure.
    let settings_failed = app.prefs_error().is_some();
    // Without a store every write would fail, so the control is absent rather
    // than opening a dialog that cannot finish.
    let workspace_ready = workspace.store.is_some();

    // The cached value is already trimmed and lowercased; a repaint reuses it
    // instead of allocating a new search string.
    let filter = app.sidebar_filter_lower();
    let show_collections = section_expanded(app.collections_collapsed(), filter);
    let show_history = section_expanded(app.history_collapsed(), filter);

    let active_environment = app.active_environment().map(str::to_owned);

    // The tree, the filtered history, and every linked name come from the
    // cached model, so a repaint walks nothing. A closed section is not
    // walked at all and contributes only its count.
    let navigation = app.navigation(show_collections, show_history);
    // The count reports what the section holds, so a search that hides
    // collections shows a smaller number even while the section is closed.
    let collection_count = navigation.collection_count();

    // Reveal scrolls once per value: the model remembers the last reveal, so a
    // later repaint with the same value leaves the list alone. The list is
    // only built while its section shows, so a hidden section does not
    // consume the scroll request.
    if show_collections {
        let reveal = app.sidebar_reveal();
        if let Some(index) = navigation.take_tree_reveal(reveal.as_ref(), app.reveal_generation()) {
            navigation
                .tree_scroll()
                .scroll_to_item(index, ScrollStrategy::Bottom);
        }
    }
    if show_history && let Some(index) = navigation.take_history_reveal(app.selected_history()) {
        navigation.history_scroll().scroll_to_reveal_item(index);
    }

    // The cached flat index is shared, not copied: a repaint clones one `Rc`.
    let tree_rows = navigation.rows().clone();
    let bulk_selection_count = app.sidebar_selection().len();
    let normalized_selection = if bulk_selection_count >= 2 {
        let visible: Vec<MoveTarget> = tree_rows
            .items
            .iter()
            .filter_map(item_move_target)
            .collect();
        app.normalize_selection_in_order(&visible)
    } else {
        Vec::new()
    };

    // Nothing rendered under an expanded section still needs a state: the
    // create action when there are no collections, and the search result when
    // a search hid them all.
    let collections_state = (show_collections && collection_count == 0).then(|| {
        if filter.is_empty() {
            empty_collections_row(shell.clone())
        } else {
            no_matching_collections_row()
        }
    });

    let chip_name = active_environment
        .as_deref()
        .and_then(|slug| workspace.environment(slug))
        .map(|loaded| loaded.environment.name.clone())
        .unwrap_or_else(|| i18n::t(Key::SidebarNoEnvironment).to_owned());

    let fatal = workspace.fatal_error.clone().map(|message| {
        div()
            .debug_selector(|| "storage-error".to_owned())
            .p(space::S8)
            .rounded(radius::ROW)
            .bg(theme::status::danger_subtle())
            .border_1()
            .border_color(theme::status::danger())
            .child(
                div()
                    .min_w(px(0.))
                    .text_role(type_role::BODY)
                    .text_color(theme::status::danger())
                    .child(message),
            )
            .into_any_element()
    });

    // The header count and the rows come from one cached list, so the number
    // always matches what the list shows.
    let history_header = history_header(
        state.clone(),
        history,
        navigation.history_count(),
        !show_history,
    );
    let history_list =
        show_history.then(|| history_list(state.clone(), shell.clone(), app, &navigation));

    let chip_shell = shell.clone();
    let chip_active = active_environment.is_some();
    // The variables chip belongs to the open request, so it shares its hue.
    let method_accent = theme::protocol_accent(app.draft_protocol(), app.draft_method());
    let chip =
        div()
            .id("environment-chip")
            .debug_selector(|| "environment-chip".to_owned())
            .flex()
            .items_center()
            .justify_between()
            .gap(space::S6)
            .h(layout::CONTROL)
            .px(space::S8)
            .rounded(radius::CONTROL)
            .border_1()
            .border_color(if widgets.variables_popover_open() {
                method_accent
            } else {
                theme::border::default()
            })
            .bg(theme::surface::raised())
            .cursor_pointer()
            .hover(|style| style.bg(theme::surface::raised_hover()))
            .on_click(move |_, _, cx| {
                // The shell closes the popover on any click that reaches it;
                // the chip toggles instead, so its click stays local.
                cx.stop_propagation();
                if let Some(shell) = chip_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.toggle_variables_popover(cx));
                }
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S6)
                    .flex_1()
                    .min_w(px(0.))
                    .child(div().flex_none().w(px(6.)).h(px(6.)).rounded(px(3.)).bg(
                        if chip_active {
                            method_accent
                        } else {
                            theme::text::tertiary()
                        },
                    ))
                    .child(super::ui::clipped_label(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .debug_selector(move || {
                                if chip_active {
                                    "environment-chip-name".to_owned()
                                } else {
                                    "environment-chip-none".to_owned()
                                }
                            })
                            .text_role(type_role::CONTROL)
                            .text_color(theme::text::primary()),
                        "environment-chip-name",
                        chip_name,
                        type_role::CONTROL,
                    )),
            )
            .child(
                svg()
                    .path(assets::CHEVRON_DOWN)
                    .w(px(12.))
                    .h(px(12.))
                    .text_color(theme::text::tertiary()),
            );

    // The brand row is the sidebar's caption: the mark, then the open
    // workspace's name. On Windows the card reaches the window's top edge, so
    // this row takes the place the title bar used to hold. On macOS the
    // workspace control moves to the caption row's right edge, and the band is
    // left bare for the traffic lights to float over.
    #[cfg(not(target_os = "macos"))]
    let brand = div()
        .debug_selector(|| "sidebar-brand".to_owned())
        .flex_none()
        .flex()
        .items_center()
        .gap(space::S6)
        .h(layout::CAPTION)
        .child(
            div()
                .debug_selector(|| "brand-mark".to_owned())
                .flex_none()
                .flex()
                .child(img(assets::MARK).flex_none().w(px(18.)).h(px(18.))),
        )
        // The slot spans the row's full height so the menu, which is
        // positioned from its parent, lands exactly on the row's bottom edge.
        .child(
            div()
                .id("workspace-slot")
                .debug_selector(|| "workspace-slot".to_owned())
                .relative()
                .flex()
                .items_center()
                .flex_shrink_0()
                .h_full()
                .child(workspace_menu::render(
                    state.clone(),
                    widgets,
                    shell.clone(),
                    cx,
                    workspace_menu::Placement::Sidebar,
                )),
        );
    #[cfg(target_os = "macos")]
    let brand = div()
        .debug_selector(|| "sidebar-brand".to_owned())
        .flex_none()
        .h(layout::CAPTION);

    // The tree list is built only while the section shows and holds a row. A
    // closed section builds no row elements at all; an empty one renders the
    // empty-collections or no-match block instead of a list.
    let tree_list = (show_collections && !tree_rows.is_empty()).then(|| {
        let list_state = navigation.tree_scroll();
        let built = navigation.rows_built_counter();
        let list_rows = tree_rows.clone();
        let row_state = state.clone();
        let list_shell = shell.clone();
        let list_normalized = normalized_selection.clone();
        let sticky = StickyCollectionHeader {
            state: row_state.clone(),
            shell: list_shell.clone(),
            rows: list_rows.clone(),
            normalized: normalized_selection.clone(),
        };
        let list = uniform_list(
            "sidebar-tree-list",
            list_rows.len(),
            move |range, _window, cx| {
                // Selection, rename, menu, move, and save state are read at
                // paint time, so the list never shows a stale snapshot beyond
                // the ids its index carries.
                let app = row_state.read(cx);
                let workspace = app.workspace();
                let selection = app.sidebar_selection();
                let selected_slug = app.shell().selected_collection();
                let selected_request = app.opened_request();
                let save_state = app.save_state();
                let shell_view = list_shell.upgrade();
                let widgets = shell_view.as_ref().map(|shell| shell.read(cx).widgets());
                let rename_input = widgets.and_then(|widgets| widgets.rename_input());
                let row_menu = widgets.and_then(|widgets| widgets.row_menu());
                let bulk_menu = widgets.and_then(|widgets| widgets.bulk_row_menu());
                let move_picker = widgets.and_then(|widgets| widgets.move_picker());
                let row_menu_focus = widgets.and_then(|widgets| widgets.row_menu_focus.as_ref());
                let move_picker_focus =
                    widgets.and_then(|widgets| widgets.move_picker_focus.as_ref());
                let bulk_delete_focus =
                    widgets.and_then(|widgets| widgets.bulk_delete_focus.as_ref());
                let delete_tab_note = app.pending_delete_tab_note();
                // A search narrows the visible tree and may hide the rows a
                // drag would target, so it disables starting a drag.
                let drag_enabled = app.sidebar_filter_lower().is_empty();
                let drag_hover = app.sidebar_drag();
                let first = range.start;
                range
                    .filter_map(|index| {
                        let item = list_rows.item(index)?;
                        // The first visible collection or folder row is
                        // painted by the sticky-header decoration at its
                        // pinned slot instead of at its scrolled position; its
                        // slot stays empty so a header never appears twice in
                        // one frame.
                        if index == first
                            && matches!(
                                item,
                                SidebarItem::Collection { .. } | SidebarItem::Folder { .. }
                            )
                        {
                            return Some(div().h(layout::TREE_ROW).w_full().into_any_element());
                        }
                        built.set(built.get() + 1);
                        let drop_target =
                            drag_hover.is_some_and(|drag| drag.valid && drag.row == Some(index));
                        let row = sidebar_tree_row(
                            &row_state,
                            list_shell.clone(),
                            item,
                            selected_slug,
                            selected_request,
                            save_state,
                            workspace,
                            selection,
                            selection.len() >= 2 && selection_contains(selection, item),
                            rename_input,
                            row_menu,
                            bulk_menu,
                            move_picker,
                            row_menu_focus,
                            move_picker_focus,
                            bulk_delete_focus,
                            delete_tab_note.as_deref(),
                            drag_enabled,
                            &list_normalized,
                            drop_target,
                        );
                        // The 2 px gap below the 30 px row lives inside the
                        // uniform item, so the list needs no external spacing.
                        Some(
                            div()
                                .h(layout::TREE_ROW)
                                .w_full()
                                .flex()
                                .flex_col()
                                .child(row)
                                .into_any_element(),
                        )
                    })
                    .collect::<Vec<_>>()
            },
        )
        .debug_selector(|| "sidebar-tree-list".to_owned())
        .size_full()
        .track_scroll(list_state.clone())
        .with_decoration(sticky)
        // The tree owns the scroll handle, so one surface maps every pointer
        // position to a flat row from the live offset: the drag itself starts
        // on the request and folder rows below.
        .on_drag_move::<SidebarDrag>({
            let drag_state = state.clone();
            move |event, window, cx| {
                let drag = event.drag(cx).clone();
                track_sidebar_drag(
                    &drag_state,
                    &drag,
                    event.bounds,
                    event.event.position,
                    window,
                    cx,
                );
            }
        })
        // gpui delivers the drop only to the hovered tree and clears the
        // active drag first. The destination is derived from the release
        // position, not from the last hover, because auto-scroll may have moved
        // the rows between the two.
        .on_drop::<SidebarDrag>({
            let drop_state = state.clone();
            move |drag, window, cx| {
                let pointer = window.mouse_position();
                drop_state.update(cx, |state, cx| {
                    let scroll = state.sidebar_drag_rows().1;
                    let bounds = scroll.0.borrow().base_handle.bounds();
                    state.drop_sidebar_drag(drag, bounds, pointer, cx)
                });
            }
        });
        scroll_frame(
            state.clone(),
            "sidebar-tree-scrollbar",
            ScrollSource::Uniform(list_state),
            Scrollbars::VERTICAL,
            list,
        )
        .flex_1()
        .min_h_0()
    });

    // The tree and its status rows share one listener region: a right press
    // anywhere in it that no row claimed opens the blank-space menu. Rows stop
    // their own right presses, so they never reach this handler.
    let press_shell = shell.clone();
    // The whole body is one drop target: the tree, the status rows, and the
    // empty state all render inside it, so a bundle can land anywhere in the
    // column. The wash and outline match the request pane's file drops.
    let drop_state = state.clone();
    let drop_roles = theme::accent_roles(theme::accent::base());
    let collections_body = div()
        .id("collections-body")
        .debug_selector(|| "collections-body".to_owned())
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(space::S4)
        .drag_over::<ExternalPaths>(move |style, _, _, _| {
            style
                .bg(drop_roles.selection_wash())
                .shadow(vec![drop_highlight(drop_roles.accent())])
        })
        .on_drop(move |paths: &ExternalPaths, _window, cx| {
            drop_state.update(cx, |state, cx| {
                state.drop_import_paths(paths.paths(), cx);
            });
        })
        .on_click({
            let click_shell = shell.clone();
            move |_, _, cx| {
                let Some(shell) = click_shell.upgrade() else {
                    return;
                };
                let (no_overlay, state) = {
                    let shell = shell.read(cx);
                    (shell.widgets.overlays().is_empty(), shell.state.clone())
                };
                if no_overlay {
                    state.update(cx, |state, cx| state.clear_sidebar_selection(cx));
                }
            }
        })
        .on_mouse_down(MouseButton::Right, move |event, window, cx| {
            cx.stop_propagation();
            let Some(shell) = press_shell.upgrade() else {
                return;
            };
            let pointer = event.position;
            let focus = shell.update(cx, |shell, cx| {
                let menu_size = {
                    let app = shell.state.read(cx);
                    context_menu::size(&blank_menu_entries(press_shell.clone(), app))
                };
                let position =
                    context_menu::clamped_position(pointer, menu_size, window.viewport_size());
                shell.open_blank_menu(position, cx)
            });
            window.focus(&focus);
        })
        .children(tree_list)
        .children(collections_state);

    let middle = div()
        .id("sidebar-scroll")
        .debug_selector(|| "sidebar-scroll".to_owned())
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(space::S4)
        .child(collapsible_header(
            i18n::t(Key::SidebarCollections),
            Some(collection_count),
            !show_collections,
            "collections-toggle",
            state.clone(),
            AppState::toggle_collections_collapsed,
            Some(collections_menu_control(
                shell.clone(),
                collections_menu_open,
                collections_menu_focus.as_ref(),
                importing,
                workspace_ready,
                curl_import_open.then(|| CurlImportPanel {
                    name: curl_import_name
                        .as_ref()
                        .expect("the open panel creates its name editor"),
                    request_name: curl_import_request_name
                        .as_ref()
                        .expect("the open panel creates its request name editor"),
                    text: curl_import_text
                        .as_ref()
                        .expect("the open panel creates its command editor"),
                    has_text: curl_import_has_text,
                    target: curl_import_target,
                    target_menu_open: curl_import_target_menu_open,
                    content_width,
                    // Built only while the panel is open: a closed panel
                    // clones no collection ids or names.
                    collections: {
                        #[cfg(test)]
                        CURL_IMPORT_TARGET_LISTS_BUILT.with(|built| built.set(built.get() + 1));
                        curl_import_targets(workspace)
                    },
                }),
            )),
        ))
        .child(collections_body);

    let count_strip = (bulk_selection_count >= 2).then(|| {
        div()
            .debug_selector(|| "bulk-selection-count".to_owned())
            .flex_none()
            .flex()
            .items_center()
            .h(px(24.))
            .px(space::S8)
            .text_role(type_role::MICRO)
            .text_color(theme::text::tertiary())
            .child(i18n::msg(
                MessageKey::BulkSelectionCount,
                &[&bulk_selection_count],
            ))
    });

    let blank_menu = widgets.blank_menu().map(|menu| {
        let entries = blank_menu_entries(shell.clone(), app);
        blank_menu_panel(
            shell.clone(),
            widgets.blank_menu_focus.as_ref(),
            menu.position,
            &entries,
        )
    });

    let card = div()
        .debug_selector(|| "sidebar".to_owned())
        .relative()
        .w(width)
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap_2()
        // The brand row supplies the top inset itself, so the card can reach
        // the window's top edge on Windows.
        .px_3()
        .pb_3()
        .bg(theme::surface::sidebar())
        // The sidebar and the pane content wells round at the same radius, so
        // the shell reads as one corner treatment rather than a rounded column
        // beside square panes. No outline: the tone step carries the edge.
        // Where the card is flush with the window's top edge it rounds only
        // its bottom corners.
        .overflow_hidden();
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let card = card.rounded_b(radius::PANEL);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let card = card.rounded(radius::PANEL);
    card.child(brand)
        .child(
            div()
                .debug_selector(|| "sidebar-search".to_owned())
                .flex_none()
                .child(widgets.sidebar_search.clone()),
        )
        .child(middle)
        .children(count_strip)
        // History is pinned above the environment footer: collapsed by
        // default, and expanding it takes space from the collections tree
        // instead of pushing the footer down.
        .child(
            div()
                .debug_selector(|| "history-section".to_owned())
                .flex_none()
                .flex()
                .flex_col()
                .gap(space::S2)
                // A top border divides the collections tree from the pinned
                // history band without changing the rows themselves.
                .pt(space::S8)
                .border_t_1()
                .border_color(theme::border::subtle())
                // The band carries the list's cap itself. A scroll list's
                // intrinsic height is its whole content (taffy measures a
                // scroll container's contribution from its flex basis), so
                // bounding only the list would leave the band reporting every
                // measured row and starve the collections area — pushing the
                // footer below the card's clip. The cap never cuts content:
                // it is exactly the header, its gap, the top inset, the
                // divider and the list's own maximum viewport.
                .max_h(HISTORY_LIST_MAX + space::S8 + px(1.) + px(24.) + space::S2)
                .child(history_header)
                .children(history_list),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap_1()
                // The environment control sits in its own band below the
                // history section. A workspace notice and the workspace save
                // state are reported by the shell and the status bar, so only
                // a fatal workspace error is repeated here.
                .pt(space::S8)
                .border_t_1()
                .border_color(theme::border::subtle())
                .children(fatal)
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .gap(space::S6)
                        .pl(layout::SIDEBAR_CONTENT_INSET_LEFT)
                        .pr(layout::SIDEBAR_CONTENT_INSET_RIGHT)
                        // A long environment name truncates rather than pushing
                        // the settings control out of reach.
                        .child(div().flex_1().min_w(px(0.)).child(chip))
                        .child(settings_control(shell.clone(), settings_failed)),
                ),
        )
        .children(blank_menu)
}

/// The settings entry point in the sidebar footer: the same control the title
/// bar used to carry, beside the environment chip.
fn settings_control(shell: gpui::WeakEntity<super::AppShell>, failed: bool) -> impl IntoElement {
    div()
        .id("sidebar-settings")
        .debug_selector(|| "sidebar-settings".to_owned())
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .w(layout::CONTROL)
        .h(layout::CONTROL)
        .rounded(radius::CONTROL)
        .cursor_pointer()
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .active(|style| style.bg(theme::interaction::pressed_wash()))
        .on_click(move |_, window, cx| {
            if let Some(shell) = shell.upgrade() {
                shell.update(cx, |shell, cx| shell.open_settings(window, cx));
            }
        })
        .child(
            svg()
                .path(assets::SETTINGS)
                .w(px(14.))
                .h(px(14.))
                .text_color(theme::text_muted()),
        )
        // A standing write failure shows a danger dot on the entry point, so
        // the error is visible without opening the dialog.
        .children(failed.then(|| {
            div()
                .debug_selector(|| "settings-error-dot".to_owned())
                .absolute()
                .top(px(3.))
                .right(px(3.))
                .w(px(5.))
                .h(px(5.))
                .rounded_full()
                .bg(theme::status::danger())
        }))
}

/// The variables manager: a scope rail on the left and one variable table on
/// the right, rendered by the shell above both panes.
///
/// It opens to the right of the sidebar, so as a child of the sidebar it would
/// be painted underneath the request pane; the shell adds it after the panes
/// instead, as it does for the save dialog.
pub(crate) fn variables_popover(
    state: Entity<AppState>,
    widgets: &crate::shell_widgets::ShellWidgets,
    shell: Entity<crate::views::AppShell>,
    app: &AppState,
    sidebar_width: Pixels,
    window: &Window,
) -> Option<AnyElement> {
    if !widgets.variables_popover_open() {
        return None;
    }

    // One stable size while scopes are switched: a manager's panes need a
    // frame that does not move under the pointer, so the card is sized once
    // and its contents scroll instead of resizing it.
    let viewport = window.viewport_size();
    let height = clamp_between(viewport.height - px(68.), px(240.), px(480.));
    // The card starts one S4 right of the sidebar's edge and fills the rest of
    // the window, so it follows the sidebar's effective width rather than the
    // fixed default.
    let width = clamp_between(
        viewport.width - sidebar_width - space::S8,
        px(420.),
        px(660.),
    );

    let workspace = app.workspace();
    let rename_input = widgets.rename_input();
    let row_menu = widgets.row_menu();
    let row_menu_focus = widgets.row_menu_focus.clone();
    let active_environment = app.active_environment();
    let filter = app.sidebar_filter_lower();
    let matches = |values: &[&str]| matches_filter(filter, values);
    // Every accent inside the manager follows the open request's hue.
    let accent = theme::protocol_accent(app.draft_protocol(), app.draft_method());
    let active_entry = active_environment.and_then(|slug| workspace.environment(slug));
    // The table shows the active environment when there is one; with no
    // environment active it shows the workspace defaults.
    let show_environment = active_entry.is_some();
    let global_count = workspace.workspace.vars.len();

    let environments: Vec<AnyElement> = workspace
        .environments
        .iter()
        .filter(|entry| matches(&[entry.environment.name.as_str(), entry.slug.as_str()]))
        .map(|entry| {
            environment_row(
                state.clone(),
                shell.downgrade(),
                entry,
                active_environment,
                workspace,
                rename_input,
                row_menu,
                row_menu_focus.as_ref(),
                accent,
            )
        })
        .collect();

    let new_environment_state = state.clone();
    let new_environment_shell = shell.clone();
    let new_environment = div().flex().child(
        super::ui::ghost_button("environment-new", i18n::t(Key::SidebarNewEnvironment))
            .debug_selector(|| "environment-new".to_owned())
            .h(px(26.))
            .px(space::S6)
            .text_role(type_role::MICRO)
            .text_color(accent)
            .on_click(move |_, window, cx| {
                let environment = new_environment_state.update(cx, |state, cx| {
                    let name = state.workspace().default_environment_name();
                    state.create_environment(cx, &name)
                });
                if let Some(environment) = environment {
                    new_environment_shell.update(cx, |shell, cx| {
                        shell.begin_rename(
                            RenameTarget::Environment {
                                slug: environment.slug,
                            },
                            window,
                            cx,
                        );
                    });
                }
            }),
    );

    // `Defaults` is the "no environment" state: choosing it deactivates the
    // environment and shows the workspace defaults, so every rail entry is one
    // selectable scope and a click means the same thing.
    let defaults_state = state.clone();
    let defaults_selected = !show_environment;
    let defaults_row = super::ui::row_shell_for(defaults_selected, accent)
        .id("variables-scope-defaults")
        .debug_selector(|| "variables-scope-defaults".to_owned())
        .on_click(move |_, _, cx| {
            defaults_state.update(cx, |state, cx| state.select_environment(None, cx));
        })
        .child(
            div()
                .flex()
                .flex_1()
                .min_w(px(0.))
                .items_center()
                .gap(space::S6)
                .overflow_hidden()
                // The defaults are not an environment, so they get no radio
                // dot; a spacer keeps the label aligned with the rows below.
                .child(div().flex_none().w(px(14.)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_ellipsis()
                        .text_role(type_role::SIDEBAR_ITEM)
                        .text_color(theme::text::primary())
                        .child(i18n::t(Key::SidebarDefaults)),
                ),
        )
        .child(super::ui::meta_count(global_count))
        .into_any_element();

    // A search that hides every environment leaves the rail with only
    // `Defaults`, which stays selectable; the row reports the search result and
    // offers no creating action.
    let no_environment_matches = !filter.is_empty() && environments.is_empty();

    let divider = || div().h(px(1.)).w_full().bg(theme::border::subtle());

    let rail = div()
        .id("variables-rail")
        .debug_selector(|| "variables-rail".to_owned())
        .flex_none()
        // Wide enough for a row's menu and confirmation, which open at the
        // row's right edge, and for the longest environment names at once.
        .w(px(240.))
        .min_h_0()
        .flex()
        .flex_col()
        .border_r_1()
        .border_color(theme::border::subtle())
        .child(
            div()
                .id("variables-rail-scroll")
                .debug_selector(|| "variables-rail-scroll".to_owned())
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .gap(space::S2)
                .p(space::S6)
                .child(defaults_row)
                .child(divider())
                .children(no_environment_matches.then(|| {
                    div()
                        .debug_selector(|| "variables-no-matches".to_owned())
                        .flex()
                        .items_center()
                        .h(layout::ROW)
                        .px(space::S8)
                        .text_role(type_role::META)
                        .text_color(theme::text::tertiary())
                        .child(i18n::t(Key::CommonNoMatches))
                }))
                .children(environments),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(space::S2)
                .p(space::S6)
                .border_t_1()
                .border_color(theme::border::subtle())
                .child(new_environment),
        );

    // The table shows exactly one scope, so its heading and add action stay
    // pinned while its rows scroll underneath.
    let (table_title, table_count) = match (show_environment, active_entry) {
        (true, Some(entry)) => (entry.environment.name.clone(), entry.environment.vars.len()),
        _ => (i18n::t(Key::SidebarDefaults).to_owned(), global_count),
    };
    let add_action = if show_environment {
        add_variable_button(
            "environment-add-variable",
            widgets.environment_panel.clone(),
            accent,
        )
    } else {
        add_variable_button(
            "defaults-add-variable",
            widgets.global_panel.clone(),
            accent,
        )
    };
    let body_panel = if show_environment {
        widgets.environment_panel.clone()
    } else {
        widgets.global_panel.clone()
    };
    let panel: AnyElement = body_panel.clone().into_any_element();

    let table = div()
        .id("variables-table")
        .debug_selector(|| "variables-table".to_owned())
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .min_h_0()
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .gap(space::S8)
                .px(space::S12)
                .py(space::S6)
                .border_b_1()
                .border_color(theme::border::subtle())
                .child(super::ui::section_header(&table_title, Some(table_count)))
                .child(add_action),
        )
        .child(
            div()
                .id("variables-table-body")
                .debug_selector(|| "variables-table-body".to_owned())
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(space::S8)
                .child(panel)
                // Rows and fields claim their own presses before they bubble
                // here; what reaches the body is the column header, the empty
                // state, or the space below the rows.
                .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                    cx.stop_propagation();
                    let pointer = event.position;
                    let viewport = window.viewport_size();
                    let focus = body_panel
                        .update(cx, |panel, cx| panel.open_blank_menu(pointer, viewport, cx));
                    window.focus(&focus);
                }),
        );

    let close_shell = shell.clone();
    let dismiss_shell = shell.clone();
    let next_focus_shell = shell.clone();
    let previous_focus_shell = shell.clone();
    Some(
        div()
            .id("variables-popover")
            .debug_selector(|| "variables-popover".to_owned())
            .key_context("VariablesPanel")
            .on_action(
                move |_: &FocusNextVariable, window: &mut Window, cx: &mut App| {
                    next_focus_shell.update(cx, |shell, cx| {
                        shell.advance_variables_focus(1, window, cx);
                    });
                },
            )
            .on_action(
                move |_: &FocusPreviousVariable, window: &mut Window, cx: &mut App| {
                    previous_focus_shell.update(cx, |shell, cx| {
                        shell.advance_variables_focus(-1, window, cx);
                    });
                },
            )
            // Clicks inside the popover edit variables; only a click that
            // reaches the shell closes it. The card is opaque to the mouse as
            // well as to the eye: its empty areas sit over the request pane and
            // the splitter, so a press there must not move a body caret or
            // start a drag underneath.
            //
            // Because the popover keeps its clicks from the shell's dismissal
            // pass, it repeats that pass for the one menu it can host: an
            // environment row menu closes on any click the menu itself did not
            // consume. The row menu panel and its actions stop their clicks,
            // as does the `⋮` toggle, so this cannot race them.
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                dismiss_shell.update(cx, |shell, cx| shell.close_row_menu(cx));
            })
            .occlude()
            .absolute()
            .left(sidebar_width + space::S4)
            .bottom(px(52.))
            .w(width)
            .h(height)
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(radius::OVERLAY)
            .bg(theme::surface::overlay())
            .border_1()
            .border_color(theme::border::default())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(space::S6)
                    .px(space::S12)
                    .py(space::S6)
                    .border_b_1()
                    .border_color(theme::border::subtle())
                    .child(super::ui::section_header(
                        i18n::t(Key::SidebarVariables),
                        None,
                    ))
                    .child(
                        super::ui::icon_button("variables-popover-close", "×")
                            .debug_selector(|| "variables-popover-close".to_owned())
                            .on_click(move |_, _, cx| {
                                close_shell
                                    .update(cx, |shell, cx| shell.close_variables_popover(cx));
                            }),
                    ),
            )
            .child(div().flex().flex_1().min_h_0().child(rail).child(table))
            .into_any_element(),
    )
}

/// Clamps `value` into `[min, max]`.
fn clamp_between(value: Pixels, min: Pixels, max: Pixels) -> Pixels {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

/// The add action for one variable set; each section owns its own panel.
fn add_variable_button(
    id: &'static str,
    panel: Entity<EnvironmentPanel>,
    accent: gpui::Rgba,
) -> Stateful<Div> {
    super::ui::ghost_button(id, i18n::t(Key::SidebarAddVariable))
        .debug_selector(move || id.to_owned())
        .h(px(24.))
        .px(space::S6)
        .text_role(type_role::MICRO)
        .text_color(accent)
        .on_click(move |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.add_row(window, cx);
            });
        })
}

/// A radio indicator, so a one-of list reads as a choice and not as plain rows.
fn radio_dot(selected: bool, accent: gpui::Rgba) -> AnyElement {
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(14.))
        .h(px(14.))
        .rounded(px(7.))
        .border_1()
        .border_color(if selected {
            accent
        } else {
            theme::border::strong()
        })
        .children(selected.then(|| {
            div()
                .w(px(6.))
                .h(px(6.))
                .rounded(px(3.))
                .bg(accent)
                .into_any_element()
        }))
        .into_any_element()
}

/// A disclosure control for a section or collection row.
///
/// The chevron is an SVG rather than a text glyph: its stroke stays crisp at
/// small sizes and it is tinted through the SVG's own text color.
fn chevron_button(
    id: SharedString,
    expanded: bool,
    color: gpui::Rgba,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let debug = id.to_string();
    div()
        .id(id)
        .debug_selector(move || debug.clone())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(20.))
        .h(px(24.))
        .rounded(radius::ROW)
        .cursor_pointer()
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .child(
            svg()
                .path(if expanded {
                    assets::CHEVRON_DOWN
                } else {
                    assets::CHEVRON_RIGHT
                })
                .w(px(12.))
                .h(px(12.))
                .text_color(color),
        )
        .on_click(on_click)
        .into_any_element()
}

fn collapsible_header(
    label: &'static str,
    count: Option<usize>,
    collapsed: bool,
    toggle_selector: &'static str,
    state: Entity<AppState>,
    toggle: fn(&mut AppState, &mut gpui::Context<AppState>),
    trailing: Option<AnyElement>,
) -> AnyElement {
    let label_state = state.clone();
    let chevron = chevron_button(
        SharedString::from(toggle_selector),
        !collapsed,
        theme::text::secondary(),
        move |_, _, cx| {
            cx.stop_propagation();
            state.update(cx, toggle);
        },
    );

    // The chevron and label share one hit area, so clicking the section name
    // collapses it just like clicking the chevron. The header uses the row
    // content box so its chevron, label, and trailing controls share the tree
    // rows' left and right rails.
    div()
        .flex()
        .items_center()
        .gap_1()
        .pl(layout::SIDEBAR_CONTENT_INSET_LEFT)
        .pr(layout::SIDEBAR_CONTENT_INSET_RIGHT)
        .child(
            div()
                .id(SharedString::from(format!("{toggle_selector}-label")))
                .debug_selector(move || format!("{toggle_selector}-label"))
                .flex()
                .flex_1()
                .min_w(px(0.))
                .items_center()
                .gap(space::S6)
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    label_state.update(cx, toggle);
                })
                .child(chevron)
                .child(super::ui::section_header(label, count)),
        )
        .children(trailing)
        .into_any_element()
}

/// Whether the sidebar search shows a value. The filter is expected to be
/// already lowercased and trimmed.
pub(crate) fn matches_filter(filter: &str, values: &[&str]) -> bool {
    super::tree::matches_filter(filter, values)
}

/// Whether a collapsible section shows its rows. An active search always
/// expands it so matches stay reachable.
pub(crate) fn section_expanded(collapsed: bool, filter: &str) -> bool {
    !collapsed || !filter.is_empty()
}

/// A collection row is highlighted only while no request is selected, so the
/// accent bar never appears on both the parent and its child.
pub(crate) fn collection_row_selected(
    selected_slug: Option<&str>,
    selected_request: Option<posthaste_core::model::RequestId>,
    slug: &str,
) -> bool {
    selected_slug == Some(slug) && selected_request.is_none()
}

fn history_header(
    state: Entity<AppState>,
    history: &HistoryState,
    shown: usize,
    collapsed: bool,
) -> AnyElement {
    let controls: AnyElement = if history.confirming_clear {
        let confirm = state.clone();
        let cancel = state.clone();
        div()
            .flex()
            .gap_1()
            .child(history_button(
                "history-clear-confirm",
                i18n::t(Key::SidebarConfirm),
                confirm,
                |state, cx| state.clear_history(cx),
            ))
            .child(history_button(
                "history-clear-cancel",
                i18n::t(Key::CommonCancel),
                cancel,
                |state, cx| state.cancel_clear_history(cx),
            ))
            .into_any_element()
    } else {
        history_button(
            "history-clear",
            i18n::t(Key::SidebarClear),
            state.clone(),
            |state, cx| state.request_clear_history(cx),
        )
    };

    let toggle_state = state;
    collapsible_header(
        i18n::t(Key::SidebarHistory),
        Some(shown),
        collapsed,
        "history-toggle",
        toggle_state,
        AppState::toggle_history_collapsed,
        Some(controls),
    )
}

fn history_button(
    selector: &'static str,
    label: &'static str,
    state: Entity<AppState>,
    action: fn(&mut AppState, &mut gpui::Context<AppState>),
) -> AnyElement {
    super::ui::ghost_button(selector, label)
        .debug_selector(move || selector.to_owned())
        .h(px(24.))
        .px(space::S8)
        .text_role(type_role::MICRO)
        .text_color(theme::text::secondary())
        .on_click(move |_, _, cx| {
            state.update(cx, action);
        })
        .into_any_element()
}

/// One quiet line for a history section with nothing to list. Neither the
/// empty nor the no-match state offers an action.
fn history_state_row(selector: &'static str, message: &'static str) -> Div {
    div()
        .debug_selector(move || selector.to_owned())
        .flex()
        .flex_col()
        .items_start()
        .gap(space::S6)
        .px(space::S8)
        .py(space::S6)
        .child(
            div()
                .text_role(type_role::META)
                .text_color(theme::text::tertiary())
                .child(message),
        )
}

/// The tallest the history rows may grow before they scroll: roughly three
/// three-line rows. The pinned band caps its own height at this viewport plus
/// its chrome so the list's measured content never crowds out the tree.
const HISTORY_LIST_MAX: Pixels = px(200.);

/// The history rows as the cached model selected them.
///
/// The rows are three lines tall and differ from each other, so the list is
/// gpui's variable-height `ListState`, not the tree's uniform list. Each row
/// names its index into the loaded entries, so a paint reads the entry
/// directly and no lookup by id runs here. The empty and no-match blocks are
/// not list items: they replace the list.
fn history_list(
    state: Entity<AppState>,
    shell: gpui::WeakEntity<super::AppShell>,
    app: &AppState,
    navigation: &NavigationModel,
) -> AnyElement {
    let history = app.history();

    let mut section = div()
        .id("history-list")
        .debug_selector(|| "history-list".to_owned())
        .w_full()
        .flex()
        .flex_col();

    if history.is_empty() {
        section = section.child(history_state_row(
            "history-empty",
            i18n::t(Key::SidebarNoHistory),
        ));
    } else if navigation.history().is_empty() {
        section = section.child(history_state_row(
            "history-no-matches",
            i18n::t(Key::CommonNoMatches),
        ));
    } else {
        let rows = navigation.history_rows();
        let list_state = navigation.history_scroll();
        let built = navigation.rows_built_counter();
        let row_state = state.clone();
        let list_shell = shell;
        section = section.child(
            list(list_state, move |index, _window, cx| {
                let app = row_state.read(cx);
                let history = app.history();
                let Some(row) = rows.get(index) else {
                    return div().into_any_element();
                };
                let Some(entry) = history.entries.get(row.index) else {
                    return div().into_any_element();
                };
                built.set(built.get() + 1);
                // The 2 px separation lives inside each measured item, since
                // the list has no row gap of its own.
                div()
                    .w_full()
                    .pb(space::S2)
                    .child(history_row(
                        row_state.clone(),
                        list_shell.clone(),
                        entry,
                        row.linked_name.as_deref(),
                        app.selected_history() == Some(entry.id),
                    ))
                    .into_any_element()
            })
            .w_full()
            // The list grows with its rows up to a bounded height and scrolls
            // past it; the pinned band repeats the cap for the same reason.
            .max_h(HISTORY_LIST_MAX)
            .with_sizing_behavior(ListSizingBehavior::Infer),
        );
    }

    section.into_any_element()
}

fn history_row(
    state: Entity<AppState>,
    shell: gpui::WeakEntity<super::AppShell>,
    entry: &HistoryEntry,
    linked_name: Option<&str>,
    selected: bool,
) -> AnyElement {
    use posthaste_core::history::HistoryOutcome;

    let id = format!("history-row-{}", entry.id);
    let selector = id.clone();
    let method_slot_selector = format!("history-method-slot-{}", entry.id);
    let method_selector = format!("history-method-{}", entry.id);
    let status_selector = format!("history-status-{}", entry.id);
    // The row is a hover group so its delete control appears only while the
    // pointer is on the row.
    let group = SharedString::from(id.clone());
    let press_shell = shell.clone();
    let row_shell = shell;
    let prefetch_state = state.clone();
    let delete_state = state;
    let row_id = entry.id;
    let (label, color) = match &entry.outcome {
        HistoryOutcome::Response(response) if response.status < 400 => {
            (response.status.to_string(), theme::status::success())
        }
        HistoryOutcome::Response(response) => {
            (response.status.to_string(), theme::status::danger())
        }
        HistoryOutcome::Session(session) => {
            use posthaste_core::history::SessionEnd;
            let color = match &session.end {
                SessionEnd::Closed { .. } => theme::status::success(),
                SessionEnd::Abnormal { .. } => theme::status::danger(),
                SessionEnd::Cancelled => theme::text::tertiary(),
            };
            (crate::history::outcome_label(&entry.outcome), color)
        }
        HistoryOutcome::Failed { .. } => (
            i18n::t(Key::HistoryFailed).to_owned(),
            theme::status::danger(),
        ),
        HistoryOutcome::Cancelled => (
            i18n::t(Key::HistoryCancelled).to_owned(),
            theme::text::tertiary(),
        ),
    };
    // The path identifies the endpoint, so it keeps its tail when the row is
    // narrow and the origin ellipsizes into whatever space is left. The whole
    // URL is one hover away.
    let (origin, path) = split_url(&entry.request.url);
    let origin = origin.to_owned();
    let path = tail_chars(path, URL_PATH_CHARS);
    let full_url = entry.request.url.clone();
    let menu_url = entry.request.url.clone();
    // A run that still links to its saved request shows that request's current
    // name, so a rename after the send is reflected here. The name stays quiet
    // beside the timestamp: a run is identified by its request, not by which
    // saved file happened to produce it.
    let linked_name = linked_name.map(str::to_owned);
    let duration = format_duration(entry.duration());
    let duration_exact = format_duration_exact(entry.duration());
    let timestamp = format_timestamp_ms(entry.timestamp_ms);
    let accent = theme::protocol_accent(entry.request.protocol, entry.request.method);
    let (rest, hovered) = super::ui::row_backgrounds_for(selected, accent);

    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector.clone())
        .group(group.clone())
        .w_full()
        .flex()
        .flex_col()
        .gap(space::S2)
        .px(space::S8)
        .py(space::S4)
        .rounded(radius::ROW)
        .border_l(px(2.))
        .border_color(if selected {
            accent
        } else {
            theme::interaction::transparent()
        })
        .bg(rest)
        .cursor_pointer()
        .hover(move |style| style.bg(hovered))
        // Hovering warms the one full-entry read; a click that follows joins
        // it or finds the cached body instead of reading again.
        .on_hover(move |hovered, _, cx| {
            if *hovered {
                prefetch_state.update(cx, |state, cx| state.prefetch_history(row_id, cx));
            }
        })
        .on_click(move |_, _, cx| {
            if let Some(shell) = row_shell.upgrade() {
                shell.update(cx, |shell, cx| shell.select_history(row_id, cx));
            }
        })
        // A right press opens the entry's menu without selecting it. The
        // pointer is clamped against the same entries the menu paints.
        .on_mouse_down(MouseButton::Right, move |event, window, cx| {
            cx.stop_propagation();
            let Some(shell) = press_shell.upgrade() else {
                return;
            };
            let pointer = event.position;
            let focus = shell.update(cx, |shell, cx| {
                let menu = context_menu::size(&super::history_menu_entries(
                    press_shell.clone(),
                    row_id,
                    &menu_url,
                ));
                let position =
                    context_menu::clamped_position(pointer, menu, window.viewport_size());
                shell.open_history_menu(row_id, menu_url.clone(), position, cx)
            });
            window.focus(&focus);
        })
        .child(history_title(entry.id, linked_name.as_deref(), timestamp))
        .child(
            div()
                .flex()
                .items_center()
                .gap(space::S8)
                .children(
                    selected.then(|| selection_marker(format!("history-selected-{}", entry.id))),
                )
                .child(
                    sidebar_meta_column()
                        .debug_selector(move || method_slot_selector.clone())
                        .justify_start()
                        .child(
                            (if selected {
                                super::ui::protocol_label_selected(
                                    entry.request.protocol,
                                    entry.request.method,
                                )
                            } else {
                                super::ui::protocol_label(
                                    entry.request.protocol,
                                    entry.request.method,
                                )
                            })
                            .debug_selector(move || method_selector.clone())
                            .text_role(type_role::MICRO_STRONG),
                        ),
                )
                .child(
                    div()
                        .debug_selector(move || status_selector.clone())
                        .text_role(type_role::MICRO_STRONG)
                        .text_color(color)
                        .child(label),
                )
                .child(div().flex_1())
                .child(
                    // The row shows the duration in its largest readable unit;
                    // hovering states the recorded millisecond count.
                    div()
                        .id(SharedString::from(format!("history-duration-{}", entry.id)))
                        .debug_selector({
                            let selector = format!("history-duration-{}", entry.id);
                            move || selector.clone()
                        })
                        .text_role_numeric(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .min_w(layout::READOUT_DURATION_COMPACT)
                        .text_align(TextAlign::Right)
                        .tooltip(move |_, cx| {
                            cx.new(|_| super::ui::TextTooltip::new(duration_exact.clone()))
                                .into()
                        })
                        .child(duration),
                )
                .child(history_delete_button(delete_state, row_id, group)),
        )
        .child(history_url_line(entry.id, full_url, origin, path))
        .into_any_element()
}

/// The timestamp heads the row: it names the run, and the linked request
/// follows it as the quieter half of that title.
fn history_title(entry_id: HistoryId, linked_name: Option<&str>, timestamp: String) -> AnyElement {
    let linked_name = linked_name.map(str::to_owned);
    div()
        .flex()
        .items_center()
        .gap(space::S6)
        .child(
            div()
                .flex_none()
                .text_role(type_role::MICRO)
                .text_color(theme::text::secondary())
                .child(timestamp),
        )
        .children(linked_name.map(|name| {
            let name_selector = format!("history-linked-name-{entry_id}");
            // Same quiet dot that separates a count from the label it
            // describes.
            div()
                .id(SharedString::from(name_selector.clone()))
                .debug_selector(move || name_selector.clone())
                .flex_1()
                .flex()
                .items_center()
                .gap(space::S6)
                .min_w(px(0.))
                .child(
                    div()
                        .flex_none()
                        .w(px(3.))
                        .h(px(3.))
                        .rounded(px(1.5))
                        .bg(theme::text::tertiary()),
                )
                .child(super::ui::clipped_label(
                    div()
                        .min_w(px(0.))
                        .text_ellipsis()
                        .text_role(type_role::SIDEBAR_ITEM)
                        .text_color(theme::text::primary()),
                    SharedString::from(format!("history-linked-text-{entry_id}")),
                    name,
                    type_role::SIDEBAR_ITEM,
                ))
        }))
        .into_any_element()
}

fn history_url_line(
    entry_id: HistoryId,
    full_url: String,
    origin: String,
    path: String,
) -> AnyElement {
    div()
        .id(SharedString::from(format!("history-url-{entry_id}")))
        .debug_selector({
            let selector = format!("history-url-{entry_id}");
            move || selector.clone()
        })
        .flex()
        .items_center()
        .min_w(px(0.))
        .overflow_hidden()
        .text_role(type_role::CODE_COMPACT)
        .text_color(theme::text::secondary())
        .tooltip(move |_, cx| {
            cx.new(|_| UrlTooltip {
                url: full_url.clone(),
            })
            .into()
        })
        .child(div().flex_1().min_w(px(0.)).text_ellipsis().child(origin))
        .children((!path.is_empty()).then(|| div().flex_none().child(path)))
        .into_any_element()
}

/// The per-row delete control. It appears while the pointer is on the row and
/// stops its own click so deleting does not also select the entry.
fn history_delete_button(
    state: Entity<AppState>,
    id: HistoryId,
    group: SharedString,
) -> AnyElement {
    let selector = format!("history-delete-{id}");
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(layout::SIDEBAR_ROW_ACTION)
        .h(layout::SIDEBAR_ROW_ACTION)
        .rounded(radius::ROW)
        .cursor_pointer()
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .opacity(0.)
        .group_hover(group, |style| style.opacity(1.))
        .hover(|style| {
            style
                .bg(theme::status::danger_subtle())
                .text_color(theme::status::danger())
        })
        .child("×")
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            state.update(cx, |state, cx| state.delete_history(id, cx));
        })
        .into_any_element()
}

/// Characters of a URL path kept when the row is narrow.
const URL_PATH_CHARS: usize = 30;

/// Splits a URL into its origin (`scheme://host`) and the rest (`/path?query`).
/// A URL without a scheme or without a slash after the host has no path part.
fn split_url(url: &str) -> (&str, &str) {
    let after_scheme = url.find("://").map_or(0, |index| index + 3);
    match url[after_scheme..].find('/') {
        Some(offset) => url.split_at(after_scheme + offset),
        None => (url, ""),
    }
}

/// Keeps the last `max_chars` characters, where a URL's endpoint lives, and
/// marks the dropped head with an ellipsis.
fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let start = text
        .char_indices()
        .nth(count - max_chars)
        .map(|(index, _)| index)
        .unwrap_or(0);
    format!("…{}", &text[start..])
}

/// Hover text for a history row's URL, which the row may have clipped.
struct UrlTooltip {
    url: String,
}

impl gpui::Render for UrlTooltip {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div()
            .max_w(px(420.))
            .px(space::S8)
            .py(space::S6)
            .rounded(radius::ROW)
            .border_1()
            .border_color(theme::border::default())
            .bg(theme::surface::raised())
            .text_role(type_role::MICRO)
            .text_color(theme::text::primary())
            .child(self.url.clone())
    }
}

/// One dot of the `⋮` menu control. Drawing the dots instead of using a glyph
/// keeps the control identical in every font fallback.
fn menu_dot() -> AnyElement {
    div()
        .w(px(2.))
        .h(px(2.))
        .rounded(px(1.))
        .bg(theme::text::secondary())
        .into_any_element()
}

/// The trailing `⋮` control that opens a row's action menu. It stays visible so
/// rename and delete are discoverable without hovering the row.
fn row_menu_button(
    shell: gpui::WeakEntity<super::AppShell>,
    id: SharedString,
    target: RowMenuTarget,
) -> AnyElement {
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex_none()
        .ml(space::S6)
        .flex()
        .items_center()
        .justify_center()
        .w(layout::SIDEBAR_ROW_ACTION)
        .h(layout::SIDEBAR_ROW_ACTION)
        .rounded(radius::ROW)
        .cursor_pointer()
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(2.))
                .child(menu_dot())
                .child(menu_dot())
                .child(menu_dot()),
        )
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            if let Some(shell) = shell.upgrade() {
                let focus = shell.update(cx, |shell, cx| shell.toggle_row_menu(target.clone(), cx));
                if let Some(focus) = focus {
                    window.focus(&focus);
                }
            }
        })
        .into_any_element()
}

/// The Collections header's plus control.
///
/// It owns the anchored menu, so the menu is drawn by the same element that
/// toggles it and nothing else has to know where the button sits. The menu is
/// the one place that answers "how does a collection arrive": imported from a
/// file, or created empty and renamed in place.
fn collections_menu_control(
    shell: gpui::WeakEntity<super::AppShell>,
    menu_open: bool,
    menu_focus: Option<&FocusHandle>,
    importing: bool,
    available: bool,
    curl: Option<CurlImportPanel<'_>>,
) -> AnyElement {
    let click_shell = shell.clone();
    let button = div()
        .id("sidebar-new-collection")
        .debug_selector(|| "sidebar-new-collection".to_owned())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(24.))
        .h(px(24.))
        .rounded(radius::ROW)
        .cursor_pointer()
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .active(|style| style.bg(theme::interaction::pressed_wash()))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            if let Some(shell) = click_shell.upgrade() {
                let focus = shell.update(cx, |shell, cx| shell.toggle_collections_menu(cx));
                if let Some(focus) = focus {
                    window.focus(&focus);
                }
            }
        })
        .child(
            svg()
                .path(assets::PLUS)
                .w(px(12.))
                .h(px(12.))
                .text_color(theme::text::secondary()),
        );

    let menu =
        menu_open.then(|| collections_menu_panel(shell.clone(), menu_focus, importing, available));
    let curl_panel = curl.map(|curl| curl_import_panel(shell, curl, importing, available));

    div()
        .relative()
        .flex()
        .flex_col()
        .child(button)
        .children(menu)
        .children(curl_panel)
        .into_any_element()
}

/// The editors and collection picker the cURL panel renders. They live in
/// [`AppState`] so a cancelled draft survives closing the panel.
struct CurlImportPanel<'a> {
    name: &'a Entity<TextInput>,
    request_name: &'a Entity<TextInput>,
    text: &'a Entity<TextArea>,
    has_text: bool,
    /// The selected destination collection; `None` creates a new one.
    target: Option<String>,
    target_menu_open: bool,
    /// The widest the panel may grow before it leaves the card: the card's
    /// width less its horizontal padding. Measured here because the anchor's
    /// own wrapper is only as wide as the plus button.
    content_width: Pixels,
    /// Every collection as `(id, name)`, in sidebar order.
    collections: Vec<(String, String)>,
}

/// The anchored menu of the ways a collection arrives.
///
/// Import is unavailable while an import is in flight or no workspace is
/// loaded; creating an empty collection stays available, so the menu keeps its
/// height and the row still reads as the entry point.
fn collections_menu_panel(
    shell: gpui::WeakEntity<super::AppShell>,
    focus: Option<&FocusHandle>,
    importing: bool,
    available: bool,
) -> AnyElement {
    let new_shell = shell.clone();
    let import_shell = shell.clone();
    let curl_shell = shell.clone();
    let escape_shell = shell;
    let import_enabled = available && !importing;
    let import_item = if import_enabled {
        menu_action(
            SharedString::from("collections-menu-import"),
            i18n::t(Key::SidebarImportFromFile),
            false,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = import_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.choose_import_file(cx));
                }
            },
        )
    } else {
        menu_action_disabled(
            SharedString::from("collections-menu-import"),
            i18n::t(Key::SidebarImportFromFile),
        )
    };
    let curl_item = if import_enabled {
        menu_action(
            SharedString::from("collections-menu-curl"),
            i18n::t(Key::SidebarFromCurlText),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = curl_shell.upgrade() {
                    let focus = shell.update(cx, |shell, cx| shell.open_curl_import(cx));
                    window.focus(&focus);
                }
            },
        )
    } else {
        menu_action_disabled(
            SharedString::from("collections-menu-curl"),
            i18n::t(Key::SidebarFromCurlText),
        )
    };
    let panel = div()
        .absolute()
        .top(layout::ROW)
        .right(px(0.))
        .w(px(168.))
        .id("collections-menu-panel")
        .debug_selector(|| "collections-menu-panel".to_owned())
        .key_context("CollectionsMenu")
        .p(space::S4)
        .flex()
        .flex_col()
        .gap(px(2.))
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        .on_click(|_, _, cx| cx.stop_propagation())
        .occlude()
        .on_key_down(move |event, _, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                if let Some(shell) = escape_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.close_collections_menu(cx));
                }
            }
        })
        .child(import_item)
        .child(curl_item)
        .child(menu_action(
            SharedString::from("collections-menu-new"),
            i18n::t(Key::SidebarNewCollection),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                create_collection_action(new_shell.clone(), window, cx);
            },
        ));
    let panel = match focus {
        Some(focus) => panel.track_focus(focus),
        None => panel,
    };
    gpui::deferred(panel).with_priority(10).into_any_element()
}

/// The cURL text panel anchored under the Collections header.
///
/// Import is a button rather than Enter because the command editor needs
/// newlines; the draft is kept when the panel closes, so Cancel is safe.
fn curl_import_panel(
    shell: gpui::WeakEntity<super::AppShell>,
    view: CurlImportPanel<'_>,
    importing: bool,
    available: bool,
) -> AnyElement {
    let submit_shell = shell.clone();
    let cancel_shell = shell.clone();
    let escape_shell = shell.clone();
    let selector_shell = shell.clone();
    let outside_shell = shell.clone();
    let can_import = available && !importing && view.has_text;
    let target_label = view
        .target
        .as_deref()
        .and_then(|slug| {
            view.collections
                .iter()
                .find(|(id, _)| id == slug)
                .map(|(_, name)| name.clone())
        })
        .unwrap_or_else(|| i18n::t(Key::SidebarNewCollection).to_owned());

    let mut submit = accent_button(
        SharedString::from("curl-import-submit"),
        i18n::t(Key::SidebarImport),
        theme::accent::base(),
    )
    .debug_selector(|| "curl-import-submit".to_owned());
    if can_import {
        submit = submit.on_click(move |_, _, cx| {
            cx.stop_propagation();
            if let Some(shell) = submit_shell.upgrade() {
                shell.update(cx, |shell, cx| shell.import_curl_text(cx));
            }
        });
    } else {
        submit = submit.opacity(0.45).cursor_default();
    }

    let cancel = overlay_button(
        SharedString::from("curl-import-cancel"),
        i18n::t(Key::CommonCancel),
    )
    .debug_selector(|| "curl-import-cancel".to_owned())
    .on_click(move |_, window, cx| {
        cx.stop_propagation();
        if let Some(shell) = cancel_shell.upgrade() {
            shell.update(cx, |shell, cx| {
                shell.close_curl_import_and_focus_editor(window, cx)
            });
        }
    });

    let panel =
        div()
            .absolute()
            .top(layout::ROW)
            .right(px(0.))
            .w(px(248.))
            // A narrow sidebar caps the panel at the card's content width, so
            // its fields never run past the card's edge.
            .max_w(view.content_width)
            .id("curl-import-panel")
            .debug_selector(|| "curl-import-panel".to_owned())
            .key_context("CurlImport")
            .p(space::S8)
            .flex()
            .flex_col()
            .gap(space::S6)
            .rounded(radius::OVERLAY)
            .bg(theme::surface::overlay())
            .border_1()
            .border_color(theme::border::default())
            .on_click(|_, _, cx| cx.stop_propagation())
            .occlude()
            .on_mouse_down_out(move |event, _, cx| {
                if event.button != MouseButton::Right {
                    return;
                }
                if let Some(shell) = outside_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.close_curl_import(cx));
                }
            })
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if let Some(shell) = escape_shell.upgrade() {
                        shell.update(cx, |shell, cx| {
                            if shell.state.read(cx).curl_import_target_menu_open() {
                                shell.close_curl_import_target_menu(cx);
                            } else {
                                shell.close_curl_import_and_focus_editor(window, cx);
                            }
                        });
                    }
                }
            })
            .child(
                div()
                    .text_role(type_role::ACTION)
                    .text_color(theme::text::primary())
                    .child(i18n::t(Key::SidebarFromCurl)),
            )
            .child(
                div()
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::SidebarCollections)),
            )
            .child(curl_target_select(selector_shell, target_label))
            .children(view.target_menu_open.then(|| {
                curl_target_menu(shell.clone(), &view.collections, view.target.as_deref())
            }))
            .children(view.target.is_none().then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(space::S6)
                    .child(
                        div()
                            .text_role(type_role::MICRO)
                            .text_color(theme::text::tertiary())
                            .child(i18n::t(Key::PlaceholderCollectionName)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "curl-import-name".to_owned())
                            .flex()
                            .child(view.name.clone()),
                    )
            }))
            .child(
                div()
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::PlaceholderRequestName)),
            )
            .child(
                div()
                    .debug_selector(|| "curl-import-request-name".to_owned())
                    .flex()
                    .child(view.request_name.clone()),
            )
            .child(
                div()
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::SidebarCommands)),
            )
            .child(
                div()
                    .debug_selector(|| "curl-import-text".to_owned())
                    .h(px(150.))
                    .flex()
                    .flex_col()
                    .child(view.text.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(space::S8)
                    .child(
                        div()
                            .text_role(type_role::MICRO)
                            .text_color(theme::text::tertiary())
                            .child(i18n::t(Key::SidebarEscCloses)),
                    )
                    .child(div().flex().gap(space::S6).child(cancel).child(submit)),
            );

    gpui::deferred(panel).with_priority(10).into_any_element()
}

/// The destination selector opens the collection menu; its label names the
/// current target, or the collection the import will create.
fn curl_target_select(
    shell: gpui::WeakEntity<super::AppShell>,
    target_label: String,
) -> AnyElement {
    div()
        .id("curl-import-target")
        .debug_selector(|| "curl-import-target".to_owned())
        .flex()
        .items_center()
        .justify_between()
        .gap(space::S6)
        .h(layout::CONTROL)
        .px(space::S12)
        .rounded(radius::CONTROL)
        .cursor_pointer()
        .bg(theme::interaction::rest_wash())
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .active(|style| style.bg(theme::interaction::pressed_wash()))
        .text_role(type_role::CONTROL)
        .text_color(theme::text::primary())
        .child(super::ui::clipped_label(
            div().min_w(px(0.)).overflow_hidden().text_ellipsis(),
            "curl-import-target-label",
            target_label,
            type_role::CONTROL,
        ))
        .child("▾")
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            if let Some(shell) = shell.upgrade() {
                shell.update(cx, |shell, cx| shell.toggle_curl_import_target_menu(cx));
            }
        })
        .into_any_element()
}

/// Every loaded collection as a curl-import destination: its id and display
/// name, in workspace order.
fn curl_import_targets(workspace: &WorkspaceState) -> Vec<(String, String)> {
    workspace
        .collections
        .iter()
        .map(|entry| (entry.collection.id.clone(), entry.collection.name.clone()))
        .collect()
}

/// The cURL panel's destination list: a new collection or one that exists.
fn curl_target_menu(
    shell: gpui::WeakEntity<super::AppShell>,
    collections: &[(String, String)],
    selected: Option<&str>,
) -> AnyElement {
    let new_shell = shell.clone();
    let rows = std::iter::once(curl_target_row(
        SharedString::from("curl-import-target-new"),
        i18n::t(Key::SidebarNewCollection).to_owned(),
        selected.is_none(),
        move |_, _, cx| {
            cx.stop_propagation();
            if let Some(shell) = new_shell.upgrade() {
                shell.update(cx, |shell, cx| shell.set_curl_import_target(None, cx));
            }
        },
    ))
    .chain(collections.iter().map(|(id, name)| {
        let row_shell = shell.clone();
        let target = Some(id.clone());
        curl_target_row(
            SharedString::from(format!("curl-import-target-{id}")),
            name.clone(),
            selected == Some(id.as_str()),
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = row_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.set_curl_import_target(target.clone(), cx);
                    });
                }
            },
        )
    }));

    div()
        .id("curl-import-target-menu")
        .debug_selector(|| "curl-import-target-menu".to_owned())
        .flex()
        .flex_col()
        .gap(px(2.))
        .max_h(px(180.))
        .overflow_y_scroll()
        .p(space::S4)
        .rounded(radius::ROW)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::subtle())
        .child(div().flex().flex_col().gap(px(2.)).children(rows))
        .into_any_element()
}

/// One destination row. The selected row keeps primary text and a check so
/// the current target stays visible while the list is open.
fn curl_target_row(
    id: SharedString,
    label: String,
    selected: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let selector = id.to_string();
    let label_id = SharedString::from(format!("{id}-label"));
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .h(px(24.))
        .w_full()
        .px(space::S6)
        .flex()
        .items_center()
        .gap(space::S6)
        .rounded(radius::ROW)
        .cursor_pointer()
        .text_role(type_role::MICRO)
        .text_color(if selected {
            theme::text::primary()
        } else {
            theme::text::secondary()
        })
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .child(div().w(px(12.)).child(if selected { "✓" } else { "" }))
        .child(super::ui::clipped_label(
            div().min_w(px(0.)).overflow_hidden().text_ellipsis(),
            label_id,
            label,
            type_role::MICRO,
        ))
        .on_click(on_click)
        .into_any_element()
}

/// The confirmation shown before an export opens the save dialog.
///
/// The file is plain text, and headers and auth values can carry credentials,
/// so the warning is stated before any path is chosen.
pub(crate) fn export_confirm_modal(
    widgets: &crate::shell_widgets::ShellWidgets,
    shell: Entity<super::AppShell>,
    app: &AppState,
) -> AnyElement {
    let Some(slug) = widgets.export_target() else {
        return div().into_any_element();
    };
    let name = app
        .workspace()
        .collection(slug)
        .map(|entry| entry.collection.name.clone())
        .unwrap_or_else(|| slug.to_owned());
    let format = app.export_format();
    let focus = widgets.export_focus.clone();

    let dismiss_shell = shell.clone();
    let dismiss = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
        dismiss_shell.update(cx, |shell, cx| {
            shell.cancel_export(cx);
            let state = shell.state.clone();
            state.update(cx, |state, cx| state.focus_active_editor(window, cx));
        });
    });
    let cancel = dismiss.clone();

    let mut dialog = super::ui::modal(
        "export-confirm",
        crate::metrics::modal::STANDARD,
        move |window, cx| dismiss(window, cx),
    )
    .title(format.confirm_prompt(&name))
    .subtitle(i18n::t(format.warning()))
    .subtitle_color(theme::status::danger())
    .subtitle_selector("export-warning")
    .body(div().h(px(1.)).bg(theme::border::subtle()));

    if let Some(focus) = focus {
        dialog = dialog.focus(&focus);
    }

    let choose_shell = shell;
    dialog
        .actions(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(space::S8)
                .child(
                    super::ui::overlay_button("export-cancel", i18n::t(Key::CommonCancel))
                        .debug_selector(|| "export-cancel".to_owned())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            (cancel)(window, cx);
                        }),
                )
                .child(
                    super::ui::overlay_button(
                        "export-choose-path",
                        i18n::t(Key::SidebarChooseFile),
                    )
                    .debug_selector(|| "export-choose-path".to_owned())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        choose_shell.update(cx, |shell, cx| shell.choose_export_path(cx));
                    }),
                ),
        )
        .into_any_element()
}

fn row_menu_panel(
    shell: gpui::WeakEntity<super::AppShell>,
    target: RowMenuTarget,
    focus: Option<&FocusHandle>,
    items: Vec<AnyElement>,
) -> AnyElement {
    let outside_shell = shell.clone();
    let outside_target = target.clone();
    let escape_shell = shell;
    let escape_target = target;

    let panel = div()
        .absolute()
        .top(layout::ROW)
        .right(space::S4)
        .w(px(168.))
        .id("row-menu-panel")
        .debug_selector(|| "row-menu-panel".to_owned())
        .key_context("RowMenu")
        .p(space::S4)
        .flex()
        .flex_col()
        .gap(px(2.))
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        // A click inside the menu belongs to the menu, not to the row beneath
        // it or the shell's dismissal pass. The menu also occludes the mouse, so
        // its padding presses do not reach the row underneath.
        .on_click(|_, _, cx| cx.stop_propagation())
        .occlude()
        // Only right clicks need this: the root view already dismisses the menu
        // on a left click, and closing here on left mouse-down would race the
        // row's `⋮` toggle, which closes and then immediately reopens a menu
        // that the dismissal pass had already cleared.
        .on_mouse_down_out(move |event, _, cx| {
            if event.button != MouseButton::Right {
                return;
            }
            if let Some(shell) = outside_shell.upgrade() {
                shell.update(cx, |shell, cx| {
                    if shell.widgets().row_menu() == Some(&outside_target) {
                        shell.close_row_menu(cx);
                    }
                });
            }
        })
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                if let Some(shell) = escape_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        if shell.widgets().row_menu() == Some(&escape_target) {
                            shell.close_row_menu(cx);
                            let state = shell.state.clone();
                            state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                        }
                    });
                }
            }
        })
        .children(items);

    let panel = match focus {
        Some(focus) => panel.track_focus(focus),
        None => panel,
    };

    gpui::deferred(panel).with_priority(10).into_any_element()
}

/// The bulk action menu anchored to the right-clicked row. It carries the
/// snapshot taken when the menu opened, so its labels and targets cannot drift
/// if the selection changes while the menu is visible.
fn bulk_row_menu_panel(
    shell: gpui::WeakEntity<super::AppShell>,
    menu: &BulkRowMenu,
    focus: Option<&FocusHandle>,
) -> AnyElement {
    let anchor = menu.anchor.clone();
    let outside_shell = shell.clone();
    let outside_anchor = anchor.clone();
    let escape_shell = shell.clone();
    let escape_anchor = anchor.clone();
    let move_shell = shell.clone();
    let move_anchor = menu.anchor.clone();
    let move_targets = menu.targets.clone();
    let move_count = menu.selected_count;
    let delete_shell = shell.clone();
    let delete_anchor = menu.anchor.clone();
    let delete_targets = menu.targets.clone();
    let delete_count = menu.selected_count;

    let items = vec![
        menu_action(
            SharedString::from("bulk-move-items".to_owned()),
            i18n::msg(
                MessageKey::BulkMoveItems,
                &[&counted::items(menu.selected_count)],
            ),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = move_shell.upgrade() {
                    let focus = shell.update(cx, |shell, cx| {
                        shell.open_bulk_move_picker(
                            move_anchor.clone(),
                            move_targets.clone(),
                            move_count,
                            cx,
                        )
                    });
                    window.focus(&focus);
                }
            },
        ),
        menu_action(
            SharedString::from("bulk-delete-items".to_owned()),
            i18n::msg(
                MessageKey::BulkDeleteItems,
                &[&counted::items(menu.selected_count)],
            ),
            true,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = delete_shell.upgrade() {
                    let focus = shell.update(cx, |shell, cx| {
                        shell.request_bulk_delete(delete_anchor.clone(), delete_targets.clone(), cx)
                    });
                    window.focus(&focus);
                }
            },
        ),
    ];
    let _ = delete_count;

    let panel = div()
        .absolute()
        .top(layout::ROW)
        .right(space::S4)
        .w(px(168.))
        .id("bulk-row-menu-panel")
        .debug_selector(|| "bulk-row-menu-panel".to_owned())
        .key_context("RowMenu")
        .p(space::S4)
        .flex()
        .flex_col()
        .gap(px(2.))
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        .on_click(|_, _, cx| cx.stop_propagation())
        .occlude()
        .on_mouse_down_out(move |event, _, cx| {
            if event.button != MouseButton::Right {
                return;
            }
            if let Some(shell) = outside_shell.upgrade() {
                shell.update(cx, |shell, cx| {
                    if shell.widgets().bulk_row_menu().map(|menu| &menu.anchor)
                        == Some(&outside_anchor)
                    {
                        shell.close_row_menu(cx);
                    }
                });
            }
        })
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                if let Some(shell) = escape_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        if shell.widgets().bulk_row_menu().map(|menu| &menu.anchor)
                            == Some(&escape_anchor)
                        {
                            shell.close_row_menu(cx);
                            let state = shell.state.clone();
                            state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                        }
                    });
                }
            }
        })
        .children(items);

    let panel = match focus {
        Some(focus) => panel.track_focus(focus),
        None => panel,
    };

    gpui::deferred(panel).with_priority(10).into_any_element()
}

/// The destination a target currently sits in, for the picker's current-parent
/// markers. `None` when the target no longer resolves.
fn move_target_destination(
    workspace: &WorkspaceState,
    target: &MoveTarget,
) -> Option<MoveDestination> {
    match target {
        MoveTarget::Request { slug, id } => workspace
            .request_entry(slug, *id)
            .map(|request| MoveDestination::new(slug.clone(), request.folder_id())),
        MoveTarget::Folder { slug, id } => workspace
            .folder(slug, *id)
            .map(|folder| MoveDestination::new(slug.clone(), folder.parent_id)),
    }
}

/// The destination picker for **Move to…**, floated below its row.
///
/// Every collection is listed with its folders in tree order, with the anchor
/// row's collection first, so a request or folder can move between collections
/// as well as inside its own. Selected folders and their subtrees are omitted
/// so nothing can move inside itself. A destination that is the current parent
/// of any selected item carries a marker; a bulk destination that is the
/// current parent of every selected item is disabled because it would change
/// nothing.
fn move_picker_panel(
    shell: gpui::WeakEntity<super::AppShell>,
    state: &MovePickerState,
    workspace: &WorkspaceState,
    focus: Option<&FocusHandle>,
) -> AnyElement {
    if state.targets.is_empty() {
        return div().into_any_element();
    }
    let parents: Vec<Option<MoveDestination>> = state
        .targets
        .iter()
        .map(|target| move_target_destination(workspace, target))
        .collect();
    let any_at = |destination: &MoveDestination| {
        parents
            .iter()
            .any(|parent| parent.as_ref() == Some(destination))
    };
    let all_at = |destination: &MoveDestination| {
        !parents.is_empty()
            && parents
                .iter()
                .all(|parent| parent.as_ref() == Some(destination))
    };
    let mut omitted: std::collections::HashMap<String, HashSet<FolderId>> =
        std::collections::HashMap::new();
    for target in &state.targets {
        if let MoveTarget::Folder { slug, id } = target
            && let Some(entry) = workspace.collection(slug)
        {
            omitted
                .entry(slug.clone())
                .or_default()
                .extend(entry.folder_subtree_ids(*id));
        }
    }
    let empty = HashSet::new();

    let mut order: Vec<&posthaste_core::storage::LoadedCollection> =
        workspace.collections.iter().collect();
    if let Some(index) = order
        .iter()
        .position(|entry| entry.collection.id.as_str() == state.anchor.slug())
    {
        let first = order.remove(index);
        order.insert(0, first);
    }

    let mut rows: Vec<AnyElement> = Vec::new();
    for entry in order {
        let slug = entry.collection.id.as_str();
        let root = MoveDestination::new(slug, None);
        rows.push(move_collection_row(
            shell.clone(),
            slug,
            &entry.collection.name,
            state.anchor.slug() == slug,
            any_at(&root),
            state.bulk && all_at(&root),
        ));
        push_move_destinations(
            &mut rows,
            &shell,
            slug,
            entry,
            None,
            1,
            omitted.get(slug).unwrap_or(&empty),
            &parents,
            state.bulk,
        );
    }

    let title = if state.bulk {
        i18n::msg(
            MessageKey::BulkMoveItems,
            &[&counted::items(state.selected_count)],
        )
    } else {
        i18n::t(Key::SidebarMoveTo).to_owned()
    };
    let escape_shell = shell;
    let panel = div()
        .absolute()
        .top(layout::ROW)
        .right(space::S4)
        .w(px(232.))
        // A narrow sidebar caps the picker at the card's content width.
        .max_w(relative(1.))
        .max_h(px(280.))
        .id("move-picker")
        .debug_selector(|| "move-picker".to_owned())
        .key_context("MovePicker")
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.))
        .p(space::S4)
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        // A click inside the picker belongs to the picker, not to the row
        // beneath it or the shell's dismissal pass.
        .on_click(|_, _, cx| cx.stop_propagation())
        .occlude()
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                if let Some(shell) = escape_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.close_move_picker(cx);
                        let state = shell.state.clone();
                        state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                    });
                }
            }
        })
        .child(
            div()
                .flex_none()
                .px(space::S6)
                .py(space::S4)
                .text_role(type_role::MICRO)
                .text_color(theme::text::tertiary())
                .child(title),
        )
        .children(rows);

    let panel = match focus {
        Some(focus) => panel.track_focus(focus),
        None => panel,
    };
    gpui::deferred(panel).with_priority(10).into_any_element()
}

/// One collection heading in the picker. Choosing it moves the item to that
/// collection's root; the source collection keeps the `move-root` selector.
fn move_collection_row(
    shell: gpui::WeakEntity<super::AppShell>,
    slug: &str,
    name: &str,
    source: bool,
    current: bool,
    disabled: bool,
) -> AnyElement {
    let selector = if source {
        "move-root".to_owned()
    } else {
        format!("move-{slug}-root")
    };
    let row_shell = shell;
    let destination = MoveDestination::new(slug, None);
    let label = name.to_owned();
    let label_id = SharedString::from(format!("{selector}-label"));

    let row = div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex()
        .items_center()
        .gap(space::S6)
        .h(px(28.))
        .px(space::S6)
        .rounded(radius::ROW)
        .text_role(type_role::MICRO)
        .text_color(if disabled {
            theme::text::tertiary()
        } else {
            theme::text::secondary()
        });
    let row = if disabled {
        row
    } else {
        row.cursor_pointer()
            .hover(|style| style.bg(theme::interaction::hover_wash()))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = row_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.confirm_move(destination.clone(), cx);
                    });
                }
            })
    };
    row.child(super::ui::clipped_label(
        div().flex_1().min_w(px(0.)).text_ellipsis(),
        label_id,
        label,
        type_role::MICRO,
    ))
    .children(current.then(move_current_marker))
    .into_any_element()
}

/// Appends `parent`'s child folders and their descendants in tree order.
#[allow(clippy::too_many_arguments)]
fn push_move_destinations(
    rows: &mut Vec<AnyElement>,
    shell: &gpui::WeakEntity<super::AppShell>,
    slug: &str,
    entry: &posthaste_core::storage::LoadedCollection,
    parent: Option<FolderId>,
    depth: usize,
    omitted: &HashSet<FolderId>,
    parents: &[Option<MoveDestination>],
    bulk: bool,
) {
    for folder in entry.folder_children(parent) {
        if omitted.contains(&folder.id) {
            continue;
        }
        let destination = MoveDestination::new(slug, Some(folder.id));
        let current = parents
            .iter()
            .any(|parent| parent.as_ref() == Some(&destination));
        let all_here = !parents.is_empty()
            && parents
                .iter()
                .all(|parent| parent.as_ref() == Some(&destination));
        rows.push(move_destination_row(
            shell.clone(),
            slug,
            folder.id,
            &folder.name,
            depth,
            current,
            bulk && all_here,
        ));
        push_move_destinations(
            rows,
            shell,
            slug,
            entry,
            Some(folder.id),
            depth + 1,
            omitted,
            parents,
            bulk,
        );
    }
}

/// One folder destination in the picker.
fn move_destination_row(
    shell: gpui::WeakEntity<super::AppShell>,
    slug: &str,
    folder: FolderId,
    label: &str,
    depth: usize,
    current: bool,
    disabled: bool,
) -> AnyElement {
    let selector = format!("move-{folder}");
    let rails = tree_rails(&selector, depth, theme::border::default());
    let row_shell = shell;
    let destination = MoveDestination::new(slug, Some(folder));
    let label = label.to_owned();
    let label_id = SharedString::from(format!("{selector}-label"));

    let row = div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .relative()
        .children(rails)
        .flex()
        .items_center()
        .gap(space::S6)
        .h(px(28.))
        .px(space::S6)
        .rounded(radius::ROW)
        .text_role(type_role::SIDEBAR_ITEM)
        .text_color(if disabled {
            theme::text::tertiary()
        } else {
            theme::text::primary()
        });
    let row = if disabled {
        row
    } else {
        row.cursor_pointer()
            .hover(|style| style.bg(theme::interaction::hover_wash()))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = row_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.confirm_move(destination.clone(), cx);
                    });
                }
            })
    };
    row.child(super::ui::clipped_label(
        div()
            .flex_1()
            .min_w(px(0.))
            .text_ellipsis()
            .pl(layout::tree_indent(depth + 1)),
        label_id,
        label,
        type_role::BODY,
    ))
    .children(current.then(move_current_marker))
    .into_any_element()
}

/// The marker on the picker row that is the item's current parent.
fn move_current_marker() -> AnyElement {
    div()
        .flex_none()
        .debug_selector(|| "move-current".to_owned())
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .child(i18n::t(Key::SidebarCurrent))
        .into_any_element()
}

/// Keeps the existing selection selector available for tests while the accent
/// bar is drawn by the row shell itself.
fn selection_marker(selector: String) -> AnyElement {
    // Zero size and out of flow: the marker exists for tests and must not add
    // a flex gap that shifts the row's method column when a row is selected.
    div()
        .debug_selector(move || selector.clone())
        .absolute()
        .top(px(0.))
        .left(px(0.))
        .w(px(0.))
        .h(px(14.))
        .into_any_element()
}

/// An anchored row overlay: rename errors and delete confirmations float below
/// the (30 px) row instead of expanding it. The panel is opaque to the mouse as
/// well as to the eye: it covers the rows beneath it, so a press on its empty
/// area or on a button must not also select the row underneath.
fn anchored_row_overlay(selector: &'static str, child: AnyElement) -> AnyElement {
    gpui::deferred(
        div()
            .id(selector)
            .absolute()
            .top(layout::ROW)
            .right(space::S4)
            .w(px(216.))
            .debug_selector(move || selector.to_owned())
            .on_click(|_, _, cx| cx.stop_propagation())
            .occlude()
            .child(child),
    )
    .with_priority(10)
    .into_any_element()
}

/// The floating panel behind a row's rename hint or rename error. Its opaque
/// surface keeps the message legible over the rows it covers.
fn rename_panel(selector: &'static str, border: gpui::Rgba, child: AnyElement) -> AnyElement {
    anchored_row_overlay(
        selector,
        div()
            .p(space::S8)
            .rounded(radius::OVERLAY)
            .bg(theme::surface::overlay())
            .border_1()
            .border_color(border)
            .child(child)
            .into_any_element(),
    )
}

/// Explains how an inline rename is confirmed while its input is open.
fn rename_hint() -> AnyElement {
    rename_panel(
        "rename-hint",
        theme::border::default(),
        div()
            .flex()
            .flex_col()
            .gap(space::S2)
            .text_role(type_role::MICRO)
            .text_color(theme::text::tertiary())
            .child(i18n::t(Key::SidebarRenameHint))
            .child(i18n::t(Key::SidebarRenameHintClickAway))
            .into_any_element(),
    )
}

/// A rejected rename, floated where the hint sits so the message never collides
/// with the rows underneath.
fn rename_error_panel(message: String) -> AnyElement {
    rename_panel(
        "rename-error",
        theme::status::danger(),
        div()
            .text_role(type_role::META)
            .text_color(theme::status::danger())
            .child(message)
            .into_any_element(),
    )
}

/// The pinned header's top in the decoration's local coordinates. The
/// decoration's origin is the viewport origin shifted by `scroll_offset`, so
/// the viewport top sits at `-scroll_offset.y` locally, where items sit at
/// `item_height * index` regardless of scrolling. The header stays at the
/// viewport top until its group's last row reaches the top; from there it
/// slides up with that row, clearing the way for the next collection.
fn sticky_header_top(scroll_y: Pixels, item_height: Pixels, next: Option<usize>) -> Pixels {
    let pinned = -scroll_y;
    next.map(|ix| pinned.min(item_height * (ix - 1) as f32))
        .unwrap_or(pinned)
}

/// The sticky stack owning the first visible row: the collection at `0`, then
/// the folder rows from the outermost to the innermost. A first-visible folder
/// row is itself part of the stack, so its slot can be handed to the pinned
/// copy. `None` when no collection sits above the row.
///
/// The rows are in pre-order, so the ancestors of a row are the folders seen
/// before it with strictly increasing depth; a folder at the row's own depth
/// (or above) ends its subtree and is dropped.
fn sticky_chain(items: &[SidebarItem], start: usize) -> Option<Vec<usize>> {
    let owner_ix = items[..=start]
        .iter()
        .rposition(|item| matches!(item, SidebarItem::Collection { .. }))?;
    let mut folders: Vec<usize> = Vec::new();
    for ix in owner_ix + 1..start {
        let SidebarItem::Folder { folder, .. } = &items[ix] else {
            continue;
        };
        while folders
            .last()
            .is_some_and(|&last| row_depth(&items[last]) >= folder.depth)
        {
            folders.pop();
        }
        folders.push(ix);
    }
    let anchor_depth = row_depth(&items[start]);
    while folders
        .last()
        .is_some_and(|&last| row_depth(&items[last]) >= anchor_depth)
    {
        folders.pop();
    }
    if matches!(items[start], SidebarItem::Folder { .. }) {
        // The first visible folder is the group root at the viewport top, so
        // it joins the stack even though nothing below it has been reached.
        folders.push(start);
    }
    let mut chain = Vec::with_capacity(1 + folders.len());
    chain.push(owner_ix);
    chain.extend(folders);
    Some(chain)
}

/// The indentation depth of one tree row; a collection row is the root (`0`).
fn row_depth(item: &SidebarItem) -> usize {
    match item {
        SidebarItem::Collection { .. } => 0,
        SidebarItem::Folder { folder, .. } => folder.depth,
        SidebarItem::Request { request, .. } => request.depth,
        SidebarItem::EmptyFolder { depth, .. } => *depth,
        SidebarItem::EmptyRequests { .. } => 1,
    }
}

/// The index of the next collection after `after`, which bounds how long the
/// rows before it stay pinned.
fn next_collection(items: &[SidebarItem], after: usize) -> Option<usize> {
    items[after + 1..]
        .iter()
        .position(|item| matches!(item, SidebarItem::Collection { .. }))
        .map(|offset| after + 1 + offset)
}

/// One past the last row of the folder subtree that contains the first visible
/// row `start`. Every row between the folder and `start` is inside that
/// subtree, so the search can begin at the anchor; the first row at or above
/// the folder's depth ends it.
fn folder_group_end(items: &[SidebarItem], start: usize, depth: usize) -> usize {
    items[start + 1..]
        .iter()
        .position(|item| row_depth(item) <= depth)
        .map(|offset| start + 1 + offset)
        .unwrap_or(items.len())
}

/// The pinned top of each row in the stack, in the decoration's local
/// coordinates. The collection sticks to the viewport top and slides up with
/// the last row before the next collection. Each folder rides directly under
/// the header above it and slides up with the last row of its own subtree, so
/// an outer header never leaves a gap behind it.
fn sticky_tops(
    items: &[SidebarItem],
    chain: &[usize],
    start: usize,
    scroll_y: Pixels,
    item_height: Pixels,
) -> Vec<Pixels> {
    let mut tops = Vec::with_capacity(chain.len());
    let mut top = sticky_header_top(scroll_y, item_height, next_collection(items, chain[0]));
    tops.push(top);
    for &ix in &chain[1..] {
        let end = folder_group_end(items, start, row_depth(&items[ix]));
        top = (top + item_height).min(item_height * (end.saturating_sub(1) as f32));
        tops.push(top);
    }
    tops
}

/// How long a drag rests over a collapsed folder before the folder expands.
const SIDEBAR_DWELL: Duration = Duration::from_millis(600);

/// Frame interval of the tree's drag auto-scroll.
const SIDEBAR_DRAG_SCROLL_FRAME: Duration = Duration::from_millis(16);

/// Distance the tree's drag auto-scroll advances per frame.
const SIDEBAR_DRAG_SCROLL_STEP: Pixels = px(16.);

/// How close to the tree viewport's top or bottom edge the pointer must come
/// before the drag auto-scroll runs.
const SIDEBAR_DRAG_EDGE_BAND: f32 = 24.;

/// Display cells a drag ghost shows of the dragged row's name.
const SIDEBAR_DRAG_GHOST_CELLS: usize = 28;

/// Maps a pointer position in the tree viewport to the flat row under it.
///
/// The list paints row `i` at `i * TREE_ROW` in content coordinates, and the
/// viewport shows content starting at `-scroll_y` (the stored scroll offset is
/// zero or negative). The pinned sticky headers paint over the top of that
/// content, so their bands are checked first: a pointer on a pinned header
/// targets the row the header represents.
pub(crate) fn sidebar_tree_row_at(
    items: &[SidebarItem],
    bounds: Bounds<Pixels>,
    scroll_y: Pixels,
    pointer: Point<Pixels>,
) -> Option<usize> {
    if items.is_empty() || !bounds.contains(&pointer) {
        return None;
    }
    let item_height = layout::TREE_ROW;
    let content_y = pointer.y - bounds.origin.y - scroll_y;
    let start = first_visible_row(items.len(), item_height, scroll_y);
    if let Some(chain) = sticky_chain(items, start) {
        let tops = sticky_tops(items, &chain, start, scroll_y, item_height);
        // The decoration paints the outermost header last, so it owns a point
        // where two sliding bands overlap.
        for (&index, &top) in chain.iter().zip(&tops) {
            if content_y >= top && content_y < top + item_height {
                return Some(index);
            }
        }
    }
    let index = (content_y / item_height).floor();
    if index <= 0. {
        return Some(0);
    }
    Some((index as usize).min(items.len() - 1))
}

/// The first row the viewport shows at `scroll_y`, matching the range the
/// uniform list prepaints.
fn first_visible_row(len: usize, item_height: Pixels, scroll_y: Pixels) -> usize {
    let index = ((px(0.) - scroll_y) / item_height).floor();
    if index <= 0. {
        0
    } else {
        (index as usize).min(len - 1)
    }
}

/// The destination a container row accepts, or `None` for a row that is not a
/// drop target. A collection and its empty placeholder take the collection
/// root; a folder and its empty placeholder take that folder.
pub(crate) fn drop_destination(item: &SidebarItem) -> Option<MoveDestination> {
    match item {
        SidebarItem::Collection { slug, .. } | SidebarItem::EmptyRequests { slug } => {
            Some(MoveDestination::new(slug.clone(), None))
        }
        SidebarItem::Folder { slug, folder } => {
            Some(MoveDestination::new(slug.clone(), Some(folder.id)))
        }
        SidebarItem::EmptyFolder { slug, id, .. } => {
            Some(MoveDestination::new(slug.clone(), Some(*id)))
        }
        SidebarItem::Request { .. } => None,
    }
}

/// Which edge band of the tree viewport the pointer is in, if any. A pointer
/// outside the viewport belongs to no band.
pub(crate) fn tree_drag_edge(
    bounds: Bounds<Pixels>,
    pointer: Point<Pixels>,
) -> Option<SidebarDragEdge> {
    if !bounds.contains(&pointer) {
        return None;
    }
    let band = px(SIDEBAR_DRAG_EDGE_BAND);
    if pointer.y < bounds.origin.y + band {
        Some(SidebarDragEdge::Leading)
    } else if pointer.y >= bounds.bottom() - band {
        Some(SidebarDragEdge::Trailing)
    } else {
        None
    }
}

/// The drag payload a row starts, or `None` when the row is not a drag source.
/// A search narrows the visible tree and may hide the destination, so a
/// filtered sidebar starts no drag.
fn drag_source(
    item: &SidebarItem,
    drag_enabled: bool,
    selection: &SidebarSelection,
    normalized: &[MoveTarget],
) -> Option<SidebarDragSource> {
    if !drag_enabled {
        return None;
    }
    let target = item_move_target(item)?;
    let multi = selection.contains(&target) && selection.len() >= 2 && !normalized.is_empty();
    let (targets, lead, selected_count, replace_selection, count) = if multi {
        let lead = if normalized.contains(&target) {
            target.clone()
        } else {
            normalized[0].clone()
        };
        (
            normalized.to_vec(),
            lead,
            selection.len(),
            false,
            Some(selection.len()),
        )
    } else {
        (
            vec![target.clone()],
            target.clone(),
            1,
            !selection.contains(&target),
            None,
        )
    };
    let payload = SidebarDrag {
        targets,
        lead,
        selected_count,
        replace_selection,
    };
    let (name, glyph) = match item {
        SidebarItem::Request { request, .. } => (
            request.name.clone(),
            SidebarDragGlyph::Request {
                protocol: request.protocol,
                method: request.method,
            },
        ),
        SidebarItem::Folder { folder, .. } => (folder.name.clone(), SidebarDragGlyph::Folder),
        SidebarItem::Collection { .. }
        | SidebarItem::EmptyRequests { .. }
        | SidebarItem::EmptyFolder { .. } => return None,
    };
    Some(SidebarDragSource {
        payload,
        ghost: SidebarDragGhost { name, glyph, count },
    })
}

/// What a row hands its drag listener: the move payload, plus what the ghost
/// chip shows.
struct SidebarDragSource {
    payload: SidebarDrag,
    ghost: SidebarDragGhost,
}

/// What follows the pointer while a tree row is dragged: a compact chip with a
/// glyph and the row's name.
#[derive(Clone)]
struct SidebarDragGhost {
    name: String,
    glyph: SidebarDragGlyph,
    count: Option<usize>,
}

/// The leading glyph of a drag ghost: a request's method dot or a folder's
/// disclosure chevron.
#[derive(Clone, Copy)]
enum SidebarDragGlyph {
    Request {
        protocol: RequestProtocol,
        method: HttpMethod,
    },
    Folder,
}

impl Render for SidebarDragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        // gpui 0.2.2's ellipsis can corrupt a multi-byte run, so the name is
        // cut to display cells before the shaper sees it, the way the ghost of
        // a dragged tab is.
        let name = if super::text_width::display_width(&self.name) <= SIDEBAR_DRAG_GHOST_CELLS {
            self.name.clone()
        } else {
            let mut name: String =
                super::text_width::truncate_to_cells(&self.name, SIDEBAR_DRAG_GHOST_CELLS - 1)
                    .to_owned();
            name.push('…');
            name
        };
        let glyph: AnyElement = match self.glyph {
            SidebarDragGlyph::Request { protocol, method } => div()
                .flex_none()
                .w(px(8.))
                .h(px(8.))
                .rounded_full()
                .bg(theme::protocol_accent(protocol, method))
                .into_any_element(),
            SidebarDragGlyph::Folder => svg()
                .path(assets::CHEVRON_DOWN)
                .flex_none()
                .w(px(12.))
                .h(px(12.))
                .text_color(theme::text::secondary())
                .into_any_element(),
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(layout::CONTROL_COMPACT)
            .px(space::S6)
            .rounded(radius::CONTROL)
            .border_1()
            .border_color(theme::border::default())
            .bg(theme::surface::overlay())
            .shadow(vec![gpui::BoxShadow {
                color: theme::surface::floating_shadow().into(),
                offset: gpui::point(px(0.), px(6.)),
                blur_radius: px(16.),
                spread_radius: px(0.),
            }])
            .text_role(type_role::META)
            .text_color(theme::text::primary())
            .child(glyph)
            .child(
                div()
                    .min_w(px(0.))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(match self.count {
                        Some(count) => i18n::msg(MessageKey::BulkDragGhost, &[&count]),
                        None => name,
                    }),
            )
    }
}

/// Drives one sidebar drag move: records the row under the pointer, sets the
/// drag cursor, and starts or stops the dwell and edge-scroll timers.
fn track_sidebar_drag(
    state: &Entity<AppState>,
    drag: &SidebarDrag,
    bounds: Bounds<Pixels>,
    pointer: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let observation = state.update(cx, |state, cx| {
        state.observe_sidebar_drag(drag, bounds, pointer, cx)
    });
    let cursor = observation.cursor_style();
    if cx.active_drag_cursor_style() != Some(cursor) {
        cx.set_active_drag_cursor_style(cursor, window);
    }
    track_sidebar_drag_dwell(state, observation.dwell, window, cx);
    if let Some(edge) = observation.edge {
        track_sidebar_drag_edge_scroll(state, drag, edge, window, cx);
    } else {
        state.update(cx, |state, _| state.stop_sidebar_drag_scroll());
    }
}

/// Keeps the dwell timer in step with the collapsed folder under the pointer.
///
/// A collapsed folder starts the timer; a different row replaces it, and a
/// pointer over anything else stops it. The timer presents its generation when
/// it fires, so a replaced or stopped timer expands nothing.
fn track_sidebar_drag_dwell(
    state: &Entity<AppState>,
    dwell: Option<SidebarDragDwell>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(dwell) = dwell else {
        state.update(cx, |state, _| state.stop_sidebar_drag_dwell());
        return;
    };
    let generation = state.update(cx, |state, _| state.begin_sidebar_drag_dwell(&dwell));
    let Some(generation) = generation else {
        return;
    };
    let timer_state = state.clone();
    window
        .spawn(cx, async move |cx| {
            cx.background_executor().timer(SIDEBAR_DWELL).await;
            let _ = cx.update(|_window, app| {
                timer_state.update(app, |state, cx| {
                    state.expand_sidebar_drag_dwell(generation, &dwell, cx)
                })
            });
        })
        .detach();
}

/// Starts the tree's drag auto-scroll for `edge`, reusing a timer already
/// running toward the same edge.
fn track_sidebar_drag_edge_scroll(
    state: &Entity<AppState>,
    drag: &SidebarDrag,
    edge: SidebarDragEdge,
    window: &mut Window,
    cx: &mut App,
) {
    let generation = state.update(cx, |state, _| state.begin_sidebar_drag_scroll(edge));
    let Some(generation) = generation else {
        return;
    };
    let scroll = state.update(cx, |state, _| state.sidebar_drag_rows().1);
    let timer_state = state.clone();
    let timer_drag = drag.clone();
    window
        .spawn(cx, async move |cx| {
            loop {
                cx.background_executor()
                    .timer(SIDEBAR_DRAG_SCROLL_FRAME)
                    .await;
                let advanced = cx.update(|window, app| {
                    let keep_going = timer_state.update(app, |state, cx| {
                        sidebar_drag_scroll_step(state, &timer_drag, &scroll, generation, edge, cx)
                    });
                    if keep_going {
                        window.refresh();
                    }
                    keep_going
                });
                if !matches!(advanced, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
}

/// Advances the tree one auto-scroll frame toward `edge`.
///
/// The timer's generation is checked first, so a drop, Escape, a pointer that
/// left the band, or a newer edge timer turns this frame into a no-op. The row
/// under the stationary pointer is remapped after the scroll, so the highlight
/// follows the rows moving beneath it. Reaching either end stops the timer
/// instead of spinning against the clamp.
fn sidebar_drag_scroll_step(
    state: &mut AppState,
    drag: &SidebarDrag,
    scroll: &UniformListScrollHandle,
    generation: u64,
    edge: SidebarDragEdge,
    cx: &mut gpui::Context<AppState>,
) -> bool {
    if !state.sidebar_drag_scroll_is_current(generation, edge) {
        return false;
    }
    let (scrolled, max_offset) = {
        let scroll = scroll.0.borrow();
        let handle = &scroll.base_handle;
        (px(0.) - handle.offset().y, handle.max_offset().height)
    };
    let target = match edge {
        SidebarDragEdge::Trailing => scrolled + SIDEBAR_DRAG_SCROLL_STEP,
        SidebarDragEdge::Leading => scrolled - SIDEBAR_DRAG_SCROLL_STEP,
    }
    .clamp(px(0.), max_offset);
    if target == scrolled {
        state.finish_sidebar_drag_scroll(generation);
        return false;
    }
    {
        let scroll = scroll.0.borrow();
        let handle = &scroll.base_handle;
        let offset = handle.offset();
        handle.set_offset(gpui::point(offset.x, px(0.) - target));
    }
    state.remap_sidebar_drag_hover(drag, cx);
    true
}

/// Pins the hierarchy that owns the first visible tree row to the top of the
/// tree: the collection row, then each expanded folder row down to the one the
/// visible rows sit in. Their roots stay reachable while their rows scroll
/// underneath. The tree list leaves the first visible collection or folder
/// slot empty (see its range closure), which keeps a single painted copy per
/// frame; the decoration then draws the stack at the viewport top and slides
/// each header up when its group ends.
struct StickyCollectionHeader {
    state: Entity<AppState>,
    shell: gpui::WeakEntity<super::AppShell>,
    rows: Rc<SidebarRows>,
    normalized: Vec<MoveTarget>,
}

impl UniformListDecoration for StickyCollectionHeader {
    fn compute(
        &self,
        visible_range: std::ops::Range<usize>,
        _bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        item_height: Pixels,
        _item_count: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let items = &self.rows.items;
        if items.is_empty() {
            return div().into_any_element();
        }
        let start = visible_range.start.min(items.len() - 1);
        // The list paints nothing for a first-visible collection or folder, so
        // this decoration always finds the stack that owns the visible rows.
        let Some(chain) = sticky_chain(items, start) else {
            return div().into_any_element();
        };
        let tops = sticky_tops(items, &chain, start, scroll_offset.y, item_height);

        let app = self.state.read(cx);
        let workspace = app.workspace();
        let selection = app.sidebar_selection();
        let selected_slug = app.shell().selected_collection();
        let selected_request = app.opened_request();
        let save_state = app.save_state();
        let shell_view = self.shell.upgrade();
        let widgets = shell_view.as_ref().map(|shell| shell.read(cx).widgets());
        let rename_input = widgets.and_then(|widgets| widgets.rename_input());
        let row_menu = widgets.and_then(|widgets| widgets.row_menu());
        let bulk_menu = widgets.and_then(|widgets| widgets.bulk_row_menu());
        let move_picker = widgets.and_then(|widgets| widgets.move_picker());
        let row_menu_focus = widgets.and_then(|widgets| widgets.row_menu_focus.as_ref());
        let move_picker_focus = widgets.and_then(|widgets| widgets.move_picker_focus.as_ref());
        let bulk_delete_focus = widgets.and_then(|widgets| widgets.bulk_delete_focus.as_ref());
        let delete_tab_note = app.pending_delete_tab_note();
        // The pinned copies are the same rows the list paints, so they carry
        // the same drag source and drop feedback.
        let drag_enabled = app.sidebar_filter_lower().is_empty();
        let drag_hover = app.sidebar_drag();

        // Paint the deepest header first so an outer header covers it as it
        // slides away underneath.
        let mut stack = div().relative();
        for (&ix, &top) in chain.iter().zip(&tops).rev() {
            let drop_target = drag_hover.is_some_and(|drag| drag.valid && drag.row == Some(ix));
            let row = sidebar_tree_row(
                &self.state,
                self.shell.clone(),
                &items[ix],
                selected_slug,
                selected_request,
                save_state,
                workspace,
                selection,
                selection_contains(selection, &items[ix]),
                rename_input,
                row_menu,
                bulk_menu,
                move_picker,
                row_menu_focus,
                move_picker_focus,
                bulk_delete_focus,
                delete_tab_note.as_deref(),
                drag_enabled,
                &self.normalized,
                drop_target,
            );
            let mut pinned = div()
                .absolute()
                .top(top)
                .left_0()
                .w_full()
                .h(item_height)
                .bg(theme::surface::sidebar());
            // Only a header that has left its natural slot needs a separating
            // edge; at the rest position the copy is the row itself and the
            // edge would read as a stray line.
            if top > item_height * (ix as f32) {
                pinned = pinned.border_b_1().border_color(theme::border::subtle());
            }
            stack = stack.child(pinned.child(row));
        }
        stack.into_any_element()
    }
}

/// The selection target a sidebar row represents, if the row is selectable.
fn item_move_target(item: &SidebarItem) -> Option<MoveTarget> {
    match item {
        SidebarItem::Folder { slug, folder } => Some(MoveTarget::Folder {
            slug: slug.clone(),
            id: folder.id,
        }),
        SidebarItem::Request { slug, request } => Some(MoveTarget::Request {
            slug: slug.clone(),
            id: request.id,
        }),
        SidebarItem::Collection { .. }
        | SidebarItem::EmptyRequests { .. }
        | SidebarItem::EmptyFolder { .. } => None,
    }
}

fn selection_contains(selection: &SidebarSelection, item: &SidebarItem) -> bool {
    item_move_target(item).is_some_and(|target| selection.contains(&target))
}

/// The fixed right metadata slot shared by tree rows. Counts right-align and
/// request methods left-align inside it; it stays reserved when empty so a
/// state change never moves the label boundary or the row menu.
fn sidebar_meta_column() -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .w(layout::SIDEBAR_META_COLUMN)
        .min_w(layout::SIDEBAR_META_COLUMN)
}

/// The empty leading slot a request row reserves so its name shares the
/// folder-name axis at the same depth.
fn tree_leaf_slot() -> Div {
    div().flex_none().w(layout::TREE_LEADING_SLOT)
}

/// The trailing check shown on a row that belongs to the bulk selection.
fn bulk_check(selector: String) -> AnyElement {
    div()
        .debug_selector(move || selector.clone())
        .absolute()
        .top_0()
        .bottom_0()
        .right(px(0.))
        .flex()
        .items_center()
        .child(
            svg()
                .path(assets::CHECK)
                .w(px(8.))
                .h(px(8.))
                .text_color(theme::text::primary()),
        )
        .into_any_element()
}

/// Builds one indexed collection-tree row.
///
/// The index carries every display field; only selection, rename, menu, move,
/// and save state are resolved from the live application here, so the list
/// closure stays free of tree lookups.
#[allow(clippy::too_many_arguments)]
fn sidebar_tree_row(
    state: &Entity<AppState>,
    shell: gpui::WeakEntity<super::AppShell>,
    item: &SidebarItem,
    selected_slug: Option<&str>,
    selected_request: Option<RequestId>,
    save_state: &RequestSaveState,
    workspace: &WorkspaceState,
    selection: &SidebarSelection,
    bulk_selected: bool,
    rename_input: Option<&Entity<TextInput>>,
    row_menu: Option<&RowMenuTarget>,
    bulk_menu: Option<&BulkRowMenu>,
    move_picker: Option<&MovePickerState>,
    row_menu_focus: Option<&FocusHandle>,
    move_picker_focus: Option<&FocusHandle>,
    bulk_delete_focus: Option<&FocusHandle>,
    delete_tab_note: Option<&str>,
    drag_enabled: bool,
    normalized: &[MoveTarget],
    drop_target: bool,
) -> AnyElement {
    match item {
        SidebarItem::Collection {
            slug,
            name,
            request_count,
            expanded,
        } => collection_row(
            shell,
            slug,
            name,
            *request_count,
            *expanded,
            collection_row_selected(selected_slug, selected_request, slug),
            workspace,
            rename_input,
            row_menu,
            row_menu_focus,
            delete_tab_note,
            drop_target,
        ),
        SidebarItem::Folder { slug, folder } => folder_row(
            state,
            shell,
            slug,
            folder,
            workspace,
            bulk_selected,
            bulk_menu,
            rename_input,
            row_menu,
            move_picker,
            row_menu_focus,
            move_picker_focus,
            bulk_delete_focus,
            delete_tab_note,
            drag_source(item, drag_enabled, selection, normalized),
            drop_target,
        ),
        SidebarItem::Request { slug, request } => request_row(
            state,
            shell,
            slug,
            request,
            selected_request == Some(request.id),
            bulk_selected,
            save_state,
            workspace,
            bulk_menu,
            rename_input,
            row_menu,
            move_picker,
            row_menu_focus,
            move_picker_focus,
            bulk_delete_focus,
            delete_tab_note,
            drag_source(item, drag_enabled, selection, normalized),
        ),
        SidebarItem::EmptyRequests { slug } => empty_requests_row(shell, slug.clone(), drop_target),
        SidebarItem::EmptyFolder { slug, id, depth } => {
            empty_folder_row(shell, slug, *id, *depth, drop_target)
        }
    }
}

/// The wash and outline a tree row shows while a valid sidebar drag hovers it.
/// The accent follows the shell's neutral accent, the same color the tree uses
/// for selection.
fn drop_target_style(row: Div) -> Div {
    let roles = theme::accent_roles(theme::accent::base());
    row.rounded(radius::ROW)
        .bg(roles.selection_wash())
        .shadow(vec![drop_highlight(roles.accent())])
}

#[allow(clippy::too_many_arguments)]
fn collection_row(
    shell: gpui::WeakEntity<super::AppShell>,
    collection_slug: &str,
    collection_name: &str,
    request_count: usize,
    expanded: bool,
    selected: bool,
    workspace: &WorkspaceState,
    rename_input: Option<&Entity<TextInput>>,
    row_menu: Option<&RowMenuTarget>,
    row_menu_focus: Option<&FocusHandle>,
    delete_tab_note: Option<&str>,
    drop_target: bool,
) -> AnyElement {
    let slug = collection_slug.to_owned();
    let name = collection_name.to_owned();
    let name_selector = format!("collection-name-{slug}");
    let renaming = workspace.rename_target == Some(RenameTarget::Collection { slug: slug.clone() });
    let deleting = workspace.delete_target == Some(DeleteTarget::Collection { slug: slug.clone() });
    let rename_error = renaming.then(|| workspace.rename_error.clone()).flatten();

    let id = format!("collection-row-{slug}");
    let selector = id.clone();
    let row_weak = shell.clone();
    let row_slug = slug.clone();
    let menu_target = RowMenuTarget::Collection { slug: slug.clone() };
    let menu_open = row_menu == Some(&menu_target);
    let right_click_shell = shell.clone();
    let right_click_target = menu_target.clone();

    let chevron_selector = format!("collection-toggle-{slug}");
    let toggle_shell = shell.clone();
    let toggle_slug = slug.clone();
    let chevron = chevron_button(
        SharedString::from(chevron_selector),
        expanded,
        theme::text::secondary(),
        move |_, _, cx| {
            cx.stop_propagation();
            if let Some(shell) = toggle_shell.upgrade() {
                shell.update(cx, |shell, cx| {
                    shell.toggle_collection_expanded(toggle_slug.clone(), cx);
                });
            }
        },
    );

    let label: AnyElement = if renaming {
        scope_input(rename_input, &name)
    } else {
        super::ui::clipped_label(
            div()
                .debug_selector(move || name_selector.clone())
                .flex_1()
                .min_w(px(0.))
                .text_ellipsis()
                .text_role(type_role::SIDEBAR_ITEM)
                .text_color(theme::text::primary()),
            SharedString::from(format!("collection-name-{slug}")),
            name.clone(),
            type_role::SIDEBAR_ITEM,
        )
        .into_any_element()
    };

    let begin_shell = shell.clone();
    let begin_slug = slug.clone();
    let delete_shell = shell.clone();
    let delete_slug = slug.clone();
    let create_shell = shell.clone();
    let create_slug = slug.clone();
    let folder_shell = shell.clone();
    let folder_slug = slug.clone();
    let export_shell = shell.clone();
    let export_slug = slug.clone();
    let postman_shell = shell.clone();
    let postman_slug = slug.clone();

    let menu_button = row_menu_button(
        shell.clone(),
        SharedString::from(format!("row-menu-collection-{slug}")),
        RowMenuTarget::Collection { slug: slug.clone() },
    );

    let mut items = vec![
        menu_action(
            SharedString::from(format!("new-request-{slug}")),
            i18n::t(Key::ActionNewRequest),
            false,
            create_request_action(create_shell, create_slug, None),
        ),
        menu_action(
            SharedString::from(format!("new-folder-{slug}")),
            i18n::t(Key::SidebarNewFolder),
            false,
            create_folder_action(folder_shell, folder_slug, None),
        ),
        menu_action(
            SharedString::from(format!("rename-collection-{slug}")),
            i18n::t(Key::SidebarRename),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = begin_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.begin_rename(
                            RenameTarget::Collection {
                                slug: begin_slug.clone(),
                            },
                            window,
                            cx,
                        );
                    });
                }
            },
        ),
    ];

    // A collection has a directory only while its workspace is disk-backed;
    // the menu omits the entry rather than showing it disabled.
    if workspace.store.is_some() {
        let reveal_shell = shell.clone();
        let reveal_slug = slug.clone();
        items.push(menu_action(
            SharedString::from(format!("reveal-collection-{slug}")),
            i18n::t(Key::SidebarRevealCollection),
            false,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = reveal_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.show_collection_folder(reveal_slug.clone(), cx);
                    });
                }
            },
        ));
    }

    items.extend([
        // The confirmation panel, not this item, opens the save dialog: the
        // file is plain text and can hold credentials.
        menu_action(
            SharedString::from(format!("export-collection-{slug}")),
            i18n::t(Key::SidebarExportPosthaste),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = export_shell.upgrade() {
                    let focus = shell.update(cx, |shell, cx| {
                        shell.begin_export(export_slug.clone(), ExportFormat::PosthasteBundle, cx)
                    });
                    window.focus(&focus);
                }
            },
        ),
        menu_action(
            SharedString::from(format!("export-collection-postman-{slug}")),
            i18n::t(Key::SidebarExportPostman),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = postman_shell.upgrade() {
                    let focus = shell.update(cx, |shell, cx| {
                        shell.begin_export(
                            postman_slug.clone(),
                            ExportFormat::PostmanCollection,
                            cx,
                        )
                    });
                    window.focus(&focus);
                }
            },
        ),
        menu_separator(),
        menu_action(
            SharedString::from(format!("delete-collection-{delete_slug}")),
            i18n::t(Key::CommonDelete),
            true,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = delete_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.request_delete(
                            DeleteTarget::Collection {
                                slug: delete_slug.clone(),
                            },
                            cx,
                        );
                    });
                }
            },
        ),
    ]);

    let menu = menu_open
        .then(|| row_menu_panel(shell.clone(), menu_target.clone(), row_menu_focus, items));

    let hint = (renaming && rename_error.is_none()).then(rename_hint);
    let confirmation = deleting
        .then(|| {
            delete_confirmation(
                shell.clone(),
                i18n::msg(MessageKey::DeleteNamed, &[&name]),
                delete_tab_note,
                None,
            )
        })
        .map(|child| anchored_row_overlay("delete-confirm-popover", child));
    let error = rename_error.map(rename_error_panel);

    // While the inline rename input is open, clicks belong to the input rather
    // than to the row, so they must not collapse the collection out from under
    // it.
    let row_toggles = !renaming;
    let shell_row = super::ui::row_shell(selected);
    let shell_row = if drop_target {
        drop_target_style(shell_row)
    } else {
        shell_row
    };

    shell_row
        .id(SharedString::from(id.clone()))
        .debug_selector(move || selector.clone())
        .on_click(move |event, _, cx| {
            cx.stop_propagation();
            if !row_toggles {
                return;
            }
            if event.modifiers().modified() {
                return;
            }
            if let Some(shell) = row_weak.upgrade() {
                shell.update(cx, |shell, cx| {
                    shell.toggle_collection_row(row_slug.clone(), cx);
                });
            }
        })
        // Right-click opens the same action menu without touching expansion or
        // the selected request.
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            let Some(shell) = right_click_shell.upgrade() else {
                return;
            };
            let focus = shell.update(cx, |shell, cx| {
                shell.open_row_menu(right_click_target.clone(), cx)
            });
            window.focus(&focus);
        })
        .child(
            div()
                .flex()
                .flex_1()
                .min_w(px(0.))
                .items_center()
                .gap(space::S8)
                .overflow_hidden()
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_1()
                        .min_w(px(0.))
                        .items_center()
                        .gap(space::S6)
                        .overflow_hidden()
                        .child(chevron)
                        .children(
                            selected
                                .then(|| selection_marker(format!("collection-selected-{slug}"))),
                        )
                        .child(label),
                )
                .child(
                    sidebar_meta_column()
                        .justify_end()
                        .child(super::ui::meta_count(request_count)),
                ),
        )
        .child(menu_button)
        .children(menu)
        .children(confirmation)
        .children(error)
        .children(hint)
        .into_any_element()
}

/// A folder row. Folders are not selectable: clicking one toggles its branch
/// and leaves the selected request and the request pane untouched.
#[allow(clippy::too_many_arguments)]
fn folder_row(
    state: &Entity<AppState>,
    shell: gpui::WeakEntity<super::AppShell>,
    slug: &str,
    folder: &NavFolder,
    workspace: &WorkspaceState,
    bulk_selected: bool,
    bulk_menu: Option<&BulkRowMenu>,
    rename_input: Option<&Entity<TextInput>>,
    row_menu: Option<&RowMenuTarget>,
    move_picker: Option<&MovePickerState>,
    row_menu_focus: Option<&FocusHandle>,
    move_picker_focus: Option<&FocusHandle>,
    bulk_delete_focus: Option<&FocusHandle>,
    delete_tab_note: Option<&str>,
    drag: Option<SidebarDragSource>,
    drop_target: bool,
) -> AnyElement {
    let id = folder.id;
    let name = folder.name.clone();
    let name_selector = format!("folder-name-{id}");
    let depth = folder.depth;
    let expanded = folder.expanded;
    let move_target = MoveTarget::Folder {
        slug: slug.to_owned(),
        id,
    };
    let renaming = workspace.rename_target
        == Some(RenameTarget::Folder {
            slug: slug.to_owned(),
            id,
        });
    let deleting = workspace.delete_target
        == Some(DeleteTarget::Folder {
            slug: slug.to_owned(),
            id,
        });
    let bulk_deleting = match &workspace.delete_target {
        Some(DeleteTarget::Selection { anchor, plan }) if *anchor == move_target => {
            Some(plan.clone())
        }
        _ => None,
    };
    let rename_error = renaming.then(|| workspace.rename_error.clone()).flatten();

    let selector = format!("folder-row-{id}");
    let toggle_selector = format!("folder-toggle-{id}");
    let toggle_weak = shell.clone();
    let row_weak = shell.clone();
    let menu_target = RowMenuTarget::Folder {
        slug: slug.to_owned(),
        id,
    };
    let menu_open = row_menu == Some(&menu_target);
    let right_click_shell = shell.clone();
    let right_click_target = menu_target.clone();

    let chevron = chevron_button(
        SharedString::from(toggle_selector),
        expanded,
        theme::text::secondary(),
        move |_, _, cx| {
            cx.stop_propagation();
            if let Some(shell) = toggle_weak.upgrade() {
                shell.update(cx, |shell, cx| {
                    shell.toggle_folder_expanded(id, cx);
                });
            }
        },
    );

    let label: AnyElement = if renaming {
        scope_input(rename_input, &name)
    } else {
        super::ui::clipped_label(
            div()
                .debug_selector(move || name_selector.clone())
                .flex_1()
                .min_w(px(0.))
                .text_ellipsis()
                .text_role(type_role::SIDEBAR_ITEM)
                .text_color(theme::text::primary()),
            SharedString::from(format!("folder-name-{id}")),
            name.clone(),
            type_role::SIDEBAR_ITEM,
        )
        .into_any_element()
    };

    let begin_shell = shell.clone();
    let begin_slug = slug.to_owned();
    let delete_shell = shell.clone();
    let delete_slug = slug.to_owned();
    let create_shell = shell.clone();
    let create_slug = slug.to_owned();
    let new_folder_shell = shell.clone();
    let new_folder_slug = slug.to_owned();
    let move_shell = shell.clone();
    let move_slug = slug.to_owned();
    let duplicate_shell = shell.clone();
    let duplicate_slug = slug.to_owned();

    let menu_button = row_menu_button(
        shell.clone(),
        SharedString::from(format!("row-menu-folder-{id}")),
        RowMenuTarget::Folder {
            slug: slug.to_owned(),
            id,
        },
    );

    let items = vec![
        menu_action(
            SharedString::from(format!("new-request-in-{id}")),
            i18n::t(Key::ActionNewRequest),
            false,
            create_request_action(create_shell, create_slug, Some(id)),
        ),
        menu_action(
            SharedString::from(format!("new-folder-in-{id}")),
            i18n::t(Key::SidebarNewFolder),
            false,
            create_folder_action(new_folder_shell, new_folder_slug, Some(id)),
        ),
        menu_action(
            SharedString::from(format!("duplicate-folder-{id}")),
            i18n::t(Key::SidebarDuplicate),
            false,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = duplicate_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.duplicate_folder(&duplicate_slug, id, cx);
                    });
                }
            },
        ),
        menu_action(
            SharedString::from(format!("move-folder-{id}")),
            i18n::t(Key::SidebarMoveToEllipsis),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = move_shell.upgrade() {
                    let focus = shell.update(cx, |shell, cx| {
                        shell.open_move_picker(
                            MoveTarget::Folder {
                                slug: move_slug.clone(),
                                id,
                            },
                            cx,
                        )
                    });
                    window.focus(&focus);
                }
            },
        ),
        menu_action(
            SharedString::from(format!("rename-folder-{id}")),
            i18n::t(Key::SidebarRename),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = begin_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.begin_rename(
                            RenameTarget::Folder {
                                slug: begin_slug.clone(),
                                id,
                            },
                            window,
                            cx,
                        );
                    });
                }
            },
        ),
        menu_separator(),
        menu_action(
            SharedString::from(format!("delete-folder-{delete_slug}-{id}")),
            i18n::t(Key::CommonDelete),
            true,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = delete_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.request_delete(
                            DeleteTarget::Folder {
                                slug: delete_slug.clone(),
                                id,
                            },
                            cx,
                        );
                    });
                }
            },
        ),
    ];

    let menu = menu_open
        .then(|| row_menu_panel(shell.clone(), menu_target.clone(), row_menu_focus, items));

    let bulk_menu_panel = bulk_menu
        .filter(|menu| menu.anchor == move_target)
        .map(|menu| bulk_row_menu_panel(shell.clone(), menu, row_menu_focus));

    let picker = move_picker
        .filter(|state| state.anchor == move_target)
        .map(|state| move_picker_panel(shell.clone(), state, workspace, move_picker_focus));

    let hint = (renaming && rename_error.is_none()).then(rename_hint);
    let confirmation = if let Some(plan) = bulk_deleting {
        let (message, detail) = bulk_delete_copy(&plan, delete_tab_note);
        Some(anchored_row_overlay(
            "delete-confirm-popover",
            delete_confirmation(shell.clone(), message, detail.as_deref(), bulk_delete_focus),
        ))
    } else {
        deleting.then(|| {
            let message = workspace
                .collection(slug)
                .map(|entry| {
                    cascade_delete_message(
                        &name,
                        entry.folder_subtree_ids(id).len().saturating_sub(1),
                        entry.folder_request_count(id),
                    )
                })
                .unwrap_or_else(|| i18n::msg(MessageKey::DeleteNamed, &[&name]));
            anchored_row_overlay(
                "delete-confirm-popover",
                delete_confirmation(shell.clone(), message, delete_tab_note, None),
            )
        })
    };
    let error = rename_error.map(rename_error_panel);

    let rails = tree_rails(&format!("folder-row-{id}"), depth, theme::border::subtle());

    let shell_row = if bulk_selected {
        super::ui::bulk_row_shell()
    } else {
        super::ui::row_shell(false)
    };
    let shell_row = if drop_target {
        drop_target_style(shell_row)
    } else {
        shell_row
    };
    let click_target = MoveTarget::Folder {
        slug: slug.to_owned(),
        id,
    };
    let check_selector = format!("bulk-check-folder-{id}");
    let mut row = shell_row
        .id(SharedString::from(format!("folder-row-{id}")))
        .debug_selector(move || selector.clone())
        .relative()
        .children(rails)
        .on_click(move |event, _, cx| {
            cx.stop_propagation();
            if renaming {
                return;
            }
            if let Some(shell) = row_weak.upgrade() {
                let target = click_target.clone();
                let modifiers = event.modifiers();
                shell.update(cx, |shell, cx| {
                    shell.click_sidebar_target(target, modifiers, cx);
                });
            }
        })
        // Right-click opens the same action menu without toggling the branch.
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            let Some(shell) = right_click_shell.upgrade() else {
                return;
            };
            let focus = shell.update(cx, |shell, cx| {
                shell.right_click_sidebar_target(right_click_target.clone(), cx)
            });
            window.focus(&focus);
        });
    // A press that moves beyond gpui's drag threshold starts moving the
    // folder and suppresses the click above, so one gesture is either an
    // expand/collapse or a drag. The ghost names the folder the user grabbed.
    if let Some(SidebarDragSource { payload, ghost }) = drag {
        let drag_state = state.clone();
        let begin_payload = payload.clone();
        row = row.on_drag(payload, move |_, _, _, cx| {
            drag_state.update(cx, |state, cx| state.begin_sidebar_drag(&begin_payload, cx));
            cx.new(|_| ghost.clone())
        });
    }
    row.child(
        div()
            .flex()
            .flex_1()
            .min_w(px(0.))
            .items_center()
            .gap(space::S8)
            .overflow_hidden()
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w(px(0.))
                    .items_center()
                    .gap(space::S6)
                    .overflow_hidden()
                    .pl(layout::tree_indent(depth))
                    .child(chevron)
                    .child(label),
            )
            .child(
                sidebar_meta_column()
                    .justify_end()
                    .children(folder.request_count.map(super::ui::meta_count)),
            ),
    )
    .child(menu_button)
    .children(bulk_selected.then(|| bulk_check(check_selector)))
    .children(menu)
    .children(bulk_menu_panel)
    .children(picker)
    .children(confirmation)
    .children(error)
    .children(hint)
    .into_any_element()
}

/// The cascade confirmation copy. Singular and plural are chosen per count;
/// a folder with nothing beneath it gets the plain delete message.
pub(crate) fn cascade_delete_message(name: &str, folders: usize, requests: usize) -> String {
    let folder_part = (folders > 0).then(|| counted::item(counted::Item::Folder, folders));
    let request_part = (requests > 0).then(|| counted::item(counted::Item::Request, requests));
    match (folder_part, request_part) {
        (None, None) => i18n::msg(MessageKey::DeleteNamed, &[&name]),
        (Some(folders), None) => i18n::msg(MessageKey::DeleteWithOne, &[&name, &folders]),
        (None, Some(requests)) => i18n::msg(MessageKey::DeleteWithOne, &[&name, &requests]),
        (Some(folders), Some(requests)) => {
            i18n::msg(MessageKey::DeleteWithTwo, &[&name, &folders, &requests])
        }
    }
}

/// The bulk confirmation's question and detail lines, composed from the
/// captured plan.
fn bulk_delete_copy(plan: &BulkDeletePlan, tab_note: Option<&str>) -> (String, Option<String>) {
    let mut parts = Vec::new();
    if plan.folder_count > 0 {
        parts.push(counted::item(counted::Item::Folder, plan.folder_count));
    }
    if plan.request_count > 0 {
        parts.push(counted::item(counted::Item::Request, plan.request_count));
    }
    if parts.is_empty() {
        parts.push(counted::items(plan.targets.len()));
    }
    let message = i18n::msg(MessageKey::BulkDeleteConfirm, &[&counted::list(&parts)]);
    let mut details = Vec::new();
    if plan.collections > 1 {
        details.push(i18n::msg(
            MessageKey::BulkDeleteCollections,
            &[&counted::item(counted::Item::Collection, plan.collections)],
        ));
    }
    if let Some(note) = tab_note {
        details.push(note.to_owned());
    }
    let detail = (!details.is_empty()).then(|| details.join(" "));
    (message, detail)
}

/// Creates a default-named collection and starts its rename. Shared by the
/// header's plus button, the empty-collections row, and the welcome pane so
/// all three create exactly the same thing.
pub(super) fn create_collection_action(
    shell: gpui::WeakEntity<super::AppShell>,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    let Some(shell) = shell.upgrade() else {
        return;
    };
    shell.update(cx, |shell, cx| {
        // The menu item that calls this lives in the Collections header's
        // menu, which would otherwise stay open over the new row and its
        // rename. The empty-state and welcome callers have no menu open, so
        // this is a no-op for them.
        shell.close_collections_menu(cx);
        let state = shell.state.clone();
        let name = state.read(cx).workspace().default_collection_name();
        let created = state.update(cx, |state, cx| state.create_collection(cx, &name));
        if let Some(collection) = created {
            shell.begin_rename(
                RenameTarget::Collection {
                    slug: collection.id,
                },
                window,
                cx,
            );
        }
    });
}

/// Creates a request in `folder_id` (or the collection root), selects it, and
/// starts its rename.
fn create_request_action(
    shell: gpui::WeakEntity<super::AppShell>,
    slug: String,
    folder_id: Option<FolderId>,
) -> impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static {
    move |_, window, cx| {
        cx.stop_propagation();
        if let Some(shell) = shell.upgrade() {
            shell.update(cx, |shell, cx| {
                shell.create_request_in(&slug, folder_id, "New Request", window, cx)
            });
        }
    }
}

/// Creates a folder under `parent_id` (or the collection root) and starts its
/// rename.
fn create_folder_action(
    shell: gpui::WeakEntity<super::AppShell>,
    slug: String,
    parent_id: Option<FolderId>,
) -> impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static {
    move |_, window, cx| {
        cx.stop_propagation();
        if let Some(shell) = shell.upgrade() {
            shell.update(cx, |shell, cx| {
                let name = shell
                    .state
                    .read(cx)
                    .workspace()
                    .default_folder_name(&slug, parent_id);
                shell.create_folder(&slug, parent_id, &name, window, cx);
            });
        }
    }
}

/// The blank-space menu's rows.
///
/// The menu holds only panel-level actions: it creates a collection, imports
/// one, or opens the workspace directory, never a request or folder, so the
/// right-click needs no selected collection or open request. Availability is
/// read from current state on every paint, so an entry that cannot run is
/// omitted rather than painted disabled. Clear Search is introduced by a
/// separator only while the search holds text. Every action closes the menu
/// before delegating to the same path its row or header counterpart uses.
fn blank_menu_entries(
    shell: gpui::WeakEntity<super::AppShell>,
    app: &AppState,
) -> Vec<ContextMenuEntry> {
    let workspace = app.workspace();
    let mut entries: Vec<ContextMenuEntry> = Vec::new();

    let collection_shell = shell.clone();
    entries.push(
        ContextMenuItem::new(
            "blank-menu-new-collection",
            i18n::t(Key::SidebarNewCollection),
            true,
            move |window, cx| {
                if let Some(shell) = collection_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.close_blank_menu(cx));
                }
                create_collection_action(collection_shell.clone(), window, cx);
            },
        )
        .into(),
    );

    if workspace.store.is_some() {
        if !app.importing() {
            let import_shell = shell.clone();
            entries.push(
                ContextMenuItem::new(
                    "blank-menu-import",
                    i18n::t(Key::SidebarImportFromFile),
                    true,
                    move |_, cx| {
                        if let Some(shell) = import_shell.upgrade() {
                            shell.update(cx, |shell, cx| {
                                shell.close_blank_menu(cx);
                                shell.choose_import_file(cx);
                            });
                        }
                    },
                )
                .into(),
            );
        }

        let reveal_shell = shell.clone();
        entries.push(
            ContextMenuItem::new(
                "blank-menu-reveal",
                i18n::t(Key::WorkspaceReveal),
                true,
                move |_, cx| {
                    if let Some(shell) = reveal_shell.upgrade() {
                        shell.update(cx, |shell, cx| {
                            shell.close_blank_menu(cx);
                            shell.open_workspace_folder(cx);
                        });
                    }
                },
            )
            .into(),
        );
    }

    if !app.sidebar_filter().is_empty() {
        let clear_shell = shell.clone();
        entries.push(ContextMenuEntry::Separator);
        entries.push(
            ContextMenuItem::new(
                "blank-menu-clear-search",
                i18n::t(Key::SidebarClearSearch),
                true,
                move |_, cx| {
                    if let Some(shell) = clear_shell.upgrade() {
                        shell.update(cx, |shell, cx| {
                            shell.close_blank_menu(cx);
                            shell.clear_sidebar_search(cx);
                        });
                    }
                },
            )
            .into(),
        );
    }

    entries
}

/// Paints the blank-space menu at its stored window position.
///
/// The wrapper takes the menu's focus so `Escape` closes it and returns the
/// keyboard to the active request editor; an outside press only closes it.
fn blank_menu_panel(
    shell: gpui::WeakEntity<super::AppShell>,
    focus: Option<&FocusHandle>,
    position: gpui::Point<Pixels>,
    entries: &[ContextMenuEntry],
) -> AnyElement {
    let dismiss_shell = shell.clone();
    let escape_shell = shell;
    let panel = context_menu::panel(entries, move |_, cx| {
        if let Some(shell) = dismiss_shell.upgrade() {
            shell.update(cx, |shell, cx| {
                if shell.widgets().blank_menu_open() {
                    shell.close_blank_menu(cx);
                }
            });
        }
    });

    let mut wrapper = div()
        .key_context("BlankMenu")
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                if let Some(shell) = escape_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        if shell.widgets().blank_menu_open() {
                            shell.close_blank_menu(cx);
                            let state = shell.state.clone();
                            state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                        }
                    });
                }
            }
        })
        .child(panel);
    if let Some(focus) = focus {
        wrapper = wrapper.track_focus(focus);
    }
    context_menu::overlay(position, wrapper.into_any_element())
}

/// Branch guide rails for a row at `depth`. Each rail marks one ancestor
/// branch. Segments reach into the 2 px gap above the row, which lives inside
/// the uniform list item, so a branch reads as one continuous line. Levels
/// past the indent cap share the deepest rail. `color` lets a popover overlay
/// pick a rail that stays visible on its own background instead of the
/// sidebar's.
fn tree_rails(row_selector: &str, depth: usize, color: gpui::Rgba) -> Vec<AnyElement> {
    let levels = depth.min(6);
    // The item is one row plus the gap below it, and the next row's rail
    // covers that gap above itself.
    let gap = layout::TREE_ROW - layout::ROW;
    (1..=levels)
        .map(|level| {
            let selector = format!("{row_selector}-rail-{level}");
            div()
                .debug_selector(move || selector.clone())
                .absolute()
                .left(layout::tree_rail(level))
                .top(-gap)
                .w(px(1.))
                .h(layout::TREE_ROW)
                .bg(color)
                .into_any_element()
        })
        .collect()
}

/// The muted block shown when the Collections section has nothing in it. Its
/// action creates a collection exactly as the header's plus button does.
///
/// The label and its two actions are stacked rather than set on one line: the
/// sidebar leaves 232px between paddings, and label plus both buttons do not
/// fit, so a single row clipped the last button's label.
fn empty_collections_row(shell: gpui::WeakEntity<super::AppShell>) -> AnyElement {
    let import_shell = shell.clone();
    let new_shell = shell.clone();
    div()
        .debug_selector(|| "collections-empty".to_owned())
        .flex()
        .flex_col()
        .items_start()
        .gap(space::S4)
        .py(space::S6)
        .px(space::S8)
        .child(
            div()
                .text_role(type_role::META)
                .text_color(theme::text::tertiary())
                .child(i18n::t(Key::SidebarNoCollections)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(space::S4)
                .child(
                    super::ui::ghost_button(
                        SharedString::from("empty-import-collection"),
                        i18n::t(Key::SidebarImportEllipsis),
                    )
                    .debug_selector(|| "empty-import-collection".to_owned())
                    .h(px(24.))
                    .px(space::S8)
                    .text_role(type_role::MICRO)
                    .on_click(move |_, _, cx| {
                        if let Some(shell) = import_shell.upgrade() {
                            shell.update(cx, |shell, cx| shell.choose_import_file(cx));
                        }
                    }),
                )
                .child(
                    super::ui::ghost_button(
                        SharedString::from("empty-new-collection"),
                        i18n::t(Key::SidebarNewCollection),
                    )
                    .debug_selector(|| "empty-new-collection".to_owned())
                    .h(px(24.))
                    .px(space::S8)
                    .text_role(type_role::MICRO)
                    .on_click(move |_, window, cx| {
                        create_collection_action(new_shell.clone(), window, cx);
                    }),
                ),
        )
        .into_any_element()
}

/// The row shown instead of a list when a search hides every collection. It
/// reports the search result and offers no action.
fn no_matching_collections_row() -> AnyElement {
    div()
        .debug_selector(|| "collections-no-matches".to_owned())
        .flex()
        .items_center()
        .h(layout::ROW)
        .px(space::S8)
        .text_role(type_role::META)
        .text_color(theme::text::tertiary())
        .child(i18n::t(Key::CommonNoMatches))
        .into_any_element()
}

/// The muted child row shown when an expanded collection has no requests.
fn empty_requests_row(
    shell: gpui::WeakEntity<super::AppShell>,
    slug: String,
    drop_target: bool,
) -> AnyElement {
    let selector = format!("empty-requests-{slug}");
    let action_shell = shell;
    let action_slug = slug.clone();
    let action_selector = format!("empty-new-request-{slug}");
    let row = div();
    let row = if drop_target {
        drop_target_style(row)
    } else {
        row
    };
    row.debug_selector(move || selector.clone())
        .flex()
        .items_center()
        .justify_between()
        .gap(space::S8)
        .h(layout::ROW)
        .px(space::S8)
        .child(
            div()
                // A direct child of a collection sits one folder depth in.
                .pl(layout::tree_indent(1))
                .text_role(type_role::META)
                .text_color(theme::text::tertiary())
                .child(i18n::t(Key::SidebarNoRequests)),
        )
        .child(
            super::ui::ghost_button(
                SharedString::from(action_selector.clone()),
                i18n::t(Key::ActionNewRequest),
            )
            .debug_selector(move || action_selector.clone())
            .h(px(24.))
            .px(space::S8)
            .text_role(type_role::MICRO)
            .on_click(create_request_action(action_shell, action_slug, None)),
        )
        .into_any_element()
}

/// The muted child row shown when an expanded folder has no child folder and
/// no request. `depth` is the row's own depth, so it indents like the child
/// rows that would otherwise sit beneath the folder.
fn empty_folder_row(
    shell: gpui::WeakEntity<super::AppShell>,
    slug: &str,
    id: FolderId,
    depth: usize,
    drop_target: bool,
) -> AnyElement {
    let selector = format!("empty-folder-{slug}-{id}");
    let action_selector = format!("empty-folder-new-request-{slug}-{id}");
    let action_shell = shell;
    let action_slug = slug.to_owned();
    let row = div();
    let row = if drop_target {
        drop_target_style(row)
    } else {
        row
    };
    row.flex()
        .items_center()
        .justify_between()
        .gap(space::S8)
        .h(layout::ROW)
        .px(space::S8)
        .child(
            div()
                // The selector sits on the indented label so a test can read
                // the row's depth from its bounds. The indent is a margin, not
                // padding: padding would shift the text but leave the label's
                // bounds where the unindented row starts.
                .debug_selector(move || selector.clone())
                .ml(layout::tree_indent(depth))
                .text_role(type_role::META)
                .text_color(theme::text::tertiary())
                .child(i18n::t(Key::SidebarNoRequests)),
        )
        .child(
            super::ui::ghost_button(
                SharedString::from(action_selector.clone()),
                i18n::t(Key::ActionNewRequest),
            )
            .debug_selector(move || action_selector.clone())
            .h(px(24.))
            .px(space::S8)
            .text_role(type_role::MICRO)
            .on_click(create_request_action(action_shell, action_slug, Some(id))),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn request_row(
    state: &Entity<AppState>,
    shell: gpui::WeakEntity<super::AppShell>,
    slug: &str,
    request: &NavRequest,
    selected: bool,
    bulk_selected: bool,
    save_state: &RequestSaveState,
    workspace: &WorkspaceState,
    bulk_menu: Option<&BulkRowMenu>,
    rename_input: Option<&Entity<TextInput>>,
    row_menu: Option<&RowMenuTarget>,
    move_picker: Option<&MovePickerState>,
    row_menu_focus: Option<&FocusHandle>,
    move_picker_focus: Option<&FocusHandle>,
    bulk_delete_focus: Option<&FocusHandle>,
    delete_tab_note: Option<&str>,
    drag: Option<SidebarDragSource>,
) -> AnyElement {
    let id = request.id;
    let name = request.name.clone();
    let depth = request.depth;
    let move_target = MoveTarget::Request {
        slug: slug.to_owned(),
        id,
    };
    let renaming = workspace.rename_target
        == Some(RenameTarget::Request {
            slug: slug.to_owned(),
            id,
        });
    let deleting = workspace.delete_target
        == Some(DeleteTarget::Request {
            slug: slug.to_owned(),
            id,
        });
    let bulk_deleting = match &workspace.delete_target {
        Some(DeleteTarget::Selection { anchor, plan }) if *anchor == move_target => {
            Some(plan.clone())
        }
        _ => None,
    };
    let rename_error = renaming.then(|| workspace.rename_error.clone()).flatten();

    let selector = format!("request-row-{id}");
    let method_selector = format!("request-method-{id}");
    let method_slot_selector = format!("request-method-slot-{id}");
    let name_selector = format!("request-name-{id}");
    let row_weak = shell.clone();
    let row_slug = slug.to_owned();
    let menu_target = RowMenuTarget::Request {
        slug: slug.to_owned(),
        id,
    };
    let menu_open = row_menu == Some(&menu_target);
    let right_click_shell = shell.clone();
    let right_click_target = menu_target.clone();

    let label: AnyElement = if renaming {
        scope_input(rename_input, &name)
    } else {
        super::ui::clipped_label(
            div()
                .debug_selector(move || name_selector.clone())
                .flex_1()
                .min_w(px(0.))
                .text_ellipsis()
                .text_role(type_role::SIDEBAR_ITEM)
                .text_color(theme::text::primary()),
            SharedString::from(format!("request-name-tooltip-{id}")),
            name.clone(),
            type_role::SIDEBAR_ITEM,
        )
        .into_any_element()
    };

    // The marker slot is always reserved, so the name's width and ellipsis do
    // not change when the dot appears. Only the selected saved request can be
    // edited or failing, so at most one row shows a dot.
    let unsaved_selector = format!("request-unsaved-{id}");
    let marker_color = if selected {
        match save_state {
            RequestSaveState::Edited => {
                Some(theme::protocol_accent(request.protocol, request.method))
            }
            RequestSaveState::Failed(_) => Some(theme::status::danger()),
            RequestSaveState::NoTarget | RequestSaveState::Clean => None,
        }
    } else {
        None
    };
    let marker = div()
        .flex_none()
        .w(px(6.))
        .h(px(6.))
        .rounded(px(3.))
        .bg(marker_color.unwrap_or_else(theme::interaction::transparent));
    let marker = match marker_color {
        Some(_) => marker.debug_selector(move || unsaved_selector.clone()),
        None => marker,
    };

    let begin_shell = shell.clone();
    let begin_slug = slug.to_owned();
    let delete_shell = shell.clone();
    let delete_slug = slug.to_owned();
    let move_shell = shell.clone();
    let move_slug = slug.to_owned();
    let duplicate_shell = shell.clone();
    let duplicate_slug = slug.to_owned();

    let menu_button = row_menu_button(
        shell.clone(),
        SharedString::from(format!("row-menu-request-{slug}-{id}")),
        RowMenuTarget::Request {
            slug: slug.to_owned(),
            id,
        },
    );

    let items = vec![
        menu_action(
            SharedString::from(format!("duplicate-request-{slug}-{id}")),
            i18n::t(Key::SidebarDuplicate),
            false,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = duplicate_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.duplicate_request(&duplicate_slug, id, cx);
                    });
                }
            },
        ),
        menu_action(
            SharedString::from(format!("move-request-{slug}-{id}")),
            i18n::t(Key::SidebarMoveToEllipsis),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = move_shell.upgrade() {
                    let focus = shell.update(cx, |shell, cx| {
                        shell.open_move_picker(
                            MoveTarget::Request {
                                slug: move_slug.clone(),
                                id,
                            },
                            cx,
                        )
                    });
                    window.focus(&focus);
                }
            },
        ),
        menu_action(
            SharedString::from(format!("rename-request-{row_slug}-{id}")),
            i18n::t(Key::SidebarRename),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = begin_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.begin_rename(
                            RenameTarget::Request {
                                slug: begin_slug.clone(),
                                id,
                            },
                            window,
                            cx,
                        );
                    });
                }
            },
        ),
        menu_separator(),
        menu_action(
            SharedString::from(format!("delete-request-{delete_slug}-{id}")),
            i18n::t(Key::CommonDelete),
            true,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = delete_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.request_delete(
                            DeleteTarget::Request {
                                slug: delete_slug.clone(),
                                id,
                            },
                            cx,
                        );
                    });
                }
            },
        ),
    ];

    let menu = menu_open
        .then(|| row_menu_panel(shell.clone(), menu_target.clone(), row_menu_focus, items));

    let bulk_menu_panel = bulk_menu
        .filter(|menu| menu.anchor == move_target)
        .map(|menu| bulk_row_menu_panel(shell.clone(), menu, row_menu_focus));

    let picker = move_picker
        .filter(|state| state.anchor == move_target)
        .map(|state| move_picker_panel(shell.clone(), state, workspace, move_picker_focus));

    let hint = (renaming && rename_error.is_none()).then(rename_hint);
    let confirmation = if let Some(plan) = bulk_deleting {
        let (message, detail) = bulk_delete_copy(&plan, delete_tab_note);
        Some(anchored_row_overlay(
            "delete-confirm-popover",
            delete_confirmation(shell.clone(), message, detail.as_deref(), bulk_delete_focus),
        ))
    } else {
        deleting
            .then(|| {
                delete_confirmation(
                    shell.clone(),
                    i18n::msg(MessageKey::DeleteNamed, &[&name]),
                    delete_tab_note,
                    None,
                )
            })
            .map(|child| anchored_row_overlay("delete-confirm-popover", child))
    };
    let error = rename_error.map(rename_error_panel);

    let rails = tree_rails(&format!("request-row-{id}"), depth, theme::border::subtle());

    let shell_row = if selected {
        super::ui::row_shell_for(
            true,
            theme::protocol_accent(request.protocol, request.method),
        )
    } else if bulk_selected {
        super::ui::bulk_row_shell()
    } else {
        super::ui::row_shell_for(
            false,
            theme::protocol_accent(request.protocol, request.method),
        )
    };
    let click_target = MoveTarget::Request {
        slug: slug.to_owned(),
        id,
    };
    let check_selector = format!("bulk-check-request-{id}");
    let mut row = shell_row
        .id(SharedString::from(format!("request-row-{id}")))
        .debug_selector(move || selector.clone())
        .relative()
        .children(rails)
        .on_click(move |event, _, cx| {
            cx.stop_propagation();
            if renaming {
                return;
            }
            if let Some(shell) = row_weak.upgrade() {
                let target = click_target.clone();
                let modifiers = event.modifiers();
                shell.update(cx, |shell, cx| {
                    shell.click_sidebar_target(target, modifiers, cx);
                });
            }
        })
        // Right-click opens the same action menu without opening or selecting
        // the request.
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            let Some(shell) = right_click_shell.upgrade() else {
                return;
            };
            let focus = shell.update(cx, |shell, cx| {
                shell.right_click_sidebar_target(right_click_target.clone(), cx)
            });
            window.focus(&focus);
        });
    // A press that moves beyond gpui's drag threshold starts moving the
    // request instead of opening it, so one gesture is either a click or a
    // drag. The ghost names the request the user grabbed.
    if let Some(SidebarDragSource { payload, ghost }) = drag {
        let drag_state = state.clone();
        let begin_payload = payload.clone();
        row = row.on_drag(payload, move |_, _, _, cx| {
            drag_state.update(cx, |state, cx| state.begin_sidebar_drag(&begin_payload, cx));
            cx.new(|_| ghost.clone())
        });
    }
    row.child(
        div()
            .flex()
            .flex_1()
            .min_w(px(0.))
            .items_center()
            .overflow_hidden()
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w(px(0.))
                    .items_center()
                    .overflow_hidden()
                    .pl(layout::tree_indent(depth))
                    .children(selected.then(|| selection_marker(format!("request-selected-{id}"))))
                    .child(tree_leaf_slot())
                    .child(label),
            )
            .child(marker)
            .child(
                sidebar_meta_column()
                    .debug_selector(move || method_slot_selector.clone())
                    .ml(space::S2)
                    .justify_start()
                    .child(
                        (if selected {
                            super::ui::protocol_label_selected(request.protocol, request.method)
                        } else {
                            super::ui::protocol_label(request.protocol, request.method)
                        })
                        .debug_selector(move || method_selector.clone())
                        .text_role(type_role::MICRO_STRONG),
                    ),
            ),
    )
    .child(menu_button)
    .children(bulk_selected.then(|| bulk_check(check_selector)))
    .children(menu)
    .children(bulk_menu_panel)
    .children(picker)
    .children(confirmation)
    .children(error)
    .children(hint)
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn environment_row(
    state: Entity<AppState>,
    shell: gpui::WeakEntity<super::AppShell>,
    entry: &posthaste_core::storage::LoadedEnvironment,
    active: Option<&str>,
    workspace: &WorkspaceState,
    rename_input: Option<&Entity<TextInput>>,
    row_menu: Option<&RowMenuTarget>,
    row_menu_focus: Option<&FocusHandle>,
    accent: gpui::Rgba,
) -> AnyElement {
    let slug = entry.slug.clone();
    let name = entry.environment.name.clone();
    let is_active = active == Some(slug.as_str());
    let renaming =
        workspace.rename_target == Some(RenameTarget::Environment { slug: slug.clone() });
    let deleting =
        workspace.delete_target == Some(DeleteTarget::Environment { slug: slug.clone() });
    let rename_error = renaming.then(|| workspace.rename_error.clone()).flatten();

    let selector = format!("environment-row-{slug}");
    let row_state = state.clone();
    let row_slug = slug.clone();
    let menu_target = RowMenuTarget::Environment { slug: slug.clone() };
    let menu_open = row_menu == Some(&menu_target);
    let right_click_shell = shell.clone();
    let right_click_target = menu_target.clone();

    let label: AnyElement = if renaming {
        scope_input(rename_input, &name)
    } else {
        super::ui::clipped_label(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_ellipsis()
                .text_role(type_role::SIDEBAR_ITEM)
                .text_color(theme::text::primary()),
            SharedString::from(format!("environment-label-{slug}")),
            name.clone(),
            type_role::SIDEBAR_ITEM,
        )
        .into_any_element()
    };

    let begin_shell = shell.clone();
    let begin_slug = slug.clone();
    let delete_shell = shell.clone();
    let delete_slug = slug.clone();

    let menu_button = row_menu_button(
        shell.clone(),
        SharedString::from(format!("row-menu-environment-{slug}")),
        RowMenuTarget::Environment { slug: slug.clone() },
    );

    let items = vec![
        menu_action(
            SharedString::from(format!("rename-environment-{slug}")),
            i18n::t(Key::SidebarRename),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = begin_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.begin_rename(
                            RenameTarget::Environment {
                                slug: begin_slug.clone(),
                            },
                            window,
                            cx,
                        );
                    });
                }
            },
        ),
        menu_action(
            SharedString::from(format!("delete-environment-{slug}")),
            i18n::t(Key::CommonDelete),
            true,
            move |_, _, cx| {
                cx.stop_propagation();
                if let Some(shell) = delete_shell.upgrade() {
                    shell.update(cx, |shell, cx| {
                        shell.request_delete(
                            DeleteTarget::Environment {
                                slug: delete_slug.clone(),
                            },
                            cx,
                        );
                    });
                }
            },
        ),
    ];

    let menu = menu_open
        .then(|| row_menu_panel(shell.clone(), menu_target.clone(), row_menu_focus, items));

    let hint = (renaming && rename_error.is_none()).then(rename_hint);
    // Environments are not request targets, so a delete leaves every tab linked.
    let confirmation = deleting
        .then(|| {
            delete_confirmation(
                shell.clone(),
                i18n::msg(MessageKey::DeleteNamed, &[&name]),
                Some(i18n::t(Key::EnvironmentDeletePrivateValues)),
                None,
            )
        })
        .map(|child| anchored_row_overlay("delete-confirm-popover", child));
    let error = rename_error.map(rename_error_panel);

    // Selecting this row activates it, so the highlighted background and the
    // radio dot mark the same state: this environment is what sends resolve
    // with and what the table shows.
    super::ui::row_shell_for(is_active, accent)
        .id(SharedString::from(format!("environment-row-{slug}")))
        .debug_selector(move || selector.clone())
        .on_click(move |_, _, cx| {
            row_state.update(cx, |state, cx| {
                state.select_environment(Some(row_slug.clone()), cx);
            });
        })
        // Right-click opens the same action menu without activating the
        // environment.
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            let Some(shell) = right_click_shell.upgrade() else {
                return;
            };
            let focus = shell.update(cx, |shell, cx| {
                shell.open_row_menu(right_click_target.clone(), cx)
            });
            window.focus(&focus);
        })
        .child(
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap(space::S6)
                .overflow_hidden()
                .children(is_active.then(|| selection_marker(format!("environment-active-{slug}"))))
                .child(radio_dot(is_active, accent))
                .child(label),
        )
        .child(menu_button)
        .children(menu)
        .children(confirmation)
        .children(error)
        .children(hint)
        .into_any_element()
}

fn scope_input(rename_input: Option<&Entity<TextInput>>, name: &str) -> AnyElement {
    match rename_input {
        Some(input) => div().flex_1().child(input.clone()).into_any_element(),
        None => div()
            .flex_1()
            .text_role(type_role::SIDEBAR_ITEM)
            .child(name.to_owned())
            .into_any_element(),
    }
}

fn delete_confirmation(
    shell: gpui::WeakEntity<super::AppShell>,
    message: String,
    detail: Option<&str>,
    cancel_focus: Option<&FocusHandle>,
) -> AnyElement {
    let confirm_shell = shell.clone();
    let cancel_shell = shell;

    super::ui::confirm_popover(
        message,
        detail.map(|detail| SharedString::from(detail.to_owned())),
        cancel_focus,
        move |_, _, cx| {
            if let Some(shell) = cancel_shell.upgrade() {
                shell.update(cx, |shell, cx| shell.cancel_delete(cx));
            }
        },
        move |_, _, cx| {
            if let Some(shell) = confirm_shell.upgrade() {
                shell.update(cx, |shell, cx| shell.confirm_delete(cx));
            }
        },
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{
        SIDEBAR_DRAG_SCROLL_STEP, SIDEBAR_DWELL, curl_import_targets, drag_source,
        drop_destination, sidebar_drag_scroll_step, sidebar_tree_row_at, split_url, sticky_chain,
        sticky_header_top, sticky_tops, tail_chars, track_sidebar_drag_dwell, tree_drag_edge,
    };
    use crate::app::{SidebarDrag, SidebarDragDwell, SidebarDragEdge};
    use crate::metrics::layout;
    use crate::views::AppShell;
    use crate::views::navigation::{NavFolder, NavRequest, SidebarItem};
    use crate::workspace::{MoveDestination, MoveTarget, SidebarSelection, WorkspaceState};
    use gpui::{Bounds, Entity, Pixels, TestAppContext, VisualTestContext, point, px};
    use posthaste_core::model::{FolderId, HttpMethod, RequestId, RequestProtocol};
    use posthaste_core::storage::WorkspaceStore;

    fn collection(slug: &str) -> SidebarItem {
        SidebarItem::Collection {
            slug: slug.to_owned(),
            name: slug.to_owned(),
            request_count: 0,
            expanded: true,
        }
    }

    fn folder(depth: usize) -> SidebarItem {
        SidebarItem::Folder {
            slug: "s".to_owned(),
            folder: NavFolder {
                id: FolderId::new(),
                name: "folder".to_owned(),
                depth,
                expanded: true,
                has_children: true,
                request_count: None,
            },
        }
    }

    fn child(depth: usize) -> SidebarItem {
        SidebarItem::EmptyFolder {
            slug: "s".to_owned(),
            id: FolderId::new(),
            depth,
        }
    }

    fn request(depth: usize) -> SidebarItem {
        SidebarItem::Request {
            slug: "s".to_owned(),
            request: NavRequest {
                id: RequestId::new(),
                name: "request".to_owned(),
                protocol: RequestProtocol::Http,
                method: HttpMethod::Get,
                depth,
            },
        }
    }

    fn tree_bounds() -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(0.)), gpui::size(px(300.), px(400.)))
    }

    fn leaked(selector: String) -> &'static str {
        Box::leak(selector.into_boxed_str())
    }

    /// A shell over `store` with a bare window, enough for the drag timers.
    fn shell_for_store(
        cx: &mut TestAppContext,
        store: WorkspaceStore,
    ) -> (Entity<AppShell>, &mut VisualTestContext) {
        cx.add_window_view(move |window, cx| AppShell::new_with_store(window, cx, store))
    }

    /// Adds a root folder to `slug` and returns its id.
    fn add_root_folder(store: &WorkspaceStore, slug: &str, name: &str) -> FolderId {
        let loaded = store.load().expect("reload");
        let mut collection = loaded
            .collections
            .iter()
            .find(|entry| entry.collection.id == slug)
            .expect("collection")
            .collection
            .clone();
        let id = collection.add_folder(name, None);
        store.save_collection(&collection).expect("save collection");
        id
    }

    #[test]
    fn the_tree_maps_pointer_positions_to_flat_rows() {
        let row = layout::TREE_ROW;
        let items = vec![
            collection("a"),
            folder(1),
            child(2),
            request(2),
            collection("b"),
        ];
        let bounds = tree_bounds();
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.), point(px(10.), px(1.))),
            Some(0),
            "the first row sits at the viewport top"
        );
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.), point(px(10.), row + px(16.))),
            Some(1),
            "a middle row follows the row pitch"
        );
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.), point(px(10.), row * 4. + px(1.))),
            Some(4),
            "the last row is reachable"
        );
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.), point(px(10.), px(399.))),
            Some(4),
            "a pointer below the content clamps to the last row"
        );
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.), point(px(-1.), px(10.))),
            None,
            "a pointer outside the viewport maps to no row"
        );
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.), point(px(10.), px(401.))),
            None
        );
        assert_eq!(
            sidebar_tree_row_at(&[], bounds, px(0.), point(px(10.), px(10.))),
            None,
            "an empty tree has no row"
        );
    }

    #[test]
    fn the_tree_maps_rows_beneath_a_scrolled_offset() {
        let row = layout::TREE_ROW;
        let items = vec![
            collection("a"),
            folder(1),
            child(2),
            request(2),
            collection("b"),
        ];
        let bounds = tree_bounds();
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.) - row, point(px(10.), row + px(16.))),
            Some(1),
            "the scroll offset shifts the row under the pointer"
        );
        assert_eq!(
            sidebar_tree_row_at(
                &items,
                bounds,
                px(0.) - row,
                point(px(10.), row * 2. + px(10.))
            ),
            Some(3),
            "below the pinned bands the content position decides again"
        );
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.) - row, point(px(10.), px(-1.))),
            None,
            "a scrolled tree still rejects pointers outside its viewport"
        );
    }

    #[test]
    fn a_pinned_sticky_header_owns_the_pointer_over_its_band() {
        let row = layout::TREE_ROW;
        let items = vec![collection("a"), folder(1), child(2), request(2)];
        let bounds = tree_bounds();
        // Scrolled by one row: the collection header is pinned at the viewport
        // top, with the open folder's header directly below it.
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.) - row, point(px(10.), px(1.))),
            Some(0),
            "the pinned collection header owns its band"
        );
        assert_eq!(
            sidebar_tree_row_at(&items, bounds, px(0.) - row, point(px(10.), row + px(1.))),
            Some(1),
            "the pinned folder header owns the band below it"
        );
        assert_eq!(
            sidebar_tree_row_at(
                &items,
                bounds,
                px(0.) - row,
                point(px(10.), row * 2. + px(1.))
            ),
            Some(3),
            "below both bands the content row is mapped again"
        );
    }

    #[test]
    fn only_container_rows_accept_a_drop() {
        let folder_item = folder(1);
        let folder_id = match &folder_item {
            SidebarItem::Folder { folder, .. } => folder.id,
            _ => unreachable!(),
        };
        assert_eq!(
            drop_destination(&collection("s")),
            Some(MoveDestination::new("s", None)),
            "a collection takes the collection root"
        );
        assert_eq!(
            drop_destination(&SidebarItem::EmptyRequests {
                slug: "s".to_owned()
            }),
            Some(MoveDestination::new("s", None)),
            "the empty-requests placeholder takes the collection root"
        );
        assert_eq!(
            drop_destination(&folder_item),
            Some(MoveDestination::new("s", Some(folder_id))),
            "a folder row takes that folder"
        );
        let empty_folder = SidebarItem::EmptyFolder {
            slug: "s".to_owned(),
            id: FolderId::new(),
            depth: 2,
        };
        let empty_id = match &empty_folder {
            SidebarItem::EmptyFolder { id, .. } => *id,
            _ => unreachable!(),
        };
        assert_eq!(
            drop_destination(&empty_folder),
            Some(MoveDestination::new("s", Some(empty_id))),
            "the empty-folder placeholder takes its folder"
        );
        assert_eq!(
            drop_destination(&request(2)),
            None,
            "a request row is not a drop target"
        );
    }

    #[test]
    fn only_request_and_folder_rows_start_a_drag_and_a_search_disables_it() {
        assert!(
            drag_source(&collection("s"), true, &SidebarSelection::default(), &[]).is_none(),
            "a collection row never drags"
        );
        let folder_item = folder(1);
        let folder_id = match &folder_item {
            SidebarItem::Folder { folder, .. } => folder.id,
            _ => unreachable!(),
        };
        let source = drag_source(&folder_item, true, &SidebarSelection::default(), &[])
            .expect("a folder row drags");
        assert_eq!(
            source.payload.lead,
            MoveTarget::Folder {
                slug: "s".to_owned(),
                id: folder_id
            }
        );
        assert!(
            drag_source(&request(2), true, &SidebarSelection::default(), &[]).is_some(),
            "a request row drags"
        );
        assert!(
            drag_source(&folder_item, false, &SidebarSelection::default(), &[]).is_none(),
            "a filtered sidebar starts no folder drag"
        );
        assert!(
            drag_source(&request(2), false, &SidebarSelection::default(), &[]).is_none(),
            "a filtered sidebar starts no request drag"
        );
    }

    #[test]
    fn drag_source_carries_the_normalized_selection_for_members() {
        let item = request(2);
        let SidebarItem::Request { slug, request: nav } = &item else {
            unreachable!();
        };
        let target = MoveTarget::Request {
            slug: slug.clone(),
            id: nav.id,
        };
        let folder_item = folder(1);
        let SidebarItem::Folder {
            folder: nav_folder, ..
        } = &folder_item
        else {
            unreachable!();
        };
        let folder_target = MoveTarget::Folder {
            slug: "s".to_owned(),
            id: nav_folder.id,
        };
        let mut selection = SidebarSelection::default();
        selection.toggle(target.clone());
        selection.toggle(folder_target.clone());
        let normalized = vec![folder_target.clone(), target.clone()];
        let source = drag_source(&item, true, &selection, &normalized).expect("selected row drags");
        assert_eq!(source.payload.targets, normalized);
        assert_eq!(source.payload.lead, target);
        assert_eq!(source.payload.selected_count, 2);
        assert!(!source.payload.replace_selection);
        assert_eq!(source.ghost.count, Some(2));

        // Dragging a row outside the set carries only that row and asks the
        // drag start to replace the set.
        let outside = request(3);
        let SidebarItem::Request {
            request: nav_outside,
            ..
        } = &outside
        else {
            unreachable!();
        };
        let outside_target = MoveTarget::Request {
            slug: "s".to_owned(),
            id: nav_outside.id,
        };
        let source =
            drag_source(&outside, true, &selection, &normalized).expect("outside row drags");
        assert_eq!(source.payload.targets, vec![outside_target.clone()]);
        assert_eq!(source.payload.lead, outside_target);
        assert!(source.payload.replace_selection);
        assert_eq!(source.ghost.count, None);
    }

    #[gpui::test]
    async fn bulk_selection_renders_count_strip_checks_and_routes_row_clicks(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("temp workspace");
        let store = WorkspaceStore::at(dir.path());
        store.load().expect("bootstrap");
        let collection = store.create_collection("Demo", 0).expect("collection");
        let slug = collection.id.clone();
        let first = store.create_request(&slug, "One").expect("one").id;
        let second = store.create_request(&slug, "Two").expect("two").id;
        let (view, cx) = shell_for_store(cx, store);
        cx.simulate_resize(gpui::size(px(1080.), px(600.)));
        let state = cx.update(|_, app| view.read(app).state.clone());
        cx.update(|_, app| state.update(app, |state, _| state.expand_collection(&slug)));
        let redraw = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                window.refresh();
                window.draw(app).clear();
            });
        };
        redraw(cx);
        let first_bounds = cx
            .debug_bounds(leaked(format!("request-row-{first}")))
            .expect("first row");
        let second_bounds = cx
            .debug_bounds(leaked(format!("request-row-{second}")))
            .expect("second row");

        cx.simulate_click(first_bounds.center(), gpui::Modifiers::secondary_key());
        cx.run_until_parked();
        redraw(cx);
        cx.simulate_click(second_bounds.center(), gpui::Modifiers::secondary_key());
        cx.run_until_parked();
        redraw(cx);

        assert!(
            cx.debug_bounds("bulk-selection-count").is_some(),
            "the count strip appears at two rows"
        );
        assert!(
            cx.debug_bounds(leaked(format!("bulk-check-request-{first}")))
                .is_some()
        );
        assert!(
            cx.debug_bounds(leaked(format!("bulk-check-request-{second}")))
                .is_some()
        );
        let check = cx
            .debug_bounds(leaked(format!("bulk-check-request-{first}")))
            .expect("first check");
        let menu = cx
            .debug_bounds(leaked(format!("row-menu-request-{slug}-{first}")))
            .expect("first row menu");
        let row = cx
            .debug_bounds(leaked(format!("request-row-{first}")))
            .expect("first row");
        assert!(
            check.left() >= menu.right(),
            "the bulk check sits in the trailing gutter without covering the row menu"
        );
        assert!(
            check.right() <= row.right(),
            "the bulk check stays inside the row surface"
        );
        cx.update(|_, app| {
            let state = state.read(app);
            assert_eq!(state.sidebar_selection().len(), 2);
            assert_eq!(state.opened_request(), None);
        });

        // Right-clicking a member opens the bulk menu, not the single menu.
        cx.simulate_mouse_down(
            second_bounds.center(),
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        redraw(cx);
        assert!(cx.debug_bounds("bulk-row-menu-panel").is_some());

        // A plain click opens the request and resets the set to one row. The
        // indicator and the second row's check disappear with it; gpui's test
        // frame retains old debug bounds, so the state carries that assertion
        // and the new frame must paint the open-request marker.
        cx.simulate_click(first_bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        cx.update(|_, app| {
            let state = state.read(app);
            assert_eq!(state.opened_request(), Some(first));
            assert_eq!(state.sidebar_selection().len(), 1);
        });
        assert!(
            cx.debug_bounds(leaked(format!("request-selected-{first}")))
                .is_some()
        );
    }

    #[test]
    fn the_drag_edge_band_lies_at_the_viewport_ends() {
        let bounds = tree_bounds();
        assert_eq!(
            tree_drag_edge(bounds, point(px(10.), px(10.))),
            Some(SidebarDragEdge::Leading)
        );
        assert_eq!(
            tree_drag_edge(bounds, point(px(10.), px(390.))),
            Some(SidebarDragEdge::Trailing)
        );
        assert_eq!(tree_drag_edge(bounds, point(px(10.), px(200.))), None);
        assert_eq!(
            tree_drag_edge(bounds, point(px(10.), px(-1.))),
            None,
            "a pointer outside the viewport belongs to no edge"
        );
    }

    #[gpui::test]
    async fn the_dwell_timer_expands_only_the_folder_it_was_restarted_for(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp workspace");
        let store = WorkspaceStore::at(dir.path());
        store.load().expect("bootstrap");
        let collection = store.create_collection("Demo", 0).expect("collection");
        let slug = collection.id.clone();
        let alpha = add_root_folder(&store, &slug, "Alpha");
        let beta = add_root_folder(&store, &slug, "Beta");

        let (view, cx) = shell_for_store(cx, store);
        let state = cx.update(|_, app| view.read(app).state.clone());
        let (alpha_dwell, beta_dwell) = (
            SidebarDragDwell {
                row: 1,
                slug: slug.clone(),
                id: alpha,
            },
            SidebarDragDwell {
                row: 2,
                slug: slug.clone(),
                id: beta,
            },
        );

        cx.update(|window, app| {
            let drag = SidebarDrag::single(MoveTarget::Folder {
                slug: slug.clone(),
                id: alpha,
            });
            state.update(app, |state, cx| state.begin_sidebar_drag(&drag, cx));
            track_sidebar_drag_dwell(&state, Some(alpha_dwell.clone()), window, app);
        });
        assert!(cx.update(|_, app| state.read(app).sidebar_drag_dwell_pending()));

        // The pointer moves to the other folder: the timer restarts for Beta,
        // and the Alpha timer it replaced expands nothing when it wakes.
        cx.update(|window, app| {
            track_sidebar_drag_dwell(&state, Some(beta_dwell), window, app);
        });
        cx.executor()
            .advance_clock(SIDEBAR_DWELL + std::time::Duration::from_millis(50));
        cx.run_until_parked();
        cx.update(|_, app| {
            let state = state.read(app);
            assert!(
                !state.folder_expanded(alpha),
                "the replaced timer does not expand its old folder"
            );
            assert!(
                state.folder_expanded(beta),
                "the current timer expands the folder under the pointer"
            );
            assert!(
                !state.sidebar_drag_dwell_pending(),
                "the fired timer leaves none pending"
            );
        });

        // A fresh dwell over Alpha, then a pointer that leaves the folder
        // before the delay: stopping the timer cancels the expansion.
        cx.update(|window, app| {
            track_sidebar_drag_dwell(&state, Some(alpha_dwell), window, app);
            track_sidebar_drag_dwell(&state, None, window, app);
        });
        cx.executor()
            .advance_clock(SIDEBAR_DWELL + std::time::Duration::from_millis(50));
        cx.run_until_parked();
        cx.update(|_, app| {
            assert!(
                !state.read(app).folder_expanded(alpha),
                "leaving the folder before the dwell expands nothing"
            );
        });
    }

    #[gpui::test]
    async fn a_held_drag_at_the_tree_edge_scrolls_to_the_end(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp workspace");
        let store = WorkspaceStore::at(dir.path());
        store.load().expect("bootstrap");
        let collection = store.create_collection("Demo", 0).expect("collection");
        let slug = collection.id.clone();
        let mut first = None;
        for index in 0..40 {
            let request = store
                .create_request(&slug, &format!("Request {index}"))
                .expect("request");
            first.get_or_insert(request.id);
        }
        let first = first.expect("a request");

        let (view, cx) = shell_for_store(cx, store);
        cx.simulate_resize(gpui::size(px(1080.), px(600.)));
        cx.run_until_parked();
        let state = cx.update(|_, app| view.read(app).state.clone());
        cx.update(|_, app| state.update(app, |state, _| state.expand_collection(&slug)));
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });

        let scroll = cx.update(|_, app| state.read(app).sidebar_drag_rows().1);
        let max_offset = scroll.0.borrow().base_handle.max_offset().height;
        assert!(max_offset > px(0.), "the tree overflows its viewport");
        let start = scroll.0.borrow().base_handle.offset().y;

        let drag = SidebarDrag::single(MoveTarget::Request {
            slug: slug.clone(),
            id: first,
        });
        let generation = cx.update(|_, app| {
            state.update(app, |state, cx| {
                state.begin_sidebar_drag(&drag, cx);
                state.begin_sidebar_drag_scroll(SidebarDragEdge::Trailing)
            })
        });
        let generation = generation.expect("the trailing edge starts a scroll timer");

        let mut frames = 0;
        let mut first_step = None;
        loop {
            let advanced = cx.update(|_, app| {
                state.update(app, |state, cx| {
                    sidebar_drag_scroll_step(
                        state,
                        &drag,
                        &scroll,
                        generation,
                        SidebarDragEdge::Trailing,
                        cx,
                    )
                })
            });
            if !advanced {
                break;
            }
            frames += 1;
            first_step.get_or_insert(start - scroll.0.borrow().base_handle.offset().y);
            assert!(frames < 1_000, "the auto-scroll terminates at the end");
        }
        assert!(frames > 0, "the trailing edge advances at least one frame");
        assert_eq!(
            first_step,
            Some(SIDEBAR_DRAG_SCROLL_STEP.min(max_offset)),
            "the first frame moves the tree one fixed step"
        );
        assert_eq!(
            px(0.) - scroll.0.borrow().base_handle.offset().y,
            max_offset,
            "the tree stops exactly at its end"
        );
        cx.update(|_, app| {
            let state = state.read(app);
            assert_eq!(
                state.sidebar_drag_scroll_edge(),
                None,
                "reaching the end retires the scroll token"
            );
            assert!(
                state.sidebar_drag().is_some(),
                "the drag itself is still in progress"
            );
        });
    }

    #[test]
    fn the_sticky_stack_pins_the_folder_ancestors_of_the_first_visible_row() {
        let items = vec![
            collection("a"),
            folder(1),
            child(2),
            folder(2),
            child(3),
            folder(1),
            child(1),
        ];
        assert_eq!(
            sticky_chain(&items, 0),
            Some(vec![0]),
            "the collection alone"
        );
        assert_eq!(
            sticky_chain(&items, 1),
            Some(vec![0, 1]),
            "a first-visible folder joins the stack so it can be pinned"
        );
        assert_eq!(
            sticky_chain(&items, 2),
            Some(vec![0, 1]),
            "a child pins the folders around it"
        );
        assert_eq!(
            sticky_chain(&items, 3),
            Some(vec![0, 1, 3]),
            "a nested folder joins below its ancestor"
        );
        assert_eq!(
            sticky_chain(&items, 4),
            Some(vec![0, 1, 3]),
            "a deeper child pins the full ancestor chain"
        );
        assert_eq!(
            sticky_chain(&items, 5),
            Some(vec![0, 5]),
            "a sibling folder replaces the earlier folder chain"
        );
        assert_eq!(
            sticky_chain(&items, 6),
            Some(vec![0]),
            "a direct child of the collection pins no folder"
        );
    }

    #[test]
    fn folder_headers_ride_below_their_parent_and_hand_off() {
        let row = layout::TREE_ROW;
        // The folder at row 1 owns rows 1..3 (its row and the child at row 2);
        // the sibling folder at row 3 ends that group.
        let items = vec![collection("a"), folder(1), child(2), folder(1)];
        // Mid-group: the collection sits at the viewport top and the folder one
        // row below it.
        assert_eq!(
            sticky_tops(&items, &[0, 1], 2, px(-20.), row),
            vec![px(20.), px(52.)]
        );
        // The folder's last row reaches the parent's lower edge: the folder
        // header slides up with it while the collection stays pinned.
        assert_eq!(
            sticky_tops(&items, &[0, 1], 2, px(-40.), row),
            vec![px(40.), px(64.)]
        );
    }

    #[test]
    fn the_sticky_header_pins_until_its_group_ends() {
        let row = layout::TREE_ROW;
        // Scrolled into the middle of a collection (the next collection is
        // row 10): the header stays at the viewport top, `-scroll_offset.y`.
        assert_eq!(
            sticky_header_top(px(-105.), row, Some(10)),
            px(105.),
            "mid-group the header is pinned to the viewport top"
        );
        // The group's last row (index next - 1) reaches the viewport top: the
        // header starts moving up with it instead of staying glued there.
        assert_eq!(
            sticky_header_top(row * -9., row, Some(10)),
            row * 9.,
            "the last row pushes the header up"
        );
        assert_eq!(
            sticky_header_top(row * -9.5, row, Some(10)),
            row * 9.,
            "the header slides with its group's last row"
        );
        // The last collection has no successor; its header simply stays put.
        assert_eq!(sticky_header_top(px(-105.), row, None), px(105.));
    }

    #[test]
    fn curl_import_targets_list_every_collection_id_and_name() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let store = WorkspaceStore::at(dir.path());
        store.load().expect("bootstrap workspace");
        let alpha = store.create_collection("Alpha", 0).expect("alpha");
        let beta = store.create_collection("Beta", 1).expect("beta");
        let workspace = WorkspaceState::load(store);

        assert_eq!(
            curl_import_targets(&workspace),
            vec![
                (alpha.id.clone(), alpha.name.clone()),
                (beta.id.clone(), beta.name.clone()),
            ],
            "the picker offers every collection by identifier and name"
        );
    }

    #[test]
    fn urls_split_into_origin_and_path() {
        assert_eq!(
            split_url("http://10.20.164.75/e2b-gateway/health"),
            ("http://10.20.164.75", "/e2b-gateway/health")
        );
        assert_eq!(
            split_url("https://example.com/a/b?q=1"),
            ("https://example.com", "/a/b?q=1")
        );
    }

    #[test]
    fn a_url_without_a_path_keeps_its_origin_alone() {
        assert_eq!(
            split_url("https://example.com"),
            ("https://example.com", "")
        );
        assert_eq!(
            split_url("https://example.com:8443"),
            ("https://example.com:8443", "")
        );
        assert_eq!(split_url("example.com/a"), ("example.com", "/a"));
    }

    #[test]
    fn long_paths_keep_the_tail_that_names_the_endpoint() {
        let path = "/api/v1/very/long/collection/name/health";
        let shown = tail_chars(path, 14);

        assert_eq!(shown.chars().count(), 15, "ellipsis plus the budget");
        assert_eq!(shown, "…on/name/health");
    }

    #[test]
    fn short_paths_are_kept_verbatim() {
        assert_eq!(tail_chars("/health", 30), "/health");
        assert_eq!(tail_chars("", 30), "");
    }
}
