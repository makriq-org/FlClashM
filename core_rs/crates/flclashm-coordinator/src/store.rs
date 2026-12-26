//! Durable persistence for [`RuntimeCoordinator`] state documents.
//!
//! Matches Go `backend.Document` / `backend.FileStore` semantics: atomic
//! temp-file + rename writes, `StorageVersion = 1` validation, SHA-256 plan
//! verification via [`RuntimePlan::restore`], and interrupted-receipt recovery
//! on reopen.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use flclashm_api::{Receipt, ReceiptStatus, STORAGE_VERSION};
use flclashm_compiler::{PlanData, RuntimePlan};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Maximum number of retained receipts in persisted runtime documents.
pub const MAX_RETAINED_RECEIPTS: usize = 128;

/// Maximum serialized size of `backend-v1.json` (128 MiB, matching Go `maxStateBytes`).
pub const MAX_RUNTIME_BYTES: usize = 128 << 20;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Errors produced by [`CoordinatorStore`].
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("unsupported storage version: {0} (expected {STORAGE_VERSION})")]
    UnsupportedVersion(u32),

    #[error("invalid coordinator document: {0}")]
    InvalidDocument(String),

    #[error("store I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("store JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Desired runtime state persisted in `backend-v1.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesiredDocument {
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

/// Persisted wake flag for an external transport node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedNodeState {
    #[serde(default)]
    pub awake: bool,
}

/// Last committed plan and input persisted in `backend-v1.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedDocument {
    pub plan: PlanData,
    pub input: Value,
    #[serde(default)]
    pub running: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub nodes: BTreeMap<String, PersistedNodeState>,
}

/// In-flight operation journal entry persisted before side effects begin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingDocument {
    pub fingerprint: String,
    pub operation_id: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub generation: u64,
}

/// Complete durable coordinator state document (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoordinatorDocument {
    pub version: u32,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub desired: DesiredDocument,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<AppliedDocument>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingDocument>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub receipts: Vec<Receipt>,
}

impl Default for CoordinatorDocument {
    fn default() -> Self {
        Self {
            version: STORAGE_VERSION,
            generation: 0,
            sequence: 0,
            desired: DesiredDocument::default(),
            applied: None,
            pending: None,
            receipts: Vec::new(),
        }
    }
}

impl CoordinatorDocument {
    /// Validates document schema version, applied plan digest, and monotonic generation.
    pub fn validate(&self) -> Result<(), StoreError> {
        if self.version != STORAGE_VERSION {
            return Err(StoreError::UnsupportedVersion(self.version));
        }
        if let Some(applied) = &self.applied {
            RuntimePlan::restore(applied.plan.clone())
                .map_err(|err| StoreError::InvalidDocument(err.to_string()))?;
            if applied.plan.generation > self.generation {
                return Err(StoreError::InvalidDocument(
                    "applied generation exceeds document generation".to_owned(),
                ));
            }
            if !applied.input.is_object() {
                return Err(StoreError::InvalidDocument(
                    "applied input must be a JSON object".to_owned(),
                ));
            }
        }
        if let Some(input) = &self.desired.input
            && !input.is_object()
        {
            return Err(StoreError::InvalidDocument(
                "desired input must be a JSON object".to_owned(),
            ));
        }
        if let Some(pending) = &self.pending
            && (pending.operation_id.is_empty() || pending.generation > self.generation)
        {
            return Err(StoreError::InvalidDocument(
                "invalid pending operation".to_owned(),
            ));
        }
        Ok(())
    }

    /// Validates that the serialized JSON representation fits within [`MAX_RUNTIME_BYTES`].
    pub fn check_serialized_size(&self) -> Result<(), StoreError> {
        self.check_serialized_size_within(MAX_RUNTIME_BYTES)
    }

    /// Validates that the serialized JSON representation fits within `max_bytes` without
    /// buffering the full encoded JSON in memory.
    pub fn check_serialized_size_within(&self, max_bytes: usize) -> Result<(), StoreError> {
        struct CountingWriter {
            written: usize,
            limit: usize,
        }
        impl Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.written = self.written.saturating_add(buf.len());
                if self.written > self.limit {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "coordinator document exceeds size limit",
                    ));
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = CountingWriter {
            written: 0,
            limit: max_bytes,
        };
        match serde_json::to_writer_pretty(&mut writer, self) {
            Ok(()) => Ok(()),
            Err(_) if writer.written > max_bytes => Err(StoreError::InvalidDocument(
                "coordinator document exceeds size limit".to_owned(),
            )),
            Err(err) => Err(StoreError::Json(err)),
        }
    }

    /// Upserts `receipt` while keeping the bounded receipt history within [`MAX_RETAINED_RECEIPTS`].
    pub fn upsert_receipt(&mut self, receipt: Receipt) {
        if let Some(existing) = self
            .receipts
            .iter_mut()
            .find(|r| r.operation_id == receipt.operation_id)
        {
            *existing = receipt;
            return;
        }
        self.receipts.push(receipt);
        while self.receipts.len() > MAX_RETAINED_RECEIPTS {
            if let Some(pos) = self
                .receipts
                .iter()
                .position(|r| r.status != ReceiptStatus::Accepted)
            {
                self.receipts.remove(pos);
            } else {
                break;
            }
        }
    }

    /// Marks any non-terminal receipts or orphaned pending journal entry as `interrupted`.
    /// Returns `true` if the document was modified.
    pub fn recover_orphaned_on_open(&mut self) -> bool {
        let mut changed = false;
        if let Some(pending) = &self.pending {
            let exists = self
                .receipts
                .iter()
                .any(|r| r.operation_id == pending.operation_id);
            if !exists {
                self.upsert_receipt(Receipt {
                    permission_required: false,
                    operation_id: pending.operation_id.clone(),
                    fingerprint: Some(pending.fingerprint.clone()),
                    method: Some(pending.method.clone()),
                    status: ReceiptStatus::Interrupted,
                    generation: Some(pending.generation),
                    revision: None,
                    profile_id: None,
                    runtime_operation_id: None,
                    blob: None,
                    error: Some("operation interrupted before commit".to_owned()),
                    error_code: None,
                    error_details: BTreeMap::new(),
                });
                changed = true;
            }
        }
        for receipt in &mut self.receipts {
            if receipt.status == ReceiptStatus::Accepted {
                receipt.status = ReceiptStatus::Interrupted;
                receipt.error = Some("operation interrupted before commit".to_owned());
                changed = true;
            }
        }
        changed
    }
}

/// Persistence boundary for [`RuntimeCoordinator`].
pub trait CoordinatorStore: Send + Sync {
    /// Loads the stored coordinator document, returning default when no state exists yet.
    fn load(&self) -> Result<CoordinatorDocument, StoreError>;

    /// Atomically persists the coordinator document.
    fn save(&self, doc: &CoordinatorDocument) -> Result<(), StoreError>;
}

/// Thread-safe in-memory [`CoordinatorStore`].
#[derive(Debug, Default)]
pub struct InMemoryCoordinatorStore {
    doc: Mutex<CoordinatorDocument>,
}

impl InMemoryCoordinatorStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CoordinatorStore for InMemoryCoordinatorStore {
    fn load(&self) -> Result<CoordinatorDocument, StoreError> {
        let doc = self
            .doc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save(&self, doc: &CoordinatorDocument) -> Result<(), StoreError> {
        doc.validate()?;
        *self
            .doc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = doc.clone();
        Ok(())
    }
}

/// Atomic file-backed [`CoordinatorStore`] (`backend-v1.json`).
#[derive(Debug)]
pub struct FileCoordinatorStore {
    path: PathBuf,
    mu: Mutex<()>,
}

impl FileCoordinatorStore {
    /// Opens or creates a file store inside `dir` (writing `backend-v1.json`).
    pub fn new(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            path: dir.join("backend-v1.json"),
            mu: Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl CoordinatorStore for FileCoordinatorStore {
    fn load(&self) -> Result<CoordinatorDocument, StoreError> {
        let _guard = self
            .mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.path.exists() {
            return Ok(CoordinatorDocument::default());
        }
        let meta = fs::metadata(&self.path)?;
        if meta.len() > MAX_RUNTIME_BYTES as u64 {
            return Err(StoreError::InvalidDocument(
                "coordinator document exceeds size limit".to_owned(),
            ));
        }
        let raw = fs::read(&self.path)?;
        if raw.len() > MAX_RUNTIME_BYTES {
            return Err(StoreError::InvalidDocument(
                "coordinator document exceeds size limit".to_owned(),
            ));
        }
        let doc: CoordinatorDocument = serde_json::from_slice(&raw)?;
        doc.validate()?;
        Ok(doc)
    }

    fn save(&self, doc: &CoordinatorDocument) -> Result<(), StoreError> {
        doc.validate()?;
        let _guard = self
            .mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let encoded = serde_json::to_vec_pretty(doc)?;
        if encoded.len() > MAX_RUNTIME_BYTES {
            return Err(StoreError::InvalidDocument(
                "coordinator document exceeds size limit".to_owned(),
            ));
        }
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let (tmp, mut file) = {
            let mut created = None;
            let mut last_err = None;
            for _ in 0..64 {
                let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = self
                    .path
                    .with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
                match opts.open(&candidate) {
                    Ok(f) => {
                        created = Some((candidate, f));
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        last_err = Some(err);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            match created {
                Some(pair) => pair,
                None => {
                    return Err(last_err
                        .unwrap_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "exhausted temporary file names",
                            )
                        })
                        .into());
                }
            }
        };
        let write_result = (|| -> Result<(), StoreError> {
            file.write_all(&encoded)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }
}
