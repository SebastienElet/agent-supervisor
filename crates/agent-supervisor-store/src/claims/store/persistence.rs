use std::{
    fs::{self, File, OpenOptions},
    io,
    path::Path,
};

use crate::{
    atomic_fs::{self, ExclusivePublish},
    store::{DecisionId, HandledRecord, StatePaths},
};

use super::{CLAIMS_OPS_LOCK_NAME, ClaimError, ClaimLease, ClaimToken, HANDLED_TEMP_PREFIX};

pub(super) struct ClaimOpsLock {
    file: File,
}

impl Drop for ClaimOpsLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub(super) fn acquire_ops_lock(paths: &StatePaths) -> Result<ClaimOpsLock, ClaimError> {
    atomic_fs::create_dir_all(paths.claims_dir())?;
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
    match atomic_fs::publish_exclusive(
        paths.handled_dir(),
        HANDLED_TEMP_PREFIX,
        &target_path,
        &payload,
    )? {
        ExclusivePublish::Published => Ok(()),
        ExclusivePublish::AlreadyExists => {
            if let Some(existing) = read_handled_record(paths, record.decision_id())?
                && existing == *record
            {
                return Ok(());
            }
            Err(ClaimError::HandledRecordConflict {
                decision_id: record.decision_id().clone(),
            })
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
    atomic_fs::io_err(operation, path, source).into()
}
