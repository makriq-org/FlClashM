//! Storage v1 persistence layer compatible with Go `backend-v1.json`,
//! `application-v1.json`, `profiles.json`, and content-addressed profile sources.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use flclashm_api::{CatalogProfile, CatalogSnapshot, Receipt, STORAGE_VERSION};
use flclashm_compiler::{PlanData, RuntimePlan};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Maximum serialized size of `profiles.json` (32 MiB, matching Go `profiles.MaxDocumentBytes`).
pub const MAX_CATALOG_BYTES: usize = 32 << 20;

/// Maximum serialized size of `application-v1.json` (2 MiB, matching Go `maxLedgerBytes`).
pub const MAX_JOURNAL_BYTES: usize = 2 << 20;

/// Maximum serialized size of `backend-v1.json` (128 MiB, matching Go `maxStateBytes`).
pub const MAX_RUNTIME_BYTES: usize = 128 << 20;

/// Maximum size of a single raw profile source (16 MiB, matching Go `profiles.MaxProfileBytes`).
pub const MAX_PROFILE_BYTES: usize = 16 << 20;

fn is_false(value: &bool) -> bool {
    !*value
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Computes lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Validates that a hash is a 64-character lowercase hex SHA-256 digest.
pub fn is_valid_sha256_hex(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Storage compatibility errors for `STORAGE_VERSION = 1` documents.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("unsupported storage version: {0} (expected {STORAGE_VERSION})")]
    UnsupportedVersion(u32),

    #[error("revision conflict: expected {expected}, actual {actual}")]
    Conflict { expected: u64, actual: u64 },

    #[error("resource not found: {0}")]
    NotFound(String),

    #[error("invalid storage document: {0}")]
    InvalidDocument(String),

    #[error("storage backend failure: {0}")]
    Backend(String),
}

/// On-disk profile catalog compatible with Go `profiles.Document` (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogDocument {
    pub version: u32,
    pub revision: u64,
    #[serde(default)]
    pub migrated: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub settings: Map<String, Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub profiles: Vec<CatalogProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoring: Option<Value>,
}

impl Default for CatalogDocument {
    fn default() -> Self {
        Self {
            version: STORAGE_VERSION,
            revision: 0,
            migrated: false,
            settings: Map::new(),
            profiles: Vec::new(),
            authoring: None,
        }
    }
}

impl CatalogDocument {
    /// Validates `STORAGE_VERSION` and structural invariants before trusting a loaded catalog.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.version != STORAGE_VERSION {
            return Err(StorageError::UnsupportedVersion(self.version));
        }
        let mut seen = BTreeSet::new();
        for profile in &self.profiles {
            let id = validate_profile_id_from_metadata(&profile.metadata)?;
            if !seen.insert(id) {
                return Err(StorageError::InvalidDocument(
                    "duplicate stored profile".to_owned(),
                ));
            }
            if profile.revision > self.revision {
                return Err(StorageError::InvalidDocument(
                    "inconsistent profile revision".to_owned(),
                ));
            }
            if let Some(digest) = &profile.digest
                && !is_valid_sha256_hex(digest)
            {
                return Err(StorageError::InvalidDocument(
                    "invalid profile source digest".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Projects the persisted document into the API v1 [`CatalogSnapshot`].
    pub fn to_snapshot(&self) -> CatalogSnapshot {
        let profiles = self
            .profiles
            .iter()
            .cloned()
            .map(|mut profile| {
                project_legacy_profile_type(&mut profile);
                profile
            })
            .collect();
        CatalogSnapshot {
            version: Some(self.version),
            revision: self.revision,
            migrated: self.migrated,
            settings: self.settings.clone(),
            profiles,
            authoring: self.authoring.clone(),
        }
    }
}

/// Validates a profile identifier against path traversal and control characters.
pub fn validate_profile_id(id: &str) -> Result<(), StorageError> {
    if id.is_empty()
        || id.len() > 250
        || id == "."
        || id == ".."
        || id
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '\0' | '\r' | '\n'))
    {
        return Err(StorageError::InvalidDocument(
            "invalid profile id".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_profile_id_from_metadata(
    metadata: &Map<String, Value>,
) -> Result<String, StorageError> {
    let Some(id) = metadata.get("id").and_then(Value::as_str) else {
        return Err(StorageError::InvalidDocument(
            "invalid profile id".to_owned(),
        ));
    };
    validate_profile_id(id)?;
    Ok(id.to_owned())
}

pub(crate) fn project_legacy_profile_type(profile: &mut CatalogProfile) {
    if let Some(val) = profile.metadata.get("type")
        && !val.is_null()
    {
        return;
    }
    if let Some(url) = profile.metadata.get("url").and_then(Value::as_str)
        && !url.is_empty()
    {
        profile
            .metadata
            .insert("type".to_owned(), Value::String("url".to_owned()));
    }
}

/// On-disk application receipt journal compatible with Go `service.appDocument` (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApplicationJournal {
    #[serde(default, skip_serializing_if = "is_false")]
    pub notices_migrated: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub subscription_notices: BTreeMap<String, i64>,
    pub version: u32,
    #[serde(default)]
    pub bootstrap_complete: bool,
    #[serde(default)]
    pub legacy_resume: bool,
    #[serde(default)]
    pub legacy_time_zone: String,
    #[serde(default)]
    pub legacy_utc_offset: i32,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub receipts: Vec<Receipt>,
}

impl Default for ApplicationJournal {
    fn default() -> Self {
        Self {
            notices_migrated: false,
            subscription_notices: BTreeMap::new(),
            version: STORAGE_VERSION,
            bootstrap_complete: false,
            legacy_resume: false,
            legacy_time_zone: String::new(),
            legacy_utc_offset: 0,
            receipts: Vec::new(),
        }
    }
}

impl ApplicationJournal {
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.version != STORAGE_VERSION {
            return Err(StorageError::UnsupportedVersion(self.version));
        }
        Ok(())
    }
}

/// Desired runtime state persisted in `backend-v1.json` (Go `backend.Desired`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesiredState {
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

/// Persisted wake flag for a built-in external transport node (Go `backend.NodePersisted`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodePersisted {
    #[serde(default)]
    pub awake: bool,
}

/// Last committed runtime plan and input persisted in `backend-v1.json` (Go `backend.Applied`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedState {
    pub plan: PlanData,
    pub input: Value,
    #[serde(default)]
    pub running: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub nodes: BTreeMap<String, NodePersisted>,
}

/// In-flight journal entry persisted in `backend-v1.json` (Go `backend.Pending`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingState {
    pub fingerprint: String,
    pub operation_id: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub generation: u64,
}

/// On-disk runtime state compatible with Go `backend.Document` (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeDocument {
    pub version: u32,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub desired: DesiredState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<AppliedState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingState>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub receipts: Vec<Receipt>,
}

impl Default for RuntimeDocument {
    fn default() -> Self {
        Self {
            version: STORAGE_VERSION,
            generation: 0,
            sequence: 0,
            desired: DesiredState::default(),
            applied: None,
            pending: None,
            receipts: Vec::new(),
        }
    }
}

impl RuntimeDocument {
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.version != STORAGE_VERSION {
            return Err(StorageError::UnsupportedVersion(self.version));
        }
        if let Some(applied) = &self.applied {
            RuntimePlan::restore(applied.plan.clone())
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            if applied.plan.generation > self.generation {
                return Err(StorageError::InvalidDocument(
                    "applied generation exceeds high-water mark".to_owned(),
                ));
            }
            if !applied.input.is_object() {
                return Err(StorageError::InvalidDocument(
                    "applied input must be a JSON object".to_owned(),
                ));
            }
        }
        if let Some(input) = &self.desired.input
            && !input.is_object()
        {
            return Err(StorageError::InvalidDocument(
                "desired input must be a JSON object".to_owned(),
            ));
        }
        if let Some(pending) = &self.pending
            && (pending.operation_id.is_empty() || pending.generation > self.generation)
        {
            return Err(StorageError::InvalidDocument(
                "invalid pending operation".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Persistence contract supporting `StorageVersion = 1` documents and content-addressed sources.
pub trait BackendStore: Send + Sync {
    fn load_catalog(&self) -> Result<CatalogDocument, StorageError>;
    fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError>;

    /// Atomically verifies the currently stored catalog revision equals `expected_revision`
    /// before replacing it with `doc`, returning [`StorageError::Conflict`] on mismatch.
    fn save_catalog_cas(
        &self,
        doc: &CatalogDocument,
        expected_revision: u64,
    ) -> Result<(), StorageError>;

    /// Atomically checks `expected_revision`, writes `new_sources`, replaces the catalog with
    /// `doc`, and optionally prunes unreferenced source files under a single shared lock.
    fn commit_catalog(
        &self,
        doc: &CatalogDocument,
        expected_revision: u64,
        new_sources: &[(String, String)],
        prune_unreferenced: bool,
    ) -> Result<(), StorageError>;

    fn load_journal(&self) -> Result<ApplicationJournal, StorageError>;
    fn save_journal(&self, doc: &ApplicationJournal) -> Result<(), StorageError>;

    fn load_runtime(&self) -> Result<RuntimeDocument, StorageError>;
    fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError>;

    /// Reads a content-addressed profile source by its 64-char SHA-256 hex digest.
    fn read_source(&self, hash: &str) -> Result<String, StorageError> {
        Err(StorageError::NotFound(format!("source {hash}")))
    }

    /// Writes a content-addressed profile source keyed by its SHA-256 hex digest.
    fn write_source(&self, _hash: &str, _source: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// Removes unreferenced content-addressed profile sources.
    fn prune_sources(&self, _keep_hashes: &BTreeSet<String>) -> Result<(), StorageError> {
        Ok(())
    }

    /// Returns the backing directory path when backed by the local filesystem.
    fn storage_dir(&self) -> Option<&Path> {
        None
    }
}

/// Thread-safe in-memory [`BackendStore`] suitable for tests and embedded wiring.
#[derive(Debug, Default)]
pub struct InMemoryStore {
    state: Mutex<InMemoryStoreState>,
}

#[derive(Debug, Default)]
struct InMemoryStoreState {
    catalog: CatalogDocument,
    journal: ApplicationJournal,
    runtime: RuntimeDocument,
    sources: BTreeMap<String, String>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BackendStore for InMemoryStore {
    fn load_catalog(&self) -> Result<CatalogDocument, StorageError> {
        let doc = lock_unpoisoned(&self.state).catalog.clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError> {
        doc.validate()?;
        lock_unpoisoned(&self.state).catalog = doc.clone();
        Ok(())
    }

    fn save_catalog_cas(
        &self,
        doc: &CatalogDocument,
        expected_revision: u64,
    ) -> Result<(), StorageError> {
        doc.validate()?;
        let mut guard = lock_unpoisoned(&self.state);
        if guard.catalog.revision != expected_revision {
            return Err(StorageError::Conflict {
                expected: expected_revision,
                actual: guard.catalog.revision,
            });
        }
        guard.catalog = doc.clone();
        Ok(())
    }

    fn commit_catalog(
        &self,
        doc: &CatalogDocument,
        expected_revision: u64,
        new_sources: &[(String, String)],
        prune_unreferenced: bool,
    ) -> Result<(), StorageError> {
        doc.validate()?;
        for (hash, source) in new_sources {
            if !is_valid_sha256_hex(hash) {
                return Err(StorageError::InvalidDocument(
                    "invalid source digest".to_owned(),
                ));
            }
            if source.len() > MAX_PROFILE_BYTES {
                return Err(StorageError::InvalidDocument(
                    "profile exceeds size limit".to_owned(),
                ));
            }
        }
        let mut guard = lock_unpoisoned(&self.state);
        if guard.catalog.revision != expected_revision {
            return Err(StorageError::Conflict {
                expected: expected_revision,
                actual: guard.catalog.revision,
            });
        }
        for (hash, source) in new_sources {
            guard.sources.insert(hash.clone(), source.clone());
        }
        guard.catalog = doc.clone();
        if prune_unreferenced {
            let keep: BTreeSet<String> = doc
                .profiles
                .iter()
                .filter_map(|p| p.digest.clone())
                .collect();
            guard.sources.retain(|hash, _| keep.contains(hash));
        }
        Ok(())
    }

    fn load_journal(&self) -> Result<ApplicationJournal, StorageError> {
        let doc = lock_unpoisoned(&self.state).journal.clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_journal(&self, doc: &ApplicationJournal) -> Result<(), StorageError> {
        doc.validate()?;
        lock_unpoisoned(&self.state).journal = doc.clone();
        Ok(())
    }

    fn load_runtime(&self) -> Result<RuntimeDocument, StorageError> {
        let doc = lock_unpoisoned(&self.state).runtime.clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError> {
        doc.validate()?;
        lock_unpoisoned(&self.state).runtime = doc.clone();
        Ok(())
    }

    fn read_source(&self, hash: &str) -> Result<String, StorageError> {
        if !is_valid_sha256_hex(hash) {
            return Err(StorageError::InvalidDocument(
                "invalid source digest".to_owned(),
            ));
        }
        let guard = lock_unpoisoned(&self.state);
        let Some(source) = guard.sources.get(hash) else {
            return Err(StorageError::NotFound(format!("source {hash}")));
        };
        if source.len() > MAX_PROFILE_BYTES || sha256_hex(source.as_bytes()) != hash {
            return Err(StorageError::InvalidDocument(
                "stored profile source integrity check failed".to_owned(),
            ));
        }
        Ok(source.clone())
    }

    fn write_source(&self, hash: &str, source: &str) -> Result<(), StorageError> {
        if !is_valid_sha256_hex(hash) {
            return Err(StorageError::InvalidDocument(
                "invalid source digest".to_owned(),
            ));
        }
        if source.len() > MAX_PROFILE_BYTES {
            return Err(StorageError::InvalidDocument(
                "profile exceeds size limit".to_owned(),
            ));
        }
        lock_unpoisoned(&self.state)
            .sources
            .insert(hash.to_owned(), source.to_owned());
        Ok(())
    }

    fn prune_sources(&self, keep_hashes: &BTreeSet<String>) -> Result<(), StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        let mut combined = keep_hashes.clone();
        for profile in &guard.catalog.profiles {
            if let Some(digest) = &profile.digest {
                combined.insert(digest.clone());
            }
        }
        guard.sources.retain(|hash, _| combined.contains(hash));
        Ok(())
    }
}

/// Atomic filesystem-backed [`BackendStore`] compatible with Go `StorageVersion = 1`.
///
/// Layout inside `directory`:
/// - `profiles.json` (`CatalogDocument`)
/// - `application-v1.json` (`ApplicationJournal`)
/// - `backend-v1.json` (`RuntimeDocument`)
/// - `sources/<sha256>.yaml` (content-addressed raw profile text)
#[derive(Debug)]
pub struct FileStore {
    directory: PathBuf,
    dir_mutex: Arc<Mutex<()>>,
}

struct DirLockGuard<'a> {
    _mem: MutexGuard<'a, ()>,
    lock_file: File,
}

impl Drop for DirLockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.lock_file.unlock();
    }
}

fn process_dir_mutex(dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let map = LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = lock_unpoisoned(map);
    Arc::clone(
        guard
            .entry(canonical)
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

impl FileStore {
    /// Opens or initializes a [`FileStore`] rooted at `directory`.
    pub fn open(directory: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let directory = directory.into();
        ensure_private_dir(&directory)?;
        let dir_mutex = process_dir_mutex(&directory);
        Ok(Self {
            directory,
            dir_mutex,
        })
    }

    /// Returns the root directory of this store.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn lock_directory(&self) -> Result<DirLockGuard<'_>, StorageError> {
        let mem = lock_unpoisoned(&self.dir_mutex);
        ensure_private_dir(&self.directory)?;
        let lock_path = self.directory.join(".store.lock");
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let lock_file = opts
            .open(&lock_path)
            .map_err(|err| StorageError::Backend(format!("open store lock: {err}")))?;
        lock_file
            .lock()
            .map_err(|err| StorageError::Backend(format!("acquire store lock: {err}")))?;
        Ok(DirLockGuard {
            _mem: mem,
            lock_file,
        })
    }

    fn read_catalog_locked(&self) -> Result<CatalogDocument, StorageError> {
        let path = self.catalog_path();
        let Some(raw) = read_bounded_optional(&path, MAX_CATALOG_BYTES)? else {
            return Ok(CatalogDocument::default());
        };
        let doc: CatalogDocument = serde_json::from_slice(&raw).map_err(|err| {
            StorageError::InvalidDocument(format!("profile store schema changed: {err}"))
        })?;
        doc.validate()?;
        Ok(doc)
    }

    fn write_source_locked(&self, hash: &str, source: &str) -> Result<(), StorageError> {
        let path = self.source_path(hash)?;
        if source.len() > MAX_PROFILE_BYTES {
            return Err(StorageError::InvalidDocument(
                "profile exceeds size limit".to_owned(),
            ));
        }
        if let Ok(raw) = read_bounded_required(&path, MAX_PROFILE_BYTES)
            && raw.len() == source.len()
            && sha256_hex(&raw) == hash
            && raw == source.as_bytes()
        {
            return Ok(());
        }
        ensure_private_dir(&self.sources_dir())?;
        atomic_write_private(&path, ".source-", source.as_bytes())
    }

    fn prune_sources_locked(&self, keep_hashes: &BTreeSet<String>) -> Result<(), StorageError> {
        let dir = self.sources_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(StorageError::Backend(err.to_string())),
        };
        for entry in entries {
            let entry = entry.map_err(|err| StorageError::Backend(err.to_string()))?;
            let file_type = entry
                .file_type()
                .map_err(|err| StorageError::Backend(err.to_string()))?;
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some(stem) = name_str.strip_suffix(".yaml") else {
                continue;
            };
            if is_valid_sha256_hex(stem) && !keep_hashes.contains(stem) {
                match fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(StorageError::Backend(err.to_string())),
                }
            }
        }
        Ok(())
    }

    fn catalog_path(&self) -> PathBuf {
        self.directory.join("profiles.json")
    }

    fn journal_path(&self) -> PathBuf {
        self.directory.join("application-v1.json")
    }

    fn runtime_path(&self) -> PathBuf {
        self.directory.join("backend-v1.json")
    }

    fn sources_dir(&self) -> PathBuf {
        self.directory.join("sources")
    }

    fn source_path(&self, hash: &str) -> Result<PathBuf, StorageError> {
        if !is_valid_sha256_hex(hash) {
            return Err(StorageError::InvalidDocument(
                "invalid source digest".to_owned(),
            ));
        }
        Ok(self.sources_dir().join(format!("{hash}.yaml")))
    }
}

impl BackendStore for FileStore {
    fn load_catalog(&self) -> Result<CatalogDocument, StorageError> {
        let _guard = self.lock_directory()?;
        let path = self.catalog_path();
        let Some(raw) = read_bounded_optional(&path, MAX_CATALOG_BYTES)? else {
            return Ok(CatalogDocument::default());
        };
        let doc: CatalogDocument = serde_json::from_slice(&raw).map_err(|err| {
            StorageError::InvalidDocument(format!("invalid profile store: {err}"))
        })?;
        doc.validate()?;
        Ok(doc)
    }

    fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError> {
        doc.validate()?;
        let _guard = self.lock_directory()?;
        let _ = self.read_catalog_locked()?;
        let raw = serde_json::to_vec(doc)
            .map_err(|err| StorageError::Backend(format!("encode profile store: {err}")))?;
        if raw.len() > MAX_CATALOG_BYTES {
            return Err(StorageError::InvalidDocument(
                "profile store exceeds size limit".to_owned(),
            ));
        }
        atomic_write_private(&self.catalog_path(), ".profiles-", &raw)
    }

    fn save_catalog_cas(
        &self,
        doc: &CatalogDocument,
        expected_revision: u64,
    ) -> Result<(), StorageError> {
        doc.validate()?;
        let _guard = self.lock_directory()?;
        let current = self.read_catalog_locked()?;
        if current.revision != expected_revision {
            return Err(StorageError::Conflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }
        let raw = serde_json::to_vec(doc)
            .map_err(|err| StorageError::Backend(format!("encode profile store: {err}")))?;
        if raw.len() > MAX_CATALOG_BYTES {
            return Err(StorageError::InvalidDocument(
                "profile store exceeds size limit".to_owned(),
            ));
        }
        atomic_write_private(&self.catalog_path(), ".profiles-", &raw)
    }

    fn commit_catalog(
        &self,
        doc: &CatalogDocument,
        expected_revision: u64,
        new_sources: &[(String, String)],
        prune_unreferenced: bool,
    ) -> Result<(), StorageError> {
        doc.validate()?;
        let _guard = self.lock_directory()?;
        let current = self.read_catalog_locked()?;
        if current.revision != expected_revision {
            return Err(StorageError::Conflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }
        let raw = serde_json::to_vec(doc)
            .map_err(|err| StorageError::Backend(format!("encode profile store: {err}")))?;
        if raw.len() > MAX_CATALOG_BYTES {
            return Err(StorageError::InvalidDocument(
                "profile store exceeds size limit".to_owned(),
            ));
        }
        for (hash, source) in new_sources {
            self.write_source_locked(hash, source)?;
        }
        atomic_write_private(&self.catalog_path(), ".profiles-", &raw)?;
        if prune_unreferenced {
            let keep: BTreeSet<String> = doc
                .profiles
                .iter()
                .filter_map(|p| p.digest.clone())
                .collect();
            let _ = self.prune_sources_locked(&keep);
        }
        Ok(())
    }

    fn load_journal(&self) -> Result<ApplicationJournal, StorageError> {
        let _guard = self.lock_directory()?;
        let path = self.journal_path();
        let Some(raw) = read_bounded_optional(&path, MAX_JOURNAL_BYTES)? else {
            return Ok(ApplicationJournal::default());
        };
        let doc: ApplicationJournal = serde_json::from_slice(&raw).map_err(|err| {
            StorageError::InvalidDocument(format!("invalid application journal: {err}"))
        })?;
        doc.validate()?;
        Ok(doc)
    }

    fn save_journal(&self, doc: &ApplicationJournal) -> Result<(), StorageError> {
        doc.validate()?;
        let _guard = self.lock_directory()?;
        let path = self.journal_path();
        if let Some(existing) = read_bounded_optional(&path, MAX_JOURNAL_BYTES)? {
            let current: ApplicationJournal = serde_json::from_slice(&existing).map_err(|err| {
                StorageError::InvalidDocument(format!("invalid application journal: {err}"))
            })?;
            current.validate()?;
        }
        let raw = serde_json::to_vec(doc)
            .map_err(|err| StorageError::Backend(format!("encode application journal: {err}")))?;
        if raw.len() > MAX_JOURNAL_BYTES {
            return Err(StorageError::InvalidDocument(
                "application journal exceeds limit".to_owned(),
            ));
        }
        atomic_write_private(&path, ".application-", &raw)
    }

    fn load_runtime(&self) -> Result<RuntimeDocument, StorageError> {
        let _guard = self.lock_directory()?;
        let path = self.runtime_path();
        let Some(raw) = read_bounded_optional(&path, MAX_RUNTIME_BYTES)? else {
            return Ok(RuntimeDocument::default());
        };
        let doc: RuntimeDocument = serde_json::from_slice(&raw).map_err(|err| {
            StorageError::InvalidDocument(format!("invalid backend state: {err}"))
        })?;
        doc.validate()?;
        Ok(doc)
    }

    fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError> {
        doc.validate()?;
        let _guard = self.lock_directory()?;
        let path = self.runtime_path();
        if let Some(existing) = read_bounded_optional(&path, MAX_RUNTIME_BYTES)? {
            let current: RuntimeDocument = serde_json::from_slice(&existing).map_err(|err| {
                StorageError::InvalidDocument(format!("invalid backend state: {err}"))
            })?;
            current.validate()?;
        }
        let raw = serde_json::to_vec(doc)
            .map_err(|err| StorageError::Backend(format!("encode backend state: {err}")))?;
        if raw.len() > MAX_RUNTIME_BYTES {
            return Err(StorageError::InvalidDocument(
                "backend state exceeds size limit".to_owned(),
            ));
        }
        atomic_write_private(&path, ".backend-", &raw)
    }

    fn read_source(&self, hash: &str) -> Result<String, StorageError> {
        let _guard = self.lock_directory()?;
        let path = self.source_path(hash)?;
        let raw = read_bounded_required(&path, MAX_PROFILE_BYTES)?;
        if raw.len() > MAX_PROFILE_BYTES || sha256_hex(&raw) != hash {
            return Err(StorageError::InvalidDocument(
                "stored profile source integrity check failed".to_owned(),
            ));
        }
        String::from_utf8(raw).map_err(|_| {
            StorageError::InvalidDocument("stored profile source is not valid UTF-8".to_owned())
        })
    }

    fn write_source(&self, hash: &str, source: &str) -> Result<(), StorageError> {
        let _guard = self.lock_directory()?;
        self.write_source_locked(hash, source)
    }

    fn prune_sources(&self, keep_hashes: &BTreeSet<String>) -> Result<(), StorageError> {
        let _guard = self.lock_directory()?;
        let mut combined = keep_hashes.clone();
        if let Ok(current) = self.read_catalog_locked() {
            for profile in current.profiles {
                if let Some(digest) = profile.digest {
                    combined.insert(digest);
                }
            }
        }
        self.prune_sources_locked(&combined)
    }

    fn storage_dir(&self) -> Option<&Path> {
        Some(&self.directory)
    }
}

/// Ensures `dir` exists with private permissions (`0700` on Unix).
pub fn ensure_private_dir(dir: &Path) -> Result<(), StorageError> {
    fs::create_dir_all(dir).map_err(|err| StorageError::Backend(err.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Reads a bounded file if it exists, returning `Ok(None)` on `NotFound`.
pub fn read_bounded_optional(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, StorageError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(StorageError::Backend(err.to_string())),
    };
    read_bounded_file(file, limit).map(Some)
}

/// Reads a bounded file, returning `StorageError::NotFound` if missing.
pub fn read_bounded_required(path: &Path, limit: usize) -> Result<Vec<u8>, StorageError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(StorageError::NotFound(path.display().to_string()));
        }
        Err(err) => return Err(StorageError::Backend(err.to_string())),
    };
    read_bounded_file(file, limit)
}

fn read_bounded_file(file: File, limit: usize) -> Result<Vec<u8>, StorageError> {
    let meta = file
        .metadata()
        .map_err(|err| StorageError::Backend(err.to_string()))?;
    if meta.len() > limit as u64 {
        return Err(StorageError::InvalidDocument(
            "document exceeds size limit".to_owned(),
        ));
    }
    let mut buf = Vec::with_capacity(meta.len().min(limit as u64) as usize);
    let max_read = (limit as u64).saturating_add(1);
    file.take(max_read)
        .read_to_end(&mut buf)
        .map_err(|err| StorageError::Backend(err.to_string()))?;
    if buf.len() > limit {
        return Err(StorageError::InvalidDocument(
            "document exceeds size limit".to_owned(),
        ));
    }
    Ok(buf)
}

/// Generates `len` cryptographically random bytes using OS entropy (`getrandom`).
pub fn random_bytes(buf: &mut [u8]) -> Result<(), StorageError> {
    getrandom::fill(buf).map_err(|err| StorageError::Backend(format!("entropy failed: {err}")))
}

/// Generates a random lowercase hex token of `byte_len * 2` characters.
pub fn random_hex(byte_len: usize) -> Result<String, StorageError> {
    let mut bytes = vec![0u8; byte_len];
    random_bytes(&mut bytes)?;
    Ok(hex::encode(bytes))
}

/// Atomically writes `data` to `target` via temp file + chmod 0600 + fsync + rename + dir fsync.
pub fn atomic_write_private(target: &Path, prefix: &str, data: &[u8]) -> Result<(), StorageError> {
    let parent = target.parent().ok_or_else(|| {
        StorageError::InvalidDocument("target path has no parent directory".to_owned())
    })?;
    ensure_private_dir(parent)?;

    let nonce = random_hex(12)?;
    let tmp_path = parent.join(format!("{prefix}{nonce}.tmp"));

    let write_result = (|| -> Result<(), StorageError> {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .map_err(|err| StorageError::Backend(err.to_string()))?;
        file.write_all(data)
            .map_err(|err| StorageError::Backend(err.to_string()))?;
        file.sync_all()
            .map_err(|err| StorageError::Backend(err.to_string()))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(StorageError::Backend(err.to_string()));
    }

    // Best-effort directory sync after rename (matching Go semantics: rename already committed).
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Reads or generates the persistent 32-byte `node-service.key` inside `directory`.
pub fn load_node_service_key(directory: &Path) -> Result<[u8; 32], StorageError> {
    ensure_private_dir(directory)?;
    let path = directory.join("node-service.key");
    if let Some(raw) = read_bounded_optional(&path, 33)?
        && raw.len() == 32
    {
        let mut key = [0u8; 32];
        key.copy_from_slice(&raw);
        if key != [0u8; 32] {
            return Ok(key);
        }
    }
    let mut key = [0u8; 32];
    random_bytes(&mut key)?;
    atomic_write_private(&path, ".node-key-", &key)?;
    Ok(key)
}

/// Applies Go `encoding/json.Marshal` HTML escaping (`<`, `>`, `&`, U+2028, U+2029)
/// to compact serialized JSON bytes so fingerprints match Go-persisted receipts.
pub(crate) fn go_escape_json_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'<' => {
                out.extend_from_slice(br"\u003c");
                i += 1;
            }
            b'>' => {
                out.extend_from_slice(br"\u003e");
                i += 1;
            }
            b'&' => {
                out.extend_from_slice(br"\u0026");
                i += 1;
            }
            0xE2 if i + 2 < raw.len() && raw[i + 1] == 0x80 && raw[i + 2] == 0xA8 => {
                out.extend_from_slice(br"\u2028");
                i += 3;
            }
            0xE2 if i + 2 < raw.len() && raw[i + 1] == 0x80 && raw[i + 2] == 0xA9 => {
                out.extend_from_slice(br"\u2029");
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

/// Computes the Go-compatible SHA-256 fingerprint of serialized JSON bytes.
pub(crate) fn go_json_sha256_hex(raw: &[u8]) -> String {
    sha256_hex(&go_escape_json_bytes(raw))
}

/// Checks whether a stored receipt fingerprint matches either the Go-escaped or
/// raw-JSON SHA-256 digest of `raw`.
pub(crate) fn fingerprint_matches_go_or_raw(existing: Option<&str>, raw: &[u8]) -> bool {
    let Some(stored) = existing else {
        return false;
    };
    stored == go_json_sha256_hex(raw) || stored == sha256_hex(raw)
}
