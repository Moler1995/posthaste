//! The WebSocket session pane.
//!
//! A draft whose protocol is WebSocket presents this pane in place of an HTTP
//! response. It reads the active tab's session (phase, handshake, transcript,
//! and totals) and owns only the view state that belongs to the pane: the
//! composer's mode, which frame rows are expanded, and the composer's inline
//! error. The transcript itself lives in the tab, so switching tabs keeps it.
//!
//! Payloads are presented in full up to a display cap. The retained frame is
//! already capped by the session; a very large frame's hex would otherwise
//! build a string larger than the pane can show. An expanded payload is a
//! read-only code view, so its text is selected and copied exactly like a
//! response body.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, AppContext as _, Bounds, ClipboardItem, Context, Entity, FocusHandle,
    InteractiveElement, IntoElement, KeyBinding, ListAlignment, ListState, MouseMoveEvent,
    MouseUpEvent, ParentElement, Point, Render, Rgba, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, UniformListScrollHandle, WeakEntity, Window, actions,
    canvas, div, list, point, px,
};
use posthaste_core::model::{HttpMethod, RequestProtocol, ResponseCookie};
use posthaste_core::ws::{
    WsCloseBy, WsCommand, WsDirection, WsHandshake, check_outgoing_size, decode_base64_payload,
    encode_base64_payload, looks_like_base64,
};

use super::code_lines::{CodeChrome, CodeInteraction, CodeLines, code_view_with, offset_for_point};
use super::context_menu;
use super::response_viewer::{
    COOKIE_EXPIRY_WIDTH, COOKIE_FLAGS_WIDTH, COOKIE_NAME_WIDTH, COOKIE_PATH_WIDTH,
    COOKIE_STATE_WIDTH, cookie_column, cookie_column_floors, cookie_expiry, cookie_flags,
    cookie_group_header, format_bytes, scroll_drag_into_view,
};
use super::scrollbar::{ScrollSource, Scrollbars, scroll_frame};
use super::text_area::TextArea;
use super::text_selection::{Drag, Granularity};
use super::ui;
use super::variable_capture::{
    CaptureCard, CaptureCatalog, CaptureController, CaptureHost, CaptureSource,
    SaveVariableHandler, SavedCapture, SavedSource, header_capture_control,
};
use crate::app::AppState;
use crate::i18n::{self, Key, MessageKey};
use crate::metrics::{
    TypeRole, TypeStyle as _, layout, radius, resolve_type_role, space, type_role,
};
use crate::theme;
use crate::ws_session::{
    FrameRow, PayloadView, WsCounts, WsEnd, WsPhase, WsRows, payload_excerpt,
    payload_view_available, payload_view_text,
};

/// How long a header's copy control shows `Copied` before returning to its
/// label. It matches the response pane's own feedback.
const COPY_FEEDBACK: Duration = Duration::from_millis(1_200);

/// The composer field's height: about four lines of message. A longer message
/// scrolls inside the field, and the transcript keeps the rest of the pane.
const COMPOSER_FIELD_HEIGHT: gpui::Pixels = px(88.);

/// The tallest an expanded payload paints. A longer payload scrolls inside
/// its block; the cap keeps one frame from claiming the whole transcript.
const PAYLOAD_MAX_HEIGHT: gpui::Pixels = px(240.);

/// The view strip above an expanded payload: the 22 px segment inside the
/// control's 2 px padding and the row's 4 px vertical padding, plus its
/// dividing border.
const PAYLOAD_VIEW_STRIP_HEIGHT: gpui::Pixels = px(34.);

/// The tallest the expanded Will send preview paints. It is tighter than a
/// received frame: the transcript below still has to be reachable.
const WIRE_PREVIEW_MAX_HEIGHT: gpui::Pixels = px(96.);

/// The collapsed preview's height, held constant so the composer footer does
/// not jump between the empty, invalid, and payload states.
const WIRE_HEAD_HEIGHT: f32 = 28.;

/// The Will send preview's read-only code view. It answers to its own
/// selectors, has no gutter, and carries no interaction: the field is the
/// editable source and the preview is only for checking.
const WIRE_PREVIEW_CHROME: CodeChrome = CodeChrome {
    id: "ws-wire",
    selector: "ws-wire",
    key_context: "WsWire",
    gutter: false,
};

/// The expanded payload's read-only code view. It answers to its own context,
/// so the copy and select-all chords apply only while a payload holds focus,
/// and to its own selectors, so a debug query for the response body never
/// reaches it.
const PAYLOAD_CHROME: CodeChrome = CodeChrome {
    id: "ws-payload",
    selector: "ws-payload",
    key_context: "WsPayload",
    gutter: true,
};

actions!(
    posthaste_websocket_panel,
    [SendWsMessage, CopyPayloadSelection, SelectAllPayload]
);

/// Key bindings for the composer and for payload selection. Registered once
/// by `main`. The send chord applies while the composer holds focus, so the
/// same key still sends the request one pane over rather than reaching into a
/// session the user is not typing into; the selection chords apply while a
/// payload holds focus, like the response body's own.
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new(
            super::shortcuts::WS_SEND.keystroke,
            SendWsMessage,
            Some("WsComposer"),
        ),
        KeyBinding::new("secondary-c", CopyPayloadSelection, Some("WsPayload")),
        KeyBinding::new("secondary-a", SelectAllPayload, Some("WsPayload")),
    ]
}

/// Extra space above and below the viewport that the list may measure.
const FRAME_LIST_OVERDRAW: gpui::Pixels = px(240.);

/// Which composer mode is selected. Text sends the field verbatim; Base64
/// decodes it into a binary frame first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMode {
    Text,
    Base64,
}

/// The frame the composer's draft and mode would put on the wire. Derived from
/// the draft on every render; it is never stored or sent from.
#[derive(Debug)]
enum WireFrame {
    /// The field is empty: a frame of zero bytes, which Send still sends.
    Empty {
        binary: bool,
    },
    /// Base64 mode holds content that does not decode; no frame can form.
    Invalid,
    Payload {
        binary: bool,
        bytes: Vec<u8>,
    },
}

impl WireFrame {
    fn derive(draft: &str, mode: ComposerMode) -> Self {
        match mode {
            ComposerMode::Text => {
                if draft.is_empty() {
                    Self::Empty { binary: false }
                } else {
                    Self::Payload {
                        binary: false,
                        bytes: draft.as_bytes().to_vec(),
                    }
                }
            }
            ComposerMode::Base64 => {
                if draft.is_empty() {
                    Self::Empty { binary: true }
                } else {
                    match decode_base64_payload(draft) {
                        Ok(bytes) => Self::Payload {
                            binary: true,
                            bytes,
                        },
                        Err(_) => Self::Invalid,
                    }
                }
            }
        }
    }

    fn binary(&self) -> bool {
        match self {
            Self::Empty { binary } | Self::Payload { binary, .. } => *binary,
            Self::Invalid => true,
        }
    }

    /// Whether Send can form a frame from this draft.
    fn sendable(&self) -> bool {
        !matches!(self, Self::Invalid)
    }

    fn size(&self) -> Option<usize> {
        match self {
            Self::Empty { .. } => Some(0),
            Self::Invalid => None,
            Self::Payload { bytes, .. } => Some(bytes.len()),
        }
    }
}

/// The expanded Will send preview's lines and the draft, mode, and view they
/// were built from.
struct WireLines {
    draft: String,
    mode: ComposerMode,
    view: PayloadView,
    lines: Rc<CodeLines>,
}

/// The preview's derived state, for tests.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WirePreviewState {
    pub sendable: bool,
    pub empty: bool,
    pub binary: bool,
    pub size: Option<usize>,
    pub excerpt: String,
}

/// Which part of the session the pane shows. A session has the same three
/// artifacts a response does — its traffic, the headers the server answered
/// the upgrade with, and the cookies that answer set — so the pane switches
/// between them the way the response pane switches body, headers, and
/// cookies, rather than stacking the handshake above the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WsSection {
    Frames,
    Headers,
    Cookies,
}

/// The one payload that holds a selection, with the text its range indexes
/// into. Expanded payloads are read-only views of their frames; like the
/// response body, only one of them carries a selection at a time, and it
/// stays with the frame it was made in.
struct PayloadSelection {
    /// The expanded frame the selection belongs to.
    index: usize,
    /// The payload text the byte range indexes into.
    lines: Rc<CodeLines>,
    selection: Option<Range<usize>>,
    /// The byte where a click left its anchor, so a later Shift-click can
    /// extend from it.
    anchor: Option<usize>,
    /// The selection gesture in progress, if the left button is still down.
    drag: Option<Drag>,
}

/// The per-tab WebSocket presentation, built beside the editor and bound to the
/// app that owns the tab.
pub struct WebSocketPanel {
    state: WeakEntity<AppState>,
    composer: Entity<TextArea>,
    mode: ComposerMode,
    /// The composer's last validation error. The field keeps its content.
    error: Option<String>,
    /// The draft a blocked mode switch rejected. While the composer still holds
    /// that draft the error stands; the first edit clears both.
    composer_error_draft: Option<String>,
    /// Whether the Will send preview is expanded.
    wire_expanded: bool,
    /// The representation the expanded preview presents. `None` follows the
    /// frame's default: text for a text frame, hex for a binary frame.
    wire_view: Option<PayloadView>,
    /// The expanded preview's lines, built once per draft, mode, and view and
    /// reused until one of them changes.
    wire_lines: Option<WireLines>,
    /// The expanded preview's scroll position. The block scrolls on its own so
    /// a long frame never stretches the composer footer.
    wire_scroll: UniformListScrollHandle,
    /// The Will send row's window rectangle, recorded while it paints. The
    /// expanded block floats above that row, so opening or closing it never
    /// changes the footer's height or moves the composer.
    wire_head_bounds: Rc<Cell<Option<Bounds<gpui::Pixels>>>>,
    /// Expanded frame rows, by transcript index. Shared so a render closure
    /// clones the set's handle, and rebuilt only when a row is toggled or the
    /// view is reset.
    expanded: Rc<HashSet<usize>>,
    /// The transcript's shared row buffer. The list reads rows by index, so a
    /// repaint never copies the slice or clones the retained rows.
    rows: WsRows,
    /// How many rows the buffer and the list state describe.
    row_count: usize,
    /// Whether the list has been initialized from a transcript.
    synced: bool,
    /// The variable-height list that presents the rows.
    list: ListState,
    /// Display lines for expanded rows, built once per expansion or view
    /// switch. Shared so a render closure clones the map's handle, not its
    /// entries.
    payload_lines: Rc<HashMap<usize, Rc<CodeLines>>>,
    /// The representation each received frame presents. A choice survives
    /// collapsing the row; the default is the frame kind's first available
    /// view (text, or hex for a binary frame).
    payload_views: Rc<HashMap<usize, PayloadView>>,
    /// Rows the list constructed, for the render-budget test. Shared with the
    /// item closure, which cannot borrow the pane.
    rows_built: Rc<Cell<u64>>,
    /// The generation the expanded set describes. A new session starts a new
    /// transcript, so the old expansions would point at unrelated rows.
    generation: u64,
    /// The payload holding a selection, if any.
    payload_selection: Option<PayloadSelection>,
    /// One scroll handle per expanded payload, so it keeps its scroll position
    /// across renders and a drag can map the pointer back to a byte. Shared so
    /// a render closure clones the map's handle, not its entries.
    payload_scrolls: Rc<HashMap<usize, UniformListScrollHandle>>,
    /// Focused by a payload press, so its selection chords reach the pane.
    focus: FocusHandle,
    /// The section the pane shows. It follows the user's tab choice until a
    /// new session starts, which returns to the messages.
    section: WsSection,
    /// The accepted handshake for [`Self::handshake_generation`], kept as the
    /// one shared snapshot the section presents; a repaint copies no header or
    /// cookie list.
    handshake: Option<Arc<WsHandshake>>,
    /// The generation [`Self::handshake`] describes. The snapshot is replaced
    /// when a new session starts or its first handshake arrives.
    handshake_generation: u64,
    /// The handshake header table's scroll position, kept so its bar reads and
    /// writes the same region the wheel moves.
    handshake_scroll: ScrollHandle,
    /// The handshake header whose copy control shows `Copied`.
    copied_header: Option<usize>,
    /// Bumped on every copy, so an older timer cannot clear a newer label.
    copy_generation: u64,
    /// The Save as variable card, while one is open.
    capture: Option<CaptureCard>,
    /// Every capture target and the one a new card starts on, pushed by the
    /// app.
    capture_catalog: CaptureCatalog,
    /// Called when the card saves; the app owns the workspace write.
    on_save_variable: Option<SaveVariableHandler>,
    /// The last saved capture, marked on its source control and in the pill
    /// until [`super::response_viewer::COPY_FEEDBACK`] passes.
    saved_capture: Option<SavedCapture>,
    /// The control a save came from, kept between the save and the app's
    /// confirmation.
    pending_saved_source: Option<SavedSource>,
    saved_generation: u64,
}

impl WebSocketPanel {
    pub fn new(state: WeakEntity<AppState>, cx: &mut Context<Self>) -> Self {
        let accent = theme::protocol_accent(RequestProtocol::WebSocket, HttpMethod::Get);
        let write_state = state.clone();
        let composer = cx.new(|cx| {
            TextArea::new("", i18n::t(Key::WsComposerPlaceholder), cx)
                .with_accent(accent)
                .on_change(move |text, _spans, _window, cx| {
                    if let Some(state) = write_state.upgrade() {
                        state.update(cx, |state, _| state.set_ws_composer(text));
                    }
                })
        });
        let panel = Self {
            state,
            composer,
            mode: ComposerMode::Text,
            error: None,
            composer_error_draft: None,
            wire_expanded: false,
            wire_view: None,
            wire_lines: None,
            wire_scroll: UniformListScrollHandle::new(),
            wire_head_bounds: Rc::new(Cell::new(None)),
            expanded: Rc::new(HashSet::new()),
            rows: WsRows::default(),
            row_count: 0,
            synced: false,
            // The transcript follows the newest frame: `Bottom` keeps the list
            // pinned to its end while rows are spliced in, unpins once the user
            // scrolls away, and re-pins when the end is reached again — the
            // exact follow/stop/resume behavior a live log needs.
            list: ListState::new(0, ListAlignment::Bottom, FRAME_LIST_OVERDRAW),
            payload_lines: Rc::new(HashMap::new()),
            payload_views: Rc::new(HashMap::new()),
            rows_built: Rc::new(Cell::new(0)),
            generation: 0,
            payload_selection: None,
            payload_scrolls: Rc::new(HashMap::new()),
            focus: cx.focus_handle(),
            section: WsSection::Frames,
            handshake: None,
            handshake_generation: 0,
            handshake_scroll: ScrollHandle::new(),
            copied_header: None,
            copy_generation: 0,
            capture: None,
            capture_catalog: CaptureCatalog::default(),
            on_save_variable: None,
            saved_capture: None,
            pending_saved_source: None,
            saved_generation: 0,
        };
        // The field is the source of the outgoing-frame preview: a content
        // change repaints the pane, and the error a blocked mode switch left
        // behind ends with the draft it described. The subscription lives as
        // long as the composer the pane owns.
        cx.observe(&panel.composer, |panel, _, cx| panel.composer_changed(cx))
            .detach();
        panel
    }

    /// The composer reported a change. The pane follows the field so the
    /// preview matches what is on screen, and the draft a blocked switch
    /// rejected no longer matches, so its inline error is stale.
    fn composer_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.state.upgrade() {
            let current = state.read(cx).ws_composer().to_owned();
            if self
                .composer_error_draft
                .as_deref()
                .is_some_and(|rejected| rejected != current.as_str())
            {
                self.composer_error_draft = None;
                self.error = None;
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn composer(&self) -> Entity<TextArea> {
        self.composer.clone()
    }

    #[cfg(test)]
    pub fn mode(&self) -> ComposerMode {
        self.mode
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether the Will send preview is expanded.
    #[cfg(test)]
    pub(crate) fn wire_expanded(&self) -> bool {
        self.wire_expanded
    }

    /// The representation the user chose for the preview, if any. `None`
    /// means the frame's default is showing.
    #[cfg(test)]
    pub(crate) fn wire_view_choice(&self) -> Option<PayloadView> {
        self.wire_view
    }

    /// The representation a received frame presents, once one was chosen.
    /// `None` means the frame's default is showing.
    #[cfg(test)]
    pub(crate) fn payload_view_choice(&self, index: usize) -> Option<PayloadView> {
        self.payload_views.get(&index).copied()
    }

    /// The expanded lines of a received frame, for asserting the built text.
    #[cfg(test)]
    pub(crate) fn payload_lines_text(&self, index: usize) -> Option<String> {
        self.payload_lines
            .get(&index)
            .map(|lines| lines.text().to_owned())
    }

    /// Whether `index`'s payload currently holds the selection.
    #[cfg(test)]
    pub(crate) fn payload_selected(&self, index: usize) -> bool {
        self.payload_selection
            .as_ref()
            .is_some_and(|selection| selection.index == index)
    }

    /// What the preview derives from the current draft and mode.
    #[cfg(test)]
    pub(crate) fn wire_state(&self, cx: &gpui::App) -> Option<WirePreviewState> {
        let state = self.state.upgrade()?;
        let wire = WireFrame::derive(state.read(cx).ws_composer(), self.mode);
        let excerpt = match &wire {
            WireFrame::Invalid => i18n::t(Key::WsWireInvalidDetail).to_owned(),
            WireFrame::Empty { .. } => i18n::t(Key::WsWireEmptyField).to_owned(),
            WireFrame::Payload { bytes, .. } => payload_excerpt(bytes),
        };
        Some(WirePreviewState {
            sendable: wire.sendable(),
            empty: matches!(wire, WireFrame::Empty { .. }),
            binary: wire.binary(),
            size: wire.size(),
            excerpt,
        })
    }

    /// Rows the list constructed so far. Tests read the delta across a repaint.
    #[cfg(test)]
    pub fn rows_built(&self) -> u64 {
        self.rows_built.get()
    }

    /// The transcript's scroll position. Debug bounds are never cleared by
    /// gpui, so a row's selector says nothing about whether it is currently
    /// built; the list's logical top is the state itself.
    #[cfg(test)]
    pub fn frame_list(&self) -> ListState {
        self.list.clone()
    }

    #[cfg(test)]
    pub fn reset_rows_built(&self) {
        self.rows_built.set(0);
    }

    /// Whether the Save as variable card is open.
    #[cfg(test)]
    pub(crate) fn capture_open(&self) -> bool {
        self.capture.is_some()
    }

    /// Where the open card says its value came from.
    #[cfg(test)]
    pub(crate) fn capture_source(&self) -> Option<CaptureSource> {
        self.capture.as_ref().map(|capture| capture.source.clone())
    }

    /// The open card's name text, as its mirror sees it.
    #[cfg(test)]
    pub(crate) fn capture_name_text(&self) -> Option<String> {
        self.capture
            .as_ref()
            .map(|capture| capture.name_text.to_string())
    }

    /// The open card's value text, as the field holds it.
    #[cfg(test)]
    pub(crate) fn capture_value_text(&self, cx: &gpui::App) -> Option<String> {
        self.capture
            .as_ref()
            .map(|capture| capture.value.read(cx).content().to_owned())
    }

    /// The last saved capture, while its confirmation shows.
    #[cfg(test)]
    pub(crate) fn saved_capture(&self) -> Option<&SavedCapture> {
        self.saved_capture.as_ref()
    }

    /// The confirmation's message, while it shows.
    #[cfg(test)]
    pub(crate) fn saved_capture_message(&self) -> Option<String> {
        self.saved_capture
            .as_ref()
            .map(|saved| saved.message.to_string())
    }

    /// Switches the composer mode. A decode error belongs to the mode that
    /// produced it, so it is cleared.
    pub(crate) fn set_mode(&mut self, mode: ComposerMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.error = None;
        self.composer_error_draft = None;
        // A fresh mode brings its frame's default representation back.
        self.wire_view = None;
        self.reset_wire_scroll();
        if let Some(state) = self.state.upgrade() {
            state.update(cx, |state, _| {
                state.set_ws_composer_binary(mode == ComposerMode::Base64)
            });
        }
        cx.notify();
    }

    /// Selects a representation and rewrites the whole field into it.
    ///
    /// Base64 encodes text once unless it already reads as Base64; Text decodes
    /// Base64 that yields UTF-8, switches literally when the field was never
    /// Base64, and keeps the field and mode when valid Base64 decodes to bytes
    /// that are not UTF-8. The replacement is one undoable edit, the field's
    /// change callback mirrors it into the draft, and no frame is sent.
    pub(crate) fn switch_mode(
        &mut self,
        mode: ComposerMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode == mode {
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let text = state.read(cx).ws_composer().to_owned();
        self.error = None;
        self.composer_error_draft = None;
        match mode {
            ComposerMode::Base64 => {
                if !text.is_empty() && !looks_like_base64(&text) {
                    let encoded = encode_base64_payload(text.as_bytes());
                    self.composer.update(cx, |composer, cx| {
                        composer.replace_content(encoded, window, cx);
                    });
                }
                self.set_mode(ComposerMode::Base64, cx);
            }
            ComposerMode::Text => {
                if text.is_empty() {
                    self.set_mode(ComposerMode::Text, cx);
                    return;
                }
                match decode_base64_payload(&text) {
                    Ok(bytes) => match String::from_utf8(bytes) {
                        Ok(decoded) => {
                            self.composer.update(cx, |composer, cx| {
                                composer.replace_content(decoded, window, cx);
                            });
                            self.set_mode(ComposerMode::Text, cx);
                        }
                        Err(_) => {
                            // A text frame would silently replace these bytes;
                            // the field stays a binary payload instead.
                            self.error = Some(i18n::t(Key::WsSwitchNotUtf8).to_owned());
                            self.composer_error_draft = Some(text);
                            cx.notify();
                        }
                    },
                    Err(_) => {
                        // Content that was never Base64 can still be sent as
                        // literal text; nothing is replaced.
                        self.set_mode(ComposerMode::Text, cx);
                    }
                }
            }
        }
    }

    /// The representation the expanded preview presents: the user's choice, or
    /// the frame's default until one is made.
    fn wire_view_for(&self, binary: bool) -> PayloadView {
        self.wire_view.unwrap_or(if binary {
            PayloadView::Hex
        } else {
            PayloadView::Text
        })
    }

    /// The expanded preview's lines, rebuilt only when the draft, mode, or
    /// representation changed.
    fn wire_lines_for(&mut self, draft: &str, binary: bool, bytes: &[u8]) -> Rc<CodeLines> {
        let view = self.wire_view_for(binary);
        if let Some(cached) = self.wire_lines.as_ref()
            && cached.draft == draft
            && cached.mode == self.mode
            && cached.view == view
        {
            return cached.lines.clone();
        }
        self.reset_wire_scroll();
        let lines = Rc::new(CodeLines::new(payload_view_text(bytes, view)));
        self.wire_lines = Some(WireLines {
            draft: draft.to_owned(),
            mode: self.mode,
            view,
            lines: lines.clone(),
        });
        lines
    }

    fn toggle_wire(&mut self, cx: &mut Context<Self>) {
        self.wire_expanded = !self.wire_expanded;
        cx.notify();
    }

    fn set_wire_view(&mut self, view: PayloadView, cx: &mut Context<Self>) {
        if self.wire_view == Some(view) {
            return;
        }
        self.wire_view = Some(view);
        self.reset_wire_scroll();
        cx.notify();
    }

    /// Puts the expanded preview back at its top when its text changes.
    fn reset_wire_scroll(&self) {
        self.wire_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), px(0.)));
    }

    /// Validates the composed payload and hands it to the session. The field is
    /// never cleared: a sent message stays for reuse, and a rejected one keeps
    /// everything the user typed.
    pub(crate) fn send(&mut self, cx: &mut Context<Self>) {
        // The field's own copy is private outside tests; the tab keeps the
        // draft the field reports on every change.
        let Some(state) = self.state.upgrade() else {
            return;
        };
        // A send error describes this attempt, not an older blocked switch.
        self.composer_error_draft = None;
        // A closed or connecting session has no command channel; the button is
        // already unavailable there, and a stale key press must not slip
        // through.
        if !state.read(cx).ws_connected() {
            return;
        }
        let text = state.read(cx).ws_composer().to_owned();
        let command = match self.mode {
            ComposerMode::Text => match check_outgoing_size(text.len()) {
                Ok(()) => WsCommand::Text(text),
                Err(message) => {
                    self.error = Some(message);
                    cx.notify();
                    return;
                }
            },
            ComposerMode::Base64 => match decode_base64_payload(&text) {
                Ok(bytes) => match check_outgoing_size(bytes.len()) {
                    Ok(()) => WsCommand::Binary(bytes),
                    Err(message) => {
                        self.error = Some(message);
                        cx.notify();
                        return;
                    }
                },
                Err(message) => {
                    self.error = Some(message);
                    cx.notify();
                    return;
                }
            },
        };
        self.error = state
            .update(cx, |state, _| state.send_ws_frame(command))
            .err();
        cx.notify();
    }

    fn set_section(&mut self, section: WsSection, cx: &mut Context<Self>) {
        if self.section == section {
            return;
        }
        self.section = section;
        cx.notify();
    }

    /// The representation `row` presents: the user's choice when it is still
    /// available, otherwise the frame kind's default.
    fn payload_view_for(&self, index: usize, row: &FrameRow) -> PayloadView {
        let available = payload_view_available(&row.payload, row.binary);
        self.payload_views
            .get(&index)
            .copied()
            .filter(|view| available.contains(view))
            .unwrap_or(available[0])
    }

    fn toggle_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.row_count {
            return;
        }
        if !self.expanded.contains(&index) {
            let Some(row) = self.rows.get(index) else {
                return;
            };
            // The lines are built with the expansion, in the frame's chosen
            // representation or its default, so a repaint presents the block
            // without walking or copying the transcript.
            let view = self.payload_view_for(index, &row);
            Rc::make_mut(&mut self.expanded).insert(index);
            Rc::make_mut(&mut self.payload_lines).insert(
                index,
                Rc::new(CodeLines::new(payload_view_text(&row.payload, view))),
            );
            Rc::make_mut(&mut self.payload_scrolls)
                .entry(index)
                .or_default();
            // The list remeasures just this item so the taller block fits.
            self.list.splice(index..index + 1, 1);
            cx.notify();
            return;
        }
        Rc::make_mut(&mut self.expanded).remove(&index);
        // Collapsing keeps the representation choice for the next expansion,
        // but the scroll handle and the lines no longer name anything on
        // screen, and a selection they held goes with them.
        Rc::make_mut(&mut self.payload_scrolls).remove(&index);
        Rc::make_mut(&mut self.payload_lines).remove(&index);
        if self
            .payload_selection
            .as_ref()
            .is_some_and(|selection| selection.index == index)
        {
            self.payload_selection = None;
        }
        self.list.splice(index..index + 1, 1);
        cx.notify();
    }

    /// Presents one expanded frame in another representation. Only that
    /// frame's lines are rebuilt; its selection and scroll position go back to
    /// the start, and every other frame keeps its own state.
    fn set_payload_view(&mut self, index: usize, view: PayloadView, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        if !self.expanded.contains(&index) || self.payload_view_for(index, &row) == view {
            return;
        }
        Rc::make_mut(&mut self.payload_views).insert(index, view);
        Rc::make_mut(&mut self.payload_lines).insert(
            index,
            Rc::new(CodeLines::new(payload_view_text(&row.payload, view))),
        );
        if self
            .payload_selection
            .as_ref()
            .is_some_and(|selection| selection.index == index)
        {
            self.payload_selection = None;
        }
        if let Some(scroll) = self.payload_scrolls.get(&index) {
            scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.), px(0.)));
        }
        // A representation can wrap differently, so the item is remeasured.
        self.list.splice(index..index + 1, 1);
        cx.notify();
    }

    /// Copies the frame's payload in its chosen representation, computed at
    /// click time so a collapsed row prebuilds nothing.
    fn copy_payload(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let view = self.payload_view_for(index, &row);
        cx.write_to_clipboard(ClipboardItem::new_string(payload_view_text(
            &row.payload,
            view,
        )));
    }

    pub(crate) fn clear_log(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.state.upgrade() {
            state.update(cx, |state, _| state.clear_ws_transcript());
        }
        self.expanded = Rc::new(HashSet::new());
        self.payload_selection = None;
        self.payload_scrolls = Rc::new(HashMap::new());
        self.payload_lines = Rc::new(HashMap::new());
        self.payload_views = Rc::new(HashMap::new());
        self.rows = WsRows::default();
        self.row_count = 0;
        self.list.reset(0);
        cx.notify();
    }

    /// Takes the transcript's current buffer and updates the list's item count
    /// when it changed. Rows are append-only within a session, so equal counts
    /// under the same generation mean the same rows.
    fn sync_rows(&mut self, rows: WsRows, generation: u64) {
        let count = rows.len();
        if self.synced && generation == self.generation && count == self.row_count {
            return;
        }
        if !self.synced || generation != self.generation {
            self.generation = generation;
            // A new handshake is a new table; it opens at its top instead of
            // wherever the previous session's headers were left.
            self.handshake_scroll.set_offset(point(px(0.), px(0.)));
            self.reset_view_state();
            // The presented handshake's rows are gone, so a card, a pending
            // save, or a confirmation that names one of them must not outlive
            // the session that produced it.
            self.capture = None;
            self.saved_capture = None;
            self.pending_saved_source = None;
            self.saved_generation = self.saved_generation.wrapping_add(1);
            self.section = WsSection::Frames;
            self.rows = rows;
            self.row_count = count;
            self.list.reset(count);
            self.synced = true;
            return;
        }
        let previous = self.row_count;
        self.rows = rows;
        self.row_count = count;
        if count > previous {
            self.list.splice(previous..previous, count - previous);
        } else {
            // The log was cleared; the set of expanded indices no longer
            // describes any row.
            self.reset_view_state();
            self.list.reset(count);
        }
    }

    /// Clears the view state keyed by row index: expansion, payload lines,
    /// payload scroll positions, and the payload selection.
    fn reset_view_state(&mut self) {
        self.expanded = Rc::new(HashSet::new());
        self.payload_selection = None;
        self.payload_scrolls = Rc::new(HashMap::new());
        self.payload_lines = Rc::new(HashMap::new());
        self.payload_views = Rc::new(HashMap::new());
    }

    /// Replaces the presented handshake only when the session changed or its
    /// first handshake arrived. Repaints reuse the shared snapshot.
    fn sync_handshake(&mut self, handshake: Option<Arc<WsHandshake>>, generation: u64) {
        if generation != self.handshake_generation {
            self.handshake_generation = generation;
            self.handshake = handshake;
        } else if self.handshake.is_none() && handshake.is_some() {
            self.handshake = handshake;
        }
    }

    /// Focuses the payload and starts a selection at `offset`. Replacing the
    /// earlier selection is what makes a new press a new selection.
    #[allow(clippy::too_many_arguments)]
    fn begin_payload_selection(
        &mut self,
        index: usize,
        lines: Rc<CodeLines>,
        offset: usize,
        click_count: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus);
        let text_len = lines.text().len();
        let offset = offset.min(text_len);
        // Shift extends from the anchor left in the same payload; a press in
        // another payload starts its own selection instead.
        let previous_anchor = self
            .payload_selection
            .as_ref()
            .filter(|selection| selection.index == index)
            .and_then(|selection| selection.anchor);
        if shift && let Some(anchor) = previous_anchor {
            let anchor = anchor.min(text_len);
            let range = anchor.min(offset)..anchor.max(offset);
            // A drag after the Shift continues by character from the anchor,
            // the same way it would have from the original press.
            let drag = Drag::new(Granularity::Char, lines.text(), anchor);
            self.payload_selection = Some(PayloadSelection {
                index,
                lines,
                selection: (!range.is_empty()).then_some(range),
                anchor: Some(anchor),
                drag: Some(drag),
            });
            cx.notify();
            return;
        }
        let drag = Drag::new(
            Granularity::for_click_count(click_count),
            lines.text(),
            offset,
        );
        let range = drag.anchor();
        self.payload_selection = Some(PayloadSelection {
            index,
            lines,
            selection: (!range.is_empty()).then_some(range),
            anchor: Some(offset),
            drag: Some(drag),
        });
        cx.notify();
    }

    /// Extends the selection to the byte under a pointer move.
    fn extend_payload_selection(
        &mut self,
        position: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = self.payload_selection.as_ref() else {
            return;
        };
        let Some(drag) = selection.drag.clone() else {
            return;
        };
        let index = selection.index;
        let lines = selection.lines.clone();
        let Some(scroll) = self.payload_scrolls.get(&index).cloned() else {
            return;
        };
        // A pointer outside the block scrolls it toward the pointer first, so
        // the bytes it passes over are the ones selected.
        let scrolled = scroll_drag_into_view(&scroll, position);
        let (bounds, offset) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (base.bounds(), base.offset())
        };
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return;
        }
        let gutter = lines.gutter_width(window);
        let at = offset_for_point(&lines, bounds, offset, position, gutter, window);
        let (range, _) = drag.extend(lines.text(), at);
        let selection = (!range.is_empty()).then_some(range);
        let changed = if let Some(state) = self.payload_selection.as_mut()
            && state.selection != selection
        {
            state.selection = selection;
            true
        } else {
            false
        };
        if changed || scrolled {
            cx.notify();
        }
    }

    /// Ends a drag. The selection stays, so it can be copied after release.
    fn end_payload_drag(&mut self) {
        if let Some(selection) = self.payload_selection.as_mut() {
            selection.drag = None;
        }
    }

    /// Selects the whole payload holding the selection, and focuses the pane
    /// so the copy chord acts on it.
    fn select_all_payload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.focus.clone();
        let Some(selection) = self.payload_selection.as_mut() else {
            return;
        };
        window.focus(&focus);
        let end = selection.lines.text().len();
        selection.selection = (end > 0).then_some(0..end);
        selection.anchor = Some(0);
        selection.drag = None;
        cx.notify();
    }

    /// Copies the selected bytes of the expanded payload. Line numbers are
    /// chrome and never enter the selection.
    fn copy_payload_selection(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = self.payload_selection.as_ref() else {
            return;
        };
        let Some(range) = selection.selection.clone() else {
            return;
        };
        let text = &selection.lines.text()[range];
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        }
    }
}

impl CaptureHost for WebSocketPanel {
    fn capture_card(&self) -> Option<&CaptureCard> {
        self.capture.as_ref()
    }

    fn capture_card_mut(&mut self) -> &mut Option<CaptureCard> {
        &mut self.capture
    }

    fn capture_catalog_state(&self) -> &CaptureCatalog {
        &self.capture_catalog
    }

    fn capture_catalog_state_mut(&mut self) -> &mut CaptureCatalog {
        &mut self.capture_catalog
    }

    fn capture_save_handler(&self) -> Option<&SaveVariableHandler> {
        self.on_save_variable.as_ref()
    }

    fn capture_save_handler_state(&mut self) -> &mut Option<SaveVariableHandler> {
        &mut self.on_save_variable
    }

    fn saved_capture_state(&self) -> Option<&SavedCapture> {
        self.saved_capture.as_ref()
    }

    fn saved_capture_state_mut(&mut self) -> &mut Option<SavedCapture> {
        &mut self.saved_capture
    }

    fn pending_saved_source(&self) -> Option<SavedSource> {
        self.pending_saved_source
    }

    fn set_pending_saved_source(&mut self, source: Option<SavedSource>) {
        self.pending_saved_source = source;
    }

    fn saved_timer_generation(&self) -> u64 {
        self.saved_generation
    }

    fn bump_saved_timer_generation(&mut self) -> u64 {
        self.saved_generation = self.saved_generation.wrapping_add(1);
        self.saved_generation
    }

    fn capture_accent(&self, cx: &gpui::App) -> Rgba {
        let Some(state) = self.state.upgrade() else {
            return theme::protocol_accent(RequestProtocol::WebSocket, HttpMethod::Get);
        };
        let state = state.read(cx);
        theme::protocol_accent(state.draft_protocol(), state.draft_method())
    }

    fn capture_will_open(&mut self) {}

    fn capture_return_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn saved_source_for(&self, source: &CaptureSource) -> SavedSource {
        match source {
            // The handshake table's row index is its identity, exactly like a
            // response header row's.
            CaptureSource::Header { index, .. } => SavedSource::Header(*index),
            // The pane has no tree and no body selection; the fallback keeps
            // the mapping total.
            _ => SavedSource::Selection,
        }
    }
}

impl Render for WebSocketPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(state) = self.state.upgrade() else {
            return div().into_any_element();
        };
        let app = state.read(cx);
        let phase = app.ws_phase();
        let generation = app.ws_generation();
        let accent = theme::protocol_accent(app.draft_protocol(), app.draft_method());
        let truncated = app.ws_truncated();
        let counts = app.ws_counts();
        // The Will send preview is derived from the draft, which lives in the
        // tab; the pane never keeps a second copy of what is on the wire.
        let draft = app.ws_composer().to_owned();

        // A new attempt clears the transcript, so an expansion index from the
        // previous attempt no longer names the row the user opened. It also
        // reopens on the messages: the traffic is what a session is watched
        // for, and the handshake it began with is the exception.
        self.sync_rows(app.ws_rows(), generation);
        self.sync_handshake(app.ws_handshake(), generation);

        let panel = cx.entity();
        let roles = theme::accent_roles(accent);
        // A handshake header can be saved as a variable, so the shared card
        // and its confirmation paint here as they do in the response pane.
        let capture_card = self.render_capture_card(roles, panel.clone());
        let capture_saved = self.render_capture_saved(roles);
        let body: AnyElement = match phase {
            WsPhase::Disconnected => empty_session(
                state.clone(),
                accent,
                i18n::t(Key::WsNoSession),
                i18n::t(Key::WsNoSessionHint),
                i18n::t(Key::ActionConnect),
            ),
            WsPhase::Connecting => empty_session(
                state.clone(),
                accent,
                i18n::t(Key::WsConnecting),
                i18n::t(Key::WsConnectingHint),
                i18n::t(Key::CommonCancel),
            ),
            WsPhase::Failed { message } => failed_session(state.clone(), accent, message.clone()),
            WsPhase::Connected | WsPhase::Closed { .. } => {
                let closed = matches!(phase, WsPhase::Closed { .. });
                let rows_empty = self.rows.is_empty();
                let content: AnyElement = match self.section {
                    WsSection::Frames => {
                        let mut frames = div()
                            .debug_selector(|| "ws-frames-section".to_owned())
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .gap(space::S8);
                        if let WsPhase::Closed { end } = phase {
                            frames = frames.child(closed_summary(end, theme::accent_roles(accent)));
                        }
                        let rows = self.rows.clone();
                        frames
                            .child(self.frame_log(rows, truncated, panel.clone()))
                            .child(self.composer_row(accent, panel.clone(), closed, &draft, window))
                            .into_any_element()
                    }
                    WsSection::Headers => match &self.handshake {
                        Some(handshake) => self.handshake_headers(handshake, panel.clone(), accent),
                        // A session that never completed its handshake has no
                        // header answer to show.
                        None => ui::empty_state("ws-headers-empty", ui::EmptyStateScale::Table)
                            .title(i18n::t(Key::ResponseHeadersEmpty))
                            .into_any_element(),
                    },
                    WsSection::Cookies => match &self.handshake {
                        Some(handshake) => {
                            self.handshake_cookies(&handshake.cookies, theme::accent_roles(accent))
                        }
                        None => ui::empty_state("ws-cookies-empty", ui::EmptyStateScale::Table)
                            .title(i18n::t(Key::ResponseCookiesEmpty))
                            .into_any_element(),
                    },
                };
                div()
                    .debug_selector(|| "websocket-session".to_owned())
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap(space::S8)
                    .child(self.section_strip(rows_empty, panel.clone(), accent))
                    .child(content)
                    .into_any_element()
            }
        };

        // The payload's selection chords are handled here, on the pane the
        // focused payload lives in, so they never fire from anywhere else.
        let copy_panel = panel.clone();
        let select_panel = panel;
        div()
            .debug_selector(|| "websocket-panel".to_owned())
            .on_action(move |_: &CopyPayloadSelection, _window, cx| {
                copy_panel.update(cx, |panel, cx| panel.copy_payload_selection(cx));
            })
            .on_action(move |_: &SelectAllPayload, window, cx| {
                select_panel.update(cx, |panel, cx| panel.select_all_payload(window, cx));
            })
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(space::S8)
                    .px(layout::PANE_PADDING)
                    .py(space::S8)
                    .bg(theme::surface::surface())
                    .rounded(radius::PANEL)
                    .child(pane_header(phase, accent, counts))
                    .child(body)
                    .children(capture_card)
                    .children(capture_saved),
            )
            .into_any_element()
    }
}

impl WebSocketPanel {
    /// The section tabs. They name the three parts of a session in the order
    /// the response pane names its own, and put the acting control of the
    /// selected section at the strip's trailing edge, where the response
    /// pane puts its view controls.
    fn section_strip(&self, rows_empty: bool, panel: Entity<Self>, accent: Rgba) -> AnyElement {
        let roles = theme::accent_roles(accent);
        let frames_panel = panel.clone();
        let headers_panel = panel.clone();
        let cookies_panel = panel.clone();
        let mut strip = div()
            .debug_selector(|| "ws-section-tabs".to_owned())
            .flex()
            .items_center()
            .gap(space::S4)
            .flex_none()
            .border_b(px(1.))
            .border_color(roles.border_subtle())
            .child(
                ui::tab(
                    i18n::t(Key::WsMessages),
                    self.section == WsSection::Frames,
                    accent,
                )
                .id("ws-tab-frames")
                .debug_selector(|| "ws-tab-frames".to_owned())
                .on_click(move |_, _, cx| {
                    frames_panel.update(cx, |panel, cx| {
                        panel.set_section(WsSection::Frames, cx);
                    });
                }),
            )
            .child(
                ui::tab(
                    i18n::t(Key::TabResponseHeaders),
                    self.section == WsSection::Headers,
                    accent,
                )
                .id("ws-tab-headers")
                .debug_selector(|| "ws-tab-headers".to_owned())
                .on_click(move |_, _, cx| {
                    headers_panel.update(cx, |panel, cx| {
                        panel.set_section(WsSection::Headers, cx);
                    });
                }),
            )
            .child(
                ui::tab(
                    i18n::t(Key::CookiesTitle),
                    self.section == WsSection::Cookies,
                    accent,
                )
                .id("ws-tab-cookies")
                .debug_selector(|| "ws-tab-cookies".to_owned())
                .on_click(move |_, _, cx| {
                    cookies_panel.update(cx, |panel, cx| {
                        panel.set_section(WsSection::Cookies, cx);
                    });
                }),
            )
            .child(div().flex_1());
        // Clearing an empty log is a no-op, so the action appears only once
        // there is something to clear, and only on the section it acts on.
        if self.section == WsSection::Frames && !rows_empty {
            let clear_panel = panel;
            strip = strip.child(
                ui::ghost_button_with("ws-clear-log", i18n::t(Key::WsClearLog), roles)
                    .debug_selector(|| "ws-clear-log".to_owned())
                    .text_role(type_role::MICRO)
                    .on_click(move |_, _, cx| {
                        clear_panel.update(cx, |panel, cx| panel.clear_log(cx));
                    }),
            );
        }
        strip.into_any_element()
    }

    fn frame_log(&mut self, rows: WsRows, truncated: bool, panel: Entity<Self>) -> AnyElement {
        let frame_list: AnyElement = if rows.is_empty() {
            div()
                .text_role(type_role::META)
                .text_color(theme::text::tertiary())
                .p(space::S8)
                .child(i18n::t(Key::WsFramesEmpty))
                .into_any_element()
        } else {
            // Expansion state and the already built line sets are shared
            // handles; the item closure clones those handles, not the maps or
            // the transcript.
            let expanded = self.expanded.clone();
            let lines = self.payload_lines.clone();
            let views = self.payload_views.clone();
            let scrolls = self.payload_scrolls.clone();
            let selection = self.payload_selection.as_ref().map(|selection| {
                (
                    selection.index,
                    selection.selection.clone(),
                    selection.anchor,
                )
            });
            let focus = self.focus.clone();
            let built = self.rows_built.clone();
            let render_rows = rows.clone();
            let render_panel = panel.clone();

            let list_state = self.list.clone();
            let scrolled = div()
                .id("ws-frame-scroll")
                .debug_selector(|| "ws-frame-scroll".to_owned())
                .size_full()
                .overflow_hidden()
                .rounded(radius::ROW)
                .bg(theme::surface::input())
                .child(
                    list(self.list.clone(), move |index, _window, _cx| {
                        built.set(built.get() + 1);
                        let selection = selection
                            .as_ref()
                            .filter(|(at, _, _)| *at == index)
                            .map(|(_, range, anchor)| (range.clone(), *anchor));
                        WebSocketPanel::frame_row(
                            index,
                            render_rows.clone(),
                            expanded.contains(&index),
                            lines.get(&index).cloned(),
                            views.get(&index).copied(),
                            scrolls.get(&index).cloned(),
                            selection,
                            focus.clone(),
                            render_panel.clone(),
                        )
                    })
                    .w_full()
                    .h_full(),
                );
            scroll_frame(
                panel.clone(),
                "ws-frame-scrollbar",
                ScrollSource::List(list_state),
                Scrollbars::VERTICAL,
                scrolled,
            )
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        let mut log = div().flex().flex_col().flex_1().min_h_0().gap(space::S4);
        if truncated {
            log = log.child(
                div()
                    .debug_selector(|| "ws-truncated".to_owned())
                    .flex_none()
                    .p(space::S6)
                    .rounded(radius::ROW)
                    .bg(theme::status::danger_subtle())
                    .text_role(type_role::MICRO)
                    .text_color(theme::status::danger())
                    .child(i18n::t(Key::WsTruncated)),
            );
        }
        log.child(frame_list).into_any_element()
    }

    /// One frame row. The list asks only for rows in or near the viewport, so
    /// this builds the head from the text prepared at append time and reuses
    /// the cached lines of an expanded row.
    #[allow(clippy::too_many_arguments)]
    fn frame_row(
        index: usize,
        rows: WsRows,
        expanded: bool,
        lines: Option<Rc<CodeLines>>,
        view_choice: Option<PayloadView>,
        scroll: Option<UniformListScrollHandle>,
        selection: Option<(Option<Range<usize>>, Option<usize>)>,
        focus: FocusHandle,
        panel: Entity<Self>,
    ) -> AnyElement {
        // The buffer is append-only, so a visible index is present; a vanished
        // row (a cleared buffer mid-layout) paints nothing rather than panic.
        let Some(row) = rows.get(index) else {
            return div().into_any_element();
        };
        let roles = theme::accent_roles(theme::protocol_accent(
            RequestProtocol::WebSocket,
            HttpMethod::Get,
        ));
        // An expanded row always has its lines and scroll handle; falling back
        // to the collapsed look is safer than panicking in a layout pass.
        let expanded = expanded && lines.is_some() && scroll.is_some();
        // The views this frame offers, in strip order. The first is its default
        // presentation, so today's text-or-hex look is unchanged.
        let available = payload_view_available(&row.payload, row.binary);
        let view = view_choice
            .filter(|view| available.contains(view))
            .unwrap_or(available[0]);
        let (direction, color) = match row.direction {
            WsDirection::Incoming => (
                i18n::t(Key::WsDirectionIncoming),
                theme::protocol_accent(RequestProtocol::WebSocket, HttpMethod::Get),
            ),
            WsDirection::Outgoing => (i18n::t(Key::WsDirectionOutgoing), theme::text::secondary()),
        };
        let glyph = match row.direction {
            WsDirection::Incoming => "↓",
            WsDirection::Outgoing => "↑",
        };
        let preview: SharedString = if row.preview.is_empty() {
            SharedString::new_static(i18n::t(Key::WsEmptyPayload))
        } else {
            // The row's preview was prepared once; the element shares it
            // instead of copying the text.
            SharedString::new(row.preview.clone())
        };
        let copy_panel = panel.clone();
        let toggle_panel = panel.clone();

        let head = div()
            .id(SharedString::from(format!("ws-frame-{index}")))
            .debug_selector(move || format!("ws-frame-{index}"))
            .flex()
            .items_center()
            .gap(space::S8)
            .px(space::S6)
            .min_h(layout::ROW)
            .rounded(radius::ROW)
            .cursor_pointer()
            .hover(move |style| style.bg(roles.hover_wash()))
            .on_click(move |_, _, cx| {
                toggle_panel.update(cx, |panel, cx| panel.toggle_row(index, cx));
            })
            .child(
                div()
                    .flex_none()
                    .w(px(12.))
                    .text_role(type_role::META)
                    .text_color(color)
                    .child(glyph),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(56.))
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(direction),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(72.))
                    .text_role(type_role::CODE_COMPACT)
                    .text_color(theme::text::tertiary())
                    .text_ellipsis()
                    .child(format_at(row.at_ms)),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(64.))
                    .text_role_numeric(type_role::CODE_COMPACT)
                    .text_color(theme::text::tertiary())
                    .text_ellipsis()
                    .child(format_bytes(row.size)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_role(type_role::CODE_COMPACT)
                    .text_color(roles.ink_primary())
                    .text_ellipsis()
                    .child(preview),
            )
            .child(
                ui::ghost_button_with(
                    SharedString::from(format!("ws-copy-{index}")),
                    i18n::t(Key::WsCopyPayload),
                    roles,
                )
                .debug_selector(move || format!("ws-copy-{index}"))
                .text_role(type_role::MICRO)
                // Copying is not expanding: the press belongs to this control,
                // not to the row that holds it.
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    copy_panel.update(cx, |panel, cx| panel.copy_payload(index, cx));
                }),
            )
            // The row opens a payload block, so it states that with a caret
            // instead of leaving the affordance to the pointer cursor alone.
            .child(
                div()
                    .flex_none()
                    .w(px(12.))
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(if expanded { "▾" } else { "▸" }),
            );

        let mut body = div().flex().flex_col().child(head);
        if expanded {
            let accent = theme::protocol_accent(RequestProtocol::WebSocket, HttpMethod::Get);
            let lines = lines.expect("an expanded row has lines");
            let scroll = scroll.expect("an expanded row has a scroll handle");
            let paint = selection
                .as_ref()
                .and_then(|(range, _)| range.clone())
                .map(|range| (range, roles.selection_wash()));
            // A press without a drag paints no wash; the caret shows where a
            // later Shift-click will extend from.
            let caret = selection.as_ref().and_then(|(range, anchor)| {
                if range.is_none() {
                    anchor.map(|anchor| (anchor, accent))
                } else {
                    None
                }
            });

            let press_panel = panel.clone();
            let move_panel = panel.clone();
            let up_panel = panel.clone();
            let press_lines = lines.clone();
            let interaction = CodeInteraction {
                focus,
                selection: paint,
                caret,
                on_press: Rc::new(move |offset, click_count, shift, window, cx| {
                    let lines = press_lines.clone();
                    press_panel.update(cx, |panel, cx| {
                        panel.begin_payload_selection(
                            index,
                            lines,
                            offset,
                            click_count,
                            shift,
                            window,
                            cx,
                        );
                    });
                }),
                on_move: Rc::new(move |event: &MouseMoveEvent, window, cx| {
                    move_panel.update(cx, |panel, cx| {
                        panel.extend_payload_selection(event.position, window, cx);
                    });
                }),
                on_up: Rc::new(move |_: &MouseUpEvent, cx| {
                    up_panel.update(cx, |panel, _| panel.end_payload_drag());
                }),
                on_right_press: None,
            };

            // One segment per representation this frame offers. The strip is
            // fixed while the code below it scrolls.
            let mut strip = ui::segmented_control(false, accent)
                .debug_selector(move || format!("ws-payload-view-strip-{index}"));
            for &available_view in available {
                let switch_panel = panel.clone();
                let id = format!(
                    "ws-payload-view-{}-{index}",
                    payload_view_slug(available_view)
                );
                let selector = id.clone();
                strip = strip.child(
                    ui::segment_with(
                        SharedString::from(id),
                        payload_view_label(available_view),
                        available_view == view,
                        roles,
                    )
                    .debug_selector(move || selector.clone())
                    .on_click(move |_, _, cx| {
                        switch_panel.update(cx, |panel, cx| {
                            panel.set_payload_view(index, available_view, cx)
                        });
                    }),
                );
            }

            // The block is only as tall as its strip and rows, up to the cap:
            // a short frame keeps the roomy look, and a long one scrolls here.
            let row_height = resolve_type_role(type_role::CODE).line_height();
            let height = (PAYLOAD_VIEW_STRIP_HEIGHT
                + row_height * lines.row_count() as f32
                + space::S4
                + space::S4)
                .min(PAYLOAD_MAX_HEIGHT);

            body = body.child(
                div()
                    .id(SharedString::from(format!("ws-frame-payload-{index}")))
                    .debug_selector(move || format!("ws-frame-payload-{index}"))
                    .flex()
                    .flex_col()
                    .flex_none()
                    .h(height)
                    .mx(space::S6)
                    .mb(space::S4)
                    .rounded(radius::ROW)
                    .overflow_hidden()
                    // The opened block hangs from its row: a WebSocket-colored
                    // edge ties it to the session's accent.
                    .border_l(px(2.))
                    .border_color(accent)
                    .bg(theme::surface::surface())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_none()
                            .px(space::S6)
                            .py(space::S4)
                            .border_b_1()
                            .border_color(roles.border_subtle())
                            .child(strip),
                    )
                    .child(
                        // The code area is its own scrolling region: a long
                        // payload scrolls in place instead of stretching the
                        // log, and a wide one scrolls sideways. Both bars sit
                        // on the block's trailing and bottom edges.
                        div().flex().flex_col().flex_1().min_h_0().child(
                            scroll_frame(
                                panel.clone(),
                                "ws-payload-scrollbar",
                                ScrollSource::Uniform(scroll.clone()),
                                Scrollbars::BOTH,
                                code_view_with(
                                    PAYLOAD_CHROME,
                                    "ws-payload-lines",
                                    lines,
                                    None,
                                    None,
                                    false,
                                    scroll,
                                    None,
                                    roles.ink_primary(),
                                    Some(interaction),
                                ),
                            )
                            .flex()
                            .flex_col()
                            .size_full(),
                        ),
                    ),
            );
            if row.truncated {
                body = body.child(
                    div()
                        .debug_selector(move || format!("ws-payload-truncated-{index}"))
                        .mx(space::S6)
                        .mb(space::S4)
                        .px(space::S12)
                        .text_role(type_role::MICRO)
                        .text_color(theme::status::warning())
                        .child(i18n::t(Key::WsPayloadNotRetained)),
                );
            }
        }
        body.into_any_element()
    }

    fn composer_row(
        &mut self,
        accent: gpui::Rgba,
        panel: Entity<Self>,
        closed: bool,
        draft: &str,
        window: &Window,
    ) -> AnyElement {
        let roles = theme::accent_roles(accent);
        let text_mode = panel.clone();
        let base64_mode = panel.clone();
        let shortcut_panel = panel.clone();
        let modes = ui::segmented_control(false, accent)
            .debug_selector(|| "ws-composer-mode".to_owned())
            .child(
                ui::segment_with(
                    "ws-mode-text",
                    i18n::t(Key::BodyText),
                    self.mode == ComposerMode::Text,
                    roles,
                )
                .debug_selector(|| "ws-mode-text".to_owned())
                .tooltip(|_, cx| {
                    cx.new(|_| ui::TextTooltip::new(i18n::t(Key::WsModeSwitchText)))
                        .into()
                })
                .on_click(move |_, window, cx| {
                    text_mode.update(cx, |panel, cx| {
                        panel.switch_mode(ComposerMode::Text, window, cx);
                    });
                }),
            )
            .child(
                ui::segment_with(
                    "ws-mode-base64",
                    "Base64",
                    self.mode == ComposerMode::Base64,
                    roles,
                )
                .debug_selector(|| "ws-mode-base64".to_owned())
                .tooltip(|_, cx| {
                    cx.new(|_| ui::TextTooltip::new(i18n::t(Key::WsModeSwitchBase64)))
                        .into()
                })
                .on_click(move |_, window, cx| {
                    base64_mode.update(cx, |panel, cx| {
                        panel.switch_mode(ComposerMode::Base64, window, cx);
                    });
                }),
            );

        let wire = WireFrame::derive(draft, self.mode);
        let preview = self.wire_preview(accent, panel.clone(), draft, &wire, window);

        let send: AnyElement = if closed {
            ui::secondary_button_with("ws-send-message", i18n::t(Key::WsSendMessage), roles)
                .debug_selector(|| "ws-send-message".to_owned())
                .text_color(theme::text::tertiary())
                .into_any_element()
        } else if !wire.sendable() {
            // No frame can form, so Send is unavailable before the click
            // rather than failing after it.
            ui::secondary_button_with("ws-send-message", i18n::t(Key::WsSendMessage), roles)
                .debug_selector(|| "ws-send-message".to_owned())
                .text_color(theme::text::tertiary())
                .tooltip(|_, cx| {
                    cx.new(|_| ui::TextTooltip::new(i18n::t(Key::WsWireCannotSend)))
                        .into()
                })
                .into_any_element()
        } else {
            let send_panel = panel.clone();
            ui::accent_button("ws-send-message", i18n::t(Key::WsSendMessage), accent)
                .debug_selector(|| "ws-send-message".to_owned())
                .on_click(move |_, _, cx| {
                    send_panel.update(cx, |panel, cx| panel.send(cx));
                })
                .into_any_element()
        };

        // The field takes the whole width and its own row, like a chat input:
        // a long message reads across the pane instead of around two controls,
        // and the controls that act on it sit under it, where they do not
        // shrink it. The hairline marks where the conversation stops and the
        // next message begins. One status line under the field is always
        // present at a fixed height and carries either the field's problem or
        // the closed-session notice, so neither state moves the preview or the
        // controls. The field's problem comes first, then the frame that
        // results, then the actions.
        let status_height = resolve_type_role(type_role::MICRO).line_height();
        let mut status = div()
            .debug_selector(|| "ws-composer-status".to_owned())
            .flex()
            .items_center()
            .h(status_height);
        if let Some(error) = self.error.clone() {
            let tooltip = error.clone();
            status = status.child(
                div()
                    .id("ws-composer-error")
                    .debug_selector(|| "ws-composer-error".to_owned())
                    .min_w(px(0.))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .tooltip(move |_, cx| cx.new(|_| ui::TextTooltip::new(tooltip.clone())).into())
                    .text_role(type_role::MICRO)
                    .text_color(theme::status::danger())
                    .child(error),
            );
        } else if closed {
            status = status.child(
                div()
                    .debug_selector(|| "ws-composer-hint".to_owned())
                    .min_w(px(0.))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::WsComposerSendsWhenConnected)),
            );
        }
        let footer = div()
            .debug_selector(|| "ws-composer".to_owned())
            // The chord is live while the composer holds focus, which is where
            // the caret has to be for the message to be worth sending.
            .key_context("WsComposer")
            .on_action(move |_: &SendWsMessage, _, cx| {
                shortcut_panel.update(cx, |panel, cx| panel.send(cx));
            })
            .flex()
            .flex_col()
            .gap(space::S6)
            .flex_none()
            .border_t(px(1.))
            .border_color(roles.border_subtle())
            .pt(space::S8)
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .h(COMPOSER_FIELD_HEIGHT)
                    .flex()
                    .child(self.composer.clone()),
            )
            .child(status)
            .child(preview)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S8)
                    .child(modes)
                    .child(div().flex_1())
                    // The chord rides next to the button it stands for, so
                    // the shortcut is discoverable without a menu.
                    .child(
                        div()
                            .debug_selector(|| "ws-composer-shortcut".to_owned())
                            .text_role(type_role::MICRO)
                            .text_color(theme::text::tertiary())
                            .child(super::shortcuts::WS_SEND.keys),
                    )
                    .child(send),
            );
        footer.into_any_element()
    }

    /// The frame the composer would send, as one always-present row and —
    /// when expanded — a read-only block presenting its exact bytes. The
    /// preview never writes the draft, the mode, or the send path.
    fn wire_preview(
        &mut self,
        accent: gpui::Rgba,
        panel: Entity<Self>,
        draft: &str,
        wire: &WireFrame,
        window: &Window,
    ) -> AnyElement {
        let roles = theme::accent_roles(accent);
        let invalid = !wire.sendable();
        let empty = matches!(wire, WireFrame::Empty { .. });
        let binary = wire.binary();
        let expandable = !invalid && !empty;

        let (kicker, kicker_color) = if invalid {
            (i18n::t(Key::WsWireCannotSend), theme::status::danger())
        } else {
            (i18n::t(Key::WsWirePreview), theme::text::secondary())
        };
        let chip = if invalid {
            i18n::t(Key::WsWireInvalidBase64)
        } else if binary {
            i18n::t(Key::WsWireFrameBinary)
        } else {
            i18n::t(Key::WsWireFrameText)
        };
        let excerpt: SharedString = match wire {
            WireFrame::Invalid => i18n::t(Key::WsWireInvalidDetail).into(),
            WireFrame::Empty { .. } => i18n::t(Key::WsWireEmptyField).into(),
            WireFrame::Payload { bytes, .. } => payload_excerpt(bytes).into(),
        };
        let excerpt_color = if invalid {
            theme::status::danger()
        } else if empty {
            theme::text::tertiary()
        } else {
            theme::text::primary()
        };
        let size = wire
            .size()
            .map(|bytes| SharedString::from(format_bytes(bytes)))
            .unwrap_or_default();

        // The expanded block is placed from this rectangle. The canvas records
        // it while the head paints; the block itself floats, so it never takes
        // part in the footer's layout or moves the row it describes.
        let head_bounds = self.wire_head_bounds.clone();
        let measure_panel = panel.clone();
        let measure = canvas(
            move |bounds, _, cx| {
                if head_bounds.get() != Some(bounds) {
                    head_bounds.set(Some(bounds));
                    // The first paint after a resize or section switch still
                    // used the old rectangle; repaint once with the current
                    // one so the floating block follows immediately.
                    measure_panel.update(cx, |_, cx| cx.notify());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let head = div()
            .debug_selector(|| "ws-wire-toggle".to_owned())
            .relative()
            .flex()
            .w_full()
            .h(px(WIRE_HEAD_HEIGHT))
            .items_center()
            .gap(space::S8)
            .px(space::S8)
            .rounded(radius::ROW)
            .child(measure)
            .child(
                div()
                    .flex_none()
                    .text_role(type_role::MICRO)
                    .text_color(kicker_color)
                    .child(kicker),
            )
            .child(
                div()
                    .flex_none()
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if invalid {
                        theme::status::danger()
                    } else {
                        theme::border::subtle()
                    })
                    .bg(if invalid {
                        theme::interaction::transparent()
                    } else {
                        roles.rest_wash()
                    })
                    .text_role(type_role::MICRO)
                    .text_color(if invalid {
                        theme::status::danger()
                    } else {
                        theme::text::secondary()
                    })
                    .child(chip),
            )
            .child(
                div()
                    .flex_none()
                    .text_role_numeric(type_role::CODE_COMPACT)
                    .text_color(theme::text::secondary())
                    .child(size),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_role(type_role::CODE_COMPACT)
                    .text_color(excerpt_color)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(excerpt),
            );
        let head: AnyElement = if expandable {
            let toggle_panel = panel.clone();
            head.id("ws-wire-toggle")
                .cursor_pointer()
                .hover(move |style| style.bg(roles.hover_wash()))
                .on_click(move |_, _, cx| {
                    toggle_panel.update(cx, |panel, cx| panel.toggle_wire(cx));
                })
                .child(
                    div()
                        .flex_none()
                        .w(px(12.))
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .child(if self.wire_expanded { "▾" } else { "▸" }),
                )
                .into_any_element()
        } else {
            head.into_any_element()
        };

        let mut preview = div()
            .debug_selector(|| "ws-wire-preview".to_owned())
            .flex()
            .flex_col()
            .flex_none()
            .rounded(radius::ROW)
            .border_1()
            .border_color(if invalid {
                theme::status::danger()
            } else {
                theme::border::subtle()
            })
            .bg(theme::surface::input())
            .overflow_hidden()
            .child(head);

        if let Some(block) = self.wire_expanded_block(accent, panel.clone(), draft, wire, window) {
            preview = preview.child(block);
        }

        preview.into_any_element()
    }

    /// The expanded byte block, floating above the preview's head. Text,
    /// Base64, and Hex all scroll inside the same rectangle, so switching
    /// representations neither resizes the block nor moves the composer; the
    /// frame log underneath keeps its rows.
    fn wire_expanded_block(
        &mut self,
        accent: gpui::Rgba,
        panel: Entity<Self>,
        draft: &str,
        wire: &WireFrame,
        window: &Window,
    ) -> Option<AnyElement> {
        if !self.wire_expanded {
            return None;
        }
        let WireFrame::Payload { bytes, .. } = wire else {
            return None;
        };
        let anchor = self.wire_head_bounds.get()?;

        let roles = theme::accent_roles(accent);
        let binary = wire.binary();
        let view = self.wire_view_for(binary);
        let lines = self.wire_lines_for(draft, binary, bytes);
        let mut strip =
            ui::segmented_control(false, accent).debug_selector(|| "ws-wire-view".to_owned());
        for (payload_view, id, label) in [
            (
                PayloadView::Text,
                "ws-wire-view-text",
                i18n::t(Key::BodyText),
            ),
            (PayloadView::Base64, "ws-wire-view-base64", "Base64"),
            (
                PayloadView::Hex,
                "ws-wire-view-hex",
                i18n::t(Key::WsPayloadViewHex),
            ),
        ] {
            let view_panel = panel.clone();
            strip = strip.child(
                ui::segment_with(id, label, view == payload_view, roles)
                    .debug_selector(move || id.to_owned())
                    .on_click(move |_, _, cx| {
                        view_panel.update(cx, |panel, cx| panel.set_wire_view(payload_view, cx));
                    }),
            );
        }

        let scroll = self.wire_scroll.clone();
        let code = scroll_frame(
            panel.clone(),
            "ws-wire-scrollbar",
            ScrollSource::Uniform(scroll.clone()),
            Scrollbars::BOTH,
            code_view_with(
                WIRE_PREVIEW_CHROME,
                "ws-wire-lines",
                lines,
                None,
                None,
                false,
                scroll,
                None,
                roles.ink_primary(),
                None,
            ),
        )
        // The scrolling child should fill the frame, and the frame must be
        // its own flex container: as a plain block the code body takes its
        // height from its children, and the flex-sized list inside it
        // resolves to nothing, leaving the block empty. This matches the
        // received payload's block.
        .flex()
        .flex_col()
        .size_full();

        // The block floats above the head with a fixed height. Text, Base64,
        // and Hex all scroll inside the same rectangle, so a representation
        // switch neither resizes the block nor moves the composer; the frame
        // log underneath keeps its rows.
        let block_height = PAYLOAD_VIEW_STRIP_HEIGHT + WIRE_PREVIEW_MAX_HEIGHT + px(2.);
        let block = div()
            .debug_selector(|| "ws-wire-block".to_owned())
            // The block covers the transcript, so it takes the pointer
            // instead of letting a frame row underneath act.
            .occlude()
            .flex()
            .flex_col()
            .w(anchor.size.width)
            .h(block_height)
            .rounded(radius::OVERLAY)
            .bg(theme::surface::overlay())
            .border_1()
            .border_color(theme::border::subtle())
            .shadow(vec![gpui::BoxShadow {
                color: theme::surface::floating_shadow().into(),
                offset: point(px(0.), px(6.)),
                blur_radius: px(16.),
                spread_radius: px(0.),
            }])
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S8)
                    .h(PAYLOAD_VIEW_STRIP_HEIGHT)
                    .px(space::S8)
                    .border_b(px(1.))
                    .border_color(theme::border::subtle())
                    .child(strip)
                    .child(
                        div()
                            .min_w(px(0.))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_role(type_role::MICRO)
                            .text_color(theme::text::tertiary())
                            .child(i18n::t(Key::WsWireThisIsFrame)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(code),
            );
        let top = (anchor.top() - block_height - space::S4)
            .max(space::S8)
            .min(window.viewport_size().height - block_height - space::S8);
        Some(context_menu::overlay(
            point(anchor.left(), top),
            block.into_any_element(),
        ))
    }
}

/// The label on a payload view's segment. Text reuses the body's label and
/// Base64 stays the protocol token; Hex and Decoded are localized.
fn payload_view_label(view: PayloadView) -> &'static str {
    match view {
        PayloadView::Text => i18n::t(Key::BodyText),
        PayloadView::Base64 => "Base64",
        PayloadView::Hex => i18n::t(Key::WsPayloadViewHex),
        PayloadView::Decoded => i18n::t(Key::WsPayloadViewDecoded),
    }
}

/// The selector-safe name of a payload view.
fn payload_view_slug(view: PayloadView) -> &'static str {
    match view {
        PayloadView::Text => "text",
        PayloadView::Base64 => "base64",
        PayloadView::Hex => "hex",
        PayloadView::Decoded => "decoded",
    }
}

/// The pane's first row: the region label, the session state, and the totals.
fn pane_header(phase: &WsPhase, accent: gpui::Rgba, counts: WsCounts) -> AnyElement {
    let roles = theme::accent_roles(accent);
    let (label, color) = match phase {
        WsPhase::Disconnected => (i18n::t(Key::WsNoSession), theme::text::tertiary()),
        WsPhase::Connecting => (i18n::t(Key::WsConnecting), theme::text::secondary()),
        WsPhase::Connected => (i18n::t(Key::WsConnected), accent),
        WsPhase::Closed { .. } => (i18n::t(Key::WsClosed), theme::text::secondary()),
        WsPhase::Failed { .. } => (i18n::t(Key::WsFailed), theme::status::danger()),
    };
    let sent = counts.frames_sent;
    let received = counts.frames_received;
    let size = format_bytes((counts.bytes_sent + counts.bytes_received) as usize);
    let args: [&dyn Display; 3] = [&sent, &received, &size];
    let totals = i18n::msg(MessageKey::WsFrameTotals, &args);
    div()
        .debug_selector(|| "websocket-header".to_owned())
        .flex()
        .items_center()
        .gap(space::S8)
        .flex_none()
        .h(layout::PANEL_HEADER)
        .border_b_1()
        .border_color(roles.border_subtle())
        .child(
            div()
                .text_role(type_role::SECTION)
                .text_color(theme::text::secondary())
                .child(i18n::t(Key::WsSectionLabel)),
        )
        .child(
            div()
                .text_role(type_role::META)
                .text_color(color)
                .child(label),
        )
        .child(div().flex_1())
        .child(
            div()
                .text_role(type_role::MICRO)
                .text_color(theme::text::tertiary())
                .child(totals),
        )
        .into_any_element()
}

/// The disconnected and connecting presentations. The action either opens a
/// session or cancels a pending handshake, matching the command bar.
fn empty_session(
    state: Entity<AppState>,
    accent: gpui::Rgba,
    title: &'static str,
    detail: &'static str,
    action: &'static str,
) -> AnyElement {
    ui::empty_state("ws-session-state", ui::EmptyStateScale::Pane)
        .centered()
        .title(title)
        .detail(detail)
        .action(
            ui::accent_button("ws-session-action", action, accent).on_click(move |_, _, cx| {
                state.update(cx, |state, cx| state.toggle_send(cx));
            }),
        )
        .into_any_element()
}

fn failed_session(state: Entity<AppState>, accent: gpui::Rgba, message: String) -> AnyElement {
    ui::empty_state("ws-session-failed", ui::EmptyStateScale::Pane)
        .centered()
        .title(i18n::t(Key::WsFailed))
        .detail(message)
        .block(
            div()
                .text_role(type_role::META)
                .text_color(theme::text::tertiary())
                .child(i18n::t(Key::WsFailedHint)),
        )
        .action(
            ui::accent_button("ws-session-retry", i18n::t(Key::ActionConnect), accent).on_click(
                move |_, _, cx| {
                    state.update(cx, |state, cx| state.toggle_send(cx));
                },
            ),
        )
        .into_any_element()
}

/// Why a closed session ended: the side that closed, the close code, and the
/// server's reason when it named one.
fn closed_summary(end: &WsEnd, roles: theme::AccentRoles) -> AnyElement {
    let mut summary = div()
        .debug_selector(|| "ws-closed-summary".to_owned())
        .flex()
        .items_center()
        .gap(space::S8)
        .flex_none()
        .text_role(type_role::META)
        .text_color(theme::text::secondary())
        .child(i18n::t(Key::WsClosed));
    match end {
        WsEnd::Closed { by, code, reason } => {
            summary = summary.child(div().text_color(roles.ink_primary()).child(match by {
                WsCloseBy::User => i18n::t(Key::WsClosedByUser),
                WsCloseBy::Server => i18n::t(Key::WsClosedByServer),
            }));
            if let Some(code) = code {
                summary = summary.child(
                    div()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .child(format!("{} {code}", i18n::t(Key::WsCloseCode))),
                );
            }
            if let Some(reason) = reason.as_ref().filter(|reason| !reason.is_empty()) {
                summary = summary.child(
                    div()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .text_ellipsis()
                        .child(format!("{}: {reason}", i18n::t(Key::WsCloseReason))),
                );
            }
        }
        WsEnd::Failed { message } => {
            summary = summary.child(
                div()
                    .text_color(theme::status::danger())
                    .child(message.clone()),
            );
        }
        WsEnd::Cancelled => {}
    }
    summary.into_any_element()
}

impl WebSocketPanel {
    /// The accepted handshake: status, selected subprotocol, and the headers
    /// the server answered the upgrade with. They use the response pane's
    /// header card — a column label band over one line per header, its name in
    /// the session's accent, a copy control that states `Copied`, and a
    /// tooltip carrying the full `name: value` — because both blocks present
    /// the same thing. The card scrolls with the section instead of growing,
    /// so a server that adds security headers cannot squeeze anything out.
    fn handshake_headers(
        &self,
        handshake: &WsHandshake,
        panel: Entity<Self>,
        accent: Rgba,
    ) -> AnyElement {
        let roles = theme::accent_roles(accent);
        let protocol = handshake
            .protocol
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_else(|| i18n::t(Key::CommonNone).to_owned());

        let rows = handshake
            .headers
            .iter()
            .enumerate()
            .map(|(index, (name, value))| {
                let row_selector = format!("ws-handshake-row-{index}");
                let name_selector = format!("ws-handshake-name-{index}");
                let value_selector = format!("ws-handshake-value-{index}");
                let copy_selector = format!("ws-handshake-copy-{index}");
                let capture_selector = format!("ws-handshake-save-{index}");
                let full = format!("{name}: {value}");
                let contents = full.clone();
                let copy_panel = panel.clone();
                let copied = self.copied_header == Some(index);
                let saved_here = self
                    .saved_capture
                    .as_ref()
                    .is_some_and(|saved| saved.source == SavedSource::Header(index));
                div()
                    .id(("ws-handshake-row", index))
                    .debug_selector(move || row_selector.clone())
                    .flex()
                    .items_center()
                    .gap(space::S8)
                    .h(layout::CONTROL)
                    .px(space::S8)
                    .hover(move |style| style.bg(roles.hover_wash()))
                    .child(ui::clipped_label(
                        div()
                            .debug_selector(move || name_selector.clone())
                            .flex_none()
                            .w(layout::HEADER_NAME)
                            // Clamping to one line keeps the shaper's
                            // truncation tied to the cell's width.
                            .line_clamp(1)
                            .text_ellipsis()
                            .overflow_hidden()
                            .text_role(type_role::CODE_COMPACT)
                            .text_color(roles.ink_primary()),
                        SharedString::from(format!("ws-handshake-name-{index}")),
                        name.clone(),
                        type_role::CODE_COMPACT,
                    ))
                    .child(ui::clipped_label(
                        div()
                            .debug_selector(move || value_selector.clone())
                            .flex_1()
                            .min_w(px(0.))
                            .line_clamp(1)
                            .text_ellipsis()
                            .overflow_hidden()
                            .text_role(type_role::CODE_COMPACT)
                            .text_color(theme::text::secondary()),
                        SharedString::from(format!("ws-handshake-value-{index}")),
                        value.clone(),
                        type_role::CODE_COMPACT,
                    ))
                    .child(
                        ui::ghost_button_with(
                            ("ws-handshake-copy", index),
                            i18n::t(if copied {
                                Key::CommonCopied
                            } else {
                                Key::CommonCopy
                            }),
                            roles,
                        )
                        .debug_selector(move || copy_selector.clone())
                        .h(px(24.))
                        .w(layout::COPY_HEADER)
                        .justify_center()
                        .px(space::S8)
                        .text_role(type_role::MICRO)
                        .on_click(move |_, _, cx| {
                            copy_panel.update(cx, |panel, cx| {
                                panel.copy_header(index, contents.clone(), cx);
                            });
                        }),
                    )
                    .child(header_capture_control(
                        panel.clone(),
                        index,
                        SharedString::from(name.clone()),
                        SharedString::from(value.clone()),
                        capture_selector,
                        ("ws-handshake-save", index),
                        saved_here,
                    ))
                    .into_any_element()
            });

        let card = div()
            .debug_selector(|| "ws-handshake-card".to_owned())
            .flex()
            .flex_col()
            .w_full()
            .bg(theme::surface::raised())
            .rounded(radius::CONTROL)
            .overflow_hidden()
            .child(handshake_column_labels())
            .children(rows);

        let headers: AnyElement = if handshake.headers.is_empty() {
            ui::empty_state("ws-headers-empty", ui::EmptyStateScale::Table)
                .title(i18n::t(Key::ResponseHeadersEmpty))
                .into_any_element()
        } else {
            let scroller = div()
                .id("ws-handshake-scroll")
                .debug_selector(|| "ws-handshake-headers".to_owned())
                .size_full()
                .overflow_y_scroll()
                // `overflow_hidden` would set both axes, quietly cancelling the
                // vertical scroll above and leaving the headers unreachable.
                .overflow_x_hidden()
                .track_scroll(&self.handshake_scroll)
                .child(card);
            scroll_frame(
                panel.clone(),
                "ws-handshake-scrollbar",
                ScrollSource::Handle(self.handshake_scroll.clone()),
                Scrollbars::VERTICAL,
                scroller,
            )
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        div()
            .debug_selector(|| "ws-handshake".to_owned())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(space::S8)
            .child(
                div()
                    .debug_selector(|| "ws-handshake-status".to_owned())
                    .flex()
                    .items_center()
                    .gap(space::S8)
                    .flex_none()
                    .text_role(type_role::MICRO)
                    .child(ui::status_badge(handshake.status.to_string(), true))
                    .child(
                        div()
                            .text_color(theme::text::tertiary())
                            .child(format!("{}: ", i18n::t(Key::WsSubprotocol))),
                    )
                    .child(div().text_color(roles.ink_primary()).child(protocol)),
            )
            .child(headers)
            .into_any_element()
    }

    /// The cookies the handshake response set. They are laid out like the
    /// response pane's own Cookies section — the same column labels, widths,
    /// and one card — because the handshake is a response and its cookies are
    /// the same record. The State column reports whether the jar took the
    /// cookie when the answer arrived; the pane keeps the handshake's record,
    /// so it does not follow later removals.
    fn handshake_cookies(
        &self,
        cookies: &[ResponseCookie],
        roles: theme::AccentRoles,
    ) -> AnyElement {
        let scroll = div()
            .id("ws-cookies-scroll")
            .debug_selector(|| "ws-cookies".to_owned())
            .flex_1()
            .min_h_0()
            .overflow_scroll();

        if cookies.is_empty() {
            return scroll
                .child(
                    ui::empty_state("ws-cookies-empty", ui::EmptyStateScale::Table)
                        .title(i18n::t(Key::ResponseCookiesEmpty))
                        .into_any_element(),
                )
                .into_any_element();
        }

        let floors = cookie_column_floors();
        let cell = |id: SharedString,
                    text: String,
                    color: Rgba,
                    width: Option<f32>,
                    floor: f32,
                    role: TypeRole| {
            ui::clipped_label(
                cookie_column(width, floor)
                    .pl(layout::COLUMN_INSET)
                    .line_clamp(1)
                    .text_ellipsis()
                    .overflow_hidden()
                    .text_role(role)
                    .text_color(color),
                id,
                text,
                role,
            )
            .into_any_element()
        };

        // One card per domain, in the order the handshake set them, titled only
        // when the answer named more than one domain.
        let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
        for (index, cookie) in cookies.iter().enumerate() {
            match groups.last_mut() {
                Some((domain, indices)) if domain.eq_ignore_ascii_case(&cookie.domain) => {
                    indices.push(index);
                }
                _ => groups.push((cookie.domain.as_str(), vec![index])),
            }
        }
        let single_domain = groups.len() == 1;
        let cards = groups.into_iter().map(|(domain, indices)| {
            let mut card = div()
                .debug_selector(|| "ws-cookies-card".to_owned())
                .flex()
                .flex_col()
                .w_full()
                .bg(theme::surface::raised())
                .rounded(radius::CONTROL)
                .overflow_hidden();
            if !single_domain {
                card = card.child(cookie_group_header(domain, indices.len()));
            }
            card.children(indices.into_iter().map(|index| {
                let cookie = &cookies[index];
                let (state, state_color) = if cookie.stored {
                    (i18n::t(Key::CookieStateStored), theme::status::success())
                } else {
                    (i18n::t(Key::CookieStateRejected), theme::status::danger())
                };
                div()
                    .id(("ws-cookie-row", index))
                    .debug_selector(move || format!("ws-cookie-row-{index}"))
                    .flex()
                    .items_center()
                    .gap(space::S6)
                    .h(layout::CONTROL)
                    .px(space::S4)
                    .hover(move |style| style.bg(roles.hover_wash()))
                    .child(cell(
                        SharedString::from(format!("ws-cookie-name-{index}")),
                        cookie.name.clone(),
                        roles.ink_primary(),
                        Some(COOKIE_NAME_WIDTH),
                        floors[0],
                        type_role::CODE_COMPACT,
                    ))
                    .child(cell(
                        SharedString::from(format!("ws-cookie-value-{index}")),
                        cookie
                            .value
                            .clone()
                            .unwrap_or_else(|| i18n::t(Key::CookieValueNotKept).to_owned()),
                        theme::text::secondary(),
                        None,
                        floors[1],
                        type_role::CODE_COMPACT,
                    ))
                    .child(cell(
                        SharedString::from(format!("ws-cookie-path-{index}")),
                        cookie.path.clone(),
                        theme::text::tertiary(),
                        Some(COOKIE_PATH_WIDTH),
                        floors[2],
                        type_role::CODE_COMPACT,
                    ))
                    .child(cell(
                        SharedString::from(format!("ws-cookie-expiry-{index}")),
                        cookie_expiry(cookie),
                        theme::text::tertiary(),
                        Some(COOKIE_EXPIRY_WIDTH),
                        floors[3],
                        type_role::MICRO,
                    ))
                    .child(cell(
                        SharedString::from(format!("ws-cookie-flags-{index}")),
                        cookie_flags(cookie),
                        theme::text::tertiary(),
                        Some(COOKIE_FLAGS_WIDTH),
                        floors[4],
                        type_role::MICRO,
                    ))
                    .child(cell(
                        SharedString::from(format!("ws-cookie-stored-{index}")),
                        state.to_owned(),
                        state_color,
                        Some(COOKIE_STATE_WIDTH),
                        floors[5],
                        type_role::MICRO,
                    ))
                    .into_any_element()
            }))
        });

        scroll
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(space::S8)
                    .w_full()
                    .child(cookie_column_labels_for_handshake())
                    .children(cards),
            )
            .into_any_element()
    }

    /// Writes one header to the clipboard and shows `Copied` on its row for
    /// [`COPY_FEEDBACK`]. A second copy restarts the timer.
    fn copy_header(&mut self, index: usize, contents: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(contents));
        self.copied_header = Some(index);
        self.copy_generation = self.copy_generation.wrapping_add(1);
        let generation = self.copy_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPY_FEEDBACK).await;
            let _ = this.update(cx, |panel, cx| {
                if panel.copy_generation == generation {
                    panel.copied_header = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// The handshake card's column labels, over its name and value columns. The
/// trailing spaces are the copy and save controls' columns, so the labels sit
/// over what they name.
fn handshake_column_labels() -> AnyElement {
    div()
        .debug_selector(|| "ws-handshake-labels".to_owned())
        .flex()
        .items_center()
        .gap(space::S8)
        .h(px(24.))
        .px(space::S8)
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .child(
            div()
                .flex_none()
                .w(layout::HEADER_NAME)
                .child(i18n::t(Key::ResponseHeaderName)),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .child(i18n::t(Key::ColumnValue)),
        )
        .child(div().flex_none().w(layout::COPY_HEADER))
        .child(div().flex_none().w(layout::TREE_CHEVRON))
        .into_any_element()
}

/// The cookie table's column labels, in the order its rows paint. The widths
/// and floors are the response pane's, so the two tables read as one.
fn cookie_column_labels_for_handshake() -> AnyElement {
    let widths = [
        Some(COOKIE_NAME_WIDTH),
        None,
        Some(COOKIE_PATH_WIDTH),
        Some(COOKIE_EXPIRY_WIDTH),
        Some(COOKIE_FLAGS_WIDTH),
        Some(COOKIE_STATE_WIDTH),
    ];
    let floors = cookie_column_floors();
    let labels = [
        Key::ColumnName,
        Key::ColumnValue,
        Key::ColumnPath,
        Key::ColumnExpires,
        Key::ColumnFlags,
        Key::CookieColumnState,
    ];
    div()
        .debug_selector(|| "ws-cookie-labels".to_owned())
        .flex()
        .items_center()
        .gap(space::S6)
        .h(px(24.))
        .px(space::S4)
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .children(labels.into_iter().enumerate().map(|(index, key)| {
            cookie_column(widths[index], floors[index])
                .pl(layout::COLUMN_INSET)
                .line_clamp(1)
                .text_ellipsis()
                .overflow_hidden()
                .child(i18n::t(key))
        }))
        .into_any_element()
}

/// A frame's age within the session: milliseconds under a second, hundredths
/// of a second under a minute, and `m:ss` from then on. The minute form has no
/// space in it, so the narrow column never breaks the value across lines.
fn format_at(at_ms: u64) -> String {
    if at_ms < 1_000 {
        format!("{at_ms} ms")
    } else if at_ms < 60_000 {
        // Truncate rather than round, so the value never reads `60.00 s`.
        let hundredths = at_ms / 10;
        format!("{}.{:02} s", hundredths / 100, hundredths % 100)
    } else {
        let total_s = at_ms / 1_000;
        format!("{}:{:02}", total_s / 60, total_s % 60)
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::ws_session::{FrameRow, PAYLOAD_DISPLAY_LIMIT};

    fn row(binary: bool, payload: &[u8], size: usize, truncated: bool) -> FrameRow {
        FrameRow::new(
            WsDirection::Incoming,
            binary,
            Bytes::copy_from_slice(payload),
            size,
            truncated,
            1_500,
        )
    }

    #[test]
    fn text_payloads_stay_readable_and_binary_payloads_render_as_hex() {
        assert_eq!(&*row(false, b"hello", 5, false).text, "hello");
        assert_eq!(&*row(true, &[0x00, 0xff, 0x10], 3, false).text, "00 ff 10");
    }

    #[test]
    fn a_truncated_frame_marks_its_prefix() {
        let text = row(false, b"abc", 10, true).text;
        assert!(text.starts_with("abc"));
        assert!(text.ends_with('…'));
    }

    #[test]
    fn the_preview_names_the_first_line_only() {
        assert_eq!(&*row(false, b"first\nsecond", 12, false).preview, "first…");
    }

    #[test]
    fn a_row_bounds_its_text_to_the_display_limit() {
        let payload = vec![b'a'; PAYLOAD_DISPLAY_LIMIT + 10];
        let frame = row(false, &payload, payload.len(), false);
        assert_eq!(
            frame.text.len(),
            PAYLOAD_DISPLAY_LIMIT + '…'.len_utf8(),
            "the display text is the capped prefix plus the truncation mark"
        );
        assert!(frame.text.ends_with('…'));
    }

    #[test]
    fn frame_times_read_in_milliseconds_seconds_and_minutes() {
        assert_eq!(format_at(950), "950 ms");
        assert_eq!(format_at(1_500), "1.50 s");
        assert_eq!(format_at(59_999), "59.99 s");
        assert_eq!(format_at(60_000), "1:00");
        assert_eq!(format_at(1_577_750), "26:17");
        assert_eq!(format_at(7_503_000), "125:03");
    }
}
