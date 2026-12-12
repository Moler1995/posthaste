//! Application-side request-history state.
//!
//! The core store owns files; this type keeps the loaded entries, retention,
//! selection, and user-visible error state used by the sidebar and response
//! pane.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, Utc};
use posthaste_core::history::{
    HISTORY_CAP, HistoryEntry, HistoryId, HistoryOutcome, HistoryStore, SessionEnd, StoredResponse,
};
use posthaste_core::model::{MultipartPart, RequestBody};
use posthaste_core::storage::{StorageError, StorageIssue};

/// Default byte budget for the full-entry cache. Stored response bodies are
/// capped at 512 KiB, so this holds many recently presented entries while
/// keeping steady-state memory bounded.
pub const FULL_ENTRY_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// One cached full entry and the approximate bytes it retains.
struct CachedEntry {
    entry: Arc<HistoryEntry>,
    bytes: usize,
}

/// Least-recently-used cache of full entries, including stored bodies.
#[derive(Default)]
struct FullEntryCache {
    entries: HashMap<HistoryId, CachedEntry>,
    /// Least recently used first.
    order: VecDeque<HistoryId>,
    bytes: usize,
}

impl FullEntryCache {
    fn get(&self, id: HistoryId) -> Option<&HistoryEntry> {
        self.entries.get(&id).map(|cached| cached.entry.as_ref())
    }

    fn contains(&self, id: HistoryId) -> bool {
        self.entries.contains_key(&id)
    }

    /// Marks `id` as most recently used without changing what is retained.
    fn touch(&mut self, id: HistoryId) {
        if self.entries.contains_key(&id) {
            self.order.retain(|existing| *existing != id);
            self.order.push_back(id);
        }
    }

    /// Inserts `entry` and evicts least-recently-used bodies until the budget
    /// fits, never evicting an id in `keep` (the entries a tab is presenting).
    fn insert_keeping(&mut self, entry: HistoryEntry, keep: &HashSet<HistoryId>) {
        let id = entry.id;
        let bytes = retained_bytes(&entry);
        if let Some(previous) = self.entries.remove(&id) {
            self.bytes = self.bytes.saturating_sub(previous.bytes);
            self.order.retain(|existing| *existing != id);
        }
        self.entries.insert(
            id,
            CachedEntry {
                entry: Arc::new(entry),
                bytes,
            },
        );
        self.bytes = self.bytes.saturating_add(bytes);
        self.order.push_back(id);
        self.trim(keep, id);
    }

    /// Evicts the least recently used unprotected entries until the budget
    /// fits.
    ///
    /// The inserted entry always stays: an oversized entry must still be
    /// presentable rather than evicted before its first paint.
    fn trim(&mut self, keep: &HashSet<HistoryId>, newest: HistoryId) {
        while self.bytes > FULL_ENTRY_CACHE_BYTES && self.entries.len() > 1 {
            let Some(position) = self
                .order
                .iter()
                .position(|id| *id != newest && !keep.contains(id))
            else {
                break;
            };
            let Some(oldest) = self.order.remove(position) else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
    }

    fn remove(&mut self, id: HistoryId) {
        if let Some(removed) = self.entries.remove(&id) {
            self.bytes = self.bytes.saturating_sub(removed.bytes);
            self.order.retain(|existing| *existing != id);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    /// Drops every cached entry whose id is not in `ids`.
    fn retain(&mut self, ids: &HashSet<HistoryId>) {
        let stale: Vec<HistoryId> = self
            .entries
            .keys()
            .copied()
            .filter(|id| !ids.contains(id))
            .collect();
        for id in stale {
            self.remove(id);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Approximate bytes one entry retains in memory, including its stored body.
fn retained_bytes(entry: &HistoryEntry) -> usize {
    let request = &entry.request;
    let mut bytes = std::mem::size_of::<HistoryEntry>()
        + request.url.len()
        + request.subprotocols.iter().map(String::len).sum::<usize>()
        + request
            .headers
            .iter()
            .map(|header| header.key.len() + header.value.len())
            .sum::<usize>()
        + request
            .query
            .iter()
            .map(|row| row.key.len() + row.value.len())
            .sum::<usize>()
        + request_body_bytes(&request.body);
    bytes += match &entry.outcome {
        HistoryOutcome::Response(stored) => stored_bytes(stored),
        HistoryOutcome::Session(session) => session
            .handshake
            .as_ref()
            .map(stored_bytes)
            .unwrap_or_default(),
        HistoryOutcome::Failed { .. } | HistoryOutcome::Cancelled => 0,
    };
    bytes
        + entry
            .outcome
            .error_message()
            .map(str::len)
            .unwrap_or_default()
}

fn request_body_bytes(body: &RequestBody) -> usize {
    match body {
        RequestBody::None => 0,
        RequestBody::Json(text) | RequestBody::Text(text) => text.len(),
        RequestBody::Form(rows) => rows.iter().map(|row| row.key.len() + row.value.len()).sum(),
        RequestBody::File { path } => path.len(),
        RequestBody::Multipart(parts) => parts
            .iter()
            .map(|part| match part {
                MultipartPart::Text { key, value, .. } => key.len() + value.len(),
                MultipartPart::File { key, path, .. } => key.len() + path.len(),
            })
            .sum(),
    }
}

fn stored_bytes(stored: &StoredResponse) -> usize {
    std::mem::size_of::<StoredResponse>()
        + stored.body.len()
        + stored
            .headers
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>()
        + stored
            .cookies
            .iter()
            .map(|cookie| {
                cookie.name.len()
                    + cookie.value.as_deref().map(str::len).unwrap_or_default()
                    + cookie.domain.len()
                    + cookie.path.len()
            })
            .sum::<usize>()
        + stored
            .binary
            .as_ref()
            .map(|binary| {
                binary
                    .media_type
                    .as_deref()
                    .map(str::len)
                    .unwrap_or_default()
                    + binary
                        .file_name
                        .as_deref()
                        .map(str::len)
                        .unwrap_or_default()
            })
            .unwrap_or_default()
}

/// The short outcome a history row shows: the numeric status for a response,
/// a session's close code, or the catalogue's word for a failure or
/// cancellation.
pub fn outcome_label(outcome: &HistoryOutcome) -> String {
    match outcome {
        HistoryOutcome::Response(response) => response.status.to_string(),
        HistoryOutcome::Session(session) => match &session.end {
            SessionEnd::Closed {
                code: Some(code), ..
            } => code.to_string(),
            SessionEnd::Closed { code: None, .. } => {
                crate::i18n::t(crate::i18n::Key::HistoryClosed).to_owned()
            }
            SessionEnd::Abnormal { .. } => {
                crate::i18n::t(crate::i18n::Key::HistoryFailed).to_owned()
            }
            SessionEnd::Cancelled => crate::i18n::t(crate::i18n::Key::HistoryCancelled).to_owned(),
        },
        HistoryOutcome::Failed { .. } => crate::i18n::t(crate::i18n::Key::HistoryFailed).to_owned(),
        HistoryOutcome::Cancelled => crate::i18n::t(crate::i18n::Key::HistoryCancelled).to_owned(),
    }
}

/// Current Unix time in milliseconds.
pub(crate) fn unix_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

/// Formats Unix milliseconds as a timestamp in the machine's local time zone,
/// e.g. `2023-11-14 22:13:20`.
///
/// Entries store Unix milliseconds; the time zone is applied only here, at
/// display time. Timestamps outside the supported range fall back to UTC.
pub fn format_timestamp_ms(timestamp_ms: u64) -> String {
    let seconds = i64::try_from(timestamp_ms / 1_000).unwrap_or(i64::MAX);
    let nanos = u32::try_from(timestamp_ms % 1_000).unwrap_or(0) * 1_000_000;
    match DateTime::<Utc>::from_timestamp(seconds, nanos) {
        Some(utc) => utc
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        None => format_utc_timestamp_ms(timestamp_ms),
    }
}

/// UTC fallback for timestamps outside the representable range.
fn format_utc_timestamp_ms(timestamp_ms: u64) -> String {
    let seconds = timestamp_ms / 1_000;
    let days = i64::try_from(seconds / 86_400).unwrap_or(0);
    let seconds_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day % 3_600 / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Howard Hinnant's civil-from-days algorithm; `days` is days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

/// Loaded history plus selection and persistence state.
pub struct HistoryState {
    /// `None` when the workspace itself is unavailable.
    pub store: Option<HistoryStore>,
    /// Metadata entries ordered newest first. Stored bodies live only in the
    /// bounded cache, so the list stays cheap to hold for the full cap.
    pub entries: Vec<HistoryEntry>,
    /// Per-file load problems.
    pub issues: Vec<StorageIssue>,
    /// The most recent load, write, prune, or clear failure.
    pub error: Option<String>,
    /// Whether the two-step Clear confirmation is showing.
    pub confirming_clear: bool,
    /// Entries retained; the oldest beyond it are deleted as new ones arrive.
    cap: usize,
    /// `HistoryId -> index in entries`, kept current on every mutation. Row
    /// lookup, reveal, deletion, and retention use it instead of scanning.
    positions: HashMap<HistoryId, usize>,
    /// Full entries, including bodies, for entries that have been presented.
    cache: FullEntryCache,
    /// Ids whose full entry is being read. A concurrent request for the same
    /// id joins the existing read instead of starting another.
    loading: HashSet<HistoryId>,
    /// The last full-read failure per id, shown in place of the body.
    read_failures: HashMap<HistoryId, String>,
    /// How many full-entry reads have started; test evidence that a prefetch
    /// and the click that follows share one disk read.
    #[cfg(test)]
    reads_started: usize,
}

fn positions(entries: &[HistoryEntry]) -> HashMap<HistoryId, usize> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.id, index))
        .collect()
}

/// The position a new entry takes in a newest-first list.
fn insertion_index(entries: &[HistoryEntry], entry: &HistoryEntry) -> usize {
    entries.partition_point(|existing| {
        existing.timestamp_ms > entry.timestamp_ms
            || (existing.timestamp_ms == entry.timestamp_ms && existing.id > entry.id)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prune {
    /// Delete the entry file as the list is trimmed.
    Now,
    /// Only trim the list; the caller deletes the files off the UI thread.
    Deferred,
}

impl HistoryState {
    /// Loads history from `store`; `None` means no machine-local directory is
    /// available, which yields an empty, non-persistent state.
    pub fn load(store: Option<HistoryStore>) -> Self {
        let Some(store) = store else {
            return Self::unavailable();
        };
        match store.load() {
            Ok(loaded) => Self {
                store: Some(store),
                positions: positions(&loaded.entries),
                entries: loaded.entries,
                issues: loaded.issues,
                error: None,
                confirming_clear: false,
                cap: HISTORY_CAP,
                cache: FullEntryCache::default(),
                loading: HashSet::new(),
                read_failures: HashMap::new(),
                #[cfg(test)]
                reads_started: 0,
            },
            Err(error) => Self {
                store: Some(store),
                entries: Vec::new(),
                issues: Vec::new(),
                error: Some(crate::i18n::msg(
                    crate::i18n::MessageKey::HistoryUnavailable,
                    &[&error],
                )),
                confirming_clear: false,
                cap: HISTORY_CAP,
                positions: HashMap::new(),
                cache: FullEntryCache::default(),
                loading: HashSet::new(),
                read_failures: HashMap::new(),
                #[cfg(test)]
                reads_started: 0,
            },
        }
    }

    pub fn unavailable() -> Self {
        Self {
            store: None,
            entries: Vec::new(),
            issues: Vec::new(),
            error: None,
            confirming_clear: false,
            cap: HISTORY_CAP,
            positions: HashMap::new(),
            cache: FullEntryCache::default(),
            loading: HashSet::new(),
            read_failures: HashMap::new(),
            #[cfg(test)]
            reads_started: 0,
        }
    }

    /// The retained-entry cap.
    #[cfg(test)]
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Changes the retained-entry cap and trims immediately when it was
    /// lowered. Raising it keeps every existing entry; deleted entries are not
    /// recovered.
    pub fn set_cap(&mut self, cap: usize) {
        self.cap = cap.max(1);
        self.prune_to(self.cap, Prune::Now);
    }

    /// Changes the retained-entry cap and returns the ids whose files the
    /// caller must delete in the background. Used when the cap shrinks while
    /// the UI must not wait for file removals.
    pub fn set_cap_deferred(&mut self, cap: usize) -> Vec<HistoryId> {
        self.cap = cap.max(1);
        self.prune_to(self.cap, Prune::Deferred)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Clears the reported error and load issues for this session.
    ///
    /// No entry and no file is touched. A dismissed load issue is reported
    /// again by the next load if its file is still unreadable.
    pub fn dismiss_report(&mut self) {
        self.error = None;
        self.issues.clear();
    }

    /// The position of `id` in `entries`, without scanning.
    pub fn index_of(&self, id: HistoryId) -> Option<usize> {
        self.positions
            .get(&id)
            .copied()
            .filter(|index| self.entries.get(*index).is_some_and(|entry| entry.id == id))
    }

    /// A full entry that has been read, or is being kept from a previous
    /// presentation. The reference is valid until the next mutation.
    pub fn cached_entry(&self, id: HistoryId) -> Option<&HistoryEntry> {
        self.cache.get(id)
    }

    pub fn is_cached(&self, id: HistoryId) -> bool {
        self.cache.contains(id)
    }

    pub fn is_loading(&self, id: HistoryId) -> bool {
        self.loading.contains(&id)
    }

    /// The last full-read failure for `id`, if any.
    pub fn read_failure(&self, id: HistoryId) -> Option<&str> {
        self.read_failures.get(&id).map(String::as_str)
    }

    /// Marks a cached entry as most recently used without cloning it.
    pub fn mark_used(&mut self, id: HistoryId) {
        self.cache.touch(id);
    }

    /// Claims the read of `id`. Returns `false` when the entry is already
    /// cached or another read is in flight, so concurrent requests share one
    /// disk read.
    pub fn begin_read(&mut self, id: HistoryId) -> bool {
        if self.cache.contains(id) {
            return false;
        }
        if self.is_loading(id) {
            return false;
        }
        self.loading.insert(id);
        self.read_failures.remove(&id);
        #[cfg(test)]
        {
            self.reads_started += 1;
        }
        true
    }

    /// How many full-entry reads have started. Test-only evidence that hover
    /// prefetch and the click that follows do not read twice.
    #[cfg(test)]
    pub(crate) fn reads_started(&self) -> usize {
        self.reads_started
    }

    /// Completes a read started with [`Self::begin_read`].
    ///
    /// Returns whether the entry is still listed, so a read that finishes after
    /// its entry was pruned or deleted is dropped instead of resurfacing.
    pub fn finish_read(
        &mut self,
        id: HistoryId,
        result: Result<HistoryEntry, StorageError>,
        keep: &HashSet<HistoryId>,
    ) -> bool {
        self.loading.remove(&id);
        if self.index_of(id).is_none() {
            return false;
        }
        match result {
            Ok(entry) => {
                self.read_failures.remove(&id);
                self.cache.insert_keeping(entry, keep);
                true
            }
            Err(error) => {
                self.fail_read(id, &error);
                true
            }
        }
    }

    fn fail_read(&mut self, id: HistoryId, error: &StorageError) {
        let message = crate::i18n::msg(crate::i18n::MessageKey::HistoryUnavailable, &[error]);
        self.error = Some(message.clone());
        self.read_failures.insert(id, message);
    }

    /// Reads full entries needed before the first frame. Used for a restored
    /// session so its stored responses are present immediately.
    pub fn preload(&mut self, ids: impl IntoIterator<Item = HistoryId>) {
        let ids: Vec<HistoryId> = ids.into_iter().collect();
        // Every restored presentation must survive the preload even when the
        // bodies together exceed the steady-state budget; the next insert
        // without these protections trims back to it.
        let keep: HashSet<HistoryId> = ids.iter().copied().collect();
        for id in ids {
            if self.cache.contains(id) || self.index_of(id).is_none() {
                continue;
            }
            let Some(store) = &self.store else {
                continue;
            };
            match store.read_entry(id) {
                Ok(entry) => {
                    self.read_failures.remove(&id);
                    self.cache.insert_keeping(entry, &keep);
                }
                Err(error) => self.fail_read(id, &error),
            }
        }
    }

    /// Records one entry, writing it first and then enforcing the cap.
    ///
    /// Returns the identifier the entry is stored under, so a caller can link
    /// other state (a tab's presented response) to the recorded run.
    pub fn record(&mut self, entry: HistoryEntry) -> HistoryId {
        self.record_with_cap(entry, self.cap)
    }

    /// Records one entry in memory without writing it.
    ///
    /// The app uses this when a [`crate::persistence::Persistence`] has been
    /// handed the entry: the list updates immediately and the write result
    /// arrives later. Retention deletes pruned files immediately; the app uses
    /// [`Self::record_staged_deferred`] to keep that work off the UI thread.
    #[cfg(test)]
    pub fn record_staged(&mut self, entry: HistoryEntry) -> HistoryId {
        self.insert_entry(entry, self.cap, Prune::Now, &HashSet::new())
            .0
    }

    /// Records one entry in memory without writing it and returns the ids
    /// whose files the caller must delete off the UI thread.
    ///
    /// `keep` holds the entries tabs are presenting; their bodies must stay
    /// cached even when the insert pushes the cache over its byte budget.
    pub fn record_staged_deferred(
        &mut self,
        entry: HistoryEntry,
        keep: &HashSet<HistoryId>,
    ) -> (HistoryId, Vec<HistoryId>) {
        self.insert_entry(entry, self.cap, Prune::Deferred, keep)
    }

    /// Testable retention path with an explicit cap.
    pub(crate) fn record_with_cap(&mut self, entry: HistoryEntry, cap: usize) -> HistoryId {
        if let Some(store) = &self.store
            && let Err(error) = store.append(&entry)
        {
            self.error = Some(crate::i18n::msg(
                crate::i18n::MessageKey::HistoryWriteFailed,
                &[&error],
            ));
        }
        self.insert_entry(entry, cap, Prune::Now, &HashSet::new()).0
    }

    /// Inserts metadata in order, keeps the full entry cached for immediate
    /// presentation, and trims the oldest entries beyond `cap`.
    fn insert_entry(
        &mut self,
        entry: HistoryEntry,
        cap: usize,
        prune: Prune,
        keep: &HashSet<HistoryId>,
    ) -> (HistoryId, Vec<HistoryId>) {
        let id = entry.id;
        self.loading.remove(&id);
        self.read_failures.remove(&id);
        self.cache.insert_keeping(entry, keep);
        let metadata = self
            .cache
            .get(id)
            .expect("the entry is cached on insertion")
            .metadata();
        let index = insertion_index(&self.entries, &metadata);
        self.entries.insert(index, metadata);
        self.reindex();
        let pruned = self.prune_to(cap, prune);
        (id, pruned)
    }

    fn reindex(&mut self) {
        self.positions = positions(&self.entries);
    }

    fn prune_to(&mut self, cap: usize, prune: Prune) -> Vec<HistoryId> {
        let mut pruned = Vec::new();
        while self.entries.len() > cap {
            let oldest = self
                .entries
                .last()
                .expect("history is longer than the cap")
                .id;
            if prune == Prune::Now
                && let Some(store) = &self.store
                && let Err(error) = store.remove(oldest)
            {
                self.error = Some(crate::i18n::msg(
                    crate::i18n::MessageKey::HistoryPruneFailed,
                    &[&error],
                ));
                break;
            }
            self.entries.pop();
            self.cache.remove(oldest);
            self.loading.remove(&oldest);
            self.read_failures.remove(&oldest);
            pruned.push(oldest);
        }
        if !pruned.is_empty() {
            self.reindex();
        }
        pruned
    }

    /// Deletes one entry and its file. On failure the list is reloaded so it
    /// reflects the files that remain.
    pub fn delete(&mut self, id: HistoryId) {
        let Some(index) = self.index_of(id) else {
            return;
        };
        let removed = match &self.store {
            Some(store) => store.remove(id),
            None => Ok(()),
        };
        match removed {
            Ok(()) => {
                self.entries.remove(index);
                self.cache.remove(id);
                self.loading.remove(&id);
                self.read_failures.remove(&id);
                self.reindex();
            }
            Err(error) => {
                self.error = Some(crate::i18n::msg(
                    crate::i18n::MessageKey::HistoryDeleteFailed,
                    &[&error],
                ));
                self.reload();
            }
        }
    }

    pub fn request_clear(&mut self) {
        self.confirming_clear = true;
    }

    pub fn cancel_clear(&mut self) {
        self.confirming_clear = false;
    }

    /// Clears every history file and the in-memory list. On failure the list is
    /// reloaded so it reflects the files that remain.
    pub fn clear(&mut self) {
        self.confirming_clear = false;
        let Some(store) = &self.store else {
            self.entries.clear();
            self.cache.clear();
            self.positions.clear();
            self.loading.clear();
            self.read_failures.clear();
            return;
        };
        match store.clear() {
            Ok(()) => {
                self.entries.clear();
                self.issues.clear();
                self.error = None;
                self.cache.clear();
                self.positions.clear();
                self.loading.clear();
                self.read_failures.clear();
            }
            Err(error) => {
                self.error = Some(crate::i18n::msg(
                    crate::i18n::MessageKey::HistoryClearFailed,
                    &[&error],
                ));
                self.reload();
            }
        }
    }

    fn reload(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        match store.load() {
            Ok(loaded) => {
                self.entries = loaded.entries;
                self.issues = loaded.issues;
                self.reindex();
                let listed: HashSet<HistoryId> =
                    self.entries.iter().map(|entry| entry.id).collect();
                self.cache.retain(&listed);
                self.loading.retain(|id| listed.contains(id));
                self.read_failures.retain(|id, _| listed.contains(id));
            }
            Err(error) => {
                self.error = Some(crate::i18n::msg(
                    crate::i18n::MessageKey::HistoryUnavailable,
                    &[&error],
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use posthaste_core::model::{RequestSpec, ResponseRecord};
    use std::time::Duration;

    fn record(seconds: u64) -> ResponseRecord {
        ResponseRecord {
            status: 200,
            headers: Vec::new(),
            body: Bytes::copy_from_slice(b"{}"),
            duration: Duration::from_secs(seconds),
            truncated: false,
            cookies: Vec::new(),
        }
    }

    fn entry(timestamp_ms: u64) -> HistoryEntry {
        HistoryEntry::completed(timestamp_ms, &RequestSpec::new("sample"), &record(1))
    }

    fn state() -> (tempfile::TempDir, HistoryState) {
        let dir = tempfile::tempdir().expect("tempdir");
        // The store lives in the test's own directory: history never writes
        // into the workspace, and a test never touches the user profile.
        let store = HistoryStore::at(dir.path().join("history"));
        let state = HistoryState::load(Some(store));
        (dir, state)
    }

    #[test]
    fn load_creates_an_empty_history() {
        let (_dir, state) = state();

        assert!(state.is_empty());
        assert!(state.issues.is_empty());
        assert!(state.error.is_none());
        assert!(state.store.as_ref().expect("store").root().is_dir());
    }

    #[test]
    fn record_returns_the_entry_it_stored_and_wrote() {
        let (_dir, mut state) = state();
        let entry = entry(10);
        let id = entry.id;

        let returned = state.record(entry);

        assert_eq!(returned, id);
        assert!(state.entries.iter().any(|entry| entry.id == returned));
        let store = state.store.as_ref().expect("store");
        let path = store.entry_file(returned);
        let written = std::fs::read_to_string(&path).expect("the entry was written");
        let parsed: HistoryEntry = serde_json::from_str(&written).expect("the entry parses");
        assert_eq!(parsed.id, returned);
    }

    #[test]
    fn record_keeps_newest_and_prunes_oldest_files() {
        let (_dir, mut state) = state();
        let first = entry(10);
        let first_id = first.id;
        state.record_with_cap(first, 2);
        state.record_with_cap(entry(20), 2);
        state.record_with_cap(entry(30), 2);

        assert_eq!(state.entries.len(), 2);
        assert_eq!(
            state
                .entries
                .iter()
                .map(|entry| entry.timestamp_ms)
                .collect::<Vec<_>>(),
            vec![30, 20]
        );
        let store = state.store.as_ref().expect("store");
        assert!(!store.entry_file(first_id).exists());
    }

    #[test]
    fn lowering_the_cap_trims_the_list_and_deletes_the_oldest_files() {
        let (_dir, mut state) = state();
        for index in 1..=5 {
            state.record(entry(index * 10));
        }
        let removed: Vec<_> = state.entries[2..].iter().map(|entry| entry.id).collect();

        state.set_cap(2);

        assert_eq!(state.cap(), 2);
        assert_eq!(
            state
                .entries
                .iter()
                .map(|entry| entry.timestamp_ms)
                .collect::<Vec<_>>(),
            vec![50, 40],
            "the newest entries remain"
        );
        let store = state.store.as_ref().expect("store");
        for id in removed {
            assert!(
                !store.entry_file(id).exists(),
                "the trimmed entry file is deleted"
            );
        }
    }

    #[test]
    fn recording_respects_the_configured_cap() {
        let (_dir, mut state) = state();
        state.set_cap(2);
        state.record(entry(10));
        state.record(entry(20));
        state.record(entry(30));

        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.entries[0].timestamp_ms, 30);
        assert_eq!(state.entries[1].timestamp_ms, 20);
    }

    #[test]
    fn raising_the_cap_keeps_existing_entries() {
        let (_dir, mut state) = state();
        state.record(entry(10));
        state.record(entry(20));

        state.set_cap(5);

        assert_eq!(state.cap(), 5);
        assert_eq!(state.entries.len(), 2);
        state.record(entry(30));
        assert_eq!(state.entries.len(), 3);
    }

    #[test]
    fn failed_prune_keeps_the_entry_and_reports_an_error() {
        let (_dir, mut state) = state();
        state.record_with_cap(entry(10), 2);
        let oldest = state.entries.last().expect("first entry").id;
        let store = state.store.as_ref().expect("store");
        let path = store.entry_file(oldest);
        std::fs::remove_file(&path).expect("remove file");
        std::fs::create_dir(&path).expect("replace with directory");

        state.record_with_cap(entry(20), 2);
        state.record_with_cap(entry(30), 2);

        assert_eq!(state.entries.len(), 3);
        assert!(state.error.is_some());
        assert!(state.entries.iter().any(|entry| entry.id == oldest));
    }

    #[test]
    fn delete_removes_one_entry_and_its_file() {
        let (_dir, mut state) = state();
        let first = entry(10);
        let first_id = first.id;
        let second = entry(20);
        let second_id = second.id;
        state.record(first);
        state.record(second);

        state.delete(first_id);

        assert_eq!(
            state
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![second_id]
        );
        assert!(state.error.is_none());
        let store = state.store.as_ref().expect("store");
        assert!(!store.entry_file(first_id).exists());
        assert!(store.entry_file(second_id).is_file());
    }

    #[test]
    fn deleting_an_unknown_entry_is_a_no_op() {
        let (_dir, mut state) = state();
        let kept = entry(10);
        let kept_id = kept.id;
        state.record(kept);

        state.delete(HistoryId::new());

        assert_eq!(state.entries.len(), 1);
        assert!(state.entries.iter().any(|entry| entry.id == kept_id));
        assert!(state.error.is_none());
    }

    #[test]
    fn failed_delete_reports_an_error_and_keeps_the_file() {
        let (_dir, mut state) = state();
        let doomed = entry(10);
        let doomed_id = doomed.id;
        state.record(doomed);
        let store = state.store.as_ref().expect("store");
        let path = store.entry_file(doomed_id);
        std::fs::remove_file(&path).expect("remove file");
        std::fs::create_dir(&path).expect("replace with directory");

        state.delete(doomed_id);

        assert!(state.error.is_some());
        assert!(path.is_dir(), "a failed delete leaves the path in place");
    }

    #[test]
    fn clear_requires_confirmation_state_and_removes_entries() {
        let (_dir, mut state) = state();
        state.record(entry(10));

        state.request_clear();
        assert!(state.confirming_clear);
        state.cancel_clear();
        assert!(!state.confirming_clear);
        assert_eq!(state.entries.len(), 1);

        state.request_clear();
        state.clear();

        assert!(!state.confirming_clear);
        assert!(state.entries.is_empty());
    }

    #[test]
    fn dismiss_report_clears_the_error_and_issues_without_touching_entries() {
        let (_dir, mut state) = state();
        let kept = entry(10);
        let kept_id = kept.id;
        state.record(kept);
        state.error = Some("failure".to_owned());
        state.issues.push(StorageIssue {
            path: std::path::PathBuf::from("corrupt.json"),
            message: "invalid entry".to_owned(),
        });

        state.dismiss_report();

        assert!(state.error.is_none());
        assert!(state.issues.is_empty());
        assert!(state.entries.iter().any(|entry| entry.id == kept_id));
        let store = state.store.as_ref().expect("store");
        assert!(
            store.entry_file(kept_id).is_file(),
            "dismissing a report touches no file"
        );
    }

    #[test]
    fn unavailable_workspace_still_keeps_in_memory_entries() {
        let mut state = HistoryState::unavailable();
        state.record(entry(10));

        assert_eq!(state.entries.len(), 1);
        assert!(state.store.is_none());
    }

    #[test]
    fn timestamps_are_shown_in_the_local_zone() {
        let utc = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).expect("in range");
        let expected = utc
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let shown = format_timestamp_ms(1_700_000_000_000);

        assert_eq!(shown, expected, "the display uses the machine's zone");
        assert_eq!(shown.len(), 19, "no zone suffix: {shown}");
        assert_eq!(&shown[10..11], " ", "date and time are separated: {shown}");
    }

    #[test]
    fn out_of_range_timestamps_fall_back_to_utc() {
        let shown = format_timestamp_ms(u64::MAX);

        assert!(shown.ends_with(" UTC"), "{shown}");
    }

    #[test]
    fn utc_fallback_formats_leap_days() {
        assert_eq!(format_utc_timestamp_ms(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            format_utc_timestamp_ms(1_709_164_800_000),
            "2024-02-29 00:00:00 UTC"
        );
    }

    fn entry_with_body(timestamp_ms: u64, body_len: usize) -> HistoryEntry {
        let mut entry = entry(timestamp_ms);
        if let HistoryOutcome::Response(response) = &mut entry.outcome {
            response.body = "x".repeat(body_len);
            response.body_bytes = body_len as u64;
        }
        entry
    }

    #[test]
    fn positions_track_insertions_and_deletions_without_scanning() {
        let mut state = HistoryState::unavailable();
        let middle = entry(20);
        let oldest = entry(10);
        let newest = entry(30);
        let (middle_id, oldest_id, newest_id) = (middle.id, oldest.id, newest.id);

        state.record(middle);
        state.record(oldest);
        state.record(newest);

        assert_eq!(
            state
                .entries
                .iter()
                .map(|entry| entry.timestamp_ms)
                .collect::<Vec<_>>(),
            vec![30, 20, 10]
        );
        assert_eq!(state.index_of(newest_id), Some(0));
        assert_eq!(state.index_of(middle_id), Some(1));
        assert_eq!(state.index_of(oldest_id), Some(2));

        state.delete(middle_id);

        assert_eq!(state.index_of(middle_id), None);
        assert_eq!(state.index_of(newest_id), Some(0));
        assert_eq!(state.index_of(oldest_id), Some(1));
    }

    #[test]
    fn the_full_entry_cache_evicts_bodies_within_its_byte_budget() {
        let mut state = HistoryState::unavailable();
        let oversized = FULL_ENTRY_CACHE_BYTES / 2 + 1;
        let first = entry_with_body(10, oversized);
        let second = entry_with_body(20, oversized);
        let (first_id, second_id) = (first.id, second.id);

        state.record(first);
        assert!(
            state.is_cached(first_id),
            "one oversized entry stays presentable"
        );

        state.record(second);

        assert!(state.is_cached(second_id));
        assert!(
            !state.is_cached(first_id),
            "the least recently used body is released"
        );
        assert_eq!(state.cache.len(), 1);
        assert!(
            state.cache.bytes() <= FULL_ENTRY_CACHE_BYTES,
            "the retained body fits the budget"
        );
        assert_eq!(state.entries.len(), 2, "metadata remains for both rows");
        assert!(state.cached_entry(first_id).is_none());
        assert!(state.index_of(first_id).is_some());
    }

    #[test]
    fn recording_does_not_evict_the_body_a_tab_is_presenting() {
        let mut state = HistoryState::unavailable();
        let oversized = FULL_ENTRY_CACHE_BYTES / 2 + 1;
        let presented = entry_with_body(10, oversized);
        let presented_id = presented.id;
        state.record(presented);

        let keep = HashSet::from([presented_id]);
        let (recorded, _) = state.record_staged_deferred(entry_with_body(20, oversized), &keep);

        assert!(
            state.is_cached(presented_id),
            "the body a tab is presenting survives"
        );
        assert!(
            state.is_cached(recorded),
            "the recorded entry is presentable immediately"
        );
        assert!(
            state.cache.bytes() > FULL_ENTRY_CACHE_BYTES,
            "keeping both may overshoot until the next insert"
        );
    }

    #[test]
    fn concurrent_reads_of_one_entry_are_deduplicated() {
        let mut state = HistoryState::unavailable();
        let original = entry(10);
        let id = original.id;
        state.record(original.clone());
        // Simulate metadata restored from disk, whose body is not cached yet.
        state.cache.remove(id);

        assert!(state.begin_read(id));
        assert!(
            !state.begin_read(id),
            "a second request joins the read in flight"
        );
        assert!(state.is_loading(id));

        assert!(state.finish_read(id, Ok(original), &HashSet::new()));

        assert!(state.is_cached(id));
        assert!(!state.is_loading(id));
        assert!(
            !state.begin_read(id),
            "a cached entry needs no further read"
        );
    }

    #[test]
    fn a_failed_read_is_reported_and_can_be_retried() {
        let mut state = HistoryState::unavailable();
        let original = entry(10);
        let id = original.id;
        state.record(original.clone());
        state.cache.remove(id);
        assert!(state.begin_read(id));

        let error = StorageError::Parse {
            path: std::path::PathBuf::from("history.json"),
            format: "json",
            message: "corrupt".to_owned(),
        };
        assert!(state.finish_read(id, Err(error), &HashSet::new()));

        assert!(state.read_failure(id).is_some());
        assert!(state.error.is_some(), "the history alert reports it");
        assert!(!state.is_loading(id));

        assert!(state.begin_read(id), "a retry starts a fresh read");
        assert!(state.read_failure(id).is_none(), "the old failure clears");
        assert!(state.finish_read(id, Ok(original), &HashSet::new()));
        assert!(state.is_cached(id));
        assert!(state.read_failure(id).is_none());
    }

    #[test]
    fn deferred_pruning_reports_ids_and_leaves_the_files_to_the_caller() {
        let (_dir, mut state) = state();
        state.set_cap(2);
        let first = entry(10);
        let first_id = first.id;
        state.record(first);
        state.record(entry(20));

        let third = entry(30);
        let third_id = third.id;
        let (returned, pruned) = state.record_staged_deferred(third, &HashSet::new());

        assert_eq!(returned, third_id);
        assert_eq!(pruned, vec![first_id]);
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.index_of(third_id), Some(0));
        let store = state.store.as_ref().expect("store");
        assert!(
            store.entry_file(first_id).is_file(),
            "the deferred path only reports what to delete"
        );

        let pruned = state.set_cap_deferred(1);
        assert_eq!(pruned.len(), 1, "the next-oldest entry leaves the list");
        assert_eq!(state.entries.len(), 1);
        let oldest = state.entries[0].id;
        assert_eq!(state.index_of(oldest), Some(0));
    }

    #[test]
    fn preload_reads_full_entries_before_first_presentation() {
        let (_dir, mut state) = state();
        let response = entry(10);
        let id = response.id;
        state.record(response.clone());
        let store = state.store.clone().expect("store");

        // A fresh startup loads metadata only; the session restore asks for
        // the full body before the first frame.
        let mut restarted = HistoryState::load(Some(store));
        assert!(restarted.cached_entry(id).is_none());

        restarted.preload([id]);

        let cached = restarted.cached_entry(id).expect("preloaded entry");
        assert_eq!(cached.outcome, response.outcome);
        assert!(restarted.read_failure(id).is_none());
    }
}
