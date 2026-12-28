use std::{
    fmt::Write as _,
    fs::{self, File},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::sha256;
use serde_json::Value;

use crate::{
    atomic_fs,
    store::{MachineState, RunMode, StatePaths, StoreError},
};

use super::{super::SQLITE_SCHEMA_VERSION, JsonBackupEntry, JsonBackupManifest};

pub(super) const BACKUP_MANIFEST_FILE: &str = "manifest.json";
pub(super) const ALLOWED_LEGACY_FILES: [&str; 3] =
    ["state.json", "blocked.json", "observations.json"];
static BACKUP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct LegacySourceBundle {
    pub state: Option<(Vec<u8>, MachineState)>,
    pub blocked: Option<(Vec<u8>, Value)>,
    pub observations: Option<(Vec<u8>, Value)>,
}

impl LegacySourceBundle {
    pub(super) const fn is_empty(&self) -> bool {
        self.state.is_none() && self.blocked.is_none() && self.observations.is_none()
    }
}

pub(super) fn read_and_validate_legacy_files(
    paths: &StatePaths,
) -> Result<LegacySourceBundle, StoreError> {
    let state = read_optional_bytes(paths.state_file(), "read legacy state.json")?
        .map(|bytes| {
            let parsed: MachineState =
                serde_json::from_slice(&bytes).map_err(|source| StoreError::InvalidJson {
                    path: paths.state_file().display().to_string(),
                    source,
                })?;
            if parsed.mode() != paths.mode() {
                return Err(StoreError::ModeMismatch {
                    expected: paths.mode(),
                    found: parsed.mode(),
                });
            }
            Ok((bytes, parsed))
        })
        .transpose()?;

    let blocked_path = paths.blocked_file();
    let blocked = read_optional_bytes(&blocked_path, "read legacy blocked.json")?
        .map(|bytes| {
            let parsed: Value =
                serde_json::from_slice(&bytes).map_err(|source| StoreError::InvalidJson {
                    path: blocked_path.display().to_string(),
                    source,
                })?;
            validate_blocked_mode(&parsed, paths.mode())?;
            Ok::<_, StoreError>((bytes, parsed))
        })
        .transpose()?;

    let obs_path = paths.observations_file();
    let observations = read_optional_bytes(&obs_path, "read legacy observations.json")?
        .map(|bytes| {
            let parsed: Value =
                serde_json::from_slice(&bytes).map_err(|source| StoreError::InvalidJson {
                    path: obs_path.display().to_string(),
                    source,
                })?;
            Ok::<_, StoreError>((bytes, parsed))
        })
        .transpose()?;

    Ok(LegacySourceBundle {
        state,
        blocked,
        observations,
    })
}

fn validate_blocked_mode(parsed: &Value, expected: RunMode) -> Result<(), StoreError> {
    let Some(mode_val) = parsed.get("mode") else {
        return Ok(());
    };
    let raw_mode = mode_val.as_str().ok_or(StoreError::InvalidField {
        field: "mode",
        reason: "blocked.json mode must be a string",
    })?;
    let found = match raw_mode {
        "live" => RunMode::Live,
        "dry_run" => RunMode::DryRun,
        _ => {
            return Err(StoreError::InvalidField {
                field: "mode",
                reason: "blocked.json mode must be `live` or `dry_run`",
            });
        }
    };
    if found != expected {
        return Err(StoreError::ModeMismatch { expected, found });
    }
    Ok(())
}

pub(super) fn create_verified_backup(
    paths: &StatePaths,
    bundle: &LegacySourceBundle,
) -> Result<(PathBuf, JsonBackupManifest), StoreError> {
    let backup_root = paths.legacy_backup_root();
    atomic_fs::create_dir_all(&backup_root)?;
    let backup_dir = allocate_backup_dir(&backup_root)?;

    let mut manifest_files = Vec::new();
    let candidates: [(&str, Option<&[u8]>); 3] = [
        (
            "state.json",
            bundle.state.as_ref().map(|(b, _)| b.as_slice()),
        ),
        (
            "blocked.json",
            bundle.blocked.as_ref().map(|(b, _)| b.as_slice()),
        ),
        (
            "observations.json",
            bundle.observations.as_ref().map(|(b, _)| b.as_slice()),
        ),
    ];

    for (name, maybe_bytes) in candidates {
        let Some(bytes) = maybe_bytes else {
            continue;
        };
        let target = backup_dir.join(name);
        write_synced_file(&target, bytes)?;
        let entry = JsonBackupEntry {
            file_name: name.to_owned(),
            byte_len: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            sha256: sha256_hex(bytes),
        };
        let verified = fs::read(&target)
            .map_err(|source| atomic_fs::io_err("verify backup file", &target, source))?;
        verify_bytes_against_entry(&verified, &entry, &target)?;
        manifest_files.push(entry);
    }

    let manifest = JsonBackupManifest {
        schema_version: SQLITE_SCHEMA_VERSION,
        mode: paths.mode(),
        files: manifest_files,
    };
    let manifest_path = backup_dir.join(BACKUP_MANIFEST_FILE);
    let mut manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|source| StoreError::InvalidJson {
            path: manifest_path.display().to_string(),
            source,
        })?;
    manifest_bytes.push(b'\n');
    write_synced_file(&manifest_path, &manifest_bytes)?;
    atomic_fs::sync_dir(&backup_dir)?;
    atomic_fs::sync_dir(&backup_root)?;
    Ok((backup_dir, manifest))
}

fn allocate_backup_dir(root: &Path) -> Result<PathBuf, StoreError> {
    let pid = std::process::id();
    for _ in 0..64_u8 {
        let seq = BACKUP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = root.join(format!("backup-{pid}-{seq}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(
                    atomic_fs::io_err("create backup directory", &candidate, source).into(),
                );
            }
        }
    }
    Err(StoreError::Migration {
        operation: "allocate backup directory",
        path: root.display().to_string(),
        reason: "exhausted unique backup directory attempts".to_owned(),
    })
}

fn write_synced_file(path: &Path, payload: &[u8]) -> Result<(), StoreError> {
    let mut file = File::create(path)
        .map_err(|source| atomic_fs::io_err("create backup file", path, source))?;
    file.write_all(payload)
        .map_err(|source| atomic_fs::io_err("write backup file", path, source))?;
    file.sync_all()
        .map_err(|source| atomic_fs::io_err("sync backup file", path, source))?;
    Ok(())
}

fn read_optional_bytes(
    path: &Path,
    operation: &'static str,
) -> Result<Option<Vec<u8>>, StoreError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(atomic_fs::io_err(operation, path, source).into()),
    }
}

pub(super) fn verify_bytes_against_entry(
    bytes: &[u8],
    entry: &JsonBackupEntry,
    path: &Path,
) -> Result<(), StoreError> {
    let actual_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_len != entry.byte_len {
        return Err(StoreError::Migration {
            operation: "verify backup length",
            path: path.display().to_string(),
            reason: format!(
                "expected {} bytes for `{}`, found {actual_len}",
                entry.byte_len, entry.file_name
            ),
        });
    }
    let actual_hash = sha256_hex(bytes);
    if actual_hash != entry.sha256 {
        return Err(StoreError::Migration {
            operation: "verify backup checksum",
            path: path.display().to_string(),
            reason: format!(
                "SHA-256 mismatch for `{}`: expected {}, found {actual_hash}",
                entry.file_name, entry.sha256
            ),
        });
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    digest
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

pub(super) fn remove_wal_sidecars(db_path: &Path) -> Result<(), StoreError> {
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm = PathBuf::from(format!("{}-shm", db_path.display()));
    atomic_fs::remove_file_if_present(&wal)?;
    atomic_fs::remove_file_if_present(&shm)?;
    Ok(())
}

pub(super) fn remove_sqlite_file_set(db_path: &Path) -> Result<(), StoreError> {
    remove_wal_sidecars(db_path)?;
    atomic_fs::remove_file_if_present(db_path)?;
    Ok(())
}
