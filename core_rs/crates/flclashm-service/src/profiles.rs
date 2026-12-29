//! Profile catalog repository with optimistic CAS, legacy migration,
//! backup restore, and atomic authoring transactions.
//!
//! Direct port of Go `core/backend/profiles/{repository,compatibility,authoring}.go`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use flclashm_api::{CatalogProfile, STORAGE_VERSION};
use serde_json::{Map, Value, json};

use crate::authoring::{
    AuthoringObject, AuthoringSnapshot, Collections, collections_from_value, collections_to_value,
    empty_collections, field_str, id_string, merge_collections, normalize_collections,
    prune_profile, validate_collections,
};
use crate::store::{
    BackendStore, CatalogDocument, MAX_CATALOG_BYTES, MAX_PROFILE_BYTES, StorageError,
    lock_unpoisoned, project_legacy_profile_type, sha256_hex, validate_profile_id,
    validate_profile_id_from_metadata,
};

/// Source validator callback invoked before committing new profile text.
pub type SourceValidator = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Profile record paired with its raw source text.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileRecord {
    pub source_missing: bool,
    pub metadata: Map<String, Value>,
    pub source: String,
    pub revision: u64,
    pub digest: String,
}

impl ProfileRecord {
    fn from_catalog(profile: &CatalogProfile, source: String) -> Self {
        let mut cloned = profile.clone();
        project_legacy_profile_type(&mut cloned);
        Self {
            source_missing: cloned.source_missing,
            metadata: cloned.metadata,
            source,
            revision: cloned.revision,
            digest: cloned.digest.unwrap_or_default(),
        }
    }
}

/// Repository owning `CatalogDocument` (`profiles.json`) and content-addressed sources.
pub struct ProfileRepository {
    store: Arc<dyn BackendStore>,
    validator: SourceValidator,
    state: Mutex<RepoState>,
}

struct DownloadWatch {
    id: String,
    revision: u64,
    cancelled: Weak<AtomicBool>,
}

pub(crate) struct DownloadWatchGuard<'a> {
    repo: &'a ProfileRepository,
    cancelled: Weak<AtomicBool>,
}

impl Drop for DownloadWatchGuard<'_> {
    fn drop(&mut self) {
        lock_unpoisoned(&self.repo.state)
            .downloads
            .retain(|watch| !Weak::ptr_eq(&watch.cancelled, &self.cancelled));
    }
}

struct RepoState {
    downloads: Vec<DownloadWatch>,
    doc: CatalogDocument,
    validated: BTreeMap<String, String>,
}

impl ProfileRepository {
    /// Opens a [`ProfileRepository`] hydrated from `store`.
    pub fn open(
        store: Arc<dyn BackendStore>,
        validator: SourceValidator,
    ) -> Result<Self, StorageError> {
        let doc = store.load_catalog()?;
        Ok(Self {
            store,
            validator,
            state: Mutex::new(RepoState {
                downloads: Vec::new(),
                doc,
                validated: BTreeMap::new(),
            }),
        })
    }

    /// Returns the current catalog revision.
    pub fn revision(&self) -> u64 {
        lock_unpoisoned(&self.state).doc.revision
    }

    /// Returns a cloned copy of a top-level setting value if present.
    pub fn setting(&self, key: &str) -> Option<Value> {
        lock_unpoisoned(&self.state).doc.settings.get(key).cloned()
    }

    /// Returns a point-in-time copy of [`CatalogDocument`] with legacy profile types projected.
    pub fn snapshot(&self) -> CatalogDocument {
        let mut doc = lock_unpoisoned(&self.state).doc.clone();
        for profile in &mut doc.profiles {
            project_legacy_profile_type(profile);
        }
        doc
    }

    /// Register under the catalog lock so an edit cannot fall between the
    /// scheduler's revision check and cancellation becoming visible to HTTP.
    pub(crate) fn watch_download(
        &self,
        id: &str,
        expected: u64,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<DownloadWatchGuard<'_>, StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        let actual = guard
            .doc
            .profiles
            .iter()
            .find(|p| p.metadata.get("id").and_then(Value::as_str) == Some(id))
            .map_or(0, |p| p.revision);
        if actual != expected {
            return Err(StorageError::Conflict { expected, actual });
        }
        guard
            .downloads
            .retain(|watch| watch.cancelled.strong_count() > 0);
        let weak = Arc::downgrade(cancelled);
        guard.downloads.push(DownloadWatch {
            id: id.to_owned(),
            revision: expected,
            cancelled: weak.clone(),
        });
        Ok(DownloadWatchGuard {
            repo: self,
            cancelled: weak,
        })
    }

    /// Returns metadata for `id` without reading its source file.
    pub fn metadata(&self, id: &str) -> Result<ProfileRecord, StorageError> {
        let guard = lock_unpoisoned(&self.state);
        for profile in &guard.doc.profiles {
            if profile.metadata.get("id").and_then(Value::as_str) == Some(id) {
                return Ok(ProfileRecord::from_catalog(profile, String::new()));
            }
        }
        Err(StorageError::NotFound(format!("profile {id}")))
    }

    /// Returns metadata and source text for `id`.
    /// Holds the repository lock across the source read so a concurrent `put`
    /// cannot prune the referenced content-addressed source mid-read.
    pub fn get(&self, id: &str) -> Result<ProfileRecord, StorageError> {
        let guard = lock_unpoisoned(&self.state);
        let Some(profile) = guard
            .doc
            .profiles
            .iter()
            .find(|p| p.metadata.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
        else {
            return Err(StorageError::NotFound(format!("profile {id}")));
        };
        let digest = profile.digest.clone().unwrap_or_default();
        let source = if profile.source_missing && digest.is_empty() {
            String::new()
        } else {
            self.store.read_source(&digest)?
        };
        Ok(ProfileRecord::from_catalog(&profile, source))
    }

    /// Migrates legacy settings JSON and sources once into an empty catalog.
    pub fn migrate<F>(
        &self,
        raw_settings: &[u8],
        mut read_legacy_source: F,
    ) -> Result<(), StorageError>
    where
        F: FnMut(&str) -> Result<Option<String>, StorageError>,
    {
        let mut guard = lock_unpoisoned(&self.state);
        if guard.doc.migrated {
            return Ok(());
        }
        if !guard.doc.profiles.is_empty() {
            return Err(StorageError::InvalidDocument(
                "cannot migrate into a nonempty store".to_owned(),
            ));
        }

        let mut settings = serde_json::from_slice::<Value>(raw_settings)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        apply_compatible_settings(&mut settings);

        let legacy_profiles = extract_legacy_profile_metadata(settings.remove("profiles"));
        let mut next = guard.doc.clone();
        if let Some(raw_auth) = settings.remove("authoring") {
            let cols = collections_from_value(Some(&raw_auth))
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            next.authoring = Some(collections_to_value(&cols));
        }
        next.settings = settings;
        next.migrated = true;

        let next_rev = guard.doc.revision + 1;
        let mut seen = BTreeSet::new();
        let mut pending_sources: Vec<(String, String)> = Vec::new();
        for meta in legacy_profiles {
            let Ok(id) = validate_profile_id_from_metadata(&meta) else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            let (source, missing) = match read_legacy_source(&id) {
                Ok(Some(text)) if text.len() <= MAX_PROFILE_BYTES => (text, false),
                Ok(_) | Err(StorageError::NotFound(_)) | Err(StorageError::InvalidDocument(_)) => {
                    (String::new(), true)
                }
                Err(err) => return Err(err),
            };
            let digest = sha256_hex(source.as_bytes());
            pending_sources.push((digest.clone(), source));
            next.profiles.push(CatalogProfile {
                source_missing: missing,
                metadata: meta,
                revision: next_rev,
                digest: Some(digest),
            });
        }

        self.persist_locked_with_sources(&mut guard, next, &pending_sources)
    }

    /// Creates (`expected == 0`) or updates (`expected == profile.revision`) a profile and its source.
    pub fn put(
        &self,
        mut metadata: Map<String, Value>,
        source: &str,
        expected: u64,
    ) -> Result<ProfileRecord, StorageError> {
        let id = validate_profile_id_from_metadata(&metadata)?;
        if source.len() > MAX_PROFILE_BYTES {
            return Err(StorageError::InvalidDocument(
                "profile exceeds size limit".to_owned(),
            ));
        }
        let source_digest = sha256_hex(source.as_bytes());

        let unchanged = {
            let guard = lock_unpoisoned(&self.state);
            let validated = guard.validated.get(&id).map(String::as_str) == Some(&source_digest);
            let prev = guard
                .doc
                .profiles
                .iter()
                .find(|p| p.metadata.get("id").and_then(Value::as_str) == Some(&id));
            validated
                && expected != 0
                && prev.is_some_and(|p| {
                    p.revision == expected
                        && !p.source_missing
                        && p.digest.as_deref() == Some(source_digest.as_str())
                })
        };

        if !unchanged {
            (self.validator)(source).map_err(StorageError::InvalidDocument)?;
        }

        let mut guard = lock_unpoisoned(&self.state);
        let index = guard
            .doc
            .profiles
            .iter()
            .position(|p| p.metadata.get("id").and_then(Value::as_str) == Some(&id));

        match index {
            None if expected != 0 => {
                return Err(StorageError::Conflict {
                    expected,
                    actual: 0,
                });
            }
            Some(idx) if guard.doc.profiles[idx].revision != expected => {
                return Err(StorageError::Conflict {
                    expected,
                    actual: guard.doc.profiles[idx].revision,
                });
            }
            _ => {}
        }

        let mut next = guard.doc.clone();
        let next_rev = guard.doc.revision + 1;

        if let Some(idx) = index {
            metadata = merge_objects(&next.profiles[idx].metadata, &metadata);
        }
        unique_label(&mut metadata, &id, &guard.doc.profiles);

        let record = CatalogProfile {
            source_missing: false,
            metadata,
            revision: next_rev,
            digest: Some(source_digest.clone()),
        };

        if let Some(idx) = index {
            let prev_meta = guard.doc.profiles[idx].metadata.clone();
            let new_meta = record.metadata.clone();
            next.profiles[idx] = record.clone();
            rename_provider(&mut next, &prev_meta, Some(&new_meta));
        } else {
            next.profiles.push(record.clone());
        }

        let pending_sources = [(source_digest.clone(), source.to_owned())];
        self.persist_locked_with_sources(&mut guard, next, &pending_sources)?;
        guard.validated.insert(id, source_digest);
        Ok(ProfileRecord::from_catalog(&record, source.to_owned()))
    }

    /// Updates only a profile's metadata without replacing its stored source.
    pub fn update_metadata(
        &self,
        id: &str,
        patch: Map<String, Value>,
        expected: u64,
    ) -> Result<ProfileRecord, StorageError> {
        if let Some(val) = patch.get("id")
            && val.as_str() != Some(id)
        {
            return Err(StorageError::InvalidDocument(
                "profile id is immutable".to_owned(),
            ));
        }
        let mut guard = lock_unpoisoned(&self.state);
        let Some(idx) = guard
            .doc
            .profiles
            .iter()
            .position(|p| p.metadata.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Err(StorageError::NotFound(format!("profile {id}")));
        };
        if guard.doc.profiles[idx].revision != expected {
            return Err(StorageError::Conflict {
                expected,
                actual: guard.doc.profiles[idx].revision,
            });
        }
        let mut next = guard.doc.clone();
        let prev_meta = guard.doc.profiles[idx].metadata.clone();
        let mut updated_meta = merge_objects(&prev_meta, &patch);
        if patch.contains_key("label") {
            unique_label(&mut updated_meta, id, &guard.doc.profiles);
        }
        next.profiles[idx].metadata = updated_meta.clone();
        next.profiles[idx].revision = guard.doc.revision + 1;
        let out_profile = next.profiles[idx].clone();
        rename_provider(&mut next, &prev_meta, Some(&updated_meta));
        self.persist_locked(&mut guard, next)?;
        Ok(ProfileRecord::from_catalog(&out_profile, String::new()))
    }

    /// Deletes a profile with CAS check, cascading authoring references and updating selection.
    /// Calls `before_last` before persisting when removing the last remaining profile.
    pub fn delete_with_selection<F>(
        &self,
        id: &str,
        expected: u64,
        before_last: Option<F>,
    ) -> Result<bool, StorageError>
    where
        F: FnOnce() -> Result<(), StorageError>,
    {
        let mut guard = lock_unpoisoned(&self.state);
        let Some(idx) = guard
            .doc
            .profiles
            .iter()
            .position(|p| p.metadata.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Err(StorageError::NotFound(format!("profile {id}")));
        };
        if guard.doc.profiles[idx].revision != expected {
            return Err(StorageError::Conflict {
                expected,
                actual: guard.doc.profiles[idx].revision,
            });
        }

        let mut next = guard.doc.clone();
        let removed = next.profiles.remove(idx);

        if let Some(auth_val) = next.authoring.as_ref() {
            let mut cols = collections_from_value(Some(auth_val))
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            prune_profile(&mut cols, id);
            next.authoring = Some(collections_to_value(&cols));
        }
        rename_provider(&mut next, &removed.metadata, None);

        let current = next
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let changed = current == id;
        if changed {
            if let Some(first) = next.profiles.first() {
                if let Some(first_id) = first.metadata.get("id").cloned() {
                    next.settings
                        .insert("currentProfileId".to_owned(), first_id);
                } else {
                    next.settings
                        .insert("currentProfileId".to_owned(), Value::Null);
                }
            } else {
                next.settings
                    .insert("currentProfileId".to_owned(), Value::Null);
            }
        }

        if next.profiles.is_empty()
            && let Some(cb) = before_last
        {
            cb()?;
        }

        self.persist_locked(&mut guard, next)?;
        Ok(changed)
    }

    /// Reorders profiles to match `ids` (must be an exact permutation) with CAS on catalog revision.
    pub fn reorder(&self, ids: &[String], expected: u64) -> Result<(), StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        if expected != guard.doc.revision || ids.len() != guard.doc.profiles.len() {
            return Err(StorageError::Conflict {
                expected,
                actual: guard.doc.revision,
            });
        }
        let mut by_id: BTreeMap<String, CatalogProfile> = BTreeMap::new();
        for profile in &guard.doc.profiles {
            let id = validate_profile_id_from_metadata(&profile.metadata)?;
            by_id.insert(id, profile.clone());
        }
        let mut ordered = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(profile) = by_id.remove(id) else {
                return Err(StorageError::InvalidDocument(
                    "profile ordering must be a permutation".to_owned(),
                ));
            };
            ordered.push(profile);
        }
        let mut next = guard.doc.clone();
        next.profiles = ordered;
        self.persist_locked(&mut guard, next)
    }

    /// Merges a settings patch into the catalog with CAS on `expected` revision.
    pub fn update_settings(
        &self,
        patch: &Map<String, Value>,
        expected: u64,
    ) -> Result<(), StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        if expected != guard.doc.revision {
            return Err(StorageError::Conflict {
                expected,
                actual: guard.doc.revision,
            });
        }
        if patch.contains_key("authoring") {
            return Err(StorageError::InvalidDocument(
                "authoring must be changed through authoring.replace".to_owned(),
            ));
        }
        if patch.contains_key("profiles") {
            return Err(StorageError::InvalidDocument(
                "profiles must be changed through the repository".to_owned(),
            ));
        }
        let mut next = guard.doc.clone();
        next.settings = merge_objects(&next.settings, patch);
        self.persist_locked(&mut guard, next)
    }

    /// Replaces only header-owned settings objects (`appSetting`, `themeProps`, `proxiesStyle`).
    pub fn replace_header_settings(
        &self,
        patch: &Map<String, Value>,
        expected: u64,
    ) -> Result<(), StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        if expected != guard.doc.revision {
            return Err(StorageError::Conflict {
                expected,
                actual: guard.doc.revision,
            });
        }
        let mut next = guard.doc.clone();
        for (name, val) in patch {
            match name.as_str() {
                "appSetting" | "themeProps" | "proxiesStyle" => {
                    next.settings.insert(name.clone(), val.clone());
                }
                _ => {
                    return Err(StorageError::InvalidDocument(
                        "unsupported header settings object".to_owned(),
                    ));
                }
            }
        }
        self.persist_locked(&mut guard, next)
    }

    /// Exports compatible legacy `config.json` combining settings, profile metadata, and authoring.
    pub fn export_legacy(&self) -> Result<Vec<u8>, StorageError> {
        let guard = lock_unpoisoned(&self.state);
        let mut out = guard.doc.settings.clone();
        let metadata: Vec<Value> = guard
            .doc
            .profiles
            .iter()
            .map(|p| Value::Object(p.metadata.clone()))
            .collect();
        out.insert("profiles".to_owned(), Value::Array(metadata));
        if let Some(auth_val) = &guard.doc.authoring {
            let cols = collections_from_value(Some(auth_val))
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            if has_any_authoring(&cols) {
                out.insert("authoring".to_owned(), collections_to_value(&cols));
            }
        }
        serde_json::to_vec(&Value::Object(out))
            .map_err(|err| StorageError::Backend(format!("encode legacy settings: {err}")))
    }

    /// Restores a backup `config.json` and profile sources atomically as one catalog generation.
    pub fn restore<F>(
        &self,
        raw_settings: &[u8],
        mut read_source: F,
        only_profiles: bool,
        replace: bool,
    ) -> Result<(), StorageError>
    where
        F: FnMut(&str) -> Result<Option<String>, StorageError>,
    {
        let parsed: Value = serde_json::from_slice(raw_settings)
            .map_err(|_| StorageError::InvalidDocument("invalid backup settings".to_owned()))?;
        let Some(mut settings) = parsed.as_object().cloned() else {
            return Err(StorageError::InvalidDocument(
                "invalid backup settings".to_owned(),
            ));
        };
        apply_compatible_settings(&mut settings);

        let incoming_authoring = if let Some(auth_val) = settings.remove("authoring") {
            Some(
                collections_from_value(Some(&auth_val))
                    .map_err(|err| StorageError::InvalidDocument(err.to_string()))?,
            )
        } else {
            None
        };

        let names_profiles = settings.contains_key("profiles");
        let mut metadata_list: Vec<Map<String, Value>> = Vec::new();
        if let Some(raw_profiles) = settings.get("profiles")
            && !raw_profiles.is_null()
        {
            let Some(arr) = raw_profiles.as_array() else {
                return Err(StorageError::InvalidDocument(
                    "invalid backup profiles list".to_owned(),
                ));
            };
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return Err(StorageError::InvalidDocument(
                        "invalid backup profile entry".to_owned(),
                    ));
                };
                metadata_list.push(obj.clone());
            }
        }

        let mut guard = lock_unpoisoned(&self.state);
        let mut next = guard.doc.clone();
        if !only_profiles {
            settings.remove("profiles");
            next.settings = settings;
        }
        if replace && names_profiles {
            next.profiles.clear();
        }

        let next_rev = guard.doc.revision + 1;
        let mut seen = BTreeSet::new();
        let mut pending_sources: Vec<(String, String)> = Vec::new();
        for mut meta in metadata_list {
            let id = validate_profile_id_from_metadata(&meta)?;
            if !seen.insert(id.clone()) {
                return Err(StorageError::InvalidDocument(
                    "duplicate backup profile id".to_owned(),
                ));
            }
            let (source, missing) = match read_source(&id)? {
                Some(text) => {
                    if text.len() > MAX_PROFILE_BYTES {
                        return Err(StorageError::InvalidDocument(
                            "backup profile exceeds limit".to_owned(),
                        ));
                    }
                    (text, false)
                }
                None => (String::new(), true),
            };
            let digest = sha256_hex(source.as_bytes());
            pending_sources.push((digest.clone(), source));

            if !replace {
                unique_label(&mut meta, &id, &next.profiles);
            }
            let record = CatalogProfile {
                source_missing: missing,
                metadata: meta,
                revision: next_rev,
                digest: Some(digest),
            };
            if let Some(idx) = next
                .profiles
                .iter()
                .position(|old| old.metadata.get("id").and_then(Value::as_str) == Some(&id))
            {
                next.profiles[idx] = record;
            } else {
                next.profiles.push(record);
            }
        }

        if let Some(incoming) = incoming_authoring {
            let final_cols = if replace {
                normalize_collections(incoming)
            } else {
                let prev = collections_from_value(next.authoring.as_ref())
                    .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
                merge_collections(prev, incoming)
            };
            next.authoring = Some(collections_to_value(&final_cols));
            validate_doc_authoring(&next)?;
        } else if replace
            && names_profiles
            && let Some(auth_val) = next.authoring.as_ref()
        {
            let mut cols = collections_from_value(Some(auth_val))
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            for prev_profile in &guard.doc.profiles {
                if let Some(pid) = prev_profile.metadata.get("id").and_then(Value::as_str)
                    && !seen.contains(pid)
                {
                    prune_profile(&mut cols, pid);
                }
            }
            next.authoring = Some(collections_to_value(&cols));
        }

        let current = next
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let exists = !current.is_empty()
            && next
                .profiles
                .iter()
                .any(|p| p.metadata.get("id").and_then(Value::as_str) == Some(current));
        if !exists {
            if let Some(first) = next.profiles.first() {
                if let Some(first_id) = first.metadata.get("id").cloned() {
                    next.settings
                        .insert("currentProfileId".to_owned(), first_id);
                } else {
                    next.settings
                        .insert("currentProfileId".to_owned(), Value::Null);
                }
            } else {
                next.settings
                    .insert("currentProfileId".to_owned(), Value::Null);
            }
        }

        self.persist_locked_with_sources(&mut guard, next, &pending_sources)
    }

    /// Resets catalog state while keeping `migrated = true` and monotonic revision.
    pub fn reset(&self) -> Result<(), StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        let next = CatalogDocument {
            version: STORAGE_VERSION,
            revision: guard.doc.revision,
            migrated: true,
            settings: Map::new(),
            profiles: Vec::new(),
            authoring: None,
        };
        guard.validated.clear();
        self.persist_locked(&mut guard, next)
    }

    /// Removes unreferenced source files on disk.
    pub fn collect_sources(&self) -> Result<(), StorageError> {
        let guard = lock_unpoisoned(&self.state);
        let keep: BTreeSet<String> = guard
            .doc
            .profiles
            .iter()
            .filter_map(|p| p.digest.clone())
            .collect();
        self.store.prune_sources(&keep)
    }

    /// Returns a consistent authoring snapshot (revision + profile metadata + 10 normalized collections).
    pub fn authoring_snapshot(&self) -> Result<AuthoringSnapshot, StorageError> {
        let guard = lock_unpoisoned(&self.state);
        let profiles = guard
            .doc
            .profiles
            .iter()
            .cloned()
            .map(|mut p| {
                project_legacy_profile_type(&mut p);
                p.metadata
            })
            .collect();
        let collections = collections_from_value(guard.doc.authoring.as_ref())
            .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
        Ok(AuthoringSnapshot {
            profiles,
            revision: guard.doc.revision,
            collections: normalize_collections(collections),
        })
    }

    /// Replaces authoring collections with CAS check.
    pub fn replace_authoring(
        &self,
        collections: Collections,
        expected: u64,
    ) -> Result<(), StorageError> {
        self.replace_authoring_transaction::<fn() -> Result<(), StorageError>>(
            collections,
            &[],
            &[],
            expected,
            None,
        )
    }

    /// Atomically updates authoring collections, profile metadata upserts, and profile deletions.
    pub fn replace_authoring_transaction<F>(
        &self,
        collections: Collections,
        updates: &[Map<String, Value>],
        deleted: &[String],
        expected: u64,
        before_last: Option<F>,
    ) -> Result<(), StorageError>
    where
        F: FnOnce() -> Result<(), StorageError>,
    {
        let mut guard = lock_unpoisoned(&self.state);
        if expected != guard.doc.revision {
            return Err(StorageError::Conflict {
                expected,
                actual: guard.doc.revision,
            });
        }
        let mut next = guard.doc.clone();
        let mut next_cols = normalize_collections(collections);

        let mut removed = BTreeSet::new();
        for id in deleted {
            if !removed.insert(id.clone()) {
                return Err(StorageError::InvalidDocument(
                    "duplicate deleted profile id".to_owned(),
                ));
            }
            let exists = next
                .profiles
                .iter()
                .any(|p| p.metadata.get("id").and_then(Value::as_str) == Some(id.as_str()));
            if !exists {
                return Err(StorageError::NotFound(format!("profile {id}")));
            }
        }

        let mut supplied = BTreeSet::new();
        let mut ordered = Vec::new();
        let next_rev = guard.doc.revision + 1;
        let mut pending_sources: Vec<(String, String)> = Vec::new();
        for patch in updates {
            let id = validate_profile_id_from_metadata(patch)?;
            if !supplied.insert(id.clone()) || removed.contains(&id) {
                return Err(StorageError::InvalidDocument(
                    "duplicate or deleted profile update".to_owned(),
                ));
            }
            if let Some(prev) = next
                .profiles
                .iter()
                .find(|p| p.metadata.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                let mut record = prev.clone();
                record.metadata = merge_objects(&record.metadata, patch);
                if record.metadata != prev.metadata {
                    record.revision = next_rev;
                }
                ordered.push(record);
            } else {
                if field_str(patch, "type") != "custom" {
                    return Err(StorageError::InvalidDocument(
                        "new source profiles require profile import".to_owned(),
                    ));
                }
                let mut meta = patch.clone();
                meta.insert("autoUpdate".to_owned(), Value::Bool(false));
                let digest = sha256_hex(b"{}");
                pending_sources.push((digest.clone(), "{}".to_owned()));
                ordered.push(CatalogProfile {
                    source_missing: false,
                    metadata: meta,
                    revision: next_rev,
                    digest: Some(digest),
                });
            }
        }

        for record in &next.profiles {
            let key = validate_profile_id_from_metadata(&record.metadata)?;
            if supplied.contains(&key) || removed.contains(&key) {
                continue;
            }
            ordered.push(record.clone());
        }

        let previous = next.profiles.clone();
        next.profiles = ordered;
        for record in &previous {
            let key = validate_profile_id_from_metadata(&record.metadata)?;
            if removed.contains(&key) {
                prune_profile(&mut next_cols, &key);
                next.authoring = Some(collections_to_value(&next_cols));
                rename_provider(&mut next, &record.metadata, None);
                next_cols = collections_from_value(next.authoring.as_ref())
                    .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            } else if supplied.contains(&key)
                && let Some(updated) = next
                    .profiles
                    .iter()
                    .find(|p| p.metadata.get("id").and_then(Value::as_str) == Some(key.as_str()))
                    .cloned()
            {
                next.authoring = Some(collections_to_value(&next_cols));
                rename_provider(&mut next, &record.metadata, Some(&updated.metadata));
                next_cols = collections_from_value(next.authoring.as_ref())
                    .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            }
        }
        next.authoring = Some(collections_to_value(&next_cols));
        validate_doc_authoring(&next)?;

        let current = next
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if removed.contains(&current) {
            if let Some(first) = next.profiles.first() {
                if let Some(first_id) = first.metadata.get("id").cloned() {
                    next.settings
                        .insert("currentProfileId".to_owned(), first_id);
                } else {
                    next.settings
                        .insert("currentProfileId".to_owned(), Value::Null);
                }
            } else {
                next.settings
                    .insert("currentProfileId".to_owned(), Value::Null);
            }
        }

        let encoded = serde_json::to_vec(&next)
            .map_err(|err| StorageError::Backend(format!("encode profile store: {err}")))?;
        if encoded.len() > MAX_CATALOG_BYTES {
            return Err(StorageError::InvalidDocument(
                "profile store exceeds size limit".to_owned(),
            ));
        }

        if !guard.doc.profiles.is_empty()
            && next.profiles.is_empty()
            && let Some(cb) = before_last
        {
            cb()?;
        }

        self.persist_locked_with_sources(&mut guard, next, &pending_sources)
    }

    /// Atomically imports authoring profiles, provider records, and collections with CAS.
    pub fn import_authoring(
        &self,
        records: Vec<ProfileRecord>,
        collections: Collections,
        expected: u64,
        selected: Option<&str>,
    ) -> Result<(), StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        if expected != guard.doc.revision {
            return Err(StorageError::Conflict {
                expected,
                actual: guard.doc.revision,
            });
        }
        let mut next = guard.doc.clone();
        let next_rev = guard.doc.revision + 1;
        let mut pending_sources: Vec<(String, String)> = Vec::new();
        for record in records {
            let id = validate_profile_id_from_metadata(&record.metadata)?;
            if record.source.len() > MAX_PROFILE_BYTES {
                return Err(StorageError::InvalidDocument(
                    "imported profile exceeds size limit".to_owned(),
                ));
            }
            let digest = sha256_hex(record.source.as_bytes());
            pending_sources.push((digest.clone(), record.source));
            let cat_profile = CatalogProfile {
                source_missing: false,
                metadata: record.metadata,
                revision: next_rev,
                digest: Some(digest),
            };
            if let Some(idx) = next
                .profiles
                .iter()
                .position(|p| p.metadata.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                next.profiles[idx] = cat_profile;
            } else {
                next.profiles.push(cat_profile);
            }
        }
        let norm = normalize_collections(collections);
        next.authoring = Some(collections_to_value(&norm));
        validate_doc_authoring(&next)?;
        if let Some(sel) = selected
            && !sel.is_empty()
        {
            next.settings
                .insert("currentProfileId".to_owned(), Value::String(sel.to_owned()));
        }
        self.persist_locked_with_sources(&mut guard, next, &pending_sources)
    }

    /// Reads a single resource row (`scripts`, `clashProviders`, `iconSets`) and current revision.
    pub fn resource(
        &self,
        collection: &str,
        id: &str,
    ) -> Result<(AuthoringObject, u64), StorageError> {
        validate_resource_collection(collection)?;
        let guard = lock_unpoisoned(&self.state);
        let cols = collections_from_value(guard.doc.authoring.as_ref())
            .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
        if let Some(rows) = cols.get(collection) {
            for row in rows {
                if id_string(row.get("id")) == id {
                    return Ok((row.clone(), guard.doc.revision));
                }
            }
        }
        Err(StorageError::NotFound(format!("{collection}/{id}")))
    }

    /// Patches a single resource row (`scripts`, `clashProviders`, `iconSets`) with CAS.
    pub fn put_resource(
        &self,
        collection: &str,
        id: &str,
        patch: AuthoringObject,
        expected: u64,
    ) -> Result<(), StorageError> {
        validate_resource_collection(collection)?;
        let mut snapshot = self.authoring_snapshot()?;
        if snapshot.revision != expected {
            return Err(StorageError::Conflict {
                expected,
                actual: snapshot.revision,
            });
        }
        let Some(rows) = snapshot.collections.get_mut(collection) else {
            return Err(StorageError::NotFound(format!("{collection}/{id}")));
        };
        for row in rows.iter_mut() {
            if id_string(row.get("id")) != id {
                continue;
            }
            for (k, v) in patch {
                if v.is_null() {
                    row.remove(&k);
                } else {
                    row.insert(k, v);
                }
            }
            return self.replace_authoring(snapshot.collections, expected);
        }
        Err(StorageError::NotFound(format!("{collection}/{id}")))
    }

    fn persist_locked(
        &self,
        guard: &mut RepoState,
        next: CatalogDocument,
    ) -> Result<(), StorageError> {
        self.persist_locked_with_sources(guard, next, &[])
    }

    fn persist_locked_with_sources(
        &self,
        guard: &mut RepoState,
        mut next: CatalogDocument,
        new_sources: &[(String, String)],
    ) -> Result<(), StorageError> {
        let expected_base = guard.doc.revision;
        next.version = STORAGE_VERSION;
        next.revision = expected_base + 1;
        let digests_changed = !same_profile_digests(&guard.doc.profiles, &next.profiles);
        self.store
            .commit_catalog(&next, expected_base, new_sources, digests_changed)?;
        let consent_changed =
            guard.doc.settings.get("sendDeviceHeaders") != next.settings.get("sendDeviceHeaders");
        guard.downloads.retain(|watch| {
            let Some(cancelled) = watch.cancelled.upgrade() else {
                return false;
            };
            let current = !consent_changed
                && next.profiles.iter().any(|p| {
                    p.revision == watch.revision
                        && p.metadata.get("id").and_then(Value::as_str) == Some(watch.id.as_str())
                });
            if !current {
                cancelled.store(true, Ordering::SeqCst);
            }
            current
        });
        guard.doc = next;
        Ok(())
    }
}

fn validate_resource_collection(collection: &str) -> Result<(), StorageError> {
    match collection {
        "scripts" | "clashProviders" | "iconSets" => Ok(()),
        _ => Err(StorageError::InvalidDocument(
            "unsupported resource collection".to_owned(),
        )),
    }
}

fn has_any_authoring(cols: &Collections) -> bool {
    cols.values().any(|rows| !rows.is_empty())
}

fn validate_doc_authoring(doc: &CatalogDocument) -> Result<(), StorageError> {
    let cols = match &doc.authoring {
        Some(v) => collections_from_value(Some(v))
            .map_err(|err| StorageError::InvalidDocument(err.to_string()))?,
        None => empty_collections(),
    };
    let mut owners = BTreeMap::new();
    for p in &doc.profiles {
        let id = validate_profile_id_from_metadata(&p.metadata)?;
        owners.insert(id, p.metadata.clone());
    }
    validate_collections(&cols, &owners)
        .map_err(|err| StorageError::InvalidDocument(err.to_string()))
}

fn same_profile_digests(a: &[CatalogProfile], b: &[CatalogProfile]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| x.digest == y.digest)
}

fn extract_legacy_profile_metadata(raw: Option<Value>) -> Vec<Map<String, Value>> {
    let Some(Value::Array(entries)) = raw else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .collect()
}

/// Applies legacy Flutter settings compatibility transforms on migrate/restore.
pub fn apply_compatible_settings(settings: &mut Map<String, Value>) {
    if let (Some(Value::Object(mut old_access)), Some(Value::Object(mut vpn))) = (
        settings.get("accessControl").cloned(),
        settings.get("vpnProps").cloned(),
    ) {
        let enabled = settings
            .get("isAccessControl")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        old_access.insert("enable".to_owned(), Value::Bool(enabled));
        vpn.insert("accessControl".to_owned(), Value::Object(old_access));
        settings.insert("vpnProps".to_owned(), Value::Object(vpn));
    }
    if let Some(Value::Object(style)) = settings.get_mut("proxiesStyle")
        && style.get("iconStyle").and_then(Value::as_str) == Some("standard")
    {
        style.insert("iconStyle".to_owned(), Value::String("icon".to_owned()));
    }
}

/// Recursively merges structured settings objects while replacing scalars/arrays/nulls.
pub fn merge_objects(
    previous: &Map<String, Value>,
    patch: &Map<String, Value>,
) -> Map<String, Value> {
    let mut result = previous.clone();
    for (key, val) in patch {
        if is_structured_object(key)
            && let Value::Object(nested) = val
        {
            let old = result
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            result.insert(key.clone(), Value::Object(merge_objects(&old, nested)));
        } else {
            result.insert(key.clone(), val.clone());
        }
    }
    result
}

fn is_structured_object(key: &str) -> bool {
    matches!(
        key,
        "appSetting"
            | "patchClashConfig"
            | "networkProps"
            | "vpnProps"
            | "themeProps"
            | "proxiesStyle"
            | "windowProps"
            | "scriptProps"
            | "textScale"
            | "tun"
            | "dns"
            | "geox-url"
            | "accessControl"
            | "overrideData"
            | "rule"
            | "overrides"
            | "ntp"
            | "sniffer"
            | "sniff"
            | "fallback-filter"
            | "tun-override"
    )
}

fn unique_label(metadata: &mut Map<String, Value>, id: &str, records: &[CatalogProfile]) {
    let original = metadata
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or(id)
        .to_owned();
    let mut candidate = original.clone();

    for _ in 0..=records.len() {
        let duplicate = records.iter().any(|record| {
            let key = record
                .metadata
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if key == id {
                return false;
            }
            record.metadata.get("label").and_then(Value::as_str) == Some(candidate.as_str())
        });
        if !duplicate {
            if candidate != original {
                metadata.insert("label".to_owned(), Value::String(candidate));
            }
            return;
        }
        if let Some(next_candidate) = increment_label_suffix(&candidate) {
            candidate = next_candidate;
        } else {
            candidate.push_str("(1)");
        }
    }
}

fn increment_label_suffix(label: &str) -> Option<String> {
    if !label.ends_with(')') {
        return None;
    }
    let open = label.rfind('(')?;
    let digits = &label[open + 1..label.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse::<u64>().ok()?;
    let next = number.checked_add(1)?;
    Some(format!("{}({next})", &label[..open]))
}

fn rename_provider(
    doc: &mut CatalogDocument,
    previous: &Map<String, Value>,
    current: Option<&Map<String, Value>>,
) {
    if field_str(previous, "type") == "custom" {
        return;
    }
    let old_name = match field_str(previous, "label") {
        "" => field_str(previous, "id").to_owned(),
        s => s.to_owned(),
    };
    let new_name = match current {
        Some(curr) => match field_str(curr, "label") {
            "" => field_str(curr, "id").to_owned(),
            s => s.to_owned(),
        },
        None => String::new(),
    };
    if old_name == new_name {
        return;
    }

    if let Some(auth_val) = &doc.authoring
        && let Ok(mut cols) = collections_from_value(Some(auth_val))
    {
        if let Some(groups) = cols.get_mut("proxyGroups") {
            for row in groups.iter_mut() {
                if let Some(arr) = row.get("use").and_then(Value::as_array) {
                    let mut out = Vec::new();
                    for item in arr {
                        if let Some(name) = item.as_str() {
                            let mapped = if name == old_name {
                                new_name.as_str()
                            } else {
                                name
                            };
                            if !mapped.is_empty() {
                                out.push(Value::String(mapped.to_owned()));
                            }
                        }
                    }
                    row.insert("use".to_owned(), Value::Array(out));
                }
                if let Some(Value::Object(positions)) = row.get_mut("use-position")
                    && let Some(val) = positions.remove(&old_name)
                    && !new_name.is_empty()
                {
                    positions.insert(new_name.clone(), val);
                }
            }
        }
        doc.authoring = Some(collections_to_value(&cols));
    }

    let next_rev = doc.revision + 1;
    for p in &mut doc.profiles {
        if let Some(Value::Object(overrides)) = p.metadata.get_mut("overrides")
            && let Some(Value::Object(options)) = overrides.get_mut("proxy-providers")
            && let Some(val) = options.remove(&old_name)
        {
            if !new_name.is_empty() {
                options.insert(new_name.clone(), val);
            }
            p.revision = next_rev;
        }
    }
}

/// Applies default metadata fields for newly created profiles.
pub fn apply_default_profile_metadata(metadata: &mut Map<String, Value>) {
    let defaults: [(&str, Value); 7] = [
        ("url", Value::String(String::new())),
        ("autoUpdate", Value::Bool(true)),
        ("autoUpdateDuration", json!(24i64 * 3600 * 1_000_000)),
        ("selectedMap", json!({})),
        ("unfoldSet", json!([])),
        ("providerHeaders", json!({})),
        ("overrideData", json!({ "enable": false })),
    ];
    for (key, value) in defaults {
        metadata.entry(key.to_owned()).or_insert(value);
    }
}

/// Validates a legacy source profile id and reads `<directory>/<id>.yaml` safely.
///
/// Missing, oversized, non-UTF-8, or permanently unreadable path errors (directory,
/// symlink loop, name too long) yield `Ok(None)` so migration keeps metadata with
/// `sourceMissing = true` without blocking other profiles. Transient I/O errors
/// (e.g. permission denied, timeouts) are returned as `Err` for retry.
pub fn read_legacy_source_file(
    directory: &std::path::Path,
    id: &str,
) -> Result<Option<String>, StorageError> {
    use std::io::{ErrorKind, Read};

    validate_profile_id(id)?;
    let path = directory.join(format!("{id}.yaml"));
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(err) if is_permanent_legacy_path_error(&err) => return Ok(None),
        Err(err) => return Err(StorageError::Backend(err.to_string())),
    };
    if let Ok(meta) = file.metadata() {
        if meta.is_dir() {
            return Ok(None);
        }
        if meta.len() > MAX_PROFILE_BYTES as u64 {
            return Ok(None);
        }
    }
    let mut buf = Vec::new();
    let mut limited = file.take((MAX_PROFILE_BYTES + 1) as u64);
    match limited.read_to_end(&mut buf) {
        Ok(_) => {}
        Err(err) if is_permanent_legacy_path_error(&err) => return Ok(None),
        Err(err) if err.kind() == ErrorKind::InvalidData => return Ok(None),
        Err(err) => return Err(StorageError::Backend(err.to_string())),
    }
    if buf.len() > MAX_PROFILE_BYTES {
        return Ok(None);
    }
    match String::from_utf8(buf) {
        Ok(text) => Ok(Some(text)),
        Err(_) => Ok(None),
    }
}

fn is_permanent_legacy_path_error(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::NotFound
            | ErrorKind::InvalidInput
            | ErrorKind::IsADirectory
            | ErrorKind::NotADirectory
    ) {
        return true;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(code) = err.raw_os_error()
        && matches!(code, 20 | 21 | 36 | 40)
    {
        // ENOTDIR (20), EISDIR (21), ENAMETOOLONG (36), ELOOP (40)
        return true;
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    if let Some(code) = err.raw_os_error()
        && matches!(code, 20 | 21 | 62 | 63)
    {
        // ENOTDIR (20), EISDIR (21), ELOOP (62), ENAMETOOLONG (63)
        return true;
    }
    false
}
