use super::{
    CLAIM_TEMP_COUNTER, CLAIMS_OPS_LOCK_NAME, ClaimError, ClaimLease, ClaimToken,
    HANDLED_TEMP_PREFIX, MAX_TEMP_FILE_ATTEMPTS, fs, io,
};
use crate::store::{DecisionId, HandledRecord, StatePaths};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

pub(super) struct ClaimOpsLock {
    file: File,
}

impl Drop for ClaimOpsLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub(super) fn acquire_ops_lock(paths: &StatePaths) -> Result<ClaimOpsLock, ClaimError> {
    create_dir_all_checked(paths.claims_dir())?;
    let lock_path = paths.claims_dir().join(CLAIMS_OPS_LOCK_NAME);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| io_err("open claims ops lock", &lock_path, source))?;
    file.lock()
        .map_err(|source| io_err("acquire claims ops lock", &lock_path, source))?;
    Ok(ClaimOpsLock { file })
}

pub(super) fn check_lease_ownership(
    lease: &ClaimLease,
    token: &ClaimToken,
) -> Result<(), ClaimError> {
    if token.claim_number() < lease.claim_number() {
        return Err(ClaimError::StaleClaimNumber {
            decision_id: lease.decision_id().clone(),
            active: lease.claim_number(),
            presented: token.claim_number(),
        });
    }
    if token.claim_number() > lease.claim_number() {
        return Err(ClaimError::ClaimNumberMismatch {
            decision_id: lease.decision_id().clone(),
            active: lease.claim_number(),
            presented: token.claim_number(),
        });
    }
    if token.execution_id() != lease.execution_id() {
        return Err(ClaimError::ExecutionMismatch {
            decision_id: lease.decision_id().clone(),
            active: lease.execution_id().clone(),
            presented: token.execution_id().clone(),
        });
    }
    Ok(())
}

pub fn read_handled_record(
    paths: &StatePaths,
    id: &DecisionId,
) -> Result<Option<HandledRecord>, ClaimError> {
    let path = paths.handled_path(id);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err("read handled record", &path, source)),
    };
    let record: HandledRecord =
        serde_json::from_slice(&bytes).map_err(|source| ClaimError::InvalidJson {
            path: path.display().to_string(),
            source,
        })?;
    if record.decision_id() != id {
        return Err(ClaimError::LeaseIntegrityMismatch {
            decision_id: id.clone(),
            reason: "handled record decision_id does not match filename",
        });
    }
    Ok(Some(record))
}

pub(super) fn write_handled_record_exclusive(
    paths: &StatePaths,
    record: &HandledRecord,
) -> Result<(), ClaimError> {
    let target_path = paths.handled_path(record.decision_id());
    if let Some(existing) = read_handled_record(paths, record.decision_id())? {
        if existing == *record {
            return Ok(());
        }
        return Err(ClaimError::HandledRecordConflict {
            decision_id: record.decision_id().clone(),
        });
    }

    let payload = serialize_pretty_json(record, &target_path)?;

    create_dir_all_checked(paths.handled_dir())?;
    let temp_path = write_synced_temp_file(paths.handled_dir(), HANDLED_TEMP_PREFIX, &payload)?;
    let link_result = fs::hard_link(&temp_path, &target_path);
    let cleanup_result = remove_file_if_present(&temp_path);

    match link_result {
        Ok(()) => {
            cleanup_result?;
            sync_dir(paths.handled_dir())?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            cleanup_result?;
            if let Some(existing) = read_handled_record(paths, record.decision_id())?
                && existing == *record
            {
                return Ok(());
            }
            Err(ClaimError::HandledRecordConflict {
                decision_id: record.decision_id().clone(),
            })
        }
        Err(source) => {
            let _ = cleanup_result;
            Err(io_err("link handled record", &target_path, source))
        }
    }
}

pub(super) fn serialize_pretty_json<T: serde::Serialize>(
    value: &T,
    path: &Path,
) -> Result<Vec<u8>, ClaimError> {
    let mut payload =
        serde_json::to_vec_pretty(value).map_err(|source| ClaimError::InvalidJson {
            path: path.display().to_string(),
            source,
        })?;
    payload.push(b'\n');
    Ok(payload)
}

pub(super) fn io_err(operation: &'static str, path: &Path, source: io::Error) -> ClaimError {
    ClaimError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
}

pub(super) fn create_dir_all_checked(path: &Path) -> Result<(), ClaimError> {
    fs::create_dir_all(path).map_err(|source| io_err("create directory", path, source))
}

fn create_unique_temp_file(dir: &Path, prefix: &str) -> Result<(PathBuf, File), ClaimError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = CLAIM_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io_err("create temp file", &candidate, source)),
        }
    }
    Err(io_err(
        "allocate unique temp file",
        dir,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted unique temporary filename attempts",
        ),
    ))
}

pub(super) fn write_synced_temp_file(
    dir: &Path,
    prefix: &str,
    payload: &[u8],
) -> Result<PathBuf, ClaimError> {
    let (temp_path, mut file) = create_unique_temp_file(dir, prefix)?;
    if let Err(source) = file.write_all(payload) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(io_err("write temp file", &temp_path, source));
    }
    if let Err(source) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(io_err("sync temp file", &temp_path, source));
    }
    drop(file);
    Ok(temp_path)
}

pub(super) fn rename_and_sync_dir(temp_path: &Path, target_path: &Path) -> Result<(), ClaimError> {
    if let Err(source) = fs::rename(temp_path, target_path) {
        let _ = fs::remove_file(temp_path);
        return Err(io_err("rename temp file into place", target_path, source));
    }
    if let Some(parent) = target_path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

pub(super) fn remove_file_if_present(path: &Path) -> Result<(), ClaimError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_err("remove file", path, source)),
    }
}

pub(super) fn sync_dir(dir: &Path) -> Result<(), ClaimError> {
    let handle = File::open(dir).map_err(|source| io_err("open directory", dir, source))?;
    handle
        .sync_all()
        .map_err(|source| io_err("sync directory", dir, source))
}
