use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{claims::ClaimError, store::StoreError};

const MAX_TEMP_FILE_ATTEMPTS: usize = 64;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub struct FsIoError {
    pub operation: &'static str,
    pub path: String,
    pub source: io::Error,
}

impl From<FsIoError> for StoreError {
    fn from(err: FsIoError) -> Self {
        Self::Io {
            operation: err.operation,
            path: err.path,
            source: err.source,
        }
    }
}

impl From<FsIoError> for ClaimError {
    fn from(err: FsIoError) -> Self {
        Self::Io {
            operation: err.operation,
            path: err.path,
            source: err.source,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusivePublish {
    Published,
    AlreadyExists,
}

pub fn io_err(operation: &'static str, path: &Path, source: io::Error) -> FsIoError {
    FsIoError {
        operation,
        path: path.display().to_string(),
        source,
    }
}

pub fn create_dir_all(path: &Path) -> Result<(), FsIoError> {
    fs::create_dir_all(path).map_err(|source| io_err("create directory", path, source))
}

pub fn sync_dir(dir: &Path) -> Result<(), FsIoError> {
    let handle = File::open(dir).map_err(|source| io_err("open directory", dir, source))?;
    handle
        .sync_all()
        .map_err(|source| io_err("sync directory", dir, source))
}

pub fn remove_file_if_present(path: &Path) -> Result<(), FsIoError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_err("remove file", path, source)),
    }
}

fn create_unique_temp_file(dir: &Path, prefix: &str) -> Result<(PathBuf, File), FsIoError> {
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

pub fn write_synced_temp_file(
    dir: &Path,
    prefix: &str,
    payload: &[u8],
) -> Result<PathBuf, FsIoError> {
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

pub fn rename_and_sync_dir(temp_path: &Path, target_path: &Path) -> Result<(), FsIoError> {
    if let Err(source) = fs::rename(temp_path, target_path) {
        let _ = fs::remove_file(temp_path);
        return Err(io_err("rename temp file into place", target_path, source));
    }
    if let Some(parent) = target_path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

pub fn write_atomic(
    dir: &Path,
    prefix: &str,
    target_path: &Path,
    payload: &[u8],
) -> Result<(), FsIoError> {
    create_dir_all(dir)?;
    let temp_path = write_synced_temp_file(dir, prefix, payload)?;
    rename_and_sync_dir(&temp_path, target_path)
}

pub fn publish_exclusive(
    dir: &Path,
    prefix: &str,
    target_path: &Path,
    payload: &[u8],
) -> Result<ExclusivePublish, FsIoError> {
    create_dir_all(dir)?;
    let temp_path = write_synced_temp_file(dir, prefix, payload)?;
    let link_result = fs::hard_link(&temp_path, target_path);
    let cleanup_result = remove_file_if_present(&temp_path);

    match link_result {
        Ok(()) => {
            cleanup_result?;
            sync_dir(dir)?;
            Ok(ExclusivePublish::Published)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            cleanup_result?;
            Ok(ExclusivePublish::AlreadyExists)
        }
        Err(source) => {
            let _ = cleanup_result;
            Err(io_err("link file into place", target_path, source))
        }
    }
}

pub fn cleanup_temp_files_in_dir(dir: &Path, prefix: &str) -> Result<usize, FsIoError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(source) => return Err(io_err("scan directory for stale temp files", dir, source)),
    };

    let mut removed: usize = 0;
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
            Ok(()) => removed = removed.saturating_add(1),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_err("remove file", &path, source)),
        }
    }
    Ok(removed)
}
