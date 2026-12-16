//! File-based workspace storage.
//!
//! A workspace is a directory of plain JSON files:
//!
//! ```text
//! <workspace>/
//!   workspace.json
//!   collections/
//!     <slug>/
//!       collection.json          # metadata + flat folder list
//!       requests/
//!         <uuid>.json            # optional `folder_id` reference
//!   environments/
//!     <slug>.json
//!   .gitattributes
//!   .gitignore
//! ```
//!
//! The layout is meant to be committed, and the two dotfiles keep a checkout
//! byte-stable across platforms. Files attached to a request are recorded where
//! the user keeps them: one inside the workspace is recorded by its
//! workspace-relative path and travels with the checkout, while one outside it
//! is recorded by its absolute path and stays in place. Bootstrap writes a dotfile only when it is absent and never runs
//! git.
//!
//! A collection's folders are stored as a flat list inside `collection.json`.
//! Each entry has a stable UUID identifier, a display name, and an optional
//! parent identifier; a request document records the identifier of the folder
//! it belongs to, or omits the field at the collection root. Renaming or moving
//! a folder therefore rewrites one small document, and no file or directory is
//! ever renamed because of a folder or request move. A collection with no
//! folders omits the list entirely, so its file is byte-identical to a
//! pre-folder document.
//!
//! Reads are tolerant: a file that cannot be parsed, or that declares a newer
//! `schema_version`, is reported through [`StorageIssue`] and skipped without
//! being modified. The root `workspace.json` is the exception: it is renamed to
//! `workspace.json.corrupt-<unix-millis>` before a default workspace replaces
//! it, so the damaged bytes are never overwritten.
//!
//! Writes are atomic against process interruption: the document is serialized
//! first, written to a temporary file in the destination directory, then renamed
//! over the destination. An interrupted write therefore leaves either the
//! previous file or the new file, never partial content.
//!
//! Atomicity here is rename-based only. Nothing is flushed to the device and no
//! directory is synced, so a power loss or an operating-system crash can still
//! lose or truncate the newest write. Adding that barrier would cost a
//! `sync_all` per autosave, and this storage model does not need it: a missing
//! or truncated document loads tolerantly and is re-written by the next save.
//! Power-loss durability is therefore not claimed, and no documentation or API
//! here should promise it.
//!
//! Request metadata used by the sidebar is cached outside the workspace, at
//! `<platform cache>/Posthaste/index/<workspace-key>/<collection-id>.json`, where
//! `workspace-key` is a UUID v5 of the canonicalized workspace root. The cache
//! never contains user-authored data that is not also in a request document:
//! deleting it only makes the next startup read every request file.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::hash::Hasher;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::model::{
    Collection, Environment, FileFingerprint, Folder, FolderId, HttpMethod, RequestId,
    RequestProtocol, RequestSpec, RequestSummary, SCHEMA_VERSION, Workspace,
};
use crate::paths;
use crate::secrets::{Secrets, SecretsStore};
use crate::url_query::join_url_query;

/// Directory name used when no workspace name can be derived from a file.
pub const DEFAULT_WORKSPACE_NAME: &str = "My Workspace";
/// Maximum number of characters in a generated collection slug.
pub const MAX_SLUG_CHARS: usize = 48;

const WORKSPACE_FILE: &str = "workspace.json";
/// Marker inserted before the timestamp of a preserved damaged document.
const QUARANTINE_MARKER: &str = ".corrupt-";
const COLLECTION_FILE: &str = "collection.json";
const COLLECTIONS_DIR: &str = "collections";
const REQUESTS_DIR: &str = "requests";
const ENVIRONMENTS_DIR: &str = "environments";

/// Root file that pins line endings for every checkout of a versioned
/// workspace.
const GITATTRIBUTES_FILE: &str = ".gitattributes";
/// Root file that hides residue and operating-system metadata from git.
const GITIGNORE_FILE: &str = ".gitignore";

/// Every document is written with `\n`; this keeps a checkout on a platform
/// with another line-ending default from rewriting them.
pub const GITATTRIBUTES_CONTENT: &str = "* text=auto eol=lf\n";

/// The app's own transients plus metadata files the platforms drop in.
pub const GITIGNORE_CONTENT: &str = ".posthaste-tmp\nhistory/\nThumbs.db\n.DS_Store\n";

/// Extension of every workspace document written by this build.
pub(crate) const DOCUMENT_EXTENSION: &str = "json";

/// Version of the derived request index. Independent of the document schema.
///
/// Version 2 stores the composed URL, so searching a query parameter works
/// before the request file is read. Version 1 entries hold the base URL only;
/// they are rebuilt once after the upgrade.
const INDEX_VERSION: u32 = 2;
/// Directory below the platform cache directory used for derived indexes.
const CACHE_INDEX_DIR: &str = "index";
/// Namespace for the UUID v5 workspace key.
const WORKSPACE_KEY_NAMESPACE: Uuid = Uuid::from_u128(0x6ba7b810_9dad_11d1_80b4_00c04fd430c8);

/// A workspace-level failure that prevents loading or saving.
#[derive(Debug, Error)]
pub enum StorageError {
    /// No platform data directory is available and no override was set.
    #[error(
        "cannot determine the user data directory; set POSTHASTE_WORKSPACE to a workspace path"
    )]
    NoDataDir,
    /// A filesystem operation failed.
    #[error("{path}: {message}")]
    Io { path: PathBuf, message: String },
    /// A file could not be parsed in its container format.
    #[error("{path}: invalid {format}: {message}")]
    Parse {
        path: PathBuf,
        format: &'static str,
        message: String,
    },
    /// A document was written by a newer version of Posthaste.
    #[error("{path}: schema_version {found} is newer than supported version {supported}")]
    UnsupportedSchema {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
    /// A document or path is structurally invalid.
    #[error("{path}: {reason}")]
    InvalidEntry { path: PathBuf, reason: String },
    /// A document could not be serialized.
    #[error("{path}: cannot serialize JSON: {message}")]
    Serialize { path: PathBuf, message: String },
}

impl StorageError {
    /// The file or directory this error refers to, when there is one.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::NoDataDir => None,
            Self::Io { path, .. }
            | Self::Parse { path, .. }
            | Self::UnsupportedSchema { path, .. }
            | Self::InvalidEntry { path, .. }
            | Self::Serialize { path, .. } => Some(path),
        }
    }

    /// The error detail without the path prefix.
    pub fn detail(&self) -> String {
        match self {
            Self::NoDataDir => {
                "cannot determine the user data directory; set POSTHASTE_WORKSPACE to a workspace path"
                    .into()
            }
            Self::Io { message, .. } => message.clone(),
            Self::Parse {
                format, message, ..
            } => format!("invalid {format}: {message}"),
            Self::UnsupportedSchema {
                found, supported, ..
            } => format!("schema_version {found} is newer than supported version {supported}"),
            Self::InvalidEntry { reason, .. } => reason.clone(),
            Self::Serialize { message, .. } => format!("cannot serialize JSON: {message}"),
        }
    }
}

/// A non-fatal problem with one file, reported while loading a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageIssue {
    /// Path of the affected file or directory.
    pub path: PathBuf,
    /// Human-readable explanation.
    pub message: String,
}

/// The outcome of writing one or more documents.
///
/// A save names every document it wrote and every document it could not write.
/// A non-empty [`Self::failures`] list is a partial failure; callers decide how
/// visible it should be. There is no separate channel that is always empty.
#[derive(Debug, Default)]
pub struct SaveReport {
    /// Documents replaced on disk, in the order they were written.
    pub written: Vec<PathBuf>,
    /// Documents that were not written, with the reason.
    pub failures: Vec<SaveFailure>,
}

/// One document a save could not write.
#[derive(Debug)]
pub struct SaveFailure {
    /// Path of the document that was not written.
    pub path: PathBuf,
    /// Why the write failed.
    pub error: StorageError,
}

impl SaveReport {
    /// A report for one document that was written.
    pub fn written(path: PathBuf) -> Self {
        Self {
            written: vec![path],
            failures: Vec::new(),
        }
    }

    /// Records the outcome of another save in this report.
    pub fn append(&mut self, other: Self) {
        self.written.extend(other.written);
        self.failures.extend(other.failures);
    }

    /// Records one document's outcome, naming `fallback` when the error does
    /// not carry a path of its own.
    fn absorb(&mut self, result: Result<Self, StorageError>, fallback: PathBuf) {
        match result {
            Ok(report) => self.append(report),
            Err(error) => {
                let path = error.path().unwrap_or(&fallback).to_path_buf();
                self.failures.push(SaveFailure { path, error });
            }
        }
    }

    /// Whether every requested document was written.
    pub fn is_success(&self) -> bool {
        self.failures.is_empty()
    }

    /// The failed documents as load-style issues, for display.
    pub fn into_issues(self) -> Vec<StorageIssue> {
        self.failures
            .into_iter()
            .map(|failure| StorageIssue {
                path: failure.path,
                message: failure.error.detail(),
            })
            .collect()
    }
}

impl StorageIssue {
    pub(crate) fn from_error(error: &StorageError) -> Option<Self> {
        Some(Self {
            path: error.path()?.to_path_buf(),
            message: error.detail(),
        })
    }
}

impl fmt::Display for StorageIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// A request known to the session.
///
/// Only [`RequestEntry::Loaded`] carries the full document. Code that writes a
/// request therefore cannot accidentally rewrite an unloaded entry: the save
/// path requires a [`RequestSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestEntry {
    /// The complete document was read during this session.
    Loaded(Box<RequestSpec>),
    /// Metadata came from the cache index; the document is still unread.
    Unloaded {
        /// Fields needed to render and find the request.
        summary: RequestSummary,
        /// Identifies the file the summary describes.
        fingerprint: FileFingerprint,
    },
}

impl RequestEntry {
    /// The request identifier, which is also its filename stem.
    pub fn id(&self) -> RequestId {
        match self {
            Self::Loaded(request) => request.id,
            Self::Unloaded { summary, .. } => summary.id,
        }
    }

    /// The display name.
    pub fn name(&self) -> &str {
        match self {
            Self::Loaded(request) => &request.name,
            Self::Unloaded { summary, .. } => &summary.name,
        }
    }

    /// The HTTP method.
    pub fn method(&self) -> HttpMethod {
        match self {
            Self::Loaded(request) => request.method,
            Self::Unloaded { summary, .. } => summary.method,
        }
    }

    /// The request protocol.
    pub fn protocol(&self) -> RequestProtocol {
        match self {
            Self::Loaded(request) => request.protocol,
            Self::Unloaded { summary, .. } => summary.protocol,
        }
    }

    /// The stored URL, before variable resolution.
    ///
    /// A loaded request stores only its base URL; use [`Self::search_url`] for
    /// the text a search should match.
    pub fn url(&self) -> &str {
        match self {
            Self::Loaded(request) => &request.url,
            Self::Unloaded { summary, .. } => &summary.url,
        }
    }

    /// The URL a search matches: the base with its enabled query rows composed
    /// on, which is also what the cached summary of an unloaded request holds.
    pub fn search_url(&self) -> Cow<'_, str> {
        match self {
            Self::Loaded(request) if !request.query.is_empty() => {
                Cow::Owned(join_url_query(&request.url, &request.query))
            }
            Self::Loaded(request) => Cow::Borrowed(&request.url),
            Self::Unloaded { summary, .. } => Cow::Borrowed(&summary.url),
        }
    }

    /// The folder reference, or `None` at the collection root.
    pub fn folder_id(&self) -> Option<FolderId> {
        match self {
            Self::Loaded(request) => request.folder_id,
            Self::Unloaded { summary, .. } => summary.folder_id,
        }
    }

    /// The full document, when it has been loaded.
    pub fn spec(&self) -> Option<&RequestSpec> {
        match self {
            Self::Loaded(request) => Some(request),
            Self::Unloaded { .. } => None,
        }
    }

    /// The full document for mutation, when it has been loaded.
    pub fn spec_mut(&mut self) -> Option<&mut RequestSpec> {
        match self {
            Self::Loaded(request) => Some(request),
            Self::Unloaded { .. } => None,
        }
    }

    /// Changes only the folder reference, keeping an unloaded entry unloaded.
    pub fn set_folder_id(&mut self, folder_id: Option<FolderId>) {
        match self {
            Self::Loaded(request) => request.folder_id = folder_id,
            Self::Unloaded { summary, .. } => summary.folder_id = folder_id,
        }
    }
}

/// A collection and its request entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedCollection {
    /// Collection metadata; `collection.id` is the directory slug.
    pub collection: Collection,
    /// Requests sorted by display name, then id. Entries may be unloaded.
    pub requests: Vec<RequestEntry>,
}

impl LoadedCollection {
    /// The collection's folder registry.
    pub fn folders(&self) -> &[Folder] {
        &self.collection.folders
    }

    /// The folder entry with `id`, if this collection has one.
    pub fn folder(&self, id: FolderId) -> Option<&Folder> {
        self.collection.folder(id)
    }

    /// Direct child folders of `parent_id`, ordered by lowercase display name
    /// and then identifier. `None` selects the collection root.
    pub fn folder_children(&self, parent_id: Option<FolderId>) -> Vec<&Folder> {
        let mut children: Vec<&Folder> = self
            .collection
            .folders
            .iter()
            .filter(|folder| folder.parent_id == parent_id)
            .collect();
        children.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        children
    }

    /// Requests directly inside `parent_id`, ordered by lowercase display name
    /// and then identifier. `None` selects the collection root.
    pub fn folder_requests(&self, parent_id: Option<FolderId>) -> Vec<&RequestEntry> {
        let mut requests: Vec<&RequestEntry> = self
            .requests
            .iter()
            .filter(|request| request.folder_id() == parent_id)
            .collect();
        requests.sort_by(|a, b| {
            a.name()
                .to_lowercase()
                .cmp(&b.name().to_lowercase())
                .then_with(|| a.id().cmp(&b.id()))
        });
        requests
    }

    /// `id` and every folder below it, depth first in sibling order. Empty
    /// when the folder is not part of this collection.
    pub fn folder_subtree_ids(&self, id: FolderId) -> Vec<FolderId> {
        if self.folder(id).is_none() {
            return Vec::new();
        }
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![id];
        while let Some(current) = stack.pop() {
            if !seen.insert(current) {
                continue;
            }
            ids.push(current);
            for child in self.folder_children(Some(current)).into_iter().rev() {
                stack.push(child.id);
            }
        }
        ids
    }

    /// Ancestors of `id`, outermost first, excluding `id` itself. Empty for a
    /// root folder or an unknown identifier.
    pub fn folder_ancestors(&self, id: FolderId) -> Vec<FolderId> {
        let mut ancestors = Vec::new();
        let mut seen = HashSet::from([id]);
        let mut current = self.folder(id).and_then(|folder| folder.parent_id);
        while let Some(folder_id) = current {
            if !seen.insert(folder_id) {
                break;
            }
            ancestors.push(folder_id);
            current = self.folder(folder_id).and_then(|folder| folder.parent_id);
        }
        ancestors.reverse();
        ancestors
    }

    /// Number of requests in `id` and every folder below it.
    pub fn folder_request_count(&self, id: FolderId) -> usize {
        let subtree: HashSet<FolderId> = self.folder_subtree_ids(id).into_iter().collect();
        if subtree.is_empty() {
            return 0;
        }
        self.requests
            .iter()
            .filter(|request| {
                request
                    .folder_id()
                    .is_some_and(|folder_id| subtree.contains(&folder_id))
            })
            .count()
    }
}

/// An environment and the slug of its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedEnvironment {
    /// The environment; `slug` is the filename stem.
    pub slug: String,
    /// Environment metadata and variables.
    pub environment: Environment,
}

/// The result of loading a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedWorkspace {
    /// Workspace metadata.
    pub workspace: Workspace,
    /// Collections sorted by `order`, then display name.
    pub collections: Vec<LoadedCollection>,
    /// Environments sorted by display name, then slug.
    pub environments: Vec<LoadedEnvironment>,
    /// Per-file problems; the affected entries are absent from the lists above.
    pub issues: Vec<StorageIssue>,
    /// Whether the loaded documents predate private markers or a stable
    /// identity, so the one-time migration still has to rewrite them.
    pub needs_migration: bool,
    /// What the one-time migration did during this load.
    pub migration: MigrationReport,
}

/// The result of a read-only structure load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedStructure {
    /// Collections sorted like a startup load's: by `order`, then lowercased
    /// display name, then identifier.
    pub collections: Vec<LoadedCollection>,
    /// Per-file problems; the affected entries are absent from `collections`.
    pub issues: Vec<StorageIssue>,
}

/// How much of the workspace a load may touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadScope {
    /// Startup: atomic-write residue is removed and a missing `requests/`
    /// directory is created.
    Startup,
    /// Structure reload: read-only. Residue is skipped and left in place, and
    /// a missing `requests/` directory stays missing.
    Structure,
}

/// What this load's one-time migration did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Whether legacy documents were found and migration was started.
    pub attempted: bool,
    /// Why migration did not finish, when it did not. The workspace documents
    /// are left untouched in that case and the next save retries.
    pub failure: Option<StorageIssue>,
}

impl MigrationReport {
    /// Whether migration ran and finished.
    pub fn succeeded(&self) -> bool {
        self.attempted && self.failure.is_none()
    }
}

/// The structural state of a workspace's `collections/` directory.
///
/// One entry per collection directory, keyed by directory name. Only metadata
/// is captured — never a request document — so a caller can compare the
/// signature cheaply and decide whether anything structural changed. The set
/// of request document names is fingerprinted alongside the directory stamp,
/// and editing a request's contents changes neither, so an in-place edit
/// leaves the signature alone.
pub type StructureSignature = BTreeMap<String, CollectionStructure>;

/// The metadata stamps of one collection directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionStructure {
    /// `collection.json` size and modification time; `None` while the
    /// document does not exist, as while a directory is being copied in.
    pub document: Option<StructureStamp>,
    /// The `requests/` directory's size and modification time; `None` while
    /// the directory does not exist.
    pub requests: Option<StructureStamp>,
    /// A fingerprint of the request document names in `requests/`; `None`
    /// while the directory does not exist.
    ///
    /// The directory stamp alone is not enough: NTFS updates a directory's
    /// modification time lazily, so removing a request can leave the stamp
    /// unchanged. The fingerprint carries the set of names a reload cares
    /// about, while a document's contents never enter it.
    pub request_files: Option<u64>,
}

/// A path's modification time and size, read from metadata alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructureStamp {
    /// Seconds since the Unix epoch.
    pub modified_s: u64,
    /// Nanoseconds within `modified_s`.
    pub modified_ns: u32,
    /// Size in bytes. For a directory this value is platform-defined.
    pub size: u64,
}

impl StructureStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        let (modified_s, modified_ns) = match metadata.modified() {
            Ok(modified) => match modified.duration_since(UNIX_EPOCH) {
                Ok(elapsed) => (elapsed.as_secs(), elapsed.subsec_nanos()),
                Err(_) => (0, 0),
            },
            Err(_) => (0, 0),
        };
        Self {
            modified_s,
            modified_ns,
            size: metadata.len(),
        }
    }
}

const fn default_document_schema_version() -> u32 {
    SCHEMA_VERSION
}

/// The serialized form of `workspace.json`.
///
/// Unlike [`Workspace`], this holds only values that a version-controlled
/// workspace may contain: a private variable contributes its name to
/// `private_vars`, never its value. The field is `Option` so a document written
/// before private markers existed is distinguishable from a migrated document
/// whose private list is empty.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkspaceDocument {
    #[serde(default = "default_document_schema_version")]
    schema_version: u32,
    #[serde(default)]
    id: Uuid,
    name: String,
    /// Read once so a workspace from before the selection moved to the session
    /// can adopt it; never written again.
    #[serde(default, skip_serializing)]
    active_environment: Option<String>,
    #[serde(default)]
    vars: BTreeMap<String, String>,
    #[serde(default)]
    private_vars: Option<Vec<String>>,
}

impl WorkspaceDocument {
    fn from_workspace(workspace: &Workspace) -> Self {
        Self {
            schema_version: workspace.schema_version,
            id: workspace.id,
            name: workspace.name.clone(),
            active_environment: None,
            vars: shared_values(workspace),
            private_vars: Some(private_names(workspace).into_iter().collect()),
        }
    }

    /// Converts to the in-memory model and reports whether the document still
    /// needs the one-time migration: a missing private list marks a legacy
    /// document whose values are all shared until migration, and a nil identity
    /// has to be assigned.
    fn into_workspace(self) -> (Workspace, bool) {
        let legacy = self.private_vars.is_none();
        let needs_migration = legacy || self.id.is_nil();
        let private: BTreeSet<String> = self.private_vars.unwrap_or_default().into_iter().collect();
        let shared = self
            .vars
            .keys()
            .filter(|name| !private.contains(*name))
            .cloned()
            .collect();
        let workspace = Workspace {
            schema_version: self.schema_version,
            id: self.id,
            name: self.name,
            active_environment: self.active_environment,
            vars: self.vars,
            shared_vars: shared,
            private_vars: private,
        };
        (workspace, needs_migration)
    }
}

/// The serialized form of an environment document. See [`WorkspaceDocument`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EnvironmentDocument {
    #[serde(default = "default_document_schema_version")]
    schema_version: u32,
    #[serde(default)]
    id: Uuid,
    name: String,
    #[serde(default)]
    vars: BTreeMap<String, String>,
    #[serde(default)]
    private_vars: Option<Vec<String>>,
}

impl EnvironmentDocument {
    fn from_environment(environment: &Environment) -> Self {
        Self {
            schema_version: environment.schema_version,
            id: environment.id,
            name: environment.name.clone(),
            vars: shared_values(environment),
            private_vars: Some(private_names(environment).into_iter().collect()),
        }
    }

    fn into_environment(self) -> (Environment, bool) {
        let legacy = self.private_vars.is_none();
        let needs_migration = legacy || self.id.is_nil();
        let private: BTreeSet<String> = self.private_vars.unwrap_or_default().into_iter().collect();
        let shared = self
            .vars
            .keys()
            .filter(|name| !private.contains(*name))
            .cloned()
            .collect();
        let environment = Environment {
            schema_version: self.schema_version,
            id: self.id,
            name: self.name,
            vars: self.vars,
            shared_vars: shared,
            private_vars: private,
        };
        (environment, needs_migration)
    }
}

/// The values a document may contain: only variables marked shared.
fn shared_values(vars: &impl Variables) -> BTreeMap<String, String> {
    vars.vars()
        .iter()
        .filter(|(name, _)| vars.shared_vars().contains(*name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Every name that must not be serialized: explicitly private names plus any
/// value absent from the shared whitelist. The union keeps a hand-edited or
/// legacy document from leaking a value the marker forgot.
fn private_names(vars: &impl Variables) -> BTreeSet<String> {
    vars.private_vars()
        .iter()
        .cloned()
        .chain(
            vars.vars()
                .keys()
                .filter(|name| !vars.shared_vars().contains(*name))
                .cloned(),
        )
        .collect()
}

/// The variable-bearing part shared by [`Workspace`] and [`Environment`].
trait Variables {
    fn vars(&self) -> &BTreeMap<String, String>;
    fn shared_vars(&self) -> &BTreeSet<String>;
    fn private_vars(&self) -> &BTreeSet<String>;
}

impl Variables for Workspace {
    fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    fn shared_vars(&self) -> &BTreeSet<String> {
        &self.shared_vars
    }

    fn private_vars(&self) -> &BTreeSet<String> {
        &self.private_vars
    }
}

impl Variables for Environment {
    fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    fn shared_vars(&self) -> &BTreeSet<String> {
        &self.shared_vars
    }

    fn private_vars(&self) -> &BTreeSet<String> {
        &self.private_vars
    }
}

/// The values that must be written to the machine-local document: every name
/// marked private that currently has a value. A marked name without a value is
/// unset and writes nothing.
fn private_values(vars: &impl Variables) -> BTreeMap<String, String> {
    vars.private_vars()
        .iter()
        .filter_map(|name| {
            vars.vars()
                .get(name)
                .map(|value| (name.clone(), value.clone()))
        })
        .collect()
}

/// One variable scope whose private values are being stored.
#[derive(Debug, Clone, Copy)]
enum PrivateScope<'a> {
    Defaults(&'a Workspace),
    Environment(&'a Environment),
}

impl PrivateScope<'_> {
    /// The workspace identity the scope itself carries. An environment
    /// document does not know its workspace; only defaults do.
    fn document_workspace_id(&self) -> Option<Uuid> {
        match self {
            Self::Defaults(workspace) => Some(workspace.id),
            Self::Environment(_) => None,
        }
    }

    fn environment_id(&self) -> Option<Uuid> {
        match self {
            Self::Defaults(_) => None,
            Self::Environment(environment) => Some(environment.id),
        }
    }

    fn private_values(&self) -> BTreeMap<String, String> {
        match self {
            Self::Defaults(workspace) => private_values(*workspace),
            Self::Environment(environment) => private_values(*environment),
        }
    }
}

/// One collection's derived metadata, stored outside the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct RequestIndex {
    index_version: u32,
    collection_id: String,
    #[serde(default)]
    entries: Vec<RequestIndexEntry>,
}

impl RequestIndex {
    fn new(collection_id: &str, mut entries: Vec<RequestIndexEntry>) -> Self {
        entries.sort_by_key(|a| a.id);
        Self {
            index_version: INDEX_VERSION,
            collection_id: collection_id.to_owned(),
            entries,
        }
    }
}

/// One cached request summary plus the fingerprint that validates it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct RequestIndexEntry {
    id: RequestId,
    name: String,
    method: HttpMethod,
    url: String,
    /// Defaulted so an index written before the field existed still loads and
    /// reports HTTP.
    #[serde(default)]
    protocol: RequestProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder_id: Option<FolderId>,
    file_name: String,
    modified_s: u64,
    modified_ns: u32,
    size: u64,
}

impl RequestIndexEntry {
    fn from_spec(request: &RequestSpec, fingerprint: FileFingerprint) -> Self {
        Self::from_summary(
            &RequestSummary {
                id: request.id,
                name: request.name.clone(),
                method: request.method,
                // The cached summary is what search sees before the document is
                // read, so it carries the same composed URL a loaded entry
                // reports.
                url: join_url_query(&request.url, &request.query),
                protocol: request.protocol,
                folder_id: request.folder_id,
            },
            fingerprint,
        )
    }

    fn from_summary(summary: &RequestSummary, fingerprint: FileFingerprint) -> Self {
        Self {
            id: summary.id,
            name: summary.name.clone(),
            method: summary.method,
            url: summary.url.clone(),
            protocol: summary.protocol,
            folder_id: summary.folder_id,
            file_name: fingerprint.file_name,
            modified_s: fingerprint.modified_s,
            modified_ns: fingerprint.modified_ns,
            size: fingerprint.size,
        }
    }

    /// The entry for a just-saved request whose file fingerprint has not been
    /// read yet.
    ///
    /// The fingerprint names no file, so a snapshot written before
    /// [`RequestIndexEntry::set_fingerprint`] runs cannot be mistaken for a
    /// valid cache hit; the next load reparses that one request.
    fn from_pending_spec(request: &RequestSpec) -> Self {
        Self::from_spec(
            request,
            FileFingerprint {
                file_name: String::new(),
                modified_s: 0,
                modified_ns: 0,
                size: 0,
            },
        )
    }

    /// Records the fingerprint read from the saved request file.
    fn set_fingerprint(&mut self, fingerprint: &FileFingerprint) {
        self.file_name.clone_from(&fingerprint.file_name);
        self.modified_s = fingerprint.modified_s;
        self.modified_ns = fingerprint.modified_ns;
        self.size = fingerprint.size;
    }

    fn summary(&self) -> RequestSummary {
        RequestSummary {
            id: self.id,
            name: self.name.clone(),
            method: self.method,
            url: self.url.clone(),
            protocol: self.protocol,
            folder_id: self.folder_id,
        }
    }

    /// Whether the cached entry describes the scanned file. The stored fields
    /// are compared directly so no second fingerprint is built.
    fn matches(&self, fingerprint: &FileFingerprint) -> bool {
        self.file_name == fingerprint.file_name
            && self.modified_s == fingerprint.modified_s
            && self.modified_ns == fingerprint.modified_ns
            && self.size == fingerprint.size
    }
}

/// In-memory indexes for this store, shared by clones.
#[derive(Debug, Default)]
struct IndexState {
    indexes: HashMap<String, RequestIndex>,
    dirty: HashSet<String>,
    /// Entries a mutation invalidated whose fingerprint must be read from the
    /// saved file before the next index write.
    stale: HashMap<String, HashSet<RequestId>>,
    /// Old index files a collection rename superseded; the worker removes them
    /// on its next index write.
    superseded: HashSet<String>,
    /// `true` when load-time reconciliation only marks collections dirty. The
    /// app defers before opening a workspace so startup never waits for an
    /// index write; a store used directly keeps the synchronous behavior.
    deferred: bool,
}

/// Resolves a workspace-relative asset path under `root`.
///
/// `None` means the path does not name a place inside the workspace: an
/// absolute path, a parent-directory component, or an empty path. An absolute
/// path a request records for a file outside the workspace is the caller's to
/// use as given.
pub fn resolve_asset_under(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut resolved = root.to_path_buf();
    let mut parts = 0;
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => {
                resolved.push(part);
                parts += 1;
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => return None,
        }
    }
    (parts > 0).then_some(resolved)
}

/// A workspace rooted at a directory, with helpers for every persisted path.
#[derive(Debug, Clone)]
pub struct WorkspaceStore {
    root: PathBuf,
    /// The canonical root string machine-local documents are keyed by, computed
    /// once when the store is created. History, the session, and the cookie jar
    /// all derive their file names from this one value.
    canonical_root: String,
    /// `<cache>/Posthaste/index/<workspace-key>`, or `None` when caching is
    /// unavailable. The index is always derived, so `None` only costs reads.
    cache_root: Option<PathBuf>,
    /// `<data>/Posthaste`, where the machine-local secrets document lives, or
    /// `None` for a store created without a per-user data directory. Such a
    /// store keeps private values in memory for the session only; they are
    /// never written into the workspace.
    data_home: Option<PathBuf>,
    /// Private values for a store without [`Self::data_home`].
    memory_secrets: Arc<Mutex<Secrets>>,
    /// The workspace identity the machine-local secrets document is keyed by.
    /// Environment documents do not carry it, so the store learns it from the
    /// workspace it loaded, bootstrapped, or saved.
    workspace_id: Arc<Mutex<Option<Uuid>>>,
    indexes: Arc<Mutex<IndexState>>,
}

/// What startup resolution selected, plus a remembered path that was skipped.
#[derive(Debug, Clone)]
pub struct WorkspaceResolution {
    /// The store for the selected directory.
    pub store: WorkspaceStore,
    /// The remembered workspace that was unusable, if one was skipped.
    pub unavailable_remembered: Option<PathBuf>,
    /// `true` when `--workspace` or `POSTHASTE_WORKSPACE` named the path.
    ///
    /// An explicit path names a workspace the user expects to exist; startup
    /// loads it without creating anything. The default location is different:
    /// a first run there bootstraps it.
    pub explicit: bool,
}

impl WorkspaceStore {
    /// Resolves the workspace path from `POSTHASTE_WORKSPACE`, or the platform
    /// per-user data directory beneath `Posthaste/workspace`.
    pub fn resolve() -> Result<Self, StorageError> {
        Self::resolve_with_defaults(None, None).map(|resolution| resolution.store)
    }

    /// Resolves startup from the process environment and the platform
    /// directories, with an optional `--workspace` launch override.
    pub fn resolve_with_defaults(
        launch: Option<PathBuf>,
        remembered: Option<PathBuf>,
    ) -> Result<WorkspaceResolution, StorageError> {
        Self::resolve_with_home(
            launch,
            paths::env_value("POSTHASTE_WORKSPACE"),
            remembered,
            paths::home(),
            dirs::cache_dir(),
        )
    }

    /// Resolves the workspace in precedence order: the `--workspace` launch
    /// override, `POSTHASTE_WORKSPACE`, a usable remembered workspace, then the
    /// platform default location.
    ///
    /// A remembered workspace is usable only when it is an existing directory
    /// containing `workspace.json`; otherwise it is reported in the resolution
    /// and the default location is selected. Nothing is read or written at the
    /// remembered path.
    pub fn resolve_with(
        launch: Option<PathBuf>,
        environment: Option<OsString>,
        remembered: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        cache_dir: Option<PathBuf>,
    ) -> Result<WorkspaceResolution, StorageError> {
        Self::resolve_with_home(
            launch,
            environment,
            remembered,
            paths::home_in(data_dir),
            cache_dir,
        )
    }

    /// The injectable form of [`Self::resolve_with_defaults`], taking the
    /// already-resolved product directory under the platform data directory.
    fn resolve_with_home(
        launch: Option<PathBuf>,
        environment: Option<OsString>,
        remembered: Option<PathBuf>,
        data_home: Option<PathBuf>,
        cache_dir: Option<PathBuf>,
    ) -> Result<WorkspaceResolution, StorageError> {
        let override_path = launch
            .filter(|path| !path.as_os_str().is_empty())
            .or_else(|| {
                environment
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            });
        if let Some(root) = override_path {
            return Ok(WorkspaceResolution {
                store: Self::with_cache_and_home(root, cache_dir, data_home),
                unavailable_remembered: None,
                explicit: true,
            });
        }

        let mut unavailable_remembered = None;
        if let Some(root) = remembered {
            if root.is_dir() && root.join(WORKSPACE_FILE).is_file() {
                return Ok(WorkspaceResolution {
                    store: Self::with_cache_and_home(root, cache_dir, data_home),
                    unavailable_remembered: None,
                    explicit: false,
                });
            }
            unavailable_remembered = Some(root);
        }

        let data_home = data_home.ok_or(StorageError::NoDataDir)?;
        let root = data_home.join("workspace");
        Ok(WorkspaceResolution {
            store: Self::with_cache_and_home(root, cache_dir, Some(data_home)),
            unavailable_remembered,
            explicit: false,
        })
    }

    #[cfg(test)]
    fn resolve_from(
        override_path: Option<OsString>,
        data_dir: Option<PathBuf>,
    ) -> Result<Self, StorageError> {
        Self::resolve_with(None, override_path, None, data_dir, None)
            .map(|resolution| resolution.store)
    }

    /// Creates a store for an explicit root without request-metadata caching.
    ///
    /// The store has no per-user data directory, so private variable values
    /// live in memory for the session only. This constructor is used to
    /// bootstrap a workspace; a loaded workspace normally comes from
    /// [`Self::resolve`], which knows where the machine-local documents live.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self::new(root.into(), None, None)
    }

    /// Creates a store for an explicit root whose machine-local private values
    /// live below `data_home` (the already-resolved `Posthaste` product
    /// directory). Request-metadata caching is disabled.
    ///
    /// Startup resolution uses this with the platform data directory; tests use
    /// it with a temporary one so private values are written to a file instead
    /// of session memory.
    pub fn at_with_data_home(root: impl Into<PathBuf>, data_home: impl Into<PathBuf>) -> Self {
        Self::new(root.into(), None, Some(data_home.into()))
    }

    /// Creates a store whose request indexes live below `cache_dir`, as
    /// `<cache_dir>/Posthaste/index/<workspace-key>`. A missing cache directory
    /// disables caching; loading and saving still succeed.
    pub fn with_cache_dir(root: impl Into<PathBuf>, cache_dir: Option<PathBuf>) -> Self {
        Self::with_cache_and_home(root, cache_dir, None)
    }

    /// Creates a store whose request indexes live below `cache_dir` and whose
    /// machine-local private values live below `data_home`.
    fn with_cache_and_home(
        root: impl Into<PathBuf>,
        cache_dir: Option<PathBuf>,
        data_home: Option<PathBuf>,
    ) -> Self {
        let root = root.into();
        let canonical = canonical_workspace_path(&root);
        let cache_root = cache_dir.map(|cache_dir| {
            cache_dir
                .join(paths::PRODUCT_DIR)
                .join(CACHE_INDEX_DIR)
                .join(workspace_key_of(&canonical).to_string())
        });
        Self::with_canonical(root, canonical, cache_root, data_home)
    }

    /// Creates a store whose request indexes are read from `index_root`
    /// directly. Production uses [`Self::with_cache_dir`]; this constructor
    /// keeps index tests independent of the platform cache location.
    pub fn at_cached(root: impl Into<PathBuf>, index_root: impl Into<PathBuf>) -> Self {
        Self::new(root.into(), Some(index_root.into()), None)
    }

    fn new(root: PathBuf, cache_root: Option<PathBuf>, data_home: Option<PathBuf>) -> Self {
        let canonical = canonical_workspace_path(&root);
        Self::with_canonical(root, canonical, cache_root, data_home)
    }

    fn with_canonical(
        root: PathBuf,
        canonical: PathBuf,
        cache_root: Option<PathBuf>,
        data_home: Option<PathBuf>,
    ) -> Self {
        Self {
            root,
            canonical_root: canonical_key(&canonical),
            cache_root,
            data_home,
            memory_secrets: Arc::new(Mutex::new(Secrets::default())),
            workspace_id: Arc::new(Mutex::new(None)),
            indexes: Arc::new(Mutex::new(IndexState::default())),
        }
    }

    /// The directory holding this workspace's derived indexes, when caching is
    /// enabled.
    pub fn cache_root(&self) -> Option<&Path> {
        self.cache_root.as_deref()
    }

    /// `<cache-root>/<collection-id>.json`, or `None` when caching is disabled.
    pub fn index_file(&self, slug: &str) -> Option<PathBuf> {
        let cache_root = self.cache_root.as_ref()?;
        if !is_valid_slug(slug) {
            return None;
        }
        Some(cache_root.join(format!("{slug}.{DOCUMENT_EXTENSION}")))
    }

    fn lock_indexes(&self) -> MutexGuard<'_, IndexState> {
        self.indexes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The workspace root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The canonical workspace root machine-local documents are keyed by.
    ///
    /// Computed once when the store is created, so startup can hand the same
    /// key to the history and session stores instead of canonicalizing again.
    pub fn canonical_root(&self) -> &str {
        &self.canonical_root
    }

    /// Records the workspace identity machine-local values are keyed by.
    fn remember_workspace(&self, workspace: &Workspace) {
        *self
            .workspace_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(workspace.id);
    }

    /// The workspace identity environment saves must key the secrets document
    /// by, or `None` when no workspace is known yet.
    ///
    /// A save before any load, bootstrap, or workspace save reads the identity
    /// from `workspace.json`. A nil identity is never a key.
    fn known_workspace_id(&self) -> Option<Uuid> {
        if let Some(id) = *self
            .workspace_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            return (!id.is_nil()).then_some(id);
        }
        let id = read_versioned::<WorkspaceDocument>(&self.workspace_file())
            .ok()?
            .into_workspace()
            .0
            .id;
        if id.is_nil() {
            return None;
        }
        *self
            .workspace_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(id);
        Some(id)
    }

    /// The machine-local document holding this workspace's private values, or
    /// `None` when the store has no per-user data directory.
    pub fn secrets_path(&self, workspace_id: Uuid) -> Option<PathBuf> {
        let data_home = self.data_home.clone()?;
        SecretsStore::resolve_in(&self.root, workspace_id, Some(data_home))
            .map(|store| store.path().to_path_buf())
    }

    /// The private values stored for `workspace_id`.
    ///
    /// A missing file is an empty set. A damaged file is reported through
    /// `issues` with every value unset, and is left in place.
    fn load_secrets(&self, workspace_id: Uuid, issues: &mut Vec<StorageIssue>) -> Secrets {
        let Some(data_home) = self.data_home.clone() else {
            return self
                .memory_secrets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
        };
        let Some(store) = SecretsStore::resolve_in(&self.root, workspace_id, Some(data_home))
        else {
            return Secrets::default();
        };
        match store.load() {
            Ok(loaded) => {
                issues.extend(loaded.issues);
                loaded.secrets
            }
            Err(error) => {
                push_error_issue(issues, &error);
                Secrets::default()
            }
        }
    }

    /// The stored document, as loaded, so migration can merge scopes it does
    /// not own and refuse to overwrite a damaged file.
    fn load_secrets_document(&self, workspace_id: Uuid) -> Result<Option<Secrets>, StorageError> {
        let Some(data_home) = self.data_home.clone() else {
            let secrets = self
                .memory_secrets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            return Ok(Some(secrets));
        };
        let Some(store) = SecretsStore::resolve_in(&self.root, workspace_id, Some(data_home))
        else {
            return Ok(None);
        };
        let loaded = store.load()?;
        if let Some(issue) = loaded.issues.first() {
            return Err(StorageError::InvalidEntry {
                path: issue.path.clone(),
                reason: format!(
                    "the machine-local secrets document is unreadable and was not overwritten ({})",
                    issue.message
                ),
            });
        }
        Ok(Some(loaded.secrets))
    }

    /// Inserts the locally stored private values into the in-memory maps.
    ///
    /// A private name with no stored value stays absent from `vars` and
    /// remains in `private_vars`, so the manager can show it as unset.
    fn merge_private_values(
        &self,
        workspace: &mut Workspace,
        environments: &mut [LoadedEnvironment],
        issues: &mut Vec<StorageIssue>,
    ) {
        let secrets = self.load_secrets(workspace.id, issues);
        for name in &workspace.private_vars {
            if let Some(value) = secrets.defaults.get(name) {
                workspace.vars.insert(name.clone(), value.clone());
            }
        }
        for loaded in environments {
            let Some(values) = secrets.environments.get(&loaded.environment.id) else {
                continue;
            };
            for name in &loaded.environment.private_vars {
                if let Some(value) = values.get(name) {
                    loaded.environment.vars.insert(name.clone(), value.clone());
                }
            }
        }
    }

    /// Writes the private values one scope owns, before its workspace document
    /// is rewritten.
    ///
    /// Entries the scope no longer lists are kept for now: a renamed key, a
    /// deleted variable, and a value toggled to shared all look the same here,
    /// and the workspace document that stops referencing the old name has not
    /// been written yet. [`Self::prune_private_values`] removes them after that
    /// write succeeds, so a failed save leaves the machine-local document able
    /// to serve both the old and the new document.
    fn persist_private_values(&self, scope: PrivateScope<'_>) -> Result<(), StorageError> {
        self.update_private_values(scope, false)
    }

    /// Removes the entries a scope no longer lists, after its workspace
    /// document was rewritten without them.
    fn prune_private_values(&self, scope: PrivateScope<'_>) -> Result<(), StorageError> {
        self.update_private_values(scope, true)
    }

    fn update_private_values(
        &self,
        scope: PrivateScope<'_>,
        prune: bool,
    ) -> Result<(), StorageError> {
        // Every scope writes into the same workspace-keyed document; the
        // environment id only selects the inner map.
        let Some(workspace_id) = scope
            .document_workspace_id()
            .filter(|id| !id.is_nil())
            .or_else(|| self.known_workspace_id())
        else {
            return Ok(());
        };
        let desired = scope.private_values();
        let mut secrets = match self.load_secrets_document(workspace_id)? {
            Some(secrets) => secrets,
            None => return Ok(()),
        };
        let changed = match scope.environment_id() {
            Some(environment_id) => {
                let before = secrets
                    .environments
                    .get(&environment_id)
                    .cloned()
                    .unwrap_or_default();
                let mut values = if prune {
                    BTreeMap::new()
                } else {
                    before.clone()
                };
                values.extend(desired);
                if values.is_empty() {
                    secrets.environments.remove(&environment_id);
                } else {
                    secrets.environments.insert(environment_id, values);
                }
                before
                    != secrets
                        .environments
                        .get(&environment_id)
                        .cloned()
                        .unwrap_or_default()
            }
            None => {
                let before = secrets.defaults.clone();
                if prune {
                    secrets.defaults = desired;
                } else {
                    secrets.defaults.extend(desired);
                }
                before != secrets.defaults
            }
        };
        if !changed {
            return Ok(());
        }
        if let Some(data_home) = self.data_home.clone() {
            let store = SecretsStore::resolve_in(&self.root, workspace_id, Some(data_home))
                .ok_or_else(|| StorageError::InvalidEntry {
                    path: self.root.clone(),
                    reason:
                        "the machine-local secrets document cannot be created for this workspace"
                            .into(),
                })?;
            store.save(&secrets)?;
        } else {
            *self
                .memory_secrets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = secrets;
        }
        Ok(())
    }

    /// `<root>/workspace.json`.
    pub fn workspace_file(&self) -> PathBuf {
        self.root.join(WORKSPACE_FILE)
    }

    /// Whether `path` names a document preserved by a quarantine rename.
    ///
    /// A quarantined document is a file inside the workspace whose name is
    /// `<stem>.corrupt-<unix-millis>`, with `-<n>` appended when the name
    /// collided. The file does not have to exist: a preserved copy the user
    /// already deleted is still a quarantined path, so its report can be
    /// cleared by deleting it again.
    pub fn is_quarantined_document(&self, path: &Path) -> bool {
        is_beneath(&self.root, path)
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_quarantine_name)
    }

    /// Deletes a preserved damaged document, refusing every other path.
    ///
    /// This is the only deletion entry point that the storage reports offer.
    /// The predicate is checked here as well as by the view, so a caller
    /// mistake cannot delete a live workspace document. A file that is already
    /// gone counts as deleted.
    pub fn delete_quarantined_document(&self, path: &Path) -> Result<(), StorageError> {
        if !self.is_quarantined_document(path) {
            return Err(StorageError::InvalidEntry {
                path: path.to_path_buf(),
                reason: "only a preserved damaged document can be deleted".into(),
            });
        }
        remove_document(path)
    }

    /// `<root>/collections`.
    pub fn collections_dir(&self) -> PathBuf {
        self.root.join(COLLECTIONS_DIR)
    }

    /// `<root>/environments`.
    pub fn environments_dir(&self) -> PathBuf {
        self.root.join(ENVIRONMENTS_DIR)
    }

    /// Records `source` as an attachment and returns the path to store for it.
    ///
    /// A regular file already inside the workspace is recorded relative to the
    /// workspace root, with forward slashes, so a shared checkout carries it.
    /// Any other file is recorded by its absolute path where it already lives:
    /// the file is not copied, read, or moved, so the request keeps pointing at
    /// the file the user picked.
    pub fn record_file(&self, source: &Path) -> Result<String, StorageError> {
        let metadata = fs::metadata(source).map_err(|error| io_error(source, error))?;
        if !metadata.is_file() {
            return Err(StorageError::InvalidEntry {
                path: source.to_path_buf(),
                reason: "a file asset must be a regular file".into(),
            });
        }
        if let Some(relative) = relative_under(&self.root, source) {
            return Ok(slash_path(&relative));
        }
        Ok(source.to_string_lossy().into_owned())
    }

    /// Resolves a workspace-relative asset path against the workspace root.
    ///
    /// `None` means the path does not name a place inside the workspace: an
    /// absolute path, a parent-directory component, or an empty path. An
    /// absolute path a request records for a file outside the workspace is the
    /// caller's to use as given.
    pub fn resolve_asset(&self, relative: &str) -> Option<PathBuf> {
        resolve_asset_under(&self.root, relative)
    }

    /// `<root>/collections/<slug>`; rejects a slug that is not a single safe
    /// path component.
    pub fn collection_dir(&self, slug: &str) -> Result<PathBuf, StorageError> {
        if !is_valid_slug(slug) {
            return Err(self.invalid_slug(slug));
        }
        Ok(self.collections_dir().join(slug))
    }

    /// `<root>/collections/<slug>/collection.json`.
    pub fn collection_file(&self, slug: &str) -> Result<PathBuf, StorageError> {
        Ok(self.collection_dir(slug)?.join(COLLECTION_FILE))
    }

    /// `<root>/collections/<slug>/requests`.
    pub fn requests_dir(&self, slug: &str) -> Result<PathBuf, StorageError> {
        Ok(self.collection_dir(slug)?.join(REQUESTS_DIR))
    }

    /// `<root>/collections/<slug>/requests/<uuid>.json`.
    pub fn request_file(&self, slug: &str, id: RequestId) -> Result<PathBuf, StorageError> {
        Ok(self
            .requests_dir(slug)?
            .join(format!("{id}.{DOCUMENT_EXTENSION}")))
    }

    /// `<root>/environments/<slug>.json`; rejects a slug that is not a single
    /// safe path component.
    pub fn environment_file(&self, slug: &str) -> Result<PathBuf, StorageError> {
        if !is_valid_slug(slug) {
            return Err(StorageError::InvalidEntry {
                path: self.environments_dir().join(slug),
                reason: format!("invalid environment slug {slug:?}"),
            });
        }
        Ok(self
            .environments_dir()
            .join(format!("{slug}.{DOCUMENT_EXTENSION}")))
    }

    fn invalid_slug(&self, slug: &str) -> StorageError {
        StorageError::InvalidEntry {
            path: self.collections_dir().join(slug),
            reason: format!("invalid collection slug {slug:?}"),
        }
    }

    /// Loads the workspace, bootstrapping an empty root on first run.
    ///
    /// A missing or empty root is initialized with `workspace.json`,
    /// `collections/`, `environments/`, and the two version-control dotfiles. A
    /// non-empty root without that document, or a root that is not a
    /// directory, is rejected without writing anything.
    pub fn load(&self) -> Result<LoadedWorkspace, StorageError> {
        self.ensure_root()?;

        let canonical_path = self.workspace_file();
        let mut issues = Vec::new();
        let (workspace, needs_migration) = if canonical_path.is_file() {
            match read_versioned::<WorkspaceDocument>(&canonical_path) {
                Ok(document) => document.into_workspace(),
                Err(error) => (
                    self.substitute_damaged_workspace(&canonical_path, &error, &mut issues),
                    false,
                ),
            }
        } else {
            if !self.root_is_empty()? {
                return Err(StorageError::InvalidEntry {
                    path: self.root.clone(),
                    reason: format!(
                        "directory is not a Posthaste workspace ({WORKSPACE_FILE} is missing)"
                    ),
                });
            }
            let workspace = Workspace::new(DEFAULT_WORKSPACE_NAME);
            write_document_atomic(
                &canonical_path,
                &WorkspaceDocument::from_workspace(&workspace),
            )?;
            issues.extend(self.write_dotfiles());
            (workspace, false)
        };

        self.load_contents(workspace, needs_migration, issues)
    }

    /// Loads a workspace the user named explicitly, without creating anything.
    ///
    /// Unlike [`Self::load`], a missing directory, a root that is not a
    /// directory, and a directory without `workspace.json` are all errors
    /// rather than a first-run bootstrap. Startup reports the failure and offers
    /// to create the workspace, instead of writing to a path the user may have
    /// mistyped. A `workspace.json` that exists but cannot be used is still
    /// quarantined and replaced with a default, because leaving it in place
    /// would lose it to the next save.
    pub fn load_existing(&self) -> Result<LoadedWorkspace, StorageError> {
        let metadata = match fs::metadata(&self.root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(StorageError::InvalidEntry {
                    path: self.root.clone(),
                    reason: "the workspace directory does not exist".into(),
                });
            }
            Err(error) => return Err(io_error(&self.root, error)),
        };
        if !metadata.is_dir() {
            return Err(StorageError::InvalidEntry {
                path: self.root.clone(),
                reason: "workspace path exists but is not a directory".into(),
            });
        }

        let canonical_path = self.workspace_file();
        if !canonical_path.is_file() {
            return Err(StorageError::InvalidEntry {
                path: self.root.clone(),
                reason: format!(
                    "directory is not a Posthaste workspace ({WORKSPACE_FILE} is missing)"
                ),
            });
        }

        let mut issues = Vec::new();
        let (workspace, needs_migration) =
            match read_versioned::<WorkspaceDocument>(&canonical_path) {
                Ok(document) => document.into_workspace(),
                Err(error) => (
                    self.substitute_damaged_workspace(&canonical_path, &error, &mut issues),
                    false,
                ),
            };
        self.load_contents(workspace, needs_migration, issues)
    }

    /// Captures the structural state of `collections/` from directory metadata
    /// only, without opening a request document.
    ///
    /// A missing or unreadable `collections/` directory, or an entry whose
    /// metadata cannot be read, is an error rather than a smaller signature:
    /// callers treat a failed capture as "no change noticed", so omitting a
    /// directory could silently hide an external change.
    ///
    /// A collection directory that does not hold `collection.json` yet (a
    /// directory still being copied in) is tracked with a `None` document
    /// stamp, so the document's arrival changes the signature again.
    pub fn structure_signature(&self) -> Result<StructureSignature, StorageError> {
        let collections_dir = self.collections_dir();
        let entries =
            fs::read_dir(&collections_dir).map_err(|error| io_error(&collections_dir, error))?;
        let mut signature = StructureSignature::new();
        for entry in entries {
            let entry = entry.map_err(|error| io_error(&collections_dir, error))?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|error| io_error(&path, error))?;
            if !file_type.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                // A collection cannot load under a non-UTF-8 name, so leaving
                // it out of the signature cannot hide a sidebar change.
                continue;
            };
            let requests_dir = path.join(REQUESTS_DIR);
            signature.insert(
                name,
                CollectionStructure {
                    document: structure_stamp(&path.join(COLLECTION_FILE))?,
                    requests: structure_stamp(&requests_dir)?,
                    request_files: request_file_set(&requests_dir)?,
                },
            );
        }
        Ok(signature)
    }

    /// Reads collections and request summaries without any startup side
    /// effect.
    ///
    /// Unlike [`Self::load`], nothing is created or rewritten: a missing
    /// `collections/` directory is an error instead of being created, a
    /// missing `requests/` directory yields an empty list and stays missing,
    /// atomic-write residue is skipped and left in place, and `workspace.json`,
    /// environments, and the one-time migration are never touched. Request
    /// documents are parsed when the metadata index cannot answer for them;
    /// the index cache itself is still reconciled.
    pub fn load_structure(&self) -> Result<LoadedStructure, StorageError> {
        let mut issues = Vec::new();
        let mut collections = self.load_collections(LoadScope::Structure, &mut issues)?;
        sort_collections(&mut collections);
        Ok(LoadedStructure {
            collections,
            issues,
        })
    }

    /// Preserves a damaged `workspace.json` and substitutes a default workspace.
    ///
    /// The damaged file is renamed to `workspace.json.corrupt-<unix-millis>` in
    /// the same directory before anything can overwrite it, and a fresh default
    /// document is written to the canonical path so later saves start from a
    /// valid file. If the rename fails, the file stays where it is, no write is
    /// attempted, and the issue names the path that could not be preserved. The
    /// issue path is the canonical document only in that case, which keeps the
    /// app's re-save from ever targeting the damaged bytes.
    fn substitute_damaged_workspace(
        &self,
        canonical_path: &Path,
        error: &StorageError,
        issues: &mut Vec<StorageIssue>,
    ) -> Workspace {
        let workspace = Workspace::new(DEFAULT_WORKSPACE_NAME);
        match quarantine_document(canonical_path) {
            Ok(preserved) => {
                issues.push(issue_for(
                    &preserved,
                    format!(
                        "damaged workspace document preserved ({}); a new workspace.json was written",
                        error.detail()
                    ),
                ));
                if let Err(write_error) = write_document_atomic(
                    canonical_path,
                    &WorkspaceDocument::from_workspace(&workspace),
                ) {
                    push_error_issue(issues, &write_error);
                }
            }
            Err(quarantine_error) => {
                issues.push(issue_for(
                    canonical_path,
                    format!(
                        "damaged workspace document could not be preserved ({}); it will not be overwritten",
                        quarantine_error.detail()
                    ),
                ));
            }
        }
        workspace
    }

    /// Reads the documents that hang off a workspace root, creating the two
    /// collection directories when they are missing.
    /// Moves legacy plaintext values out of the workspace documents.
    ///
    /// The order is the contract: identities are assigned and the in-memory
    /// markers become private first, then the machine-local document is
    /// written and verified, and only then are the workspace documents
    /// rewritten with names and markers only. A failure before the rewrite
    /// leaves every workspace document byte-identical. Because the markers are
    /// already private, the next save writes the machine-local document first
    /// and retries the rewrite.
    fn migrate(
        &self,
        workspace: &mut Workspace,
        environments: &mut [LoadedEnvironment],
        workspace_legacy: bool,
        legacy_environment_slugs: &[String],
    ) -> Result<(), StorageError> {
        if workspace.id.is_nil() {
            workspace.id = Uuid::now_v7();
        }
        for loaded in environments.iter_mut() {
            if legacy_environment_slugs
                .iter()
                .any(|slug| slug == &loaded.slug)
                && loaded.environment.id.is_nil()
            {
                loaded.environment.id = Uuid::now_v7();
            }
        }

        // Step 1: build the local document from every current value.
        if workspace_legacy {
            workspace.private_vars = workspace.vars.keys().cloned().collect();
            workspace.shared_vars.clear();
        }
        for loaded in environments.iter_mut() {
            if legacy_environment_slugs.contains(&loaded.slug) {
                loaded.environment.private_vars = loaded.environment.vars.keys().cloned().collect();
                loaded.environment.shared_vars.clear();
            }
        }

        let Some(data_home) = self.data_home.clone() else {
            return Ok(());
        };
        let store = SecretsStore::resolve_in(&self.root, workspace.id, Some(data_home))
            .ok_or_else(|| StorageError::InvalidEntry {
                path: self.root.clone(),
                reason: "the machine-local secrets document cannot be created for this workspace"
                    .into(),
            })?;
        let mut secrets: Secrets = self
            .load_secrets_document(workspace.id)?
            .unwrap_or_default();
        if workspace_legacy {
            secrets.defaults = workspace.vars.clone();
        }
        for loaded in environments.iter() {
            if legacy_environment_slugs.contains(&loaded.slug) {
                secrets
                    .environments
                    .insert(loaded.environment.id, loaded.environment.vars.clone());
            }
        }

        // Step 2: write and verify before touching any workspace document.
        store.save(&secrets)?;
        let written = store.load()?;
        if !written.issues.is_empty() || written.secrets != secrets {
            let detail = written
                .issues
                .first()
                .map(|issue| issue.message.as_str())
                .unwrap_or("the written values do not match");
            return Err(StorageError::InvalidEntry {
                path: store.path().to_path_buf(),
                reason: format!(
                    "the machine-local secrets document could not be verified: {detail}"
                ),
            });
        }

        // Step 3: rewrite the documents that still hold plaintext values.
        if workspace_legacy {
            write_document_atomic(
                &self.workspace_file(),
                &WorkspaceDocument::from_workspace(workspace),
            )?;
        }
        for loaded in environments.iter() {
            if legacy_environment_slugs.contains(&loaded.slug) {
                write_document_atomic(
                    &self.environment_file(&loaded.slug)?,
                    &EnvironmentDocument::from_environment(&loaded.environment),
                )?;
            }
        }
        Ok(())
    }

    fn load_contents(
        &self,
        mut workspace: Workspace,
        workspace_needs_migration: bool,
        mut issues: Vec<StorageIssue>,
    ) -> Result<LoadedWorkspace, StorageError> {
        // Residue from an interrupted atomic write is never data: remove it
        // from the directories this store owns before enumerating them.
        cleanup_temporary_files(&self.root);
        ensure_dir(&self.collections_dir())?;
        ensure_dir(&self.environments_dir())?;

        let mut collections = self.load_collections(LoadScope::Startup, &mut issues)?;
        sort_collections(&mut collections);

        let (mut environments, legacy_environment_slugs) = self.load_environments(&mut issues)?;
        environments.sort_by(|a, b| {
            a.environment
                .name
                .to_lowercase()
                .cmp(&b.environment.name.to_lowercase())
                .then_with(|| a.slug.cmp(&b.slug))
        });

        let mut needs_migration = workspace_needs_migration || !legacy_environment_slugs.is_empty();
        let mut migration = MigrationReport::default();
        if needs_migration && self.data_home.is_some() {
            migration.attempted = true;
            match self.migrate(
                &mut workspace,
                &mut environments,
                workspace_needs_migration,
                &legacy_environment_slugs,
            ) {
                Ok(()) => {
                    // A scope that was already migrated reads its values from
                    // the local document; a legacy scope still carries them in
                    // memory, and merging rewrites the same values.
                    self.merge_private_values(&mut workspace, &mut environments, &mut issues);
                    needs_migration = false;
                }
                Err(error) => {
                    let issue = StorageIssue::from_error(&error).unwrap_or_else(|| StorageIssue {
                        path: self.root.clone(),
                        message: error.detail(),
                    });
                    needs_migration = true;
                    issues.push(issue.clone());
                    migration.failure = Some(issue);
                }
            }
        } else if !needs_migration {
            self.merge_private_values(&mut workspace, &mut environments, &mut issues);
        }
        self.remember_workspace(&workspace);

        Ok(LoadedWorkspace {
            workspace,
            collections,
            environments,
            issues,
            needs_migration,
            migration,
        })
    }

    /// Whether [`Self::bootstrap`] could create a workspace here without
    /// overwriting anything: the root is missing, or is a directory that holds
    /// no `workspace.json`.
    pub fn is_bootstrappable(&self) -> bool {
        if self.workspace_file().exists() {
            return false;
        }
        match fs::metadata(&self.root) {
            Ok(metadata) => metadata.is_dir(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    }

    /// Creates the workspace layout in this directory without loading it.
    ///
    /// Unlike [`Self::load`], an existing directory may hold unrelated files:
    /// the user pointed at it and confirmed initialization. An existing
    /// `workspace.json` is never replaced.
    pub fn bootstrap(&self) -> Result<Workspace, StorageError> {
        self.bootstrap_named(DEFAULT_WORKSPACE_NAME)
    }

    /// [`Self::bootstrap`] with the non-fatal problems the bootstrap hit.
    pub fn bootstrap_with_issues(&self) -> Result<(Workspace, Vec<StorageIssue>), StorageError> {
        self.bootstrap_named_with_issues(DEFAULT_WORKSPACE_NAME)
    }

    /// Creates the workspace layout with `name` as the display name.
    pub fn bootstrap_named(&self, name: &str) -> Result<Workspace, StorageError> {
        self.bootstrap_named_with_issues(name)
            .map(|(workspace, _)| workspace)
    }

    /// [`Self::bootstrap_named`], also returning the non-fatal problems the
    /// bootstrap hit — a dotfile or directory it could not create. The
    /// workspace is usable either way.
    pub fn bootstrap_named_with_issues(
        &self,
        name: &str,
    ) -> Result<(Workspace, Vec<StorageIssue>), StorageError> {
        self.ensure_root()?;
        let path = self.workspace_file();
        if path.exists() {
            return Err(StorageError::InvalidEntry {
                path,
                reason: "workspace.json already exists".into(),
            });
        }
        let workspace = Workspace::new(name);
        write_document_atomic(
            &self.workspace_file(),
            &WorkspaceDocument::from_workspace(&workspace),
        )?;
        self.remember_workspace(&workspace);
        ensure_dir(&self.collections_dir())?;
        ensure_dir(&self.environments_dir())?;
        Ok((workspace, self.write_dotfiles()))
    }

    /// Creates `.gitattributes` and `.gitignore` when they are absent.
    ///
    /// `create_new` makes this a no-op for a file that already exists, even an
    /// empty one the user wrote, and a failure is reported rather than failing
    /// the workspace. Nothing here runs git or creates a repository.
    fn write_dotfiles(&self) -> Vec<StorageIssue> {
        let mut issues = Vec::new();
        for (name, content) in [
            (GITATTRIBUTES_FILE, GITATTRIBUTES_CONTENT),
            (GITIGNORE_FILE, GITIGNORE_CONTENT),
        ] {
            let path = self.root.join(name);
            let file = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // A file in the dotfile's place belongs to the user and is
                    // never replaced. Anything else — a directory, say — means
                    // the rule could not be written at all.
                    if !path.is_file() {
                        issues.push(issue_for(
                            &path,
                            format!("{name} was not created: the path is not a file"),
                        ));
                    }
                    continue;
                }
                Err(error) => {
                    issues.push(issue_for(&path, format!("{name} was not created: {error}")));
                    continue;
                }
            };
            let mut file = file;
            if let Err(error) = file.write_all(content.as_bytes()) {
                issues.push(issue_for(&path, format!("{name} was not written: {error}")));
            }
        }
        issues
    }

    fn ensure_root(&self) -> Result<(), StorageError> {
        match fs::metadata(&self.root) {
            Ok(metadata) if metadata.is_dir() => Ok(()),
            Ok(_) => Err(StorageError::InvalidEntry {
                path: self.root.clone(),
                reason: "workspace path exists but is not a directory".into(),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&self.root).map_err(|error| io_error(&self.root, error))
            }
            Err(error) => Err(io_error(&self.root, error)),
        }
    }

    fn root_is_empty(&self) -> Result<bool, StorageError> {
        let mut entries = fs::read_dir(&self.root).map_err(|error| io_error(&self.root, error))?;
        Ok(entries.next().is_none())
    }

    fn load_collections(
        &self,
        scope: LoadScope,
        issues: &mut Vec<StorageIssue>,
    ) -> Result<Vec<LoadedCollection>, StorageError> {
        let collections_dir = self.collections_dir();
        if scope == LoadScope::Startup {
            cleanup_temporary_files(&collections_dir);
        }
        let entries = match fs::read_dir(&collections_dir) {
            Ok(entries) => entries,
            Err(error) => return Err(io_error(&collections_dir, error)),
        };

        let mut loaded = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    issues.push(StorageIssue {
                        path: collections_dir.clone(),
                        message: error.to_string(),
                    });
                    continue;
                }
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) => {
                    issues.push(issue_for(&path, error.to_string()));
                    continue;
                }
            };
            if !file_type.is_dir() {
                continue;
            }
            if scope == LoadScope::Startup {
                cleanup_temporary_files(&path);
            }

            let Some(slug) = entry.file_name().to_str().map(str::to_owned) else {
                issues.push(issue_for(&path, "directory name is not valid UTF-8"));
                continue;
            };
            if !is_valid_slug(&slug) {
                issues.push(issue_for(&path, "invalid collection directory name"));
                continue;
            }

            let collection_path = path.join(COLLECTION_FILE);
            if !collection_path.is_file() {
                // Unrelated directories are ignored rather than reported.
                continue;
            }

            let mut collection = match read_versioned::<Collection>(&collection_path) {
                Ok(collection) => collection,
                Err(error) => {
                    push_error_issue(issues, &error);
                    continue;
                }
            };
            if collection.id != slug {
                // Adopt the directory name so an interrupted rename (or a
                // directory renamed by hand) still loads. The next save
                // rewrites the document with the matching id.
                issues.push(issue_for(
                    &collection_path,
                    format!(
                        "collection id {:?} does not match directory name {:?}; using the directory name",
                        collection.id, slug
                    ),
                ));
                collection.id = slug.clone();
            }

            let folder_ids = resolve_folders(&mut collection, &collection_path, issues);
            let requests = self.load_requests(scope, &slug, &folder_ids, issues)?;
            loaded.push(LoadedCollection {
                collection,
                requests,
            });
        }

        Ok(loaded)
    }

    /// Reads one request document through the versioned loader and rejects an
    /// identifier that does not match the filename stem.
    pub fn load_request(&self, slug: &str, id: RequestId) -> Result<RequestSpec, StorageError> {
        let path = self.request_file(slug, id)?;
        if !path.is_file() {
            return Err(StorageError::InvalidEntry {
                path,
                reason: "request document does not exist".into(),
            });
        }
        let request = read_versioned::<RequestSpec>(&path)?;
        if request.id != id {
            return Err(StorageError::InvalidEntry {
                path,
                reason: format!("request id {} does not match file name {id}", request.id),
            });
        }
        Ok(request)
    }

    /// Lists request metadata with one directory enumeration per collection.
    ///
    /// A cached entry whose filename, modification time, and size all match is
    /// reused without opening the document. Everything else is parsed, and
    /// cached entries without a matching file are dropped. A refreshed index is
    /// marked dirty and, unless [`Self::defer_index_writes`] was called, written
    /// through [`Self::write_index_snapshot`].
    fn load_requests(
        &self,
        scope: LoadScope,
        slug: &str,
        folder_ids: &HashSet<FolderId>,
        issues: &mut Vec<StorageIssue>,
    ) -> Result<Vec<RequestEntry>, StorageError> {
        let requests_dir = self.requests_dir(slug)?;

        match fs::metadata(&requests_dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                issues.push(issue_for(&requests_dir, "requests path is not a directory"));
                return Ok(Vec::new());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if scope == LoadScope::Startup {
                    if let Err(error) = fs::create_dir_all(&requests_dir) {
                        issues.push(issue_for(&requests_dir, error.to_string()));
                        return Ok(Vec::new());
                    }
                } else {
                    return Ok(Vec::new());
                }
            }
            Err(error) => {
                issues.push(issue_for(&requests_dir, error.to_string()));
                return Ok(Vec::new());
            }
        }

        let entries = match fs::read_dir(&requests_dir) {
            Ok(entries) => entries,
            Err(error) => {
                issues.push(issue_for(&requests_dir, error.to_string()));
                return Ok(Vec::new());
            }
        };

        let documents = scan_request_documents(entries, &requests_dir, scope, issues);
        let previous = self.read_index(slug).ok();
        let mut cached: HashMap<Uuid, RequestIndexEntry> = previous
            .as_ref()
            .map(|index| {
                index
                    .entries
                    .iter()
                    .map(|entry| (entry.id.as_uuid(), entry.clone()))
                    .collect()
            })
            .unwrap_or_default();

        let mut requests = Vec::new();
        let mut index_entries = Vec::new();
        for (stem, document) in documents {
            let Some(stem_id) = parse_request_stem(&stem) else {
                issues.push(issue_for(&document.path, "request file name is not a UUID"));
                continue;
            };

            // Take the scanned fingerprint out of the document so a cache hit
            // can move it into the row instead of cloning it for each owner.
            let mut fingerprint = document.fingerprint;
            let cache_hit = match &fingerprint {
                Some(scanned) => cached
                    .remove(&stem_id)
                    .filter(|entry| entry.matches(scanned)),
                None => None,
            };
            if let Some(cached_entry) = cache_hit
                && let Some(fingerprint) = fingerprint.take()
            {
                // One summary and one fingerprint feed both the index row and
                // the sidebar entry; the request document is never opened.
                let mut summary = cached_entry.summary();
                if let Some(folder_id) = summary.folder_id
                    && !folder_ids.contains(&folder_id)
                {
                    issues.push(issue_for(
                        &document.path,
                        unknown_folder_message(&summary.name, folder_id),
                    ));
                    summary.folder_id = None;
                }
                index_entries.push(RequestIndexEntry::from_summary(
                    &summary,
                    fingerprint.clone(),
                ));
                requests.push(RequestEntry::Unloaded {
                    summary,
                    fingerprint,
                });
                continue;
            }

            let mut request = match read_versioned::<RequestSpec>(&document.path) {
                Ok(request) => request,
                Err(error) => {
                    push_error_issue(issues, &error);
                    continue;
                }
            };
            if request.id.as_uuid() != stem_id {
                issues.push(issue_for(
                    &document.path,
                    format!("request id {} does not match file name {stem}", request.id),
                ));
                continue;
            }
            if let Some(folder_id) = request.folder_id
                && !folder_ids.contains(&folder_id)
            {
                issues.push(issue_for(
                    &document.path,
                    unknown_folder_message(&request.name, folder_id),
                ));
                request.folder_id = None;
            }
            if let Some(fingerprint) = fingerprint {
                index_entries.push(RequestIndexEntry::from_spec(&request, fingerprint));
            }
            requests.push(RequestEntry::Loaded(Box::new(request)));
        }

        // Decorate once: `to_lowercase` allocates, so compute each key once
        // rather than inside every comparison.
        requests.sort_by_cached_key(|request| (request.name().to_lowercase(), request.id()));

        if self.cache_root.is_some() {
            // `RequestIndex::new` orders by identifier; sorting here as well
            // would repeat the same work.
            let index = RequestIndex::new(slug, index_entries);
            self.remember_reconciled_index(slug, index, previous.as_ref());
        }
        Ok(requests)
    }

    /// Reads the derived index for `slug`.
    ///
    /// A missing, corrupt, stale-version, or wrong-collection index is reported
    /// as an error because every caller can simply rebuild it.
    fn read_index(&self, slug: &str) -> Result<RequestIndex, StorageError> {
        let path = self
            .index_file(slug)
            .ok_or_else(|| StorageError::InvalidEntry {
                path: self.root.clone(),
                reason: "request caching is disabled".into(),
            })?;
        let contents = fs::read_to_string(&path).map_err(|error| io_error(&path, error))?;
        let index: RequestIndex =
            serde_json::from_str(&contents).map_err(|error| StorageError::Parse {
                path: path.clone(),
                format: "JSON",
                message: error.to_string(),
            })?;
        if index.index_version != INDEX_VERSION {
            return Err(StorageError::InvalidEntry {
                path,
                reason: format!(
                    "index_version {} is not supported version {INDEX_VERSION}",
                    index.index_version
                ),
            });
        }
        if index.collection_id != slug {
            return Err(StorageError::InvalidEntry {
                path,
                reason: format!(
                    "index collection id {:?} does not match {slug:?}",
                    index.collection_id
                ),
            });
        }
        Ok(index)
    }

    /// Writes one derived index atomically. A failure is caller-discardable and
    /// leaves any previous index in place.
    fn write_index(&self, slug: &str, index: &RequestIndex) -> Result<(), StorageError> {
        let Some(path) = self.index_file(slug) else {
            return Ok(());
        };
        write_document_atomic(&path, index).map(|_| ())
    }

    /// Keeps a freshly reconciled index in memory and marks it dirty.
    ///
    /// A store in the default mode writes the reconciled index immediately, so
    /// a caller that loads and then reads its cache sees the current snapshot.
    /// After [`Self::defer_index_writes`], reconciliation only records the
    /// snapshot and marks the collection dirty; the app queues it on the
    /// persistence worker once the window exists.
    fn remember_reconciled_index(
        &self,
        slug: &str,
        index: RequestIndex,
        previous: Option<&RequestIndex>,
    ) {
        let changed = previous != Some(&index);
        let deferred = {
            let mut state = self.lock_indexes();
            state.indexes.insert(slug.to_owned(), index);
            if changed {
                state.dirty.insert(slug.to_owned());
            } else {
                state.dirty.remove(slug);
            }
            state.deferred
        };
        if changed && !deferred {
            self.flush_index(slug);
        }
    }

    /// Stops load-time reconciliation from writing indexes inline.
    ///
    /// The app defers before opening a workspace so the first frame does not
    /// wait for one cache write per collection; it drains
    /// [`Self::dirty_index_slugs`] onto the persistence worker afterwards. A
    /// store used directly keeps the synchronous behavior, so a load followed
    /// by a cache read still finds the index.
    pub fn defer_index_writes(&self) {
        self.lock_indexes().deferred = true;
    }

    /// The collections whose in-memory index has not reached the cache yet.
    pub fn dirty_index_slugs(&self) -> Vec<String> {
        let mut slugs: Vec<String> = self.lock_indexes().dirty.iter().cloned().collect();
        slugs.sort();
        slugs
    }

    /// Replaces one collection's index from the current in-memory entries.
    ///
    /// This is the fallback when an entry cannot be updated in place, so it is
    /// never used by a mutation that knows which request changed. Loaded
    /// entries are recorded as stale and their fingerprints are read from the
    /// saved files when [`Self::write_index_snapshot`] runs, after any queued
    /// request writes ahead of it; unloaded entries keep the fingerprint
    /// validated at load time.
    pub fn rebuild_collection_index(&self, slug: &str, requests: &[RequestEntry]) {
        if self.cache_root.is_none() {
            return;
        }
        let mut entries = Vec::with_capacity(requests.len());
        let mut stale = HashSet::new();
        for request in requests {
            match request {
                RequestEntry::Loaded(spec) => {
                    entries.push(RequestIndexEntry::from_pending_spec(spec));
                    stale.insert(spec.id);
                }
                RequestEntry::Unloaded {
                    summary,
                    fingerprint,
                } => {
                    entries.push(RequestIndexEntry::from_summary(
                        summary,
                        fingerprint.clone(),
                    ));
                }
            }
        }
        let index = RequestIndex::new(slug, entries);
        let mut state = self.lock_indexes();
        state.indexes.insert(slug.to_owned(), index);
        if stale.is_empty() {
            state.stale.remove(slug);
        } else {
            state.stale.insert(slug.to_owned(), stale);
        }
        state.dirty.insert(slug.to_owned());
    }

    /// Updates one collection's cached entry for `request`.
    ///
    /// Returns `false` when the collection has no in-memory index, so the
    /// caller can rebuild that collection once. A loaded entry's fingerprint is
    /// recorded as stale and read from the saved file by
    /// [`Self::write_index_snapshot`], which runs after the request write on
    /// the persistence worker.
    pub fn upsert_index_entry(&self, slug: &str, request: &RequestEntry) -> bool {
        if self.cache_root.is_none() {
            return true;
        }
        let (entry, needs_fingerprint) = match request {
            RequestEntry::Loaded(spec) => (RequestIndexEntry::from_pending_spec(spec), true),
            RequestEntry::Unloaded {
                summary,
                fingerprint,
            } => (
                RequestIndexEntry::from_summary(summary, fingerprint.clone()),
                false,
            ),
        };
        let id = entry.id;
        let mut state = self.lock_indexes();
        let Some(index) = state.indexes.get_mut(slug) else {
            return false;
        };
        match index.entries.binary_search_by_key(&id, |entry| entry.id) {
            Ok(position) => index.entries[position] = entry,
            Err(position) => index.entries.insert(position, entry),
        }
        if needs_fingerprint {
            state.stale.entry(slug.to_owned()).or_default().insert(id);
        } else {
            let empty = match state.stale.get_mut(slug) {
                Some(stale) => {
                    stale.remove(&id);
                    stale.is_empty()
                }
                None => false,
            };
            if empty {
                state.stale.remove(slug);
            }
        }
        state.dirty.insert(slug.to_owned());
        true
    }

    /// Removes one request's cached entry.
    ///
    /// Returns `false` when the collection has no in-memory index, so the
    /// caller can rebuild that collection once.
    pub fn remove_index_entry(&self, slug: &str, id: RequestId) -> bool {
        if self.cache_root.is_none() {
            return true;
        }
        let mut state = self.lock_indexes();
        let Some(index) = state.indexes.get_mut(slug) else {
            return false;
        };
        index.entries.retain(|entry| entry.id != id);
        let empty = match state.stale.get_mut(slug) {
            Some(stale) => {
                stale.remove(&id);
                stale.is_empty()
            }
            None => false,
        };
        if empty {
            state.stale.remove(slug);
        }
        state.dirty.insert(slug.to_owned());
        true
    }

    /// Writes one collection's current index snapshot to the cache.
    ///
    /// Runs on the persistence worker. Fingerprints a mutation left stale are
    /// read from the request files first, so the cached metadata matches the
    /// bytes that were saved. A missing or unwritable cache leaves the
    /// collection dirty for a later retry and never surfaces as a save failure.
    pub fn write_index_snapshot(&self, slug: &str) -> Result<(), StorageError> {
        if self.cache_root.is_none() {
            return Ok(());
        }
        self.discard_superseded_indexes();
        let index = loop {
            let stale = {
                let mut state = self.lock_indexes();
                if !state.dirty.contains(slug) {
                    return Ok(());
                }
                let stale: Vec<RequestId> = state
                    .stale
                    .remove(slug)
                    .map(|ids| ids.into_iter().collect())
                    .unwrap_or_default();
                if stale.is_empty() {
                    let Some(index) = state.indexes.get(slug).cloned() else {
                        state.dirty.remove(slug);
                        return Ok(());
                    };
                    break index;
                }
                stale
            };
            for id in stale {
                self.refresh_index_entry_fingerprint(slug, id);
            }
        };
        match self.write_index(slug, &index) {
            Ok(()) => {
                let mut state = self.lock_indexes();
                if state.indexes.get(slug) == Some(&index) {
                    state.dirty.remove(slug);
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Reads one saved request's fingerprint into its cached entry. A request
    /// that no longer exists is removed from the index.
    fn refresh_index_entry_fingerprint(&self, slug: &str, id: RequestId) {
        let fingerprint = self.request_fingerprint(slug, id);
        let mut state = self.lock_indexes();
        let Some(index) = state.indexes.get_mut(slug) else {
            return;
        };
        match fingerprint {
            Some(fingerprint) => {
                if let Some(entry) = index.entries.iter_mut().find(|entry| entry.id == id) {
                    entry.set_fingerprint(&fingerprint);
                }
            }
            None => index.entries.retain(|entry| entry.id != id),
        }
    }

    /// Removes index files a collection rename superseded. Failures are
    /// ignored because the index is derived.
    fn discard_superseded_indexes(&self) {
        let superseded: Vec<String> = {
            let mut state = self.lock_indexes();
            state.superseded.drain().collect()
        };
        for slug in superseded {
            let Some(path) = self.index_file(&slug) else {
                continue;
            };
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
    }

    /// Writes every dirty index now, silently ignoring failures.
    ///
    /// Used by callers with no persistence worker (tests and a store used
    /// directly); the app queues [`Self::write_index_snapshot`] instead.
    pub fn flush_indexes(&self) {
        for slug in self.dirty_index_slugs() {
            let _ = self.write_index_snapshot(&slug);
        }
    }

    fn flush_index(&self, slug: &str) {
        let _ = self.write_index_snapshot(slug);
    }

    /// Removes one collection's cached index, if present. Failures are
    /// ignored because the index is derived.
    pub fn drop_index(&self, slug: &str) {
        {
            let mut state = self.lock_indexes();
            state.indexes.remove(slug);
            state.dirty.remove(slug);
            state.stale.remove(slug);
            state.superseded.remove(slug);
        }
        if let Some(path) = self.index_file(slug) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
    }

    /// Moves one collection's cached index to a new slug in memory, if there
    /// is one.
    ///
    /// The old cache file is removed and the new index written when the
    /// persistence worker drains the collection. Failures are ignored because
    /// the index is derived.
    pub fn rename_index(&self, from: &str, to: &str) {
        if self.cache_root.is_none() {
            return;
        }
        let (mut index, stale) = {
            let mut state = self.lock_indexes();
            let stale = state.stale.remove(from);
            state.dirty.remove(from);
            (state.indexes.remove(from), stale)
        };
        if index.is_none() {
            index = self.read_index(from).ok();
        }
        let mut state = self.lock_indexes();
        state.superseded.insert(from.to_owned());
        state.dirty.insert(to.to_owned());
        if let Some(stale) = stale {
            state.stale.insert(to.to_owned(), stale);
        }
        if let Some(mut index) = index {
            index.collection_id = to.to_owned();
            index.entries.sort_by_key(|a| a.id);
            state.indexes.insert(to.to_owned(), index);
        }
    }

    fn request_fingerprint(&self, slug: &str, id: RequestId) -> Option<FileFingerprint> {
        #[cfg(test)]
        fingerprint_stats::record();
        FileFingerprint::from_path(&self.request_file(slug, id).ok()?)
    }

    /// Loads every `environments/<slug>.json` document.
    ///
    /// The slug comes from the filename. Renaming an environment moves its
    /// file to the slug of the new name. Files that do not use a supported
    /// extension, or whose stem is not a safe slug, are reported and skipped.
    fn load_environments(
        &self,
        issues: &mut Vec<StorageIssue>,
    ) -> Result<(Vec<LoadedEnvironment>, Vec<String>), StorageError> {
        let environments_dir = self.environments_dir();
        cleanup_temporary_files(&environments_dir);
        let entries = match fs::read_dir(&environments_dir) {
            Ok(entries) => entries,
            Err(error) => return Err(io_error(&environments_dir, error)),
        };

        let mut loaded = Vec::new();
        let mut legacy = Vec::new();
        for (stem, path) in documents_by_stem(entries, &environments_dir, "environment", issues) {
            if !is_valid_slug(&stem) {
                issues.push(issue_for(&path, "invalid environment file name"));
                continue;
            }

            let environment = match read_versioned::<EnvironmentDocument>(&path) {
                Ok(document) => {
                    let (environment, needs_migration) = document.into_environment();
                    if needs_migration {
                        legacy.push(stem.clone());
                    }
                    environment
                }
                Err(error) => {
                    push_error_issue(issues, &error);
                    continue;
                }
            };
            loaded.push(LoadedEnvironment {
                slug: stem,
                environment,
            });
        }

        Ok((loaded, legacy))
    }

    /// Creates a collection with a unique slug derived from `name`.
    pub fn create_collection(&self, name: &str, order: u32) -> Result<Collection, StorageError> {
        let name = name.trim();
        let name = if name.is_empty() {
            "New Collection"
        } else {
            name
        };
        let slug = self.unique_slug(name)?;
        let mut collection = Collection::new(slug, name);
        collection.order = order;
        self.save_collection(&collection)?;
        Ok(collection)
    }

    /// Creates a request with default values in `slug`, returning the saved
    /// spec (including its new id).
    pub fn create_request(&self, slug: &str, name: &str) -> Result<RequestSpec, StorageError> {
        self.create_request_in(slug, name, None)
    }

    /// Creates a request with default values in `slug`, targeting `folder_id`
    /// or the collection root. The folder reference is recorded in the same
    /// write that creates the document.
    pub fn create_request_in(
        &self,
        slug: &str,
        name: &str,
        folder_id: Option<FolderId>,
    ) -> Result<RequestSpec, StorageError> {
        let name = name.trim();
        let name = if name.is_empty() { "New Request" } else { name };
        let mut request = RequestSpec::new(name);
        request.folder_id = folder_id;
        self.save_request(slug, &request)?;
        Ok(request)
    }

    /// Creates an environment with a unique slug derived from `name`, returning
    /// the slug and the saved environment.
    pub fn create_environment(&self, name: &str) -> Result<(String, Environment), StorageError> {
        let name = name.trim();
        let name = if name.is_empty() {
            "New Environment"
        } else {
            name
        };
        let slug = self.unique_environment_slug(name)?;
        let environment = Environment::new(name);
        self.save_environment(&slug, &environment)?;
        Ok((slug, environment))
    }

    /// Moves a collection directory from one slug to another.
    ///
    /// The caller computes `to` with [`Self::collection_slug_for`]. A
    /// filesystem failure leaves the old directory in place and is returned as
    /// an error; an existing destination is never overwritten.
    pub fn move_collection(&self, from: &str, to: &str) -> Result<(), StorageError> {
        let from_dir = self.collection_dir(from)?;
        let to_dir = self.collection_dir(to)?;
        fs::rename(&from_dir, &to_dir).map_err(|error| io_error(&from_dir, error))
    }

    /// Moves an environment document from one slug to another.
    ///
    /// A missing source document is an error, and a filesystem failure leaves
    /// the old file in place.
    pub fn move_environment(&self, from: &str, to: &str) -> Result<(), StorageError> {
        let from_json = self.environment_file(from)?;
        let to_json = self.environment_file(to)?;
        match fs::rename(&from_json, &to_json) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(StorageError::InvalidEntry {
                    path: from_json,
                    reason: "environment document does not exist".into(),
                })
            }
            Err(error) => Err(io_error(&from_json, error)),
        }
    }

    /// Saves collection metadata as JSON under the directory derived from
    /// [`Collection::id`]. A rename that changes the id moves the directory
    /// first with [`Self::move_collection`].
    pub fn save_collection(&self, collection: &Collection) -> Result<SaveReport, StorageError> {
        let path = self.collection_file(&collection.id)?;
        let requests_dir = self.requests_dir(&collection.id)?;
        fs::create_dir_all(&requests_dir).map_err(|error| io_error(&requests_dir, error))?;
        write_document_atomic(&path, collection)?;
        Ok(SaveReport::written(path))
    }

    /// Saves a request under its collection and id as JSON.
    pub fn save_request(
        &self,
        slug: &str,
        request: &RequestSpec,
    ) -> Result<SaveReport, StorageError> {
        let path = self.request_file(slug, request.id)?;
        let requests_dir = self.requests_dir(slug)?;
        fs::create_dir_all(&requests_dir).map_err(|error| io_error(&requests_dir, error))?;
        write_document_atomic(&path, request)?;
        Ok(SaveReport::written(path))
    }

    /// Saves an environment to `environments/<slug>.json`. A rename that
    /// changes the slug moves the file first with [`Self::move_environment`].
    ///
    /// Private values are written to the machine-local document first; if that
    /// write fails, the environment document is left byte-identical.
    pub fn save_environment(
        &self,
        slug: &str,
        environment: &Environment,
    ) -> Result<SaveReport, StorageError> {
        self.persist_private_values(PrivateScope::Environment(environment))?;
        let path = self.environment_file(slug)?;
        write_document_atomic(&path, &EnvironmentDocument::from_environment(environment))?;
        self.prune_private_values(PrivateScope::Environment(environment))?;
        Ok(SaveReport::written(path))
    }

    /// Writes only the machine-local values owned by the workspace defaults,
    /// leaving every workspace document untouched.
    ///
    /// Background autosave uses this before scheduling the document write, so
    /// a failed local write can stop the document write from happening.
    pub fn save_private_defaults(&self, workspace: &Workspace) -> Result<(), StorageError> {
        self.persist_private_values(PrivateScope::Defaults(workspace))
    }

    /// Writes only the machine-local values owned by one environment, leaving
    /// every workspace document untouched.
    pub fn save_private_environment(&self, environment: &Environment) -> Result<(), StorageError> {
        self.persist_private_values(PrivateScope::Environment(environment))
    }

    /// Removes workspace-default entries the workspace no longer lists, after
    /// the background writer reports `workspace.json` as written.
    ///
    /// The background path writes the document itself, so this is the second
    /// half of the ordering [`Self::save_workspace`] performs in one call.
    pub fn prune_private_defaults(&self, workspace: &Workspace) -> Result<(), StorageError> {
        self.prune_private_values(PrivateScope::Defaults(workspace))
    }

    /// Removes environment entries the environment no longer lists, after the
    /// background writer reports its document as written.
    pub fn prune_private_environment(&self, environment: &Environment) -> Result<(), StorageError> {
        self.prune_private_values(PrivateScope::Environment(environment))
    }

    /// Saves `workspace.json`.
    ///
    /// Private values are written to the machine-local document first; if that
    /// write fails, `workspace.json` is left byte-identical.
    pub fn save_workspace(&self, workspace: &Workspace) -> Result<SaveReport, StorageError> {
        self.remember_workspace(workspace);
        self.persist_private_values(PrivateScope::Defaults(workspace))?;
        let path = self.workspace_file();
        write_document_atomic(&path, &WorkspaceDocument::from_workspace(workspace))?;
        self.prune_private_values(PrivateScope::Defaults(workspace))?;
        Ok(SaveReport::written(path))
    }

    /// Saves the workspace and every loaded collection, request, and
    /// environment. Entries that failed to load are absent from the lists and
    /// are left untouched.
    ///
    /// Every requested document is attempted; each failure is named in the
    /// report so one unwritable file does not hide the writes that succeeded.
    /// The returned error is reserved for the root directory itself being
    /// unavailable, which makes every further write meaningless.
    pub fn save_all(
        &self,
        workspace: &Workspace,
        collections: &[LoadedCollection],
        environments: &[LoadedEnvironment],
    ) -> Result<SaveReport, StorageError> {
        ensure_dir(&self.root)?;
        let mut report = SaveReport::default();
        report.absorb(self.save_workspace(workspace), self.workspace_file());
        report.append(self.save_collections(collections));
        report.append(self.save_environments(environments));
        Ok(report)
    }

    /// Saves every loaded collection and request without touching
    /// `workspace.json`. This is used for a re-save after a failure when the
    /// workspace metadata file itself could not be loaded.
    pub fn save_collections(&self, collections: &[LoadedCollection]) -> SaveReport {
        let mut report = SaveReport::default();
        for loaded in collections {
            let collection_path = self
                .collection_file(&loaded.collection.id)
                .unwrap_or_else(|_| self.collections_dir());
            report.absorb(self.save_collection(&loaded.collection), collection_path);
            for request in &loaded.requests {
                // Only a loaded entry has full contents. Skipping an unloaded
                // one keeps its file byte-for-byte untouched.
                if let Some(request) = request.spec() {
                    report.absorb(
                        self.save_request(&loaded.collection.id, request),
                        self.collections_dir(),
                    );
                }
            }
        }
        report
    }

    /// Deletes a collection directory and everything under it.
    pub fn delete_collection(&self, slug: &str) -> Result<(), StorageError> {
        let dir = self.collection_dir(slug)?;
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(&dir, error)),
        }
    }

    /// Cascade-deletes the folder subtree identified by `folder_ids`.
    ///
    /// The updated collection document is written first; that write is the
    /// commit point. Only then are the subtree's request files deleted. A
    /// collection write failure leaves `loaded` and every request file
    /// untouched. A request file that cannot be deleted stays loaded at the
    /// collection root with its folder reference cleared, and is reported in
    /// the returned issues. `folder_ids` must contain the whole subtree, so
    /// callers pass the folder and every descendant.
    pub fn delete_folder_subtree(
        &self,
        loaded: &mut LoadedCollection,
        folder_ids: &[FolderId],
    ) -> Result<Vec<StorageIssue>, StorageError> {
        let removed: HashSet<FolderId> = folder_ids.iter().copied().collect();
        let mut updated = loaded.collection.clone();
        updated
            .folders
            .retain(|folder| !removed.contains(&folder.id));
        let mut issues = self.save_collection(&updated)?.into_issues();
        loaded.collection = updated;

        let doomed: Vec<RequestId> = loaded
            .requests
            .iter()
            .filter(|request| {
                request
                    .folder_id()
                    .is_some_and(|folder_id| removed.contains(&folder_id))
            })
            .map(|request| request.id())
            .collect();
        // Every attempted id is skipped by the sweep below, so a failed delete
        // is reported once and left for the next load to re-root.
        let attempted: HashSet<Uuid> = doomed.iter().map(|id| id.as_uuid()).collect();

        for id in doomed {
            match self.delete_request(&loaded.collection.id, id) {
                Ok(()) => loaded.requests.retain(|request| request.id() != id),
                Err(error) => {
                    issues.push(issue_for(
                        error.path().unwrap_or(&self.root),
                        format!(
                            "request {id} could not be deleted: {}; moved to the collection root",
                            error.detail()
                        ),
                    ));
                    if let Some(request) = loaded
                        .requests
                        .iter_mut()
                        .find(|request| request.id() == id)
                    {
                        request.set_folder_id(None);
                    }
                }
            }
        }
        self.sweep_deleted_folder_documents(
            &loaded.collection.id,
            &removed,
            &attempted,
            &mut issues,
        );
        Ok(issues)
    }

    /// Removes request documents that name a folder in `removed` but were not
    /// part of the loaded request list, such as documents the typed loader
    /// rejected.
    ///
    /// Only a syntactically valid JSON document whose `folder_id` is a UUID can
    /// be attributed; malformed documents and documents outside the subtree
    /// keep their bytes. Ids already attempted by the caller are skipped so a
    /// failure is not reported twice.
    fn sweep_deleted_folder_documents(
        &self,
        slug: &str,
        removed: &HashSet<FolderId>,
        attempted: &HashSet<Uuid>,
        issues: &mut Vec<StorageIssue>,
    ) {
        let dir = match self.requests_dir(slug) {
            Ok(dir) => dir,
            Err(error) => {
                issues.push(issue_for(
                    error.path().unwrap_or(&self.root),
                    error.detail().to_owned(),
                ));
                return;
            }
        };
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                issues.push(issue_for(&dir, error.to_string()));
                return;
            }
        };
        let documents = documents_by_stem(entries, &dir, "request", issues);
        let candidates: Vec<(String, PathBuf)> = documents
            .into_iter()
            .filter(|(stem, _)| parse_request_stem(stem).is_some_and(|id| !attempted.contains(&id)))
            .collect();
        if candidates.is_empty() {
            return;
        }

        for (stem, path) in candidates {
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(reference) = serde_json::from_slice::<FolderReference>(&bytes) else {
                continue;
            };
            let Some(folder_id) = reference.folder_id else {
                continue;
            };
            if !removed.contains(&folder_id) {
                continue;
            }
            if let Err(error) = remove_document(&path) {
                issues.push(issue_for(
                    error.path().unwrap_or(&path),
                    format!("request {stem} could not be deleted: {}", error.detail()),
                ));
            }
        }
    }

    /// Deletes one request file, whichever container extension it uses.
    pub fn delete_request(&self, slug: &str, id: RequestId) -> Result<(), StorageError> {
        remove_document(&self.request_file(slug, id)?)
    }

    /// Saves every loaded environment without touching `workspace.json`.
    pub fn save_environments(&self, environments: &[LoadedEnvironment]) -> SaveReport {
        let mut report = SaveReport::default();
        for loaded in environments {
            let path = self
                .environment_file(&loaded.slug)
                .unwrap_or_else(|_| self.environments_dir());
            report.absorb(
                self.save_environment(&loaded.slug, &loaded.environment),
                path,
            );
        }
        report
    }

    /// Deletes one environment file, whichever container extension it uses.
    ///
    /// The environment's machine-local values are removed as well. The
    /// environment identity is read from its document before the file is
    /// deleted; a document that cannot be read leaves the local entry in place
    /// rather than guessing, and the deletion still succeeds.
    pub fn delete_environment(&self, slug: &str) -> Result<(), StorageError> {
        let path = self.environment_file(slug)?;
        let environment_id = read_versioned::<EnvironmentDocument>(&path)
            .ok()
            .map(|document| document.id)
            .filter(|id| !id.is_nil());
        remove_document(&path)?;
        if let Some(environment_id) = environment_id {
            let workspace_id = read_versioned::<WorkspaceDocument>(&self.workspace_file())
                .ok()
                .map(|document| document.id)
                .filter(|id| !id.is_nil());
            if let Some(workspace_id) = workspace_id {
                self.forget_environment_values(workspace_id, environment_id)?;
            }
        }
        Ok(())
    }

    /// Removes one environment's entry from the machine-local document.
    fn forget_environment_values(
        &self,
        workspace_id: Uuid,
        environment_id: Uuid,
    ) -> Result<(), StorageError> {
        let mut secrets = match self.load_secrets_document(workspace_id)? {
            Some(secrets) => secrets,
            None => return Ok(()),
        };
        if secrets.environments.remove(&environment_id).is_none() {
            return Ok(());
        }
        if let Some(data_home) = self.data_home.clone() {
            let store = SecretsStore::resolve_in(&self.root, workspace_id, Some(data_home))
                .ok_or_else(|| StorageError::InvalidEntry {
                    path: self.root.clone(),
                    reason:
                        "the machine-local secrets document cannot be created for this workspace"
                            .into(),
                })?;
            store.save(&secrets)?;
        } else {
            *self
                .memory_secrets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = secrets;
        }
        Ok(())
    }

    /// The slug a collection would receive if renamed to `name`, excluding
    /// `current` from the collision scan.
    ///
    /// A name that slugifies to `current` returns `current`, so a case-only or
    /// punctuation-only rename needs no directory move. A name whose slug is
    /// used by another collection receives the next `-2`, `-3`, … variant.
    pub fn collection_slug_for(&self, name: &str, current: &str) -> Result<String, StorageError> {
        self.unique_slug_in(&self.collections_dir(), name, "collection", Some(current))
    }

    /// The slug an environment would receive if renamed to `name`, excluding
    /// `current` from the collision scan. See [`Self::collection_slug_for`].
    pub fn environment_slug_for(&self, name: &str, current: &str) -> Result<String, StorageError> {
        self.unique_slug_in(&self.environments_dir(), name, "environment", Some(current))
    }

    fn unique_slug(&self, name: &str) -> Result<String, StorageError> {
        self.unique_slug_in(&self.collections_dir(), name, "collection", None)
    }

    fn unique_environment_slug(&self, name: &str) -> Result<String, StorageError> {
        self.unique_slug_in(&self.environments_dir(), name, "environment", None)
    }

    fn unique_slug_in(
        &self,
        dir: &Path,
        name: &str,
        fallback: &str,
        current: Option<&str>,
    ) -> Result<String, StorageError> {
        let base = slugify(name, fallback);
        let current = current.map(str::to_lowercase);
        let mut taken = Vec::new();
        match fs::read_dir(dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        let name = name
                            .strip_suffix(&format!(".{DOCUMENT_EXTENSION}"))
                            .unwrap_or(name);
                        let name = name.to_lowercase();
                        if current.as_ref() != Some(&name) {
                            taken.push(name);
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(dir, error)),
        }

        if !taken.iter().any(|slug| slug == &base.to_lowercase()) {
            return Ok(base);
        }
        for suffix in 2.. {
            let candidate = with_suffix(&base, &format!("-{suffix}"), fallback);
            if !taken.iter().any(|slug| slug == &candidate.to_lowercase()) {
                return Ok(candidate);
            }
        }
        unreachable!("suffix space is unbounded")
    }
}

impl Drop for WorkspaceStore {
    fn drop(&mut self) {
        // Index updates are best effort. Flushing here makes a shutdown after
        // an in-memory mutation leave no stale metadata behind; a failure is
        // already silent.
        self.flush_indexes();
    }
}

/// Validates a collection's in-memory folder list and returns the identifiers
/// that survived.
///
/// A repeated identifier keeps the first entry and excludes later ones. A
/// folder whose parent is missing, or a folder that closes a parent cycle, is
/// placed at the collection root. Every repair is reported once and no file is
/// written, so a hand-edited document keeps its bytes until an explicit save.
/// Siblings are ordered by lowercase name and then identifier.
fn resolve_folders(
    collection: &mut Collection,
    collection_path: &Path,
    issues: &mut Vec<StorageIssue>,
) -> HashSet<FolderId> {
    let mut seen = HashSet::new();
    let mut kept = Vec::with_capacity(collection.folders.len());
    let mut duplicates = Vec::new();
    for folder in std::mem::take(&mut collection.folders) {
        if seen.insert(folder.id) {
            kept.push(folder);
        } else {
            duplicates.push(folder.id);
        }
    }
    collection.folders = kept;
    for id in duplicates {
        issues.push(issue_for(
            collection_path,
            format!("duplicate folder identifier {id}; the later entry was ignored"),
        ));
    }

    let mut parent_of: HashMap<FolderId, Option<FolderId>> = collection
        .folders
        .iter()
        .map(|folder| (folder.id, folder.parent_id))
        .collect();
    let mut ids: Vec<FolderId> = parent_of.keys().copied().collect();
    ids.sort();

    for id in ids {
        let mut visited = HashSet::from([id]);
        // The folder whose remaining parent edge is broken: the chain start,
        // or the child of the missing or repeated parent.
        let mut child = id;
        let mut missing_parent = None;
        let mut cycle_at = None;
        while let Some(parent) = parent_of[&child] {
            if !parent_of.contains_key(&parent) {
                missing_parent = Some(parent);
                break;
            }
            if !visited.insert(parent) {
                cycle_at = Some(parent);
                break;
            }
            child = parent;
        }

        if let Some(parent) = missing_parent {
            let name = collection
                .folder(child)
                .map(|folder| folder.name.clone())
                .unwrap_or_default();
            parent_of.insert(child, None);
            if let Some(folder) = collection.folder_mut(child) {
                folder.parent_id = None;
            }
            issues.push(issue_for(
                collection_path,
                format!(
                    "folder {name:?} refers to missing parent folder {parent}; moved to the collection root"
                ),
            ));
        } else if let Some(node) = cycle_at {
            let name = collection
                .folder(node)
                .map(|folder| folder.name.clone())
                .unwrap_or_default();
            parent_of.insert(node, None);
            if let Some(folder) = collection.folder_mut(node) {
                folder.parent_id = None;
            }
            issues.push(issue_for(
                collection_path,
                format!("folder {name:?} is part of a parent cycle; moved to the collection root"),
            ));
        }
    }

    collection.folders.sort_by(|a, b| {
        a.parent_id
            .cmp(&b.parent_id)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });

    parent_of.into_keys().collect()
}

/// Returns whether `slug` is a single, safe path component.
pub fn is_valid_slug(slug: &str) -> bool {
    if slug.is_empty() || slug == "." || slug == ".." || slug.contains(['/', '\\', ':', '\0']) {
        return false;
    }

    let mut components = Path::new(slug).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// Parses a request filename stem into the UUID used as its identity.
/// The issue message recorded when a request names a folder the collection
/// no longer has. Startup loading and selection loading share the wording.
pub fn unknown_folder_message(name: &str, folder_id: FolderId) -> String {
    format!("request {name:?} refers to unknown folder {folder_id}; moved to the collection root")
}

pub fn parse_request_stem(stem: &str) -> Option<Uuid> {
    Uuid::parse_str(stem).ok()
}

/// Builds a readable, filesystem-safe slug from a display name. `fallback` is
/// used when the name has no alphanumeric characters.
fn slugify(name: &str, fallback: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for character in name.trim().to_lowercase().chars() {
        if character.is_alphanumeric() {
            slug.push(character);
            pending_dash = false;
        } else if !slug.is_empty() && !pending_dash {
            slug.push('-');
            pending_dash = true;
        }
    }
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { fallback } else { slug };
    let slug = truncate_chars(slug, MAX_SLUG_CHARS);
    if is_reserved_name(&slug) {
        format!("_{}", truncate_chars(&slug, MAX_SLUG_CHARS - 1))
    } else {
        slug
    }
}

fn with_suffix(base: &str, suffix: &str, fallback: &str) -> String {
    let max_base = MAX_SLUG_CHARS.saturating_sub(suffix.chars().count());
    let truncated = truncate_chars(base, max_base);
    let base = truncated.trim_end_matches('-');
    let base = if base.is_empty() { fallback } else { base };
    format!("{base}{suffix}")
}

fn is_reserved_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "con" | "prn" | "aux" | "nul" | "clock$")
        || (name.len() == 4
            && (name.starts_with("com") || name.starts_with("lpt"))
            && name.as_bytes()[3].is_ascii_digit()
            && name.as_bytes()[3] != b'0')
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// `path` relative to `root` when it canonically lies inside it.
///
/// Both sides are canonicalized first, so `..`, a symlink, and a differently
/// spelled root are resolved before comparing. Windows path components compare
/// case-insensitively.
fn relative_under(root: &Path, path: &Path) -> Option<PathBuf> {
    let root = fs::canonicalize(root).ok()?;
    let path = fs::canonicalize(path).ok()?;
    let root_parts: Vec<Component<'_>> = root.components().collect();
    let path_parts: Vec<Component<'_>> = path.components().collect();
    if path_parts.len() <= root_parts.len() {
        return None;
    }
    let inside = root_parts
        .iter()
        .zip(&path_parts)
        .all(|(root, path)| components_match(root, path));
    if !inside {
        return None;
    }
    let mut relative = PathBuf::new();
    for component in &path_parts[root_parts.len()..] {
        relative.push(component.as_os_str());
    }
    Some(relative)
}

fn components_match(first: &Component<'_>, second: &Component<'_>) -> bool {
    match (first, second) {
        (Component::Prefix(first), Component::Prefix(second)) => first.kind() == second.kind(),
        (Component::RootDir, Component::RootDir) | (Component::CurDir, Component::CurDir) => true,
        (Component::ParentDir, Component::ParentDir) => true,
        (Component::Normal(first), Component::Normal(second)) => {
            if cfg!(windows) {
                first.eq_ignore_ascii_case(second)
            } else {
                first == second
            }
        }
        _ => false,
    }
}

/// A path with `/` separators, the form a document records.
fn slash_path(path: &Path) -> String {
    let mut slash = String::new();
    for component in path.components() {
        if let Component::Normal(part) = component {
            if !slash.is_empty() {
                slash.push('/');
            }
            slash.push_str(&part.to_string_lossy());
        }
    }
    slash
}

/// Orders collections the way a workspace presents them: by `order`, then
/// lowercased display name, then identifier.
///
/// Shared by the startup load and the read-only structure load so both sort
/// identically.
fn sort_collections(collections: &mut [LoadedCollection]) {
    collections.sort_by(|a, b| {
        a.collection
            .order
            .cmp(&b.collection.order)
            .then_with(|| {
                a.collection
                    .name
                    .to_lowercase()
                    .cmp(&b.collection.name.to_lowercase())
            })
            .then_with(|| a.collection.id.cmp(&b.collection.id))
    });
}

pub(crate) fn ensure_dir(path: &Path) -> Result<(), StorageError> {
    fs::create_dir_all(path).map_err(|error| io_error(path, error))
}

pub(crate) fn io_error(path: &Path, error: std::io::Error) -> StorageError {
    StorageError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

/// Captures a path's metadata stamp; `None` means the path does not exist.
///
/// Any other metadata failure is an error: the structure signature must never
/// shrink silently because a directory could not be inspected.
fn structure_stamp(path: &Path) -> Result<Option<StructureStamp>, StorageError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(StructureStamp::from_metadata(&metadata))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, error)),
    }
}

/// Fingerprints the request documents in one `requests/` directory.
///
/// The set of names — not any file's contents — is what the structure
/// signature tracks. Matching follows the loader: a request is a `.json`
/// file, and atomic-write residue and directories are ignored. `None` means
/// the directory does not exist. Names are hashed in sorted order, with a
/// separator between them, so one directory always yields one value.
fn request_file_set(dir: &Path) -> Result<Option<u64>, StorageError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(dir, error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| io_error(dir, error))?;
        let path = entry.path();
        if is_temporary_path(&path) {
            continue;
        }
        let file_type = entry.file_type().map_err(|error| io_error(&path, error))?;
        if !file_type.is_file() {
            continue;
        }
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            continue;
        };
        if extension != DOCUMENT_EXTENSION {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            // A request cannot load under a non-UTF-8 name, so leaving it out
            // of the signature cannot hide a sidebar change.
            continue;
        };
        names.push(name.to_owned());
    }
    names.sort_unstable();
    let mut hasher = DefaultHasher::new();
    for name in &names {
        hasher.write(name.as_bytes());
        hasher.write_u8(0xff);
    }
    Ok(Some(hasher.finish()))
}

pub(crate) fn issue_for(path: &Path, message: impl Into<String>) -> StorageIssue {
    StorageIssue {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

fn push_error_issue(issues: &mut Vec<StorageIssue>, error: &StorageError) {
    if let Some(issue) = StorageIssue::from_error(error) {
        issues.push(issue);
    }
}

/// A document that carries a `schema_version` this build can check.
pub trait Versioned {
    fn schema_version(&self) -> u32;
}

impl Versioned for Workspace {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

impl Versioned for WorkspaceDocument {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

impl Versioned for EnvironmentDocument {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

impl Versioned for Collection {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

impl Versioned for RequestSpec {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

impl Versioned for Environment {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

/// Reads one JSON document and rejects a newer `schema_version`.
///
/// The text is parsed once. `schema_version` is read from that value and
/// checked before the typed document is decoded, so a document from a newer
/// build reports "unsupported schema" even when its shape is undecodable here.
pub(crate) fn read_versioned<T: DeserializeOwned + Versioned>(
    path: &Path,
) -> Result<T, StorageError> {
    let contents = fs::read_to_string(path).map_err(|error| io_error(path, error))?;
    parse_versioned(path, &contents)
}

/// Parses the text of one document, rejecting a newer `schema_version`.
///
/// This is [`read_versioned`] for a caller that reads the file itself and
/// needs to classify a read failure (a missing entry, for example) before
/// handing the text here.
pub(crate) fn parse_versioned<T: DeserializeOwned + Versioned>(
    path: &Path,
    contents: &str,
) -> Result<T, StorageError> {
    let parsed: serde_json::Value =
        serde_json::from_str(contents).map_err(|error| StorageError::Parse {
            path: path.to_path_buf(),
            format: "JSON",
            message: error.to_string(),
        })?;
    if let Some(found) = parsed
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        && found > u64::from(SCHEMA_VERSION)
    {
        return Err(StorageError::UnsupportedSchema {
            path: path.to_path_buf(),
            found: found.min(u64::from(u32::MAX)) as u32,
            supported: SCHEMA_VERSION,
        });
    }
    // Decode from the value already parsed. The typed-shape error text loses
    // the line and column that `from_str` adds, but the variant and path stay
    // the same, so the message still names the document.
    let value: T = serde_json::from_value(parsed).map_err(|error| StorageError::Parse {
        path: path.to_path_buf(),
        format: "JSON",
        message: error.to_string(),
    })?;
    if value.schema_version() > SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchema {
            path: path.to_path_buf(),
            found: value.schema_version(),
            supported: SCHEMA_VERSION,
        });
    }
    Ok(value)
}

/// What [`JsonStore::load`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome<T> {
    /// The document does not exist, or the path is not a readable file.
    Absent,
    /// The document exists and parsed.
    Loaded(T),
}

/// One machine-local JSON document addressed by its file path.
///
/// The store owns root/version/write plumbing only: it reads through
/// [`read_versioned`], so a newer `schema_version` is rejected the same way for
/// every document, and it writes through [`persist_bytes_atomic`], the single
/// atomic temp-file-and-rename path. Each document's own facade keeps its
/// tolerance policy and its `Loaded*` result type.
#[derive(Debug, Clone)]
pub struct JsonStore {
    path: PathBuf,
}

impl JsonStore {
    /// A store for an explicit document path.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// A store for `file` inside `root`.
    pub fn in_dir(root: impl Into<PathBuf>, file: &str) -> Self {
        Self {
            path: root.into().join(file),
        }
    }

    /// The document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes atomic-write residue beside the document. Best-effort.
    pub fn cleanup(&self) {
        if let Some(directory) = self.path.parent() {
            cleanup_temporary_files(directory);
        }
    }

    /// Reads the document, rejecting a newer schema. Residue from an
    /// interrupted write beside it is removed first. A missing or non-file path
    /// is [`LoadOutcome::Absent`], not an error.
    pub fn load<T: DeserializeOwned + Versioned>(&self) -> Result<LoadOutcome<T>, StorageError> {
        self.cleanup();
        if !self.path.is_file() {
            return Ok(LoadOutcome::Absent);
        }
        read_versioned::<T>(&self.path).map(LoadOutcome::Loaded)
    }

    /// Serializes `value` exactly as [`write_document_atomic`] does: pretty
    /// JSON with one trailing newline.
    pub fn encode<T: Serialize>(&self, value: &T) -> Result<Vec<u8>, StorageError> {
        let mut contents =
            serde_json::to_string_pretty(value).map_err(|error| StorageError::Serialize {
                path: self.path.clone(),
                message: error.to_string(),
            })?;
        contents.push('\n');
        Ok(contents.into_bytes())
    }

    /// Serializes `workspace.json` as the workspace writer does, keeping
    /// private values out of the document. Callers that persist a workspace
    /// outside [`WorkspaceStore`] use this rather than [`Self::encode`].
    pub fn encode_workspace(&self, workspace: &Workspace) -> Result<Vec<u8>, StorageError> {
        self.encode(&WorkspaceDocument::from_workspace(workspace))
    }

    /// Serializes an environment document as the workspace writer does,
    /// keeping private values out of the document.
    pub fn encode_environment(&self, environment: &Environment) -> Result<Vec<u8>, StorageError> {
        self.encode(&EnvironmentDocument::from_environment(environment))
    }

    /// Encoded bytes straight to the atomic writer.
    pub fn write_encoded(&self, bytes: &[u8]) -> Result<(), StorageError> {
        persist_bytes_atomic(&self.path, bytes)
    }

    /// Serializes and atomically replaces the document.
    pub fn write<T: Serialize>(&self, value: &T) -> Result<(), StorageError> {
        let bytes = self.encode(value)?;
        self.write_encoded(&bytes)
    }
}

/// Suffix of an atomic write's temporary file. The name is recognizable on
/// purpose: `cleanup_temporary_files` removes residue an interrupted write left
/// behind, and `.gitignore` hides it in a workspace under version control.
pub(crate) const TEMP_SUFFIX: &str = ".posthaste-tmp";

/// Writes one document as pretty-printed JSON with a trailing newline.
///
/// The content is serialized before the file is touched and written through
/// [`persist_bytes_atomic`], so an interrupted write leaves the previous
/// document intact.
pub(crate) fn write_document_atomic<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), StorageError> {
    JsonStore::at(path).write(value)
}

/// Replaces `path` with `bytes` by writing a temporary sibling and renaming it.
///
/// This is the only place that builds a temporary file for a document write.
/// The temporary file carries [`TEMP_SUFFIX`] so an interrupted write is
/// recognizable and removable by [`cleanup_temporary_files`], and it is created
/// in the destination directory so the final rename stays on one filesystem.
///
/// The rename makes the replacement atomic against process interruption: a
/// crash leaves either the previous complete file or the new one. Nothing is
/// flushed to the device, so a power loss can still lose the newest write; see
/// the module documentation for the durability contract.
pub(crate) fn persist_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let parent = path.parent().ok_or_else(|| StorageError::InvalidEntry {
        path: path.to_path_buf(),
        reason: "destination has no parent directory".into(),
    })?;
    ensure_dir(parent)?;

    let mut temp = tempfile::Builder::new()
        .prefix(".posthaste-")
        .suffix(TEMP_SUFFIX)
        .tempfile_in(parent)
        .map_err(|error| io_error(path, error))?;
    temp.write_all(bytes)
        .map_err(|error| io_error(path, error))?;
    temp.flush().map_err(|error| io_error(path, error))?;
    temp.persist(path)
        .map_err(|error| io_error(path, error.error))?;
    Ok(())
}

/// Renames a damaged document out of the way and returns its preserved path.
///
/// The new name is `<name>.corrupt-<unix-millis>`. A name that already exists
/// gets `-2`, `-3`, ... appended, so an earlier quarantine is never replaced,
/// even within the same millisecond. A rename keeps the original bytes on disk
/// and removes the damaged path, so a later save cannot target it.
fn quarantine_document(path: &Path) -> Result<PathBuf, StorageError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| StorageError::InvalidEntry {
            path: path.to_path_buf(),
            reason: "document name is not valid UTF-8".into(),
        })?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    for attempt in 1.. {
        let suffix = if attempt == 1 {
            format!("{QUARANTINE_MARKER}{millis}")
        } else {
            format!("{QUARANTINE_MARKER}{millis}-{attempt}")
        };
        let candidate = path.with_file_name(format!("{name}{suffix}"));
        if candidate.exists() {
            continue;
        }
        return fs::rename(path, &candidate)
            .map(|()| candidate)
            .map_err(|error| io_error(path, error));
    }
    unreachable!("suffix space is unbounded")
}

/// Whether `path` is lexically inside `root`.
///
/// `Path::starts_with` compares components only, so a path that leaves the root
/// through `..` and names something there would otherwise pass. Every component
/// after the root prefix is required to be a normal name.
pub(crate) fn is_beneath(root: &Path, path: &Path) -> bool {
    if !path.starts_with(root) {
        return false;
    }
    let root_components = root.components().count();
    path.components()
        .skip(root_components)
        .all(|component| !matches!(component, Component::ParentDir))
}

/// Whether a file name carries the quarantine marker and timestamp.
///
/// The accepted forms are `<stem>.corrupt-<millis>` and
/// `<stem>.corrupt-<millis>-<n>`, with a non-empty stem and decimal numbers.
fn is_quarantine_name(name: &str) -> bool {
    let Some((stem, suffix)) = name.rsplit_once(QUARANTINE_MARKER) else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    let mut parts = suffix.split('-');
    let Some(millis) = parts.next() else {
        return false;
    };
    if !is_decimal(millis) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(attempt) if is_decimal(attempt) && parts.next().is_none() => true,
        _ => false,
    }
}

fn is_decimal(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `path` names atomic-write residue, by its [`TEMP_SUFFIX`].
fn is_temporary_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(TEMP_SUFFIX))
}

/// Removes atomic-write residue from a directory the app owns.
///
/// Only files whose name ends with [`TEMP_SUFFIX`] are removed; every other
/// file is left alone. Best-effort by design: a file that cannot be removed
/// now is simply retried the next time the directory is loaded, and failing to
/// clean residue must never fail a load.
pub(crate) fn cleanup_temporary_files(directory: &Path) {
    let Ok(read_dir) = fs::read_dir(directory) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if is_temporary_path(&path) && path.is_file() {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Lists one document per `.json` file stem in `read_dir`. Files with any other
/// extension are ignored. Stems are returned in sorted order so issues and
/// loads are deterministic.
pub(crate) fn documents_by_stem(
    read_dir: fs::ReadDir,
    dir: &Path,
    kind: &str,
    issues: &mut Vec<StorageIssue>,
) -> Vec<(String, PathBuf)> {
    let mut documents: HashMap<String, PathBuf> = HashMap::new();
    for entry in read_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(issue_for(dir, error.to_string()));
                continue;
            }
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            continue;
        };
        if extension != DOCUMENT_EXTENSION {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            issues.push(issue_for(
                &path,
                format!("{kind} file name is not valid UTF-8"),
            ));
            continue;
        };
        documents.insert(stem.to_owned(), path);
    }

    let mut documents: Vec<(String, PathBuf)> = documents.into_iter().collect();
    documents.sort_by(|a, b| a.0.cmp(&b.0));
    documents
}

/// The one field folder deletion needs from a request document, read without
/// enforcing the request schema so documents the typed loader rejects can
/// still be attributed to a deleted folder.
#[derive(serde::Deserialize)]
struct FolderReference {
    #[serde(default)]
    folder_id: Option<FolderId>,
}

/// One request file found while scanning a collection's requests directory.
struct ScannedRequest {
    path: PathBuf,
    /// Present when the file's metadata could be read.
    fingerprint: Option<FileFingerprint>,
}

/// Lists one request document per `.json` file stem. Each carries the
/// fingerprint used for cache reuse.
///
/// Atomic-write residue is skipped. At startup it is removed during this same
/// enumeration; a structure reload leaves it in place. A failed removal is
/// silent so it is retried on the next startup. Files are returned in file-stem
/// order, which keeps issue order deterministic.
fn scan_request_documents(
    read_dir: fs::ReadDir,
    dir: &Path,
    scope: LoadScope,
    issues: &mut Vec<StorageIssue>,
) -> Vec<(String, ScannedRequest)> {
    let mut documents: HashMap<String, ScannedRequest> = HashMap::new();
    for entry in read_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(issue_for(dir, error.to_string()));
                continue;
            }
        };
        let path = entry.path();
        if is_temporary_path(&path) {
            if scope == LoadScope::Startup && path.is_file() {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        let is_file = match entry.file_type() {
            Ok(file_type) => file_type.is_file(),
            Err(error) => {
                issues.push(issue_for(&path, error.to_string()));
                continue;
            }
        };
        if !is_file {
            continue;
        }
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            continue;
        };
        if extension != DOCUMENT_EXTENSION {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            issues.push(issue_for(&path, "request file name is not valid UTF-8"));
            continue;
        };
        documents.insert(
            stem.to_owned(),
            ScannedRequest {
                fingerprint: FileFingerprint::from_dir_entry(&entry),
                path,
            },
        );
    }

    let mut documents: Vec<(String, ScannedRequest)> = documents.into_iter().collect();
    documents.sort_by(|a, b| a.0.cmp(&b.0));
    documents
}

/// The canonical form of a workspace root, computed best-effort.
///
/// A workspace that does not exist yet is keyed by its resolved path: the
/// parent is canonicalized and the final component kept as given. This matches
/// the history and session documents, so one workspace cannot mint two keys.
fn canonical_workspace_path(root: &Path) -> PathBuf {
    match fs::canonicalize(root) {
        Ok(canonical) => canonical,
        Err(_) => match (root.parent(), root.file_name()) {
            (Some(parent), Some(name)) => match fs::canonicalize(parent) {
                Ok(parent) => parent.join(name),
                Err(_) => root.to_path_buf(),
            },
            _ => root.to_path_buf(),
        },
    }
}

/// The canonical root string machine-local documents are keyed by.
///
/// Windows case is folded so the same directory cannot mint two documents.
fn canonical_key(canonical: &Path) -> String {
    let key = canonical.to_string_lossy().into_owned();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

/// The UUID v5 key that isolates one workspace's cached metadata, derived from
/// an already canonical path.
fn workspace_key_of(canonical: &Path) -> Uuid {
    Uuid::new_v5(
        &WORKSPACE_KEY_NAMESPACE,
        canonical.to_string_lossy().as_bytes(),
    )
}

/// The UUID v5 key that isolates one workspace's cached metadata.
///
/// Production derives both keys from the one canonicalization the store
/// performs; tests use this convenience over an arbitrary path.
#[cfg(test)]
fn workspace_key(root: &Path) -> Uuid {
    workspace_key_of(&canonical_workspace_path(root))
}

/// A workspace folder that cannot be created for the requested name.
#[derive(Debug, Error)]
pub enum WorkspaceCreateError {
    /// The name is empty or unusable as a folder name.
    #[error(transparent)]
    Name(#[from] WorkspaceNameError),
    /// The target exists and already holds something.
    #[error("{path}: the folder is not empty")]
    TargetNotEmpty { path: PathBuf },
    /// Creating or bootstrapping the directory failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// A directory operation failed outside the storage helper.
    #[error("{path}: {message}")]
    Io { path: PathBuf, message: String },
}

/// Why a workspace name cannot be used as a folder name.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkspaceNameError {
    #[error("Enter a workspace name.")]
    Empty,
    #[error("The name contains a character that cannot be used in a folder name.")]
    InvalidCharacter,
    #[error("That name is reserved on this platform.")]
    Reserved,
}

/// Trims and validates a workspace name.
///
/// The name becomes one directory component, so path separators, the Windows
/// forbidden characters, control characters, trailing dots, and reserved
/// device names are rejected. The returned value is the trimmed name.
pub fn validate_workspace_name(name: &str) -> Result<&str, WorkspaceNameError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(WorkspaceNameError::Empty);
    }
    if name == "." || name == ".." || name.ends_with('.') {
        return Err(WorkspaceNameError::InvalidCharacter);
    }
    if name.chars().any(|character| {
        character.is_control()
            || matches!(
                character,
                '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
    }) {
        return Err(WorkspaceNameError::InvalidCharacter);
    }
    let stem = name.split('.').next().unwrap_or(name);
    if is_reserved_name(stem) {
        return Err(WorkspaceNameError::Reserved);
    }
    Ok(name)
}

/// The default parent for a newly created workspace: `Posthaste` beneath the
/// platform documents directory, or beneath the home directory when documents
/// is unavailable.
pub fn default_workspace_parent() -> Option<PathBuf> {
    dirs::document_dir()
        .or_else(dirs::home_dir)
        .map(|directory| directory.join(paths::PRODUCT_DIR))
}

/// Whether `directory` already holds a workspace document, so choosing it
/// opens the workspace rather than asking to initialize one.
pub fn has_workspace_document(directory: &Path) -> bool {
    directory.join(WORKSPACE_FILE).is_file()
}

/// Creates `<location>/<name>` as a workspace and returns its store.
///
/// A missing location and target are created. An existing empty directory is
/// bootstrapped in place. An existing target holding any entry is rejected and
/// left untouched.
pub fn create_workspace(
    location: &Path,
    name: &str,
) -> Result<WorkspaceStore, WorkspaceCreateError> {
    let name = validate_workspace_name(name)?;
    let target = location.join(name);
    match fs::metadata(&target) {
        Ok(metadata) if metadata.is_dir() => {
            let mut entries = fs::read_dir(&target).map_err(|error| WorkspaceCreateError::Io {
                path: target.clone(),
                message: error.to_string(),
            })?;
            if entries.next().is_some() {
                return Err(WorkspaceCreateError::TargetNotEmpty { path: target });
            }
        }
        Ok(_) => return Err(WorkspaceCreateError::TargetNotEmpty { path: target }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&target).map_err(|error| WorkspaceCreateError::Io {
                path: target.clone(),
                message: error.to_string(),
            })?;
        }
        Err(error) => {
            return Err(WorkspaceCreateError::Io {
                path: target,
                message: error.to_string(),
            });
        }
    }

    let store = WorkspaceStore::at(&target);
    store.bootstrap_named(name)?;
    Ok(store)
}

/// Normalizes a directory path for storage: made absolute and canonicalized
/// when the directory exists, with the Windows verbatim prefix removed.
pub fn normalize_directory_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let canonical = fs::canonicalize(&absolute).unwrap_or(absolute);
    strip_verbatim_prefix(canonical)
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Whether two paths name the same directory. Paths are canonicalized when
/// possible, and on Windows the comparison is case-insensitive.
pub fn same_directory(first: &Path, second: &Path) -> bool {
    #[cfg(windows)]
    let identity = |path: &Path| {
        PathBuf::from(
            normalize_directory_path(path)
                .to_string_lossy()
                .to_lowercase(),
        )
    };
    #[cfg(not(windows))]
    let identity = |path: &Path| normalize_directory_path(path);
    identity(first) == identity(second)
}

/// Removes a document, ignoring a file that is already gone.
pub(crate) fn remove_document(path: &Path) -> Result<(), StorageError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(path, error)),
    }
}

/// Counts fingerprint reads per test thread so a test can assert that a save
/// touched exactly one request file.
#[cfg(test)]
mod fingerprint_stats {
    use std::cell::Cell;

    thread_local! {
        static READS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record() {
        READS.with(|reads| reads.set(reads.get() + 1));
    }

    pub(super) fn reset() {
        READS.with(|reads| reads.set(0));
    }

    pub(super) fn reads() -> usize {
        READS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use tempfile::TempDir;

    use super::*;

    fn store() -> (TempDir, WorkspaceStore) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = WorkspaceStore::at(dir.path());
        (dir, store)
    }

    /// A store whose machine-local documents live in `Posthaste` beside the
    /// workspace inside the same temporary directory.
    fn store_with_data_home() -> (TempDir, WorkspaceStore, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("workspace");
        let data_home = dir.path().join("Posthaste");
        fs::create_dir_all(&root).expect("workspace root");
        fs::create_dir_all(&data_home).expect("data home");
        let store = WorkspaceStore::with_cache_and_home(&root, None, Some(data_home.clone()));
        (dir, store, data_home)
    }

    fn files_under(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory).expect("read dir").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files
    }

    fn stored_defaults(store: &WorkspaceStore, workspace_id: Uuid) -> BTreeMap<String, String> {
        let path = store.secrets_path(workspace_id).expect("secrets path");
        let text = fs::read_to_string(path).expect("read secrets");
        let value: serde_json::Value = serde_json::from_str(&text).expect("parse secrets");
        serde_json::from_value(value["defaults"].clone()).expect("defaults")
    }

    fn read_collection(store: &WorkspaceStore, slug: &str) -> Collection {
        let path = store.collection_file(slug).unwrap();
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn read_request(store: &WorkspaceStore, slug: &str, id: RequestId) -> RequestSpec {
        let path = store.request_file(slug, id).unwrap();
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn read_environment(store: &WorkspaceStore, slug: &str) -> EnvironmentDocument {
        let path = store.environment_file(slug).unwrap();
        read_versioned::<EnvironmentDocument>(&path).unwrap()
    }

    struct SeededTree {
        collection: Collection,
        auth: FolderId,
        tokens: FolderId,
        billing: FolderId,
        login: RequestSpec,
        status: RequestSpec,
        ping: RequestSpec,
    }

    /// Creates a collection with `Auth/Tokens` and `Billing`, plus one request
    /// in each folder and one at the collection root.
    fn seed_tree(store: &WorkspaceStore) -> SeededTree {
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let auth = collection.add_folder("Auth", None);
        let tokens = collection.add_folder("Tokens", Some(auth));
        let billing = collection.add_folder("Billing", None);
        store.save_collection(&collection).unwrap();

        let mut login = store.create_request(&collection.id, "Login").unwrap();
        login.folder_id = Some(tokens);
        store.save_request(&collection.id, &login).unwrap();
        let mut status = store.create_request(&collection.id, "Status").unwrap();
        status.folder_id = Some(auth);
        store.save_request(&collection.id, &status).unwrap();
        let ping = store.create_request(&collection.id, "Ping").unwrap();

        SeededTree {
            collection,
            auth,
            tokens,
            billing,
            login,
            status,
            ping,
        }
    }

    fn loaded_entry<'a>(loaded: &'a mut LoadedWorkspace, slug: &str) -> &'a mut LoadedCollection {
        loaded
            .collections
            .iter_mut()
            .find(|entry| entry.collection.id == slug)
            .expect("collection loaded")
    }

    #[test]
    fn shared_values_round_trip_while_private_values_stay_out_of_the_workspace_document() {
        let (_dir, store) = store();
        store.bootstrap().expect("bootstrap");
        let mut workspace = Workspace::new("demo");
        workspace.vars.insert("HOST".into(), "example.com".into());
        workspace.shared_vars.insert("HOST".into());
        workspace.vars.insert("TOKEN".into(), "s3cret".into());
        workspace.private_vars.insert("TOKEN".into());
        workspace.private_vars.insert("MISSING".into());
        store.save_workspace(&workspace).expect("save workspace");

        let json = fs::read_to_string(store.workspace_file()).expect("read workspace");
        assert!(json.contains("example.com"), "{json}");
        assert!(!json.contains("s3cret"), "{json}");
        // Documents are written pretty-printed, so the marker list is read
        // back as JSON rather than as a compact substring.
        let document: serde_json::Value =
            serde_json::from_str(&json).expect("the workspace document parses");
        assert_eq!(
            document["private_vars"],
            serde_json::json!(["MISSING", "TOKEN"]),
            "{json}"
        );

        let loaded = store.load().expect("reload");
        assert_eq!(
            loaded.workspace.vars.get("HOST").map(String::as_str),
            Some("example.com")
        );
        assert_eq!(
            loaded.workspace.vars.get("TOKEN").map(String::as_str),
            Some("s3cret"),
            "the private value is merged back from the machine-local store"
        );
        assert!(!loaded.workspace.vars.contains_key("MISSING"));
        assert!(loaded.workspace.shared_vars.contains("HOST"));
        assert_eq!(
            loaded.workspace.private_vars,
            BTreeSet::from(["MISSING".to_owned(), "TOKEN".to_owned()])
        );
        assert!(!loaded.needs_migration);
    }

    #[test]
    fn a_private_environment_name_round_trips_without_its_value() {
        let (_dir, store) = store();
        store.bootstrap().expect("bootstrap");
        let mut environment = Environment::new("dev");
        environment.vars.insert("TOKEN".into(), "s3cret".into());
        environment.private_vars.insert("TOKEN".into());
        environment.private_vars.insert("MISSING".into());
        store
            .save_environment("dev", &environment)
            .expect("save environment");

        let json = fs::read_to_string(store.environment_file("dev").unwrap()).expect("read");
        assert!(!json.contains("s3cret"), "{json}");
        // Documents are written pretty-printed, so the marker list is read
        // back as JSON rather than as a compact substring.
        let document: serde_json::Value =
            serde_json::from_str(&json).expect("the environment document parses");
        assert_eq!(
            document["private_vars"],
            serde_json::json!(["MISSING", "TOKEN"]),
            "{json}"
        );

        let loaded = store.load().expect("reload");
        let environment = loaded
            .environments
            .iter()
            .find(|entry| entry.slug == "dev")
            .expect("environment loaded");
        assert_eq!(
            environment
                .environment
                .vars
                .get("TOKEN")
                .map(String::as_str),
            Some("s3cret"),
            "the private value is merged back from the machine-local store"
        );
        assert_eq!(
            environment.environment.private_vars,
            BTreeSet::from(["MISSING".to_owned(), "TOKEN".to_owned()])
        );
        assert!(!loaded.needs_migration);
    }

    #[test]
    fn a_legacy_workspace_document_loads_every_value_as_shared_and_needs_migration() {
        let (_dir, store) = store();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.workspace_file(),
            r#"{"schema_version":1,"name":"old","active_environment":"staging","vars":{"TOKEN":"legacy-secret"}}"#,
        )
        .expect("write legacy workspace");

        let loaded = store.load().expect("legacy workspace loads");

        assert_eq!(loaded.workspace.id, Uuid::nil());
        assert_eq!(
            loaded.workspace.active_environment.as_deref(),
            Some("staging")
        );
        assert_eq!(
            loaded.workspace.vars.get("TOKEN").map(String::as_str),
            Some("legacy-secret")
        );
        assert_eq!(
            loaded.workspace.shared_vars,
            BTreeSet::from(["TOKEN".to_owned()])
        );
        assert!(loaded.workspace.private_vars.is_empty());
        assert!(loaded.needs_migration, "the document still needs an id");
    }

    #[test]
    fn a_legacy_environment_document_loads_without_an_id_and_needs_migration() {
        let (_dir, store) = store();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.environment_file("dev").expect("environment path"),
            r#"{"schema_version":1,"name":"dev","vars":{"TOKEN":"legacy-secret"}}"#,
        )
        .expect("write legacy environment");

        let loaded = store.load().expect("legacy environment loads");

        let entry = loaded
            .environments
            .iter()
            .find(|entry| entry.slug == "dev")
            .expect("environment loaded");
        assert_eq!(entry.environment.id, Uuid::nil());
        assert_eq!(
            entry.environment.vars.get("TOKEN").map(String::as_str),
            Some("legacy-secret")
        );
        assert_eq!(
            entry.environment.shared_vars,
            BTreeSet::from(["TOKEN".to_owned()])
        );
        assert!(entry.environment.private_vars.is_empty());
        assert!(loaded.needs_migration, "the environment still needs an id");
    }

    #[test]
    fn loading_merges_private_values_and_keeps_an_absent_value_unset() {
        let (_dir, store, _data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        let mut workspace = Workspace::new("demo");
        workspace.vars.insert("TOKEN".into(), "s3cret".into());
        workspace.private_vars.insert("TOKEN".into());
        workspace.private_vars.insert("MISSING".into());
        store.save_workspace(&workspace).expect("save");

        let loaded = store.load().expect("load");

        assert!(loaded.issues.is_empty(), "{:?}", loaded.issues);
        assert_eq!(
            loaded.workspace.vars.get("TOKEN").map(String::as_str),
            Some("s3cret")
        );
        assert!(!loaded.workspace.vars.contains_key("MISSING"));
        assert!(loaded.workspace.private_vars.contains("MISSING"));
        assert!(!loaded.needs_migration);
    }

    #[test]
    fn a_failed_secrets_write_leaves_the_workspace_document_byte_identical() {
        let (_dir, store, data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        let before = fs::read(store.workspace_file()).expect("read workspace");
        let mut workspace = Workspace::new("demo");
        workspace.vars.insert("TOKEN".into(), "s3cret".into());
        workspace.private_vars.insert("TOKEN".into());
        // A file where the secrets directory belongs makes every local write
        // fail before the destination can be created.
        fs::write(data_home.join(crate::secrets::SECRETS_DIR), "blocked").expect("block");

        store
            .save_workspace(&workspace)
            .expect_err("the local write fails");

        assert_eq!(
            fs::read(store.workspace_file()).expect("read workspace"),
            before,
            "the workspace document was not rewritten"
        );
    }

    #[test]
    fn legacy_documents_migrate_every_value_out_of_the_workspace() {
        let (_dir, store, _data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.workspace_file(),
            r#"{"schema_version":1,"name":"old","vars":{"HOST":"example.com","TOKEN":"legacy-secret"}}"#,
        )
        .expect("write legacy workspace");
        fs::write(
            store.environment_file("dev").expect("environment path"),
            r#"{"schema_version":1,"name":"dev","vars":{"TOKEN":"dev-legacy-secret"}}"#,
        )
        .expect("write legacy environment");

        let loaded = store.load().expect("migration completes");

        assert!(!loaded.needs_migration);
        assert!(loaded.migration.succeeded());
        assert!(!loaded.workspace.id.is_nil());
        assert_eq!(
            loaded.workspace.vars.get("TOKEN").map(String::as_str),
            Some("legacy-secret")
        );
        assert_eq!(
            loaded.workspace.private_vars,
            BTreeSet::from(["HOST".to_owned(), "TOKEN".to_owned()])
        );
        assert!(loaded.workspace.shared_vars.is_empty());
        let environment = loaded
            .environments
            .iter()
            .find(|entry| entry.slug == "dev")
            .expect("environment loaded");
        assert!(!environment.environment.id.is_nil());
        assert_eq!(
            environment
                .environment
                .vars
                .get("TOKEN")
                .map(String::as_str),
            Some("dev-legacy-secret")
        );

        let workspace_json = fs::read_to_string(store.workspace_file()).expect("read");
        assert!(
            !workspace_json.contains("legacy-secret"),
            "{workspace_json}"
        );
        assert!(!workspace_json.contains("example.com"), "{workspace_json}");
        assert!(workspace_json.contains("private_vars"), "{workspace_json}");
        let environment_json =
            fs::read_to_string(store.environment_file("dev").expect("path")).expect("read");
        assert!(
            !environment_json.contains("dev-legacy-secret"),
            "{environment_json}"
        );

        let secrets = store
            .secrets_path(loaded.workspace.id)
            .expect("secrets path");
        let secrets_json = fs::read_to_string(&secrets).expect("read secrets");
        assert!(secrets_json.contains("legacy-secret"), "{secrets_json}");
        assert!(secrets_json.contains("dev-legacy-secret"), "{secrets_json}");

        // No file under the workspace root holds a pre-migration value,
        // including any residue an interrupted write could have left.
        for path in files_under(store.root()) {
            let contents = fs::read(&path).unwrap_or_default();
            let text = String::from_utf8_lossy(&contents);
            assert!(
                !text.contains("legacy-secret") && !text.contains("dev-legacy-secret"),
                "{} still holds a private value",
                path.display()
            );
        }
    }

    #[test]
    fn a_failed_migration_leaves_legacy_documents_and_the_next_save_retries() {
        let (_dir, store, data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.workspace_file(),
            r#"{"schema_version":1,"name":"old","vars":{"TOKEN":"legacy-secret"}}"#,
        )
        .expect("write legacy workspace");
        fs::write(
            store.environment_file("dev").expect("environment path"),
            r#"{"schema_version":1,"name":"dev","vars":{"TOKEN":"dev-legacy-secret"}}"#,
        )
        .expect("write legacy environment");
        let before_workspace = fs::read(store.workspace_file()).expect("read");
        let before_environment =
            fs::read(store.environment_file("dev").expect("path")).expect("read");
        fs::write(data_home.join(crate::secrets::SECRETS_DIR), "blocked").expect("block");

        let loaded = store.load().expect("load itself still succeeds");

        assert!(loaded.needs_migration);
        assert!(loaded.migration.attempted);
        assert!(loaded.migration.failure.is_some());
        assert_eq!(
            fs::read(store.workspace_file()).expect("read"),
            before_workspace
        );
        assert_eq!(
            fs::read(store.environment_file("dev").expect("path")).expect("read"),
            before_environment
        );
        assert_eq!(
            loaded.workspace.vars.get("TOKEN").map(String::as_str),
            Some("legacy-secret"),
            "the value stays usable for the session"
        );
        assert!(loaded.workspace.private_vars.contains("TOKEN"));

        // Once the destination is writable, the next save writes the local
        // document first and then the rewritten workspace document.
        fs::remove_file(data_home.join(crate::secrets::SECRETS_DIR)).expect("unblock");
        store
            .save_workspace(&loaded.workspace)
            .expect("retry succeeds");
        let workspace_json = fs::read_to_string(store.workspace_file()).expect("read");
        assert!(
            !workspace_json.contains("legacy-secret"),
            "{workspace_json}"
        );
        assert!(workspace_json.contains("TOKEN"), "{workspace_json}");
        let environment = loaded
            .environments
            .iter()
            .find(|entry| entry.slug == "dev")
            .expect("environment");
        store
            .save_environment("dev", &environment.environment)
            .expect("environment retry");
        let environment_json =
            fs::read_to_string(store.environment_file("dev").expect("path")).expect("read");
        assert!(
            !environment_json.contains("dev-legacy-secret"),
            "{environment_json}"
        );
    }

    #[cfg(windows)]
    fn make_read_only(path: &Path) {
        let mut permissions = fs::metadata(path).expect("metadata").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).expect("read only");
    }

    #[cfg(windows)]
    #[allow(clippy::permissions_set_readonly_false)]
    fn make_writable(path: &Path) {
        let mut permissions = fs::metadata(path).expect("metadata").permissions();
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions).expect("writable");
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_workspace_rewrite_leaves_every_legacy_document_intact() {
        let (_dir, store, _data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.workspace_file(),
            r#"{"schema_version":1,"name":"old","vars":{"TOKEN":"legacy-secret"}}"#,
        )
        .expect("write legacy workspace");
        fs::write(
            store.environment_file("dev").expect("environment path"),
            r#"{"schema_version":1,"name":"dev","vars":{"TOKEN":"dev-legacy-secret"}}"#,
        )
        .expect("write legacy environment");
        let before_workspace = fs::read(store.workspace_file()).expect("read");
        let before_environment =
            fs::read(store.environment_file("dev").expect("path")).expect("read");
        // Replacing a read-only destination fails on Windows, which injects the
        // failure at the workspace document write, after the local document was
        // written and verified.
        make_read_only(&store.workspace_file());

        let loaded = store.load().expect("load itself still succeeds");

        assert!(loaded.needs_migration);
        assert!(loaded.migration.attempted);
        assert!(loaded.migration.failure.is_some());
        assert_eq!(
            fs::read(store.workspace_file()).expect("read"),
            before_workspace,
            "the workspace document is untouched"
        );
        assert_eq!(
            fs::read(store.environment_file("dev").expect("path")).expect("read"),
            before_environment,
            "an environment document is not rewritten before the workspace one"
        );
        assert!(loaded.workspace.private_vars.contains("TOKEN"));
        assert_eq!(
            loaded.workspace.vars.get("TOKEN").map(String::as_str),
            Some("legacy-secret")
        );

        make_writable(&store.workspace_file());
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_environment_rewrite_is_retried_on_the_next_load() {
        let (_dir, store, data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.workspace_file(),
            r#"{"schema_version":1,"name":"old","vars":{"TOKEN":"legacy-secret"}}"#,
        )
        .expect("write legacy workspace");
        let environment_file = store.environment_file("dev").expect("environment path");
        fs::write(
            &environment_file,
            r#"{"schema_version":1,"name":"dev","vars":{"TOKEN":"dev-legacy-secret"}}"#,
        )
        .expect("write legacy environment");
        make_read_only(&environment_file);

        let loaded = store.load().expect("load itself still succeeds");

        assert!(loaded.needs_migration);
        assert!(loaded.migration.failure.is_some());
        let workspace_json = fs::read_to_string(store.workspace_file()).expect("read");
        assert!(
            !workspace_json.contains("legacy-secret"),
            "the workspace document was already rewritten: {workspace_json}"
        );
        assert!(
            fs::read_to_string(&environment_file)
                .expect("read")
                .contains("dev-legacy-secret"),
            "the environment document keeps its value until its own rewrite"
        );
        let secrets = fs::read_to_string(store.secrets_path(loaded.workspace.id).expect("path"))
            .expect("read secrets");
        assert!(secrets.contains("legacy-secret"), "{secrets}");
        assert!(secrets.contains("dev-legacy-secret"), "{secrets}");

        // The next load sees only the environment as legacy and finishes the
        // migration without touching the already-rewritten workspace document.
        make_writable(&environment_file);
        let reopened =
            WorkspaceStore::with_cache_and_home(store.root(), None, Some(data_home.clone()));
        let retried = reopened.load().expect("the migration completes");
        assert!(retried.migration.succeeded(), "{:?}", retried.migration);
        assert!(!retried.needs_migration);
        let environment = retried
            .environments
            .iter()
            .find(|entry| entry.slug == "dev")
            .expect("environment");
        assert_eq!(
            environment
                .environment
                .vars
                .get("TOKEN")
                .map(String::as_str),
            Some("dev-legacy-secret")
        );
        let environment_json = fs::read_to_string(&environment_file).expect("read");
        assert!(
            !environment_json.contains("dev-legacy-secret"),
            "{environment_json}"
        );
    }

    #[test]
    fn migration_is_idempotent_on_the_next_load() {
        let (_dir, store, data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.workspace_file(),
            r#"{"schema_version":1,"name":"old","vars":{"TOKEN":"legacy-secret"}}"#,
        )
        .expect("write legacy workspace");

        let first = store.load().expect("migration completes");
        assert!(first.migration.succeeded());

        let reopened =
            WorkspaceStore::with_cache_and_home(store.root(), None, Some(data_home.clone()));
        let second = reopened.load().expect("second load");

        assert!(!second.migration.attempted);
        assert!(!second.needs_migration);
        assert_eq!(
            second.workspace.vars.get("TOKEN").map(String::as_str),
            Some("legacy-secret")
        );
        let workspace_json = fs::read_to_string(reopened.workspace_file()).expect("read");
        assert!(
            !workspace_json.contains("legacy-secret"),
            "{workspace_json}"
        );
    }

    #[test]
    fn an_unparseable_document_is_quarantined_and_not_migrated() {
        let (_dir, store, _data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        fs::write(
            store.workspace_file(),
            r#"{"name":"broken","vars":{"TOKEN":"legacy-secret"}"#,
        )
        .expect("write damaged");

        let loaded = store.load().expect("load substitutes a default");

        assert!(!loaded.migration.attempted, "nothing was migrated");
        assert!(!loaded.needs_migration);
        let quarantined = files_under(store.root())
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(QUARANTINE_MARKER))
            })
            .count();
        assert_eq!(quarantined, 1, "the damaged bytes are preserved");
        let secrets = store
            .secrets_path(loaded.workspace.id)
            .expect("secrets path");
        assert!(!secrets.exists(), "no local document was written");
    }

    #[test]
    fn renaming_an_environment_keeps_its_private_values() {
        let (_dir, store, _data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        let mut environment = Environment::new("dev");
        environment.vars.insert("TOKEN".into(), "dev-secret".into());
        environment.private_vars.insert("TOKEN".into());
        store
            .save_environment("dev", &environment)
            .expect("save environment");

        store
            .move_environment("dev", "dev-two")
            .expect("rename moves the file");

        let loaded = store.load().expect("reload");
        let renamed = loaded
            .environments
            .iter()
            .find(|entry| entry.slug == "dev-two")
            .expect("renamed environment");
        assert_eq!(renamed.environment.id, environment.id);
        assert_eq!(
            renamed.environment.vars.get("TOKEN").map(String::as_str),
            Some("dev-secret")
        );
    }

    #[test]
    fn renaming_a_private_variable_key_keeps_its_value_under_the_new_name() {
        let (_dir, store, _data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        let mut workspace = Workspace::new("demo");
        workspace.vars.insert("TOKEN".into(), "s3cret".into());
        workspace.private_vars.insert("TOKEN".into());
        store.save_workspace(&workspace).expect("save");

        let value = workspace.vars.remove("TOKEN").expect("value");
        workspace.private_vars.remove("TOKEN");
        workspace.vars.insert("API_TOKEN".into(), value);
        workspace.private_vars.insert("API_TOKEN".into());
        store.save_workspace(&workspace).expect("save rename");

        let loaded = store.load().expect("reload");
        assert_eq!(
            loaded.workspace.vars.get("API_TOKEN").map(String::as_str),
            Some("s3cret")
        );
        assert!(!loaded.workspace.vars.contains_key("TOKEN"));
        assert!(!loaded.workspace.private_vars.contains("TOKEN"));

        // A send after the rename resolves the new name and reports the old
        // one as missing.
        use crate::variables::{Variables, resolve_request};
        let vars = Variables::defaults_then(&loaded.workspace.vars, None);
        let mut spec = RequestSpec::new("send");
        spec.url = "https://api/{{API_TOKEN}}".into();
        let resolved = resolve_request(&spec, &vars).expect("the new name resolves");
        assert_eq!(resolved.url, "https://api/s3cret");
        spec.url = "https://api/{{TOKEN}}".into();
        assert_eq!(
            resolve_request(&spec, &vars).expect_err("the old name is gone"),
            vec!["TOKEN"]
        );

        let secrets = fs::read_to_string(store.secrets_path(workspace.id).expect("path"))
            .expect("read secrets");
        assert!(secrets.contains("API_TOKEN"), "{secrets}");
        assert!(!secrets.contains("\"TOKEN\""), "{secrets}");
        assert_eq!(
            stored_defaults(&store, workspace.id),
            BTreeMap::from([("API_TOKEN".to_owned(), "s3cret".to_owned())])
        );
    }

    #[test]
    fn a_rename_keeps_the_old_entry_until_the_workspace_document_is_written() {
        let (_dir, store, _data_home) = store_with_data_home();
        store.bootstrap().expect("bootstrap");
        let mut workspace = Workspace::new("demo");
        workspace.vars.insert("TOKEN".into(), "s3cret".into());
        workspace.private_vars.insert("TOKEN".into());
        store.save_workspace(&workspace).expect("save");

        // The background path writes the local values before it schedules the
        // document, so both names are present until the document follows.
        let value = workspace.vars.remove("TOKEN").expect("value");
        workspace.private_vars.remove("TOKEN");
        workspace.vars.insert("API_TOKEN".into(), value);
        workspace.private_vars.insert("API_TOKEN".into());
        store
            .save_private_defaults(&workspace)
            .expect("local write");
        let stored = stored_defaults(&store, workspace.id);
        assert_eq!(stored.get("TOKEN").map(String::as_str), Some("s3cret"));
        assert_eq!(stored.get("API_TOKEN").map(String::as_str), Some("s3cret"));

        // A document write that fails leaves the old name's value in place, so
        // the document still on disk keeps resolving.
        let workspace_file = store.workspace_file();
        fs::remove_file(&workspace_file).expect("remove document");
        fs::create_dir(&workspace_file).expect("block the document path");
        store
            .save_workspace(&workspace)
            .expect_err("the document write fails");
        let stored = stored_defaults(&store, workspace.id);
        assert_eq!(stored.get("TOKEN").map(String::as_str), Some("s3cret"));
        assert_eq!(stored.get("API_TOKEN").map(String::as_str), Some("s3cret"));

        // Once the document is written, the entry the document no longer
        // lists is deleted.
        fs::remove_dir(&workspace_file).expect("unblock");
        store.save_workspace(&workspace).expect("retry succeeds");
        assert_eq!(
            stored_defaults(&store, workspace.id),
            BTreeMap::from([("API_TOKEN".to_owned(), "s3cret".to_owned())])
        );
    }

    #[test]
    fn resolution_override_wins() {
        let store = WorkspaceStore::resolve_from(
            Some(OsString::from("/tmp/custom-workspace")),
            Some(PathBuf::from("/tmp/data")),
        )
        .unwrap();
        assert_eq!(store.root(), Path::new("/tmp/custom-workspace"));
    }

    #[test]
    fn empty_override_falls_back_to_data_directory() {
        let store =
            WorkspaceStore::resolve_from(Some(OsString::new()), Some(PathBuf::from("/tmp/data")))
                .unwrap();
        assert_eq!(
            store.root(),
            Path::new("/tmp/data").join("Posthaste").join("workspace")
        );
    }

    #[test]
    fn missing_data_directory_is_reported() {
        let error = WorkspaceStore::resolve_from(None, None).unwrap_err();
        assert!(matches!(error, StorageError::NoDataDir));
    }

    fn workspace_in(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).expect("create workspace dir");
        fs::write(dir.join(WORKSPACE_FILE), "{}").expect("write workspace.json");
        dir.to_path_buf()
    }

    #[test]
    fn launch_path_wins_over_every_other_source() {
        let dir = tempfile::tempdir().expect("dir");
        let launch = dir.path().join("launch");
        let remembered = workspace_in(&dir.path().join("remembered"));

        let resolution = WorkspaceStore::resolve_with(
            Some(launch.clone()),
            Some(OsString::from(dir.path().join("environment"))),
            Some(remembered),
            Some(dir.path().join("data")),
            None,
        )
        .expect("resolve");

        assert_eq!(resolution.store.root(), launch);
        assert_eq!(resolution.unavailable_remembered, None);
        assert!(
            resolution.explicit,
            "a launch path is an explicit selection"
        );
    }

    #[test]
    fn environment_wins_over_the_remembered_workspace() {
        let dir = tempfile::tempdir().expect("dir");
        let environment = dir.path().join("environment");
        let remembered = workspace_in(&dir.path().join("remembered"));

        let resolution = WorkspaceStore::resolve_with(
            None,
            Some(environment.clone().into_os_string()),
            Some(remembered),
            Some(dir.path().join("data")),
            None,
        )
        .expect("resolve");

        assert_eq!(resolution.store.root(), environment);
    }

    #[test]
    fn a_usable_remembered_workspace_is_opened() {
        let dir = tempfile::tempdir().expect("dir");
        let remembered = workspace_in(&dir.path().join("remembered"));

        let resolution = WorkspaceStore::resolve_with(
            None,
            None,
            Some(remembered.clone()),
            Some(dir.path().join("data")),
            None,
        )
        .expect("resolve");

        assert_eq!(resolution.store.root(), remembered);
        assert_eq!(resolution.unavailable_remembered, None);
    }

    #[test]
    fn an_unusable_remembered_workspace_falls_back_with_a_notice() {
        let dir = tempfile::tempdir().expect("dir");
        let data = dir.path().join("data");
        let missing = dir.path().join("deleted-workspace");

        let resolution = WorkspaceStore::resolve_with(
            None,
            None,
            Some(missing.clone()),
            Some(data.clone()),
            None,
        )
        .expect("resolve");

        assert_eq!(
            resolution.store.root(),
            data.join(paths::PRODUCT_DIR).join("workspace")
        );
        assert_eq!(resolution.unavailable_remembered, Some(missing.clone()));
        assert!(!missing.exists(), "nothing is created at the skipped path");
    }

    #[test]
    fn a_remembered_directory_without_a_workspace_file_falls_back() {
        let dir = tempfile::tempdir().expect("dir");
        let data = dir.path().join("data");
        let plain = dir.path().join("plain");
        fs::create_dir(&plain).expect("create plain dir");

        let resolution =
            WorkspaceStore::resolve_with(None, None, Some(plain.clone()), Some(data.clone()), None)
                .expect("resolve");

        assert_eq!(
            resolution.store.root(),
            data.join(paths::PRODUCT_DIR).join("workspace")
        );
        assert_eq!(resolution.unavailable_remembered, Some(plain));
    }

    #[test]
    fn empty_overrides_fall_through_to_the_remembered_workspace() {
        let dir = tempfile::tempdir().expect("dir");
        let remembered = workspace_in(&dir.path().join("remembered"));

        let resolution = WorkspaceStore::resolve_with(
            Some(PathBuf::new()),
            Some(OsString::new()),
            Some(remembered.clone()),
            Some(dir.path().join("data")),
            None,
        )
        .expect("resolve");

        assert_eq!(resolution.store.root(), remembered);
        assert!(
            !resolution.explicit,
            "a remembered workspace is not an explicit selection"
        );
    }

    #[test]
    fn bootstrap_writes_the_layout_and_leaves_unrelated_files_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let unrelated = dir.path().join("notes.txt");
        fs::write(&unrelated, "keep me").expect("write unrelated file");
        let store = WorkspaceStore::at(dir.path());

        let workspace = store.bootstrap().expect("bootstrap");

        assert_eq!(workspace.name, DEFAULT_WORKSPACE_NAME);
        assert!(store.workspace_file().is_file());
        assert!(store.collections_dir().is_dir());
        assert!(store.environments_dir().is_dir());
        assert_eq!(
            fs::read_to_string(&unrelated).expect("read unrelated file"),
            "keep me"
        );
        let loaded = store.load().expect("load the bootstrapped workspace");
        assert_eq!(loaded.workspace.name, DEFAULT_WORKSPACE_NAME);
        assert!(loaded.collections.is_empty());
        assert!(loaded.environments.is_empty());
    }

    #[test]
    fn bootstrap_refuses_to_replace_an_existing_workspace() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        store.bootstrap_named("Original").expect("bootstrap");
        let before = fs::read_to_string(store.workspace_file()).expect("read");

        let error = store.bootstrap_named("Replacement").unwrap_err();

        assert!(matches!(error, StorageError::InvalidEntry { .. }));
        assert_eq!(
            fs::read_to_string(store.workspace_file()).expect("read"),
            before
        );
    }

    #[test]
    fn a_fresh_workspace_carries_both_git_friendly_dotfiles() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());

        store.load().expect("first run");

        assert_eq!(
            fs::read_to_string(dir.path().join(GITATTRIBUTES_FILE)).expect("attributes"),
            GITATTRIBUTES_CONTENT
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(GITIGNORE_FILE)).expect("ignore"),
            GITIGNORE_CONTENT
        );
        assert!(
            !dir.path().join(".git").exists(),
            "versioning the workspace stays the user's choice"
        );
    }

    #[test]
    fn bootstrapping_a_directory_writes_the_dotfiles_and_keeps_its_other_files() {
        let dir = tempfile::tempdir().expect("dir");
        let unrelated = dir.path().join("notes.txt");
        fs::write(&unrelated, "keep me").expect("write unrelated file");
        let store = WorkspaceStore::at(dir.path());

        let (_, issues) = store.bootstrap_with_issues().expect("bootstrap");

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join(GITATTRIBUTES_FILE)).expect("attributes"),
            GITATTRIBUTES_CONTENT
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(GITIGNORE_FILE)).expect("ignore"),
            ".posthaste-tmp\nhistory/\nThumbs.db\n.DS_Store\n",
            "a workspace created now hides this build's residue"
        );
        assert_eq!(
            fs::read_to_string(&unrelated).expect("read unrelated file"),
            "keep me"
        );
    }

    #[test]
    fn an_existing_dotfile_is_never_replaced() {
        let dir = tempfile::tempdir().expect("dir");
        let attributes = dir.path().join(GITATTRIBUTES_FILE);
        let ignore = dir.path().join(GITIGNORE_FILE);
        fs::write(&attributes, "*.json -text\n").expect("write attributes");
        fs::write(&ignore, "mine\n").expect("write ignore");
        let store = WorkspaceStore::at(dir.path());

        let (_, issues) = store.bootstrap_with_issues().expect("bootstrap");

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            fs::read_to_string(&attributes).expect("attributes"),
            "*.json -text\n"
        );
        assert_eq!(fs::read_to_string(&ignore).expect("ignore"), "mine\n");
        assert!(store.workspace_file().is_file());
    }

    #[test]
    fn a_dotfile_that_cannot_be_created_is_reported_without_failing_the_bootstrap() {
        let dir = tempfile::tempdir().expect("dir");
        // A directory in the dotfile's place makes `create_new` fail with
        // something other than "already exists".
        fs::create_dir(dir.path().join(GITIGNORE_FILE)).expect("make gitignore a directory");
        let store = WorkspaceStore::at(dir.path());

        let (workspace, issues) = store.bootstrap_with_issues().expect("bootstrap");

        assert_eq!(workspace.name, DEFAULT_WORKSPACE_NAME);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].path, dir.path().join(GITIGNORE_FILE));
        assert!(
            issues[0].message.contains("was not created"),
            "{}",
            issues[0].message
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(GITATTRIBUTES_FILE)).expect("attributes"),
            GITATTRIBUTES_CONTENT,
            "one failure must not stop the other file"
        );
        let loaded = store.load_existing().expect("the workspace still loads");
        assert_eq!(loaded.workspace.name, DEFAULT_WORKSPACE_NAME);
    }

    #[test]
    fn loading_removes_atomic_write_residue_and_keeps_every_other_file() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        store.bootstrap().expect("bootstrap");
        let collection = store.create_collection("Demo", 0).expect("collection");
        let (environment, _) = store.create_environment("Dev").expect("environment");

        let residue = [
            dir.path().join(format!(".posthaste-aaa{TEMP_SUFFIX}")),
            store
                .collection_dir(&collection.id)
                .expect("collection dir")
                .join(format!(".posthaste-bbb{TEMP_SUFFIX}")),
            store
                .requests_dir(&collection.id)
                .expect("requests dir")
                .join(format!(".posthaste-ccc{TEMP_SUFFIX}")),
            store
                .environments_dir()
                .join(format!(".posthaste-ddd{TEMP_SUFFIX}")),
        ];
        for path in &residue {
            fs::write(path, "{\"half\": ").expect("write residue");
        }
        let unrelated = dir.path().join(".posthaste-notes.txt");
        fs::write(&unrelated, "keep me").expect("write unrelated file");

        let loaded = store.load_existing().expect("load");

        for path in &residue {
            assert!(!path.exists(), "{} must be removed", path.display());
        }
        assert_eq!(
            fs::read_to_string(&unrelated).expect("unrelated file"),
            "keep me",
            "only files ending with the temporary suffix are removed"
        );
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.environments.len(), 1);
        assert_eq!(loaded.environments[0].slug, environment);
    }

    #[test]
    fn re_saving_an_unchanged_document_is_byte_identical_and_uses_lf() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        store.bootstrap().expect("bootstrap");
        let collection = store.create_collection("Demo", 0).expect("collection");
        let request = store
            .create_request(&collection.id, "Ping")
            .expect("request");
        let (environment, _) = store.create_environment("Dev").expect("environment");
        let loaded = store.load_existing().expect("load");

        let files = [
            store.workspace_file(),
            store
                .collection_file(&collection.id)
                .expect("collection file"),
            store
                .request_file(&collection.id, request.id)
                .expect("request file"),
            store
                .environment_file(&environment)
                .expect("environment file"),
        ];
        let before: Vec<Vec<u8>> = files
            .iter()
            .map(|path| fs::read(path).expect("read document"))
            .collect();

        store
            .save_all(&loaded.workspace, &loaded.collections, &loaded.environments)
            .expect("re-save");

        for (path, before) in files.iter().zip(before) {
            let after = fs::read(path).expect("read document");
            assert_eq!(after, before, "{} changed without an edit", path.display());
            assert!(
                !after.contains(&b'\r'),
                "{} must use LF line endings",
                path.display()
            );
        }
    }

    #[test]
    fn a_picked_file_outside_the_workspace_is_recorded_by_its_absolute_path() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path().join("workspace"));
        store.bootstrap().expect("bootstrap");
        let source = dir.path().join("Payload.BIN");
        fs::write(&source, b"\x00\x01payload").expect("write source");

        let recorded = store.record_file(&source).expect("record");

        assert_eq!(recorded, source.to_string_lossy());
        assert!(
            !store.root().join("files").exists(),
            "nothing is copied into the workspace"
        );
        assert_eq!(
            fs::read(&source).expect("read source"),
            b"\x00\x01payload",
            "the picked file stays where it is"
        );
    }

    #[test]
    fn a_file_inside_the_workspace_is_recorded_relative_to_it() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        store.bootstrap().expect("bootstrap");
        let inside = dir.path().join("samples").join("body.json");
        fs::create_dir_all(inside.parent().expect("parent")).expect("samples dir");
        fs::write(&inside, "{}").expect("write inside file");

        let relative = store.record_file(&inside).expect("record");

        assert_eq!(relative, "samples/body.json");
    }

    #[test]
    fn a_directory_cannot_be_recorded_as_a_file() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path().join("workspace"));
        store.bootstrap().expect("bootstrap");

        let error = store
            .record_file(dir.path())
            .expect_err("a directory is refused");

        assert!(
            matches!(error, StorageError::InvalidEntry { .. }),
            "{error}"
        );
    }

    #[test]
    fn a_missing_source_is_reported_as_an_io_error() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path().join("workspace"));
        store.bootstrap().expect("bootstrap");

        let error = store
            .record_file(&dir.path().join("absent.bin"))
            .expect_err("a missing file cannot be recorded");

        assert!(matches!(error, StorageError::Io { .. }), "{error}");
    }

    #[test]
    fn asset_paths_that_escape_the_workspace_are_rejected() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());

        assert_eq!(
            store.resolve_asset("files/abc.bin"),
            Some(dir.path().join("files").join("abc.bin"))
        );
        assert_eq!(
            store.resolve_asset("notes.txt"),
            Some(dir.path().join("notes.txt"))
        );
        assert_eq!(store.resolve_asset("../outside.json"), None);
        assert_eq!(store.resolve_asset("files/../../outside.json"), None);
        assert_eq!(store.resolve_asset(""), None);
        #[cfg(windows)]
        assert_eq!(store.resolve_asset(r"C:\Windows\win.ini"), None);
        #[cfg(not(windows))]
        assert_eq!(store.resolve_asset("/etc/passwd"), None);
    }

    #[test]
    fn explicit_loading_never_creates_the_workspace() {
        let dir = tempfile::tempdir().expect("dir");
        let missing = dir.path().join("typo");
        let store = WorkspaceStore::at(&missing);

        let error = store.load_existing().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("the workspace directory does not exist"),
            "{error}"
        );
        assert!(!missing.exists(), "nothing may be written at the path");
        assert!(store.is_bootstrappable());
    }

    #[test]
    fn explicit_loading_rejects_a_directory_without_a_workspace_document() {
        let dir = tempfile::tempdir().expect("dir");
        let unrelated = dir.path().join("notes.txt");
        fs::write(&unrelated, "keep me").expect("write unrelated file");
        let store = WorkspaceStore::at(dir.path());

        let error = store.load_existing().unwrap_err();

        assert!(
            error.to_string().contains("workspace.json is missing"),
            "{error}"
        );
        assert!(!store.workspace_file().exists());
        assert!(!store.collections_dir().exists());
        assert_eq!(
            fs::read_to_string(&unrelated).expect("read unrelated file"),
            "keep me"
        );
        assert!(store.is_bootstrappable());
    }

    #[test]
    fn explicit_loading_reads_a_bootstrapped_workspace() {
        let dir = tempfile::tempdir().expect("dir");
        let store = WorkspaceStore::at(dir.path());
        store.bootstrap_named("Payments").expect("bootstrap");
        let collection = store.create_collection("Ledger", 0).expect("collection");

        let loaded = store.load_existing().expect("load the workspace");

        assert_eq!(loaded.workspace.name, "Payments");
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].collection.id, collection.id);
        assert!(!store.is_bootstrappable());
    }

    #[test]
    fn two_spellings_of_one_directory_are_the_same() {
        let dir = tempfile::tempdir().expect("dir");
        let workspace = dir.path().join("Workspace");
        fs::create_dir(&workspace).expect("create workspace dir");
        let other = dir.path().join("Other");
        fs::create_dir(&other).expect("create other dir");

        assert!(same_directory(&workspace, &workspace.join(".")));
        assert!(!same_directory(&workspace, &other));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_differing_only_in_case_are_the_same() {
        let dir = tempfile::tempdir().expect("dir");
        let workspace = dir.path().join("Workspace");
        fs::create_dir(&workspace).expect("create workspace dir");
        let lowered = PathBuf::from(workspace.to_string_lossy().to_lowercase());

        assert!(same_directory(&workspace, &lowered));
    }

    #[test]
    fn workspace_names_are_trimmed_and_validated() {
        assert_eq!(validate_workspace_name("  Payments  "), Ok("Payments"));
        assert_eq!(validate_workspace_name("llm测试"), Ok("llm测试"));
        for name in [
            "", "   ", ".", "..", "a/b", "a\\b", "C:", "a*b", "a?b", "a\"b",
        ] {
            assert!(
                matches!(
                    validate_workspace_name(name),
                    Err(WorkspaceNameError::Empty | WorkspaceNameError::InvalidCharacter)
                ),
                "{name:?} should be rejected"
            );
        }
        for name in [
            "a<b",
            "a>b",
            "a|b",
            "ends with a dot.",
            "CON",
            "nul.txt",
            "LPT1",
        ] {
            assert!(
                matches!(
                    validate_workspace_name(name),
                    Err(WorkspaceNameError::InvalidCharacter | WorkspaceNameError::Reserved)
                ),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn create_workspace_makes_missing_parents_and_names_the_workspace() {
        let dir = tempfile::tempdir().expect("dir");
        let location = dir.path().join("Documents").join(paths::PRODUCT_DIR);

        let store = create_workspace(&location, "  Payments  ").expect("create workspace");

        assert_eq!(store.root(), location.join("Payments"));
        let loaded = store.load().expect("load");
        assert_eq!(loaded.workspace.name, "Payments");
    }

    #[test]
    fn create_workspace_bootstraps_an_existing_empty_directory_in_place() {
        let dir = tempfile::tempdir().expect("dir");
        let target = dir.path().join("Scratch");
        fs::create_dir(&target).expect("create empty target");

        let store = create_workspace(dir.path(), "Scratch").expect("create workspace");

        assert_eq!(store.root(), target);
        assert!(store.workspace_file().is_file());
    }

    #[test]
    fn create_workspace_rejects_a_non_empty_target_without_touching_it() {
        let dir = tempfile::tempdir().expect("dir");
        let target = dir.path().join("Taken");
        fs::create_dir(&target).expect("create target");
        let kept = target.join("keep.txt");
        fs::write(&kept, "keep me").expect("write kept file");

        let error = create_workspace(dir.path(), "Taken").unwrap_err();

        assert!(matches!(error, WorkspaceCreateError::TargetNotEmpty { .. }));
        assert_eq!(fs::read_to_string(&kept).expect("read kept"), "keep me");
        assert!(!target.join(WORKSPACE_FILE).exists());
    }

    #[test]
    fn create_workspace_rejects_an_invalid_name_without_writing() {
        let dir = tempfile::tempdir().expect("dir");

        let error = create_workspace(dir.path(), "a/b").unwrap_err();

        assert!(matches!(
            error,
            WorkspaceCreateError::Name(WorkspaceNameError::InvalidCharacter)
        ));
        assert_eq!(
            fs::read_dir(dir.path()).expect("read dir").count(),
            0,
            "no directory is created for a rejected name"
        );
    }

    #[test]
    fn rejects_unsafe_slugs() {
        for slug in ["", ".", "..", "a/b", "a\\b", "C:", "nested/child"] {
            assert!(!is_valid_slug(slug), "{slug:?} should be rejected");
        }
        assert!(is_valid_slug("my-collection"));
        assert!(is_valid_slug("用户接口"));
    }

    #[test]
    fn parses_only_uuid_request_stems() {
        let id = RequestId::new();
        assert_eq!(parse_request_stem(&id.to_string()), Some(id.as_uuid()));
        assert_eq!(parse_request_stem("not-a-uuid"), None);
        assert_eq!(parse_request_stem(""), None);
    }

    #[test]
    fn layout_paths_are_stable() {
        let store = WorkspaceStore::at("/tmp/ws");
        let id = RequestId::new();

        assert_eq!(store.workspace_file(), Path::new("/tmp/ws/workspace.json"));
        assert_eq!(store.collections_dir(), Path::new("/tmp/ws/collections"));
        assert_eq!(
            store.collection_file("demo").unwrap(),
            Path::new("/tmp/ws/collections/demo/collection.json")
        );
        assert_eq!(
            store.requests_dir("demo").unwrap(),
            Path::new("/tmp/ws/collections/demo/requests")
        );
        assert_eq!(
            store.request_file("demo", id).unwrap(),
            Path::new("/tmp/ws/collections/demo/requests").join(format!("{id}.json"))
        );
        assert_eq!(
            store.environment_file("staging").unwrap(),
            Path::new("/tmp/ws/environments/staging.json")
        );
        assert!(store.collection_file("../escape").is_err());
        assert!(store.environment_file("../escape").is_err());
    }

    #[test]
    fn bootstrap_creates_workspace_layout() {
        let (dir, store) = store();
        let loaded = store.load().unwrap();

        assert_eq!(loaded.workspace.name, DEFAULT_WORKSPACE_NAME);
        assert!(store.workspace_file().is_file());
        assert!(store.collections_dir().is_dir());
        assert!(store.environments_dir().is_dir());
        assert!(loaded.collections.is_empty());
        assert!(loaded.issues.is_empty());

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.workspace, loaded.workspace);
        assert_eq!(dir.path(), store.root());
    }

    #[test]
    fn refuses_a_non_empty_directory_without_workspace_file() {
        let (dir, store) = store();
        fs::write(dir.path().join("notes.txt"), "keep me").unwrap();

        let error = store.load().unwrap_err();
        assert!(matches!(error, StorageError::InvalidEntry { .. }));
        assert!(!store.workspace_file().exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "keep me"
        );
    }

    #[test]
    fn refuses_a_workspace_path_that_is_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        fs::write(&root, "not a directory").unwrap();
        let store = WorkspaceStore::at(&root);

        let error = store.load().unwrap_err();
        assert!(matches!(error, StorageError::InvalidEntry { .. }));
    }

    #[test]
    fn creating_a_collection_round_trips() {
        let (_dir, store) = store();
        store.load().unwrap();

        let collection = store.create_collection("Payments", 2).unwrap();
        assert_eq!(collection.id, "payments");
        assert_eq!(collection.name, "Payments");
        assert_eq!(collection.order, 2);

        let loaded = store.load().unwrap();
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].collection, collection);
    }

    #[test]
    fn creating_a_request_round_trips_all_fields() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let mut request = store.create_request(&collection.id, "Get user").unwrap();
        request.method = crate::model::HttpMethod::Post;
        request.url = "https://example.com/users".into();
        request.headers = vec![crate::model::KeyValue::new("accept", "application/json")];
        request.query = vec![crate::model::KeyValue::new("page", "1")];
        request.body = crate::model::RequestBody::Json("{\"ok\":true}".into());
        request.timeout_ms = Some(5_000);
        store.save_request(&collection.id, &request).unwrap();

        let loaded = store.load().unwrap();
        let loaded_request = &loaded.collections[0].requests[0];
        assert_eq!(loaded_request.spec(), Some(&request));
    }

    #[test]
    fn slugifies_unicode_names() {
        let (_dir, store) = store();
        store.load().unwrap();

        let collection = store.create_collection("用户接口", 0).unwrap();
        assert_eq!(collection.id, "用户接口");
        assert!(store.collection_file(&collection.id).unwrap().is_file());
    }

    #[test]
    fn duplicate_names_get_unique_slugs() {
        let (_dir, store) = store();
        store.load().unwrap();

        let first = store.create_collection("New Collection", 0).unwrap();
        let second = store.create_collection("New Collection", 1).unwrap();

        assert_eq!(first.id, "new-collection");
        assert_eq!(second.id, "new-collection-2");
        assert_ne!(first.id, second.id);
        assert!(store.collection_file(&first.id).unwrap().is_file());
    }

    #[test]
    fn reserved_names_are_escaped() {
        let (_dir, store) = store();
        store.load().unwrap();

        let collection = store.create_collection("CON", 0).unwrap();
        assert_eq!(collection.id, "_con");
    }

    #[test]
    fn empty_names_get_a_default_slug() {
        let (_dir, store) = store();
        store.load().unwrap();

        let collection = store.create_collection("!!!", 0).unwrap();
        assert_eq!(collection.id, "collection");
    }

    #[test]
    fn creating_an_environment_round_trips() {
        let (_dir, store) = store();
        store.load().unwrap();

        let (slug, mut environment) = store.create_environment("Staging").unwrap();
        assert_eq!(slug, "staging");
        assert_eq!(environment.name, "Staging");
        assert!(store.environment_file(&slug).unwrap().is_file());

        environment
            .vars
            .insert("base_url".into(), "https://staging.example.com".into());
        environment.shared_vars.insert("base_url".into());
        store.save_environment(&slug, &environment).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.environments.len(), 1);
        assert_eq!(loaded.environments[0].slug, "staging");
        assert_eq!(loaded.environments[0].environment.id, environment.id);
        assert_eq!(loaded.environments[0].environment.vars, environment.vars);
        let document = read_environment(&store, &slug);
        assert_eq!(document.id, environment.id);
        assert_eq!(document.vars, environment.vars);
    }

    #[test]
    fn duplicate_environment_names_get_unique_slugs() {
        let (_dir, store) = store();
        store.load().unwrap();

        let (first, _) = store.create_environment("New Environment").unwrap();
        let (second, _) = store.create_environment("New Environment").unwrap();

        assert_eq!(first, "new-environment");
        assert_eq!(second, "new-environment-2");
        assert!(store.environment_file(&first).unwrap().is_file());
        assert!(store.environment_file(&second).unwrap().is_file());
    }

    #[test]
    fn empty_environment_names_use_their_own_fallback() {
        let (_dir, store) = store();
        store.load().unwrap();

        let (slug, environment) = store.create_environment("!!!").unwrap();
        assert_eq!(slug, "environment");
        assert_eq!(environment.name, "!!!");

        let (slug, environment) = store.create_environment("   ").unwrap();
        assert_eq!(slug, "new-environment");
        assert_eq!(environment.name, "New Environment");
    }

    #[test]
    fn rename_slugs_exclude_the_entry_being_renamed() {
        let (_dir, store) = store();
        store.load().unwrap();
        store.create_collection("Demo", 0).unwrap();
        store.create_collection("Payments", 1).unwrap();
        store.create_environment("Dev").unwrap();
        store.create_environment("Prod").unwrap();

        assert_eq!(store.collection_slug_for("Demo", "demo").unwrap(), "demo");
        assert_eq!(store.collection_slug_for("DEMO", "demo").unwrap(), "demo");
        assert_eq!(
            store.collection_slug_for("Payments", "demo").unwrap(),
            "payments-2"
        );
        assert_eq!(
            store.collection_slug_for("Payments", "payments").unwrap(),
            "payments"
        );
        assert_eq!(
            store.environment_slug_for("Development", "dev").unwrap(),
            "development"
        );
        assert_eq!(store.environment_slug_for("PROD", "prod").unwrap(), "prod");
        assert_eq!(store.environment_slug_for("Prod", "dev").unwrap(), "prod-2");

        // The other entries' files are untouched.
        assert!(store.collection_file("payments").unwrap().is_file());
        assert!(store.environment_file("prod").unwrap().is_file());
    }

    #[test]
    fn moving_a_collection_keeps_its_requests() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();

        store.move_collection("demo", "payments").unwrap();
        assert!(!store.collection_dir("demo").unwrap().exists());
        assert!(store.collection_file("payments").unwrap().is_file());

        // The document still stores the old id until the caller rewrites it;
        // the loader adopts the directory name in the meantime.
        let loaded = store.load().unwrap();
        assert_eq!(loaded.collections[0].collection.id, "payments");
        assert_eq!(loaded.collections[0].requests[0].id(), request.id);
    }

    #[test]
    fn moving_an_environment_relocates_its_json_document() {
        let (_dir, store) = store();
        store.load().unwrap();
        let (slug, mut environment) = store.create_environment("Dev").unwrap();
        environment
            .vars
            .insert("host".into(), "dev.example.com".into());
        // Only a shared value is written into the document; an unmarked value
        // is private and would be stored machine-locally instead.
        environment.shared_vars.insert("host".into());
        store.save_environment(&slug, &environment).unwrap();

        store.move_environment("dev", "development").unwrap();
        assert!(!store.environment_file("dev").unwrap().exists());
        assert!(store.environment_file("development").unwrap().is_file());

        let loaded = store.load().unwrap();
        assert_eq!(loaded.environments.len(), 1);
        assert_eq!(loaded.environments[0].slug, "development");
        assert_eq!(
            loaded.environments[0].environment.vars.get("host"),
            Some(&"dev.example.com".to_owned())
        );
    }

    #[test]
    fn a_failed_collection_move_leaves_the_directory_in_place() {
        let (_dir, store) = store();
        store.load().unwrap();
        store.create_collection("Demo", 0).unwrap();
        let blocked = store.collections_dir().join("taken");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join("keep"), "keep").unwrap();

        let error = store.move_collection("demo", "taken").unwrap_err();
        assert!(matches!(error, StorageError::Io { .. }));
        assert!(store.collection_file("demo").unwrap().is_file());
        assert!(blocked.join("keep").is_file());
    }

    #[test]
    fn a_failed_environment_move_leaves_the_file_in_place() {
        let (_dir, store) = store();
        store.load().unwrap();
        store.create_environment("Dev").unwrap();
        let blocked = store.environment_file("taken").unwrap();
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join("keep"), "keep").unwrap();

        let error = store.move_environment("dev", "taken").unwrap_err();
        assert!(matches!(error, StorageError::Io { .. }));
        assert!(store.environment_file("dev").unwrap().is_file());
        assert!(blocked.join("keep").is_file());
    }

    #[test]
    fn moving_a_missing_environment_is_an_error() {
        let (_dir, store) = store();
        store.load().unwrap();

        let error = store.move_environment("missing", "other").unwrap_err();
        assert!(matches!(error, StorageError::InvalidEntry { .. }));
    }

    #[test]
    fn loader_adopts_the_directory_name_when_the_stored_id_differs() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        fs::rename(
            store.collection_dir("demo").unwrap(),
            store.collection_dir("payments").unwrap(),
        )
        .unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].collection.id, "payments");
        assert_eq!(loaded.collections[0].requests[0].id(), request.id);
        assert!(
            loaded
                .issues
                .iter()
                .any(|issue| issue.message.contains("does not match directory name"))
        );

        store
            .save_collection(&loaded.collections[0].collection)
            .unwrap();
        assert_eq!(read_collection(&store, "payments").id, "payments");
        assert!(!store.collection_dir("demo").unwrap().exists());
    }

    #[test]
    fn environments_load_sorted_by_name() {
        let (_dir, store) = store();
        store.load().unwrap();
        store.create_environment("Zulu").unwrap();
        store.create_environment("alpha").unwrap();
        store.create_environment("Beta").unwrap();

        let loaded = store.load().unwrap();
        let names: Vec<_> = loaded
            .environments
            .iter()
            .map(|entry| entry.environment.name.as_str())
            .collect();
        assert_eq!(names, ["alpha", "Beta", "Zulu"]);
    }

    #[test]
    fn deleting_environments_is_targeted() {
        let (_dir, store) = store();
        store.load().unwrap();
        let (keep, _) = store.create_environment("Keep").unwrap();
        let (remove, _) = store.create_environment("Remove").unwrap();

        store.delete_environment(&remove).unwrap();

        assert!(!store.environment_file(&remove).unwrap().exists());
        assert!(store.environment_file(&keep).unwrap().is_file());
        store.delete_environment(&remove).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.environments.len(), 1);
        assert_eq!(loaded.environments[0].slug, keep);
    }

    #[test]
    fn deleting_an_environment_removes_only_its_machine_local_values() {
        let (_dir, store, _) = store_with_data_home();
        let loaded = store.load().expect("bootstrap");
        let workspace_id = loaded.workspace.id;

        let mut workspace = loaded.workspace;
        workspace
            .vars
            .insert("TOKEN".to_owned(), "default-secret".to_owned());
        workspace.private_vars.insert("TOKEN".to_owned());
        store.save_workspace(&workspace).expect("save defaults");

        let mut dev = Environment::new("dev");
        dev.vars
            .insert("DEV_TOKEN".to_owned(), "dev-secret".to_owned());
        dev.private_vars.insert("DEV_TOKEN".to_owned());
        let dev_id = dev.id;
        store.save_environment("dev", &dev).expect("save dev");

        let mut prod = Environment::new("prod");
        prod.vars
            .insert("PROD_TOKEN".to_owned(), "prod-secret".to_owned());
        prod.private_vars.insert("PROD_TOKEN".to_owned());
        let prod_id = prod.id;
        store.save_environment("prod", &prod).expect("save prod");

        store.delete_environment("dev").expect("delete dev");

        assert!(!store.environment_file("dev").expect("path").exists());
        let text = fs::read_to_string(store.secrets_path(workspace_id).expect("secrets path"))
            .expect("read secrets");
        let secrets: serde_json::Value = serde_json::from_str(&text).expect("parse secrets");
        assert_eq!(
            secrets["defaults"]["TOKEN"], "default-secret",
            "the workspace defaults keep their value"
        );
        assert!(
            secrets["environments"].get(dev_id.to_string()).is_none(),
            "the deleted environment's entry is gone"
        );
        assert_eq!(
            secrets["environments"][prod_id.to_string()]["PROD_TOKEN"],
            "prod-secret",
            "another environment is untouched"
        );
    }

    #[test]
    fn corrupt_environment_files_are_reported_and_left_untouched() {
        let (_dir, store) = store();
        store.load().unwrap();
        let (good, _) = store.create_environment("Good").unwrap();
        let (broken, _) = store.create_environment("Broken").unwrap();
        let broken_path = store.environment_file(&broken).unwrap();
        fs::write(&broken_path, b"not: [valid").unwrap();
        let before = fs::read(&broken_path).unwrap();

        let loaded = store.load().unwrap();

        assert_eq!(loaded.environments.len(), 1);
        assert_eq!(loaded.environments[0].slug, good);
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, broken_path);
        assert!(loaded.issues[0].message.contains("invalid JSON"));
        assert_eq!(fs::read(&broken_path).unwrap(), before);
    }

    #[test]
    fn newer_schema_environments_are_rejected_and_left_untouched() {
        let (_dir, store) = store();
        store.load().unwrap();
        let (slug, _) = store.create_environment("Future").unwrap();
        let path = store.environment_file(&slug).unwrap();
        fs::write(&path, r#"{"schema_version":99,"name":"Future","vars":{}}"#).unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.environments.is_empty());
        assert_eq!(loaded.issues.len(), 1);
        assert!(loaded.issues[0].message.contains("newer than supported"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn unsupported_environment_files_and_directories_are_ignored() {
        let (_dir, store) = store();
        store.load().unwrap();
        fs::write(store.environments_dir().join("notes.txt"), "ignore").unwrap();
        fs::create_dir(store.environments_dir().join("nested")).unwrap();

        let loaded = store.load().unwrap();
        assert!(loaded.issues.is_empty());
        assert!(loaded.environments.is_empty());
    }

    #[test]
    fn collections_sort_by_order_then_name() {
        let (_dir, store) = store();
        store.load().unwrap();
        store.create_collection("Zulu", 2).unwrap();
        store.create_collection("Alpha", 1).unwrap();
        store.create_collection("Beta", 1).unwrap();

        let loaded = store.load().unwrap();
        let names: Vec<_> = loaded
            .collections
            .iter()
            .map(|entry| entry.collection.name.as_str())
            .collect();
        assert_eq!(names, ["Alpha", "Beta", "Zulu"]);
    }

    #[test]
    fn requests_sort_by_name() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        store.create_request(&collection.id, "Zeta").unwrap();
        store.create_request(&collection.id, "alpha").unwrap();

        let loaded = store.load().unwrap();
        let names: Vec<_> = loaded.collections[0]
            .requests
            .iter()
            .map(|request| request.name())
            .collect();
        assert_eq!(names, ["alpha", "Zeta"]);
    }

    #[test]
    fn structure_signature_tracks_collection_directories() {
        let (_dir, store) = store();
        store.load().unwrap();
        assert!(store.structure_signature().unwrap().is_empty());

        let collection = store.create_collection("Demo", 0).unwrap();
        let added = store.structure_signature().unwrap();
        let stamp = added.get(&collection.id).expect("the directory is tracked");
        assert!(stamp.document.is_some(), "collection.json is stamped");
        assert!(stamp.requests.is_some(), "requests/ is stamped");

        // A directory dropped in without its document yet is already tracked;
        // the document's arrival changes the signature again.
        let incoming = store.collections_dir().join("incoming");
        fs::create_dir(&incoming).unwrap();
        let mid_copy = store.structure_signature().unwrap();
        assert_ne!(mid_copy, added);
        assert!(mid_copy["incoming"].document.is_none());
        fs::write(incoming.join(COLLECTION_FILE), "{}").unwrap();
        assert_ne!(store.structure_signature().unwrap(), mid_copy);

        store.move_collection(&collection.id, "renamed").unwrap();
        let renamed = store.structure_signature().unwrap();
        assert!(!renamed.contains_key(&collection.id));
        assert!(renamed.contains_key("renamed"));

        store.delete_collection("renamed").unwrap();
        store.delete_collection("incoming").unwrap();
        assert!(store.structure_signature().unwrap().is_empty());
    }

    #[test]
    fn structure_signature_tracks_the_collection_document() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let before = store.structure_signature().unwrap();

        let mut renamed = collection.clone();
        renamed.name = "A much longer collection name".into();
        store.save_collection(&renamed).unwrap();

        let after = store.structure_signature().unwrap();
        assert_ne!(
            after.get(&collection.id).unwrap().document,
            before.get(&collection.id).unwrap().document
        );
    }

    #[test]
    fn structure_signature_tracks_request_files_but_not_their_contents() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "One").unwrap();
        let before = store.structure_signature().unwrap();

        // An in-place edit moves the file's own timestamp but not its
        // directory's, so the signature stays put.
        let path = store.request_file(&collection.id, request.id).unwrap();
        fs::write(&path, b"{}").unwrap();
        assert_eq!(store.structure_signature().unwrap(), before);

        let second = store.create_request(&collection.id, "Two").unwrap();
        let added = store.structure_signature().unwrap();
        assert_ne!(added, before);

        store.delete_request(&collection.id, second.id).unwrap();
        let removed = store.structure_signature().unwrap();
        assert_ne!(removed, added);

        // A rename changes the set too. The directory stamp may lag behind
        // the removal on NTFS, so the names have to carry this on their own.
        fs::rename(&path, path.with_file_name("renamed.json")).unwrap();
        assert_ne!(store.structure_signature().unwrap(), removed);
    }

    #[test]
    fn structure_signature_errors_without_a_collections_directory() {
        let (_dir, store) = store();
        assert!(store.structure_signature().is_err());
    }

    #[test]
    fn load_structure_orders_collections_like_a_startup_load() {
        let (_dir, store) = store();
        store.load().unwrap();
        let zulu = store.create_collection("Zulu", 2).unwrap();
        store.create_collection("Alpha", 1).unwrap();
        store.create_collection("Beta", 1).unwrap();
        store.create_request(&zulu.id, "Zeta").unwrap();
        store.create_request(&zulu.id, "alpha").unwrap();

        let full = store.load().unwrap();
        let structure = store.load_structure().unwrap();

        assert_eq!(structure.collections, full.collections);
        assert_eq!(structure.issues, full.issues);
        let names: Vec<_> = structure
            .collections
            .iter()
            .map(|entry| entry.collection.name.as_str())
            .collect();
        assert_eq!(names, ["Alpha", "Beta", "Zulu"]);
        let requests: Vec<_> = structure.collections[2]
            .requests
            .iter()
            .map(|request| request.name())
            .collect();
        assert_eq!(requests, ["alpha", "Zeta"]);
    }

    #[test]
    fn load_structure_leaves_a_missing_requests_directory_missing() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let requests_dir = store.requests_dir(&collection.id).unwrap();
        fs::remove_dir_all(&requests_dir).unwrap();

        let structure = store.load_structure().unwrap();

        assert!(!requests_dir.exists(), "the loader creates nothing");
        assert_eq!(structure.collections.len(), 1);
        assert!(structure.collections[0].requests.is_empty());
        assert!(structure.issues.is_empty());
    }

    #[test]
    fn load_structure_leaves_temporary_residue_in_place() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "One").unwrap();
        let residue = store
            .requests_dir(&collection.id)
            .unwrap()
            .join(format!(".posthaste-interrupted{TEMP_SUFFIX}"));
        fs::write(&residue, "{\"half\": ").unwrap();

        let structure = store.load_structure().unwrap();

        assert!(residue.exists(), "a structure load never deletes residue");
        assert_eq!(structure.collections[0].requests.len(), 1);
        assert_eq!(structure.collections[0].requests[0].id(), request.id);
        assert!(structure.issues.is_empty());
    }

    #[test]
    fn load_structure_reports_bad_documents_and_rewrites_nothing() {
        let (_dir, store) = store();
        store.load().unwrap();
        let good = store.create_collection("Good", 0).unwrap();
        let bad = store.create_collection("Bad", 1).unwrap();
        let (environment_slug, _) = store.create_environment("Dev").unwrap();
        let request = store.create_request(&good.id, "Broken").unwrap();

        let workspace_before = fs::read(store.workspace_file()).unwrap();
        let environment_path = store.environment_file(&environment_slug).unwrap();
        let environment_before = fs::read(&environment_path).unwrap();

        let collection_path = store.collection_file(&bad.id).unwrap();
        fs::write(&collection_path, b"not: [valid").unwrap();
        let request_path = store.request_file(&good.id, request.id).unwrap();
        fs::write(&request_path, b"not: [valid").unwrap();

        let structure = store.load_structure().unwrap();

        assert_eq!(structure.collections.len(), 1);
        assert_eq!(structure.collections[0].collection.id, good.id);
        assert!(structure.collections[0].requests.is_empty());
        assert_eq!(structure.issues.len(), 2, "{:?}", structure.issues);
        let issue_paths: Vec<&Path> = structure
            .issues
            .iter()
            .map(|issue| issue.path.as_path())
            .collect();
        assert!(issue_paths.contains(&collection_path.as_path()));
        assert!(issue_paths.contains(&request_path.as_path()));
        assert_eq!(fs::read(&collection_path).unwrap(), b"not: [valid");
        assert_eq!(fs::read(&request_path).unwrap(), b"not: [valid");
        assert_eq!(fs::read(store.workspace_file()).unwrap(), workspace_before);
        assert_eq!(fs::read(&environment_path).unwrap(), environment_before);
    }

    #[test]
    fn load_structure_errors_without_a_collections_directory() {
        let (_dir, store) = store();
        assert!(store.load_structure().is_err());
        assert!(!store.collections_dir().exists(), "nothing is created");
    }

    #[test]
    fn renaming_does_not_move_files() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Original", 0).unwrap();
        let request = store
            .create_request(&collection.id, "Original request")
            .unwrap();
        let collection_path = store.collection_file(&collection.id).unwrap();
        let request_path = store.request_file(&collection.id, request.id).unwrap();

        collection.name = "Renamed".into();
        store.save_collection(&collection).unwrap();
        let mut renamed_request = request.clone();
        renamed_request.name = "Renamed request".into();
        store
            .save_request(&collection.id, &renamed_request)
            .unwrap();

        assert!(collection_path.is_file());
        assert!(request_path.is_file());
        assert_eq!(read_collection(&store, &collection.id).name, "Renamed");
        assert_eq!(
            read_request(&store, &collection.id, request.id).name,
            "Renamed request"
        );
    }

    #[test]
    fn folder_entries_round_trip_through_the_collection_document() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let auth = collection.add_folder("Auth", None);
        let tokens = collection.add_folder("Tokens", Some(auth));
        store.save_collection(&collection).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        let stored = &loaded.collections[0].collection;
        assert_eq!(stored.folders.len(), 2);
        assert_eq!(stored.folder(auth).unwrap().name, "Auth");
        assert_eq!(stored.folder(auth).unwrap().parent_id, None);
        assert_eq!(stored.folder(tokens).unwrap().parent_id, Some(auth));
        assert_eq!(read_collection(&store, &collection.id), *stored);
    }

    #[test]
    fn folder_identifiers_stay_stable_across_rename_and_move() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let alpha = collection.add_folder("Alpha", None);
        let beta = collection.add_folder("Beta", None);
        let child = collection.add_folder("Child", Some(alpha));
        store.save_collection(&collection).unwrap();
        let collection_path = store.collection_file(&collection.id).unwrap();

        assert!(collection.rename_folder(alpha, "Renamed"));
        assert!(collection.move_folder(child, Some(beta)));
        store.save_collection(&collection).unwrap();

        let stored = read_collection(&store, &collection.id);
        assert_eq!(stored.folders.len(), 3);
        assert_eq!(stored.folder(alpha).unwrap().name, "Renamed");
        assert_eq!(stored.folder(child).unwrap().name, "Child");
        assert_eq!(stored.folder(child).unwrap().parent_id, Some(beta));
        assert!(collection_path.is_file());

        let loaded = store.load().unwrap();
        assert!(loaded.issues.is_empty());
        let reloaded = &loaded.collections[0].collection;
        assert_eq!(reloaded.folders.len(), 3);
        assert_eq!(reloaded.folder(alpha).unwrap().name, "Renamed");
        assert_eq!(reloaded.folder(child).unwrap().parent_id, Some(beta));
    }

    #[test]
    fn saving_a_collection_replaces_the_folder_list_atomically() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let first = collection.add_folder("First", None);
        collection.add_folder("Second", None);
        store.save_collection(&collection).unwrap();

        collection.remove_folder(first);
        store.save_collection(&collection).unwrap();

        let stored = read_collection(&store, &collection.id);
        assert_eq!(stored.folders.len(), 1);
        assert_eq!(stored.folders[0].name, "Second");

        let mut leftovers: Vec<_> = fs::read_dir(store.collection_dir(&collection.id).unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        leftovers.sort();
        assert_eq!(leftovers, ["collection.json", "requests"]);
    }

    #[test]
    fn folderless_collections_keep_their_file_unchanged() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&before).contains("folders"));

        let loaded = store.load().unwrap();
        assert!(loaded.issues.is_empty());
        assert_eq!(fs::read(&path).unwrap(), before);

        let mut edited = loaded.collections[0].collection.clone();
        edited.order = 3;
        store.save_collection(&edited).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("folders"));
    }

    /// Creates a folder entry with a fixed identifier, bypassing the cycle
    /// checks that the collection API applies to interactive moves.
    fn raw_folder(id: FolderId, name: &str, parent_id: Option<FolderId>) -> crate::model::Folder {
        let mut folder = crate::model::Folder::new(name, parent_id);
        folder.id = id;
        folder
    }

    #[test]
    fn nested_folders_load_with_sorted_siblings_and_requests() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let beta = raw_folder(FolderId::new(), "beta", None);
        let alpha_first = raw_folder(FolderId::new(), "alpha", None);
        let alpha_second = raw_folder(FolderId::new(), "Alpha", None);
        let tokens = raw_folder(FolderId::new(), "Tokens", Some(alpha_first.id));
        collection.folders = vec![
            beta.clone(),
            tokens.clone(),
            alpha_second.clone(),
            alpha_first.clone(),
        ];
        store.save_collection(&collection).unwrap();

        let mut login = store.create_request(&collection.id, "Login").unwrap();
        login.folder_id = Some(tokens.id);
        store.save_request(&collection.id, &login).unwrap();
        let status = store.create_request(&collection.id, "Status").unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        let stored = &loaded.collections[0].collection;
        // Root folders sort by lowercase name, ties by identifier; children
        // follow their parent group.
        assert_eq!(
            stored.folders,
            vec![alpha_first.clone(), alpha_second, beta, tokens.clone()]
        );
        assert_eq!(
            stored.folder(tokens.id).unwrap().parent_id,
            Some(alpha_first.id)
        );

        let requests = &loaded.collections[0].requests;
        let login_loaded = requests
            .iter()
            .find(|request| request.id() == login.id)
            .unwrap();
        assert_eq!(login_loaded.folder_id(), Some(tokens.id));
        let status_loaded = requests
            .iter()
            .find(|request| request.id() == status.id)
            .unwrap();
        assert_eq!(status_loaded.folder_id(), None);
    }

    #[test]
    fn loaded_folder_accessors_order_and_count_a_nested_tree() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let auth = collection.add_folder("Auth", None);
        let billing = collection.add_folder("billing", None);
        let tokens = collection.add_folder("Tokens", Some(auth));
        let keys = collection.add_folder("keys", Some(auth));
        let refresh = collection.add_folder("Refresh", Some(tokens));
        store.save_collection(&collection).unwrap();

        let mut login = store.create_request(&collection.id, "login").unwrap();
        login.folder_id = Some(tokens);
        store.save_request(&collection.id, &login).unwrap();
        let mut refresh_request = store
            .create_request(&collection.id, "Refresh token")
            .unwrap();
        refresh_request.folder_id = Some(refresh);
        store
            .save_request(&collection.id, &refresh_request)
            .unwrap();
        let mut key_request = store.create_request(&collection.id, "Key").unwrap();
        key_request.folder_id = Some(keys);
        store.save_request(&collection.id, &key_request).unwrap();
        let root_request = store.create_request(&collection.id, "Root").unwrap();

        let loaded = store.load().unwrap();
        assert!(loaded.issues.is_empty());
        let entry = &loaded.collections[0];

        let roots: Vec<_> = entry
            .folder_children(None)
            .iter()
            .map(|folder| folder.name.as_str())
            .collect();
        assert_eq!(roots, ["Auth", "billing"]);
        let auth_children: Vec<_> = entry
            .folder_children(Some(auth))
            .iter()
            .map(|folder| folder.name.as_str())
            .collect();
        assert_eq!(auth_children, ["keys", "Tokens"]);
        assert!(entry.folder_children(Some(billing)).is_empty());

        let root_requests = entry.folder_requests(None);
        assert_eq!(root_requests.len(), 1);
        assert_eq!(root_requests[0].spec(), Some(&root_request));
        let token_requests = entry.folder_requests(Some(tokens));
        assert_eq!(token_requests.len(), 1);
        assert_eq!(token_requests[0].spec(), Some(&login));
        assert!(entry.folder_requests(Some(auth)).is_empty());

        assert_eq!(
            entry.folder_subtree_ids(auth),
            vec![auth, keys, tokens, refresh]
        );
        assert_eq!(entry.folder_subtree_ids(billing), vec![billing]);
        assert!(entry.folder_subtree_ids(FolderId::new()).is_empty());

        assert_eq!(entry.folder_ancestors(refresh), vec![auth, tokens]);
        assert_eq!(entry.folder_ancestors(tokens), vec![auth]);
        assert!(entry.folder_ancestors(auth).is_empty());

        assert_eq!(entry.folder_request_count(auth), 3);
        assert_eq!(entry.folder_request_count(tokens), 2);
        assert_eq!(entry.folder_request_count(refresh), 1);
        assert_eq!(entry.folder_request_count(keys), 1);
        assert_eq!(entry.folder_request_count(billing), 0);
        assert_eq!(entry.folder_request_count(FolderId::new()), 0);
        assert_eq!(entry.folders().len(), 5);
        assert_eq!(entry.folder(auth).unwrap().name, "Auth");
    }

    #[test]
    fn collection_without_a_folders_field_loads_as_empty() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("folders"));

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        assert!(loaded.collections[0].collection.folders.is_empty());
    }

    #[test]
    fn duplicate_folder_identifiers_keep_the_first_entry() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let id = FolderId::new();
        let first = raw_folder(id, "First", None);
        let duplicate = raw_folder(id, "Second", None);
        collection.folders = vec![first.clone(), duplicate];
        store.save_collection(&collection).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].collection.folders, vec![first]);
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, path);
        assert!(loaded.issues[0].message.contains("duplicate folder"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn orphaned_folders_are_re_rooted() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let orphan = raw_folder(FolderId::new(), "Orphan", Some(FolderId::new()));
        let child = raw_folder(FolderId::new(), "Child", Some(orphan.id));
        collection.folders = vec![orphan.clone(), child.clone()];
        store.save_collection(&collection).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        let stored = &loaded.collections[0].collection;
        assert_eq!(
            stored.folders.len(),
            2,
            "orphaned folders are never dropped"
        );
        assert_eq!(stored.folder(orphan.id).unwrap().parent_id, None);
        assert_eq!(stored.folder(child.id).unwrap().parent_id, Some(orphan.id));
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, path);
        assert!(loaded.issues[0].message.contains("missing parent"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn orphaned_requests_are_re_rooted() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let mut request = store.create_request(&collection.id, "Orphan").unwrap();
        request.folder_id = Some(FolderId::new());
        store.save_request(&collection.id, &request).unwrap();
        let path = store.request_file(&collection.id, request.id).unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].folder_id(), None);
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, path);
        assert!(loaded.issues[0].message.contains("unknown folder"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn parent_cycles_are_broken_without_dropping_entries() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let a = raw_folder(FolderId::new(), "Alpha", None);
        let b = raw_folder(FolderId::new(), "Beta", Some(a.id));
        let mut a_cyclic = a.clone();
        a_cyclic.parent_id = Some(b.id);
        collection.folders = vec![a_cyclic, b.clone()];
        store.save_collection(&collection).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        let before = fs::read(&path).unwrap();
        let request = store.create_request(&collection.id, "Inside").unwrap();

        let loaded = store.load().unwrap();

        let stored = &loaded.collections[0].collection;
        assert_eq!(stored.folders.len(), 2, "both folders still load");
        assert_eq!(
            stored
                .folders
                .iter()
                .filter(|f| f.parent_id.is_none())
                .count(),
            1
        );
        assert!(stored.folder(a.id).is_some() && stored.folder(b.id).is_some());
        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].id(), request.id);
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, path);
        assert!(loaded.issues[0].message.contains("cycle"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn malformed_folder_lists_exclude_the_collection() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        fs::write(
            &path,
            "schema_version: 1\nid: demo\nname: Demo\norder: 0\nfolders: not-a-list\n",
        )
        .unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.collections.is_empty());
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, path);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn folder_identifiers_must_be_uuids() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        fs::write(
            &path,
            "schema_version: 1\nid: demo\nname: Demo\norder: 0\nfolders:\n  - id: not-a-uuid\n    name: Bad\n",
        )
        .unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.collections.is_empty());
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, path);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn deleting_collections_is_targeted() {
        let (_dir, store) = store();
        store.load().unwrap();
        let keep = store.create_collection("Keep", 0).unwrap();
        let remove = store.create_collection("Remove", 1).unwrap();
        let request = store.create_request(&remove.id, "Gone").unwrap();

        store.delete_collection(&remove.id).unwrap();

        assert!(!store.collection_dir(&remove.id).unwrap().exists());
        assert!(store.collection_dir(&keep.id).unwrap().is_dir());
        store.delete_collection(&remove.id).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].collection.id, keep.id);
        assert!(!store.request_file(&remove.id, request.id).unwrap().exists());
    }

    #[test]
    fn deleting_requests_is_targeted() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let keep = store.create_request(&collection.id, "Keep").unwrap();
        let remove = store.create_request(&collection.id, "Remove").unwrap();

        store.delete_request(&collection.id, remove.id).unwrap();

        assert!(
            !store
                .request_file(&collection.id, remove.id)
                .unwrap()
                .exists()
        );
        assert!(
            store
                .request_file(&collection.id, keep.id)
                .unwrap()
                .is_file()
        );
        let loaded = store.load().unwrap();
        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].spec(), Some(&keep));
    }

    #[test]
    fn full_re_saves_rewrite_folder_lists() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let auth = collection.add_folder("Auth", None);
        let tokens = collection.add_folder("Tokens", Some(auth));
        let loaded = LoadedCollection {
            collection: collection.clone(),
            requests: Vec::new(),
        };

        assert!(
            store
                .save_collections(std::slice::from_ref(&loaded))
                .is_success()
        );
        let mut stored = read_collection(&store, &collection.id);
        assert_eq!(stored.folders.len(), 2);
        assert_eq!(stored.folder(tokens).unwrap().parent_id, Some(auth));

        let mut edited = collection.clone();
        assert!(edited.rename_folder(auth, "Authentication"));
        let loaded = LoadedCollection {
            collection: edited,
            requests: Vec::new(),
        };
        store
            .save_all(&Workspace::new("ws"), std::slice::from_ref(&loaded), &[])
            .unwrap();

        stored = read_collection(&store, &collection.id);
        assert_eq!(stored.folder(auth).unwrap().name, "Authentication");
        assert_eq!(stored.folder(tokens).unwrap().parent_id, Some(auth));
    }

    #[test]
    fn cascade_deletion_removes_the_subtree_and_leaves_others_untouched() {
        let (_dir, store) = store();
        store.load().unwrap();
        let seeded = seed_tree(&store);
        let other = store.create_collection("Other", 1).unwrap();
        let other_path = store.collection_file(&other.id).unwrap();
        let other_before = fs::read(&other_path).unwrap();

        let mut loaded = store.load().unwrap();
        let entry = loaded_entry(&mut loaded, &seeded.collection.id);
        let issues = store
            .delete_folder_subtree(entry, &[seeded.auth, seeded.tokens])
            .unwrap();

        assert!(issues.is_empty());
        assert!(entry.collection.folder(seeded.auth).is_none());
        assert!(entry.collection.folder(seeded.tokens).is_none());
        assert_eq!(
            entry.collection.folder(seeded.billing).unwrap().parent_id,
            None
        );
        assert_eq!(entry.requests.len(), 1);
        assert_eq!(entry.requests[0].id(), seeded.ping.id);

        let requests = store.requests_dir(&seeded.collection.id).unwrap();
        assert!(!requests.join(format!("{}.json", seeded.login.id)).exists());
        assert!(!requests.join(format!("{}.json", seeded.status.id)).exists());
        assert!(
            store
                .request_file(&seeded.collection.id, seeded.ping.id)
                .unwrap()
                .is_file()
        );
        assert_eq!(fs::read(&other_path).unwrap(), other_before);

        let reloaded = store.load().unwrap();
        assert!(reloaded.issues.is_empty());
        let stored = reloaded
            .collections
            .iter()
            .find(|entry| entry.collection.id == seeded.collection.id)
            .unwrap();
        assert_eq!(stored.collection.folders.len(), 1);
        assert_eq!(stored.requests.len(), 1);
        assert_eq!(stored.requests[0].id(), seeded.ping.id);
    }

    #[test]
    fn failed_request_deletion_re_roots_the_request() {
        let (_dir, store) = store();
        store.load().unwrap();
        let seeded = seed_tree(&store);
        let mut loaded = store.load().unwrap();
        let entry = loaded_entry(&mut loaded, &seeded.collection.id);
        let login_path = store
            .request_file(&seeded.collection.id, seeded.login.id)
            .unwrap();

        // A directory in place of the file makes deletion fail.
        fs::remove_file(&login_path).unwrap();
        fs::create_dir(&login_path).unwrap();

        let issues = store
            .delete_folder_subtree(entry, &[seeded.auth, seeded.tokens])
            .unwrap();

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, login_path);
        assert!(issues[0].message.contains("could not be deleted"));
        assert!(login_path.exists(), "the undeleted request keeps its file");
        let login = entry
            .requests
            .iter()
            .find(|request| request.id() == seeded.login.id)
            .expect("the undeleted request stays loaded");
        assert_eq!(login.folder_id(), None);
        assert!(
            entry
                .requests
                .iter()
                .all(|request| request.id() != seeded.status.id),
            "successfully deleted requests leave memory"
        );
        assert_eq!(entry.requests.len(), 2);
    }

    #[test]
    fn failed_collection_write_leaves_requests_intact() {
        let (_dir, store) = store();
        store.load().unwrap();
        let seeded = seed_tree(&store);
        let mut loaded = store.load().unwrap();
        let entry = loaded_entry(&mut loaded, &seeded.collection.id);
        let collection_path = store.collection_file(&seeded.collection.id).unwrap();
        let folders_before = entry.collection.folders.clone();
        let requests_before = entry.requests.clone();
        let orphan_id = RequestId::new();
        let orphan_path = store
            .requests_dir(&seeded.collection.id)
            .unwrap()
            .join(format!("{orphan_id}.json"));
        fs::write(
            &orphan_path,
            format!(
                r#"{{"schema_version":1,"id":"{orphan_id}","name":"Orphan","method":"GET","url":"https://example.test/orphan","folder_id":"{}","auth":{{"type":"retired"}}}}"#,
                seeded.tokens
            ),
        )
        .unwrap();

        // A directory at the document path makes the atomic rename fail.
        fs::remove_file(&collection_path).unwrap();
        fs::create_dir(&collection_path).unwrap();

        let error = store
            .delete_folder_subtree(entry, &[seeded.auth, seeded.tokens])
            .unwrap_err();

        assert!(matches!(error, StorageError::Io { .. }));
        assert_eq!(entry.collection.folders, folders_before);
        assert_eq!(entry.requests, requests_before);
        for id in [seeded.login.id, seeded.status.id, seeded.ping.id] {
            assert!(
                store
                    .request_file(&seeded.collection.id, id)
                    .unwrap()
                    .is_file()
            );
        }
        assert!(
            orphan_path.is_file(),
            "a failed collection write leaves the sweep's candidates intact"
        );
    }

    #[test]
    fn cascade_deletion_sweeps_undecodable_orphans_and_spares_unreadable_documents() {
        let (_dir, store) = store();
        store.load().unwrap();
        let seeded = seed_tree(&store);
        let requests = store.requests_dir(&seeded.collection.id).unwrap();

        // A document the typed loader rejects (an unknown auth variant) but
        // whose folder reference is readable names a folder in the subtree.
        let orphan_id = RequestId::new();
        let orphan_path = requests.join(format!("{orphan_id}.json"));
        fs::write(
            &orphan_path,
            format!(
                r#"{{"schema_version":1,"id":"{orphan_id}","name":"Orphan","method":"GET","url":"https://example.test/orphan","folder_id":"{}","auth":{{"type":"retired"}}}}"#,
                seeded.tokens
            ),
        )
        .unwrap();

        // A malformed document cannot be attributed and keeps its bytes.
        let broken_path = requests.join("not-a-request.json");
        fs::write(&broken_path, b"not json").unwrap();
        let broken_before = fs::read(&broken_path).unwrap();

        // A document outside the subtree keeps its bytes.
        let ping_path = store
            .request_file(&seeded.collection.id, seeded.ping.id)
            .unwrap();
        let ping_before = fs::read(&ping_path).unwrap();

        let mut loaded = store.load().unwrap();
        let entry = loaded_entry(&mut loaded, &seeded.collection.id);
        assert!(
            entry
                .requests
                .iter()
                .all(|request| request.id() != orphan_id),
            "the undecodable document has no loaded entry"
        );

        let issues = store
            .delete_folder_subtree(entry, &[seeded.auth, seeded.tokens])
            .unwrap();

        assert!(issues.is_empty(), "unexpected issues: {issues:?}");
        assert!(
            !orphan_path.exists(),
            "the undecodable but attributable orphan is deleted"
        );
        assert_eq!(
            fs::read(&broken_path).unwrap(),
            broken_before,
            "a malformed document is left untouched"
        );
        assert_eq!(
            fs::read(&ping_path).unwrap(),
            ping_before,
            "a document outside the subtree is untouched"
        );
    }

    #[test]
    fn corrupt_files_are_reported_and_left_untouched() {
        let (_dir, store) = store();
        store.load().unwrap();
        let good = store.create_collection("Good", 0).unwrap();
        let broken = store.create_collection("Broken", 1).unwrap();
        let broken_path = store.collection_file(&broken.id).unwrap();
        fs::write(&broken_path, b"not: [valid").unwrap();
        let before = fs::read(&broken_path).unwrap();

        let loaded = store.load().unwrap();

        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].collection.id, good.id);
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, broken_path);
        assert!(loaded.issues[0].message.contains("invalid JSON"));
        assert_eq!(fs::read(&broken_path).unwrap(), before);
    }

    #[test]
    fn newer_schema_files_are_rejected_and_left_untouched() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Future", 0).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        fs::write(
            &path,
            r#"{"schema_version":99,"id":"future","name":"Future","order":0}"#,
        )
        .unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.collections.is_empty());
        assert_eq!(loaded.issues.len(), 1);
        assert!(loaded.issues[0].message.contains("newer than supported"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Request").unwrap();
        let path = store.request_file(&collection.id, request.id).unwrap();
        let mut document: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        document["future_field"] = serde_json::json!("ignored");
        fs::write(&path, serde_json::to_string_pretty(&document).unwrap()).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.collections[0].requests[0].name(), "Request");
    }

    #[test]
    fn id_mismatches_adopt_the_directory_name() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let path = store.collection_file(&collection.id).unwrap();
        fs::write(
            &path,
            r#"{"schema_version":1,"id":"other","name":"Demo","order":0}"#,
        )
        .unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].collection.id, "demo");
        assert!(loaded.issues[0].message.contains("does not match"));
    }

    #[test]
    fn missing_directories_are_created() {
        let (dir, store) = store();
        store.load().unwrap();
        fs::remove_dir_all(store.collections_dir()).unwrap();
        fs::remove_dir_all(store.environments_dir()).unwrap();

        let loaded = store.load().unwrap();
        assert!(loaded.collections.is_empty());
        assert!(store.collections_dir().is_dir());
        assert!(store.environments_dir().is_dir());
        assert_eq!(dir.path(), store.root());
    }

    #[test]
    fn unreadable_request_files_are_reported_without_aborting() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let good = store.create_request(&collection.id, "Good").unwrap();
        let bad = store.create_request(&collection.id, "Bad").unwrap();
        let bad_path = store.request_file(&collection.id, bad.id).unwrap();
        fs::write(&bad_path, [0xff, 0xfe, 0xfd]).unwrap();

        let loaded = store.load().unwrap();

        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].spec(), Some(&good));
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, bad_path);
        assert!(!loaded.issues[0].message.is_empty());
    }

    #[test]
    fn missing_requests_directory_is_recreated() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        fs::remove_dir_all(store.requests_dir(&collection.id).unwrap()).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.collections.len(), 1);
        assert!(store.requests_dir(&collection.id).unwrap().is_dir());
    }

    #[test]
    fn unsupported_files_and_subdirectories_are_ignored() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let requests = store.requests_dir(&collection.id).unwrap();
        fs::write(requests.join("notes.txt"), "ignore").unwrap();
        fs::create_dir(requests.join("nested")).unwrap();

        let loaded = store.load().unwrap();
        assert!(loaded.issues.is_empty());
        assert!(loaded.collections[0].requests.is_empty());
    }

    #[test]
    fn the_request_scan_removes_residue_and_keeps_every_other_entry_semantics() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let good = store.create_request(&collection.id, "Good").unwrap();
        let bad = store.create_request(&collection.id, "Bad").unwrap();
        let requests = store.requests_dir(&collection.id).unwrap();
        let residue = requests.join(format!(".posthaste-interrupted{TEMP_SUFFIX}"));
        fs::write(&residue, "{\"half\": ").unwrap();
        fs::write(requests.join("notes.txt"), "ignore").unwrap();
        fs::create_dir(requests.join("nested")).unwrap();
        let bad_path = store.request_file(&collection.id, bad.id).unwrap();
        fs::write(&bad_path, b"not: [valid").unwrap();

        let loaded = store.load().unwrap();

        assert!(!residue.exists(), "the scan removes atomic-write residue");
        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].spec(), Some(&good));
        assert_eq!(loaded.issues.len(), 1, "{:?}", loaded.issues);
        assert_eq!(loaded.issues[0].path, bad_path);
        assert!(loaded.issues[0].message.contains("invalid JSON"));
    }

    #[test]
    fn corrupt_request_issues_follow_file_stem_order() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let mut paths: Vec<PathBuf> = ["Alpha", "Bravo", "Charlie"]
            .into_iter()
            .map(|name| {
                let request = store.create_request(&collection.id, name).unwrap();
                store.request_file(&collection.id, request.id).unwrap()
            })
            .collect();
        for path in &paths {
            fs::write(path, b"not: [valid").unwrap();
        }
        paths.sort_by(|left, right| left.file_stem().cmp(&right.file_stem()));

        let loaded = store.load().unwrap();

        assert_eq!(loaded.issues.len(), paths.len(), "{:?}", loaded.issues);
        let reported: Vec<PathBuf> = loaded
            .issues
            .iter()
            .map(|issue| issue.path.clone())
            .collect();
        assert_eq!(reported, paths, "issues keep file-stem order");
    }

    #[test]
    fn save_all_restores_changed_in_memory_state() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Original", 0).unwrap();
        let request = store
            .create_request(&collection.id, "Original request")
            .unwrap();
        let (environment_slug, _) = store.create_environment("Original env").unwrap();

        let mut loaded = store.load().unwrap();
        loaded.workspace.name = "Renamed workspace".into();
        loaded.collections[0].collection.name = "Renamed collection".into();
        loaded.collections[0].requests[0].spec_mut().unwrap().name = "Renamed request".into();
        loaded.environments[0].environment.name = "Renamed env".into();
        loaded.environments[0]
            .environment
            .vars
            .insert("host".into(), "example.com".into());
        // Only a shared value is written into the document; an unmarked value
        // is private and would be stored machine-locally instead.
        loaded.environments[0]
            .environment
            .shared_vars
            .insert("host".into());
        store
            .save_all(&loaded.workspace, &loaded.collections, &loaded.environments)
            .unwrap();

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.workspace.name, "Renamed workspace");
        assert_eq!(
            reloaded.collections[0].collection.name,
            "Renamed collection"
        );
        assert_eq!(
            reloaded.collections[0].requests[0].name(),
            "Renamed request"
        );
        assert_eq!(reloaded.collections[0].requests[0].id(), request.id);
        assert_eq!(reloaded.environments[0].slug, environment_slug);
        assert_eq!(reloaded.environments[0].environment.name, "Renamed env");
        assert_eq!(
            reloaded.environments[0].environment.vars.get("host"),
            Some(&"example.com".to_owned())
        );
    }

    #[derive(Serialize)]
    struct Sample {
        value: u32,
    }

    #[test]
    fn atomic_write_replaces_content_without_leftovers() {
        let (dir, _store) = store();
        let path = dir.path().join("document.json");
        fs::write(&path, "{\"value\": 1}\n").unwrap();

        write_document_atomic(&path, &Sample { value: 2 }).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "{\n  \"value\": 2\n}\n");
        let json_files: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect();
        assert_eq!(json_files.len(), 1);
    }

    #[derive(Debug, PartialEq, Serialize, serde::Deserialize)]
    struct VersionedSample {
        #[serde(default)]
        schema_version: u32,
        value: u32,
    }

    impl Versioned for VersionedSample {
        fn schema_version(&self) -> u32 {
            self.schema_version
        }
    }

    #[test]
    fn json_store_reports_the_same_load_outcomes_as_the_typed_stores() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::in_dir(dir.path(), "sample.json");

        assert_eq!(
            store.load::<VersionedSample>().unwrap(),
            LoadOutcome::Absent,
            "a missing document is absent, not an error"
        );

        store
            .write(&VersionedSample {
                schema_version: SCHEMA_VERSION,
                value: 7,
            })
            .unwrap();
        assert_eq!(
            store.load::<VersionedSample>().unwrap(),
            LoadOutcome::Loaded(VersionedSample {
                schema_version: SCHEMA_VERSION,
                value: 7,
            })
        );
        assert!(
            !fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().ends_with(TEMP_SUFFIX)),
            "a completed write leaves no temporary residue"
        );

        fs::write(store.path(), b"{ not json").unwrap();
        let error = store.load::<VersionedSample>().unwrap_err();
        assert!(matches!(error, StorageError::Parse { .. }), "got {error:?}");

        fs::write(
            store.path(),
            format!(r#"{{"schema_version": {}}}"#, SCHEMA_VERSION + 1),
        )
        .unwrap();
        let error = store.load::<VersionedSample>().unwrap_err();
        assert!(
            matches!(error, StorageError::UnsupportedSchema { .. }),
            "got {error:?}"
        );
    }

    #[test]
    fn a_valid_versioned_document_loads_from_its_parsed_value() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::in_dir(dir.path(), "sample.json");
        fs::write(
            store.path(),
            format!(r#"{{"schema_version":{},"value":7}}"#, SCHEMA_VERSION),
        )
        .unwrap();

        assert_eq!(
            store.load::<VersionedSample>().unwrap(),
            LoadOutcome::Loaded(VersionedSample {
                schema_version: SCHEMA_VERSION,
                value: 7,
            })
        );
    }

    #[test]
    fn a_newer_schema_is_rejected_before_the_typed_shape_is_decoded() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::in_dir(dir.path(), "future.json");
        // `value` cannot decode as `u32`, so decoding the shape first would
        // report a parse error instead of the actionable schema error.
        fs::write(
            store.path(),
            format!(
                r#"{{"schema_version":{},"value":"not a number"}}"#,
                SCHEMA_VERSION + 1
            ),
        )
        .unwrap();

        let error = store.load::<VersionedSample>().unwrap_err();

        assert!(
            matches!(error, StorageError::UnsupportedSchema { .. }),
            "got {error:?}"
        );
        assert_eq!(error.path(), Some(store.path()));
    }

    #[test]
    fn a_malformed_typed_document_still_names_its_path_in_the_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::in_dir(dir.path(), "malformed.json");
        fs::write(
            store.path(),
            format!(
                r#"{{"schema_version":{},"value":"not a number"}}"#,
                SCHEMA_VERSION
            ),
        )
        .unwrap();

        let error = store.load::<VersionedSample>().unwrap_err();

        assert!(matches!(error, StorageError::Parse { .. }), "got {error:?}");
        assert_eq!(error.path(), Some(store.path()));
        assert!(error.detail().contains("invalid JSON"));
    }

    #[test]
    fn stores_rooted_at_one_directory_write_distinct_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = JsonStore::in_dir(dir.path(), "first.json");
        let second = JsonStore::in_dir(dir.path(), "second.json");

        first
            .write(&VersionedSample {
                schema_version: SCHEMA_VERSION,
                value: 1,
            })
            .unwrap();
        second
            .write(&VersionedSample {
                schema_version: SCHEMA_VERSION,
                value: 2,
            })
            .unwrap();

        assert_ne!(first.path(), second.path());
        assert_eq!(
            first.load::<VersionedSample>().unwrap(),
            LoadOutcome::Loaded(VersionedSample {
                schema_version: SCHEMA_VERSION,
                value: 1,
            }),
            "one store never reads the other's document"
        );
        assert_eq!(
            second.load::<VersionedSample>().unwrap(),
            LoadOutcome::Loaded(VersionedSample {
                schema_version: SCHEMA_VERSION,
                value: 2,
            })
        );
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "only the two documents remain: {names:?}");
        assert!(
            names.iter().all(|name| !name.ends_with(TEMP_SUFFIX)),
            "neither store sees the other's temporary residue: {names:?}"
        );
    }

    struct FailingSerialize;

    impl Serialize for FailingSerialize {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            Err(<S::Error as serde::ser::Error>::custom("synthetic failure"))
        }
    }

    #[test]
    fn serialization_failure_leaves_destination_unchanged() {
        let (dir, _store) = store();
        let path = dir.path().join("document.json");
        fs::write(&path, "{\"value\": 1}\n").unwrap();

        let error = write_document_atomic(&path, &FailingSerialize).unwrap_err();

        assert!(matches!(error, StorageError::Serialize { .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"value\": 1}\n");
    }

    #[test]
    fn temp_file_creation_failure_is_reported() {
        let (dir, _store) = store();
        let parent_as_file = dir.path().join("not-a-dir");
        fs::write(&parent_as_file, "file").unwrap();
        let path = parent_as_file.join("document.json");

        let error = write_document_atomic(&path, &Sample { value: 1 }).unwrap_err();
        assert!(matches!(error, StorageError::Io { .. }));
        assert_eq!(fs::read_to_string(&parent_as_file).unwrap(), "file");
    }

    #[test]
    fn json_documents_round_trip_byte_identically() {
        let (_dir, store) = store();
        let loaded = store.load().unwrap();
        let path = store.workspace_file();
        let before = fs::read(&path).unwrap();
        let text = String::from_utf8(before.clone()).unwrap();
        assert!(text.ends_with('\n'));
        let value: serde_json::Value = serde_json::from_slice(&before).unwrap();
        assert_eq!(value["schema_version"], 1);

        let report = store.save_workspace(&loaded.workspace).unwrap();

        assert!(report.is_success());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn corrupt_json_is_reported_and_left_untouched() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        let path = store.request_file(&collection.id, request.id).unwrap();
        fs::write(&path, "not: [valid").unwrap();
        let before = fs::read(&path).unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.collections[0].requests.is_empty());
        assert!(
            loaded
                .issues
                .iter()
                .any(|issue| issue.path == path && issue.message.contains("invalid JSON"))
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn workspace_document_corruption_is_quarantined_and_replaced() {
        let (_dir, store) = store();
        store.load().unwrap();
        fs::write(store.workspace_file(), "not: [valid").unwrap();
        let before = fs::read(store.workspace_file()).unwrap();

        let loaded = store.load().unwrap();

        assert_eq!(loaded.workspace.name, DEFAULT_WORKSPACE_NAME);
        assert_eq!(loaded.issues.len(), 1);
        let quarantined = fs::read_dir(store.root())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("workspace.json.corrupt-"))
            })
            .expect("the damaged document is preserved");
        assert!(loaded.issues[0].path == quarantined);
        assert_eq!(fs::read(&quarantined).unwrap(), before);
        assert!(store.workspace_file().is_file());
        assert_ne!(fs::read(store.workspace_file()).unwrap(), before);

        // Creating a collection and saving again writes a valid document and
        // never touches the preserved copy.
        store.create_collection("Fresh", 0).unwrap();
        let report = store.save_workspace(&loaded.workspace).unwrap();
        assert!(report.is_success());
        assert_eq!(fs::read(&quarantined).unwrap(), before);
        assert_eq!(
            read_versioned::<WorkspaceDocument>(&store.workspace_file())
                .unwrap()
                .name,
            DEFAULT_WORKSPACE_NAME
        );
    }

    fn quarantine_files(store: &WorkspaceStore) -> Vec<PathBuf> {
        fs::read_dir(store.root())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".corrupt-"))
            })
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn an_undetachable_quarantine_is_reported_and_never_overwritten() {
        use std::os::windows::fs::OpenOptionsExt;

        let (_dir, store) = store();
        store.load().unwrap();
        let path = store.workspace_file();
        fs::write(&path, "not: [valid").unwrap();
        let before = fs::read(&path).unwrap();

        // An exclusive handle makes both reading the document and renaming it
        // fail, the way a locked file would in practice.
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let loaded = store.load().unwrap();
        drop(locked);

        assert_eq!(loaded.workspace.name, DEFAULT_WORKSPACE_NAME);
        assert!(
            loaded
                .issues
                .iter()
                .any(|issue| issue.path == path && issue.message.contains("could not be preserved")),
            "{:?}",
            loaded.issues
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(quarantine_files(&store).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_undetachable_quarantine_is_reported_and_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, store) = store();
        store.load().unwrap();
        let path = store.workspace_file();
        fs::write(&path, "not: [valid").unwrap();
        let before = fs::read(&path).unwrap();

        // A directory that cannot be written cannot accept the rename.
        fs::set_permissions(store.root(), fs::Permissions::from_mode(0o555)).unwrap();
        let loaded = store.load().unwrap();
        fs::set_permissions(store.root(), fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(loaded.workspace.name, DEFAULT_WORKSPACE_NAME);
        assert!(
            loaded
                .issues
                .iter()
                .any(|issue| issue.path == path && issue.message.contains("could not be preserved")),
            "{:?}",
            loaded.issues
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(quarantine_files(&store).is_empty());
    }

    #[test]
    fn quarantine_files_are_never_enumerated_as_documents() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        let (environment_slug, _environment) = store.create_environment("Dev").unwrap();
        let preserved = store.root().join("workspace.json.corrupt-123");
        fs::write(&preserved, "not: [valid").unwrap();
        let nested = store
            .request_file(&collection.id, request.id)
            .unwrap()
            .with_file_name("preserved.json.corrupt-42");
        fs::write(&nested, "not: [valid").unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty(), "{:?}", loaded.issues);
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].id(), request.id);
        assert_eq!(loaded.environments.len(), 1);
        assert_eq!(loaded.environments[0].slug, environment_slug);
        assert_eq!(fs::read(&preserved).unwrap(), b"not: [valid");
        assert_eq!(fs::read(&nested).unwrap(), b"not: [valid");
        assert!(store.is_quarantined_document(&nested));
    }

    #[test]
    fn only_quarantined_documents_are_deletable() {
        let (_dir, store) = store();
        store.load().unwrap();
        let preserved = store.root().join("workspace.json.corrupt-1700000000000");
        let collided = store.root().join("workspace.json.corrupt-1700000000000-2");
        let nested_dir = store.collections_dir().join("demo").join(REQUESTS_DIR);
        fs::create_dir_all(&nested_dir).unwrap();
        let nested = nested_dir.join("request.json.corrupt-9");
        for path in [&preserved, &collided, &nested] {
            fs::write(path, b"damaged").unwrap();
        }

        assert!(store.is_quarantined_document(&preserved));
        assert!(store.is_quarantined_document(&collided));
        assert!(store.is_quarantined_document(&nested));

        assert!(!store.is_quarantined_document(&store.workspace_file()));
        assert!(!store.is_quarantined_document(&store.root().join("workspace.json.corrupt")));
        assert!(!store.is_quarantined_document(&store.root().join("workspace.json.corrupt-abc")));
        assert!(!store.is_quarantined_document(&store.root().join("workspace.json.corrupt-5-x")));
        assert!(!store.is_quarantined_document(&store.root().join(".corrupt-5")));

        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("workspace.json.corrupt-5");
        fs::write(&outside, b"damaged").unwrap();
        assert!(!store.is_quarantined_document(&outside));

        let traversal = store
            .root()
            .join("..")
            .join(store.root().file_name().unwrap())
            .join("workspace.json.corrupt-5");
        assert!(!store.is_quarantined_document(&traversal));
    }

    #[test]
    fn deleting_a_quarantined_document_removes_only_that_file() {
        let (_dir, store) = store();
        store.load().unwrap();
        let preserved = store.root().join("workspace.json.corrupt-77");
        fs::write(&preserved, b"damaged").unwrap();
        let workspace_before = fs::read(store.workspace_file()).unwrap();

        store.delete_quarantined_document(&preserved).unwrap();

        assert!(!preserved.exists());
        assert_eq!(fs::read(store.workspace_file()).unwrap(), workspace_before);

        // A preserved file that is already gone counts as deleted.
        store.delete_quarantined_document(&preserved).unwrap();
    }

    #[test]
    fn deleting_a_live_document_is_refused() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        let live = store.request_file(&collection.id, request.id).unwrap();
        let before = fs::read(&live).unwrap();

        let error = store.delete_quarantined_document(&live).unwrap_err();

        assert!(matches!(error, StorageError::InvalidEntry { .. }));
        assert_eq!(fs::read(&live).unwrap(), before);
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_quarantined_document_is_not_deleted() {
        use std::os::windows::fs::OpenOptionsExt;

        let (_dir, store) = store();
        store.load().unwrap();
        let preserved = store.root().join("workspace.json.corrupt-5");
        fs::write(&preserved, b"damaged").unwrap();
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&preserved)
            .unwrap();

        let error = store.delete_quarantined_document(&preserved).unwrap_err();
        drop(locked);

        assert!(matches!(error, StorageError::Io { .. }), "{error:?}");
        assert_eq!(fs::read(&preserved).unwrap(), b"damaged");
    }

    #[cfg(unix)]
    #[test]
    fn a_quarantined_document_in_an_unwritable_directory_is_not_deleted() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, store) = store();
        store.load().unwrap();
        let preserved = store.root().join("workspace.json.corrupt-5");
        fs::write(&preserved, b"damaged").unwrap();
        fs::set_permissions(store.root(), fs::Permissions::from_mode(0o555)).unwrap();

        let error = store.delete_quarantined_document(&preserved).unwrap_err();
        fs::set_permissions(store.root(), fs::Permissions::from_mode(0o755)).unwrap();

        assert!(matches!(error, StorageError::Io { .. }), "{error:?}");
        assert_eq!(fs::read(&preserved).unwrap(), b"damaged");
    }

    #[test]
    fn save_all_reports_one_failed_document_and_writes_the_rest() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        let (environment_slug, _environment) = store.create_environment("Dev").unwrap();
        let loaded = store.load().unwrap();

        // A directory in place of the request file makes that one write fail.
        let request_path = store.request_file(&collection.id, request.id).unwrap();
        fs::remove_file(&request_path).unwrap();
        fs::create_dir(&request_path).unwrap();

        let report = store
            .save_all(&loaded.workspace, &loaded.collections, &loaded.environments)
            .unwrap();

        assert!(!report.is_success());
        assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
        assert_eq!(report.failures[0].path, request_path);
        assert!(!report.written.contains(&request_path));
        for expected in [
            store.workspace_file(),
            store.collection_file(&collection.id).unwrap(),
            store.environment_file(&environment_slug).unwrap(),
        ] {
            assert!(
                report.written.contains(&expected),
                "{} was not written",
                expected.display()
            );
        }
        assert!(
            serde_json::from_str::<serde_json::Value>(
                &fs::read_to_string(store.workspace_file()).unwrap()
            )
            .is_ok()
        );
    }

    #[test]
    fn interrupted_write_residue_is_cleaned_up_without_touching_documents() {
        let (dir, _store) = store();
        let path = dir.path().join("document.json");
        fs::write(&path, "{\"value\": 1}\n").unwrap();
        let residue = dir
            .path()
            .join(format!(".posthaste-interrupted{TEMP_SUFFIX}"));
        fs::write(&residue, "{\"value\": 2").unwrap();

        cleanup_temporary_files(dir.path());

        assert!(!residue.exists(), "the interrupted write's residue is gone");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"value\": 1}\n",
            "the previous document is untouched"
        );
    }

    // ---------------------------------------------------------------------
    // Lazy request loading
    // ---------------------------------------------------------------------

    fn cached_store() -> (TempDir, TempDir, WorkspaceStore) {
        let root = tempfile::tempdir().expect("workspace dir");
        let cache = tempfile::tempdir().expect("cache dir");
        let store = WorkspaceStore::at_cached(root.path(), cache.path());
        (root, cache, store)
    }

    fn index_entry(name: &str) -> RequestIndexEntry {
        let id = RequestId::new();
        RequestIndexEntry {
            id,
            name: name.to_owned(),
            method: HttpMethod::Get,
            url: String::new(),
            protocol: RequestProtocol::Http,
            folder_id: None,
            file_name: format!("{id}.json"),
            modified_s: 1,
            modified_ns: 2,
            size: 3,
        }
    }

    fn unloaded_entry(request: &RequestSpec, path: &Path) -> RequestEntry {
        RequestEntry::Unloaded {
            summary: RequestSummary {
                id: request.id,
                name: request.name.clone(),
                method: request.method,
                url: request.url.clone(),
                protocol: request.protocol,
                folder_id: request.folder_id,
            },
            fingerprint: FileFingerprint::from_path(path).expect("fingerprint"),
        }
    }

    fn patch_index_fingerprint(store: &WorkspaceStore, slug: &str, path: &Path) {
        let mut index = store.read_index(slug).expect("index exists");
        let fingerprint = FileFingerprint::from_path(path).expect("fingerprint");
        let entry = index.entries.first_mut().expect("cached entry");
        entry.file_name = fingerprint.file_name;
        entry.modified_s = fingerprint.modified_s;
        entry.modified_ns = fingerprint.modified_ns;
        entry.size = fingerprint.size;
        store.write_index(slug, &index).expect("write index");
    }

    fn tree_files(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).expect("read tree").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    #[ignore = "owner runs the release baseline; cargo test -p posthaste-core --release -- --ignored --nocapture load_baseline"]
    fn load_baseline() {
        let root = tempfile::tempdir().expect("workspace dir");
        let cache = tempfile::tempdir().expect("cache dir");
        let store = WorkspaceStore::at(root.path());
        store.load().expect("load workspace");
        let collection = store.create_collection("Baseline", 0).expect("collection");
        for index in 0..2_000 {
            let mut request = RequestSpec::new(format!("Request {index:04}"));
            request.url = format!("https://example.com/items/{index}");
            store
                .save_request(&collection.id, &request)
                .expect("save request");
        }

        let started = std::time::Instant::now();
        let full = store.load().expect("full load");
        let full_elapsed = started.elapsed();

        let cached = WorkspaceStore::with_cache_dir(root.path(), Some(cache.path().to_path_buf()));
        cached.load().expect("build index");
        let started = std::time::Instant::now();
        let cached_load = cached.load().expect("cached load");
        let cached_elapsed = started.elapsed();

        let count = full.collections[0].requests.len();
        assert_eq!(count, 2_000);
        assert_eq!(cached_load.collections[0].requests.len(), 2_000);
        println!(
            "load_baseline: {count} requests, full {} ms, cached {} ms",
            full_elapsed.as_millis(),
            cached_elapsed.as_millis()
        );
    }

    #[test]
    fn request_entry_accessors_read_both_variants() {
        let folder = FolderId::new();
        let mut spec = RequestSpec::new("Loaded");
        spec.method = HttpMethod::Post;
        spec.url = "https://example.com/loaded".into();
        spec.folder_id = Some(folder);
        let loaded = RequestEntry::Loaded(Box::new(spec.clone()));

        assert_eq!(loaded.id(), spec.id);
        assert_eq!(loaded.name(), "Loaded");
        assert_eq!(loaded.method(), HttpMethod::Post);
        assert_eq!(loaded.url(), "https://example.com/loaded");
        assert_eq!(loaded.folder_id(), Some(folder));
        assert_eq!(loaded.spec(), Some(&spec));
        assert!(loaded.clone().spec_mut().is_some());

        let summary = RequestSummary {
            id: RequestId::new(),
            name: "Unloaded".into(),
            method: HttpMethod::Delete,
            url: "https://example.com/unloaded".into(),
            protocol: RequestProtocol::Http,
            folder_id: Some(folder),
        };
        let fingerprint = FileFingerprint {
            file_name: format!("{}.json", summary.id),
            modified_s: 1,
            modified_ns: 2,
            size: 3,
        };
        let mut unloaded = RequestEntry::Unloaded {
            summary: summary.clone(),
            fingerprint,
        };

        assert_eq!(unloaded.id(), summary.id);
        assert_eq!(unloaded.name(), "Unloaded");
        assert_eq!(unloaded.method(), HttpMethod::Delete);
        assert_eq!(unloaded.url(), "https://example.com/unloaded");
        assert_eq!(unloaded.folder_id(), Some(folder));
        assert_eq!(unloaded.spec(), None);
        assert!(unloaded.spec_mut().is_none());

        unloaded.set_folder_id(None);
        assert_eq!(unloaded.folder_id(), None);
        assert!(matches!(unloaded, RequestEntry::Unloaded { .. }));
    }

    #[test]
    fn load_request_reads_one_document() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();

        assert_eq!(
            store.load_request(&collection.id, request.id).unwrap(),
            request
        );
    }

    #[test]
    fn an_index_entry_written_before_protocols_still_loads() {
        let json = serde_json::to_string(&index_entry("Old")).expect("serialize");
        let json = json.replace(r#""protocol":"http","#, "");
        assert!(!json.contains(r#""protocol""#));

        let entry: RequestIndexEntry = serde_json::from_str(&json).expect("old cache loads");
        assert_eq!(entry.protocol, RequestProtocol::Http);
    }

    #[test]
    fn request_mutations_keep_the_websocket_protocol() {
        let (_dir, store) = store();
        store.load().unwrap();
        let mut collection = store.create_collection("Demo", 0).unwrap();
        let folder = collection.add_folder("Sockets", None);
        store.save_collection(&collection).unwrap();

        let mut request = store.create_request(&collection.id, "Socket").unwrap();
        request.protocol = RequestProtocol::WebSocket;
        request.subprotocols = vec!["graphql-ws".to_owned()];
        store.save_request(&collection.id, &request).unwrap();

        // Rename.
        let mut renamed = request.clone();
        renamed.name = "Renamed socket".into();
        store.save_request(&collection.id, &renamed).unwrap();
        let loaded = read_request(&store, &collection.id, request.id);
        assert_eq!(loaded.name, "Renamed socket");
        assert_eq!(loaded.protocol, RequestProtocol::WebSocket);
        assert_eq!(loaded.subprotocols, vec!["graphql-ws".to_owned()]);

        // Move into a folder.
        let mut moved = renamed.clone();
        moved.folder_id = Some(folder);
        store.save_request(&collection.id, &moved).unwrap();
        let loaded = read_request(&store, &collection.id, request.id);
        assert_eq!(loaded.folder_id, Some(folder));
        assert_eq!(loaded.protocol, RequestProtocol::WebSocket);

        // Duplicate as a new document.
        let mut duplicated = moved.clone();
        duplicated.id = RequestId::new();
        duplicated.name = "Renamed socket copy".into();
        store.save_request(&collection.id, &duplicated).unwrap();
        let loaded = read_request(&store, &collection.id, duplicated.id);
        assert_eq!(loaded.protocol, RequestProtocol::WebSocket);
        assert_eq!(loaded.subprotocols, vec!["graphql-ws".to_owned()]);
    }

    #[test]
    fn load_request_reports_a_missing_document() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let missing = RequestId::new();

        let error = store.load_request(&collection.id, missing).unwrap_err();
        assert!(matches!(error, StorageError::InvalidEntry { .. }));
        assert!(error.detail().contains("does not exist"));
        assert_eq!(
            error.path(),
            Some(
                store
                    .request_file(&collection.id, missing)
                    .unwrap()
                    .as_path()
            )
        );
    }

    #[test]
    fn load_request_reports_corrupt_json() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        let path = store.request_file(&collection.id, request.id).unwrap();
        fs::write(&path, "not: [valid").unwrap();

        let error = store.load_request(&collection.id, request.id).unwrap_err();
        assert!(matches!(error, StorageError::Parse { .. }));
        assert!(error.detail().contains("invalid JSON"));
        assert_eq!(error.path(), Some(path.as_path()));
    }

    #[test]
    fn load_request_rejects_a_newer_schema() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        let path = store.request_file(&collection.id, request.id).unwrap();
        let document = serde_json::json!({
            "schema_version": SCHEMA_VERSION + 1,
            "id": request.id,
            "name": "Future",
            "method": "GET",
            "url": "",
        });
        fs::write(&path, serde_json::to_string(&document).unwrap()).unwrap();

        let error = store.load_request(&collection.id, request.id).unwrap_err();
        assert!(matches!(
            error,
            StorageError::UnsupportedSchema {
                found,
                supported,
                ..
            } if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION
        ));
    }

    #[test]
    fn load_request_rejects_a_stem_id_mismatch() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        let path = store.request_file(&collection.id, request.id).unwrap();
        let mut other = RequestSpec::new("Other");
        other.id = RequestId::new();
        fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();

        let error = store.load_request(&collection.id, request.id).unwrap_err();
        assert!(matches!(error, StorageError::InvalidEntry { .. }));
        assert!(error.detail().contains("does not match file name"));
    }

    #[test]
    fn workspace_keys_are_stable_and_isolated() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        assert_eq!(workspace_key(first.path()), workspace_key(first.path()));
        assert_ne!(workspace_key(first.path()), workspace_key(second.path()));
    }

    #[test]
    fn cache_location_is_below_the_platform_cache_directory() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::with_cache_dir(root.path(), Some(cache.path().to_path_buf()));

        let expected = cache
            .path()
            .join(paths::PRODUCT_DIR)
            .join("index")
            .join(workspace_key(root.path()).to_string());
        assert_eq!(store.cache_root(), Some(expected.as_path()));
        assert_eq!(store.index_file("demo"), Some(expected.join("demo.json")));
    }

    #[test]
    fn an_unresolvable_cache_disables_caching_without_failing() {
        let (dir, _store) = store();
        let store = WorkspaceStore::with_cache_dir(dir.path(), None);

        let loaded = store.load().unwrap();
        assert_eq!(loaded.workspace.name, DEFAULT_WORKSPACE_NAME);
        assert!(store.cache_root().is_none());
        assert!(store.index_file("demo").is_none());
    }

    #[test]
    fn index_round_trips_with_sorted_entries() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        let first = index_entry("Zeta");
        let second = index_entry("Alpha");
        let index = RequestIndex::new("demo", vec![first.clone(), second.clone()]);

        store.write_index("demo", &index).unwrap();
        let read = store.read_index("demo").unwrap();

        assert_eq!(read, index);
        assert_eq!(read.entries[0].id, first.id.min(second.id));
    }

    #[test]
    fn index_read_errors_are_discardable() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        let path = store.index_file("demo").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        fs::write(&path, "not json").unwrap();
        assert!(matches!(
            store.read_index("demo"),
            Err(StorageError::Parse { .. })
        ));

        for version in [INDEX_VERSION - 1, INDEX_VERSION + 1] {
            let document = serde_json::json!({
                "index_version": version,
                "collection_id": "demo",
                "entries": [],
            });
            fs::write(&path, serde_json::to_string(&document).unwrap()).unwrap();
            let error = store.read_index("demo").unwrap_err();
            assert!(matches!(error, StorageError::InvalidEntry { .. }));
            assert!(error.detail().contains("index_version"));
        }

        let document = serde_json::json!({
            "index_version": INDEX_VERSION,
            "collection_id": "other",
            "entries": [],
        });
        fs::write(&path, serde_json::to_string(&document).unwrap()).unwrap();
        let error = store.read_index("demo").unwrap_err();
        assert!(matches!(error, StorageError::InvalidEntry { .. }));
        assert!(error.detail().contains("does not match"));
    }

    #[test]
    fn failed_index_write_leaves_no_partial_file() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        let path = store.index_file("demo").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::create_dir(&path).unwrap();

        let error = store
            .write_index(
                "demo",
                &RequestIndex::new("demo", vec![index_entry("Ping")]),
            )
            .unwrap_err();
        assert!(error.path().is_some());

        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("demo.json")]);
    }

    #[test]
    fn first_load_writes_an_index_and_reads_every_request() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].spec(), Some(&request));
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.entries[0].id, request.id);
        assert_eq!(index.entries[0].name, "Ping");
        assert!(store.index_file(&collection.id).unwrap().is_file());
    }

    #[test]
    fn unchanged_files_reuse_cached_metadata_without_being_read() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Cached").unwrap();
        store.load().unwrap();

        // Make the file unreadable as a request while keeping its fingerprint
        // equal to the cached one. A load that opens the file would report a
        // parse issue and drop the row.
        let path = store.request_file(&collection.id, request.id).unwrap();
        fs::write(&path, b"not: [valid").unwrap();
        patch_index_fingerprint(&store, &collection.id, &path);

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].name(), "Cached");
        assert_eq!(loaded.collections[0].requests[0].spec(), None);
    }

    #[test]
    fn a_cache_hit_keeps_the_index_and_request_order_unchanged() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let mut zulu = store.create_request(&collection.id, "Zulu").unwrap();
        zulu.url = "https://example.com/items".to_owned();
        zulu.query = vec![crate::model::KeyValue::new("page", "2")];
        store.save_request(&collection.id, &zulu).unwrap();
        store.create_request(&collection.id, "alpha").unwrap();

        // The first load parses every document and writes the index.
        let full = store.load().unwrap();
        let index_path = store.index_file(&collection.id).unwrap();
        let index_before = fs::read(&index_path).unwrap();

        // The second load is all cache hits, including the composed URL.
        let cached = store.load().unwrap();

        assert_eq!(
            fs::read(&index_path).unwrap(),
            index_before,
            "an unchanged workspace rewrites no index bytes"
        );
        let full_rows: Vec<_> = full.collections[0]
            .requests
            .iter()
            .map(|request| {
                (
                    request.id(),
                    request.name().to_owned(),
                    request.search_url().into_owned(),
                )
            })
            .collect();
        let cached_rows: Vec<_> = cached.collections[0]
            .requests
            .iter()
            .map(|request| {
                (
                    request.id(),
                    request.name().to_owned(),
                    request.search_url().into_owned(),
                )
            })
            .collect();
        assert_eq!(cached_rows, full_rows, "cache hits keep the sidebar order");
        assert_eq!(
            cached_rows
                .iter()
                .map(|(_, name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "Zulu"],
            "names still sort case-insensitively"
        );
        assert!(
            cached.collections[0]
                .requests
                .iter()
                .all(|request| request.spec().is_none()),
            "every request came from the index"
        );
    }

    #[test]
    fn cached_metadata_carries_every_query_parameter_for_search() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let mut request = store.create_request(&collection.id, "Items").unwrap();
        request.url = "https://example.com/items".to_owned();
        request.query = vec![
            crate::model::KeyValue::new("page", "2"),
            crate::model::KeyValue::new("sort", "name"),
        ];
        store.save_request(&collection.id, &request).unwrap();

        let loaded = store.load().unwrap();
        let entry = &loaded.collections[0].requests[0];
        assert_eq!(
            entry.search_url(),
            "https://example.com/items?page=2&sort=name"
        );

        // The cached summary is what a later load shows without opening the
        // document, so it has to carry the same composed URL.
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(
            index.entries[0].url,
            "https://example.com/items?page=2&sort=name"
        );

        let reloaded = store.load().unwrap();
        let entry = &reloaded.collections[0].requests[0];
        assert_eq!(entry.spec(), None, "the document should stay unread");
        assert_eq!(
            entry.search_url(),
            "https://example.com/items?page=2&sort=name"
        );
    }

    #[test]
    fn changed_new_and_deleted_files_reconcile() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let changed = store.create_request(&collection.id, "Before").unwrap();
        let deleted = store.create_request(&collection.id, "Deleted").unwrap();
        store.load().unwrap();

        let mut renamed = changed.clone();
        renamed.name = "After a longer name".into();
        renamed.url = "https://example.com/changed/content".into();
        store.save_request(&collection.id, &renamed).unwrap();
        store.delete_request(&collection.id, deleted.id).unwrap();
        let added = store.create_request(&collection.id, "Added").unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        let requests = &loaded.collections[0].requests;
        assert_eq!(requests.len(), 2);
        let names: Vec<_> = requests.iter().map(|request| request.name()).collect();
        assert_eq!(names, ["Added", "After a longer name"]);
        assert_eq!(
            requests
                .iter()
                .find(|request| request.id() == added.id)
                .and_then(|request| request.spec()),
            Some(&added)
        );
        assert_eq!(
            requests
                .iter()
                .find(|request| request.id() == changed.id)
                .and_then(|request| request.spec()),
            Some(&renamed)
        );
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 2);
        assert!(index.entries.iter().all(|entry| entry.id != deleted.id));
    }

    #[test]
    fn a_corrupt_request_is_reported_while_others_load() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let good = store.create_request(&collection.id, "Good").unwrap();
        let bad = store.create_request(&collection.id, "Bad").unwrap();
        let bad_path = store.request_file(&collection.id, bad.id).unwrap();
        fs::write(&bad_path, b"not: [valid").unwrap();

        let loaded = store.load().unwrap();

        assert_eq!(loaded.collections[0].requests.len(), 1);
        assert_eq!(loaded.collections[0].requests[0].spec(), Some(&good));
        assert!(
            loaded
                .issues
                .iter()
                .any(|issue| issue.path == bad_path && issue.message.contains("invalid JSON"))
        );
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.entries[0].id, good.id);
    }

    #[test]
    fn one_save_updates_one_entry_and_stats_only_the_saved_file() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let first = store.create_request(&collection.id, "First").unwrap();
        let second = store.create_request(&collection.id, "Second").unwrap();
        store.load().unwrap();

        let mut renamed = first.clone();
        renamed.name = "First renamed".to_owned();
        store.save_request(&collection.id, &renamed).unwrap();

        fingerprint_stats::reset();
        let entry = RequestEntry::Loaded(Box::new(renamed));
        assert!(store.upsert_index_entry(&collection.id, &entry));
        assert_eq!(
            fingerprint_stats::reads(),
            0,
            "recording the entry reads no file"
        );
        store.flush_indexes();

        assert_eq!(
            fingerprint_stats::reads(),
            1,
            "one save stats only the saved request"
        );
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 2);
        let path = store.request_file(&collection.id, first.id).unwrap();
        let fingerprint = FileFingerprint::from_path(&path).unwrap();
        let saved = index
            .entries
            .iter()
            .find(|entry| entry.id == first.id)
            .expect("saved entry");
        assert_eq!(saved.name, "First renamed");
        assert_eq!(saved.file_name, fingerprint.file_name);
        assert_eq!(saved.modified_s, fingerprint.modified_s);
        assert_eq!(saved.modified_ns, fingerprint.modified_ns);
        assert_eq!(saved.size, fingerprint.size);
        assert!(index.entries.iter().any(|entry| entry.id == second.id));
    }

    #[test]
    fn targeted_updates_upsert_remove_and_fall_back_without_an_index() {
        let (root, cache, store) = cached_store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let first = store.create_request(&collection.id, "First").unwrap();
        store.load().unwrap();

        // Created after the index loaded, so only the targeted upsert puts it
        // in the cache.
        let second = store.create_request(&collection.id, "Second").unwrap();
        let second_path = store.request_file(&collection.id, second.id).unwrap();
        assert!(store.upsert_index_entry(&collection.id, &unloaded_entry(&second, &second_path)));
        store.flush_indexes();
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 2);
        assert!(
            index.entries.windows(2).all(|pair| pair[0].id < pair[1].id),
            "an upsert keeps the entries sorted"
        );

        // An identifier the index does not hold is a no-op that still reports
        // the index was present.
        assert!(store.remove_index_entry(&collection.id, RequestId::new()));
        store.flush_indexes();
        assert_eq!(store.read_index(&collection.id).unwrap().entries.len(), 2);

        assert!(store.remove_index_entry(&collection.id, first.id));
        store.flush_indexes();
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(
            index
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![second.id]
        );

        // A store that never loaded the index cannot update it; the caller
        // rebuilds the collection once.
        let reopened = WorkspaceStore::at_cached(root.path(), cache.path());
        assert!(!reopened.remove_index_entry(&collection.id, second.id));
        assert!(
            !reopened.upsert_index_entry(&collection.id, &unloaded_entry(&second, &second_path))
        );
    }

    #[test]
    fn a_pending_entry_fingerprint_is_read_when_the_index_is_written() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "First").unwrap();
        store.load().unwrap();

        // The app records the entry when it queues the index behind the request
        // write, so the file may still hold the previous bytes at this point.
        let mut renamed = request.clone();
        renamed.name = "Renamed after the index job was queued".to_owned();
        let entry = RequestEntry::Loaded(Box::new(renamed.clone()));
        assert!(store.upsert_index_entry(&collection.id, &entry));
        store.save_request(&collection.id, &renamed).unwrap();
        store.flush_indexes();

        let path = store.request_file(&collection.id, request.id).unwrap();
        let fingerprint = FileFingerprint::from_path(&path).unwrap();
        let index = store.read_index(&collection.id).unwrap();
        let saved = index
            .entries
            .iter()
            .find(|entry| entry.id == request.id)
            .expect("saved entry");
        assert_eq!(saved.name, renamed.name);
        assert_eq!(saved.file_name, fingerprint.file_name);
        assert_eq!(saved.size, fingerprint.size);
        assert_eq!(saved.modified_s, fingerprint.modified_s);
        assert_eq!(saved.modified_ns, fingerprint.modified_ns);
    }

    #[test]
    fn a_missing_index_rebuilds_one_collection_silently() {
        let (root, cache, store) = cached_store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        store.create_request(&collection.id, "First").unwrap();
        store.create_request(&collection.id, "Second").unwrap();
        let loaded = store.load().unwrap();
        let entries = loaded.collections[0].requests.clone();
        let documents: Vec<_> = tree_files(root.path())
            .into_iter()
            .map(|path| {
                let bytes = fs::read(&path).expect("read document");
                (path, bytes)
            })
            .collect();

        // A fresh store has no in-memory index, which is the fallback path.
        let reopened = WorkspaceStore::at_cached(root.path(), cache.path());
        let mut rebuilds = 0;
        for request in &entries {
            if !reopened.upsert_index_entry(&collection.id, request) {
                rebuilds += 1;
                reopened.rebuild_collection_index(&collection.id, &entries);
            }
        }
        assert_eq!(rebuilds, 1, "the collection rebuilds once, not per entry");
        reopened.flush_indexes();

        let index = reopened.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 2);
        let after: Vec<_> = tree_files(root.path())
            .into_iter()
            .map(|path| {
                let bytes = fs::read(&path).expect("read document");
                (path, bytes)
            })
            .collect();
        assert_eq!(after, documents, "no workspace document was modified");
    }

    #[test]
    fn a_deferred_load_marks_indexes_dirty_without_writing() {
        let root = tempfile::tempdir().expect("workspace dir");
        let cache = tempfile::tempdir().expect("cache dir");
        let plain = WorkspaceStore::at(root.path());
        plain.load().unwrap();
        let collection = plain.create_collection("Demo", 0).unwrap();
        plain.create_request(&collection.id, "Ping").unwrap();

        let store = WorkspaceStore::at_cached(root.path(), cache.path());
        store.defer_index_writes();
        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.collections[0].requests.len(), 1);
        let path = store.index_file(&collection.id).unwrap();
        assert!(!path.exists(), "the deferred load wrote no cache file");
        assert_eq!(store.dirty_index_slugs(), vec![collection.id.clone()]);

        store.flush_indexes();

        assert!(path.is_file(), "the queued snapshot is written on demand");
        assert!(store.dirty_index_slugs().is_empty());
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.collection_id, collection.id);
    }

    #[test]
    fn a_failed_index_write_stays_dirty_for_retry() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        store.load().unwrap();
        let path = store.index_file(&collection.id).unwrap();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();

        let mut renamed = request.clone();
        renamed.name = "Renamed".to_owned();
        store.save_request(&collection.id, &renamed).unwrap();
        let entry = RequestEntry::Loaded(Box::new(renamed));
        assert!(store.upsert_index_entry(&collection.id, &entry));
        store.flush_indexes();

        assert_eq!(
            store.dirty_index_slugs(),
            vec![collection.id.clone()],
            "a failed cache write keeps the collection queued"
        );

        fs::remove_dir(&path).unwrap();
        store.flush_indexes();

        assert!(store.dirty_index_slugs().is_empty(), "the retry clears it");
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries[0].name, "Renamed");
    }

    #[test]
    fn a_corrupt_index_is_rebuilt_by_the_next_load_without_a_storage_error() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let request = store.create_request(&collection.id, "Ping").unwrap();
        store.load().unwrap();
        let path = store.index_file(&collection.id).unwrap();
        fs::write(&path, b"{not an index").unwrap();

        let loaded = store.load().unwrap();

        assert!(loaded.issues.is_empty(), "{:?}", loaded.issues);
        assert_eq!(loaded.collections[0].requests[0].spec(), Some(&request));
        let index = store.read_index(&collection.id).unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.entries[0].id, request.id);
    }

    #[test]
    fn a_renamed_collection_replaces_its_cached_index_on_flush() {
        let (root, cache, store) = cached_store();
        let _ = (root, cache);
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        store.create_request(&collection.id, "Ping").unwrap();
        store.load().unwrap();
        let old_path = store.index_file(&collection.id).unwrap();
        let new_slug = "renamed-demo";

        store.rename_index(&collection.id, new_slug);
        store.flush_indexes();

        assert!(!old_path.exists(), "the superseded cache file is removed");
        let index = store.read_index(new_slug).unwrap();
        assert_eq!(index.collection_id, new_slug);
        assert_eq!(index.entries.len(), 1);
        assert!(
            store
                .index_file(new_slug)
                .is_some_and(|path| path.is_file())
        );
    }

    #[test]
    fn at_is_cache_free() {
        let (_dir, store) = store();
        assert!(store.cache_root().is_none());
        assert!(store.index_file("demo").is_none());

        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        store.create_request(&collection.id, "Ping").unwrap();
        for path in tree_files(store.root()) {
            assert!(!path.to_string_lossy().contains("index"));
        }
    }

    #[test]
    fn no_index_is_written_inside_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::with_cache_dir(root.path(), Some(cache.path().to_path_buf()));
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        store.create_request(&collection.id, "Ping").unwrap();
        store.load().unwrap();

        // The dotfiles bootstrap writes belong to the workspace by design;
        // every other file is a document.
        let files: Vec<_> = tree_files(store.root())
            .into_iter()
            .filter(|path| {
                !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            })
            .collect();
        assert_eq!(files.len(), 3);
        assert!(files.iter().all(|path| !path.starts_with(cache.path())));
        assert!(store.index_file(&collection.id).unwrap().is_file());
        assert!(
            !store
                .index_file(&collection.id)
                .unwrap()
                .starts_with(store.root())
        );
    }

    #[test]
    fn full_re_save_skips_unloaded_requests() {
        let (_dir, store) = store();
        store.load().unwrap();
        let collection = store.create_collection("Demo", 0).unwrap();
        let loaded_request = store.create_request(&collection.id, "Loaded").unwrap();
        let unloaded_request = store.create_request(&collection.id, "Unloaded").unwrap();
        let loaded_path = store
            .request_file(&collection.id, loaded_request.id)
            .unwrap();
        let unloaded_path = store
            .request_file(&collection.id, unloaded_request.id)
            .unwrap();
        let unloaded_before = fs::read(&unloaded_path).unwrap();

        let mut rewritten = loaded_request.clone();
        rewritten.name = "Rewritten".into();
        let requests = vec![
            RequestEntry::Loaded(Box::new(rewritten)),
            unloaded_entry(&unloaded_request, &unloaded_path),
        ];
        let mut loaded = LoadedCollection {
            collection: collection.clone(),
            requests,
        };
        store
            .save_all(&Workspace::new("ws"), std::slice::from_ref(&loaded), &[])
            .unwrap();

        assert_eq!(fs::read(&unloaded_path).unwrap(), unloaded_before);
        assert_eq!(
            read_request(&store, &collection.id, loaded_request.id).name,
            "Rewritten"
        );

        loaded.requests[0].spec_mut().unwrap().name = "Again".into();
        assert!(
            store
                .save_collections(std::slice::from_ref(&loaded))
                .is_success()
        );
        assert_eq!(fs::read(&unloaded_path).unwrap(), unloaded_before);
        assert_eq!(
            read_request(&store, &collection.id, loaded_request.id).name,
            "Again"
        );
        assert!(loaded_path.is_file());
    }
}
