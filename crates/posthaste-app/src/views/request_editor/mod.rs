//! Editable request state and the input widgets that back the request pane.
//!
//! `RequestEditor` owns the focusable entities. [`crate::app::AppState`] remains
//! the source of truth for the draft and workspace persistence: every edit
//! emits a [`DraftChange`] naming the field it changed through the `on_change`
//! callback.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, Entity, ExternalPaths,
    FocusHandle, InteractiveElement, IntoElement, KeyBinding, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Point, Render, Rgba, ScrollHandle, ScrollStrategy, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, UniformListScrollHandle, WeakEntity,
    Window, actions, div, point, px, svg,
};
use posthaste_core::cookies::{
    CookieInfo, CookieJar, PersistenceState, cookie_url, draft_url, has_manual_cookie_header,
};
use posthaste_core::error::PosthasteError;
use posthaste_core::http::{
    GeneratedHeader, file_media_type, generated_headers_with_file_length, validate_request,
};
use posthaste_core::model::{
    ApiKeyLocation, BodyDrafts, HttpMethod, KeyValue, MultipartPart, RequestAuth, RequestBody,
    RequestProtocol, RequestSpec,
};
use posthaste_core::script::ScriptFormat;
use posthaste_core::storage::WorkspaceStore;
use posthaste_core::url_query::{join_url_query, merge_query_rows, split_url_query};
use posthaste_core::variables::{
    VariableCatalog, placeholders, resolve_request_lossy, resolve_text,
};

use super::cookie_selection::CookieSelection;
use super::description_read::DescriptionRead;
use super::response_viewer::format_bytes;
use super::script_preview::{JarCookieNote, ScriptPreview};
use super::scrollbar::{ScrollSource, Scrollbars, scroll_frame};
use super::text_area::{Syntax, TextArea};
use super::text_input::TextInput;
use super::text_input::variable_assist::PlaceholderSpans;
use super::ui::drop_highlight;
use crate::draft::DraftChange;
use crate::i18n::{self, Key, MessageKey, counted};
use crate::metrics::{TypeRole, TypeStyle as _, layout, radius, space, type_role};
use crate::theme;

mod auth;
mod body;
mod cookies;
mod options;
mod table;

// Mounted by the shell above the panes and named by `app`; the dialog itself
// lives with the tab it belongs to.
use auth::AuthView;
use body::BodyView;
use cookies::cookie_cell_text;
pub(crate) use cookies::cookies_modal;
use options::{OptionsView, parse_subprotocols};
use table::{FIRST_FRAME_ROW_LIMIT, TableView};

actions!(posthaste_request_editor, [FocusNext, FocusPrevious]);

/// Tells the app shell that a field's floating assist card changed.
type OverlayChangeHandler = Box<dyn Fn(&mut App) + 'static>;

/// Key bindings for focus traversal inside the request editor.
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("tab", FocusNext, Some("RequestEditor")),
        KeyBinding::new("shift-tab", FocusPrevious, Some("RequestEditor")),
    ]
}

/// Which key/value table a row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowKind {
    Header,
    Query,
    Form,
    Multipart,
}

impl RowKind {
    fn placeholder(self) -> (Key, Key) {
        match self {
            Self::Header => (Key::RowHeaderName, Key::ColumnValue),
            Self::Query => (Key::RowParameter, Key::ColumnValue),
            Self::Form => (Key::RowField, Key::ColumnValue),
            Self::Multipart => (Key::RowField, Key::ColumnValue),
        }
    }

    fn selector_prefix(self) -> &'static str {
        match self {
            Self::Header => "header",
            Self::Query => "query",
            Self::Form => "form",
            Self::Multipart => "multipart",
        }
    }
}

/// What the key/value table menu acts on: one editable row, or the table's
/// blank surface (its column header, generated rows, add action, or empty
/// space), which offers the add actions instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TableMenuTarget {
    Row { kind: RowKind, id: u64 },
    Blank { kind: RowKind },
}

impl TableMenuTarget {
    /// The table this menu belongs to.
    fn kind(self) -> RowKind {
        match self {
            Self::Row { kind, .. } | Self::Blank { kind } => kind,
        }
    }
}

/// The open table menu: its clamped window-space top-left and its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TableMenuState {
    pub(crate) position: Point<Pixels>,
    pub(crate) target: TableMenuTarget,
}

/// Which cell of a table row owns the caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableCellPart {
    Key,
    Value,
}

/// The table cell with keyboard focus.
///
/// The editor tracks this centrally, so painting a row never has to ask both
/// of its field entities whether they are focused, and focus identity survives
/// the row's element being unmounted by the virtualized list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TableCellId {
    kind: RowKind,
    row: u64,
    part: TableCellPart,
}

/// A row's debug-selector strings, formatted once when the row is created.
/// Painting clones the stored value instead of formatting on every frame.
struct RowSelectors {
    row: String,
    toggle: String,
    kind_badge: String,
    choose: String,
    key_cell: String,
    value_cell: String,
    missing: String,
    remove: String,
}

impl RowSelectors {
    fn for_row(kind: RowKind, id: u64) -> Self {
        let prefix = kind.selector_prefix();
        Self {
            row: format!("request-{prefix}-row-{id}"),
            toggle: format!("toggle-{prefix}-{id}"),
            kind_badge: format!("multipart-kind-{id}"),
            choose: format!("choose-{prefix}-{id}"),
            key_cell: format!("cell-{prefix}-{id}-key"),
            value_cell: format!("cell-{prefix}-{id}-value"),
            missing: format!("missing-{prefix}-{id}"),
            remove: format!("remove-{prefix}-{id}"),
        }
    }
}

/// One cell's focus and blur listeners. The subscriptions keep them installed
/// while the row lives, including while its element is scrolled out of the
/// mounted range.
struct RowCellWatch {
    _focus: Subscription,
    _blur: Subscription,
}

/// A row's two cell watches, installed the first time the row is mounted.
/// The watches are never read; they exist so their subscriptions stay alive.
#[allow(dead_code)]
struct RowFocusWatches {
    key: RowCellWatch,
    value: RowCellWatch,
}

/// A cell focus that waits for the next frame to mount its row after a scroll.
struct PendingTableFocus {
    cell: TableCellId,
    /// The focus the request was made from, so a later focus elsewhere wins.
    previous: Option<FocusHandle>,
    strategy: ScrollStrategy,
    attempts: u8,
}

/// The row a table context menu is anchored to, and where inside that row the
/// pointer pressed. Each paint recomputes the panel position from this
/// identity, so an inner scroll moves the menu with its row.
#[derive(Clone, Copy, Debug)]
struct TableMenuAnchor {
    kind: RowKind,
    row: u64,
    offset: Point<Pixels>,
}

/// The active table's cell slots in `template_inputs` and the sub-range whose
/// rows the virtualized list mounts. Cells outside the mounted range hide
/// their assist cards instead of leaving them at stale window coordinates.
struct TableFieldMask {
    table: std::ops::Range<usize>,
    mounted: std::ops::Range<usize>,
}

impl TableFieldMask {
    fn allows(&self, slot: usize) -> bool {
        !self.table.contains(&slot) || self.mounted.contains(&slot)
    }
}

/// The cookie row's context menu actions, in painted order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CookieMenuAction {
    CopyName,
    CopyValue,
    Delete,
}

/// The open cookie row menu: its clamped window-space top-left, the cookie's
/// identity, the name and value the table displayed when it opened, and the
/// focus handle that lets `Escape` close it.
#[derive(Clone)]
struct CookieMenuState {
    position: Point<Pixels>,
    domain: String,
    path: String,
    name: String,
    display_name: String,
    display_value: String,
    focus: FocusHandle,
}

/// The six body variants exposed as tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyMode {
    None,
    Json,
    Text,
    Form,
    Multipart,
    File,
}

impl BodyMode {
    pub const ALL: [Self; 6] = [
        Self::None,
        Self::Json,
        Self::Text,
        Self::Form,
        Self::Multipart,
        Self::File,
    ];

    pub fn label(self) -> Key {
        match self {
            Self::None => Key::CommonNone,
            Self::Json => Key::BodyJson,
            Self::Text => Key::BodyText,
            Self::Form => Key::BodyForm,
            Self::Multipart => Key::BodyMultipart,
            Self::File => Key::BodyFile,
        }
    }

    pub fn selector(self) -> &'static str {
        match self {
            Self::None => "body-mode-none",
            Self::Json => "body-mode-json",
            Self::Text => "body-mode-text",
            Self::Form => "body-mode-form",
            Self::Multipart => "body-mode-multipart",
            Self::File => "body-mode-file",
        }
    }

    fn from_body(body: &RequestBody) -> Self {
        match body {
            RequestBody::None => Self::None,
            RequestBody::Json(_) => Self::Json,
            RequestBody::Text(_) => Self::Text,
            RequestBody::Form(_) => Self::Form,
            RequestBody::Multipart(_) => Self::Multipart,
            RequestBody::File { .. } => Self::File,
        }
    }

    /// Only JSON bodies get lexical highlighting.
    fn syntax(self) -> Syntax {
        match self {
            Self::Json => Syntax::Json,
            Self::None | Self::Text | Self::Form | Self::Multipart | Self::File => Syntax::Plain,
        }
    }
}

/// How the Description tab shows its text: the editor, or a read view of the
/// same stored text. This is view state of the tab, not a request field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DescriptionMode {
    Edit,
    Read,
}

impl DescriptionMode {
    pub const ALL: [Self; 2] = [Self::Edit, Self::Read];

    fn label(self) -> Key {
        match self {
            Self::Edit => Key::EditorDescriptionEdit,
            Self::Read => Key::EditorDescriptionRead,
        }
    }

    fn selector(self) -> &'static str {
        match self {
            Self::Edit => "description-tab-edit",
            Self::Read => "description-tab-read",
        }
    }
}

/// The six editor tabs below the URL row.
///
/// The cookie jar is deliberately not one of them: it is session state shared
/// by every tab and the transport, not a part of the request being composed, so
/// it opens in its own dialog from the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestTab {
    Params,
    Auth,
    Headers,
    Body,
    Options,
    Description,
}

impl RequestTab {
    pub const ALL: [Self; 6] = [
        Self::Params,
        Self::Auth,
        Self::Headers,
        Self::Body,
        Self::Options,
        Self::Description,
    ];

    pub fn label(self) -> Key {
        match self {
            Self::Params => Key::TabParams,
            Self::Auth => Key::TabAuth,
            Self::Headers => Key::TabHeaders,
            Self::Body => Key::TabBody,
            Self::Options => Key::TabOptions,
            Self::Description => Key::TabDescription,
        }
    }

    pub fn selector(self) -> &'static str {
        match self {
            Self::Params => "request-tab-params",
            Self::Auth => "request-tab-auth",
            Self::Headers => "request-tab-headers",
            Self::Body => "request-tab-body",
            Self::Options => "request-tab-options",
            Self::Description => "request-tab-description",
        }
    }

    /// The tabs a draft of `protocol` offers. A handshake carries no body, so
    /// the Body tab is not offered for a WebSocket draft.
    pub fn offered(protocol: RequestProtocol) -> impl Iterator<Item = Self> {
        Self::ALL
            .into_iter()
            .filter(move |tab| protocol != RequestProtocol::WebSocket || *tab != Self::Body)
    }
}

/// The auth types offered by the Auth tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthKind {
    None,
    Bearer,
    Basic,
    ApiKey,
}

impl AuthKind {
    pub const ALL: [Self; 4] = [Self::None, Self::Bearer, Self::Basic, Self::ApiKey];

    pub fn label(self) -> Key {
        match self {
            Self::None => Key::CommonNone,
            Self::Bearer => Key::AuthBearer,
            Self::Basic => Key::AuthBasic,
            Self::ApiKey => Key::AuthApiKey,
        }
    }

    pub fn selector(self) -> &'static str {
        match self {
            Self::None => "auth-none",
            Self::Bearer => "auth-bearer",
            Self::Basic => "auth-basic",
            Self::ApiKey => "auth-api-key",
        }
    }

    fn from_auth(auth: &RequestAuth) -> Self {
        match auth {
            RequestAuth::None => Self::None,
            RequestAuth::Bearer { .. } => Self::Bearer,
            RequestAuth::Basic { .. } => Self::Basic,
            RequestAuth::ApiKey { .. } => Self::ApiKey,
        }
    }
}

/// Text entered in the Auth tab, kept for every type so switching between
/// them does not discard a credential the user only wanted to look away from.
/// Only the active type is written to the request.
#[derive(Debug, Clone, Default)]
struct AuthText {
    token: String,
    username: String,
    password: String,
    key: String,
    value: String,
}

/// The Auth tab's editable controls.
struct AuthFields {
    token: Entity<TextInput>,
    username: Entity<TextInput>,
    password: Entity<TextInput>,
    key: Entity<TextInput>,
    value: Entity<TextInput>,
}

/// The cookie dialog's add form. Its text never becomes part of the request.
struct CookieFields {
    host: Entity<TextInput>,
    path: Entity<TextInput>,
    name: Entity<TextInput>,
    value: Entity<TextInput>,
}

/// What the cookie dialog can say about the request it was opened from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CookieScope {
    /// The resolved request URL has a host; rows are marked by matching it.
    Url,
    /// The request supplies its own `Cookie` header, and the transport then
    /// attaches nothing from the jar.
    ManualHeader,
    /// No absolute request URL after resolution, so nothing can be matched.
    Unknown,
}

/// The columns of the cookie table, in display order. The selection and the
/// clipboard copy both count on this staying in step with the row. The domain
/// is not a column: it titles the group of rows it belongs to.
const COOKIE_COLUMNS: usize = 5;

/// One add-form input, for tests that fill the form.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CookieField {
    Host,
    Path,
    Name,
    Value,
}

/// Which auth input emitted a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthField {
    Token,
    Username,
    Password,
    Key,
    Value,
}

/// One header, query, or form row.
pub(crate) struct Row {
    pub id: u64,
    pub key: Entity<TextInput>,
    pub value: Entity<TextInput>,
    pub enabled: bool,
    /// A multipart row whose value is a file path rather than literal text.
    /// Every other table's rows keep this `false`.
    pub file: bool,
    /// Whether the file a multipart file row records is gone as of the last
    /// refresh. Cached so a repaint never stats; the File body's status line
    /// follows the same rule.
    missing: bool,
    /// The selector strings this row paints. Formatted once when the row is
    /// created so a repaint never formats per visible row.
    selectors: RowSelectors,
    key_text: String,
    value_text: String,
    /// The focus/blur listeners that report this row's cells to the editor.
    /// Installed when the row first becomes visible; they keep working while
    /// the row's element is scrolled out of the mounted range.
    focus_watches: Option<RowFocusWatches>,
}

type ChangeHandler = Box<dyn Fn(DraftChange, &mut Window, &mut App) + 'static>;
type AssignVariableHandler = Box<dyn Fn(String, String, &mut Window, &mut App) + 'static>;
/// Tells the app that the user selected a different section tab, so it can
/// remember the position. Loading a request and restoring a remembered
/// position do not fire it.
type TabChangeHandler = Box<dyn Fn(RequestTab, &mut App) + 'static>;
/// Tells whoever reports the jar's state that a cookie was added, removed, or
/// cleared through this editor's dialog. The response viewer's Cookies table
/// reads the jar at paint time, so it needs the note to repaint.
type CookiesChangedHandler = Box<dyn Fn(&mut App) + 'static>;
/// Tells the app that the preview opened, closed, or changed format. The app
/// owns the variables and therefore the rendered text.
type ScriptChangeHandler = Box<dyn Fn(&mut App) + 'static>;

/// What a metadata read learned about the File body's chosen file.
///
/// The status line under the path and the generated `Content-Length` both
/// describe the file, and both are painted every frame. Caching the facts
/// keeps a repaint free of filesystem calls; the cache is refreshed when a
/// draft loads, when a file is chosen, and when the window regains focus,
/// where a file changed by another program becomes visible again.
#[derive(Clone, Debug, Default)]
struct FileFacts {
    /// The recorded path, as the draft stores it, these facts describe.
    recorded: String,
    /// When the file was last modified. A metadata read reports it, so it is
    /// cached with the rest of the facts; nothing is painted from it.
    #[allow(dead_code)]
    modified: Option<std::time::SystemTime>,
    /// The file's length in bytes. Zero while it does not exist.
    len: u64,
    /// Whether the resolved path is a regular file.
    exists: bool,
}

/// The URL half of validation: the URL, query rows, headers, auth, and
/// protocol, validated with the body left out.
///
/// A URL-only edit recomputes this half and leaves the cached body outcome
/// untouched.
struct UrlValidation {
    revision: u64,
    /// Placeholder names the URL half cannot resolve.
    missing: Vec<String>,
    /// The URL error, if the resolved URL half does not compose.
    error: Option<String>,
}

/// The body half of validation, plus the facts header generation reuses.
struct BodyValidation {
    revision: u64,
    /// Placeholder names the body cannot resolve.
    missing: Vec<String>,
    /// The JSON body error, if the resolved body is malformed.
    error: Option<String>,
    /// The same body mode with its text and rows emptied, so composing the
    /// generated headers on a URL-only edit never touches the body's bytes.
    probe: RequestBody,
    /// The `Content-Length` the composer shows for this body, measured when
    /// the body last changed. `None` means no previewed length.
    content_length: Option<u64>,
    /// True while a large JSON body's syntax check runs off the UI thread.
    /// The error is absent during the check; the editor says so instead of
    /// presenting the body as valid.
    checking_json: bool,
    /// Whether re-resolving with another variable catalog can change this
    /// outcome. A placeholder-free text body cannot, so a catalog change
    /// leaves it — and any syntax check keyed to its revision — untouched.
    catalog_dependent: bool,
}

/// A text body at least this large is checked for JSON syntax in the
/// background. Parsing it on the UI thread takes long enough to stall a frame,
/// and in debug builds the 5 MiB scenario body takes well over 100 ms.
const LARGE_JSON_CHECK: usize = 512 * 1024;

/// How long to wait after the last body edit before checking a large JSON
/// body, so a burst of keystrokes starts one check instead of one per key.
const JSON_CHECK_DEBOUNCE: Duration = Duration::from_millis(120);

/// The message the core JSON validator reports for `text`, without composing
/// the request around it. An empty body is allowed, matching the composer.
fn json_body_error(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(text)
        .err()
        .map(|error| error.to_string())
}

/// The composer's encoded `Content-Length` for a form body, asked from the
/// composer itself so the editor cannot drift from its URL encoding.
fn encoded_form_length(body: &RequestBody) -> Option<u64> {
    let mut spec = RequestSpec::new("Request");
    spec.body = body.clone();
    generated_headers_with_file_length(&spec, None)
        .into_iter()
        .find(|header| header.name == "Content-Length")
        .and_then(|header| header.value.parse().ok())
}

/// Where a completed file drop lands.
#[derive(Clone, Copy)]
enum DropTarget {
    /// The File body card, which accepts exactly one file.
    Body,
    /// A multipart file row, named by its id at drop time.
    Multipart(u64),
}

/// Why a dropped batch could not be attached.
enum DropImportError {
    /// A path is a directory, not a regular file.
    Folder,
    /// The workspace could not record a file; carries the storage error's text.
    Import(String),
}

/// Checks every dropped path is a regular file before recording any of them,
/// then records them in order. A directory rejects the whole batch before the
/// first file is recorded, so a drop never records only part of itself.
fn import_dropped_files(
    workspace: &WorkspaceStore,
    paths: &[PathBuf],
) -> Result<Vec<String>, DropImportError> {
    for path in paths {
        if let Ok(metadata) = std::fs::metadata(path)
            && !metadata.is_file()
        {
            return Err(DropImportError::Folder);
        }
    }
    paths
        .iter()
        .map(|path| {
            workspace
                .record_file(path)
                .map_err(|error| DropImportError::Import(error.to_string()))
        })
        .collect()
}

/// Editable state for the request pane.
pub struct RequestEditor {
    /// The selected request's method and protocol. The draft owns them; these
    /// mirror the values the editor presents so accents and tabs resolve
    /// without reading the draft.
    method: HttpMethod,
    protocol: RequestProtocol,
    /// The URL without its query. The URL field and the query table are edited
    /// separately, and blur projects their join back into the field.
    url: String,
    /// The Options tab's parsed values, mirrored from the inputs so validation
    /// and rendering read one shape.
    timeout_ms: Option<u64>,
    subprotocols: Vec<String>,
    /// The client-added headers the Headers tab shows, derived from the fields
    /// above whenever they change. Painted from the cache so a large body is
    /// not cloned on every frame.
    generated: Vec<GeneratedHeader>,
    /// Bumped when anything the URL half reads changes: the URL, query rows,
    /// headers, auth, catalog, protocol, or a draft load.
    url_revision: u64,
    /// Bumped when anything the body half reads changes: the body mode, text,
    /// form or multipart rows, file path, file facts, catalog, or a load.
    body_revision: u64,
    /// Bumped when the draft is replaced, so a background outcome captured
    /// under the previous draft is discarded instead of landing in this one.
    draft_generation: u64,
    /// The URL half's last outcome, reused while `url_revision` holds.
    url_validation: Option<UrlValidation>,
    /// The body half's last outcome, reused while `body_revision` holds.
    body_validation: Option<BodyValidation>,
    /// The revision of the large JSON body whose syntax check is running, and
    /// the task that runs it. Replacing the task cancels the previous check.
    json_check: Option<(u64, Task<()>)>,
    /// The generation of the large JSON body's running **Format** action.
    /// A newer request supersedes it, and only the latest installs.
    json_format_generation: u64,
    /// Whether a large JSON body is being formatted off the UI thread.
    json_formatting: bool,
    /// Body validations actually performed. Test-only, so a URL-only edit can
    /// prove it reused the unchanged body result.
    #[cfg(test)]
    body_validations: Cell<usize>,
    /// Body resolutions actually performed. Test-only, so a placeholder-free
    /// body edit can prove it did not resolve the text.
    #[cfg(test)]
    body_resolutions: Cell<usize>,
    /// Template-input lists built. Test-only, so a repaint can prove its
    /// overlay passes share one build.
    #[cfg(test)]
    template_builds: Cell<u64>,
    /// The URL Send would use: the draft with `{{placeholders}}` resolved. The
    /// app pushes it because resolution needs the active variables, which this
    /// editor does not hold. `None` until the first push.
    resolved_url: Option<String>,
    url_input: Entity<TextInput>,
    timeout_input: Entity<TextInput>,
    /// The Options tab's comma-separated subprotocol list. Only a WebSocket
    /// draft shows it, but it is built with the editor like every other field.
    subprotocols_input: Entity<TextInput>,
    body_input: Entity<TextArea>,
    body_mode: BodyMode,
    /// The body text as a shared, immutable value, so the background JSON
    /// check and a `DraftChange::BodyText` can hold it without copying. The
    /// draft takes its one owned copy only when it applies the change.
    body_text: SharedString,
    /// The body's placeholders as of the last content change, carried by the
    /// area's change notification. Large-body validation derives missing names
    /// from these ranges instead of resolving a copy of the text.
    body_spans: PlaceholderSpans,
    /// The Description tab's prose editor. It deliberately has no line
    /// numbers and no variable overlay: a description is text, not code, and
    /// `{{name}}` stays literal there.
    description_input: Entity<TextArea>,
    /// Live mirror of the description editor, so `current_spec` can carry the
    /// text without reading the entity.
    description_text: String,
    /// Whether the Description tab shows the editor or its read view; Read is
    /// where a tab opens. A tab keeps its choice; the request document,
    /// history, and session never see it.
    description_mode: DescriptionMode,
    /// The read view's rows, selection, and scroll position. It is a separate
    /// entity so a selection survives the editor's own repaints.
    description_read: Entity<DescriptionRead>,
    /// The File mode's recorded path. Kept while the request stays selected so
    /// switching modes and back does not lose the choice.
    file_path: String,
    /// The workspace upload paths resolve against and picked files are
    /// imported into, pushed by the app. `None` in tests that never show a
    /// real file.
    workspace: Option<WorkspaceStore>,
    /// The muted note under the File mode's path, such as an import failure.
    /// It is never a validation error: only Send rejects a missing file.
    file_notice: Option<String>,
    /// The File mode's chosen file, as the last metadata read found it.
    file_facts: FileFacts,
    /// Keeps the window-activation observer that refreshes `file_facts` alive.
    /// Registered on the first render, because construction has no window.
    activation: Option<gpui::Subscription>,
    /// Metadata reads the file cache has performed. Test-only, so a repaint
    /// can prove it checked no file.
    #[cfg(test)]
    metadata_reads: usize,
    auth_kind: AuthKind,
    auth_location: ApiKeyLocation,
    auth_text: AuthText,
    auth_fields: AuthFields,
    /// The session jar this tab reads and mutates. It is shared with the
    /// executor and every other tab.
    cookies: Arc<CookieJar>,
    cookie_fields: CookieFields,
    cookie_form_error: Option<String>,
    cookies_clear_open: bool,
    /// Focus for the confirmation surface so Escape can cancel it. The
    /// popover's own buttons are click-only.
    cookies_clear_focus: FocusHandle,
    /// Whether the jar's dialog is open. The jar is not part of the request,
    /// so it does not live among the request's section tabs.
    cookies_open: bool,
    /// Focus for the dialog panel, so Escape closes it before any field does.
    cookies_focus: FocusHandle,
    /// Set when the dialog opens; the next render moves focus onto it once.
    cookies_focus_pending: bool,
    /// Whether the dialog shows the add-cookie card. Adding is not a common
    /// action, so it floats over the table instead of holding a permanent row.
    cookies_add_open: bool,
    /// Set when the add card opens; the next render focuses its first field.
    cookies_add_focus_pending: bool,
    /// The selected table cells, if any. The copy shortcut reads it.
    cookies_selection: Option<CookieSelection>,
    /// True between a press and release on a cell, so a drag extends the
    /// selection instead of starting a new one on every cell it crosses.
    cookies_selecting: bool,
    tab: RequestTab,
    /// The tab body's scroll position, kept across frames and tabs so the bar
    /// reads and writes the same region the wheel moves.
    tab_scroll: ScrollHandle,
    /// The section tab row's horizontal scroll. Six chips can outgrow the
    /// narrowest request pane, and the group scrolls rather than pushing the
    /// save state or the revert control out of the row.
    section_tab_scroll: ScrollHandle,
    /// The section row's scroll-arrow generation, so a new press takes over
    /// from a glide still running. The tab strip keeps its own generation on
    /// the shell; this row owns its handle here, so its token lives here too.
    section_tab_glide: Rc<Cell<u64>>,
    /// Set while a table waits for the frame after its first paint, which
    /// measures the tab scroller so the table can virtualize. The first frame
    /// of a long table paints only a leading window rather than every row.
    first_frame_table_repaint: bool,
    /// The editable row block's inner scroll position. It is live only while
    /// the active table is taller than its viewport; the tab scroll above it
    /// keeps the column header and add action fixed.
    table_scroll: UniformListScrollHandle,
    /// The table cell with keyboard focus. Focus listeners update it, so the
    /// renderer paints the ring without checking every row's two fields.
    focused_table_cell: Option<TableCellId>,
    /// A focus that waits for the next frame to mount its row after a scroll.
    pending_table_focus: Option<PendingTableFocus>,
    /// The row a context menu is anchored to, if it is a row menu.
    table_menu_anchor: Option<TableMenuAnchor>,
    /// The active table's mounted row range and inner offset as of the last
    /// render, so assist cards are rebuilt when the range or offset changes.
    table_view_marker: Option<(RowKind, usize, usize, Pixels)>,
    /// The active table's mounted row range as of the last render, so a
    /// deferred focus can tell whether its row is really mounted.
    mounted_table_rows: Cell<Option<(RowKind, usize, usize)>>,
    /// Row elements constructed in the current frame. Test-only instrumentation
    /// for the virtualized row range.
    #[cfg(test)]
    rows_constructed: Cell<usize>,
    /// How many times the table has been rendered, and the row count of its
    /// first render. The first render cannot report its own count — rows are
    /// built during prepaint, after `render_table` returns — so the count is
    /// captured at the start of the second render, where the first frame's
    /// total is still in [`Self::rows_constructed`].
    #[cfg(test)]
    table_renders: Cell<usize>,
    #[cfg(test)]
    first_frame_rows: Cell<Option<(RowKind, usize)>>,
    /// The cookie dialog's table scroll position, kept across frames so its
    /// bar reads and writes the region the wheel moves. The dialog is rebuilt
    /// from a snapshot every render, so the handle lives here.
    cookies_scroll: ScrollHandle,
    /// Whether the command bar's transport/method dropdown is open.
    method_menu_open: bool,
    /// The open key/value table menu. The shell mirrors it into the overlay
    /// host, which gives it the one-capturing-surface rule.
    table_menu: Option<TableMenuState>,
    /// Focus for the table menu panel, so `Escape` closes it.
    table_menu_focus: FocusHandle,
    /// The open cookie row menu inside the jar dialog. It lives here rather
    /// than in the overlay host because only the dialog can paint it.
    cookie_menu: Option<CookieMenuState>,
    header_rows: Vec<Row>,
    query_rows: Vec<Row>,
    form_rows: Vec<Row>,
    multipart_rows: Vec<Row>,
    next_row_id: u64,
    loading: Rc<Cell<bool>>,
    url_error: Option<String>,
    body_error: Option<String>,
    timeout_error: Option<String>,
    // Feedback stays quiet until the user has edited the field or attempted to
    // send the draft, so a new blank tab does not open already scolding.
    url_touched: bool,
    body_touched: bool,
    reveal_errors: bool,
    on_change: Option<ChangeHandler>,
    /// Called after the user selects a different section tab. Loading a request
    /// and restoring a position stay silent.
    on_tab_change: Option<TabChangeHandler>,
    /// Called when a field's floating assist card changes. The shell mounts
    /// those cards, so it redraws only after hearing about it.
    on_overlay_change: Option<OverlayChangeHandler>,
    /// Called after the jar gains or loses a cookie here, so views that report
    /// the jar's live state redraw.
    on_cookies_changed: Option<CookiesChangedHandler>,
    /// The merged variable names every template-capable field offers.
    variable_catalog: VariableCatalog,
    /// The workspace owner's callback for saving an assignment.
    on_assign_variable: Option<AssignVariableHandler>,
    /// The open script preview's format, or `None` while it is closed. Neither
    /// this nor the rendered text is persisted.
    script_preview: Option<ScriptFormat>,
    /// The script currently shown. `AppState` computes it because resolution
    /// needs the active variables, which the editor does not hold.
    script_text: String,
    /// A one-line problem shown above the script, such as a missing variable.
    script_notice: Option<String>,
    /// What the jar contributes to the previewed request, captured with the
    /// text.
    script_jar_note: JarCookieNote,
    /// The read-only box that presents the script. It owns the selection and
    /// focus, which are view state rather than draft state.
    script_view: Entity<ScriptPreview>,
    /// Focus for the preview dialog's panel, so Escape closes it before any
    /// field behind it does.
    script_focus: FocusHandle,
    /// Set when the dialog opens; the next render moves focus onto it once.
    script_focus_pending: bool,
    /// Called after the open state or the format changes.
    on_script_change: Option<ScriptChangeHandler>,
    /// The app whose workspace generation the tab snapshots carry. A standalone
    /// editor built by a test has no owner and reports generation zero.
    workspace_owner: Option<WeakEntity<crate::app::AppState>>,
}

/// The callback a root-hosted field uses to report a changed assist card. The
/// field holds the editor only weakly, and the editor forwards the report to
/// whoever mounts the card.
fn overlay_host(editor: WeakEntity<RequestEditor>) -> impl Fn(&mut App) + 'static {
    move |cx: &mut App| {
        if let Some(editor) = editor.upgrade() {
            editor.update(cx, |editor, cx| editor.emit_overlay_change(cx));
        }
    }
}

impl RequestEditor {
    /// A standalone editor with its own empty jar, for tests that do not need
    /// the app's shared store.
    #[cfg(test)]
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::new_with_cookies(cx, Arc::new(CookieJar::default()))
    }

    /// Builds the URL field, routing edits, variable assignments, and blur back
    /// to the editor.
    fn build_url_input(
        cx: &mut Context<Self>,
        accent: Rgba,
        overlay: WeakEntity<Self>,
        loading: Rc<Cell<bool>>,
    ) -> Entity<TextInput> {
        let weak = cx.weak_entity();
        let assign_weak = cx.weak_entity();
        let blur_weak = cx.weak_entity();
        cx.new(|cx| {
            TextInput::new("", "https://api.example.com/resource", cx)
                .with_accent(accent)
                .flat()
                .host_variable_overlay()
                .on_overlay_change(overlay_host(overlay))
                .on_change(move |text, window, cx| {
                    if loading.get() {
                        return;
                    }
                    if let Some(editor) = weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.url_changed(text, window, cx);
                        });
                    }
                })
                .on_assign_variable(move |name, value, window, cx| {
                    if let Some(editor) = assign_weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.report_assignment(name, value, window, cx);
                        });
                    }
                })
                .on_blur(move |_, window, cx| {
                    if let Some(editor) = blur_weak.upgrade() {
                        editor.update(cx, |editor, cx| editor.url_blurred(window, cx));
                    }
                })
        })
    }

    /// Builds the timeout field. It ignores edits while a request is loading,
    /// like every draft field does.
    fn build_timeout_input(
        cx: &mut Context<Self>,
        accent: Rgba,
        loading: Rc<Cell<bool>>,
    ) -> Entity<TextInput> {
        let weak = cx.weak_entity();
        cx.new(|cx| {
            TextInput::new("", "30000", cx)
                .with_text_role(type_role::FIELD)
                .with_accent(accent)
                .on_change(move |text, window, cx| {
                    if loading.get() {
                        return;
                    }
                    if let Some(editor) = weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.timeout_changed(text, window, cx);
                        });
                    }
                })
        })
    }

    /// Builds the subprotocol list field, with the same loading guard as the
    /// timeout field.
    fn build_subprotocols_input(
        cx: &mut Context<Self>,
        accent: Rgba,
        loading: Rc<Cell<bool>>,
    ) -> Entity<TextInput> {
        let weak = cx.weak_entity();
        cx.new(|cx| {
            TextInput::new("", "graphql-ws, chat", cx)
                .with_accent(accent)
                .on_change(move |text, window, cx| {
                    if loading.get() {
                        return;
                    }
                    if let Some(editor) = weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.subprotocols_changed(text, window, cx);
                        });
                    }
                })
        })
    }

    /// Builds the request body area, routing edits and variable assignments
    /// back to the editor.
    fn build_body_input(
        cx: &mut Context<Self>,
        accent: Rgba,
        overlay: WeakEntity<Self>,
        loading: Rc<Cell<bool>>,
    ) -> Entity<TextArea> {
        let weak = cx.weak_entity();
        let assign_weak = cx.weak_entity();
        cx.new(|cx| {
            TextArea::new("", i18n::t(Key::EditorRequestBody), cx)
                .with_accent(accent)
                .with_line_numbers()
                .host_variable_overlay()
                .on_overlay_change(overlay_host(overlay))
                .on_change(move |text, spans, window, cx| {
                    if loading.get() {
                        return;
                    }
                    if let Some(editor) = weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.body_changed(text, spans, window, cx);
                        });
                    }
                })
                .on_assign_variable(move |name, value, window, cx| {
                    if let Some(editor) = assign_weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.report_assignment(name, value, window, cx);
                        });
                    }
                })
        })
    }

    /// Builds the Description tab's prose area.
    ///
    /// Unlike the body area it hosts no variable overlay and no line numbers:
    /// a description is plain prose, so placeholders stay literal and no
    /// completion or assignment is offered there.
    fn build_description_input(
        cx: &mut Context<Self>,
        accent: Rgba,
        loading: Rc<Cell<bool>>,
    ) -> Entity<TextArea> {
        let weak = cx.weak_entity();
        cx.new(|cx| {
            TextArea::new("", i18n::t(Key::EditorDescriptionPlaceholder), cx)
                .with_accent(accent)
                .on_change(move |text, _, window, cx| {
                    if loading.get() {
                        return;
                    }
                    if let Some(editor) = weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.description_changed(text, window, cx);
                        });
                    }
                })
        })
    }

    /// Builds the five credential fields the Auth tab switches between.
    fn build_auth_fields(
        cx: &mut Context<Self>,
        accent: Rgba,
        overlay: WeakEntity<Self>,
        loading: Rc<Cell<bool>>,
    ) -> AuthFields {
        let weak = cx.weak_entity();
        let mut input = |placeholder: &'static str, field: AuthField| {
            let weak = weak.clone();
            let assign_weak = cx.weak_entity();
            let overlay = overlay.clone();
            let loading = loading.clone();
            cx.new(move |cx| {
                TextInput::new("", placeholder, cx)
                    .with_accent(accent)
                    .host_variable_overlay()
                    .on_overlay_change(overlay_host(overlay))
                    .on_change(move |text, window, cx| {
                        if loading.get() {
                            return;
                        }
                        if let Some(editor) = weak.upgrade() {
                            editor.update(cx, |editor, cx| {
                                editor.auth_changed(field, text, window, cx);
                            });
                        }
                    })
                    .on_assign_variable(move |name, value, window, cx| {
                        if let Some(editor) = assign_weak.upgrade() {
                            editor.update(cx, |editor, cx| {
                                editor.report_assignment(name, value, window, cx);
                            });
                        }
                    })
            })
        };
        AuthFields {
            token: input(i18n::t(Key::AuthFieldToken), AuthField::Token),
            username: input(i18n::t(Key::AuthFieldUsername), AuthField::Username),
            password: input(i18n::t(Key::AuthFieldPassword), AuthField::Password),
            key: input(i18n::t(Key::AuthFieldKey), AuthField::Key),
            value: input(i18n::t(Key::ColumnValue), AuthField::Value),
        }
    }

    /// Builds the fields of the cookie add form.
    fn build_cookie_fields(cx: &mut Context<Self>, accent: Rgba) -> CookieFields {
        CookieFields {
            host: cx.new(|cx| TextInput::new("", "api.example.com", cx).with_accent(accent)),
            path: cx.new(|cx| TextInput::new("/", "/", cx).with_accent(accent)),
            name: cx.new(|cx| {
                TextInput::new("", i18n::t(Key::PlaceholderVariableName), cx).with_accent(accent)
            }),
            value: cx.new(|cx| {
                TextInput::new("", i18n::t(Key::PlaceholderVariableValue), cx).with_accent(accent)
            }),
        }
    }

    /// Builds an editor that reads and mutates the app's shared session jar.
    pub fn new_with_cookies(cx: &mut Context<Self>, cookies: Arc<CookieJar>) -> Self {
        let spec = RequestSpec::new("Untitled request");
        let loading = Rc::new(Cell::new(false));
        let accent = theme::protocol_accent(spec.protocol, spec.method);
        let overlay = cx.weak_entity();
        // The box needs a way back to the editor that owns the open state, but
        // the editor owns the box; a weak handle keeps the pair acyclic.
        let script_editor = cx.weak_entity();

        let url_input = Self::build_url_input(cx, accent, overlay.clone(), loading.clone());
        let timeout_input = Self::build_timeout_input(cx, accent, loading.clone());
        let subprotocols_input = Self::build_subprotocols_input(cx, accent, loading.clone());
        let body_input = Self::build_body_input(cx, accent, overlay.clone(), loading.clone());
        let description_input = Self::build_description_input(cx, accent, loading.clone());
        let auth_fields = Self::build_auth_fields(cx, accent, overlay, loading.clone());
        let cookie_fields = Self::build_cookie_fields(cx, accent);
        let cookies_clear_focus = cx.focus_handle();
        let cookies_focus = cx.focus_handle();
        let table_menu_focus = cx.focus_handle();
        let script_focus = cx.focus_handle();
        let script_view = cx.new(|cx| ScriptPreview::new(script_editor, cx));
        let description_read = cx.new(DescriptionRead::new);
        description_read.update(cx, |read, cx| read.set_accent(accent, cx));

        let mut editor = Self {
            method: spec.method,
            protocol: spec.protocol,
            url: spec.url,
            timeout_ms: spec.timeout_ms,
            subprotocols: spec.subprotocols,
            generated: Vec::new(),
            url_revision: 0,
            body_revision: 0,
            draft_generation: 0,
            url_validation: None,
            body_validation: None,
            json_check: None,
            json_format_generation: 0,
            json_formatting: false,
            #[cfg(test)]
            body_validations: Cell::new(0),
            #[cfg(test)]
            body_resolutions: Cell::new(0),
            #[cfg(test)]
            template_builds: Cell::new(0),
            resolved_url: None,
            url_input,
            timeout_input,
            subprotocols_input,
            body_input,
            body_mode: BodyMode::None,
            body_text: SharedString::default(),
            body_spans: PlaceholderSpans::default(),
            description_input,
            description_text: String::new(),
            description_mode: DescriptionMode::Read,
            description_read,
            file_path: String::new(),
            workspace: None,
            file_notice: None,
            file_facts: FileFacts::default(),
            activation: None,
            #[cfg(test)]
            metadata_reads: 0,
            auth_kind: AuthKind::None,
            auth_location: ApiKeyLocation::Header,
            auth_text: AuthText::default(),
            auth_fields,
            cookies,
            cookie_fields,
            cookie_form_error: None,
            cookies_clear_open: false,
            cookies_clear_focus,
            cookies_open: false,
            cookies_focus,
            cookies_focus_pending: false,
            cookies_add_open: false,
            cookies_add_focus_pending: false,
            cookies_selection: None,
            cookies_selecting: false,
            tab: RequestTab::Params,
            tab_scroll: ScrollHandle::new(),
            section_tab_scroll: ScrollHandle::new(),
            section_tab_glide: Rc::new(Cell::new(0)),
            first_frame_table_repaint: false,
            table_scroll: UniformListScrollHandle::new(),
            focused_table_cell: None,
            pending_table_focus: None,
            table_menu_anchor: None,
            table_view_marker: None,
            mounted_table_rows: Cell::new(None),
            #[cfg(test)]
            rows_constructed: Cell::new(0),
            #[cfg(test)]
            table_renders: Cell::new(0),
            #[cfg(test)]
            first_frame_rows: Cell::new(None),
            cookies_scroll: ScrollHandle::new(),
            method_menu_open: false,
            table_menu: None,
            table_menu_focus,
            cookie_menu: None,
            header_rows: Vec::new(),
            query_rows: Vec::new(),
            form_rows: Vec::new(),
            multipart_rows: Vec::new(),
            next_row_id: 0,
            loading,
            url_error: None,
            body_error: None,
            timeout_error: None,
            url_touched: false,
            body_touched: false,
            reveal_errors: false,
            on_change: None,
            on_tab_change: None,
            on_overlay_change: None,
            on_cookies_changed: None,
            variable_catalog: VariableCatalog::default(),
            on_assign_variable: None,
            script_preview: None,
            script_text: String::new(),
            script_notice: None,
            script_jar_note: JarCookieNote::None,
            script_view,
            script_focus,
            script_focus_pending: false,
            on_script_change: None,
            workspace_owner: None,
        };
        editor.refresh_validation();
        editor
    }

    /// Points the editor at the workspace recorded upload paths resolve against.
    /// Switching workspaces opens a new window, so one editor never sees two
    /// stores.
    pub fn set_workspace(&mut self, workspace: Option<WorkspaceStore>, cx: &mut Context<Self>) {
        self.workspace = workspace;
        // The draft may have loaded before the store was known, so a relative
        // upload path only resolves now.
        self.refresh_file_facts(cx);
        cx.notify();
    }

    /// Points the editor at the app whose workspace generation its tab
    /// snapshots carry. The shell calls this once when it builds the tab.
    pub(crate) fn set_workspace_owner(&mut self, owner: WeakEntity<crate::app::AppState>) {
        self.workspace_owner = Some(owner);
    }

    /// The workspace generation a tab snapshot carries. A standalone editor
    /// has no workspace and reports zero.
    pub(crate) fn workspace_generation(&self, cx: &App) -> u64 {
        self.workspace_owner
            .as_ref()
            .and_then(|owner| owner.upgrade())
            .map(|state| state.read(cx).workspace().navigation_generation())
            .unwrap_or(0)
    }

    /// Installs the callback invoked after every edit. Loading a request does
    /// not invoke it.
    pub fn set_on_change(
        &mut self,
        handler: impl Fn(DraftChange, &mut Window, &mut App) + 'static,
    ) {
        self.on_change = Some(Box::new(handler));
    }

    /// Installs the callback invoked after the user selects a different
    /// section tab. Loading a request does not invoke it.
    pub fn set_on_tab_change(&mut self, handler: impl Fn(RequestTab, &mut App) + 'static) {
        self.on_tab_change = Some(Box::new(handler));
    }

    /// Reports a user-selected section to whoever remembers positions.
    fn emit_tab_change(&self, cx: &mut Context<Self>) {
        if let Some(handler) = self.on_tab_change.as_ref() {
            handler(self.tab, cx);
        }
    }

    /// Installs the callback invoked when a field's floating assist card opens,
    /// closes, moves, or changes its highlight. The app shell mounts those
    /// cards, so it needs this to redraw them.
    pub fn set_on_overlay_change(&mut self, handler: impl Fn(&mut App) + 'static) {
        self.on_overlay_change = Some(Box::new(handler));
    }

    /// Reports a field's changed card to whoever mounts it.
    fn emit_overlay_change(&self, cx: &mut Context<Self>) {
        if let Some(handler) = self.on_overlay_change.as_ref() {
            handler(cx);
        }
    }

    /// Installs the callback invoked after the cookie dialog changes the jar.
    pub fn set_on_cookies_changed(&mut self, handler: impl Fn(&mut App) + 'static) {
        self.on_cookies_changed = Some(Box::new(handler));
    }

    /// Reports a jar change to whoever reports the jar's live state.
    fn emit_cookies_changed(&self, cx: &mut Context<Self>) {
        if let Some(handler) = self.on_cookies_changed.as_ref() {
            handler(cx);
        }
    }

    /// Installs the workspace owner's callback for quick variable assignment.
    pub fn set_on_assign_variable(
        &mut self,
        handler: impl Fn(String, String, &mut Window, &mut App) + 'static,
    ) {
        self.on_assign_variable = Some(Box::new(handler));
    }

    /// Installs the callback invoked when the preview opens, closes, or changes
    /// format. The app renders the script because it knows the variables.
    pub fn set_on_script_change(&mut self, handler: impl Fn(&mut App) + 'static) {
        self.on_script_change = Some(Box::new(handler));
    }

    fn emit_script_change(&self, cx: &mut Context<Self>) {
        if let Some(handler) = self.on_script_change.as_ref() {
            handler(cx);
        }
        cx.notify();
    }

    /// Opens the preview in cURL format, or closes it when already open.
    ///
    /// The URL input is untouched: this is a sibling control, not a field
    /// accessory, so caret, selection, and undo stay exactly as they were.
    pub fn toggle_script_preview(&mut self, cx: &mut Context<Self>) {
        // The HTTP preview describes a request a handshake never sends, so a
        // WebSocket draft neither shows the control nor opens the dialog.
        if self.script_preview.is_none() && self.protocol == RequestProtocol::WebSocket {
            return;
        }
        match self.script_preview {
            None => {
                // Opening starts a fresh snapshot: any text from a previous
                // open is dropped, and the app renders the script once from the
                // draft as it is now.
                self.script_preview = Some(ScriptFormat::Curl);
                self.script_text.clear();
                self.script_notice = None;
                self.script_jar_note = JarCookieNote::None;
                self.script_focus_pending = true;
                self.script_view.update(cx, |view, cx| {
                    view.set_format(ScriptFormat::Curl, cx);
                    view.set_text(String::new(), None, JarCookieNote::None, cx);
                });
            }
            Some(_) => {
                self.script_preview = None;
                self.script_text.clear();
                self.script_notice = None;
                self.script_jar_note = JarCookieNote::None;
                self.script_focus_pending = false;
                self.script_view.update(cx, |view, cx| {
                    view.set_text(String::new(), None, JarCookieNote::None, cx)
                });
            }
        }
        self.emit_script_change(cx);
    }

    /// Closes an open preview. The dialog's Close control, its backdrop, and
    /// Escape all route here.
    pub(crate) fn close_script_preview(&mut self, cx: &mut Context<Self>) {
        if self.script_preview.is_some() {
            self.toggle_script_preview(cx);
        }
    }

    /// Opens the Cookies dialog over an open script preview.
    ///
    /// The preview stays open; the shell mounts one window-level overlay at a
    /// time, so the dialog takes the screen and the preview returns, unchanged,
    /// when it closes. Discarding the preview here would lose the script the
    /// user was about to copy just because they looked at the jar.
    pub(crate) fn show_jar_cookies(&mut self, cx: &mut Context<Self>) {
        self.open_cookies(cx);
    }

    /// The read-only box that presents the script.
    pub fn script_view(&self) -> Entity<ScriptPreview> {
        self.script_view.clone()
    }

    /// Focus for the preview dialog's panel, so Escape reaches its handler.
    pub(crate) fn script_focus(&self) -> FocusHandle {
        self.script_focus.clone()
    }

    /// The format the preview shows, or `None` while it is closed.
    pub fn script_preview_format(&self) -> Option<ScriptFormat> {
        self.script_preview
    }

    /// The rendered script the preview box shows.
    #[cfg(test)]
    pub fn script_text(&self) -> &str {
        &self.script_text
    }

    /// The one-line problem shown above the script, if any.
    #[cfg(test)]
    pub fn script_notice(&self) -> Option<&str> {
        self.script_notice.as_deref()
    }

    /// What the jar contributes to the open preview's request.
    #[cfg(test)]
    pub fn script_jar_note(&self) -> JarCookieNote {
        self.script_jar_note
    }

    /// Switches an open preview to `format` without closing it.
    pub fn set_script_format(&mut self, format: ScriptFormat, cx: &mut Context<Self>) {
        if self.script_preview == Some(format) {
            return;
        }
        self.script_preview = Some(format);
        self.script_view
            .update(cx, |view, cx| view.set_format(format, cx));
        self.emit_script_change(cx);
    }

    /// Replaces the rendered script, its notice, and the jar's captured
    /// contribution. `AppState` calls this when the preview opens and when its
    /// format changes; all three are a snapshot, so later draft or variable
    /// edits do not touch them.
    pub fn set_script_preview(
        &mut self,
        text: String,
        notice: Option<String>,
        jar_note: JarCookieNote,
        cx: &mut Context<Self>,
    ) {
        if self.script_text == text
            && self.script_notice == notice
            && self.script_jar_note == jar_note
        {
            return;
        }
        self.script_text = text.clone();
        self.script_notice = notice.clone();
        self.script_jar_note = jar_note;
        self.script_view
            .update(cx, |view, cx| view.set_text(text, notice, jar_note, cx));
        cx.notify();
    }

    /// Records the URL Send would use for the current draft, or `None` when the
    /// app has not resolved one. `AppState` owns resolution because only it
    /// knows the active variable values.
    pub fn set_resolved_url(&mut self, url: Option<String>, cx: &mut Context<Self>) {
        if self.resolved_url == url {
            return;
        }
        self.resolved_url = url;
        cx.notify();
    }

    /// The URL the app pushed for this draft, if any.
    #[cfg(test)]
    pub fn resolved_url(&self) -> Option<&str> {
        self.resolved_url.as_deref()
    }

    /// The URL the cookie dialog matches against: the resolved draft when the
    /// app pushed one, otherwise the raw draft text. A bare editor (unit tests
    /// construct one) has nothing else to offer.
    fn request_url_text(&self) -> &str {
        self.resolved_url.as_deref().unwrap_or(&self.url)
    }

    /// Pushes the merged variable names into every template-capable field.
    pub fn set_variable_catalog(&mut self, catalog: VariableCatalog, cx: &mut Context<Self>) {
        if self.variable_catalog == catalog {
            return;
        }
        self.variable_catalog = catalog.clone();
        for input in self.template_inputs() {
            input.update(cx, |input, cx| {
                input.set_variable_catalog(catalog.clone(), cx)
            });
        }
        self.body_input
            .update(cx, |input, cx| input.set_variable_catalog(catalog, cx));
        // Defining or removing a name can turn the same draft valid or
        // invalid, but only fields that carry placeholders can move. A
        // placeholder-free half keeps its cached outcome — and a large JSON
        // syntax check already installed or running for it — across the push,
        // so an environment switch never re-parses a multi-megabyte body or
        // re-resolves a long row set.
        let url_can_move = self.url_half_reads_catalog();
        let body_can_move = self
            .body_validation
            .as_ref()
            .is_none_or(|validation| validation.catalog_dependent);
        if url_can_move && body_can_move {
            self.refresh_validation();
        } else if url_can_move {
            self.refresh_url_validation();
        } else if body_can_move {
            self.refresh_body_validation();
        }
        self.schedule_json_check(cx);
        if url_can_move || body_can_move {
            cx.notify();
        }
    }

    /// Whether any text feeding the URL half carries a placeholder. Only a
    /// placeholder reads the catalog; without one the same text resolves
    /// identically under every catalog, so a push cannot move the URL outcome
    /// and must not clone, resolve, or validate the loaded rows for it.
    fn url_half_reads_catalog(&self) -> bool {
        let auth = &self.auth_text;
        [
            self.url.as_str(),
            auth.token.as_str(),
            auth.username.as_str(),
            auth.password.as_str(),
            auth.key.as_str(),
            auth.value.as_str(),
        ]
        .into_iter()
        .any(|text| text.contains("{{"))
            || [RowKind::Header, RowKind::Query].into_iter().any(|kind| {
                self.rows(kind)
                    .iter()
                    .any(|row| row.key_text.contains("{{") || row.value_text.contains("{{"))
            })
    }

    /// Every text field whose content is templated at Send time. The request
    /// name, method, and timeout intentionally do not take part.
    fn template_inputs(&self) -> Vec<Entity<TextInput>> {
        #[cfg(test)]
        self.template_builds.set(self.template_builds.get() + 1);
        let mut inputs = vec![self.url_input.clone()];
        inputs.extend([
            self.auth_fields.token.clone(),
            self.auth_fields.username.clone(),
            self.auth_fields.password.clone(),
            self.auth_fields.key.clone(),
            self.auth_fields.value.clone(),
        ]);
        for rows in [
            &self.header_rows,
            &self.query_rows,
            &self.form_rows,
            &self.multipart_rows,
        ] {
            for row in rows {
                inputs.push(row.key.clone());
                inputs.push(row.value.clone());
            }
        }
        inputs
    }

    fn report_assignment(
        &mut self,
        name: String,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(handler) = self.on_assign_variable.as_ref() {
            handler(name, value, window, cx);
        }
    }

    /// The overlay owned by a focused template field, by a field whose
    /// assignment card is open, or by the field under the pointer. The shell
    /// mounts the returned card at the app root so pane clipping cannot cut it
    /// off. An open editing menu comes before any assist card: right-clicking
    /// dismisses the card and opens the menu in its place.
    pub(crate) fn variable_overlay(&self, window: &Window, cx: &App) -> Option<AnyElement> {
        // Every pass below looks at the same fields; build the list once.
        let fields = self.template_inputs();
        // Cells of an active table whose row is not mounted keep their state
        // (the field entity survives), but their floating layers must not be
        // painted at the coordinates the row used to occupy. Hiding them is
        // the editor's only lever: a field's own menu state is private.
        let mask = self.table_field_mask();
        let allows = |slot: usize| match &mask {
            Some(mask) => mask.allows(slot),
            None => true,
        };
        let body = self.body_input.read(cx);
        if body.has_context_menu()
            && let Some(overlay) = body.context_menu_overlay(self.body_input.clone())
        {
            return Some(overlay);
        }
        for (slot, field) in fields.iter().enumerate() {
            if !allows(slot) {
                continue;
            }
            let input = field.read(cx);
            if input.has_context_menu()
                && let Some(overlay) = input.context_menu_overlay(field.clone())
            {
                return Some(overlay);
            }
        }
        // A card opened by typing or clicking wins over a hover card: the
        // pointer can rest on one field while the user works in another.
        if body.has_variable_overlay()
            && (body.has_variable_assignment() || body.focus_handle().is_focused(window))
            && let Some(overlay) = body.variable_overlay(self.body_input.clone(), window)
        {
            return Some(overlay);
        }
        for (slot, field) in fields.iter().enumerate() {
            if !allows(slot) {
                continue;
            }
            let input = field.read(cx);
            if input.has_variable_overlay()
                && (input.has_variable_assignment() || input.is_focused(window))
                && let Some(overlay) = input.variable_overlay(field.clone(), window)
            {
                return Some(overlay);
            }
        }
        // With no open card, the field under the pointer reports its value
        // whether or not it owns focus. A card that is open but that the first
        // pass skipped (an unfocused field's list, say) keeps precedence, so
        // the hover card does not replace it.
        if !body.has_variable_overlay()
            && body.has_variable_hover()
            && let Some(overlay) = body.variable_overlay(self.body_input.clone(), window)
        {
            return Some(overlay);
        }
        for (slot, field) in fields.iter().enumerate() {
            if !allows(slot) {
                continue;
            }
            let input = field.read(cx);
            if !input.has_variable_overlay()
                && input.has_variable_hover()
                && let Some(overlay) = input.variable_overlay(field.clone(), window)
            {
                return Some(overlay);
            }
        }
        None
    }

    /// Replaces the editor contents with `spec`.
    pub fn load(&mut self, spec: &RequestSpec, cx: &mut Context<Self>) {
        self.loading.set(true);
        // The previous draft's outcomes say nothing about this one.
        self.url_revision = self.url_revision.wrapping_add(1);
        self.body_revision = self.body_revision.wrapping_add(1);
        self.draft_generation = self.draft_generation.wrapping_add(1);
        let mut spec = spec.clone();
        spec.normalize_query();
        let spec = &spec;
        self.method = spec.method;
        self.protocol = spec.protocol;
        self.url = spec.url.clone();
        self.timeout_ms = spec.timeout_ms;
        self.subprotocols = spec.subprotocols.clone();
        self.body_mode = BodyMode::from_body(&spec.body);
        let body_text = match &spec.body {
            RequestBody::Json(text) | RequestBody::Text(text) => SharedString::new(text.clone()),
            _ => spec
                .body_drafts
                .text
                .as_deref()
                .map(SharedString::new)
                .unwrap_or_default(),
        };
        self.file_path = match &spec.body {
            RequestBody::File { path } => path.clone(),
            _ => spec.body_drafts.file.clone().unwrap_or_default(),
        };
        // An import failure belongs to the request it happened in.
        self.file_notice = None;
        self.url_error = None;
        self.body_error = None;
        self.timeout_error = None;
        self.url_touched = false;
        self.body_touched = false;
        self.reveal_errors = false;
        // The previous draft's resolution says nothing about this one.
        self.resolved_url = None;
        // The menu targets a row from the draft being replaced, and the row
        // block's scroll and focus belong to rows that are about to be
        // replaced too.
        self.table_menu = None;
        self.reset_table_view();

        // The field shows the rows as a query, not the stored base URL alone.
        let url = join_url_query(&spec.url, &spec.query);
        self.url_input
            .update(cx, |input, cx| input.set_content_from_view(url, cx));
        let timeout = spec.timeout_ms.map(|ms| ms.to_string()).unwrap_or_default();
        self.timeout_input
            .update(cx, |input, _| input.set_content_quiet(timeout));
        let subprotocols = spec.subprotocols.join(", ");
        self.subprotocols_input
            .update(cx, |input, _| input.set_content_quiet(subprotocols));
        // `set_content_quiet` fires no change, resets the viewport, and clears
        // the undo history, which is what a request-level replace needs: undo
        // cannot resurrect a discarded description.
        self.description_text = spec.description.clone();
        self.description_input.update(cx, |input, _| {
            input.set_content_quiet(spec.description.clone())
        });
        // A new request starts its prose at the top; the previous draft's
        // read position says nothing about it.
        self.description_read
            .update(cx, |read, cx| read.set_text(spec.description.clone(), cx));
        if spec.protocol == RequestProtocol::WebSocket && self.tab == RequestTab::Body {
            // The loaded draft offers no Body tab; keep the editor on a tab it
            // still has rather than presenting a field the protocol hides.
            self.tab = RequestTab::Params;
            self.reset_tab_scroll();
        }
        let body_syntax = self.body_mode.syntax();
        self.body_input.update(cx, |input, cx| {
            input.set_content_quiet(body_text.to_string());
            input.set_syntax(body_syntax, cx);
        });
        // The quiet load did not notify, so index the installed text now:
        // the stored spans cover this draft, and the first keystroke after
        // the load splices instead of walking a large body.
        self.set_body(body_text, None, cx);

        // Only the stored type survives a request change. The other types'
        // fields are cleared so another request never inherits a credential.
        self.auth_kind = AuthKind::from_auth(&spec.auth);
        self.auth_location = match &spec.auth {
            RequestAuth::ApiKey { location, .. } => *location,
            _ => ApiKeyLocation::Header,
        };
        self.auth_text = AuthText::default();
        match &spec.auth {
            RequestAuth::None => {}
            RequestAuth::Bearer { token } => self.auth_text.token = token.clone(),
            RequestAuth::Basic { username, password } => {
                self.auth_text.username = username.clone();
                self.auth_text.password = password.clone();
            }
            RequestAuth::ApiKey { key, value, .. } => {
                self.auth_text.key = key.clone();
                self.auth_text.value = value.clone();
            }
        }
        for (input, text) in [
            (&self.auth_fields.token, &self.auth_text.token),
            (&self.auth_fields.username, &self.auth_text.username),
            (&self.auth_fields.password, &self.auth_text.password),
            (&self.auth_fields.key, &self.auth_text.key),
            (&self.auth_fields.value, &self.auth_text.value),
        ] {
            input.update(cx, |input, _| input.set_content_quiet(text.clone()));
        }

        self.header_rows = self.rows_from(spec.headers.clone(), RowKind::Header, cx);
        self.query_rows = self.rows_from(spec.query.clone(), RowKind::Query, cx);
        let form = match &spec.body {
            RequestBody::Form(rows) => rows.clone(),
            _ => spec.body_drafts.form.clone(),
        };
        self.form_rows = self.rows_from(form, RowKind::Form, cx);
        let parts = match &spec.body {
            RequestBody::Multipart(parts) => parts.clone(),
            _ => spec.body_drafts.multipart.clone(),
        };
        self.multipart_rows = Vec::with_capacity(parts.len());
        for part in parts {
            let (key, value, enabled, file) = match part {
                MultipartPart::Text {
                    key,
                    value,
                    enabled,
                } => (key, value, enabled, false),
                MultipartPart::File { key, path, enabled } => (key, path, enabled, true),
            };
            let mut row = self.make_row(RowKind::Multipart, key, value, enabled, cx);
            row.file = file;
            self.multipart_rows.push(row);
        }

        if self.cookies_open {
            // Host and path default from the request the form now describes.
            self.reset_cookie_form(cx);
        }
        self.sync_accents(cx);
        self.read_file_facts();
        self.refresh_multipart_file_facts();
        self.loading.set(false);
        self.refresh_validation();
        self.schedule_json_check(cx);
        cx.notify();
    }

    /// The draft this editor's fields describe, assembled for tests and for the
    /// read-only validation pass. The editor holds no second draft: every field
    /// comes from the value the editor is currently presenting.
    fn current_spec(&self) -> RequestSpec {
        let mut spec = RequestSpec::new("Request");
        spec.method = self.method;
        spec.protocol = self.protocol;
        spec.url = self.url.clone();
        spec.description = self.description_text.clone();
        spec.subprotocols = self.subprotocols.clone();
        spec.headers = self.key_values(RowKind::Header);
        spec.query = self.key_values(RowKind::Query);
        spec.body = self.body_for_mode(self.body_mode);
        spec.timeout_ms = self.timeout_ms;
        spec.auth = self.auth_from_fields();
        spec
    }

    #[cfg(test)]
    pub fn spec(&self) -> RequestSpec {
        let mut spec = self.current_spec();
        spec.body_drafts = self.drafts_for(self.body_mode);
        spec
    }

    /// The URL field, rendered by the pane in its primary row.
    pub(crate) fn url_input(&self) -> Entity<TextInput> {
        self.url_input.clone()
    }

    /// The URL error, but only once feedback is meaningful: after the field was
    /// edited in this draft or after a Send attempt revealed the errors.
    pub(crate) fn url_error(&self) -> Option<&str> {
        (self.url_touched || self.reveal_errors)
            .then_some(self.url_error.as_deref())
            .flatten()
    }

    /// The body error under the same gate as [`Self::url_error`].
    fn body_error(&self) -> Option<&str> {
        (self.body_touched || self.reveal_errors)
            .then_some(self.body_error.as_deref())
            .flatten()
    }

    /// Makes every computed validation message visible, without changing the
    /// draft. Called when a Send attempt is rejected, so the user sees what
    /// blocked it.
    pub(crate) fn reveal_validation(&mut self, cx: &mut Context<Self>) {
        if !self.reveal_errors {
            self.reveal_errors = true;
            cx.notify();
        }
    }

    pub(crate) fn method(&self) -> HttpMethod {
        self.method
    }

    pub(crate) fn protocol(&self) -> RequestProtocol {
        self.protocol
    }

    /// Switches the draft's protocol. Fields belonging to the other protocol
    /// stay in the editor, so a round trip loses nothing; only the presented
    /// tabs change.
    pub(crate) fn set_protocol(
        &mut self,
        protocol: RequestProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.protocol == protocol {
            return;
        }
        self.protocol = protocol;
        self.method_menu_open = false;
        if protocol == RequestProtocol::WebSocket {
            if self.tab == RequestTab::Body {
                self.tab = RequestTab::Params;
                self.reset_tab_scroll();
            }
            self.close_script_preview(cx);
        }
        self.sync_accents(cx);
        self.refresh_validation();
        self.schedule_json_check(cx);
        self.emit_change(DraftChange::Protocol(protocol), window, cx);
        cx.notify();
    }

    pub(crate) fn tab(&self) -> RequestTab {
        self.tab
    }

    /// The section tab row's horizontal scroll, for the pane that renders the
    /// chips.
    pub(crate) fn section_tab_scroll(&self) -> ScrollHandle {
        self.section_tab_scroll.clone()
    }

    /// The section row's scroll-arrow generation, shared by its two edges.
    pub(crate) fn section_tab_glide(&self) -> Rc<Cell<u64>> {
        self.section_tab_glide.clone()
    }

    #[cfg(test)]
    pub(crate) fn cookie_field(&self, field: CookieField) -> Entity<TextInput> {
        match field {
            CookieField::Host => self.cookie_fields.host.clone(),
            CookieField::Path => self.cookie_fields.path.clone(),
            CookieField::Name => self.cookie_fields.name.clone(),
            CookieField::Value => self.cookie_fields.value.clone(),
        }
    }

    /// The jar this editor's dialog reads. App tests assert that every tab
    /// shares the app's one jar.
    #[cfg(test)]
    pub(crate) fn cookies(&self) -> &Arc<CookieJar> {
        &self.cookies
    }

    pub(crate) fn method_menu_open(&self) -> bool {
        self.method_menu_open
    }

    pub(crate) fn set_tab(&mut self, tab: RequestTab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.apply_tab(tab, cx);
        self.emit_tab_change(cx);
    }

    /// Restores a remembered section without reporting it as a user choice.
    /// WebSocket drafts have no Body section, so Body selects Params.
    pub(crate) fn apply_section(&mut self, tab: RequestTab, cx: &mut Context<Self>) {
        let tab = if tab == RequestTab::Body && self.protocol == RequestProtocol::WebSocket {
            RequestTab::Params
        } else {
            tab
        };
        if self.tab == tab {
            return;
        }
        self.apply_tab(tab, cx);
    }

    /// Presents a section and drops per-tab presentation state. Silent; the
    /// user path reports the change on top of this.
    fn apply_tab(&mut self, tab: RequestTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.reset_tab_scroll();
        self.method_menu_open = false;
        // The menu targets a table on the tab being left.
        self.table_menu = None;
        self.cookies_clear_open = false;
        self.emit_overlay_change(cx);
        cx.notify();
    }

    /// Each tab is its own document; a scroll position earned in one must not
    /// pin the next tab's content below its top.
    fn reset_tab_scroll(&mut self) {
        self.tab_scroll.set_offset(point(px(0.), px(0.)));
        self.reset_table_view();
    }

    /// The jar dialog's table scroll handle. The dialog snapshots its rows on
    /// every render, so the tracked handle has to come from the editor.
    pub(crate) fn cookies_scroll(&self) -> &ScrollHandle {
        &self.cookies_scroll
    }

    /// Opens the session jar's dialog on this editor's draft. The host and
    /// path fields start from the request the form describes now.
    pub(crate) fn open_cookies(&mut self, cx: &mut Context<Self>) {
        self.method_menu_open = false;
        self.table_menu = None;
        self.table_menu_anchor = None;
        self.cookie_menu = None;
        self.reset_cookie_form(cx);
        self.cookies_open = true;
        self.cookies_focus_pending = true;
        self.cookies_add_open = false;
        self.cookies_add_focus_pending = false;
        self.cookies_selection = None;
        self.cookies_selecting = false;
        self.cookies_scroll.set_offset(point(px(0.), px(0.)));
        self.emit_overlay_change(cx);
        cx.notify();
    }

    /// Closes the jar's dialog without clearing anything. A script preview that
    /// was open underneath takes focus back, so Escape and the keyboard land
    /// where the user left off.
    pub(crate) fn close_cookies(&mut self, cx: &mut Context<Self>) {
        if self.cookies_open {
            self.cookies_open = false;
            self.cookies_clear_open = false;
            self.cookies_focus_pending = false;
            self.cookies_add_open = false;
            self.cookies_add_focus_pending = false;
            self.cookies_selection = None;
            self.cookies_selecting = false;
            self.cookie_menu = None;
            if self.script_preview.is_some() {
                self.script_focus_pending = true;
            }
            self.emit_overlay_change(cx);
            cx.notify();
        }
    }

    pub(crate) fn cookies_open(&self) -> bool {
        self.cookies_open
    }

    /// Shows the add-cookie card over the table. Escape or Cancel closes it
    /// without adding anything.
    pub(crate) fn open_cookie_add(&mut self, cx: &mut Context<Self>) {
        self.cookies_add_open = true;
        self.cookies_add_focus_pending = true;
        self.cookie_form_error = None;
        self.cookies_selection = None;
        self.cookies_selecting = false;
        cx.notify();
    }

    pub(crate) fn close_cookie_add(&mut self, cx: &mut Context<Self>) {
        if self.cookies_add_open {
            self.cookies_add_open = false;
            self.cookies_add_focus_pending = false;
            self.cookie_form_error = None;
            // Hand focus back to the panel so Escape and Ctrl+C keep working.
            self.cookies_focus_pending = true;
            cx.notify();
        }
    }

    pub(crate) fn cookies_add_open(&self) -> bool {
        self.cookies_add_open
    }

    /// Starts a cell selection, or extends the existing one when `extend` is
    /// set (Shift-click). A plain press always replaces the selection.
    fn begin_cookie_selection(
        &mut self,
        row: usize,
        column: usize,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        match (&mut self.cookies_selection, extend) {
            (Some(selection), true) => selection.extend_to(row, column),
            _ => {
                self.cookies_selection = Some(CookieSelection::new(row, column));
            }
        }
        self.cookies_selecting = true;
        cx.notify();
    }

    fn extend_cookie_selection(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        if !self.cookies_selecting {
            return;
        }
        if let Some(selection) = &mut self.cookies_selection
            && selection.head() != (row, column)
        {
            selection.extend_to(row, column);
            cx.notify();
        }
    }

    fn finish_cookie_selection(&mut self, cx: &mut Context<Self>) {
        if self.cookies_selecting {
            self.cookies_selecting = false;
            cx.notify();
        }
    }

    /// What the dialog can say about what Send would attach from the jar.
    fn cookie_scope(&self) -> CookieScope {
        if has_manual_cookie_header(&self.current_spec()) {
            CookieScope::ManualHeader
        } else if draft_url(self.request_url_text()).is_some() {
            CookieScope::Url
        } else {
            CookieScope::Unknown
        }
    }

    /// The table's rows in display order, each paired with whether the current
    /// URL would send it, and what the dialog can say about the request.
    fn cookie_table_rows(&self) -> (Vec<(CookieInfo, bool)>, CookieScope) {
        let scope = self.cookie_scope();
        // A request `Cookie` header makes the transport skip the jar, so no
        // row is marked; an unparseable URL has nothing to match.
        let sent: HashSet<(String, String, String)> = if scope == CookieScope::Url {
            self.cookies
                .matching_text(self.request_url_text())
                .unwrap_or_default()
                .into_iter()
                .map(|cookie| (cookie.domain, cookie.path, cookie.name))
                .collect()
        } else {
            HashSet::new()
        };
        let mut rows: Vec<(CookieInfo, bool)> = self
            .cookies
            .snapshot()
            .into_iter()
            .map(|cookie| {
                let is_sent = sent.contains(&(
                    cookie.domain.clone(),
                    cookie.path.clone(),
                    cookie.name.clone(),
                ));
                (cookie, is_sent)
            })
            .collect();
        // The dialog stacks one table per domain, so rows are ordered the same
        // way the groups appear: domain, then path and name. Domain comparison
        // ignores case, as cookie matching does.
        rows.sort_by(|(a, _), (b, _)| {
            a.domain
                .to_ascii_lowercase()
                .cmp(&b.domain.to_ascii_lowercase())
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.name.cmp(&b.name))
        });
        (rows, scope)
    }

    /// The selected cells as tab-separated rows, or `None` when nothing is
    /// selected or the table changed under the selection.
    fn cookie_selection_text(&self) -> Option<String> {
        let selection = self.cookies_selection?;
        let (rows, _) = self.cookie_table_rows();
        let (first_row, last_row) = selection.rows();
        let (first_column, last_column) = selection.columns();
        if last_row >= rows.len() || last_column >= COOKIE_COLUMNS {
            return None;
        }
        let lines: Vec<String> = (first_row..=last_row)
            .map(|row| {
                (first_column..=last_column)
                    .map(|column| cookie_cell_text(&rows[row].0, column))
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect();
        Some(lines.join("\n"))
    }

    /// Whether the key/value table menu is open. The shell mirrors this into
    /// the overlay host, so the menu takes part in the one-menu rule.
    pub(crate) fn table_menu_open(&self) -> bool {
        self.table_menu.is_some()
    }

    /// The open table menu's position and target.
    #[cfg(test)]
    pub(crate) fn table_menu_state(&self) -> Option<TableMenuState> {
        self.table_menu
    }

    /// Opens the table menu at an already-clamped `position` and gives it
    /// keyboard focus, so `Escape` can close it. Opening it dismisses the
    /// method dropdown: at most one context menu is open.
    pub(crate) fn open_table_menu(
        &mut self,
        target: TableMenuTarget,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.method_menu_open = false;
        self.table_menu = Some(TableMenuState { position, target });
        // A manual position is not anchored to a row; row menus set the anchor
        // right after this call.
        self.table_menu_anchor = None;
        window.focus(&self.table_menu_focus);
        self.emit_overlay_change(cx);
        cx.notify();
    }

    /// Closes the table menu without touching any row.
    pub(crate) fn close_table_menu(&mut self, cx: &mut Context<Self>) {
        if self.table_menu.is_some() {
            self.table_menu = None;
            self.table_menu_anchor = None;
            self.emit_overlay_change(cx);
            cx.notify();
        }
    }

    pub(crate) fn toggle_method_menu(&mut self, cx: &mut Context<Self>) {
        self.method_menu_open = !self.method_menu_open;
        // The dropdown and the table menu never share the window.
        self.table_menu = None;
        self.table_menu_anchor = None;
        self.emit_overlay_change(cx);
        cx.notify();
    }

    /// Dismisses the command bar's dropdown. The shell calls this on any click
    /// that reaches it.
    pub(crate) fn close_method_menu(&mut self, cx: &mut Context<Self>) {
        if self.method_menu_open {
            self.method_menu_open = false;
            self.emit_overlay_change(cx);
            cx.notify();
        }
    }

    /// Selects a method from the dropdown: a method names an HTTP request, so
    /// the draft returns to HTTP first when it was a handshake.
    pub(crate) fn choose_method(
        &mut self,
        method: HttpMethod,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.method_menu_open = false;
        self.set_protocol(RequestProtocol::Http, window, cx);
        self.set_method(method, window, cx);
        self.emit_overlay_change(cx);
        cx.notify();
    }

    /// Selects a transport from the dropdown and closes it. Unlike
    /// [`Self::set_protocol`], re-choosing the current protocol still closes
    /// the menu.
    pub(crate) fn choose_protocol(
        &mut self,
        protocol: RequestProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.method_menu_open = false;
        self.set_protocol(protocol, window, cx);
        self.emit_overlay_change(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub fn timeout_input(&self) -> Entity<TextInput> {
        self.timeout_input.clone()
    }

    #[cfg(test)]
    pub fn subprotocols_input(&self) -> Entity<TextInput> {
        self.subprotocols_input.clone()
    }

    #[cfg(test)]
    pub fn body_input(&self) -> Entity<TextArea> {
        self.body_input.clone()
    }

    #[cfg(test)]
    pub fn body_text(&self) -> &str {
        &self.body_text
    }

    #[cfg(test)]
    pub fn description_input(&self) -> Entity<TextArea> {
        self.description_input.clone()
    }

    pub fn rows(&self, kind: RowKind) -> &[Row] {
        match kind {
            RowKind::Header => &self.header_rows,
            RowKind::Query => &self.query_rows,
            RowKind::Form => &self.form_rows,
            RowKind::Multipart => &self.multipart_rows,
        }
    }

    #[cfg(test)]
    pub fn row(&self, kind: RowKind, id: u64) -> Option<&Row> {
        self.rows(kind).iter().find(|row| row.id == id)
    }

    #[cfg(test)]
    pub fn timeout_error(&self) -> Option<&str> {
        self.timeout_error.as_deref()
    }

    pub fn set_method(&mut self, method: HttpMethod, window: &mut Window, cx: &mut Context<Self>) {
        if self.method == method {
            return;
        }
        self.method = method;
        self.sync_accents(cx);
        self.refresh_validation();
        self.schedule_json_check(cx);
        self.emit_change(DraftChange::Method(method), window, cx);
        cx.notify();
    }

    /// Pushes the request's accent into every field so focused outlines and
    /// halos stay in the request's color family: the method hue for HTTP and
    /// the fixed WebSocket hue for a handshake draft.
    fn sync_accents(&self, cx: &mut Context<Self>) {
        let accent = theme::protocol_accent(self.protocol, self.method);
        self.url_input
            .update(cx, |input, cx| input.set_accent(accent, cx));
        self.timeout_input
            .update(cx, |input, cx| input.set_accent(accent, cx));
        self.subprotocols_input
            .update(cx, |input, cx| input.set_accent(accent, cx));
        self.body_input
            .update(cx, |input, cx| input.set_accent(accent, cx));
        self.description_input
            .update(cx, |input, cx| input.set_accent(accent, cx));
        self.description_read
            .update(cx, |read, cx| read.set_accent(accent, cx));
        for input in [
            &self.auth_fields.token,
            &self.auth_fields.username,
            &self.auth_fields.password,
            &self.auth_fields.key,
            &self.auth_fields.value,
        ] {
            input.update(cx, |input, cx| input.set_accent(accent, cx));
        }
        for rows in [
            &self.header_rows,
            &self.query_rows,
            &self.form_rows,
            &self.multipart_rows,
        ] {
            for row in rows {
                row.key.update(cx, |input, cx| input.set_accent(accent, cx));
                row.value
                    .update(cx, |input, cx| input.set_accent(accent, cx));
            }
        }
    }

    pub fn set_body_mode(&mut self, mode: BodyMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.body_mode == mode {
            return;
        }
        self.body_mode = mode;
        // Form and Multipart each show a table; switching modes changes which
        // rows the inner viewport is showing.
        self.reset_table_view();
        let body = self.body_for_mode(mode);
        let change = DraftChange::BodySwitch {
            body,
            drafts: self.drafts_for(mode),
        };
        let syntax = mode.syntax();
        self.body_input
            .update(cx, |input, cx| input.set_syntax(syntax, cx));
        self.refresh_body_validation();
        self.schedule_json_check(cx);
        self.emit_change(change, window, cx);
        cx.notify();
    }

    /// Switches the Description tab between its editor and its read view. The
    /// text, the draft, and the save state are identical in both modes.
    pub fn set_description_mode(
        &mut self,
        mode: DescriptionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.description_mode == mode {
            return;
        }
        self.description_mode = mode;
        if mode == DescriptionMode::Read {
            // The editor is about to unmount. Focus must not stay on a field
            // that no longer exists, so drop it before the next frame.
            window.blur();
        }
        cx.notify();
    }

    /// Rewrites the JSON body with two-space indentation. The replacement is a
    /// single undo step. Invalid JSON leaves the text and caret untouched and
    /// reveals the existing inline error instead. A large body is formatted
    /// off the UI thread, with the toolbar saying so while it runs.
    pub fn format_body(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.body_mode != BodyMode::Json || self.body_text.trim().is_empty() {
            return;
        }
        if self.body_text.len() >= LARGE_JSON_CHECK {
            self.start_json_format(window, cx);
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&self.body_text) else {
            self.body_touched = true;
            self.refresh_body_validation();
            self.schedule_json_check(cx);
            cx.notify();
            return;
        };
        if let Ok(pretty) = serde_json::to_string_pretty(&value) {
            // The input's change callback updates this editor, so reporting
            // from inside `format_body` would re-enter it. Replace the text
            // quietly as one undo step, index it for the stored spans, and
            // report the change once from here.
            let pretty = SharedString::new(pretty);
            self.body_input.update(cx, |input, cx| {
                input.replace_content_quiet(pretty.to_string(), cx);
            });
            self.set_body(pretty.clone(), None, cx);
            self.refresh_body_validation();
            self.schedule_json_check(cx);
            self.emit_change(
                DraftChange::BodyText {
                    json: true,
                    text: pretty,
                },
                window,
                cx,
            );
            cx.notify();
        }
    }

    /// Formats a large JSON body in the background. The parse and the
    /// pretty-print both allocate and walk the whole text, so neither belongs
    /// on the frame path; the toolbar shows a hint until the result installs.
    fn start_json_format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.json_format_generation = self.json_format_generation.wrapping_add(1);
        let generation = self.json_format_generation;
        let revision = self.body_revision;
        self.json_formatting = true;
        let text = self.body_text.clone();
        cx.spawn_in(window, async move |this, cx| {
            let pretty = cx
                .background_spawn(async move {
                    serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .and_then(|value| serde_json::to_string_pretty(&value).ok())
                })
                .await;
            let _ = this.update_in(cx, |editor, window, cx| {
                editor.install_json_format(generation, revision, pretty, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Installs a background format when it still describes the current body.
    /// Editing the body or leaving JSON mode in the meantime wins.
    fn install_json_format(
        &mut self,
        generation: u64,
        revision: u64,
        pretty: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.json_format_generation {
            return;
        }
        self.json_formatting = false;
        if revision != self.body_revision || self.body_mode != BodyMode::Json {
            cx.notify();
            return;
        }
        let Some(pretty) = pretty else {
            self.body_touched = true;
            self.refresh_body_validation();
            self.schedule_json_check(cx);
            cx.notify();
            return;
        };
        // The installed text supersedes any check still waiting to run.
        self.json_check = None;
        let pretty = SharedString::new(pretty);
        self.body_input.update(cx, |input, cx| {
            input.replace_content_quiet(pretty.to_string(), cx);
        });
        self.set_body(pretty.clone(), None, cx);
        self.refresh_body_validation();
        // A successful pretty-print proves the text is valid, so skip the
        // redundant background check the size rule would otherwise start.
        if let Some(validation) = self.body_validation.as_mut() {
            validation.error = None;
            validation.checking_json = false;
        }
        self.compose_validation();
        self.emit_change(
            DraftChange::BodyText {
                json: true,
                text: pretty,
            },
            window,
            cx,
        );
        cx.notify();
    }

    /// The File mode's **Choose…** action: record the picked file's path and
    /// make it the File body.
    pub fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The test platform has no open-file dialog. Tests call `import_upload`
        // with a concrete source path instead.
        if cfg!(test) {
            cx.notify();
            return;
        }
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(i18n::t(Key::PromptChooseUpload).into()),
        });
        let this = cx.weak_entity();
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |editor, window, cx| {
                editor.import_upload(&path, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Records `source` as the File body. A failed import is only a muted
    /// notice; Send reports the missing file, so no red error appears here.
    pub fn import_upload(&mut self, source: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.clone() else {
            self.file_notice = Some(i18n::t(Key::EditorMissingFile).to_owned());
            cx.notify();
            return;
        };
        match workspace.record_file(source) {
            Ok(recorded) => {
                self.file_notice = None;
                self.set_file_body(recorded, window, cx);
            }
            Err(error) => {
                self.file_notice = Some(i18n::msg(MessageKey::ImportFailed, &[&error]));
                cx.notify();
            }
        }
    }

    /// Records `path` as the File body and switches the mode to File.
    pub fn set_file_body(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.file_path = path;
        self.body_mode = BodyMode::File;
        self.body_input
            .update(cx, |input, cx| input.set_syntax(Syntax::Plain, cx));
        self.refresh_file_facts(cx);
        self.emit_change(DraftChange::BodyFile(self.file_path.clone()), window, cx);
        cx.notify();
    }

    /// A multipart file row's **Choose…** action.
    pub fn choose_row_file(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if cfg!(test) {
            cx.notify();
            return;
        }
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(i18n::t(Key::PromptChooseUpload).into()),
        });
        let this = cx.weak_entity();
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |editor, window, cx| {
                editor.import_row_file(id, &path, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Records `source` and points a multipart file row's value cell at the
    /// recorded path.
    pub fn import_row_file(
        &mut self,
        id: u64,
        source: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.clone() else {
            self.file_notice = Some(i18n::t(Key::EditorMissingFile).to_owned());
            cx.notify();
            return;
        };
        match workspace.record_file(source) {
            Ok(recorded) => {
                self.file_notice = None;
                self.set_row_value(RowKind::Multipart, id, recorded, window, cx);
            }
            Err(error) => {
                self.file_notice = Some(i18n::msg(MessageKey::ImportFailed, &[&error]));
                cx.notify();
            }
        }
    }

    /// Handles files dropped on the File body card. The body takes exactly one
    /// file, so a zero- or multi-file drop is refused before anything is
    /// recorded; the one file is recorded off the UI thread.
    pub fn drop_files_on_body(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.len() != 1 {
            self.file_notice = Some(i18n::t(Key::EditorDropOneFile).to_owned());
            cx.notify();
            return;
        }
        self.spawn_drop_import(DropTarget::Body, paths, window, cx);
    }

    /// Handles files dropped on a multipart file row. Every path becomes a file
    /// part, in drop order, with the first replacing the row's own value.
    pub fn drop_files_on_multipart(
        &mut self,
        row_id: u64,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        self.spawn_drop_import(DropTarget::Multipart(row_id), paths, window, cx);
    }

    /// Records the dropped paths off the UI thread, then applies the result only
    /// if the draft is still the one it started in.
    fn spawn_drop_import(
        &mut self,
        target: DropTarget,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.clone() else {
            self.file_notice = Some(i18n::t(Key::EditorMissingFile).to_owned());
            cx.notify();
            return;
        };
        let generation = self.draft_generation;
        let paths = paths.to_vec();
        cx.spawn_in(window, async move |this, cx| {
            let imported = cx
                .background_spawn(async move { import_dropped_files(&workspace, &paths) })
                .await;
            let _ = this.update_in(cx, |editor, window, cx| {
                editor.apply_file_drop(target, generation, imported, window, cx);
            });
        })
        .detach();
    }

    /// Applies a completed drop. A result from a draft that has since been
    /// replaced is discarded, as is one whose multipart target row is gone.
    fn apply_file_drop(
        &mut self,
        target: DropTarget,
        generation: u64,
        result: Result<Vec<String>, DropImportError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.draft_generation {
            return;
        }
        let imported = match result {
            Ok(imported) => imported,
            Err(error) => {
                self.file_notice = Some(match error {
                    DropImportError::Folder => i18n::t(Key::EditorDropFolderRefused).to_owned(),
                    DropImportError::Import(error) => {
                        i18n::msg(MessageKey::ImportFailed, &[&error])
                    }
                });
                cx.notify();
                return;
            }
        };
        match target {
            DropTarget::Body => {
                let Some(recorded) = imported.into_iter().next() else {
                    return;
                };
                self.file_notice = None;
                self.set_file_body(recorded, window, cx);
            }
            DropTarget::Multipart(row_id) => {
                self.apply_multipart_drop(row_id, imported, window, cx);
            }
        }
    }

    /// Writes a dropped batch to its multipart row: the first file takes the
    /// row's value, and each remaining file becomes a new file row directly
    /// after the rows already applied. A deleted or retargeted row discards the
    /// whole batch.
    fn apply_multipart_drop(
        &mut self,
        row_id: u64,
        imported: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .multipart_rows
            .iter()
            .position(|row| row.id == row_id && row.file)
        else {
            return;
        };
        // Every dropped file is another part of the same field: each added
        // row copies the affected row's name and enabled state, so a named row
        // sends the whole batch (multipart allows repeated names) and a
        // disabled row stays out of the request.
        let (key, enabled) = {
            let row = &self.multipart_rows[index];
            (row.key_text.clone(), row.enabled)
        };
        self.file_notice = None;
        for (offset, recorded) in imported.into_iter().enumerate() {
            if offset == 0 {
                self.set_row_value(RowKind::Multipart, row_id, recorded, window, cx);
            } else {
                let mut row = self.make_row(RowKind::Multipart, key.clone(), recorded, enabled, cx);
                row.file = true;
                self.splice_row_at(RowKind::Multipart, index + offset, row, window, cx);
            }
        }
    }

    /// Adds a multipart row, either a text field or a file part, and focuses
    /// its key cell so the row is named right away.
    pub fn add_multipart_row(
        &mut self,
        file: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let mut row = self.make_row(RowKind::Multipart, String::new(), String::new(), true, cx);
        row.file = file;
        let index = self.multipart_rows.len();
        self.insert_row_at(RowKind::Multipart, index, row, window, cx)
    }

    /// Writes a row's value cell without going through its change callback, so
    /// an import is one edit reported from here.
    fn set_row_value(
        &mut self,
        kind: RowKind,
        id: u64,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.rows_mut(kind).iter_mut().find(|row| row.id == id) {
            row.value_text = value.clone();
            row.value
                .update(cx, |input, _| input.set_content_quiet(value));
        }
        if kind == RowKind::Multipart {
            // The row now points at another file; recompute its missing hint
            // here, once, instead of from the repaint that follows.
            self.refresh_row_file_fact(id);
        }
        self.refresh_rows_validation(kind);
        self.emit_rows(kind, window, cx);
        cx.notify();
    }

    /// Splices a prepared row into `kind` at `index`, projects the Query URL,
    /// refreshes validation, and reports the rows. A drop uses this so it can
    /// append rows without moving the caret.
    fn splice_row_at(
        &mut self,
        kind: RowKind,
        index: usize,
        row: Row,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = row.id;
        let rows = self.rows_mut(kind);
        let index = index.min(rows.len());
        rows.insert(index, row);
        if kind == RowKind::Query {
            self.project_url(window, cx);
        }
        if kind == RowKind::Multipart {
            // A duplicated or dropped file row may already name a missing
            // file; the hint is settled once here rather than from render.
            self.refresh_row_file_fact(id);
        }
        self.refresh_rows_validation(kind);
        self.emit_rows(kind, window, cx);
        id
    }

    /// Splices a prepared row into `kind` at `index`, reports it, and puts the
    /// caret in the new key cell. Adding and duplicating share this so the two
    /// cannot drift.
    fn insert_row_at(
        &mut self,
        kind: RowKind,
        index: usize,
        row: Row,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = row.id;
        let index = index.min(self.rows(kind).len());
        self.splice_row_at(kind, index, row, window, cx);
        // A new row is always followed by naming it, so the caret lands in the
        // new key cell instead of leaving the empty row behind the keyboard.
        // For a long table this also scrolls the row into view before focus.
        self.focus_table_cell(kind, index, TableCellPart::Key, window, cx);
        id
    }

    pub fn add_row(&mut self, kind: RowKind, window: &mut Window, cx: &mut Context<Self>) -> u64 {
        let row = self.make_row(kind, String::new(), String::new(), true, cx);
        let index = self.rows(kind).len();
        self.insert_row_at(kind, index, row, window, cx)
    }

    /// Copies the row `id` into a fresh row directly below it. The copy carries
    /// the key, value, enabled state, and part kind (a Multipart file keeps its
    /// path) but has its own identity and cells, so editing it leaves the source
    /// untouched. A stale id changes nothing.
    pub fn duplicate_row(
        &mut self,
        kind: RowKind,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let index = self.rows(kind).iter().position(|row| row.id == id)?;
        let (key_text, value_text, enabled, file) = {
            let source = &self.rows(kind)[index];
            (
                source.key_text.clone(),
                source.value_text.clone(),
                source.enabled,
                source.file,
            )
        };
        let mut row = self.make_row(kind, key_text, value_text, enabled, cx);
        row.file = file;
        Some(self.insert_row_at(kind, index + 1, row, window, cx))
    }

    /// Inserts an empty enabled row directly below `id`. A Multipart insert is
    /// a text field; a file part is added from the blank menu. A stale id
    /// changes nothing.
    pub fn insert_row_below(
        &mut self,
        kind: RowKind,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let index = self.rows(kind).iter().position(|row| row.id == id)?;
        let row = self.make_row(kind, String::new(), String::new(), true, cx);
        Some(self.insert_row_at(kind, index + 1, row, window, cx))
    }

    pub fn remove_row(
        &mut self,
        kind: RowKind,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rows_mut(kind).retain(|row| row.id != id);
        // Nothing may keep pointing at the row that just disappeared.
        if self
            .focused_table_cell
            .is_some_and(|cell| cell.kind == kind && cell.row == id)
        {
            self.focused_table_cell = None;
        }
        if self
            .pending_table_focus
            .as_ref()
            .is_some_and(|pending| pending.cell.kind == kind && pending.cell.row == id)
        {
            self.pending_table_focus = None;
        }
        if self
            .table_menu_anchor
            .is_some_and(|anchor| anchor.kind == kind && anchor.row == id)
        {
            self.table_menu_anchor = None;
        }
        if kind == RowKind::Query {
            self.project_url(window, cx);
        }
        self.refresh_rows_validation(kind);
        self.emit_rows(kind, window, cx);
        cx.notify();
    }

    pub fn toggle_row(
        &mut self,
        kind: RowKind,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.rows_mut(kind).iter_mut().find(|row| row.id == id) {
            row.enabled = !row.enabled;
        }
        if kind == RowKind::Query {
            self.project_url(window, cx);
        }
        self.refresh_rows_validation(kind);
        self.emit_rows(kind, window, cx);
        cx.notify();
    }

    /// Focus handles in reading order, for Tab traversal. Only the active tab's
    /// fields take part, so focus never lands on a hidden control.
    pub fn focus_handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut handles = vec![self.url_input.read(cx).focus_handle().clone()];
        match self.tab {
            RequestTab::Params => push_row_handles(&mut handles, &self.query_rows, cx),
            RequestTab::Auth => match self.auth_kind {
                AuthKind::None => {}
                AuthKind::Bearer => {
                    handles.push(self.auth_fields.token.read(cx).focus_handle().clone());
                }
                AuthKind::Basic => {
                    handles.push(self.auth_fields.username.read(cx).focus_handle().clone());
                    handles.push(self.auth_fields.password.read(cx).focus_handle().clone());
                }
                AuthKind::ApiKey => {
                    handles.push(self.auth_fields.key.read(cx).focus_handle().clone());
                    handles.push(self.auth_fields.value.read(cx).focus_handle().clone());
                }
            },
            RequestTab::Headers => push_row_handles(&mut handles, &self.header_rows, cx),
            RequestTab::Body => match self.body_mode {
                BodyMode::Json | BodyMode::Text => {
                    handles.push(self.body_input.read(cx).focus_handle().clone());
                }
                BodyMode::Form => push_row_handles(&mut handles, &self.form_rows, cx),
                BodyMode::Multipart => {
                    push_row_handles(&mut handles, &self.multipart_rows, cx);
                }
                BodyMode::None | BodyMode::File => {}
            },
            RequestTab::Options => {
                if self.protocol == RequestProtocol::WebSocket {
                    handles.push(self.subprotocols_input.read(cx).focus_handle().clone());
                }
                handles.push(self.timeout_input.read(cx).focus_handle().clone());
            }
            RequestTab::Description => {
                // Read mode has no editing surface; Tab must walk past it.
                if self.description_mode == DescriptionMode::Edit {
                    handles.push(self.description_input.read(cx).focus_handle().clone());
                }
            }
        }
        handles
    }

    /// Moves focus by `delta` positions within the active tab's fields. The
    /// pane's key action delegates here because the URL row lives outside the
    /// editor's own subtree.
    pub(crate) fn advance_focus(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_focus(delta, window, cx);
    }

    fn move_focus(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let handles = self.focus_handles(cx);
        if handles.is_empty() {
            return;
        }
        let current = handles
            .iter()
            .position(|handle| handle.is_focused(window))
            .unwrap_or(0);
        let target = current
            .saturating_add_signed(delta)
            .clamp(0, handles.len() - 1);
        // A table destination may be outside the mounted rows. The central
        // tracker scrolls it into view and defers focus until the row mounts;
        // every other destination is a plain focus.
        if let Some((kind, row, part)) = self.table_cell_at_focus_index(target) {
            self.focus_table_cell(kind, row, part, window, cx);
        } else {
            window.focus(&handles[target]);
            cx.notify();
        }
    }

    /// Refills the add form with the request's host and `/`, and clears any
    /// per-visit feedback.
    fn reset_cookie_form(&mut self, cx: &mut Context<Self>) {
        let host = draft_url(self.request_url_text())
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        self.cookie_fields
            .host
            .update(cx, |input, _| input.set_content_quiet(host));
        self.cookie_fields
            .path
            .update(cx, |input, _| input.set_content_quiet("/"));
        self.cookie_fields
            .name
            .update(cx, |input, _| input.set_content_quiet(String::new()));
        self.cookie_fields
            .value
            .update(cx, |input, _| input.set_content_quiet(String::new()));
        self.cookie_form_error = None;
        self.cookies_clear_open = false;
    }

    fn add_cookie(&mut self, cx: &mut Context<Self>) {
        let host = self.cookie_fields.host.read(cx).content().trim().to_owned();
        let path = self.cookie_fields.path.read(cx).content().trim().to_owned();
        let name = self.cookie_fields.name.read(cx).content().trim().to_owned();
        let value = self.cookie_fields.value.read(cx).content().to_owned();

        self.cookie_form_error = if name.is_empty() {
            Some(i18n::t(Key::CookieNameRequired).to_owned())
        } else if host.is_empty() {
            Some(i18n::t(Key::CookieHostRequired).to_owned())
        } else if !path.starts_with('/') {
            Some(i18n::t(Key::CookiePathMustBeAbsolute).to_owned())
        } else {
            // Cookies are scoped by scheme for Secure, so use the request's
            // own scheme when it has one. A relative draft falls back to https.
            let scheme = draft_url(self.request_url_text())
                .map(|url| url.scheme().to_owned())
                .unwrap_or_else(|| "https".to_owned());
            match cookie_url(&scheme, &host, &path) {
                Some(url) => match self.cookies.add(&url, &name, &value) {
                    Ok(()) => {
                        self.cookie_fields
                            .name
                            .update(cx, |input, _| input.set_content_quiet(String::new()));
                        self.cookie_fields
                            .value
                            .update(cx, |input, _| input.set_content_quiet(String::new()));
                        // The new row is the point of adding; return to the
                        // table so the user sees it appear.
                        self.cookies_add_open = false;
                        self.cookies_add_focus_pending = false;
                        self.cookies_focus_pending = true;
                        // The row order can change with the new cookie.
                        self.cookies_selection = None;
                        self.cookies.save_if_dirty();
                        self.emit_cookies_changed(cx);
                        None
                    }
                    Err(message) => Some(i18n::msg(MessageKey::CookieStoreFailed, &[&message])),
                },
                None => Some(i18n::msg(MessageKey::CookieHostInvalid, &[&host])),
            }
        };
        cx.notify();
    }

    fn remove_cookie(
        &mut self,
        domain: String,
        path: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.cookies.remove(&domain, &path, &name);
        self.cookies.save_if_dirty();
        // Row indexes shift after a removal, so a selection from before it no
        // longer names the cells the user picked.
        self.cookies_selection = None;
        self.cookies_selecting = false;
        cx.notify();
        self.emit_cookies_changed(cx);
    }

    fn request_clear_cookies(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cookies_clear_open {
            return;
        }
        self.cookies_clear_open = true;
        cx.notify();
        window.focus(&self.cookies_clear_focus);
    }

    fn cancel_clear_cookies(&mut self, cx: &mut Context<Self>) {
        if self.cookies_clear_open {
            self.cookies_clear_open = false;
            cx.notify();
        }
    }

    fn clear_cookies(&mut self, cx: &mut Context<Self>) {
        self.cookies.clear();
        self.cookies.save_if_dirty();
        self.cookies_clear_open = false;
        self.cookie_form_error = None;
        self.cookies_selection = None;
        self.cookies_selecting = false;
        cx.notify();
        self.emit_cookies_changed(cx);
    }

    /// Fills the add form and submits it, the way the modal does, without
    /// requiring a window to type into.
    #[cfg(test)]
    pub(crate) fn test_add_cookie(
        &mut self,
        host: &str,
        path: &str,
        name: &str,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        self.cookie_fields
            .host
            .update(cx, |input, _| input.set_content_quiet(host.to_owned()));
        self.cookie_fields
            .path
            .update(cx, |input, _| input.set_content_quiet(path.to_owned()));
        self.cookie_fields
            .name
            .update(cx, |input, _| input.set_content_quiet(name.to_owned()));
        self.cookie_fields
            .value
            .update(cx, |input, _| input.set_content_quiet(value.to_owned()));
        self.add_cookie(cx);
    }

    /// The row's own remove action, without painting the table first.
    #[cfg(test)]
    pub(crate) fn test_remove_cookie(
        &mut self,
        domain: &str,
        path: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        self.remove_cookie(domain.to_owned(), path.to_owned(), name.to_owned(), cx);
    }

    /// The dialog's confirmed clear.
    #[cfg(test)]
    pub(crate) fn test_clear_cookies(&mut self, cx: &mut Context<Self>) {
        self.clear_cookies(cx);
    }

    fn rows_from(
        &mut self,
        values: Vec<KeyValue>,
        kind: RowKind,
        cx: &mut Context<Self>,
    ) -> Vec<Row> {
        values
            .into_iter()
            .map(|value| self.make_row(kind, value.key, value.value, value.enabled, cx))
            .collect()
    }

    fn make_row(
        &mut self,
        kind: RowKind,
        key: String,
        value: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Row {
        let id = self.next_row_id;
        self.next_row_id += 1;
        let (key_placeholder, value_placeholder) = kind.placeholder();

        let key_input = self.text_cell(key.clone(), i18n::t(key_placeholder), kind, id, true, cx);
        let value_input = self.text_cell(
            value.clone(),
            i18n::t(value_placeholder),
            kind,
            id,
            false,
            cx,
        );

        Row {
            id,
            key: key_input,
            value: value_input,
            enabled,
            file: false,
            missing: false,
            selectors: RowSelectors::for_row(kind, id),
            key_text: key,
            value_text: value,
            focus_watches: None,
        }
    }

    fn text_cell(
        &mut self,
        content: String,
        placeholder: &'static str,
        kind: RowKind,
        id: u64,
        is_key: bool,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        let weak = cx.weak_entity();
        let assign_weak = cx.weak_entity();
        let overlay = cx.weak_entity();
        let loading = self.loading.clone();
        let accent = theme::protocol_accent(self.protocol, self.method);
        let input = cx.new(move |cx| {
            TextInput::new(content, placeholder, cx)
                .with_accent(accent)
                // The table card owns the visual: cells have no fill or outline
                // of their own, and only the focused cell paints one.
                .flat()
                .host_variable_overlay()
                .on_overlay_change(overlay_host(overlay))
                .on_change(move |text, window, cx| {
                    if loading.get() {
                        return;
                    }
                    if let Some(editor) = weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.row_changed(kind, id, is_key, text, window, cx);
                        });
                    }
                })
                .on_assign_variable(move |name, value, window, cx| {
                    if let Some(editor) = assign_weak.upgrade() {
                        editor.update(cx, |editor, cx| {
                            editor.report_assignment(name, value, window, cx);
                        });
                    }
                })
        });
        // Rows created after a catalog push still start with the current names.
        if self.variable_catalog != VariableCatalog::default() {
            let catalog = self.variable_catalog.clone();
            input.update(cx, |input, cx| input.set_variable_catalog(catalog, cx));
        }
        input
    }

    /// Parses the URL field while it is the writer.
    ///
    /// The base URL is stored and the query it carries becomes the rows, so the
    /// table mirrors the text after every keystroke. Rows the text cannot
    /// express keep their place, and the field itself is left exactly as typed.
    fn url_changed(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let (base, parsed) = split_url_query(&text);
        let rows = merge_query_rows(parsed, &self.key_values(RowKind::Query));
        self.url = base.clone();
        self.mirror_query_rows(rows, cx);
        self.url_touched = true;
        self.refresh_url_validation();
        // Text that carries a query changes two fields: the base URL and the
        // query table mirrored from it.
        self.emit_change(DraftChange::Url(base), window, cx);
        self.emit_change(
            DraftChange::Query(self.key_values(RowKind::Query)),
            window,
            cx,
        );
        cx.notify();
    }

    /// Commits a URL edit when focus leaves the field, then re-renders the text
    /// from the rows so what the field shows is what Send will transmit.
    ///
    /// The field is still leased by its own blur handler while this runs, so
    /// the projection waits for the end of the update. Reading or updating the
    /// field here would trip gpui's double-lease check and abort the window.
    fn url_blurred(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.defer_in(window, |editor, window, cx| {
            editor.project_url(window, cx);
            cx.notify();
        });
    }

    /// Shows the rows in the URL field, unless the field is the writer itself.
    fn project_url(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.url_input.read(cx).is_focused(window) {
            return;
        }
        let text = join_url_query(&self.url, &self.key_values(RowKind::Query));
        // Re-projecting identical text would reset the field's undo history and
        // drop the variable assignment card, which it also would have done for
        // a click on a placeholder that opened the card by focusing its value
        // field. Only a real difference is worth writing back.
        if self.url_input.read(cx).content() == text {
            return;
        }
        self.url_input
            .update(cx, |input, cx| input.set_content_from_view(text, cx));
    }

    /// Points the query rows at `rows`, reusing cell entities when the table's
    /// shape is unchanged so typing a long URL does not rebuild every cell.
    fn mirror_query_rows(&mut self, rows: Vec<KeyValue>, cx: &mut Context<Self>) {
        let same_shape = self.query_rows.len() == rows.len()
            && self
                .query_rows
                .iter()
                .zip(&rows)
                .all(|(row, value)| row.key_text == value.key && row.enabled == value.enabled);
        if same_shape {
            for (row, value) in self.query_rows.iter_mut().zip(&rows) {
                if row.value_text != value.value {
                    row.value_text = value.value.clone();
                    row.value
                        .update(cx, |input, _| input.set_content_quiet(value.value.clone()));
                }
            }
        } else {
            self.query_rows = self.rows_from(rows, RowKind::Query, cx);
        }
    }

    fn timeout_changed(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.timeout_ms = None;
            self.timeout_error = None;
        } else {
            match trimmed.parse::<u64>() {
                Ok(0) => {
                    self.timeout_error = Some(i18n::t(Key::EditorTimeoutOutOfRange).to_owned());
                }
                Ok(ms) => {
                    self.timeout_ms = Some(ms);
                    self.timeout_error = None;
                }
                Err(_) => {
                    self.timeout_error = Some(i18n::t(Key::EditorTimeoutNotANumber).to_owned());
                }
            }
        }
        self.emit_change(DraftChange::Timeout(self.timeout_ms), window, cx);
        cx.notify();
    }

    /// The Options tab's subprotocol list. Entries are trimmed and empty ones
    /// dropped before they reach the draft, so what is stored is exactly what
    /// the next handshake offers.
    fn subprotocols_changed(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.subprotocols = parse_subprotocols(&text);
        self.emit_change(
            DraftChange::Subprotocols(self.subprotocols.clone()),
            window,
            cx,
        );
        cx.notify();
    }

    /// Stores the body text and the spans that locate its placeholders, so
    /// the two can never disagree. Typing passes the shared text built from
    /// the change notification and the spans it carried; a programmatic
    /// replacement (load, pretty format) passes `None` and the spans are read
    /// back from the input, whose assist cache has just indexed the same
    /// text. Refreshing there also keeps the cache current across a quiet
    /// replacement, so the next keystroke splices instead of walking a large
    /// body.
    fn set_body(
        &mut self,
        text: SharedString,
        spans: Option<PlaceholderSpans>,
        cx: &mut Context<Self>,
    ) {
        let spans = spans.unwrap_or_else(|| {
            self.body_input
                .update(cx, |input, _| input.current_placeholder_spans())
        });
        self.body_text = text;
        self.body_spans = spans;
    }

    fn body_changed(
        &mut self,
        text: String,
        spans: PlaceholderSpans,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The notification's copy becomes the one shared value: the editor
        // stores a handle and the draft change carries a handle, so this path
        // materializes no further body. Applying the change is the only owned
        // copy a keystroke still makes.
        let text = SharedString::new(text);
        self.set_body(text.clone(), Some(spans), cx);
        let change = match self.body_mode {
            BodyMode::Json => Some(DraftChange::BodyText { json: true, text }),
            BodyMode::Text => Some(DraftChange::BodyText { json: false, text }),
            BodyMode::None | BodyMode::Form | BodyMode::Multipart | BodyMode::File => None,
        };
        self.body_touched = true;
        self.refresh_body_validation();
        self.schedule_json_check(cx);
        if let Some(change) = change {
            self.emit_change(change, window, cx);
        }
        cx.notify();
    }

    /// A description keystroke. The mirror is what `current_spec` reads, and
    /// the change names the whole text, so the draft takes one owned copy the
    /// same way the URL does.
    fn description_changed(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.description_text = text.clone();
        self.description_read
            .update(cx, |read, cx| read.set_text(text.clone(), cx));
        self.emit_change(DraftChange::Description(text), window, cx);
        cx.notify();
    }

    /// The credential described by the active type and the fields' current
    /// text. Inactive types contribute nothing, matching the stored request.
    fn auth_from_fields(&self) -> RequestAuth {
        match self.auth_kind {
            AuthKind::None => RequestAuth::None,
            AuthKind::Bearer => RequestAuth::Bearer {
                token: self.auth_text.token.clone(),
            },
            AuthKind::Basic => RequestAuth::Basic {
                username: self.auth_text.username.clone(),
                password: self.auth_text.password.clone(),
            },
            AuthKind::ApiKey => RequestAuth::ApiKey {
                key: self.auth_text.key.clone(),
                value: self.auth_text.value.clone(),
                location: self.auth_location,
            },
        }
    }

    fn auth_changed(
        &mut self,
        field: AuthField,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = match field {
            AuthField::Token => &mut self.auth_text.token,
            AuthField::Username => &mut self.auth_text.username,
            AuthField::Password => &mut self.auth_text.password,
            AuthField::Key => &mut self.auth_text.key,
            AuthField::Value => &mut self.auth_text.value,
        };
        *target = text;
        let auth = self.auth_from_fields();
        self.refresh_url_validation();
        self.emit_change(DraftChange::Auth(auth), window, cx);
        cx.notify();
    }

    pub(crate) fn set_auth_kind(
        &mut self,
        kind: AuthKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.auth_kind == kind {
            return;
        }
        self.auth_kind = kind;
        let auth = self.auth_from_fields();
        self.refresh_url_validation();
        self.emit_change(DraftChange::Auth(auth), window, cx);
        cx.notify();
    }

    pub(crate) fn set_auth_location(
        &mut self,
        location: ApiKeyLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.auth_location == location {
            return;
        }
        self.auth_location = location;
        if self.auth_kind == AuthKind::ApiKey {
            let auth = self.auth_from_fields();
            self.refresh_url_validation();
            self.emit_change(DraftChange::Auth(auth), window, cx);
        }
        cx.notify();
    }

    fn row_changed(
        &mut self,
        kind: RowKind,
        id: u64,
        is_key: bool,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.rows_mut(kind).iter_mut().find(|row| row.id == id) {
            if is_key {
                row.key_text = text;
            } else {
                row.value_text = text;
            }
        }
        // Typing into the focused row keeps it inside the row viewport; the
        // caret can move the visible edge without any other scroll request.
        let edited = TableCellId {
            kind,
            row: id,
            part: if is_key {
                TableCellPart::Key
            } else {
                TableCellPart::Value
            },
        };
        if self.focused_table_cell == Some(edited)
            && let Some(index) = self.table_row_index(kind, id)
        {
            self.ensure_table_row_visible(kind, index);
        }
        if kind == RowKind::Query {
            self.project_url(window, cx);
        }
        self.refresh_rows_validation(kind);
        self.emit_rows(kind, window, cx);
        cx.notify();
    }

    fn rows_mut(&mut self, kind: RowKind) -> &mut Vec<Row> {
        match kind {
            RowKind::Header => &mut self.header_rows,
            RowKind::Query => &mut self.query_rows,
            RowKind::Form => &mut self.form_rows,
            RowKind::Multipart => &mut self.multipart_rows,
        }
    }

    /// The table the selected tab shows, if it shows one.
    fn active_table_kind(&self) -> Option<RowKind> {
        match self.tab {
            RequestTab::Params => Some(RowKind::Query),
            RequestTab::Headers => Some(RowKind::Header),
            RequestTab::Body => match self.body_mode {
                BodyMode::Form => Some(RowKind::Form),
                BodyMode::Multipart => Some(RowKind::Multipart),
                _ => None,
            },
            RequestTab::Auth | RequestTab::Options | RequestTab::Description => None,
        }
    }

    fn table_row_index(&self, kind: RowKind, id: u64) -> Option<usize> {
        self.rows(kind).iter().position(|row| row.id == id)
    }

    /// The table cell at `index` in `focus_handles` order: slot zero is the
    /// URL, then each row's key and value cells.
    fn table_cell_at_focus_index(&self, index: usize) -> Option<(RowKind, usize, TableCellPart)> {
        let kind = self.active_table_kind()?;
        let cell = index.checked_sub(1)?;
        let row = cell / 2;
        if row >= self.rows(kind).len() {
            return None;
        }
        let part = if cell % 2 == 0 {
            TableCellPart::Key
        } else {
            TableCellPart::Value
        };
        Some((kind, row, part))
    }

    /// The cell slot the editor's field list starts at, for the table's mask.
    fn table_field_start(&self, kind: RowKind) -> usize {
        // The URL field and the five auth fields come first in
        // `template_inputs`, then each row's key and value.
        let after_auth = 6;
        let after_headers = after_auth + self.header_rows.len() * 2;
        let after_query = after_headers + self.query_rows.len() * 2;
        match kind {
            RowKind::Header => after_auth,
            RowKind::Query => after_headers,
            RowKind::Form => after_query,
            RowKind::Multipart => after_query + self.form_rows.len() * 2,
        }
    }

    /// The active table's cell slots, split into the table's own range and the
    /// mounted part. Cards for cells in the table but outside the mounted range
    /// hide instead of painting at coordinates their row no longer occupies.
    fn table_field_mask(&self) -> Option<TableFieldMask> {
        let kind = self.active_table_kind()?;
        let start = self.table_field_start(kind);
        let count = self.rows(kind).len();
        let table = self.table_window(kind);
        let table_range = start..start + count * 2;
        let mounted = if table.virtualized {
            start + table.first * 2..start + table.last * 2
        } else {
            table_range.clone()
        };
        Some(TableFieldMask {
            table: table_range,
            mounted,
        })
    }

    /// Focuses `part` of the row at `index`, scrolling the row into view first
    /// when the virtualized list has not mounted it.
    fn focus_table_cell(
        &mut self,
        kind: RowKind,
        index: usize,
        part: TableCellPart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.rows(kind).get(index) else {
            return;
        };
        let id = row.id;
        let handle = match part {
            TableCellPart::Key => row.key.read(cx).focus_handle().clone(),
            TableCellPart::Value => row.value.read(cx).focus_handle().clone(),
        };
        let cell = TableCellId {
            kind,
            row: id,
            part,
        };
        self.focused_table_cell = Some(cell);
        let table = self.table_window(kind);
        if self.active_table_kind() == Some(kind)
            && table.virtualized
            && !table.row_fully_visible(index)
        {
            let strategy = Self::scroll_strategy_for(index, &table);
            self.table_scroll.scroll_to_item(index, strategy);
            self.pending_table_focus = Some(PendingTableFocus {
                cell,
                previous: window.focused(cx),
                strategy,
                attempts: 0,
            });
        } else {
            window.focus(&handle);
        }
        cx.notify();
    }

    /// Scrolls a row into view when the focused cell's text changes, so typing
    /// never leaves the edited row behind the row viewport.
    fn ensure_table_row_visible(&self, kind: RowKind, index: usize) {
        if self.active_table_kind() != Some(kind) {
            return;
        }
        let table = self.table_window(kind);
        if table.virtualized && !table.row_fully_visible(index) {
            self.table_scroll
                .scroll_to_item(index, Self::scroll_strategy_for(index, &table));
        }
    }

    /// The scroll strategy that brings row `index` just inside the viewport
    /// from whichever edge it is closest to.
    fn scroll_strategy_for(index: usize, table: &table::TableWindow) -> ScrollStrategy {
        let row_top = f32::from(layout::CONTROL) * index as f32;
        if row_top < f32::from(table.offset) {
            ScrollStrategy::Top
        } else {
            ScrollStrategy::Bottom
        }
    }

    fn table_cell_focused(&mut self, cell: TableCellId, cx: &mut Context<Self>) {
        if self.focused_table_cell != Some(cell) {
            self.focused_table_cell = Some(cell);
            cx.notify();
        }
    }

    fn table_cell_blurred(&mut self, cell: TableCellId, cx: &mut Context<Self>) {
        if self.focused_table_cell == Some(cell) {
            self.focused_table_cell = None;
            cx.notify();
        }
        // A path typed by hand settles when its cell loses focus: refresh the
        // row's missing hint then, never per keystroke.
        if cell.kind == RowKind::Multipart
            && cell.part == TableCellPart::Value
            && self.refresh_row_file_fact(cell.row)
        {
            cx.notify();
        }
    }

    /// Installs focus listeners for the active table's mounted cells. A row
    /// keeps its listeners for its lifetime, so a cell that was visible once
    /// still reports focus while its element is scrolled out of range.
    fn watch_visible_table_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = self.active_table_kind() else {
            return;
        };
        let table = self.table_window(kind);
        // Before the tab has bounds the table paints only a leading window,
        // and the frame after it measures the tab and mounts the visible
        // range this installs listeners for.
        if !table.sized {
            return;
        }
        let count = self.rows(kind).len();
        let (first, last) = if table.virtualized {
            (table.first.min(count), table.last.min(count))
        } else {
            (0, count)
        };
        for index in first..last {
            if self.rows(kind)[index].focus_watches.is_some() {
                continue;
            }
            let row = &self.rows(kind)[index];
            let id = row.id;
            let key_handle = row.key.read(cx).focus_handle().clone();
            let value_handle = row.value.read(cx).focus_handle().clone();
            let key_focus = cx.on_focus(&key_handle, window, move |editor, _window, cx| {
                editor.table_cell_focused(
                    TableCellId {
                        kind,
                        row: id,
                        part: TableCellPart::Key,
                    },
                    cx,
                );
            });
            let key_blur = cx.on_blur(&key_handle, window, move |editor, _window, cx| {
                editor.table_cell_blurred(
                    TableCellId {
                        kind,
                        row: id,
                        part: TableCellPart::Key,
                    },
                    cx,
                );
            });
            let value_focus = cx.on_focus(&value_handle, window, move |editor, _window, cx| {
                editor.table_cell_focused(
                    TableCellId {
                        kind,
                        row: id,
                        part: TableCellPart::Value,
                    },
                    cx,
                );
            });
            let value_blur = cx.on_blur(&value_handle, window, move |editor, _window, cx| {
                editor.table_cell_blurred(
                    TableCellId {
                        kind,
                        row: id,
                        part: TableCellPart::Value,
                    },
                    cx,
                );
            });
            // A cell focused before its row was first mounted (a click on a
            // freshly added row, or a test) is picked up here.
            let focused_now = window.focused(cx);
            if focused_now
                .as_ref()
                .is_some_and(|focus| focus == &key_handle)
            {
                self.focused_table_cell = Some(TableCellId {
                    kind,
                    row: id,
                    part: TableCellPart::Key,
                });
            } else if focused_now
                .as_ref()
                .is_some_and(|focus| focus == &value_handle)
            {
                self.focused_table_cell = Some(TableCellId {
                    kind,
                    row: id,
                    part: TableCellPart::Value,
                });
            }
            self.rows_mut(kind)[index].focus_watches = Some(RowFocusWatches {
                key: RowCellWatch {
                    _focus: key_focus,
                    _blur: key_blur,
                },
                value: RowCellWatch {
                    _focus: value_focus,
                    _blur: value_blur,
                },
            });
        }
    }

    /// Focuses a pending cell once the frame that requests its scroll has
    /// mounted the row. The request is dropped if focus moved elsewhere
    /// meanwhile, and retried once if the row still is not mounted.
    fn defer_table_focus(
        &mut self,
        pending: PendingTableFocus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.focused(cx) != pending.previous {
            return;
        }
        cx.defer_in(window, move |editor, window, cx| {
            if window.focused(cx) != pending.previous {
                return;
            }
            let Some(index) = editor.table_row_index(pending.cell.kind, pending.cell.row) else {
                return;
            };
            let mounted = editor
                .mounted_table_rows
                .get()
                .is_some_and(|(kind, first, last)| {
                    kind == pending.cell.kind && first <= index && index < last
                });
            if !mounted && pending.attempts == 0 {
                editor.table_scroll.scroll_to_item(index, pending.strategy);
                editor.pending_table_focus = Some(PendingTableFocus {
                    cell: pending.cell,
                    previous: pending.previous,
                    strategy: pending.strategy,
                    attempts: 1,
                });
                cx.notify();
                return;
            }
            let Some(row) = editor.rows(pending.cell.kind).get(index) else {
                return;
            };
            let handle = match pending.cell.part {
                TableCellPart::Key => row.key.read(cx).focus_handle().clone(),
                TableCellPart::Value => row.value.read(cx).focus_handle().clone(),
            };
            window.focus(&handle);
        });
    }

    /// Tells the overlay host when the active table's mounted range or inner
    /// offset changes, so root-mounted assist cards are rebuilt from their
    /// fields' fresh anchors as the row block scrolls.
    fn report_table_scroll(&mut self, cx: &mut Context<Self>) {
        let marker = self.active_table_kind().map(|kind| {
            let table = self.table_window(kind);
            (kind, table.first, table.last, table.offset)
        });
        if self.table_view_marker.is_some() && marker != self.table_view_marker {
            self.emit_overlay_change(cx);
        }
        self.table_view_marker = marker;
    }

    /// Clears the row block's view state when the table it belongs to changes
    /// identity: the tab switches, a draft loads, or the body mode changes.
    fn reset_table_view(&mut self) {
        self.table_scroll = UniformListScrollHandle::new();
        self.focused_table_cell = None;
        self.pending_table_focus = None;
        self.table_menu_anchor = None;
        self.table_view_marker = None;
        self.mounted_table_rows.set(None);
    }

    /// The rows of `kind` as stored key/value pairs, in table order.
    fn key_values(&self, kind: RowKind) -> Vec<KeyValue> {
        self.rows(kind)
            .iter()
            .map(|row| KeyValue {
                key: row.key_text.clone(),
                value: row.value_text.clone(),
                enabled: row.enabled,
            })
            .collect()
    }

    /// The multipart rows as stored parts, preserving each row's text/file kind.
    fn multipart_parts(&self) -> Vec<MultipartPart> {
        self.multipart_rows
            .iter()
            .map(|row| {
                if row.file {
                    MultipartPart::File {
                        key: row.key_text.clone(),
                        path: row.value_text.clone(),
                        enabled: row.enabled,
                    }
                } else {
                    MultipartPart::Text {
                        key: row.key_text.clone(),
                        value: row.value_text.clone(),
                        enabled: row.enabled,
                    }
                }
            })
            .collect()
    }

    /// The content of the body modes that are not `active`, assembled from the
    /// editor's fields. The active mode's content stays in the body and is
    /// never duplicated here.
    fn drafts_for(&self, active: BodyMode) -> BodyDrafts {
        let shares_text = matches!(active, BodyMode::Json | BodyMode::Text);
        BodyDrafts {
            text: (!shares_text && !self.body_text.is_empty()).then(|| self.body_text.to_string()),
            form: if active == BodyMode::Form {
                Vec::new()
            } else {
                self.key_values(RowKind::Form)
            },
            multipart: if active == BodyMode::Multipart {
                Vec::new()
            } else {
                self.multipart_parts()
            },
            file: (active != BodyMode::File && !self.file_path.is_empty())
                .then(|| self.file_path.clone()),
        }
    }

    fn body_for_mode(&self, mode: BodyMode) -> RequestBody {
        match mode {
            BodyMode::None => RequestBody::None,
            BodyMode::Json => RequestBody::Json(self.body_text.to_string()),
            BodyMode::Text => RequestBody::Text(self.body_text.to_string()),
            BodyMode::Form => RequestBody::Form(
                self.form_rows
                    .iter()
                    .map(|row| KeyValue {
                        key: row.key_text.clone(),
                        value: row.value_text.clone(),
                        enabled: row.enabled,
                    })
                    .collect(),
            ),
            BodyMode::Multipart => RequestBody::Multipart(self.multipart_parts()),
            BodyMode::File => RequestBody::File {
                path: self.file_path.clone(),
            },
        }
    }

    /// The full validation pass. Both halves are invalidated and recomputed,
    /// so fields set directly rather than through an edit callback (draft
    /// loads, tests, and catalog pushes a body can depend on) can never read
    /// a stale outcome.
    fn refresh_validation(&mut self) {
        self.url_revision = self.url_revision.wrapping_add(1);
        self.body_revision = self.body_revision.wrapping_add(1);
        self.revalidate();
    }

    /// Marks the URL half stale and revalidates. The body cache is reused, so
    /// a URL-only edit does not resolve, clone, compose, or parse the body.
    fn refresh_url_validation(&mut self) {
        self.url_revision = self.url_revision.wrapping_add(1);
        self.revalidate();
    }

    /// Marks the body half stale and revalidates, reusing the URL outcome.
    fn refresh_body_validation(&mut self) {
        self.body_revision = self.body_revision.wrapping_add(1);
        self.revalidate();
    }

    /// Marks the half a row table feeds stale.
    fn refresh_rows_validation(&mut self, kind: RowKind) {
        match kind {
            RowKind::Header | RowKind::Query => self.refresh_url_validation(),
            RowKind::Form | RowKind::Multipart => self.refresh_body_validation(),
        }
    }

    /// Recomputes whichever halves advanced, then composes their outcomes.
    fn revalidate(&mut self) {
        if self
            .url_validation
            .as_ref()
            .is_none_or(|validation| validation.revision != self.url_revision)
        {
            self.url_validation = Some(self.compute_url_validation());
        }
        if self
            .body_validation
            .as_ref()
            .is_none_or(|validation| validation.revision != self.body_revision)
        {
            self.body_validation = Some(self.compute_body_validation());
        }
        self.compose_validation();
    }

    /// Whether a large JSON body's syntax check is still running. The body
    /// toolbar says so instead of leaving the error area blank.
    pub(super) fn body_checking_json(&self) -> bool {
        self.body_validation
            .as_ref()
            .is_some_and(|validation| validation.checking_json)
    }

    /// Starts the background syntax check a large JSON body needs, unless the
    /// same revision is already being checked. Called after every validation
    /// pass that can change the body; a burst of edits restarts the debounce,
    /// so only the final text is parsed.
    fn schedule_json_check(&mut self, cx: &mut Context<Self>) {
        if !self.body_checking_json() {
            return;
        }
        let revision = self.body_revision;
        if self
            .json_check
            .as_ref()
            .is_some_and(|(checked, _)| *checked == revision)
        {
            return;
        }
        // A handle clone, not a body copy: the worker parses the same
        // allocation the editor shows.
        let text = self.body_text.clone();
        let vars = self.variable_catalog.variables();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(JSON_CHECK_DEBOUNCE).await;
            // Parse exactly the text the validation half would have parsed: a
            // placeholder-free body as written, a templated one resolved with
            // the catalog this check was scheduled under. A catalog change
            // bumps the body revision, so a check stale in that way is
            // discarded on install.
            let error = cx
                .background_spawn(async move {
                    if placeholders(&text).is_empty() {
                        json_body_error(&text)
                    } else {
                        let (resolved, _) = resolve_text(&text, &vars);
                        json_body_error(&resolved)
                    }
                })
                .await;
            let _ = this.update(cx, |editor, cx| {
                editor.install_json_check(revision, error, cx);
            });
        });
        // Dropping the previous task cancels its debounce, or abandons a parse
        // already running on a background thread whose result is discarded.
        self.json_check = Some((revision, task));
    }

    /// Installs a background JSON check when it still describes the current
    /// body; an edit or mode switch since it started wins.
    fn install_json_check(&mut self, revision: u64, error: Option<String>, cx: &mut Context<Self>) {
        if revision != self.body_revision {
            return;
        }
        let Some(validation) = self.body_validation.as_mut() else {
            return;
        };
        if !validation.checking_json {
            return;
        }
        validation.error = error;
        validation.checking_json = false;
        self.compose_validation();
        cx.notify();
    }

    /// Validates the URL half against a bodyless draft. Check the draft Send
    /// would build, not the raw text: `{{baseUrl}}/post` parses as a relative
    /// URL. A missing name blocks the send before the URL or body is read, so
    /// the composer leaves the field alone rather than blame the wrong text.
    fn compute_url_validation(&self) -> UrlValidation {
        let mut spec = RequestSpec::new("Request");
        spec.method = self.method;
        spec.protocol = self.protocol;
        spec.url = self.url.clone();
        spec.subprotocols = self.subprotocols.clone();
        spec.headers = self.key_values(RowKind::Header);
        spec.query = self.key_values(RowKind::Query);
        spec.timeout_ms = self.timeout_ms;
        spec.auth = self.auth_from_fields();
        let (resolved, missing) = resolve_request_lossy(&spec, &self.variable_catalog.variables());
        let error = match validate_request(&resolved) {
            Ok(_) => None,
            Err(PosthasteError::InvalidUrl(message)) => Some(message),
            // A bodyless probe cannot report a body error, and the editor has
            // always ignored header errors.
            Err(_) => None,
        };
        UrlValidation {
            revision: self.url_revision,
            missing,
            error,
        }
    }

    /// Validates the body half and measures the `Content-Length` the composer
    /// shows. A placeholder-free text body is measured without cloning,
    /// resolving, or rendering it.
    fn compute_body_validation(&self) -> BodyValidation {
        #[cfg(test)]
        self.body_validations.set(self.body_validations.get() + 1);
        match self.body_mode {
            BodyMode::None => BodyValidation {
                revision: self.body_revision,
                missing: Vec::new(),
                error: None,
                probe: RequestBody::None,
                content_length: None,
                checking_json: false,
                catalog_dependent: false,
            },
            BodyMode::Json | BodyMode::Text => self.compute_text_body_validation(),
            BodyMode::Form => {
                let body = self.body_for_mode(BodyMode::Form);
                // The composer encodes the exact wire bytes; ask it for the
                // length rather than reimplementing its form encoding.
                let content_length = encoded_form_length(&body);
                let (_, missing) = self.resolve_body(body);
                BodyValidation {
                    revision: self.body_revision,
                    missing,
                    error: None,
                    probe: RequestBody::Form(Vec::new()),
                    content_length,
                    checking_json: false,
                    // A row may carry a placeholder, so a catalog change can
                    // move the missing-name list.
                    catalog_dependent: true,
                }
            }
            BodyMode::Multipart => {
                let (_, missing) = self.resolve_body(self.body_for_mode(BodyMode::Multipart));
                BodyValidation {
                    revision: self.body_revision,
                    missing,
                    error: None,
                    probe: RequestBody::Multipart(Vec::new()),
                    // reqwest decides multipart framing at send; the composer
                    // previews no length.
                    content_length: None,
                    checking_json: false,
                    catalog_dependent: true,
                }
            }
            BodyMode::File => {
                let path = self.file_path.clone();
                let (_, missing) = self.resolve_body(RequestBody::File { path: path.clone() });
                BodyValidation {
                    revision: self.body_revision,
                    missing,
                    error: None,
                    probe: RequestBody::File { path },
                    content_length: self.upload_file_length(),
                    checking_json: false,
                    // A recorded file path is never templated.
                    catalog_dependent: false,
                }
            }
        }
    }

    /// The text and JSON halves of body validation. A placeholder is the only
    /// thing that can change what the validator parses or what the composer
    /// measures, so a body without stored spans skips resolution; a large
    /// templated body derives its missing names from those spans instead of
    /// resolving a copy of the text.
    fn compute_text_body_validation(&self) -> BodyValidation {
        let is_json = self.body_mode == BodyMode::Json;
        let text = self.body_text.as_str();
        let probe = if is_json {
            RequestBody::Json(String::new())
        } else {
            RequestBody::Text(String::new())
        };
        let mut missing = Vec::new();
        let mut error = None;
        let mut checking_json = false;
        // The stored spans were classified from this same text when it was
        // stored, so asking them is never a rescan of the body.
        let catalog_dependent = !self.body_spans.raw.is_empty();
        if !catalog_dependent {
            if is_json && self.protocol == RequestProtocol::Http && !text.trim().is_empty() {
                // A large body's syntax check belongs to the background; the
                // editor paints a hint until it installs.
                if text.len() >= LARGE_JSON_CHECK {
                    checking_json = true;
                } else {
                    error = json_body_error(text);
                }
            }
        } else if text.len() >= LARGE_JSON_CHECK {
            // A large templated body is never resolved on the UI thread. The
            // stored spans name every placeholder, so checking those names
            // against the catalog yields the same sorted list a full
            // resolution would, without materializing the resolved text.
            missing = self.missing_body_names();
            if is_json && self.protocol == RequestProtocol::Http {
                // Non-empty by construction at this size; the parse itself
                // belongs to the background check.
                checking_json = true;
            }
        } else {
            let body = self.body_for_mode(self.body_mode);
            let (resolved, unresolved) = self.resolve_body(body);
            missing = unresolved;
            if is_json
                && self.protocol == RequestProtocol::Http
                && let RequestBody::Json(resolved_text) = &resolved
            {
                // The same size rule as a placeholder-free body: a large
                // resolved text is parsed on the background, never here.
                if resolved_text.len() >= LARGE_JSON_CHECK {
                    checking_json = true;
                } else {
                    error = json_body_error(resolved_text);
                }
            }
        }
        BodyValidation {
            revision: self.body_revision,
            missing,
            error,
            probe,
            // The composer measures the draft's raw bytes, placeholders and
            // all, so the text length is its Content-Length.
            content_length: Some(text.len() as u64),
            checking_json,
            catalog_dependent,
        }
    }

    /// The unresolved names a full resolution would report, read from the
    /// stored raw spans instead of scanning or resolving the text. Sorted and
    /// deduplicated like the resolver's name set.
    fn missing_body_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .body_spans
            .raw
            .iter()
            .filter(|span| !self.variable_catalog.contains(&span.name))
            .map(|span| span.name.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Resolves a body-only draft, so the URL half's fields are not cloned or
    /// substituted a second time.
    fn resolve_body(&self, body: RequestBody) -> (RequestBody, Vec<String>) {
        #[cfg(test)]
        self.body_resolutions.set(self.body_resolutions.get() + 1);
        #[cfg(any(test, debug_assertions))]
        if matches!(body, RequestBody::Json(_) | RequestBody::Text(_)) {
            crate::draft::note_body_copy(match &body {
                RequestBody::Json(text) | RequestBody::Text(text) => text.len(),
                _ => 0,
            });
        }
        let mut spec = RequestSpec::new("Request");
        spec.body = body;
        let (resolved, missing) = resolve_request_lossy(&spec, &self.variable_catalog.variables());
        (resolved.body, missing)
    }

    /// Composes the two cached outcomes exactly as the unsplit pass did: a
    /// missing name anywhere clears both displayed errors, and a URL error
    /// wins over a body error.
    fn compose_validation(&mut self) {
        let missing = self
            .url_validation
            .as_ref()
            .is_some_and(|validation| !validation.missing.is_empty())
            || self
                .body_validation
                .as_ref()
                .is_some_and(|validation| !validation.missing.is_empty());
        let url_error = self
            .url_validation
            .as_ref()
            .and_then(|validation| validation.error.clone());
        let body_error = self
            .body_validation
            .as_ref()
            .and_then(|validation| validation.error.clone());
        self.url_error = if missing { None } else { url_error.clone() };
        self.body_error = if missing || url_error.is_some() {
            None
        } else {
            body_error
        };
        self.generated = self.compose_generated_headers();
    }

    /// Recomposes the generated header rows from the current URL half and the
    /// cached body shape. The body's text is never measured or cloned here, so
    /// a URL-only edit stays independent of the body's size.
    fn compose_generated_headers(&self) -> Vec<GeneratedHeader> {
        let Some(body) = self.body_validation.as_ref() else {
            return Vec::new();
        };
        let mut spec = RequestSpec::new("Request");
        spec.method = self.method;
        spec.protocol = self.protocol;
        spec.url = self.url.clone();
        spec.subprotocols = self.subprotocols.clone();
        spec.headers = self.key_values(RowKind::Header);
        spec.query = self.key_values(RowKind::Query);
        spec.timeout_ms = self.timeout_ms;
        spec.auth = self.auth_from_fields();
        // The probe keeps the mode and file path, which choose the content
        // type, but carries no text or rows.
        spec.body = body.probe.clone();
        let mut generated = generated_headers_with_file_length(&spec, body.content_length);
        if let Some(length) = body.content_length
            && let Some(row) = generated
                .iter_mut()
                .find(|header| header.name == "Content-Length")
        {
            // The empty probe measured zero; the real body's cached length is
            // what the composer would have written.
            row.value = length.to_string();
        }
        generated
    }

    fn emit_change(&self, change: DraftChange, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading.get() {
            return;
        }
        if let Some(handler) = self.on_change.as_ref() {
            handler(change, window, cx);
        }
    }

    /// The change that names a table's current rows. A form or multipart table
    /// only edits the body while its mode is active; a row edit made while the
    /// table is hidden keeps the editor's copy and reports nothing.
    fn row_change(&self, kind: RowKind) -> Option<DraftChange> {
        match kind {
            RowKind::Header => Some(DraftChange::Headers(self.key_values(kind))),
            RowKind::Query => Some(DraftChange::Query(self.key_values(kind))),
            RowKind::Form if self.body_mode == BodyMode::Form => {
                Some(DraftChange::BodyForm(self.key_values(kind)))
            }
            RowKind::Multipart if self.body_mode == BodyMode::Multipart => {
                Some(DraftChange::BodyMultipart(self.multipart_parts()))
            }
            RowKind::Form | RowKind::Multipart => None,
        }
    }

    fn emit_rows(&self, kind: RowKind, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(change) = self.row_change(kind) {
            self.emit_change(change, window, cx);
        }
    }

    /// The Description tab: a fixed Edit / Read mode row over the editor or
    /// the read view. Both surfaces fill the height left under the row and own
    /// their own scrolling.
    fn render_description(&self, editor: &Entity<Self>) -> gpui::AnyElement {
        let accent = theme::protocol_accent(self.protocol, self.method);
        let roles = theme::accent_roles(accent);
        let segments = DescriptionMode::ALL.map(|mode| {
            let selected = self.description_mode == mode;
            let editor = editor.clone();
            super::ui::segment_with(
                SharedString::from(mode.selector()),
                i18n::t(mode.label()),
                selected,
                roles,
            )
            .debug_selector(move || mode.selector().to_owned())
            .on_click(move |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.set_description_mode(mode, window, cx)
                });
            })
        });
        let description: gpui::AnyElement = match self.description_mode {
            DescriptionMode::Edit => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(self.description_input.clone())
                .into_any_element(),
            // The read view owns its rows, selection, and scrollbar. It keeps
            // the editor's code role and inner padding so the text does not
            // move between the modes.
            DescriptionMode::Read => self.description_read.clone().into_any_element(),
        };
        div()
            .debug_selector(|| "request-description".to_owned())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(space::S8)
            .child(
                div()
                    .debug_selector(|| "request-description-toolbar".to_owned())
                    .flex_none()
                    .flex()
                    .items_center()
                    .child(super::ui::segmented_control(false, accent).children(segments)),
            )
            .child(description)
            .into_any_element()
    }
}

// The tab modules reach the shared widgets through this parent binding,
// so paths written as `super::ui::...` inside them keep their meaning.
pub(super) use super::ui;

impl Render for RequestEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The first frame is where the editor first has a window, so the
        // activation observer that refreshes the file facts is installed here.
        self.observe_activation(window, cx);
        // Table focus and scroll bookkeeping runs before the content is built:
        // this frame must paint the right focus ring, and a deferred Tab focus
        // needs the row that this frame's prepaint mounts. The menu follows its
        // row's identity, and a changed row range tells the overlay host to
        // rebuild assist cards at their fields' fresh anchors.
        self.watch_visible_table_focus(window, cx);
        if let Some(pending) = self.pending_table_focus.take() {
            self.defer_table_focus(pending, window, cx);
        }
        self.sync_table_menu(window, cx);
        self.report_table_scroll(cx);
        // A fresh tab has no measured viewport on its first frame, so a long
        // table paints only a leading window (see `render_table`). Ask for
        // the next frame here: it measures the tab scroller, and the notify
        // makes the table virtualize then instead of waiting for an unrelated
        // repaint. Re-armed if that frame still finds no viewport, so a table
        // first painted while hidden catches up as soon as it is shown.
        let unmeasured_table = self.active_table_kind().is_some_and(|kind| {
            self.rows(kind).len() > FIRST_FRAME_ROW_LIMIT && !self.table_window(kind).sized
        });
        if unmeasured_table && !self.first_frame_table_repaint {
            self.first_frame_table_repaint = true;
            cx.on_next_frame(window, |editor, _, cx| {
                editor.first_frame_table_repaint = false;
                cx.notify();
            });
        }
        let editor = cx.entity();
        let generation = self.workspace_generation(cx);
        let content: gpui::AnyElement = match self.tab {
            // The body tab keeps its mode row fixed and scrolls only the
            // editor beneath it, so `render_body` owns that split.
            RequestTab::Body => {
                let view = BodyView::build(self, generation);
                self.render_body(&view, &editor, window, cx)
            }
            RequestTab::Auth => {
                let view = AuthView::build(self, generation);
                self.render_auth(&view, &editor)
            }
            RequestTab::Params => {
                let view = TableView::build(self, RowKind::Query, generation);
                tab_scroll_region(
                    editor.clone(),
                    &self.tab_scroll,
                    Some(RowKind::Query),
                    self.render_table(&view, &editor, window, cx),
                )
                .into_any_element()
            }
            RequestTab::Headers => {
                let view = TableView::build(self, RowKind::Header, generation);
                tab_scroll_region(
                    editor.clone(),
                    &self.tab_scroll,
                    Some(RowKind::Header),
                    self.render_table(&view, &editor, window, cx),
                )
                .into_any_element()
            }
            RequestTab::Options => {
                let view = OptionsView::build(self, generation);
                tab_scroll_region(
                    editor.clone(),
                    &self.tab_scroll,
                    None,
                    self.render_options(&view),
                )
                .into_any_element()
            }
            // The prose area keeps its mode row fixed and gives the rest of
            // the tab to whichever surface the mode shows; both own their
            // viewports, so neither is wrapped in `tab_scroll_region`.
            RequestTab::Description => self.render_description(&editor),
        };

        // The dialog's panel lives in the shell's overlay layer, but this
        // entity still owns the focus it should take when it opens. Move
        // focus once, so clicking a field is not stolen back every frame.
        if self.cookies_open && self.cookies_focus_pending {
            self.cookies_focus_pending = false;
            window.focus(&self.cookies_focus);
        }

        // The add card's first field, so the user can type immediately. Only
        // the card mounts this field, and only while adding.
        if self.cookies_add_open && self.cookies_add_focus_pending {
            self.cookies_add_focus_pending = false;
            let host = self.cookie_fields.host.read(cx).focus_handle().clone();
            window.focus(&host);
        }

        // The script dialog's panel lives in the shell's overlay layer, but this
        // entity owns the focus it should take when it opens. Move focus once,
        // so Escape reaches the dialog instead of a field behind it.
        if self.script_preview.is_some() && self.script_focus_pending {
            self.script_focus_pending = false;
            window.focus(&self.script_focus);
        }

        // The pane gives the editor the height left under the section tabs;
        // each tab scrolls its own body inside that height. The root states the
        // request's body ink so every field and the body editor inherit the
        // method-tinted primary text instead of the neutral default.
        let roles = theme::accent_roles(theme::protocol_accent(self.protocol, self.method));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .text_color(roles.ink_primary())
            .child(content)
            .children(self.render_table_menu(editor.downgrade()))
    }
}

/// The scrolling body shared by the tabs that have no toolbar of their own.
///
/// It fills the height the request pane leaves and scrolls its content, which
/// is what keeps the command row and the section tabs still while a long table
/// moves under them. The wrapper overlays the shared vertical bar on the
/// region's trailing edge.
///
/// `blank_menu` names the table whose blank surface this region is: a right
/// press that reaches the region (the column header, generated rows, the add
/// action, or empty space) opens that table's add menu. Editable rows stop the
/// press at the row, so this hook never sees one.
fn tab_scroll_region(
    editor: Entity<RequestEditor>,
    scroll: &ScrollHandle,
    blank_menu: Option<RowKind>,
    content: impl IntoElement,
) -> Div {
    let scroller = div()
        .id("request-tab-scroll")
        .debug_selector(|| "request-tab-scroll".to_owned())
        .size_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .child(content);
    let scroller = if let Some(kind) = blank_menu {
        let menu_editor = editor.clone();
        scroller.on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                if window.default_prevented() {
                    return;
                }
                cx.stop_propagation();
                menu_editor.update(cx, |editor, cx| {
                    editor.open_blank_table_menu(kind, event.position, window, cx);
                });
            },
        )
    } else {
        scroller
    };
    scroll_frame(
        editor,
        "request-tab-scrollbar",
        ScrollSource::Handle(scroll.clone()),
        Scrollbars::VERTICAL,
        scroller,
    )
    .flex_1()
    .min_h_0()
}

impl RequestEditor {
    fn upload_file_length(&self) -> Option<u64> {
        if self.body_mode != BodyMode::File {
            return None;
        }
        (self.file_facts.recorded == self.file_path.trim() && self.file_facts.exists)
            .then_some(self.file_facts.len)
    }

    /// Answers what the recorded upload path resolves to.
    fn resolve_file(&self, path: &str) -> Option<PathBuf> {
        if Path::new(path).is_absolute() {
            Some(PathBuf::from(path))
        } else {
            self.workspace
                .as_ref()
                .and_then(|store| store.resolve_asset(path))
        }
    }

    /// Re-reads the chosen file's facts and revalidates the body that depends
    /// on them. Called when a file is chosen and when the window regains
    /// focus; never from render.
    fn refresh_file_facts(&mut self, cx: &mut Context<Self>) {
        self.read_file_facts();
        self.refresh_multipart_file_facts();
        // Only the File mode reads the file's length, so only it has a body
        // half to refresh. A text or JSON body must not be re-parsed just
        // because the window was activated.
        if self.body_mode == BodyMode::File {
            self.refresh_body_validation();
            self.schedule_json_check(cx);
        }
    }

    /// Whether a multipart file row's recorded path no longer names a file.
    /// Reads metadata, so callers run it when the row's value changes or the
    /// window becomes active again, never from a repaint or a keystroke.
    fn row_file_missing(&self, row: &Row) -> bool {
        let path = row.value_text.as_str();
        if path.trim().is_empty() {
            return false;
        }
        let Some(resolved) = self.resolve_file(path) else {
            return true;
        };
        !std::fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_file())
    }

    /// Re-reads every multipart file row's missing state, so the in-row hint
    /// follows a file deleted or restored while the row was not edited. Called
    /// where the File body's facts are refreshed: a draft load, a workspace
    /// change, and the window becoming active again. Never from render.
    fn refresh_multipart_file_facts(&mut self) {
        let missing: Vec<bool> = self
            .multipart_rows
            .iter()
            .map(|row| row.file && self.row_file_missing(row))
            .collect();
        for (row, missing) in self.multipart_rows.iter_mut().zip(missing) {
            row.missing = missing;
        }
    }

    /// Re-reads one multipart file row's missing state after its value
    /// changed. Returns whether the hint changed, so callers repaint only
    /// then. A text row and a stale id change nothing.
    fn refresh_row_file_fact(&mut self, id: u64) -> bool {
        let Some(row) = self
            .multipart_rows
            .iter()
            .find(|row| row.id == id && row.file)
        else {
            return false;
        };
        let missing = self.row_file_missing(row);
        let Some(row) = self.multipart_rows.iter_mut().find(|row| row.id == id) else {
            return false;
        };
        let changed = row.missing != missing;
        row.missing = missing;
        changed
    }

    /// Reads the chosen file's facts once, without validating. A draft load
    /// reads the facts before its one full validation pass.
    fn read_file_facts(&mut self) {
        #[cfg(test)]
        {
            self.metadata_reads += 1;
        }
        let recorded = self.file_path.trim().to_owned();
        let mut facts = FileFacts {
            recorded,
            ..FileFacts::default()
        };
        if let Some(resolved) = self.resolve_file(&facts.recorded)
            && let Ok(metadata) = std::fs::metadata(&resolved)
            && metadata.is_file()
        {
            facts.exists = true;
            facts.len = metadata.len();
            facts.modified = metadata.modified().ok();
        }
        self.file_facts = facts;
    }

    /// Refreshes the file facts when the window is brought forward, since a
    /// file may have changed while the application was in the background.
    fn observe_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.activation.is_some() {
            return;
        }
        self.activation = Some(cx.observe_window_activation(window, |editor, window, cx| {
            if window.is_window_active() {
                editor.refresh_file_facts(cx);
                cx.notify();
            }
        }));
    }

    /// Metadata reads the file cache has performed. Test-only.
    #[cfg(test)]
    pub(crate) fn metadata_reads(&self) -> usize {
        self.metadata_reads
    }
}

fn push_row_handles(handles: &mut Vec<FocusHandle>, rows: &[Row], cx: &App) {
    for row in rows {
        handles.push(row.key.read(cx).focus_handle().clone());
        handles.push(row.value.read(cx).focus_handle().clone());
    }
}

fn error_line(selector: &'static str, message: &str) -> gpui::Div {
    div()
        .debug_selector(move || selector.to_owned())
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
        .child(message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::views::scrollbar::vertical_bar_shown;
    use gpui::Modifiers;

    /// The display labels follow the interface language; the selectors, which
    /// tests and element ids depend on, do not move.
    #[test]
    fn the_display_labels_follow_the_language_and_selectors_stay_fixed() {
        let _guard = crate::test_globals::InterfaceGuard::take();
        assert_eq!(i18n::t(RequestTab::Body.label()), "Body");
        assert_eq!(i18n::t(RequestTab::Description.label()), "Description");
        assert_eq!(i18n::t(BodyMode::Form.label()), "Form");
        assert_eq!(i18n::t(AuthKind::Bearer.label()), "Bearer Token");

        i18n::set_language(crate::i18n::Lang::Chinese);
        assert_eq!(i18n::t(RequestTab::Params.label()), "参数");
        assert_eq!(i18n::t(RequestTab::Auth.label()), "认证");
        assert_eq!(i18n::t(RequestTab::Headers.label()), "请求头");
        assert_eq!(i18n::t(RequestTab::Body.label()), "正文");
        assert_eq!(i18n::t(RequestTab::Options.label()), "选项");
        assert_eq!(i18n::t(RequestTab::Description.label()), "描述");
        assert_eq!(i18n::t(BodyMode::None.label()), "无");
        assert_eq!(i18n::t(BodyMode::Json.label()), "JSON");
        assert_eq!(i18n::t(BodyMode::Text.label()), "文本");
        assert_eq!(i18n::t(BodyMode::Form.label()), "表单");
        assert_eq!(i18n::t(AuthKind::None.label()), "无");
        assert_eq!(i18n::t(AuthKind::Bearer.label()), "Bearer 令牌");
        assert_eq!(i18n::t(AuthKind::Basic.label()), "Basic 认证");
        assert_eq!(i18n::t(AuthKind::ApiKey.label()), "API 密钥");

        assert_eq!(RequestTab::Headers.selector(), "request-tab-headers");
        assert_eq!(
            RequestTab::Description.selector(),
            "request-tab-description"
        );
        assert_eq!(BodyMode::Json.selector(), "body-mode-json");
        assert_eq!(AuthKind::ApiKey.selector(), "auth-api-key");
    }

    /// Mounts the editor the way the pane does: in a container with a
    /// definite height. A bare root is content-sized, which collapses the
    /// tab's scroll viewport and makes a two-row table virtualize at once —
    /// a shape the app never produces (the pane gives the editor
    /// `flex_1().min_h_0()` inside a full window).
    struct EditorHost {
        editor: Entity<RequestEditor>,
    }

    impl Render for EditorHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.editor.clone())
        }
    }

    pub(super) fn editor_view(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<RequestEditor>, &mut gpui::VisualTestContext) {
        cx.update(|app| app.bind_keys(crate::views::description_read::key_bindings()));
        let (host, cx) = cx.add_window_view(|_, cx| EditorHost {
            editor: cx.new(RequestEditor::new),
        });
        let editor = cx.update(|_, app| host.read(app).editor.clone());
        (editor, cx)
    }

    /// Mounts the editor with `load` applied before the window's first frame.
    ///
    /// `open_window` paints one frame before `add_window_view` returns, so a
    /// request loaded after that point already meets a measured tab scroller.
    /// Loading inside the builder makes that mandatory first frame the one
    /// that sees the request arrive: the tab scroller is still unmeasured,
    /// which is the startup shape a freshly opened long request paints.
    pub(super) fn editor_view_loading(
        cx: &mut gpui::TestAppContext,
        load: impl FnOnce(&mut RequestEditor, &mut gpui::Context<RequestEditor>),
    ) -> (Entity<RequestEditor>, &mut gpui::VisualTestContext) {
        cx.update(|app| app.bind_keys(crate::views::description_read::key_bindings()));
        let (host, cx) = cx.add_window_view(|_, cx| {
            let editor = cx.new(RequestEditor::new);
            editor.update(cx, |editor, cx| load(editor, cx));
            EditorHost { editor }
        });
        let editor = cx.update(|_, app| host.read(app).editor.clone());
        (editor, cx)
    }

    /// Paints one frame so the next assertion sees the elements it created.
    ///
    /// `refresh` is required in gpui 0.2.2: a view whose bounds, content mask
    /// and text style are unchanged reuses its cached prepaint, and a reused
    /// prepaint never re-records `debug_selector` bounds. Refreshing forces
    /// the frame to repaint every view, so selectors land in the frame the
    /// assertions read.
    pub(super) fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
    }

    fn clipboard(cx: &mut gpui::VisualTestContext) -> String {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default()
    }

    fn assist_catalog() -> VariableCatalog {
        use std::collections::BTreeMap;
        let defaults: BTreeMap<String, String> = [
            ("host".to_owned(), "dev".to_owned()),
            ("token".to_owned(), "t".to_owned()),
        ]
        .into();
        VariableCatalog::from_scopes(&defaults, None)
    }

    /// Stores a body the way the production paths do: the input shows the
    /// text, the editor shares it, and the spans are indexed from the same
    /// content, so validation never reads a stale span set.
    fn set_body_text(editor: &mut RequestEditor, text: &str, cx: &mut Context<RequestEditor>) {
        editor
            .body_input
            .update(cx, |input, _| input.set_content_quiet(text.to_owned()));
        editor.set_body(SharedString::new(text), None, cx);
    }

    /// The missing names a direct scan of `text` finds, independent of any
    /// span cache. The stored spans and marks must always reduce to this.
    fn full_scan_missing(text: &str, catalog: &VariableCatalog) -> Vec<String> {
        let mut names: Vec<String> = placeholders(text)
            .into_iter()
            .filter(|span| !catalog.contains(&span.name))
            .map(|span| span.name)
            .collect();
        names.sort();
        names.dedup();
        names
    }

    fn focus_field(field: &Entity<TextInput>, cx: &mut gpui::VisualTestContext) {
        cx.update(|window, app| window.focus(field.read(app).focus_handle()));
    }

    /// The editor does not render its own URL field — the pane does — so this
    /// host paints the field above the editor for tests that type into it.
    struct UrlFieldHost {
        editor: Entity<RequestEditor>,
    }

    impl Render for UrlFieldHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.editor.read(cx).url_input())
                .child(self.editor.read(cx).timeout_input())
                .child(self.editor.clone())
        }
    }

    pub(super) fn paint_twice(cx: &mut gpui::VisualTestContext) {
        // The first frame captures the caret anchor; the second paints the
        // card that prepaint asked for. Each frame refreshes first so cached
        // prepaints never replay without re-recording `debug_selector`
        // bounds (see `draw`).
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
    }

    #[gpui::test]
    async fn websocket_drafts_close_and_refuse_the_script_preview(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);

        cx.update(|_, app| editor.update(app, |editor, cx| editor.toggle_script_preview(cx)));
        assert_eq!(
            cx.update(|_, app| editor.read(app).script_preview_format()),
            Some(ScriptFormat::Curl),
            "an HTTP draft opens the preview"
        );

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_protocol(RequestProtocol::WebSocket, window, cx)
            });
        });
        assert_eq!(
            cx.update(|_, app| editor.read(app).script_preview_format()),
            None,
            "switching to a handshake draft closes the open preview"
        );

        // The control is hidden and the dialog cannot be opened again.
        cx.update(|_, app| editor.update(app, |editor, cx| editor.toggle_script_preview(cx)));
        assert_eq!(
            cx.update(|_, app| editor.read(app).script_preview_format()),
            None
        );
    }

    #[gpui::test]
    async fn method_changes_recolor_every_field_accent(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            assert_eq!(
                editor.read(app).url_input().read(app).accent(),
                theme::http_method(HttpMethod::Get),
                "a fresh editor uses the GET accent"
            );
        });

        let existing = cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.add_row(RowKind::Header, window, cx)
            })
        });
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_method(HttpMethod::Delete, window, cx)
            });
        });
        let added = cx.update(|window, app| {
            editor.update(app, |editor, cx| editor.add_row(RowKind::Query, window, cx))
        });

        cx.update(|_, app| {
            let accent = theme::http_method(HttpMethod::Delete);
            let editor = editor.read(app);
            assert_eq!(editor.url_input().read(app).accent(), accent);
            assert_eq!(editor.timeout_input().read(app).accent(), accent);
            assert_eq!(editor.body_input().read(app).accent(), accent);

            let row = editor.row(RowKind::Header, existing).expect("existing row");
            assert_eq!(row.key.read(app).accent(), accent, "existing key");
            assert_eq!(row.value.read(app).accent(), accent, "existing value");

            let row = editor.row(RowKind::Query, added).expect("added row");
            assert_eq!(row.key.read(app).accent(), accent, "new key");
            assert_eq!(row.value.read(app).accent(), accent, "new value");
        });
    }

    #[gpui::test]
    async fn invalid_url_and_json_render_validation_lines(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let url = cx.update(|_, app| editor.read(app).url_input());
        let body = cx.update(|_, app| editor.read(app).body_input());

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Json, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        cx.update(|window, app| {
            url.update(app, |input, cx| {
                input.set_content("https://api.example.com/users", window, cx)
            });
            body.update(app, |input, cx| input.set_content(r#"{"ok":"#, window, cx));
        });

        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert!(editor.url_error.is_none(), "the URL should validate");
            assert!(
                editor.body_error.is_some(),
                "malformed JSON should set a body error"
            );
        });
        assert!(
            cx.debug_bounds("request-body-error").is_some(),
            "malformed JSON should render a validation line"
        );

        cx.update(|window, app| {
            url.update(app, |input, cx| input.set_content("not a url", window, cx));
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        cx.update(|_, app| {
            assert!(
                editor.read(app).url_error.is_some(),
                "an invalid URL should set a URL error"
            );
        });
        // The line itself is painted by the request pane's URL row; the shell
        // tests assert `request-url-error` is present after a failed send.
    }

    /// A body this large is never parsed on the UI thread: the toolbar says a
    /// check is running, and the error arrives later from the background.
    #[gpui::test]
    async fn a_large_json_body_is_checked_off_the_ui_thread(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let url = cx.update(|_, app| editor.read(app).url_input());
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Json, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
            // The UI reports one problem at a time; a valid URL lets the body's
            // arrive.
            url.update(app, |input, cx| {
                input.set_content("https://api.example.com/users", window, cx)
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());

        // Invalid JSON over the threshold, with no variable placeholder so the
        // editor does not resolve and validate it synchronously.
        let mut text = String::with_capacity(LARGE_JSON_CHECK + 16);
        text.push_str(r#"{"broken":"#);
        while text.len() < LARGE_JSON_CHECK {
            text.push('x');
        }
        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(text.clone(), window, cx));
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        assert!(
            cx.debug_bounds("request-body-checking").is_some(),
            "a large JSON body shows the checking hint"
        );
        assert!(
            cx.debug_bounds("request-body-error").is_none(),
            "the error is not known until the background check finishes"
        );

        cx.executor()
            .advance_clock(JSON_CHECK_DEBOUNCE + Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        // debug_bounds keeps a selector it painted once (the frame does not
        // clear the map), so "no longer shown" is the state, not an absent
        // selector.
        assert!(
            !cx.update(|_, app| editor.read(app).body_checking_json()),
            "the hint clears once the check installs"
        );
        assert!(
            cx.debug_bounds("request-body-error").is_some(),
            "the background check reports the syntax error"
        );
    }

    /// A large body that carries a placeholder is resolved and checked on the
    /// background as well; the UI thread only measures it and reports the
    /// missing names.
    #[gpui::test]
    async fn a_large_templated_json_body_is_checked_off_the_ui_thread(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let url = cx.update(|_, app| editor.read(app).url_input());
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.set_body_mode(BodyMode::Json, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
            url.update(app, |input, cx| {
                input.set_content("https://api.example.com/users", window, cx)
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());

        let mut text = String::with_capacity(LARGE_JSON_CHECK + 32);
        text.push_str(r#"{"token":"{{token}}","broken":"#);
        while text.len() < LARGE_JSON_CHECK {
            text.push('x');
        }
        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(text.clone(), window, cx));
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        assert!(
            cx.debug_bounds("request-body-checking").is_some(),
            "a templated large body shows the checking hint"
        );
        assert!(
            cx.debug_bounds("request-body-error").is_none(),
            "the resolved text is not parsed on the UI thread"
        );

        cx.executor()
            .advance_clock(JSON_CHECK_DEBOUNCE + Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        assert!(
            !cx.update(|_, app| editor.read(app).body_checking_json()),
            "the hint clears once the background check installs"
        );
        assert!(
            cx.debug_bounds("request-body-error").is_some(),
            "the background check reports the syntax error"
        );
    }

    /// A valid large templated body resolves and parses on the worker; the
    /// checking hint clears with no error and no full resolve on the UI thread.
    #[gpui::test]
    async fn a_valid_large_templated_body_clears_the_check_without_an_error(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let url = cx.update(|_, app| editor.read(app).url_input());
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.set_body_mode(BodyMode::Json, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
            url.update(app, |input, cx| {
                input.set_content("https://api.example.com/users", window, cx)
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());

        let mut text = String::with_capacity(LARGE_JSON_CHECK + 32);
        text.push_str(r#"{"token":"{{token}}","data":""#);
        while text.len() < LARGE_JSON_CHECK {
            text.push('x');
        }
        text.push_str(r#""}"#);
        let resolutions = cx.update(|_, app| editor.read(app).body_resolutions.get());
        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(text.clone(), window, cx));
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        assert!(
            cx.debug_bounds("request-body-checking").is_some(),
            "a templated large body shows the checking hint"
        );

        cx.executor()
            .advance_clock(JSON_CHECK_DEBOUNCE + Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        assert!(
            !cx.update(|_, app| editor.read(app).body_checking_json()),
            "the hint clears once the worker's resolved parse installs"
        );
        assert!(
            cx.debug_bounds("request-body-error").is_none(),
            "a valid resolved body reports no error"
        );
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_text, text);
            assert!(
                editor.body_error().is_none(),
                "the installed check cleared the error"
            );
            assert!(!editor.body_checking_json());
            assert_eq!(
                editor.body_resolutions.get(),
                resolutions,
                "the worker resolved the body, not the UI thread"
            );
        });
    }

    /// The error installed for a large templated body is exactly the error a
    /// direct parse of the resolved text produces, line and column included.
    #[gpui::test]
    async fn a_large_templated_error_matches_the_resolved_parse(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let url = cx.update(|_, app| editor.read(app).url_input());
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.set_body_mode(BodyMode::Json, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
            url.update(app, |input, cx| {
                input.set_content("https://api.example.com/users", window, cx)
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());

        let mut text = String::with_capacity(LARGE_JSON_CHECK + 32);
        text.push_str("{\n  \"token\": \"{{token}}\",\n  \"broken\": ");
        while text.len() < LARGE_JSON_CHECK {
            text.push('x');
        }
        text.push_str("\n}");
        let (resolved, missing) = resolve_text(&text, &assist_catalog().variables());
        assert!(missing.is_empty(), "the fixture only uses defined names");
        let expected = json_body_error(&resolved).expect("the resolved fixture is invalid");
        assert!(
            expected.contains("line 3 column 13"),
            "the fixture breaks at the first value after \"broken\": {expected}"
        );

        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(text.clone(), window, cx));
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        assert!(cx.debug_bounds("request-body-error").is_none());

        cx.executor()
            .advance_clock(JSON_CHECK_DEBOUNCE + Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(
                editor.body_error(),
                Some(expected.as_str()),
                "the installed error must equal parsing the resolved text"
            );
            assert!(!editor.body_checking_json());
        });
    }

    /// A check that finishes after the body changed never installs its stale
    /// result. The edit lands before the debounce fires and leaves no check of
    /// its own to replace the pending one, so only the revision guard
    /// protects the error area.
    #[gpui::test]
    async fn a_check_that_finishes_after_an_edit_is_discarded(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let url = cx.update(|_, app| editor.read(app).url_input());
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Json, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
            url.update(app, |input, cx| {
                input.set_content("https://api.example.com/users", window, cx)
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());

        let mut text = String::with_capacity(LARGE_JSON_CHECK + 16);
        text.push_str(r#"{"broken":"#);
        while text.len() < LARGE_JSON_CHECK {
            text.push('x');
        }
        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(text.clone(), window, cx));
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        assert!(
            cx.debug_bounds("request-body-checking").is_some(),
            "the first body starts a background check"
        );

        // The replacement is small and valid, so this edit computes its
        // validation inline and schedules no new check; the pending one stays
        // alive until its debounce expires.
        cx.update(|window, app| {
            body.update(app, |input, cx| {
                input.set_content(r#"{"ok":1}"#, window, cx)
            });
        });
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        // A selector once painted stays in the window's debug map, so the
        // hint's departure is asserted on the state that drives it.
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert!(!editor.body_checking_json());
            assert!(editor.body_error().is_none());
        });

        cx.executor()
            .advance_clock(JSON_CHECK_DEBOUNCE + Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_text, r#"{"ok":1}"#);
            assert!(
                editor.body_error().is_none(),
                "the stale syntax error must not install"
            );
            assert!(!editor.body_checking_json());
        });
    }

    /// Formatting a large body runs in the background too; the toolbar says
    /// so, and the pretty text installs once the parse finishes.
    #[gpui::test]
    async fn a_large_json_body_is_formatted_off_the_ui_thread(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Json, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());

        let mut text = String::with_capacity(LARGE_JSON_CHECK + 32);
        text.push_str(r#"{"key":"{{token}}"#);
        while text.len() < LARGE_JSON_CHECK {
            text.push('x');
        }
        text.push_str(r#""}"#);
        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(text.clone(), window, cx));
        });
        cx.update(|window, app| {
            editor.update(app, |editor, cx| editor.format_body(window, cx));
        });
        // The parse itself runs on the worker; whether it lands before or
        // after the frame that would paint the hint is timing, so assert the
        // state that drives the hint rather than its transient selector.
        cx.run_until_parked();
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
        let expected = serde_json::to_string_pretty(
            &serde_json::from_str::<serde_json::Value>(&text).expect("the fixture is valid JSON"),
        )
        .expect("pretty");
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert!(!editor.json_formatting, "the format task has installed");
            assert_eq!(editor.body_text, expected);
            assert_eq!(body.read(app).content(), expected);
            assert!(
                editor.body_error().is_none(),
                "a successful pretty-print proves the body is valid"
            );
            assert!(
                !editor.body_checking_json(),
                "no redundant check follows the format"
            );
            // The quiet install refreshed the stored spans, so they describe
            // the formatted text and agree with the marks the area will paint.
            assert_eq!(editor.body_spans.raw, placeholders(&expected));
            assert!(
                editor
                    .body_spans
                    .missing
                    .iter()
                    .any(|span| span.name == "token"),
                "the placeholder survived the pretty-print"
            );
            assert_eq!(body.read(app).missing_spans(), editor.body_spans.missing);
        });
    }

    /// A replacement draft must not accept an outcome started under the old
    /// one; the generation advances on every load.
    #[gpui::test]
    async fn loading_a_draft_advances_the_generation(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let before = cx.update(|_, app| editor.read(app).draft_generation);
        let mut spec = RequestSpec::new("Loaded");
        spec.url = "https://example.test".to_owned();
        cx.update(|_, app| editor.update(app, |editor, cx| editor.load(&spec, cx)));
        let after = cx.update(|_, app| editor.read(app).draft_generation);
        assert_eq!(after, before.wrapping_add(1), "a load replaces the draft");

        cx.update(|_, app| editor.update(app, |editor, cx| editor.load(&spec, cx)));
        assert_eq!(
            cx.update(|_, app| editor.read(app).draft_generation),
            after.wrapping_add(1),
            "every load advances the generation again"
        );
    }

    /// A quiet load indexes the body it installs: the stored spans describe
    /// the loaded text, and the first keystroke reuses that index instead of
    /// scanning the body again.
    #[gpui::test]
    async fn loading_a_body_refreshes_the_stored_spans(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler as _;

        let (editor, cx) = editor_view(cx);
        let text = format!(
            r#"{{"token":"{{{{token}}}}","missing":"{{{{missing}}}}","pad":"{}"}}"#,
            "x".repeat(2048)
        );
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                let mut spec = RequestSpec::new("Loaded");
                spec.body = RequestBody::Json(text.clone());
                editor.load(&spec, cx);
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_text, text);
            assert_eq!(editor.body_spans.raw, placeholders(&text));
            assert_eq!(
                editor
                    .body_spans
                    .missing
                    .iter()
                    .map(|span| span.name.as_str())
                    .collect::<Vec<_>>(),
                ["missing"]
            );
            assert_eq!(
                full_scan_missing(&text, &editor.variable_catalog),
                ["missing".to_owned()]
            );
            // The load itself indexed the body once; nothing is pending
            // behind the returned spans.
            assert_eq!(editor.body_input.read(app).span_scans(), 1);
            assert_matches_uncached(editor);
        });

        cx.update(|window, app| {
            let body = editor.read(app).body_input();
            body.update(app, |input, cx| {
                input.replace_text_in_range(None, " ", window, cx)
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_input.read(app).span_scans(), 1);
            assert_eq!(editor.body_spans.raw, placeholders(&editor.body_text));
            assert_eq!(
                editor
                    .body_spans
                    .missing
                    .iter()
                    .map(|span| span.name.as_str())
                    .collect::<Vec<_>>(),
                ["missing"]
            );
            assert_eq!(
                editor.body_input.read(app).missing_spans(),
                editor.body_spans.missing
            );
            assert_matches_uncached(editor);
        });
    }

    /// A loaded description installs without reporting an edit, and typing
    /// into the area reports one change whose line breaks the draft keeps.
    #[gpui::test]
    async fn a_description_loads_quietly_and_typing_reports_it(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let (editor, cx) = editor_view(cx);
        let reported = Rc::new(RefCell::new(Vec::new()));
        cx.update(|_, app| {
            let reported = reported.clone();
            editor.update(app, |editor, cx| {
                editor.set_on_change(move |change, _, _| {
                    if let DraftChange::Description(text) = change {
                        reported.borrow_mut().push(text);
                    }
                });
                let mut spec = RequestSpec::new("Described");
                spec.description = "第一行\n第二行".to_owned();
                editor.load(&spec, cx);
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.description_text, "第一行\n第二行");
            assert_eq!(
                editor.description_input().read(app).content(),
                "第一行\n第二行"
            );
            assert_eq!(editor.spec().description, "第一行\n第二行");
            assert!(
                reported.borrow().is_empty(),
                "a quiet load must not report an edit"
            );
        });

        cx.update(|window, app| {
            let input = editor.read(app).description_input();
            input.update(app, |input, cx| {
                input.set_content("alpha\nbeta\ngamma", window, cx)
            });
        });
        cx.update(|_, app| {
            assert_eq!(*reported.borrow(), ["alpha\nbeta\ngamma"]);
            assert_eq!(editor.read(app).spec().description, "alpha\nbeta\ngamma");
        });
    }

    /// The description area is prose: no line-number gutter and no variable
    /// assist, so a `{{name}}` in the text stays literal even after the app
    /// pushes the environment's catalog to the request fields.
    #[gpui::test]
    async fn a_description_is_prose_without_line_numbers_or_variable_assist(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let input = cx.update(|_, app| editor.read(app).description_input());
        cx.update(|window, app| {
            input.update(app, |input, cx| {
                input.set_content("{{token}} stays verbatim", window, cx)
            });
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            let input = input.read(app);
            assert!(!input.draws_line_numbers(), "prose has no gutter");
            assert!(
                input.completion().is_none() && !input.has_variable_overlay(),
                "no variable card opens in the description"
            );
            // The body's catalog knows `token`; a pushed catalog would resolve
            // it here too. The description area never receives the push, so it
            // still reports the name as missing — and the text is unchanged.
            assert_eq!(
                input
                    .missing_spans()
                    .iter()
                    .map(|span| span.name.as_str())
                    .collect::<Vec<_>>(),
                ["token"]
            );
            assert_eq!(editor.spec().description, "{{token}} stays verbatim");
        });
    }

    /// Both protocols offer the tab, and an empty draft shows the prose
    /// placeholder inside a full-height content area.
    #[gpui::test]
    async fn the_description_tab_is_offered_for_both_protocols(cx: &mut gpui::TestAppContext) {
        assert!(
            RequestTab::offered(RequestProtocol::Http).any(|tab| tab == RequestTab::Description)
        );
        assert!(
            RequestTab::offered(RequestProtocol::WebSocket)
                .any(|tab| tab == RequestTab::Description),
            "Body is the only tab a handshake hides"
        );

        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            let input = editor.read(app).description_input();
            let input = input.read(app);
            assert_eq!(input.content(), "");
            assert_eq!(
                input.placeholder(),
                i18n::t(Key::EditorDescriptionPlaceholder),
                "the empty description is the placeholder, not a card"
            );
        });
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx)
            });
        });
        draw(cx);
        let bounds = cx
            .debug_bounds("request-description")
            .expect("the selected Description tab renders its area");
        assert!(
            bounds.size.height > px(0.),
            "the area fills the height left under the section row"
        );
    }

    /// A user tab click reports the new section once; loading a request and
    /// restoring a remembered section stay silent.
    #[gpui::test]
    async fn a_section_selection_reports_once_and_restores_stay_silent(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let (editor, cx) = editor_view(cx);
        let reported = Rc::new(RefCell::new(Vec::new()));
        cx.update(|_, app| {
            let reported = reported.clone();
            editor.update(app, |editor, _| {
                editor.set_on_tab_change(move |tab, _| reported.borrow_mut().push(tab));
            });
        });

        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Headers, cx));
        });
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Headers, cx));
        });
        assert_eq!(
            reported.borrow().as_slice(),
            [RequestTab::Headers],
            "only a real change reports, and only once"
        );

        let before_load = reported.borrow().len();
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.load(&RequestSpec::new("Saved"), cx);
                assert_eq!(
                    editor.tab(),
                    RequestTab::Headers,
                    "load keeps the section it found"
                );
            });
        });
        assert_eq!(
            reported.borrow().len(),
            before_load,
            "load reports no section"
        );

        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.apply_section(RequestTab::Auth, cx));
        });
        cx.update(|_, app| assert_eq!(editor.read(app).tab(), RequestTab::Auth));
        assert_eq!(
            reported.borrow().as_slice(),
            [RequestTab::Headers],
            "a restored section is not reported"
        );

        let mut socket = RequestSpec::new("Socket");
        socket.protocol = RequestProtocol::WebSocket;
        socket.url = "ws://restored.test/socket".to_owned();
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.load(&socket, cx);
                editor.apply_section(RequestTab::Body, cx);
                assert_eq!(
                    editor.tab(),
                    RequestTab::Params,
                    "a WebSocket draft has no Body section"
                );
            });
        });
        assert_eq!(
            reported.borrow().as_slice(),
            [RequestTab::Headers],
            "neither the protocol clamp nor the restore reports"
        );
    }

    /// Moving away from the tab and back keeps the draft's prose, including
    /// its line breaks.
    #[gpui::test]
    async fn the_description_tab_keeps_its_text_across_tabs(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            let input = editor.read(app).description_input();
            input.update(app, |input, cx| {
                input.set_content("line one\nline two", window, cx)
            });
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx)
            });
        });
        cx.update(|_, app| assert_eq!(editor.read(app).spec().description, "line one\nline two"));

        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Params, cx));
        });
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx)
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(
                editor.description_input().read(app).content(),
                "line one\nline two"
            );
            assert_eq!(editor.spec().description, "line one\nline two");
        });
    }

    /// A freshly opened Description tab reads; the editor is one mode away.
    #[gpui::test]
    async fn the_description_tab_starts_in_read_mode(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx);
            });
            assert_eq!(editor.read(app).description_mode, DescriptionMode::Read);
        });
        draw(cx);
        assert!(
            cx.debug_bounds("request-description-read").is_some(),
            "Read mode is the default and renders its view"
        );
    }

    /// Read mode, the default, paints the stored prose, line breaks and all,
    /// instead of the editing surface.
    #[gpui::test]
    async fn reading_the_description_shows_the_stored_text(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            let input = editor.read(app).description_input();
            input.update(app, |input, cx| {
                input.set_content("第一行\n第二行", window, cx)
            });
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx);
            });
        });
        draw(cx);
        let read = cx
            .debug_bounds("request-description-read")
            .expect("the selected Read mode renders its view");
        assert!(
            read.size.height > px(0.),
            "the read view fills the height left under the toolbar"
        );
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.description_text, "第一行\n第二行");
            assert_eq!(editor.spec().description, "第一行\n第二行");
        });
    }

    /// A read description taller than the tab floats the shared vertical bar
    /// over its trailing edge, so long prose can be scrolled by thumb.
    #[gpui::test]
    async fn a_tall_read_description_shows_a_vertical_bar(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let long: String = (0..120)
            .map(|index| format!("第 {index} 行描述"))
            .collect::<Vec<_>>()
            .join("\n");
        cx.update(|window, app| {
            let input = editor.read(app).description_input();
            input.update(app, |input, cx| input.set_content(long.clone(), window, cx));
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx);
            });
        });
        draw(cx);
        draw(cx);
        assert!(
            vertical_bar_shown(cx, "request-description-scrollbar"),
            "a description taller than the tab shows its bar"
        );
        assert!(
            cx.debug_bounds("request-description-scrollbar-thumb")
                .is_some(),
            "the bar has a thumb"
        );
    }

    /// Read mode has no editing surface, so the default Description tab keeps
    /// the description out of the Tab ring; Edit puts it back.
    #[gpui::test]
    async fn read_mode_leaves_the_description_out_of_tab_traversal(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx);
            });
        });
        let url = cx.update(|_, app| {
            editor
                .read(app)
                .url_input()
                .read(app)
                .focus_handle()
                .clone()
        });
        assert_eq!(
            cx.update(|_, app| editor.read(app).focus_handles(app)),
            vec![url.clone()],
            "Read mode keeps only the URL field in the Tab ring"
        );
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_description_mode(DescriptionMode::Edit, window, cx)
            });
        });
        let description = cx.update(|_, app| {
            editor
                .read(app)
                .description_input()
                .read(app)
                .focus_handle()
                .clone()
        });
        assert_eq!(
            cx.update(|_, app| editor.read(app).focus_handles(app)),
            vec![url, description],
            "Edit mode appends the description field to the Tab ring"
        );
    }

    /// Moving from Read back to Edit restores the same prose and the draft it
    /// already held.
    #[gpui::test]
    async fn switching_back_to_edit_keeps_the_description(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            let input = editor.read(app).description_input();
            input.update(app, |input, cx| {
                input.set_content("alpha\nbeta", window, cx)
            });
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx);
                editor.set_description_mode(DescriptionMode::Edit, window, cx);
            });
        });
        draw(cx);
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.description_mode, DescriptionMode::Edit);
            assert_eq!(
                editor.description_input().read(app).content(),
                "alpha\nbeta"
            );
            assert_eq!(editor.spec().description, "alpha\nbeta");
        });
    }

    /// Reading an empty description, the default view, shows the same prompt
    /// as the empty editor, inside the read view rather than a separate
    /// empty-state card.
    #[gpui::test]
    async fn reading_an_empty_description_shows_the_placeholder(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx);
            });
        });
        draw(cx);
        assert!(cx.debug_bounds("request-description-read").is_some());
        assert!(
            cx.debug_bounds("request-description-read-placeholder")
                .is_some(),
            "the empty read view keeps the prose prompt"
        );
    }

    /// Reading a stored description can select and copy it; the draft and its
    /// save state stay exactly as loaded.
    #[gpui::test]
    async fn selecting_and_copying_a_read_description_leaves_the_draft_alone(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let text = "第一行描述\nsecond line with words";
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                let mut spec = RequestSpec::new("Saved");
                spec.description = text.to_owned();
                editor.load(&spec, cx);
                editor.set_tab(RequestTab::Description, cx);
            });
        });
        draw(cx);
        let before = cx.update(|_, app| editor.read(app).spec());
        let generation = cx.update(|_, app| editor.read(app).draft_generation);

        let focus = cx.update(|_, app| editor.read(app).description_read.read(app).focus_handle());
        cx.update(|window, _| window.focus(&focus));
        draw(cx);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("secondary-c");

        // `spec()` assembles its value through `RequestSpec::new`, which mints a
        // fresh id on every call; only that id may differ.
        let mut after = cx.update(|_, app| editor.read(app).spec());
        after.id = before.id;
        assert_eq!(clipboard(cx), text, "the whole description is copied");
        assert_eq!(
            after, before,
            "copying changes neither the draft nor its save state"
        );
        assert_eq!(
            cx.update(|_, app| editor.read(app).draft_generation),
            generation
        );
        assert_eq!(
            cx.update(|_, app| editor.read(app).description_text.clone()),
            text
        );
    }

    /// A drag inside the mounted read view selects the bytes under the
    /// pointer, and Ctrl+C copies exactly that range.
    #[gpui::test]
    async fn a_drag_in_a_read_description_selects_and_copies(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let text = "First line of the description\nsecond line";
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                let mut spec = RequestSpec::new("Saved");
                spec.description = text.to_owned();
                editor.load(&spec, cx);
                editor.set_tab(RequestTab::Description, cx);
            });
        });
        draw(cx);
        draw(cx);
        let row = cx
            .debug_bounds("request-description-read-lines-code-0")
            .expect("the description rows are painted");
        let start = row.origin + gpui::point(px(2.), row.size.height / 2.);
        let end = row.origin + gpui::point(px(80.), row.size.height / 2.);

        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());

        let selection = cx
            .update(|_, app| editor.read(app).description_read.read(app).selection())
            .expect("the drag leaves a selection");
        assert!(!selection.is_empty(), "the drag selects text");

        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), &text[selection]);
        assert_eq!(
            cx.update(|_, app| editor.read(app).spec().description),
            text,
            "the selection does not edit the description"
        );
    }

    /// Switching away from and back to the Description section tab keeps the
    /// tab's chosen mode, including a switch away from the default.
    #[gpui::test]
    async fn a_description_tab_keeps_its_mode_across_section_tabs(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx);
                editor.set_description_mode(DescriptionMode::Edit, window, cx);
            });
        });
        draw(cx);
        assert!(
            cx.debug_bounds("request-description-read").is_none(),
            "Edit mode shows no read view"
        );

        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Params, cx));
        });
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_tab(RequestTab::Description, cx)
            });
        });
        draw(cx);
        cx.update(|_, app| {
            assert_eq!(editor.read(app).description_mode, DescriptionMode::Edit);
        });
        assert!(cx.debug_bounds("request-description-read").is_none());
    }

    /// Pretty-printing replaces the body quietly; the stored spans and the
    /// area's marks both follow the formatted text.
    #[gpui::test]
    async fn formatting_a_body_refreshes_the_stored_spans(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.set_body_mode(BodyMode::Json, window, cx);
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());
        let text = r#"{"token":"{{token}}","other":"{{missing}}"}"#;
        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(text, window, cx));
        });

        cx.update(|window, app| {
            editor.update(app, |editor, cx| editor.format_body(window, cx));
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert!(
                editor.body_text.contains('\n'),
                "the body was pretty-printed"
            );
            assert_eq!(editor.body_spans.raw, placeholders(&editor.body_text));
            assert_eq!(
                editor
                    .body_spans
                    .missing
                    .iter()
                    .map(|span| span.name.as_str())
                    .collect::<Vec<_>>(),
                ["missing"]
            );
            assert_eq!(body.read(app).content(), editor.body_text.as_str());
            assert_eq!(body.read(app).missing_spans(), editor.body_spans.missing);
            assert_eq!(
                full_scan_missing(&editor.body_text, &editor.variable_catalog),
                ["missing".to_owned()]
            );
            assert_matches_uncached(editor);
        });
    }

    /// Undo and redo arrive as ordinary changes; the spans they restore match
    /// a scan of the restored text in both directions.
    #[gpui::test]
    async fn undoing_and_redoing_an_edit_restores_the_stored_spans(cx: &mut gpui::TestAppContext) {
        use crate::views::text_input::EditCommand;
        use gpui::EntityInputHandler as _;

        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.set_body_mode(BodyMode::Json, window, cx);
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());
        let initial = r#"{"a":"{{host}}"}"#;
        cx.update(|window, app| {
            body.update(app, |input, cx| input.set_content(initial, window, cx));
        });
        let before = cx.update(|_, app| editor.read(app).body_spans.clone());

        // The caret sits at the end after a load, so this appends one edit
        // that adds a second placeholder.
        cx.update(|window, app| {
            body.update(app, |input, cx| {
                input.replace_text_in_range(None, r#","b":"{{missing}}""#, window, cx)
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_spans.raw, placeholders(&editor.body_text));
            assert!(
                editor
                    .body_spans
                    .missing
                    .iter()
                    .any(|span| span.name == "missing")
            );
        });

        cx.update(|window, app| {
            body.update(app, |input, cx| {
                input.perform_edit(EditCommand::Undo, window, cx)
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_text, initial);
            assert_eq!(editor.body_spans.raw, before.raw);
            assert!(editor.body_spans.missing.is_empty());
            assert_eq!(body.read(app).content(), editor.body_text.as_str());
            assert_eq!(body.read(app).missing_spans(), editor.body_spans.missing);
            assert_matches_uncached(editor);
        });

        cx.update(|window, app| {
            body.update(app, |input, cx| {
                input.perform_edit(EditCommand::Redo, window, cx)
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_spans.raw, placeholders(&editor.body_text));
            assert_eq!(
                editor
                    .body_spans
                    .missing
                    .iter()
                    .map(|span| span.name.as_str())
                    .collect::<Vec<_>>(),
                ["missing"]
            );
            assert_eq!(body.read(app).missing_spans(), editor.body_spans.missing);
            assert_matches_uncached(editor);
        });
    }

    /// A change whose generation is more than one past the span cache still
    /// produces the spans a full scan would.
    #[gpui::test]
    async fn a_generation_gap_falls_back_to_a_full_scan(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler as _;

        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.set_body_mode(BodyMode::Json, window, cx);
            });
        });
        let body = cx.update(|_, app| editor.read(app).body_input());
        cx.update(|window, app| {
            body.update(app, |input, cx| {
                input.set_content(r#"{"a":"{{host}}"}"#, window, cx)
            });
        });

        // Two quiet replacements the notification path never sees, then one
        // typed edit: its delta describes only the last replacement, so the
        // cache is two generations behind.
        cx.update(|_, app| {
            body.update(app, |input, _| {
                input.set_content_quiet(r#"{"b":"{{missing}}"}"#)
            });
        });
        cx.update(|_, app| {
            body.update(app, |input, _| {
                input.set_content_quiet(r#"{"c":"{{other}}"}"#)
            });
        });
        cx.update(|window, app| {
            body.update(app, |input, cx| {
                input.replace_text_in_range(None, " ", window, cx)
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_text, body.read(app).content());
            assert_eq!(editor.body_spans.raw, placeholders(&editor.body_text));
            assert_eq!(
                editor
                    .body_spans
                    .missing
                    .iter()
                    .map(|span| span.name.as_str())
                    .collect::<Vec<_>>(),
                ["other"]
            );
            assert_eq!(
                full_scan_missing(&editor.body_text, &editor.variable_catalog),
                ["other".to_owned()]
            );
            assert_matches_uncached(editor);
        });
    }

    /// The unsplit pass the editor used to run, so the cached URL and body
    /// outcomes can be compared against it verbatim.
    fn full_validation(editor: &RequestEditor) -> (Option<String>, Option<String>) {
        let spec = editor.current_spec();
        let (resolved, missing) =
            resolve_request_lossy(&spec, &editor.variable_catalog.variables());
        if !missing.is_empty() {
            return (None, None);
        }
        match validate_request(&resolved) {
            Ok(_) => (None, None),
            Err(PosthasteError::InvalidUrl(message)) => (Some(message), None),
            Err(PosthasteError::InvalidBody(message)) => (None, Some(message)),
            Err(_) => (None, None),
        }
    }

    /// Asserts the cached outcome and the recomposed generated headers equal
    /// the unsplit pass over the same fields.
    fn assert_matches_uncached(editor: &RequestEditor) {
        assert_eq!(
            (editor.url_error.clone(), editor.body_error.clone()),
            full_validation(editor),
            "the cached errors must match a full validation"
        );
        assert_eq!(
            editor.generated,
            generated_headers_with_file_length(&editor.current_spec(), editor.upload_file_length()),
            "the generated headers must match the uncached composer"
        );
    }

    #[gpui::test]
    async fn a_url_edit_reuses_the_unchanged_body_result(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        // The scenario's 5 MiB JSON body: a placeholder plus a large payload.
        let mut body = String::with_capacity(5 * 1024 * 1024 + 32);
        body.push_str(r#"{"token":"{{token}}","data":""#);
        body.push_str(&"x".repeat(5 * 1024 * 1024));
        body.push_str(r#""}"#);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.url = "https://api.example.com/items".into();
                editor.body_mode = BodyMode::Json;
                editor.body_text = body.into();
                // A direct fixture assignment, so index the spans it skipped.
                editor.body_spans.raw = placeholders(editor.body_text.as_str());
                editor.refresh_validation();
                assert_matches_uncached(editor);
            });
            editor.update(app, |editor, _| {
                // Count from a settled draft: only the upcoming URL edit.
                editor.body_validations.set(0);
                editor.body_resolutions.set(0);
            });
        });

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.url_changed("https://api.example.com/other".to_owned(), window, cx)
            });
        });

        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(
                editor.body_validations.get(),
                0,
                "a URL-only edit must reuse the cached body outcome"
            );
            assert_eq!(
                editor.body_resolutions.get(),
                0,
                "a URL-only edit must not resolve the body"
            );
            assert_matches_uncached(editor);
        });
    }

    #[gpui::test]
    async fn a_placeholder_free_body_is_measured_without_resolving(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, _| {
                editor.url = "https://api.example.com/items".into();
                editor.body_mode = BodyMode::Json;
                editor.body_text = r#"{"pi":3.14159,"unit":"µs"}"#.into();
                editor.body_resolutions.set(0);
                editor.body_validations.set(0);
                // Both halves were set directly, so both are stale: the body
                // text and the URL the constructor validated as empty.
                editor.refresh_validation();
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.body_validations.get(), 1);
            assert_eq!(
                editor.body_resolutions.get(),
                0,
                "a placeholder-free body is not resolved"
            );
            assert!(editor.body_error.is_none());
            let length = editor
                .generated
                .iter()
                .find(|header| header.name == "Content-Length")
                .expect("the composer shows a length");
            assert_eq!(
                length.value,
                editor.body_text.len().to_string(),
                "the length is the text's byte length, multibyte text included"
            );
            assert_matches_uncached(editor);
        });

        // A small complete placeholder still resolves immediately.
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                set_body_text(editor, r#"{"token":"{{token}}"}"#, cx);
                editor.refresh_body_validation();
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert!(
                editor.body_resolutions.get() > 0,
                "a placeholder body falls back to resolution"
            );
            assert_matches_uncached(editor);
        });
    }

    /// A large templated body derives its missing names from the stored spans:
    /// the composed result matches a full resolution for defined, missing,
    /// empty-valued, and repeated names, and no copy is resolved.
    #[gpui::test]
    async fn large_templated_validation_matches_a_full_resolution(cx: &mut gpui::TestAppContext) {
        use std::collections::BTreeMap;

        let (editor, cx) = editor_view(cx);
        let mut body = String::from(
            r#"{"a":"{{defined}}","b":"{{missing}}","c":"{{empty}}","d":"{{missing}}","e":"{{defined}}"}"#,
        );
        body.push_str(&"x".repeat(LARGE_JSON_CHECK));
        let mut defaults = BTreeMap::new();
        defaults.insert("defined".to_owned(), "value".to_owned());
        defaults.insert("empty".to_owned(), String::new());
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(VariableCatalog::from_scopes(&defaults, None), cx);
                let mut spec = RequestSpec::new("Large");
                spec.url = "https://example.test/items".into();
                spec.body = RequestBody::Json(body.clone());
                editor.load(&spec, cx);
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            // The resolver's own answer for the same body, as the small path
            // would compute it: an empty value still resolves, and a repeated
            // missing name is listed once.
            let mut probe = RequestSpec::new("Probe");
            probe.body = editor.body_for_mode(editor.body_mode);
            let (_, full_missing) =
                resolve_request_lossy(&probe, &editor.variable_catalog.variables());
            assert_eq!(full_missing, ["missing".to_owned()]);

            let validation = editor.body_validation.as_ref().expect("the body validated");
            assert_eq!(validation.missing, full_missing, "the same sorted list");
            assert!(validation.checking_json, "the parse is deferred");
            assert_eq!(
                validation.content_length,
                Some(editor.body_text.len() as u64),
                "Content-Length stays the raw text's byte length"
            );
            assert_eq!(
                editor.body_resolutions.get(),
                0,
                "a large templated body is not resolved"
            );
            assert_matches_uncached(editor);
        });

        // A large plain-text body takes the same route; it used to resolve the
        // text only to learn the missing names.
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Text, window, cx)
            });
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            let validation = editor
                .body_validation
                .as_ref()
                .expect("the body revalidated");
            assert_eq!(validation.missing, ["missing".to_owned()]);
            assert!(
                !validation.checking_json,
                "a text body has no JSON check to defer"
            );
            assert_eq!(
                editor.body_resolutions.get(),
                0,
                "a large templated text body is not resolved either"
            );
        });
    }

    #[gpui::test]
    async fn a_catalog_push_skips_a_body_that_cannot_read_it(cx: &mut gpui::TestAppContext) {
        use std::collections::BTreeMap;

        let (editor, cx) = editor_view(cx);
        // The scenario's large, placeholder-free JSON body: an environment
        // switch pushes a new catalog, and that push must not copy, rescan,
        // or re-check a body that cannot depend on the names.
        let mut body = String::with_capacity(LARGE_JSON_CHECK + 32);
        body.push_str(r#"{"data":""#);
        body.push_str(&"x".repeat(LARGE_JSON_CHECK));
        body.push_str(r#""}"#);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.url = "https://{{host}}/items".into();
                editor.body_mode = BodyMode::Json;
                editor.body_text = body.into();
                editor.refresh_validation();
                editor.schedule_json_check(cx);
            });
        });
        let body_revision = cx.update(|_, app| editor.read(app).body_revision);
        cx.update(|_, app| {
            editor.update(app, |editor, _| {
                editor.body_validations.set(0);
                editor.body_resolutions.set(0);
            });
        });

        // An environment without `host`: the URL half must move, the body
        // half must stay exactly where it was, pending check included.
        let defaults: BTreeMap<String, String> = [("token".to_owned(), "t".to_owned())].into();
        let catalog = VariableCatalog::from_scopes(&defaults, None);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_variable_catalog(catalog, cx));
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(
                editor.body_revision, body_revision,
                "a placeholder-free body is not invalidated"
            );
            assert_eq!(
                editor.body_validations.get(),
                0,
                "a placeholder-free body is not re-measured"
            );
            assert_eq!(
                editor.body_resolutions.get(),
                0,
                "a placeholder-free body is not resolved"
            );
            assert!(
                editor.body_checking_json(),
                "the pending syntax check survives the push"
            );
            assert_eq!(
                editor
                    .url_validation
                    .as_ref()
                    .expect("the URL half validated")
                    .missing,
                vec!["host".to_owned()],
                "the URL half follows the new catalog"
            );
        });

        // A body carrying a placeholder still revalidates: its resolved text
        // moved, so its missing names and error can move with it.
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                set_body_text(editor, r#"{"token":"{{token}}"}"#, cx);
                editor.refresh_body_validation();
            });
        });
        cx.update(|_, app| {
            editor.update(app, |editor, _| editor.body_validations.set(0));
        });
        let empty: BTreeMap<String, String> = BTreeMap::new();
        let catalog = VariableCatalog::from_scopes(&empty, None);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_variable_catalog(catalog, cx));
        });
        cx.update(|_, app| {
            assert_eq!(
                editor.read(app).body_validations.get(),
                1,
                "a placeholder-carrying body follows the catalog"
            );
        });
    }

    #[gpui::test]
    async fn a_catalog_push_skips_a_url_half_that_cannot_read_it(cx: &mut gpui::TestAppContext) {
        use std::collections::BTreeMap;

        let (editor, cx) = editor_view(cx);
        // A long table with no placeholder anywhere: an environment switch
        // pushes a new catalog, and that push must not clone, resolve, or
        // validate every loaded row for a half that cannot depend on the
        // names.
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                let mut spec = RequestSpec::new("Long query");
                spec.url = "http://127.0.0.1/echo".to_owned();
                spec.query = (0..500)
                    .map(|index| KeyValue::new(format!("k{index}"), format!("v{index}")))
                    .collect();
                editor.load(&spec, cx);
                editor.set_variable_catalog(assist_catalog(), cx);
            });
        });
        let before = cx.update(|_, app| {
            editor
                .read(app)
                .url_validation
                .as_ref()
                .expect("the loaded URL half validated")
                .revision
        });

        let defaults: BTreeMap<String, String> = [("token".to_owned(), "t".to_owned())].into();
        let catalog = VariableCatalog::from_scopes(&defaults, None);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_variable_catalog(catalog, cx));
        });
        cx.update(|_, app| {
            assert_eq!(
                editor
                    .read(app)
                    .url_validation
                    .as_ref()
                    .expect("the URL half keeps its outcome")
                    .revision,
                before,
                "a placeholder-free URL half is not revalidated"
            );
        });
    }

    #[gpui::test]
    async fn cached_validation_and_lengths_match_the_uncached_pass(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let upload = dir.path().join("report.bin");
        std::fs::write(&upload, b"0123456789").expect("write the upload");

        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.set_variable_catalog(assist_catalog(), cx);
                editor.url = "https://api.example.com/items?q={{token}}".into();
                editor.body_mode = BodyMode::Form;
                let rows = editor.rows_from(
                    vec![
                        KeyValue::new("a b", "c&d"),
                        KeyValue::new("uni", "é"),
                        KeyValue::new("gone", "{{missing}}"),
                    ],
                    RowKind::Form,
                    cx,
                );
                editor.form_rows = rows;
                editor.refresh_validation();
                assert_matches_uncached(editor);

                // An invalid URL wins over a malformed body, exactly as the
                // single validate_request call ordered them.
                editor.url = "not a url".into();
                editor.body_mode = BodyMode::Json;
                editor.body_text = r#"{"ok":"#.into();
                editor.refresh_validation();
                assert!(editor.url_error.is_some());
                assert!(editor.body_error.is_none());
                assert_matches_uncached(editor);

                // A WebSocket draft ignores a malformed JSON body.
                editor.url = "wss://api.example.com/socket".into();
                editor.protocol = RequestProtocol::WebSocket;
                editor.refresh_validation();
                assert!(editor.url_error.is_none());
                assert!(editor.body_error.is_none());
                assert_matches_uncached(editor);

                // A missing variable anywhere clears both displayed errors.
                editor.protocol = RequestProtocol::Http;
                editor.url = "https://api.example.com/{{missing}}".into();
                editor.refresh_validation();
                assert!(editor.url_error.is_none());
                assert!(editor.body_error.is_none());
                assert_matches_uncached(editor);

                // A file body's length comes from the cached metadata.
                editor.workspace = Some(WorkspaceStore::at(dir.path()));
                editor.file_path = upload.to_string_lossy().into_owned();
                editor.body_mode = BodyMode::File;
                editor.read_file_facts();
                editor.refresh_validation();
                let length = editor
                    .generated
                    .iter()
                    .find(|header| header.name == "Content-Length")
                    .expect("the file body shows its size");
                assert_eq!(length.value, "10");
                assert_matches_uncached(editor);

                // Multipart shows its fixed type but never a length.
                editor.body_mode = BodyMode::Multipart;
                editor.refresh_validation();
                assert!(
                    editor
                        .generated
                        .iter()
                        .all(|header| header.name != "Content-Length")
                );
                assert_matches_uncached(editor);
            });
        });
    }

    #[gpui::test]
    async fn a_variable_overlay_builds_the_field_list_once(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|window, app| {
            editor.update(app, |editor, _| editor.template_builds.set(0));
            // Runs every precedence pass; all of them read one field list.
            assert!(editor.read(app).variable_overlay(window, app).is_none());
            assert_eq!(
                editor.read(app).template_builds.get(),
                1,
                "one overlay pass builds the template-input list once"
            );
        });
    }

    #[gpui::test]
    async fn invalid_timeout_keeps_the_last_valid_value(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let timeout = cx.update(|_, app| editor.read(app).timeout_input());

        cx.update(|window, app| {
            timeout.update(app, |input, cx| input.set_content("1500", window, cx));
        });
        cx.update(|window, app| {
            timeout.update(app, |input, cx| input.set_content("soon", window, cx));
        });
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.spec().timeout_ms, Some(1500));
            assert!(editor.timeout_error().is_some());
        });
    }

    #[gpui::test]
    async fn completion_opens_for_url_and_auth_but_not_untemplated_fields(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::views::text_input::key_bindings as text_input_keys;

        cx.update(|app| app.bind_keys(text_input_keys()));
        let (host, cx) = cx.add_window_view(|_, cx| {
            let editor = cx.new(RequestEditor::new);
            UrlFieldHost { editor }
        });
        let editor = cx.update(|_, app| host.read(app).editor.clone());
        let catalog = assist_catalog();
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_variable_catalog(catalog, cx));
        });

        let url = cx.update(|_, app| editor.read(app).url_input());
        focus_field(&url, cx);
        cx.simulate_input("{{");
        paint_twice(cx);
        cx.update(|window, app| {
            assert!(
                editor.read(app).variable_overlay(window, app).is_some(),
                "the focused URL offers completion"
            );
        });

        // Auth fields are template-capable too.
        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_auth_kind(AuthKind::Bearer, window, cx);
                editor.set_tab(RequestTab::Auth, cx);
            });
        });
        let token = cx.update(|_, app| {
            let editor = editor.read(app);
            editor.auth_fields.token.clone()
        });
        focus_field(&token, cx);
        cx.simulate_input("{{");
        paint_twice(cx);
        cx.update(|window, app| {
            assert!(editor.read(app).variable_overlay(window, app).is_some());
        });

        // The timeout field is not templated, so it never takes a catalog and
        // never contributes an overlay.
        let timeout = cx.update(|_, app| editor.read(app).timeout_input());
        focus_field(&timeout, cx);
        cx.simulate_input("{{");
        paint_twice(cx);
        cx.update(|window, app| {
            assert_eq!(timeout.read(app).content(), "{{");
            assert!(editor.read(app).variable_overlay(window, app).is_none());
        });
    }

    /// Blurring the URL re-projects it from the rows. When the rows already say
    /// what the field shows, the projection must leave the field alone: a click
    /// on an unresolved placeholder opens the assignment card by focusing the
    /// card's own value field, which blurs the URL, and a rewrite here used to
    /// clear the card the click had just opened.
    #[gpui::test]
    async fn blurring_the_url_leaves_an_unchanged_field_alone(cx: &mut gpui::TestAppContext) {
        use crate::views::text_input::key_bindings as text_input_keys;

        cx.update(|app| app.bind_keys(text_input_keys()));
        let (host, cx) = cx.add_window_view(|_, cx| {
            let editor = cx.new(RequestEditor::new);
            UrlFieldHost { editor }
        });
        let editor = cx.update(|_, app| host.read(app).editor.clone());
        let catalog = assist_catalog();
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_variable_catalog(catalog, cx));
        });

        let url = cx.update(|_, app| editor.read(app).url_input());
        focus_field(&url, cx);
        cx.simulate_input("https://{{host}}/x");
        paint_twice(cx);
        cx.update(|_, app| assert_eq!(url.read(app).content(), "https://{{host}}/x"));

        // The projection runs deferred, after the blur handler returns.
        let timeout = cx.update(|_, app| editor.read(app).timeout_input());
        focus_field(&timeout, cx);
        paint_twice(cx);
        cx.update(|_, app| assert_eq!(url.read(app).content(), "https://{{host}}/x"));

        // Undo still reaches the text typed before the blur. A rewrite would
        // have reset the history, leaving this keystroke with nothing to undo.
        focus_field(&url, cx);
        cx.simulate_keystrokes("secondary-z");
        cx.update(|_, app| assert_eq!(url.read(app).content(), ""));
    }

    #[gpui::test]
    async fn every_row_cell_completes_into_its_own_field(cx: &mut gpui::TestAppContext) {
        use crate::views::text_input::key_bindings as text_input_keys;

        cx.update(|app| app.bind_keys(text_input_keys()));
        let (editor, cx) = editor_view(cx);
        let catalog = assist_catalog();
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_variable_catalog(catalog, cx));
        });

        let exercise = |kind: RowKind, tab: RequestTab, cx: &mut gpui::VisualTestContext| {
            let id = cx.update(|window, app| {
                editor.update(app, |editor, cx| {
                    editor.set_tab(tab, cx);
                    editor.add_row(kind, window, cx)
                })
            });
            let (key, value) = cx.update(|_, app| {
                let row = editor.read(app).row(kind, id).expect("row");
                (row.key.clone(), row.value.clone())
            });

            focus_field(&key, cx);
            cx.simulate_input("{{ho");
            paint_twice(cx);
            cx.update(|window, app| {
                assert!(
                    editor.read(app).variable_overlay(window, app).is_some(),
                    "the key cell offers completion"
                );
            });
            cx.simulate_keystrokes("enter");
            cx.update(|_, app| {
                assert_eq!(key.read(app).content(), "{{host}}");
                assert_eq!(value.read(app).content(), "");
            });

            focus_field(&value, cx);
            cx.simulate_input("{{ho");
            paint_twice(cx);
            cx.update(|window, app| {
                assert!(
                    editor.read(app).variable_overlay(window, app).is_some(),
                    "the value cell offers completion"
                );
            });
            cx.simulate_keystrokes("enter");
            cx.update(|_, app| {
                assert_eq!(value.read(app).content(), "{{host}}");
                assert_eq!(key.read(app).content(), "{{host}}");
            });
        };

        exercise(RowKind::Header, RequestTab::Headers, cx);
        let headers = cx.update(|_, app| editor.read(app).spec().headers.clone());
        assert_eq!(headers[0].key, "{{host}}");
        assert_eq!(headers[0].value, "{{host}}");

        exercise(RowKind::Query, RequestTab::Params, cx);
        let query = cx.update(|_, app| editor.read(app).spec().query.clone());
        assert_eq!(query[0].key, "{{host}}");
        assert_eq!(query[0].value, "{{host}}");

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.set_body_mode(BodyMode::Form, window, cx);
                editor.set_tab(RequestTab::Body, cx);
            });
        });
        exercise(RowKind::Form, RequestTab::Body, cx);
        let form = cx.update(|_, app| match &editor.read(app).spec().body {
            RequestBody::Form(rows) => rows.clone(),
            other => panic!("expected form rows, got {other:?}"),
        });
        assert_eq!(form[0].key, "{{host}}");
        assert_eq!(form[0].value, "{{host}}");
    }

    #[gpui::test]
    async fn the_script_preview_starts_closed_and_opens_in_curl(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);

        assert_eq!(
            cx.update(|_, app| editor.read(app).script_preview_format()),
            None,
            "a new tab has no preview"
        );
        assert_eq!(
            cx.update(|_, app| editor.read(app).script_text().to_owned()),
            ""
        );

        cx.update(|_, app| editor.update(app, |editor, cx| editor.toggle_script_preview(cx)));
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(
                editor.script_preview_format(),
                Some(ScriptFormat::Curl),
                "the first open shows cURL"
            );
            assert_eq!(editor.script_view().read(app).format(), ScriptFormat::Curl);
        });
    }

    #[gpui::test]
    async fn toggling_the_script_control_a_second_time_closes_and_clears(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_script_preview(cx);
                editor.set_script_preview(
                    "curl -X GET 'https://example.com'".to_owned(),
                    Some("Missing variable: missing.".to_owned()),
                    JarCookieNote::None,
                    cx,
                );
            });
        });
        cx.update(|_, app| {
            assert_eq!(
                editor.read(app).script_text(),
                "curl -X GET 'https://example.com'"
            );
        });

        cx.update(|_, app| editor.update(app, |editor, cx| editor.toggle_script_preview(cx)));
        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.script_preview_format(), None);
            assert_eq!(editor.script_text(), "", "closing drops the text");
            assert_eq!(editor.script_notice(), None);
            assert_eq!(editor.script_view().read(app).text(), "");
        });
    }

    #[gpui::test]
    async fn script_preview_values_survive_a_repaint(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_script_preview(cx);
                editor.set_script_preview(
                    "curl -X POST 'https://example.com'".to_owned(),
                    Some("Missing variable: term.".to_owned()),
                    JarCookieNote::Attached(2),
                    cx,
                );
            });
        });

        paint_twice(cx);

        cx.update(|_, app| {
            let editor = editor.read(app);
            assert_eq!(editor.script_preview_format(), Some(ScriptFormat::Curl));
            assert_eq!(editor.script_text(), "curl -X POST 'https://example.com'");
            assert_eq!(editor.script_notice(), Some("Missing variable: term."));
            assert_eq!(
                editor.script_jar_note(),
                JarCookieNote::Attached(2),
                "the jar's contribution survives a repaint with the text"
            );
        });
    }

    #[gpui::test]
    async fn switching_the_script_format_keeps_the_preview_open(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        cx.update(|_, app| editor.update(app, |editor, cx| editor.toggle_script_preview(cx)));

        for format in [ScriptFormat::Wget, ScriptFormat::Http, ScriptFormat::Curl] {
            cx.update(|_, app| {
                editor.update(app, |editor, cx| editor.set_script_format(format, cx))
            });
            cx.update(|_, app| {
                let editor = editor.read(app);
                assert_eq!(editor.script_preview_format(), Some(format));
                assert_eq!(editor.script_view().read(app).format(), format);
            });
        }
    }

    #[gpui::test]
    async fn the_table_menu_and_the_method_menu_replace_each_other(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = editor_view(cx);
        let target = TableMenuTarget::Blank {
            kind: RowKind::Query,
        };
        let position = point(px(10.), px(20.));

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_method_menu(cx);
                assert!(editor.method_menu_open());
                editor.open_table_menu(target, position, window, cx);
                assert!(editor.table_menu_open());
                assert!(
                    !editor.method_menu_open(),
                    "the table menu closes the method dropdown"
                );
                assert_eq!(
                    editor.table_menu_state(),
                    Some(TableMenuState { position, target })
                );
            });
        });

        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.toggle_method_menu(cx);
                assert!(editor.method_menu_open());
                assert!(
                    !editor.table_menu_open(),
                    "the method dropdown closes the table menu"
                );
            });
        });
    }

    #[gpui::test]
    async fn switching_tabs_or_loading_a_request_closes_the_table_menu(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx) = editor_view(cx);
        let target = TableMenuTarget::Blank {
            kind: RowKind::Query,
        };

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.open_table_menu(target, point(px(10.), px(10.)), window, cx)
            });
        });
        cx.update(|_, app| {
            editor.update(app, |editor, cx| editor.set_tab(RequestTab::Headers, cx))
        });
        assert!(
            cx.update(|_, app| !editor.read(app).table_menu_open()),
            "switching tabs closes the menu"
        );

        cx.update(|window, app| {
            editor.update(app, |editor, cx| {
                editor.open_table_menu(target, point(px(10.), px(10.)), window, cx)
            });
        });
        cx.update(|_, app| {
            editor.update(app, |editor, cx| {
                editor.load(&RequestSpec::new("Other"), cx)
            })
        });
        assert!(
            cx.update(|_, app| !editor.read(app).table_menu_open()),
            "loading another request closes the menu"
        );
    }
}
