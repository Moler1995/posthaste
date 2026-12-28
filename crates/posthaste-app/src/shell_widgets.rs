//! Widget facts the shell owns.
//!
//! `AppState` keeps the domain: tabs, drafts, the workspace, preferences, and
//! the session. Everything that paints or takes the keyboard — the overlay
//! host, focus handles, input entities, and the variable panels — belongs to
//! [`AppShell`](crate::views::AppShell), because a widget outlives neither the
//! window nor the view tree. This module holds that bundle so `AppState`
//! handlers can receive it explicitly when they open, close, or focus a
//! surface, and so the source guard can prove state holds none of it.

use std::collections::BTreeSet;
use std::path::Path;

use gpui::{App, AppContext as _, Context, Entity, FocusHandle, Pixels, Point, Rgba, WeakEntity};

use posthaste_core::history::HistoryId;
use posthaste_core::model::{FolderId, RequestId};
use posthaste_core::preferences::Preferences;

use crate::app::{AppState, NumberSetting, PendingClose, SaveDestination, SettingsNumbers, TabId};
use crate::metrics::type_role;
use crate::overlay::{Layer, OverlayHost, OverlayKind};
use crate::theme;
use crate::views::AppShell;
use crate::views::environment_panel::{ChangeCause, EnvironmentPanel};
use crate::views::text_area::TextArea;
use crate::views::text_input::TextInput;
use crate::workspace::{BulkRowMenu, MovePickerState};
use crate::workspace::{RowMenuTarget, VariableTarget};

/// Which kind of workspace item the save dialog is creating.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavePickerCreateKind {
    Collection,
    Folder,
}

/// The inline name editor on an item the save dialog just created.
///
/// The dialog keeps its own editor instead of driving the sidebar's rename
/// target: the sidebar renders that entity in the matching collection row on
/// the same frame, which would mount one `TextInput` twice and put the
/// sidebar's rename hint and error panel behind the modal.
pub(crate) struct SavePickerCreateEdit {
    pub(crate) kind: SavePickerCreateKind,
    /// The collection slug the item lives under; for a collection, its own
    /// slug. Cleared on success, when a collection rename may move the slug.
    pub(crate) slug: String,
    /// The new folder, when [`Self::kind`] is `Folder`.
    pub(crate) folder_id: Option<FolderId>,
    /// The destination selected before the item was created, restored when an
    /// unconfirmed item is withdrawn.
    pub(crate) previous_destination: Option<SaveDestination>,
    pub(crate) input: Entity<TextInput>,
    /// A copy of the input's focus handle. Submit and cancel run inside the
    /// field's own update, where reading the entity would be a double lease;
    /// these handlers refocus through this copy.
    pub(crate) focus: FocusHandle,
}

/// The open blank-space menu: its anchor.
///
/// The menu holds only panel-level actions and builds its entries from current
/// state at paint time, so it stores nothing but where it anchors.
pub(crate) struct BlankMenuState {
    /// The clamped window-space top-left.
    pub(crate) position: Point<Pixels>,
}

/// The open history row menu.
///
/// The URL is captured at open time: Delete Entry can remove the entry while
/// the menu is open, and Copy URL must still write what the row showed.
pub(crate) struct HistoryMenuState {
    /// The clamped window-space top-left.
    pub(crate) position: Point<Pixels>,
    /// The entry the menu targets.
    pub(crate) id: HistoryId,
    /// The entry's recorded request URL, captured when the menu opened.
    pub(crate) url: String,
    /// The panel's focus, so `Escape` reaches it.
    pub(crate) focus: FocusHandle,
}

/// The open welcome screen menu.
pub(crate) struct WelcomeMenuState {
    /// The clamped window-space top-left.
    pub(crate) position: Point<Pixels>,
    /// The Recent saved request the menu targets.
    pub(crate) target: RequestId,
    /// The panel's focus, so `Escape` reaches it.
    pub(crate) focus: FocusHandle,
}

/// The widgets the shell owns, created after the state they describe.
pub(crate) struct ShellWidgets {
    /// The shell itself, so an input entity created here can reach the widget
    /// bundle again when its own callback runs. It stays invalid in tests that
    /// build the bundle without a shell; those drive the handlers directly.
    pub(crate) shell: WeakEntity<AppShell>,
    /// Every menu, popover, and dialog that floats over the shell, and the
    /// only owner of whether one is open. It holds kinds and layers only;
    /// focus handles and widget entities live beside it.
    pub(crate) overlays: OverlayHost,
    /// Focus for the open settings dialog. Created when it opens, so `Escape`
    /// reaches the panel while an editor field would otherwise own the key.
    pub(crate) settings_focus: Option<FocusHandle>,
    /// Focus for the Help popover, created lazily and reused afterwards.
    pub(crate) help_menu_focus: Option<FocusHandle>,
    /// Focus for the About dialog, created lazily and reused afterwards.
    pub(crate) about_focus: Option<FocusHandle>,
    /// Focus for the cancel control of a bulk delete confirmation.
    pub(crate) bulk_delete_focus: Option<FocusHandle>,
    /// Focus for the open inspector, created when it first opens.
    pub(crate) inspector_focus: Option<FocusHandle>,
    /// Focus for the open tab menu.
    pub(crate) tab_menu_focus: Option<FocusHandle>,
    /// Focus for the open sidebar row menu. Created lazily on the first menu
    /// open and reused afterwards.
    pub(crate) row_menu_focus: Option<FocusHandle>,
    /// Focus for the open move picker, created lazily and reused.
    pub(crate) move_picker_focus: Option<FocusHandle>,
    /// Focus for the open collections menu.
    pub(crate) collections_menu_focus: Option<FocusHandle>,
    /// The open blank-space menu's anchor.
    pub(crate) blank_menu: Option<BlankMenuState>,
    /// Focus for the open blank-space menu, created lazily and reused.
    pub(crate) blank_menu_focus: Option<FocusHandle>,
    /// The open history row menu, with the entry it targets.
    pub(crate) history_menu: Option<HistoryMenuState>,
    /// The open welcome screen menu, with the surface it targets.
    pub(crate) welcome_menu: Option<WelcomeMenuState>,
    /// Focus for the export confirmation panel.
    pub(crate) export_focus: Option<FocusHandle>,
    /// Focus for the open workspace menu. Only Windows draws the title bar
    /// that owns this menu.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) workspace_menu_focus: Option<FocusHandle>,
    /// Focus for the initialize-directory confirmation.
    pub(crate) workspace_init_focus: Option<FocusHandle>,
    /// Focus for the where-to-open choice.
    pub(crate) workspace_open_focus: Option<FocusHandle>,
    /// The name editor inside the save dialog, created when it opens.
    pub(crate) save_picker_name: Option<Entity<TextInput>>,
    /// The open save dialog's name-field focus handle, cached when the dialog
    /// opens. The create editor hands the keyboard back to it, and the submit
    /// runs inside the editor's own update, so reading the name entity there
    /// would be a double lease.
    pub(crate) save_picker_name_focus: Option<FocusHandle>,
    /// The inline name editor on an item created from the save dialog.
    pub(crate) save_picker_create: Option<SavePickerCreateEdit>,
    /// The open save-dialog create editor's focus handle, cached when the
    /// editor is built. A rejected rename keeps the keyboard in the editor
    /// through this copy for the same double-lease reason.
    pub(crate) save_picker_create_focus: Option<FocusHandle>,
    /// The collection name editor inside the cURL panel.
    pub(crate) curl_import_name: Option<Entity<TextInput>>,
    /// The request name editor inside the cURL panel.
    pub(crate) curl_import_request_name: Option<Entity<TextInput>>,
    /// The command editor inside the cURL panel.
    pub(crate) curl_import_text: Option<Entity<TextArea>>,
    /// The inline rename editor, kept alive across renders while a rename is
    /// open. Replaced on every `AppState::begin_rename`.
    pub(crate) rename_input: Option<Entity<TextInput>>,
    /// The open rename field's focus handle, cloned when the editor is built.
    /// `AppState::commit_rename` refocuses a rejected blank name through this
    /// copy: the commit runs inside the field's own submit or blur handler,
    /// where reading the entity would be a double lease.
    pub(crate) rename_focus: Option<FocusHandle>,
    /// The name field inside the new-workspace dialog, created when it opens.
    pub(crate) new_workspace_name: Option<Entity<TextInput>>,
    /// The key/value rows for the global variables, always shown.
    pub(crate) global_panel: Entity<EnvironmentPanel>,
    /// The key/value rows for the active environment. An environment that is
    /// not active keeps its rows on disk only.
    pub(crate) environment_panel: Entity<EnvironmentPanel>,
    /// The sidebar search field.
    pub(crate) sidebar_search: Entity<TextInput>,
    /// The settings dialog's editable number fields, created once with the
    /// shell so opening the dialog never builds entities during paint.
    pub(crate) settings_numbers: SettingsNumbers,
    /// The accent pushed into the panels, so a repaint only recolours them
    /// when the active request's family actually changed.
    pub(crate) panel_accent: Option<Rgba>,
    /// The defaults key set last pushed into the environment panel's markers.
    pub(crate) global_keys: BTreeSet<String>,
    /// The panel contents generation last loaded, and the environment it
    /// described. A change reloads the rows; a panel-originated edit does not
    /// bump the generation, so typing is never replaced under the caret.
    pub(crate) panels_revision: u64,
    pub(crate) loaded_slug: Option<Option<String>>,
}

impl ShellWidgets {
    /// Creates the panels and the search field against `state`.
    ///
    /// Callbacks write the domain through `AppState` and route the surface
    /// through the shell, so the bundle keeps a weak shell handle. Tests build
    /// it without a shell through [`ShellWidgets::new_for_test`].
    pub(crate) fn new(state: &Entity<AppState>, shell: WeakEntity<AppShell>, cx: &mut App) -> Self {
        let (
            accent,
            globals,
            global_private,
            environment_vars,
            environment_private,
            slug,
            preferences,
        ) = {
            let state = state.read(cx);
            let accent = theme::protocol_accent(state.draft_protocol(), state.draft_method());
            let globals = state.workspace().workspace.vars.clone();
            let global_private = state.workspace().workspace.private_vars.clone();
            let slug = state.environment_panel_slug().map(str::to_owned);
            let (environment_vars, environment_private) = slug
                .as_deref()
                .and_then(|slug| state.workspace().environment(slug))
                .map(|loaded| {
                    (
                        loaded.environment.vars.clone(),
                        loaded.environment.private_vars.clone(),
                    )
                })
                .unwrap_or_default();
            (
                accent,
                globals,
                global_private,
                environment_vars,
                environment_private,
                slug,
                state.preferences().clone(),
            )
        };
        let global_keys: BTreeSet<String> = globals.keys().cloned().collect();
        let settings_numbers = SettingsNumbers::new(&preferences, accent, shell.clone(), cx);

        let weak_state = state.downgrade();
        let initial_globals = globals.clone();
        let initial_global_private = global_private;
        let global_panel = cx.new(move |cx| {
            let mut panel = EnvironmentPanel::new(cx);
            panel.set_accent(accent, cx);
            panel.load(&initial_globals, &initial_global_private, cx);
            panel.set_on_change(move |vars, private, cause, _window, cx| {
                if let Some(state) = weak_state.upgrade() {
                    state.update(cx, |state, cx| match cause {
                        ChangeCause::Privacy => state.apply_variable_privacy(
                            VariableTarget::Defaults,
                            vars,
                            private,
                            cx,
                        ),
                        ChangeCause::Edit => {
                            state.apply_variable_state(VariableTarget::Defaults, vars, private, cx)
                        }
                    });
                }
            });
            panel
        });

        let weak_state = state.downgrade();
        let initial_environment_vars = environment_vars;
        let initial_environment_private = environment_private;
        let initial_keys = global_keys.clone();
        let environment_panel = cx.new(move |cx| {
            let mut panel = EnvironmentPanel::new(cx);
            panel.set_accent(accent, cx);
            panel.load(&initial_environment_vars, &initial_environment_private, cx);
            // Environment rows whose keys also exist in the global set shadow
            // those values at send time and are marked in the list.
            panel.set_global_keys(initial_keys, cx);
            panel.set_on_change(move |vars, private, cause, _window, cx| {
                if let Some(state) = weak_state.upgrade() {
                    state.update(cx, |state, cx| {
                        // The panel only exists while an environment is loaded;
                        // an edit that lands after it was cleared is ignored.
                        let Some(slug) = state.environment_panel_slug().map(str::to_owned) else {
                            return;
                        };
                        let target = VariableTarget::Environment { slug };
                        match cause {
                            ChangeCause::Privacy => {
                                state.apply_variable_privacy(target, vars, private, cx)
                            }
                            ChangeCause::Edit => {
                                state.apply_variable_state(target, vars, private, cx)
                            }
                        }
                    });
                }
            });
            panel
        });

        let weak_state = state.downgrade();
        let sidebar_search = cx.new(move |cx| {
            TextInput::new("", crate::i18n::t(crate::i18n::Key::PlaceholderSearch), cx)
                .with_text_role(type_role::FIELD_COMPACT)
                .on_change(move |text, _window, cx| {
                    if let Some(state) = weak_state.upgrade() {
                        state.update(cx, |state, cx| state.set_sidebar_filter(text, cx));
                    }
                })
        });

        // Deleting the last variable leaves nowhere in the table to type, so
        // both panels fall back to the sidebar search field. The handle is
        // stable for the life of the widget bundle.
        let search_focus = sidebar_search.read(cx).focus_handle().clone();
        global_panel.update(cx, |panel, _| {
            panel.set_fallback_focus(search_focus.clone());
        });
        environment_panel.update(cx, |panel, _| {
            panel.set_fallback_focus(search_focus);
        });

        let loaded_slug = Some(slug);
        Self {
            shell,
            overlays: OverlayHost::new(),
            settings_focus: None,
            help_menu_focus: None,
            about_focus: None,
            bulk_delete_focus: None,
            inspector_focus: None,
            tab_menu_focus: None,
            row_menu_focus: None,
            move_picker_focus: None,
            collections_menu_focus: None,
            blank_menu: None,
            blank_menu_focus: None,
            history_menu: None,
            welcome_menu: None,
            export_focus: None,
            workspace_menu_focus: None,
            workspace_init_focus: None,
            workspace_open_focus: None,
            save_picker_name: None,
            save_picker_name_focus: None,
            save_picker_create: None,
            save_picker_create_focus: None,
            curl_import_name: None,
            curl_import_request_name: None,
            curl_import_text: None,
            rename_input: None,
            rename_focus: None,
            new_workspace_name: None,
            global_panel,
            environment_panel,
            sidebar_search,
            settings_numbers,
            panel_accent: Some(accent),
            global_keys,
            panels_revision: 0,
            loaded_slug,
        }
    }

    /// Builds the bundle without a shell, for tests that drive the handlers
    /// directly. Input callbacks that would need the shell stay inert.
    #[cfg(test)]
    pub(crate) fn new_for_test(state: &Entity<AppState>, cx: &mut App) -> Self {
        Self::new(state, WeakEntity::new_invalid(), cx)
    }

    /// Pushes the current accent, defaults key set, and rows into the panels
    /// when the state they describe has moved.
    pub(crate) fn sync(&mut self, state: &Entity<AppState>, cx: &mut App) {
        let (accent, keys, slug, revision, globals, global_private, vars, environment_private) = {
            let state = state.read(cx);
            let accent = theme::protocol_accent(state.draft_protocol(), state.draft_method());
            let keys: BTreeSet<String> = state.workspace().workspace.vars.keys().cloned().collect();
            let slug = state.environment_panel_slug().map(str::to_owned);
            let (vars, environment_private) = slug
                .as_deref()
                .and_then(|slug| state.workspace().environment(slug))
                .map(|loaded| {
                    (
                        loaded.environment.vars.clone(),
                        loaded.environment.private_vars.clone(),
                    )
                })
                .unwrap_or_default();
            (
                accent,
                keys,
                slug,
                state.panels_revision(),
                state.workspace().workspace.vars.clone(),
                state.workspace().workspace.private_vars.clone(),
                vars,
                environment_private,
            )
        };
        if self.panel_accent != Some(accent) {
            self.panel_accent = Some(accent);
            self.global_panel
                .update(cx, |panel, cx| panel.set_accent(accent, cx));
            self.environment_panel
                .update(cx, |panel, cx| panel.set_accent(accent, cx));
            self.settings_numbers.set_accent(accent, cx);
        }

        if keys != self.global_keys {
            self.global_keys = keys.clone();
            self.environment_panel
                .update(cx, |panel, cx| panel.set_global_keys(keys, cx));
        }

        let reload = revision != self.panels_revision || self.loaded_slug.as_ref() != Some(&slug);
        if !reload {
            return;
        }
        self.panels_revision = revision;
        self.loaded_slug = Some(slug);

        self.global_panel
            .update(cx, |panel, cx| panel.load(&globals, &global_private, cx));
        self.environment_panel
            .update(cx, |panel, cx| panel.load(&vars, &environment_private, cx));
    }

    /// The settings dialog's editable number fields.
    pub(crate) fn settings_numbers(&self) -> &SettingsNumbers {
        &self.settings_numbers
    }

    /// Shows the live value in every number field. The fields are created once
    /// with the shell, so a value changed elsewhere (a step click, a restored
    /// preference) must be written back before the dialog shows them.
    pub(crate) fn sync_settings_numbers(&self, preferences: &Preferences, cx: &mut App) {
        for setting in NumberSetting::ALL {
            let text = setting.read(preferences).to_string();
            let input = self.settings_numbers.get(setting).clone();
            if input.read(cx).content() != text.as_str() {
                input.update(cx, |input, cx| {
                    input.set_content_from_view(text, cx);
                    cx.notify();
                });
            }
        }
    }

    /// The open overlays, in paint order.
    pub(crate) fn overlays(&self) -> &OverlayHost {
        &self.overlays
    }

    /// Whether the title bar's workspace menu is open.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn workspace_menu_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::WorkspaceMenu)
    }

    /// The directory waiting for initialization confirmation, if any.
    pub(crate) fn pending_workspace_init(&self) -> Option<&Path> {
        self.overlays.workspace_init()
    }

    /// The initialized directory waiting for a where-to-open choice, if any.
    pub(crate) fn pending_workspace_open(&self) -> Option<&Path> {
        self.overlays.workspace_open()
    }

    /// Whether the new-workspace dialog is open.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new_workspace_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::NewWorkspace)
    }

    /// Whether the settings dialog is open.
    pub(crate) fn settings_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::Settings)
    }

    /// Whether the sidebar Help popover is open.
    pub(crate) fn help_menu_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::HelpMenu)
    }

    /// Whether the About dialog is open.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn about_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::About)
    }

    /// The tab the open inspector describes.
    #[cfg(test)]
    pub(crate) fn inspector_tab(&self) -> Option<TabId> {
        self.overlays.inspector_tab()
    }

    /// The open move picker's state, if any.
    pub(crate) fn move_picker(&self) -> Option<&MovePickerState> {
        self.overlays.move_picker()
    }

    /// The open bulk row menu snapshot, if any.
    pub(crate) fn bulk_row_menu(&self) -> Option<&BulkRowMenu> {
        self.overlays.bulk_row_menu()
    }

    /// Whether the variables popover is open.
    pub(crate) fn variables_popover_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::Variables)
    }

    /// The open row menu's target.
    pub(crate) fn row_menu(&self) -> Option<&RowMenuTarget> {
        self.overlays.row_menu()
    }

    /// Whether the collections menu is open.
    pub(crate) fn collections_menu_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::CollectionsMenu)
    }

    /// The blank-space menu's state, while the host has it open.
    ///
    /// The host is the authority: a row, tab, or Collections menu opening
    /// replaces this entry even before the stored state is cleared.
    pub(crate) fn blank_menu(&self) -> Option<&BlankMenuState> {
        if !self.blank_menu_open() {
            return None;
        }
        self.blank_menu.as_ref()
    }

    /// Whether the blank-space menu is open.
    pub(crate) fn blank_menu_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::BlankMenu)
    }

    /// The history menu's state, while the host has it open.
    ///
    /// The host is the authority: a menu opened straight through
    /// [`Self::overlays`] replaces this entry even before the stored state is
    /// cleared.
    pub(crate) fn history_menu(&self) -> Option<&HistoryMenuState> {
        if !self
            .overlays
            .contains_where(|kind| matches!(kind, OverlayKind::HistoryMenu(_)))
        {
            return None;
        }
        self.history_menu.as_ref()
    }

    /// The welcome menu's state, while the host has it open.
    ///
    /// The host is the authority: a menu opened straight through
    /// [`Self::overlays`] replaces this entry even before the stored state is
    /// cleared.
    pub(crate) fn welcome_menu(&self) -> Option<&WelcomeMenuState> {
        if !self
            .overlays
            .contains_where(|kind| matches!(kind, OverlayKind::WelcomeMenu(_)))
        {
            return None;
        }
        self.welcome_menu.as_ref()
    }

    /// Whether the cURL import panel is open.
    pub(crate) fn curl_import_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::CurlImport)
    }

    /// The collection whose export confirmation is open.
    pub(crate) fn export_target(&self) -> Option<&str> {
        self.overlays.export_target()
    }

    /// The tab whose context menu is open, if any.
    pub(crate) fn tab_menu(&self) -> Option<TabId> {
        self.overlays.tab_menu()
    }

    /// The single tab whose close is waiting for confirmation, if any.
    pub(crate) fn pending_close(&self) -> Option<TabId> {
        match self.overlays.close_confirmation() {
            Some(PendingClose::Tab(id)) => Some(*id),
            _ => None,
        }
    }

    /// The range awaiting confirmation: how many tabs it holds and how many of
    /// them would lose unsaved drafts.
    pub(crate) fn pending_close_range(&self) -> Option<(usize, usize)> {
        match self.overlays.close_confirmation() {
            Some(PendingClose::Range { ids, discards }) => Some((ids.len(), discards.len())),
            _ => None,
        }
    }

    /// Whether any close is awaiting confirmation.
    pub(crate) fn has_pending_close(&self) -> bool {
        self.overlays.close_confirmation().is_some()
    }

    /// Whether the save dialog for an untargeted draft is open.
    pub(crate) fn save_picker_open(&self) -> bool {
        self.overlays.contains(&OverlayKind::SavePicker(0))
    }

    /// The name editor inside the save dialog, when one is open.
    pub(crate) fn save_picker_name(&self) -> Option<&Entity<TextInput>> {
        self.save_picker_name.as_ref()
    }

    /// The inline editor on an item created from the save dialog.
    pub(crate) fn save_picker_create(&self) -> Option<&SavePickerCreateEdit> {
        self.save_picker_create.as_ref()
    }

    /// The inline rename editor, when one is open.
    pub(crate) fn rename_input(&self) -> Option<&Entity<TextInput>> {
        self.rename_input.as_ref()
    }

    /// The name field inside the new-workspace dialog, when it is open.
    pub(crate) fn new_workspace_name_input(&self) -> Option<&Entity<TextInput>> {
        self.new_workspace_name.as_ref()
    }

    /// The collection name editor inside the cURL panel.
    pub(crate) fn curl_import_name(&self) -> Option<&Entity<TextInput>> {
        self.curl_import_name.as_ref()
    }

    /// The request name editor inside the cURL panel.
    pub(crate) fn curl_import_request_name(&self) -> Option<&Entity<TextInput>> {
        self.curl_import_request_name.as_ref()
    }

    /// The command editor inside the cURL panel.
    pub(crate) fn curl_import_text(&self) -> Option<&Entity<TextArea>> {
        self.curl_import_text.as_ref()
    }

    /// Opens a docked overlay, respecting the one-capturing-surface rule.
    ///
    /// The method menu, the table menu, and the jar dialog live inside the
    /// editor because they render its draft, so the host cannot dismiss them
    /// by itself. Closing them here keeps the rule true whichever surface
    /// opens next. The script preview does not capture input, so it stays
    /// visible.
    pub(crate) fn open_overlay(
        &mut self,
        state: &mut AppState,
        kind: OverlayKind,
        cx: &mut Context<AppState>,
    ) {
        // Any other surface replaces the inspector, whose build then has no
        // reader.
        if !matches!(kind, OverlayKind::Inspector(_)) {
            state.forget_inspection();
        }
        if kind.captures_input() {
            let editor = state.request_editor().clone();
            editor.update(cx, |editor, cx| {
                editor.close_method_menu(cx);
                editor.close_table_menu(cx);
                editor.close_cookies(cx);
            });
        }
        if !matches!(kind, OverlayKind::BlankMenu) {
            self.blank_menu = None;
        }
        if !matches!(kind, OverlayKind::HistoryMenu(_)) {
            self.history_menu = None;
        }
        if !matches!(kind, OverlayKind::WelcomeMenu(_)) {
            self.welcome_menu = None;
        }
        self.overlays.open(kind);
    }

    /// Opens the blank-space menu at `position`.
    ///
    /// The caller has already clamped `position` against the viewport. The
    /// focus handle is created on first use and reused afterwards.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn open_blank_menu(
        &mut self,
        state: &mut AppState,
        position: Point<Pixels>,
        cx: &mut Context<AppState>,
    ) -> FocusHandle {
        self.open_overlay(state, OverlayKind::BlankMenu, cx);
        self.blank_menu = Some(BlankMenuState { position });
        let focus = self
            .blank_menu_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        cx.notify();
        focus
    }

    /// Closes the blank-space menu without notifying, for callers that notify
    /// anyway.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn close_blank_menu(&mut self) {
        self.blank_menu = None;
        self.overlays.close(&OverlayKind::BlankMenu);
    }

    /// Opens the sidebar Help popover and returns its focus handle.
    pub(crate) fn open_help_menu(
        &mut self,
        state: &mut AppState,
        cx: &mut Context<AppState>,
    ) -> FocusHandle {
        self.open_overlay(state, OverlayKind::HelpMenu, cx);
        let focus = self
            .help_menu_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        cx.notify();
        focus
    }

    /// Closes the Help popover without notifying. Returns whether one was
    /// open.
    pub(crate) fn close_help_menu(&mut self) -> bool {
        self.overlays.close(&OverlayKind::HelpMenu)
    }

    /// Opens the About dialog and returns its focus handle. Opening it
    /// dismisses any other capturing overlay, including the Help popover.
    pub(crate) fn open_about(
        &mut self,
        state: &mut AppState,
        cx: &mut Context<AppState>,
    ) -> FocusHandle {
        self.open_overlay(state, OverlayKind::About, cx);
        let focus = self
            .about_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        cx.notify();
        focus
    }

    /// Closes the About dialog without notifying. Returns whether it was open.
    pub(crate) fn close_about(&mut self) -> bool {
        self.overlays.close(&OverlayKind::About)
    }

    /// Opens the history row menu at `position` and returns its focus handle.
    ///
    /// The caller has already clamped `position` against the viewport. `url` is
    /// the entry's recorded request URL captured now, so Copy URL keeps working
    /// after the menu has opened.
    pub(crate) fn open_history_menu(
        &mut self,
        state: &mut AppState,
        position: Point<Pixels>,
        id: HistoryId,
        url: String,
        cx: &mut Context<AppState>,
    ) -> FocusHandle {
        self.open_overlay(state, OverlayKind::HistoryMenu(id), cx);
        let focus = cx.focus_handle();
        self.history_menu = Some(HistoryMenuState {
            position,
            id,
            url,
            focus: focus.clone(),
        });
        cx.notify();
        focus
    }

    /// Closes the history menu without notifying, for callers that notify
    /// anyway. Returns whether one was open.
    pub(crate) fn close_history_menu(&mut self) -> bool {
        self.history_menu = None;
        self.overlays
            .close_where(|kind| matches!(kind, OverlayKind::HistoryMenu(_)))
    }

    /// Opens the Recent saved request's menu at `position` and returns its
    /// focus handle.
    ///
    /// The caller has already clamped `position` against the viewport.
    pub(crate) fn open_welcome_menu(
        &mut self,
        state: &mut AppState,
        position: Point<Pixels>,
        target: RequestId,
        cx: &mut Context<AppState>,
    ) -> FocusHandle {
        self.open_overlay(state, OverlayKind::WelcomeMenu(target), cx);
        let focus = cx.focus_handle();
        self.welcome_menu = Some(WelcomeMenuState {
            position,
            target,
            focus: focus.clone(),
        });
        cx.notify();
        focus
    }

    /// Closes the welcome menu without notifying, for callers that notify
    /// anyway. Returns whether one was open.
    pub(crate) fn close_welcome_menu(&mut self) -> bool {
        self.welcome_menu = None;
        self.overlays
            .close_where(|kind| matches!(kind, OverlayKind::WelcomeMenu(_)))
    }

    /// Closes every anchored overlay: the menus, popovers, and the cURL panel.
    ///
    /// A click that reaches the shell lands outside all of them, so this is the
    /// one dismissal the shared click handler needs. Dialogs dismiss through
    /// their own backdrop.
    pub(crate) fn close_anchored_overlays(&mut self, state: &AppState, cx: &mut Context<AppState>) {
        let closed = self.overlays.close_layer(Layer::Anchored);
        self.blank_menu = None;
        self.history_menu = None;
        self.welcome_menu = None;
        let editor = state.request_editor().clone();
        editor.update(cx, |editor, cx| {
            editor.close_method_menu(cx);
            editor.close_table_menu(cx);
        });
        if closed {
            cx.notify();
        }
    }

    /// Mirrors the active editor's own overlays into the host.
    ///
    /// The method menu, the table menu, the script preview, and the Cookies
    /// dialog live inside the editor because they render its draft. The host
    /// still needs to know about them: they take part in mutual exclusion, and
    /// the preview is the one non-capturing surface. This reads the active editor after its update
    /// ends, so the host never disagrees with what is painted.
    pub(crate) fn sync_editor_overlays(&mut self, state: &AppState, cx: &App) {
        if state.shows_welcome() {
            return;
        }
        let editor = state.request_editor().clone();
        let view = editor.read(cx);
        let method_open = view.method_menu_open();
        let table_open = view.table_menu_open();
        let cookies_open = view.cookies_open();
        let preview_open = view.script_preview_format().is_some();
        if method_open {
            self.overlays.open(OverlayKind::MethodMenu);
        } else {
            self.overlays.close(&OverlayKind::MethodMenu);
        }
        if table_open {
            self.overlays.open(OverlayKind::TableMenu);
        } else {
            self.overlays.close(&OverlayKind::TableMenu);
        }
        if cookies_open {
            self.overlays.open(OverlayKind::Cookies);
        } else {
            self.overlays.close(&OverlayKind::Cookies);
        }
        if preview_open {
            self.overlays.open(OverlayKind::ScriptPreview);
        } else {
            self.overlays.close(&OverlayKind::ScriptPreview);
        }
    }

    /// Closes the row menu and the move picker without notifying, for callers
    /// that notify anyway. Both are sidebar overlays that any selection change
    /// makes stale.
    pub(crate) fn dismiss_row_menu(&mut self) {
        self.overlays.close_where(|kind| {
            matches!(
                kind,
                OverlayKind::RowMenu(_) | OverlayKind::BulkRowMenu(_) | OverlayKind::MovePicker(_)
            )
        });
    }
}
