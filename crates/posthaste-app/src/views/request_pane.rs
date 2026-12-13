//! Request pane with the URL primary row, the request tabs, and the Send /
//! Cancel command.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, Entity, InteractiveElement, IntoElement, KeyBinding,
    ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled, WeakEntity, Window,
    actions, div, px, svg,
};
use posthaste_core::model::{FolderId, HttpMethod, RequestProtocol};

use super::request_editor::{RequestEditor, RequestTab};
use super::scroll_edge;
use super::tree;
use crate::app::{AppState, DraftOrigin, SaveDestination};
use crate::i18n::{self, Key, MessageKey};
use crate::metrics::{TypeStyle as _, layout, radius, space, type_role};
use crate::shell_widgets::{SavePickerCreateEdit, SavePickerCreateKind, ShellWidgets};
use crate::theme;
use crate::views::AppShell;
use crate::ws_session::WsPhase;

actions!(posthaste_request_pane, [SendRequest]);

/// Width of the section row's scroll edge: the gradient and its click target.
/// It matches the request tab strip's edge so the two rows read as one set.
const SECTION_EDGE_WIDTH: f32 = 22.;

/// How far one press of a section arrow moves the row. The labels are short,
/// so a tab-strip-sized 240 px step would jump straight to the end; 160 px
/// moves roughly two chips and brings Description into view.
const SECTION_SCROLL_STEP: Pixels = px(160.);

/// Which overflow edges of the section row need a fade, as
/// `(leading, trailing)`.
///
/// `scrolled` is the content's displacement as a positive distance: zero at the
/// first tab, equal to `max_offset` at the last. The leading edge only has
/// content past it once the group has scrolled away from its start, and the
/// trailing edge only until it reaches its end. A group that fits has neither.
pub(super) fn section_fade_sides(scrolled: Pixels, max_offset: Pixels) -> (bool, bool) {
    (
        scrolled > px(0.),
        max_offset > px(0.) && scrolled < max_offset,
    )
}

/// Key bindings for the request pane. Registered once by `main`.
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![KeyBinding::new(
        super::shortcuts::SEND.keystroke,
        SendRequest,
        Some("RequestPane"),
    )]
}

pub fn send_label(app: &AppState) -> &'static str {
    if app.draft_protocol() == RequestProtocol::WebSocket {
        // Connect, cancel the attempt, or disconnect: every activation is a
        // valid session action, and the label says which one it is now.
        return match app.ws_phase() {
            WsPhase::Connecting => i18n::t(Key::CommonCancel),
            WsPhase::Connected => i18n::t(Key::ActionDisconnect),
            _ => i18n::t(Key::ActionConnect),
        };
    }
    if app.shell().is_in_flight() {
        i18n::t(Key::CommonCancel)
    } else {
        i18n::t(Key::ActionSend)
    }
}

/// Title and subtitle of the save destination dialog.
///
/// A replayed history snapshot is not a saved request, so the dialog says that
/// confirming creates a new one instead of retargeting the snapshot.
pub fn save_picker_copy(app: &AppState) -> (&'static str, &'static str) {
    match app.draft_origin() {
        DraftOrigin::UnlinkedHistory => (
            i18n::t(Key::RequestSaveAsNew),
            i18n::t(Key::RequestHistoryNotLinked),
        ),
        _ => (
            i18n::t(Key::RequestSaveTitle),
            i18n::t(Key::RequestSaveSubtitle),
        ),
    }
}

/// The primary module's head: the request name row, then the method, URL, and
/// Send row. It spans the full width above the split, so a URL is read at the
/// window's width whatever the divider position and only the request body below
/// it takes part in the left/right split.
///
/// The head owns the module's top corners and its only interior line: one
/// hairline closes the row along its bottom edge, and the request and response
/// wells continue the same surface below it. The name row shares that surface
/// and accent border, so the name reads as the request's title rather than as
/// separate chrome.
pub fn render_head(
    state: Entity<AppState>,
    widgets: &ShellWidgets,
    app: &AppState,
    cx: &App,
    window: &mut Window,
) -> impl IntoElement {
    let shell = widgets.shell.clone();
    let in_flight = app.shell().is_in_flight();
    let send_label = send_label(app);
    let state_for_click = state.clone();
    let state_for_shortcut = state.clone();
    let editor = app.request_editor().clone();
    let method = editor.read(cx).method();
    let protocol = editor.read(cx).protocol();
    let phase = app.ws_phase();
    let menu_open = editor.read(cx).method_menu_open();
    let url_input = editor.read(cx).url_input();
    let url_focused = url_input.read(cx).is_focused(window);
    let accent = theme::protocol_accent(protocol, method);
    let roles = theme::accent_roles(accent);
    let url_error = editor.read(cx).url_error().map(str::to_owned);
    // The open state only tints the control here. The preview itself is a
    // dialog mounted by the shell, because it dims and covers the whole window.
    let script_open = editor.read(cx).script_preview_format().is_some();

    let url_error = url_error.map(|message| {
        div()
            .debug_selector(|| "request-url-error".to_owned())
            .flex()
            .items_center()
            .gap(space::S6)
            .text_role(type_role::META)
            .text_color(theme::status::danger())
            .child(
                div()
                    .w(px(4.))
                    .h(px(4.))
                    .flex_none()
                    .rounded(px(2.))
                    .bg(theme::status::danger()),
            )
            .child(message)
    });

    let name_row = head_name_row(state.clone(), widgets, app, window, roles);

    div()
        .key_context("RequestPane")
        .on_action(move |_: &SendRequest, _, cx| {
            state_for_shortcut.update(cx, |state, cx| state.toggle_send(cx));
        })
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        // The row is the module's head, so it rounds the module's top corners
        // and closes it with one hairline along its bottom edge. Its padding
        // keeps the row clear of the corner curves.
        .child(
            div()
                .debug_selector(|| "request-head".to_owned())
                .flex()
                .flex_col()
                .gap(space::S6)
                .px(layout::PANE_PADDING)
                .py(space::S8)
                .bg(theme::surface::surface())
                // On macOS the caption row above shares this surface and
                // reaches the window's top edge, so the module's head does not
                // round its top corners.
                .rounded_t(if cfg!(target_os = "macos") {
                    px(0.)
                } else {
                    radius::PANEL
                })
                .border_b_1()
                .border_color(roles.border_subtle())
                .child(name_row)
                .child(command_bar(
                    editor.clone(),
                    method,
                    protocol,
                    roles,
                    menu_open,
                    url_focused,
                    script_open,
                    url_input,
                    in_flight,
                    phase,
                    send_label,
                    state_for_click,
                    shell,
                ))
                .children(url_error),
        )
}

/// The head's name row: the active request's full name, editable in place.
///
/// The name is itself the edit control: it takes its text's width, answers the
/// pointer with a wash, and opens the same editor as the pencil beside it.
/// A long name still shrinks and clips under pressure. While editing, the
/// field is sized to the name it holds rather than to the row — a field that
/// spans the row would read as a second URL bar and strand its own hint at the
/// far rail — and the hint or error sits just after it. The blank number a chip
/// may carry is not part of the name and never reaches this row.
///
/// The request-level actions share the row: the name, its rename action, and
/// the revert action with its two-step confirmation. The name is the only child
/// that can shrink, so a long name truncates around the confirmation instead of
/// moving it or the URL row beneath.
fn head_name_row(
    state: Entity<AppState>,
    widgets: &ShellWidgets,
    app: &AppState,
    window: &mut Window,
    roles: theme::AccentRoles,
) -> gpui::Div {
    let shell = widgets.shell.clone();
    let head_renaming = app.head_rename() == Some(app.active_tab_id());
    let revert_controls: Option<gpui::AnyElement> =
        (!head_renaming && app.can_revert()).then(|| {
            if app.revert_confirmation_open() {
                div()
                    .debug_selector(|| "request-revert-confirmation".to_owned())
                    .flex()
                    .items_center()
                    .flex_none()
                    .gap(space::S6)
                    .child(
                        div()
                            .text_role(type_role::MICRO)
                            .text_color(theme::text::tertiary())
                            .child(i18n::t(Key::RequestRevertQuestion)),
                    )
                    .child(revert_button(
                        "request-revert-confirm",
                        i18n::t(Key::RequestRevert),
                        None,
                        roles,
                        state.clone(),
                        |state, cx| state.confirm_revert(cx),
                    ))
                    .child(revert_button(
                        "request-revert-cancel",
                        i18n::t(Key::CommonCancel),
                        None,
                        roles,
                        state.clone(),
                        |state, cx| state.cancel_revert(cx),
                    ))
                    .into_any_element()
            } else {
                // The collapsed action is the row's other glyph control, so it
                // reads as an action beside the pencil rather than as a tab.
                // The tooltip carries the sentence a label would have shown.
                let revert_state = state.clone();
                super::ui::icon_button_with(
                    "request-revert",
                    svg()
                        .path(crate::assets::UNDO)
                        .w(px(14.))
                        .h(px(14.))
                        .text_color(roles.ink_primary()),
                    roles,
                )
                .debug_selector(|| "request-revert".to_owned())
                .flex_none()
                .tooltip(move |_, cx| {
                    cx.new(|_| super::ui::TextTooltip::new(i18n::t(Key::RequestRevertHint)))
                        .into()
                })
                .on_click(move |_, _, cx| {
                    revert_state.update(cx, |state, cx| state.begin_revert(cx));
                })
                .into_any_element()
            }
        });
    let request_name = app.active_request_name();
    let rename_input = widgets.rename_input().cloned();
    let rename_error = app.workspace().rename_error.clone();
    // The committed name fixes the field's width, so typing inside it never
    // reflows the row. It is the name's shaped width plus the field's padding
    // and typing room, floored so a short name still gets a usable field; the
    // wrapper shrinks with the row, so a long name takes what it needs.
    let rename_width = {
        let name: SharedString = request_name.clone().into();
        let measured = super::ui::shaped_width(window, &name, type_role::FIELD);
        (measured + layout::NAME_FIELD_SLACK).max(layout::NAME_FIELD_MIN)
    };

    div()
        .debug_selector(|| "request-name-row".to_owned())
        .flex()
        .items_center()
        .h(layout::CONTROL_COMPACT)
        .gap(space::S6)
        .child(if head_renaming {
            match rename_input {
                Some(input) => div()
                    .flex()
                    .w(rename_width)
                    .min_w(px(0.))
                    .child(input)
                    .into_any_element(),
                None => div().w(rename_width).min_w(px(0.)).into_any_element(),
            }
        } else {
            let name_shell = shell.clone();
            super::ui::clipped_label(
                div()
                    .debug_selector(|| "request-name-label".to_owned())
                    // Content-width rather than `flex_1`: the name hugs its
                    // text and the pencil sits right after it. A long name
                    // still shrinks to the row and clips with an ellipsis.
                    .flex_initial()
                    .min_w(px(0.))
                    .text_ellipsis()
                    .text_role(type_role::BODY_STRONG)
                    .text_color(roles.ink_primary()),
                "request-name-label",
                request_name,
                type_role::BODY_STRONG,
            )
            // The name edits itself: the same click as the pencil. The wash
            // runs 4 px past the text on each side and its negative margin
            // gives that back, so the name still starts on the rail shared
            // with the row beneath it; the vertical padding lets the pill fill
            // the row instead of hugging the glyphs. The clipped-name tooltip
            // still explains a name the row had to cut.
            .px(space::S4)
            .py(space::S2)
            .ml(px(-4.))
            .rounded(radius::ROW)
            .cursor_pointer()
            .hover(move |style| style.bg(theme::interaction::hover_wash()))
            .on_click(move |_, window, cx| {
                if let Some(shell) = name_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.begin_head_rename(window, cx));
                }
            })
            .into_any_element()
        })
        .child(if head_renaming {
            // The hint or error is the field's caption, not a row accessory:
            // it sits one step past the row gap so it reads with the field.
            match rename_error {
                Some(message) => div()
                    .debug_selector(|| "request-name-error".to_owned())
                    .flex_none()
                    .ml(space::S6)
                    .text_role(type_role::MICRO)
                    .text_color(theme::status::danger())
                    .child(message)
                    .into_any_element(),
                None => div()
                    .debug_selector(|| "request-name-hint".to_owned())
                    .flex_none()
                    .ml(space::S6)
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::SidebarRenameHint))
                    .into_any_element(),
            }
        } else {
            let rename_shell = shell.clone();
            super::ui::icon_button_with(
                "request-head-rename",
                svg()
                    .path(crate::assets::PENCIL)
                    .w(px(14.))
                    .h(px(14.))
                    .text_color(roles.ink_primary()),
                roles,
            )
            .debug_selector(|| "request-head-rename".to_owned())
            .flex_none()
            .tooltip(|_, cx| {
                cx.new(|_| super::ui::TextTooltip::new(i18n::t(Key::SidebarRename)))
                    .into()
            })
            .on_click(move |_, window, cx| {
                if let Some(shell) = rename_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.begin_head_rename(window, cx));
                }
            })
            .into_any_element()
        })
        .children(revert_controls)
}

/// The request panel below the primary module: the section tabs and the
/// scrolling editor. This is the half of the request panel that takes part in
/// the left/right split.
pub fn render(state: Entity<AppState>, app: &AppState, cx: &App) -> impl IntoElement {
    let roles = theme::accent_roles(theme::protocol_accent(
        app.draft_protocol(),
        app.request_editor().read(cx).method(),
    ));
    let state_for_shortcut = state.clone();
    let editor = app.request_editor().clone();
    let method = editor.read(cx).method();
    let protocol = app.draft_protocol();
    let tab = editor.read(cx).tab();
    let section_tab_scroll = editor.read(cx).section_tab_scroll();
    let section_tab_glide = editor.read(cx).section_tab_glide();
    // The fades describe the previous frame's scroll, the same one-frame lag
    // the document strip accepts for its edges. `ScrollHandle` reports the
    // content's displacement, which is zero at the leading edge and becomes
    // negative as the group scrolls right, so progress is its negation.
    let (fade_leading, fade_trailing) = section_fade_sides(
        px(0.) - section_tab_scroll.offset().x,
        section_tab_scroll.max_offset().width,
    );
    let focus_next_editor = editor.clone();
    let focus_previous_editor = editor.clone();

    let tabs = RequestTab::offered(protocol).map(|candidate| {
        let selected = candidate == tab;
        let tab_editor = editor.clone();
        super::ui::tab(
            crate::i18n::t(candidate.label()),
            selected,
            theme::protocol_accent(protocol, method),
        )
        .id(SharedString::from(format!(
            "request-tab-{}",
            candidate.selector()
        )))
        .debug_selector(move || candidate.selector().to_owned())
        .on_click(move |_, _, cx| {
            tab_editor.update(cx, |editor, cx| editor.set_tab(candidate, cx));
        })
    });

    div()
        .key_context("RequestPane")
        .on_action(move |_: &SendRequest, _, cx| {
            state_for_shortcut.update(cx, |state, cx| state.toggle_send(cx));
        })
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        // The pane paints no background of its own: its chrome bands are the
        // canvas, which merges with the gutter, and the surface between them is
        // a rounded well (below) so the region has no hard-edged rectangle to
        // break the window's corner rhythm.
        .child(
            div()
                .key_context("RequestEditor")
                .on_action(
                    move |_: &super::request_editor::FocusNext,
                          window: &mut Window,
                          cx: &mut App| {
                        focus_next_editor
                            .update(cx, |editor, cx| editor.advance_focus(1, window, cx));
                    },
                )
                .on_action(
                    move |_: &super::request_editor::FocusPrevious,
                          window: &mut Window,
                          cx: &mut App| {
                        focus_previous_editor
                            .update(cx, |editor, cx| editor.advance_focus(-1, window, cx));
                    },
                )
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(space::S8)
                .px(layout::PANE_PADDING)
                .py(space::S8)
                // The content surface continues the head's surface, so it
                // rounds only the module's bottom corners; its top edge meets
                // the head's hairline directly. Its padding keeps rows clear of
                // the corner curves.
                .bg(theme::surface::surface())
                .rounded_b(radius::PANEL)
                // The section row is the tab group's alone: request-level
                // actions live in the name row above, so nothing competes with
                // the chips for width and nothing truncates beside them.
                .child(
                    div()
                        .debug_selector(|| "request-section-row".to_owned())
                        .flex()
                        .items_center()
                        .flex_none()
                        .border_b_1()
                        .border_color(roles.border_subtle())
                        .child(
                            // The wrapper takes the shrinkage, so the scroller
                            // inside it is always narrowed to the room left.
                            // No `flex_grow`: the chips hug their content until
                            // they outgrow the row, then the group narrows and
                            // scrolls. The fades are siblings of the scroller,
                            // so they stay on the viewport's edge while the
                            // chips move under them.
                            div()
                                .debug_selector(|| "request-tabs".to_owned())
                                .relative()
                                .flex_shrink()
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .id("request-section-tabs")
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .min_w(px(0.))
                                        .overflow_x_scroll()
                                        .track_scroll(&section_tab_scroll)
                                        .children(tabs),
                                )
                                .children(fade_leading.then(|| {
                                    section_edge(true, &section_tab_scroll, &section_tab_glide)
                                }))
                                .children(fade_trailing.then(|| {
                                    section_edge(false, &section_tab_scroll, &section_tab_glide)
                                })),
                        ),
                )
                // The tab owns its scroll region so it can pin a toolbar of
                // its own (the body mode row) above the scrolling content.
                .child(
                    div()
                        .id("request-tab-content")
                        .debug_selector(|| "request-tab-content".to_owned())
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .child(editor.clone()),
                ),
        )
}

/// The modal save dialog for an untargeted draft.
///
/// It dims the window and centers a dialog because every inline position tried
/// either covered the request editor or read as unrelated chrome. A collection
/// row is itself the "collection root" destination, so the list never repeats a
/// separate root entry; folders nest underneath their collection with a guide
/// and an indent. Clicking a row only selects it; the footer's Save action
/// writes, so both the name and the destination are settled before any file
/// exists.
pub(crate) fn save_picker_modal(
    widgets: &ShellWidgets,
    shell: Entity<AppShell>,
    app: &AppState,
) -> AnyElement {
    let workspace = app.workspace();
    let selected = app.save_picker_destination().cloned();
    let accent = theme::protocol_accent(app.draft_protocol(), app.draft_method());
    let roles = theme::accent_roles(accent);
    let editing = widgets.save_picker_create();
    let list =
        save_picker_destination_list(workspace, &selected, editing, accent, roles, shell.clone());

    let dismiss_shell = shell.clone();
    let dismiss = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
        dismiss_shell.update(cx, |shell, cx| {
            shell.close_save_picker(cx);
            let state = shell.state.clone();
            state.update(cx, |state, cx| state.focus_active_editor(window, cx));
        });
    });
    let cancel = dismiss.clone();

    // The pinned actions name what they create, and the folder action names
    // the selected destination it will land in: the folder itself, or the
    // collection root.
    let target = selected
        .as_ref()
        .and_then(|destination| match destination.folder_id {
            Some(folder_id) => workspace
                .folder(&destination.slug, folder_id)
                .map(|folder| folder.name.clone()),
            None => workspace
                .collection(&destination.slug)
                .map(|entry| entry.collection.name.clone()),
        });
    let folder_context = target
        .as_ref()
        .map(|name| i18n::msg(MessageKey::SavePickerFolderTarget, &[name]));
    let folder_shell = shell.clone();
    let new_folder_row = save_create_action_row(
        "save-picker-new-folder",
        i18n::t(Key::SidebarNewFolder),
        folder_context,
        editing.is_none() && selected.is_some(),
        roles,
        move |window, cx| {
            folder_shell.update(cx, |shell, cx| shell.create_save_picker_folder(window, cx));
        },
    );
    let collection_shell = shell.clone();
    let new_collection_row = save_create_action_row(
        "save-picker-new-collection",
        i18n::t(Key::SidebarNewCollection),
        None,
        editing.is_none(),
        roles,
        move |window, cx| {
            collection_shell.update(cx, |shell, cx| {
                shell.create_save_picker_collection(window, cx)
            });
        },
    );
    let submit_shell = shell.clone();
    let name_shell = shell;
    let name_field: AnyElement = match widgets.save_picker_name() {
        Some(input) => div()
            .id("save-picker-name-row")
            .debug_selector(|| "save-picker-name".to_owned())
            .flex()
            // Clicking the request-name field is a click-away: an unconfirmed
            // create is withdrawn before the field takes the keyboard.
            .on_click(move |_, window, cx| {
                name_shell.update(cx, |shell, cx| shell.cancel_save_picker_create(window, cx));
            })
            .child(input.clone())
            .into_any_element(),
        None => div().into_any_element(),
    };
    let editor_hint = widgets.save_picker_create().map(|_| {
        div()
            .debug_selector(|| "save-picker-editor-hint".to_owned())
            .text_role(type_role::MICRO)
            .text_color(theme::text::tertiary())
            .child(i18n::t(Key::SavePickerEditorHint))
    });
    let error_line = app.save_picker_error().map(|message| {
        div()
            .id("save-picker-error")
            .debug_selector(|| "save-picker-error".to_owned())
            .text_role(type_role::MICRO)
            .text_color(theme::status::danger())
            .child(message.to_owned())
    });
    let (title, subtitle) = save_picker_copy(app);

    let mut dialog = super::ui::modal(
        "save-picker",
        crate::metrics::modal::NARROW,
        move |window, cx| dismiss(window, cx),
    )
    .max_height(crate::metrics::modal::TALL_BODY)
    .title(title)
    .subtitle(subtitle)
    .body(div().h(px(1.)).bg(roles.border_subtle()))
    .body(
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::PlaceholderName)),
            )
            .child(name_field),
    )
    .body(
        div().flex().flex_col().gap(px(4.)).child(list).child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .pt(space::S4)
                .border_t_1()
                .border_color(roles.border_subtle())
                .child(new_folder_row)
                .child(new_collection_row),
        ),
    );

    if let Some(error) = error_line {
        dialog = dialog.body(error);
    }

    dialog
        .actions(
            div()
                .flex()
                .items_center()
                .gap(space::S8)
                .children(editor_hint)
                .child(div().flex_1())
                .child(
                    super::ui::overlay_button_with(
                        "save-picker-cancel",
                        i18n::t(Key::CommonCancel),
                        roles,
                    )
                    .debug_selector(|| "save-picker-cancel".to_owned())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        (cancel)(window, cx);
                    }),
                )
                .child(
                    super::ui::accent_button(
                        "save-picker-submit",
                        i18n::t(Key::CommonSave),
                        accent,
                    )
                    .debug_selector(|| "save-picker-submit".to_owned())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        submit_shell.update(cx, |shell, cx| shell.submit_save_picker(window, cx));
                    }),
                ),
        )
        .into_any_element()
}

/// The dialog's destination list: every collection, then its folders in tree
/// order, with the open create editor in place of the item being named.
fn save_picker_destination_list(
    workspace: &crate::workspace::WorkspaceState,
    selected: &Option<SaveDestination>,
    editing: Option<&SavePickerCreateEdit>,
    accent: gpui::Rgba,
    roles: theme::AccentRoles,
    shell: Entity<AppShell>,
) -> AnyElement {
    let mut rows: Vec<AnyElement> = Vec::new();
    for (index, entry) in workspace.collections.iter().enumerate() {
        let slug = entry.collection.id.clone();
        if index > 0 {
            rows.push(
                div()
                    .flex_none()
                    .h(px(1.))
                    .mx(space::S4)
                    .bg(roles.border_subtle())
                    .into_any_element(),
            );
        }
        let destination = SaveDestination {
            slug: slug.clone(),
            folder_id: None,
        };
        let selected_here = selected.as_ref().is_some_and(|row| *row == destination);
        let editing_here = editing
            .is_some_and(|edit| edit.kind == SavePickerCreateKind::Collection && edit.slug == slug);
        if editing_here {
            let edit = editing.expect("the matched editor is open");
            rows.push(save_create_edit_row(
                edit.input.clone(),
                format!("save-collection-{slug}"),
                "save-picker-collection-edit",
                accent,
                selected_here,
                0,
                None,
            ));
        } else {
            rows.push(save_destination_row(
                shell.clone(),
                format!("save-collection-{slug}"),
                destination.clone(),
                entry.collection.name.clone(),
                0,
                accent,
                selected_here,
            ));
        }
        let tree = tree::Tree::new(entry);
        push_save_destinations(
            &mut rows,
            &tree,
            None,
            1,
            &slug,
            selected,
            accent,
            shell.clone(),
            editing,
        );
    }

    if rows.is_empty() {
        div()
            .px(space::S6)
            .py(space::S8)
            .text_role(type_role::META)
            .text_color(theme::text::tertiary())
            .child(i18n::t(Key::RequestNoCollection))
            .into_any_element()
    } else {
        div()
            .id("save-picker-list")
            .debug_selector(|| "save-picker-list".to_owned())
            .flex()
            .flex_col()
            .gap(px(2.))
            .max_h(px(300.))
            .overflow_y_scroll()
            .children(rows)
            .into_any_element()
    }
}

/// One pinned create action under the save dialog's destination list.
///
/// The folder action names its target so a nested creation never depends on
/// reading the list; both actions are disabled while an inline editor is open,
/// and the folder action is also disabled without a destination. A disabled
/// row is a plain block: no hover wash and no click handler, so it cannot be
/// mistaken for an available action.
fn save_create_action_row(
    selector: &'static str,
    label: &'static str,
    context: Option<String>,
    enabled: bool,
    roles: theme::AccentRoles,
    action: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let plus = div()
        .flex_none()
        .text_color(theme::text::tertiary())
        .child("+");
    let label = div().min_w(px(0.)).text_ellipsis().child(label);
    let context = context.map(|context| {
        div()
            .flex_none()
            .text_role(type_role::BODY)
            .text_color(theme::text::tertiary())
            .child(format!("· {context}"))
    });
    if !enabled {
        return div()
            .id(selector)
            .debug_selector(move || selector.to_owned())
            .flex()
            .items_center()
            .h(layout::ROW)
            .px(space::S8)
            .rounded(radius::ROW)
            .border_l(px(2.))
            .border_color(theme::interaction::transparent())
            .gap(space::S6)
            .text_role(type_role::BODY)
            .text_color(theme::text::tertiary())
            .child(plus)
            .child(label)
            .children(context)
            .into_any_element();
    }
    super::ui::row_shell(false)
        .id(selector)
        .debug_selector(move || selector.to_owned())
        .gap(space::S6)
        .text_role(type_role::BODY)
        .text_color(roles.ink_primary())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            (action)(window, cx);
        })
        .child(plus)
        .child(label)
        .children(context)
        .into_any_element()
}

/// The script preview as a modal dialog.
///
/// It is a dialog rather than a panel under the URL row because the preview is
/// a snapshot to read and copy, not something to watch while editing: the
/// dimmer blocks the draft, so the script cannot change under the text box.
/// Escape, the Close control, and a click on the backdrop all dismiss it.
///
/// The preview keeps its layer while the Cookies dialog (priority 105) floats
/// above it, so following the preview's Cookies action shows the jar without
/// taking the script off the screen; the dialog supplies the dimming then.
pub(crate) fn script_modal(editor: Entity<RequestEditor>, cx: &App) -> Option<AnyElement> {
    let view = editor.read(cx);
    // A closed preview mounts nothing.
    view.script_preview_format()?;
    let preview = view.script_view();
    let focus = view.script_focus();
    // The Cookies dialog's own dimmer sits above this one; two dim layers
    // would make the window nearly black. With the dialog open the preview
    // keeps its panel but lets the dialog supply the dimming.
    let backdrop = if view.cookies_open() {
        theme::interaction::transparent()
    } else {
        theme::surface::scrim()
    };

    let dismiss_editor = editor;
    Some(
        super::ui::modal(
            "script-preview-dialog",
            crate::metrics::modal::WIDE,
            move |_, cx| {
                dismiss_editor.update(cx, |editor, cx| editor.close_script_preview(cx));
            },
        )
        .backdrop_color(backdrop)
        .height(crate::metrics::modal::TALL_BODY)
        .focus(&focus)
        // The title and the dialog's actions are one bar, drawn by the preview
        // itself: a header row holding only Close left the controls split over
        // two lines and spent height the code could use.
        .header(preview)
        .into_any_element(),
    )
}

/// Appends `parent`'s child folders and their descendants in tree order.
#[allow(clippy::too_many_arguments)]
fn push_save_destinations(
    rows: &mut Vec<AnyElement>,
    tree: &tree::Tree<'_>,
    parent: Option<FolderId>,
    depth: usize,
    slug: &str,
    selected: &Option<SaveDestination>,
    accent: gpui::Rgba,
    shell: Entity<AppShell>,
    editing: Option<&SavePickerCreateEdit>,
) {
    for folder in tree.children(parent) {
        let destination = SaveDestination {
            slug: slug.to_owned(),
            folder_id: Some(folder.id),
        };
        let editing_here = editing.is_some_and(|edit| {
            edit.kind == SavePickerCreateKind::Folder
                && edit.slug == slug
                && edit.folder_id == Some(folder.id)
        });
        if editing_here {
            let edit = editing.expect("the matched editor is open");
            rows.push(save_create_edit_row(
                edit.input.clone(),
                format!("save-folder-{}", folder.id),
                "save-picker-folder-edit",
                accent,
                selected.as_ref().is_some_and(|row| *row == destination),
                depth,
                Some("└"),
            ));
        } else {
            rows.push(save_destination_row(
                shell.clone(),
                format!("save-folder-{}", folder.id),
                destination.clone(),
                folder.name.clone(),
                depth,
                accent,
                selected.as_ref().is_some_and(|row| *row == destination),
            ));
        }
        push_save_destinations(
            rows,
            tree,
            Some(folder.id),
            depth + 1,
            slug,
            selected,
            accent,
            shell.clone(),
            editing,
        );
    }
}

/// One selectable destination row. Clicking it selects the row; the dialog's
/// Save action performs the write.
fn save_destination_row(
    shell: Entity<AppShell>,
    selector: String,
    destination: SaveDestination,
    label: String,
    depth: usize,
    accent: gpui::Rgba,
    selected: bool,
) -> AnyElement {
    let row_shell = shell;
    let guide = destination.folder_id.map(|_| "└");
    let roles = theme::accent_roles(accent);
    let label_id = SharedString::from(format!("{selector}-label"));
    super::ui::row_shell_for(selected, accent)
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .gap(space::S6)
        .text_role(type_role::BODY)
        .text_color(if selected {
            roles.selection_ink()
        } else {
            roles.ink_primary()
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let destination = destination.clone();
            row_shell.update(cx, |shell, cx| {
                shell.select_save_destination(window, cx, &destination.slug, destination.folder_id);
            });
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(space::S6)
                .flex_1()
                .min_w(px(0.))
                .pl(layout::tree_indent(depth))
                .children(guide.map(|guide| {
                    div()
                        .flex_none()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .child(guide)
                }))
                .child(super::ui::clipped_label(
                    div().min_w(px(0.)).text_ellipsis(),
                    label_id,
                    label,
                    type_role::BODY,
                )),
        )
        .into_any_element()
}

/// The inline name editor that replaces a newly created item's destination row
/// while its name is being chosen.
///
/// It keeps the destination row's selector, indent, guide, and selected
/// styling, so selection, tests, and the row's place in the list stay coherent;
/// only the label is swapped for the field.
#[allow(clippy::too_many_arguments)]
fn save_create_edit_row(
    input: Entity<super::text_input::TextInput>,
    selector: String,
    debug: &'static str,
    accent: gpui::Rgba,
    selected: bool,
    depth: usize,
    guide: Option<&'static str>,
) -> AnyElement {
    let roles = theme::accent_roles(accent);
    super::ui::row_shell_for(selected, accent)
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .gap(space::S6)
        .text_role(type_role::BODY)
        .text_color(if selected {
            roles.selection_ink()
        } else {
            roles.ink_primary()
        })
        .child(
            div()
                .debug_selector(move || debug.to_owned())
                .flex()
                .items_center()
                .gap(space::S6)
                .flex_1()
                .min_w(px(0.))
                .pl(layout::tree_indent(depth))
                .children(guide.map(|guide| {
                    div()
                        .flex_none()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .child(guide)
                }))
                .child(div().flex_1().min_w(px(0.)).child(input)),
        )
        .into_any_element()
}

/// One overflow edge of the section row.
///
/// It is the shared scroll edge, fading into the pane surface rather than the
/// canvas, with the row's own step and hint. The edge lies over the chip cut
/// off there: a press scrolls the group instead of activating that chip, while
/// the wheel still reaches the scroller beneath.
fn section_edge(leading: bool, scroll: &gpui::ScrollHandle, glide: &Rc<Cell<u64>>) -> AnyElement {
    let (outer, inner) = if leading {
        (theme::surface::surface(), theme::surface::surface_fade())
    } else {
        (theme::surface::surface_fade(), theme::surface::surface())
    };
    scroll_edge::render(scroll_edge::ScrollEdge {
        scroll,
        glide: glide.clone(),
        leading,
        step: SECTION_SCROLL_STEP,
        width: SECTION_EDGE_WIDTH,
        outer,
        inner,
        selector: if leading {
            "request-section-tabs-scroll-left"
        } else {
            "request-section-tabs-scroll-right"
        },
        group: if leading {
            "request-section-tabs-scroll-leading"
        } else {
            "request-section-tabs-scroll-trailing"
        },
        tooltip: Key::SectionScrollHint,
        tooltip_selector: "request-section-tabs-scroll-hint",
    })
}

/// A confirmation control in the request name row, matching the history
/// header's ghost controls.
fn revert_button(
    selector: &'static str,
    label: &'static str,
    tooltip: Option<&'static str>,
    roles: theme::AccentRoles,
    state: Entity<AppState>,
    action: fn(&mut AppState, &mut gpui::Context<AppState>),
) -> gpui::AnyElement {
    let button = super::ui::ghost_button_with(selector, label, roles)
        .debug_selector(move || selector.to_owned())
        .h(layout::CONTROL_COMPACT)
        .px(space::S8)
        .text_role(type_role::MICRO)
        .text_color(roles.ink_primary())
        .on_click(move |_, _, cx| {
            state.update(cx, action);
        });
    // The action's tooltip explains what the two-step control will restore;
    // the confirmation itself carries the question in the row.
    match tooltip {
        Some(tooltip) => button
            .tooltip(move |_, cx| cx.new(|_| super::ui::TextTooltip::new(tooltip)).into())
            .into_any_element(),
        None => button.into_any_element(),
    }
}

/// Compact method dropdown. Closed it shows the current method; open it lists
/// every method above the tab content.
/// The request pane's primary row: the method trigger, a hairline, the URL,
/// and Send in one raised group. The group owns the field chrome, so the URL
/// has no fill or outline of its own and the bar is the only element that
/// reacts to hover and focus.
#[allow(clippy::too_many_arguments)]
fn command_bar(
    editor: Entity<RequestEditor>,
    method: HttpMethod,
    protocol: RequestProtocol,
    roles: theme::AccentRoles,
    menu_open: bool,
    url_focused: bool,
    script_open: bool,
    url_input: Entity<super::text_input::TextInput>,
    in_flight: bool,
    phase: &WsPhase,
    send_label: &'static str,
    state: Entity<AppState>,
    shell: WeakEntity<AppShell>,
) -> impl IntoElement {
    let accent = roles.accent();
    let websocket = protocol == RequestProtocol::WebSocket;
    // An open session cannot be separated from its draft, so the protocol
    // control is unavailable while one is connecting or connected.
    let session_locked = matches!(phase, WsPhase::Connecting | WsPhase::Connected);
    // The URL row is the request's first focusable module, but it lives above
    // the editor subtree. It carries the editor's key context and traversal
    // actions so Tab from the URL reaches the fields below instead of falling
    // through to the window.
    let focus_next = editor.clone();
    let focus_previous = editor.clone();
    // The 1 px outline is reserved but transparent at rest, so focus and hover
    // change its color without moving the controls inside. The border sits
    // inside the 4 px edge clearance: 1 px outline + 3 px padding.
    let bar = div()
        .debug_selector(|| "request-command-bar".to_owned())
        .key_context("RequestEditor")
        .on_action(
            move |_: &super::request_editor::FocusNext, window: &mut Window, cx: &mut gpui::App| {
                focus_next.update(cx, |editor, cx| editor.advance_focus(1, window, cx));
            },
        )
        .on_action(
            move |_: &super::request_editor::FocusPrevious,
                  window: &mut Window,
                  cx: &mut gpui::App| {
                focus_previous.update(cx, |editor, cx| editor.advance_focus(-1, window, cx));
            },
        )
        .flex()
        .items_center()
        .gap(space::S4)
        .flex_none()
        .h(layout::COMMAND_BAR)
        .p(px(3.))
        .rounded(radius::CONTROL)
        .bg(theme::surface::raised())
        .border_1()
        .border_color(theme::interaction::transparent());

    let bar = if url_focused {
        bar.border_color(super::ui::field_outline(roles, true))
            .shadow(super::ui::focus_ring_shadow(accent))
    } else {
        // Under the pointer the bar states its request's color at hairline
        // strength; focus is the only full-strength use of the hue.
        bar.hover(move |style| style.border_color(super::ui::field_outline(roles, false)))
    };

    // A sibling of the URL input, not a field accessory: the input keeps its
    // text, caret, selection, and undo untouched when the preview toggles.
    let script_editor = editor.clone();
    let script_tooltip = if script_open {
        i18n::t(Key::RequestHideScript)
    } else {
        i18n::t(Key::RequestShowScript)
    };
    // The glyph is an asset, not text: every control in these rows draws its
    // mark from the same icon set, so a "</>" laid out in the type size would
    // read as a different kind of control. The mark is drawn at the roomy size,
    // not the caption size: beside the URL field a caption-sized glyph reads
    // smaller than the text it sits next to. These two assets carry a 1.125
    // stroke so that at 16 px they still land on the 1.5 px line the 12 px
    // glyphs draw — at the shared 1.5 stroke they scaled up to 2 px and read
    // as a bolder icon than the rest of the set.
    let script_control = super::ui::icon_button_with(
        "request-script-toggle",
        svg()
            .path(crate::assets::CODE)
            .w(layout::ICON_ROOMY)
            .h(layout::ICON_ROOMY)
            .text_color(if script_open {
                accent
            } else {
                theme::text::secondary()
            }),
        roles,
    )
    .debug_selector(|| "request-script-toggle".to_owned())
    // The shared icon button already owns its hover wash, so the open
    // state is carried by the resting fill instead of a second hover
    // style, which gpui rejects outright.
    .bg(if script_open {
        roles.selection_wash()
    } else {
        theme::interaction::transparent()
    })
    .tooltip(move |_, cx| {
        cx.new(|_| super::ui::TextTooltip::new(script_tooltip))
            .into()
    })
    .on_click(move |_, _, cx| {
        script_editor.update(cx, |editor, cx| editor.toggle_script_preview(cx));
    });

    // Read-only access to what Send would actually do, beside the URL field so
    // it is reachable from the draft it describes without leaving the row. For
    // a handshake draft it sits just before Connect, the only action a
    // WebSocket request has.
    let inspect_shell = shell.clone();
    let inspect_control = super::ui::icon_button_with(
        "request-inspect",
        svg()
            .path(crate::assets::INFO)
            .w(layout::ICON_ROOMY)
            .h(layout::ICON_ROOMY)
            .text_color(theme::text::secondary()),
        roles,
    )
    .debug_selector(|| "request-inspect".to_owned())
    .tooltip(|_, cx| {
        cx.new(|_| super::ui::TextTooltip::new(i18n::t(Key::RequestInspect)))
            .into()
    })
    .on_click(move |_, window, cx| {
        if let Some(shell) = inspect_shell.upgrade() {
            shell.update(cx, |shell, cx| shell.open_inspector(window, cx));
        }
    });

    // One leading control carries both the transport and the method: the HTTP
    // draft shows its method, the handshake draft shows WS, and the one menu
    // offers both. A second protocol dropdown crowded the URL field.
    let selector_editor = editor.clone();
    bar.child(request_selector(
        selector_editor,
        protocol,
        method,
        roles,
        menu_open,
        session_locked,
    ))
    .child(
        div()
            .flex_none()
            .w(px(1.))
            .h(px(20.))
            .bg(roles.border_subtle()),
    )
    .child(
        div()
            .debug_selector(|| "request-url".to_owned())
            .flex()
            .items_center()
            .flex_1()
            .min_w(px(0.))
            .h(layout::CONTROL)
            // The URL is the request's body text: primary ink with the
            // accent mixed in, so it reads as part of the method family.
            .text_color(roles.ink_primary())
            .child(url_input)
            .children((!websocket).then_some(script_control))
            .child(inspect_control),
    )
    .child(send_control(
        method, websocket, phase, in_flight, send_label, roles, state,
    ))
}

/// The primary action at the bar's tail. Connect and Disconnect are the filled
/// actions in the WebSocket hue, so the open session's one control is
/// unmistakable; cancelling a pending handshake is a quiet danger control, and
/// danger stays reserved for destructive confirmations otherwise.
fn send_control(
    method: HttpMethod,
    websocket: bool,
    phase: &WsPhase,
    in_flight: bool,
    send_label: &'static str,
    roles: theme::AccentRoles,
    state: Entity<AppState>,
) -> impl IntoElement {
    let control = if websocket {
        match phase {
            WsPhase::Connecting => {
                super::ui::secondary_button_with("send-button", send_label, roles)
                    .text_color(theme::status::danger())
            }
            _ => super::ui::accent_button("send-button", send_label, roles.accent()),
        }
    } else if in_flight {
        super::ui::secondary_button_with("send-button", send_label, roles)
            .text_color(theme::status::danger())
    } else {
        super::ui::method_button("send-button", send_label, method)
    };
    control
        .debug_selector(|| "send-button".to_owned())
        .flex_none()
        .w(layout::SEND)
        .text_role(type_role::ACTION)
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.toggle_send(cx);
            });
        })
}

/// The leading control: the request's transport and, for HTTP, its method.
///
/// One control instead of two. The trigger shows the method in its hue for an
/// HTTP draft and `WS` in the WebSocket hue for a handshake draft; the one menu
/// offers every method plus the WebSocket entry. Choosing a method returns the
/// draft to HTTP, choosing WebSocket converts it to a handshake. A draft with
/// an open session cannot switch, so the control is inert then.
fn request_selector(
    editor: Entity<RequestEditor>,
    protocol: RequestProtocol,
    method: HttpMethod,
    roles: theme::AccentRoles,
    open: bool,
    disabled: bool,
) -> impl IntoElement {
    let accent = roles.accent();
    let label: SharedString = match protocol {
        RequestProtocol::Http => method.as_str().into(),
        RequestProtocol::WebSocket => i18n::t(Key::ProtocolWebSocketShort).into(),
    };
    let trigger_editor = editor.clone();
    let mut trigger = div()
        .id("request-selector")
        .debug_selector(|| "request-selector".to_owned())
        .flex()
        .items_center()
        .gap_1()
        .h(layout::CONTROL)
        .w(layout::METHOD_TRIGGER)
        .px(space::S8)
        .rounded(radius::ROW)
        .bg(theme::interaction::transparent())
        .text_role(type_role::MICRO)
        .text_color(accent)
        .child(div().flex_1().min_w(px(0.)).text_ellipsis().child(label))
        .child(
            div()
                .flex_none()
                .text_color(theme::text::tertiary())
                .child("▾"),
        );
    if !disabled {
        trigger = trigger
            .cursor_pointer()
            .hover(move |style| style.bg(roles.hover_wash()))
            .active(move |style| style.bg(roles.pressed_wash()))
            .on_click(move |_, _, cx| {
                // The shell closes open menus on any click that reaches it, so
                // the trigger keeps its own click from closing what it opened.
                cx.stop_propagation();
                trigger_editor.update(cx, |editor, cx| editor.toggle_method_menu(cx));
            });
    }

    let menu = open.then(|| {
        let items = HttpMethod::ALL.iter().map(|candidate| {
            let candidate = *candidate;
            let selected = protocol == RequestProtocol::Http && candidate == method;
            let choose_editor = editor.clone();
            div()
                .id(SharedString::from(format!("method-{}", candidate.as_str())))
                .debug_selector(move || format!("method-{}", candidate.as_str()))
                .flex()
                .items_center()
                .h(layout::CONTROL_COMPACT)
                .px(space::S8)
                .rounded(radius::ROW)
                .cursor_pointer()
                .text_role(type_role::MICRO)
                .bg(if selected {
                    roles.selection_wash()
                } else {
                    theme::interaction::transparent()
                })
                .hover(move |style| style.bg(roles.hover_wash()))
                .child(if selected {
                    super::ui::method_label(candidate).text_color(roles.selection_ink())
                } else {
                    super::ui::method_label(candidate)
                })
                .on_click(move |_, window, cx| {
                    // A choice is not a dismiss: keep the shell's click handler
                    // from treating this click as one.
                    cx.stop_propagation();
                    choose_editor
                        .update(cx, |editor, cx| editor.choose_method(candidate, window, cx));
                })
        });
        // The transport entry is separated from the methods: it changes what
        // the request is, not which method it uses.
        let separator = div()
            .debug_selector(|| "request-menu-separator".to_owned())
            .flex_none()
            .h(px(1.))
            .mx(space::S4)
            .bg(roles.border_subtle());
        let websocket_selected = protocol == RequestProtocol::WebSocket;
        let choose_editor = editor.clone();
        let websocket_item = div()
            .id("request-websocket")
            .debug_selector(|| "request-websocket".to_owned())
            .flex()
            .items_center()
            .h(layout::CONTROL_COMPACT)
            .px(space::S8)
            .rounded(radius::ROW)
            .cursor_pointer()
            .text_role(type_role::MICRO)
            .bg(if websocket_selected {
                roles.selection_wash()
            } else {
                theme::interaction::transparent()
            })
            .hover(move |style| style.bg(roles.hover_wash()))
            .child(
                div()
                    .text_color(if websocket_selected {
                        roles.selection_ink()
                    } else {
                        theme::protocol_accent(RequestProtocol::WebSocket, method)
                    })
                    .child(i18n::t(Key::ProtocolWebSocket)),
            )
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                choose_editor.update(cx, |editor, cx| {
                    editor.choose_protocol(RequestProtocol::WebSocket, window, cx);
                });
            });

        div()
            .debug_selector(|| "request-menu".to_owned())
            .absolute()
            .top(layout::CONTROL + space::S4)
            .left(px(0.))
            .flex()
            .flex_col()
            .gap(space::S2)
            .p(space::S4)
            .w(px(112.))
            // The menu sits over the URL field; its gaps and padding presses
            // must not move the field's caret.
            .occlude()
            .rounded(radius::OVERLAY)
            .bg(theme::surface::overlay())
            .border_1()
            .border_color(roles.border_default())
            .children(items)
            .child(separator)
            .child(websocket_item)
    });

    div()
        .relative()
        .flex_none()
        .child(trigger)
        .children(menu.map(|menu| gpui::deferred(menu).with_priority(20)))
}

#[cfg(test)]
mod tests {
    use super::section_fade_sides;
    use gpui::px;

    #[test]
    fn the_section_fades_follow_the_overflow_edges() {
        assert_eq!(
            section_fade_sides(px(0.), px(120.)),
            (false, true),
            "at the leading edge only the trailing side has content past it"
        );
        assert_eq!(
            section_fade_sides(px(40.), px(120.)),
            (true, true),
            "mid-scroll both sides hide content"
        );
        assert_eq!(
            section_fade_sides(px(120.), px(120.)),
            (true, false),
            "at the end the leading side alone fades"
        );
        assert_eq!(
            section_fade_sides(px(0.), px(0.)),
            (false, false),
            "a group that fits shows no fade at all"
        );
    }
}
