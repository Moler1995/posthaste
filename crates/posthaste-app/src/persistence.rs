//! One background writer for every persisted document.
//!
//! The UI thread hands the writer an owned, typed payload and a path; it never
//! encodes JSON or touches the filesystem for a saved document. The writer owns
//! a single worker that writes jobs in the order of their latest schedule, so a
//! document changed again before the worker reaches it keeps only its latest
//! state and moves to its newest position.
//!
//! Writes report back through [`WriteReport`]s. A report names the document and
//! the generation of the payload that was written, so a slow write that lands
//! after a newer schedule cannot clear the newer pending state.
//!
//! [`Persistence::flush`] is a barrier: every job queued before the call is
//! written before the returned task completes, and jobs queued afterwards are
//! not part of it. Callers may put a deadline on the wait; a timed-out flush
//! leaves the write running in the background.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use async_channel::{Receiver, Sender, TrySendError};
use gpui::BackgroundExecutor;
use posthaste_core::cookies::CookieWrite;
use posthaste_core::history::{HistoryEntry, HistoryId};
use posthaste_core::model::{Collection, Environment, RequestId, RequestSpec, Workspace};
use posthaste_core::preferences::Preferences;
use posthaste_core::recents::RecentWorkspaces;
use posthaste_core::session::SessionDocument;
use posthaste_core::storage::{JsonStore, StorageError, WorkspaceStore};

/// How many wake-ups may wait for the worker. A wake-up names a document with
/// pending state, so the queue never needs more entries than there are
/// documents.
const COMMAND_QUEUE: usize = 64;

/// How many cache-only jobs one wake-up may drain while no document is
/// waiting. Metadata is derived, so a burst of index refreshes must never
/// starve a user-visible save.
const CACHE_ONLY_BATCH: usize = 4;

/// Which persisted document a job belongs to.
///
/// The identity is the coalescing key: two schedules for the same document
/// replace one another, while different documents are written in the order
/// they were last scheduled.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Document {
    Preferences,
    Recents,
    Session,
    Cookies,
    Workspace,
    Collection {
        slug: String,
    },
    Environment {
        slug: String,
    },
    Request {
        slug: String,
        id: RequestId,
    },
    /// The derived request index for one collection.
    RequestIndex {
        slug: String,
    },
    HistoryEntry {
        id: HistoryId,
    },
}

impl Document {
    /// A short name used by logs and test failures.
    pub fn label(&self) -> String {
        match self {
            Self::Preferences => "preferences".to_owned(),
            Self::Recents => "recents".to_owned(),
            Self::Session => "session".to_owned(),
            Self::Cookies => "cookies".to_owned(),
            Self::Workspace => "workspace".to_owned(),
            Self::Collection { slug } => format!("collection:{slug}"),
            Self::Environment { slug } => format!("environment:{slug}"),
            Self::Request { slug, id } => format!("request:{slug}/{id}"),
            Self::RequestIndex { slug } => format!("index:{slug}"),
            Self::HistoryEntry { id } => format!("history:{id}"),
        }
    }

    /// Whether losing or delaying this write can only cost a cache rebuild.
    ///
    /// The worker drains these jobs after every queued document write, so a
    /// user-visible save never waits behind derived metadata.
    pub fn is_cache_only(&self) -> bool {
        matches!(self, Self::RequestIndex { .. })
    }
}

/// The owned value a job writes. The worker encodes it; the UI thread only
/// clones or moves the current in-memory state.
#[derive(Debug)]
pub enum DocumentPayload {
    Preferences(Preferences),
    Recents(RecentWorkspaces),
    Session(SessionDocument),
    Workspace(Workspace),
    Collection(Box<Collection>),
    Environment(Box<Environment>),
    Request(Box<RequestSpec>),
    /// Derived metadata written by the store itself rather than encoded here.
    RequestIndex(RequestIndexWrite),
    HistoryEntry(Box<HistoryEntry>),
    Cookies(CookieWrite),
}

/// A request-index snapshot the worker writes at drain time.
///
/// The fingerprint can only be read after the matching request save lands, so
/// the payload names the collection and lets the worker take the snapshot
/// then. Successful or failed, the job never reports into SaveStatus.
#[derive(Debug)]
pub struct RequestIndexWrite {
    pub store: WorkspaceStore,
    pub slug: String,
}

/// One unit of work: a document identity, the generation of this payload, the
/// destination, and the owned value.
#[derive(Debug)]
pub struct WriteJob {
    pub document: Document,
    pub generation: u64,
    pub path: PathBuf,
    pub payload: DocumentPayload,
}

/// The result of one write.
#[derive(Debug, Clone)]
pub struct WriteReport {
    pub document: Document,
    pub generation: u64,
    pub path: PathBuf,
    /// `Err` carries a user-facing description of the failure.
    pub result: Result<(), String>,
}

/// The visible state of one document's latest write.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub enum DocumentState {
    /// Nothing has been written or queued in this session.
    Idle,
    /// A newer payload is waiting for the writer.
    Pending,
    /// The latest write succeeded.
    Saved,
    /// The latest write failed, with the reason.
    Failed(String),
}

/// One document a flush could not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushFailure {
    pub document: Document,
    pub path: PathBuf,
    pub message: String,
}

/// What a flush wrote, and whether it finished in time.
#[derive(Debug, Clone, Default)]
pub struct FlushOutcome {
    pub written: Vec<PathBuf>,
    pub failures: Vec<FlushFailure>,
    /// `true` when the caller's deadline elapsed before the barrier completed.
    pub timed_out: bool,
}

impl FlushOutcome {
    /// Whether every job the barrier covered was written.
    pub fn is_success(&self) -> bool {
        !self.timed_out && self.failures.is_empty()
    }

    fn timed_out() -> Self {
        Self {
            written: Vec::new(),
            failures: Vec::new(),
            timed_out: true,
        }
    }
}

/// A barrier command. Barriers travel on their own channel: a flush must not
/// wait for room among the wake-ups, least of all during close.
#[derive(Debug)]
enum Barrier {
    /// The asynchronous flush, used by tests and the deadline wrapper.
    #[cfg(test)]
    Flush {
        jobs: Vec<WriteJob>,
        ack: Sender<FlushOutcome>,
    },
    FlushBlocking {
        jobs: Vec<WriteJob>,
        ack: std::sync::mpsc::SyncSender<FlushOutcome>,
    },
}

#[derive(Debug)]
enum Command {
    Work,
}

#[derive(Debug, Default)]
struct Pending {
    jobs: HashMap<Document, WriteJob>,
}

impl Pending {
    fn lock(pending: &Mutex<Self>) -> MutexGuard<'_, Self> {
        pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores `job` as the latest state of its document.
    ///
    /// Returns `true` when the document was not queued, so the caller knows a
    /// wake-up is needed. A replaced job keeps its document identity but takes
    /// its new generation as its write position.
    fn insert(&mut self, job: WriteJob) -> bool {
        self.jobs.insert(job.document.clone(), job).is_none()
    }

    /// Takes the earliest-scheduled job from one lane.
    ///
    /// `cache_only` selects the derived-metadata lane; the worker asks for a
    /// document first so index writes never run ahead of a save.
    fn take_next(&mut self, cache_only: bool) -> Option<WriteJob> {
        let document = self
            .jobs
            .iter()
            .filter(|(_, job)| job.document.is_cache_only() == cache_only)
            .min_by_key(|(_, job)| job.generation)
            .map(|(document, _)| document.clone())?;
        self.jobs.remove(&document)
    }

    /// Takes every queued job, earliest schedule first.
    fn take_all(&mut self) -> Vec<WriteJob> {
        let mut jobs: Vec<WriteJob> = self.jobs.drain().map(|(_, job)| job).collect();
        jobs.sort_by_key(|job| job.generation);
        jobs
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn contains(&self, document: &Document) -> bool {
        self.jobs.contains_key(document)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn len(&self) -> usize {
        self.jobs.len()
    }
}

struct Shared {
    pending: Mutex<Pending>,
    last: Mutex<HashMap<Document, WriteReport>>,
    generation: AtomicU64,
    /// Read through `write_count`, which tests use to prove coalescing.
    #[cfg_attr(not(test), allow(dead_code))]
    writes: AtomicUsize,
}

impl Shared {
    fn last_writes(&self) -> MutexGuard<'_, HashMap<Document, WriteReport>> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Inner {
    shared: Arc<Shared>,
    commands: Option<Sender<Command>>,
    barriers: Option<Sender<Barrier>>,
    reports: Sender<WriteReport>,
    report_receiver: Receiver<WriteReport>,
    executor: BackgroundExecutor,
    synchronous: bool,
}

/// The app's writer. Cloning shares the same worker and pending state.
#[derive(Clone)]
pub struct Persistence {
    inner: Arc<Inner>,
}

impl Persistence {
    /// Starts the single background worker on `executor`.
    pub fn background(executor: BackgroundExecutor) -> Self {
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending::default()),
            last: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(1),
            writes: AtomicUsize::new(0),
        });
        let (commands, command_receiver) = async_channel::bounded(COMMAND_QUEUE);
        let (barriers, barrier_receiver) = async_channel::unbounded();
        let (reports, report_receiver) = async_channel::unbounded();
        let worker_shared = shared.clone();
        let worker_reports = reports.clone();
        executor
            .spawn(async move {
                run_worker(
                    worker_shared,
                    command_receiver,
                    barrier_receiver,
                    worker_reports,
                )
                .await;
            })
            .detach();
        Self {
            inner: Arc::new(Inner {
                shared,
                commands: Some(commands),
                barriers: Some(barriers),
                reports,
                report_receiver,
                executor,
                synchronous: false,
            }),
        }
    }

    /// A writer that performs each write where it is scheduled. Only the test
    /// suite uses it, so tests that read a file after advancing a timer keep
    /// working without pumping the background executor.
    pub fn synchronous(executor: BackgroundExecutor) -> Self {
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending::default()),
            last: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(1),
            writes: AtomicUsize::new(0),
        });
        let (reports, report_receiver) = async_channel::unbounded();
        Self {
            inner: Arc::new(Inner {
                shared,
                commands: None,
                barriers: None,
                reports,
                report_receiver,
                executor,
                synchronous: true,
            }),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_synchronous(&self) -> bool {
        self.inner.synchronous
    }

    /// A receiver for every write result, in write order.
    pub fn report_receiver(&self) -> Receiver<WriteReport> {
        self.inner.report_receiver.clone()
    }

    /// The generation the next schedule will receive.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn next_generation(&self) -> u64 {
        self.inner.shared.generation.load(Ordering::SeqCst)
    }

    /// How many writes this writer performed, including synchronous ones.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn write_count(&self) -> usize {
        self.inner.shared.writes.load(Ordering::SeqCst)
    }

    /// Queues `payload` as the latest state of `document`.
    ///
    /// In the normal writer this only takes a lock and sends a wake-up; the
    /// encode and filesystem write happen on the worker.
    pub fn schedule(&self, document: Document, path: PathBuf, payload: DocumentPayload) {
        let generation = self.inner.shared.generation.fetch_add(1, Ordering::SeqCst);
        let job = WriteJob {
            document: document.clone(),
            generation,
            path,
            payload,
        };
        if self.inner.synchronous {
            let report = perform_write(&self.inner.shared, &job);
            self.record(report);
            return;
        }
        let first = Pending::lock(&self.inner.shared.pending).insert(job);
        if first {
            self.wake();
        }
    }

    /// Schedules a write and returns its result only in the test adapter.
    ///
    /// The synchronous adapter finishes inline, so a caller that projects a
    /// result without pumping tasks (the cookie jar) can use it directly. The
    /// report is still delivered; the background writer returns `None`.
    pub fn schedule_reporting(
        &self,
        document: Document,
        path: PathBuf,
        payload: DocumentPayload,
    ) -> Option<Result<(), String>> {
        if !self.inner.synchronous {
            self.schedule(document, path, payload);
            return None;
        }
        let generation = self.inner.shared.generation.fetch_add(1, Ordering::SeqCst);
        let job = WriteJob {
            document,
            generation,
            path,
            payload,
        };
        let report = perform_write(&self.inner.shared, &job);
        let result = report.result.clone();
        self.record(report);
        Some(result)
    }

    /// Queues a write and waits for it to finish.
    #[cfg(test)]
    pub fn flush(&self) -> gpui::Task<FlushOutcome> {
        if self.inner.synchronous {
            return gpui::Task::ready(FlushOutcome::default());
        }
        let jobs = Pending::lock(&self.inner.shared.pending).take_all();
        let Some(barriers) = self.inner.barriers.clone() else {
            return gpui::Task::ready(FlushOutcome::timed_out());
        };
        // Enqueue before returning: a caller's deadline must never drop a
        // barrier whose jobs already left the pending map.
        let (ack, outcome) = async_channel::bounded(1);
        if barriers.try_send(Barrier::Flush { jobs, ack }).is_err() {
            return gpui::Task::ready(FlushOutcome::timed_out());
        }
        self.inner.executor.spawn(async move {
            outcome
                .recv()
                .await
                .unwrap_or_else(|_| FlushOutcome::timed_out())
        })
    }

    /// [`Self::flush`] with a caller-side deadline.
    ///
    /// The deadline only bounds the wait: a timed-out flush keeps writing, and
    /// its reports still arrive.
    #[cfg(test)]
    pub fn flush_with_deadline(&self, deadline: Duration) -> gpui::Task<FlushOutcome> {
        if self.inner.synchronous {
            return gpui::Task::ready(FlushOutcome::default());
        }
        let flush = self.flush();
        if deadline.is_zero() {
            // The barrier is already queued; a zero deadline never waits.
            return gpui::Task::ready(FlushOutcome::timed_out());
        }
        let timer = self.inner.executor.timer(deadline);
        self.inner.executor.spawn(async move {
            let mut flush = pin!(flush);
            let mut timer = pin!(timer);
            poll_fn(move |cx| {
                if let Poll::Ready(outcome) = flush.as_mut().poll(cx) {
                    return Poll::Ready(outcome);
                }
                if timer.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(FlushOutcome::timed_out());
                }
                Poll::Pending
            })
            .await
        })
    }

    /// [`Self::flush`] for a synchronous caller such as window close.
    ///
    /// The barrier travels on its own unbounded channel. When the deadline
    /// elapses the caller gets a timed-out outcome and the worker keeps going.
    pub fn flush_blocking(&self, deadline: Duration) -> FlushOutcome {
        if self.inner.synchronous {
            return FlushOutcome::default();
        }
        let jobs = Pending::lock(&self.inner.shared.pending).take_all();
        let Some(barriers) = self.inner.barriers.clone() else {
            return FlushOutcome::timed_out();
        };
        let (ack, outcome) = std::sync::mpsc::sync_channel(1);
        if barriers
            .try_send(Barrier::FlushBlocking { jobs, ack })
            .is_err()
        {
            return FlushOutcome::timed_out();
        }
        outcome
            .recv_timeout(deadline)
            .unwrap_or_else(|_| FlushOutcome::timed_out())
    }

    /// The visible state of `document`'s latest write.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn document_state(&self, document: &Document) -> DocumentState {
        if Pending::lock(&self.inner.shared.pending).contains(document) {
            return DocumentState::Pending;
        }
        match self.inner.shared.last_writes().get(document) {
            Some(report) => match &report.result {
                Ok(()) => DocumentState::Saved,
                Err(message) => DocumentState::Failed(message.clone()),
            },
            None => DocumentState::Idle,
        }
    }

    /// Whether any document has a newer payload waiting.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_pending(&self) -> bool {
        Pending::lock(&self.inner.shared.pending).len() > 0
    }

    fn wake(&self) {
        let Some(commands) = self.inner.commands.clone() else {
            return;
        };
        match commands.try_send(Command::Work) {
            Ok(()) => {}
            Err(TrySendError::Full(command)) => {
                // The worker is behind. Wait for room off the UI thread; the
                // pending state already holds the latest payload.
                let executor = self.inner.executor.clone();
                executor
                    .spawn(async move {
                        let _ = commands.send(command).await;
                    })
                    .detach();
            }
            Err(TrySendError::Closed(_)) => {}
        }
    }

    fn record(&self, report: WriteReport) {
        self.inner
            .shared
            .last_writes()
            .insert(report.document.clone(), report.clone());
        let _ = self.inner.reports.try_send(report);
    }
}

async fn run_worker(
    shared: Arc<Shared>,
    commands: Receiver<Command>,
    barriers: Receiver<Barrier>,
    reports: Sender<WriteReport>,
) {
    loop {
        let Some(next) = next_work(&commands, &barriers).await else {
            break;
        };
        match next {
            Next::Command(Command::Work) => {
                let document = Pending::lock(&shared.pending).take_next(false);
                if let Some(job) = document {
                    let report = perform_write(&shared, &job);
                    deliver(&shared, &reports, report).await;
                    continue;
                }
                // No document is waiting, so spend this wake-up on a bounded
                // batch of derived index writes. One wake-up remains queued per
                // cache-only document, so a batch that stops early resumes on
                // the next turn without eating into a document's slot.
                for _ in 0..CACHE_ONLY_BATCH {
                    let Some(job) = Pending::lock(&shared.pending).take_next(true) else {
                        break;
                    };
                    let report = perform_write(&shared, &job);
                    deliver(&shared, &reports, report).await;
                }
            }
            #[cfg(test)]
            Next::Barrier(Barrier::Flush { jobs, ack }) => {
                let outcome = run_flush(&shared, &reports, jobs).await;
                let _ = ack.send(outcome).await;
            }
            Next::Barrier(Barrier::FlushBlocking { jobs, ack }) => {
                let outcome = run_flush(&shared, &reports, jobs).await;
                let _ = ack.try_send(outcome);
            }
        }
    }
}

enum Next {
    Command(Command),
    Barrier(Barrier),
}

/// Waits for either a wake-up or a barrier, preferring barriers so a close-time
/// flush is never starved by autosaves.
async fn next_work(commands: &Receiver<Command>, barriers: &Receiver<Barrier>) -> Option<Next> {
    let mut command = pin!(commands.recv());
    let mut barrier = pin!(barriers.recv());
    poll_fn(move |cx| {
        if let Poll::Ready(result) = barrier.as_mut().poll(cx) {
            return match result {
                Ok(barrier) => Poll::Ready(Some(Next::Barrier(barrier))),
                Err(_) => Poll::Ready(None),
            };
        }
        if let Poll::Ready(result) = command.as_mut().poll(cx) {
            return match result {
                Ok(command) => Poll::Ready(Some(Next::Command(command))),
                Err(_) => Poll::Ready(None),
            };
        }
        Poll::Pending
    })
    .await
}

async fn run_flush(
    shared: &Shared,
    reports: &Sender<WriteReport>,
    jobs: Vec<WriteJob>,
) -> FlushOutcome {
    let mut outcome = FlushOutcome::default();
    for job in jobs {
        let path = job.path.clone();
        let report = perform_write(shared, &job);
        let succeeded = report.result.is_ok();
        if let Err(message) = &report.result {
            outcome.failures.push(FlushFailure {
                document: job.document.clone(),
                path: path.clone(),
                message: message.clone(),
            });
        }
        deliver(shared, reports, report).await;
        if succeeded {
            outcome.written.push(path);
        }
    }
    outcome
}

async fn deliver(shared: &Shared, reports: &Sender<WriteReport>, report: WriteReport) {
    shared
        .last_writes()
        .insert(report.document.clone(), report.clone());
    let _ = reports.send(report).await;
}

/// Encodes and writes one job. Runs only on the worker in the normal writer.
fn perform_write(shared: &Shared, job: &WriteJob) -> WriteReport {
    shared.writes.fetch_add(1, Ordering::SeqCst);
    let result = write_payload(&job.path, &job.payload);
    WriteReport {
        document: job.document.clone(),
        generation: job.generation,
        path: job.path.clone(),
        result,
    }
}

fn write_payload(path: &Path, payload: &DocumentPayload) -> Result<(), String> {
    // The index is not encoded from a payload: the worker snapshots the store's
    // in-memory state now, after the request job ahead of it has landed, and
    // reads each stale fingerprint from the saved file.
    if let DocumentPayload::RequestIndex(write) = payload {
        return write
            .store
            .write_index_snapshot(&write.slug)
            .map_err(|error| error.to_string());
    }
    if let DocumentPayload::Cookies(CookieWrite::Remove { .. }) = payload {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("could not remove the cookie file: {error}")),
        };
    }
    let store = JsonStore::at(path);
    let bytes = match payload {
        DocumentPayload::Preferences(value) => store.encode(value),
        DocumentPayload::Recents(value) => store.encode(value),
        DocumentPayload::Session(value) => store.encode(value),
        DocumentPayload::Workspace(value) => store.encode_workspace(value),
        DocumentPayload::Collection(value) => store.encode(value.as_ref()),
        DocumentPayload::Environment(value) => store.encode_environment(value.as_ref()),
        DocumentPayload::Request(value) => store.encode(value.as_ref()),
        DocumentPayload::RequestIndex(_) => unreachable!("request index writes return above"),
        DocumentPayload::HistoryEntry(value) => store.encode(value.as_ref()),
        DocumentPayload::Cookies(write) => {
            write.encode().map_err(|message| StorageError::Serialize {
                path: path.to_path_buf(),
                message,
            })
        }
    }
    .map_err(|error| error.to_string())?;
    store
        .write_encoded(&bytes)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn background(cx: &mut gpui::TestAppContext) -> Persistence {
        Persistence::background(cx.background_executor.clone())
    }

    #[gpui::test]
    async fn three_schedules_leave_only_the_latest_state_on_disk(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("workspace.json");
        let persistence = background(cx);
        let document = Document::Workspace;

        for value in 0..3 {
            persistence.schedule(
                document.clone(),
                path.clone(),
                DocumentPayload::Workspace(Workspace::new(format!("workspace-{value}"))),
            );
        }
        assert!(persistence.has_pending(), "the write is queued");

        let outcome = persistence.flush().await;
        assert!(outcome.is_success(), "{outcome:?}");
        let written = std::fs::read_to_string(&path).expect("read workspace");
        let loaded: serde_json::Value = serde_json::from_str(&written).expect("parse workspace");
        assert_eq!(loaded["name"], "workspace-2", "the third state won");
        assert_eq!(persistence.write_count(), 1, "the first two were coalesced");
    }

    #[gpui::test]
    async fn scheduling_does_not_touch_the_filesystem_until_the_worker_runs(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("preferences.json");
        let persistence = background(cx);

        persistence.schedule(
            Document::Preferences,
            path.clone(),
            DocumentPayload::Preferences(Preferences::default()),
        );

        assert!(!path.exists(), "the UI thread only queued the payload");
        persistence.flush().await;
        assert!(path.is_file(), "the worker wrote it");
    }

    #[gpui::test]
    async fn a_flush_covers_jobs_queued_before_it_not_after(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let before = dir.path().join("before.json");
        let after = dir.path().join("after.json");
        let persistence = background(cx);

        persistence.schedule(
            Document::Preferences,
            before.clone(),
            DocumentPayload::Preferences(Preferences::default()),
        );
        let flush = persistence.flush();
        persistence.schedule(
            Document::Recents,
            after.clone(),
            DocumentPayload::Recents(RecentWorkspaces::default()),
        );

        let outcome = flush.await;
        assert!(outcome.is_success(), "{outcome:?}");
        assert_eq!(outcome.written, vec![before.clone()]);
        assert!(before.is_file());

        let outcome = persistence.flush().await;
        assert!(outcome.is_success(), "{outcome:?}");
        assert!(
            after.is_file(),
            "the second flush covers the job queued after the first"
        );
    }

    #[gpui::test]
    async fn a_finished_flush_lets_a_dependent_read_see_the_write(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("recents.json");
        let persistence = background(cx);
        let mut recents = RecentWorkspaces::default();
        recents.record(dir.path());

        persistence.schedule(
            Document::Recents,
            path.clone(),
            DocumentPayload::Recents(recents.clone()),
        );
        let outcome = persistence.flush().await;

        assert!(outcome.is_success(), "{outcome:?}");
        let loaded = JsonStore::at(&path)
            .load::<RecentWorkspaces>()
            .expect("load")
            .into_loaded()
            .expect("written");
        assert_eq!(loaded, recents);
    }

    #[gpui::test]
    async fn a_flush_deadline_returns_without_cancelling_the_write(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("session.json");
        let persistence = background(cx);
        persistence.schedule(
            Document::Session,
            path.clone(),
            DocumentPayload::Preferences(Preferences::default()),
        );

        let outcome = persistence.flush_with_deadline(Duration::ZERO).await;
        assert!(outcome.timed_out, "{outcome:?}");

        // The barrier remains queued; a later flush waits for it and the
        // worker still writes.
        let outcome = persistence.flush().await;
        assert!(outcome.is_success(), "{outcome:?}");
        assert!(path.is_file());
    }

    #[gpui::test]
    async fn reports_name_the_document_and_generation(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("workspace.json");
        let persistence = background(cx);
        let generation = persistence.next_generation();
        let reports = persistence.report_receiver();

        persistence.schedule(
            Document::Workspace,
            path.clone(),
            DocumentPayload::Workspace(Workspace::new("reported")),
        );
        persistence.flush().await;

        let report = reports.recv().await.expect("report");
        assert_eq!(report.document, Document::Workspace);
        assert_eq!(report.generation, generation);
        assert_eq!(report.path, path);
        assert!(report.result.is_ok());
        assert_eq!(
            persistence.document_state(&Document::Workspace),
            DocumentState::Saved
        );
    }

    #[gpui::test]
    async fn reports_project_pending_success_and_failure_without_reading_the_file(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("dir");
        let good = dir.path().join("preferences.json");
        let persistence = background(cx);

        persistence.schedule(
            Document::Preferences,
            good.clone(),
            DocumentPayload::Preferences(Preferences::default()),
        );
        assert_eq!(
            persistence.document_state(&Document::Preferences),
            DocumentState::Pending,
            "a queued document is pending before the worker runs"
        );

        let outcome = persistence.flush().await;
        assert!(outcome.is_success(), "{outcome:?}");
        assert_eq!(
            persistence.document_state(&Document::Preferences),
            DocumentState::Saved
        );

        // A parent that is a file makes the write fail after encoding.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").expect("blocker");
        persistence.schedule(
            Document::Recents,
            blocker.join("recents.json"),
            DocumentPayload::Recents(RecentWorkspaces::default()),
        );
        assert_eq!(
            persistence.document_state(&Document::Recents),
            DocumentState::Pending
        );
        let outcome = persistence.flush().await;
        assert!(!outcome.is_success(), "{outcome:?}");
        assert!(matches!(
            persistence.document_state(&Document::Recents),
            DocumentState::Failed(message) if !message.is_empty()
        ));
    }

    #[gpui::test]
    async fn a_blocking_flush_reports_a_deadline_instead_of_waiting(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("session.json");
        let persistence = background(cx);
        persistence.schedule(
            Document::Session,
            path.clone(),
            DocumentPayload::Preferences(Preferences::default()),
        );

        let outcome = persistence.flush_blocking(Duration::ZERO);
        assert!(outcome.timed_out, "{outcome:?}");
        assert!(
            !path.exists(),
            "the caller returns before the worker can write"
        );

        // Returning on the deadline does not lose the queued job.
        let outcome = persistence.flush().await;
        assert!(outcome.is_success(), "{outcome:?}");
        assert!(path.is_file());
    }

    #[gpui::test]
    async fn the_synchronous_writer_reports_without_a_worker(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("preferences.json");
        let persistence = Persistence::synchronous(cx.background_executor.clone());
        assert!(persistence.is_synchronous());

        persistence.schedule(
            Document::Preferences,
            path.clone(),
            DocumentPayload::Preferences(Preferences::default()),
        );

        assert!(path.is_file(), "the synchronous writer already wrote it");
        assert!(!persistence.has_pending());
        assert_eq!(
            persistence.document_state(&Document::Preferences),
            DocumentState::Saved
        );
        assert!(persistence.flush().await.is_success());
    }

    #[gpui::test]
    async fn rapid_index_schedules_for_one_collection_coalesce(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        let path = dir.path().join("index.json");
        let persistence = background(cx);

        for _ in 0..3 {
            persistence.schedule(
                Document::RequestIndex {
                    slug: "demo".to_owned(),
                },
                path.clone(),
                DocumentPayload::RequestIndex(RequestIndexWrite {
                    store: store.clone(),
                    slug: "demo".to_owned(),
                }),
            );
        }
        assert_eq!(persistence.write_count(), 0, "scheduling only queues");

        let outcome = persistence.flush().await;

        assert!(outcome.is_success(), "{outcome:?}");
        assert_eq!(persistence.write_count(), 1, "the burst coalesced");
    }

    #[gpui::test]
    async fn a_document_job_runs_before_a_queued_index_job(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        let persistence = background(cx);
        let reports = persistence.report_receiver();

        // The index job is queued first, as at startup; a save that arrives
        // afterwards must still be written first.
        persistence.schedule(
            Document::RequestIndex {
                slug: "demo".to_owned(),
            },
            dir.path().join("index.json"),
            DocumentPayload::RequestIndex(RequestIndexWrite {
                store,
                slug: "demo".to_owned(),
            }),
        );
        persistence.schedule(
            Document::Preferences,
            dir.path().join("preferences.json"),
            DocumentPayload::Preferences(Preferences::default()),
        );

        cx.run_until_parked();

        let first = reports.try_recv().expect("first report");
        let second = reports.try_recv().expect("second report");
        assert_eq!(
            first.document,
            Document::Preferences,
            "the document job goes first"
        );
        assert!(second.document.is_cache_only());
        assert_eq!(persistence.write_count(), 2);
    }

    #[test]
    fn the_pending_queue_prefers_document_jobs_over_derived_ones() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        let mut pending = Pending::default();
        for (generation, slug) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
            pending.insert(WriteJob {
                document: Document::RequestIndex {
                    slug: slug.to_owned(),
                },
                generation: generation as u64,
                path: dir.path().join("index.json"),
                payload: DocumentPayload::RequestIndex(RequestIndexWrite {
                    store: store.clone(),
                    slug: slug.to_owned(),
                }),
            });
        }
        pending.insert(WriteJob {
            document: Document::Preferences,
            generation: 5,
            path: dir.path().join("preferences.json"),
            payload: DocumentPayload::Preferences(Preferences::default()),
        });

        assert_eq!(
            pending.take_next(false).map(|job| job.document),
            Some(Document::Preferences),
            "a document job outranks an earlier index job"
        );
        assert!(
            pending.take_next(false).is_none(),
            "the index lane is not served by the document lane"
        );
        let mut derived = Vec::new();
        while let Some(job) = pending.take_next(true) {
            derived.push(job.document);
        }
        assert_eq!(derived.len(), 5, "every derived job remains queueable");
        assert!(
            matches!(derived.first(), Some(Document::RequestIndex { slug }) if slug == "a"),
            "the derived lane keeps its schedule order"
        );
    }

    #[test]
    fn writes_are_ordered_by_their_latest_schedule() {
        let dir = tempfile::tempdir().expect("dir");
        let mut pending = Pending::default();
        // The payloads do not matter here; only the schedule order does.
        let job = |document: Document, generation: u64, name: &str| WriteJob {
            document,
            generation,
            path: dir.path().join(name),
            payload: DocumentPayload::Preferences(Preferences::default()),
        };
        let request = Document::Request {
            slug: "demo".to_owned(),
            id: RequestId::new(),
        };
        let entry = Document::HistoryEntry {
            id: HistoryId::new(),
        };

        // The request save queued before the run finished stays ahead of the
        // entry; the session capture rescheduled after it follows the entry.
        pending.insert(job(request.clone(), 0, "request.json"));
        pending.insert(job(Document::Session, 1, "session.json"));
        pending.insert(job(entry.clone(), 2, "history.json"));
        pending.insert(job(Document::Session, 3, "session.json"));

        assert_eq!(
            pending.take_next(false).map(|job| job.document),
            Some(request),
            "a document queued before the entry is written first"
        );
        assert_eq!(
            pending.take_next(false).map(|job| job.document),
            Some(entry),
            "the history entry follows the writes it depends on"
        );
        assert_eq!(
            pending.take_next(false).map(|job| job.document),
            Some(Document::Session),
            "the session write that references the entry follows it"
        );
    }

    #[test]
    fn a_flush_writes_jobs_in_schedule_order() {
        let dir = tempfile::tempdir().expect("dir");
        let mut pending = Pending::default();
        for (generation, document) in [
            Document::Recents,
            Document::Preferences,
            Document::Workspace,
        ]
        .into_iter()
        .enumerate()
        {
            pending.insert(WriteJob {
                document,
                generation: generation as u64,
                path: dir.path().join(format!("{generation}.json")),
                payload: DocumentPayload::Preferences(Preferences::default()),
            });
        }

        let generations: Vec<u64> = pending
            .take_all()
            .into_iter()
            .map(|job| job.generation)
            .collect();
        assert_eq!(generations, vec![0, 1, 2]);
    }

    trait Loaded<T> {
        fn into_loaded(self) -> Option<T>;
    }

    impl<T> Loaded<T> for posthaste_core::storage::LoadOutcome<T> {
        fn into_loaded(self) -> Option<T> {
            match self {
                posthaste_core::storage::LoadOutcome::Absent => None,
                posthaste_core::storage::LoadOutcome::Loaded(value) => Some(value),
            }
        }
    }
}
