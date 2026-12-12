//! Completed-response viewer: metadata, header table, formatted/tree/table/raw
//! body views, search, and clipboard actions.
//!
//! The JSON model is a bounded projection of the 5 MiB body preview. Small
//! previews are parsed when the response arrives so they can open formatted;
//! larger previews are parsed on a background thread when the user asks for a
//! parsed view, while Raw stays available.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, DragMoveEvent, Entity,
    FocusHandle, InteractiveElement, IntoElement, KeyBinding, ListHorizontalSizingBehavior,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    Render, Rgba, ScrollHandle, ScrollStrategy, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, Styled, Task, UniformListScrollHandle, WeakEntity, Window, actions,
    div, point, px, uniform_list,
};
use posthaste_core::binary::{
    BinaryMeta, SNIFF_LIMIT as BINARY_SNIFF_LIMIT, attachment_name, classify, declared_binary,
    header_disposition,
};
use posthaste_core::cookies::CookieJar;
use posthaste_core::model::{HttpMethod, ResponseCookie, ResponseRecord};
#[cfg(test)]
use posthaste_core::variables::VariableScope;
use serde_json::Value;

use super::code_lines::{
    CodeInteraction, CodeLines, CodeRightPress, CodeSearch, MatchInstance, MatchInstances,
    cells_for_width, code_view, offset_for_point, scan_matches,
};
use super::context_menu::{self, ContextMenuEntry, ContextMenuItem};
use super::cookie_selection::CookieSelection;
use super::event_stream::{
    FRAMES_TEXT_LIMIT, FrameStream, Frames, FramesProduct, MAX_FRAMES, build_frames,
    is_event_stream, sniff_event_stream,
};
use super::response_pane::{BodyPreview, preview_body};
use super::scrollbar::{
    ScrollSource, ScrollbarAxis, ScrollbarSpec, Scrollbars, scroll_frame, scrollbar,
    scrollbar_thumb,
};
use super::text_input::TextInput;
use super::text_selection::{Drag, Granularity};
use super::text_width::{display_width, truncate_to_cells};
use super::ui::{EmptyStateScale, empty_state};
use super::variable_capture::{
    CaptureCard, CaptureCatalog, CaptureController, CaptureHost, CaptureSource,
    SaveVariableHandler, SavedCapture, SavedSource, collapse_capture_value, header_capture_control,
};
#[cfg(test)]
use super::variable_capture::{CaptureScope, CaptureSuggestion, CaptureTargetKey};
use crate::history::format_timestamp_ms;
use crate::i18n::{self, Key, MessageKey, counted};
use crate::metrics::{
    TypeRole, TypeStyle as _, editor_font_size, layout, radius, resolve_type_role, space, type_role,
};
use crate::theme;

/// How long a copy control shows `Copied` before returning to its label.
pub(crate) const COPY_FEEDBACK: Duration = Duration::from_millis(1_200);

/// Hard cap on nodes kept in a JSON tree. The preview can be 5 MiB, so the
/// model is bounded to keep both memory and rendered rows predictable.
pub const NODE_BUDGET: usize = 2_000;

/// Longest scalar preview kept per row, in display cells: a Han or emoji
/// cluster fills two, so wide text truncates after fewer characters.
const SCALAR_PREVIEW_LIMIT: usize = 200;

/// A JSON preview at or below this size opens formatted instead of raw.
const FORMAT_DEFAULT_LIMIT: usize = 64 * 1024;

/// Formatted text is capped at the same size as the body preview.
const FORMATTED_LIMIT: usize = 5 * 1024 * 1024;

/// Most rows and columns the table view presents.
const TABLE_ROW_LIMIT: usize = 500;
const TABLE_COLUMN_LIMIT: usize = 30;

/// Longest compact JSON shown in one table cell, in characters.
const TABLE_CELL_LIMIT: usize = 200;

/// Width of one table column, in pixels.
const TABLE_CELL_WIDTH: f32 = 180.;

/// Most matching display rows a body search reports.
const BODY_MATCH_LIMIT: usize = 10_000;

/// Most streaming bytes kept for presentation. The full body still arrives
/// with the completed record; this only bounds what a stream can hold.
pub const STREAMING_LIMIT: usize = 512 * 1024;

/// Most retained binary bytes the explicit View as text action decodes. The
/// fallback is for inspecting a small mislabeled body, not for reading a
/// download, so it stays far below the retained-body cap.
pub const BINARY_TEXT_FALLBACK_LIMIT: usize = 1024 * 1024;

actions!(posthaste_response_body, [CopySelection, SelectAllBody]);

/// Copies the selected body text while the body has focus.
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("secondary-c", CopySelection, Some("ResponseBody")),
        KeyBinding::new("secondary-a", SelectAllBody, Some("ResponseBody")),
    ]
}

/// Most decoded bytes held back while waiting for the first non-empty line to
/// decide whether a stream is an event stream. The line itself is small; the
/// cap only keeps a body with no line breaks from buffering the whole stream.
const SNIFF_LIMIT: usize = 64 * 1024;

/// A body list that owns scroll state. The view mode decides most cases; a
/// stream is its own target because its list exists only while the response is
/// arriving. The Tree has a list but no selectable text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollTarget {
    Pretty,
    Table,
    Raw,
    Frames,
    Streaming,
    StreamingFrames,
    /// The lossy text fallback of a binary body, shown only while View as text
    /// is active.
    BinaryText,
    /// The JSON tree's virtualized rows. Its rows ellipsize, so it only ever
    /// has vertical overflow.
    Tree,
}

/// The selected text of one body view. Ranges index that view's [`CodeLines`],
/// so a selection is meaningless in another view.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BodySelection {
    target: ScrollTarget,
    range: std::ops::Range<usize>,
}

/// The active selection drag. The gesture's granularity and anchor range live
/// in the shared drag; every move selects from the anchor to the pointer's
/// byte at that granularity.
#[derive(Debug, Clone)]
struct SelectionDrag {
    target: ScrollTarget,
    drag: Drag,
}

/// Measured horizontal overflow of the active body list. Only populated after
/// a frame has laid the list out, so the scrollbar appears on the following
/// frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct HScrollMetrics {
    target: ScrollTarget,
    viewport: Pixels,
    max: Pixels,
}

/// The active horizontal drag, used to turn pointer movement into an offset.
/// It records where the drag began instead of following the pointer move by
/// move, so every move maps from the same origin and the thumb keeps pace with
/// the pointer. The thumb's mouse-down clears it, so no earlier drag can leak
/// into this one.
#[derive(Debug, Clone, Copy)]
struct HScrollDragState {
    target: ScrollTarget,
    start_x: Pixels,
    start_offset: Pixels,
}

/// Measured vertical overflow of the active body list. Only populated after a
/// frame has laid the list out, so the scrollbar appears on the following
/// frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct VScrollMetrics {
    target: ScrollTarget,
    viewport: Pixels,
    max: Pixels,
}

/// The active vertical drag, the counterpart of [`HScrollDragState`]. Every
/// move maps from the drag's origin so the thumb keeps pace with the pointer.
#[derive(Debug, Clone, Copy)]
struct VScrollDragState {
    target: ScrollTarget,
    start_y: Pixels,
    start_offset: Pixels,
}

/// Columns a wrapped row may hold at `width`: the measured list width minus
/// the line-number gutter, converted to cells.
fn wrap_columns(window: &mut Window, width: Pixels, lines: &CodeLines) -> usize {
    let gutter = lines.gutter_width(window);
    cells_for_width(
        window,
        px(f32::from(width) - f32::from(gutter)),
        type_role::CODE,
    )
}

/// Scrolls `scroll` toward a pointer outside its bounds and reports whether
/// the offset moved. The distance past the edge is applied directly, capped at
/// the viewport, so a far pointer reaches its row in one move without the body
/// jumping more than a screen.
pub(crate) fn scroll_drag_into_view(
    scroll: &UniformListScrollHandle,
    position: Point<Pixels>,
) -> bool {
    let (bounds, offset, max) = {
        let state = scroll.0.borrow();
        let base = &state.base_handle;
        (base.bounds(), base.offset(), base.max_offset())
    };
    if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
        return false;
    }
    let dx = if position.x < bounds.left() {
        (position.x - bounds.left()).max(-bounds.size.width)
    } else if position.x > bounds.right() {
        (position.x - bounds.right()).min(bounds.size.width)
    } else {
        px(0.)
    };
    let dy = if position.y < bounds.top() {
        (position.y - bounds.top()).max(-bounds.size.height)
    } else if position.y > bounds.bottom() {
        (position.y - bounds.bottom()).min(bounds.size.height)
    } else {
        px(0.)
    };
    if dx == px(0.) && dy == px(0.) {
        return false;
    }
    let next = point(
        (offset.x - dx).clamp(-max.width, px(0.)),
        (offset.y - dy).clamp(-max.height, px(0.)),
    );
    if next == offset {
        return false;
    }
    scroll.0.borrow().base_handle.set_offset(next);
    true
}

/// Drag payload for the scrollbar thumb. The preview is a zero-size view; the
/// thumb itself stays in place while the list scrolls.
#[derive(Clone)]
struct HScrollDrag {
    target: ScrollTarget,
}

impl Render for HScrollDrag {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

/// Drag payload for the vertical scrollbar thumb, mirroring [`HScrollDrag`].
#[derive(Clone)]
struct VScrollDrag {
    target: ScrollTarget,
}

impl Render for VScrollDrag {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonKind {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonNode {
    pub id: usize,
    /// Member name or `[index]`; empty for the root.
    pub label: SharedString,
    /// JSONPath from the document root.
    pub path: SharedString,
    pub kind: JsonKind,
    /// Scalar text, or a summary such as `{3 keys}` for a container.
    pub preview: SharedString,
    /// Full scalar text: strings unquoted, literals as written. Containers
    /// carry no value because copying a whole subtree is not supported.
    pub value: Option<SharedString>,
    pub children: Vec<JsonNode>,
}

impl JsonNode {
    fn is_container(&self) -> bool {
        matches!(self.kind, JsonKind::Object | JsonKind::Array) && !self.children.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub root: JsonNode,
    pub limited: bool,
}

impl Tree {
    /// The root starts expanded; every nested container starts collapsed.
    pub fn default_expanded(&self) -> BTreeSet<usize> {
        let mut expanded = BTreeSet::new();
        if self.root.is_container() {
            expanded.insert(self.root.id);
        }
        expanded
    }

    /// Flattens the rows currently visible for `expanded`, in display order.
    #[cfg(test)]
    pub fn visible_rows(&self, expanded: &BTreeSet<usize>) -> Vec<VisibleRow> {
        let mut flattens = 0;
        self.visible_rows_counted(expanded, &mut flattens)
    }

    /// [`Self::visible_rows`], also counting how many row structures were
    /// built so tests can verify the view's row cache.
    fn visible_rows_counted(
        &self,
        expanded: &BTreeSet<usize>,
        flattens: &mut usize,
    ) -> Vec<VisibleRow> {
        let mut rows = Vec::new();
        push_visible(&self.root, 0, expanded, &mut rows, flattens);
        rows
    }

    /// Rows matching `query`, plus the ancestors needed to reach them. A match
    /// ignores case and is tested against labels, array indexes, and scalar
    /// text. Matching containers keep all of their descendants visible.
    ///
    /// The expansion set is not consulted while a query is active; ancestors
    /// are expanded for the duration of the search. An empty query falls back
    /// to the stored expansion state.
    #[cfg(test)]
    pub fn filtered_rows(&self, query: &str, expanded: &BTreeSet<usize>) -> Vec<VisibleRow> {
        let mut flattens = 0;
        self.filtered_rows_counted(query, expanded, &mut flattens)
    }

    fn filtered_rows_counted(
        &self,
        query: &str,
        expanded: &BTreeSet<usize>,
        flattens: &mut usize,
    ) -> Vec<VisibleRow> {
        if query.is_empty() {
            return self.visible_rows_counted(expanded, flattens);
        }
        let needle = query.to_lowercase();
        let mut rows = Vec::new();
        push_filtered(&self.root, 0, &needle, &mut rows, flattens);
        rows
    }

    /// Every container id in the bounded tree, for Expand all.
    pub fn container_ids(&self) -> Vec<usize> {
        let mut ids = Vec::new();
        collect_containers(&self.root, &mut ids);
        ids
    }

    #[cfg(test)]
    pub fn node_count(&self) -> usize {
        count_nodes(&self.root)
    }
}

#[cfg(test)]
fn count_nodes(node: &JsonNode) -> usize {
    1 + node.children.iter().map(count_nodes).sum::<usize>()
}

/// One displayed tree row. Its text fields are shared handles, so flattening a
/// node clones a handle instead of copying its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRow {
    pub id: usize,
    pub depth: usize,
    pub label: SharedString,
    pub path: SharedString,
    pub kind: JsonKind,
    pub preview: SharedString,
    pub value: Option<SharedString>,
    pub expandable: bool,
    pub expanded: bool,
}

fn row_for(node: &JsonNode, depth: usize, expanded: bool) -> VisibleRow {
    VisibleRow {
        id: node.id,
        depth,
        label: node.label.clone(),
        path: node.path.clone(),
        kind: node.kind,
        preview: node.preview.clone(),
        value: node.value.clone(),
        expandable: node.is_container(),
        expanded: expanded && node.is_container(),
    }
}

/// Builds one tree row and counts the flatten, so tests can assert that a
/// repaint reuses the cached row list.
fn row_for_counted(
    node: &JsonNode,
    depth: usize,
    expanded: bool,
    flattens: &mut usize,
) -> VisibleRow {
    *flattens += 1;
    row_for(node, depth, expanded)
}

fn push_visible(
    node: &JsonNode,
    depth: usize,
    expanded: &BTreeSet<usize>,
    rows: &mut Vec<VisibleRow>,
    flattens: &mut usize,
) {
    let is_expanded = node.is_container() && expanded.contains(&node.id);
    rows.push(row_for_counted(node, depth, is_expanded, flattens));
    if is_expanded {
        for child in &node.children {
            push_visible(child, depth + 1, expanded, rows, flattens);
        }
    }
}

fn push_filtered(
    node: &JsonNode,
    depth: usize,
    needle: &str,
    rows: &mut Vec<VisibleRow>,
    flattens: &mut usize,
) -> bool {
    if node_matches(node, needle) {
        push_subtree(node, depth, rows, flattens);
        return true;
    }
    let mut descendants = Vec::new();
    for child in &node.children {
        push_filtered(child, depth + 1, needle, &mut descendants, flattens);
    }
    if descendants.is_empty() {
        return false;
    }
    rows.push(row_for_counted(node, depth, true, flattens));
    rows.extend(descendants);
    true
}

fn push_subtree(node: &JsonNode, depth: usize, rows: &mut Vec<VisibleRow>, flattens: &mut usize) {
    rows.push(row_for_counted(node, depth, true, flattens));
    for child in &node.children {
        push_subtree(child, depth + 1, rows, flattens);
    }
}

fn node_matches(node: &JsonNode, needle: &str) -> bool {
    if !node.label.is_empty() && node.label.to_lowercase().contains(needle) {
        return true;
    }
    node.value
        .as_ref()
        .is_some_and(|value| value.to_lowercase().contains(needle))
}

fn collect_containers(node: &JsonNode, ids: &mut Vec<usize>) {
    if node.is_container() {
        ids.push(node.id);
    }
    for child in &node.children {
        collect_containers(child, ids);
    }
}

/// Builds the tree from the body preview, or returns `None` when the preview is
/// not a JSON object or array (scalars and non-JSON stay text).
#[cfg(test)]
pub fn build_tree(text: &str) -> Option<Tree> {
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    if !matches!(value, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    Some(tree_from_value(value))
}

fn tree_from_value(value: Value) -> Tree {
    let mut budget = Budget {
        used: 0,
        limited: false,
    };
    let root = build_node(String::new(), "$".to_owned(), value, &mut budget)
        .expect("the root is built before the node budget is exhausted");
    Tree {
        root,
        limited: budget.limited,
    }
}

struct Budget {
    used: usize,
    limited: bool,
}

fn build_node(label: String, path: String, value: Value, budget: &mut Budget) -> Option<JsonNode> {
    if budget.used >= NODE_BUDGET {
        budget.limited = true;
        return None;
    }
    let id = budget.used;
    budget.used += 1;

    let (kind, preview, value, children) = match value {
        Value::Object(members) => {
            let count = members.len();
            let children = members
                .into_iter()
                .filter_map(|(key, child)| {
                    let child_path = member_path(&path, &key);
                    build_node(key, child_path, child, budget)
                })
                .collect();
            (
                JsonKind::Object,
                SharedString::from(format!("{{{}}}", counted::keys(count))),
                None,
                children,
            )
        }
        Value::Array(items) => {
            let count = items.len();
            let children = items
                .into_iter()
                .enumerate()
                .filter_map(|(index, child)| {
                    build_node(
                        format!("[{index}]"),
                        format!("{path}[{index}]"),
                        child,
                        budget,
                    )
                })
                .collect();
            (
                JsonKind::Array,
                SharedString::from(format!("{{{}}}", counted::items(count))),
                None,
                children,
            )
        }
        Value::String(text) => {
            let preview = SharedString::from(scalar_preview(Value::String(text.clone())));
            (
                JsonKind::String,
                preview,
                Some(SharedString::from(text)),
                Vec::new(),
            )
        }
        Value::Number(number) => {
            let text = SharedString::from(number.to_string());
            (JsonKind::Number, text.clone(), Some(text), Vec::new())
        }
        Value::Bool(flag) => {
            let text = SharedString::from(flag.to_string());
            (JsonKind::Bool, text.clone(), Some(text), Vec::new())
        }
        Value::Null => {
            let text = SharedString::from("null");
            (JsonKind::Null, text.clone(), Some(text), Vec::new())
        }
    };

    Some(JsonNode {
        id,
        label: SharedString::from(label),
        path: SharedString::from(path),
        kind,
        preview,
        value,
        children,
    })
}

/// Appends a member to a JSONPath: `.name` for a plain identifier and
/// `["name"]` for anything else.
fn member_path(parent: &str, key: &str) -> String {
    if is_identifier(key) {
        format!("{parent}.{key}")
    } else {
        match serde_json::to_string(key) {
            Ok(quoted) => format!("{parent}[{quoted}]"),
            Err(_) => format!("{parent}[\"{key}\"]"),
        }
    }
}

fn is_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn scalar_preview(value: Value) -> String {
    let rendered = serde_json::to_string(&value).unwrap_or_default();
    truncate_cells(&rendered, SCALAR_PREVIEW_LIMIT)
}

/// Formats a byte count in the largest binary unit that keeps it short. The
/// exact byte count is available through [`format_bytes_exact`] for a tooltip.
pub fn format_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;
    const GIB: usize = 1024 * MIB;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    }
}

/// The exact byte count, shown when the formatted size is hovered.
pub fn format_bytes_exact(bytes: usize) -> String {
    format!("{bytes} B")
}

/// What the body area shows for a JSON object or array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Pretty,
    Tree,
    Table,
    Raw,
    /// One line (or block) per event-stream frame.
    Frames,
}

impl ViewMode {
    pub(crate) fn label(self) -> Key {
        match self {
            Self::Pretty => Key::ViewPretty,
            Self::Tree => Key::ViewTree,
            Self::Table => Key::ViewTable,
            Self::Raw => Key::ViewRaw,
            Self::Frames => Key::ViewFrames,
        }
    }

    fn selector(self) -> &'static str {
        match self {
            Self::Pretty => "response-view-pretty",
            Self::Tree => "response-view-tree",
            Self::Table => "response-view-table",
            Self::Raw => "response-view-raw",
            Self::Frames => "response-view-frames",
        }
    }
}

/// The tab selected under the response meta row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseSection {
    Body,
    Headers,
    Cookies,
}

/// Which copy control shows the `Copied` confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyTarget {
    Body,
    Base64,
    /// The path of a just-saved binary body.
    SavePath,
    Header(usize),
    TreeValue(usize),
    TreePath(usize),
}

/// Everything presented about one completed response, built once when the run
/// finishes and shared by `Arc` with the execution state and the viewer. The
/// body is already refcounted; sharing this value removes the second copy of
/// the headers, cookies, and preview each used to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponsePresentation {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub cookies: Vec<ResponseCookie>,
    pub body: Bytes,
    pub duration: Duration,
    pub truncated: bool,
    pub preview: BodyPreview,
}

impl ResponsePresentation {
    /// Builds the shared value from the record the transport produced. The
    /// preview is derived here, once, instead of in each consumer.
    pub fn from_record(response: ResponseRecord) -> Self {
        let preview = preview_body(&response);
        Self {
            status: response.status,
            headers: response.headers,
            cookies: response.cookies,
            body: response.body,
            duration: response.duration,
            truncated: response.truncated,
            preview,
        }
    }
}

/// What the response pane shows while a body is still arriving. The bytes
/// themselves stay in the viewer, which is the only thing that paints them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingMeta {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Body bytes received so far, including any beyond the preview cap.
    pub received: usize,
    /// Whether more than [`STREAMING_LIMIT`] bytes arrived.
    pub limited: bool,
    /// Binary metadata once the stream is known to be binary.
    pub binary: Option<BinaryMeta>,
}

/// The outcome of the last Save body… action, shown under the binary card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SaveFeedback {
    Saved { path: PathBuf, partial: bool },
    Failed { path: PathBuf, error: String },
    Missing { path: PathBuf },
}

/// What a save action writes: the bytes the viewer retains, the name to suggest
/// for them, and whether they are only a truncated prefix.
struct SaveTarget {
    file_name: String,
    bytes: Bytes,
    partial: bool,
}

/// Whether a live body has been identified as an event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamDetection {
    /// The headers did not identify it and the first non-empty line has not
    /// arrived yet.
    Undecided,
    Frames,
    Other,
}

/// The in-flight response being streamed: status, headers, and a capped copy
/// of the body received so far. Nothing here is parsed; views and search wait
/// for the completed record.
struct Streaming {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    received: usize,
    limited: bool,
    /// Bytes of `body` already decoded into `lines`. Decoding each chunk once
    /// keeps a long stream linear in the bytes received.
    decoded: usize,
    /// Display rows for `body`, extended as bytes arrive.
    lines: Rc<CodeLines>,
    /// Frames built from the same decoded text once the body is detected as
    /// an event stream. `None` until detection succeeds.
    frames: Option<FrameStream>,
    detection: StreamDetection,
    /// Binary metadata once the body is known to be binary. Its bytes are
    /// counted but never decoded or displayed.
    binary: Option<BinaryMeta>,
    /// Whether the text-vs-binary question is answered. A binary
    /// `Content-Type` settles it at once; a textual one settles it as text.
    binary_settled: bool,
    /// Decoded prefix held back until the first non-empty line decides
    /// whether the body is an event stream.
    sniff: String,
    /// Whether the body strip shows Frames or Raw. Only Frames and Raw are
    /// meaningful here.
    view: ViewMode,
    dirty: bool,
    scroll: UniformListScrollHandle,
    frames_scroll: UniformListScrollHandle,
    /// Whether the newest bytes stay in view. A live response is read at its
    /// tail, so each render keeps the last row visible until the reader scrolls
    /// up to earlier output; returning to the last row resumes following.
    follow: bool,
    frames_follow: bool,
}

/// Decodes the part of a streaming body that is complete enough to show.
///
/// Returns the text and how many bytes it came from. A multi-byte character
/// split across two chunks is held back until the rest of it arrives; a byte
/// that can never complete a character becomes one replacement character.
fn decode_available(bytes: &[u8]) -> (Cow<'_, str>, usize) {
    match std::str::from_utf8(bytes) {
        Ok(text) => (Cow::Borrowed(text), bytes.len()),
        Err(error) => {
            let valid = error.valid_up_to();
            let prefix = String::from_utf8_lossy(&bytes[..valid]);
            match error.error_len() {
                // An incomplete sequence: the next chunk may finish it.
                None => (prefix, valid),
                // A sequence that is already invalid: show one bad character.
                Some(len) => {
                    let mut text = prefix.into_owned();
                    text.push(char::REPLACEMENT_CHARACTER);
                    (Cow::Owned(text), valid + len)
                }
            }
        }
    }
}

impl Streaming {
    /// Keeps the last received row in view while the stream is being followed.
    ///
    /// The list's measured offset describes the previous frame, before this
    /// frame's rows exist, so an offset above that bottom is a reader who
    /// scrolled away rather than new bytes arriving. Following pauses there and
    /// resumes once the reader is back at the last row.
    fn sync_follow(&mut self) {
        let rows = self.lines.row_count();
        if rows == 0 {
            return;
        }
        let (offset, max) = {
            let state = self.scroll.0.borrow();
            (
                state.base_handle.offset().y,
                state.base_handle.max_offset().height,
            )
        };
        // The list scrolls negative; at its bottom the offset is minus the
        // maximum, so `offset + max` is the distance from the bottom. One pixel
        // of slack absorbs fractional row heights.
        let at_tail = offset + max <= px(1.);
        if !at_tail {
            self.follow = false;
            return;
        }
        self.follow = true;
        // Non-strict: a row that is already fully visible does not move the
        // list, so a frame that adds no height leaves the reader in place.
        self.scroll.scroll_to_item(rows - 1, ScrollStrategy::Bottom);
    }

    /// The same following rules for the frames list, which has its own rows
    /// and scroll handle.
    fn sync_follow_frames(&mut self) {
        let Some(frames) = &self.frames else {
            return;
        };
        let rows = frames.lines().row_count();
        if rows == 0 {
            return;
        }
        let (offset, max) = {
            let state = self.frames_scroll.0.borrow();
            (
                state.base_handle.offset().y,
                state.base_handle.max_offset().height,
            )
        };
        let at_tail = offset + max <= px(1.);
        if !at_tail {
            self.frames_follow = false;
            return;
        }
        self.frames_follow = true;
        self.frames_scroll
            .scroll_to_item(rows - 1, ScrollStrategy::Bottom);
    }
}

/// Everything one parse of the preview produces. The parsed `Value` is not
/// kept; these bounded projections replace it.
struct ParsedBody {
    tree: Tree,
    pretty: Rc<CodeLines>,
    formatted_limited: bool,
    table: Option<Rc<TableModel>>,
}

/// What a background parse returns. It is `Send`: the display rows carry their
/// text as a shared string and the model owns no UI handles.
struct ParseProduct {
    tree: Tree,
    pretty: CodeLines,
    formatted_limited: bool,
    table: Option<TableModel>,
}

enum ParseOutcome {
    // Boxed so the error variant does not carry the product's padding.
    Ready(Box<ParseProduct>),
    Failed,
}

enum ParsedState {
    Unparsed,
    /// A parsed view was requested and the preview is being parsed off-thread.
    Parsing,
    Failed,
    Ready(Box<ParsedBody>),
}

enum FramesState {
    Unbuilt,
    /// The preview is being split off-thread.
    Preparing,
    Ready(Box<Frames>),
}

/// One row per array element, one column per distinct member name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableModel {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total_rows: usize,
    pub total_columns: usize,
}

impl TableModel {
    fn rows_limited(&self) -> bool {
        self.total_rows > self.rows.len()
    }

    fn columns_limited(&self) -> bool {
        self.total_columns > self.columns.len()
    }
}

/// Wrapped rows built from one source view. The source address and font size
/// identify the rows the cache was built from; `columns` records the measured
/// budget so a resize splits them again.
struct WrappedView {
    source: usize,
    source_epoch: SourceEpoch,
    font_size: u32,
    columns: usize,
    lines: Rc<CodeLines>,
}

/// Identifies one version of a source's text. A wrap cache built from an older
/// version is stale even when the source allocation address is unchanged, as
/// happens when a streaming append reuses the same `Vec`.
type SourceEpoch = u64;

/// Tells the app that the user changed the response section or chose a body
/// view, so it can remember the position. Automatic defaults stay silent.
type PositionChangeHandler = Box<dyn Fn(ResponseSection, Option<ViewMode>, &mut App) + 'static>;

/// What a wrapped cache holds rows for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapKind {
    Raw,
    Pretty,
    BinaryText,
}

/// The exact reflow a view wants: source identity, column budget, and font.
/// A background job installs only when its key still matches the latest one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WrapKey {
    kind: WrapKind,
    source: usize,
    source_epoch: SourceEpoch,
    columns: usize,
    font_size: u32,
}

/// Flattened tree rows. The visible and filtered row lists are cached
/// separately, keyed by tree generation, expansion epoch, and search text, so
/// clearing a search returns to the still-valid visible rows.
#[derive(Default)]
struct TreeRowsCache {
    generation: u64,
    epoch: u64,
    visible: Option<Rc<Vec<VisibleRow>>>,
    filtered: Option<(String, Rc<Vec<VisibleRow>>)>,
}

/// Builds the per-row display data for a header list. The strings are shared,
/// so a repaint clones handles rather than formatting selectors again.
fn build_header_rows(headers: &[(String, String)]) -> Vec<HeaderRowPaint> {
    headers
        .iter()
        .enumerate()
        .map(|(index, (name, value))| HeaderRowPaint {
            row_selector: format!("response-header-row-{index}"),
            name_selector: format!("response-header-name-{index}"),
            value_selector: format!("response-header-value-{index}"),
            copy_selector: format!("response-header-copy-{index}"),
            name: SharedString::from(name.clone()),
            value: SharedString::from(value.clone()),
            full: SharedString::from(format!("{name}: {value}")),
        })
        .collect()
}

/// One header row's cached display data: selectors, the cells as they are
/// painted, and the full text a copy control carries.
struct HeaderRowPaint {
    row_selector: String,
    name_selector: String,
    value_selector: String,
    copy_selector: String,
    name: SharedString,
    value: SharedString,
    full: SharedString,
}

/// Header rows built once per response, for a repaint to reuse.
struct HeaderRowsCache {
    generation: u64,
    rows: Rc<Vec<HeaderRowPaint>>,
}

/// Entity that presents one completed response. A new response replaces the
/// metadata, parse result, and view state.
pub struct ResponseViewer {
    /// The session jar the response's cookies were stored in. The Cookies
    /// section asks it at paint time whether each row is still stored, so the
    /// table follows a cookie removed or cleared through the jar's dialog.
    cookies: Arc<CookieJar>,
    /// The Cookies table's selected cells, if any. Ctrl+C copies them as
    /// tab-separated rows, the way the jar's dialog does.
    cookies_selection: Option<CookieSelection>,
    /// True between a press and release on a cookie cell, so a drag extends
    /// the selection instead of starting over on every cell it crosses.
    cookies_selecting: bool,
    /// Focused by a press on a cookie cell, so the copy shortcut reaches the
    /// selection.
    cookies_focus: FocusHandle,
    completed: Option<Arc<ResponsePresentation>>,
    /// Bumped whenever the presented response is set, replaced, appended to,
    /// or cleared. Derived display facts key their cache on it.
    response_generation: u64,
    /// The JSON-looking answer for `response_generation`, computed once when the
    /// preview changes so a repaint does not rescan the body.
    json_like: Option<(u64, bool)>,
    /// Derived facts rebuilt for the current response. Debug-only, so a test can
    /// prove a repaint does not scan the preview again.
    #[cfg(debug_assertions)]
    derivations_built: usize,
    /// The response still arriving. Mutually exclusive with `completed`: a new
    /// stream replaces the previous response, and completion replaces the
    /// stream.
    streaming: Option<Streaming>,
    /// The last Save body… outcome, shown under the binary card until another
    /// response replaces it.
    save_feedback: Option<SaveFeedback>,
    /// The directory of the last successful Save body… dialog, reused by the
    /// next one. Save to Downloads does not change it.
    last_save_dir: Option<PathBuf>,
    /// Whether the reader asked to inspect a binary body as text. The response
    /// stays classified as binary; this only changes the Body section.
    binary_as_text: bool,
    /// Display rows of the lossy fallback, capped at
    /// [`BINARY_TEXT_FALLBACK_LIMIT`] and built when the action activates.
    binary_text_lines: Rc<CodeLines>,
    wrapped_binary_text: Option<WrappedView>,
    binary_text_scroll: UniformListScrollHandle,
    /// Test seam: the directory Save to Downloads writes to instead of the
    /// machine's downloads directory.
    #[cfg(test)]
    save_directory: Option<PathBuf>,
    parsed: ParsedState,
    expanded: BTreeSet<usize>,
    mode: ViewMode,
    section: ResponseSection,
    /// A remembered view to apply to the first response presented after the
    /// position is installed. Taken once by `show`.
    pending_view: Option<ViewMode>,
    /// Called when the user changes the section or chooses a body view.
    on_position_change: Option<PositionChangeHandler>,
    /// Method of the request that produced the presented response. Tabs use
    /// its hue so the response keeps the request's color family.
    method: HttpMethod,
    copied: Option<CopyTarget>,
    copy_generation: u64,
    /// Tree search field. Its text lives here so rows can filter on render.
    tree_search: Entity<TextInput>,
    search: String,
    /// Flattened tree rows shared by every repaint until the tree, the
    /// expansion state, or the search changes.
    tree_rows: RefCell<Option<TreeRowsCache>>,
    tree_generation: u64,
    expansion_epoch: u64,
    #[cfg(debug_assertions)]
    tree_flattens: Cell<usize>,
    /// Search field shared by the Pretty and Raw views.
    body_search: Entity<TextInput>,
    /// Whether the active view's find widget is showing. Ctrl+F summons it as
    /// a floating bar over the body, so it never takes a row of its own.
    find_open: bool,
    body_query: String,
    /// Occurrences of `body_query` in the active code view's source, in
    /// display order.
    body_matches: Arc<Vec<MatchInstance>>,
    body_matches_truncated: bool,
    /// Index into `body_matches`, not a display-row index.
    body_current: Option<usize>,
    /// Identifies the latest query and source; a background scan installs only
    /// when both still match.
    body_query_generation: u64,
    body_generation: u64,
    body_scan_task: Option<Task<()>>,
    #[cfg(debug_assertions)]
    body_scans_started: usize,
    pretty_scroll: UniformListScrollHandle,
    raw_scroll: UniformListScrollHandle,
    table_scroll: UniformListScrollHandle,
    tree_scroll: UniformListScrollHandle,
    /// The Headers table's scroll position, kept so its bar reads and writes
    /// the same region the wheel moves.
    headers_scroll: ScrollHandle,
    /// The Cookies table's scroll position, for the same reason.
    cookies_scroll: ScrollHandle,
    /// Focused by a press in the body, so the copy shortcut reaches the
    /// selection.
    body_focus: FocusHandle,
    /// Selected text in the presented code view, if any.
    selection: Option<BodySelection>,
    /// The byte and view a selection gesture started from, which a Shift-click
    /// extends. It outlives the drag so a later Shift-click still knows its
    /// anchor.
    selection_anchor: Option<(ScrollTarget, usize)>,
    /// The press a drag started from, while the left button is down.
    selection_drag: Option<SelectionDrag>,
    /// Window position of the body's context menu while it is open. The
    /// entries are rebuilt from current state on every frame, so the menu
    /// never acts on stale text.
    body_menu: Option<Point<Pixels>>,
    /// Focused while the body menu is open, so `Escape` closes it and
    /// returns the keyboard to the body.
    body_menu_focus: FocusHandle,
    /// The Save as variable card, while one is open.
    capture: Option<CaptureCard>,
    /// Every capture target and the one a new card starts on, pushed by the
    /// app.
    capture_catalog: CaptureCatalog,
    /// Called when the card saves; the app owns the workspace write.
    on_save_variable: Option<SaveVariableHandler>,
    /// The last saved capture, marked on its source control and in the pill
    /// until [`COPY_FEEDBACK`] passes.
    saved_capture: Option<SavedCapture>,
    /// The control a save came from, kept between the save and the app's
    /// confirmation.
    pending_saved_source: Option<SavedSource>,
    saved_generation: u64,
    /// Measured horizontal overflow of the active body list, refreshed after
    /// layout so the scrollbar reflects the real content width.
    hscroll: Option<HScrollMetrics>,
    hscroll_drag: Option<HScrollDragState>,
    /// Measured vertical overflow of the active body list, refreshed in the
    /// same prepaint pass as the horizontal metrics.
    vscroll: Option<VScrollMetrics>,
    vscroll_drag: Option<VScrollDragState>,
    /// Display rows for the Raw view, rebuilt when a response arrives.
    raw_lines: Rc<CodeLines>,
    /// Whether long body lines wrap to the viewport.
    wrap_long_lines: bool,
    /// Width of the active text list, measured after layout. Wrapping is
    /// recomputed when it changes.
    wrap_width: Option<Pixels>,
    /// Wrapped display rows for the Raw and Pretty views, cached until the
    /// source rows, the measured width, or the editor font size change.
    wrapped_raw: Option<WrappedView>,
    wrapped_pretty: Option<WrappedView>,
    /// The latest reflow target the active view wants, and the one background
    /// job currently building it. At most one job runs; a newer target waits
    /// for its result to be discarded.
    wrap_desired: Option<WrapKey>,
    wrap_in_flight: Option<WrapKey>,
    wrap_task: Option<Task<()>>,
    wrap_generation: u64,
    wrap_source_epoch: SourceEpoch,
    #[cfg(debug_assertions)]
    wrap_jobs_started: usize,
    /// Set when the user asked for a parsed view of a body that does not parse.
    invalid_json: bool,
    /// Set when that parse failed because the preview is a truncated prefix.
    preview_limited: bool,
    /// Set when the user selected the provisional Table view of a large array
    /// whose parsed preview produced no table.
    table_unavailable: bool,
    /// Identifies the current parse request; results from older requests are
    /// discarded. Dropping the task cancels the request.
    parse_generation: u64,
    parse_task: Option<Task<()>>,
    /// Whether the completed preview is an event stream, which offers Frames
    /// instead of the JSON views.
    event_stream: bool,
    frames: FramesState,
    frames_scroll: UniformListScrollHandle,
    /// Frames expanded before the body completed. The live stream's expansion
    /// is applied to the completed frames when they are prepared.
    frames_expanded: HashSet<usize>,
    /// Identifies the current frames preparation; older results are discarded.
    frames_generation: u64,
    frames_task: Option<Task<()>>,
    /// Header rows built once per response generation.
    header_rows: RefCell<Option<HeaderRowsCache>>,
    #[cfg(debug_assertions)]
    header_rows_built: Cell<usize>,
}

impl ResponseViewer {
    #[cfg(test)]
    pub fn new(cookies: Arc<CookieJar>, cx: &mut Context<Self>) -> Self {
        Self::new_with_wrap(cookies, false, cx)
    }

    /// A viewer that starts with the Wrap long lines preference already set,
    /// so a tab created after startup inherits it without a repaint.
    pub fn new_with_wrap(
        cookies: Arc<CookieJar>,
        wrap_long_lines: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.weak_entity();
        let tree_search = cx.new({
            let weak = weak.clone();
            move |cx| {
                let cancel_weak = weak.clone();
                TextInput::new("", i18n::t(Key::SearchKeysPlaceholder), cx)
                    .with_text_role(type_role::FIELD)
                    .on_change(move |text, _, cx| {
                        if let Some(viewer) = weak.upgrade() {
                            viewer.update(cx, |viewer, cx| viewer.set_search(text, cx));
                        }
                    })
                    .on_cancel(move |_, cx| {
                        if let Some(viewer) = cancel_weak.upgrade() {
                            viewer.update(cx, |viewer, cx| viewer.close_find(cx));
                        }
                    })
            }
        });
        let body_search = cx.new({
            let weak = weak.clone();
            move |cx| {
                let change_weak = weak.clone();
                let submit_weak = weak.clone();
                let back_weak = weak.clone();
                TextInput::new("", i18n::t(Key::SearchBodyPlaceholder), cx)
                    .with_text_role(type_role::FIELD)
                    .on_change(move |text, _, cx| {
                        if let Some(viewer) = change_weak.upgrade() {
                            viewer.update(cx, |viewer, cx| viewer.set_body_query(text, cx));
                        }
                    })
                    .on_submit(move |_, _, cx| {
                        if let Some(viewer) = submit_weak.upgrade() {
                            viewer.update(cx, |viewer, cx| {
                                viewer.advance_body_match(1, cx);
                            });
                        }
                    })
                    .on_submit_back(move |_, _, cx| {
                        if let Some(viewer) = back_weak.upgrade() {
                            viewer.update(cx, |viewer, cx| {
                                viewer.advance_body_match(-1, cx);
                            });
                        }
                    })
                    .on_cancel(move |_, cx| {
                        if let Some(viewer) = weak.upgrade() {
                            viewer.update(cx, |viewer, cx| viewer.close_find(cx));
                        }
                    })
            }
        });
        Self {
            cookies,
            cookies_selection: None,
            cookies_selecting: false,
            cookies_focus: cx.focus_handle(),
            completed: None,
            response_generation: 0,
            json_like: None,
            #[cfg(debug_assertions)]
            derivations_built: 0,
            streaming: None,
            save_feedback: None,
            last_save_dir: None,
            binary_as_text: false,
            binary_text_lines: Rc::new(CodeLines::new("")),
            wrapped_binary_text: None,
            binary_text_scroll: UniformListScrollHandle::new(),
            #[cfg(test)]
            save_directory: None,
            parsed: ParsedState::Unparsed,
            expanded: BTreeSet::new(),
            mode: ViewMode::Raw,
            section: ResponseSection::Body,
            pending_view: None,
            on_position_change: None,
            method: HttpMethod::Get,
            copied: None,
            copy_generation: 0,
            tree_search,
            search: String::new(),
            tree_rows: RefCell::new(None),
            tree_generation: 0,
            expansion_epoch: 0,
            #[cfg(debug_assertions)]
            tree_flattens: Cell::new(0),
            body_search,
            find_open: false,
            body_query: String::new(),
            body_matches: Arc::new(Vec::new()),
            body_matches_truncated: false,
            body_current: None,
            body_query_generation: 0,
            body_generation: 0,
            body_scan_task: None,
            #[cfg(debug_assertions)]
            body_scans_started: 0,
            pretty_scroll: UniformListScrollHandle::new(),
            raw_scroll: UniformListScrollHandle::new(),
            table_scroll: UniformListScrollHandle::new(),
            tree_scroll: UniformListScrollHandle::new(),
            headers_scroll: ScrollHandle::new(),
            cookies_scroll: ScrollHandle::new(),
            body_focus: cx.focus_handle(),
            selection: None,
            selection_anchor: None,
            selection_drag: None,
            body_menu: None,
            body_menu_focus: cx.focus_handle(),
            capture: None,
            capture_catalog: CaptureCatalog::default(),
            on_save_variable: None,
            saved_capture: None,
            pending_saved_source: None,
            saved_generation: 0,
            hscroll: None,
            hscroll_drag: None,
            vscroll: None,
            vscroll_drag: None,
            raw_lines: Rc::new(CodeLines::new("")),
            wrap_long_lines,
            wrap_width: None,
            wrapped_raw: None,
            wrapped_pretty: None,
            wrap_desired: None,
            wrap_in_flight: None,
            wrap_task: None,
            wrap_generation: 0,
            wrap_source_epoch: 0,
            #[cfg(debug_assertions)]
            wrap_jobs_started: 0,
            invalid_json: false,
            preview_limited: false,
            table_unavailable: false,
            parse_generation: 0,
            parse_task: None,
            event_stream: false,
            frames: FramesState::Unbuilt,
            frames_scroll: UniformListScrollHandle::new(),
            frames_expanded: HashSet::new(),
            frames_generation: 0,
            frames_task: None,
            header_rows: RefCell::new(None),
            #[cfg(debug_assertions)]
            header_rows_built: Cell::new(0),
        }
    }

    /// Whether the viewer currently presents a completed response. The response
    /// pane reads this to decide whether an in-flight request has a previous
    /// response worth keeping on screen.
    pub fn has_response(&self) -> bool {
        self.completed.is_some()
    }

    /// Applies the Wrap long lines preference. The cached wrapped rows are
    /// dropped on a change and rebuilt from the measured viewport in the next
    /// render; the text itself is never changed.
    #[cfg(test)]
    pub(crate) fn wrap_long_lines(&self) -> bool {
        self.wrap_long_lines
    }

    pub fn set_wrap_long_lines(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.wrap_long_lines == enabled {
            return;
        }
        self.wrap_long_lines = enabled;
        self.cancel_wrap_reflow();
        self.wrapped_raw = None;
        self.wrapped_pretty = None;
        self.wrapped_binary_text = None;
        self.hscroll = None;
        cx.notify();
    }

    /// Drops any pending reflow result and its target. The source epoch is
    /// untouched, so cached rows from the same text remain valid.
    fn cancel_wrap_reflow(&mut self) {
        self.wrap_generation = self.wrap_generation.wrapping_add(1);
        self.wrap_task = None;
        self.wrap_in_flight = None;
        self.wrap_desired = None;
    }

    /// The source the wrapping view currently shows, if it is a code view.
    fn active_wrap_source(&self) -> Option<(WrapKind, Rc<CodeLines>)> {
        if self
            .completed
            .as_ref()
            .is_some_and(|completed| completed.preview.binary.is_some())
        {
            return self
                .binary_as_text
                .then(|| (WrapKind::BinaryText, self.binary_text_lines.clone()));
        }
        match self.mode {
            ViewMode::Pretty => self
                .parsed_body()
                .map(|parsed| (WrapKind::Pretty, parsed.pretty.clone())),
            ViewMode::Raw => Some((WrapKind::Raw, self.raw_lines.clone())),
            _ => None,
        }
    }

    /// Whether a wrapped cache already holds the exact rows a key asks for.
    fn wrap_cache_matches(&self, kind: WrapKind, key: &WrapKey) -> bool {
        let cache = match kind {
            WrapKind::Raw => &self.wrapped_raw,
            WrapKind::Pretty => &self.wrapped_pretty,
            WrapKind::BinaryText => &self.wrapped_binary_text,
        };
        cache.as_ref().is_some_and(|wrapped| {
            wrapped.source == key.source
                && wrapped.source_epoch == key.source_epoch
                && wrapped.columns == key.columns
                && wrapped.font_size == key.font_size
        })
    }

    /// Starts at most one background reflow for the latest target. The rows
    /// already painted stay in place until the current target installs; a
    /// newer target waits for the running job to finish and discard.
    ///
    /// Returns whether wrapping was turned off and its caches dropped, so the
    /// caller can clear horizontal overflow to match.
    fn refresh_wrap(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.wrap_long_lines {
            let changed = self.wrapped_raw.is_some()
                || self.wrapped_pretty.is_some()
                || self.wrapped_binary_text.is_some()
                || self.wrap_in_flight.is_some();
            self.cancel_wrap_reflow();
            self.wrapped_raw = None;
            self.wrapped_pretty = None;
            self.wrapped_binary_text = None;
            return changed;
        }
        let Some(width) = self.wrap_width else {
            return false;
        };
        let Some((kind, source)) = self.active_wrap_source() else {
            self.wrap_desired = None;
            return false;
        };
        let font_size = editor_font_size();
        let key = WrapKey {
            kind,
            source: Rc::as_ptr(&source) as usize,
            source_epoch: self.wrap_source_epoch,
            columns: wrap_columns(window, width, &source),
            font_size,
        };
        self.wrap_desired = Some(key);
        if self.wrap_cache_matches(kind, &key) || self.wrap_in_flight == Some(key) {
            return false;
        }
        // One reflow at a time. When it finishes, the newest target starts on
        // the next frame, so a resize never builds a full body per event.
        if self.wrap_in_flight.is_some() {
            return false;
        }
        let text = source.shared_text();
        let columns = key.columns;
        let generation = self.wrap_generation;
        #[cfg(debug_assertions)]
        {
            self.wrap_jobs_started += 1;
        }
        self.wrap_in_flight = Some(key);
        self.wrap_task = Some(cx.spawn(async move |this, cx| {
            let lines = cx
                .background_spawn(async move { CodeLines::from_shared_wrapped(text, columns) })
                .await;
            let _ = this.update(cx, |viewer, cx| {
                viewer.install_wrap(generation, key, lines, cx);
            });
        }));
        false
    }

    /// Installs a background reflow only when it is still the current target
    /// and generation; a stale result is dropped and the latest target starts
    /// on the next frame.
    fn install_wrap(
        &mut self,
        generation: u64,
        key: WrapKey,
        lines: CodeLines,
        cx: &mut Context<Self>,
    ) {
        if generation != self.wrap_generation {
            return;
        }
        self.wrap_task = None;
        self.wrap_in_flight = None;
        if self.wrap_desired != Some(key) {
            cx.notify();
            return;
        }
        let wrapped = WrappedView {
            source: key.source,
            source_epoch: key.source_epoch,
            font_size: key.font_size,
            columns: key.columns,
            lines: Rc::new(lines),
        };
        match key.kind {
            WrapKind::Raw => self.wrapped_raw = Some(wrapped),
            WrapKind::Pretty => self.wrapped_pretty = Some(wrapped),
            WrapKind::BinaryText => self.wrapped_binary_text = Some(wrapped),
        }
        self.hscroll = None;
        self.scroll_to_body_match();
        cx.notify();
    }

    /// The wrapped rows for `source` when the cache was built from the current
    /// text version, otherwise the source's own rows. The font size is
    /// deliberately not part of the check: rows from the previous face stay
    /// painted until the reflow for the new face installs.
    fn wrapped_lines(
        &self,
        cache: &Option<WrappedView>,
        source: &Rc<CodeLines>,
    ) -> Option<Rc<CodeLines>> {
        let wrapped = cache.as_ref()?;
        (wrapped.source == Rc::as_ptr(source) as usize
            && wrapped.source_epoch == self.wrap_source_epoch)
            .then(|| wrapped.lines.clone())
    }

    fn raw_display_lines(&self) -> Rc<CodeLines> {
        self.wrapped_lines(&self.wrapped_raw, &self.raw_lines)
            .unwrap_or_else(|| self.raw_lines.clone())
    }

    fn pretty_display_lines(&self, parsed: &ParsedBody) -> Rc<CodeLines> {
        self.wrapped_lines(&self.wrapped_pretty, &parsed.pretty)
            .unwrap_or_else(|| parsed.pretty.clone())
    }

    fn binary_display_lines(&self) -> Rc<CodeLines> {
        self.wrapped_lines(&self.wrapped_binary_text, &self.binary_text_lines)
            .unwrap_or_else(|| self.binary_text_lines.clone())
    }

    /// The flattened rows the active tree view paints. The row list is built
    /// once per tree generation, expansion epoch, and search text; clearing a
    /// search reuses the visible-row cache instead of flattening again.
    fn tree_rows(&self) -> Option<Rc<Vec<VisibleRow>>> {
        let ParsedState::Ready(parsed) = &self.parsed else {
            return None;
        };
        {
            let cache = self.tree_rows.borrow();
            if let Some(cache) = cache.as_ref()
                && cache.generation == self.tree_generation
                && cache.epoch == self.expansion_epoch
            {
                if self.search.is_empty() {
                    if let Some(rows) = &cache.visible {
                        return Some(rows.clone());
                    }
                } else if let Some((query, rows)) = &cache.filtered
                    && query == &self.search
                {
                    return Some(rows.clone());
                }
            }
        }

        #[cfg(debug_assertions)]
        self.tree_flattens.set(self.tree_flattens.get() + 1);
        let mut flattens = 0;
        let rows = Rc::new(parsed.tree.filtered_rows_counted(
            &self.search,
            &self.expanded,
            &mut flattens,
        ));
        let mut cache = self.tree_rows.borrow_mut();
        let cache = cache.get_or_insert_with(TreeRowsCache::default);
        if cache.generation != self.tree_generation || cache.epoch != self.expansion_epoch {
            *cache = TreeRowsCache {
                generation: self.tree_generation,
                epoch: self.expansion_epoch,
                ..TreeRowsCache::default()
            };
        }
        if self.search.is_empty() {
            cache.visible = Some(rows.clone());
        } else {
            cache.filtered = Some((self.search.clone(), rows.clone()));
        }
        Some(rows)
    }

    /// The header rows for the current response, built once and reused across
    /// repaints. Selectors and copy text are part of the cached data.
    fn header_rows(&self) -> Rc<Vec<HeaderRowPaint>> {
        if let Some(cache) = self.header_rows.borrow().as_ref()
            && cache.generation == self.response_generation
        {
            return cache.rows.clone();
        }
        #[cfg(debug_assertions)]
        self.header_rows_built.set(self.header_rows_built.get() + 1);
        let headers = self
            .completed
            .as_ref()
            .map(|completed| completed.headers.as_slice())
            .unwrap_or(&[]);
        let rows = Rc::new(build_header_rows(headers));
        *self.header_rows.borrow_mut() = Some(HeaderRowsCache {
            generation: self.response_generation,
            rows: rows.clone(),
        });
        rows
    }

    /// Presents a response assembled from parts whose preview is already
    /// derived, as history does with its own smaller stored prefix. The status,
    /// duration, and truncated flag are unused by the viewer; the pane header
    /// reads them from the execution state.
    pub fn show_parts(
        &mut self,
        headers: Vec<(String, String)>,
        cookies: Vec<ResponseCookie>,
        preview: BodyPreview,
        body: Bytes,
        method: HttpMethod,
        cx: &mut Context<Self>,
    ) {
        self.show(
            Arc::new(ResponsePresentation {
                status: 0,
                headers,
                cookies,
                body,
                duration: Duration::ZERO,
                truncated: false,
                preview,
            }),
            method,
            cx,
        );
    }

    /// Replaces the presented response, discarding the parse result and
    /// resetting the view, expansion, and search state. `method` is the request
    /// method that produced this response. The presentation is built once by
    /// the caller and shared here by `Arc`.
    pub fn show(
        &mut self,
        presentation: Arc<ResponsePresentation>,
        method: HttpMethod,
        cx: &mut Context<Self>,
    ) {
        let event_stream = is_event_stream(&presentation.headers)
            || sniff_event_stream(&presentation.preview.text) == Some(true);
        let preview = &presentation.preview;
        let json_like = !event_stream && starts_json(&preview.text);
        let opens_formatted = json_like && preview.text.len() <= FORMAT_DEFAULT_LIMIT;
        // A stream the reader was following becomes this body in place; the
        // completed view keeps the same tail below them instead of jumping back
        // to the first line. A formatted JSON view instead starts at its top,
        // because its rows are not the streamed text.
        let follow_tail = self.streaming.as_ref().is_some_and(|stream| {
            if stream.view == ViewMode::Frames {
                stream.frames_follow
            } else {
                stream.follow
            }
        });
        // A frame the reader opened while the body streamed stays open once the
        // completed preview replaces it.
        let expanded_frames = self
            .streaming
            .as_ref()
            .and_then(|stream| stream.frames.as_ref())
            .map(|frames| frames.expanded().clone())
            .unwrap_or_default();

        self.reset_transient(method, cx);
        self.frames_expanded = expanded_frames;
        self.event_stream = event_stream;
        self.raw_lines = Rc::new(CodeLines::new(preview.text.as_str()));
        self.wrapped_raw = None;
        self.wrapped_pretty = None;
        self.hscroll = None;
        self.hscroll_drag = None;
        self.vscroll = None;
        self.vscroll_drag = None;
        self.streaming = None;
        self.completed = Some(presentation);
        // The arrival already decided whether the preview looks like JSON; the
        // snapshot reuses that answer instead of scanning the body again.
        self.json_like = Some((self.response_generation, json_like));
        #[cfg(debug_assertions)]
        {
            self.derivations_built = self.derivations_built.wrapping_add(1);
        }

        if event_stream {
            // An event stream opens as frames, prepared inline for a small
            // preview and off-thread for a large one. It never waits for a
            // view to be chosen.
            self.mode = ViewMode::Frames;
            self.prepare_frames(cx);
            if follow_tail {
                self.scroll_frames_tail();
            }
        } else if opens_formatted && self.ensure_parsed() {
            // Small JSON is parsed once on arrival: the cost is negligible and
            // the formatted view is the one users want first. Larger previews
            // stay unparsed until a parsed view is chosen.
            self.mode = ViewMode::Pretty;
        }
        if follow_tail && !opens_formatted && !event_stream {
            self.raw_scroll.scroll_to_item(
                self.raw_lines.row_count().saturating_sub(1),
                ScrollStrategy::Bottom,
            );
        }
        // A remembered position applies to this response only; a body that
        // does not offer the view keeps its default.
        if let Some(mode) = self.pending_view.take()
            && self.offers_view(mode)
        {
            self.apply_mode(mode, cx);
        }
        cx.notify();
    }

    /// Builds the completed frames when they are not built or being prepared.
    fn prepare_frames(&mut self, cx: &mut Context<Self>) {
        match self.frames {
            FramesState::Unbuilt => {}
            FramesState::Preparing | FramesState::Ready(_) => return,
        }
        let Some(completed) = &self.completed else {
            return;
        };
        if completed.preview.text.len() <= FORMAT_DEFAULT_LIMIT {
            let expanded = std::mem::take(&mut self.frames_expanded);
            self.frames = FramesState::Ready(Box::new(
                build_frames(&completed.preview.text).into_frames(expanded),
            ));
            return;
        }
        self.start_frames(cx);
    }

    /// Prepares the frames of a large preview off the UI thread.
    fn start_frames(&mut self, cx: &mut Context<Self>) {
        self.cancel_frames();
        self.frames = FramesState::Preparing;
        let generation = self.frames_generation;
        let text = self
            .completed
            .as_ref()
            .map(|completed| Arc::<str>::from(completed.preview.text.as_str()));
        if let Some(text) = text {
            self.frames_task = Some(cx.spawn(async move |this, cx| {
                let product = cx
                    .background_spawn(async move { build_frames(&text) })
                    .await;
                let _ = this.update(cx, |viewer, cx| {
                    viewer.install_frames(generation, product, cx);
                });
            }));
        } else {
            self.frames = FramesState::Unbuilt;
        }
        cx.notify();
    }

    /// Installs a background frames result unless a newer request superseded it.
    fn install_frames(&mut self, generation: u64, product: FramesProduct, cx: &mut Context<Self>) {
        if generation != self.frames_generation {
            return;
        }
        let expanded = std::mem::take(&mut self.frames_expanded);
        self.frames = FramesState::Ready(Box::new(product.into_frames(expanded)));
        self.frames_task = None;
        if self.mode == ViewMode::Frames {
            self.scroll_frames_tail();
            self.body_source_changed(cx);
        }
        cx.notify();
    }

    /// Discards any in-flight frames preparation.
    fn cancel_frames(&mut self) {
        self.frames_generation = self.frames_generation.wrapping_add(1);
        self.frames_task = None;
    }

    fn frames_body(&self) -> Option<&Frames> {
        match &self.frames {
            FramesState::Ready(frames) => Some(frames.as_ref()),
            FramesState::Unbuilt | FramesState::Preparing => None,
        }
    }

    /// Display rows of the completed frames for their expansion state.
    fn frames_lines(&self) -> Option<Rc<CodeLines>> {
        self.frames_body().map(Frames::lines)
    }

    fn scroll_frames_tail(&self) {
        if let Some(lines) = self.frames_lines() {
            self.frames_scroll
                .scroll_to_item(lines.row_count().saturating_sub(1), ScrollStrategy::Bottom);
        }
    }

    /// Discards what belonged to the previous response: its parse, expansion,
    /// search, and scroll state. Shared by the streaming and completed
    /// presentations so the two cannot drift.
    /// Starts a cookie-cell selection, or extends the existing one when
    /// `extend` is set (Shift-click). A plain press always replaces the
    /// selection.
    fn begin_cookie_selection(
        &mut self,
        row: usize,
        column: usize,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        match (&mut self.cookies_selection, extend) {
            (Some(selection), true) => selection.extend_to(row, column),
            _ => self.cookies_selection = Some(CookieSelection::new(row, column)),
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

    /// The selected cookie cells as tab-separated rows, or `None` when nothing
    /// is selected or the response no longer has those cells.
    fn cookie_selection_text(&self) -> Option<String> {
        let selection = self.cookies_selection?;
        let cookies = &self.completed.as_ref()?.cookies;
        let (first_row, last_row) = selection.rows();
        let (first_column, last_column) = selection.columns();
        if cookies.is_empty() || last_row >= cookies.len() || last_column >= COOKIE_COLUMNS {
            return None;
        }
        let lines: Vec<String> = (first_row..=last_row)
            .map(|row| {
                (first_column..=last_column)
                    .map(|column| cookie_cell_text(&cookies[row], &self.cookies, column))
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect();
        Some(lines.join("\n"))
    }

    fn reset_transient(&mut self, method: HttpMethod, cx: &mut Context<Self>) {
        let accent = theme::http_method(method);

        // The presented response is replaced: derived display facts keyed on
        // the previous generation are stale.
        self.response_generation = self.response_generation.wrapping_add(1);
        self.json_like = None;
        self.copied = None;
        self.copy_generation = self.copy_generation.wrapping_add(1);
        self.saved_capture = None;
        self.pending_saved_source = None;
        self.saved_generation = self.saved_generation.wrapping_add(1);
        self.save_feedback = None;
        // The inspection fallback belongs to the previous body; a new response
        // always starts from the binary presentation.
        self.binary_as_text = false;
        self.binary_text_lines = Rc::new(CodeLines::new(""));
        self.wrapped_binary_text = None;
        self.find_open = false;
        self.expanded.clear();
        self.tree_generation = self.tree_generation.wrapping_add(1);
        self.expansion_epoch = self.expansion_epoch.wrapping_add(1);
        *self.tree_rows.borrow_mut() = None;
        self.cancel_wrap_reflow();
        self.wrap_source_epoch = self.wrap_source_epoch.wrapping_add(1);
        self.wrapped_raw = None;
        self.wrapped_pretty = None;
        self.body_generation = self.body_generation.wrapping_add(1);
        self.body_query_generation = self.body_query_generation.wrapping_add(1);
        self.body_scan_task = None;
        *self.header_rows.borrow_mut() = None;
        self.cancel_parse();
        self.parsed = ParsedState::Unparsed;
        self.cancel_frames();
        self.frames = FramesState::Unbuilt;
        self.event_stream = false;
        self.frames_expanded.clear();
        self.search.clear();
        self.invalid_json = false;
        self.preview_limited = false;
        self.table_unavailable = false;
        self.method = method;
        self.mode = ViewMode::Raw;
        self.clear_body_selection();
        self.cookies_selection = None;
        self.cookies_selecting = false;
        self.hscroll = None;
        self.hscroll_drag = None;
        self.vscroll = None;
        self.vscroll_drag = None;
        self.tree_search.update(cx, |input, cx| {
            input.set_content_quiet("");
            input.set_accent(accent, cx);
        });
        self.body_query.clear();
        self.body_matches = Arc::new(Vec::new());
        self.body_matches_truncated = false;
        self.body_current = None;
        self.body_search.update(cx, |input, cx| {
            input.set_content_quiet("");
            input.set_accent(accent, cx);
        });
        // The scroll handles outlive one response, so their offsets must not
        // carry into the next one: a new body opens at its top left instead of
        // wherever the reader left the previous body.
        for scroll in [
            &self.pretty_scroll,
            &self.raw_scroll,
            &self.table_scroll,
            &self.frames_scroll,
            &self.binary_text_scroll,
        ] {
            scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.), px(0.)));
            scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        for scroll in [&self.headers_scroll, &self.cookies_scroll] {
            scroll.set_offset(point(px(0.), px(0.)));
        }
    }

    /// Replaces the presented response with one whose headers have arrived but
    /// whose body is still streaming. The previous response is gone: the pane
    /// shows the new status and headers as soon as they exist.
    pub fn show_streaming(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        method: HttpMethod,
        cx: &mut Context<Self>,
    ) {
        // The headers arrive before the body, so an event-stream response is
        // known here and opens in Frames; otherwise the first non-empty line
        // decides once enough text has arrived. A binary Content-Type is
        // equally final: the body is counted, never decoded.
        let detected = is_event_stream(&headers);
        let binary = declared_binary(&headers);
        let binary_settled = header_disposition(&headers).is_some();
        self.reset_transient(method, cx);
        self.completed = None;
        self.streaming = Some(Streaming {
            status,
            headers,
            body: Vec::new(),
            received: 0,
            limited: false,
            decoded: 0,
            lines: Rc::new(CodeLines::new("")),
            frames: detected.then(FrameStream::new),
            detection: if detected {
                StreamDetection::Frames
            } else {
                StreamDetection::Undecided
            },
            binary,
            binary_settled,
            sniff: String::new(),
            view: if detected {
                ViewMode::Frames
            } else {
                ViewMode::Raw
            },
            dirty: false,
            scroll: UniformListScrollHandle::new(),
            frames_scroll: UniformListScrollHandle::new(),
            follow: true,
            frames_follow: true,
        });
        cx.notify();
    }

    /// Appends body bytes to the streaming presentation.
    ///
    /// The bytes are kept immediately, so coalescing repaints never loses any;
    /// only [`Self::streaming_meta`]'s count and the next render's rows follow.
    /// Returns whether a stream was present.
    pub fn append_streaming(&mut self, bytes: &[u8]) -> bool {
        let Some(stream) = &mut self.streaming else {
            return false;
        };
        stream.received = stream.received.saturating_add(bytes.len());
        let room = STREAMING_LIMIT.saturating_sub(stream.body.len());
        let appended = bytes.len().min(room);
        if appended > 0 {
            stream.body.extend_from_slice(&bytes[..appended]);
        }
        // The text-vs-binary answer comes from the headers first and the
        // sniffed prefix otherwise. Once the body is known to be binary its
        // bytes are only counted, so no lossy text is ever built for them.
        if !stream.binary_settled {
            let sniff = &stream.body[..stream.body.len().min(BINARY_SNIFF_LIMIT)];
            if let Some(meta) = classify(&stream.headers, sniff, stream.received) {
                stream.binary = Some(meta);
                stream.binary_settled = true;
            } else if header_disposition(&stream.headers) == Some(false)
                || stream.received >= BINARY_SNIFF_LIMIT
            {
                stream.binary_settled = true;
            }
        }
        if stream.binary.is_none() && appended > 0 {
            let (text, consumed) = decode_available(&stream.body[stream.decoded..]);
            stream.decoded += consumed;
            if !text.is_empty() {
                // The rows are only extended here, by the bytes just decoded,
                // so a stream costs the same per chunk however long it runs.
                Rc::make_mut(&mut stream.lines).append(&text);
                stream.dirty = true;

                // Frames come from the same decoded text. Until the first
                // non-empty line says whether the body is an event stream,
                // that prefix is buffered; once detected, later text feeds the
                // splitter directly.
                if let Some(frames) = stream.frames.as_mut() {
                    frames.push(&text);
                } else if stream.detection == StreamDetection::Undecided {
                    stream.sniff.push_str(&text);
                    match sniff_event_stream(&stream.sniff) {
                        Some(true) => {
                            let mut frames = FrameStream::new();
                            frames.push(&stream.sniff);
                            stream.frames = Some(frames);
                            stream.detection = StreamDetection::Frames;
                            stream.view = ViewMode::Frames;
                            stream.sniff.clear();
                        }
                        Some(false) => {
                            stream.detection = StreamDetection::Other;
                            stream.sniff.clear();
                        }
                        None if stream.sniff.len() > SNIFF_LIMIT => {
                            stream.detection = StreamDetection::Other;
                            stream.sniff.clear();
                        }
                        None => {}
                    }
                }
            }
        }
        stream.limited |= stream.received > STREAMING_LIMIT;
        if appended > 0 {
            // The displayed body changed, so derived facts are stale.
            self.response_generation = self.response_generation.wrapping_add(1);
        }
        true
    }

    /// Chooses between the Frames and Raw presentations of a live body.
    fn set_stream_view(&mut self, view: ViewMode, cx: &mut Context<Self>) {
        let Some(stream) = self.streaming.as_mut() else {
            return;
        };
        if matches!(view, ViewMode::Frames | ViewMode::Raw) && stream.view != view {
            stream.view = view;
            if view == ViewMode::Frames {
                stream.frames_follow = true;
                if let Some(frames) = &stream.frames {
                    let rows = frames.lines().row_count();
                    stream
                        .frames_scroll
                        .scroll_to_item(rows.saturating_sub(1), ScrollStrategy::Bottom);
                }
            }
            cx.notify();
        }
    }

    /// Drops the streaming presentation, for a failure, a timeout, or a
    /// cancellation. Returns whether one was shown.
    pub fn clear_streaming(&mut self, cx: &mut Context<Self>) -> bool {
        let cleared = self.streaming.take().is_some();
        if cleared {
            self.response_generation = self.response_generation.wrapping_add(1);
            self.json_like = None;
            cx.notify();
        }
        cleared
    }

    /// Status, headers, and received bytes of the streaming presentation, for
    /// the response pane's header and state choice.
    pub fn streaming_meta(&self) -> Option<StreamingMeta> {
        self.streaming.as_ref().map(|stream| StreamingMeta {
            status: stream.status,
            headers: stream.headers.clone(),
            received: stream.received,
            limited: stream.limited,
            binary: stream.binary.clone(),
        })
    }

    /// Parses the preview once and builds the bounded projections. Returns
    /// whether a JSON object or array is now available. Only small previews use
    /// this path; larger ones go through [`Self::start_parse`].
    fn ensure_parsed(&mut self) -> bool {
        match self.parsed {
            ParsedState::Ready(_) => return true,
            ParsedState::Failed | ParsedState::Parsing => return false,
            ParsedState::Unparsed => {}
        }
        let Some(completed) = &self.completed else {
            return false;
        };
        let text: Arc<str> = Arc::from(completed.preview.text.as_str());
        self.store_outcome(parse_preview(text))
    }

    /// Replaces the parse state with a fresh outcome. Returns whether a JSON
    /// object or array is now available.
    fn store_outcome(&mut self, outcome: ParseOutcome) -> bool {
        match outcome {
            ParseOutcome::Ready(product) => {
                let product = *product;
                let tree = product.tree;
                self.expanded = tree.default_expanded();
                self.parsed = ParsedState::Ready(Box::new(ParsedBody {
                    tree,
                    pretty: Rc::new(product.pretty),
                    formatted_limited: product.formatted_limited,
                    table: product.table.map(Rc::new),
                }));
                // A new tree instance and formatted text invalidate the rows
                // and wrapped rows built from the previous parse.
                self.tree_generation = self.tree_generation.wrapping_add(1);
                self.expansion_epoch = self.expansion_epoch.wrapping_add(1);
                *self.tree_rows.borrow_mut() = None;
                self.cancel_wrap_reflow();
                self.wrap_source_epoch = self.wrap_source_epoch.wrapping_add(1);
                self.wrapped_pretty = None;
                self.body_generation = self.body_generation.wrapping_add(1);
                true
            }
            ParseOutcome::Failed => {
                self.parsed = ParsedState::Failed;
                self.preview_limited = self.completed.as_ref().is_some_and(|completed| {
                    completed.preview.limited || completed.preview.history_limited
                });
                false
            }
        }
    }

    /// Discards any in-flight parse. Its result can no longer be installed.
    fn cancel_parse(&mut self) {
        self.parse_generation = self.parse_generation.wrapping_add(1);
        self.parse_task = None;
    }

    /// Starts preparing a parsed view off the UI thread and shows the parsing
    /// state until the result arrives.
    fn start_parse(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        self.cancel_parse();
        self.invalid_json = false;
        self.preview_limited = false;
        self.table_unavailable = false;
        self.mode = mode;
        self.parsed = ParsedState::Parsing;
        let generation = self.parse_generation;
        let text = self
            .completed
            .as_ref()
            .map(|completed| Arc::<str>::from(completed.preview.text.as_str()));
        if let Some(text) = text {
            self.parse_task = Some(cx.spawn(async move |this, cx| {
                let outcome = cx
                    .background_spawn(async move { parse_preview(text) })
                    .await;
                let _ = this.update(cx, |viewer, cx| {
                    viewer.install_parse(generation, outcome, cx);
                });
            }));
        } else {
            self.parsed = ParsedState::Unparsed;
        }
        cx.notify();
    }

    /// Installs a background parse result unless a newer request superseded it.
    fn install_parse(&mut self, generation: u64, outcome: ParseOutcome, cx: &mut Context<Self>) {
        if generation != self.parse_generation {
            return;
        }
        if !self.store_outcome(outcome) {
            // A body that only looks like JSON stays raw; the notice explains
            // why the requested view did not open.
            self.invalid_json = true;
            self.mode = ViewMode::Raw;
        } else if self.mode == ViewMode::Table && !self.has_table() {
            // The provisional Table offer was for an array that turned out not
            // to be a table. Raw is the neutral fallback; the notice explains.
            self.table_unavailable = true;
            self.mode = ViewMode::Raw;
        }
        if self.parsed_body().is_some() && self.mode == ViewMode::Pretty {
            // The query survived the parse; scan the formatted text that is
            // now the active source.
            self.body_source_changed(cx);
        }
        cx.notify();
    }

    fn parsed_body(&self) -> Option<&ParsedBody> {
        match &self.parsed {
            ParsedState::Ready(parsed) => Some(parsed.as_ref()),
            ParsedState::Unparsed | ParsedState::Parsing | ParsedState::Failed => None,
        }
    }

    /// Recomputes the preview facts when the response generation moved. The
    /// JSON-looking answer is the only derivation that scans the body, so a
    /// repaint between generations reuses it.
    fn refresh_snapshot_facts(&mut self) {
        if self
            .json_like
            .is_some_and(|(generation, _)| generation == self.response_generation)
        {
            return;
        }
        let looks_json = self
            .completed
            .as_ref()
            .is_some_and(|completed| starts_json(&completed.preview.text));
        self.json_like = Some((self.response_generation, looks_json));
        #[cfg(debug_assertions)]
        {
            self.derivations_built = self.derivations_built.wrapping_add(1);
        }
    }

    /// The derived JSON-looking answer for the current generation.
    fn looks_json(&self) -> bool {
        self.json_like.is_some_and(|(generation, looks_json)| {
            generation == self.response_generation && looks_json
        })
    }

    /// Derived facts rebuilt for the current response. Test-only.
    #[cfg(debug_assertions)]
    #[allow(dead_code)]
    pub(crate) fn derivations_built(&self) -> usize {
        self.derivations_built
    }

    fn has_table(&self) -> bool {
        self.parsed_body()
            .and_then(|parsed| parsed.table.as_ref())
            .is_some()
    }

    /// Whether the Table segment should be offered. A parsed preview answers
    /// exactly; a large array is offered provisionally because its opening
    /// characters already say an object table is likely, and the parse decides.
    /// Offering it up front lets Table start the parse itself instead of
    /// requiring Pretty or Tree first.
    fn offers_table(&self) -> bool {
        self.has_table()
            || (matches!(self.parsed, ParsedState::Unparsed | ParsedState::Parsing)
                && self.preview_opens_object_array())
    }

    /// Whether the preview starts with `[` followed by an object, read from the
    /// first meaningful characters without parsing.
    fn preview_opens_object_array(&self) -> bool {
        let Some(completed) = &self.completed else {
            return false;
        };
        let Some(after_bracket) = completed.preview.text.trim_start().strip_prefix('[') else {
            return false;
        };
        after_bracket.trim_start().starts_with('{')
    }

    /// Applies a body view. Returns whether the body accepted it; a view the
    /// body does not offer leaves the current one.
    fn apply_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) -> bool {
        if self.mode == mode {
            return true;
        }
        if mode == ViewMode::Frames {
            if !self.event_stream {
                return false;
            }
            self.table_unavailable = false;
            self.find_open = false;
            self.clear_body_selection();
            self.clear_body_search(cx);
            self.mode = ViewMode::Frames;
            self.invalid_json = false;
            self.prepare_frames(cx);
            cx.notify();
            return true;
        }
        if self.event_stream && mode != ViewMode::Raw {
            // Only Frames and Raw exist for an event stream.
            return false;
        }
        // A body that can never have a table ignores the selection. A large
        // array still being prepared is allowed through, since the parse has
        // not yet decided.
        if mode == ViewMode::Table && !self.offers_table() {
            return false;
        }
        self.table_unavailable = false;
        self.clear_body_selection();
        // Raw, Pretty, and Tree keep the body query: the same body is shown in
        // another form, so its occurrences remain meaningful. A Table has no
        // text to match, so it closes Find and drops the query as before.
        if mode == ViewMode::Table {
            self.find_open = false;
            self.clear_body_search(cx);
        }
        if self.mode == ViewMode::Tree && mode != ViewMode::Tree {
            self.clear_tree_search(cx);
        }
        if mode == ViewMode::Raw {
            // Leaving a pending parse abandons it; a completed parse is kept so
            // switching back does not reparse.
            if matches!(self.parsed, ParsedState::Parsing) {
                self.cancel_parse();
                self.parsed = ParsedState::Unparsed;
            }
            self.mode = ViewMode::Raw;
            self.invalid_json = false;
            self.body_source_changed(cx);
            return true;
        }
        if self.parsed_body().is_some() {
            self.mode = mode;
            self.invalid_json = false;
            self.body_source_changed(cx);
            return true;
        }
        let large = self
            .completed
            .as_ref()
            .is_some_and(|completed| completed.preview.text.len() > FORMAT_DEFAULT_LIMIT);
        if large {
            self.start_parse(mode, cx);
            self.schedule_body_scan(cx);
            return true;
        }
        if !self.ensure_parsed() {
            // A body that only looks like JSON stays raw; the notice explains
            // why the requested view did not open.
            self.invalid_json = true;
            self.mode = ViewMode::Raw;
            self.body_source_changed(cx);
            return false;
        }
        self.mode = mode;
        self.invalid_json = false;
        self.body_source_changed(cx);
        true
    }

    /// The user-facing view selection. A selection the body accepts is
    /// reported to whoever remembers positions.
    fn set_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.apply_mode(mode, cx) {
            self.emit_position_change(Some(mode), cx);
        }
    }

    /// Whether the presented body offers `mode` in its view selector. Mirrors
    /// the selector: an event stream offers Frames and Raw, JSON-looking text
    /// offers the parsed views (Table only when the table rules allow it), and
    /// other text offers Raw only. A binary body has no selector at all.
    fn offers_view(&self, mode: ViewMode) -> bool {
        let Some(completed) = &self.completed else {
            return false;
        };
        if completed.preview.binary.is_some() {
            return false;
        }
        if self.event_stream {
            return matches!(mode, ViewMode::Frames | ViewMode::Raw);
        }
        if !self.looks_json() {
            return mode == ViewMode::Raw;
        }
        match mode {
            ViewMode::Pretty | ViewMode::Tree | ViewMode::Raw => true,
            ViewMode::Table => self.offers_table(),
            ViewMode::Frames => false,
        }
    }

    /// Installs the callback invoked when the user selects a section or view.
    pub fn set_on_position_change(
        &mut self,
        handler: impl Fn(ResponseSection, Option<ViewMode>, &mut App) + 'static,
    ) {
        self.on_position_change = Some(Box::new(handler));
    }

    /// Reports a user change to whoever remembers positions.
    fn emit_position_change(&self, view: Option<ViewMode>, cx: &mut Context<Self>) {
        if let Some(handler) = self.on_position_change.as_ref() {
            handler(self.section, view, cx);
        }
    }

    /// Marks the active body source as changed and rescans it for the current
    /// query. A view with no source (Tree, Table) keeps the query but presents
    /// no matches until a text view returns.
    fn body_source_changed(&mut self, cx: &mut Context<Self>) {
        self.body_generation = self.body_generation.wrapping_add(1);
        self.schedule_body_scan(cx);
    }

    fn set_search(&mut self, text: String, cx: &mut Context<Self>) {
        if self.search != text {
            self.search = text;
            cx.notify();
        }
    }

    /// The display rows the active text view is showing. Test-only.
    #[cfg(test)]
    fn active_code_lines(&self) -> Option<Rc<CodeLines>> {
        match self.mode {
            ViewMode::Pretty => self
                .parsed_body()
                .map(|parsed| self.pretty_display_lines(parsed)),
            ViewMode::Raw => Some(self.raw_display_lines()),
            ViewMode::Frames => self.frames_lines(),
            ViewMode::Tree | ViewMode::Table => None,
        }
    }

    /// The scroll handle of the list presenting the body, together with the
    /// view that list belongs to. States without a horizontally scrolling list
    /// (Headers, empty, parsing, Tree) have no handle.
    fn active_hscroll(&self) -> Option<(ScrollTarget, UniformListScrollHandle)> {
        if let Some(stream) = &self.streaming {
            if self.section != ResponseSection::Body || stream.body.is_empty() {
                return None;
            }
            if stream.view == ViewMode::Frames && stream.frames.is_some() {
                return Some((ScrollTarget::StreamingFrames, stream.frames_scroll.clone()));
            }
            return Some((ScrollTarget::Streaming, stream.scroll.clone()));
        }
        let completed = self.completed.as_ref()?;
        if self.section != ResponseSection::Body
            || completed.body.is_empty()
            || matches!(self.parsed, ParsedState::Parsing)
            || matches!(self.frames, FramesState::Preparing)
        {
            return None;
        }
        if completed.preview.binary.is_some() {
            return self
                .binary_as_text
                .then(|| (ScrollTarget::BinaryText, self.binary_text_scroll.clone()));
        }
        match (self.mode, self.parsed_body()) {
            (ViewMode::Pretty, Some(_)) => Some((ScrollTarget::Pretty, self.pretty_scroll.clone())),
            (ViewMode::Frames, _) => self
                .frames_body()
                .map(|_| (ScrollTarget::Frames, self.frames_scroll.clone())),
            // A filtered tree with no matches renders no list, so the handle's
            // stale metrics must not leave a bar floating over the notice.
            (ViewMode::Tree, Some(_)) if self.tree_rows().is_some_and(|rows| !rows.is_empty()) => {
                Some((ScrollTarget::Tree, self.tree_scroll.clone()))
            }
            (ViewMode::Tree, _) => None,
            (ViewMode::Table, Some(parsed)) if parsed.table.is_some() => {
                Some((ScrollTarget::Table, self.table_scroll.clone()))
            }
            // The Table mode falls back to raw text when no model exists.
            _ => Some((ScrollTarget::Raw, self.raw_scroll.clone())),
        }
    }

    /// Display rows for one code view. Table has none: it is a grid of cells,
    /// not text.
    fn code_lines_for(&self, target: ScrollTarget) -> Option<Rc<CodeLines>> {
        match target {
            ScrollTarget::Pretty => self
                .parsed_body()
                .map(|parsed| self.pretty_display_lines(parsed)),
            ScrollTarget::Raw => Some(self.raw_display_lines()),
            ScrollTarget::Frames => self.frames_lines(),
            ScrollTarget::Streaming => self.streaming.as_ref().map(|stream| stream.lines.clone()),
            ScrollTarget::StreamingFrames => self
                .streaming
                .as_ref()
                .and_then(|stream| stream.frames.as_ref())
                .map(|frames| frames.lines()),
            ScrollTarget::BinaryText => Some(self.binary_display_lines()),
            ScrollTarget::Table | ScrollTarget::Tree => None,
        }
    }

    /// The list scroll handle for one target.
    fn scroll_for(&self, target: ScrollTarget) -> Option<UniformListScrollHandle> {
        match target {
            ScrollTarget::Pretty => Some(self.pretty_scroll.clone()),
            ScrollTarget::Raw => Some(self.raw_scroll.clone()),
            ScrollTarget::Frames => Some(self.frames_scroll.clone()),
            ScrollTarget::Table => Some(self.table_scroll.clone()),
            ScrollTarget::Tree => Some(self.tree_scroll.clone()),
            ScrollTarget::Streaming => self.streaming.as_ref().map(|stream| stream.scroll.clone()),
            ScrollTarget::StreamingFrames => self
                .streaming
                .as_ref()
                .map(|stream| stream.frames_scroll.clone()),
            ScrollTarget::BinaryText => Some(self.binary_text_scroll.clone()),
        }
    }

    /// Reads the active list's measured overflow on both axes after layout and
    /// repaints only when either scrollbar's presence or geometry changed. The
    /// first frame after a body appears has no scroll state yet, so the bars
    /// show one frame later.
    fn refresh_scrollbars(&mut self, cx: &mut Context<Self>) {
        let measured = self.active_hscroll().map(|(target, scroll)| {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (target, base.bounds().size, base.max_offset())
        });
        let next_h = match measured {
            Some((target, viewport, max)) if viewport.width > px(0.) && max.width > px(0.) => {
                Some(HScrollMetrics {
                    target,
                    viewport: viewport.width,
                    max: max.width,
                })
            }
            _ => None,
        };
        let next_v = match measured {
            Some((target, viewport, max)) if viewport.height > px(0.) && max.height > px(0.) => {
                Some(VScrollMetrics {
                    target,
                    viewport: viewport.height,
                    max: max.height,
                })
            }
            _ => None,
        };
        // Wrapping has no overflow to report, so the refresh also records the
        // text list's width; a resize repaints so the next render re-splits
        // the rows at the new width.
        let wrap_width = match measured {
            Some((
                ScrollTarget::Pretty | ScrollTarget::Raw | ScrollTarget::BinaryText,
                viewport,
                _,
            )) if viewport.width > px(0.) => Some(viewport.width),
            _ => self.wrap_width,
        };
        let width_changed = self.wrap_long_lines && wrap_width != self.wrap_width;
        self.wrap_width = wrap_width;
        if self.hscroll != next_h || self.vscroll != next_v || width_changed {
            self.hscroll = next_h;
            self.vscroll = next_v;
            cx.notify();
        }
    }

    /// The horizontal scrollbar for one body list, or `None` while the content
    /// fits. The thumb reflects the visible share and the current offset;
    /// pressing the track centers the thumb under the pointer, and dragging the
    /// thumb keeps it under the pointer through `on_drag`.
    fn hscrollbar(
        &self,
        target: ScrollTarget,
        scroll: &UniformListScrollHandle,
        viewer: Entity<ResponseViewer>,
    ) -> Option<AnyElement> {
        // Wrapped rows fit the viewport by construction, so the Pretty and Raw
        // views offer no horizontal bar while wrapping is on. Table keeps its
        // own bar because its columns do not wrap.
        if self.wrap_long_lines
            && matches!(
                target,
                ScrollTarget::Pretty | ScrollTarget::Raw | ScrollTarget::BinaryText
            )
        {
            return None;
        }
        let metrics = self.hscroll.filter(|metrics| metrics.target == target)?;
        let viewport = metrics.viewport;
        let max = metrics.max;
        let (offset, origin) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (-base.offset().x, base.bounds().origin.x)
        };

        let press_scroll = scroll.clone();
        let press_viewer = viewer.clone();
        // A press on the thumb records where the drag began and the offset it
        // started from, so the first move already maps from the press point.
        // It also replaces any earlier drag's state, so a drag that ended
        // without a mouse-up cannot move the next one.
        let down_scroll = scroll.clone();
        let down_viewer = viewer;
        scrollbar(
            ScrollbarSpec {
                id: SharedString::from("response-hscroll"),
                axis: ScrollbarAxis::Horizontal,
                viewport,
                max,
                offset,
                origin,
                payload: HScrollDrag { target },
            },
            move |magnitude, cx| {
                let state = press_scroll.0.borrow();
                let y = state.base_handle.offset().y;
                state.base_handle.set_offset(point(-magnitude, y));
                drop(state);
                press_viewer.update(cx, |_, cx| cx.notify());
            },
            move |event: &MouseDownEvent, cx: &mut App| {
                let offset = {
                    let state = down_scroll.0.borrow();
                    state.base_handle.offset()
                };
                down_viewer.update(cx, |viewer, _| {
                    viewer.hscroll_drag = Some(HScrollDragState {
                        target,
                        start_x: event.position.x,
                        start_offset: offset.x,
                    });
                });
            },
        )
        .map(|bar| bar.into_any_element())
    }

    /// Wraps a body element so the vertical bar can float over its trailing
    /// edge without taking part in the body's layout. The wrapper is the body's
    /// own flex box, so a code list or a scrolling card fills it exactly as it
    /// filled the viewport before.
    fn with_vscrollbar(&self, body: AnyElement, viewer: Entity<ResponseViewer>) -> AnyElement {
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body)
            .children(self.vscrollbar(viewer))
            .into_any_element()
    }

    /// The vertical scrollbar for the active body list, or `None` while the
    /// content fits. The track is as tall as the list's measured viewport and
    /// starts at the code body's top inset, so it stops above the horizontal
    /// bar. The thumb reflects the visible share and the current offset;
    /// pressing the track centers the thumb under the pointer, and dragging
    /// the thumb keeps it under the pointer through `on_drag`.
    fn vscrollbar(&self, viewer: Entity<ResponseViewer>) -> Option<AnyElement> {
        let (target, scroll) = self.active_hscroll()?;
        let metrics = self.vscroll.filter(|metrics| metrics.target == target)?;
        let viewport = metrics.viewport;
        let max = metrics.max;
        let (offset, origin) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (-base.offset().y, base.bounds().origin.y)
        };

        let press_scroll = scroll.clone();
        let press_viewer = viewer.clone();
        // A press on the thumb records where the drag began and the offset it
        // started from, so the first move already maps from the press point.
        // It also replaces any earlier drag's state, so a drag that ended
        // without a mouse-up cannot move the next one.
        let down_scroll = scroll.clone();
        let down_viewer = viewer;
        scrollbar(
            ScrollbarSpec {
                id: SharedString::from("response-vscroll"),
                axis: ScrollbarAxis::Vertical,
                viewport,
                max,
                offset,
                origin,
                payload: VScrollDrag { target },
            },
            move |magnitude, cx| {
                let state = press_scroll.0.borrow();
                let x = state.base_handle.offset().x;
                state.base_handle.set_offset(point(x, -magnitude));
                drop(state);
                press_viewer.update(cx, |_, cx| cx.notify());
            },
            move |event: &MouseDownEvent, cx: &mut App| {
                let offset = {
                    let state = down_scroll.0.borrow();
                    state.base_handle.offset()
                };
                down_viewer.update(cx, |viewer, _| {
                    viewer.vscroll_drag = Some(VScrollDragState {
                        target,
                        start_y: event.position.y,
                        start_offset: offset.y,
                    });
                });
            },
        )
        .map(|bar| {
            bar.absolute()
                .top(space::S4)
                .right(space::S4)
                .into_any_element()
        })
    }

    /// Turns thumb movement into a horizontal offset. `on_drag` keeps the moves
    /// arriving after the pointer leaves the 8 px strip. The thumb travels
    /// `travel` pixels while the body travels `max`, so one pointer pixel is
    /// `max / travel` content pixels and the thumb stays under the pointer.
    /// The body offset is negative and grows toward its end, so moving the
    /// pointer right subtracts from it.
    fn drag_hscroll(
        &mut self,
        event: &DragMoveEvent<HScrollDrag>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let drag_target = event.drag(cx).target;
        let Some((target, scroll)) = self.active_hscroll() else {
            return;
        };
        if target != drag_target {
            return;
        }
        let Some(metrics) = self.hscroll.filter(|metrics| metrics.target == target) else {
            return;
        };
        let Some((_, travel)) = scrollbar_thumb(metrics.viewport, metrics.max) else {
            return;
        };
        let x = event.event.position.x;
        let (offset, max) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (base.offset(), base.max_offset().width)
        };
        if max <= px(0.) {
            return;
        }
        let state = match self.hscroll_drag {
            Some(state) if state.target == target => state,
            // The drag only begins from a thumb press, which records the
            // origin; a move without one has nothing to map from.
            _ => return,
        };
        let scale = f32::from(max) / f32::from(travel);
        let next = (state.start_offset - (x - state.start_x) * scale).clamp(-max, px(0.));
        if next != offset.x {
            scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(next, offset.y));
            cx.notify();
        }
    }

    /// Turns vertical thumb movement into a vertical offset, mirroring
    /// [`Self::drag_hscroll`]. The offset is stored on the same axis the wheel
    /// uses, so the thumb follows both gestures without a metric change.
    fn drag_vscroll(
        &mut self,
        event: &DragMoveEvent<VScrollDrag>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let drag_target = event.drag(cx).target;
        let Some((target, scroll)) = self.active_hscroll() else {
            return;
        };
        if target != drag_target {
            return;
        }
        let Some(metrics) = self.vscroll.filter(|metrics| metrics.target == target) else {
            return;
        };
        let Some((_, travel)) = scrollbar_thumb(metrics.viewport, metrics.max) else {
            return;
        };
        let y = event.event.position.y;
        let (offset, max) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (base.offset(), base.max_offset().height)
        };
        if max <= px(0.) {
            return;
        }
        let state = match self.vscroll_drag {
            Some(state) if state.target == target => state,
            // The drag only begins from a thumb press, which records the
            // origin; a move without one has nothing to map from.
            _ => return,
        };
        let scale = f32::from(max) / f32::from(travel);
        let next = (state.start_offset - (y - state.start_y) * scale).clamp(-max, px(0.));
        if next != offset.y {
            scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(offset.x, next));
            cx.notify();
        }
    }

    /// A vertical wheel moves the body horizontally when the width alone
    /// overflows. gpui suppresses its own fallback because a list always sets
    /// vertical scrolling, so a short wide body would otherwise be stuck.
    fn wheel_hscroll(
        &mut self,
        event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, scroll)) = self.active_hscroll() else {
            return;
        };
        if self.wrap_long_lines
            && matches!(
                target,
                ScrollTarget::Pretty | ScrollTarget::Raw | ScrollTarget::BinaryText
            )
        {
            return;
        }
        if self.hscroll.map(|metrics| metrics.target) != Some(target) {
            return;
        }
        let delta = event.delta.pixel_delta(window.line_height());
        if delta.x != px(0.) || delta.y == px(0.) {
            return;
        }
        let (offset, max) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (base.offset(), base.max_offset())
        };
        if max.height > px(0.) || max.width <= px(0.) {
            return;
        }
        // Match gpui's own axis fallback: add the vertical delta to x.
        let next = (offset.x + delta.y).clamp(-max.width, px(0.));
        if next != offset.x {
            scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(next, offset.y));
            cx.notify();
        }
    }

    /// The byte under `position` in `target`'s list, mapped through the list's
    /// laid-out bounds and scroll offset.
    fn body_offset_at(
        &self,
        target: ScrollTarget,
        position: Point<Pixels>,
        window: &mut Window,
    ) -> Option<usize> {
        let lines = self.code_lines_for(target)?;
        let scroll = self.scroll_for(target)?;
        let (bounds, offset) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (base.bounds(), base.offset())
        };
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return None;
        }
        let gutter = lines.gutter_width(window);
        Some(offset_for_point(
            &lines, bounds, offset, position, gutter, window,
        ))
    }

    /// The display row under `position` in `target`'s list, mapped through the
    /// list's laid-out bounds and scroll offset. A press outside the row area
    /// clamps to the nearest row.
    fn body_row_at(&self, target: ScrollTarget, position: Point<Pixels>) -> Option<usize> {
        let lines = self.code_lines_for(target)?;
        let rows = lines.row_count();
        if rows == 0 {
            return None;
        }
        let scroll = self.scroll_for(target)?;
        let (bounds, offset) = {
            let state = scroll.0.borrow();
            let base = &state.base_handle;
            (base.bounds(), base.offset())
        };
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return None;
        }
        let row_height = resolve_type_role(type_role::CODE).line_height();
        let y = (position.y - bounds.top() - offset.y).max(px(0.));
        Some(((y / row_height).floor() as usize).min(rows - 1))
    }

    /// Focuses the body and starts a selection at `offset`. Replacing the
    /// earlier selection is what makes a new press a new selection.
    ///
    /// The click count picks the granularity, except in the Frames views:
    /// their click expands or collapses a frame, so their gestures stay
    /// character-wise and a double click selects nothing there.
    fn begin_body_selection(
        &mut self,
        target: ScrollTarget,
        offset: usize,
        click_count: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.body_focus);
        let granularity = match target {
            ScrollTarget::Frames | ScrollTarget::StreamingFrames => Granularity::Char,
            _ => Granularity::for_click_count(click_count),
        };
        let Some(lines) = self.code_lines_for(target) else {
            self.selection = None;
            self.selection_anchor = None;
            self.selection_drag = None;
            cx.notify();
            return;
        };
        let offset = offset.min(lines.text().len());
        // Frames reserve a click for expanding or collapsing a frame, so a
        // Shift-click there still opens the frame instead of extending.
        let anchor = self
            .selection_anchor
            .filter(|(anchor_target, _)| *anchor_target == target)
            .map(|(_, offset)| offset);
        if shift
            && !matches!(target, ScrollTarget::Frames | ScrollTarget::StreamingFrames)
            && let Some(anchor) = anchor
        {
            let anchor = anchor.min(lines.text().len());
            let range = anchor.min(offset)..anchor.max(offset);
            self.selection = (!range.is_empty()).then_some(BodySelection { target, range });
            // A drag after the shift continues by character from the anchor,
            // the same way it would have from the original press.
            let drag = Drag::new(Granularity::Char, lines.text(), anchor);
            self.selection_drag = Some(SelectionDrag { target, drag });
            cx.notify();
            return;
        }
        let drag = Drag::new(granularity, lines.text(), offset);
        let range = drag.anchor();
        self.selection_anchor = Some((target, offset));
        self.selection = (!range.is_empty()).then_some(BodySelection { target, range });
        self.selection_drag = Some(SelectionDrag { target, drag });
        cx.notify();
    }

    /// Selects the whole presented text of the Pretty or Raw view and gives
    /// the body focus so Copy acts on it.
    fn select_all_body(&mut self, _: &SelectAllBody, window: &mut Window, cx: &mut Context<Self>) {
        self.select_all_body_text(window, cx);
    }

    fn select_all_body_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, _)) = self.active_hscroll() else {
            return;
        };
        if !matches!(
            target,
            ScrollTarget::Pretty | ScrollTarget::Raw | ScrollTarget::BinaryText
        ) {
            return;
        }
        let Some(lines) = self.code_lines_for(target) else {
            return;
        };
        window.focus(&self.body_focus);
        self.selection_anchor = Some((target, 0));
        self.selection = Some(BodySelection {
            target,
            range: 0..lines.text().len(),
        });
        self.selection_drag = None;
        cx.notify();
    }

    /// Extends the selection to the byte under a pointer move. A pointer
    /// outside the list scrolls it toward the pointer first, so the bytes it
    /// passes over are the ones selected.
    fn extend_body_selection(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.selection_drag.clone() else {
            return;
        };
        let Some(scroll) = self.scroll_for(drag.target) else {
            return;
        };
        let scrolled = scroll_drag_into_view(&scroll, position);
        let Some(offset) = self.body_offset_at(drag.target, position, window) else {
            return;
        };
        let Some(lines) = self.code_lines_for(drag.target) else {
            return;
        };
        let (range, _reversed) = drag.drag.extend(lines.text(), offset);
        let selection = (!range.is_empty()).then_some(BodySelection {
            target: drag.target,
            range,
        });
        if self.selection != selection {
            self.selection = selection;
            cx.notify();
        } else if scrolled {
            cx.notify();
        }
    }

    /// Ends a drag. The selection stays, so it can be copied after release. A
    /// press and release without a drag is a click, which expands or collapses
    /// the frame under the pointer in a Frames view.
    fn end_body_selection(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let click = self.selection.is_none();
        let target = self.selection_drag.take().map(|drag| drag.target);
        if click
            && let Some(target @ (ScrollTarget::Frames | ScrollTarget::StreamingFrames)) = target
            && let Some(row) = self.body_row_at(target, position)
        {
            self.toggle_frame_at_row(target, row, cx);
        }
    }

    /// Expands or collapses the frame a display row belongs to.
    fn toggle_frame_at_row(&mut self, target: ScrollTarget, row: usize, cx: &mut Context<Self>) {
        let index = match target {
            ScrollTarget::Frames => self.frames_body().and_then(|frames| frames.row_frame(row)),
            ScrollTarget::StreamingFrames => self
                .streaming
                .as_ref()
                .and_then(|stream| stream.frames.as_ref())
                .and_then(|frames| frames.row_frame(row)),
            _ => None,
        };
        let Some(index) = index else {
            return;
        };
        let changed = match target {
            ScrollTarget::Frames => match &mut self.frames {
                FramesState::Ready(frames) => frames.toggle(index),
                FramesState::Unbuilt | FramesState::Preparing => false,
            },
            ScrollTarget::StreamingFrames => self
                .streaming
                .as_mut()
                .and_then(|stream| stream.frames.as_mut())
                .is_some_and(|frames| frames.toggle(index)),
            _ => false,
        };
        if changed {
            self.clear_body_selection();
            // Opening a frame rewrites the completed rows and moves every row
            // after it, so the search scans the new text; the install keeps the
            // position on the same ordinal match rather than on a moved row.
            if target == ScrollTarget::Frames {
                self.body_source_changed(cx);
            } else {
                cx.notify();
            }
        }
    }

    fn clear_body_selection(&mut self) {
        self.selection = None;
        self.selection_anchor = None;
        self.selection_drag = None;
        self.body_menu = None;
        // A capture card describes a value from this selection or view; once
        // either is gone the card would save a value from nowhere.
        self.capture = None;
    }

    /// Copies the selected body text while the body has focus. Line numbers
    /// are chrome and never enter the selection.
    fn copy_selection(&mut self, _: &CopySelection, _window: &mut Window, cx: &mut Context<Self>) {
        self.copy_selection_text(cx);
    }

    fn copy_selection_text(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let Some(lines) = self.code_lines_for(selection.target) else {
            return;
        };
        let text = &lines.text()[selection.range.clone()];
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        }
    }

    /// The role family of the request this response belongs to.
    fn roles(&self) -> theme::AccentRoles {
        theme::accent_roles(theme::http_method(self.method))
    }

    /// The selection and pointer plumbing one code view gets. The callbacks
    /// update this viewer, so the view itself holds no selection state.
    fn code_interaction(
        &self,
        target: ScrollTarget,
        viewer: Entity<ResponseViewer>,
        focused: bool,
    ) -> CodeInteraction {
        let press_viewer = viewer.clone();
        let move_viewer = viewer.clone();
        let right_press_viewer = viewer.clone();
        let up_viewer = viewer;
        // Only the completed text of the Pretty and Raw views offers the body
        // menu. Frames, the parsed Tree and Table models, the binary-as-text
        // fallback, and an in-flight stream keep their right-click behavior.
        let on_right_press = if matches!(target, ScrollTarget::Pretty | ScrollTarget::Raw)
            && self.streaming.is_none()
            && self
                .completed
                .as_ref()
                .is_some_and(|completed| completed.preview.binary.is_none())
        {
            let hook: CodeRightPress = Rc::new(
                move |event: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                    let position = event.position;
                    right_press_viewer.update(cx, |viewer, cx| {
                        viewer.open_body_menu(position, window, cx);
                    });
                },
            );
            Some(hook)
        } else {
            None
        };
        // The caret and the wash share the request's method hue, so the body
        // reads as part of the same request as the fields that sent it.
        let accent = theme::http_method(self.method);
        let roles = theme::accent_roles(accent);
        // A press with no drag selects nothing, so the wash cannot show where
        // the anchor is. A caret at that byte gives the click its feedback, and
        // a later Shift-click visibly extends from it. Frames reserve a click
        // for expanding a frame and never extend by Shift, so they get none.
        let caret = (focused && self.selection.is_none())
            .then_some(self.selection_anchor.as_ref())
            .flatten()
            .filter(|(anchor_target, _)| *anchor_target == target)
            .filter(|_| !matches!(target, ScrollTarget::Frames | ScrollTarget::StreamingFrames))
            .map(|(_, offset)| (*offset, accent));
        CodeInteraction {
            focus: self.body_focus.clone(),
            selection: self
                .selection
                .as_ref()
                .filter(|selection| selection.target == target)
                .map(|selection| (selection.range.clone(), roles.selection_wash())),
            caret,
            on_press: Rc::new(move |offset, click_count, shift, window, cx| {
                press_viewer.update(cx, |viewer, cx| {
                    viewer.begin_body_selection(target, offset, click_count, shift, window, cx);
                });
            }),
            on_move: Rc::new(move |event: &MouseMoveEvent, window, cx| {
                move_viewer.update(cx, |viewer, cx| {
                    viewer.extend_body_selection(event.position, window, cx);
                });
            }),
            on_up: Rc::new(move |event: &MouseUpEvent, cx| {
                let position = event.position;
                up_viewer.update(cx, |viewer, cx| {
                    viewer.end_body_selection(position, cx);
                });
            }),
            on_right_press,
        }
    }

    /// Opens the body menu at a right press. The entries are resolved before
    /// clamping so the first painted frame already fits the window, and the
    /// menu takes focus so `Escape` can close it. Nothing about the selection,
    /// caret, scroll, or view changes here.
    fn open_body_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.body_menu_entries(cx.entity().downgrade());
        let size = context_menu::size(&entries);
        let position = context_menu::clamped_position(position, size, window.viewport_size());
        self.body_menu = Some(position);
        window.focus(&self.body_menu_focus);
        cx.notify();
    }

    /// Closes the body menu without touching the selection, so a right press
    /// that moves it or an outside click leaves the text as it was.
    fn close_body_menu(&mut self, cx: &mut Context<Self>) {
        if self.body_menu.is_some() {
            self.body_menu = None;
            cx.notify();
        }
    }

    /// Opens the card for the body selection at the menu's stored position.
    /// The selected text collapses to one line; the card notes when breaks
    /// were lost because the saved value is a single placeholder.
    fn open_selection_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(anchor) = self.body_menu else {
            return;
        };
        let Some(selection) = &self.selection else {
            return;
        };
        let Some(lines) = self.code_lines_for(selection.target) else {
            return;
        };
        let (value, collapsed_breaks) =
            collapse_capture_value(&lines.text()[selection.range.clone()]);
        let view = match selection.target {
            ScrollTarget::Pretty => ViewMode::Pretty,
            ScrollTarget::Raw => ViewMode::Raw,
            _ => self.mode,
        };
        self.open_capture_card(
            CaptureSource::Selection { view },
            anchor,
            String::new(),
            value,
            collapsed_breaks,
            window,
            cx,
        );
    }

    /// The entries the menu offers in the viewer's current state. Copy
    /// Selection is offered only with a selection; Save Body… only when the
    /// response has a save. Unavailable actions are omitted rather than dimmed.
    fn body_menu_entries(&self, viewer: WeakEntity<ResponseViewer>) -> Vec<ContextMenuEntry> {
        let mut entries = Vec::new();
        if self.selection.is_some() {
            let copy_viewer = viewer.clone();
            entries.push(
                ContextMenuItem::new(
                    "response-menu-copy-selection",
                    i18n::t(Key::ResponseCopySelection),
                    true,
                    move |window, cx| {
                        let Some(viewer) = copy_viewer.upgrade() else {
                            return;
                        };
                        viewer.update(cx, |viewer, cx| {
                            viewer.close_body_menu(cx);
                            viewer.copy_selection_text(cx);
                            window.focus(&viewer.body_focus);
                        });
                    },
                )
                .into(),
            );
            let save_variable_viewer = viewer.clone();
            entries.push(
                ContextMenuItem::new(
                    "response-menu-save-variable",
                    i18n::t(Key::ResponseSaveAsVariable),
                    true,
                    move |window, cx| {
                        let Some(viewer) = save_variable_viewer.upgrade() else {
                            return;
                        };
                        viewer.update(cx, |viewer, cx| {
                            viewer.open_selection_capture(window, cx);
                        });
                    },
                )
                .into(),
            );
        }
        let copy_body_viewer = viewer.clone();
        entries.push(
            ContextMenuItem::new(
                "response-menu-copy-body",
                i18n::t(Key::ResponseCopyBody),
                true,
                move |_, cx| {
                    let Some(viewer) = copy_body_viewer.upgrade() else {
                        return;
                    };
                    viewer.update(cx, |viewer, cx| {
                        viewer.close_body_menu(cx);
                        viewer.copy_body(cx);
                    });
                },
            )
            .into(),
        );
        let select_all_viewer = viewer.clone();
        entries.push(
            ContextMenuItem::new(
                "response-menu-select-all",
                i18n::t(Key::ActionSelectAll),
                true,
                move |window, cx| {
                    let Some(viewer) = select_all_viewer.upgrade() else {
                        return;
                    };
                    viewer.update(cx, |viewer, cx| {
                        viewer.close_body_menu(cx);
                        viewer.select_all_body_text(window, cx);
                    });
                },
            )
            .into(),
        );
        let find_viewer = viewer.clone();
        entries.push(
            ContextMenuItem::new(
                "response-menu-find",
                i18n::t(Key::ResponseFindInBody),
                true,
                move |window, cx| {
                    let Some(viewer) = find_viewer.upgrade() else {
                        return;
                    };
                    viewer.update(cx, |viewer, cx| {
                        viewer.close_body_menu(cx);
                        viewer.open_find(window, cx);
                    });
                },
            )
            .into(),
        );
        if self.save_target().is_some() {
            let save_viewer = viewer;
            entries.push(ContextMenuEntry::Separator);
            entries.push(
                ContextMenuItem::new(
                    "response-menu-save",
                    i18n::t(Key::ResponseSaveBody),
                    true,
                    move |_, cx| {
                        let Some(viewer) = save_viewer.upgrade() else {
                            return;
                        };
                        viewer.update(cx, |viewer, cx| {
                            viewer.close_body_menu(cx);
                            viewer.save_body(cx);
                        });
                    },
                )
                .into(),
            );
        }
        entries
    }

    /// Paints the body menu at its stored position, above the body's clip.
    fn render_body_menu(&self, viewer: Entity<ResponseViewer>) -> Option<AnyElement> {
        let position = self.body_menu?;
        let entries = self.body_menu_entries(viewer.downgrade());
        let dismiss_viewer = viewer.downgrade();
        let panel = context_menu::panel(&entries, move |_, cx| {
            if let Some(viewer) = dismiss_viewer.upgrade() {
                viewer.update(cx, |viewer, cx| viewer.close_body_menu(cx));
            }
        });
        let escape_viewer = viewer.downgrade();
        let wrapper = div()
            .key_context("ResponseBodyMenu")
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if let Some(viewer) = escape_viewer.upgrade() {
                        viewer.update(cx, |viewer, cx| {
                            viewer.close_body_menu(cx);
                            window.focus(&viewer.body_focus);
                        });
                    }
                }
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .track_focus(&self.body_menu_focus)
            .child(panel);
        Some(context_menu::overlay(position, wrapper.into_any_element()))
    }

    fn set_body_query(&mut self, text: String, cx: &mut Context<Self>) {
        if self.body_query == text {
            return;
        }
        self.body_query = text;
        self.body_current = None;
        self.schedule_body_scan(cx);
    }

    /// The unwrapped source of the active body view. Search scans this so its
    /// count does not depend on wrapping.
    fn active_source_lines(&self) -> Option<Rc<CodeLines>> {
        match self.mode {
            ViewMode::Pretty => self.parsed_body().map(|parsed| parsed.pretty.clone()),
            ViewMode::Raw => Some(self.raw_lines.clone()),
            ViewMode::Frames => self.frames_lines(),
            ViewMode::Tree | ViewMode::Table => None,
        }
    }

    /// Starts a background scan of the active source for the current query.
    /// The previous matches are dropped immediately: they described a source
    /// or query the view no longer shows. Results from superseded scans are
    /// discarded by the query and body generations.
    fn schedule_body_scan(&mut self, cx: &mut Context<Self>) {
        self.body_query_generation = self.body_query_generation.wrapping_add(1);
        self.body_scan_task = None;
        self.body_matches = Arc::new(Vec::new());
        self.body_matches_truncated = false;
        if self.body_query.is_empty() {
            self.body_current = None;
            cx.notify();
            return;
        }
        // A binary body has no text to search, and Find is not offered.
        if self
            .completed
            .as_ref()
            .is_some_and(|completed| completed.preview.binary.is_some())
        {
            self.body_current = None;
            cx.notify();
            return;
        }
        let Some(lines) = self.active_source_lines() else {
            // A view with no text (Tree, Table) keeps the query but presents no
            // matches from another view.
            cx.notify();
            return;
        };
        let text = lines.shared_text();
        let physical_lines = lines.physical_line_ranges();
        let query = self.body_query.clone();
        let query_generation = self.body_query_generation;
        let body_generation = self.body_generation;
        #[cfg(debug_assertions)]
        {
            self.body_scans_started = self.body_scans_started.wrapping_add(1);
        }
        self.body_scan_task = Some(cx.spawn(async move |this, cx| {
            let matches = cx
                .background_spawn(async move {
                    scan_matches(&text, &physical_lines, &query, BODY_MATCH_LIMIT)
                })
                .await;
            let _ = this.update(cx, |viewer, cx| {
                viewer.install_body_matches(query_generation, body_generation, matches, cx);
            });
        }));
        cx.notify();
    }

    /// Installs a scan only while its query and source are still current.
    fn install_body_matches(
        &mut self,
        query_generation: u64,
        body_generation: u64,
        matches: MatchInstances,
        cx: &mut Context<Self>,
    ) {
        if query_generation != self.body_query_generation || body_generation != self.body_generation
        {
            return;
        }
        self.body_scan_task = None;
        self.body_matches = Arc::new(matches.matches);
        self.body_matches_truncated = matches.truncated;
        if self.body_matches.is_empty() {
            self.body_current = None;
        } else {
            let current = self
                .body_current
                .unwrap_or(0)
                .min(self.body_matches.len() - 1);
            self.body_current = Some(current);
            self.scroll_to_body_match();
        }
        cx.notify();
    }

    /// Moves the current match by `delta`, wrapping at both ends.
    fn advance_body_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.body_matches.len();
        if count == 0 {
            return;
        }
        let current = self.body_current.unwrap_or(0) as isize;
        self.body_current = Some((current + delta).rem_euclid(count as isize) as usize);
        self.scroll_to_body_match();
        cx.notify();
    }

    fn current_body_match(&self) -> Option<MatchInstance> {
        self.body_current
            .and_then(|current| self.body_matches.get(current).copied())
    }

    /// The display row currently showing the current match. The match is a
    /// source offset, so it maps onto whichever rows the active view paints,
    /// wrapped or not.
    fn current_body_row(&self) -> Option<usize> {
        let matched = self.current_body_match()?;
        let lines = match self.mode {
            ViewMode::Pretty => self
                .parsed_body()
                .map(|parsed| self.pretty_display_lines(parsed)),
            ViewMode::Raw => Some(self.raw_display_lines()),
            ViewMode::Frames => self.frames_lines(),
            ViewMode::Tree | ViewMode::Table => None,
        }?;
        lines.row_for_offset(matched.offset)
    }

    fn scroll_to_body_match(&self) {
        let Some(row) = self.current_body_row() else {
            return;
        };
        match self.mode {
            ViewMode::Pretty => self
                .pretty_scroll
                .scroll_to_item(row, gpui::ScrollStrategy::Center),
            ViewMode::Raw => self
                .raw_scroll
                .scroll_to_item(row, gpui::ScrollStrategy::Center),
            ViewMode::Frames => self
                .frames_scroll
                .scroll_to_item(row, gpui::ScrollStrategy::Center),
            ViewMode::Tree | ViewMode::Table => {}
        }
    }

    /// Match-count label for the body search: the current position and the
    /// total number of occurrences, the no-match state, or nothing before a
    /// query is typed. A capped scan reports the cap with a `+` rather than a
    /// misleading total.
    fn body_match_label(&self) -> String {
        if self.body_query.is_empty() {
            return String::new();
        }
        if self.body_matches.is_empty() {
            return i18n::t(Key::CommonNoMatches).to_owned();
        }
        let current = self.body_current.unwrap_or(0) + 1;
        let total = if self.body_matches_truncated {
            // `BODY_MATCH_LIMIT` is 10,000; the cap reads as "10,000+".
            "10,000+".to_owned()
        } else {
            self.body_matches.len().to_string()
        };
        i18n::msg(MessageKey::MatchCounter, &[&current, &total])
    }

    /// Summons the find widget for the active view and focuses it. The shell's
    /// Ctrl+F binding calls this. The widget floats over the body, so summoning
    /// it reflows nothing.
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A binary body has no text to search.
        if self
            .completed
            .as_ref()
            .is_some_and(|completed| completed.preview.binary.is_some())
        {
            return;
        }
        let focus = match self.mode {
            ViewMode::Pretty | ViewMode::Raw if self.completed.is_some() => {
                self.body_search.read(cx).focus_handle().clone()
            }
            ViewMode::Frames if self.frames_lines().is_some() => {
                self.body_search.read(cx).focus_handle().clone()
            }
            ViewMode::Tree if self.parsed_body().is_some() => {
                self.tree_search.read(cx).focus_handle().clone()
            }
            // Table has no text to search, and a response that has not arrived
            // has nothing to find in.
            _ => return,
        };
        if self.section != ResponseSection::Body {
            self.section = ResponseSection::Body;
        }
        self.find_open = true;
        window.focus(&focus);
        cx.notify();
    }

    /// Hides the active find field and drops its query, so a reopened field
    /// never filters against text the user can no longer see.
    fn close_find(&mut self, cx: &mut Context<Self>) {
        if !self.find_open {
            return;
        }
        self.find_open = false;
        match self.mode {
            ViewMode::Tree => self.clear_tree_search(cx),
            _ => self.clear_body_search(cx),
        }
        cx.notify();
    }

    fn clear_tree_search(&mut self, cx: &mut Context<Self>) {
        if self.search.is_empty() {
            return;
        }
        self.search.clear();
        self.tree_search.update(cx, |input, cx| {
            input.set_content_quiet("");
            cx.notify();
        });
    }

    fn clear_body_search(&mut self, cx: &mut Context<Self>) {
        if self.body_query.is_empty() && self.body_matches.is_empty() && self.body_current.is_none()
        {
            return;
        }
        self.body_query.clear();
        self.body_query_generation = self.body_query_generation.wrapping_add(1);
        self.body_scan_task = None;
        self.body_matches = Arc::new(Vec::new());
        self.body_matches_truncated = false;
        self.body_current = None;
        self.body_search.update(cx, |input, cx| {
            input.set_content_quiet("");
            cx.notify();
        });
    }

    /// Highlight state for the code views, or `None` when no query is active.
    fn code_search(&self) -> Option<CodeSearch> {
        if self.body_query.is_empty() {
            return None;
        }
        Some(CodeSearch {
            matches: self.body_matches.clone(),
            current: self.body_current,
            accent: theme::http_method(self.method),
        })
    }

    fn toggle_node(&mut self, id: usize) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        self.expansion_epoch = self.expansion_epoch.wrapping_add(1);
    }

    fn expand_all(&mut self, cx: &mut Context<Self>) {
        if let Some(parsed) = self.parsed_body() {
            let ids = parsed.tree.container_ids();
            self.expanded.extend(ids);
            self.expansion_epoch = self.expansion_epoch.wrapping_add(1);
            cx.notify();
        }
    }

    fn collapse_all(&mut self, cx: &mut Context<Self>) {
        if !self.expanded.is_empty() {
            self.expanded.clear();
            self.expansion_epoch = self.expansion_epoch.wrapping_add(1);
            cx.notify();
        }
    }

    fn set_section(&mut self, section: ResponseSection, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            self.clear_body_selection();
            self.emit_position_change(None, cx);
            cx.notify();
        }
    }

    /// Installs a remembered position. The body view, when there is one,
    /// applies to the first response presented; a response already on screen
    /// consumes it now. Neither report as a user choice.
    pub fn restore_position(
        &mut self,
        section: ResponseSection,
        view: Option<ViewMode>,
        cx: &mut Context<Self>,
    ) {
        self.pending_view = view;
        if self.section != section {
            self.section = section;
            self.clear_body_selection();
        }
        if self.completed.is_some()
            && let Some(mode) = self.pending_view.take()
            && self.offers_view(mode)
        {
            self.apply_mode(mode, cx);
        }
        cx.notify();
    }

    /// Copies the full retained body. The text is decoded here, when the action
    /// runs, instead of on every render.
    fn copy_body(&mut self, cx: &mut Context<Self>) {
        let Some(completed) = &self.completed else {
            return;
        };
        let contents = String::from_utf8_lossy(&completed.body).into_owned();
        self.copy(CopyTarget::Body, contents, cx);
    }

    /// What a save action would write, or `None` when the response offers no
    /// save: a history binary kept as metadata only, or a text body the server
    /// did not name.
    fn save_target(&self) -> Option<SaveTarget> {
        let completed = self.completed.as_ref()?;
        if let Some(meta) = &completed.preview.binary {
            if !meta.body_stored {
                return None;
            }
            return Some(SaveTarget {
                file_name: meta
                    .file_name
                    .clone()
                    .unwrap_or_else(|| "response.bin".to_owned()),
                bytes: completed.body.clone(),
                partial: completed.preview.truncated,
            });
        }
        let file_name = attachment_name(&completed.headers)?;
        Some(SaveTarget {
            file_name,
            bytes: completed.body.clone(),
            partial: completed.preview.truncated,
        })
    }

    /// Asks where to save a body and writes the retained bytes there. The
    /// dialog opens in the directory of the last successful save, or in its
    /// nearest surviving parent if the user has deleted it, and the write runs
    /// off the UI thread; its outcome is shown under the card until another
    /// response replaces it. A metadata-only history entry has no bytes to save
    /// and offers no action.
    pub fn save_body(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.save_target() else {
            return;
        };
        let directory = self.save_dialog_directory();
        let dialog = cx.prompt_for_new_path(&directory, Some(&target.file_name));
        let bytes = target.bytes;
        let partial = target.partial;
        self.save_feedback = None;
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = dialog.await else {
                return;
            };
            let target = path.clone();
            let result = cx
                .background_spawn(async move {
                    std::fs::write(&target, &bytes).map_err(|error| error.to_string())
                })
                .await;
            this.update(cx, |viewer, cx| {
                viewer.save_feedback = Some(match result {
                    Ok(()) => {
                        // Only a successful dialog save is remembered; a quick
                        // save must not move the next dialog.
                        viewer.last_save_dir = path.parent().map(Path::to_path_buf);
                        SaveFeedback::Saved { path, partial }
                    }
                    Err(error) => SaveFeedback::Failed { path, error },
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Writes a body to the downloads directory without a dialog. An existing
    /// file is never overwritten: the first free ` (n)` name wins.
    pub fn save_body_to_downloads(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.save_target() else {
            return;
        };
        let suggested = target.file_name;
        let directory = self.quick_save_directory();
        let bytes = target.bytes;
        let partial = target.partial;
        self.save_feedback = None;
        let failed_path = directory.join(&suggested);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let target = unique_save_target(&directory, &suggested);
                    std::fs::write(&target, &bytes)
                        .map(|()| target)
                        .map_err(|error| error.to_string())
                })
                .await;
            this.update(cx, |viewer, cx| {
                viewer.save_feedback = Some(match result {
                    Ok(path) => SaveFeedback::Saved { path, partial },
                    Err(error) => SaveFeedback::Failed {
                        path: failed_path,
                        error,
                    },
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The directory a save dialog opens in. The last successful save's
    /// directory is used while it still exists; after the user deletes it, the
    /// nearest surviving parent is used so the dialog still lands in a
    /// filesystem folder instead of its home page.
    fn save_dialog_directory(&self) -> PathBuf {
        self.last_save_dir
            .as_deref()
            .and_then(existing_directory)
            .unwrap_or_else(crate::app::export_directory)
    }

    /// The directory Save to Downloads writes to. Tests point it at a
    /// temporary directory instead of the machine's downloads.
    fn quick_save_directory(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(directory) = &self.save_directory {
            return directory.clone();
        }
        crate::app::export_directory()
    }

    /// Copies the full retained binary bytes as standard base64. The encoding
    /// runs when the action activates, never on a frame.
    fn copy_base64(&mut self, cx: &mut Context<Self>) {
        let Some(completed) = &self.completed else {
            return;
        };
        if !completed
            .preview
            .binary
            .as_ref()
            .is_some_and(|meta| meta.body_stored)
        {
            return;
        }
        let encoded = BASE64.encode(&completed.body);
        self.copy(CopyTarget::Base64, encoded, cx);
    }

    /// Switches the Body section to the lossy text fallback, decoding at most
    /// [`BINARY_TEXT_FALLBACK_LIMIT`] of the retained bytes. The response stays
    /// classified as binary; Find and Copy body stay unavailable.
    pub fn view_binary_as_text(&mut self, cx: &mut Context<Self>) {
        let Some(completed) = &self.completed else {
            return;
        };
        if !completed
            .preview
            .binary
            .as_ref()
            .is_some_and(|meta| meta.body_stored)
            || self.binary_as_text
        {
            return;
        }
        let retained = &completed.body[..completed.body.len().min(BINARY_TEXT_FALLBACK_LIMIT)];
        let text = String::from_utf8_lossy(retained).into_owned();
        self.binary_as_text = true;
        self.binary_text_lines = Rc::new(CodeLines::new(text.as_str()));
        self.wrapped_binary_text = None;
        self.cancel_wrap_reflow();
        self.wrap_source_epoch = self.wrap_source_epoch.wrapping_add(1);
        self.body_generation = self.body_generation.wrapping_add(1);
        self.hscroll = None;
        self.clear_body_selection();
        self.binary_text_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), px(0.)));
        self.binary_text_scroll
            .scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    /// Returns to the binary information block from the text fallback.
    pub fn show_binary_info(&mut self, cx: &mut Context<Self>) {
        if !self.binary_as_text {
            return;
        }
        self.binary_as_text = false;
        self.binary_text_lines = Rc::new(CodeLines::new(""));
        self.wrapped_binary_text = None;
        self.cancel_wrap_reflow();
        self.wrap_source_epoch = self.wrap_source_epoch.wrapping_add(1);
        self.body_generation = self.body_generation.wrapping_add(1);
        self.hscroll = None;
        self.clear_body_selection();
        cx.notify();
    }

    /// Reveals the file behind a saved-path row. A file deleted after the save
    /// would make Explorer open its home page, so the row reports the missing
    /// file instead and leaves the path copyable.
    fn reveal_saved_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        if path.exists() {
            Self::reveal_in_file_manager(path);
            return;
        }
        self.save_feedback = Some(SaveFeedback::Missing {
            path: path.to_path_buf(),
        });
        cx.notify();
    }

    /// Opens the containing folder of a saved file and selects it. The caller
    /// checks that the file still exists, because Explorer opens its home page
    /// for a deleted path. A missing file manager is ignored: the path stays
    /// visible and copyable.
    fn reveal_in_file_manager(path: &Path) {
        #[cfg(target_os = "windows")]
        use std::os::windows::process::CommandExt as _;
        #[cfg(target_os = "windows")]
        let command = std::process::Command::new("explorer")
            .raw_arg(explorer_select_argument(path))
            .spawn();
        #[cfg(target_os = "macos")]
        let command = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let command = std::process::Command::new("xdg-open")
            .arg(path.parent().unwrap_or(path))
            .spawn();
        let _ = command;
    }

    /// The information block that replaces text for a binary body, anchored to
    /// the top of the Body section. The suggested file name leads as the title,
    /// one quiet line states the media type (and any detected format) and the
    /// retained size, and — for a live response whose bytes are available — the
    /// save and inspection actions follow with the last save outcome. A history
    /// entry keeps metadata only, so it offers no action.
    fn binary_card(
        &self,
        meta: &BinaryMeta,
        size: usize,
        truncated: bool,
        streaming: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let roles = self.roles();
        let media_type = meta
            .media_type
            .clone()
            .unwrap_or_else(|| i18n::t(Key::ResponseBinaryUnknownType).to_owned());
        // The name is what the save actions produce, so it is the one piece of
        // metadata worth leading with.
        let title = meta
            .file_name
            .clone()
            .unwrap_or_else(|| i18n::t(Key::ResponseBinaryTitle).to_owned());
        let mut facts = div()
            .debug_selector(|| "response-binary-facts".to_owned())
            .flex()
            .flex_wrap()
            .items_center()
            .gap(space::S6)
            .text_role(type_role::META)
            .text_color(theme::text::secondary())
            .child(i18n::t(if streaming {
                Key::ResponseBinaryStreaming
            } else {
                Key::ResponseBinaryTitle
            }))
            .child(fact_separator())
            .child(media_type);
        if let Some(detected) = &meta.detected {
            facts = facts.child(fact_separator()).child(
                div()
                    .debug_selector(|| "response-binary-detected".to_owned())
                    .child(detected.label),
            );
        }
        facts = facts.child(fact_separator()).child(format_bytes(size));
        let mut card = div()
            .debug_selector(|| "response-binary-card".to_owned())
            .flex()
            .flex_col()
            .gap(space::S8)
            .max_w(px(560.))
            .child(
                div()
                    .debug_selector(|| "response-binary-title".to_owned())
                    .text_role(type_role::PANE_TITLE)
                    .text_color(roles.ink_primary())
                    .child(title),
            )
            .child(facts);
        if truncated {
            card = card.child(binary_hint(
                "response-binary-truncated",
                Key::ResponseBinaryTruncated,
            ));
        }
        if !streaming && !meta.body_stored {
            card = card.child(binary_hint(
                "response-binary-not-stored",
                Key::ResponseBinaryNotStored,
            ));
        }
        if !streaming && meta.body_stored {
            let viewer = cx.entity();
            let text_viewer = viewer.clone();
            let mut actions = div()
                .debug_selector(|| "response-binary-actions".to_owned())
                .flex()
                .items_center()
                .flex_wrap()
                .gap(space::S4)
                .children(save_action_buttons(viewer, roles));
            if size > 0 {
                actions = actions.child(
                    super::ui::ghost_button_with(
                        "response-view-as-text",
                        i18n::t(Key::ResponseViewAsText),
                        roles,
                    )
                    .debug_selector(|| "response-view-as-text".to_owned())
                    .on_click(move |_, _, cx| {
                        text_viewer.update(cx, |viewer, cx| {
                            viewer.view_binary_as_text(cx);
                        });
                    }),
                );
            }
            card = card.child(actions);
        }
        if !streaming && let Some(feedback) = self.save_feedback.clone() {
            card = card.child(self.save_feedback_row(feedback, cx));
        }
        div()
            .id("response-binary")
            .debug_selector(|| "response-binary".to_owned())
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .flex()
            .flex_col()
            .items_start()
            .p(space::S16)
            .child(card)
            .into_any_element()
    }

    /// The saved-row confirmation with its Reveal and Copy path actions, or the
    /// failure message naming the path that could not be written.
    fn save_feedback_row(&self, feedback: SaveFeedback, cx: &mut Context<Self>) -> AnyElement {
        let roles = self.roles();
        match feedback {
            SaveFeedback::Saved { path, partial } => {
                let text = if partial {
                    i18n::msg(MessageKey::ResponseBodySavedPartial, &[&path.display()])
                } else {
                    i18n::msg(MessageKey::ResponseBodySaved, &[&path.display()])
                };
                let reveal_path = path.clone();
                let copy_path = path.display().to_string();
                let viewer = cx.entity();
                let reveal_viewer = viewer.clone();
                let label: &'static str = if self.copied == Some(CopyTarget::SavePath) {
                    i18n::t(Key::CommonCopied)
                } else {
                    i18n::t(Key::ResponseCopyPath)
                };
                div()
                    .debug_selector(|| "response-save-feedback".to_owned())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(space::S8)
                    .child(
                        // The path and the two follow-up actions share one row
                        // when they fit; a long path wraps instead of stacking
                        // a second full row.
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_role(type_role::META)
                            .text_color(theme::text::secondary())
                            .child(text),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(space::S2)
                            .child(
                                super::ui::ghost_button_with(
                                    "response-reveal",
                                    i18n::t(Key::ResponseReveal),
                                    roles,
                                )
                                .debug_selector(|| "response-reveal".to_owned())
                                .on_click(move |_, _, cx| {
                                    reveal_viewer.update(cx, |viewer, cx| {
                                        viewer.reveal_saved_file(&reveal_path, cx);
                                    });
                                }),
                            )
                            .child(
                                super::ui::ghost_button_with("response-copy-path", label, roles)
                                    .debug_selector(|| "response-copy-path".to_owned())
                                    .w(layout::COPY_PATH)
                                    .on_click(move |_, _, cx| {
                                        let contents = copy_path.clone();
                                        viewer.update(cx, |viewer, cx| {
                                            viewer.copy(CopyTarget::SavePath, contents, cx);
                                        });
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            SaveFeedback::Missing { path } => {
                let copy_path = path.display().to_string();
                let viewer = cx.entity();
                let label: &'static str = if self.copied == Some(CopyTarget::SavePath) {
                    i18n::t(Key::CommonCopied)
                } else {
                    i18n::t(Key::ResponseCopyPath)
                };
                div()
                    .debug_selector(|| "response-save-missing".to_owned())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(space::S8)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_role(type_role::META)
                            .text_color(theme::status::warning())
                            .child(i18n::msg(
                                MessageKey::ResponseBodyFileMissing,
                                &[&path.display()],
                            )),
                    )
                    .child(
                        super::ui::ghost_button_with("response-copy-path", label, roles)
                            .debug_selector(|| "response-copy-path".to_owned())
                            .w(layout::COPY_PATH)
                            .flex_none()
                            .on_click(move |_, _, cx| {
                                let contents = copy_path.clone();
                                viewer.update(cx, |viewer, cx| {
                                    viewer.copy(CopyTarget::SavePath, contents, cx);
                                });
                            }),
                    )
                    .into_any_element()
            }
            SaveFeedback::Failed { path, error } => div()
                .debug_selector(|| "response-save-error".to_owned())
                .text_role(type_role::META)
                .text_color(theme::status::danger())
                .child(i18n::msg(
                    MessageKey::ResponseBodySaveFailed,
                    &[&path.display(), &error],
                ))
                .into_any_element(),
        }
    }

    /// The lossy text fallback of a binary body: a header naming the cap with
    /// the save actions and a way back to the binary information, then the
    /// bounded Raw presentation. The actions stay reachable here because
    /// viewing as text must not take away the ability to save the file.
    fn binary_text_fallback(
        &self,
        viewer: Entity<ResponseViewer>,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let info_viewer = viewer.clone();
        let roles = self.roles();
        let mut header = div()
            .debug_selector(|| "response-binary-text-notice".to_owned())
            .flex()
            .flex_col()
            .gap(space::S4)
            .px(space::S12)
            .py(space::S8)
            .border_b(px(1.))
            .border_color(roles.border_subtle())
            .child(
                // The notice wraps instead of pushing the actions off the
                // right edge.
                div()
                    .text_role(type_role::META)
                    .text_color(theme::text::secondary())
                    .child(i18n::msg(
                        MessageKey::ResponseTextFallbackNotice,
                        &[&format_bytes(BINARY_TEXT_FALLBACK_LIMIT)],
                    )),
            )
            .child(
                div()
                    .debug_selector(|| "response-binary-text-actions".to_owned())
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(space::S4)
                    .children(save_action_buttons(viewer.clone(), roles))
                    .child(
                        super::ui::ghost_button_with(
                            "response-show-binary",
                            i18n::t(Key::ResponseShowBinaryInfo),
                            roles,
                        )
                        .debug_selector(|| "response-show-binary".to_owned())
                        .on_click(move |_, _, cx| {
                            info_viewer.update(cx, |viewer, cx| viewer.show_binary_info(cx));
                        }),
                    ),
            );
        if let Some(feedback) = self.save_feedback.clone() {
            header = header.child(self.save_feedback_row(feedback, cx));
        }
        div()
            .id("response-binary-text")
            .debug_selector(|| "response-binary-text".to_owned())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(code_view(
                "response-binary-text-body",
                self.binary_display_lines(),
                None,
                None,
                false,
                self.binary_text_scroll.clone(),
                self.hscrollbar(
                    ScrollTarget::BinaryText,
                    &self.binary_text_scroll,
                    viewer.clone(),
                ),
                roles.ink_primary(),
                Some(self.code_interaction(ScrollTarget::BinaryText, viewer, focused)),
            ))
            .into_any_element()
    }

    /// The bar above a text response that declares a file name: one row with
    /// the name and the same two save actions as a binary body. Returns `None`
    /// for a response the server did not name, which has nothing to save as a
    /// file.
    ///
    /// The retained size already shows beside the response, so repeating it
    /// here would only add weight above the body. A truncated body still says
    /// that a saved file will be incomplete.
    fn text_file_bar(
        &self,
        view: &ResponseSnapshot<'_>,
        viewer: Entity<ResponseViewer>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let file_name = attachment_name(&view.completed.headers)?;
        let roles = self.roles();
        let mut bar = div()
            .debug_selector(|| "response-text-file".to_owned())
            .flex()
            .flex_col()
            .gap(space::S4)
            .px(space::S12)
            .py(space::S6)
            .border_b(px(1.))
            .border_color(roles.border_subtle())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S8)
                    .child(super::ui::clipped_label(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_ellipsis()
                            .text_role(type_role::META)
                            .text_color(theme::text::secondary()),
                        "response-text-file-name",
                        file_name,
                        type_role::META,
                    ))
                    .child(
                        div()
                            .debug_selector(|| "response-text-file-actions".to_owned())
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(space::S4)
                            .children(save_action_buttons(viewer, roles)),
                    ),
            );
        if view.completed.preview.truncated {
            bar = bar.child(binary_hint(
                "response-text-file-truncated",
                Key::ResponseBinaryTruncated,
            ));
        }
        if let Some(feedback) = self.save_feedback.clone() {
            bar = bar.child(self.save_feedback_row(feedback, cx));
        }
        Some(bar.into_any_element())
    }

    /// Writes `contents` to the clipboard and shows `Copied` on `target` for
    /// [`COPY_FEEDBACK`]. A second copy restarts the timer.
    fn copy(&mut self, target: CopyTarget, contents: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(contents));
        self.copied = Some(target);
        self.copy_generation = self.copy_generation.wrapping_add(1);
        let generation = self.copy_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPY_FEEDBACK).await;
            let _ = this.update(cx, |viewer, cx| {
                if viewer.copy_generation == generation {
                    viewer.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn section(&self) -> ResponseSection {
        self.section
    }

    #[cfg(test)]
    pub(crate) fn save_feedback(&self) -> Option<SaveFeedback> {
        self.save_feedback.clone()
    }

    #[cfg(test)]
    pub(crate) fn copied(&self) -> Option<CopyTarget> {
        self.copied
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

    /// The open card's window-space anchor.
    #[cfg(test)]
    pub(crate) fn capture_anchor(&self) -> Option<Point<Pixels>> {
        self.capture.as_ref().map(|capture| capture.anchor)
    }

    /// The open card's name text, as its mirror sees it.
    #[cfg(test)]
    pub(crate) fn capture_name_text(&self) -> Option<String> {
        self.capture
            .as_ref()
            .map(|capture| capture.name_text.to_string())
    }

    /// The target a newly opened card starts on, as the snapshot sees it.
    #[cfg(test)]
    pub(crate) fn capture_scope(&self) -> &CaptureScope {
        self.capture_catalog
            .resolve(&self.capture_catalog.default_key())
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

    /// Marks the body selection as a save's source, as [`Self::save_capture`]
    /// does, so an app test can exercise the confirmation without a gesture.
    #[cfg(test)]
    pub(crate) fn note_saved_selection(&mut self) {
        self.pending_saved_source = Some(SavedSource::Selection);
    }

    /// Whether the body menu is open. The shell's menu-exclusivity tests read
    /// this; the entries themselves are rebuilt on every frame.
    #[cfg(test)]
    pub(crate) fn body_menu_open(&self) -> bool {
        self.body_menu.is_some()
    }

    /// The clamped window origin the body menu stores, for placement tests.
    #[cfg(test)]
    pub(crate) fn body_menu_position(&self) -> Option<Point<Pixels>> {
        self.body_menu
    }

    /// Whether the Body section is showing the lossy text fallback instead of
    /// the binary information block.
    #[cfg(test)]
    pub(crate) fn binary_as_text(&self) -> bool {
        self.binary_as_text
    }

    /// The directory the last successful Save body… wrote to, which the next
    /// dialog opens in.
    #[cfg(test)]
    pub(crate) fn last_save_directory(&self) -> Option<PathBuf> {
        self.last_save_dir.clone()
    }

    #[cfg(test)]
    pub(crate) fn mode(&self) -> ViewMode {
        self.mode
    }

    #[cfg(test)]
    pub(crate) fn expanded_ids(&self) -> &BTreeSet<usize> {
        &self.expanded
    }

    #[cfg(test)]
    pub(crate) fn has_tree(&self) -> bool {
        self.parsed_body().is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_parsing(&self) -> bool {
        matches!(self.parsed, ParsedState::Parsing)
    }

    #[cfg(test)]
    pub(crate) fn body_match_label_text(&self) -> String {
        self.body_match_label()
    }

    #[cfg(test)]
    pub(crate) fn body_current(&self) -> Option<usize> {
        self.body_current
    }

    #[cfg(test)]
    pub(crate) fn body_query_text(&self) -> &str {
        &self.body_query
    }

    #[cfg(test)]
    pub(crate) fn search_query(&self) -> &str {
        &self.search
    }

    #[cfg(test)]
    pub(crate) fn preview_len(&self) -> usize {
        self.completed
            .as_ref()
            .map(|completed| completed.preview.text.len())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn parsed_table(&self) -> Option<&TableModel> {
        self.parsed_body()
            .and_then(|parsed| parsed.table.as_deref())
    }
}

/// A preview "looks like" JSON when its first non-whitespace byte is a bracket.
fn starts_json(text: &str) -> bool {
    matches!(
        text.trim_start().as_bytes().first(),
        Some(b'{') | Some(b'[')
    )
}

/// Parses a preview and builds every structured view from one `Value`. Runs on
/// the caller's thread; large previews call it from a background task.
fn parse_preview(text: Arc<str>) -> ParseOutcome {
    let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
        return ParseOutcome::Failed;
    };
    if !matches!(value, Value::Object(_) | Value::Array(_)) {
        return ParseOutcome::Failed;
    }
    let (formatted, formatted_limited) = formatted_text(&value);
    let table = build_table(&value);
    let tree = tree_from_value(value);
    ParseOutcome::Ready(Box::new(ParseProduct {
        tree,
        pretty: CodeLines::new(formatted),
        formatted_limited,
        table,
    }))
}

/// Pretty JSON, capped so the rendered block stays bounded.
fn formatted_text(value: &Value) -> (String, bool) {
    formatted_text_with_limit(value, FORMATTED_LIMIT)
}

fn formatted_text_with_limit(value: &Value, limit: usize) -> (String, bool) {
    let mut buffer = CappedBuffer::new(limit);
    let result = serde_json::to_writer_pretty(&mut buffer, value);
    if result.is_err() && !buffer.capped {
        return (String::new(), false);
    }
    buffer.finish()
}

/// Collects serializer output until `limit` bytes. The serializer is expected
/// to keep going after a short write, so the first write that does not fit
/// records the cap and returns an error, which aborts the pass.
struct CappedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    capped: bool,
}

impl CappedBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            capped: false,
        }
    }

    /// Returns the collected text, cut back to a character boundary when the
    /// cap landed inside a multi-byte character, and whether the cap applied.
    fn finish(self) -> (String, bool) {
        let text = match String::from_utf8(self.bytes) {
            Ok(text) => text,
            Err(error) => {
                let bytes = error.into_bytes();
                let valid = match std::str::from_utf8(&bytes) {
                    Ok(text) => text,
                    Err(error) => std::str::from_utf8(&bytes[..error.valid_up_to()])
                        .expect("bytes before the first error are valid UTF-8"),
                };
                valid.to_owned()
            }
        };
        (text, self.capped)
    }
}

impl Write for CappedBuffer {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let room = self.limit.saturating_sub(self.bytes.len());
        if buffer.len() <= room {
            self.bytes.extend_from_slice(buffer);
            Ok(buffer.len())
        } else {
            self.bytes.extend_from_slice(&buffer[..room]);
            self.capped = true;
            Err(io::Error::other("formatted output exceeded its limit"))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Shortens `text` to `limit` display cells, marking the cut with an ellipsis.
/// A cluster that does not fit ends the kept prefix, so a Han character, an
/// emoji, or a combining sequence is never split.
fn truncate_cells(text: &str, limit: usize) -> String {
    if display_width(text) <= limit {
        return text.to_owned();
    }
    format!("{}…", truncate_to_cells(text, limit))
}

/// Shortens `text` to at most `cells` display cells, marking the cut with an
/// ellipsis. Unlike [`truncate_cells`], the ellipsis counts against the budget,
/// so the result fits the column the caller sized it for.
pub(crate) fn ellipsize_cells(text: &str, cells: usize) -> String {
    if display_width(text) <= cells {
        return text.to_owned();
    }
    let prefix = truncate_to_cells(text, cells.saturating_sub(1));
    format!("{prefix}…")
}

/// Builds the table model when the root is a non-empty array of objects.
fn build_table(value: &Value) -> Option<TableModel> {
    let Value::Array(items) = value else {
        return None;
    };
    if items.is_empty() || !items.iter().all(Value::is_object) {
        return None;
    }

    let mut columns: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    for item in items {
        for key in item.as_object()?.keys() {
            if seen.insert(key.clone()) {
                columns.push(key.clone());
            }
        }
    }
    let total_columns = columns.len();
    columns.truncate(TABLE_COLUMN_LIMIT);

    let total_rows = items.len();
    let rows = items
        .iter()
        .take(TABLE_ROW_LIMIT)
        .map(|item| {
            let members = item.as_object().expect("checked above");
            columns
                .iter()
                .map(|column| members.get(column).map(cell_text).unwrap_or_default())
                .collect()
        })
        .collect();

    Some(TableModel {
        columns,
        rows,
        total_rows,
        total_columns,
    })
}

fn cell_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".to_owned(),
        Value::Object(_) | Value::Array(_) => truncate_cells(
            &serde_json::to_string(value).unwrap_or_default(),
            TABLE_CELL_LIMIT,
        ),
    }
}

fn kind_color(kind: JsonKind) -> Rgba {
    match kind {
        JsonKind::String => theme::json_string(),
        JsonKind::Number => theme::json_number(),
        JsonKind::Bool | JsonKind::Null => theme::json_literal(),
        JsonKind::Object | JsonKind::Array => theme::syntax::punctuation(),
    }
}

/// A compact ghost control that copies `contents` and owns the `Copied` label.
fn copy_button(
    viewer: Entity<ResponseViewer>,
    target: CopyTarget,
    selector: String,
    element_id: (&'static str, usize),
    label: &'static str,
    contents: SharedString,
    roles: theme::AccentRoles,
) -> AnyElement {
    let id_label: SharedString = label.into();
    let width = match target {
        CopyTarget::Body | CopyTarget::Base64 => layout::COPY_BODY,
        CopyTarget::Header(_) => layout::COPY_HEADER,
        CopyTarget::TreeValue(_) | CopyTarget::TreePath(_) | CopyTarget::SavePath => {
            layout::CONTROL_COMPACT
        }
    };
    super::ui::ghost_button_with(element_id, id_label, roles)
        .debug_selector(move || selector.clone())
        .h(px(24.))
        .w(width)
        .justify_center()
        .px(space::S8)
        .text_role(type_role::MICRO)
        .on_click(move |_, _, cx| {
            viewer.update(cx, |viewer, cx| {
                viewer.copy(target, contents.to_string(), cx);
            });
        })
        .into_any_element()
}

/// The Copy body control. Its contents are built when it is activated, so a
/// multi-megabyte body is not decoded on every frame.
fn body_copy_button(
    viewer: Entity<ResponseViewer>,
    label: &'static str,
    roles: theme::AccentRoles,
) -> AnyElement {
    super::ui::ghost_button_with(("response-copy-body", 0_usize), label, roles)
        .debug_selector(|| "response-copy-body".to_owned())
        .h(px(24.))
        .w(layout::COPY_BODY)
        .justify_center()
        .px(space::S8)
        .text_role(type_role::MICRO)
        .on_click(move |_, _, cx| {
            viewer.update(cx, |viewer, cx| viewer.copy_body(cx));
        })
        .into_any_element()
}

/// The Copy base64 control of a live binary body. The encoding happens when the
/// action runs, so a multi-megabyte body is not encoded on every frame.
fn base64_copy_button(
    viewer: Entity<ResponseViewer>,
    label: &'static str,
    roles: theme::AccentRoles,
) -> AnyElement {
    super::ui::ghost_button_with(("response-copy-base64", 0_usize), label, roles)
        .debug_selector(|| "response-copy-base64".to_owned())
        .h(px(24.))
        .w(layout::COPY_BODY)
        .justify_center()
        .px(space::S8)
        .text_role(type_role::MICRO)
        .on_click(move |_, _, cx| {
            viewer.update(cx, |viewer, cx| viewer.copy_base64(cx));
        })
        .into_any_element()
}

/// The two save actions, shared by the binary card, the binary text fallback,
/// and the file bar of a named text response.
fn save_action_buttons(
    viewer: Entity<ResponseViewer>,
    roles: theme::AccentRoles,
) -> [AnyElement; 2] {
    let save_viewer = viewer.clone();
    let downloads_viewer = viewer;
    [
        // Saving is the primary reason to visit a binary card, so its main
        // action carries a filled control while the rest stay quiet.
        super::ui::secondary_button_with(
            "response-save-body",
            i18n::t(Key::ResponseSaveBody),
            roles,
        )
        .debug_selector(|| "response-save-body".to_owned())
        .on_click(move |_, _, cx| {
            save_viewer.update(cx, |viewer, cx| viewer.save_body(cx));
        })
        .into_any_element(),
        super::ui::ghost_button_with(
            "response-save-downloads",
            i18n::t(Key::ResponseSaveToDownloads),
            roles,
        )
        .debug_selector(|| "response-save-downloads".to_owned())
        .on_click(move |_, _, cx| {
            downloads_viewer.update(cx, |viewer, cx| viewer.save_body_to_downloads(cx));
        })
        .into_any_element(),
    ]
}

/// The nearest existing directory at or above `path`. A remembered save
/// directory the user has deleted falls back to its surviving parent chain.
fn existing_directory(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|candidate| candidate.is_dir())
        .map(Path::to_path_buf)
}

/// The single argument Explorer's `/select` wants. Explorer parses its own
/// command line: a token quoted as a whole is treated as a path, so passing
/// `/select,<path>` through normal argument quoting makes it ignore the switch
/// and open its default folder whenever the path contains a space (as in
/// `response (1).png`). Quoting only the path keeps the switch readable.
#[cfg(target_os = "windows")]
fn explorer_select_argument(path: &Path) -> String {
    format!("/select,\"{}\"", path.display())
}

/// The first free quick-save path: `name (n).ext` when `name.ext` is taken, so
/// an existing file is never overwritten.
fn unique_save_target(directory: &Path, file_name: &str) -> PathBuf {
    let candidate = directory.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "response".to_owned());
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());
    let mut n = 1;
    loop {
        let name = match &extension {
            Some(extension) => format!("{stem} ({n}).{extension}"),
            None => format!("{stem} ({n})"),
        };
        let candidate = directory.join(name);
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// A quiet separator between the facts of a response's leading line.
fn fact_separator() -> AnyElement {
    div()
        .text_color(theme::text::tertiary())
        .child("·")
        .into_any_element()
}

/// One limitation line on the binary card.
fn binary_hint(selector: &'static str, key: Key) -> AnyElement {
    div()
        .debug_selector(move || selector.to_owned())
        .text_role(type_role::META)
        .text_color(theme::text::tertiary())
        .child(i18n::t(key))
        .into_any_element()
}

/// One option in the body view segmented control.
fn view_button(
    mode: ViewMode,
    active: bool,
    viewer: Entity<ResponseViewer>,
    roles: theme::AccentRoles,
) -> AnyElement {
    let label = i18n::t(mode.label());
    let selector = mode.selector();
    super::ui::segment_with(selector, label, active, roles)
        .debug_selector(move || selector.to_owned())
        .on_click(move |_, _, cx| {
            viewer.update(cx, |viewer, cx| viewer.set_mode(mode, cx));
        })
        .into_any_element()
}

/// One option in the live body's Frames/Raw control.
fn stream_view_button(
    mode: ViewMode,
    active: bool,
    viewer: Entity<ResponseViewer>,
    roles: theme::AccentRoles,
) -> AnyElement {
    let label = i18n::t(mode.label());
    let selector = mode.selector();
    super::ui::segment_with(selector, label, active, roles)
        .debug_selector(move || selector.to_owned())
        .on_click(move |_, _, cx| {
            viewer.update(cx, |viewer, cx| viewer.set_stream_view(mode, cx));
        })
        .into_any_element()
}

/// The Frames/Raw control a live event stream adds to its strip.
fn stream_view_controls(
    view: ViewMode,
    roles: theme::AccentRoles,
    viewer: Entity<ResponseViewer>,
) -> AnyElement {
    super::ui::segmented_control(false, roles.accent())
        .children([
            stream_view_button(
                ViewMode::Frames,
                view == ViewMode::Frames,
                viewer.clone(),
                roles,
            ),
            stream_view_button(ViewMode::Raw, view == ViewMode::Raw, viewer, roles),
        ])
        .into_any_element()
}

/// The live body's arrival note.
///
/// Its height matches a segmented control's track, so the row that holds it
/// reserves the same height as the completed view's control row. The indicator
/// alone, with no controls beside it, therefore does not change the layout
/// when the response finishes.
fn streaming_indicator(accent: Rgba) -> AnyElement {
    div()
        .id("response-streaming-indicator")
        .debug_selector(|| "response-streaming-indicator".to_owned())
        .flex_none()
        .flex()
        .items_center()
        .gap(space::S6)
        .h(px(26.))
        .child(
            div()
                .flex_none()
                .w(px(6.))
                .h(px(6.))
                .rounded(px(3.))
                .bg(accent),
        )
        .child(
            div()
                .text_role(type_role::META)
                .text_color(theme::text::secondary())
                .child(i18n::t(Key::ResponseReceiving)),
        )
        .into_any_element()
}

/// A warning-toned strip above the viewer: what is shown is bounded, not
/// wrong, so the notice never uses the danger role.
fn notice_block(selector: &'static str, label: &'static str, message: String) -> AnyElement {
    let selector_owned = selector.to_owned();
    div()
        .id(selector)
        .debug_selector(move || selector_owned.clone())
        .flex()
        .items_start()
        .gap(space::S8)
        .mx(layout::PANE_PADDING)
        .p(space::S8)
        .rounded(radius::ROW)
        .bg(theme::status::warning_subtle())
        .child(
            div()
                .flex_none()
                .text_role(type_role::MICRO)
                .text_color(theme::status::warning())
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_role(type_role::META)
                .text_color(theme::text::secondary())
                .child(message),
        )
        .into_any_element()
}

/// One trailing icon control on a tree row: copy the value or the path. The
/// compact size fits inside the row, and the tooltip explains the glyph.
fn tree_copy_control(
    viewer: Entity<ResponseViewer>,
    target: CopyTarget,
    selector: String,
    element_id: (&'static str, usize),
    glyph: &'static str,
    contents: SharedString,
    copied: bool,
) -> AnyElement {
    let tooltip: &'static str = if matches!(target, CopyTarget::TreePath(_)) {
        i18n::t(Key::TreeCopyPath)
    } else {
        i18n::t(Key::CommonCopyValue)
    };
    super::ui::icon_button_compact(element_id, if copied { "✓" } else { glyph })
        .debug_selector(move || selector)
        .text_color(if copied {
            theme::status::success()
        } else {
            theme::text::tertiary()
        })
        .tooltip(move |_, cx| cx.new(|_| super::ui::TextTooltip::new(tooltip)).into())
        .on_click(move |_, _, cx| {
            viewer.update(cx, |viewer, cx| {
                viewer.copy(target, contents.to_string(), cx)
            });
        })
        .into_any_element()
}

/// The variable name a tree row offers when saved. A member's label is its
/// key, but an array element's label is only its index, which names nothing.
fn capture_name_for_label(label: &str) -> String {
    let index = label
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|inner| !inner.is_empty() && inner.bytes().all(|byte| byte.is_ascii_digit()));
    if index {
        String::new()
    } else {
        label.to_owned()
    }
}

/// One trailing icon control on a tree row: save the scalar value as a
/// variable. The compact size fits inside the row, and the tooltip explains
/// the glyph.
fn tree_capture_control(
    viewer: Entity<ResponseViewer>,
    row: &VisibleRow,
    selector: String,
    element_id: (&'static str, usize),
    saved: bool,
) -> AnyElement {
    let name = capture_name_for_label(&row.label);
    let value = row.value.clone().unwrap_or_default().to_string();
    let path = row.path.clone();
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
            let value = value.clone();
            let path = path.clone();
            viewer.update(cx, |viewer, cx| {
                viewer.open_capture_card(
                    CaptureSource::Tree { path },
                    anchor,
                    name,
                    value,
                    false,
                    window,
                    cx,
                );
            });
        })
        .into_any_element()
}

fn tree_row(
    row: VisibleRow,
    viewer: Entity<ResponseViewer>,
    copied: Option<CopyTarget>,
    saved: Option<SavedSource>,
    roles: theme::AccentRoles,
) -> AnyElement {
    let selector = format!("response-tree-row-{}", row.id);
    let toggle_selector = format!("response-tree-toggle-{}", row.id);
    let value_selector = format!("response-tree-copy-value-{}", row.id);
    let path_selector = format!("response-tree-copy-path-{}", row.id);
    let capture_selector = format!("response-tree-capture-{}", row.id);
    let capture_viewer = viewer.clone();
    let node_id = row.id;
    let expandable = row.expandable;
    let toggle_viewer = viewer.clone();
    let marker = if expandable {
        if row.expanded { "▾" } else { "▸" }
    } else {
        " "
    };

    let mut content = div()
        .flex()
        .items_center()
        .gap_1()
        .h(type_role::BODY.line_height())
        .px(space::S4)
        .rounded(radius::ROW)
        .pl(px(
            row.depth as f32 * f32::from(layout::TREE_INDENT) + f32::from(space::S4)
        ))
        .hover(move |style| style.bg(roles.hover_wash()))
        .child(
            div()
                .id(("response-tree-toggle", node_id))
                .debug_selector(move || toggle_selector)
                .w(px(f32::from(layout::TREE_CHEVRON)))
                .flex_none()
                .text_role(type_role::BODY)
                .text_color(theme::text::tertiary())
                .cursor_pointer()
                .child(marker)
                .on_click(move |_, _, cx| {
                    if expandable {
                        toggle_viewer.update(cx, |viewer, cx| {
                            viewer.toggle_node(node_id);
                            cx.notify();
                        });
                    }
                }),
        );

    if row.label.is_empty() {
        content = content.child(
            div()
                .text_role(type_role::CODE_COMPACT)
                .text_color(theme::text::secondary())
                .child(row.preview.clone()),
        );
    } else {
        content = content
            .child(
                div()
                    .flex_none()
                    .text_role(type_role::CODE_COMPACT)
                    .text_color(theme::json_key())
                    .child(format!("{}:", row.label)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_role(type_role::CODE_COMPACT)
                    .text_color(kind_color(row.kind))
                    .child(div().text_ellipsis().child(row.preview.clone())),
            );
    }

    // The copy controls sit at the row's trailing edge and stay quiet until
    // their own hover, so a dense tree gains no visual noise at rest.
    content = content.child(
        div().flex_1().min_w(px(0.)).child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .children(row.value.as_ref().map(|value| {
                    tree_copy_control(
                        viewer.clone(),
                        CopyTarget::TreeValue(node_id),
                        value_selector.clone(),
                        ("response-tree-copy-value", node_id),
                        "⧉",
                        value.clone(),
                        copied == Some(CopyTarget::TreeValue(node_id)),
                    )
                }))
                .child(tree_copy_control(
                    viewer,
                    CopyTarget::TreePath(node_id),
                    path_selector,
                    ("response-tree-copy-path", node_id),
                    "$",
                    row.path.clone(),
                    copied == Some(CopyTarget::TreePath(node_id)),
                ))
                // Only a scalar carries a value to save; containers and the
                // object or array itself have nothing to capture.
                .children(row.value.as_ref().map(|_| {
                    tree_capture_control(
                        capture_viewer,
                        &row,
                        capture_selector,
                        ("response-tree-capture", node_id),
                        saved == Some(SavedSource::Tree(node_id)),
                    )
                })),
        ),
    );

    content
        .id(("response-tree-row", row.id))
        .debug_selector(move || selector)
        .into_any_element()
}

/// The tree rows presented through one virtualized list. Only the rows near
/// the viewport are built, so a fully expanded tree stays bounded.
fn tree_view(
    rows: Rc<Vec<VisibleRow>>,
    viewer: Entity<ResponseViewer>,
    copied: Option<CopyTarget>,
    saved: Option<SavedSource>,
    scroll: UniformListScrollHandle,
    roles: theme::AccentRoles,
) -> AnyElement {
    let count = rows.len();
    let list = uniform_list("response-tree-list", count, move |range, _, _| {
        range
            .map(|index| tree_row(rows[index].clone(), viewer.clone(), copied, saved, roles))
            .collect::<Vec<AnyElement>>()
    })
    .debug_selector(|| "response-tree".to_owned())
    .flex_1()
    .min_h_0()
    .track_scroll(scroll);

    div()
        .id("response-body")
        .debug_selector(|| "response-body".to_owned())
        .flex_1()
        .min_h_0()
        .flex()
        .px(space::S12)
        .py(space::S4)
        .child(list)
        .into_any_element()
}

/// The Table view: the header is item 0 and each array element follows. A
/// uniform list keeps layout and paint bounded to the viewport.
fn table_view(
    table: Rc<TableModel>,
    scroll: UniformListScrollHandle,
    scrollbar: Option<AnyElement>,
    roles: theme::AccentRoles,
) -> AnyElement {
    let count = table.rows.len() + 1;
    // Item 1 is the first data row; measuring it gives the content width.
    let measure = if table.rows.is_empty() { 0 } else { 1 };
    let list = uniform_list("response-table-list", count, move |range, _, _| {
        range
            .map(|index| {
                if index == 0 {
                    table_header(&table)
                } else {
                    table_row(&table, index - 1, roles)
                }
            })
            .collect::<Vec<AnyElement>>()
    })
    .debug_selector(|| "response-table".to_owned())
    .flex_1()
    .min_h_0()
    .track_scroll(scroll)
    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
    .with_width_from_item(Some(measure));

    div()
        .id("response-body")
        .debug_selector(|| "response-body".to_owned())
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(space::S2)
        .px(space::S12)
        .py(space::S4)
        .child(list)
        .children(scrollbar)
        .into_any_element()
}

fn table_header(table: &TableModel) -> AnyElement {
    div()
        .id("response-table-header-row")
        .flex()
        .items_center()
        .h(px(24.))
        .children(table.columns.iter().enumerate().map(|(index, column)| {
            let column = column.to_string();
            div()
                .id(("response-table-header", index))
                .debug_selector(move || format!("response-table-header-{index}"))
                .flex_none()
                .w(px(TABLE_CELL_WIDTH))
                .px(space::S8)
                .text_role(type_role::MICRO)
                .text_color(theme::text::tertiary())
                // A table column is a fixed width; hovering names the column
                // only when it does not fit.
                .child(super::ui::clipped_label(
                    div().text_ellipsis(),
                    SharedString::from(format!("response-table-header-label-{index}")),
                    column,
                    type_role::MICRO,
                ))
        }))
        .into_any_element()
}

fn table_row(table: &TableModel, index: usize, roles: theme::AccentRoles) -> AnyElement {
    let cells = &table.rows[index];
    div()
        .id(("response-table-row", index))
        .debug_selector(move || format!("response-table-row-{index}"))
        .flex()
        .items_center()
        .h(px(24.))
        .hover(move |style| style.bg(roles.hover_wash()))
        .children(cells.iter().enumerate().map(|(column_index, cell)| {
            let cell = cell.to_string();
            div()
                .id(SharedString::from(format!(
                    "response-table-cell-{index}-{column_index}"
                )))
                .flex_none()
                .w(px(TABLE_CELL_WIDTH))
                .px(space::S8)
                .text_role(type_role::CODE_COMPACT)
                .text_color(theme::text::secondary())
                // A table cell is a fixed width; hovering shows the cell's
                // text only when it does not fit.
                .child(super::ui::clipped_label(
                    div().text_ellipsis(),
                    SharedString::from(format!("response-table-cell-label-{index}-{column_index}")),
                    cell,
                    type_role::CODE_COMPACT,
                ))
        }))
        .into_any_element()
}

/// Column labels for the response headers card. The label widths match the
/// row cells, so each label sits over the column it names.
fn header_column_labels() -> AnyElement {
    div()
        .id("response-header-labels")
        .debug_selector(|| "response-header-labels".to_owned())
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
                .debug_selector(|| "response-header-name-label".to_owned())
                .child(i18n::t(Key::ResponseHeaderName)),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .debug_selector(|| "response-header-value-label".to_owned())
                .child(i18n::t(Key::ColumnValue)),
        )
        .child(div().flex_none().w(layout::COPY_HEADER))
        .child(div().flex_none().w(layout::TREE_CHEVRON))
        .into_any_element()
}

/// The response header table: one raised card of single-line rows whose
/// names carry the request method's hue. Each row copies its `name: value`
/// pair, and long values truncate with a tooltip carrying the full text.
///
/// The name and value cells truncate themselves in display cells. gpui
/// 0.2.2's shaper truncation rewrites its run vector in place, so a later
/// measurement at a wider width can pair a stale run length with the full
/// string and panic inside DirectWrite when the cut falls inside a multi-byte
/// character. These cells render nowrap text and never ask the shaper to
/// truncate; the column width, measured from the body viewport, caps the text.
/// A width the viewport has not reported yet leaves the value whole and
/// clipped, which is safe.
#[allow(clippy::too_many_arguments)]
fn headers_view(
    window: &mut Window,
    rows: &[HeaderRowPaint],
    wrap_width: Option<Pixels>,
    roles: theme::AccentRoles,
    copied: Option<CopyTarget>,
    saved: Option<SavedSource>,
    viewer: Entity<ResponseViewer>,
    scroll: &ScrollHandle,
) -> AnyElement {
    let scroller = div()
        .id("response-headers")
        .debug_selector(|| "response-headers".to_owned())
        .size_full()
        .overflow_scroll()
        .track_scroll(scroll)
        .px(layout::PANE_PADDING)
        .py(space::S4);

    // Everything in a row but the value column: the scroller's horizontal
    // padding, the row's own padding, the three gaps, the name column, the
    // copy control, and the save control.
    let fixed_width = f32::from(layout::HEADER_NAME)
        + f32::from(layout::COPY_HEADER)
        + f32::from(layout::TREE_CHEVRON)
        + 2. * f32::from(layout::PANE_PADDING)
        + 5. * f32::from(space::S8);
    let name_cells = cells_for_width(window, layout::HEADER_NAME, type_role::CODE_COMPACT);
    let value_cells = wrap_width.map(|width| {
        cells_for_width(
            window,
            px((f32::from(width) - fixed_width).max(0.)),
            type_role::CODE_COMPACT,
        )
    });

    let body: AnyElement = if rows.is_empty() {
        scroller
            .child(
                empty_state("response-headers-empty", EmptyStateScale::Table)
                    .title(i18n::t(Key::ResponseHeadersEmpty))
                    .into_any_element(),
            )
            .into_any_element()
    } else {
        // One raised card, like the request tables: a column label
        // band over single-line rows. Names and values truncate
        // rather than wrap, so a long header never overlaps the
        // row below or runs into the copy action; the row's
        // tooltip carries the full text.
        scroller
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .bg(theme::surface::raised())
                    .rounded(radius::CONTROL)
                    .overflow_hidden()
                    .child(header_column_labels())
                    .children(rows.iter().enumerate().map(|(index, row)| {
                        let row_selector = row.row_selector.clone();
                        let name_selector = row.name_selector.clone();
                        let value_selector = row.value_selector.clone();
                        let copy_selector = row.copy_selector.clone();
                        let capture_selector = format!("response-header-save-{index}");
                        let copied = copied == Some(CopyTarget::Header(index));
                        let saved_here = saved == Some(SavedSource::Header(index));
                        div()
                            .id(("response-header-row", index))
                            .debug_selector(move || row_selector.clone())
                            .flex()
                            .items_center()
                            .gap(space::S8)
                            .h(layout::CONTROL)
                            .px(space::S8)
                            .hover(move |style| style.bg(roles.hover_wash()))
                            .child(super::ui::clipped_label_showing(
                                div()
                                    .debug_selector(move || name_selector.clone())
                                    .flex_none()
                                    .w(layout::HEADER_NAME)
                                    // The cell truncates in display cells; the
                                    // shaper must not touch it (see the
                                    // function comment).
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_role(type_role::CODE_COMPACT)
                                    .text_color(roles.ink_primary())
                                    .child(ellipsize_cells(&row.name, name_cells)),
                                SharedString::from(format!("response-header-name-{index}")),
                                row.name.clone(),
                                type_role::CODE_COMPACT,
                            ))
                            .child(super::ui::clipped_label_showing(
                                div()
                                    .debug_selector(move || value_selector.clone())
                                    .flex_1()
                                    .min_w(px(0.))
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_role(type_role::CODE_COMPACT)
                                    .text_color(theme::text::secondary())
                                    .child(value_cells.map_or_else(
                                        || row.value.to_string(),
                                        |cells| ellipsize_cells(&row.value, cells),
                                    )),
                                SharedString::from(format!("response-header-value-{index}")),
                                row.value.clone(),
                                type_role::CODE_COMPACT,
                            ))
                            .child(copy_button(
                                viewer.clone(),
                                CopyTarget::Header(index),
                                copy_selector,
                                ("response-header-copy", index),
                                if copied {
                                    i18n::t(Key::CommonCopied)
                                } else {
                                    i18n::t(Key::CommonCopy)
                                },
                                row.full.clone(),
                                roles,
                            ))
                            .child(header_capture_control(
                                viewer.clone(),
                                index,
                                row.name.clone(),
                                row.value.clone(),
                                capture_selector,
                                ("response-header-save", index),
                                saved_here,
                            ))
                            .into_any_element()
                    })),
            )
            .into_any_element()
    };
    scroll_frame(
        viewer,
        "response-headers-scrollbar",
        ScrollSource::Handle(scroll.clone()),
        Scrollbars::VERTICAL,
        body,
    )
    .flex_1()
    .min_h_0()
    .into_any_element()
}

/// The response's cookie table in display order. The domain is not a column:
/// like the jar's dialog, it titles the group of rows it belongs to.
const COOKIE_COLUMNS: usize = 6;
/// The State column, the only one that refuses to shrink.
const COOKIE_STATE_COLUMN: usize = 5;

/// Widths of the cookie table's columns, taken from the jar dialog's table.
/// The value column takes the remaining width.
pub(crate) const COOKIE_NAME_WIDTH: f32 = 160.;
pub(crate) const COOKIE_PATH_WIDTH: f32 = 48.;
pub(crate) const COOKIE_EXPIRY_WIDTH: f32 = 96.;
pub(crate) const COOKIE_FLAGS_WIDTH: f32 = 80.;
/// Wide enough for `Rejected`, the longest of the three state words. This
/// column never shrinks, so a narrow pane cannot cut a state in half.
pub(crate) const COOKIE_STATE_WIDTH: f32 = 76.;
/// The preferred width of the value column. It is also the column that absorbs
/// spare width, like the headers table's value.
pub(crate) const COOKIE_VALUE_WIDTH: f32 = 200.;

/// The width a header label needs at the micro role: a code cell advances
/// about 6 px in that role, and the shared display-width rule gives a Han label
/// two cells per glyph and a combining mark none. The column's left inset and a
/// little slack keep the ellipsis off a label that fits.
fn cookie_label_floor(text: &str) -> f32 {
    const MICRO_CELL: f32 = 6.;
    display_width(text) as f32 * MICRO_CELL + f32::from(layout::COLUMN_INSET) + 2.
}

/// The floor of every cookie column, in display order. A squeezed pane shrinks
/// the columns down to these widths before it starts ellipsizing a header, so
/// the Chinese labels (wider than their English counterparts) stay whole while
/// the values truncate instead. The State column also keeps its fixed width:
/// truncating one of its three words is worse than a neighbor truncating.
pub(crate) fn cookie_column_floors() -> [f32; COOKIE_COLUMNS] {
    let floors = [
        Key::ColumnName,
        Key::ColumnValue,
        Key::ColumnPath,
        Key::ColumnExpires,
        Key::ColumnFlags,
        Key::CookieColumnState,
    ]
    .map(|key| cookie_label_floor(i18n::t(key)));
    let mut floors = floors;
    floors[COOKIE_STATE_COLUMN] = floors[COOKIE_STATE_COLUMN].max(COOKIE_STATE_WIDTH);
    floors
}

/// One column's share of a row. The widths are preferences, not floors: a pane
/// too narrow for all six columns shrinks them in proportion so every column
/// stays visible and truncates with an ellipsis. Fixing them instead would push
/// the trailing columns out of the card, where nothing can scroll to them. The
/// label-derived floor only stops the shrink where a header would be cut.
pub(crate) fn cookie_column(width: Option<f32>, floor: f32) -> gpui::Div {
    let column = div().flex_shrink().min_w(px(floor));
    match width {
        Some(width) => column.flex_basis(px(width)),
        None => column
            .flex_basis(px(COOKIE_VALUE_WIDTH))
            .flex_grow()
            .flex_shrink(),
    }
}

/// The Cookies tab while the response is still arriving. The jar reports what
/// a response set only once the response ends, so the tab explains the wait.
fn cookies_waiting_view() -> AnyElement {
    div()
        .id("response-cookies-waiting")
        .debug_selector(|| "response-cookies-waiting".to_owned())
        .flex_1()
        .min_h_0()
        .overflow_scroll()
        .px(layout::PANE_PADDING)
        .py(space::S4)
        .child(
            empty_state("response-cookies-waiting-empty", EmptyStateScale::Table)
                .title(i18n::t(Key::ResponseCookiesWaiting))
                .into_any_element(),
        )
        .into_any_element()
}

fn cookie_column_labels() -> AnyElement {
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
        .id("response-cookie-labels")
        .debug_selector(|| "response-cookie-labels".to_owned())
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

/// The title bar of one domain's table, matching the jar dialog's: the domain
/// on the left and how many cookies the response set for it on the right.
pub(crate) fn cookie_group_header(domain: &str, count: usize) -> AnyElement {
    let selector = format!("response-cookie-group-{domain}");
    let count = counted::cookie(count);
    div()
        .debug_selector(move || selector.clone())
        .flex()
        .items_center()
        .justify_between()
        .gap(space::S6)
        .h(px(26.))
        .px(space::S4)
        .bg(theme::surface::surface())
        .text_role(type_role::MICRO)
        .text_color(theme::text::secondary())
        .child(
            div()
                .min_w(px(0.))
                .line_clamp(1)
                .text_ellipsis()
                .overflow_hidden()
                .child(domain.to_owned()),
        )
        .child(
            div()
                .flex_none()
                .text_color(theme::text::tertiary())
                .child(count),
        )
        .into_any_element()
}

/// What the jar says about one described cookie right now.
///
/// The capture-time flag only records whether the jar accepted the cookie then.
/// A cookie accepted at capture can be removed afterwards, either by hand in
/// the jar's dialog or by a later response, so the live jar decides first and
/// the flag answers only when nothing is stored under that identity.
fn cookie_state(cookie: &ResponseCookie, jar: &CookieJar) -> CookieState {
    if jar.contains(&cookie.domain, &cookie.path, &cookie.name) {
        CookieState::Stored
    } else if cookie.stored {
        CookieState::Removed
    } else {
        CookieState::Rejected
    }
}

/// What the State column says about one cookie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CookieState {
    Stored,
    Removed,
    Rejected,
}

impl CookieState {
    fn label(self) -> Key {
        match self {
            Self::Stored => Key::CookieStateStored,
            Self::Removed => Key::CookieStateRemoved,
            Self::Rejected => Key::CookieStateRejected,
        }
    }

    /// The State cell's hue: green while the jar holds the cookie, amber once
    /// a cookie it took at capture has left the jar, red when it never took it.
    fn color(self) -> Rgba {
        match self {
            Self::Stored => theme::status::success(),
            Self::Removed => theme::status::warning(),
            Self::Rejected => theme::status::danger(),
        }
    }
}

pub(crate) fn cookie_expiry(cookie: &ResponseCookie) -> String {
    cookie
        .expires_at_ms
        .map(format_timestamp_ms)
        .unwrap_or_else(|| i18n::t(Key::CookieSession).to_owned())
}

/// The text of one table cell, in the column order [`cookies_view`] paints.
/// The selection copy reads it, so the clipboard matches the table.
fn cookie_cell_text(cookie: &ResponseCookie, jar: &CookieJar, column: usize) -> String {
    match column {
        0 => cookie.name.clone(),
        1 => cookie
            .value
            .clone()
            .unwrap_or_else(|| i18n::t(Key::CookieValueNotKept).to_owned()),
        2 => cookie.path.clone(),
        3 => cookie_expiry(cookie),
        4 => cookie_flags(cookie),
        5 => i18n::t(cookie_state(cookie, jar).label()).to_owned(),
        _ => String::new(),
    }
}

/// The debug selector of one row cell, named by its column.
fn cookie_cell_selector(index: usize, column: usize) -> String {
    let name = match column {
        0 => "name",
        1 => "value",
        2 => "path",
        3 => "expiry",
        4 => "flags",
        _ => "stored",
    };
    format!("response-cookie-{name}-{index}")
}

/// The cookies the final response set: a raised table of single-line rows,
/// split into one card per domain when the response named more than one, laid
/// out and interacted with like the jar dialog's table.
///
/// A live record carries values. A replayed history entry carries attributes
/// only, so its value column stays empty and a note says values are not kept.
/// The State column is not part of the record: it reports the jar as it stands
/// at paint time, so the table follows the jar's dialog. A drag selects a
/// rectangle of cells and Ctrl+C copies it as tab-separated rows.
fn cookies_view(
    cookies: &[ResponseCookie],
    jar: &CookieJar,
    method: HttpMethod,
    selection: Option<CookieSelection>,
    focus: &FocusHandle,
    viewer: &Entity<ResponseViewer>,
    scroll: &ScrollHandle,
) -> AnyElement {
    let accent = theme::http_method(method);
    let copy_viewer = viewer.clone();
    let scroller = div()
        .id("response-cookies")
        .debug_selector(|| "response-cookies".to_owned())
        .size_full()
        .overflow_scroll()
        .track_scroll(scroll)
        .track_focus(focus)
        .on_key_down(move |event, _, cx| {
            // Cells cannot host a text selection, so the table owns the
            // rectangle: Ctrl+C copies it as tab-separated rows.
            if event.keystroke.modifiers.secondary() && event.keystroke.key == "c" {
                let copied =
                    copy_viewer.update(cx, |viewer, cx| match viewer.cookie_selection_text() {
                        Some(text) => {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            true
                        }
                        None => false,
                    });
                if copied {
                    cx.stop_propagation();
                }
            }
        })
        .px(layout::PANE_PADDING)
        .py(space::S4);

    if cookies.is_empty() {
        let body = scroller
            .child(
                empty_state("response-cookies-empty", EmptyStateScale::Table)
                    .title(i18n::t(Key::ResponseCookiesEmpty))
                    .into_any_element(),
            )
            .into_any_element();
        return scroll_frame(
            viewer.clone(),
            "response-cookies-scrollbar",
            ScrollSource::Handle(scroll.clone()),
            Scrollbars::VERTICAL,
            body,
        )
        .flex_1()
        .min_h_0()
        .into_any_element();
    }

    let floors = cookie_column_floors();
    let values_kept = cookies.iter().any(|cookie| cookie.value.is_some());
    // One card per domain, in the order the response set them.
    let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
    for (index, cookie) in cookies.iter().enumerate() {
        match groups.last_mut() {
            Some((domain, indices)) if domain.eq_ignore_ascii_case(&cookie.domain) => {
                indices.push(index);
            }
            _ => groups.push((cookie.domain.as_str(), vec![index])),
        }
    }
    // The domain usually is the request's own host, so the common single-domain
    // response needs no title saying so. A cookie can name a parent domain, or
    // a response can mix domains, and then the title carries information the
    // request's host does not.
    let single_domain = groups.len() == 1;
    let cards = groups.into_iter().map(|(domain, indices)| {
        let mut card = div()
            .debug_selector(|| "response-cookies-card".to_owned())
            .flex()
            .flex_col()
            .w_full()
            .bg(theme::surface::raised())
            .rounded(radius::CONTROL)
            .overflow_hidden();
        if !single_domain {
            card = card.child(cookie_group_header(domain, indices.len()));
        }
        card.children(indices.iter().map(|&index| {
            cookie_row(
                cookies, jar, selection, focus, viewer, accent, &floors, index,
            )
        }))
    });
    let mut content = div()
        .flex()
        .flex_col()
        .gap(space::S8)
        .w_full()
        .child(cookie_column_labels())
        .children(cards);
    if !values_kept {
        content = content.child(
            div()
                .debug_selector(|| "response-cookies-values-note".to_owned())
                .px(space::S4)
                .py(space::S4)
                .text_role(type_role::META)
                .text_color(theme::text::tertiary())
                .child(i18n::t(Key::CookiesHistoryValuesNote)),
        );
    }
    let body = scroller.child(content).into_any_element();
    scroll_frame(
        viewer.clone(),
        "response-cookies-scrollbar",
        ScrollSource::Handle(scroll.clone()),
        Scrollbars::VERTICAL,
        body,
    )
    .flex_1()
    .min_h_0()
    .into_any_element()
}

/// One cookie row: six selectable cells sharing the table's selection state.
#[allow(clippy::too_many_arguments)]
fn cookie_row(
    cookies: &[ResponseCookie],
    jar: &CookieJar,
    selection: Option<CookieSelection>,
    focus: &FocusHandle,
    viewer: &Entity<ResponseViewer>,
    accent: Rgba,
    floors: &[f32; COOKIE_COLUMNS],
    index: usize,
) -> AnyElement {
    let roles = theme::accent_roles(accent);
    // One cell: clipped to its column, selectable as part of the table's
    // rectangle, and carrying a tooltip with exactly its own text rather than
    // the whole row's.
    let cell = |column: usize, color: Rgba, width: Option<f32>, role: TypeRole| {
        let text = cookie_cell_text(&cookies[index], jar, column);
        let selected = selection.is_some_and(|selection| selection.contains(index, column));
        let selector = cookie_cell_selector(index, column);
        let down_viewer = viewer.clone();
        let move_viewer = viewer.clone();
        let up_viewer = viewer.clone();
        let cell_focus = focus.clone();
        let column_width = cookie_column(width, floors[column]);
        let element = column_width
            .debug_selector(move || selector.clone())
            .pl(layout::COLUMN_INSET)
            .line_clamp(1)
            .text_ellipsis()
            .overflow_hidden()
            .text_role(role)
            .text_color(color);
        let element = if selected {
            element.bg(roles.selection_wash()).rounded(radius::ROW)
        } else {
            element
        };
        super::ui::clipped_label_showing(
            element,
            SharedString::from(format!("response-cookie-cell-{index}-{column}")),
            text.clone(),
            role,
        )
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, move |event, window, cx| {
            window.focus(&cell_focus);
            down_viewer.update(cx, |viewer, cx| {
                viewer.begin_cookie_selection(index, column, event.modifiers.shift, cx);
            });
        })
        .on_mouse_move(move |event, _, cx| {
            if event.pressed_button == Some(MouseButton::Left) {
                move_viewer.update(cx, |viewer, cx| {
                    viewer.extend_cookie_selection(index, column, cx);
                });
            }
        })
        .on_mouse_up(MouseButton::Left, move |_, _, cx| {
            up_viewer.update(cx, |viewer, cx| viewer.finish_cookie_selection(cx));
        })
        .child(text)
        .into_any_element()
    };

    let cookie = &cookies[index];
    let state = cookie_state(cookie, jar);
    div()
        .id(("response-cookie-row", index))
        .debug_selector({
            let selector = format!("response-cookie-row-{index}");
            move || selector.clone()
        })
        .flex()
        .items_center()
        .gap(space::S6)
        .h(layout::CONTROL)
        .px(space::S4)
        .hover(move |style| style.bg(roles.hover_wash()))
        .child(cell(
            0,
            roles.ink_primary(),
            Some(COOKIE_NAME_WIDTH),
            type_role::CODE_COMPACT,
        ))
        .child(cell(
            1,
            theme::text::secondary(),
            None,
            type_role::CODE_COMPACT,
        ))
        .child(cell(
            2,
            theme::text::tertiary(),
            Some(COOKIE_PATH_WIDTH),
            type_role::CODE_COMPACT,
        ))
        .child(cell(
            3,
            theme::text::tertiary(),
            Some(COOKIE_EXPIRY_WIDTH),
            type_role::MICRO,
        ))
        .child(cell(
            4,
            theme::text::tertiary(),
            Some(COOKIE_FLAGS_WIDTH),
            type_role::MICRO,
        ))
        .child(cell(
            5,
            state.color(),
            Some(COOKIE_STATE_WIDTH),
            type_role::MICRO,
        ))
        .into_any_element()
}

/// The attributes a cookie carries, as one compact label.
pub(crate) fn cookie_flags(cookie: &ResponseCookie) -> String {
    let mut flags: Vec<String> = Vec::new();
    if cookie.secure {
        flags.push(i18n::t(Key::CookieFlagSecure).to_owned());
    }
    if cookie.http_only {
        flags.push(i18n::t(Key::CookieFlagHttpOnly).to_owned());
    }
    if let Some(same_site) = &cookie.same_site {
        flags.push(format!(
            "{}={same_site}",
            i18n::t(Key::CookieAttributeSameSite)
        ));
    }
    if cookie.host_only {
        flags.push(i18n::t(Key::CookieHostOnly).to_owned());
    }
    if flags.is_empty() {
        "—".to_owned()
    } else {
        flags.join(", ")
    }
}

/// The completed response's display facts, derived once per render.
///
/// The chrome, notices, find bar, and section content each used to reread the
/// viewer and rederive `looks_json`, the binary state, and the section
/// visibility at every use. The snapshot reads them once and borrows the
/// response, so a renderer cannot see two different answers in one frame.
pub(crate) struct ResponseSnapshot<'a> {
    completed: &'a ResponsePresentation,
    section: ResponseSection,
    mode: ViewMode,
    event_stream: bool,
    looks_json: bool,
    offers_table: bool,
    binary: bool,
    text_view: bool,
    body_section: bool,
    shows_view_controls: bool,
    shows_find: bool,
    generation: u64,
}

impl<'a> ResponseSnapshot<'a> {
    fn build(viewer: &'a ResponseViewer) -> Self {
        let Some(completed) = viewer.completed.as_deref() else {
            unreachable!("the snapshot is built after render checks for a response");
        };
        let looks_json = viewer.looks_json();
        let binary = completed.preview.binary.is_some();
        let body_section = viewer.section == ResponseSection::Body;
        let text_view = matches!(
            viewer.mode,
            ViewMode::Pretty | ViewMode::Raw | ViewMode::Frames
        );
        Self {
            completed,
            section: viewer.section,
            mode: viewer.mode,
            event_stream: viewer.event_stream,
            offers_table: viewer.offers_table(),
            looks_json,
            binary,
            text_view,
            body_section,
            shows_view_controls: body_section && (looks_json || viewer.event_stream),
            shows_find: body_section && viewer.find_open,
            generation: viewer.response_generation,
        }
    }
}

impl ResponseViewer {
    /// Marks the bytes appended since the last paint as painted. The display
    /// rows are extended as bytes arrive, so this only clears the flag.
    fn refresh_stream_lines(&mut self) {
        if let Some(stream) = self.streaming.as_mut() {
            stream.dirty = false;
        }
    }

    /// The streaming presentation: status and headers as soon as they arrive,
    /// with the received bytes as Raw text. Parsed views, body search, and Copy
    /// body wait for the completed response, which replaces this presentation
    /// through [`Self::show`].
    fn render_streaming(
        &mut self,
        window: &mut Window,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.refresh_stream_lines();
        if let Some(stream) = self.streaming.as_mut() {
            if stream.view == ViewMode::Frames {
                stream.sync_follow_frames();
            } else {
                stream.sync_follow();
            }
        }
        let Some(stream) = self.streaming.as_ref() else {
            return div().into_any_element();
        };
        let viewer = cx.entity();
        let accent = theme::http_method(self.method);
        let roles = theme::accent_roles(accent);

        let body_tab_viewer = viewer.clone();
        let headers_tab_viewer = viewer.clone();
        let cookies_tab_viewer = viewer.clone();
        // A stream that will offer view controls once it completes (an event
        // stream or a JSON body) reserves their row now; a plain text stream
        // keeps the arrival note in the strip instead. Either way the completed
        // response occupies the same rows, so finishing does not reflow the
        // body under the reader.
        let reserves_view_row = stream.binary.is_none()
            && (stream.detection == StreamDetection::Frames || starts_json(stream.lines.text()));
        let mut strip = div()
            .flex()
            .items_center()
            .gap(space::S4)
            .px(layout::PANE_PADDING)
            .border_b(px(1.))
            .border_color(roles.border_subtle())
            .child(
                super::ui::tab(
                    i18n::t(Key::TabBody),
                    self.section == ResponseSection::Body,
                    accent,
                )
                .id("response-tab-body")
                .debug_selector(|| "response-tab-body".to_owned())
                .on_click(move |_, _, cx| {
                    body_tab_viewer.update(cx, |viewer, cx| {
                        viewer.set_section(ResponseSection::Body, cx);
                    });
                }),
            )
            .child(
                super::ui::tab(
                    i18n::t(Key::TabResponseHeaders),
                    self.section == ResponseSection::Headers,
                    accent,
                )
                .id("response-tab-headers")
                .debug_selector(|| "response-tab-headers".to_owned())
                .on_click(move |_, _, cx| {
                    headers_tab_viewer.update(cx, |viewer, cx| {
                        viewer.set_section(ResponseSection::Headers, cx);
                    });
                }),
            )
            .child(
                super::ui::tab(
                    i18n::t(Key::CookiesTitle),
                    self.section == ResponseSection::Cookies,
                    accent,
                )
                .id("response-tab-cookies")
                .debug_selector(|| "response-tab-cookies".to_owned())
                .on_click(move |_, _, cx| {
                    cookies_tab_viewer.update(cx, |viewer, cx| {
                        viewer.set_section(ResponseSection::Cookies, cx);
                    });
                }),
            )
            .child(div().flex_1());
        if self.section == ResponseSection::Body && !reserves_view_row {
            strip = strip.child(streaming_indicator(accent));
        }
        let toolbar: Option<AnyElement> =
            (self.section == ResponseSection::Body && reserves_view_row).then(|| {
                let mut row = div()
                    .id("response-stream-toolbar")
                    .debug_selector(|| "response-stream-toolbar".to_owned())
                    .flex()
                    .items_center()
                    .gap(space::S8)
                    .px(layout::PANE_PADDING)
                    .py(space::S4);
                if stream.detection == StreamDetection::Frames {
                    row = row.child(stream_view_controls(stream.view, roles, viewer.clone()));
                }
                row.child(div().flex_1())
                    .child(streaming_indicator(accent))
                    .into_any_element()
            });

        let content = self.render_streaming_content(window, stream, viewer.clone(), focused, cx);
        // The header save control is offered while streaming, so the card and
        // its confirmation paint here too, inside the same relative body area
        // the completed render uses.
        let capture_card = self.render_capture_card(roles, viewer.clone());
        let capture_saved = self.render_capture_saved(roles);

        // Only the shown text is capped, so the notice describes the preview
        // rather than a failure.
        let mut notices: Vec<AnyElement> = Vec::new();
        if stream.limited {
            notices.push(notice_block(
                "response-streaming-limited",
                i18n::t(Key::NoticeLimit),
                i18n::t(Key::StreamPreviewLimited).to_owned(),
            ));
        }
        if stream.view == ViewMode::Frames
            && stream
                .frames
                .as_ref()
                .is_some_and(|frames| frames.limited())
        {
            notices.push(notice_block(
                "response-frames-limited",
                i18n::t(Key::NoticeLimit),
                i18n::msg(
                    MessageKey::FramesLiveLimited,
                    &[
                        &format_count(MAX_FRAMES),
                        &(FRAMES_TEXT_LIMIT / (1024 * 1024)),
                    ],
                ),
            ));
        }

        div()
            .id("response-streaming")
            .debug_selector(|| "response-streaming".to_owned())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(space::S8)
            .children(notices)
            .child(strip)
            .children(toolbar)
            // The body area is the overlay's containing block, so the capture
            // card and its confirmation float above the stream without
            // entering the column.
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(content)
                    .children(capture_card)
                    .children(capture_saved),
            )
            .into_any_element()
    }

    /// The streaming body for the active section. Kept apart from the chrome so
    /// neither function outgrows the structural line budget.
    fn render_streaming_content(
        &self,
        window: &mut Window,
        stream: &Streaming,
        viewer: Entity<ResponseViewer>,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let accent = theme::http_method(self.method);
        let roles = theme::accent_roles(accent);
        match self.section {
            ResponseSection::Body => {
                let raw_body = || {
                    code_view(
                        "response-streaming-body",
                        stream.lines.clone(),
                        None,
                        None,
                        false,
                        stream.scroll.clone(),
                        self.hscrollbar(ScrollTarget::Streaming, &stream.scroll, viewer.clone()),
                        roles.ink_primary(),
                        Some(self.code_interaction(
                            ScrollTarget::Streaming,
                            viewer.clone(),
                            focused,
                        )),
                    )
                };
                let body = if let Some(meta) = &stream.binary {
                    // The body is counted, not decoded: the card names what is
                    // arriving and Save waits for the completed record.
                    self.binary_card(meta, stream.received, false, true, cx)
                } else if stream.view == ViewMode::Frames {
                    match &stream.frames {
                        Some(frames) => code_view(
                            "response-streaming-frames",
                            frames.lines(),
                            Some(frames.row_labels()),
                            None,
                            false,
                            stream.frames_scroll.clone(),
                            self.hscrollbar(
                                ScrollTarget::StreamingFrames,
                                &stream.frames_scroll,
                                viewer.clone(),
                            ),
                            roles.ink_primary(),
                            Some(self.code_interaction(
                                ScrollTarget::StreamingFrames,
                                viewer.clone(),
                                focused,
                            )),
                        ),
                        None => raw_body(),
                    }
                } else {
                    raw_body()
                };
                let prepaint_viewer = viewer.clone();
                let drag_viewer = viewer.clone();
                let vdrag_viewer = viewer.clone();
                let wheel_viewer = viewer.clone();
                div()
                    .id("response-streaming-region")
                    .debug_selector(|| "response-streaming-region".to_owned())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .px(layout::PANE_PADDING)
                    .child(
                        div()
                            .on_children_prepainted(move |_, _, cx| {
                                let viewer = prepaint_viewer.clone();
                                cx.defer(move |cx| {
                                    viewer.update(cx, |viewer, cx| {
                                        viewer.refresh_scrollbars(cx);
                                    });
                                });
                            })
                            .id("response-streaming-viewport")
                            .debug_selector(|| "response-streaming-viewport".to_owned())
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .rounded(radius::CONTROL)
                            .bg(theme::surface::input())
                            .on_drag_move::<HScrollDrag>(move |event, window, cx| {
                                drag_viewer.update(cx, |viewer, cx| {
                                    viewer.drag_hscroll(event, window, cx);
                                });
                            })
                            .on_drag_move::<VScrollDrag>(move |event, window, cx| {
                                vdrag_viewer.update(cx, |viewer, cx| {
                                    viewer.drag_vscroll(event, window, cx);
                                });
                            })
                            .on_scroll_wheel(move |event, window, cx| {
                                wheel_viewer.update(cx, |viewer, cx| {
                                    viewer.wheel_hscroll(event, window, cx);
                                });
                            })
                            .on_action({
                                let copy_viewer = viewer.clone();
                                move |action: &CopySelection, window, cx| {
                                    copy_viewer.update(cx, |viewer, cx| {
                                        viewer.copy_selection(action, window, cx);
                                    });
                                }
                            })
                            .on_action({
                                let select_all_viewer = viewer.clone();
                                move |action: &SelectAllBody, window, cx| {
                                    select_all_viewer.update(cx, |viewer, cx| {
                                        viewer.select_all_body(action, window, cx);
                                    });
                                }
                            })
                            .child(self.with_vscrollbar(body, viewer.clone())),
                    )
                    .into_any_element()
            }
            ResponseSection::Headers => {
                let rows = build_header_rows(&stream.headers);
                headers_view(
                    window,
                    &rows,
                    self.wrap_width,
                    roles,
                    self.copied,
                    self.saved_capture.as_ref().map(|saved| saved.source),
                    viewer.clone(),
                    &self.headers_scroll,
                )
            }
            // The headers may set cookies, but the jar only reports them once
            // the response ends, so the tab explains the wait.
            ResponseSection::Cookies => cookies_waiting_view(),
        }
    }
}

impl CaptureHost for ResponseViewer {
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

    fn capture_accent(&self, _cx: &App) -> Rgba {
        theme::http_method(self.method)
    }

    /// At most one floating surface in the body: a card replaces an open menu.
    fn capture_will_open(&mut self) {
        self.body_menu = None;
    }

    fn capture_return_focus(&self) -> FocusHandle {
        self.body_focus.clone()
    }

    fn saved_source_for(&self, source: &CaptureSource) -> SavedSource {
        match source {
            CaptureSource::Selection { .. } => SavedSource::Selection,
            CaptureSource::Header { index, .. } => SavedSource::Header(*index),
            // The row's id is what the control marks; the path is what the
            // card showed, so the two are joined here while both are live.
            CaptureSource::Tree { path } => self
                .tree_rows()
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| row.path.as_ref() == path.as_ref())
                        .map(|row| SavedSource::Tree(row.id))
                })
                .unwrap_or(SavedSource::Selection),
        }
    }
}

impl Render for ResponseViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A caret marks the selection anchor only while this view owns focus,
        // the same rule the editable fields follow: once another field takes
        // focus, the body is static content again.
        let focused = self.body_focus.is_focused(window);
        if self.streaming.is_some() {
            return self
                .render_streaming(window, focused, cx)
                .into_any_element();
        }
        // Wrapped rows depend on the width measured by the previous frame. The
        // reflow runs in the background; the rows already painted stay until
        // the latest target installs. Find matches are source offsets, so a
        // wrap never changes their count or requires a rescan here.
        if self.refresh_wrap(window, cx) {
            self.hscroll = None;
        }
        if self.completed.is_none() {
            return div().into_any_element();
        }
        // The chrome and each section read one snapshot, so they see the same
        // derived facts for the whole frame.
        self.refresh_snapshot_facts();
        let viewer = cx.entity();
        let view = ResponseSnapshot::build(self);
        debug_assert_eq!(view.generation, self.response_generation);
        debug_assert_eq!(view.binary, view.completed.preview.binary.is_some());

        let notices = self.render_notices(&view);
        let strip = self.render_strip(&view, viewer.clone());
        let toolbar = self.render_toolbar(&view, viewer.clone());
        let find_bar = self.render_find(&view, viewer.clone());
        let content = self.render_section(window, &view, viewer.clone(), focused, cx);
        let body_menu = self.render_body_menu(viewer.clone());
        let roles = self.roles();
        let capture_card = self.render_capture_card(roles, viewer);
        let capture_saved = self.render_capture_saved(roles);

        div()
            .id("response-completed")
            .debug_selector(|| "response-completed".to_owned())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(space::S8)
            .children(notices)
            .child(strip)
            .children(toolbar)
            // The body area is the overlay's containing block, so the find
            // widget floats above the content without entering the column.
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(content)
                    .children(find_bar)
                    .children(body_menu)
                    .children(capture_card)
                    .children(capture_saved),
            )
            .into_any_element()
    }
}

impl ResponseViewer {
    /// The section strip: tabs and, for a text body, Copy body.
    fn render_strip(&self, view: &ResponseSnapshot<'_>, viewer: Entity<ResponseViewer>) -> Div {
        let body_tab_viewer = viewer.clone();
        let headers_tab_viewer = viewer.clone();
        let cookies_tab_viewer = viewer.clone();
        let accent = theme::http_method(self.method);
        let roles = theme::accent_roles(accent);
        // The strip keeps the section tabs and Copy body. Its padding insets
        // the tabs, while the bottom border spans the panel's content width.
        let mut strip = div()
            .flex()
            .items_center()
            .gap(space::S4)
            .px(layout::PANE_PADDING)
            .border_b(px(1.))
            .border_color(roles.border_subtle())
            .child(
                super::ui::tab(
                    i18n::t(Key::TabBody),
                    view.section == ResponseSection::Body,
                    accent,
                )
                .id("response-tab-body")
                .debug_selector(|| "response-tab-body".to_owned())
                .on_click(move |_, _, cx| {
                    body_tab_viewer.update(cx, |viewer, cx| {
                        viewer.set_section(ResponseSection::Body, cx);
                    });
                }),
            )
            .child(
                super::ui::tab(
                    i18n::t(Key::TabResponseHeaders),
                    view.section == ResponseSection::Headers,
                    accent,
                )
                .id("response-tab-headers")
                .debug_selector(|| "response-tab-headers".to_owned())
                .on_click(move |_, _, cx| {
                    headers_tab_viewer.update(cx, |viewer, cx| {
                        viewer.set_section(ResponseSection::Headers, cx);
                    });
                }),
            )
            .child(
                super::ui::tab(
                    i18n::t(Key::CookiesTitle),
                    view.section == ResponseSection::Cookies,
                    accent,
                )
                .id("response-tab-cookies")
                .debug_selector(|| "response-tab-cookies".to_owned())
                .on_click(move |_, _, cx| {
                    cookies_tab_viewer.update(cx, |viewer, cx| {
                        viewer.set_section(ResponseSection::Cookies, cx);
                    });
                }),
            )
            .child(div().flex_1());

        // A binary body has no text to copy; it offers base64 of its bytes
        // instead, while a live response still retains them.
        if view.body_section {
            let live_binary = view.binary
                && view
                    .completed
                    .preview
                    .binary
                    .as_ref()
                    .is_some_and(|meta| meta.body_stored);
            if live_binary {
                let label: &'static str = if self.copied == Some(CopyTarget::Base64) {
                    i18n::t(Key::CommonCopied)
                } else {
                    i18n::t(Key::ResponseCopyBase64)
                };
                strip = strip.child(base64_copy_button(viewer.clone(), label, roles));
            } else if !view.binary {
                let label: &'static str = if self.copied == Some(CopyTarget::Body) {
                    i18n::t(Key::CommonCopied)
                } else {
                    i18n::t(Key::ResponseCopyBody)
                };
                strip = strip.child(body_copy_button(viewer.clone(), label, roles));
            }
        }
        strip
    }

    /// The view selector row under the tabs.
    fn render_toolbar(
        &self,
        view: &ResponseSnapshot<'_>,
        viewer: Entity<ResponseViewer>,
    ) -> Option<AnyElement> {
        // The view controls get their own row under the tabs. Keeping them out
        // of the strip leaves a narrow pane room for the tabs and Copy body.
        // Only the view selector lives here; the find field is a floating
        // overlay, so a text body without a selector has no extra row at all.
        view.shows_view_controls.then(|| {
            let active = view.mode;
            let accent = theme::http_method(self.method);
            let roles = theme::accent_roles(accent);
            let mut row = div()
                .debug_selector(|| "response-view-controls".to_owned())
                .flex()
                .items_center()
                .gap(space::S8)
                .px(layout::PANE_PADDING)
                .py(space::S4);
            if view.event_stream {
                // An event stream offers Frames and Raw only; a frame is
                // expanded from its own row.
                row = row.child(super::ui::segmented_control(false, accent).children([
                    view_button(
                        ViewMode::Frames,
                        active == ViewMode::Frames,
                        viewer.clone(),
                        roles,
                    ),
                    view_button(
                        ViewMode::Raw,
                        active == ViewMode::Raw,
                        viewer.clone(),
                        roles,
                    ),
                ]));
                row = row.child(div().flex_1());
            } else if view.looks_json {
                let mut modes = vec![ViewMode::Pretty, ViewMode::Tree];
                // A parsed preview knows whether it has a table. A large
                // unparsed array offers the segment provisionally so Table
                // can start the parse, as Pretty and Tree already do.
                if view.offers_table {
                    modes.push(ViewMode::Table);
                }
                modes.push(ViewMode::Raw);
                // The control is mouse-driven, so it hands no focus state
                // to the shared builder and paints no ring.
                row = row.child(
                    super::ui::segmented_control(false, accent).children(
                        modes
                            .into_iter()
                            .map(|mode| view_button(mode, mode == active, viewer.clone(), roles)),
                    ),
                );
                // Tree keeps its expansion controls on the trailing edge.
                row = row.child(div().flex_1());
            }

            if active == ViewMode::Tree {
                // A search temporarily owns the expansion state, so the
                // expansion controls step aside until it is cleared.
                if self.search.is_empty() {
                    let expand_viewer = viewer.clone();
                    let collapse_viewer = viewer.clone();
                    row = row
                        .child(
                            super::ui::ghost_button_with(
                                "response-expand-all",
                                i18n::t(Key::ResponseExpandAll),
                                roles,
                            )
                            .debug_selector(|| "response-expand-all".to_owned())
                            .h(px(24.))
                            .px(space::S8)
                            .text_role(type_role::MICRO)
                            .on_click(move |_, _, cx| {
                                expand_viewer.update(cx, |viewer, cx| viewer.expand_all(cx));
                            }),
                        )
                        .child(
                            super::ui::ghost_button_with(
                                "response-collapse-all",
                                i18n::t(Key::ResponseCollapseAll),
                                roles,
                            )
                            .debug_selector(|| "response-collapse-all".to_owned())
                            .h(px(24.))
                            .px(space::S8)
                            .text_role(type_role::MICRO)
                            .on_click(move |_, _, cx| {
                                collapse_viewer.update(cx, |viewer, cx| {
                                    viewer.collapse_all(cx);
                                });
                            }),
                        );
                }
            }
            row.into_any_element()
        })
    }

    /// Ctrl+F summons a floating find widget rather than a layout row. The
    /// bar hangs over the top of the body, so opening and closing it never
    /// moves the text under the reader.
    fn render_find(
        &self,
        view: &ResponseSnapshot<'_>,
        viewer: Entity<ResponseViewer>,
    ) -> Option<AnyElement> {
        view.shows_find.then(|| {
            let roles = self.roles();
            // A definite width gives the search field real room; a
            // shrink-to-fit bar would leave it at its minimum and strand
            // the count beside a sliver of a field. `max_w` keeps the bar
            // inside a narrow pane's body.
            let body = div()
                .debug_selector(|| "response-find-bar".to_owned())
                .w(px(300.))
                .max_w(gpui::relative(1.))
                .flex()
                .items_center()
                .gap(space::S6)
                .px(space::S8)
                .py(space::S4)
                .bg(theme::surface::overlay())
                .rounded(radius::CONTROL)
                .border_1()
                .border_color(roles.border_subtle())
                .shadow(vec![gpui::BoxShadow {
                    color: theme::surface::floating_shadow().into(),
                    offset: gpui::point(px(0.), px(6.)),
                    blur_radius: px(16.),
                    spread_radius: px(0.),
                }]);

            let mut body = if view.text_view {
                let mut body = body.child(
                    div()
                        .flex_1()
                        .min_w(px(60.))
                        .debug_selector(|| "response-body-search".to_owned())
                        .child(self.body_search.clone()),
                );
                // The count appears with the query, so the field keeps the
                // whole bar until there is something to report.
                if !self.body_query.is_empty() {
                    body = body.child(
                        div()
                            .flex_none()
                            .debug_selector(|| "response-body-search-count".to_owned())
                            .text_role(type_role::MICRO)
                            .text_color(theme::text::secondary())
                            .child(self.body_match_label()),
                    );
                }
                body
            } else if view.mode == ViewMode::Tree {
                body.child(
                    div()
                        .flex_1()
                        .min_w(px(60.))
                        .debug_selector(|| "response-tree-search".to_owned())
                        .child(self.tree_search.clone()),
                )
            } else {
                body
            };

            if view.text_view {
                let prev_viewer = viewer.clone();
                let next_viewer = viewer.clone();
                body = body
                    .child(
                        super::ui::icon_button_with("response-find-prev", "↑", roles).on_click(
                            move |_, _, cx| {
                                prev_viewer.update(cx, |viewer, cx| {
                                    viewer.advance_body_match(-1, cx);
                                });
                            },
                        ),
                    )
                    .child(
                        super::ui::icon_button_with("response-find-next", "↓", roles).on_click(
                            move |_, _, cx| {
                                next_viewer.update(cx, |viewer, cx| {
                                    viewer.advance_body_match(1, cx);
                                });
                            },
                        ),
                    );
            }

            let close_viewer = viewer.clone();
            body = body.child(super::ui::icon_button("response-find-close", "×").on_click(
                move |_, _, cx| {
                    close_viewer.update(cx, |viewer, cx| viewer.close_find(cx));
                },
            ));

            div()
                .debug_selector(|| "response-find".to_owned())
                .absolute()
                .top(space::S8)
                .left(layout::PANE_PADDING + space::S8)
                .right(layout::PANE_PADDING + space::S8)
                .flex()
                .justify_end()
                .child(body)
                .into_any_element()
        })
    }

    /// The warning and limit notices above the strip.
    fn render_notices(&self, view: &ResponseSnapshot<'_>) -> Vec<AnyElement> {
        let completed = view.completed;
        let mut notices: Vec<AnyElement> = Vec::new();
        // A shortened preview is a warning about what is shown, not a failed
        // request, so it leaves `danger` to the failure states.
        if let Some(notice) = completed.preview.notice() {
            notices.push(notice_block(
                "response-preview-notice",
                i18n::t(Key::NoticePreview),
                i18n::t(notice).to_owned(),
            ));
        }
        if view.section == ResponseSection::Body
            && view.mode == ViewMode::Frames
            && self.frames_body().is_some_and(|frames| frames.limited())
        {
            notices.push(notice_block(
                "response-frames-limited",
                i18n::t(Key::NoticeLimit),
                i18n::msg(
                    MessageKey::FramesPreviewLimited,
                    &[
                        &format_count(MAX_FRAMES),
                        &(FRAMES_TEXT_LIMIT / (1024 * 1024)),
                    ],
                ),
            ));
        }
        if view.section == ResponseSection::Body
            && view.mode == ViewMode::Raw
            && self.invalid_json
            && !view.event_stream
        {
            if self.preview_limited {
                let message: &'static str = if completed.preview.history_limited {
                    i18n::t(Key::ParseLimitedHistory)
                } else {
                    i18n::t(Key::ParseLimitedLive)
                };
                notices.push(notice_block(
                    "response-parse-limited",
                    i18n::t(Key::NoticeLimit),
                    message.to_owned(),
                ));
            } else {
                notices.push(notice_block(
                    "response-invalid-json",
                    i18n::t(Key::NoticeWarning),
                    i18n::t(Key::InvalidJson).to_owned(),
                ));
            }
        }
        if view.section == ResponseSection::Body
            && view.mode == ViewMode::Raw
            && self.table_unavailable
        {
            notices.push(notice_block(
                "response-table-unavailable",
                i18n::t(Key::NoticeWarning),
                i18n::t(Key::TableUnavailable).to_owned(),
            ));
        }
        if view.section == ResponseSection::Body {
            match (view.mode, self.parsed_body()) {
                (ViewMode::Pretty, Some(parsed)) if parsed.formatted_limited => {
                    notices.push(notice_block(
                        "response-formatted-limited",
                        i18n::t(Key::NoticeLimit),
                        i18n::t(Key::FormattedLimited).to_owned(),
                    ));
                }
                (ViewMode::Tree, Some(parsed)) if parsed.tree.limited => {
                    notices.push(notice_block(
                        "response-tree-limited",
                        i18n::t(Key::NoticeLimit),
                        i18n::msg(MessageKey::TreeLimited, &[&format_count(NODE_BUDGET)]),
                    ));
                }
                (ViewMode::Table, Some(parsed)) => {
                    if let Some(table) = &parsed.table {
                        let rows_limited = table.rows_limited();
                        let columns_limited = table.columns_limited();
                        if rows_limited || columns_limited {
                            let mut parts = Vec::new();
                            if rows_limited {
                                parts.push(i18n::msg(
                                    MessageKey::TableRowsLimited,
                                    &[&table.rows.len(), &table.total_rows],
                                ));
                            }
                            if columns_limited {
                                parts.push(i18n::msg(
                                    MessageKey::TableColumnsLimited,
                                    &[&table.columns.len(), &table.total_columns],
                                ));
                            }
                            notices.push(notice_block(
                                "response-table-limited",
                                i18n::t(Key::NoticeLimit),
                                i18n::msg(MessageKey::TableLimited, &[&counted::list(&parts)]),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        notices
    }

    /// The active section's content.
    fn render_section(
        &self,
        window: &mut Window,
        view: &ResponseSnapshot<'_>,
        viewer: Entity<ResponseViewer>,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match view.section {
            ResponseSection::Body => self.render_body_content(view, viewer, focused, cx),
            ResponseSection::Headers => {
                let rows = self.header_rows();
                headers_view(
                    window,
                    &rows,
                    self.wrap_width,
                    self.roles(),
                    self.copied,
                    self.saved_capture.as_ref().map(|saved| saved.source),
                    viewer.clone(),
                    &self.headers_scroll,
                )
            }
            ResponseSection::Cookies => cookies_view(
                &view.completed.cookies,
                &self.cookies,
                self.method,
                self.cookies_selection,
                &self.cookies_focus,
                &viewer,
                &self.cookies_scroll,
            ),
        }
    }

    /// The Body section: the binary card, empty and parsing states, or the
    /// active view inside the scrolling viewport.
    fn render_body_content(
        &self,
        view: &ResponseSnapshot<'_>,
        viewer: Entity<ResponseViewer>,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Shared scroll container for views that render a bounded
        // column of rows. The code views scroll inside their own
        // virtualized list instead.
        let body_scroll = || {
            div()
                .id("response-body")
                .debug_selector(|| "response-body".to_owned())
                .flex_1()
                .min_h_0()
                // Both axes scroll: a wide table stays reachable
                // instead of being clipped at the pane edge.
                .overflow_scroll()
                .flex()
                .flex_col()
                .gap(space::S2)
                .px(space::S12)
                .py(space::S4)
        };

        let body: AnyElement = if let Some(meta) = &view.completed.preview.binary {
            // A binary body is never decoded by default: the block states what
            // it is and offers the save and inspection actions. View as text is
            // the one explicit, bounded exception.
            if self.binary_as_text && meta.body_stored {
                self.binary_text_fallback(viewer.clone(), focused, cx)
            } else {
                self.binary_card(
                    meta,
                    view.completed.preview.size,
                    view.completed.preview.truncated,
                    false,
                    cx,
                )
            }
        } else if view.completed.body.is_empty() {
            // A truly empty body gets a composed block. A body that is
            // only whitespace still renders as text, because spaces are
            // its content.
            let title: &'static str = if view.event_stream {
                i18n::t(Key::FramesEmpty)
            } else {
                i18n::t(Key::ResponseBodyEmpty)
            };
            body_scroll()
                .child(
                    empty_state("response-body-empty", EmptyStateScale::Table)
                        .title(title)
                        .into_any_element(),
                )
                .into_any_element()
        } else if matches!(self.parsed, ParsedState::Parsing)
            || matches!(self.frames, FramesState::Preparing)
        {
            body_scroll()
                .child(
                    div()
                        .id("response-parsing")
                        .debug_selector(|| "response-parsing".to_owned())
                        .h(px(22.))
                        .px(space::S4)
                        .flex()
                        .items_center()
                        .text_role(type_role::META)
                        .text_color(theme::text::secondary())
                        .child(i18n::t(Key::ResponseParsing)),
                )
                .into_any_element()
        } else {
            self.render_body_modes(view, viewer.clone(), focused)
        };

        // A text response the server named as a file keeps its save actions
        // above the body, whichever view is showing it.
        let file_bar = if view.event_stream || view.completed.preview.binary.is_some() {
            None
        } else {
            self.text_file_bar(view, viewer.clone(), cx)
        };

        let prepaint_viewer = viewer.clone();
        let drag_viewer = viewer.clone();
        let vdrag_viewer = viewer.clone();
        let wheel_viewer = viewer.clone();
        div()
            .id("response-body-region")
            .debug_selector(|| "response-body-region".to_owned())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .px(layout::PANE_PADDING)
            .child(
                div()
                    .on_children_prepainted(move |_, _, cx| {
                        let viewer = prepaint_viewer.clone();
                        cx.defer(move |cx| {
                            viewer.update(cx, |viewer, cx| {
                                viewer.refresh_scrollbars(cx);
                            });
                        });
                    })
                    .id("response-viewport")
                    .debug_selector(|| "response-viewport".to_owned())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(radius::CONTROL)
                    .bg(theme::surface::input())
                    .on_drag_move::<HScrollDrag>(move |event, window, cx| {
                        drag_viewer.update(cx, |viewer, cx| {
                            viewer.drag_hscroll(event, window, cx);
                        });
                    })
                    .on_drag_move::<VScrollDrag>(move |event, window, cx| {
                        vdrag_viewer.update(cx, |viewer, cx| {
                            viewer.drag_vscroll(event, window, cx);
                        });
                    })
                    .on_scroll_wheel(move |event, window, cx| {
                        wheel_viewer.update(cx, |viewer, cx| {
                            viewer.wheel_hscroll(event, window, cx);
                        });
                    })
                    .on_action({
                        let copy_viewer = viewer.clone();
                        move |action: &CopySelection, window, cx| {
                            copy_viewer.update(cx, |viewer, cx| {
                                viewer.copy_selection(action, window, cx);
                            });
                        }
                    })
                    .on_action({
                        let select_all_viewer = viewer.clone();
                        move |action: &SelectAllBody, window, cx| {
                            select_all_viewer.update(cx, |viewer, cx| {
                                viewer.select_all_body(action, window, cx);
                            });
                        }
                    })
                    .children(file_bar)
                    .child(self.with_vscrollbar(body, viewer.clone())),
            )
            .into_any_element()
    }

    /// The active body view. A new mode adds one arm here.
    fn render_body_modes(
        &self,
        view: &ResponseSnapshot<'_>,
        viewer: Entity<ResponseViewer>,
        focused: bool,
    ) -> AnyElement {
        // The Frames cases reuse the same bounded scroll container as the
        // other non-code views.
        let body_scroll = || {
            div()
                .id("response-body")
                .debug_selector(|| "response-body".to_owned())
                .flex_1()
                .min_h_0()
                .overflow_scroll()
                .flex()
                .flex_col()
                .gap(space::S2)
                .px(space::S12)
                .py(space::S4)
        };
        match (view.mode, self.parsed_body()) {
            (ViewMode::Frames, _) => match self.frames_body() {
                Some(frames) if frames.count() == 0 => body_scroll()
                    .child(
                        empty_state("response-frames-empty", EmptyStateScale::Table)
                            .title(i18n::t(Key::FramesEmpty))
                            .into_any_element(),
                    )
                    .into_any_element(),
                Some(frames) => code_view(
                    "response-frames-body",
                    self.frames_lines()
                        .expect("a ready frames body has display rows"),
                    Some(frames.row_labels()),
                    self.code_search(),
                    false,
                    self.frames_scroll.clone(),
                    self.hscrollbar(ScrollTarget::Frames, &self.frames_scroll, viewer.clone()),
                    self.roles().ink_primary(),
                    Some(self.code_interaction(ScrollTarget::Frames, viewer.clone(), focused)),
                ),
                None => body_scroll().into_any_element(),
            },
            (ViewMode::Pretty, Some(parsed)) => code_view(
                "response-pretty-body",
                self.pretty_display_lines(parsed),
                None,
                self.code_search(),
                true,
                self.pretty_scroll.clone(),
                self.hscrollbar(ScrollTarget::Pretty, &self.pretty_scroll, viewer.clone()),
                self.roles().ink_primary(),
                Some(self.code_interaction(ScrollTarget::Pretty, viewer.clone(), focused)),
            ),
            (ViewMode::Tree, Some(_)) => {
                let rows = self.tree_rows().expect("a ready tree has flattened rows");
                if rows.is_empty() {
                    div()
                        .id("response-tree-no-matches")
                        .debug_selector(|| "response-tree-no-matches".to_owned())
                        .h(px(22.))
                        .px(space::S4)
                        .flex()
                        .items_center()
                        .text_role(type_role::META)
                        .text_color(theme::text::tertiary())
                        .child(i18n::t(Key::CommonNoMatches))
                        .into_any_element()
                } else {
                    tree_view(
                        rows,
                        viewer.clone(),
                        self.copied,
                        self.saved_capture.as_ref().map(|saved| saved.source),
                        self.tree_scroll.clone(),
                        self.roles(),
                    )
                }
            }
            (ViewMode::Table, Some(parsed)) => match &parsed.table {
                Some(table) => table_view(
                    table.clone(),
                    self.table_scroll.clone(),
                    self.hscrollbar(ScrollTarget::Table, &self.table_scroll, viewer.clone()),
                    self.roles(),
                ),
                None => code_view(
                    "response-raw-body",
                    self.raw_display_lines(),
                    None,
                    self.code_search(),
                    false,
                    self.raw_scroll.clone(),
                    self.hscrollbar(ScrollTarget::Raw, &self.raw_scroll, viewer.clone()),
                    self.roles().ink_primary(),
                    Some(self.code_interaction(ScrollTarget::Raw, viewer.clone(), focused)),
                ),
            },
            _ => code_view(
                "response-raw-body",
                self.raw_display_lines(),
                None,
                self.code_search(),
                false,
                self.raw_scroll.clone(),
                self.hscrollbar(ScrollTarget::Raw, &self.raw_scroll, viewer.clone()),
                self.roles().ink_primary(),
                Some(self.code_interaction(ScrollTarget::Raw, viewer.clone(), focused)),
            ),
        }
    }
}

/// Formats a node count with a thousands separator for the budget notice.
fn format_count(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::scrollbar::{SCROLLBAR_THICKNESS, vertical_bar_shown};
    use std::time::Duration;

    use gpui::{
        Bounds, Modifiers, MouseDownEvent, Point, ScrollDelta, Size, TestAppContext, TouchPhase,
        VisualTestContext,
    };
    use posthaste_core::history::StoredResponse;
    use posthaste_core::model::ResponseRecord;

    use crate::views::response_pane::{PREVIEW_LIMIT, preview_body, preview_stored_body};

    fn labels(rows: &[VisibleRow]) -> Vec<&str> {
        rows.iter().map(|row| row.label.as_str()).collect()
    }

    fn response(body: &[u8], truncated: bool) -> ResponseRecord {
        ResponseRecord {
            status: 200,
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("x-demo".into(), "yes".into()),
            ],
            body: Bytes::copy_from_slice(body),
            duration: Duration::from_millis(12),
            truncated,
            cookies: Vec::new(),
        }
    }

    /// One cookie as the response record describes it. `value` is `None` for
    /// metadata replayed from history.
    fn cookie(
        name: &str,
        value: Option<&str>,
        expires_at_ms: Option<u64>,
        stored: bool,
    ) -> ResponseCookie {
        ResponseCookie {
            name: name.to_owned(),
            value: value.map(str::to_owned),
            domain: "api.example.com".to_owned(),
            host_only: true,
            path: "/".to_owned(),
            expires_at_ms,
            secure: true,
            http_only: true,
            same_site: Some("Lax".to_owned()),
            stored,
        }
    }

    #[test]
    fn cookie_state_follows_the_live_jar() {
        let jar = CookieJar::default();
        let url =
            posthaste_core::cookies::draft_url("https://api.example.com/").expect("valid url");
        jar.store_set_cookie("session=abc; Path=/; Secure", &url);
        let stored = cookie("session", Some("abc"), None, true);
        assert_eq!(cookie_state(&stored, &jar), CookieState::Stored);

        jar.remove("api.example.com", "/", "session");
        assert_eq!(
            cookie_state(&stored, &jar),
            CookieState::Removed,
            "a cookie accepted at capture reports its removal"
        );
        assert_eq!(
            cookie_state(&cookie("other", Some("x"), None, false), &jar),
            CookieState::Rejected,
            "a cookie the jar never took stays rejected"
        );
    }

    /// The Chinese headers are wider than the English ones, so the floors have
    /// to follow the language: a squeezed pane must ellipsize a value, never
    /// the word that names the column.
    #[test]
    fn cookie_column_floors_follow_the_language() {
        let _guard = crate::test_globals::InterfaceGuard::take();
        let english = cookie_column_floors();
        assert!(
            english[0] < COOKIE_NAME_WIDTH
                && english[2] < COOKIE_PATH_WIDTH
                && english[3] < COOKIE_EXPIRY_WIDTH
                && english[4] < COOKIE_FLAGS_WIDTH,
            "English floors never widen a column past its preferred width"
        );
        assert_eq!(
            english[COOKIE_STATE_COLUMN], COOKIE_STATE_WIDTH,
            "the state column keeps its fixed width"
        );

        i18n::set_language(crate::i18n::Lang::Chinese);
        let chinese = cookie_column_floors();
        // "Path" and "路径" are four ASCII glyphs against two CJK glyphs, so
        // the model gives both the same room; "过期时间" is wider than
        // "Expires" and must widen its column.
        assert_eq!(chinese[2], english[2], "Path and 路径 ask for equal room");
        assert!(
            chinese[3] > english[3],
            "过期时间 asks for more room than Expires"
        );
        for (index, floor) in chinese.iter().enumerate() {
            let label = [
                Key::ColumnName,
                Key::ColumnValue,
                Key::ColumnPath,
                Key::ColumnExpires,
                Key::ColumnFlags,
                Key::CookieColumnState,
            ][index];
            let cells = display_width(i18n::t(label)) as f32;
            assert!(
                *floor >= cells * 6.,
                "the floor covers the label's own glyphs: {label:?}"
            );
        }
    }

    /// Hosts the viewer in a full-size pane over an empty jar. A bare
    /// `add_window_view` root sizes to its content, which would hide whether
    /// readouts are pinned to the pane's trailing edge. No test here asserts a
    /// row's live state; those check `cookie_state` instead.
    struct PaneHost {
        viewer: gpui::Entity<ResponseViewer>,
    }

    impl Render for PaneHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.viewer.clone())
        }
    }

    fn viewer_window(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<ResponseViewer>, &mut VisualTestContext) {
        let viewer =
            cx.update(|cx| cx.new(|cx| ResponseViewer::new(Arc::new(CookieJar::default()), cx)));
        let hosted = viewer.clone();
        let (_host, cx) = cx.add_window_view(move |_, _| PaneHost { viewer: hosted });
        (viewer, cx)
    }

    fn show(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        body: &[u8],
        truncated: bool,
    ) {
        present(viewer, cx, &response(body, truncated));
    }

    fn show_with_headers(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        headers: Vec<(String, String)>,
        body: &[u8],
        truncated: bool,
    ) {
        let mut response = response(body, truncated);
        response.headers = headers;
        present(viewer, cx, &response);
    }

    fn present(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        response: &ResponseRecord,
    ) {
        let headers = response.headers.clone();
        let cookies = response.cookies.clone();
        let preview = preview_body(response);
        let retained = response.body.clone();
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(headers, cookies, preview, retained, HttpMethod::Get, cx);
            });
        });
        redraw(cx);
    }

    fn png_headers() -> Vec<(String, String)> {
        vec![
            ("content-type".into(), "image/png".into()),
            (
                "content-disposition".into(),
                "attachment; filename=\"plot.png\"".into(),
            ),
        ]
    }

    fn text_file_headers() -> Vec<(String, String)> {
        vec![
            ("content-type".into(), "text/plain; charset=utf-8".into()),
            (
                "content-disposition".into(),
                "attachment; filename=\"notes.txt\"".into(),
            ),
        ]
    }

    fn redraw(cx: &mut VisualTestContext) {
        // gpui 0.2.2 replays a cached prepaint (and skips `debug_selector`
        // re-recording) unless the window is refreshing.
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear();
        });
    }

    fn open_find(viewer: &gpui::Entity<ResponseViewer>, cx: &mut VisualTestContext) {
        cx.update(|window, app| {
            viewer.update(app, |viewer, cx| viewer.open_find(window, cx));
        });
        redraw(cx);
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
    }

    /// Presents a response whose headers arrived, as the app does before the
    /// first body chunk.
    fn start_streaming(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        status: u16,
        headers: Vec<(String, String)>,
    ) {
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_streaming(status, headers, HttpMethod::Get, cx);
            });
        });
        redraw(cx);
    }

    fn append(viewer: &gpui::Entity<ResponseViewer>, cx: &mut VisualTestContext, bytes: &[u8]) {
        cx.update(|_, app| {
            viewer.update(app, |viewer, _| {
                viewer.append_streaming(bytes);
            });
        });
        redraw(cx);
    }

    fn stream_body(viewer: &gpui::Entity<ResponseViewer>, cx: &mut VisualTestContext) -> Vec<u8> {
        cx.update(|_, app| {
            viewer
                .read(app)
                .streaming
                .as_ref()
                .map(|stream| stream.body.clone())
                .unwrap_or_default()
        })
    }

    fn clipboard(cx: &mut VisualTestContext) -> String {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default()
    }

    /// The rows the next render would show. `debug_bounds` retains selectors
    /// from earlier frames, so absence is checked against this list instead.
    fn visible_labels(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        cx.update(|_, app| {
            let viewer = viewer.read(app);
            viewer
                .parsed_body()
                .map(|parsed| {
                    parsed
                        .tree
                        .filtered_rows(&viewer.search, &viewer.expanded)
                        .into_iter()
                        .map(|row| row.label.to_string())
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    #[gpui::test]
    async fn a_new_response_resets_mode_and_expansion(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty,
            "small JSON opens in the formatted view"
        );

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_mode(ViewMode::Tree, cx);
                viewer.toggle_node(1);
                cx.notify();
            });
        });
        redraw(cx);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Tree);
        assert!(
            cx.update(|_, app| viewer.read(app).expanded_ids().contains(&1)),
            "the expanded container is remembered"
        );

        show(&viewer, cx, b"plain text", false);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(
            cx.update(|_, app| viewer.read(app).expanded_ids().is_empty()),
            "expansion is cleared for the next response"
        );
    }

    /// Installs a reporter for user position changes and returns the log.
    #[allow(clippy::type_complexity)]
    fn position_reports(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut TestAppContext,
    ) -> std::rc::Rc<std::cell::RefCell<Vec<(ResponseSection, Option<ViewMode>)>>> {
        use std::cell::RefCell;
        use std::rc::Rc;

        let reports = Rc::new(RefCell::new(Vec::new()));
        let reporter = reports.clone();
        cx.update(|app| {
            viewer.update(app, |viewer, _| {
                viewer.set_on_position_change(move |section, view, _| {
                    reporter.borrow_mut().push((section, view));
                });
            });
        });
        reports
    }

    fn restore(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        section: ResponseSection,
        view: Option<ViewMode>,
    ) {
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.restore_position(section, view, cx));
        });
        redraw(cx);
    }

    /// A remembered section and view install on the first response and are
    /// not reported as a user choice.
    #[gpui::test]
    async fn a_remembered_position_opens_the_first_response(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let reports = position_reports(&viewer, cx);
        restore(&viewer, cx, ResponseSection::Cookies, Some(ViewMode::Tree));

        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        cx.update(|_, app| {
            let viewer = viewer.read(app);
            assert_eq!(viewer.section(), ResponseSection::Cookies);
            assert_eq!(
                viewer.mode(),
                ViewMode::Tree,
                "the remembered view beats the body's default"
            );
        });
        assert!(
            reports.borrow().is_empty(),
            "restoring a position is not a user choice"
        );
    }

    /// A remembered view applies only to the first response; the next one
    /// resets to its own default.
    #[gpui::test]
    async fn a_remembered_view_applies_once(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        restore(&viewer, cx, ResponseSection::Body, Some(ViewMode::Tree));

        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Tree);

        show(&viewer, cx, br#"{"second":true}"#, false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty,
            "a later response uses the body's default"
        );
    }

    /// A remembered view the body does not offer leaves the default in place.
    #[gpui::test]
    async fn a_remembered_view_the_body_does_not_offer_falls_back(cx: &mut TestAppContext) {
        // Frames into small JSON.
        let (viewer, cx) = viewer_window(cx);
        restore(&viewer, cx, ResponseSection::Body, Some(ViewMode::Frames));
        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );

        // Table into a JSON object, which has no table.
        let (viewer, cx) = viewer_window(cx);
        restore(&viewer, cx, ResponseSection::Body, Some(ViewMode::Table));
        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );

        // Any view into a binary body, which has no selector at all.
        let (viewer, cx) = viewer_window(cx);
        let reports = position_reports(&viewer, cx);
        restore(&viewer, cx, ResponseSection::Body, Some(ViewMode::Tree));
        show_with_headers(
            &viewer,
            cx,
            png_headers(),
            &[0x89, b'P', b'N', b'G', 0, 1, 2, 3],
            false,
        );
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(
            cx.debug_bounds("response-view-pretty").is_none(),
            "a binary body offers no view selector"
        );
        assert!(reports.borrow().is_empty());
    }

    /// Only user changes report: an automatic default stays silent, a section
    /// change reports no view, and an accepted view reports itself.
    #[gpui::test]
    async fn user_position_changes_report_and_defaults_do_not(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let reports = position_reports(&viewer, cx);

        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        assert!(
            reports.borrow().is_empty(),
            "the automatic Pretty default is not a choice"
        );

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_section(ResponseSection::Headers, cx);
                viewer.set_section(ResponseSection::Headers, cx);
                viewer.set_section(ResponseSection::Body, cx);
                viewer.set_mode(ViewMode::Tree, cx);
                viewer.set_mode(ViewMode::Frames, cx);
            });
        });
        assert_eq!(
            reports.borrow().as_slice(),
            [
                (ResponseSection::Headers, None),
                (ResponseSection::Body, None),
                (ResponseSection::Body, Some(ViewMode::Tree)),
            ],
            "a section reports no view, an ignored view reports nothing, and the accepted view reports itself"
        );
    }

    #[gpui::test]
    async fn metadata_and_header_rows_render_and_copy_name_value(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"ok":true}"#, false);

        for selector in ["response-tab-body", "response-tab-headers"] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "missing {selector} after render"
            );
        }
        // The status, duration, and size readouts belong to the response
        // pane's header, which the isolated viewer does not render.
        for selector in ["response-status", "response-duration", "response-size"] {
            assert!(
                cx.debug_bounds(selector).is_none(),
                "the viewer must leave {selector} to the pane header"
            );
        }
        assert_eq!(
            cx.update(|_, app| viewer.read(app).section()),
            ResponseSection::Body,
            "the body tab is the default"
        );

        click(cx, "response-tab-headers");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).section()),
            ResponseSection::Headers
        );
        for selector in [
            "response-headers",
            "response-header-row-0",
            "response-header-copy-0",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "missing {selector} after selecting the Headers tab"
            );
        }

        let header_copy_width = cx
            .debug_bounds("response-header-copy-1")
            .expect("header copy control")
            .size
            .width;
        click(cx, "response-header-copy-1");
        assert_eq!(clipboard(cx), "x-demo: yes");
        assert_eq!(
            cx.debug_bounds("response-header-copy-1")
                .expect("header copy control")
                .size
                .width,
            header_copy_width,
            "the Copied label must not resize the header control"
        );
        assert_eq!(header_copy_width, layout::COPY_HEADER);

        click(cx, "response-tab-body");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).section()),
            ResponseSection::Body
        );
        assert!(cx.debug_bounds("response-body").is_some());
    }

    /// Header rows, selectors, and copy text are built once per response and
    /// shared across repaints; a new response builds its own.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn header_rows_are_built_once_per_response(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![("x-one".into(), "1".into()), ("x-two".into(), "2".into())],
            b"ok",
            false,
        );
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).header_rows_built.get()),
            0,
            "the body section does not build header rows"
        );

        click(cx, "response-tab-headers");
        let built = cx.update(|_, app| viewer.read(app).header_rows_built.get());
        assert!(built >= 1);
        let first = cx.update(|_, app| viewer.read(app).header_rows());
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].name.as_ref(), "x-one");
        assert_eq!(first[1].value.as_ref(), "2");

        redraw(cx);
        redraw(cx);
        let again = cx.update(|_, app| viewer.read(app).header_rows());
        assert!(
            Rc::ptr_eq(&first, &again),
            "a repaint reuses the built header rows"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).header_rows_built.get()),
            built,
            "a repaint builds no header rows"
        );

        show_with_headers(
            &viewer,
            cx,
            vec![("x-three".into(), "3".into())],
            b"ok",
            false,
        );
        settle(cx);
        let rebuilt = cx.update(|_, app| viewer.read(app).header_rows_built.get());
        assert!(rebuilt > built, "a new response builds its header rows");
        let fresh = cx.update(|_, app| viewer.read(app).header_rows());
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].name.as_ref(), "x-three");
        assert!(
            !Rc::ptr_eq(&first, &fresh),
            "the previous response's rows are not reused"
        );
    }

    #[gpui::test]
    async fn streaming_text_grows_in_arrival_order_and_counts_bytes(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(
            &viewer,
            cx,
            200,
            vec![("content-type".into(), "text/plain".into())],
        );

        assert!(
            cx.debug_bounds("response-streaming-body").is_some(),
            "received bytes paint through the raw code view"
        );
        assert!(
            cx.debug_bounds("response-streaming-indicator").is_some(),
            "the body area says the response is still arriving"
        );

        let mut expected: Vec<u8> = Vec::new();
        for chunk in [&b"alpha"[..], &b"beta"[..], &b"gamma"[..]] {
            append(&viewer, cx, chunk);
            expected.extend_from_slice(chunk);
            assert_eq!(
                stream_body(&viewer, cx),
                expected,
                "each chunk appears once, in arrival order"
            );
            assert_eq!(
                cx.update(|_, app| viewer.read(app).streaming_meta())
                    .map(|meta| meta.received),
                Some(expected.len()),
                "the count follows the bytes, not the retained preview"
            );
        }

        assert!(
            cx.debug_bounds("response-view-controls").is_none(),
            "raw streaming text offers no parsed views or search"
        );
    }

    /// The live presentation reserves the completed body's chrome, so a
    /// finishing event stream neither pushes the rows down nor moves its view
    /// control.
    #[gpui::test]
    async fn finishing_an_event_stream_keeps_the_body_in_place(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = b"data: {\"a\":1}\n\n";
        start_streaming(&viewer, cx, 200, event_stream_headers());
        append(&viewer, cx, body);
        settle(cx);

        let live_viewport = cx
            .debug_bounds("response-streaming-viewport")
            .expect("the live body is laid out");
        let live_control = cx
            .debug_bounds("response-view-frames")
            .expect("the live stream offers Frames");

        show_event_stream(&viewer, cx, body, false);
        settle(cx);

        let completed_viewport = cx
            .debug_bounds("response-viewport")
            .expect("the completed body is laid out");
        let completed_control = cx
            .debug_bounds("response-view-frames")
            .expect("the completed stream offers Frames");
        assert_eq!(
            live_viewport, completed_viewport,
            "the body keeps its frame when the stream completes"
        );
        assert_eq!(
            live_control, completed_control,
            "the view control keeps its position when the stream completes"
        );
    }

    #[gpui::test]
    async fn an_append_marks_the_rows_for_the_next_frame(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());

        cx.update(|_, app| {
            viewer.update(app, |viewer, _| {
                viewer.append_streaming(b"hello");
            });
        });
        assert!(
            cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().dirty),
            "new bytes mark the display rows stale"
        );
        redraw(cx);
        assert!(
            !cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().dirty),
            "the next render rebuilds the rows"
        );
    }

    /// A live response is read at its tail: new bytes keep the last row in
    /// view, scrolling up pauses that, and returning to the bottom resumes it.
    #[gpui::test]
    async fn a_streaming_body_follows_its_tail_until_the_reader_scrolls_up(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());

        let body: String = (0..400).map(|index| format!("line {index:03}\n")).collect();
        append(&viewer, cx, body.as_bytes());
        settle(cx);

        let scroll = cx.update(|_, app| {
            viewer
                .read(app)
                .streaming
                .as_ref()
                .expect("the stream is presented")
                .scroll
                .clone()
        });
        let max = list_max(&scroll).height;
        assert!(max > px(0.), "the body overflows the pane");
        assert_eq!(
            list_offset(&scroll).y,
            -max,
            "the newest bytes stay in view"
        );

        let region = cx
            .debug_bounds("response-streaming-body")
            .expect("streaming body");
        wheel(cx, region.center(), 3.);
        let paused = list_offset(&scroll).y;
        assert!(paused > -max, "the wheel moved the view above the tail");

        append(&viewer, cx, b"more bytes\n");
        settle(cx);
        assert_eq!(
            list_offset(&scroll).y,
            paused,
            "new bytes do not drag a reader who scrolled up"
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().follow),
            "following stays paused above the tail"
        );

        wheel(cx, region.center(), -30.);
        append(&viewer, cx, b"tail\n");
        settle(cx);
        assert!(
            cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().follow),
            "reaching the bottom resumes following"
        );
        assert_eq!(
            list_offset(&scroll).y,
            -list_max(&scroll).height,
            "the tail stays in view again"
        );
    }

    /// The completed body replaces a followed stream in place: the reader stays
    /// at the tail instead of being thrown back to the first line.
    #[gpui::test]
    async fn a_completed_stream_keeps_the_tail_in_view(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());

        let body: String = (0..400).map(|index| format!("line {index:03}\n")).collect();
        append(&viewer, cx, body.as_bytes());
        settle(cx);

        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let scroll = cx.update(|_, app| viewer.read(app).raw_scroll.clone());
        let max = list_max(&scroll).height;
        assert!(max > px(0.), "the completed body overflows the pane");
        assert_eq!(
            list_offset(&scroll).y,
            -max,
            "the tail the reader was watching stays in view"
        );
    }

    #[gpui::test]
    async fn the_streaming_preview_stops_at_the_limit(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());

        let chunk = vec![b'a'; 64 * 1024];
        let chunks = STREAMING_LIMIT / chunk.len() + 2;
        for _ in 0..chunks {
            cx.update(|_, app| {
                viewer.update(app, |viewer, _| {
                    viewer.append_streaming(&chunk);
                });
            });
        }
        redraw(cx);

        let meta = cx
            .update(|_, app| viewer.read(app).streaming_meta())
            .expect("the stream is still presented");
        assert_eq!(meta.received, chunks * chunk.len());
        assert!(meta.limited, "bytes beyond the cap are counted, not shown");
        assert_eq!(
            stream_body(&viewer, cx).len(),
            STREAMING_LIMIT,
            "the retained preview stops at 512 KiB"
        );
        assert!(
            cx.debug_bounds("response-streaming-limited").is_some(),
            "the capped preview raises the same visible notice"
        );
    }

    #[gpui::test]
    async fn streaming_headers_are_reachable_before_completion(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 202, vec![("x-stream".into(), "yes".into())]);

        click(cx, "response-tab-headers");
        for selector in ["response-headers", "response-header-row-0"] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "missing {selector} while the body is still arriving"
            );
        }

        click(cx, "response-tab-body");
        assert!(cx.debug_bounds("response-streaming-body").is_some());
    }

    /// Every header row offers its own save control beside copy, including a
    /// row whose value is empty; the column labels offer none, and the value
    /// label still sits over its cells.
    #[gpui::test]
    async fn header_rows_offer_a_save_control(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![
                ("x-stream-id".into(), "abc".into()),
                ("x-empty".into(), String::new()),
            ],
            b"ok",
            false,
        );
        click(cx, "response-tab-headers");

        let labels = cx
            .debug_bounds("response-header-labels")
            .expect("the label band");
        for index in 0..2 {
            let save = cx
                .debug_bounds(leaked(format!("response-header-save-{index}")))
                .unwrap_or_else(|| panic!("missing response-header-save-{index}"));
            let row = cx
                .debug_bounds(leaked(format!("response-header-row-{index}")))
                .expect("the row");
            let copy = cx
                .debug_bounds(leaked(format!("response-header-copy-{index}")))
                .expect("the copy control");
            assert!(
                copy.left() < save.left(),
                "the save control follows copy on row {index}"
            );
            assert!(
                save.top() >= row.top() && save.bottom() <= row.bottom(),
                "the save control stays inside its row"
            );
            assert!(
                save.right() <= row.right(),
                "the row contains its trailing controls"
            );
            assert!(
                save.top() >= labels.bottom(),
                "the label band paints no save control"
            );
        }

        let value_label = cx
            .debug_bounds("response-header-value-label")
            .expect("the value label");
        for index in 0..2 {
            let value = cx
                .debug_bounds(leaked(format!("response-header-value-{index}")))
                .expect("the value cell");
            assert!(
                (value_label.left() - value.left()).abs() <= px(1.)
                    && (value_label.right() - value.right()).abs() <= px(1.),
                "the value label stays over row {index}'s value cell"
            );
        }
    }

    /// Activating a header's control opens the card at the click, with the
    /// header name and value prefilled and a source naming the header.
    #[gpui::test]
    async fn the_header_save_control_opens_the_card_prefilled(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![("x-stream-id".into(), "abc".into())],
            b"ok",
            false,
        );
        click(cx, "response-tab-headers");

        let bounds = cx
            .debug_bounds("response-header-save-0")
            .expect("the header save control");
        click(cx, "response-header-save-0");
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_source()),
            Some(CaptureSource::Header {
                index: 0,
                name: SharedString::from("x-stream-id"),
            })
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("x-stream-id")
        );
        assert_eq!(capture_value_text(&viewer, cx), "abc");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_anchor()),
            Some(bounds.center()),
            "the card opens at the click's window position"
        );
        assert!(
            capture_value_focused(&viewer, cx),
            "a prefilled name leaves the keyboard in the value field"
        );
    }

    /// The header control saves through the same handler and marks its row
    /// with the confirmation, whose timer a second save restarts.
    #[gpui::test]
    async fn the_header_save_control_saves_and_confirms(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![("x-stream-id".into(), "abc".into())],
            b"ok",
            false,
        );
        click(cx, "response-tab-headers");
        let calls = save_calls(&viewer, cx);

        click(cx, "response-header-save-0");
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[("x-stream-id".to_owned(), "abc".to_owned(), None)],
            "the header control saves its row's name and value"
        );

        // The app calls this after its workspace write; the viewer only
        // confirms the save it already handled.
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_capture_saved(SharedString::from("Saved x-stream-id to Defaults."), cx);
            });
        });
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).saved_capture().cloned()),
            Some(SavedCapture {
                source: SavedSource::Header(0),
                message: SharedString::from("Saved x-stream-id to Defaults."),
            }),
            "the confirmation names the header row"
        );
        assert!(
            cx.debug_bounds("response-header-save-0").is_some(),
            "the saved control keeps painting while it confirms"
        );

        cx.executor().advance_clock(Duration::from_millis(900));
        cx.run_until_parked();
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_capture_saved(SharedString::from("Saved x-stream-id again."), cx);
            });
        });
        redraw(cx);

        // The first timer would have fired by now; the second save replaced it.
        cx.executor().advance_clock(Duration::from_millis(900));
        cx.run_until_parked();
        assert!(
            cx.update(|_, app| viewer.read(app).saved_capture().is_some()),
            "a second save restarts the confirmation's timer"
        );

        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        redraw(cx);
        assert!(
            cx.update(|_, app| viewer.read(app).saved_capture().is_none()),
            "the restarted timer clears the confirmation"
        );
    }

    /// A streaming response's header rows offer the same control and save
    /// before the response completes.
    #[gpui::test]
    async fn a_streaming_header_can_be_saved(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, vec![("x-stream-id".into(), "abc".into())]);
        click(cx, "response-tab-headers");
        assert!(
            cx.debug_bounds("response-header-save-0").is_some(),
            "the save control is offered before the response completes"
        );
        let calls = save_calls(&viewer, cx);

        click(cx, "response-header-save-0");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_source()),
            Some(CaptureSource::Header {
                index: 0,
                name: SharedString::from("x-stream-id"),
            })
        );
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[("x-stream-id".to_owned(), "abc".to_owned(), None)],
            "a streaming header saves through the same handler"
        );
    }

    /// Completion replaces the stream and closes a card opened on a streaming
    /// header without writing; the completed table still offers the control.
    #[gpui::test]
    async fn completion_closes_the_header_card_without_saving(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, vec![("x-stream-id".into(), "abc".into())]);
        click(cx, "response-tab-headers");
        let calls = save_calls(&viewer, cx);
        click(cx, "response-header-save-0");
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));

        show_with_headers(
            &viewer,
            cx,
            vec![("x-stream-id".into(), "abc".into())],
            b"done",
            false,
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).capture_open()),
            "the completed response closes the card"
        );
        assert!(calls.borrow().is_empty(), "completion never saves");

        click(cx, "response-tab-headers");
        assert!(
            cx.debug_bounds("response-header-save-0").is_some(),
            "the completed response still offers the row's control"
        );
    }

    /// Duplicate header rows open their own values; a name the target defines
    /// needs the replace opt-in, the confirmation marks the row that saved,
    /// and an empty value saves as a defined value.
    #[gpui::test]
    async fn duplicate_header_rows_save_independently(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![
                ("set-cookie".to_owned(), "a=1; Path=/".to_owned()),
                ("set-cookie".to_owned(), "b=2; Path=/".to_owned()),
            ],
            b"ok",
            false,
        );
        click(cx, "response-tab-headers");

        // Each row opens its own value, even though the names match.
        click(cx, "response-header-save-0");
        assert_eq!(capture_value_text(&viewer, cx), "a=1; Path=/");
        click(cx, "response-capture-cancel");
        click(cx, "response-header-save-1");
        assert_eq!(capture_value_text(&viewer, cx), "b=2; Path=/");

        // The app rebuilds the catalog after a write; a target that now
        // defines the name asks for the same opt-in as a typed name.
        let catalog = CaptureCatalog::new(
            vec![CaptureScope::defaults(
                BTreeSet::from(["set-cookie".to_owned()]),
                BTreeSet::new(),
            )],
            CaptureTargetKey::Defaults,
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);
        click(cx, "response-capture-save");
        assert!(
            calls.borrow().is_empty(),
            "an existing name needs the replace opt-in"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        click(cx, "response-capture-overwrite");
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[("set-cookie".to_owned(), "b=2; Path=/".to_owned(), None)]
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_capture_saved(SharedString::from("Saved set-cookie."), cx);
            });
        });
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).saved_capture().cloned()),
            Some(SavedCapture {
                source: SavedSource::Header(1),
                message: SharedString::from("Saved set-cookie."),
            }),
            "the confirmation marks the row that saved"
        );

        // An empty value is a defined value.
        show_with_headers(
            &viewer,
            cx,
            vec![("x-empty".to_owned(), String::new())],
            b"ok",
            false,
        );
        click(cx, "response-tab-headers");
        let calls = save_calls(&viewer, cx);
        click(cx, "response-header-save-0");
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[("x-empty".to_owned(), String::new(), None)],
            "an empty header value saves as a defined value"
        );
    }

    #[gpui::test]
    async fn completion_replaces_the_stream_with_the_default_view(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        append(&viewer, cx, br#"{"ok":true}"#);
        assert!(
            cx.debug_bounds("response-body-search").is_none(),
            "body search waits for the completed response"
        );

        show(&viewer, cx, br#"{"ok":true}"#, false);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).streaming_meta()),
            None,
            "the completed response replaces the stream"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty,
            "the default-view rule applies at completion"
        );
        assert!(
            cx.debug_bounds("response-view-controls").is_some(),
            "the completed body offers Pretty, Tree, and Raw"
        );
        assert!(
            cx.debug_bounds("response-body-search").is_none(),
            "find waits for Ctrl+F even after a response completes"
        );
    }

    #[gpui::test]
    async fn a_new_stream_replaces_the_previous_response(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"old":true}"#, false);
        assert!(cx.debug_bounds("response-completed").is_some());

        start_streaming(&viewer, cx, 204, Vec::new());

        let meta = cx
            .update(|_, app| viewer.read(app).streaming_meta())
            .expect("the new stream is presented");
        assert_eq!(meta.status, 204);
        assert_eq!(meta.received, 0, "the previous body is not carried over");
        // The harness keeps selectors from frames of the same parity in its
        // rendered map, so a missing selector is checked through state.
        assert!(
            !cx.update(|_, app| viewer.read(app).has_response()),
            "the completed body is gone"
        );
    }

    #[gpui::test]
    async fn header_column_labels_sit_over_their_columns(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"ok":true}"#, false);
        click(cx, "response-tab-headers");

        assert!(cx.debug_bounds("response-header-labels").is_some());
        for (label, cell) in [
            ("response-header-name-label", "response-header-name-0"),
            ("response-header-value-label", "response-header-value-0"),
        ] {
            let label = cx.debug_bounds(label).expect("the column label");
            let cell = cx.debug_bounds(cell).expect("the cell");
            assert_eq!(
                label.origin.x, cell.origin.x,
                "{label:?} must start where its column does"
            );
        }
    }

    #[gpui::test]
    async fn a_long_header_stays_on_one_row_and_keeps_its_copy_action(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let response = response(b"{}", false);
        let preview = preview_body(&response);
        let retained = response.body.clone();
        let headers = vec![
            (
                "access-control-allow-methods".to_owned(),
                "GET,HEAD,POST,PUT,DELETE,OPTIONS,PATCH,CONNECT,TRACE".repeat(4),
            ),
            ("x-demo".to_owned(), "yes".to_owned()),
        ];
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(headers, Vec::new(), preview, retained, HttpMethod::Get, cx);
            });
        });
        redraw(cx);
        click(cx, "response-tab-headers");

        let pane = cx.debug_bounds("response-headers").expect("the section");
        let first = cx.debug_bounds("response-header-row-0").expect("first row");
        let second = cx
            .debug_bounds("response-header-row-1")
            .expect("second row");
        let copy = cx
            .debug_bounds("response-header-copy-0")
            .expect("copy control");

        assert_eq!(first.size.height, layout::CONTROL);
        assert_eq!(second.size.height, layout::CONTROL);
        assert_eq!(
            second.origin.y,
            first.origin.y + first.size.height,
            "a long header must not bleed into the row below it"
        );
        assert!(
            copy.origin.x + copy.size.width <= pane.origin.x + pane.size.width,
            "the copy action stays inside the pane"
        );
    }

    #[gpui::test]
    async fn the_cookies_tab_waits_for_the_response_to_complete(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        click(cx, "response-tab-cookies");

        assert!(
            cx.debug_bounds("response-cookies-waiting").is_some(),
            "a live response explains why cookies are not listed yet"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).section()),
            ResponseSection::Cookies
        );
    }

    #[gpui::test]
    async fn a_completed_response_without_cookies_says_so(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"ok", false);
        click(cx, "response-tab-cookies");

        assert!(
            cx.debug_bounds("response-cookies-empty").is_some(),
            "a response that set no cookies has an empty state"
        );
    }

    #[gpui::test]
    async fn a_long_headers_table_shows_a_bar_and_a_short_one_hides_it(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let many: Vec<(String, String)> = (0..60)
            .map(|index| (format!("x-header-{index}"), "value".to_owned()))
            .collect();
        show_with_headers(&viewer, cx, many, b"ok", false);
        click(cx, "response-tab-headers");
        settle(cx);

        let track = cx
            .debug_bounds("response-headers-scrollbar")
            .expect("an overflowing header table shows a bar");
        let thumb = cx
            .debug_bounds("response-headers-scrollbar-thumb")
            .expect("the bar has a thumb");
        assert_eq!(
            thumb.top(),
            track.top(),
            "a table that has not scrolled starts with its thumb at the top"
        );

        show_with_headers(
            &viewer,
            cx,
            vec![("content-type".into(), "text/plain".into())],
            b"ok",
            false,
        );
        click(cx, "response-tab-headers");
        settle(cx);
        assert!(
            !vertical_bar_shown(cx, "response-headers-scrollbar"),
            "a header table that fits shows no bar"
        );
    }

    #[gpui::test]
    async fn a_long_cookies_table_shows_a_bar_and_a_short_one_hides_it(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut record = response(b"ok", false);
        record.cookies = (0..40)
            .map(|index| cookie(&format!("c{index}"), Some("value"), None, false))
            .collect();
        present(&viewer, cx, &record);
        click(cx, "response-tab-cookies");
        settle(cx);

        let track = cx
            .debug_bounds("response-cookies-scrollbar")
            .expect("an overflowing cookie table shows a bar");
        let thumb = cx
            .debug_bounds("response-cookies-scrollbar-thumb")
            .expect("the bar has a thumb");
        assert_eq!(
            thumb.top(),
            track.top(),
            "a table that has not scrolled starts with its thumb at the top"
        );

        record.cookies = vec![cookie("session", Some("abc"), None, false)];
        present(&viewer, cx, &record);
        click(cx, "response-tab-cookies");
        settle(cx);
        assert!(
            !vertical_bar_shown(cx, "response-cookies-scrollbar"),
            "a cookie table that fits shows no bar"
        );
    }

    #[gpui::test]
    async fn live_cookies_list_values_attributes_and_session_expiry(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let response = response(b"{}", false);
        let preview = preview_body(&response);
        let cookies = vec![
            cookie("session", Some("abc"), Some(1_700_000_000_000), true),
            cookie("theme", Some("dark"), None, false),
        ];
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(
                    Vec::new(),
                    cookies,
                    preview,
                    response.body.clone(),
                    HttpMethod::Get,
                    cx,
                );
            });
        });
        redraw(cx);
        click(cx, "response-tab-cookies");

        for selector in [
            "response-cookie-row-0",
            "response-cookie-row-1",
            "response-cookie-name-0",
            "response-cookie-value-0",
            "response-cookies-card",
            "response-cookie-path-0",
            "response-cookie-expiry-0",
            "response-cookie-flags-0",
            "response-cookie-stored-0",
            // The second cookie has no expiry, so its cell says Session.
            "response-cookie-expiry-1",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector} is painted");
        }
        assert!(
            cx.debug_bounds("response-cookies-values-note").is_none(),
            "a live response keeps its values"
        );
    }

    #[gpui::test]
    async fn replayed_cookie_metadata_hides_values_and_explains_why(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let response = response(b"{}", false);
        let preview = preview_body(&response);
        let cookies = vec![
            cookie("session", None, Some(1_700_000_000_000), true),
            cookie("theme", None, None, true),
        ];
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(
                    Vec::new(),
                    cookies,
                    preview,
                    response.body.clone(),
                    HttpMethod::Get,
                    cx,
                );
            });
        });
        redraw(cx);
        click(cx, "response-tab-cookies");

        assert!(cx.debug_bounds("response-cookie-row-0").is_some());
        assert!(cx.debug_bounds("response-cookie-row-1").is_some());
        assert!(
            cx.debug_bounds("response-cookies-values-note").is_some(),
            "the table says history keeps attributes only"
        );
    }

    #[gpui::test]
    async fn an_empty_body_and_headers_use_the_composed_states(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let response = response(b"", false);
        let preview = preview_body(&response);
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(
                    Vec::new(),
                    Vec::new(),
                    preview,
                    response.body.clone(),
                    HttpMethod::Get,
                    cx,
                );
            });
        });
        redraw(cx);

        assert!(
            cx.debug_bounds("response-body-empty").is_some(),
            "a 204-style empty body gets the composed state"
        );
        assert!(
            cx.debug_bounds("response-raw-body").is_none(),
            "the empty body does not render an empty text block"
        );
        for selector in [
            "response-body",
            "response-tab-body",
            "response-tab-headers",
            "response-copy-body",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "the empty body keeps {selector}"
            );
        }

        click(cx, "response-tab-headers");
        assert!(
            cx.debug_bounds("response-headers-empty").is_some(),
            "a headerless response gets the composed state"
        );
    }

    #[gpui::test]
    async fn a_whitespace_body_still_renders_as_text(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"  \n\t ", false);

        assert!(
            cx.debug_bounds("response-body-empty").is_none(),
            "whitespace is body content, not an empty body"
        );
        assert!(cx.debug_bounds("response-raw-body").is_some());
    }

    #[gpui::test]
    async fn copy_feedback_returns_to_the_label_after_the_delay(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"plain text", false);

        let body_copy_width = cx
            .debug_bounds("response-copy-body")
            .expect("body copy control")
            .size
            .width;
        click(cx, "response-copy-body");
        assert_eq!(clipboard(cx), "plain text");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).copied()),
            Some(CopyTarget::Body),
            "the copy control confirms immediately"
        );
        assert_eq!(
            cx.debug_bounds("response-copy-body")
                .expect("body copy control")
                .size
                .width,
            body_copy_width,
            "the Copied label must not shift the view segment next to it"
        );
        assert_eq!(body_copy_width, layout::COPY_BODY);

        cx.executor()
            .advance_clock(COPY_FEEDBACK + Duration::from_millis(50));
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).copied()),
            None,
            "the confirmation clears after the delay"
        );
    }

    /// Opens the capture card the way the tree control and the body menu will:
    /// at a window point, with the source's name and value already in the
    /// fields.
    fn open_capture(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        anchor: Point<Pixels>,
        source: CaptureSource,
        name: &str,
        value: &str,
        collapsed_breaks: bool,
    ) {
        cx.update(|window, app| {
            viewer.update(app, |viewer, cx| {
                viewer.open_capture_card(
                    source,
                    anchor,
                    name.to_owned(),
                    value.to_owned(),
                    collapsed_breaks,
                    window,
                    cx,
                );
            });
        });
        redraw(cx);
    }

    /// One captured save: the name, the value, and the chosen environment slug.
    type SaveCall = (String, String, Option<String>);

    /// Records the arguments the card hands the app when it saves.
    fn save_calls(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut TestAppContext,
    ) -> std::rc::Rc<std::cell::RefCell<Vec<SaveCall>>> {
        use std::cell::RefCell;
        use std::rc::Rc;

        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorder = calls.clone();
        cx.update(|app| {
            viewer.update(app, |viewer, _| {
                viewer.set_on_save_variable(move |name, value, target, _, _| {
                    recorder
                        .borrow_mut()
                        .push((name, value, target.map(|slug| slug.to_string())));
                });
            });
        });
        calls
    }

    fn capture_value_text(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> String {
        cx.update(|_, app| {
            viewer
                .read(app)
                .capture
                .as_ref()
                .expect("the capture card is open")
                .value
                .read(app)
                .content()
                .to_owned()
        })
    }

    fn capture_name_focused(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> bool {
        cx.update(|window, app| {
            viewer
                .read(app)
                .capture
                .as_ref()
                .expect("the capture card is open")
                .name
                .read(app)
                .focus_handle()
                .is_focused(window)
        })
    }

    fn capture_value_focused(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> bool {
        cx.update(|window, app| {
            viewer
                .read(app)
                .capture
                .as_ref()
                .expect("the capture card is open")
                .value
                .read(app)
                .focus_handle()
                .is_focused(window)
        })
    }

    /// The suggestion list the card would paint, open or closed.
    fn capture_suggestions(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Vec<CaptureSuggestion> {
        cx.update(|_, app| {
            viewer
                .read(app)
                .capture
                .as_ref()
                .expect("the capture card is open")
                .suggestions
                .clone()
        })
    }

    fn capture_suggestions_open(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> bool {
        cx.update(|_, app| {
            viewer
                .read(app)
                .capture
                .as_ref()
                .expect("the capture card is open")
                .suggest_open
        })
    }

    /// Whether the target list is open. Painted debug bounds are never
    /// cleared, so the card's own state is the reliable witness.
    fn capture_target_menu_open(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> bool {
        cx.update(|_, app| {
            viewer
                .read(app)
                .capture
                .as_ref()
                .expect("the capture card is open")
                .target_menu_open
        })
    }

    /// Replaces the name field's text as typing would, firing its change
    /// callback and refreshing the suggestions.
    fn set_capture_name_input(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        text: &str,
    ) {
        cx.update(|window, app| {
            let input = viewer
                .read(app)
                .capture
                .as_ref()
                .expect("the capture card is open")
                .name
                .clone();
            input.update(app, |input, cx| {
                input.set_content(text.to_owned(), window, cx);
            });
        });
        redraw(cx);
    }

    /// The card keeps the source it was opened for, the name and value it was
    /// prefilled with, and paints every part of its frame.
    #[gpui::test]
    async fn a_capture_card_shows_its_source_name_and_value(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"name":"posthaste","token":"abc"}"#, false);

        let anchor = point(px(160.), px(160.));
        let source = CaptureSource::Tree {
            path: SharedString::from("/token"),
        };
        open_capture(&viewer, cx, anchor, source.clone(), "token", "abc", false);

        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_source()),
            Some(source),
            "the card remembers where its value came from"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("token")
        );
        assert_eq!(capture_value_text(&viewer, cx), "abc");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_anchor()),
            Some(anchor)
        );
        for selector in [
            "response-capture-card",
            "response-capture-source",
            "response-capture-name",
            "response-capture-value",
            "response-capture-target",
            "response-capture-target-chip",
            "response-capture-cancel",
            "response-capture-save",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "the card paints {selector}"
            );
        }
    }

    /// An array element arrives without a member name, so the reader starts in
    /// the name field; a named scalar starts at the value instead.
    #[gpui::test]
    async fn a_capture_card_starts_in_the_field_the_source_leaves_open(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"items":[1,2]}"#, false);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/items/[0]"),
            },
            "",
            "1",
            false,
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some(""),
            "an array element offers no member name"
        );
        assert!(
            capture_name_focused(&viewer, cx),
            "a blank name starts in the name field"
        );
        assert!(!capture_value_focused(&viewer, cx));

        show(&viewer, cx, br#"{"name":"posthaste"}"#, false);
        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/name"),
            },
            "name",
            "posthaste",
            false,
        );
        assert!(
            capture_value_focused(&viewer, cx),
            "a prefilled name starts in the value field"
        );
        assert!(!capture_name_focused(&viewer, cx));
    }

    /// Empty and whitespace-only names trim to nothing, so Save paints for the
    /// card's shape but a press writes nothing and leaves the card open.
    #[gpui::test]
    async fn an_empty_name_keeps_save_unavailable(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "",
            "abc",
            false,
        );
        assert!(cx.debug_bounds("response-capture-save").is_some());
        click(cx, "response-capture-save");
        assert!(calls.borrow().is_empty(), "an empty name writes nothing");
        assert!(
            cx.update(|_, app| viewer.read(app).capture_open()),
            "the card stays open while the name is missing"
        );

        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "   ",
            "abc",
            false,
        );
        click(cx, "response-capture-save");
        assert!(
            calls.borrow().is_empty(),
            "a whitespace name trims to the same empty name"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
    }

    /// A brace can never be referenced as `{{name}}`, so the card explains the
    /// problem and Save stays inert.
    #[gpui::test]
    async fn a_braced_name_shows_the_error_and_keeps_save_unavailable(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "",
            "abc",
            false,
        );
        // The blank name left the keyboard in the name field.
        cx.simulate_input("a{b");
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("a{b")
        );
        assert!(
            cx.debug_bounds("response-capture-braces").is_some(),
            "the card names the brace problem"
        );
        click(cx, "response-capture-save");
        assert!(calls.borrow().is_empty(), "a braced name writes nothing");
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
    }

    /// The notes follow the selected target: a defined name asks for an opt-in
    /// before Save, a private marker reports where the value stays, and a
    /// collapsed selection reports its lost line breaks.
    #[gpui::test]
    async fn the_card_notes_an_existing_name_a_private_marker_and_collapsed_breaks(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["token".to_owned()]),
                    BTreeSet::from(["token".to_owned()]),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "token",
            "abc",
            true,
        );
        for selector in [
            "response-capture-overwrite",
            "response-capture-name-exists",
            "response-capture-private",
            "response-capture-linebreaks",
            "response-capture-target-chip",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "the card shows {selector}"
            );
        }
        // The explanation row belongs to the card only while the opt-in is
        // unchecked; checking it shrinks the card by that row and its gap.
        let with_explanation = cx
            .debug_bounds("response-capture-card")
            .expect("the card is painted")
            .size
            .height;

        // The existing value is only replaced after the reader opts in.
        click(cx, "response-capture-save");
        assert!(
            calls.borrow().is_empty(),
            "an existing name writes nothing until the card opts in"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));

        click(cx, "response-capture-overwrite");
        let without_explanation = cx
            .debug_bounds("response-capture-card")
            .expect("the card is painted")
            .size
            .height;
        assert!(
            without_explanation < with_explanation,
            "checking the opt-in removes the explanation row"
        );
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[(
                "token".to_owned(),
                "abc".to_owned(),
                Some("staging".to_owned())
            )],
            "opting in saves into the selected target"
        );
    }

    /// The selector starts on the active environment and lists the defaults
    /// and every environment; choosing one changes where the save goes and
    /// clears the overwrite opt-in that described the previous target.
    #[gpui::test]
    async fn the_selector_starts_on_the_active_environment_and_saves_where_chosen(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["token".to_owned()]),
                    BTreeSet::new(),
                ),
                CaptureScope::environment_with_slug(
                    SharedString::from("production"),
                    SharedString::from("Production"),
                    BTreeSet::from(["token".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("production")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "token",
            "abc",
            false,
        );
        assert_eq!(
            cx.update(|_, app| {
                viewer
                    .read(app)
                    .capture_scope()
                    .environment_slug()
                    .map(|slug| slug.to_string())
            }),
            Some("production".to_owned()),
            "the card opens on the active environment"
        );

        click(cx, "response-capture-target-chip");
        for selector in [
            "response-capture-target-menu",
            "response-capture-target-option-0",
            "response-capture-target-option-1",
            "response-capture-target-option-2",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "the open selector lists {selector}"
            );
        }

        // `token` exists in Staging, so the opt-in appears only after choosing
        // that target. Switching to Production, which also defines the name,
        // clears the opt-in again: Save writes nothing until it is checked.
        click(cx, "response-capture-target-option-1");
        assert!(
            cx.debug_bounds("response-capture-overwrite").is_some(),
            "the chosen target's existing name asks for the opt-in"
        );
        click(cx, "response-capture-overwrite");
        click(cx, "response-capture-target-chip");
        click(cx, "response-capture-target-option-2");
        click(cx, "response-capture-save");
        assert!(
            calls.borrow().is_empty(),
            "the opt-in cleared with the target change"
        );
        click(cx, "response-capture-overwrite");
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[(
                "token".to_owned(),
                "abc".to_owned(),
                Some("production".to_owned())
            )],
            "the save goes to the chosen target"
        );
    }

    /// An existing name leaves Save unavailable until the opt-in is checked;
    /// editing the name afterwards clears the opt-in again.
    #[gpui::test]
    async fn the_opt_in_gates_save_and_resets_when_the_name_changes(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["TOKEN".to_owned(), "TOKEN2".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "TOKEN",
            "abc",
            false,
        );
        click(cx, "response-capture-save");
        assert!(
            calls.borrow().is_empty(),
            "the existing value is not replaced without the opt-in"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));

        click(cx, "response-capture-overwrite");
        // Type the new name through the live field: Save reads the field's
        // content, so a name set on the model alone would not reach it.
        set_capture_name_input(&viewer, cx, "TOKEN2");
        // The new name is also defined, so the cleared opt-in keeps Save
        // unavailable until it is checked for this name.
        click(cx, "response-capture-save");
        assert!(
            calls.borrow().is_empty(),
            "editing the name clears the opt-in"
        );
        click(cx, "response-capture-overwrite");
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[(
                "TOKEN2".to_owned(),
                "abc".to_owned(),
                Some("staging".to_owned())
            )],
            "the opt-in applies to the edited name"
        );
    }

    /// The selector is keyboard-operable: Enter opens the list, Up/Down move
    /// the highlight, Enter chooses, and Escape closes the list first.
    #[gpui::test]
    async fn the_target_selector_chooses_a_target_from_the_keyboard(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::new(),
                    BTreeSet::new(),
                ),
                CaptureScope::environment_with_slug(
                    SharedString::from("production"),
                    SharedString::from("Production"),
                    BTreeSet::new(),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "NEW",
            "abc",
            false,
        );
        // The chip takes focus when pressed; from there the list is keyboard
        // driven. Escape closes only the list, Enter reopens it.
        click(cx, "response-capture-target-chip");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        assert!(
            cx.update(|_, app| viewer.read(app).capture_open()),
            "Escape on an open list leaves the card open"
        );
        assert!(!capture_target_menu_open(&viewer, cx));

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        redraw(cx);
        assert!(
            cx.debug_bounds("response-capture-target-menu").is_some(),
            "Enter opens the list"
        );

        // Staging is the starting target; Down highlights Production, Enter
        // chooses it.
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        redraw(cx);
        assert!(
            !capture_target_menu_open(&viewer, cx),
            "choosing closes the list"
        );
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[(
                "NEW".to_owned(),
                "abc".to_owned(),
                Some("production".to_owned())
            )],
            "the keyboard chose the next target"
        );
    }

    /// Typing a prefix suggests the selected environment's names and the
    /// workspace defaults' names, ignores case, never offers another
    /// environment's names, and closes once the name is complete.
    #[gpui::test]
    async fn typing_a_name_suggests_the_target_and_default_keys(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(
                    BTreeSet::from(["defaultOnly".to_owned(), "shared_token".to_owned()]),
                    BTreeSet::new(),
                ),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["shared_token".to_owned(), "staging_token".to_owned()]),
                    BTreeSet::new(),
                ),
                CaptureScope::environment_with_slug(
                    SharedString::from("production"),
                    SharedString::from("Production"),
                    BTreeSet::from(["prod_only".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "",
            "abc",
            false,
        );

        // The blank name field has focus, so typing opens the list.
        cx.simulate_input("sta");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            capture_suggestions(&viewer, cx),
            vec![CaptureSuggestion {
                name: "staging_token".to_owned(),
                scope: VariableScope::Environment,
            }]
        );
        assert!(capture_suggestions_open(&viewer, cx));
        for selector in [
            "response-capture-suggestions",
            "response-capture-suggestion-0",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "the open list paints {selector}"
            );
        }

        // Matching ignores case; a shared name belongs to the environment.
        set_capture_name_input(&viewer, cx, "STA");
        assert_eq!(
            capture_suggestions(&viewer, cx),
            vec![CaptureSuggestion {
                name: "staging_token".to_owned(),
                scope: VariableScope::Environment,
            }]
        );
        set_capture_name_input(&viewer, cx, "sha");
        assert_eq!(
            capture_suggestions(&viewer, cx),
            vec![CaptureSuggestion {
                name: "shared_token".to_owned(),
                scope: VariableScope::Environment,
            }],
            "the environment overrides the default of the same name"
        );

        // A name only the defaults define is offered, marked as the defaults.
        set_capture_name_input(&viewer, cx, "def");
        assert_eq!(
            capture_suggestions(&viewer, cx),
            vec![CaptureSuggestion {
                name: "defaultOnly".to_owned(),
                scope: VariableScope::Defaults,
            }]
        );

        // Another environment's names are not suggested.
        set_capture_name_input(&viewer, cx, "pro");
        assert!(capture_suggestions(&viewer, cx).is_empty());
        assert!(!capture_suggestions_open(&viewer, cx));

        // A complete name closes the list instead of offering itself.
        set_capture_name_input(&viewer, cx, "staging_token");
        assert!(capture_suggestions(&viewer, cx).is_empty());
    }

    /// Choosing a suggestion fills the name field and writes nothing; the
    /// existing name then takes the opt-in before Save is available.
    #[gpui::test]
    async fn choosing_a_suggestion_fills_the_name_without_saving(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["accessToken".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "",
            "abc",
            false,
        );
        cx.simulate_input("acc");
        cx.run_until_parked();
        redraw(cx);
        click(cx, "response-capture-suggestion-0");

        assert!(
            calls.borrow().is_empty(),
            "choosing a suggestion does not save"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("accessToken")
        );
        assert!(!capture_suggestions_open(&viewer, cx));
        assert!(capture_name_focused(&viewer, cx));

        // The chosen name exists in the target, so the opt-in gates Save.
        click(cx, "response-capture-save");
        assert!(calls.borrow().is_empty());
        click(cx, "response-capture-overwrite");
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[(
                "accessToken".to_owned(),
                "abc".to_owned(),
                Some("staging".to_owned())
            )]
        );
    }

    /// Enter takes the highlighted suggestion while the list is open, arrow
    /// keys move the highlight, and Escape closes the list before the card.
    #[gpui::test]
    async fn the_suggestion_list_is_keyboard_operable(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["accessToken".to_owned(), "accountId".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "",
            "abc",
            false,
        );
        cx.simulate_input("acc");
        cx.run_until_parked();
        redraw(cx);

        // Enter accepts the top suggestion instead of saving the partial name.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        redraw(cx);
        assert!(
            calls.borrow().is_empty(),
            "Enter on an open list does not save"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("accessToken")
        );
        assert!(
            !capture_suggestions_open(&viewer, cx),
            "the complete name closes the list"
        );

        // Down highlights the second name; Enter fills it.
        set_capture_name_input(&viewer, cx, "acc");
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("accountId"),
            "Down moved the highlight to the second suggestion"
        );
        assert!(calls.borrow().is_empty());

        // Escape closes the list, and only a second Escape closes the card.
        set_capture_name_input(&viewer, cx, "acc");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert!(!capture_suggestions_open(&viewer, cx));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        assert!(!cx.update(|_, app| viewer.read(app).capture_open()));
        assert!(calls.borrow().is_empty(), "Escape never writes");
    }

    /// Tab takes the highlighted suggestion exactly as Enter does and leaves
    /// the keyboard in the name field; with the list closed it chooses nothing.
    #[gpui::test]
    async fn tab_accepts_the_highlighted_suggestion(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["accessToken".to_owned(), "accountId".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "",
            "abc",
            false,
        );
        cx.simulate_input("acc");
        cx.run_until_parked();
        redraw(cx);

        // Tab takes the top suggestion without saving.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        redraw(cx);
        assert!(
            calls.borrow().is_empty(),
            "Tab on an open list does not save"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("accessToken")
        );
        assert!(!capture_suggestions_open(&viewer, cx));
        assert!(capture_name_focused(&viewer, cx));

        // Down highlights the second name; Tab takes it.
        set_capture_name_input(&viewer, cx, "acc");
        assert!(capture_suggestions_open(&viewer, cx));
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("accountId"),
            "Down moved the highlight to the second suggestion"
        );
        assert!(!capture_suggestions_open(&viewer, cx));
        assert!(capture_name_focused(&viewer, cx));
        assert!(calls.borrow().is_empty());

        // With the list closed, Tab chooses nothing and changes nothing.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("accountId"),
            "Tab without an open list leaves the name alone"
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert!(calls.borrow().is_empty());
    }

    /// Choosing a suggestion closes the list even when the chosen name is
    /// still a prefix of other suggestions; editing the name reopens it.
    #[gpui::test]
    async fn choosing_a_prefix_suggestion_closes_the_list(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from([
                        "processId".to_owned(),
                        "processIdLong".to_owned(),
                        "processIdPort".to_owned(),
                    ]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "",
            "abc",
            false,
        );

        // The pointer picks the shortest name; the longer two still start with
        // it, and the list must close anyway.
        set_capture_name_input(&viewer, cx, "proc");
        assert_eq!(
            capture_suggestions(&viewer, cx)
                .into_iter()
                .map(|suggestion| suggestion.name)
                .collect::<Vec<_>>(),
            vec![
                "processId".to_owned(),
                "processIdLong".to_owned(),
                "processIdPort".to_owned(),
            ]
        );
        click(cx, "response-capture-suggestion-0");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("processId")
        );
        assert!(!capture_suggestions_open(&viewer, cx));

        // Enter and Tab close it the same way.
        set_capture_name_input(&viewer, cx, "proc");
        assert!(capture_suggestions_open(&viewer, cx));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("processId")
        );
        assert!(!capture_suggestions_open(&viewer, cx));

        set_capture_name_input(&viewer, cx, "proc");
        assert!(capture_suggestions_open(&viewer, cx));
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("processId")
        );
        assert!(!capture_suggestions_open(&viewer, cx));

        // Editing the chosen name reopens the fresh matches.
        set_capture_name_input(&viewer, cx, "processI");
        assert!(capture_suggestions_open(&viewer, cx));
        assert_eq!(capture_suggestions(&viewer, cx).len(), 3);
        assert!(calls.borrow().is_empty(), "choosing never saves");
    }

    /// The selected target scopes the suggestions: switching targets closes an
    /// open list, and the next prefix matches the new target and the defaults.
    #[gpui::test]
    async fn suggestions_follow_the_chosen_target(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(
                    BTreeSet::from(["shared_token".to_owned()]),
                    BTreeSet::new(),
                ),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["staging_token".to_owned()]),
                    BTreeSet::new(),
                ),
                CaptureScope::environment_with_slug(
                    SharedString::from("production"),
                    SharedString::from("Production"),
                    BTreeSet::from(["prod_only".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "",
            "abc",
            false,
        );
        set_capture_name_input(&viewer, cx, "sta");
        assert_eq!(
            capture_suggestions(&viewer, cx)
                .into_iter()
                .map(|suggestion| suggestion.name)
                .collect::<Vec<_>>(),
            vec!["staging_token".to_owned()]
        );

        // Choosing the workspace defaults closes the old list and changes the
        // names offered next.
        click(cx, "response-capture-target-chip");
        click(cx, "response-capture-target-option-0");
        assert!(!capture_suggestions_open(&viewer, cx));
        set_capture_name_input(&viewer, cx, "sta");
        assert!(
            capture_suggestions(&viewer, cx).is_empty(),
            "the environment's own name is not offered under the defaults"
        );
        set_capture_name_input(&viewer, cx, "sha");
        assert_eq!(
            capture_suggestions(&viewer, cx),
            vec![CaptureSuggestion {
                name: "shared_token".to_owned(),
                scope: VariableScope::Defaults,
            }]
        );
    }

    /// Opening, changing, and closing the suggestion list leaves the card where it
    /// was: the list floats below the name field instead of joining the card's
    /// column, so no suggestion ever resizes or moves the card.
    #[gpui::test]
    async fn suggestions_do_not_move_the_card(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let catalog = CaptureCatalog::new(
            vec![
                CaptureScope::defaults(BTreeSet::new(), BTreeSet::new()),
                CaptureScope::environment_with_slug(
                    SharedString::from("staging"),
                    SharedString::from("Staging"),
                    BTreeSet::from(["accessToken".to_owned(), "accountId".to_owned()]),
                    BTreeSet::new(),
                ),
            ],
            CaptureTargetKey::Environment(SharedString::from("staging")),
        );
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_capture_catalog(catalog, cx);
            });
        });

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Selection {
                view: ViewMode::Pretty,
            },
            "",
            "abc",
            false,
        );
        let card = cx
            .debug_bounds("response-capture-card")
            .expect("the card is open");
        let name_field = cx
            .debug_bounds("response-capture-name")
            .expect("the name field paints");
        let value_field = cx
            .debug_bounds("response-capture-value")
            .expect("the value field paints");

        // Opening the list hangs it below the name field and moves nothing.
        set_capture_name_input(&viewer, cx, "acc");
        assert!(capture_suggestions_open(&viewer, cx));
        let list = cx
            .debug_bounds("response-capture-suggestions")
            .expect("the list paints");
        assert_eq!(
            cx.debug_bounds("response-capture-card"),
            Some(card),
            "opening the list must not move or resize the card"
        );
        assert_eq!(
            cx.debug_bounds("response-capture-value"),
            Some(value_field),
            "the fields below the name field stay where they were"
        );
        assert!(
            list.top() >= name_field.bottom(),
            "the list floats below the name field"
        );
        assert!(
            (list.left() - name_field.left()).abs() <= px(1.),
            "the list aligns with the name field"
        );

        // Changing the matches and closing the list leave the card put too.
        set_capture_name_input(&viewer, cx, "access");
        assert!(capture_suggestions_open(&viewer, cx));
        assert_eq!(
            cx.debug_bounds("response-capture-card"),
            Some(card),
            "a new match set must not move the card"
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        assert!(
            !capture_suggestions_open(&viewer, cx),
            "Escape closes the list first"
        );
        assert_eq!(
            cx.debug_bounds("response-capture-card"),
            Some(card),
            "closing the list must not move the card"
        );
        assert_eq!(
            cx.debug_bounds("response-capture-value"),
            Some(value_field),
            "the value field stays where it was"
        );
    }

    /// Enter runs the same save as the button: the name is trimmed and the
    /// live field contents are what the app receives.
    #[gpui::test]
    async fn enter_saves_the_trimmed_name_and_the_typed_value(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "  token  ",
            "abc",
            false,
        );
        // The prefilled value is selected, so typing replaces it.
        cx.simulate_input("xyz");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(
            calls.borrow().as_slice(),
            &[("token".to_owned(), "xyz".to_owned(), None)],
            "the handler sees the trimmed name and the typed value"
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).capture_open()),
            "Enter closes the card"
        );
        assert!(
            cx.update(|window, app| viewer.read(app).body_focus.is_focused(window)),
            "Enter hands the keyboard back to the body"
        );
    }

    /// The Save button writes the prefilled value and returns the keyboard to
    /// the body, like Enter.
    #[gpui::test]
    async fn the_save_button_writes_and_returns_focus_to_the_body(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "token",
            "abc",
            false,
        );
        click(cx, "response-capture-save");

        assert_eq!(
            calls.borrow().as_slice(),
            &[("token".to_owned(), "abc".to_owned(), None)]
        );
        assert!(!cx.update(|_, app| viewer.read(app).capture_open()));
        assert!(cx.update(|window, app| viewer.read(app).body_focus.is_focused(window)));
    }

    /// An empty value is a definition, not a missing one: the card saves it.
    #[gpui::test]
    async fn an_empty_value_is_a_valid_definition(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":""}"#, false);
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "token",
            "",
            false,
        );
        click(cx, "response-capture-save");

        assert_eq!(
            calls.borrow().as_slice(),
            &[("token".to_owned(), String::new(), None)],
            "the empty value reaches the app as typed"
        );
    }

    /// Escape, Cancel, and an outside press all close the card without writing.
    /// The outside press is consumed, so it cannot move the body's selection.
    #[gpui::test]
    async fn cancel_escape_and_an_outside_press_write_nothing(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        let mut body = String::new();
        for index in 0..24 {
            body.push_str(&format!("line {index}\n"));
        }
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        let selection = cx.update(|_, app| viewer.read(app).selection.clone());
        assert!(selection.is_some(), "the drag selected text");
        let calls = save_calls(&viewer, cx);

        let anchor = point(px(160.), px(160.));
        let source = CaptureSource::Selection {
            view: ViewMode::Raw,
        };

        open_capture(&viewer, cx, anchor, source.clone(), "", "line 0", false);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        assert!(
            !cx.update(|_, app| viewer.read(app).capture_open()),
            "Escape closes the card"
        );
        assert!(calls.borrow().is_empty(), "Escape writes nothing");
        assert!(cx.update(|window, app| viewer.read(app).body_focus.is_focused(window)));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection,
            "Escape leaves the selection alone"
        );

        open_capture(&viewer, cx, anchor, source.clone(), "", "line 0", false);
        click(cx, "response-capture-cancel");
        assert!(
            !cx.update(|_, app| viewer.read(app).capture_open()),
            "Cancel closes the card"
        );
        assert!(calls.borrow().is_empty(), "Cancel writes nothing");
        assert!(cx.update(|window, app| viewer.read(app).body_focus.is_focused(window)));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection
        );

        open_capture(&viewer, cx, anchor, source, "", "line 0", false);
        let card = cx
            .debug_bounds("response-capture-card")
            .expect("the card paints");
        // The code cell starts left of the card, so the press is outside it;
        // it lands on body text that would otherwise start a new selection.
        let line = code_bounds(cx, "response-raw-body-code-3");
        let outside = point(line.left() + px(20.), line.center().y);
        assert!(
            outside.x < card.left() || outside.x > card.right(),
            "the press lands outside the card"
        );
        cx.simulate_click(outside, Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        assert!(
            !cx.update(|_, app| viewer.read(app).capture_open()),
            "an outside press closes the card"
        );
        assert!(calls.borrow().is_empty(), "an outside press writes nothing");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection,
            "the consuming press does not move the body's selection"
        );
    }

    /// A replacement response drops the value the card describes, so the card
    /// closes without writing.
    #[gpui::test]
    async fn replacing_the_response_closes_the_card_without_writing(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let calls = save_calls(&viewer, cx);

        open_capture(
            &viewer,
            cx,
            point(px(160.), px(160.)),
            CaptureSource::Tree {
                path: SharedString::from("/token"),
            },
            "token",
            "abc",
            false,
        );
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));

        show(&viewer, cx, br#"{"other":1}"#, false);
        assert!(
            !cx.update(|_, app| viewer.read(app).capture_open()),
            "a new response closes the card"
        );
        assert!(
            calls.borrow().is_empty(),
            "replacing the response writes nothing"
        );
    }

    /// The card starts at the anchor when it fits below, and flips above the
    /// anchor near the bottom edge instead of running past it. Either way the
    /// whole panel stays inside the window.
    #[gpui::test]
    async fn the_capture_card_flips_above_the_anchor_at_the_bottom_edge(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let viewport = cx.update(|window, _| window.viewport_size());
        let source = CaptureSource::Tree {
            path: SharedString::from("/token"),
        };

        let anchor = point(px(100.), px(100.));
        open_capture(&viewer, cx, anchor, source.clone(), "token", "abc", false);
        let card = cx
            .debug_bounds("response-capture-card")
            .expect("the card paints");
        assert_eq!(
            card.origin, anchor,
            "with room below, the card starts at the anchor"
        );
        assert!(
            card.right() <= viewport.width && card.bottom() <= viewport.height,
            "the card is fully inside the window"
        );

        show(&viewer, cx, br#"{"token":"abc"}"#, false);
        let low = point(px(100.), viewport.height - px(8.));
        open_capture(&viewer, cx, low, source, "token", "abc", false);
        let card = cx
            .debug_bounds("response-capture-card")
            .expect("the flipped card paints");
        // The anchored origin rounds to whole pixels, so the flipped top may
        // sit a half pixel away from the arithmetic one.
        assert!(
            card.bottom() <= low.y + px(1.),
            "near the bottom edge the card flips above the anchor"
        );
        assert!(
            card.top() >= px(0.) && card.right() <= viewport.width,
            "the flipped card is still fully inside the window"
        );
    }

    #[gpui::test]
    async fn clicking_a_disclosure_shows_and_hides_children(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        click(cx, "response-view-tree");

        assert!(cx.debug_bounds("response-tree-row-1").is_some());
        assert!(
            cx.debug_bounds("response-tree-row-2").is_none(),
            "nested containers start collapsed"
        );

        click(cx, "response-tree-toggle-1");
        assert!(cx.debug_bounds("response-tree-row-2").is_some());
        assert!(cx.update(|_, app| viewer.read(app).expanded_ids().contains(&1)));
        assert!(visible_labels(&viewer, cx).contains(&"inner".to_owned()));

        click(cx, "response-tree-toggle-1");
        assert!(
            !cx.update(|_, app| viewer.read(app).expanded_ids().contains(&1)),
            "the second click collapses the container"
        );
        assert!(
            !visible_labels(&viewer, cx).contains(&"inner".to_owned()),
            "a collapsed container hides its children"
        );
    }

    #[gpui::test]
    async fn tree_and_raw_toggle_preserves_expansion(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        click(cx, "response-view-tree");
        click(cx, "response-tree-toggle-1");
        assert!(cx.debug_bounds("response-tree-row-2").is_some());

        click(cx, "response-view-raw");
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(cx.debug_bounds("response-raw-body").is_some());

        click(cx, "response-view-tree");
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Tree);
        assert!(
            visible_labels(&viewer, cx).contains(&"inner".to_owned()),
            "expansion survives the round trip"
        );

        show(&viewer, cx, b"not json", false);
        assert!(cx.debug_bounds("response-raw-body").is_some());
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(
            !cx.update(|_, app| viewer.read(app).has_tree()),
            "non-JSON bodies have no tree to toggle"
        );
    }

    #[gpui::test]
    async fn section_tabs_keep_tree_state(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"outer":{"inner":1}}"#, false);
        click(cx, "response-view-tree");
        click(cx, "response-tree-toggle-1");
        assert!(cx.debug_bounds("response-tree-row-2").is_some());

        click(cx, "response-tab-headers");
        assert!(cx.debug_bounds("response-headers").is_some());

        click(cx, "response-tab-body");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Tree,
            "the Tree/Raw choice survives a section switch"
        );
        assert!(
            visible_labels(&viewer, cx).contains(&"inner".to_owned()),
            "expansion survives a section switch"
        );
    }

    #[gpui::test]
    async fn large_previews_show_the_notice_and_body_is_bounded(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = vec![b'a'; PREVIEW_LIMIT + 10];
        show(&viewer, cx, &body, false);

        assert!(cx.debug_bounds("response-preview-notice").is_some());
        let bounds = cx
            .debug_bounds("response-body")
            .expect("body region is rendered");
        assert!(bounds.size.height > px(0.), "the body region has height");
        assert!(bounds.size.width > px(0.), "the body region has width");
    }

    #[gpui::test]
    async fn copy_body_uses_the_full_retained_body(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = vec![b'a'; PREVIEW_LIMIT + 1_000];
        show(&viewer, cx, &body, false);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).preview_len()),
            PREVIEW_LIMIT,
            "the preview stops at the 5 MiB boundary"
        );
        click(cx, "response-copy-body");
        let copied = clipboard(cx);
        assert_eq!(copied.len(), body.len());
        assert!(copied.bytes().all(|byte| byte == b'a'));
    }

    #[gpui::test]
    async fn truncated_notice_is_shown_and_copy_is_lossy_utf8(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, &[0xff, b'o', b'k'], true);

        assert!(cx.debug_bounds("response-preview-notice").is_some());
        click(cx, "response-copy-body");
        assert_eq!(clipboard(cx), "\u{fffd}ok");
    }

    #[gpui::test]
    async fn history_notice_and_copy_use_the_stored_body(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let stored = StoredResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: "{\"stored\":true}".into(),
            body_bytes: 600_000,
            body_limited: true,
            truncated: false,
            binary: None,
            cookies: Vec::new(),
        };
        let preview = preview_stored_body(&stored);
        let bytes = Bytes::copy_from_slice(preview.text.as_bytes());
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(
                    stored.headers.clone(),
                    stored.cookies.clone(),
                    preview,
                    bytes,
                    HttpMethod::Get,
                    cx,
                );
            });
        });
        redraw(cx);

        assert!(cx.debug_bounds("response-preview-notice").is_some());
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty,
            "stored history bodies use the same default as live responses"
        );
        click(cx, "response-copy-body");
        assert_eq!(clipboard(cx), "{\"stored\":true}");
    }

    #[gpui::test]
    async fn json_defaults_follow_the_preview_size(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"name":"posthaste"}"#, false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        assert!(cx.debug_bounds("response-pretty-body").is_some());

        // Above the threshold the body opens raw and stays unparsed until a
        // parsed view is requested.
        let large = format!(r#"{{"pad":"{}"}}"#, "x".repeat(FORMAT_DEFAULT_LIMIT + 1));
        show(&viewer, cx, large.as_bytes(), false);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(
            !cx.update(|_, app| viewer.read(app).has_tree()),
            "a large preview is not parsed on arrival"
        );
        assert!(cx.debug_bounds("response-raw-body").is_some());

        click(cx, "response-view-pretty");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        assert!(
            cx.update(|_, app| viewer.read(app).has_tree()),
            "choosing a parsed view parses the body"
        );
        assert!(cx.debug_bounds("response-pretty-body").is_some());
    }

    #[gpui::test]
    async fn a_large_pretty_body_renders_only_nearby_rows(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body: Vec<String> = (0..2_000).map(|index| index.to_string()).collect();
        let body = format!("[{}]", body.join(","));
        show(&viewer, cx, body.as_bytes(), false);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        assert!(cx.debug_bounds("response-pretty-body").is_some());
        assert!(
            cx.debug_bounds("response-pretty-body-line-0").is_some(),
            "the first formatted row is in the viewport"
        );
        assert!(
            cx.debug_bounds("response-pretty-body-line-1500").is_none(),
            "a far row is not laid out or painted"
        );
    }

    #[gpui::test]
    async fn a_long_raw_line_is_split_into_display_rows(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = vec![b'a'; 100_000];
        show(&viewer, cx, &body, false);

        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(cx.debug_bounds("response-raw-body").is_some());
        assert!(
            cx.debug_bounds("response-raw-body-line-0").is_some(),
            "the first chunk of the single line is visible"
        );
        assert!(
            cx.debug_bounds("response-raw-body-line-1").is_some(),
            "the line continues on a second display row"
        );
        assert!(
            cx.debug_bounds("response-raw-body-line-150").is_none(),
            "a chunk far below the first screen is not laid out or painted"
        );

        click(cx, "response-copy-body");
        let copied = clipboard(cx);
        assert_eq!(copied.len(), body.len());
        assert!(copied.bytes().all(|byte| byte == b'a'));
    }

    #[gpui::test]
    async fn a_small_invalid_body_opens_raw_with_the_selector(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"{not json}", false);

        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(
            cx.debug_bounds("response-view-tree").is_some(),
            "a JSON-looking body keeps the view selector"
        );
        assert!(
            cx.debug_bounds("response-invalid-json").is_none(),
            "the warning waits for a parsed view to be requested"
        );

        click(cx, "response-view-tree");
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(cx.debug_bounds("response-invalid-json").is_some());
        assert!(cx.debug_bounds("response-raw-body").is_some());
    }

    #[gpui::test]
    async fn tree_search_and_expansion_controls_work_together(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(
            &viewer,
            cx,
            br#"{"outer":{"inner":1},"other":{"hidden":2}}"#,
            false,
        );
        click(cx, "response-view-tree");

        assert!(
            cx.debug_bounds("response-tree-search").is_none(),
            "the tree find waits for Ctrl+F"
        );
        assert!(cx.debug_bounds("response-expand-all").is_some());
        assert!(cx.debug_bounds("response-collapse-all").is_some());

        click(cx, "response-expand-all");
        assert!(visible_labels(&viewer, cx).contains(&"inner".to_owned()));

        click(cx, "response-collapse-all");
        assert_eq!(
            visible_labels(&viewer, cx),
            vec![String::new()],
            "collapse all leaves only the root row"
        );

        open_find(&viewer, cx);
        assert!(cx.debug_bounds("response-tree-search").is_some());
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_search("inner".to_owned(), cx));
        });
        redraw(cx);
        let labels = visible_labels(&viewer, cx);
        assert!(labels.contains(&"inner".to_owned()));
        assert!(
            !labels.contains(&"hidden".to_owned()),
            "non-matching branches are filtered out"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).search_query().to_owned()),
            "inner"
        );
        // The expansion controls are only built while the query is empty, and
        // the harness keeps selectors across same-parity frames, so the swap
        // is checked through the state the render reads.
        assert!(
            !cx.update(|_, app| viewer.read(app).search.is_empty()),
            "the search owns the expansion state"
        );

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_search("zzz".to_owned(), cx));
        });
        redraw(cx);
        assert!(visible_labels(&viewer, cx).is_empty());
        assert!(cx.debug_bounds("response-tree-no-matches").is_some());

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_search(String::new(), cx));
        });
        redraw(cx);
        assert_eq!(
            visible_labels(&viewer, cx),
            vec![String::new()],
            "clearing the query restores the stored expansion"
        );
        assert!(cx.debug_bounds("response-expand-all").is_some());
    }

    /// The flattened tree rows are built once per tree, expansion, and query
    /// state and shared across repaints. Each input change rebuilds them, while
    /// clearing a search reuses the visible rows it replaced.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn tree_rows_are_flattened_once_and_invalidated_by_their_inputs(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        // Exactly 2000 nodes: the root array plus its 1999 scalar items, the
        // tree budget's full size.
        let items: Vec<String> = (0..1_999).map(|index| index.to_string()).collect();
        let body = format!("[{}]", items.join(","));
        show(&viewer, cx, body.as_bytes(), false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).parsed_body().unwrap().tree.node_count()),
            NODE_BUDGET
        );
        click(cx, "response-view-tree");
        settle(cx);

        let flattens = cx.update(|_, app| viewer.read(app).tree_flattens.get());
        let visible = cx
            .update(|_, app| viewer.read(app).tree_rows())
            .expect("a ready tree has rows");
        assert!(flattens > 0);
        assert!(!visible.is_empty());

        // A repaint shares the cached rows: no second flatten and no row text
        // is rebuilt (the row strings are handles cloned from the nodes).
        redraw(cx);
        redraw(cx);
        let again = cx
            .update(|_, app| viewer.read(app).tree_rows())
            .expect("a ready tree has rows");
        assert!(
            Rc::ptr_eq(&visible, &again),
            "a repaint reuses the flattened row list"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).tree_flattens.get()),
            flattens,
            "a repaint performs no flatten"
        );

        // A new query rebuilds the filtered list exactly once.
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_search("1".to_owned(), cx);
            });
        });
        redraw(cx);
        let filtered = cx
            .update(|_, app| viewer.read(app).tree_rows())
            .expect("a ready tree has rows");
        let after_search = cx.update(|_, app| viewer.read(app).tree_flattens.get());
        assert_eq!(after_search, flattens + 1, "a new query flattens once");
        assert!(
            !Rc::ptr_eq(&visible, &filtered),
            "the filtered rows are a different list"
        );
        assert!(
            !filtered.is_empty() && filtered.len() < visible.len(),
            "the search shows only the matching rows and their ancestors"
        );

        // Clearing the query returns the cached visible rows without a fresh
        // flatten.
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_search(String::new(), cx));
        });
        redraw(cx);
        let restored = cx
            .update(|_, app| viewer.read(app).tree_rows())
            .expect("a ready tree has rows");
        assert!(
            Rc::ptr_eq(&visible, &restored),
            "clearing the search reuses the visible-row cache"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).tree_flattens.get()),
            after_search,
            "clearing the search performs no flatten"
        );

        // An expansion change invalidates the cached rows.
        let root = cx.update(|_, app| {
            let viewer = viewer.read(app);
            viewer
                .parsed_body()
                .expect("the tree is ready")
                .tree
                .container_ids()[0]
        });
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.toggle_node(root);
                cx.notify();
            });
        });
        redraw(cx);
        let collapsed = cx
            .update(|_, app| viewer.read(app).tree_rows())
            .expect("a ready tree has rows");
        let after_toggle = cx.update(|_, app| viewer.read(app).tree_flattens.get());
        assert_eq!(
            after_toggle,
            after_search + 1,
            "an expansion change flattens once"
        );
        assert!(collapsed.len() < visible.len());

        // A freshly installed parse replaces the rows the old tree produced.
        let outcome = parse_preview(Arc::from(r#"{"fresh":[1,2,3]}"#));
        cx.update(|_, app| {
            viewer.update(app, |viewer, _| {
                viewer.store_outcome(outcome);
            });
        });
        redraw(cx);
        let reparsed = cx
            .update(|_, app| viewer.read(app).tree_rows())
            .expect("the new tree has rows");
        assert!(
            !Rc::ptr_eq(&collapsed, &reparsed),
            "a new parse discards rows flattened from the old tree"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).tree_flattens.get()),
            after_toggle + 1,
            "a new parse flattens once"
        );
    }

    #[gpui::test]
    async fn tree_rows_copy_values_and_paths(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(
            &viewer,
            cx,
            br#"{"name":"a\"b","content-type":"application/json","list":[1]}"#,
            false,
        );
        click(cx, "response-view-tree");

        click(cx, "response-tree-copy-value-1");
        assert_eq!(clipboard(cx), "a\"b", "strings copy unquoted and unescaped");
        click(cx, "response-tree-copy-path-2");
        assert_eq!(clipboard(cx), r#"$["content-type"]"#);

        assert!(
            cx.debug_bounds("response-tree-copy-value-3").is_none(),
            "container rows have no value to copy"
        );

        click(cx, "response-tree-toggle-3");
        click(cx, "response-tree-copy-path-4");
        assert_eq!(clipboard(cx), "$.list[0]");
        click(cx, "response-tree-copy-value-4");
        assert_eq!(clipboard(cx), "1");
    }

    #[gpui::test]
    async fn tree_copy_controls_fit_inside_the_row(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"name":"posthaste"}"#, false);
        click(cx, "response-view-tree");

        let row = cx
            .debug_bounds("response-tree-row-1")
            .expect("missing tree row bounds");
        for selector in [
            "response-tree-copy-value-1",
            "response-tree-copy-path-1",
            "response-tree-capture-1",
        ] {
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("missing {selector}"));
            assert!(
                bounds.size.height < type_role::BODY.line_height(),
                "{selector} must fit inside the tree row's body line height"
            );
            assert!(
                bounds.top() >= row.top() && bounds.bottom() <= row.bottom(),
                "{selector} must stay inside its row"
            );
        }

        click(cx, "response-tree-copy-value-1");
        assert_eq!(clipboard(cx), "posthaste");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).copied()),
            Some(CopyTarget::TreeValue(1)),
            "the control shows its confirmation after copying"
        );
    }

    /// Every scalar row offers the capture control; containers offer none, and
    /// the control trails copy-value and copy-path.
    #[gpui::test]
    async fn tree_rows_offer_capture_only_for_scalars(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"name":"posthaste","list":[1]}"#, false);
        click(cx, "response-view-tree");
        click(cx, "response-tree-toggle-2");

        for selector in ["response-tree-capture-1", "response-tree-capture-3"] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "a scalar row offers {selector}"
            );
        }
        assert!(
            cx.debug_bounds("response-tree-capture-0").is_none(),
            "the root container has nothing to capture"
        );
        assert!(
            cx.debug_bounds("response-tree-capture-2").is_none(),
            "a container row has nothing to capture"
        );

        let value = cx
            .debug_bounds("response-tree-copy-value-1")
            .expect("the value control");
        let path = cx
            .debug_bounds("response-tree-copy-path-1")
            .expect("the path control");
        let capture = cx
            .debug_bounds("response-tree-capture-1")
            .expect("the capture control");
        assert!(
            value.left() < path.left() && path.left() < capture.left(),
            "the capture control follows copy-value and copy-path"
        );
    }

    /// Activating the control opens the card for that row, at the click, with
    /// the member's name prefilled. An array element's index label names no
    /// variable, so its card starts blank in the name field.
    #[gpui::test]
    async fn the_tree_capture_control_opens_the_card_for_its_row(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"name":"posthaste","list":[1]}"#, false);
        click(cx, "response-view-tree");
        click(cx, "response-tree-toggle-2");

        let bounds = cx
            .debug_bounds("response-tree-capture-1")
            .expect("the capture control");
        click(cx, "response-tree-capture-1");
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_source()),
            Some(CaptureSource::Tree {
                path: SharedString::from("$.name"),
            })
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some("name")
        );
        assert_eq!(capture_value_text(&viewer, cx), "posthaste");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_anchor()),
            Some(bounds.center()),
            "the card opens at the click's window position"
        );
        assert!(
            capture_value_focused(&viewer, cx),
            "a prefilled name leaves the keyboard in the value field"
        );

        show(&viewer, cx, br#"{"name":"posthaste","list":[1]}"#, false);
        click(cx, "response-view-tree");
        click(cx, "response-tree-toggle-2");
        click(cx, "response-tree-capture-3");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_source()),
            Some(CaptureSource::Tree {
                path: SharedString::from("$.list[0]"),
            })
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_name_text())
                .as_deref(),
            Some(""),
            "an array element's index does not name a variable"
        );
        assert_eq!(capture_value_text(&viewer, cx), "1");
        assert!(
            capture_name_focused(&viewer, cx),
            "a blank name starts in the name field"
        );
    }

    /// Opening the card from a row changes nothing else: the tree keeps its
    /// scroll offset and expansion, and the body keeps having no selection.
    #[gpui::test]
    async fn the_tree_capture_control_preserves_scroll_expansion_and_selection(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        let items: Vec<String> = (0..60).map(|index| index.to_string()).collect();
        let body = format!(r#"{{"items":[{}]}}"#, items.join(","));
        show(&viewer, cx, body.as_bytes(), false);
        click(cx, "response-view-tree");
        click(cx, "response-tree-toggle-1");
        settle(cx);

        let list = cx.debug_bounds("response-tree").expect("the tree list");
        wheel(cx, list.center(), -3.);
        let offset = cx.update(|_, app| list_offset(&viewer.read(app).tree_scroll).y);
        assert!(offset < px(0.), "the wheel moved the tree");
        let expanded = cx.update(|_, app| viewer.read(app).expanded_ids().clone());

        // The first capture control still on screen after the scroll.
        let mut target = None;
        for id in 2..62 {
            let selector = leaked(format!("response-tree-capture-{id}"));
            if cx.debug_bounds(selector).is_some() {
                target = Some(selector);
                break;
            }
        }
        let target = target.expect("a scalar row stays visible");
        click(cx, target);

        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).tree_scroll).y),
            offset,
            "opening the card does not scroll the tree"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).expanded_ids().clone()),
            expanded,
            "opening the card does not change expansion"
        );
        assert!(
            cx.update(|_, app| viewer.read(app).selection.is_none()),
            "the tree has no body selection to disturb"
        );
    }

    /// The saved node's control confirms while `saved_capture` names it and
    /// returns to its resting glyph after [`COPY_FEEDBACK`]; a second save
    /// restarts the timer.
    #[gpui::test]
    async fn the_tree_control_confirms_a_save_and_restarts_its_timer(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"name":"posthaste"}"#, false);
        click(cx, "response-view-tree");
        let calls = save_calls(&viewer, cx);

        click(cx, "response-tree-capture-1");
        click(cx, "response-capture-save");
        assert_eq!(
            calls.borrow().as_slice(),
            &[("name".to_owned(), "posthaste".to_owned(), None)],
            "the tree control saves its row's value"
        );

        // The app calls this after its workspace write; the viewer only
        // confirms the save it already handled.
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_capture_saved(SharedString::from("Saved name to Staging."), cx);
            });
        });
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).saved_capture().cloned()),
            Some(SavedCapture {
                source: SavedSource::Tree(1),
                message: SharedString::from("Saved name to Staging."),
            }),
            "the confirmation names the source node"
        );
        assert!(
            cx.debug_bounds("response-tree-capture-1").is_some(),
            "the saved control keeps painting while it confirms"
        );

        cx.executor().advance_clock(Duration::from_millis(900));
        cx.run_until_parked();
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_capture_saved(SharedString::from("Saved name again."), cx);
            });
        });
        redraw(cx);

        // The first timer would have fired by now; the second save replaced it.
        cx.executor().advance_clock(Duration::from_millis(900));
        cx.run_until_parked();
        redraw(cx);
        assert!(
            cx.update(|_, app| viewer.read(app).saved_capture().cloned())
                .is_some(),
            "a second save restarts the confirmation's timer"
        );

        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        redraw(cx);
        assert!(
            cx.update(|_, app| viewer.read(app).saved_capture().cloned())
                .is_none(),
            "the restarted timer clears the confirmation"
        );
    }

    /// The save confirmation floats at the bottom center of the body area as a
    /// pill, and the generation-guarded timer clears it; a second save restarts
    /// that timer.
    #[gpui::test]
    async fn the_saved_capture_pill_shows_the_message_and_expires(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"plain text", false);
        assert!(
            cx.debug_bounds("response-capture-saved").is_none(),
            "nothing paints before a save"
        );

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.note_saved_selection();
                viewer.show_capture_saved(SharedString::from("Saved token to Dev."), cx);
            });
        });
        redraw(cx);

        let pill = cx
            .debug_bounds("response-capture-saved")
            .expect("the confirmation pill paints after a save");
        let viewport = cx.update(|window, _| window.viewport_size());
        assert!(
            (f32::from(pill.center().x) - f32::from(viewport.width) / 2.0).abs() < 1.0,
            "the pill sits at the bottom center"
        );
        assert!(pill.bottom() <= viewport.height);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).saved_capture_message()),
            Some("Saved token to Dev.".to_owned()),
            "the pill carries the app's message"
        );

        // A second save before the first timer fires restarts the delay.
        cx.executor().advance_clock(Duration::from_millis(900));
        cx.run_until_parked();
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_capture_saved(SharedString::from("Saved token again."), cx);
            });
        });
        redraw(cx);
        cx.executor().advance_clock(Duration::from_millis(900));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, app| viewer.read(app).saved_capture_message()),
            Some("Saved token again.".to_owned()),
            "a second save restarts the confirmation's timer"
        );

        cx.executor().advance_clock(COPY_FEEDBACK);
        cx.run_until_parked();
        redraw(cx);
        assert!(
            cx.update(|_, app| viewer.read(app).saved_capture().cloned())
                .is_none(),
            "the timer clears the confirmation"
        );
    }

    fn set_body_query(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        query: &str,
    ) {
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_body_query(query.to_owned(), cx)
            });
        });
        // The scan runs on the background executor; let its result install
        // before the test reads the label or paints the count.
        cx.run_until_parked();
        redraw(cx);
    }

    fn body_label(viewer: &gpui::Entity<ResponseViewer>, cx: &mut VisualTestContext) -> String {
        cx.update(|_, app| viewer.read(app).body_match_label_text())
    }

    fn body_current(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Option<usize> {
        cx.update(|_, app| viewer.read(app).body_current())
    }

    /// The display row the current body-search match sits on.
    fn current_row(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Option<usize> {
        cx.update(|_, app| viewer.read(app).current_body_row())
    }

    fn advance_body(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        delta: isize,
    ) {
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.advance_body_match(delta, cx));
        });
    }

    #[gpui::test]
    async fn the_find_bar_floats_over_the_body_without_moving_it(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);

        // A text body offers no Pretty/Tree/Raw selector, so the find widget
        // waits for Ctrl+F and then floats over the body instead of taking a
        // layout row.
        show(&viewer, cx, b"alpha\nbeta", false);
        assert!(
            cx.debug_bounds("response-view-controls").is_none(),
            "a text body offers no selector row"
        );
        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        open_find(&viewer, cx);
        assert!(
            cx.debug_bounds("response-view-controls").is_none(),
            "opening find adds no layout row"
        );
        let after = cx.debug_bounds("response-viewport").expect("body viewport");
        assert_eq!(
            (viewport.origin, viewport.size),
            (after.origin, after.size),
            "opening find leaves the body exactly where it was"
        );
        let bar = cx.debug_bounds("response-find-bar").expect("find bar");
        assert!(
            bar.origin.y >= viewport.origin.y && bar.bottom() <= viewport.bottom(),
            "the bar floats inside the body area"
        );
        let search = cx
            .debug_bounds("response-body-search")
            .expect("body search");
        assert!(
            search.origin.x >= bar.origin.x && search.right() <= bar.right(),
            "the search field sits inside the floating bar"
        );

        // A JSON body keeps its selector row, and the find widget still floats
        // clear of it without moving the body.
        show(&viewer, cx, br#"{"alpha":1}"#, false);
        assert!(
            cx.debug_bounds("response-view-controls").is_some(),
            "the selector keeps its row"
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).find_open),
            "the find field stays closed until summoned"
        );
        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        open_find(&viewer, cx);
        let after = cx.debug_bounds("response-viewport").expect("body viewport");
        assert_eq!(
            (viewport.origin, viewport.size),
            (after.origin, after.size),
            "the floating find leaves the body exactly where it was"
        );
        let bar = cx.debug_bounds("response-find-bar").expect("find bar");
        assert!(
            (f32::from(after.right() - bar.right()) - f32::from(space::S8)).abs() <= 1.,
            "the bar keeps a small inset from the body's trailing edge"
        );
    }

    #[gpui::test]
    async fn body_search_counts_matches_and_wraps_both_ways(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\nALPHA\ngamma", false);
        open_find(&viewer, cx);

        // A non-JSON body stays raw, and the text views offer Find in body.
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(cx.debug_bounds("response-body-search").is_some());
        assert!(
            cx.debug_bounds("response-body-search-count").is_none(),
            "an empty query has nothing to count"
        );

        set_body_query(&viewer, cx, "alpha");
        assert!(
            cx.debug_bounds("response-body-search-count").is_some(),
            "the count appears with the query"
        );
        assert_eq!(body_label(&viewer, cx), "1 of 2");
        assert_eq!(body_current(&viewer, cx), Some(0));

        advance_body(&viewer, cx, 1);
        assert_eq!(body_label(&viewer, cx), "2 of 2");
        assert_eq!(body_current(&viewer, cx), Some(1));

        advance_body(&viewer, cx, 1);
        assert_eq!(body_label(&viewer, cx), "1 of 2", "next wraps to the first");
        advance_body(&viewer, cx, -1);
        assert_eq!(
            body_label(&viewer, cx),
            "2 of 2",
            "previous wraps to the last"
        );
    }

    #[gpui::test]
    async fn body_search_reports_no_matches_the_cap_and_resets(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut text = String::new();
        for _ in 0..=BODY_MATCH_LIMIT {
            text.push_str("hit\n");
        }
        show(&viewer, cx, text.as_bytes(), false);
        open_find(&viewer, cx);

        set_body_query(&viewer, cx, "hit");
        assert_eq!(body_label(&viewer, cx), "1 of 10,000+");
        advance_body(&viewer, cx, -1);
        assert_eq!(
            body_current(&viewer, cx),
            Some(BODY_MATCH_LIMIT - 1),
            "previous from the first wraps to the last collected row"
        );

        set_body_query(&viewer, cx, "absent");
        assert_eq!(body_label(&viewer, cx), "No matches");
        assert_eq!(body_current(&viewer, cx), None);
        advance_body(&viewer, cx, 1);
        assert_eq!(
            body_current(&viewer, cx),
            None,
            "there is nothing to advance to"
        );

        // A new response drops the query, the count, and the find row.
        show(&viewer, cx, b"fresh", false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).body_query_text().to_owned()),
            ""
        );
        assert_eq!(body_label(&viewer, cx), "");
        assert!(
            !cx.update(|_, app| viewer.read(app).find_open),
            "the find row closes with the query"
        );
    }

    #[gpui::test]
    async fn body_search_jumps_with_enter_and_shift_enter(cx: &mut TestAppContext) {
        cx.update(|app| {
            app.bind_keys(key_bindings());
            app.bind_keys(crate::views::text_input::key_bindings());
        });
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\nALPHA\ngamma", false);
        open_find(&viewer, cx);

        click(cx, "response-body-search");
        cx.simulate_input("alpha");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(body_label(&viewer, cx), "1 of 2");

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(body_label(&viewer, cx), "2 of 2");

        cx.simulate_keystrokes("shift-enter");
        cx.run_until_parked();
        assert_eq!(body_label(&viewer, cx), "1 of 2");

        // Shift+Enter at the first match wraps to the last.
        cx.simulate_keystrokes("shift-enter");
        cx.run_until_parked();
        assert_eq!(body_label(&viewer, cx), "2 of 2");
    }

    #[gpui::test]
    async fn body_search_keeps_its_query_across_a_tree_visit(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"name":"posthaste"}"#, false);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        open_find(&viewer, cx);
        assert!(cx.debug_bounds("response-body-search").is_some());

        set_body_query(&viewer, cx, "posthaste");
        assert_eq!(body_label(&viewer, cx), "1 of 1");

        // Tree shows its own find field, while the body query survives for the
        // text views. Matches from the text view are never presented there.
        click(cx, "response-view-tree");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).body_query_text().to_owned()),
            "posthaste",
            "the query outlives the view switch"
        );
        assert!(
            cx.update(|_, app| viewer.read(app).find_open),
            "find stays open across Raw, Pretty, and Tree"
        );
        assert!(
            cx.debug_bounds("response-tree-search").is_some(),
            "the tree field takes the bar"
        );
        assert_eq!(body_label(&viewer, cx), "No matches");

        // Returning re-runs the scan against the same formatted source.
        click(cx, "response-view-pretty");
        assert_eq!(body_label(&viewer, cx), "1 of 1");
        assert!(cx.debug_bounds("response-body-search").is_some());
    }

    /// Body find never scans on the frame path: each query starts one
    /// background scan, a frame paints before any result arrives, and only the
    /// latest query installs.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn body_find_scans_in_background_and_only_the_final_query_installs(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\nALPHA\ngamma", false);
        open_find(&viewer, cx);
        let before = cx.update(|_, app| viewer.read(app).body_scans_started);
        assert_eq!(before, 0, "an empty query starts no scan");

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.set_body_query("alpha".to_owned(), cx);
                viewer.set_body_query("beta".to_owned(), cx);
            });
        });
        // The frame paints immediately with the previous matches dropped and
        // no new result yet.
        redraw(cx);
        assert_eq!(body_label(&viewer, cx), "No matches");
        assert_eq!(body_current(&viewer, cx), None);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).body_scans_started),
            before + 2,
            "each query starts exactly one scan"
        );

        cx.run_until_parked();
        redraw(cx);
        assert_eq!(
            body_label(&viewer, cx),
            "1 of 1",
            "only the final query's matches install"
        );
        assert_eq!(body_current(&viewer, cx), Some(0));

        redraw(cx);
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).body_scans_started),
            before + 2,
            "a repaint starts no scan"
        );
    }

    /// A binary body has no text to search, so Find stays hidden and no scan
    /// starts even when the shortcut arrives.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn a_binary_body_offers_no_find_and_starts_no_scan(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            png_headers(),
            &[0x89, b'P', b'N', b'G', 0, 1, 2, 3],
            false,
        );
        settle(cx);
        let before = cx.update(|_, app| viewer.read(app).body_scans_started);

        open_find(&viewer, cx);
        assert!(
            !cx.update(|_, app| viewer.read(app).find_open),
            "a binary body ignores Ctrl+F"
        );
        assert!(cx.debug_bounds("response-body-search").is_none());
        assert_eq!(
            cx.update(|_, app| viewer.read(app).body_scans_started),
            before,
            "opening Find on a binary body starts no scan"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).body_query_text().to_owned()),
            "",
            "no query is recorded for a body that cannot be searched"
        );
    }

    #[gpui::test]
    async fn a_large_parse_reports_parsing_and_installs_the_result(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let large = format!(r#"{{"pad":"{}"}}"#, "x".repeat(FORMAT_DEFAULT_LIMIT + 1));
        show(&viewer, cx, large.as_bytes(), false);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);

        // Requesting a parsed view starts a background parse. Nothing pumps the
        // executor yet, so the parsing state is observable.
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_mode(ViewMode::Tree, cx));
        });
        assert!(cx.update(|_, app| viewer.read(app).is_parsing()));
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Tree);
        redraw(cx);
        assert!(cx.debug_bounds("response-parsing").is_some());

        cx.run_until_parked();
        redraw(cx);
        assert!(cx.update(|_, app| viewer.read(app).has_tree()));
        assert!(!cx.update(|_, app| viewer.read(app).is_parsing()));
    }

    #[gpui::test]
    async fn a_stale_parse_result_is_ignored(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let large = format!(r#"{{"pad":"{}"}}"#, "x".repeat(FORMAT_DEFAULT_LIMIT + 1));
        show(&viewer, cx, large.as_bytes(), false);
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_mode(ViewMode::Tree, cx));
        });

        let stale = cx.update(|_, app| viewer.read(app).parse_generation.wrapping_sub(1));
        let outcome = parse_preview(Arc::from(r#"{"fresh":1}"#));
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.install_parse(stale, outcome, cx));
        });
        assert!(
            !cx.update(|_, app| viewer.read(app).has_tree()),
            "a result from an older request cannot replace the current state"
        );
        assert!(cx.update(|_, app| viewer.read(app).is_parsing()));

        cx.run_until_parked();
        redraw(cx);
        assert!(cx.update(|_, app| viewer.read(app).has_tree()));
    }

    #[gpui::test]
    async fn a_truncated_preview_that_fails_to_parse_names_the_limit(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut body = b"{\"a\":\"".to_vec();
        body.resize(PREVIEW_LIMIT + 16, b'x');
        show(&viewer, cx, &body, false);

        click(cx, "response-view-tree");
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(
            cx.debug_bounds("response-parse-limited").is_some(),
            "a truncated preview explains the 5 MiB limit"
        );
        assert!(cx.debug_bounds("response-invalid-json").is_none());
    }

    #[gpui::test]
    async fn a_large_tree_renders_only_nearby_rows(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let items: Vec<String> = (0..2_000).map(|index| index.to_string()).collect();
        let body = format!("[{}]", items.join(","));
        show(&viewer, cx, body.as_bytes(), false);
        click(cx, "response-view-tree");
        click(cx, "response-expand-all");

        assert!(cx.debug_bounds("response-tree").is_some());
        assert!(
            cx.debug_bounds("response-tree-row-0").is_some(),
            "the root row is in the viewport"
        );
        assert!(
            cx.debug_bounds("response-tree-row-1500").is_none(),
            "a far row is not laid out or painted"
        );
    }

    #[gpui::test]
    async fn a_large_table_renders_only_nearby_rows(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let items: Vec<String> = (0..TABLE_ROW_LIMIT)
            .map(|n| format!("{{\"n\":{n}}}"))
            .collect();
        let body = format!("[{}]", items.join(","));
        show(&viewer, cx, body.as_bytes(), false);
        click(cx, "response-view-table");

        assert!(cx.debug_bounds("response-table").is_some());
        assert!(cx.debug_bounds("response-table-header-0").is_some());
        assert!(cx.debug_bounds("response-table-row-0").is_some());
        assert!(
            cx.debug_bounds("response-table-row-400").is_none(),
            "a far row is not laid out or painted"
        );
    }

    #[gpui::test]
    async fn table_view_renders_an_array_of_objects(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(
            &viewer,
            cx,
            br#"[{"name":"Ada","age":36},{"name":"Grace"}]"#,
            false,
        );
        click(cx, "response-view-table");

        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Table);
        assert!(cx.debug_bounds("response-table").is_some());
        assert!(cx.debug_bounds("response-table-header-0").is_some());
        assert!(cx.debug_bounds("response-table-row-0").is_some());
        assert!(cx.debug_bounds("response-table-row-1").is_some());
        assert!(cx.debug_bounds("response-table-limited").is_none());
    }

    #[gpui::test]
    async fn a_large_array_offers_table_before_it_is_parsed(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        // Above the parse threshold, so the body arrives unparsed.
        let items: Vec<String> = (0..12_000).map(|n| format!("{{\"n\":{n}}}")).collect();
        let body = format!("[{}]", items.join(","));
        assert!(body.len() > FORMAT_DEFAULT_LIMIT);
        show(&viewer, cx, body.as_bytes(), false);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);

        for selector in [
            "response-view-pretty",
            "response-view-tree",
            "response-view-table",
            "response-view-raw",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "a large object array offers every view before parsing"
            );
        }

        // Table starts the parse itself rather than waiting for another view.
        let bounds = cx
            .debug_bounds("response-view-table")
            .expect("the Table segment is offered");
        cx.simulate_click(bounds.center(), Modifiers::default());
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Table);
        // The click's event pump parks the parse to completion, so the
        // intermediate parsing state is covered by
        // `a_large_parse_reports_parsing_and_installs_the_result`.
        redraw(cx);
        assert!(cx.update(|_, app| viewer.read(app).has_table()));
        assert!(cx.debug_bounds("response-table").is_some());
    }

    #[gpui::test]
    async fn a_provisional_table_falls_back_when_the_array_is_not_tabular(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        // Opens like an object array, but later elements are scalars, so the
        // parsed preview cannot build a table.
        let body = format!("[{{\"n\":0}}{}]", ",1".repeat(40_000));
        assert!(body.len() > FORMAT_DEFAULT_LIMIT);
        show(&viewer, cx, body.as_bytes(), false);
        assert!(cx.debug_bounds("response-view-table").is_some());

        click(cx, "response-view-table");
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        assert!(cx.debug_bounds("response-table-unavailable").is_some());
        assert!(
            !cx.update(|_, app| viewer.read(app).offers_table()),
            "the segment leaves once the parse rules a table out"
        );
    }

    #[gpui::test]
    async fn table_segment_is_hidden_for_mixed_arrays(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"[{"name":"Ada"},2]"#, false);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        assert!(
            cx.debug_bounds("response-view-table").is_none(),
            "a mixed array has no table projection"
        );
        assert!(cx.update(|_, app| viewer.read(app).parsed_table().is_none()));

        // Selecting the view directly cannot leave the body on a dead state
        // either.
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_mode(ViewMode::Table, cx));
        });
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty,
            "a body without a table ignores a Table selection"
        );
    }

    #[gpui::test]
    async fn a_bounded_table_shows_one_warning(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let items: Vec<String> = (0..TABLE_ROW_LIMIT + 1)
            .map(|n| format!("{{\"n\":{n}}}"))
            .collect();
        let body = format!("[{}]", items.join(","));
        show(&viewer, cx, body.as_bytes(), false);
        click(cx, "response-view-table");

        let table = cx.update(|_, app| viewer.read(app).parsed_table().cloned());
        let table = table.expect("table model");
        assert_eq!(table.rows.len(), TABLE_ROW_LIMIT);
        assert_eq!(table.total_rows, TABLE_ROW_LIMIT + 1);
        assert!(cx.debug_bounds("response-table-limited").is_some());
    }

    /// Scroll metrics exist only after prepaint, and the body prepaint listener
    /// caches them in a deferred update. The scrollbar therefore needs one
    /// follow-up frame; the second draw is that frame.
    fn settle(cx: &mut VisualTestContext) {
        // Let any spawned work (parse, frames, wrap reflow, find scan) install,
        // then draw twice so the second frame paints the result and its scroll
        // metrics.
        redraw(cx);
        cx.run_until_parked();
        redraw(cx);
        cx.run_until_parked();
        redraw(cx);
    }

    fn set_wrap(viewer: &gpui::Entity<ResponseViewer>, cx: &mut VisualTestContext, enabled: bool) {
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_wrap_long_lines(enabled, cx));
        });
        settle(cx);
    }

    fn display_rows(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Rc<CodeLines> {
        cx.update(|_, app| {
            viewer
                .read(app)
                .active_code_lines()
                .expect("the active view has display rows")
        })
    }

    fn list_offset(scroll: &UniformListScrollHandle) -> Point<Pixels> {
        scroll.0.borrow().base_handle.offset()
    }

    fn list_max(scroll: &UniformListScrollHandle) -> Size<Pixels> {
        scroll.0.borrow().base_handle.max_offset()
    }

    fn wheel(cx: &mut VisualTestContext, position: Point<Pixels>, lines: f32) {
        cx.simulate_event(ScrollWheelEvent {
            position,
            delta: ScrollDelta::Lines(point(0., lines)),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });
        redraw(cx);
    }

    #[gpui::test]
    async fn the_body_frame_holds_across_views(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"[{"a":1},{"a":2}]"#, false);
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        let expected = cx
            .debug_bounds("response-viewport")
            .expect("viewport in Pretty");

        for selector in [
            "response-view-tree",
            "response-view-table",
            "response-view-raw",
        ] {
            click(cx, selector);
            settle(cx);
            assert_eq!(
                cx.debug_bounds("response-viewport"),
                Some(expected),
                "{selector} must not move the body frame"
            );
        }

        // An empty body has no view selector, so its controls row goes away
        // and the empty state fills the whole body region.
        show(&viewer, cx, b"", false);
        settle(cx);
        assert!(cx.debug_bounds("response-body-empty").is_some());
        let region = cx
            .debug_bounds("response-body-region")
            .expect("body region with an empty body");
        let viewport = cx
            .debug_bounds("response-viewport")
            .expect("empty body viewport");
        assert_eq!(viewport.origin.y, region.origin.y);
        assert_eq!(viewport.size.height, region.size.height);
    }

    #[gpui::test]
    async fn a_parsing_body_keeps_the_viewport(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = format!(r#"{{"pad":"{}"}}"#, "x".repeat(FORMAT_DEFAULT_LIMIT + 1));
        show(&viewer, cx, body.as_bytes(), false);
        let expected = cx
            .debug_bounds("response-viewport")
            .expect("viewport in Raw");

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_mode(ViewMode::Pretty, cx));
        });
        redraw(cx);
        assert!(
            cx.debug_bounds("response-parsing").is_some(),
            "the large body is still parsing"
        );
        assert_eq!(
            cx.debug_bounds("response-viewport"),
            Some(expected),
            "the parsing state keeps the frame"
        );

        // Let the parse finish so later assertions see a stable state.
        cx.run_until_parked();
        redraw(cx);
    }

    #[gpui::test]
    async fn the_viewport_is_inset_from_the_controls_and_the_panel_edge(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"a":1}"#, false);
        settle(cx);

        let region = cx
            .debug_bounds("response-body-region")
            .expect("body region");
        let controls = cx
            .debug_bounds("response-view-controls")
            .expect("view controls");
        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        assert_eq!(
            viewport.origin.x - region.origin.x,
            layout::PANE_PADDING,
            "the viewport is inset from the panel padding"
        );
        assert_eq!(
            viewport.origin.y, region.origin.y,
            "the region supplies no vertical padding"
        );
        assert_eq!(
            viewport.origin.y - controls.bottom(),
            space::S8,
            "the viewport follows the controls through the column gap"
        );
        assert!(
            cx.debug_bounds("response-view-separator").is_none(),
            "the surface step replaces a hairline"
        );
    }

    #[gpui::test]
    async fn every_display_row_keeps_a_line_number_gutter(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let long = "x".repeat(1_200);
        let body = format!("alpha\n{long}\nomega");
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let first = cx
            .debug_bounds("response-raw-body-gutter-0")
            .expect("gutter on the first line");
        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        assert_eq!(
            first.origin.x, viewport.origin.x,
            "the gutter meets the surface's leading edge"
        );
        for selector in [
            "response-raw-body-gutter-1",
            "response-raw-body-gutter-2",
            "response-raw-body-gutter-3",
            "response-raw-body-gutter-4",
        ] {
            let gutter = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("missing {selector}"));
            assert_eq!(
                gutter.size.width, first.size.width,
                "every gutter shares the width derived from the line count"
            );
            assert_eq!(gutter.size.height, first.size.height);
        }
        let code = cx
            .debug_bounds("response-raw-body-code-0")
            .expect("first text cell");
        assert!(
            code.origin.x > first.origin.x,
            "the text starts after the gutter"
        );

        click(cx, "response-copy-body");
        assert_eq!(
            clipboard(cx),
            body,
            "line numbers never enter the copied body"
        );
    }

    #[gpui::test]
    async fn a_wide_body_gets_a_draggable_scrollbar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = "a".repeat(6_000);
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let track = cx
            .debug_bounds("response-hscroll")
            .expect("wide raw body scrollbar");
        assert_eq!(track.size.height, SCROLLBAR_THICKNESS);
        let thumb = cx
            .debug_bounds("response-hscroll-thumb")
            .expect("scrollbar thumb");
        assert_eq!(thumb.origin.y, track.origin.y + px(1.));
        let max = cx.update(|_, app| list_max(&viewer.read(app).raw_scroll).width);
        assert!(max > px(0.), "the content is wider than the viewport");

        // Pressing the track's trailing edge jumps to the end.
        cx.simulate_click(
            point(track.right() - px(2.), track.center().y),
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).x),
            -max,
            "the track click reaches the last column"
        );

        // Pressing near the leading edge returns to the start. The thumb now
        // sits at the far right, so this hit is on the track.
        cx.simulate_click(
            point(track.left() + px(2.), track.center().y),
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).x),
            px(0.)
        );

        // Drag the thumb to the far right. The first move crosses gpui's drag
        // threshold; the following moves drive the offset.
        let thumb = cx
            .debug_bounds("response-hscroll-thumb")
            .expect("thumb at the start");
        cx.simulate_mouse_down(thumb.center(), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            thumb.center() + point(px(4.), px(0.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        for step in 1..=12 {
            let x = (thumb.center().x + px(200. * step as f32)).min(track.right() - px(2.));
            cx.simulate_mouse_move(
                point(x, thumb.center().y),
                Some(MouseButton::Left),
                Modifiers::default(),
            );
        }
        cx.simulate_mouse_up(
            point(track.right() - px(2.), thumb.center().y),
            MouseButton::Left,
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).x),
            -max,
            "dragging the thumb to the far right reaches the last column"
        );
    }

    #[gpui::test]
    async fn a_fitting_body_has_no_scrollbar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"short body", false);
        settle(cx);

        assert!(cx.debug_bounds("response-raw-body").is_some());
        assert!(
            cx.debug_bounds("response-hscroll").is_none(),
            "a body that fits shows no scrollbar"
        );
        assert!(
            cx.debug_bounds("response-vscroll").is_none(),
            "a body that fits in height shows no vertical scrollbar"
        );
        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        let line = cx
            .debug_bounds("response-raw-body-line-0")
            .expect("first text row");
        assert_eq!(
            line.origin.x, viewport.origin.x,
            "the gutter meets the code surface's leading edge"
        );
    }

    #[gpui::test]
    async fn a_tall_body_gets_a_draggable_vertical_scrollbar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = "line\n".repeat(200);
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let track = cx
            .debug_bounds("response-vscroll")
            .expect("tall raw body scrollbar");
        assert_eq!(track.size.width, SCROLLBAR_THICKNESS);
        assert_eq!(
            track.origin.y,
            cx.debug_bounds("response-raw-body").unwrap().origin.y
        );
        let thumb = cx
            .debug_bounds("response-vscroll-thumb")
            .expect("vertical thumb");
        assert_eq!(thumb.origin.x, track.origin.x + px(1.));
        assert!(
            thumb.size.height < track.size.height,
            "the thumb is shorter than its track"
        );
        let metrics = cx
            .update(|_, app| viewer.read(app).vscroll)
            .expect("vertical metrics");
        let expected = f32::from(metrics.viewport)
            * (f32::from(metrics.viewport) / f32::from(metrics.viewport + metrics.max));
        assert!(
            (f32::from(thumb.size.height) - expected).abs() < 1.,
            "the thumb shows the visible share of the body"
        );
        let max = cx.update(|_, app| list_max(&viewer.read(app).raw_scroll).height);
        assert!(max > px(0.), "the rows overflow the viewport");

        // Pressing the track near its bottom jumps to the end.
        cx.simulate_click(
            point(track.center().x, track.bottom() - px(2.)),
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y),
            -max,
            "the track click reaches the last row"
        );

        // With the thumb at the far bottom, a press near the top is track.
        cx.simulate_click(
            point(track.center().x, track.top() + px(2.)),
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y),
            px(0.)
        );

        // Drag the thumb to the bottom. The first move crosses gpui's drag
        // threshold; the following moves drive the offset.
        let thumb = cx
            .debug_bounds("response-vscroll-thumb")
            .expect("thumb at the start");
        cx.simulate_mouse_down(thumb.center(), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            thumb.center() + point(px(0.), px(4.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        for step in 1..=20 {
            let y = (thumb.center().y + px(100. * step as f32)).min(track.bottom() - px(2.));
            cx.simulate_mouse_move(
                point(thumb.center().x, y),
                Some(MouseButton::Left),
                Modifiers::default(),
            );
        }
        cx.simulate_mouse_up(
            point(thumb.center().x, track.bottom() - px(2.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y),
            -max,
            "dragging the thumb to the bottom reaches the last row"
        );
    }

    #[gpui::test]
    async fn both_bars_can_show_and_move_independently(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let line = "x".repeat(600);
        let body = format!("{line}\n").repeat(200);
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let htrack = cx.debug_bounds("response-hscroll").expect("horizontal bar");
        let vtrack = cx.debug_bounds("response-vscroll").expect("vertical bar");
        assert!(
            htrack.top() >= vtrack.bottom(),
            "the vertical track stops above the horizontal bar"
        );
        let max = cx.update(|_, app| list_max(&viewer.read(app).raw_scroll));

        // Drag the vertical thumb to the end; the x offset must not follow.
        let thumb = cx
            .debug_bounds("response-vscroll-thumb")
            .expect("vertical thumb");
        cx.simulate_mouse_down(thumb.center(), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            thumb.center() + point(px(0.), px(4.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        for step in 1..=20 {
            let y = (thumb.center().y + px(100. * step as f32)).min(vtrack.bottom() - px(2.));
            cx.simulate_mouse_move(
                point(thumb.center().x, y),
                Some(MouseButton::Left),
                Modifiers::default(),
            );
        }
        cx.simulate_mouse_up(
            point(thumb.center().x, vtrack.bottom() - px(2.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        redraw(cx);
        let offset = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        assert_eq!(offset.y, -max.height, "the vertical drag reaches the end");
        assert_eq!(
            offset.x,
            px(0.),
            "the vertical drag leaves the horizontal offset alone"
        );

        // Drag the horizontal thumb to the end; the y offset must not follow.
        let thumb = cx
            .debug_bounds("response-hscroll-thumb")
            .expect("horizontal thumb");
        cx.simulate_mouse_down(thumb.center(), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            thumb.center() + point(px(4.), px(0.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        for step in 1..=20 {
            let x = (thumb.center().x + px(100. * step as f32)).min(htrack.right() - px(2.));
            cx.simulate_mouse_move(
                point(x, thumb.center().y),
                Some(MouseButton::Left),
                Modifiers::default(),
            );
        }
        cx.simulate_mouse_up(
            point(htrack.right() - px(2.), thumb.center().y),
            MouseButton::Left,
            Modifiers::default(),
        );
        redraw(cx);
        let offset = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        assert_eq!(offset.x, -max.width, "the horizontal drag reaches the end");
        assert_eq!(
            offset.y, -max.height,
            "the horizontal drag leaves the vertical offset alone"
        );
    }

    #[gpui::test]
    async fn every_list_view_offers_the_vertical_bar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let items: Vec<String> = (0..200).map(|n| format!("{{\"n\":{n}}}")).collect();
        let body = format!("[{}]", items.join(","));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
        assert!(
            cx.debug_bounds("response-vscroll").is_some(),
            "Pretty offers the vertical bar"
        );

        click(cx, "response-view-table");
        settle(cx);
        assert!(
            cx.debug_bounds("response-vscroll").is_some(),
            "Table offers the vertical bar"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).vscroll.map(|metrics| metrics.target)),
            Some(ScrollTarget::Table),
            "the bar follows the active view's list"
        );

        click(cx, "response-view-raw");
        settle(cx);
        assert!(
            cx.debug_bounds("response-vscroll").is_some(),
            "Raw offers the vertical bar"
        );
    }

    #[gpui::test]
    async fn the_streaming_body_offers_the_vertical_bar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let headers = vec![("content-type".into(), "text/plain".into())];
        start_streaming(&viewer, cx, 200, headers);
        append(&viewer, cx, "line\n".repeat(200).as_bytes());
        settle(cx);

        assert!(
            cx.debug_bounds("response-vscroll").is_some(),
            "the live body shows the vertical bar"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).vscroll.map(|metrics| metrics.target)),
            Some(ScrollTarget::Streaming)
        );
    }

    #[gpui::test]
    async fn a_tall_tree_offers_only_the_vertical_bar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let items: Vec<String> = (0..100).map(|n| format!("\"k{n}\":{n}")).collect();
        let body = format!("{{{}}}", items.join(","));
        show(&viewer, cx, body.as_bytes(), false);
        click(cx, "response-view-tree");
        settle(cx);

        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Tree);
        assert!(
            cx.debug_bounds("response-vscroll").is_some(),
            "a tall tree shows the vertical bar"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).vscroll.map(|metrics| metrics.target)),
            Some(ScrollTarget::Tree),
            "the tree has its own scroll handle"
        );
        assert!(
            cx.debug_bounds("response-hscroll").is_none(),
            "tree rows ellipsize, so there is no horizontal bar"
        );
        let max = cx.update(|_, app| list_max(&viewer.read(app).tree_scroll).height);
        assert!(max > px(0.), "the tree rows overflow the viewport");
    }

    /// Scrolls the list sideways without a click, so the pinned gutter can be
    /// checked at an offset the text has moved under.
    fn set_x_offset(scroll: &UniformListScrollHandle, x: Pixels) {
        let state = scroll.0.borrow();
        let y = state.base_handle.offset().y;
        state.base_handle.set_offset(point(x, y));
    }

    #[gpui::test]
    async fn the_gutter_stays_at_the_leading_edge_while_the_body_scrolls(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let long = "x".repeat(1_200);
        let body = format!("alpha\n{long}\nomega");
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        let rest = cx
            .debug_bounds("response-raw-body-gutter-0")
            .expect("gutter at rest");
        assert_eq!(
            rest.origin.x, viewport.origin.x,
            "the gutter meets the surface's leading edge at rest"
        );

        cx.update(|_, app| {
            set_x_offset(&viewer.read(app).raw_scroll, px(-200.));
        });
        redraw(cx);

        let scrolled = cx
            .debug_bounds("response-raw-body-gutter-0")
            .expect("gutter while scrolled");
        assert_eq!(
            scrolled.origin.x, viewport.origin.x,
            "the gutter stays at the leading edge while the text scrolls"
        );
        let line = cx
            .debug_bounds("response-raw-body-line-1")
            .expect("second text row");
        assert_eq!(
            line.origin.x,
            viewport.origin.x - px(200.),
            "the text moves beneath the pinned gutter"
        );
        let code = cx
            .debug_bounds("response-raw-body-code-1")
            .expect("second text cell");
        assert_eq!(
            code.origin.x - line.origin.x,
            scrolled.size.width,
            "the text still starts after the gutter in the row's flow"
        );
    }

    #[gpui::test]
    async fn a_press_in_the_pinned_gutter_leaves_the_selection_alone(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = "a".repeat(6_000);
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        // Start with a real selection, so a gutter press has something to
        // leave alone rather than merely failing to create one.
        let before = press_body(&viewer, cx, ScrollTarget::Raw, 120, 3)
            .expect("a triple click selects the logical line");
        assert_eq!(before.range, 0..body.len());

        cx.update(|_, app| {
            set_x_offset(&viewer.read(app).raw_scroll, px(-600.));
        });
        redraw(cx);
        let gutter = cx
            .debug_bounds("response-raw-body-gutter-0")
            .expect("pinned gutter");
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: gutter.center(),
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        });
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(before),
            "a gutter press neither starts nor extends a selection"
        );
    }

    #[gpui::test]
    async fn a_drag_across_the_pinned_gutter_stays_on_visible_text(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = "a".repeat(6_000);
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        cx.update(|_, app| {
            set_x_offset(&viewer.read(app).raw_scroll, px(-600.));
        });
        redraw(cx);

        let gutter = cx
            .debug_bounds("response-raw-body-gutter-0")
            .expect("pinned gutter");
        // The byte at the gutter's trailing edge is the first one the text
        // shows once the pinned column is accounted for.
        let first_visible = cx.update(|window, app| {
            let viewer = viewer.read(app);
            let lines = viewer.active_code_lines().expect("raw rows");
            let state = viewer.raw_scroll.0.borrow();
            let base = &state.base_handle;
            let width = lines.gutter_width(window);
            offset_for_point(
                &lines,
                base.bounds(),
                base.offset(),
                point(gutter.right(), gutter.center().y),
                width,
                window,
            )
        });
        assert!(
            first_visible > 0,
            "the text has scrolled away from byte zero"
        );

        let press = point(gutter.right() + px(120.), gutter.center().y);
        cx.simulate_mouse_down(press, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            gutter.center(),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        cx.simulate_mouse_up(gutter.center(), MouseButton::Left, Modifiers::default());
        redraw(cx);

        let selection = cx
            .update(|_, app| viewer.read(app).selection.clone())
            .expect("a drag that starts on the text selects");
        assert_eq!(selection.target, ScrollTarget::Raw);
        assert_eq!(
            selection.range.start, first_visible,
            "the drag clamps to the first visible byte instead of selecting under the gutter"
        );
        assert!(selection.range.end > first_visible);
    }

    #[gpui::test]
    async fn a_wrapped_body_resplits_at_the_lists_wider_width(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = "x".repeat(4_000);
        show(&viewer, cx, body.as_bytes(), false);
        set_wrap(&viewer, cx, true);

        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        let list = cx.debug_bounds("response-raw-body").expect("raw body list");
        assert_eq!(
            list.origin.x, viewport.origin.x,
            "the list has no leading inset"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).wrap_width),
            Some(list.size.width),
            "the refresh records the list's full width for wrapping"
        );
        let narrow_rows = display_rows(&viewer, cx).row_count();

        let window = cx.update(|window, _| window.viewport_size());
        cx.simulate_resize(gpui::size(window.width + px(600.), window.height));
        settle(cx);

        let wider = cx
            .debug_bounds("response-raw-body")
            .expect("widened raw list");
        assert_eq!(
            wider.size.width,
            list.size.width + px(600.),
            "the list grows with the window"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).wrap_width),
            Some(wider.size.width),
            "the next refresh records the wider list"
        );
        assert!(
            display_rows(&viewer, cx).row_count() < narrow_rows,
            "the wrapped rows re-split at the wider list"
        );
    }

    #[gpui::test]
    async fn pretty_and_table_views_offer_the_same_scrollbar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = format!(r#"[{{"pad":"{}"}}]"#, "x".repeat(6_000));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );

        let max = cx.update(|_, app| list_max(&viewer.read(app).pretty_scroll).width);
        assert!(
            max > px(0.),
            "the formatted line is wider than the viewport"
        );
        let track = cx
            .debug_bounds("response-hscroll")
            .expect("pretty view scrollbar");
        cx.simulate_click(
            point(track.right() - px(2.), track.center().y),
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).pretty_scroll).x),
            -max,
            "the pretty view scrolls to its end"
        );

        let columns: Vec<String> = (0..20)
            .map(|index| format!(r#""c{index}":{index}"#))
            .collect();
        let row = format!("{{{}}}", columns.join(","));
        let body = format!("[{row},{row}]");
        show(&viewer, cx, body.as_bytes(), false);
        click(cx, "response-view-table");
        settle(cx);
        let table = cx
            .update(|_, app| viewer.read(app).parsed_table().cloned())
            .expect("table model");
        assert_eq!(table.columns.len(), 20);

        let max = cx.update(|_, app| list_max(&viewer.read(app).table_scroll).width);
        assert!(max > px(0.), "the table is wider than the viewport");
        let track = cx
            .debug_bounds("response-hscroll")
            .expect("table view scrollbar");
        cx.simulate_click(
            point(track.right() - px(2.), track.center().y),
            Modifiers::default(),
        );
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).table_scroll).x),
            -max,
            "the table scrolls to its last column"
        );
    }

    #[gpui::test]
    async fn the_wheel_moves_a_short_wide_body_horizontally(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, "a".repeat(6_000).as_bytes(), false);
        settle(cx);

        // The line is wider than the viewport, so its own center lies past
        // the clip. The wheel has to land inside the visible body.
        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        cx.debug_bounds("response-raw-body-line-0")
            .expect("first text row");
        let before = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        wheel(cx, viewport.center(), -3.);
        let after = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        assert!(
            after.x < before.x,
            "the vertical wheel scrolls the body horizontally when it fits in height"
        );
        assert_eq!(after.y, before.y, "a fitting height has no vertical offset");
    }

    #[gpui::test]
    async fn a_tall_wide_body_keeps_the_vertical_wheel(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let line = format!("{}\n", "a".repeat(1_000));
        let body = line.repeat(400);
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        // The line is wider than the viewport, so its own center lies past
        // the clip. The wheel has to land inside the visible body.
        let viewport = cx.debug_bounds("response-viewport").expect("body viewport");
        cx.debug_bounds("response-raw-body-line-0")
            .expect("first text row");
        let before = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        wheel(cx, viewport.center(), -3.);
        let after = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        assert!(
            after.y < before.y,
            "a body that overflows in height keeps the vertical wheel"
        );
        assert_eq!(after.x, before.x, "the horizontal offset is unchanged");
    }

    #[gpui::test]
    async fn a_fitting_body_ignores_the_wheel(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"one line", false);
        settle(cx);

        let row = cx
            .debug_bounds("response-raw-body-line-0")
            .expect("first text row");
        let before = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        wheel(cx, row.center(), -3.);
        let after = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll));
        assert_eq!(after, before, "a body that fits does not move");
    }

    #[test]
    fn tree_rows_carry_paths_and_scalar_values() {
        let tree = build_tree(
            r#"{"name":"posthaste","content-type":"json","say \"hi\"":1,"list":[{"id":7}]}"#,
        )
        .expect("tree");
        let mut expanded = tree.default_expanded();
        let rows = tree.visible_rows(&expanded);
        let row = |label: &str, rows: &[VisibleRow]| {
            rows.iter()
                .find(|row| row.label == label)
                .unwrap_or_else(|| panic!("missing {label}"))
                .clone()
        };

        let name = row("name", &rows);
        assert_eq!(name.path, "$.name");
        assert_eq!(
            name.value.as_ref().map(ToString::to_string).as_deref(),
            Some("posthaste")
        );

        assert_eq!(row("content-type", &rows).path, r#"$["content-type"]"#);
        assert_eq!(row("say \"hi\"", &rows).path, r#"$["say \"hi\""]"#);

        let list_id = row("list", &rows).id;
        expanded.insert(list_id);
        let rows = tree.visible_rows(&expanded);
        let element = row("[0]", &rows);
        assert_eq!(element.path, "$.list[0]");
        assert!(element.value.is_none(), "containers have no scalar value");

        expanded.insert(element.id);
        let rows = tree.visible_rows(&expanded);
        let id = row("id", &rows);
        assert_eq!(id.path, "$.list[0].id");
        assert_eq!(
            id.value.as_ref().map(ToString::to_string).as_deref(),
            Some("7")
        );
    }

    #[test]
    fn table_columns_follow_first_appearance_and_blanks_fill_gaps() {
        let value: Value =
            serde_json::from_str(r#"[{"a":1,"b":"x"},{"c":true,"a":2}]"#).expect("json");
        let table = build_table(&value).expect("table");

        assert_eq!(table.columns, vec!["a", "b", "c"]);
        assert_eq!(
            table.rows,
            vec![
                vec!["1".to_owned(), "x".to_owned(), String::new()],
                vec!["2".to_owned(), String::new(), "true".to_owned()],
            ]
        );
        assert_eq!(table.total_rows, 2);
        assert_eq!(table.total_columns, 3);
    }

    #[test]
    fn table_is_only_built_for_non_empty_object_arrays() {
        for text in ["[]", "{}", "42", r#"[1,{"a":1}]"#, r#"[1,2]"#] {
            let value: Value = serde_json::from_str(text).expect("json");
            assert!(build_table(&value).is_none(), "{text} has no table");
        }
    }

    #[test]
    fn table_caps_rows_columns_and_nested_cells() {
        let rows: Vec<Value> = (0..TABLE_ROW_LIMIT + 2)
            .map(|n| serde_json::json!({ "n": n }))
            .collect();
        let table = build_table(&Value::Array(rows)).expect("table");
        assert_eq!(table.rows.len(), TABLE_ROW_LIMIT);
        assert_eq!(table.total_rows, TABLE_ROW_LIMIT + 2);

        let wide: serde_json::Map<String, Value> = (0..TABLE_COLUMN_LIMIT + 5)
            .map(|n| (format!("k{n}"), Value::Null))
            .collect();
        let table = build_table(&Value::Array(vec![Value::Object(wide)])).expect("table");
        assert_eq!(table.columns.len(), TABLE_COLUMN_LIMIT);
        assert_eq!(table.total_columns, TABLE_COLUMN_LIMIT + 5);

        let nested = cell_text(&serde_json::json!({ "text": "x".repeat(TABLE_CELL_LIMIT * 2) }));
        assert!(display_width(&nested) <= TABLE_CELL_LIMIT + 1);
        assert!(nested.ends_with('…'));
        assert_eq!(cell_text(&serde_json::json!("plain")), "plain");
    }

    #[test]
    fn object_builds_rows_and_summarizes_the_root() {
        let tree = build_tree(r#"{"name":"posthaste","count":2}"#).expect("object tree");
        let rows = tree.visible_rows(&tree.default_expanded());

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].preview, "{2 keys}");
        let count = rows.iter().find(|row| row.label == "count").expect("count");
        assert_eq!(count.kind, JsonKind::Number);
        assert_eq!(count.preview, "2");
        let name = rows.iter().find(|row| row.label == "name").expect("name");
        assert_eq!(name.kind, JsonKind::String);
        assert_eq!(name.preview, "\"posthaste\"");
        assert!(!tree.limited);
    }

    #[test]
    fn nested_containers_are_collapsed_until_expanded() {
        let tree = build_tree(r#"{"outer":{"inner":1},"list":[1,2]}"#).expect("nested tree");
        let mut expanded = tree.default_expanded();
        let rows = tree.visible_rows(&expanded);
        assert!(labels(&rows).contains(&"list"));
        assert!(labels(&rows).contains(&"outer"));
        assert!(!labels(&rows).contains(&"inner"));

        let outer = rows
            .iter()
            .find(|row| row.label == "outer")
            .expect("outer row")
            .id;
        expanded.insert(outer);
        let rows = tree.visible_rows(&expanded);
        assert!(labels(&rows).contains(&"inner"));

        expanded.remove(&outer);
        let rows = tree.visible_rows(&expanded);
        assert!(!labels(&rows).contains(&"inner"));
    }

    #[test]
    fn scalar_roots_and_invalid_json_stay_text() {
        assert_eq!(build_tree("42"), None);
        assert_eq!(build_tree("\"ok\""), None);
        assert_eq!(build_tree("null"), None);
        assert_eq!(build_tree("not json"), None);
        assert_eq!(build_tree("{"), None);
    }

    #[test]
    fn whitespace_around_the_document_is_ignored() {
        let tree = build_tree(" \n {\"a\": 1} \t").expect("trimmed tree");
        assert_eq!(tree.node_count(), 2);
    }

    #[test]
    fn the_node_budget_bounds_the_tree() {
        let items: Vec<String> = (0..NODE_BUDGET + 500).map(|n| n.to_string()).collect();
        let text = format!("[{}]", items.join(","));
        let tree = build_tree(&text).expect("array tree");

        assert!(tree.limited);
        assert_eq!(tree.node_count(), NODE_BUDGET);
        let rows = tree.visible_rows(&tree.default_expanded());
        assert_eq!(rows.len(), NODE_BUDGET);
    }

    #[test]
    fn empty_containers_render_without_expansion() {
        let tree = build_tree("{}").expect("empty object");
        let rows = tree.visible_rows(&tree.default_expanded());
        assert_eq!(labels(&rows), vec![""]);
        assert!(!rows[0].expandable);
        assert_eq!(rows[0].preview, "{0 keys}");
    }

    #[test]
    fn long_scalars_are_truncated_for_display() {
        let long = "x".repeat(SCALAR_PREVIEW_LIMIT * 2);
        let text = serde_json::to_string(&vec![long]).expect("json");
        let tree = build_tree(&text).expect("tree");
        let rows = tree.visible_rows(&tree.default_expanded());
        let item = &rows[1];
        assert!(item.preview.ends_with('…'));
        assert!(display_width(&item.preview) <= SCALAR_PREVIEW_LIMIT + 1);
    }

    #[test]
    fn wide_scalars_truncate_on_the_cell_grid() {
        // A Han scalar fills twice the cells of an ASCII one, so the preview
        // keeps half as many characters and never splits a cluster.
        let text = "中".repeat(SCALAR_PREVIEW_LIMIT);
        let preview = truncate_cells(&text, SCALAR_PREVIEW_LIMIT);
        assert!(preview.ends_with('…'));
        assert!(display_width(&preview) <= SCALAR_PREVIEW_LIMIT + 1);
        assert!(
            preview.trim_end_matches('…').chars().all(|ch| ch == '中'),
            "the kept prefix is whole Han characters"
        );

        assert_eq!(truncate_cells("e\u{301}x", 1), "e\u{301}…");
        assert_eq!(truncate_cells("👨‍👩‍👧‍👦x", 2), "👨‍👩‍👧‍👦…");
        assert_eq!(truncate_cells("plain", 5), "plain");
    }

    #[test]
    fn header_cells_keep_the_ellipsis_inside_the_budget() {
        // The ellipsis is one cell of the budget, not extra room.
        assert_eq!(ellipsize_cells("plain", 5), "plain");
        assert_eq!(ellipsize_cells("plain", 4), "pla…");
        assert_eq!(ellipsize_cells("plain", 1), "…");
        assert_eq!(ellipsize_cells("abc中文def", 4), "abc…");
        assert_eq!(ellipsize_cells("abc中文def", 6), "abc中…");
        assert_eq!(ellipsize_cells("e\u{301}xy", 2), "e\u{301}…");
        assert_eq!(ellipsize_cells("😀😀", 3), "😀…");
        for (text, cells) in [
            ("abc中文def", 1),
            ("abc中文def", 4),
            ("abc中文def", 6),
            ("中", 1),
            ("e\u{301}xy", 2),
        ] {
            let result = ellipsize_cells(text, cells);
            assert!(
                display_width(&result) <= cells,
                "{result:?} must fit its {cells}-cell budget"
            );
            assert!(
                text.starts_with(result.trim_end_matches('…')),
                "{result:?} keeps whole clusters from the source"
            );
        }
    }

    #[test]
    fn bytes_are_formatted_in_the_largest_readable_unit() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(20 * 1024 * 1024), "20.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn the_exact_byte_count_is_kept_for_the_tooltip() {
        assert_eq!(format_bytes_exact(0), "0 B");
        assert_eq!(format_bytes_exact(1536), "1536 B");
        assert_eq!(format_bytes_exact(20 * 1024 * 1024), "20971520 B");
    }

    #[test]
    fn parse_products_cross_the_thread_boundary() {
        fn assert_send<T: Send>() {}
        assert_send::<ParseProduct>();
        assert_send::<ParseOutcome>();
    }

    #[test]
    fn capped_buffer_keeps_bytes_up_to_its_limit() {
        let mut under = CappedBuffer::new(10);
        under.write_all(b"12345").expect("under the limit");
        assert!(!under.capped);
        assert_eq!(under.finish(), ("12345".to_owned(), false));

        let mut exact = CappedBuffer::new(5);
        exact.write_all(b"12345").expect("exactly at the limit");
        assert!(!exact.capped);
        assert_eq!(exact.finish(), ("12345".to_owned(), false));

        let mut over = CappedBuffer::new(5);
        assert!(over.write_all(b"123456").is_err());
        assert!(over.capped);
        assert_eq!(over.finish(), ("12345".to_owned(), true));
    }

    #[test]
    fn capped_buffer_cuts_back_to_a_character_boundary() {
        let mut buffer = CappedBuffer::new(3);
        // Each é is two bytes, so the cap lands inside the second one.
        assert!(buffer.write_all("ééé".as_bytes()).is_err());
        assert_eq!(buffer.finish(), ("é".to_owned(), true));
    }

    #[test]
    fn a_capture_value_collapses_each_line_break_to_one_space() {
        assert_eq!(
            collapse_capture_value("alpha\nbeta"),
            ("alpha beta".to_owned(), true),
            "a newline becomes one space"
        );
        assert_eq!(
            collapse_capture_value("alpha\r\nbeta"),
            ("alpha beta".to_owned(), true),
            "a CRLF pair is one break, not two spaces"
        );
        assert_eq!(
            collapse_capture_value("alpha\rbeta"),
            ("alpha beta".to_owned(), true),
            "a lone carriage return is a break"
        );
        assert_eq!(
            collapse_capture_value("alpha beta"),
            ("alpha beta".to_owned(), false),
            "a one-line selection keeps its text and says so"
        );
    }

    #[test]
    fn formatted_output_is_capped_at_five_mebibytes() {
        assert_eq!(FORMATTED_LIMIT, 5 * 1024 * 1024);
        // Each pretty-printed boolean takes eight bytes ("  true,\n"), so
        // seven hundred thousand of them run past the 5 MiB cap.
        let value = Value::Array(vec![Value::Bool(true); 700_000]);
        let (text, limited) = formatted_text(&value);
        assert!(limited);
        assert_eq!(text.len(), FORMATTED_LIMIT, "the cap cuts the output");
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    }

    /// Presses on the first row's leading edge and drags just past the end
    /// row's painted text. The pointer clamps to the row's end, so no glyph
    /// measurement decides where the release lands.
    fn drag_rows(
        cx: &mut VisualTestContext,
        first_selector: &'static str,
        end_selector: &'static str,
    ) {
        let first = code_bounds(cx, first_selector);
        let end = code_bounds(cx, end_selector);
        let start = point(first.left() + px(1.), first.center().y);
        let end = point(end.right() + px(8.), end.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        redraw(cx);
    }

    /// The text cell of a painted row, skipping the line-number gutter. A
    /// press on the gutter belongs to the gutter, so gestures that mean to
    /// select text must start on the code.
    fn code_bounds(cx: &mut VisualTestContext, row_selector: &'static str) -> Bounds<Pixels> {
        let code_selector = leaked(row_selector.replace("-line-", "-code-"));
        cx.debug_bounds(code_selector)
            .unwrap_or_else(|| panic!("missing debug selector {code_selector}"))
    }

    fn leaked(selector: String) -> &'static str {
        Box::leak(selector.into_boxed_str())
    }

    /// The body is one text: a drag across rows selects the source text between
    /// the press and the release, and each covered row paints its own wash.
    #[gpui::test]
    async fn a_drag_across_rows_selects_one_byte_range(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");

        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..10,
            }),
            "the selection spans the newline between the two rows"
        );
        assert!(
            cx.debug_bounds("response-raw-body-selection-0").is_some(),
            "the first row paints the start of the selection"
        );
        assert!(
            cx.debug_bounds("response-raw-body-selection-1").is_some(),
            "the second row paints its share of the selection"
        );
        assert!(
            cx.debug_bounds("response-raw-body-selection-2").is_none(),
            "the row after the selection paints nothing"
        );

        // A new response drops the selection with the old text.
        show(&viewer, cx, b"fresh", false);
        assert!(
            cx.update(|_, app| viewer.read(app).selection.clone())
                .is_none(),
            "a new response starts without a selection"
        );
    }

    /// Dispatches a press to the body and returns the selection it produced.
    fn press_body(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        target: ScrollTarget,
        offset: usize,
        click_count: usize,
    ) -> Option<BodySelection> {
        cx.update(|window, app| {
            viewer.update(app, |viewer, cx| {
                viewer.begin_body_selection(target, offset, click_count, false, window, cx);
                viewer.selection.clone()
            })
        })
    }

    /// A double click takes the quoted contents or the word, a triple click
    /// takes the logical line even when wrapped, and a fourth takes the body.
    #[gpui::test]
    async fn body_gestures_select_words_lines_and_the_whole_body(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"alpha "quoted value" omega"#, false);
        settle(cx);

        assert_eq!(
            press_body(&viewer, cx, ScrollTarget::Raw, 10, 2),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 7..19,
            }),
            "a double click inside quotes selects the contents without them"
        );
        assert_eq!(
            press_body(&viewer, cx, ScrollTarget::Raw, 22, 2),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 21..26,
            }),
            "a double click off the quotes selects the word run"
        );
        assert_eq!(
            press_body(&viewer, cx, ScrollTarget::Raw, 2, 4),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..26,
            }),
            "a fourth click selects the whole body"
        );

        // One logical line is 600 characters, so it spans several display
        // rows; the line gesture must cover all of it.
        let mut wrapped = "x".repeat(600);
        wrapped.push_str("\nshort");
        show(&viewer, cx, wrapped.as_bytes(), false);
        settle(cx);
        assert_eq!(
            press_body(&viewer, cx, ScrollTarget::Raw, 10, 3),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..600,
            }),
            "a triple click selects the logical line, not the display row"
        );
    }

    /// A press that selects nothing paints a caret at the clicked byte, so the
    /// anchor a later Shift-click extends from is visible. A gesture that
    /// selected text paints its wash instead.
    #[gpui::test]
    async fn a_caret_marks_the_click_anchor(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta", false);
        settle(cx);

        press_body(&viewer, cx, ScrollTarget::Raw, 8, 2);
        redraw(cx);
        assert!(
            cx.debug_bounds("response-raw-body-caret-1").is_none(),
            "a word selection paints its wash, not a caret"
        );

        press_body(&viewer, cx, ScrollTarget::Raw, 3, 1);
        redraw(cx);
        let caret = cx
            .debug_bounds("response-raw-body-caret-0")
            .expect("a click with nothing selected shows its anchor");
        assert!(
            caret.left() > cx.debug_bounds("response-raw-body-line-0").unwrap().left(),
            "the caret sits at the clicked byte, not at the row's start"
        );

        // The next Shift-click extends from the caret, and the wash replaces it.
        let third = cx.debug_bounds("response-raw-body-code-1").expect("row 1");
        let target = point(third.left() + px(1.), third.center().y);
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        cx.simulate_mouse_down(target, MouseButton::Left, shift);
        cx.simulate_mouse_up(target, MouseButton::Left, shift);
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 3..6,
            }),
            "the Shift-click extends from the visible anchor"
        );
        assert!(
            cx.debug_bounds("response-raw-body-selection-0").is_some(),
            "the wash replaces the caret once text is selected"
        );
    }

    /// The body's caret and wash take the request's method hue, the same one the
    /// fields that sent the request use, so the response does not introduce a
    /// second selection accent.
    #[gpui::test]
    async fn the_body_caret_and_wash_share_the_method_hue(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        viewer.update(cx, |viewer, _| {
            viewer.method = HttpMethod::Post;
            viewer.selection_anchor = Some((ScrollTarget::Raw, 3));
        });
        let handle = viewer.clone();
        let caret = cx.update(|_, app| {
            viewer
                .read(app)
                .code_interaction(ScrollTarget::Raw, handle.clone(), true)
                .caret
        });
        assert_eq!(
            caret,
            Some((3, theme::http_method(HttpMethod::Post))),
            "the caret takes the method hue"
        );

        viewer.update(cx, |viewer, _| {
            viewer.selection = Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 1..5,
            });
        });
        let wash = cx.update(|_, app| {
            viewer
                .read(app)
                .code_interaction(ScrollTarget::Raw, handle.clone(), true)
                .selection
        });
        assert_eq!(
            wash,
            Some((
                1..5,
                theme::accent_roles(theme::http_method(HttpMethod::Post)).selection_wash()
            )),
            "the wash takes the same hue's selection wash"
        );
    }

    /// A Shift-click extends from the press that began the selection instead of
    /// starting a new anchor.
    #[gpui::test]
    async fn a_shift_click_extends_the_selection_from_its_anchor(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        let third = cx
            .debug_bounds("response-raw-body-code-2")
            .expect("the third row is painted");
        let target = point(third.left() + px(1.), third.center().y);
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        cx.simulate_mouse_down(target, MouseButton::Left, shift);
        cx.simulate_mouse_up(target, MouseButton::Left, shift);
        redraw(cx);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..11,
            }),
            "the selection grows from its anchor to the clicked byte"
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), "alpha\nbeta\n");
    }

    /// Ctrl+A selects the whole presented text of the active code view.
    #[gpui::test]
    async fn ctrl_a_selects_the_presented_body_and_ctrl_c_copies_it(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta", false);
        settle(cx);

        press_body(&viewer, cx, ScrollTarget::Raw, 0, 1);
        redraw(cx);
        cx.simulate_keystrokes("secondary-a");

        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..10,
            }),
            "the whole body is selected"
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            clipboard(cx),
            "alpha\nbeta",
            "the copy has no line numbers or gutters"
        );
    }

    /// Display rows split one physical line, so a selection across the split
    /// copies the original text with no inserted break.
    #[gpui::test]
    async fn a_selection_across_a_split_row_copies_without_a_line_break(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        let body = "x".repeat(600);
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        // The drag ends where the pointer lands inside the second display row,
        // so read the range back instead of assuming it covers the whole line.
        let selection = cx
            .update(|_, app| viewer.read(app).selection.clone())
            .expect("the drag selects the body");
        assert_eq!(selection.target, ScrollTarget::Raw);
        assert!(
            selection.range.start == 0 && selection.range.end > 512,
            "the selection reaches past the split row: {:?}",
            selection.range
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            clipboard(cx),
            body[..selection.range.end].to_owned(),
            "the split inserts no line break"
        );
    }

    /// A selection belongs to its view's text, so switching views drops it.
    #[gpui::test]
    async fn switching_between_pretty_and_raw_clears_the_selection(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"alpha":1,"beta":2}"#, false);
        settle(cx);

        assert!(
            press_body(&viewer, cx, ScrollTarget::Pretty, 0, 3).is_some(),
            "the Pretty body has selectable text"
        );
        click(cx, "response-view-raw");
        assert!(
            cx.update(|_, app| viewer.read(app).selection.clone())
                .is_none(),
            "the selection does not follow the reader into another view"
        );
    }

    /// A drag that begins with a double click extends by whole words.
    #[gpui::test]
    async fn a_double_click_drag_extends_by_word_in_the_body(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta", false);
        settle(cx);

        press_body(&viewer, cx, ScrollTarget::Raw, 0, 2);
        let second = cx
            .debug_bounds("response-raw-body-code-1")
            .expect("second row painted");
        let target = point(second.left() + px(1.), second.center().y);
        cx.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::default());
        redraw(cx);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..10,
            }),
            "the drag snaps to whole words instead of stopping at a character"
        );
    }

    /// Frames reserve the click for opening and closing a frame, so granular
    /// gestures stay out of them.
    #[gpui::test]
    async fn a_double_click_in_frames_selects_nothing(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut body = String::new();
        for index in 0..3 {
            body.push_str(&format!("data: {{\"index\":{index}}}\n\n"));
        }
        show_event_stream(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        assert_eq!(
            press_body(&viewer, cx, ScrollTarget::Frames, 1, 2),
            None,
            "a frame row keeps its click for expanding the frame"
        );
    }

    #[gpui::test]
    async fn ctrl_c_copies_the_selection_without_line_numbers(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta", false);
        settle(cx);

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        cx.simulate_keystrokes("secondary-c");

        assert_eq!(
            clipboard(cx),
            "alpha\nbeta",
            "the selection copies as text, without gutters or line numbers"
        );
    }

    /// A drag below the list scrolls it toward the pointer, and the selection
    /// includes the rows that scrolling brings into view.
    #[gpui::test]
    async fn a_drag_past_the_bottom_scrolls_and_extends_the_selection(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body: String = (0..400).map(|index| format!("line {index:03}\n")).collect();
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let first = cx
            .debug_bounds("response-raw-body-code-0")
            .expect("first row painted");
        let wrapper = cx.debug_bounds("response-body").expect("body wrapper");
        let start = point(first.left() + px(1.), first.center().y);
        let below = point(first.center().x, wrapper.bottom() + px(40.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        for _ in 0..5 {
            cx.simulate_mouse_move(below, Some(MouseButton::Left), Modifiers::default());
        }
        cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::default());
        redraw(cx);

        assert!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y) < px(-100.),
            "the drag scrolled the list toward the pointer"
        );
        let selection = cx
            .update(|_, app| viewer.read(app).selection.clone())
            .expect("a selection");
        assert_eq!(selection.range.start, 0);
        assert!(
            selection.range.end > 100,
            "the selection reaches rows that were below the viewport"
        );
    }

    #[gpui::test]
    async fn the_streaming_body_selects_and_copies_text(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        append(&viewer, cx, b"alpha\nbeta");
        settle(cx);

        drag_rows(
            cx,
            "response-streaming-body-line-0",
            "response-streaming-body-line-1",
        );

        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Streaming,
                range: 0..10,
            })
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), "alpha\nbeta");
    }

    /// The stream shares the completed views' horizontal affordances: the bar
    /// under the rows and the vertical wheel fallback for a body that only
    /// overflows in width.
    #[gpui::test]
    async fn a_wide_stream_gets_the_shared_horizontal_scrollbar(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        append(&viewer, cx, "a".repeat(6_000).as_bytes());
        settle(cx);

        let scroll = cx.update(|_, app| {
            viewer
                .read(app)
                .streaming
                .as_ref()
                .expect("the stream is presented")
                .scroll
                .clone()
        });
        assert!(
            list_max(&scroll).width > px(0.),
            "the streamed line is wider than the pane"
        );
        assert!(
            cx.debug_bounds("response-hscroll").is_some(),
            "the stream gets the horizontal scrollbar"
        );

        let body = cx
            .debug_bounds("response-streaming-body")
            .expect("streaming body");
        wheel(cx, body.center(), -3.);
        assert!(
            list_offset(&scroll).x < px(0.),
            "the wheel moves the stream sideways"
        );
    }

    fn event_stream_headers() -> Vec<(String, String)> {
        vec![("content-type".into(), "text/event-stream".into())]
    }

    fn show_event_stream(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
        body: &[u8],
        truncated: bool,
    ) {
        let response = ResponseRecord {
            status: 200,
            headers: event_stream_headers(),
            body: Bytes::copy_from_slice(body),
            duration: Duration::from_millis(12),
            truncated,
            cookies: Vec::new(),
        };
        let headers = response.headers.clone();
        let preview = preview_body(&response);
        let retained = response.body.clone();
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(headers, Vec::new(), preview, retained, HttpMethod::Get, cx);
            });
        });
        redraw(cx);
    }

    /// The rows the completed frames view would present.
    fn frame_rows(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        cx.update(|_, app| {
            let viewer = viewer.read(app);
            let lines = viewer.frames_lines().expect("frames are ready");
            (0..lines.row_count())
                .map(|index| lines.text()[lines.row_range(index)].to_owned())
                .collect()
        })
    }

    fn streamed_frame_rows(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        cx.update(|_, app| {
            let viewer = viewer.read(app);
            let stream = viewer.streaming.as_ref().expect("a stream");
            let lines = stream.frames.as_ref().expect("frames built").lines();
            (0..lines.row_count())
                .map(|index| lines.text()[lines.row_range(index)].to_owned())
                .collect()
        })
    }

    #[gpui::test]
    async fn a_header_detected_stream_builds_frames_and_raw_rows(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, event_stream_headers());
        append(&viewer, cx, b"data: {\"a\":1}\n\n");

        let (view, raw_rows, frames) = cx.update(|_, app| {
            let viewer = viewer.read(app);
            let stream = viewer.streaming.as_ref().expect("a stream");
            (
                stream.view,
                stream.lines.row_count(),
                stream.frames.as_ref().expect("frames").count(),
            )
        });
        assert_eq!(view, ViewMode::Frames, "an event stream opens as frames");
        assert_eq!(frames, 1);
        assert_eq!(raw_rows, 3, "the raw rows keep growing beside the frames");
        assert_eq!(streamed_frame_rows(&viewer, cx)[0], "{\"a\":1}");

        append(&viewer, cx, b"data: two\n\n");
        assert_eq!(
            cx.update(|_, app| viewer
                .read(app)
                .streaming
                .as_ref()
                .unwrap()
                .frames
                .as_ref()
                .unwrap()
                .count()),
            2
        );
    }

    #[gpui::test]
    async fn a_stream_is_sniffed_from_its_first_line(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        append(&viewer, cx, b"dat");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().view),
            ViewMode::Raw,
            "an incomplete first line does not decide yet"
        );

        append(&viewer, cx, b"a: {}\n\n");
        let (view, frames) = cx.update(|_, app| {
            let stream = viewer.read(app).streaming.as_ref().unwrap();
            (
                stream.view,
                stream.frames.as_ref().map(|frames| frames.count()),
            )
        });
        assert_eq!(view, ViewMode::Frames);
        assert_eq!(frames, Some(1));
        assert_eq!(streamed_frame_rows(&viewer, cx)[0], "{}");
    }

    #[gpui::test]
    async fn a_json_body_is_not_mistaken_for_a_stream(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        append(&viewer, cx, b"{\"data\": 1}\n");
        let (view, frames) = cx.update(|_, app| {
            let stream = viewer.read(app).streaming.as_ref().unwrap();
            (stream.view, stream.frames.is_some())
        });
        assert_eq!(view, ViewMode::Raw);
        assert!(!frames);
    }

    #[gpui::test]
    async fn the_streaming_strip_switches_between_frames_and_raw(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, event_stream_headers());
        append(&viewer, cx, b"data: one\n\ndata: two\n\n");
        settle(cx);
        assert!(cx.debug_bounds("response-streaming-frames").is_some());

        click(cx, "response-view-raw");
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().view),
            ViewMode::Raw
        );
        assert!(cx.debug_bounds("response-streaming-body-line-0").is_some());

        click(cx, "response-view-frames");
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().view),
            ViewMode::Frames
        );
    }

    #[gpui::test]
    async fn frames_follow_the_newest_frame_until_the_reader_scrolls_up(cx: &mut TestAppContext) {
        // The pause is compared as an exact offset and the wheel is aimed at
        // the painted frames list. Row heights follow the process-wide editor
        // font, so a parallel test switching the interface language or font
        // re-lays out the list between the wheel and the read and leaves the
        // reader at the new tail. This test owns the interface globals for its
        // duration.
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, event_stream_headers());
        let body: String = (0..400).map(|index| format!("data: {index}\n\n")).collect();
        append(&viewer, cx, body.as_bytes());
        settle(cx);

        let scroll = cx.update(|_, app| {
            viewer
                .read(app)
                .streaming
                .as_ref()
                .unwrap()
                .frames_scroll
                .clone()
        });
        let max = list_max(&scroll).height;
        assert!(max > px(0.), "the frames overflow the pane");
        assert_eq!(
            list_offset(&scroll).y,
            -max,
            "the newest frame stays in view"
        );

        let region = cx
            .debug_bounds("response-streaming-frames")
            .expect("frames body");
        wheel(cx, region.center(), 3.);
        let paused = list_offset(&scroll).y;
        let tail = -max;
        assert!(
            paused > tail,
            "the wheel moved above the tail: paused {paused:?}, tail {tail:?}, region {region:?}, \
             follow {:?}",
            cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().frames_follow)
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().frames_follow),
            "a reader above the tail stops following before the next frame arrives"
        );

        append(&viewer, cx, b"data: later\n\ndata: newest\n\n");
        settle(cx);
        assert_eq!(
            list_offset(&scroll).y,
            paused,
            "new frames do not drag a reader who scrolled up"
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).streaming.as_ref().unwrap().frames_follow),
            "following stays paused above the tail"
        );
    }

    #[gpui::test]
    async fn a_clicked_frame_expands_only_that_frame(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(
            &viewer,
            cx,
            b"data: {\"a\":1}\n\ndata: {\"b\":2}\n\n",
            false,
        );
        settle(cx);
        assert_eq!(
            frame_rows(&viewer, cx),
            ["{\"a\":1}", "{\"b\":2}", ""],
            "each frame starts as one compact line"
        );

        click(cx, "response-frames-body-line-0");
        assert_eq!(
            frame_rows(&viewer, cx),
            ["{", "  \"a\": 1", "}", "{\"b\":2}", ""],
            "only the clicked frame expands"
        );

        // The closing brace is short; its row center sits in the gutter, so the
        // press goes to the code cell itself.
        click(cx, "response-frames-body-code-2");
        assert_eq!(
            frame_rows(&viewer, cx),
            ["{\"a\":1}", "{\"b\":2}", ""],
            "clicking a row of the expanded frame collapses it"
        );
    }

    #[gpui::test]
    async fn the_frames_view_takes_part_in_the_body_search(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(
            &viewer,
            cx,
            b"event: alpha\ndata: {\"a\":1}\n\nevent: beta\ndata: two\n\n",
            false,
        );
        settle(cx);

        open_find(&viewer, cx);
        assert!(
            cx.debug_bounds("response-body-search").is_some(),
            "Ctrl+F opens the body search over the frames"
        );

        set_body_query(&viewer, cx, "alpha");
        assert_eq!(body_label(&viewer, cx), "1 of 1");
        assert_eq!(body_current(&viewer, cx), Some(0));
        assert_eq!(current_row(&viewer, cx), Some(0));

        set_body_query(&viewer, cx, "two");
        assert_eq!(
            current_row(&viewer, cx),
            Some(1),
            "a payload is found on its frame's row"
        );
    }

    #[gpui::test]
    async fn expanding_a_frame_under_a_search_recomputes_the_matches(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(
            &viewer,
            cx,
            b"data: {\"alpha\":1}\n\ndata: {\"alpha\":2}\n\ndata: {\"alpha\":3}\n\ndata: {\"alpha\":4}\n\n",
            false,
        );
        settle(cx);
        set_body_query(&viewer, cx, "alpha");
        assert_eq!(body_label(&viewer, cx), "1 of 4");

        // Move onto the third frame, then open it; the third match moves down
        // as the frame's rows are inserted above it.
        advance_body(&viewer, cx, 2);
        assert_eq!(current_row(&viewer, cx), Some(2));

        click(cx, "response-frames-body-line-2");
        assert_eq!(body_label(&viewer, cx), "3 of 4");
        assert_eq!(
            current_row(&viewer, cx),
            Some(3),
            "the match follows its frame's rows instead of the row it used to sit on"
        );
    }

    #[gpui::test]
    async fn expanded_frames_survive_a_switch_to_raw(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(&viewer, cx, b"data: {\"a\":1}\n\n", false);
        settle(cx);

        click(cx, "response-frames-body-line-0");
        click(cx, "response-view-raw");
        settle(cx);
        click(cx, "response-view-frames");
        settle(cx);
        assert_eq!(
            frame_rows(&viewer, cx),
            ["{", "  \"a\": 1", "}", ""],
            "the expanded frame survives a round trip through Raw"
        );
    }

    #[gpui::test]
    async fn a_streamed_frame_expands_and_stays_expanded_after_completion(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, event_stream_headers());
        append(&viewer, cx, b"data: {\"a\":1}\n\ndata: two\n\n");
        settle(cx);

        click(cx, "response-streaming-frames-line-0");
        assert_eq!(
            streamed_frame_rows(&viewer, cx),
            ["{", "  \"a\": 1", "}", "two", ""],
            "a live frame expands from its row"
        );

        show_event_stream(&viewer, cx, b"data: {\"a\":1}\n\ndata: two\n\n", false);
        settle(cx);
        assert_eq!(
            frame_rows(&viewer, cx),
            ["{", "  \"a\": 1", "}", "two", ""],
            "the completed frames keep the expanded frame"
        );
    }

    #[gpui::test]
    async fn a_completed_event_stream_opens_as_frames(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(&viewer, cx, b"event: message\ndata: {\"a\":1}\n\n", false);
        settle(cx);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Frames
        );
        assert!(cx.debug_bounds("response-view-frames").is_some());
        assert!(cx.debug_bounds("response-view-raw").is_some());
        assert!(
            cx.debug_bounds("response-view-pretty").is_none(),
            "Pretty is not offered for an event stream"
        );
        assert_eq!(frame_rows(&viewer, cx)[0], "message  {\"a\":1}");

        // A JSON body never offers Frames.
        show(&viewer, cx, br#"{"a":1}"#, false);
        settle(cx);
        assert!(!cx.update(|_, app| viewer.read(app).event_stream));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );
    }

    #[gpui::test]
    async fn a_new_response_starts_its_body_at_the_top(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut first = String::new();
        for index in 0..60 {
            first.push_str(&format!("data: frame-{index}\n\n"));
        }
        show_event_stream(&viewer, cx, first.as_bytes(), false);
        settle(cx);

        // A reader scrolled the previous response down to its end.
        let scroll = cx.update(|_, app| viewer.read(app).frames_scroll.clone());
        let scrolled = list_max(&scroll).height;
        assert!(scrolled > px(0.), "the first body overflows the pane");
        scroll
            .0
            .borrow()
            .base_handle
            .set_offset(gpui::point(px(0.), -scrolled));

        let mut second = String::new();
        for index in 0..60 {
            second.push_str(&format!("data: next-{index}\n\n"));
        }
        show_event_stream(&viewer, cx, second.as_bytes(), false);
        settle(cx);

        assert!(
            list_max(&scroll).height > px(0.),
            "the second body also overflows, so a stale offset would be valid"
        );
        assert_eq!(
            list_offset(&scroll).y,
            px(0.),
            "a new body opens at its top, not where the previous one was left"
        );
    }

    #[gpui::test]
    async fn a_large_event_stream_prepares_its_frames_off_thread(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = format!(
            "data: {{\"pad\":\"{}\"}}\n\n",
            "x".repeat(FORMAT_DEFAULT_LIMIT + 1)
        );
        show_event_stream(&viewer, cx, body.as_bytes(), false);
        redraw(cx);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Frames
        );
        assert!(
            cx.debug_bounds("response-parsing").is_some(),
            "the large preview shows the preparation indication"
        );

        cx.run_until_parked();
        settle(cx);
        assert!(
            cx.update(|_, app| viewer.read(app).frames_body().is_some()),
            "the prepared frames replace the indication"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).frames_body().map(Frames::count)),
            Some(1),
            "the one large frame is prepared and installed"
        );
        assert!(
            frame_rows(&viewer, cx).len() > 1,
            "its single line splits into many display rows"
        );
    }

    #[gpui::test]
    async fn a_completed_stream_presents_its_trailing_frame(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(&viewer, cx, b"data: closed\n\ndata: trailing", false);
        settle(cx);

        let rows = frame_rows(&viewer, cx);
        assert_eq!(
            rows,
            ["closed", "trailing", ""],
            "the unterminated event is presented as the last frame"
        );
    }

    #[gpui::test]
    async fn an_event_stream_without_frames_shows_an_empty_state(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(&viewer, cx, b"id: 1\n", false);
        settle(cx);

        assert_eq!(
            cx.update(|_, app| viewer.read(app).frames_body().map(Frames::count)),
            Some(0)
        );
        assert!(
            cx.debug_bounds("response-frames-empty").is_some(),
            "the empty state names the event stream"
        );
    }

    #[gpui::test]
    async fn a_comment_block_is_presented_before_the_following_frame(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(
            &viewer,
            cx,
            b":hb\n\nevent: stdout\ndata: {\"text\":\"hi\"}\n\n",
            false,
        );
        settle(cx);

        assert_eq!(
            frame_rows(&viewer, cx),
            [":hb", "stdout  {\"text\":\"hi\"}", ""],
            "the heartbeat comment keeps its own row in Frames"
        );
    }

    #[gpui::test]
    async fn an_event_stream_raw_view_has_no_invalid_json_warning(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(&viewer, cx, b"data: {\"a\":1}\n\n", true);
        settle(cx);

        click(cx, "response-view-raw");
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Raw,
            "Raw is offered for a completed event stream"
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).invalid_json),
            "an event stream is never reported as invalid JSON"
        );
        assert!(cx.debug_bounds("response-invalid-json").is_none());
        assert!(
            cx.debug_bounds("response-preview-notice").is_some(),
            "the preview-limit notice remains"
        );
    }

    #[gpui::test]
    async fn frames_select_and_copy_across_frames(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(&viewer, cx, b"data: alpha\n\ndata: beta\n\n", false);
        settle(cx);

        drag_rows(
            cx,
            "response-frames-body-line-0",
            "response-frames-body-line-1",
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Frames,
                range: 0..10,
            })
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), "alpha\nbeta");

        click(cx, "response-copy-body");
        assert_eq!(
            clipboard(cx),
            "data: alpha\n\ndata: beta\n\n",
            "Copy body keeps the raw retained bytes"
        );
    }

    #[gpui::test]
    async fn wrapping_reflows_a_wide_raw_body(cx: &mut TestAppContext) {
        // The wrap point follows the process-wide editor font, which this test
        // sets; no parallel test may put it back mid-measurement.
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(900.), px(700.)));
        settle(cx);
        let long = "x".repeat(3_000);
        let body = format!("alpha\n{long}\nomega");
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        let unwrapped = display_rows(&viewer, cx).row_count();
        assert!(
            cx.update(|_, app| viewer.read(app).hscroll.is_some()),
            "the unwrapped row is wider than the viewport"
        );
        assert!(
            list_max(&cx.update(|_, app| viewer.read(app).raw_scroll.clone())).width > px(0.),
            "the raw list overflows horizontally"
        );

        set_wrap(&viewer, cx, true);
        let wrapped = display_rows(&viewer, cx);
        assert!(
            wrapped.row_count() > unwrapped,
            "wrapping splits the long line into more display rows"
        );
        assert_eq!(
            wrapped.text(),
            body,
            "wrapping changes presentation, not the body text"
        );
        assert!(
            cx.update(|_, app| viewer.read(app).hscroll.is_none()),
            "wrapped rows do not overflow horizontally"
        );
        assert_eq!(
            wrapped.row_line(0),
            Some(1),
            "the first physical line keeps its number"
        );
        let first_long = (1..wrapped.row_count())
            .find(|index| wrapped.row_line(*index) == Some(2))
            .expect("the long line has a numbered first row");
        for continuation in first_long + 1..first_long + 3 {
            assert_eq!(
                wrapped.row_line(continuation),
                None,
                "a wrapped row keeps an empty gutter"
            );
        }
        assert_eq!(
            wrapped.row_line(first_long + 3),
            None,
            "the long line spans more than three rows at this width"
        );
        let last = wrapped.row_count() - 1;
        assert_eq!(
            wrapped.row_line(last),
            Some(3),
            "the line after the wrapped one gets the next number"
        );

        click(cx, "response-copy-body");
        assert_eq!(
            clipboard(cx),
            body,
            "Copy body still yields the original line breaks"
        );

        set_wrap(&viewer, cx, false);
        assert!(
            cx.update(|_, app| viewer.read(app).hscroll.is_some()),
            "turning wrapping off restores the horizontal scrollbar"
        );
        assert!(
            cx.debug_bounds("response-hscroll").is_some(),
            "the scrollbar control is painted again"
        );
    }

    #[gpui::test]
    async fn wrapped_rows_reflow_with_the_pane_and_the_font(cx: &mut TestAppContext) {
        // The wrap point follows the process-wide editor font, which this
        // test sets between measurements; no parallel test may reset it.
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(1_200.), px(700.)));
        settle(cx);
        let body = format!("alpha\n{}\nomega", "y".repeat(3_000));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        set_wrap(&viewer, cx, true);
        let wide = display_rows(&viewer, cx).row_count();

        cx.simulate_resize(Size::new(px(520.), px(700.)));
        settle(cx);
        let narrow = display_rows(&viewer, cx).row_count();
        assert!(
            narrow > wide,
            "a narrower pane holds fewer columns and reflows the line"
        );
        assert!(
            list_max(&cx.update(|_, app| viewer.read(app).raw_scroll.clone())).width <= px(0.5),
            "no wrapped row overflows the narrower viewport"
        );

        let previous = editor_font_size();
        crate::metrics::set_editor_font_size(13);
        settle(cx);
        let small = display_rows(&viewer, cx).row_count();
        crate::metrics::set_editor_font_size(16);
        settle(cx);
        let larger = display_rows(&viewer, cx).row_count();
        crate::metrics::set_editor_font_size(previous);
        assert!(
            larger > small,
            "a larger code font fits fewer columns and reflows the wrapped rows"
        );
    }

    /// Repeated resize targets coalesce into one reflow for the target that
    /// was current when the job started plus one for the latest target that
    /// arrived meanwhile. The rows already installed stay painted until the
    /// latest target replaces them, and source positions are untouched.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn resizing_coalesces_reflows_and_keeps_the_previous_rows_painted(
        cx: &mut TestAppContext,
    ) {
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(900.), px(700.)));
        settle(cx);
        let body = format!("alpha\n{}\nomega", "x".repeat(3_000));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        set_wrap(&viewer, cx, true);
        settle(cx);

        let installed = cx.update(|_, app| viewer.read(app).raw_display_lines());
        let installed_columns =
            cx.update(|_, app| viewer.read(app).wrapped_raw.as_ref().unwrap().columns);
        let jobs = cx.update(|_, app| viewer.read(app).wrap_jobs_started);
        assert!(jobs >= 1, "turning wrap on reflows the body");
        assert!(
            cx.update(|_, app| viewer.read(app).wrap_in_flight.is_none()),
            "the initial reflow settled"
        );

        // A selection and its caret anchor are source offsets: a reflow must
        // not move them.
        let selection = BodySelection {
            target: ScrollTarget::Raw,
            range: 3..9,
        };
        cx.update(|_, app| {
            viewer.update(app, |viewer, _| {
                viewer.selection = Some(selection.clone());
                viewer.selection_anchor = Some((ScrollTarget::Raw, 3));
            });
        });

        // Three resize targets arrive before the executor runs. Each frame
        // measures the new viewport and the following render re-splits for
        // it, so the targets are the widths a real window produces. The
        // first target starts one job; the newer ones wait and replace the
        // desired target.
        let source = cx.update(|_, app| viewer.read(app).raw_lines.clone());
        let mut first_target = None;
        let mut latest = None;
        for width in [820.0_f32, 760., 700.] {
            cx.simulate_resize(Size::new(px(width), px(700.)));
            // One frame records the new viewport width; the next renders
            // with it and asks for the reflow.
            redraw(cx);
            redraw(cx);
            let (in_flight, desired, expected) = cx.update(|window, app| {
                let viewer = viewer.read(app);
                let measured = viewer.wrap_width.expect("the wrapped viewport measured");
                (
                    viewer.wrap_in_flight.map(|key| key.columns),
                    viewer.wrap_desired.map(|key| key.columns),
                    wrap_columns(window, measured, &source),
                )
            });
            assert_eq!(
                cx.update(|_, app| viewer.read(app).wrap_jobs_started),
                jobs + 1,
                "the queued resize targets start no extra full-body reflow"
            );
            assert_eq!(desired, Some(expected), "the latest target wins");
            match first_target {
                None => {
                    assert_eq!(
                        in_flight,
                        Some(expected),
                        "the first target starts the reflow"
                    );
                }
                Some(first) => {
                    assert_eq!(in_flight, Some(first), "the newer targets wait for it");
                    assert_ne!(first, expected, "each resize asks for another width");
                }
            }
            first_target.get_or_insert(expected);
            latest = Some(expected);
            assert!(
                Rc::ptr_eq(
                    &installed,
                    &cx.update(|_, app| viewer.read(app).raw_display_lines())
                ),
                "the previous wrapped rows stay painted while the latest prepares"
            );
        }
        let latest = latest.expect("three resize targets");

        // The in-flight result is stale: it is discarded, and the latest
        // target starts on the next frame.
        cx.run_until_parked();
        // A repaint during the pump may already have started the latest
        // target; either way the discarded first target never reaches the
        // painted rows.
        let after_discard =
            cx.update(|_, app| viewer.read(app).wrapped_raw.as_ref().unwrap().columns);
        assert!(
            after_discard == installed_columns || after_discard == latest,
            "a stale result never replaces the painted rows"
        );
        redraw(cx);
        cx.run_until_parked();

        let settled = cx.update(|_, app| viewer.read(app).raw_display_lines());
        assert!(
            !Rc::ptr_eq(&installed, &settled),
            "the latest reflow installs new rows"
        );
        assert_eq!(settled.text(), body, "the content is unchanged");
        assert!(
            settled.row_count() > installed.row_count(),
            "the narrower target splits the long line further"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).wrapped_raw.as_ref().unwrap().columns),
            latest,
            "the installed rows were split for the latest target"
        );
        for index in 0..settled.row_count() {
            let width =
                super::super::text_width::display_width(&settled.text()[settled.row_range(index)]);
            assert!(
                width <= latest,
                "row {index} fits the target width: {width} > {latest}"
            );
        }

        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(selection),
            "the selection keeps its source bytes"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection_anchor),
            Some((ScrollTarget::Raw, 3)),
            "the caret anchor keeps its source byte"
        );
    }

    #[gpui::test]
    async fn wrapping_applies_to_the_pretty_view_too(cx: &mut TestAppContext) {
        // The row count depends on the process-wide editor font, so no
        // parallel test may change it between the two measurements.
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(760.), px(700.)));
        settle(cx);
        let body = format!("{{\"key\":\"{}\"}}", "z".repeat(1_200));
        show(&viewer, cx, body.as_bytes(), false);
        // Small JSON opens formatted, so the active rows are the Pretty ones.
        let unwrapped = display_rows(&viewer, cx).row_count();
        assert!(cx.update(|_, app| viewer.read(app).mode == ViewMode::Pretty));

        set_wrap(&viewer, cx, true);
        let wrapped = display_rows(&viewer, cx);
        assert!(
            wrapped.row_count() > unwrapped,
            "the Pretty view wraps its long formatted line"
        );
        assert!(
            wrapped.text().contains(&"z".repeat(1_200)),
            "the formatted line keeps its content"
        );
        assert!(
            cx.update(|_, app| viewer.read(app).hscroll.is_none()),
            "the Pretty view shows no horizontal overflow"
        );
    }

    /// Find matches are source offsets, so wrapping changes which display row
    /// paints a match but not the count, and navigation keeps scrolling to the
    /// row that now holds it.
    #[gpui::test]
    async fn wrap_keeps_match_counts_and_maps_them_onto_the_new_rows(cx: &mut TestAppContext) {
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(720.), px(650.)));
        settle(cx);
        let long = format!("{}needle{}", "x".repeat(700), "y".repeat(50));
        let body = format!("needle first\n{long}\nomega");
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        open_find(&viewer, cx);

        set_body_query(&viewer, cx, "needle");
        assert_eq!(body_label(&viewer, cx), "1 of 2");
        let unwrapped = display_rows(&viewer, cx);
        let first_offset = cx
            .update(|_, app| viewer.read(app).current_body_match().unwrap())
            .offset;
        assert_eq!(first_offset, 0);
        let second_offset = cx.update(|_, app| {
            let viewer = viewer.read(app);
            viewer.body_matches.get(1).copied()
        });
        let second_offset = second_offset
            .expect("the long line holds the second match")
            .offset;
        assert_eq!(
            current_row(&viewer, cx),
            unwrapped.row_for_offset(first_offset)
        );
        advance_body(&viewer, cx, 1);
        assert_eq!(body_label(&viewer, cx), "2 of 2");
        let unwrapped_second_row = current_row(&viewer, cx).expect("the second match has a row");
        assert_eq!(
            Some(unwrapped_second_row),
            unwrapped.row_for_offset(second_offset)
        );

        set_wrap(&viewer, cx, true);
        assert_eq!(
            body_label(&viewer, cx),
            "2 of 2",
            "wrapping changes no match count"
        );
        let wrapped = display_rows(&viewer, cx);
        assert!(wrapped.row_count() > unwrapped.row_count());
        let wrapped_second_row = current_row(&viewer, cx).expect("the second match has a row");
        assert_eq!(
            Some(wrapped_second_row),
            wrapped.row_for_offset(second_offset),
            "the match maps onto the wrapped display row"
        );
        assert!(
            wrapped_second_row > unwrapped_second_row,
            "the narrower rows push the match down"
        );

        // Enter wraps to the first match; Shift+Enter returns to the second.
        advance_body(&viewer, cx, 1);
        assert_eq!(body_label(&viewer, cx), "1 of 2");
        assert_eq!(
            current_row(&viewer, cx),
            wrapped.row_for_offset(first_offset)
        );
        advance_body(&viewer, cx, -1);
        assert_eq!(body_label(&viewer, cx), "2 of 2");
        assert_eq!(
            current_row(&viewer, cx),
            Some(wrapped_second_row),
            "navigating back scrolls to the same mapped row"
        );
    }

    /// Wrap mode changes only where rows break: the text, every physical
    /// line's number, and the gutter geometry match the unwrapped view.
    #[gpui::test]
    async fn wrap_mode_paints_the_same_text_numbers_and_gutter(cx: &mut TestAppContext) {
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(640.), px(600.)));
        settle(cx);
        let body = format!("alpha\n{}\nomega\n{}", "x".repeat(900), "y".repeat(300));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        let raw = display_rows(&viewer, cx);
        assert_eq!(raw.text(), body);
        let numbered = |lines: &CodeLines| -> Vec<usize> {
            (0..lines.row_count())
                .filter_map(|row| lines.row_line(row))
                .collect()
        };
        let raw_numbers = numbered(&raw);

        set_wrap(&viewer, cx, true);
        let wrapped = display_rows(&viewer, cx);
        assert_eq!(
            wrapped.text(),
            body,
            "wrapping copies no text and changes no content"
        );
        assert_eq!(
            numbered(&wrapped),
            raw_numbers,
            "every physical line keeps its number in the wrapped view"
        );
        assert!(wrapped.row_count() > raw.row_count());

        let (raw_gutter, wrapped_gutter) = cx.update(|window, app| {
            viewer.update(app, |viewer, _| {
                (
                    viewer.raw_lines.gutter_width(window),
                    wrapped.gutter_width(window),
                )
            })
        });
        assert_eq!(
            raw_gutter, wrapped_gutter,
            "the same physical lines reserve the same gutter"
        );
    }

    #[gpui::test]
    async fn a_binary_response_replaces_the_text_views_with_a_save_card(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            png_headers(),
            &[0x89, b'P', b'N', b'G', 0, 1, 2, 3],
            false,
        );

        assert!(cx.debug_bounds("response-binary-card").is_some());
        assert!(cx.debug_bounds("response-save-body").is_some());
        assert!(
            cx.debug_bounds("response-copy-body").is_none(),
            "a binary body has no text to copy"
        );
        assert!(
            cx.debug_bounds("response-view-controls").is_none(),
            "no text view selector is offered"
        );
        assert!(cx.debug_bounds("response-raw-body").is_none());
        assert!(cx.debug_bounds("response-binary-truncated").is_none());

        // The Headers section is unchanged.
        click(cx, "response-tab-headers");
        assert!(cx.debug_bounds("response-headers").is_some());
    }

    #[gpui::test]
    async fn an_unlabeled_nul_body_renders_the_binary_card(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, Vec::new(), b"abc\0def", false);

        assert!(cx.debug_bounds("response-binary-card").is_some());
        assert!(cx.debug_bounds("response-save-body").is_some());
        assert!(cx.debug_bounds("response-raw-body").is_none());
    }

    #[gpui::test]
    async fn a_textual_media_type_keeps_its_text_views(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![("content-type".into(), "text/csv".into())],
            &[b'a', 0xff, b'b'],
            false,
        );

        assert!(cx.debug_bounds("response-binary-card").is_none());
        assert!(cx.debug_bounds("response-raw-body").is_some());
        assert!(cx.debug_bounds("response-copy-body").is_some());
    }

    #[gpui::test]
    async fn a_truncated_binary_card_states_the_file_is_partial(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], true);

        assert!(cx.debug_bounds("response-binary-card").is_some());
        assert!(cx.debug_bounds("response-binary-truncated").is_some());
    }

    #[gpui::test]
    async fn a_stored_binary_body_offers_neither_save_nor_copy(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let stored = StoredResponse {
            status: 200,
            headers: png_headers(),
            body: String::new(),
            body_bytes: 4,
            body_limited: false,
            truncated: false,
            binary: Some(posthaste_core::history::StoredBinary {
                media_type: Some("image/png".into()),
                file_name: Some("plot.png".into()),
            }),
            cookies: Vec::new(),
        };
        let headers = stored.headers.clone();
        let preview = preview_stored_body(&stored);
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.show_parts(
                    headers,
                    Vec::new(),
                    preview,
                    Bytes::new(),
                    HttpMethod::Get,
                    cx,
                );
            });
        });
        redraw(cx);

        assert!(cx.debug_bounds("response-binary-card").is_some());
        assert!(cx.debug_bounds("response-binary-not-stored").is_some());
        assert!(cx.debug_bounds("response-binary-actions").is_none());
        assert!(cx.debug_bounds("response-save-body").is_none());
        assert!(cx.debug_bounds("response-save-downloads").is_none());
        assert!(cx.debug_bounds("response-view-as-text").is_none());
        assert!(cx.debug_bounds("response-copy-body").is_none());
        assert!(cx.debug_bounds("response-copy-base64").is_none());
    }

    #[gpui::test]
    async fn a_binary_stream_is_detected_from_the_headers_alone(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, png_headers());

        assert!(cx.debug_bounds("response-binary-card").is_some());
        assert!(cx.debug_bounds("response-streaming-body").is_none());
        let meta = cx
            .update(|_, app| viewer.read(app).streaming_meta())
            .expect("a stream is present");
        assert_eq!(meta.received, 0);
        assert_eq!(
            meta.binary
                .expect("binary from the headers")
                .media_type
                .as_deref(),
            Some("image/png")
        );
    }

    #[gpui::test]
    async fn a_binary_stream_is_detected_from_the_first_chunk(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        append(&viewer, cx, &[b'a', 0, b'b']);

        let meta = cx
            .update(|_, app| viewer.read(app).streaming_meta())
            .expect("a stream is present");
        assert_eq!(meta.received, 3);
        assert!(meta.binary.is_some(), "the NUL byte identifies binary");
        assert!(cx.debug_bounds("response-binary-card").is_some());

        // Further chunks are counted without being decoded into rows.
        append(&viewer, cx, &[0xff; 10]);
        let (meta, lines) = cx.update(|_, app| {
            let viewer = viewer.read(app);
            let stream = viewer.streaming.as_ref().expect("a stream is present");
            (
                viewer.streaming_meta().expect("metadata"),
                stream.lines.clone(),
            )
        });
        assert_eq!(meta.received, 13);
        assert!(lines.text().is_empty(), "binary bytes are never decoded");
    }

    #[gpui::test]
    async fn cancelling_a_binary_stream_discards_its_partial_body(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, png_headers());
        append(&viewer, cx, &[0x89, b'P', b'N', b'G']);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                assert!(viewer.clear_streaming(cx));
            });
        });
        redraw(cx);

        // The partial body lives in the stream state; once that is gone the
        // card has nothing to show. Paint bounds go stale once an element
        // disappears, so absence is checked on the state, not the scene.
        assert!(
            cx.update(|_, app| viewer.read(app).streaming_meta())
                .is_none()
        );
    }

    #[gpui::test]
    async fn saving_a_binary_body_writes_the_exact_bytes_and_reports_the_path(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let target = dir.path().join("plot.png");
        let bytes = [0x89, b'P', b'N', b'G', 0, 1, 2, 3];
        show_with_headers(&viewer, cx, png_headers(), &bytes, false);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(std::fs::read(&target).expect("the file is written"), bytes);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Saved {
                path: target.clone(),
                partial: false,
            })
        );
        assert!(cx.debug_bounds("response-save-feedback").is_some());
    }

    #[gpui::test]
    async fn a_failed_save_reports_the_error_and_keeps_the_response(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        // The parent directory does not exist, so the write fails.
        let target = dir.path().join("missing").join("plot.png");
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], false);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        redraw(cx);

        assert!(matches!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Failed { .. })
        ));
        assert!(cx.debug_bounds("response-save-error").is_some());
        assert!(
            cx.update(|_, app| viewer.read(app).has_response()),
            "the response survives a failed save"
        );
        assert!(cx.debug_bounds("response-binary-card").is_some());
    }

    #[gpui::test]
    async fn a_truncated_binary_saves_the_retained_prefix(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let target = dir.path().join("plot.png");
        let retained = [0x89, b'P', b'N', b'G'];
        show_with_headers(&viewer, cx, png_headers(), &retained, true);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(
            std::fs::read(&target).expect("the retained prefix is written"),
            retained
        );
        assert!(matches!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Saved { partial: true, .. })
        ));
        assert!(
            cx.debug_bounds("response-save-feedback").is_some(),
            "the confirmation states that the file is partial"
        );
    }

    #[gpui::test]
    async fn a_live_binary_card_lists_its_actions_in_order(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], false);

        assert!(cx.debug_bounds("response-binary-actions").is_some());
        assert!(cx.debug_bounds("response-copy-base64").is_some());
        assert!(
            cx.debug_bounds("response-copy-body").is_none(),
            "a binary body copies base64 instead of decoded text"
        );
        let save = cx
            .debug_bounds("response-save-body")
            .expect("Save body… is offered");
        let downloads = cx
            .debug_bounds("response-save-downloads")
            .expect("Save to Downloads is offered");
        let as_text = cx
            .debug_bounds("response-view-as-text")
            .expect("View as text is offered");
        let at = |bounds: gpui::Bounds<gpui::Pixels>| (bounds.origin.y, bounds.origin.x);
        assert!(at(save) < at(downloads), "Save body… comes first");
        assert!(at(downloads) < at(as_text), "View as text comes last");
    }

    #[gpui::test]
    async fn the_binary_card_leads_with_the_file_name(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], false);

        let title = cx
            .debug_bounds("response-binary-title")
            .expect("the file name is the title");
        let facts = cx
            .debug_bounds("response-binary-facts")
            .expect("the media type, size, and name share one facts line");
        assert!(
            title.origin.y < facts.origin.y,
            "the title sits above the single facts line"
        );
    }

    #[gpui::test]
    async fn a_generic_binary_body_shows_the_format_its_bytes_reveal(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![("content-type".into(), "application/octet-stream".into())],
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            false,
        );

        assert!(cx.debug_bounds("response-binary-card").is_some());
        assert!(cx.debug_bounds("response-binary-detected").is_some());
    }

    #[gpui::test]
    async fn a_declared_type_is_not_second_guessed_by_the_bytes(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], false);

        assert!(
            cx.debug_bounds("response-binary-detected").is_none(),
            "a declared image/png needs no detected-format line"
        );
    }

    #[gpui::test]
    async fn a_quick_save_never_overwrites_an_existing_file(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        std::fs::write(dir.path().join("plot.png"), b"older").expect("seed the collision");
        let bytes = [0x89, b'P', b'N', b'G', 0, 1];
        show_with_headers(&viewer, cx, png_headers(), &bytes, false);
        let quick = dir.path().to_path_buf();
        cx.update(|_, app| {
            viewer.update(app, |viewer, _| viewer.save_directory = Some(quick));
        });

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body_to_downloads(cx));
        });
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(
            std::fs::read(dir.path().join("plot.png")).expect("the original is kept"),
            b"older"
        );
        let target = dir.path().join("plot (1).png");
        assert_eq!(
            std::fs::read(&target).expect("the collision name is written"),
            bytes
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Saved {
                path: target,
                partial: false,
            })
        );
        assert!(
            cx.update(|_, app| viewer.read(app).last_save_directory())
                .is_none(),
            "a quick save does not move the next dialog"
        );
    }

    #[gpui::test]
    async fn a_failed_quick_save_names_the_directory(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let missing = dir.path().join("missing");
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], false);
        let quick = missing.clone();
        cx.update(|_, app| {
            viewer.update(app, |viewer, _| viewer.save_directory = Some(quick));
        });

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body_to_downloads(cx));
        });
        cx.run_until_parked();
        redraw(cx);

        assert!(matches!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Failed { path, .. }) if path == missing.join("plot.png")
        ));
        assert!(cx.debug_bounds("response-save-error").is_some());
    }

    #[gpui::test]
    async fn the_save_dialog_reopens_in_the_last_saved_directory(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let first = tempfile::tempdir().expect("temp directory");
        let second = tempfile::tempdir().expect("temp directory");
        let bytes = [0x89, b'P', b'N', b'G'];
        show_with_headers(&viewer, cx, png_headers(), &bytes, false);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = first.path().join("plot.png");
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, app| viewer.read(app).last_save_directory()),
            Some(first.path().to_path_buf())
        );

        // The next dialog opens where the first save went.
        let seen = Rc::new(std::cell::RefCell::new(None));
        let recorded = seen.clone();
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = second.path().join("plot.png");
        cx.simulate_new_path_selection(move |directory| {
            *recorded.borrow_mut() = Some(directory.to_path_buf());
            Some(chosen)
        });
        cx.run_until_parked();

        assert_eq!(
            seen.borrow().clone(),
            Some(first.path().to_path_buf()),
            "the dialog opens in the directory of the last successful save"
        );
        assert_eq!(
            std::fs::read(second.path().join("plot.png")).expect("the second save is written"),
            bytes
        );
    }

    #[gpui::test]
    async fn a_deleted_save_directory_falls_back_to_an_existing_parent(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let root = tempfile::tempdir().expect("temp directory");
        let gone = root.path().join("gone");
        std::fs::create_dir(&gone).expect("create the directory");
        std::fs::remove_dir(&gone).expect("delete it");
        let bytes = [0x89, b'P', b'N', b'G'];
        show_with_headers(&viewer, cx, png_headers(), &bytes, false);
        cx.update(|_, app| {
            viewer.update(app, |viewer, _| viewer.last_save_dir = Some(gone.clone()));
        });

        let seen = Rc::new(std::cell::RefCell::new(None));
        let recorded = seen.clone();
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        cx.simulate_new_path_selection(move |directory| {
            *recorded.borrow_mut() = Some(directory.to_path_buf());
            None
        });
        cx.run_until_parked();

        assert_eq!(
            seen.borrow().clone(),
            Some(root.path().to_path_buf()),
            "a deleted save directory falls back to its nearest existing parent"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn the_explorer_select_argument_quotes_only_the_path() {
        assert_eq!(
            explorer_select_argument(Path::new(r"C:\Users\me\Downloads\response (1).png")),
            r#"/select,"C:\Users\me\Downloads\response (1).png""#,
            "a space in the file name must not make Explorer drop the switch"
        );
        assert_eq!(
            explorer_select_argument(Path::new(r"C:\Users\me\Downloads\response.png")),
            r#"/select,"C:\Users\me\Downloads\response.png""#,
            "a plain file name is quoted the same way"
        );
    }

    #[gpui::test]
    async fn revealing_a_deleted_file_reports_it_instead_of_opening_a_folder(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        let root = tempfile::tempdir().expect("temp directory");
        let gone = root.path().join("plot.png");
        let bytes = [0x89, b'P', b'N', b'G'];
        show_with_headers(&viewer, cx, png_headers(), &bytes, false);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.reveal_saved_file(&gone, cx));
        });

        assert_eq!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Missing { path: gone })
        );
        redraw(cx);
        assert!(
            cx.debug_bounds("response-save-missing").is_some(),
            "the row tells the user the saved file is gone"
        );
    }

    #[gpui::test]
    async fn the_saved_row_offers_reveal_and_copies_its_path(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let bytes = [0x89, b'P', b'N', b'G'];
        show_with_headers(&viewer, cx, png_headers(), &bytes, false);
        let target = dir.path().join("plot.png");
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        redraw(cx);

        assert!(
            cx.debug_bounds("response-reveal").is_some(),
            "the saved row can reveal the file"
        );
        // Reveal is not clicked: it would launch a file manager.
        assert!(cx.debug_bounds("response-copy-path").is_some());
        click(cx, "response-copy-path");
        assert_eq!(clipboard(cx), target.display().to_string());
        assert_eq!(
            cx.update(|_, app| viewer.read(app).copied()),
            Some(CopyTarget::SavePath)
        );
    }

    #[gpui::test]
    async fn copy_base64_puts_the_exact_bytes_on_the_clipboard(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let bytes = [0x89, b'P', b'N', b'G', 0, 1, 2, 3];
        show_with_headers(&viewer, cx, png_headers(), &bytes, false);
        click(cx, "response-copy-base64");

        let encoded = clipboard(cx);
        assert_eq!(
            BASE64
                .decode(&encoded)
                .expect("the clipboard holds valid base64"),
            bytes,
            "the clipboard decodes back to the retained bytes"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).copied()),
            Some(CopyTarget::Base64)
        );
    }

    #[gpui::test]
    async fn copy_base64_encodes_only_the_retained_prefix(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let retained = [0x89, b'P', b'N', b'G'];
        show_with_headers(&viewer, cx, png_headers(), &retained, true);
        click(cx, "response-copy-base64");

        assert_eq!(
            BASE64
                .decode(clipboard(cx))
                .expect("the clipboard holds valid base64"),
            retained
        );
    }

    #[gpui::test]
    async fn viewing_a_binary_body_as_text_caps_the_fallback(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = vec![b'x'; BINARY_TEXT_FALLBACK_LIMIT + 64];
        show_with_headers(&viewer, cx, png_headers(), &body, false);
        click(cx, "response-view-as-text");

        assert!(cx.debug_bounds("response-binary-text").is_some());
        assert!(cx.debug_bounds("response-binary-text-notice").is_some());
        assert!(cx.debug_bounds("response-show-binary").is_some());
        assert!(
            cx.debug_bounds("response-copy-body").is_none(),
            "the fallback keeps Copy body off"
        );
        assert!(
            cx.debug_bounds("response-find").is_none(),
            "the fallback keeps Find off"
        );
        cx.update(|_, app| {
            let lines = viewer.read(app).binary_display_lines();
            assert_eq!(
                lines.text().len(),
                BINARY_TEXT_FALLBACK_LIMIT,
                "the fallback stops at the cap"
            );
        });
    }

    #[gpui::test]
    async fn viewing_a_binary_body_as_text_replaces_invalid_bytes(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, png_headers(), &[0xff, b'o', b'k'], false);
        click(cx, "response-view-as-text");

        cx.update(|_, app| {
            let lines = viewer.read(app).binary_display_lines();
            let text = lines.text();
            assert!(
                text.starts_with('\u{fffd}'),
                "the invalid byte is replaced: {text:?}"
            );
            assert!(
                text.ends_with("ok"),
                "the readable bytes are kept: {text:?}"
            );
        });
    }

    #[gpui::test]
    async fn returning_from_the_text_fallback_shows_the_binary_information(
        cx: &mut TestAppContext,
    ) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], false);
        click(cx, "response-view-as-text");
        assert!(cx.update(|_, app| viewer.read(app).binary_as_text()));

        click(cx, "response-show-binary");
        assert!(
            !cx.update(|_, app| viewer.read(app).binary_as_text()),
            "Show binary info returns to the information block"
        );
    }

    #[gpui::test]
    async fn a_new_response_resets_the_text_fallback(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, png_headers(), &[0x89, b'P', b'N', b'G'], false);
        click(cx, "response-view-as-text");
        assert!(cx.update(|_, app| viewer.read(app).binary_as_text()));

        show_with_headers(
            &viewer,
            cx,
            png_headers(),
            &[0x89, b'P', b'N', b'G', 1],
            false,
        );
        assert!(
            !cx.update(|_, app| viewer.read(app).binary_as_text()),
            "the fallback belongs to one response"
        );
    }

    #[gpui::test]
    async fn the_text_fallback_keeps_the_save_actions(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let retained = [0x89, b'P', b'N', b'G'];
        show_with_headers(&viewer, cx, png_headers(), &retained, false);
        click(cx, "response-view-as-text");

        assert!(cx.debug_bounds("response-binary-text-actions").is_some());
        assert!(cx.debug_bounds("response-save-body").is_some());
        assert!(cx.debug_bounds("response-save-downloads").is_some());

        // Saving from the fallback writes the retained bytes, not the lossy
        // text the section displays.
        let dir = tempfile::tempdir().expect("temp directory");
        let target = dir.path().join("plot.png");
        click(cx, "response-save-body");
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(
            std::fs::read(&target).expect("the file is written"),
            retained
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Saved {
                path: target,
                partial: false,
            })
        );
        assert!(
            cx.update(|_, app| viewer.read(app).binary_as_text()),
            "saving keeps the fallback open"
        );
        assert!(cx.debug_bounds("response-save-feedback").is_some());
    }

    #[gpui::test]
    async fn a_named_text_response_offers_save_actions(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, text_file_headers(), b"hello", false);

        assert!(
            cx.debug_bounds("response-body").is_some(),
            "the text renders"
        );
        assert!(cx.debug_bounds("response-text-file").is_some());
        assert!(cx.debug_bounds("response-text-file-actions").is_some());
        assert!(cx.debug_bounds("response-save-body").is_some());
        assert!(cx.debug_bounds("response-save-downloads").is_some());
        assert!(
            cx.debug_bounds("response-copy-body").is_some(),
            "a text body keeps Copy body"
        );
    }

    #[gpui::test]
    async fn an_unnamed_text_response_offers_no_save(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![("content-type".into(), "text/plain".into())],
            b"hello",
            false,
        );

        assert!(
            cx.debug_bounds("response-body").is_some(),
            "the text renders"
        );
        assert!(
            cx.debug_bounds("response-text-file").is_none(),
            "without a declared name there is no file to save"
        );
        assert!(cx.debug_bounds("response-save-body").is_none());
    }

    #[gpui::test]
    async fn saving_a_text_file_writes_the_exact_bytes(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let target = dir.path().join("notes.txt");
        let bytes: &[u8] = b"hello, world";
        show_with_headers(&viewer, cx, text_file_headers(), bytes, false);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(std::fs::read(&target).expect("the file is written"), bytes);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Saved {
                path: target,
                partial: false,
            })
        );
        assert!(cx.debug_bounds("response-save-feedback").is_some());
    }

    #[gpui::test]
    async fn a_named_text_response_quick_saves_under_its_name(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let quick = dir.path().to_path_buf();
        cx.update(|_, app| {
            viewer.update(app, |viewer, _| viewer.save_directory = Some(quick));
        });
        show_with_headers(&viewer, cx, text_file_headers(), b"hello", false);

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body_to_downloads(cx));
        });
        cx.run_until_parked();
        redraw(cx);

        let expected: &[u8] = b"hello";
        assert_eq!(
            std::fs::read(dir.path().join("notes.txt")).expect("the file is written"),
            expected
        );
        assert!(cx.debug_bounds("response-save-feedback").is_some());
    }

    #[gpui::test]
    async fn a_truncated_text_file_says_the_saved_copy_is_partial(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, text_file_headers(), b"hello", true);

        assert!(cx.debug_bounds("response-text-file-truncated").is_some());
        let dir = tempfile::tempdir().expect("temp directory");
        let target = dir.path().join("notes.txt");
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();

        assert!(matches!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Saved { partial: true, .. })
        ));
    }

    #[gpui::test]
    async fn an_empty_text_file_can_still_be_saved(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(&viewer, cx, text_file_headers(), b"", false);

        assert!(
            cx.debug_bounds("response-text-file").is_some(),
            "an empty body the server named is still a file"
        );
        let dir = tempfile::tempdir().expect("temp directory");
        let target = dir.path().join("empty.txt");
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.save_body(cx));
        });
        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();

        assert!(
            std::fs::read(&target)
                .expect("the file is written")
                .is_empty(),
            "the saved file is empty"
        );
    }

    /// The JSON-looking answer is the one derivation that scans the preview.
    /// The arrival seeds it, and a repaint must reuse it rather than scan the
    /// body again.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn a_repaint_reuses_the_derived_preview_facts(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"a":1}"#, false);
        let built = cx.update(|_, app| viewer.read(app).derivations_built());
        redraw(cx);
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).derivations_built()),
            built,
            "a repaint reuses the facts instead of rescanning the preview"
        );
        assert_eq!(built, 1, "one response derives the preview facts once");
    }

    /// Setting, streaming, appending, and clearing each present different
    /// content; a repaint of the same content does not.
    #[gpui::test]
    async fn response_changes_advance_the_generation(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let initial = cx.update(|_, app| viewer.read(app).response_generation);
        show(&viewer, cx, b"first", false);
        let after_set = cx.update(|_, app| viewer.read(app).response_generation);
        assert_ne!(
            after_set, initial,
            "setting a response advances the generation"
        );

        redraw(cx);
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).response_generation),
            after_set,
            "a plain repaint does not advance the generation"
        );

        start_streaming(&viewer, cx, 200, Vec::new());
        let after_stream = cx.update(|_, app| viewer.read(app).response_generation);
        assert_ne!(
            after_stream, after_set,
            "replacing the response with a stream advances it"
        );

        append(&viewer, cx, b"chunk");
        let after_append = cx.update(|_, app| viewer.read(app).response_generation);
        assert_ne!(
            after_append, after_stream,
            "appending advances the generation"
        );

        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| {
                viewer.clear_streaming(cx);
            });
        });
        assert_ne!(
            cx.update(|_, app| viewer.read(app).response_generation),
            after_append,
            "clearing the stream advances the generation"
        );
    }

    /// The gutter width is measured once per line count and code font, then
    /// reused by every repaint and every row in the list.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn gutter_geometry_is_measured_once_and_reused(cx: &mut TestAppContext) {
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(700.), px(600.)));
        settle(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        let measures = cx.update(|_, app| viewer.read(app).raw_lines.gutter_measures());
        assert_eq!(measures, 1, "one paint measures the gutter once");
        let painted = cx.update(|window, app| {
            viewer.update(app, |viewer, _| viewer.raw_lines.gutter_width(window))
        });
        let direct = cx.update(|window, app| {
            viewer.update(app, |_viewer, _| {
                super::super::code_lines::gutter_width(window, 3)
            })
        });
        assert_eq!(painted, direct, "the painted gutter matches its geometry");

        redraw(cx);
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).raw_lines.gutter_measures()),
            measures,
            "a repaint reuses the measured gutter"
        );

        // A font change remeasures exactly once for the new face.
        let previous = editor_font_size();
        crate::metrics::set_editor_font_size(if previous == 13 { 16 } else { 13 });
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).raw_lines.gutter_measures()),
            measures + 1,
            "a font change measures the gutter once"
        );
        crate::metrics::set_editor_font_size(previous);
        settle(cx);
    }

    /// The token kinds are cached independently of the palette, so switching
    /// theme repaints with new colors without re-tokenizing or rebuilding rows.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn a_theme_change_repaints_without_retokenizing(cx: &mut TestAppContext) {
        let _guard = crate::test_globals::InterfaceGuard::take();
        let previous_mode = theme::mode();
        let (viewer, cx) = viewer_window(cx);
        show(
            &viewer,
            cx,
            br#"{"name":"posthaste","list":[1,2,3],"ok":true}"#,
            false,
        );
        settle(cx);
        let (views, tokenizations) = cx.update(|_, app| {
            let viewer = viewer.read(app);
            let pretty = &viewer.parsed_body().expect("small JSON is parsed").pretty;
            (pretty.row_views_built(), pretty.row_tokenizations())
        });
        assert!(
            views > 0 && tokenizations > 0,
            "the Pretty rows are painted"
        );

        redraw(cx);
        redraw(cx);
        assert_eq!(
            cx.update(|_, app| {
                let viewer = viewer.read(app);
                let pretty = &viewer.parsed_body().unwrap().pretty;
                (pretty.row_views_built(), pretty.row_tokenizations())
            }),
            (views, tokenizations),
            "a repaint reuses the row views and token kinds"
        );

        let next_mode = match previous_mode {
            theme::Mode::Dark => theme::Mode::Light,
            _ => theme::Mode::Dark,
        };
        let before = theme::json_string();
        theme::set_mode(next_mode);
        assert_ne!(
            before,
            theme::json_string(),
            "the switch changes the syntax palette"
        );
        settle(cx);
        assert_eq!(
            cx.update(|_, app| {
                let viewer = viewer.read(app);
                let pretty = &viewer.parsed_body().unwrap().pretty;
                (pretty.row_views_built(), pretty.row_tokenizations())
            }),
            (views, tokenizations),
            "a theme change recolors at paint without re-tokenizing"
        );
        theme::set_mode(previous_mode);
        settle(cx);
    }

    /// Language changes only the labels painted from `i18n`; the cached data
    /// rows (tree rows and header cells) stay exactly as they were.
    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn a_language_change_repaints_labels_without_rebuilding_cached_data(
        cx: &mut TestAppContext,
    ) {
        let _guard = crate::test_globals::InterfaceGuard::take();
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            vec![("x-one".into(), "1".into())],
            br#"{"outer":{"inner":1}}"#,
            false,
        );
        settle(cx);
        click(cx, "response-view-tree");
        settle(cx);
        let tree = cx
            .update(|_, app| viewer.read(app).tree_rows())
            .expect("tree rows");
        let flattens = cx.update(|_, app| viewer.read(app).tree_flattens.get());
        click(cx, "response-tab-headers");
        settle(cx);
        let headers = cx.update(|_, app| viewer.read(app).header_rows());
        let built = cx.update(|_, app| viewer.read(app).header_rows_built.get());
        let english = i18n::t(Key::TabResponseHeaders).to_owned();

        i18n::set_language(crate::i18n::Lang::Chinese);
        redraw(cx);
        redraw(cx);
        assert_ne!(
            english,
            i18n::t(Key::TabResponseHeaders),
            "the painted labels follow the language"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).tree_flattens.get()),
            flattens,
            "the tree rows are not rebuilt for a language change"
        );
        assert!(Rc::ptr_eq(
            &tree,
            &cx.update(|_, app| viewer.read(app).tree_rows())
                .expect("tree rows")
        ));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).header_rows_built.get()),
            built,
            "the header cells are not rebuilt for a language change"
        );
        assert!(Rc::ptr_eq(
            &headers,
            &cx.update(|_, app| viewer.read(app).header_rows())
        ));
    }

    /// Right-presses a window point and paints the result.
    fn right_press_at(cx: &mut VisualTestContext, position: Point<Pixels>) {
        cx.simulate_mouse_down(position, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
    }

    /// Right-presses an element's center.
    fn right_press(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        right_press_at(cx, bounds.center());
    }

    /// Right-presses text on a row, away from the gutter and the scrollbars.
    /// A row's own center can sit far outside the viewport when its line is
    /// wider than the window, so the press lands just inside the code cell.
    fn right_press_line(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        right_press_at(cx, point(bounds.left() + px(20.), bounds.center().y));
    }

    fn body_menu_open(viewer: &gpui::Entity<ResponseViewer>, cx: &mut VisualTestContext) -> bool {
        cx.update(|_, app| viewer.read(app).body_menu_open())
    }

    fn body_menu_position(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Option<Point<Pixels>> {
        cx.update(|_, app| viewer.read(app).body_menu_position())
    }

    /// The entries the menu would show for the viewer's current state.
    fn current_entries(
        viewer: &gpui::Entity<ResponseViewer>,
        cx: &mut VisualTestContext,
    ) -> Vec<ContextMenuEntry> {
        cx.update(|_, app| {
            let entity = viewer.read(app);
            entity.body_menu_entries(viewer.downgrade())
        })
    }

    fn action_ids(entries: &[ContextMenuEntry]) -> Vec<String> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                ContextMenuEntry::Action(item) if item.enabled => Some(item.id.to_string()),
                _ => None,
            })
            .collect()
    }

    fn action_labels(entries: &[ContextMenuEntry]) -> Vec<String> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                ContextMenuEntry::Action(item) if item.enabled => Some(item.label.to_string()),
                _ => None,
            })
            .collect()
    }

    fn separator_count(entries: &[ContextMenuEntry]) -> usize {
        entries
            .iter()
            .filter(|entry| matches!(entry, ContextMenuEntry::Separator))
            .count()
    }

    /// A right press on completed text opens the menu at the pointer with the
    /// actions a selection-less body offers. The painted panel is the shared
    /// menu, so its size is the size the clamp used.
    #[gpui::test]
    async fn a_right_press_on_text_opens_the_menu_at_the_pointer(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        let code = cx
            .debug_bounds("response-raw-body-code-0")
            .expect("first text row");
        let pointer = point(code.left() + px(20.), code.center().y);
        right_press_at(cx, pointer);

        assert!(body_menu_open(&viewer, cx));
        assert_eq!(
            action_ids(&current_entries(&viewer, cx)),
            [
                "response-menu-copy-body",
                "response-menu-select-all",
                "response-menu-find",
            ]
            .map(String::from),
            "no selection means no Copy Selection row"
        );
        assert!(
            cx.update(|_, app| viewer.read(app).selection.is_none()),
            "opening the menu creates no selection"
        );

        let entries = current_entries(&viewer, cx);
        let expected = context_menu::size(&entries);
        assert_eq!(body_menu_position(&viewer, cx), Some(pointer));
        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        // The anchor snaps its origin to whole pixels; the stored position
        // keeps the pointer's fraction.
        let snapped = point(
            px(f32::from(pointer.x).round()),
            px(f32::from(pointer.y).round()),
        );
        assert_eq!(panel.origin, snapped);
        assert_eq!(panel.size, expected);
    }

    /// The gutter and both scrollbars keep a right press for themselves; only
    /// the text area opens the menu.
    #[gpui::test]
    async fn the_gutter_and_the_scrollbars_keep_their_right_presses(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut body = "a".repeat(6_000);
        body.push('\n');
        body.push_str(&"line\n".repeat(200));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);
        assert!(cx.debug_bounds("response-hscroll").is_some());
        assert!(cx.debug_bounds("response-vscroll").is_some());

        right_press(cx, "response-raw-body-gutter-0");
        assert!(!body_menu_open(&viewer, cx), "the gutter opens no menu");

        let track = cx.debug_bounds("response-hscroll").expect("horizontal bar");
        right_press_at(cx, track.center());
        assert!(
            !body_menu_open(&viewer, cx),
            "the horizontal bar keeps its right press"
        );

        let track = cx.debug_bounds("response-vscroll").expect("vertical bar");
        right_press_at(cx, track.center());
        assert!(
            !body_menu_open(&viewer, cx),
            "the vertical bar keeps its right press"
        );
    }

    #[gpui::test]
    async fn the_pretty_and_raw_views_open_the_menu(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"alpha":1,"beta":2}"#, false);
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );

        right_press_line(cx, "response-pretty-body-code-0");
        assert!(
            body_menu_open(&viewer, cx),
            "the Pretty view opens the menu"
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        assert!(!body_menu_open(&viewer, cx));

        click(cx, "response-view-raw");
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Raw);
        right_press_line(cx, "response-raw-body-code-0");
        assert!(
            body_menu_open(&viewer, cx),
            "the Raw view opens the same menu"
        );
        assert_eq!(
            action_ids(&current_entries(&viewer, cx)),
            [
                "response-menu-copy-body",
                "response-menu-select-all",
                "response-menu-find",
            ]
            .map(String::from)
        );
    }

    #[gpui::test]
    async fn the_frames_view_keeps_the_right_button(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_event_stream(&viewer, cx, b"data: {\"a\":1}\n\n", false);
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Frames
        );

        right_press_line(cx, "response-frames-body-code-0");
        assert!(
            !body_menu_open(&viewer, cx),
            "the Frames view opens no menu"
        );
    }

    #[gpui::test]
    async fn the_tree_and_table_views_keep_the_right_button(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, br#"{"alpha":{"beta":1}}"#, false);
        settle(cx);
        click(cx, "response-view-tree");
        settle(cx);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Tree);
        right_press(cx, "response-tree-row-0");
        assert!(!body_menu_open(&viewer, cx), "the Tree view opens no menu");

        show(&viewer, cx, br#"[{"a":1},{"a":2}]"#, false);
        settle(cx);
        click(cx, "response-view-table");
        settle(cx);
        assert_eq!(cx.update(|_, app| viewer.read(app).mode()), ViewMode::Table);
        right_press(cx, "response-table-row-0");
        assert!(!body_menu_open(&viewer, cx), "the Table view opens no menu");
    }

    /// While a large preview parses, the placeholder is not a code view, so
    /// the right button keeps doing nothing there.
    #[gpui::test]
    async fn a_parse_in_progress_keeps_the_right_button(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let large = format!(r#"{{"pad":"{}"}}"#, "x".repeat(FORMAT_DEFAULT_LIMIT + 1));
        show(&viewer, cx, large.as_bytes(), false);
        cx.update(|_, app| {
            viewer.update(app, |viewer, cx| viewer.set_mode(ViewMode::Tree, cx));
        });
        redraw(cx);
        assert!(cx.update(|_, app| viewer.read(app).is_parsing()));
        let placeholder = cx
            .debug_bounds("response-parsing")
            .expect("the parsing placeholder paints");
        cx.simulate_mouse_down(
            placeholder.center(),
            MouseButton::Right,
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            placeholder.center(),
            MouseButton::Right,
            Modifiers::default(),
        );
        assert!(
            !body_menu_open(&viewer, cx),
            "the parsing placeholder opens no menu"
        );
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn the_binary_as_text_fallback_keeps_the_right_button(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show_with_headers(
            &viewer,
            cx,
            png_headers(),
            &[0x89, b'P', b'N', b'G', 0, 1, 2, 3],
            false,
        );
        settle(cx);
        click(cx, "response-view-as-text");
        settle(cx);
        assert!(cx.update(|_, app| viewer.read(app).binary_as_text()));

        right_press_line(cx, "response-binary-text-body-code-0");
        assert!(
            !body_menu_open(&viewer, cx),
            "the binary-as-text fallback opens no menu"
        );
    }

    #[gpui::test]
    async fn a_streaming_response_keeps_the_right_button(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        start_streaming(&viewer, cx, 200, Vec::new());
        append(&viewer, cx, b"alpha\nbeta");
        settle(cx);
        assert!(cx.update(|_, app| viewer.read(app).streaming.is_some()));

        right_press_line(cx, "response-streaming-body-code-0");
        assert!(
            !body_menu_open(&viewer, cx),
            "a streaming body opens no menu"
        );
    }

    /// The menu lists what it can do: Copy Selection follows the selection,
    /// Save Body… follows the response's save, and unavailable entries are
    /// omitted rather than dimmed.
    #[gpui::test]
    async fn the_menu_lists_only_the_actions_that_can_run(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        let entries = current_entries(&viewer, cx);
        assert_eq!(
            action_ids(&entries),
            [
                "response-menu-copy-body",
                "response-menu-select-all",
                "response-menu-find",
            ]
            .map(String::from)
        );
        assert_eq!(separator_count(&entries), 0);
        assert_eq!(
            action_labels(&entries),
            [
                i18n::t(Key::ResponseCopyBody).to_owned(),
                i18n::t(Key::ActionSelectAll).to_owned(),
                i18n::t(Key::ResponseFindInBody).to_owned(),
            ],
            "the labels come from the catalogue"
        );

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        let entries = current_entries(&viewer, cx);
        assert_eq!(
            action_ids(&entries),
            [
                "response-menu-copy-selection",
                "response-menu-save-variable",
                "response-menu-copy-body",
                "response-menu-select-all",
                "response-menu-find",
            ]
            .map(String::from)
        );
        assert_eq!(
            action_labels(&entries)[0],
            i18n::t(Key::ResponseCopySelection),
            "a selection adds Copy Selection first"
        );
        assert_eq!(
            action_labels(&entries)[1],
            i18n::t(Key::ResponseSaveAsVariable),
            "Save as variable… follows Copy Selection"
        );

        show_with_headers(&viewer, cx, text_file_headers(), b"hello", false);
        settle(cx);
        let entries = current_entries(&viewer, cx);
        assert_eq!(
            action_ids(&entries),
            [
                "response-menu-copy-body",
                "response-menu-select-all",
                "response-menu-find",
                "response-menu-save",
            ]
            .map(String::from)
        );
        assert_eq!(separator_count(&entries), 1);
        assert!(matches!(&entries[3], ContextMenuEntry::Separator));
        assert_eq!(
            action_labels(&entries)[3],
            i18n::t(Key::ResponseSaveBody),
            "a named text response offers Save Body… after a separator"
        );

        show_with_headers(
            &viewer,
            cx,
            vec![("content-type".into(), "text/plain; charset=utf-8".into())],
            b"hello",
            false,
        );
        settle(cx);
        let entries = current_entries(&viewer, cx);
        assert_eq!(
            action_ids(&entries),
            [
                "response-menu-copy-body",
                "response-menu-select-all",
                "response-menu-find",
            ]
            .map(String::from),
            "an unnamed text response offers no save"
        );
        assert_eq!(separator_count(&entries), 0);
    }

    /// Save as variable… in the Raw menu opens the card for the selection at
    /// the menu's anchor: one line of text, the Raw source, and no change to
    /// the selection or the scroll offset.
    #[gpui::test]
    async fn menu_save_variable_opens_the_card_for_a_raw_selection(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut body = String::from("alpha\nbeta\ngamma\n");
        body.push_str(&"line\n".repeat(200));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        let selection = Some(BodySelection {
            target: ScrollTarget::Raw,
            range: 0..10,
        });
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection
        );

        // A real offset, so the check below is not zero against zero.
        let list = cx.debug_bounds("response-raw-body").expect("body");
        wheel(cx, list.center(), -1.);
        let offset = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y);
        assert!(offset < px(0.), "the wheel moved the body");

        right_press_line(cx, "response-raw-body-code-1");
        assert!(body_menu_open(&viewer, cx));
        click(cx, "response-menu-save-variable");

        assert!(!body_menu_open(&viewer, cx), "choosing it closes the menu");
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_source()),
            Some(CaptureSource::Selection {
                view: ViewMode::Raw
            }),
            "the card names the view the selection came from"
        );
        assert_eq!(
            capture_value_text(&viewer, cx),
            "alpha beta",
            "the selected lines become one value with the break collapsed"
        );
        assert!(
            cx.debug_bounds("response-capture-linebreaks").is_some(),
            "the card says the line break became a space"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection,
            "the selection survives the menu action"
        );
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y),
            offset,
            "the scroll offset survives the menu action"
        );
    }

    /// The Pretty menu entry captures the same way and names the Pretty view.
    /// Its selected lines keep their indentation after the break collapses to
    /// one space.
    #[gpui::test]
    async fn menu_save_variable_opens_the_card_for_a_pretty_selection(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = serde_json::json!({
            "alpha": 1,
            "items": (0..200)
                .map(|index| serde_json::json!({ "n": index }))
                .collect::<Vec<_>>(),
        });
        let text = serde_json::to_string(&body).expect("serialized json");
        show(&viewer, cx, text.as_bytes(), false);
        settle(cx);
        assert_eq!(
            cx.update(|_, app| viewer.read(app).mode()),
            ViewMode::Pretty
        );

        drag_rows(
            cx,
            "response-pretty-body-line-0",
            "response-pretty-body-line-1",
        );
        let selection = cx
            .update(|_, app| viewer.read(app).selection.clone())
            .expect("the drag selects text");
        assert_eq!(selection.target, ScrollTarget::Pretty);

        let list = cx.debug_bounds("response-pretty-body").expect("body");
        wheel(cx, list.center(), -1.);
        let offset = cx.update(|_, app| list_offset(&viewer.read(app).pretty_scroll).y);
        assert!(offset < px(0.), "the wheel moved the body");

        right_press_line(cx, "response-pretty-body-code-1");
        assert!(body_menu_open(&viewer, cx));
        click(cx, "response-menu-save-variable");

        assert!(!body_menu_open(&viewer, cx), "choosing it closes the menu");
        assert!(cx.update(|_, app| viewer.read(app).capture_open()));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).capture_source()),
            Some(CaptureSource::Selection {
                view: ViewMode::Pretty
            }),
            "the card names the view the selection came from"
        );
        assert_eq!(
            capture_value_text(&viewer, cx),
            "{   \"alpha\": 1,",
            "the break is one space and the next line's indent stays"
        );
        assert!(
            cx.debug_bounds("response-capture-linebreaks").is_some(),
            "the card says the line break became a space"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(selection),
            "the selection survives the menu action"
        );
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).pretty_scroll).y),
            offset,
            "the scroll offset survives the menu action"
        );
    }

    #[gpui::test]
    async fn menu_copy_selection_matches_the_shortcut(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        cx.simulate_keystrokes("secondary-c");
        let expected = clipboard(cx);
        assert_eq!(expected, "alpha\nbeta");

        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_owned()));
        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        click(cx, "response-menu-copy-selection");

        assert_eq!(
            clipboard(cx),
            expected,
            "the menu copies exactly what the shortcut copies"
        );
        assert!(!body_menu_open(&viewer, cx));
    }

    #[gpui::test]
    async fn menu_copy_body_matches_the_strip(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let body = vec![b'a'; PREVIEW_LIMIT + 1_000];
        show(&viewer, cx, &body, false);
        settle(cx);

        let list = cx.debug_bounds("response-raw-body").expect("body");
        right_press_at(cx, point(list.left() + px(80.), list.top() + px(8.)));
        assert!(body_menu_open(&viewer, cx));
        click(cx, "response-menu-copy-body");
        let from_menu = clipboard(cx);
        assert_eq!(from_menu.len(), body.len());
        assert!(from_menu.bytes().all(|byte| byte == b'a'));

        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_owned()));
        click(cx, "response-copy-body");
        assert_eq!(
            clipboard(cx),
            from_menu,
            "the menu matches the strip's Copy body"
        );
    }

    #[gpui::test]
    async fn menu_select_all_matches_the_shortcut(cx: &mut TestAppContext) {
        cx.update(|app| app.bind_keys(key_bindings()));
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta", false);
        settle(cx);

        press_body(&viewer, cx, ScrollTarget::Raw, 0, 1);
        redraw(cx);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("secondary-c");
        let expected = clipboard(cx);
        assert_eq!(expected, "alpha\nbeta");

        show(&viewer, cx, b"alpha\nbeta", false);
        settle(cx);
        right_press_line(cx, "response-raw-body-code-0");
        click(cx, "response-menu-select-all");

        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..10,
            })
        );
        assert!(
            cx.update(|window, app| viewer.read(app).body_focus.is_focused(window)),
            "Select All from the menu focuses the body"
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard(cx), expected);
    }

    #[gpui::test]
    async fn menu_find_opens_and_focuses_the_field(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        click(cx, "response-menu-find");

        assert!(
            !body_menu_open(&viewer, cx),
            "choosing Find closes the menu"
        );
        assert!(cx.update(|_, app| viewer.read(app).find_open));
        assert!(cx.debug_bounds("response-find-bar").is_some());
        assert!(
            cx.update(|window, app| viewer
                .read(app)
                .body_search
                .read(app)
                .focus_handle()
                .is_focused(window)),
            "the field takes the keyboard"
        );
    }

    #[gpui::test]
    async fn menu_save_body_opens_the_save_dialog(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let dir = tempfile::tempdir().expect("temp directory");
        let target = dir.path().join("notes.txt");
        show_with_headers(&viewer, cx, text_file_headers(), b"notes body", false);
        settle(cx);

        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        assert!(cx.debug_bounds("response-menu-save").is_some());
        click(cx, "response-menu-save");
        assert!(!body_menu_open(&viewer, cx));

        let chosen = target.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(
            std::fs::read(&target).expect("the file is written"),
            b"notes body"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).save_feedback()),
            Some(SaveFeedback::Saved {
                path: target.clone(),
                partial: false,
            })
        );
    }

    /// A right press changes nothing but the menu: the selection, its anchor,
    /// the scroll offset, and the active view survive both an inside and an
    /// outside press.
    #[gpui::test]
    async fn a_right_press_preserves_the_selection_anchor_scroll_and_view(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        let mut body = String::from("alpha\nbeta\ngamma\n");
        body.push_str(&"line\n".repeat(200));
        show(&viewer, cx, body.as_bytes(), false);
        settle(cx);

        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        let selection = Some(BodySelection {
            target: ScrollTarget::Raw,
            range: 0..10,
        });
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection
        );

        // A real offset, so the check below is not zero against zero.
        let list = cx.debug_bounds("response-raw-body").expect("body");
        wheel(cx, list.center(), -1.);
        let offset = cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y);
        assert!(offset < px(0.), "the wheel moved the body");

        right_press_line(cx, "response-raw-body-code-1");
        assert!(body_menu_open(&viewer, cx));
        cx.update(|_, app| {
            let viewer = viewer.read(app);
            assert_eq!(viewer.selection.clone(), selection, "inside the selection");
            assert_eq!(viewer.selection_anchor, Some((ScrollTarget::Raw, 0)));
            assert!(viewer.selection_drag.is_none());
            assert_eq!(viewer.mode(), ViewMode::Raw);
            assert_eq!(viewer.section(), ResponseSection::Body);
        });
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y),
            offset,
            "opening the menu does not scroll the body"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        right_press_line(cx, "response-raw-body-code-2");
        assert!(body_menu_open(&viewer, cx));
        cx.update(|_, app| {
            let viewer = viewer.read(app);
            assert_eq!(viewer.selection.clone(), selection, "outside the selection");
            assert_eq!(viewer.selection_anchor, Some((ScrollTarget::Raw, 0)));
            assert!(viewer.selection_drag.is_none());
        });
        assert_eq!(
            cx.update(|_, app| list_offset(&viewer.read(app).raw_scroll).y),
            offset
        );
    }

    #[gpui::test]
    async fn escape_closes_the_menu_and_returns_focus_to_the_body(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);
        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");

        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        assert!(
            cx.update(|window, app| viewer.read(app).body_menu_focus.is_focused(window)),
            "the menu takes the keyboard while it is open"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);

        assert!(!body_menu_open(&viewer, cx));
        assert!(
            cx.update(|window, app| viewer.read(app).body_focus.is_focused(window)),
            "Escape hands the keyboard back to the body"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            Some(BodySelection {
                target: ScrollTarget::Raw,
                range: 0..10,
            }),
            "Escape leaves the selection alone"
        );
    }

    #[gpui::test]
    async fn outside_clicks_close_the_menu_without_acting(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);
        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        let selection = Some(BodySelection {
            target: ScrollTarget::Raw,
            range: 0..10,
        });

        // The strip's flexible filler between the tabs and Copy body is inert.
        let cookies = cx
            .debug_bounds("response-tab-cookies")
            .expect("the cookies tab");
        let copy = cx
            .debug_bounds("response-copy-body")
            .expect("the copy control");
        let outside = point((cookies.right() + copy.left()) / 2., cookies.center().y);

        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_owned()));
        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        cx.simulate_click(outside, Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        assert!(
            !body_menu_open(&viewer, cx),
            "a left click outside closes the menu"
        );
        assert_eq!(clipboard(cx), "sentinel", "no action ran");
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection
        );

        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        right_press_at(cx, outside);
        assert!(
            !body_menu_open(&viewer, cx),
            "a right click outside closes the menu"
        );
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection
        );
    }

    #[gpui::test]
    async fn a_right_click_on_the_panel_leaves_it_open(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);
        drag_rows(cx, "response-raw-body-line-0", "response-raw-body-line-1");
        let selection = Some(BodySelection {
            target: ScrollTarget::Raw,
            range: 0..10,
        });

        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_owned()));
        right_press_line(cx, "response-raw-body-code-0");
        let position = body_menu_position(&viewer, cx).expect("the menu is open");
        right_press(cx, "context-menu-panel");

        assert!(
            body_menu_open(&viewer, cx),
            "a right press inside the panel is consumed"
        );
        assert_eq!(body_menu_position(&viewer, cx), Some(position));
        assert_eq!(
            cx.update(|_, app| viewer.read(app).selection.clone()),
            selection
        );
        assert_eq!(clipboard(cx), "sentinel", "a right press runs no action");
    }

    #[gpui::test]
    async fn a_second_right_click_moves_the_menu(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        right_press_line(cx, "response-raw-body-code-0");
        let first = body_menu_position(&viewer, cx).expect("the menu is open");

        // Far right on the first row, clear of the open panel.
        let list = cx.debug_bounds("response-raw-body").expect("body");
        let pointer = point(list.right() - px(24.), list.top() + px(10.));
        right_press_at(cx, pointer);

        assert!(body_menu_open(&viewer, cx), "the menu stays open");
        let entries = current_entries(&viewer, cx);
        let menu = context_menu::size(&entries);
        let viewport = cx.update(|window, _| window.viewport_size());
        let expected = context_menu::clamped_position(pointer, menu, viewport);
        assert_ne!(expected, first, "the menu moved");
        assert_eq!(body_menu_position(&viewer, cx), Some(expected));
        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert_eq!(panel.origin, expected);
    }

    #[gpui::test]
    async fn a_new_response_closes_the_menu(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        show(&viewer, cx, b"alpha\nbeta", false);
        settle(cx);

        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        show(&viewer, cx, b"fresh", false);
        assert!(
            !body_menu_open(&viewer, cx),
            "a new response closes the menu"
        );

        right_press_line(cx, "response-raw-body-code-0");
        assert!(body_menu_open(&viewer, cx));
        start_streaming(&viewer, cx, 200, Vec::new());
        assert!(
            !body_menu_open(&viewer, cx),
            "a stream replacing the body closes the menu"
        );
    }

    #[gpui::test]
    async fn a_body_menu_near_the_window_edge_stays_inside_the_viewport(cx: &mut TestAppContext) {
        let (viewer, cx) = viewer_window(cx);
        cx.simulate_resize(Size::new(px(400.), px(600.)));
        cx.run_until_parked();
        redraw(cx);
        show(&viewer, cx, b"alpha\nbeta\ngamma", false);
        settle(cx);

        let list = cx.debug_bounds("response-raw-body").expect("body");
        let pointer = point(list.right() - px(4.), list.bottom() - px(4.));
        let entries = current_entries(&viewer, cx);
        let menu = context_menu::size(&entries);
        let viewport = cx.update(|window, _| window.viewport_size());
        assert!(
            pointer.x + menu.width > viewport.width,
            "the press must overflow the right edge to exercise the clamp"
        );
        assert!(
            pointer.y + menu.height > viewport.height,
            "the press must overflow the bottom edge to exercise the clamp"
        );

        right_press_at(cx, pointer);

        assert!(body_menu_open(&viewer, cx));
        let expected = context_menu::clamped_position(pointer, menu, viewport);
        assert_ne!(expected, pointer, "the clamp moved the menu");
        assert_eq!(body_menu_position(&viewer, cx), Some(expected));
        let panel = cx
            .debug_bounds("context-menu-panel")
            .expect("the menu paints");
        assert_eq!(panel.origin, expected);
        assert_eq!(panel.size, menu);
        assert!(panel.left() >= px(0.));
        assert!(panel.top() >= px(0.));
        assert!(panel.right() <= viewport.width);
        assert!(panel.bottom() <= viewport.height);
    }
}
