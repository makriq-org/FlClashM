//! Chunked transfer blob storage and backup ZIP export/restore (with optional
//! `FLCMENC1` Argon2id + AES-256-GCM encryption and strict path-traversal rejection).
//!
//! Direct port of Go `core/backend/service/{blob,backup}.go`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flclashm_api::{BlobRef, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::profiles::ProfileRepository;
use crate::store::{
    MAX_CATALOG_BYTES, MAX_PROFILE_BYTES, StorageError, atomic_write_private, ensure_private_dir,
    lock_unpoisoned, random_bytes, random_hex,
};

/// Maximum single blob size (128 MiB).
pub const MAX_BLOB_BYTES: u64 = 128 << 20;

/// Maximum uncompressed backup archive total size (512 MiB).
pub const MAX_BACKUP_UNCOMPRESSED_BYTES: u64 = 512 << 20;

/// Maximum transfer chunk size (192 KiB).
pub const BLOB_CHUNK_BYTES: usize = 192 << 10;

/// Maximum aggregate transfer storage quota (512 MiB).
const MAX_AGGREGATE_TRANSFER_BYTES: u64 = 512 << 20;

/// Maximum simultaneous active transfer blobs.
const MAX_ACTIVE_BLOBS: usize = 32;

/// Encrypted backup file header magic matching Go `encryptedBackupMagic`.
pub const ENCRYPTED_BACKUP_MAGIC: &[u8; 8] = b"FLCMENC1";

const BACKUP_SALT_BYTES: usize = 16;
const BACKUP_NONCE_BYTES: usize = 12;

/// Host-only settings preserved across legacy backup restores.
const HOST_ONLY_SETTINGS: [&str; 1] = ["sendDeviceHeaders"];

/// Chunk read response returned by `blob.read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobReadResponse {
    pub token: String,
    pub size: u64,
    pub offset: u64,
    pub data: String,
    pub eof: bool,
}

/// Structured backup/blob error with API v1 [`ErrorCode`].
#[derive(Clone, Debug)]
pub struct BackupError {
    pub message: String,
    pub error_code: ErrorCode,
}

impl BackupError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_code: ErrorCode::Failed,
        }
    }

    pub fn password_required() -> Self {
        Self {
            message: "backup password is required".to_owned(),
            error_code: ErrorCode::PasswordRequired,
        }
    }

    pub fn invalid_password() -> Self {
        Self {
            message: "invalid backup password".to_owned(),
            error_code: ErrorCode::InvalidPassword,
        }
    }
}

impl From<StorageError> for BackupError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::Conflict { .. } => Self {
                message: err.to_string(),
                error_code: ErrorCode::Conflict,
            },
            other => Self::failed(other.to_string()),
        }
    }
}

/// Validates that a blob token is exactly 32 lowercase hexadecimal characters.
pub fn is_valid_blob_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a ZIP archive entry path against traversal, absolute paths, and backslashes.
pub fn is_safe_archive_name(name: &str) -> bool {
    if name.is_empty()
        || name.contains('\\')
        || name.contains('\0')
        || name.starts_with('/')
        || name == ".."
        || name.starts_with("../")
    {
        return false;
    }
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
    }
    true
}

/// Manages chunked transfer blobs either on disk (`<dir>/transfers`) or in memory.
pub struct BlobStore {
    root_dir: Option<PathBuf>,
    lock: Mutex<InMemoryBlobs>,
}

#[derive(Default)]
struct InMemoryBlobs {
    items: BTreeMap<String, Vec<u8>>,
}

impl BlobStore {
    /// Creates a filesystem-backed [`BlobStore`] rooted at `<base_dir>/transfers`.
    pub fn on_disk(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: Some(base_dir.into().join("transfers")),
            lock: Mutex::new(InMemoryBlobs::default()),
        }
    }

    /// Creates an in-memory [`BlobStore`] (used when `BackendService` uses `InMemoryStore`).
    pub fn in_memory() -> Self {
        Self {
            root_dir: None,
            lock: Mutex::new(InMemoryBlobs::default()),
        }
    }

    /// Returns the on-disk transfer directory if filesystem-backed.
    pub fn transfers_dir(&self) -> Option<&Path> {
        self.root_dir.as_deref()
    }

    /// Resolves and validates the on-disk path for `token`.
    pub fn blob_path(&self, token: &str) -> Result<PathBuf, BackupError> {
        if !is_valid_blob_token(token) {
            return Err(BackupError::failed("invalid transfer token"));
        }
        let Some(dir) = &self.root_dir else {
            return Err(BackupError::failed("blob store is in-memory"));
        };
        Ok(dir.join(token))
    }

    /// Creates a new empty transfer blob.
    pub fn create(&self) -> Result<BlobRef, BackupError> {
        let mut guard = lock_unpoisoned(&self.lock);
        if let Some(dir) = &self.root_dir {
            ensure_private_dir(dir)?;
            let mut active = 0usize;
            let mut total_bytes = 0u64;
            let now = SystemTime::now();
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(name_str) = name.to_str() else {
                        continue;
                    };
                    if !is_valid_blob_token(name_str) {
                        continue;
                    }
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    if let Ok(modified) = meta.modified()
                        && let Ok(age) = now.duration_since(modified)
                        && age > Duration::from_secs(24 * 3600)
                    {
                        let _ = fs::remove_file(entry.path());
                        continue;
                    }
                    active += 1;
                    total_bytes = total_bytes.saturating_add(meta.len());
                }
            }
            if active >= MAX_ACTIVE_BLOBS || total_bytes >= MAX_AGGREGATE_TRANSFER_BYTES {
                return Err(BackupError::failed("too many unfinished transfers"));
            }
            let token = random_hex(16)?;
            let path = dir.join(&token);
            let mut opts = OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(&path)
                .map_err(|err| BackupError::failed(err.to_string()))?;
            return Ok(BlobRef { token, size: 0 });
        }

        let total_bytes: u64 = guard.items.values().map(|v| v.len() as u64).sum();
        if guard.items.len() >= MAX_ACTIVE_BLOBS || total_bytes >= MAX_AGGREGATE_TRANSFER_BYTES {
            return Err(BackupError::failed("too many unfinished transfers"));
        }
        let token = random_hex(16)?;
        guard.items.insert(token.clone(), Vec::new());
        Ok(BlobRef { token, size: 0 })
    }

    /// Appends a base64-encoded chunk at `offset` (idempotent on exact retry).
    pub fn append(&self, token: &str, offset: i64, encoded: &str) -> Result<BlobRef, BackupError> {
        if !is_valid_blob_token(token) {
            return Err(BackupError::failed("invalid transfer token"));
        }
        let max_encoded = BLOB_CHUNK_BYTES.div_ceil(3) * 4;
        if encoded.len() > max_encoded {
            return Err(BackupError::failed("transfer chunk exceeds limit"));
        }
        let data = STANDARD
            .decode(encoded)
            .map_err(|err| BackupError::failed(format!("invalid base64 chunk: {err}")))?;
        if offset < 0 || (offset as u64) > MAX_BLOB_BYTES.saturating_sub(data.len() as u64) {
            return Err(BackupError::failed("transfer exceeds limit"));
        }
        let offset_u64 = offset as u64;

        let mut guard = lock_unpoisoned(&self.lock);
        if let Some(dir) = &self.root_dir {
            let path = dir.join(token);
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .map_err(|err| BackupError::failed(err.to_string()))?;
            let size = file
                .metadata()
                .map_err(|err| BackupError::failed(err.to_string()))?
                .len();
            if size != offset_u64 {
                if size == offset_u64.saturating_add(data.len() as u64) {
                    file.seek(SeekFrom::Start(offset_u64))
                        .map_err(|err| BackupError::failed(err.to_string()))?;
                    let mut prev = vec![0u8; data.len()];
                    if file.read_exact(&mut prev).is_ok() && prev == data {
                        return Ok(BlobRef {
                            token: token.to_owned(),
                            size,
                        });
                    }
                }
                return Err(BackupError::failed("transfer offset changed"));
            }
            let usage = self.disk_usage_locked(dir, "")?;
            if usage > MAX_AGGREGATE_TRANSFER_BYTES.saturating_sub(data.len() as u64) {
                return Err(BackupError::failed("transfer quota exhausted"));
            }
            file.seek(SeekFrom::Start(offset_u64))
                .map_err(|err| BackupError::failed(err.to_string()))?;
            file.write_all(&data)
                .map_err(|err| BackupError::failed(err.to_string()))?;
            file.sync_all()
                .map_err(|err| BackupError::failed(err.to_string()))?;
            return Ok(BlobRef {
                token: token.to_owned(),
                size: offset_u64 + data.len() as u64,
            });
        }

        let total_usage: u64 = guard.items.values().map(|v| v.len() as u64).sum();
        let Some(buf) = guard.items.get_mut(token) else {
            return Err(BackupError::failed("transfer not found"));
        };
        if buf.len() as u64 != offset_u64 {
            if buf.len() as u64 == offset_u64 + data.len() as u64
                && buf[offset_u64 as usize..] == data[..]
            {
                return Ok(BlobRef {
                    token: token.to_owned(),
                    size: buf.len() as u64,
                });
            }
            return Err(BackupError::failed("transfer offset changed"));
        }
        if total_usage > MAX_AGGREGATE_TRANSFER_BYTES.saturating_sub(data.len() as u64) {
            return Err(BackupError::failed("transfer quota exhausted"));
        }
        buf.extend_from_slice(&data);
        Ok(BlobRef {
            token: token.to_owned(),
            size: buf.len() as u64,
        })
    }

    /// Reads a chunk starting at `offset` with up to `limit` bytes.
    pub fn read(
        &self,
        token: &str,
        offset: i64,
        limit: i64,
    ) -> Result<BlobReadResponse, BackupError> {
        if offset < 0 || limit < 1 || (limit as usize) > BLOB_CHUNK_BYTES {
            return Err(BackupError::failed("invalid transfer range"));
        }
        if !is_valid_blob_token(token) {
            return Err(BackupError::failed("invalid transfer token"));
        }
        let offset_u64 = offset as u64;
        let limit_usize = limit as usize;

        let guard = lock_unpoisoned(&self.lock);
        if let Some(dir) = &self.root_dir {
            let path = dir.join(token);
            let mut file = File::open(&path).map_err(|err| BackupError::failed(err.to_string()))?;
            let size = file
                .metadata()
                .map_err(|err| BackupError::failed(err.to_string()))?
                .len();
            if offset_u64 > size || size > MAX_BLOB_BYTES {
                return Err(BackupError::failed("invalid transfer size"));
            }
            let to_read = (size - offset_u64).min(limit_usize as u64) as usize;
            file.seek(SeekFrom::Start(offset_u64))
                .map_err(|err| BackupError::failed(err.to_string()))?;
            let mut buf = vec![0u8; to_read];
            file.read_exact(&mut buf)
                .map_err(|err| BackupError::failed(err.to_string()))?;
            return Ok(BlobReadResponse {
                token: token.to_owned(),
                size,
                offset: offset_u64,
                data: STANDARD.encode(&buf),
                eof: offset_u64 + (buf.len() as u64) == size,
            });
        }

        let Some(buf) = guard.items.get(token) else {
            return Err(BackupError::failed("transfer not found"));
        };
        let size = buf.len() as u64;
        if offset_u64 > size || size > MAX_BLOB_BYTES {
            return Err(BackupError::failed("invalid transfer size"));
        }
        let start = offset_u64 as usize;
        let end = (start + limit_usize).min(buf.len());
        let slice = &buf[start..end];
        Ok(BlobReadResponse {
            token: token.to_owned(),
            size,
            offset: offset_u64,
            data: STANDARD.encode(slice),
            eof: end == buf.len(),
        })
    }

    /// Reads the entire contents of a blob up to `limit` bytes.
    pub fn read_all_bounded(&self, token: &str, limit: usize) -> Result<Vec<u8>, BackupError> {
        if !is_valid_blob_token(token) {
            return Err(BackupError::failed("invalid transfer token"));
        }
        let guard = lock_unpoisoned(&self.lock);
        if let Some(dir) = &self.root_dir {
            let path = dir.join(token);
            let data = crate::store::read_bounded_required(&path, limit)?;
            return Ok(data);
        }
        let Some(buf) = guard.items.get(token) else {
            return Err(BackupError::failed("transfer not found"));
        };
        if buf.len() > limit {
            return Err(BackupError::failed("application document exceeds limit"));
        }
        Ok(buf.clone())
    }

    /// Replaces the full contents of an existing blob token, enforcing quotas.
    pub fn write_all(&self, token: &str, data: &[u8]) -> Result<u64, BackupError> {
        if !is_valid_blob_token(token) {
            return Err(BackupError::failed("invalid transfer token"));
        }
        let mut guard = lock_unpoisoned(&self.lock);
        if let Some(dir) = &self.root_dir {
            let usage = self.disk_usage_locked(dir, token)?;
            let limit = MAX_BLOB_BYTES.min(MAX_AGGREGATE_TRANSFER_BYTES.saturating_sub(usage));
            if (data.len() as u64) > limit {
                let _ = fs::remove_file(dir.join(token));
                return Err(BackupError::failed("transfer exceeds quota"));
            }
            let path = dir.join(token);
            let mut file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .map_err(|err| BackupError::failed(err.to_string()))?;
            if let Err(err) = file.write_all(data).and_then(|()| file.sync_all()) {
                let _ = fs::remove_file(&path);
                return Err(BackupError::failed(err.to_string()));
            }
            return Ok(data.len() as u64);
        }

        let usage: u64 = guard
            .items
            .iter()
            .filter(|(k, _)| k.as_str() != token)
            .map(|(_, v)| v.len() as u64)
            .sum();
        let limit = MAX_BLOB_BYTES.min(MAX_AGGREGATE_TRANSFER_BYTES.saturating_sub(usage));
        if (data.len() as u64) > limit {
            guard.items.remove(token);
            return Err(BackupError::failed("transfer exceeds quota"));
        }
        let Some(slot) = guard.items.get_mut(token) else {
            return Err(BackupError::failed("transfer not found"));
        };
        *slot = data.to_vec();
        Ok(data.len() as u64)
    }

    /// Deletes a blob token (no-op if already absent).
    pub fn delete(&self, token: &str) -> Result<(), BackupError> {
        if !is_valid_blob_token(token) {
            return Err(BackupError::failed("invalid transfer token"));
        }
        let mut guard = lock_unpoisoned(&self.lock);
        if let Some(dir) = &self.root_dir {
            match fs::remove_file(dir.join(token)) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(BackupError::failed(err.to_string())),
            }
        } else {
            guard.items.remove(token);
            Ok(())
        }
    }

    /// Removes all transfers (used during `data.reset`).
    pub fn clear_all(&self) -> Result<(), BackupError> {
        let mut guard = lock_unpoisoned(&self.lock);
        guard.items.clear();
        if let Some(dir) = &self.root_dir
            && dir.exists()
        {
            fs::remove_dir_all(dir).map_err(|err| BackupError::failed(err.to_string()))?;
        }
        Ok(())
    }

    fn disk_usage_locked(&self, dir: &Path, exclude: &str) -> Result<u64, BackupError> {
        let mut total = 0u64;
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str == exclude || !is_valid_blob_token(name_str) {
                    continue;
                }
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        Ok(total)
    }
}

/// Encrypts a plaintext backup ZIP archive using `FLCMENC1` + Argon2id + AES-256-GCM.
pub fn encrypt_backup_archive(plaintext: &[u8], password: &str) -> Result<Vec<u8>, BackupError> {
    let mut salt = [0u8; BACKUP_SALT_BYTES];
    random_bytes(&mut salt)?;
    let mut nonce_bytes = [0u8; BACKUP_NONCE_BYTES];
    random_bytes(&mut nonce_bytes)?;

    let key = derive_backup_key(password, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|err| BackupError::failed(format!("cipher init: {err}")))?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: ENCRYPTED_BACKUP_MAGIC,
            },
        )
        .map_err(|err| BackupError::failed(format!("encrypt backup: {err}")))?;

    let mut out = Vec::with_capacity(
        ENCRYPTED_BACKUP_MAGIC.len() + BACKUP_SALT_BYTES + BACKUP_NONCE_BYTES + ciphertext.len(),
    );
    out.extend_from_slice(ENCRYPTED_BACKUP_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts an encrypted `FLCMENC1` backup archive if present; passes plaintext ZIPs through.
pub fn decrypt_backup_archive(raw: &[u8], password: &str) -> Result<Vec<u8>, BackupError> {
    if !raw.starts_with(ENCRYPTED_BACKUP_MAGIC) {
        return Ok(raw.to_vec());
    }
    if password.is_empty() {
        return Err(BackupError::password_required());
    }
    let rest = &raw[ENCRYPTED_BACKUP_MAGIC.len()..];
    if rest.len() < BACKUP_SALT_BYTES + BACKUP_NONCE_BYTES + 16 {
        return Err(BackupError::failed("corrupted encrypted backup"));
    }
    let salt = &rest[..BACKUP_SALT_BYTES];
    let nonce_bytes = &rest[BACKUP_SALT_BYTES..BACKUP_SALT_BYTES + BACKUP_NONCE_BYTES];
    let ciphertext = &rest[BACKUP_SALT_BYTES + BACKUP_NONCE_BYTES..];

    let key = derive_backup_key(password, salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|err| BackupError::failed(format!("cipher init: {err}")))?;
    let nonce = Nonce::from_slice(nonce_bytes);
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: ENCRYPTED_BACKUP_MAGIC,
            },
        )
        .map_err(|_| BackupError::invalid_password())
}

fn derive_backup_key(password: &str, salt: &[u8]) -> Result<[u8; 32], BackupError> {
    let params = Params::new(64 * 1024, 2, 2, Some(32))
        .map_err(|err| BackupError::failed(format!("argon2 params: {err}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; 32];
    argon2
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|err| BackupError::failed(format!("argon2 hash: {err}")))?;
    Ok(key)
}

/// Exports a backup ZIP (`config.json`, `profiles/<id>.yaml`, and `profiles/providers/**`)
/// into a transfer blob.
pub fn export_backup(
    repo: &ProfileRepository,
    blobs: &BlobStore,
    profiles_dir: Option<&Path>,
    password: &str,
) -> Result<BlobRef, BackupError> {
    for _ in 0..4 {
        let catalog = repo.snapshot();
        let settings = repo.export_legacy()?;
        let blob = blobs.create()?;

        let build_result = (|| -> Result<Vec<u8>, BackupError> {
            let mut cursor = Cursor::new(Vec::new());
            let mut writer = ZipWriter::new(&mut cursor);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            let mut uncompressed: u64 = 0;

            let mut add_entry = |name: &str, bytes: &[u8]| -> Result<(), BackupError> {
                if bytes.len() as u64 > MAX_BLOB_BYTES {
                    return Err(BackupError::failed("backup exceeds uncompressed limit"));
                }
                uncompressed = uncompressed.saturating_add(bytes.len() as u64);
                if uncompressed > MAX_BACKUP_UNCOMPRESSED_BYTES {
                    return Err(BackupError::failed("backup exceeds uncompressed limit"));
                }
                writer
                    .start_file(name, options)
                    .map_err(|err| BackupError::failed(err.to_string()))?;
                writer
                    .write_all(bytes)
                    .map_err(|err| BackupError::failed(err.to_string()))?;
                Ok(())
            };

            add_entry("config.json", &settings)?;
            for record in &catalog.profiles {
                let id = record
                    .metadata
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let profile = repo.get(id)?;
                if profile.source_missing {
                    continue;
                }
                add_entry(&format!("profiles/{id}.yaml"), profile.source.as_bytes())?;
            }

            if let Some(pdir) = profiles_dir {
                let providers_dir = pdir.join("providers");
                if providers_dir.exists() {
                    collect_provider_files(pdir, &providers_dir, &mut add_entry)?;
                }
            }

            writer
                .finish()
                .map_err(|err| BackupError::failed(err.to_string()))?;
            let zip_bytes = cursor.into_inner();
            if password.is_empty() {
                Ok(zip_bytes)
            } else {
                encrypt_backup_archive(&zip_bytes, password)
            }
        })();

        let final_bytes = match build_result {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = blobs.delete(&blob.token);
                return Err(err);
            }
        };

        let size = match blobs.write_all(&blob.token, &final_bytes) {
            Ok(size) => size,
            Err(err) => {
                let _ = blobs.delete(&blob.token);
                return Err(err);
            }
        };

        if repo.revision() != catalog.revision {
            let _ = blobs.delete(&blob.token);
            continue;
        }
        return Ok(BlobRef {
            token: blob.token,
            size,
        });
    }

    Err(BackupError {
        message: "profile revision changed".to_owned(),
        error_code: ErrorCode::Conflict,
    })
}

fn collect_provider_files<F>(
    profiles_dir: &Path,
    dir: &Path,
    add_entry: &mut F,
) -> Result<(), BackupError>
where
    F: FnMut(&str, &[u8]) -> Result<(), BackupError>,
{
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(BackupError::failed(err.to_string())),
    };
    for entry in entries {
        let entry = entry.map_err(|err| BackupError::failed(err.to_string()))?;
        let path = entry.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|err| BackupError::failed(err.to_string()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_provider_files(profiles_dir, &path, add_entry)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(profiles_dir)
                .map_err(|err| BackupError::failed(err.to_string()))?;
            let rel_slash = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let data = crate::store::read_bounded_required(&path, MAX_BLOB_BYTES as usize)?;
            add_entry(&format!("profiles/{rel_slash}"), &data)?;
        }
    }
    Ok(())
}

/// Restores a backup archive from a blob token into `repo` (and optional `profiles_dir/providers`).
pub fn restore_backup(
    repo: &ProfileRepository,
    blobs: &BlobStore,
    profiles_dir: Option<&Path>,
    token: &str,
    only_profiles: bool,
    replace: bool,
    password: &str,
) -> Result<(), BackupError> {
    let raw = blobs.read_all_bounded(token, MAX_BLOB_BYTES as usize)?;
    let zip_bytes = decrypt_backup_archive(&raw, password)?;
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|err| BackupError::failed(format!("invalid backup archive: {err}")))?;

    let mut seen_names = BTreeSet::new();
    let mut total_uncompressed = 0u64;
    let mut index_by_name: BTreeMap<String, usize> = BTreeMap::new();

    for i in 0..archive.len() {
        let file = archive
            .by_index(i)
            .map_err(|err| BackupError::failed(err.to_string()))?;
        let name = file
            .name()
            .map_err(|_| BackupError::failed("unsafe backup entry path"))?
            .into_owned();
        if !is_safe_archive_name(&name) {
            return Err(BackupError::failed("unsafe backup entry path"));
        }
        if file.is_symlink() {
            return Err(BackupError::failed("backup links are unsupported"));
        }
        if !seen_names.insert(name.clone()) {
            return Err(BackupError::failed("duplicate backup entry"));
        }
        let size = file.size();
        total_uncompressed = total_uncompressed.saturating_add(size);
        if total_uncompressed > MAX_BACKUP_UNCOMPRESSED_BYTES || size > MAX_BLOB_BYTES {
            return Err(BackupError::failed("backup expands past size limit"));
        }
        index_by_name.insert(name, i);
    }

    let Some(&config_idx) = index_by_name.get("config.json") else {
        return Err(BackupError::failed("backup config.json is missing"));
    };
    let mut raw_settings = read_zip_entry_bounded(&mut archive, config_idx, MAX_CATALOG_BYTES)?;

    let legacy_clash_idx = index_by_name.get("clashConfig.json").copied();
    if legacy_clash_idx.is_some() || !only_profiles {
        let parsed: Value = serde_json::from_slice(&raw_settings)
            .map_err(|_| BackupError::failed("invalid backup settings"))?;
        let Some(mut settings) = parsed.as_object().cloned() else {
            return Err(BackupError::failed("invalid backup settings"));
        };
        if let Some(clash_idx) = legacy_clash_idx {
            let clash_bytes = read_zip_entry_bounded(&mut archive, clash_idx, MAX_CATALOG_BYTES)?;
            let clash_val: Value = serde_json::from_slice(&clash_bytes)
                .map_err(|_| BackupError::failed("invalid backup clashConfig.json"))?;
            settings.insert("patchClashConfig".to_owned(), clash_val);
        }
        if !only_profiles {
            preserve_host_only_settings(&mut settings, &repo.snapshot().settings);
        }
        raw_settings = serde_json::to_vec(&Value::Object(settings))
            .map_err(|err| BackupError::failed(err.to_string()))?;
    }

    let mut profile_sources: BTreeMap<String, String> = BTreeMap::new();
    for (entry_name, &idx) in &index_by_name {
        if let Some(rest) = entry_name.strip_prefix("profiles/")
            && !rest.contains('/')
            && let Some(id) = rest.strip_suffix(".yaml")
        {
            let bytes = read_zip_entry_bounded(&mut archive, idx, MAX_PROFILE_BYTES)?;
            let text = String::from_utf8(bytes)
                .map_err(|_| BackupError::failed("backup profile must be UTF-8"))?;
            profile_sources.insert(id.to_owned(), text);
        }
    }

    repo.restore(
        &raw_settings,
        |id| Ok(profile_sources.get(id).cloned()),
        only_profiles,
        replace,
    )?;

    if let Some(pdir) = profiles_dir {
        for (entry_name, &idx) in &index_by_name {
            let Some(relative) = entry_name.strip_prefix("profiles/providers/") else {
                continue;
            };
            if entry_name.ends_with('/') || relative.is_empty() {
                continue;
            }
            let bytes = read_zip_entry_bounded(&mut archive, idx, MAX_BLOB_BYTES as usize)?;
            let mut target = pdir.join("providers");
            for seg in relative.split('/') {
                target.push(seg);
            }
            atomic_write_private(&target, ".private-", &bytes)?;
        }
    }

    Ok(())
}

fn read_zip_entry_bounded(
    archive: &mut ZipArchive<Cursor<Vec<u8>>>,
    index: usize,
    limit: usize,
) -> Result<Vec<u8>, BackupError> {
    let file = archive
        .by_index(index)
        .map_err(|err| BackupError::failed(err.to_string()))?;
    if file.size() > limit as u64 {
        return Err(BackupError::failed("backup entry exceeds limit"));
    }
    let mut buf = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| BackupError::failed(err.to_string()))?;
    if buf.len() > limit {
        return Err(BackupError::failed("backup entry exceeds limit"));
    }
    Ok(buf)
}

fn preserve_host_only_settings(restored: &mut Map<String, Value>, current: &Map<String, Value>) {
    for key in HOST_ONLY_SETTINGS {
        if restored.contains_key(key) {
            continue;
        }
        if let Some(val) = current.get(key) {
            restored.insert(key.to_owned(), val.clone());
        }
    }
}

/// Helper: lists entry names inside a raw ZIP archive (useful for tests & golden verification).
pub fn list_zip_entries(zip_bytes: &[u8]) -> Result<Vec<String>, BackupError> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|err| BackupError::failed(err.to_string()))?;
    let mut names = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|err| BackupError::failed(err.to_string()))?;
        let name = entry
            .name()
            .map_err(|err| BackupError::failed(err.to_string()))?
            .into_owned();
        names.push(name);
    }
    Ok(names)
}

/// Helper: builds an in-memory ZIP archive from `(entry_name, content)` pairs (for tests).
pub fn build_zip_from_entries(entries: &BTreeMap<String, String>) -> Result<Vec<u8>, BackupError> {
    let mut cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(&mut cursor);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, body) in entries {
        writer
            .start_file(name, options)
            .map_err(|err| BackupError::failed(err.to_string()))?;
        writer
            .write_all(body.as_bytes())
            .map_err(|err| BackupError::failed(err.to_string()))?;
    }
    writer
        .finish()
        .map_err(|err| BackupError::failed(err.to_string()))?;
    Ok(cursor.into_inner())
}
