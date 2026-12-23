use super::{
    DecisionId, HandledRecord, MAX_TEMP_FILE_ATTEMPTS, MachineState, StatePaths, StoreError,
    TEMP_FILE_COUNTER, fs, io,
};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

pub(super) fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
}

pub(super) fn create_dir_all_checked(path: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(path).map_err(|source| io_err("create directory", path, source))
}

pub(super) fn ensure_layout_for(paths: &StatePaths) -> Result<(), StoreError> {
    create_dir_all_checked(paths.state_dir())?;
    create_dir_all_checked(paths.claims_dir())?;
    create_dir_all_checked(paths.handled_dir())?;
    Ok(())
}

pub(super) fn write_lock_metadata(file: &mut File, lock_path: &Path) -> Result<(), StoreError> {
    file.set_len(0)
        .map_err(|source| io_err("truncate lock file", lock_path, source))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|source| io_err("seek lock file", lock_path, source))?;
    writeln!(file, "pid={}", std::process::id())
        .map_err(|source| io_err("write lock metadata", lock_path, source))?;
    file.sync_all()
        .map_err(|source| io_err("sync lock file", lock_path, source))?;
    Ok(())
}

pub(super) fn load_state_for(paths: &StatePaths) -> Result<Option<MachineState>, StoreError> {
    let state_path = paths.state_file();
    let bytes = match fs::read(state_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err("read state file", state_path, source)),
    };

    let state: MachineState =
        serde_json::from_slice(&bytes).map_err(|source| StoreError::InvalidJson {
            path: state_path.display().to_string(),
            source,
        })?;
    if state.mode() != paths.mode() {
        return Err(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: state.mode(),
        });
    }
    Ok(Some(state))
}

pub(super) fn read_handled_record_for(
    paths: &StatePaths,
    id: &DecisionId,
) -> Result<Option<HandledRecord>, StoreError> {
    let path = paths.handled_path(id);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err("read handled record", &path, source)),
    };
    let record: HandledRecord =
        serde_json::from_slice(&bytes).map_err(|source| StoreError::InvalidJson {
            path: path.display().to_string(),
            source,
        })?;
    if record.decision_id() != id {
        return Err(StoreError::InvalidCombination {
            reason: "handled record decision_id does not match filename",
        });
    }
    Ok(Some(record))
}

fn create_unique_temp_file(dir: &Path, prefix: &str) -> Result<(PathBuf, File), StoreError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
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
) -> Result<PathBuf, StoreError> {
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

pub(super) fn rename_and_sync_dir(temp_path: &Path, target_path: &Path) -> Result<(), StoreError> {
    if let Err(source) = fs::rename(temp_path, target_path) {
        let _ = fs::remove_file(temp_path);
        return Err(io_err("rename temp file into place", target_path, source));
    }
    if let Some(parent) = target_path.parent() {
        let dir =
            File::open(parent).map_err(|source| io_err("open parent directory", parent, source))?;
        dir.sync_all()
            .map_err(|source| io_err("sync parent directory", parent, source))?;
    }
    Ok(())
}

pub(super) fn cleanup_temp_files_in_dir(dir: &Path, prefix: &str) -> Result<(), StoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_err("scan directory for stale temp files", dir, source)),
    };

    for entry_res in entries {
        let entry = entry_res.map_err(|source| io_err("read directory entry", dir, source))?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.starts_with(prefix) {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_err("remove stale temp file", &path, source)),
        }
    }
    Ok(())
}
