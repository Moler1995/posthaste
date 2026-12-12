//! The shared Save as variable card.
//!
//! The response viewer and the WebSocket pane both let a reader save a row's
//! name and value as a workspace variable. The card - its state machine, its
//! two fields, its target list, its suggestions, and its confirmation - is
//! identical in both panes, so it lives here and each pane implements
//! [`CaptureHost`] for its own entity. [`CaptureController`] is a blanket
//! extension trait that adds the card's operations to every host, so the panes
//! call them as ordinary methods.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, Entity, FocusHandle,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point, Rgba, SharedString,
    StatefulInteractiveElement, Styled, Window, canvas, div, point, px,
};
use posthaste_core::variables::VariableScope;

use super::context_menu;
use super::response_viewer::{COPY_FEEDBACK, ViewMode, ellipsize_cells};
use super::text_input::TextInput;
use super::text_input::variable_assist::scope_label;
use super::ui;
use crate::i18n::{self, Key};
use crate::metrics::{TypeStyle as _, radius, space, type_role};
use crate::theme;

/// One target scope a capture can write to, as the card shows it. The pane
/// holds no workspace, so the app supplies these display snapshots; the write
/// itself re-resolves the chosen target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptureScope {
    scope: VariableScope,
    /// The environment's slug, when this target is an environment. The card
    /// keeps this key rather than a list position, so a refreshed catalog
    /// cannot retarget an open card to a different environment.
    slug: Option<SharedString>,
    /// The loaded environment's display name, when this target is one.
    environment: Option<SharedString>,
    /// Every name the target scope defines, including empty values.
    defined: BTreeSet<String>,
    /// The target scope's private markers.
    private: BTreeSet<String>,
}

/// The identity the card stores for its chosen target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaptureTargetKey {
    Defaults,
    Environment(SharedString),
}

/// One existing name the capture card suggests while the reader types, and the
/// scope that defines it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptureSuggestion {
    pub name: String,
    pub scope: VariableScope,
}

/// Every target the card offers, and the target a new card starts on. The
/// defaults are always present as a fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptureCatalog {
    targets: Vec<CaptureScope>,
    default_key: CaptureTargetKey,
}

impl Default for CaptureCatalog {
    fn default() -> Self {
        Self {
            targets: vec![CaptureScope::default()],
            default_key: CaptureTargetKey::Defaults,
        }
    }
}

impl Default for CaptureScope {
    /// The defaults scope with no names: a host's state until the app pushes
    /// the live snapshot.
    fn default() -> Self {
        Self::defaults(BTreeSet::new(), BTreeSet::new())
    }
}

impl CaptureScope {
    /// The workspace defaults, with no environment active.
    pub(crate) fn defaults(defined: BTreeSet<String>, private: BTreeSet<String>) -> Self {
        Self {
            scope: VariableScope::Defaults,
            slug: None,
            environment: None,
            defined,
            private,
        }
    }

    /// An environment's scope, display name, and slug.
    pub(crate) fn environment_with_slug(
        slug: SharedString,
        name: SharedString,
        defined: BTreeSet<String>,
        private: BTreeSet<String>,
    ) -> Self {
        Self {
            scope: VariableScope::Environment,
            slug: Some(slug),
            environment: Some(name),
            defined,
            private,
        }
    }

    /// The environment name the card's selector shows, when this target is one.
    #[cfg(test)]
    pub(crate) fn environment_name(&self) -> Option<&SharedString> {
        self.environment.as_ref()
    }

    /// The environment's slug, when this target is one.
    pub(crate) fn environment_slug(&self) -> Option<&SharedString> {
        self.slug.as_ref()
    }

    /// Whether the target scope already defines `name`.
    pub(crate) fn defines(&self, name: &str) -> bool {
        self.defined.contains(name)
    }

    /// Whether the target scope marks `name` private.
    pub(crate) fn marks_private(&self, name: &str) -> bool {
        self.private.contains(name)
    }

    /// The identity the card stores for this target.
    fn key(&self) -> CaptureTargetKey {
        match &self.slug {
            Some(slug) => CaptureTargetKey::Environment(slug.clone()),
            None if self.scope == VariableScope::Defaults => CaptureTargetKey::Defaults,
            // A display-only environment without a slug, used by tests.
            None => CaptureTargetKey::Environment(self.environment.clone().unwrap_or_default()),
        }
    }

    /// The name the card's selector shows for this target.
    fn label(&self) -> SharedString {
        match &self.environment {
            Some(name) => name.clone(),
            None => SharedString::from(i18n::t(Key::SidebarDefaults)),
        }
    }
}

impl CaptureCatalog {
    /// Builds the catalog with the defaults first. An empty list still offers
    /// the defaults, and a default key that names no target falls back to
    /// them.
    pub(crate) fn new(targets: Vec<CaptureScope>, default_key: CaptureTargetKey) -> Self {
        let mut catalog = Self {
            targets,
            default_key,
        };
        if catalog.targets.is_empty() {
            catalog.targets.push(CaptureScope::default());
        }
        let default_exists = catalog
            .targets
            .iter()
            .any(|target| target.key() == catalog.default_key);
        if !default_exists {
            catalog.default_key = CaptureTargetKey::Defaults;
        }
        catalog
    }

    /// Every target, the workspace defaults first.
    pub(crate) fn targets(&self) -> &[CaptureScope] {
        &self.targets
    }

    /// The target a newly opened card starts on.
    pub(crate) fn default_key(&self) -> CaptureTargetKey {
        self.default_key.clone()
    }

    /// The scope for `key`. A target that disappeared falls back to the
    /// workspace defaults, which are always present.
    pub(crate) fn resolve(&self, key: &CaptureTargetKey) -> &CaptureScope {
        self.targets
            .iter()
            .find(|target| &target.key() == key)
            .unwrap_or_else(|| self.defaults())
    }

    /// The card's starting index in [`Self::targets`].
    fn default_index(&self) -> usize {
        self.targets
            .iter()
            .position(|target| target.key() == self.default_key)
            .unwrap_or(0)
    }

    fn defaults(&self) -> &CaptureScope {
        self.targets
            .iter()
            .find(|target| matches!(target.key(), CaptureTargetKey::Defaults))
            .unwrap_or(&self.targets[0])
    }

    /// The names to suggest for `prefix` when writing to `target`: the
    /// selected target's own names and, when it is an environment, the
    /// workspace defaults' names too. Matching ignores case and trims the
    /// prefix, and a name equal to the typed text is omitted so the list closes
    /// once the name is complete. The list is alphabetical like placeholder
    /// completion.
    pub(crate) fn suggestions(
        &self,
        target: &CaptureTargetKey,
        prefix: &str,
    ) -> Vec<CaptureSuggestion> {
        let trimmed = prefix.trim();
        let lower_prefix = trimmed.to_lowercase();
        if lower_prefix.is_empty() {
            return Vec::new();
        }
        let selected = self.resolve(target);
        let mut pool: Vec<(&str, VariableScope)> = Vec::new();
        if selected.scope == VariableScope::Environment {
            pool.extend(
                self.defaults()
                    .defined
                    .iter()
                    .filter(|name| !selected.defined.contains(*name))
                    .map(|name| (name.as_str(), VariableScope::Defaults)),
            );
        }
        pool.extend(
            selected
                .defined
                .iter()
                .map(|name| (name.as_str(), selected.scope)),
        );
        let mut matches: Vec<(&str, String, VariableScope)> = pool
            .into_iter()
            .filter_map(|(name, scope)| {
                let lower = name.to_lowercase();
                (lower.starts_with(&lower_prefix) && name != trimmed)
                    .then_some((name, lower, scope))
            })
            .collect();
        matches.sort_by(|(left_name, left_lower, _), (right_name, right_lower, _)| {
            left_lower
                .cmp(right_lower)
                .then_with(|| left_name.cmp(right_name))
        });
        matches
            .into_iter()
            .map(|(name, _, scope)| CaptureSuggestion {
                name: name.to_owned(),
                scope,
            })
            .collect()
    }
}

/// Where a captured value came from. The tree names the node it was saved
/// from; a selection names the body view it was selected in; a header names the
/// row of the presented response or handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaptureSource {
    Tree { path: SharedString },
    Selection { view: ViewMode },
    Header { index: usize, name: SharedString },
}

/// The open Save as variable card: its anchor, where the value came from, the
/// two fields, and the chosen target. `name_text` mirrors the name field so
/// validation and the notes follow typing without reading the input during
/// render.
pub(crate) struct CaptureCard {
    pub(crate) anchor: Point<Pixels>,
    pub(crate) source: CaptureSource,
    pub(crate) name: Entity<TextInput>,
    pub(crate) value: Entity<TextInput>,
    pub(crate) name_text: SharedString,
    /// Whether the captured selection spanned lines and its breaks were
    /// collapsed to spaces.
    collapsed_breaks: bool,
    /// Where Save writes: the workspace defaults or one environment.
    target: CaptureTargetKey,
    /// Existing names matching the typed prefix, offered below the name field.
    pub(crate) suggestions: Vec<CaptureSuggestion>,
    pub(crate) suggest_open: bool,
    /// The highlighted suggestion while the list is open.
    suggest_cursor: usize,
    /// The name field's window rectangle, recorded while the card paints. The
    /// list floats below it as a separate layer so opening it never changes
    /// the card's height.
    suggest_anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The floating list's painted window rectangle, so a press on it is not
    /// taken as a press outside the card.
    suggest_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The reader opted in to replacing a value this target already defines.
    overwrite: bool,
    pub(crate) target_menu_open: bool,
    /// The highlighted row while the target list is open.
    target_cursor: usize,
    /// Makes the target selector reachable with Tab.
    target_focus: FocusHandle,
}

/// What the source control marks with `✓` after a save, and the pill's
/// message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedCapture {
    pub(crate) source: SavedSource,
    pub(crate) message: SharedString,
}

/// The control a saved capture points at: one tree node, the body selection,
/// or one header row of a response or handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavedSource {
    Tree(usize),
    Selection,
    Header(usize),
}

/// Called when the card's Save or Enter runs: the variable name, its value,
/// the chosen environment's slug (`None` for the workspace defaults), and the
/// usual window and app handles. The app owns the workspace write.
pub(crate) type SaveVariableHandler =
    Box<dyn Fn(String, String, Option<SharedString>, &mut Window, &mut App) + 'static>;

/// Why the entered capture name cannot be saved. Braces delimit a placeholder,
/// so a name containing one could never be referenced as `{{name}}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureNameError {
    Empty,
    Braces,
}

/// The validation Save and the card's render share. The name is trimmed
/// first, because that is exactly the key that would be written.
fn capture_name_error(name: &str) -> Option<CaptureNameError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        Some(CaptureNameError::Empty)
    } else if trimmed.contains('{') || trimmed.contains('}') {
        Some(CaptureNameError::Braces)
    } else {
        None
    }
}

/// The selected text as a capture value: every line break becomes one space,
/// and the flag reports whether any were collapsed so the card can say so. A
/// `\r\n` pair is one break and becomes one space.
pub(crate) fn collapse_capture_value(text: &str) -> (String, bool) {
    let mut collapsed = false;
    let mut value = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                value.push(' ');
                collapsed = true;
            }
            '\n' => {
                value.push(' ');
                collapsed = true;
            }
            _ => value.push(ch),
        }
    }
    (value, collapsed)
}

/// What the card's operations need from the pane that owns it: its capture
/// state, and the few facts only the pane knows (its accent, where focus
/// returns, and how a source maps to the control that confirms it).
pub(crate) trait CaptureHost: Sized + 'static {
    fn capture_card(&self) -> Option<&CaptureCard>;
    fn capture_card_mut(&mut self) -> &mut Option<CaptureCard>;
    fn capture_catalog_state(&self) -> &CaptureCatalog;
    fn capture_catalog_state_mut(&mut self) -> &mut CaptureCatalog;
    fn capture_save_handler(&self) -> Option<&SaveVariableHandler>;
    fn capture_save_handler_state(&mut self) -> &mut Option<SaveVariableHandler>;
    fn saved_capture_state(&self) -> Option<&SavedCapture>;
    fn saved_capture_state_mut(&mut self) -> &mut Option<SavedCapture>;
    fn pending_saved_source(&self) -> Option<SavedSource>;
    fn set_pending_saved_source(&mut self, source: Option<SavedSource>);
    fn saved_timer_generation(&self) -> u64;
    fn bump_saved_timer_generation(&mut self) -> u64;

    /// The accent the card's fields and controls use, from the pane's draft.
    fn capture_accent(&self, cx: &App) -> Rgba;
    /// Called just before a card opens, so a host can close another floating
    /// surface of its own.
    fn capture_will_open(&mut self);
    /// The handle that takes the keyboard back when the card closes.
    fn capture_return_focus(&self) -> FocusHandle;
    /// The control that shows `✓` after `source` saves.
    fn saved_source_for(&self, source: &CaptureSource) -> SavedSource;
}

/// The card's operations, available on every [`CaptureHost`] as ordinary
/// methods. The state machine is shared, so the response viewer and the
/// WebSocket pane behave identically.
pub(crate) trait CaptureController: CaptureHost {
    /// Installs the target catalog the capture card selects from. It only
    /// feeds the selector and notes; the save re-resolves the chosen target.
    fn set_capture_catalog(&mut self, catalog: CaptureCatalog, cx: &mut Context<Self>) {
        if *self.capture_catalog_state() == catalog {
            return;
        }
        *self.capture_catalog_state_mut() = catalog;
        cx.notify();
    }

    /// Installs the callback that writes a captured value into the workspace.
    fn set_on_save_variable(
        &mut self,
        handler: impl Fn(String, String, Option<SharedString>, &mut Window, &mut App) + 'static,
    ) {
        *self.capture_save_handler_state() = Some(Box::new(handler));
    }

    /// Opens the Save as variable card at `anchor` with the source's prefilled
    /// name and value. The value field takes focus when a name arrived with the
    /// source, so the reader starts at the value; a blank name starts in the
    /// name field.
    #[allow(clippy::too_many_arguments)]
    fn open_capture_card(
        &mut self,
        source: CaptureSource,
        anchor: Point<Pixels>,
        name: String,
        value: String,
        collapsed_breaks: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let accent = self.capture_accent(cx);
        let prefilled = !name.is_empty();
        let name_text = SharedString::from(name.clone());
        let weak = cx.weak_entity();
        let change_weak = weak.clone();
        let name_submit_weak = weak.clone();
        let name_cancel_weak = weak.clone();
        let name_blur_weak = weak.clone();
        let name_input = cx.new(move |cx| {
            TextInput::new(name, "", cx)
                .with_text_role(type_role::FIELD)
                .with_accent(accent)
                .on_change(move |text, _, cx| {
                    if let Some(host) = change_weak.upgrade() {
                        host.update(cx, |host, cx| host.set_capture_name(text, cx));
                    }
                })
                .on_submit(move |_, window, cx| {
                    if let Some(host) = name_submit_weak.upgrade() {
                        host.update(cx, |_, cx| {
                            // Enter reaches us from inside the field's own
                            // action, while the field entity is still leased;
                            // accepting a suggestion or saving reads and
                            // replaces the field, so defer past that action.
                            cx.defer_in(window, |host, window, cx| {
                                host.submit_capture_name(window, cx);
                            });
                        });
                    }
                })
                .on_cancel(move |window, cx| {
                    if let Some(host) = name_cancel_weak.upgrade() {
                        host.update(cx, |host, cx| host.cancel_capture(window, cx));
                    }
                })
                // The list floats over the fields below, so it must not
                // outlive the field's focus and keep covering them.
                .on_blur(move |_, _, cx| {
                    if let Some(host) = name_blur_weak.upgrade() {
                        host.update(cx, |host, cx| host.close_capture_suggestions(cx));
                    }
                })
        });
        let value_submit_weak = weak.clone();
        let value_cancel_weak = weak;
        let value_input = cx.new(move |cx| {
            TextInput::new(value, "", cx)
                .with_text_role(type_role::CODE)
                .with_accent(accent)
                .on_submit(move |_, window, cx| {
                    if let Some(host) = value_submit_weak.upgrade() {
                        host.update(cx, |_, cx| {
                            // The save reads both fields; defer so the value
                            // field is no longer leased by its own action.
                            cx.defer_in(window, |host, window, cx| {
                                host.save_capture(window, cx);
                            });
                        });
                    }
                })
                .on_cancel(move |window, cx| {
                    if let Some(host) = value_cancel_weak.upgrade() {
                        host.update(cx, |host, cx| host.cancel_capture(window, cx));
                    }
                })
        });
        let card = CaptureCard {
            anchor,
            source,
            name: name_input,
            value: value_input,
            name_text,
            collapsed_breaks,
            target: self.capture_catalog_state().default_key(),
            suggestions: Vec::new(),
            suggest_open: false,
            suggest_cursor: 0,
            suggest_anchor: Rc::new(Cell::new(None)),
            suggest_bounds: Rc::new(Cell::new(None)),
            overwrite: false,
            target_menu_open: false,
            target_cursor: self.capture_catalog_state().default_index(),
            target_focus: cx.focus_handle().tab_stop(true),
        };
        let focus = if prefilled {
            card.value.read(cx).focus_handle().clone()
        } else {
            card.name.read(cx).focus_handle().clone()
        };
        // At most one floating surface: a card replaces any menu the host had.
        self.capture_will_open();
        *self.capture_card_mut() = Some(card);
        window.focus(&focus);
        cx.notify();
    }

    /// Mirrors the name field into the card so validation and the notes follow
    /// typing without reading the input during render. A different name clears
    /// the overwrite opt-in, which described the previous name, and refreshes
    /// the existing names offered for the new prefix.
    fn set_capture_name(&mut self, text: String, cx: &mut Context<Self>) {
        let text = SharedString::from(text);
        let Some(capture) = self.capture_card() else {
            return;
        };
        if capture.name_text == text {
            return;
        }
        let suggestions = self
            .capture_catalog_state()
            .suggestions(&capture.target, &text);
        if let Some(capture) = self.capture_card_mut() {
            capture.overwrite = false;
            capture.name_text = text;
            capture.suggest_open = !suggestions.is_empty();
            capture.suggestions = suggestions;
            capture.suggest_cursor = 0;
            cx.notify();
        }
    }

    /// Closes the suggestion list without changing the typed name.
    fn close_capture_suggestions(&mut self, cx: &mut Context<Self>) {
        let Some(capture) = self.capture_card_mut() else {
            return;
        };
        if !capture.suggest_open {
            return;
        }
        capture.suggest_open = false;
        cx.notify();
    }

    /// Moves the suggestion highlight, wrapping at both ends. Returns whether
    /// a list was open to move in, so the name field can leave Up and Down
    /// alone when it is closed.
    fn move_capture_suggestion(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(capture) = self.capture_card_mut() else {
            return false;
        };
        if !capture.suggest_open || capture.suggestions.is_empty() {
            return false;
        }
        let count = capture.suggestions.len();
        let cursor = capture.suggest_cursor.min(count - 1) as isize;
        capture.suggest_cursor = (cursor + delta).rem_euclid(count as isize) as usize;
        cx.notify();
        true
    }

    /// Fills the name field with a suggestion without saving. The field's own
    /// change callback does not fire for a programmatic load, so the mirror is
    /// updated here; the list then closes because the choice is final.
    fn accept_capture_suggestion(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(capture) = self.capture_card() else {
            return;
        };
        let Some(suggestion) = capture.suggestions.get(index) else {
            return;
        };
        let name = suggestion.name.clone();
        let input = capture.name.clone();
        input.update(cx, |input, cx| {
            input.set_content_from_view(name.clone(), cx);
        });
        self.set_capture_name(name, cx);
        // The mirror refresh can reopen the list when the chosen name still
        // prefixes other suggestions. The reader chose, so it stays closed
        // until the name is edited again.
        if let Some(capture) = self.capture_card_mut() {
            capture.suggest_open = false;
        }
        let focus = input.read(cx).focus_handle().clone();
        window.focus(&focus);
        cx.notify();
    }

    /// Takes the highlighted suggestion while the list is open. Returns
    /// whether there was one to take, so a key that accepts suggestions can
    /// leave the key alone when the list is closed.
    fn accept_highlighted_capture_suggestion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.capture_card().and_then(|capture| {
            (capture.suggest_open && !capture.suggestions.is_empty())
                .then(|| capture.suggest_cursor.min(capture.suggestions.len() - 1))
        }) else {
            return false;
        };
        self.accept_capture_suggestion(index, window, cx);
        true
    }

    /// Enter in the name field. While the suggestion list is open, Enter takes
    /// the highlighted name rather than saving the partial one; a second Enter
    /// then saves the completed name.
    fn submit_capture_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.accept_highlighted_capture_suggestion(window, cx) {
            return;
        }
        self.save_capture(window, cx);
    }

    /// Closes the card, including an open target list, without writing, and
    /// returns the keyboard to the pane's own focus.
    fn close_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.capture_card_mut().take().is_none() {
            return;
        }
        window.focus(&self.capture_return_focus());
        cx.notify();
    }

    /// Escape closes the open suggestion list first, then the target list, so one
    /// press returns to the card; otherwise it closes the card.
    fn cancel_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(capture) = self.capture_card_mut() else {
            return;
        };
        if capture.suggest_open {
            capture.suggest_open = false;
            cx.notify();
            return;
        }
        if capture.target_menu_open {
            capture.target_menu_open = false;
            cx.notify();
            return;
        }
        self.close_capture(window, cx);
    }

    /// Saves the card's live field contents. An empty, whitespace-only, or
    /// braced name writes nothing, and an existing name writes nothing until
    /// the reader opts in to replacing it; the card stays open so its error and
    /// opt-in remain visible while the reader fixes them.
    fn save_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(capture) = self.capture_card() else {
            return;
        };
        let raw_name = capture.name.read(cx).content().to_owned();
        if capture_name_error(&raw_name).is_some() {
            return;
        }
        let name = raw_name.trim().to_owned();
        let scope = self.capture_catalog_state().resolve(&capture.target);
        if scope.defines(&name) && !capture.overwrite {
            return;
        }
        let target = scope.environment_slug().cloned();
        let value = capture.value.read(cx).content().to_owned();
        let saved_source = self.saved_source_for(&capture.source);
        self.set_pending_saved_source(Some(saved_source));
        *self.capture_card_mut() = None;
        window.focus(&self.capture_return_focus());
        cx.notify();
        if let Some(handler) = self.capture_save_handler() {
            handler(name, value, target, window, cx);
        }
    }

    /// Opens the target list and marks the chosen target, or closes it when
    /// already open. The selector keeps focus so the list is keyboard-operable.
    fn toggle_capture_target_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target_cursor = {
            let Some(capture) = self.capture_card() else {
                return;
            };
            self.capture_catalog_state()
                .targets()
                .iter()
                .position(|target| target.key() == capture.target)
                .unwrap_or(0)
        };
        let Some(capture) = self.capture_card_mut() else {
            return;
        };
        capture.target_menu_open = !capture.target_menu_open;
        if capture.target_menu_open {
            // At most one popup in the card: the target list replaces the
            // suggestion list, which described the previous target anyway.
            capture.suggest_open = false;
            capture.target_cursor = target_cursor;
        }
        let focus = capture.target_focus.clone();
        window.focus(&focus);
        cx.notify();
    }

    /// Moves the keyboard highlight through the target list, wrapping at both
    /// ends.
    fn move_capture_target_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.capture_catalog_state().targets().len();
        if count == 0 {
            return;
        }
        let Some(capture) = self.capture_card_mut() else {
            return;
        };
        let cursor = capture.target_cursor.min(count - 1) as isize;
        capture.target_cursor = (cursor + delta).rem_euclid(count as isize) as usize;
        cx.notify();
    }

    /// Chooses one target by its position in the catalog. A different target
    /// clears the overwrite opt-in, which described the previous target.
    fn choose_capture_target(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self
            .capture_catalog_state()
            .targets()
            .get(index)
            .map(CaptureScope::key)
        else {
            return;
        };
        let Some(capture) = self.capture_card_mut() else {
            return;
        };
        if capture.target != target {
            capture.overwrite = false;
            // The suggestions described the previous target's names.
            capture.suggestions.clear();
            capture.suggest_open = false;
            capture.suggest_cursor = 0;
        }
        capture.target = target;
        capture.target_menu_open = false;
        capture.target_cursor = index;
        let focus = capture.target_focus.clone();
        window.focus(&focus);
        cx.notify();
    }

    /// Flips the overwrite opt-in. It only acts while the card shows it: the
    /// name is valid and already defined in the selected target.
    fn toggle_capture_overwrite(&mut self, cx: &mut Context<Self>) {
        let Some(capture) = self.capture_card() else {
            return;
        };
        if capture_name_error(&capture.name_text).is_some() {
            return;
        }
        let defines = self
            .capture_catalog_state()
            .resolve(&capture.target)
            .defines(capture.name_text.trim());
        if !defines {
            return;
        }
        if let Some(capture) = self.capture_card_mut() {
            capture.overwrite = !capture.overwrite;
            cx.notify();
        }
    }

    /// The keys the target selector handles while it holds focus. Enter or
    /// Space opens the list; while it is open, Up and Down move the highlight,
    /// Enter chooses, and Escape closes the list. Escape with the list closed
    /// closes the card.
    fn handle_capture_target_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(capture) = self.capture_card() else {
            return;
        };
        let open = capture.target_menu_open;
        match (key, open) {
            ("enter" | "space", false) => {
                cx.stop_propagation();
                self.toggle_capture_target_menu(window, cx);
            }
            ("enter" | "space", true) => {
                cx.stop_propagation();
                let index = capture.target_cursor;
                self.choose_capture_target(index, window, cx);
            }
            ("up", true) => {
                cx.stop_propagation();
                self.move_capture_target_cursor(-1, cx);
            }
            ("down", true) => {
                cx.stop_propagation();
                self.move_capture_target_cursor(1, cx);
            }
            ("escape", true) => {
                cx.stop_propagation();
                if let Some(capture) = self.capture_card_mut() {
                    capture.target_menu_open = false;
                    cx.notify();
                }
            }
            ("escape", false) => {
                cx.stop_propagation();
                self.cancel_capture(window, cx);
            }
            _ => {}
        }
    }

    /// Shows the save confirmation: the source control's `✓` and the floating
    /// pill, both for [`COPY_FEEDBACK`]. The app calls this after the workspace
    /// write, so the confirmation never claims a variable that is not there.
    fn show_capture_saved(&mut self, message: SharedString, cx: &mut Context<Self>) {
        // The presented response or handshake was replaced between the save
        // and this confirmation; its row ids no longer name the row the value
        // came from.
        let Some(source) = self.pending_saved_source() else {
            return;
        };
        *self.saved_capture_state_mut() = Some(SavedCapture { source, message });
        let generation = self.bump_saved_timer_generation();
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPY_FEEDBACK).await;
            let _ = this.update(cx, |host, cx| {
                if host.saved_timer_generation() == generation {
                    *host.saved_capture_state_mut() = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Paints the Save as variable card at its anchor, above the pane's clip.
    /// The scope notes follow the live name field, so their meaning never lags
    /// the text Save would write.
    fn render_capture_card(
        &self,
        roles: theme::AccentRoles,
        host: Entity<Self>,
    ) -> Option<AnyElement> {
        let capture = self.capture_card()?;
        let name_error = capture_name_error(&capture.name_text);
        let trimmed_name = capture.name_text.trim();
        let scope = self.capture_catalog_state().resolve(&capture.target);
        let replaces = name_error.is_none() && scope.defines(trimmed_name);
        let stays_private = name_error.is_none() && scope.marks_private(trimmed_name);
        let braced = name_error == Some(CaptureNameError::Braces);
        let save_enabled = name_error.is_none() && (!replaces || capture.overwrite);
        let source = match &capture.source {
            CaptureSource::Tree { path } => {
                format!("{} · {path}", i18n::t(Key::CaptureSourceTree))
            }
            CaptureSource::Selection { view } => format!(
                "{} · {}",
                i18n::t(Key::CaptureSourceSelection),
                i18n::t(view.label())
            ),
            CaptureSource::Header { name, .. } => {
                format!("{} · {name}", i18n::t(Key::CaptureSourceHeader))
            }
        };
        let collapsed_breaks = capture.collapsed_breaks;

        let cancel_outside = host.downgrade();
        // The suggestion list floats in its own layer outside the panel, so a
        // press on it is outside the panel's hitbox; the list's measured
        // rectangle tells the outside-press handler to leave it alone.
        let suggest_outside = if capture.suggest_open {
            Some(capture.suggest_bounds.clone())
        } else {
            None
        };
        let actions = Self::capture_action_buttons(roles, save_enabled, &host);

        let (target_row, target_list) = self.capture_target_selector(roles, capture, &host);

        let overwrite = Self::capture_overwrite_control(roles, capture, replaces, &host);

        let suggestion_list = Self::capture_suggestion_list(roles, capture, &host);

        let name_suggest_host = host.downgrade();
        let name_field = capture_field(
            i18n::t(Key::CaptureNameLabel),
            "response-capture-name",
            capture.name.clone(),
        )
        // The name field's own widget binds no Up/Down outside its `{{`
        // completion, so those keys bubble here while the list is open. Tab
        // accepts the highlighted suggestion, as Enter does; with the list
        // closed it is left alone.
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key.as_str() == "tab" && !event.keystroke.modifiers.modified() {
                if let Some(host) = name_suggest_host.upgrade()
                    && host.update(cx, |host, cx| {
                        host.accept_highlighted_capture_suggestion(window, cx)
                    })
                {
                    cx.stop_propagation();
                }
                return;
            }
            let delta = match event.keystroke.key.as_str() {
                "up" => -1,
                "down" => 1,
                _ => return,
            };
            if let Some(host) = name_suggest_host.upgrade()
                && host.update(cx, |host, cx| host.move_capture_suggestion(delta, cx))
            {
                cx.stop_propagation();
            }
        });
        // The wrapper records the name field's window rectangle while the card
        // paints; the floating list anchors below it on the next frame.
        let name_anchor = capture.suggest_anchor.clone();
        let name_field = div().relative().child(name_field).child(
            canvas(
                move |bounds, _, _| name_anchor.set(Some(bounds)),
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
        let value_suggest_host = host.downgrade();
        let value_field = capture_field(
            i18n::t(Key::CaptureValueLabel),
            "response-capture-value",
            capture.value.clone(),
        )
        // Moving into the value field leaves the suggestion list behind.
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            if let Some(host) = value_suggest_host.upgrade() {
                host.update(cx, |host, cx| host.close_capture_suggestions(cx));
            }
        });

        let panel = div()
            .debug_selector(|| "response-capture-card".to_owned())
            // The panel covers the pane, so nothing under it keeps the pointer.
            .block_mouse_except_scroll()
            .flex()
            .flex_col()
            .gap(space::S8)
            .p(space::S12)
            .w(px(300.))
            .rounded(radius::OVERLAY)
            .bg(theme::surface::overlay())
            .border_1()
            .border_color(roles.border_default())
            // A click inside belongs to the card. A press outside first closes
            // the card and then stops there, so it cannot move the body's
            // caret or change its selection.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(move |event: &gpui::MouseDownEvent, window, cx| {
                // A press on the floating suggestion list is outside the
                // panel but belongs to the list, not to closing the card.
                if suggest_outside
                    .as_ref()
                    .and_then(|bounds| bounds.get())
                    .is_some_and(|bounds| bounds.contains(&event.position))
                {
                    return;
                }
                cx.stop_propagation();
                if let Some(host) = cancel_outside.upgrade() {
                    host.update(cx, |host, cx| host.close_capture(window, cx));
                }
            })
            .child(
                div()
                    .debug_selector(|| "response-capture-source".to_owned())
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(source),
            )
            .child(name_field)
            // The existing name is called out in the error color right under
            // the field that produced it, so a dimmed Save is never a mystery.
            .children((replaces && !capture.overwrite).then(|| {
                capture_error_note("response-capture-name-exists", Key::CaptureNameExists)
            }))
            .child(value_field)
            .child(target_row)
            .children(target_list)
            .children(overwrite)
            .children(
                stays_private
                    .then(|| capture_note("response-capture-private", Key::CaptureStaysPrivate)),
            )
            .children(collapsed_breaks.then(|| {
                capture_note(
                    "response-capture-linebreaks",
                    Key::CaptureLineBreaksCollapsed,
                )
            }))
            .children(
                braced
                    .then(|| capture_error_note("response-capture-braces", Key::CaptureNameBraces)),
            )
            .child(actions);
        // Two sibling deferred layers: the card, and the suggestion list that
        // floats above it without taking part in the card's layout.
        let card = context_menu::overlay(capture.anchor, panel.into_any_element());
        let mut layers = div().child(card);
        if let Some(list) = suggestion_list {
            layers = layers.child(list);
        }
        Some(layers.into_any_element())
    }

    /// The card's Cancel/Save row. Save stays visible but dimmed while the
    /// name is invalid or awaiting the overwrite opt-in, so the card keeps its
    /// shape while the reader fixes the name.
    fn capture_action_buttons(
        roles: theme::AccentRoles,
        save_enabled: bool,
        host: &Entity<Self>,
    ) -> Div {
        let cancel_button_host = host.downgrade();
        let save_host = host.downgrade();
        let mut actions = div().flex().justify_end().gap(space::S8).child(
            ui::overlay_button_with("response-capture-cancel", i18n::t(Key::CommonCancel), roles)
                .debug_selector(|| "response-capture-cancel".to_owned())
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    if let Some(host) = cancel_button_host.upgrade() {
                        host.update(cx, |host, cx| host.close_capture(window, cx));
                    }
                }),
        );
        if save_enabled {
            actions = actions.child(
                ui::accent_button(
                    "response-capture-save",
                    i18n::t(Key::CommonSave),
                    roles.fill(),
                )
                .debug_selector(|| "response-capture-save".to_owned())
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    if let Some(host) = save_host.upgrade() {
                        host.update(cx, |host, cx| host.save_capture(window, cx));
                    }
                }),
            );
        } else {
            // Unavailable, not missing: the card keeps its shape so the name
            // field above stays anchored in place while the reader fixes the
            // name or opts in to replacing the existing value.
            actions = actions.child(
                ui::accent_button(
                    "response-capture-save",
                    i18n::t(Key::CommonSave),
                    roles.fill(),
                )
                .debug_selector(|| "response-capture-save".to_owned())
                .opacity(0.45)
                .cursor_default(),
            );
        }
        actions
    }

    /// The "Save to" row and, while it is open, the target list under it. The
    /// two are returned separately so they stay siblings in the card's column
    /// and keep the card's spacing.
    fn capture_target_selector(
        &self,
        roles: theme::AccentRoles,
        capture: &CaptureCard,
        host: &Entity<Self>,
    ) -> (Div, Option<AnyElement>) {
        let scope = self.capture_catalog_state().resolve(&capture.target);
        let target_label = scope.label();
        let chip_host = host.downgrade();
        let key_host = host.downgrade();
        let chip = div()
            .debug_selector(|| "response-capture-target-chip".to_owned())
            .flex()
            .items_center()
            .gap(space::S4)
            .px(space::S6)
            .py(px(2.))
            .rounded(radius::CONTROL)
            .bg(roles.rest_wash())
            .text_role(type_role::MICRO)
            .text_color(roles.ink_primary())
            .cursor_pointer()
            .track_focus(&capture.target_focus)
            .tab_stop(true)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                if let Some(host) = chip_host.upgrade() {
                    host.update(cx, |host, cx| host.toggle_capture_target_menu(window, cx));
                }
            })
            // The selector keeps focus while its list is open, so the list is
            // reachable with Tab and the arrow keys.
            .on_key_down(move |event, window, cx| {
                if let Some(host) = key_host.upgrade() {
                    host.update(cx, |host, cx| {
                        host.handle_capture_target_key(event.keystroke.key.as_str(), window, cx)
                    });
                }
            })
            .child(target_label)
            .child("▾");
        let target_row = div()
            .debug_selector(|| "response-capture-target".to_owned())
            .flex()
            .items_center()
            .justify_between()
            .gap(space::S8)
            .child(
                div()
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::CaptureTargetLabel)),
            )
            .child(chip);

        let option_host = host.downgrade();
        let options: Vec<AnyElement> = self
            .capture_catalog_state()
            .targets()
            .iter()
            .enumerate()
            .map(|(index, target)| {
                let selected = target.key() == capture.target;
                let highlighted = index == capture.target_cursor;
                let choose_host = option_host.clone();
                div()
                    .id(("response-capture-target-option", index))
                    .debug_selector({
                        let selector = format!("response-capture-target-option-{index}");
                        move || selector.clone()
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(space::S6)
                    .px(space::S6)
                    .py(px(3.))
                    .rounded(radius::ROW)
                    .cursor_pointer()
                    .text_role(type_role::MICRO)
                    .text_color(if selected {
                        roles.ink_primary()
                    } else {
                        theme::text::secondary()
                    })
                    .when(highlighted, |row| row.bg(roles.hover_wash()))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(host) = choose_host.upgrade() {
                            host.update(cx, |host, cx| {
                                host.choose_capture_target(index, window, cx)
                            });
                        }
                    })
                    .child(target.label())
                    .when(selected, |row| {
                        row.child(div().text_color(roles.accent()).child("✓"))
                    })
                    .into_any_element()
            })
            .collect();
        let target_list = capture.target_menu_open.then(|| {
            div()
                .id("response-capture-target-menu")
                .debug_selector(|| "response-capture-target-menu".to_owned())
                .flex()
                .flex_col()
                .gap(px(2.))
                .p(space::S4)
                .max_h(px(160.))
                .overflow_y_scroll()
                .rounded(radius::CONTROL)
                .border_1()
                .border_color(roles.border_subtle())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .children(options)
                .into_any_element()
        });
        (target_row, target_list)
    }

    /// The "replace the existing value" opt-in, shown only when the typed name
    /// already exists in the chosen target scope.
    fn capture_overwrite_control(
        roles: theme::AccentRoles,
        capture: &CaptureCard,
        replaces: bool,
        host: &Entity<Self>,
    ) -> Option<Div> {
        let overwrite_host = host.downgrade();
        replaces.then(|| {
            let checked = capture.overwrite;
            div()
                .debug_selector(|| "response-capture-overwrite".to_owned())
                .flex()
                .items_center()
                .gap(space::S6)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    if let Some(host) = overwrite_host.upgrade() {
                        host.update(cx, |host, cx| host.toggle_capture_overwrite(cx));
                    }
                })
                .child(
                    div()
                        .flex_none()
                        .w(px(14.))
                        .h(px(14.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::CONTROL)
                        .border_1()
                        .border_color(if checked {
                            roles.accent()
                        } else {
                            roles.border_default()
                        })
                        .when(checked, |box_| box_.bg(roles.fill()))
                        .text_role(type_role::MICRO)
                        .text_color(roles.on_fill())
                        .child(if checked { "✓" } else { "" }),
                )
                .child(
                    div()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::secondary())
                        .child(i18n::t(Key::CaptureOverwriteExisting)),
                )
        })
    }

    /// The suggestion list, floating in its own deferred layer under the name
    /// field. Opening and closing it must not change the card's height, or the
    /// anchored card shifts whenever the suggestions do; the name field
    /// measured its window rectangle while the card painted, and the list
    /// anchors to that.
    fn capture_suggestion_list(
        roles: theme::AccentRoles,
        capture: &CaptureCard,
        host: &Entity<Self>,
    ) -> Option<AnyElement> {
        let suggestion_host = host.downgrade();
        let suggestion_rows: Vec<AnyElement> = capture
            .suggestions
            .iter()
            .enumerate()
            .map(|(index, suggestion)| {
                let highlighted = index == capture.suggest_cursor;
                let choose_host = suggestion_host.clone();
                div()
                    .id(("response-capture-suggestion", index))
                    .debug_selector({
                        let selector = format!("response-capture-suggestion-{index}");
                        move || selector.clone()
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(space::S6)
                    .px(space::S6)
                    .py(px(3.))
                    .rounded(radius::ROW)
                    .cursor_pointer()
                    .text_role(type_role::MICRO)
                    .text_color(if highlighted {
                        roles.ink_primary()
                    } else {
                        theme::text::secondary()
                    })
                    .when(highlighted, |row| row.bg(roles.hover_wash()))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(host) = choose_host.upgrade() {
                            host.update(cx, |host, cx| {
                                host.accept_capture_suggestion(index, window, cx)
                            });
                        }
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            // Pre-truncated in display cells: gpui 0.2.2's
                            // ellipsis corrupts shaped runs on wide glyphs.
                            .child(ellipsize_cells(&suggestion.name, 24)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme::text::tertiary())
                            .child(scope_label(suggestion.scope)),
                    )
                    .into_any_element()
            })
            .collect();
        if capture.suggest_open {
            capture.suggest_anchor.get().map(|anchor| {
                let list_bounds = capture.suggest_bounds.clone();
                let measure = canvas(
                    move |bounds, _, _| list_bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full();
                let list = div()
                    .id("response-capture-suggestions")
                    .debug_selector(|| "response-capture-suggestions".to_owned())
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .p(space::S4)
                    .w(anchor.size.width)
                    .max_h(px(132.))
                    .overflow_y_scroll()
                    .rounded(radius::CONTROL)
                    .bg(theme::surface::overlay())
                    .border_1()
                    .border_color(roles.border_subtle())
                    .shadow(vec![gpui::BoxShadow {
                        color: theme::surface::floating_shadow().into(),
                        offset: point(px(0.), px(6.)),
                        blur_radius: px(16.),
                        spread_radius: px(0.),
                    }])
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // The list floats outside the panel, so it swallows the
                    // right press itself instead of letting the body menu open
                    // under it.
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .children(suggestion_rows);
                // The wrapper is what the anchored layer places; the canvas
                // measures the list itself for the outside-press guard.
                let measured = div().relative().child(list).child(measure);
                context_menu::overlay_at(
                    31,
                    point(anchor.left(), anchor.bottom() + space::S4),
                    measured.into_any_element(),
                )
            })
        } else {
            None
        }
    }

    /// The save confirmation, floating at the bottom center of the pane. It
    /// takes no layout space; [`Self::show_capture_saved`] owns its
    /// generation-guarded expiry.
    fn render_capture_saved(&self, roles: theme::AccentRoles) -> Option<AnyElement> {
        let saved = self.saved_capture_state()?;
        let pill = div()
            .debug_selector(|| "response-capture-saved".to_owned())
            .flex()
            .items_center()
            .px(space::S12)
            .py(space::S6)
            .rounded(radius::OVERLAY)
            .bg(theme::surface::overlay())
            .border_1()
            .border_color(roles.border_subtle())
            .shadow(vec![gpui::BoxShadow {
                color: theme::surface::floating_shadow().into(),
                offset: gpui::point(px(0.), px(6.)),
                blur_radius: px(16.),
                spread_radius: px(0.),
            }])
            .text_role(type_role::MICRO)
            .text_color(theme::text::secondary())
            .child(saved.message.clone());
        Some(
            gpui::deferred(
                div()
                    .absolute()
                    .bottom(space::S12)
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(pill),
            )
            .with_priority(30)
            .into_any_element(),
        )
    }
}

impl<H: CaptureHost> CaptureController for H {}

/// One trailing icon control on a header row - of a response or of a WSS
/// handshake - that saves the header's name and value as a variable. The
/// compact size fits inside the row, and the tooltip explains the glyph.
pub(crate) fn header_capture_control<H: CaptureHost>(
    host: Entity<H>,
    index: usize,
    name: SharedString,
    value: SharedString,
    selector: String,
    element_id: (&'static str, usize),
    saved: bool,
) -> AnyElement {
    let tooltip: &'static str = i18n::t(Key::RowSaveAsVariable);
    super::ui::icon_button_compact(element_id, if saved { "✓" } else { "+" })
        .debug_selector(move || selector)
        .text_color(if saved {
            theme::status::success()
        } else {
            theme::text::tertiary()
        })
        .tooltip(move |_, cx| cx.new(|_| super::ui::TextTooltip::new(tooltip)).into())
        .on_click(move |event, window, cx| {
            let anchor = event.position();
            let name = name.clone();
            let name_text = name.to_string();
            let value = value.to_string();
            host.update(cx, |host, cx| {
                host.open_capture_card(
                    CaptureSource::Header { index, name },
                    anchor,
                    name_text,
                    value,
                    false,
                    window,
                    cx,
                );
            });
        })
        .into_any_element()
}

/// A labeled field on the Save as variable card.
fn capture_field(label: &'static str, selector: &'static str, input: Entity<TextInput>) -> Div {
    let selector_owned = selector.to_owned();
    div()
        .debug_selector(move || selector_owned.clone())
        .flex()
        .flex_col()
        .gap(space::S4)
        .child(
            div()
                .text_role(type_role::MICRO)
                .text_color(theme::text::tertiary())
                .child(label),
        )
        .child(input)
}

/// One tertiary note on the Save as variable card.
fn capture_note(selector: &'static str, key: Key) -> AnyElement {
    let selector_owned = selector.to_owned();
    div()
        .debug_selector(move || selector_owned.clone())
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .child(i18n::t(key))
        .into_any_element()
}

/// One error note on the Save as variable card.
fn capture_error_note(selector: &'static str, key: Key) -> AnyElement {
    let selector_owned = selector.to_owned();
    div()
        .debug_selector(move || selector_owned.clone())
        .text_role(type_role::MICRO)
        .text_color(theme::status::danger())
        .child(i18n::t(key))
        .into_any_element()
}
