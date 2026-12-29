use std::{
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{NonEmptyText, sha256};

use crate::{
    atomic_fs::{self, ExclusivePublish},
    store::{DecisionId, DecisionRecord, MachineState, StatePaths, StoreError},
};

pub(super) const REQUEST_TEMP_PREFIX: &str = ".request-";

pub(super) fn publish_request(
    dir: &Path,
    id: &DecisionId,
    payload: &[u8],
) -> Result<(), StoreError> {
    let target = dir.join(id.as_str());
    match atomic_fs::publish_exclusive(dir, REQUEST_TEMP_PREFIX, &target, payload)? {
        ExclusivePublish::Published => Ok(()),
        ExclusivePublish::AlreadyExists => {
            let existing = fs::read(&target).map_err(|source| {
                atomic_fs::io_err("read pending control request", &target, source)
            })?;
            if existing == payload {
                Ok(())
            } else {
                Err(StoreError::InvalidCombination {
                    reason: "a different control request is already pending",
                })
            }
        }
    }
}

pub(super) fn clear_ignored_marker(paths: &StatePaths, id: &DecisionId) -> Result<(), StoreError> {
    let ignored_path = paths.ignored_path(id);
    match fs::remove_file(&ignored_path) {
        Ok(()) => {
            atomic_fs::sync_dir(&paths.ignored_dir())?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => {
            Err(atomic_fs::io_err("remove ignored control marker", &ignored_path, source).into())
        }
    }
}

pub(super) fn request_files(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|entry| match entry {
                Ok(entry)
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(REQUEST_TEMP_PREFIX) =>
                {
                    None
                }
                Ok(entry) => Some(Ok(entry.path())),
                Err(source) => Some(Err(atomic_fs::io_err(
                    "read control directory entry",
                    dir,
                    source,
                )
                .into())),
            })
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(source) => Err(atomic_fs::io_err("read control directory", dir, source).into()),
    }
}

pub(super) fn acknowledge_markers(
    dir: &Path,
    ids: &[DecisionId],
    check_op: &'static str,
) -> Result<(), StoreError> {
    if !dir
        .try_exists()
        .map_err(|source| atomic_fs::io_err(check_op, dir, source))?
    {
        return Ok(());
    }
    for id in ids {
        atomic_fs::remove_file_if_present(&dir.join(id.as_str()))?;
    }
    atomic_fs::sync_dir(dir)?;
    Ok(())
}

pub(super) fn load_request_decision(
    state: &MachineState,
    path: &Path,
) -> Result<(DecisionId, DecisionRecord), StoreError> {
    let id = DecisionId::parse(
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
    )?;
    let Some(decision) = state.find_decision(&id).cloned() else {
        return Err(StoreError::DecisionNotFound { id: id.to_string() });
    };
    Ok((id, decision))
}

pub(super) fn short_sha256_hex(parts: &[&[u8]]) -> String {
    let total_len: usize = parts.iter().map(|part| part.len()).sum();
    let mut input = Vec::with_capacity(total_len);
    for part in parts {
        input.extend_from_slice(part);
    }
    let hash = sha256(&input);
    hash.iter()
        .take(16)
        .fold(String::with_capacity(32), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
}

pub(super) fn parse_operator_reason(
    raw: impl Into<String>,
    reason: &'static str,
) -> Result<NonEmptyText, StoreError> {
    NonEmptyText::parse(raw).map_err(|_| StoreError::InvalidField {
        field: "reason",
        reason,
    })
}
