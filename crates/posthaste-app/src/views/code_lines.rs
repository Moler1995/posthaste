//! Display rows for the read-only code views.
//!
//! gpui paints every glyph of a text element, so a body view cannot hand a
//! 512 KiB payload to one element: scrolling would repaint the whole text on
//! every frame. [`CodeLines`] splits the text into rows of at most
//! [`MAX_DISPLAY_COLUMNS`] display cells, and [`code_view`] presents those rows
//! through a `uniform_list`, which measures one row, lays out only the rows
//! near the viewport, and paints only what it laid out.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::{
    AnyElement, App, Bounds, DispatchPhase, FocusHandle, Font, Hsla, InteractiveElement,
    IntoElement, ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Rgba, ShapedLine, SharedString, Styled, StyledText,
    TextRun, UniformListScrollHandle, Window, canvas, div, px, uniform_list,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::metrics::{TypeRole, TypeStyle as _, resolve_type_role, role_font, space, type_role};
use crate::theme;
use crate::views::json_syntax::{self, ScanState, TokenKind};
use crate::views::text_width::{cluster_cells, display_width};

/// Longest display row handed to the text shaper, in display cells. A minified
/// body can be a single line of hundreds of kilobytes, so rows are bounded even
/// when the source has no line breaks.
const MAX_DISPLAY_COLUMNS: usize = 512;

/// Most JSON tokens a row may be painted with. A minified row of numbers can
/// lex into hundreds of tiny runs; past this ceiling the row is drawn as one
/// plain run, mirroring the request editor's dense-line guard.
const MAX_ROW_TOKENS: usize = 256;

/// A whitespace inside the row being split, where the row can end instead of
/// at the character budget. The width and JSON state are captured when the
/// whitespace is consumed, so a later break does not rescan the row.
struct WordBreak {
    /// Byte index just past the whitespace: the row ends here.
    index: usize,
    /// JSON lexical state at `index`.
    state: ScanState,
    /// Display cells from the row start to `index`.
    columns: usize,
}

/// A text split into display rows. Row ranges index [`CodeLines::text`], so the
/// rows share one allocation and splitting never copies the body.
#[derive(Clone)]
pub(crate) struct CodeLines {
    text: Arc<String>,
    /// Characters allowed on one display row before it is split, in display
    /// cells rather than characters, so a wide cluster counts two. A view that
    /// wraps long lines sets a smaller budget than the response body, whose
    /// rows may be as wide as the text needs.
    max_columns: usize,
    rows: Vec<Range<usize>>,
    /// Physical line number for each display row: `Some(n)` on the first row
    /// of a line, `None` on the rows that continue it.
    lines: Vec<Option<usize>>,
    /// JSON lexical state at the start of each display row. A row split out of
    /// a long string continues that string, so the Pretty painter needs this
    /// to color it correctly.
    states: Vec<ScanState>,
    /// Estimated display columns of each row, so the widest row can be found
    /// again after an append without rescanning the text.
    columns: Vec<usize>,
    /// Number of physical lines, including a trailing empty line after a final
    /// newline.
    line_count: usize,
    /// Row the list measures for its content width. Display width is only
    /// estimated; the measured row supplies the real width.
    widest: usize,
    /// Byte ranges of the physical (unwrapped) lines. Search scans these so a
    /// query's count does not depend on how the text is wrapped.
    physical_lines: Arc<Vec<Range<usize>>>,
    /// Lazily built presentation data shared by every row paint.
    cache: RefCell<RowCache>,
    #[cfg(debug_assertions)]
    row_views_built: Cell<usize>,
    #[cfg(debug_assertions)]
    row_tokenizations: Cell<usize>,
    #[cfg(debug_assertions)]
    gutter_measures: Cell<usize>,
}

/// Per-row paint data, built once and reused across repaints. Shared strings
/// and selectors are handed out by cheap handle clones; selectors are keyed by
/// the list id, so switching a row list to another id starts a fresh cache.
#[derive(Clone, Default)]
struct RowCache {
    id: &'static str,
    rows: Vec<Option<Arc<RowView>>>,
    gutter: Option<GutterCache>,
}

#[derive(Clone)]
struct GutterCache {
    line_count: usize,
    font: Font,
    size: f32,
    width: Pixels,
}

struct RowView {
    selector: String,
    gutter_selector: String,
    code_selector: String,
    number: SharedString,
    text: SharedString,
    /// Token kinds of the row. A mutex, not a `RefCell`, because the rows live
    /// behind `Arc` and a background-built [`CodeLines`] must be `Send`; the
    /// lock is uncontended because only the UI thread paints.
    tokens: Mutex<TokenCache>,
}

/// Token kinds of one row, shared by the cache and the paint.
type RowTokens = Arc<Vec<(Range<usize>, TokenKind)>>;

/// Token kinds of a row. The kinds are computed once per row and row shape;
/// theme colors are applied at paint time, so a theme change never retokenizes.
#[derive(Clone, Default)]
struct TokenCache {
    computed: bool,
    tokens: Option<RowTokens>,
}

impl CodeLines {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self::new_wrapped(text, MAX_DISPLAY_COLUMNS)
    }

    /// [`Self::new`] with a caller-chosen row budget, in display cells. A view
    /// that soft-wraps passes the number of columns its box can show; the
    /// split is presentation only, so copying still yields the original text.
    pub(crate) fn new_wrapped(text: impl Into<String>, max_columns: usize) -> Self {
        Self::from_shared_wrapped(Arc::new(text.into()), max_columns)
    }

    /// Builds the rows from text that callers already share. Background wrap
    /// jobs pass the body without copying it.
    pub(crate) fn from_shared_wrapped(text: Arc<String>, max_columns: usize) -> Self {
        let physical_lines = Arc::new(physical_line_ranges(&text));
        let mut lines = Self {
            text,
            max_columns: max_columns.max(1),
            rows: Vec::new(),
            lines: Vec::new(),
            states: Vec::new(),
            columns: Vec::new(),
            line_count: 1,
            widest: 0,
            physical_lines,
            cache: RefCell::new(RowCache::default()),
            #[cfg(debug_assertions)]
            row_views_built: Cell::new(0),
            #[cfg(debug_assertions)]
            row_tokenizations: Cell::new(0),
            #[cfg(debug_assertions)]
            gutter_measures: Cell::new(0),
        };
        lines.split_from(0, 1, true, ScanState::Outside);
        lines
    }

    /// Appends decoded text to the end of the body.
    ///
    /// Streaming bodies arrive in pieces; re-splitting the whole text on every
    /// piece makes a long stream cost more the longer it runs. Only the open
    /// last row is re-split here, so the work follows the new bytes.
    pub(crate) fn append(&mut self, more: &str) {
        if more.is_empty() {
            return;
        }
        let physical_start = self
            .physical_lines
            .last()
            .map(|range| range.start)
            .unwrap_or(0);
        Arc::make_mut(&mut self.text).push_str(more);
        let physical = Arc::make_mut(&mut self.physical_lines);
        physical.pop();
        physical_line_ranges_from(&self.text, physical_start, physical);
        // The last row is the open end of the text: more characters extend it,
        // and a line break closes it. Re-split from its start, keeping the
        // physical line it belongs to and whether it opens that line.
        let last = self.rows.len() - 1;
        let start = self.rows[last].start;
        let state = self.states[last];
        let (line_number, first) = match self.lines[last] {
            Some(number) => (number, true),
            None => (
                self.lines[..last]
                    .iter()
                    .rev()
                    .find_map(|line| *line)
                    .unwrap_or(1),
                false,
            ),
        };
        self.rows.truncate(last);
        self.lines.truncate(last);
        self.states.truncate(last);
        self.columns.truncate(last);
        self.cache.get_mut().rows.truncate(last);
        if self.widest >= self.rows.len() {
            self.recompute_widest();
        }
        self.split_from(start, line_number, first, state);
    }

    /// Finds the first row with the estimated widest columns. Only needed when
    /// the row that was widest is the one re-split by [`Self::append`].
    fn recompute_widest(&mut self) {
        let mut widest = 0;
        let mut widest_columns = 0;
        for (index, columns) in self.columns.iter().enumerate() {
            if index == 0 || *columns > widest_columns {
                widest = index;
                widest_columns = *columns;
            }
        }
        self.widest = widest;
    }

    /// Splits `text[start..]` into display rows and appends them. `line_number`
    /// is the physical line holding `start`; `first` says whether `start` opens
    /// that line rather than continuing it. `state` is the JSON lexical state
    /// at `start`, which a row split out of a long string continues.
    ///
    /// A row ends at the last whitespace inside its budget when there is one,
    /// so a token such as `application/json` moves to the next row whole
    /// instead of being cut mid-word. A token longer than the budget has no
    /// break inside it and is split at the budget, exactly as before.
    fn split_from(
        &mut self,
        start: usize,
        mut line_number: usize,
        mut first: bool,
        mut state: ScanState,
    ) {
        // Grapheme clusters are the units of width and of line splitting. A
        // newline cannot join another character except as a CRLF pair, so a
        // cluster that contains one still ends the row at that byte.
        let mut pending = Vec::new();
        let mut row_start = start;
        let mut row_state = state;
        let mut row_columns = 0;
        // The last place this row could end on a word boundary. Reset with the
        // row so a break never points before `row_start`.
        let mut word_break: Option<WordBreak> = None;
        // Whether a non-whitespace cluster has been consumed in this row.
        // Whitespace after nothing is not a break: it would leave a blank row.
        let mut row_has_word = false;
        for (offset, cluster) in self.text[start..].grapheme_indices(true) {
            let index = start + offset;
            if let Some(newline) = cluster.find('\n') {
                pending.push((
                    row_start..index + newline,
                    first.then_some(line_number),
                    row_state,
                    row_columns,
                ));
                // Each physical line is tokenized on its own, so a newline
                // closes any string a malformed line left open.
                state = ScanState::Outside;
                row_state = state;
                line_number += 1;
                first = true;
                row_start = index + cluster.len();
                row_columns = 0;
                word_break = None;
                row_has_word = false;
                continue;
            }
            // A cluster that would not fit opens the next row instead, unless
            // this row is still empty: a cluster wider than the whole budget
            // (a tab, a Han character in a one-cell budget) must still make
            // progress, so it is allowed to overflow a row of its own.
            let width = cluster_cells(cluster);
            if index > row_start && row_columns + width > self.max_columns {
                if let Some(word) = word_break.take() {
                    // End the row at the whitespace and let the characters
                    // after it open the next row.
                    pending.push((
                        row_start..word.index,
                        first.then_some(line_number),
                        row_state,
                        word.columns,
                    ));
                    first = false;
                    row_start = word.index;
                    row_state = word.state;
                    row_columns -= word.columns;
                    row_has_word = self.text[word.index..index]
                        .chars()
                        .any(|ch| !ch.is_whitespace());
                } else {
                    pending.push((
                        row_start..index,
                        first.then_some(line_number),
                        row_state,
                        row_columns,
                    ));
                    first = false;
                    row_start = index;
                    row_state = state;
                    row_columns = 0;
                    row_has_word = false;
                }
            }
            row_columns += width;
            for ch in cluster.chars() {
                state = state.advance(ch);
            }
            if cluster.chars().all(char::is_whitespace) {
                if row_has_word {
                    word_break = Some(WordBreak {
                        index: index + cluster.len(),
                        state,
                        columns: row_columns,
                    });
                }
            } else {
                row_has_word = true;
            }
        }
        // An empty physical line still contributes one row. A chunked line
        // never ends exactly on its boundary, because a chunk is only closed
        // when the following character starts the next one.
        pending.push((
            row_start..self.text.len(),
            first.then_some(line_number),
            row_state,
            row_columns,
        ));

        let mut widest_columns = self.columns.get(self.widest).copied().unwrap_or(0);
        for (range, row_line, state, columns) in pending {
            let index = self.rows.len();
            if index == 0 || columns > widest_columns {
                self.widest = index;
                widest_columns = columns;
            }
            self.rows.push(range);
            self.lines.push(row_line);
            self.states.push(state);
            self.columns.push(columns);
        }
        self.line_count = line_number;
    }

    /// Physical line number for the display row at `index`, or `None` when the
    /// row continues the line above it.
    pub(crate) fn row_line(&self, index: usize) -> Option<usize> {
        self.lines[index]
    }

    /// Number of physical lines in the text. Test-only; the gutter reads the
    /// field directly.
    #[cfg(test)]
    pub(crate) fn line_count(&self) -> usize {
        self.line_count
    }

    /// Number of display rows the list paints; a long line spans several.
    pub(crate) fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Byte range of the display row at `index` within the view's text. Rows
    /// are contiguous and cover the text between them, so a selection is one
    /// range of [`Self::text`] and copying never joins display rows.
    pub(crate) fn row_range(&self, index: usize) -> Range<usize> {
        self.rows[index].clone()
    }

    /// JSON lexical state at the start of the display row at `index`, so a row
    /// that continues a string can be colored as that string. Test-only; the
    /// token cache reads the state directly.
    #[cfg(test)]
    pub(crate) fn row_state(&self, index: usize) -> ScanState {
        self.states[index]
    }

    /// The text the rows were split from.
    pub(crate) fn text(&self) -> &str {
        self.text.as_str()
    }

    /// A handle to the text, so a background search or wrap job scans the body
    /// without copying it.
    pub(crate) fn shared_text(&self) -> Arc<String> {
        self.text.clone()
    }

    /// Byte ranges of the physical lines, shared with background search jobs.
    pub(crate) fn physical_line_ranges(&self) -> Arc<Vec<Range<usize>>> {
        self.physical_lines.clone()
    }

    /// The display row holding `offset`, used to scroll a source-offset match
    /// into view after wrapping or a mode switch.
    pub(crate) fn row_for_offset(&self, offset: usize) -> Option<usize> {
        if self.rows.is_empty() {
            return None;
        }
        let index = self.rows.partition_point(|range| range.end <= offset);
        Some(index.min(self.rows.len() - 1))
    }

    /// Width of the line-number gutter, cached until the line count or code
    /// font changes. The digits are measured with the same display-width rule
    /// as the rows, so the gutter and the text share one grid.
    pub(crate) fn gutter_width(&self, window: &mut Window) -> Pixels {
        let font = role_font(type_role::CODE);
        let size = resolve_type_role(type_role::CODE).size();
        let size = f32::from(size);
        if let Some(cache) = self.cache.borrow().gutter.as_ref()
            && cache.line_count == self.line_count
            && cache.font == font
            && cache.size == size
        {
            return cache.width;
        }
        #[cfg(debug_assertions)]
        self.gutter_measures.set(self.gutter_measures.get() + 1);
        let width = gutter_width(window, self.line_count);
        self.cache.borrow_mut().gutter = Some(GutterCache {
            line_count: self.line_count,
            font,
            size,
            width,
        });
        width
    }

    /// Presentation data for one row. Selectors, the line-number text, and the
    /// row text are built once and handed out as cheap handles.
    fn row_view(&self, index: usize, id: &'static str) -> Arc<RowView> {
        let mut cache = self.cache.borrow_mut();
        if cache.id != id {
            cache.id = id;
            cache.rows.clear();
        }
        if cache.rows.len() < self.rows.len() {
            cache.rows.resize(self.rows.len(), None);
        }
        if let Some(view) = &cache.rows[index] {
            return view.clone();
        }
        #[cfg(debug_assertions)]
        self.row_views_built.set(self.row_views_built.get() + 1);
        let text = SharedString::from(self.text[self.rows[index].clone()].to_owned());
        let view = Arc::new(RowView {
            selector: format!("{id}-line-{index}"),
            gutter_selector: format!("{id}-gutter-{index}"),
            code_selector: format!("{id}-code-{index}"),
            number: SharedString::from(
                self.row_line(index)
                    .map(|line| line.to_string())
                    .unwrap_or_default(),
            ),
            text,
            tokens: Mutex::new(TokenCache::default()),
        });
        cache.rows[index] = Some(view.clone());
        view
    }

    /// Token kinds for a row, computed once per row shape and syntax flag. A
    /// dense row past [`MAX_ROW_TOKENS`] reports no tokens and paints plain.
    fn row_tokens(&self, index: usize, view: &RowView, syntax: bool) -> Option<RowTokens> {
        if !syntax {
            // A Raw paint needs no kinds; answering without touching the cache
            // keeps the tokenization for when the row returns to Pretty.
            return None;
        }
        let mut cache = view
            .tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.computed {
            return cache.tokens.clone();
        }
        let text = &self.text[self.rows[index].clone()];
        let tokens = json_syntax::tokenize_from(text, self.states[index]);
        let tokens = if !tokens.is_empty() && tokens.len() <= MAX_ROW_TOKENS {
            #[cfg(debug_assertions)]
            self.row_tokenizations.set(self.row_tokenizations.get() + 1);
            Some(Arc::new(tokens))
        } else {
            None
        };
        cache.computed = true;
        cache.tokens = tokens.clone();
        tokens
    }

    /// Base color segments of a row before search washes. The token kinds are
    /// cached; only the mapping from kinds to theme colors happens here.
    fn row_segments(
        &self,
        index: usize,
        view: &RowView,
        syntax: bool,
        tones: RowTones,
    ) -> Vec<(Range<usize>, Rgba)> {
        let tokens = self.row_tokens(index, view, syntax);
        base_segments(&view.text, tokens.as_deref().map(Vec::as_slice), tones)
    }

    #[cfg(test)]
    pub(crate) fn row_views_built(&self) -> usize {
        self.row_views_built.get()
    }

    #[cfg(test)]
    pub(crate) fn row_tokenizations(&self) -> usize {
        self.row_tokenizations.get()
    }

    #[cfg(test)]
    pub(crate) fn gutter_measures(&self) -> usize {
        self.gutter_measures.get()
    }
}

/// Byte ranges of every physical line, including the empty line after a final
/// newline.
fn physical_line_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    physical_line_ranges_from(text, 0, &mut ranges);
    ranges
}

/// Appends the physical line ranges that start at or after `start`. `ranges`
/// must end at the line containing `start`, which is popped and rescanned.
fn physical_line_ranges_from(text: &str, start: usize, ranges: &mut Vec<Range<usize>>) {
    let mut line_start = start;
    for (offset, ch) in text[start..].char_indices() {
        if ch == '\n' {
            let end = start + offset;
            ranges.push(line_start..end);
            line_start = end + 1;
        }
    }
    ranges.push(line_start..text.len());
}

/// One occurrence of the search query in the body. The offset is relative to
/// the unwrapped text, so it survives a change of wrap and can be mapped to
/// whichever display rows show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MatchInstance {
    /// Byte offset of the occurrence in the source text.
    pub offset: usize,
    /// Byte length of the occurrence.
    pub len: usize,
}

/// Matching occurrences for a search, plus whether the cap hid some.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MatchInstances {
    pub matches: Vec<MatchInstance>,
    pub truncated: bool,
}

/// Every non-overlapping instance of `query` in the source text, matched
/// without regard to ASCII case and reported in byte order. Scans the
/// unwrapped physical lines, so a match broken by a wrap break still counts
/// once, and Pretty/Raw/Wrap report the same count for the same body. Stops
/// after `limit` instances; the flag reports that more exist.
pub(crate) fn scan_matches(
    text: &str,
    physical_lines: &[Range<usize>],
    query: &str,
    limit: usize,
) -> MatchInstances {
    let mut matches = MatchInstances::default();
    if query.is_empty() {
        return matches;
    }
    for range in physical_lines {
        let line = &text[range.clone()];
        let mut cursor = 0;
        while let Some(found) = find_ascii_ci(&line[cursor..], query) {
            if matches.matches.len() == limit {
                matches.truncated = true;
                return matches;
            }
            let start = cursor + found;
            matches.matches.push(MatchInstance {
                offset: range.start + start,
                len: query.len(),
            });
            cursor = start + query.len();
        }
    }
    matches
}

/// Byte index of `needle` in `haystack`, folding ASCII letters only. Other
/// characters compare exactly, so no lowercased copy of the text is needed.
pub(crate) fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|candidate| candidate.eq_ignore_ascii_case(needle))
}

/// Search state one code view uses to highlight its visible rows.
#[derive(Clone)]
pub(crate) struct CodeSearch {
    /// Body-offset matches for the active source and query.
    pub matches: Arc<Vec<MatchInstance>>,
    /// Index of the occurrence treated as current, so its wash differs from
    /// the other occurrences.
    pub current: Option<usize>,
    pub accent: Rgba,
}

impl CodeSearch {
    /// The parts of matches that fall inside one display row, in row-local
    /// bytes. A match split by a wrap break contributes a piece to each row it
    /// covers; `self.current` marks both pieces as current.
    fn matches_in_row(&self, row: Range<usize>) -> Vec<(Range<usize>, bool)> {
        let mut found = Vec::new();
        let first = self
            .matches
            .partition_point(|instance| instance.offset + instance.len <= row.start);
        for (index, instance) in self.matches.iter().enumerate().skip(first) {
            if instance.offset >= row.end {
                break;
            }
            let start = instance.offset.max(row.start);
            let end = (instance.offset + instance.len).min(row.end);
            if start < end {
                found.push((
                    start - row.start..end - row.start,
                    Some(index) == self.current,
                ));
            }
        }
        found
    }
}

/// Leading labels for a view whose rows form clickable blocks, keyed by display
/// row. Such a view draws each row's label in the label tone and the rest of
/// the row in the payload tone, and treats every row as one click target.
#[derive(Clone)]
pub(crate) struct RowLabels {
    /// Byte length of the label that starts each display row; 0 on rows that
    /// start with their payload.
    labels: Rc<Vec<usize>>,
}

impl RowLabels {
    /// Reuses a label list the caller already keeps, so a repeated row-label
    /// lookup does not clone the whole vector.
    pub(crate) fn from_shared(labels: Rc<Vec<usize>>) -> Self {
        Self { labels }
    }

    /// Byte length of the label at the start of one display row.
    pub(crate) fn get(&self, row: usize) -> usize {
        self.labels.get(row).copied().unwrap_or(0)
    }

    /// The shared list, so a test can verify a repaint reuses the allocation.
    #[cfg(test)]
    pub(crate) fn shared(&self) -> Rc<Vec<usize>> {
        self.labels.clone()
    }
}

/// Selection and pointer plumbing a read-only code view gets from its host.
/// The host owns the selected range; the view only maps pointers to bytes,
/// paints the wash, and forwards drags that leave the list.
#[derive(Clone)]
pub(crate) struct CodeInteraction {
    /// Focused by a press, so the host's copy shortcut reaches the body.
    pub focus: FocusHandle,
    /// Byte range selected in this view, and the wash drawn behind it.
    pub selection: SelectionPaint,
    /// The byte where a click left its anchor while nothing is selected, and
    /// the color of the caret drawn there. A press without a drag paints no
    /// wash, so without the caret the user cannot see where a later Shift-click
    /// will extend from.
    pub caret: Option<(usize, Rgba)>,
    /// A press inside the list, with the byte offset under the pointer, the
    /// click count, and whether Shift was held, so the host can select at the
    /// gesture's granularity or extend the existing selection.
    pub on_press: CodePress,
    /// Moves that arrive while the left button is down, including moves the
    /// pointer makes after leaving the list.
    pub on_move: CodeDragMove,
    /// The left button's release, which ends the drag.
    pub on_up: CodeDragEnd,
    /// The right button's press on the text surface, with the full event so
    /// the host can anchor a menu at the pointer. `None` when the host offers
    /// no context menu there.
    pub on_right_press: Option<CodeRightPress>,
}

pub(crate) type CodePress = Rc<dyn Fn(usize, usize, bool, &mut Window, &mut App)>;
pub(crate) type CodeDragMove = Rc<dyn Fn(&MouseMoveEvent, &mut Window, &mut App)>;
pub(crate) type CodeDragEnd = Rc<dyn Fn(&MouseUpEvent, &mut App)>;
pub(crate) type CodeRightPress = Rc<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;

/// The byte range a code view paints a wash behind, with its color. `None`
/// when the host has nothing selected there.
pub(crate) type SelectionPaint = Option<(Range<usize>, Rgba)>;

/// The wrapper identity a code view paints for its host.
///
/// The response body shares one wrapper id and selector across its views; the
/// script preview is a second surface, so its wrapper must be addressable on
/// its own instead of answering to `response-body`.
#[derive(Clone, Copy)]
pub(crate) struct CodeChrome {
    /// Element id of the scrollable wrapper.
    pub id: &'static str,
    /// Debug selector of the scrollable wrapper.
    pub selector: &'static str,
    /// Key context the wrapper establishes for its selection shortcuts.
    pub key_context: &'static str,
    /// Whether the view paints the line-number gutter. A prose view that is
    /// not code and has no lines to number turns it off.
    pub gutter: bool,
}

/// The chrome every response body view uses.
pub(crate) const RESPONSE_BODY_CHROME: CodeChrome = CodeChrome {
    id: "response-body",
    selector: "response-body",
    key_context: "ResponseBody",
    gutter: true,
};

/// Builds the scrollable wrapper and the virtualized row list for one body view.
///
/// The wrapper keeps the `response-body` selector used by the shared body
/// layout; the list carries the mode-specific selector
/// (`response-pretty-body` / `response-raw-body`). The body has no left inset,
/// so the line-number gutter meets the code surface's leading edge. A view that
/// passes [`RowLabels`] gains its label/payload text hierarchy and a hover
/// affordance on its rows; the other views pass `None`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn code_view(
    id: &'static str,
    lines: Rc<CodeLines>,
    labels: Option<RowLabels>,
    search: Option<CodeSearch>,
    syntax: bool,
    scroll: UniformListScrollHandle,
    scrollbar: Option<AnyElement>,
    ink: Rgba,
    interaction: Option<CodeInteraction>,
) -> AnyElement {
    code_view_with(
        RESPONSE_BODY_CHROME,
        id,
        lines,
        labels,
        search,
        syntax,
        scroll,
        scrollbar,
        ink,
        interaction,
    )
}

/// [`code_view`] with caller-chosen wrapper identity, so a second read-only
/// surface does not answer to the response body's selectors or key context.
#[allow(clippy::too_many_arguments)]
pub(crate) fn code_view_with(
    chrome: CodeChrome,
    id: &'static str,
    lines: Rc<CodeLines>,
    labels: Option<RowLabels>,
    search: Option<CodeSearch>,
    syntax: bool,
    scroll: UniformListScrollHandle,
    scrollbar: Option<AnyElement>,
    ink: Rgba,
    interaction: Option<CodeInteraction>,
) -> AnyElement {
    let count = lines.rows.len();
    let widest = lines.widest;
    let selection = interaction
        .as_ref()
        .and_then(|interaction| interaction.selection.clone());
    let caret = interaction
        .as_ref()
        .and_then(|interaction| interaction.caret);
    let press_lines = lines.clone();
    // Read once per visible range, not per row: every row in one paint shares
    // the list's current horizontal offset, which pins the gutter.
    let row_scroll = scroll.clone();

    let list = uniform_list(id, count, move |range, window, _cx| {
        let gutter = chrome.gutter.then(|| lines.gutter_width(window));
        let offset_x = row_scroll
            .0
            .try_borrow()
            .map(|state| state.base_handle.offset().x)
            .unwrap_or(px(0.));
        range
            .map(|index| {
                row(
                    id,
                    &lines,
                    index,
                    labels.as_ref(),
                    search.as_ref(),
                    syntax,
                    selection.clone(),
                    caret,
                    gutter,
                    offset_x,
                    ink,
                    window,
                )
            })
            .collect::<Vec<AnyElement>>()
    })
    .debug_selector(move || id.to_owned())
    .flex_1()
    .min_h_0()
    .track_scroll(scroll.clone())
    // The widest row decides the content width, which keeps the horizontal
    // scrollbar available for long lines.
    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
    .with_width_from_item(Some(widest));

    let mut body = div()
        .id(chrome.id)
        .debug_selector(move || chrome.selector.to_owned())
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(space::S2)
        // The viewport supplies the pane inset; this is the text's own inset
        // from the code surface. The left inset is zero so the line-number
        // gutter meets the surface's leading edge; the gutter itself supplies
        // the text's gap.
        .pr(space::S12)
        .py(space::S4);

    if let Some(interaction) = &interaction {
        body = body
            .relative()
            .key_context(chrome.key_context)
            .track_focus(&interaction.focus);
        let on_press = interaction.on_press.clone();
        let press_scroll = scroll;
        let right_press_scroll = press_scroll.clone();
        let right_press_lines = press_lines.clone();
        body = body.on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                // A control floating over the body (the response find bar)
                // already claimed the press and its focus. The list's bounds
                // still contain the pointer, so without this check the body
                // would start a selection and steal focus from the field.
                if window.default_prevented() {
                    return;
                }
                let (bounds, offset) = {
                    let state = press_scroll.0.borrow();
                    let base = &state.base_handle;
                    (base.bounds(), base.offset())
                };
                // Only the list's own surface starts a selection; a press on the
                // scrollbar or the padding around it belongs to them.
                if !bounds.contains(&event.position) {
                    return;
                }
                // The gutter is pinned above the scrolling text, so a press in
                // its strip must not select the bytes hidden beneath it.
                let gutter = if chrome.gutter {
                    press_lines.gutter_width(window)
                } else {
                    px(0.)
                };
                if chrome.gutter && event.position.x - bounds.left() < gutter {
                    return;
                }
                let at =
                    offset_for_point(&press_lines, bounds, offset, event.position, gutter, window);
                on_press(at, event.click_count, event.modifiers.shift, window, cx);
            },
        );
        // A right press may anchor a context menu, but only on the text
        // surface: the same bounds and gutter guards as the left press keep
        // scrollbar and gutter presses with their owners.
        if let Some(on_right_press) = interaction.on_right_press.clone() {
            body = body.on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    if window.default_prevented() {
                        return;
                    }
                    let (bounds, _offset) = {
                        let state = right_press_scroll.0.borrow();
                        let base = &state.base_handle;
                        (base.bounds(), base.offset())
                    };
                    if !bounds.contains(&event.position) {
                        return;
                    }
                    let gutter = if chrome.gutter {
                        right_press_lines.gutter_width(window)
                    } else {
                        px(0.)
                    };
                    if chrome.gutter && event.position.x - bounds.left() < gutter {
                        return;
                    }
                    cx.stop_propagation();
                    on_right_press(event, window, cx);
                },
            );
        }
        // A drag that leaves the list no longer hovers it, so the moves are
        // taken from the window for as long as the button is down.
        let on_move = interaction.on_move.clone();
        let on_up = interaction.on_up.clone();
        body = body.child(
            canvas(
                |_, _, _| (),
                move |_, _, window, _cx| {
                    let on_move = on_move.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Bubble
                            && event.pressed_button == Some(MouseButton::Left)
                        {
                            on_move(event, window, cx);
                        }
                    });
                    let on_up = on_up.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                            on_up(event, cx);
                        }
                    });
                },
            )
            .absolute(),
        );
    }

    body.child(list).children(scrollbar).into_any_element()
}

/// Byte offset of the character closest to `position` in a code view. The
/// position is mapped through the list's bounds and scroll offset, and the
/// row's shaped text supplies the column, so a press past either edge clamps
/// to the nearest character instead of failing.
pub(crate) fn offset_for_point(
    lines: &CodeLines,
    bounds: Bounds<Pixels>,
    offset: Point<Pixels>,
    position: Point<Pixels>,
    gutter: Pixels,
    window: &mut Window,
) -> usize {
    if lines.rows.is_empty() {
        return 0;
    }
    let row_height = resolve_type_role(type_role::CODE).line_height();
    let y = (position.y - bounds.top() - offset.y).max(px(0.));
    let index = ((y / row_height).floor() as usize).min(lines.rows.len() - 1);
    let range = lines.row_range(index);
    let row = &lines.text[range.clone()];
    // The gutter is pinned, so a pointer over it maps to the text hidden
    // beneath; clamp to the first column the scrolled text actually shows.
    let x = (position.x - bounds.left() - offset.x - gutter).max(-offset.x);
    if x <= px(0.) || row.is_empty() {
        return range.start;
    }
    let shaped = shape_row(row, window);
    range.start + shaped.closest_index_for_x(x).min(row.len())
}

/// The font the code role paints with. The row's runs and the geometry that
/// maps between pixels and bytes both have to agree on it.
fn code_font() -> Font {
    role_font(type_role::CODE)
}

/// Shapes a row's text with the code role, for measuring positions inside it.
fn shape_row(text: &str, window: &mut Window) -> ShapedLine {
    let font = code_font();
    window.text_system().shape_line(
        SharedString::from(text.to_owned()),
        resolve_type_role(type_role::CODE).size(),
        &[TextRun {
            len: text.len(),
            font,
            color: theme::text::primary().into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
        None,
    )
}

/// Display cells one width holds in `role`'s face: the width divided by the
/// face's advance, floored at one. Every pixel-to-cell conversion goes through
/// here, so wrapping and truncation agree on one grid.
pub(crate) fn cells_for_width(window: &mut Window, width: Pixels, role: TypeRole) -> usize {
    let font = role_font(role);
    let font_id = window.text_system().resolve_font(&font);
    let advance = window
        .text_system()
        .ch_advance(font_id, resolve_type_role(role).size())
        .unwrap_or(px(7.));
    ((f32::from(width).max(0.) / f32::from(advance)).floor() as usize).max(1)
}

/// Width of the line-number gutter, in pixels. It is sized from the total line
/// count so every row shares one width, and capped at six digits. The digits
/// are measured with the same display-width rule as the rows, so the gutter
/// and the text share one grid.
pub(crate) fn gutter_width(window: &mut Window, line_count: usize) -> Pixels {
    let digits = display_width(&line_count.max(1).to_string()).min(6);
    let font = role_font(type_role::CODE);
    let font_id = window.text_system().resolve_font(&font);
    let advance = window
        .text_system()
        .ch_advance(font_id, resolve_type_role(type_role::CODE).size())
        .unwrap_or(px(7.));
    advance * digits as f32 + space::S12
}

/// One display row. The gutter carries the physical line's number on the first
/// row of that line; continuation rows keep an empty gutter cell. Its width is
/// reserved by a flow spacer, and a second copy is painted absolutely at
/// `-offset_x` so it stays at the viewport's leading edge while the row scrolls
/// sideways. A view with `gutter` off paints no gutter and no spacer. A
/// labelled view splits the row into its label and payload tones. Rows share
/// the code role, so their heights are uniform, which is what the list
/// requires. Highlight runs are built only here, for the rows the list
/// actually paints.
#[allow(clippy::too_many_arguments)]
fn row(
    id: &'static str,
    lines: &CodeLines,
    index: usize,
    labels: Option<&RowLabels>,
    search: Option<&CodeSearch>,
    syntax: bool,
    selection: SelectionPaint,
    caret: Option<(usize, Rgba)>,
    gutter: Option<Pixels>,
    offset_x: Pixels,
    ink: Rgba,
    window: &mut Window,
) -> AnyElement {
    let view = lines.row_view(index, id);
    let selector = view.selector.clone();
    let gutter_selector = view.gutter_selector.clone();
    let code_selector = view.code_selector.clone();
    let number = view.number.clone();
    let text = view.text.clone();

    // The selected part of this row, in row-local bytes. The gutter is never
    // part of the wash, so a selected line does not look numbered.
    let selected = selection.and_then(|(range, color)| {
        let row = lines.row_range(index);
        let start = range.start.max(row.start);
        let end = range.end.min(row.end);
        if start >= end {
            return None;
        }
        Some((start - row.start..end - row.start, color))
    });

    // A caret belongs to one row only: the row that starts at or before it and
    // runs past it, or the last row for the very end of the text. Otherwise a
    // byte on a display split would draw a caret in both rows.
    let caret = caret.and_then(|(offset, color)| {
        let row = lines.row_range(index);
        let at_text_end = offset == row.end && row.end == lines.text.len();
        (row.start <= offset && (offset < row.end || at_text_end))
            .then(|| (offset.min(row.end) - row.start, color))
    });

    let mut cell = div()
        .debug_selector(move || code_selector)
        .flex_none()
        .relative();
    if selected.is_some() || caret.is_some() {
        let shaped = shape_row(&text, window);
        if let Some((range, color)) = selected {
            let left = shaped.x_for_index(range.start);
            let width = (shaped.x_for_index(range.end) - left).max(px(0.));
            let selection_selector = format!("{id}-selection-{index}");
            cell = cell.child(
                div()
                    .debug_selector(move || selection_selector)
                    .absolute()
                    .top(px(0.))
                    .left(left)
                    .w(width)
                    .h(resolve_type_role(type_role::CODE).line_height())
                    .bg(color),
            );
        }
        if let Some((offset, color)) = caret {
            let caret_selector = format!("{id}-caret-{index}");
            cell = cell.child(
                div()
                    .debug_selector(move || caret_selector)
                    .absolute()
                    .top(px(0.))
                    .left(shaped.x_for_index(offset))
                    .w(px(2.))
                    .h(resolve_type_role(type_role::CODE).line_height())
                    .bg(color),
            );
        }
    }

    // A labelled row is one frame's line: its label names the frame and is
    // drawn apart from the payload, which stays one step quieter than body
    // text so the labels read as the structure of the view.
    let label = labels.map_or(0, |labels| labels.get(index)).min(text.len());
    let tones = RowTones {
        label,
        label_color: theme::syntax::key(),
        body: if labels.is_some() {
            theme::text::secondary()
        } else {
            ink
        },
    };

    let code = div()
        .flex_none()
        .text_role(type_role::CODE)
        .text_color(tones.body)
        .whitespace_nowrap();

    let matches = search
        .map(|search| search.matches_in_row(lines.row_range(index)))
        .unwrap_or_default();
    let segments = lines.row_segments(index, &view, syntax, tones);
    let runs = composed_runs(
        &text,
        &segments,
        &matches,
        search.map(|search| search.accent),
        tones.body,
    );
    let code = match runs {
        Some(runs) => code.child(StyledText::new(text).with_runs(runs)),
        None => code.child(text),
    };

    let row_height = resolve_type_role(type_role::CODE).line_height();
    let mut line = div()
        .debug_selector(move || selector)
        .relative()
        .flex()
        .items_center()
        .h(row_height);
    if labels.is_some() {
        // Every row of a labelled view opens or collapses the block it belongs
        // to, so the row itself is the control: the hover wash and pointer say
        // that the row responds.
        line = line
            .cursor_pointer()
            .hover(|style| style.bg(theme::interaction::hover_wash()));
    }
    match gutter {
        Some(gutter) => line
            .child(div().flex_none().w(gutter))
            .child(cell.child(code))
            // The gutter is painted twice: the spacer above reserves its width
            // in the row, and this copy cancels the list's horizontal
            // translation so the numbers stay at the viewport's leading edge
            // while the code scrolls beneath it.
            .child(
                div()
                    .debug_selector(move || gutter_selector)
                    .absolute()
                    .top(px(0.))
                    .left(-offset_x)
                    .h(row_height)
                    .w(gutter)
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr(space::S12)
                    .bg(theme::surface::input())
                    .text_role(type_role::CODE)
                    .text_color(theme::text::tertiary())
                    .child(number),
            )
            .into_any_element(),
        None => line.child(cell.child(code)).into_any_element(),
    }
}

/// Splits one row into plain and highlighted runs. Returns `None` when the row
/// has no match, so the common case stays one unstyled string. `current` is
/// the offset of the occurrence the search is on, if it falls in this row.
/// The two tones a row is drawn in: the label that opens the row and the body
/// that follows it. A row without a label draws everything in `body`.
#[derive(Clone, Copy)]
struct RowTones {
    /// Byte length of the label at the start of the row.
    label: usize,
    label_color: Rgba,
    body: Rgba,
}

/// Base color segments of a row before search washes are applied. A Pretty row
/// is segmented by its cached JSON token kinds, a labelled row by its label
/// boundary, and every other row is one body segment.
fn base_segments(
    text: &str,
    tokens: Option<&[(Range<usize>, TokenKind)]>,
    tones: RowTones,
) -> Vec<(Range<usize>, Rgba)> {
    if let Some(tokens) = tokens {
        return tokens
            .iter()
            .filter(|(range, _)| range.start < range.end)
            .map(|(range, kind)| (range.clone(), token_color(*kind)))
            .collect();
    }

    let boundary = tones.label.min(text.len());
    let mut segments = Vec::new();
    if boundary > 0 {
        segments.push((0..boundary, tones.label_color));
    }
    if boundary < text.len() {
        segments.push((boundary..text.len(), tones.body));
    }
    segments
}

/// The palette role one token kind uses, matching the request body editor.
fn token_color(kind: TokenKind) -> Rgba {
    match kind {
        TokenKind::Key => theme::json_key(),
        TokenKind::String => theme::json_string(),
        TokenKind::Number => theme::json_number(),
        TokenKind::Literal => theme::json_literal(),
        TokenKind::Punctuation => theme::syntax::punctuation(),
        TokenKind::Plain => theme::text::primary(),
    }
}

/// Splits the row's base segments at every search-match boundary and adds the
/// wash to the overlapping pieces, so a match over a token keeps the token's
/// tone. `matches` are row-local ranges with a flag marking the current
/// occurrence. Returns `None` when the row is one plain body run and has no
/// match, so the common unpainted row stays one unstyled string.
///
/// The runs carry [`code_font`] rather than the window's ambient style: they
/// decide how `StyledText` lays the row out, and the selection wash and pointer
/// mapping measure the row in monospace metrics. A run in another face moves
/// the glyphs away from those metrics, so a double click paints its wash past
/// the word it selected.
fn composed_runs(
    text: &str,
    segments: &[(Range<usize>, Rgba)],
    matches: &[(Range<usize>, bool)],
    accent: Option<Rgba>,
    body: Rgba,
) -> Option<Vec<TextRun>> {
    let is_plain = segments.len() <= 1
        && segments.first().is_none_or(|(range, color)| {
            range.start == 0 && range.end == text.len() && *color == body
        });
    if is_plain && matches.is_empty() {
        return None;
    }

    let mut cuts = vec![0, text.len()];
    for (range, _) in segments {
        cuts.push(range.start);
        cuts.push(range.end);
    }
    for (found, _) in matches {
        cuts.push(found.start);
        cuts.push(found.end);
    }
    cuts.sort_unstable();
    cuts.dedup();

    // The wash accent only exists while the search bar is open. Syntax tones
    // and label tones still need runs when it is not, so fall back instead of
    // dropping the whole row back to one plain string.
    let accent = accent.unwrap_or_else(theme::accent::base);
    let mut runs: Vec<TextRun> = Vec::new();
    for pair in cuts.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let color = segments
            .iter()
            .find(|(range, _)| range.start <= start && range.end >= end)
            .map(|(_, color)| *color)
            .unwrap_or(body);
        let background = matches
            .iter()
            .find(|(found, _)| found.start <= start && found.end >= end)
            .map(|(_, current)| {
                if *current {
                    Hsla::from(theme::accent::match_wash(accent))
                } else {
                    Hsla::from(theme::status::warning_subtle())
                }
            });
        if let Some(last) = runs.last_mut()
            && last.color == color.into()
            && last.background_color == background
        {
            last.len += end - start;
            continue;
        }
        runs.push(TextRun {
            len: end - start,
            font: code_font(),
            color: color.into(),
            background_color: background,
            underline: None,
            strikethrough: None,
        });
    }
    (!runs.is_empty()).then_some(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_texts(lines: &CodeLines) -> Vec<String> {
        (0..lines.rows.len())
            .map(|index| lines.text[lines.rows[index].clone()].to_owned())
            .collect()
    }

    #[test]
    fn splits_at_newlines_and_keeps_a_trailing_empty_row() {
        let lines = CodeLines::new("a\nbc\n");
        assert_eq!(row_texts(&lines), ["a", "bc", ""]);
        assert_eq!(lines.rows, [0..1, 2..4, 5..5]);
    }

    #[test]
    fn empty_text_has_one_empty_row() {
        let lines = CodeLines::new("");
        assert_eq!(row_texts(&lines), [""]);
        assert_eq!(lines.widest, 0);
    }

    #[test]
    fn chunks_long_lines_at_512_characters() {
        let lines = CodeLines::new("a".repeat(1_025));
        assert_eq!(
            lines.rows.iter().map(|row| row.len()).collect::<Vec<_>>(),
            [512, 512, 1]
        );
        assert_eq!(
            row_texts(&lines),
            ["a".repeat(512), "a".repeat(512), "a".to_owned()]
        );
    }

    #[test]
    fn tracks_the_physical_line_of_every_display_row() {
        let mut text = String::from("first\n");
        text.push_str(&"x".repeat(5_000));
        text.push_str("\nlast");
        let lines = CodeLines::new(text);

        assert_eq!(lines.line_count(), 3);
        assert_eq!(lines.row_line(0), Some(1));
        assert_eq!(lines.row_line(1), Some(2));
        // 5,000 characters split into ten display rows; the nine after the
        // first carry no number.
        for index in 2..=10 {
            assert_eq!(lines.row_line(index), None, "row {index} is a continuation");
        }
        assert_eq!(lines.row_line(11), Some(3));
        assert_eq!(lines.rows.len(), 12);
    }

    #[test]
    fn a_trailing_newline_starts_an_empty_numbered_line() {
        let lines = CodeLines::new("a\n");
        assert_eq!(lines.line_count(), 2);
        assert_eq!(
            (0..lines.rows.len())
                .map(|index| lines.row_line(index))
                .collect::<Vec<_>>(),
            [Some(1), Some(2)]
        );
    }

    #[test]
    fn line_numbers_are_metadata_not_text() {
        let lines = CodeLines::new("alpha\nbeta");
        let rebuilt = (0..lines.rows.len())
            .map(|index| &lines.text[lines.rows[index].clone()])
            .collect::<Vec<_>>()
            .join("\n");

        assert_eq!(rebuilt, "alpha\nbeta");
        assert_eq!(row_texts(&lines), ["alpha", "beta"]);
        assert_eq!(lines.row_line(0), Some(1));
        assert_eq!(lines.row_line(1), Some(2));
    }

    #[test]
    fn chunks_multibyte_lines_on_character_boundaries() {
        let lines = CodeLines::new("é".repeat(513));
        assert_eq!(lines.rows, [0..1_024, 1_024..1_026]);
        assert_eq!(row_texts(&lines), ["é".repeat(512), "é".to_owned()]);
    }

    #[test]
    fn appending_piece_by_piece_matches_splitting_the_whole_text() {
        let mut text = String::from("alpha\nbeta\n");
        text.push_str(&"x".repeat(700));
        text.push_str("\nomega é\n");
        let whole = CodeLines::new(text.clone());

        // Feed the text seven characters at a time, which lands inside a
        // physical line, on a chunk boundary, and after a newline.
        let mut lines = CodeLines::new("");
        let mut start = 0;
        for (count, (index, ch)) in text.char_indices().enumerate() {
            if count % 7 == 6 {
                let end = index + ch.len_utf8();
                lines.append(&text[start..end]);
                start = end;
            }
        }
        lines.append(&text[start..]);

        assert_eq!(lines.rows, whole.rows);
        assert_eq!(lines.lines, whole.lines);
        assert_eq!(lines.columns, whole.columns);
        assert_eq!(lines.line_count, whole.line_count);
        assert_eq!(lines.widest, whole.widest);
    }

    #[test]
    fn rows_break_at_whitespace_before_the_budget() {
        let lines = CodeLines::new_wrapped("-H 'Content-Type: application/json' --data-raw ''", 30);
        assert_eq!(
            row_texts(&lines),
            ["-H 'Content-Type: ", "application/json' --data-raw ", "''",],
            "a header value stays whole instead of being cut on its slash"
        );
    }

    #[test]
    fn a_token_longer_than_the_budget_is_split_at_the_budget() {
        let text = format!("{} abc", "x".repeat(25));
        let lines = CodeLines::new_wrapped(text, 10);
        assert_eq!(
            row_texts(&lines),
            ["x".repeat(10), "x".repeat(10), "xxxxx abc".to_owned()],
            "a token with no break inside it still fills the row"
        );
    }

    #[test]
    fn appending_word_wrapped_rows_matches_the_whole_text() {
        let text = "-H 'Content-Type: application/json' --data-raw ''\n\
                    curl -X GET 'https://example.com/a/b?c=1' \\\n";
        let whole = CodeLines::new_wrapped(text, 24);

        let mut lines = CodeLines::new_wrapped("", 24);
        let mut start = 0;
        for (count, (index, ch)) in text.char_indices().enumerate() {
            if count % 5 == 4 {
                let end = index + ch.len_utf8();
                lines.append(&text[start..end]);
                start = end;
            }
        }
        lines.append(&text[start..]);

        assert_eq!(lines.rows, whole.rows);
        assert_eq!(lines.lines, whole.lines);
        assert_eq!(lines.columns, whole.columns);
    }

    #[test]
    fn leading_whitespace_is_not_a_word_break() {
        let lines = CodeLines::new_wrapped("    abcdefghij", 6);
        assert_eq!(
            row_texts(&lines),
            ["    ab", "cdefgh", "ij"],
            "a break before the first word would leave a blank row"
        );
    }

    #[test]
    fn a_line_of_exactly_the_limit_is_one_row() {
        let lines = CodeLines::new("b".repeat(512));
        assert_eq!(lines.rows.len(), 1);
        assert_eq!(lines.rows[0], 0..512);
    }

    #[test]
    fn a_caller_chosen_budget_splits_at_20_80_and_200_columns() {
        for columns in [20, 80, 200] {
            let lines = CodeLines::new_wrapped("x".repeat(columns * 2 + 5), columns);
            assert_eq!(
                lines.rows.iter().map(|row| row.len()).collect::<Vec<_>>(),
                [columns, columns, 5],
                "the row budget is {columns} columns"
            );
            assert_eq!(lines.row_line(0), Some(1));
            assert_eq!(lines.row_line(1), None, "a wrapped row has no number");
            assert_eq!(lines.row_line(2), None);
        }
    }

    #[test]
    fn a_budget_of_one_still_makes_progress() {
        let lines = CodeLines::new_wrapped("abc\nde", 1);
        assert_eq!(row_texts(&lines), ["a", "b", "c", "d", "e"]);
        assert_eq!(
            (0..lines.rows.len())
                .map(|index| lines.row_line(index))
                .collect::<Vec<_>>(),
            [Some(1), None, None, Some(2), None]
        );
        assert_eq!(lines.text(), "abc\nde");
    }

    /// Display cells of one display row, measured with the shared rule.
    fn row_cells(lines: &CodeLines, index: usize) -> usize {
        crate::views::text_width::display_width(&lines.text[lines.rows[index].clone()])
    }

    #[test]
    fn han_characters_wrap_on_the_display_grid() {
        // Forty-two Han characters are eighty-four cells wide; a ten-cell
        // budget holds five of them (five are exactly ten cells).
        let text = "中文汉字测试组".repeat(6);
        let lines = CodeLines::new_wrapped(&text, 10);
        assert!(lines.rows.len() > 1, "the line wraps");
        for index in 0..lines.rows.len() {
            assert!(
                row_cells(&lines, index) <= 10,
                "row {index} ({:?}) stays inside the budget",
                &lines.text[lines.rows[index].clone()]
            );
        }
        assert_eq!(
            lines
                .rows
                .iter()
                .map(|range| range.len() / 3)
                .collect::<Vec<_>>(),
            [vec![5; 8], vec![2]].concat(),
            "eight full rows and two characters"
        );
        let rebuilt = row_texts(&lines).concat();
        assert_eq!(rebuilt, text, "wrapping is presentation only");
        // Every row boundary falls on a cluster boundary.
        for range in &lines.rows {
            assert!(text.is_char_boundary(range.start));
            assert!(text.is_char_boundary(range.end));
        }
    }

    #[test]
    fn a_long_han_word_splits_by_cells_without_splitting_clusters() {
        // A run of Han characters with no whitespace still fills the budget
        // with whole characters: nine cells hold four (eight cells), never half
        // of a fifth.
        let text = "汉".repeat(40);
        let lines = CodeLines::new_wrapped(&text, 9);
        assert!(
            lines.rows.iter().all(|range| range.len() % 3 == 0),
            "every row holds whole three-byte Han characters"
        );
        for index in 0..lines.rows.len() {
            assert!(row_cells(&lines, index) <= 9, "row {index} fits");
        }
        assert_eq!(
            lines
                .rows
                .iter()
                .map(|range| range.len() / 3)
                .collect::<Vec<_>>(),
            vec![4; 10],
            "ten rows of four characters"
        );
        assert_eq!(row_texts(&lines).concat(), text);
    }

    #[test]
    fn a_zwj_emoji_is_never_split_between_rows() {
        // Each family emoji is one cluster two cells wide; a three-cell budget
        // holds one at a time rather than cutting the sequence apart.
        let family = "👨‍👩‍👧‍👦";
        let text = family.repeat(5);
        let lines = CodeLines::new_wrapped(&text, 3);
        assert_eq!(row_texts(&lines), [family; 5]);
        assert_eq!(row_texts(&lines).concat(), text);
    }

    #[test]
    fn widest_row_accounts_for_tabs_and_multibyte_text() {
        let tabs = CodeLines::new("\taa\nbbb");
        assert_eq!(tabs.widest, 0);

        let wide = CodeLines::new("aaaa\néé");
        assert_eq!(wide.widest, 0);

        let narrow = CodeLines::new("a\nbb");
        assert_eq!(narrow.widest, 1);
    }

    fn accent() -> Rgba {
        theme::accent::base()
    }

    /// Scans the body the way the viewer's background search does.
    fn scan(lines: &CodeLines, query: &str, limit: usize) -> MatchInstances {
        let ranges = lines.physical_line_ranges();
        scan_matches(lines.text(), ranges.as_slice(), query, limit)
    }

    #[test]
    fn finds_ascii_matches_without_regard_to_case() {
        assert_eq!(find_ascii_ci("Hello World", "world"), Some(6));
        assert_eq!(find_ascii_ci("HELLO", "hello"), Some(0));
        assert_eq!(find_ascii_ci("hello", "xyz"), None);
        // A needle longer than the text cannot match.
        assert_eq!(find_ascii_ci("a", "ab"), None);
    }

    #[test]
    fn folds_ascii_case_only() {
        // Non-ASCII characters compare exactly, so no case table is involved.
        assert_eq!(find_ascii_ci("café", "café"), Some(0));
        assert_eq!(find_ascii_ci("café", "CAFÉ"), None);
        assert_eq!(find_ascii_ci("STRAßE", "straße"), Some(0));
    }

    #[test]
    fn matching_instances_counts_every_hit_and_marks_a_capped_scan() {
        let lines = CodeLines::new("alpha\nbeta\nALPHA\nGamma");
        assert_eq!(
            scan(&lines, "alpha", 10).matches,
            [
                MatchInstance { offset: 0, len: 5 },
                MatchInstance { offset: 11, len: 5 }
            ]
        );

        // Two hits on one row count twice, which keeps the total independent of
        // how the text was split into display rows.
        assert_eq!(scan(&lines, "a", 10).matches.len(), 7);

        let capped = scan(&lines, "a", 2);
        assert_eq!(capped.matches.len(), 2);
        assert!(capped.truncated);

        assert_eq!(scan(&lines, "", 10), MatchInstances::default());
    }

    #[test]
    fn finds_matches_inside_later_chunks_of_a_long_line() {
        let mut text = "x".repeat(MAX_DISPLAY_COLUMNS);
        text.push_str("needle");
        let lines = CodeLines::new(text);
        assert_eq!(lines.rows.len(), 2);
        assert_eq!(
            scan(&lines, "NEEDLE", 10).matches,
            [MatchInstance {
                offset: MAX_DISPLAY_COLUMNS,
                len: 6
            }]
        );
        // The match starts before the chunk boundary. Scanning physical lines
        // reports it once even though the display split cuts it in two.
        assert_eq!(
            scan(&lines, "xneedle", 10).matches,
            [MatchInstance {
                offset: MAX_DISPLAY_COLUMNS - 1,
                len: 7
            }]
        );
    }

    #[test]
    fn match_counts_do_not_depend_on_wrapping() {
        let text = "one two one\none\nONE";
        let raw = CodeLines::new(text);
        let wrapped = CodeLines::new_wrapped(text, 4);
        assert_ne!(
            raw.row_count(),
            wrapped.row_count(),
            "the views split differently"
        );
        for query in ["one", "o", "one two", "two one"] {
            assert_eq!(
                scan(&raw, query, 100).matches,
                scan(&wrapped, query, 100).matches,
                "query {query:?}"
            );
        }
    }

    #[test]
    fn a_match_split_by_a_wrap_break_washes_both_rows() {
        let lines = CodeLines::new_wrapped("xneedle tail", 4);
        let matches = scan(&lines, "xneedle", 10);
        assert_eq!(matches.matches, [MatchInstance { offset: 0, len: 7 }]);
        let search = CodeSearch {
            matches: Arc::new(matches.matches),
            current: Some(0),
            accent: accent(),
        };
        // The occurrence starts on the first row and continues on the second;
        // each row paints its own piece and both pieces count as current.
        assert_eq!(
            search.matches_in_row(lines.row_range(0)),
            vec![(0..4, true)]
        );
        assert_eq!(
            search.matches_in_row(lines.row_range(1)),
            vec![(0..3, true)]
        );
        assert!(search.matches_in_row(lines.row_range(2)).is_empty());
    }

    #[test]
    fn row_views_are_rebuilt_only_for_a_new_list_id_or_row_shape() {
        let mut lines = CodeLines::new("alpha\nbeta");
        let first = lines.row_view(0, "raw-body");
        assert_eq!(lines.row_views_built(), 1);
        let again = lines.row_view(0, "raw-body");
        assert!(Arc::ptr_eq(&first, &again), "the cached view is reused");
        assert_eq!(lines.row_views_built(), 1);
        // A second list id owns its own selectors and gets its own cache.
        let _ = lines.row_view(0, "pretty-body");
        assert_eq!(lines.row_views_built(), 2);
        // Appending truncates the open last row, so that row is rebuilt while
        // the untouched row above it keeps its cached view.
        lines.append("!");
        let _ = lines.row_view(0, "pretty-body");
        let _ = lines.row_view(1, "pretty-body");
        assert_eq!(lines.row_views_built(), 3);
    }

    #[test]
    fn token_kinds_are_computed_once_per_row_and_syntax() {
        let lines = CodeLines::new(r#"{"name": "posthaste"}"#);
        let view = lines.row_view(0, "pretty-body");
        assert!(lines.row_tokens(0, &view, true).is_some());
        assert_eq!(lines.row_tokenizations(), 1);
        assert!(lines.row_tokens(0, &view, true).is_some());
        assert_eq!(lines.row_tokenizations(), 1, "the cache serves the row");
        // A Raw paint needs no kinds, and returning to Pretty reuses them.
        assert!(lines.row_tokens(0, &view, false).is_none());
        assert!(lines.row_tokens(0, &view, true).is_some());
        assert_eq!(lines.row_tokenizations(), 1);
        // Painting with different palette tones only re-maps kinds to colors.
        let _ = lines.row_segments(0, &view, true, plain());
        let _ = lines.row_segments(
            0,
            &view,
            true,
            RowTones {
                label: 0,
                label_color: theme::syntax::key(),
                body: theme::text::secondary(),
            },
        );
        assert_eq!(lines.row_tokenizations(), 1);
    }

    #[test]
    fn row_for_offset_maps_a_source_byte_to_its_display_row() {
        let lines = CodeLines::new_wrapped("abcdef", 2);
        assert_eq!(
            (0..=6)
                .map(|offset| lines.row_for_offset(offset))
                .collect::<Vec<_>>(),
            [
                Some(0),
                Some(0),
                Some(1),
                Some(1),
                Some(2),
                Some(2),
                Some(2)
            ]
        );
    }

    /// The tones of a row that is drawn as one body of text.
    fn plain() -> RowTones {
        RowTones {
            label: 0,
            label_color: theme::syntax::key(),
            body: theme::text::primary(),
        }
    }

    /// State at a byte offset, resetting at each newline as the splitter does.
    fn scan_state_at(text: &str, end: usize) -> ScanState {
        text[..end].chars().fold(ScanState::Outside, |state, ch| {
            if ch == '\n' {
                ScanState::Outside
            } else {
                state.advance(ch)
            }
        })
    }

    #[test]
    fn every_row_records_the_state_at_its_start() {
        let mut text = String::from("\"");
        text.push_str(&"a".repeat(510));
        text.push_str("\\\"tail\"\n\"next\": 1");
        let lines = CodeLines::new(text.clone());

        for (index, range) in lines.rows.iter().enumerate() {
            assert_eq!(
                lines.row_state(index),
                scan_state_at(&text, range.start),
                "row {index}"
            );
        }
        // The chunk boundary falls between a backslash and the quote it
        // escapes, so the second row starts inside the string, escaped.
        assert_eq!(lines.row_state(1), ScanState::InStringEscaped);
        assert_eq!(lines.row_state(2), ScanState::Outside);
    }

    #[test]
    fn appending_preserves_row_states() {
        let mut text = String::from("\"");
        text.push_str(&"b".repeat(700));
        text.push_str("\\\"end\"");
        let whole = CodeLines::new(text.clone());

        let mut lines = CodeLines::new("");
        let mut start = 0;
        for (count, (index, ch)) in text.char_indices().enumerate() {
            if count % 13 == 12 {
                let end = index + ch.len_utf8();
                lines.append(&text[start..end]);
                start = end;
            }
        }
        lines.append(&text[start..]);

        assert_eq!(lines.rows, whole.rows);
        assert_eq!(lines.states, whole.states);
    }

    fn composed(
        text: &str,
        segments: &[(Range<usize>, Rgba)],
        matches: &[(Range<usize>, bool)],
    ) -> Option<Vec<TextRun>> {
        composed_runs(
            text,
            segments,
            matches,
            Some(accent()),
            theme::text::primary(),
        )
    }

    #[test]
    fn composed_runs_split_at_each_match() {
        let runs = composed(
            "one two one",
            &[(0..11, theme::text::primary())],
            &[(0..3, false), (8..11, false)],
        )
        .expect("row has matches");
        // The unmatched text between the two matches is one run.
        assert_eq!(
            runs.iter().map(|run| run.len).collect::<Vec<_>>(),
            [3, 5, 3]
        );
        assert!(runs[0].background_color.is_some());
        assert!(runs[1].background_color.is_none());
        assert!(runs[2].background_color.is_some());
    }

    #[test]
    fn a_row_without_a_match_keeps_one_plain_run() {
        assert!(composed("nothing", &[(0..7, theme::text::primary())], &[]).is_none());
    }

    #[test]
    fn only_the_current_occurrence_uses_the_accent_wash() {
        let segments = [(0..11, theme::text::primary())];
        let ordinary = composed("one two one", &segments, &[(0..3, false), (8..11, false)])
            .expect("row has matches");
        let two = composed("one two one", &segments, &[(0..3, false), (8..11, true)])
            .expect("row has matches");
        // Both occurrences are washed, but only the current one wears the
        // accent: the other gets the quieter warning wash.
        assert_ne!(ordinary[0].background_color, two[2].background_color);
        assert_ne!(two[0].background_color, two[2].background_color);
        assert_eq!(
            two[2].background_color,
            Some(Hsla::from(theme::accent::match_wash(accent())))
        );
    }

    #[test]
    fn a_washed_token_keeps_its_tone() {
        // "abc" is one token (key tone) and the rest is body tone.
        let segments = [(0..3, theme::json_key()), (3..7, theme::text::primary())];
        let runs = composed("abc def", &segments, &[(1..3, false)]).expect("row has a match");
        assert_eq!(
            runs.iter().map(|run| run.len).collect::<Vec<_>>(),
            [1, 2, 4]
        );
        assert_eq!(runs[0].color, theme::json_key().into());
        assert!(runs[0].background_color.is_none());
        assert_eq!(runs[1].color, theme::json_key().into());
        assert!(runs[1].background_color.is_some());
        assert_eq!(runs[2].color, theme::text::primary().into());

        // The runs cover the row exactly.
        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), 7);
    }

    #[test]
    fn a_label_keeps_its_tone_under_a_match_wash() {
        let tones = RowTones {
            label: 3,
            label_color: theme::syntax::key(),
            body: theme::text::secondary(),
        };
        let segments = base_segments("ake payload", None, tones);
        let runs = composed("ake payload", &segments, &[(6..7, false)]).expect("row has a match");

        // The label stops at the boundary even though the match comes later,
        // and the washed run keeps the body tone instead of flattening it.
        assert_eq!(
            runs.iter().map(|run| run.len).collect::<Vec<_>>(),
            [3, 3, 1, 4]
        );
        assert_eq!(runs[0].color, theme::syntax::key().into());
        assert_eq!(runs[1].color, theme::text::secondary().into());
        assert!(runs[2].background_color.is_some());
        assert_eq!(runs[2].color, theme::text::secondary().into());

        // A match inside the label keeps the label tone.
        let inside = composed("ake payload", &segments, &[(1..2, false)]).expect("row has a match");
        assert_eq!(inside[0].color, theme::syntax::key().into());
        let washed = inside
            .iter()
            .find(|run| run.background_color.is_some())
            .expect("the match is washed");
        assert_eq!(washed.color, theme::syntax::key().into());
    }

    #[test]
    fn syntax_segments_continue_a_string_from_the_row_above() {
        // The row opens inside a string, so the continuation keeps the string
        // tone and the rest is tokenized normally.
        let text = "cd\", 1, \"x\"";
        let tokens = json_syntax::tokenize_from(text, ScanState::InString);
        let segments = base_segments(text, Some(&tokens), plain());
        assert_eq!(segments[0].1, theme::json_string());
        assert_eq!(segments[0].0, 0..3);
        assert!(
            segments
                .iter()
                .any(|(_, color)| *color == theme::json_number())
        );
    }

    #[test]
    fn a_pretty_row_reports_the_token_tones_and_a_raw_row_stays_plain() {
        let text = r#"{"name": "posthaste", "count": 2, "ok": true}"#;
        let tokens = json_syntax::tokenize(text);
        let colors: Vec<Rgba> = base_segments(text, Some(&tokens), plain())
            .into_iter()
            .map(|(_, color)| color)
            .collect();
        assert!(colors.contains(&theme::json_key()));
        assert!(colors.contains(&theme::json_string()));
        assert!(colors.contains(&theme::json_number()));
        assert!(colors.contains(&theme::json_literal()));
        assert!(colors.contains(&theme::syntax::punctuation()));

        // The same row in Raw is one body run, whatever its content parses to.
        assert_eq!(
            base_segments(text, None, plain()),
            vec![(0..text.len(), theme::text::primary())]
        );
    }

    #[test]
    fn syntax_tones_survive_without_a_search() {
        // No search bar means no query and no accent; the row must still be
        // shaped as token runs rather than one plain string.
        let text = r#"{"name": "posthaste", "count": 2}"#;
        let tokens = json_syntax::tokenize(text);
        let segments = base_segments(text, Some(&tokens), plain());
        let runs = composed_runs(text, &segments, &[], None, theme::text::primary())
            .expect("a highlighted row still shapes runs");
        assert!(
            runs.iter().any(|run| run.color == theme::json_key().into()),
            "the key keeps its tone with no search open"
        );
        assert!(
            runs.iter()
                .any(|run| run.color == theme::json_string().into()),
            "the value keeps its tone with no search open"
        );
        assert!(runs.iter().all(|run| run.background_color.is_none()));
    }

    #[test]
    fn highlighted_runs_keep_the_code_face() {
        // The wash and the pointer mapping measure a row in the code font. Runs
        // that fall back to the window's ambient style would lay the glyphs out
        // in another face, so the wash no longer covers the selected word.
        let text = r#"{"name": "posthaste", "count": 2}"#;
        let tokens = json_syntax::tokenize(text);
        let segments = base_segments(text, Some(&tokens), plain());
        let runs = composed_runs(
            text,
            &segments,
            &[(10..19, false)],
            None,
            theme::text::primary(),
        )
        .expect("a highlighted row shapes runs");
        assert!(runs.iter().all(|run| run.font == code_font()));
    }

    #[test]
    fn a_dense_row_falls_back_to_one_plain_run() {
        let text = "1,".repeat(MAX_ROW_TOKENS);
        let lines = CodeLines::new(&text);
        let view = lines.row_view(0, "pretty-body");
        assert!(lines.row_tokens(0, &view, true).is_none());
        let segments = lines.row_segments(0, &view, true, plain());
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].1, theme::text::primary());
    }
}
