//! Machine-local private variable values.
//!
//! A workspace document records a private variable's name and marker only; the
//! value lives in one document outside the workspace, at
//! `<data_dir>/Posthaste/secrets/<workspace-id>.json`:
//!
//! ```text
//! {
//!   "schema_version": 1,
//!   "workspace_root": "D:\\projects\\api",
//!   "defaults": { "TOKEN": "..." },
//!   "environments": {
//!     "<environment-id>": { "TOKEN": "..." }
//!   }
//! }
//! ```
//!
//! The file name is the workspace's persisted identity, so two workspaces can
//! never read each other's values, and moving or renaming the workspace
//! directory keeps them. Environment entries are keyed by the environment's
//! identity rather than its slug, so renaming an environment needs no
//! bookkeeping here.
//!
//! `workspace_root` is informational: it lets the UI name the workspace the
//! document belongs to, and nothing is resolved from it. The path is never
//! derived from a value in a workspace document, and a path inside the
//! workspace is rejected so a private value can never land in version control.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::SCHEMA_VERSION;
use crate::paths;
use crate::storage::{
    StorageError, StorageIssue, Versioned, cleanup_temporary_files, is_beneath, read_versioned,
    write_document_atomic,
};

/// Directory below `<data_dir>/Posthaste` that holds one document per
/// workspace.
pub const SECRETS_DIR: &str = "secrets";

const fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

/// The values stored for one workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Secrets {
    /// Values for workspace-level (default) variables, keyed by name.
    pub defaults: BTreeMap<String, String>,
    /// Values for environment variables, keyed by environment id and then by
    /// variable name.
    pub environments: BTreeMap<Uuid, BTreeMap<String, String>>,
}

impl Secrets {
    /// The workspace-level value for `name`, when one is stored locally.
    pub fn default_value(&self, name: &str) -> Option<&str> {
        self.defaults.get(name).map(String::as_str)
    }

    /// The stored environment map for `environment`, when one exists.
    pub fn environment(&self, environment: Uuid) -> Option<&BTreeMap<String, String>> {
        self.environments.get(&environment)
    }
}

/// What [`SecretsStore::load`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedSecrets {
    /// The stored values, empty when the document is missing or unreadable.
    pub secrets: Secrets,
    /// Problems that made values unavailable; the document itself is left in
    /// place so a later build or a user edit can recover it.
    pub issues: Vec<StorageIssue>,
}

/// The serialized form of one workspace's secrets document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SecretsDocument {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    workspace_root: String,
    #[serde(default)]
    defaults: BTreeMap<String, String>,
    #[serde(default)]
    environments: BTreeMap<Uuid, BTreeMap<String, String>>,
}

impl Versioned for SecretsDocument {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

/// One workspace's machine-local private values.
#[derive(Debug, Clone)]
pub struct SecretsStore {
    path: PathBuf,
    workspace_root: PathBuf,
}

impl SecretsStore {
    /// Resolves the document for `workspace_root`, or `None` when the platform
    /// has no per-user data directory or the resulting path would sit inside
    /// the workspace.
    pub fn resolve(workspace_root: &Path, workspace_id: Uuid) -> Option<Self> {
        Self::resolve_in(workspace_root, workspace_id, paths::home())
    }

    /// The injectable form of [`Self::resolve`], taking the already-resolved
    /// product directory under the platform data directory.
    pub(crate) fn resolve_in(
        workspace_root: &Path,
        workspace_id: Uuid,
        data_home: Option<PathBuf>,
    ) -> Option<Self> {
        let data_home = data_home?;
        let path = data_home
            .join(SECRETS_DIR)
            .join(format!("{workspace_id}.json"));
        Self::at(path, workspace_root).ok()
    }

    /// A store at an explicit document path.
    ///
    /// A path inside `workspace_root` is rejected: private values must never be
    /// written into a directory that is committed or shared.
    pub fn at(
        path: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
    ) -> Result<Self, StorageError> {
        let path = path.into();
        let workspace_root = workspace_root.into();
        if is_beneath(&workspace_root, &path) {
            return Err(StorageError::InvalidEntry {
                path,
                reason: "the machine-local secrets document cannot live inside the workspace"
                    .into(),
            });
        }
        Ok(Self {
            path,
            workspace_root,
        })
    }

    /// The document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The workspace the values belong to.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Loads the stored values.
    ///
    /// A missing document is an empty set. A damaged or newer document is
    /// reported as an issue with every value unset; the file is never removed
    /// or rewritten here, so the stored bytes stay recoverable.
    pub fn load(&self) -> Result<LoadedSecrets, StorageError> {
        if let Some(directory) = self.path.parent() {
            cleanup_temporary_files(directory);
        }
        if !self.path.is_file() {
            return Ok(LoadedSecrets::default());
        }
        match read_versioned::<SecretsDocument>(&self.path) {
            Ok(document) => Ok(LoadedSecrets {
                secrets: Secrets {
                    defaults: document.defaults,
                    environments: document.environments,
                },
                issues: Vec::new(),
            }),
            Err(error) => Ok(LoadedSecrets {
                secrets: Secrets::default(),
                issues: StorageIssue::from_error(&error).into_iter().collect(),
            }),
        }
    }

    /// Atomically replaces the document, creating the directory when missing.
    ///
    /// The temporary file carries the shared `.posthaste-tmp` suffix and is
    /// created with the platform's default permissions: owner-only on Unix,
    /// the user profile's ACL on Windows.
    pub fn save(&self, secrets: &Secrets) -> Result<(), StorageError> {
        let document = SecretsDocument {
            schema_version: SCHEMA_VERSION,
            workspace_root: self.workspace_root.to_string_lossy().into_owned(),
            defaults: secrets.defaults.clone(),
            environments: secrets.environments.clone(),
        };
        write_document_atomic(&self.path, &document)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn resolved(workspace: &Path, data_home: &Path, id: Uuid) -> SecretsStore {
        SecretsStore::resolve_in(workspace, id, Some(data_home.to_path_buf()))
            .expect("store resolves")
    }

    #[test]
    fn the_document_lives_outside_the_workspace_and_loads_on_a_fresh_store() {
        let dir = tempfile::tempdir().expect("dir");
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let data_home = dir.path().join("data").join("Posthaste");
        let id = Uuid::now_v7();
        let store = resolved(&workspace, &data_home, id);

        assert!(!is_beneath(&workspace, store.path()));
        assert!(store.path().starts_with(data_home.join(SECRETS_DIR)));
        assert_eq!(store.workspace_root(), workspace);

        let mut secrets = Secrets::default();
        secrets
            .defaults
            .insert("TOKEN".to_owned(), "s3cret".to_owned());
        secrets.environments.insert(
            Uuid::now_v7(),
            BTreeMap::from([("TOKEN".to_owned(), "dev-secret".to_owned())]),
        );
        store.save(&secrets).expect("save");
        assert!(store.path().is_file());

        let loaded = resolved(&workspace, &data_home, id).load().expect("load");
        assert!(loaded.issues.is_empty(), "{:?}", loaded.issues);
        assert_eq!(loaded.secrets, secrets);

        // The document is read as JSON: a Windows path in the raw text is
        // backslash-escaped, so a substring check would only work on POSIX.
        let document: SecretsDocument =
            serde_json::from_str(&fs::read_to_string(store.path()).expect("read"))
                .expect("the secrets document parses");
        assert_eq!(
            document.workspace_root,
            workspace.to_string_lossy().into_owned(),
            "the document records which workspace its values belong to"
        );
        assert_eq!(SECRETS_DIR, "secrets");
    }

    #[test]
    fn two_workspace_ids_cannot_read_each_others_values() {
        let dir = tempfile::tempdir().expect("dir");
        let data_home = dir.path().join("Posthaste");
        let first_workspace = dir.path().join("first");
        let second_workspace = dir.path().join("second");
        fs::create_dir_all(&first_workspace).expect("first");
        fs::create_dir_all(&second_workspace).expect("second");

        let first = resolved(&first_workspace, &data_home, Uuid::now_v7());
        let second = resolved(&second_workspace, &data_home, Uuid::now_v7());
        assert_ne!(first.path(), second.path());

        first
            .save(&Secrets {
                defaults: BTreeMap::from([("TOKEN".to_owned(), "first".to_owned())]),
                environments: BTreeMap::new(),
            })
            .expect("save first");
        second
            .save(&Secrets {
                defaults: BTreeMap::from([("TOKEN".to_owned(), "second".to_owned())]),
                environments: BTreeMap::new(),
            })
            .expect("save second");

        assert_eq!(
            first
                .load()
                .expect("load first")
                .secrets
                .default_value("TOKEN"),
            Some("first")
        );
        assert_eq!(
            second
                .load()
                .expect("load second")
                .secrets
                .default_value("TOKEN"),
            Some("second")
        );
    }

    #[test]
    fn a_damaged_document_reports_values_unset_without_deleting_the_file() {
        let dir = tempfile::tempdir().expect("dir");
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let store = resolved(&workspace, &dir.path().join("Posthaste"), Uuid::now_v7());
        fs::create_dir_all(store.path().parent().expect("parent")).expect("directory");
        fs::write(store.path(), "{ not json").expect("write damaged");

        let loaded = store.load().expect("a damaged document still loads");
        assert_eq!(loaded.secrets, Secrets::default());
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].path, store.path());
        assert_eq!(
            fs::read_to_string(store.path()).expect("read"),
            "{ not json"
        );
    }

    #[test]
    fn a_path_inside_the_workspace_is_rejected() {
        let dir = tempfile::tempdir().expect("dir");
        let workspace = dir.path().join("workspace");
        let error = SecretsStore::at(workspace.join("secrets.json"), &workspace)
            .expect_err("inside the workspace is rejected");
        assert!(matches!(error, StorageError::InvalidEntry { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn the_document_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("dir");
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let store = resolved(&workspace, &dir.path().join("Posthaste"), Uuid::now_v7());
        store.save(&Secrets::default()).expect("save");

        let mode = fs::metadata(store.path())
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "owner read/write only");
    }
}
