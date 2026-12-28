use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Seek as _, SeekFrom, Write as _},
    path::PathBuf,
};

use agent_supervisor_store::store::StatePaths;

pub const SELF_UPDATE_LOCK_FILE_NAME: &str = "self-update.lock";

#[must_use]
pub fn self_update_lock_path(paths: &StatePaths) -> PathBuf {
    paths.state_dir().join(SELF_UPDATE_LOCK_FILE_NAME)
}

#[derive(Debug)]
pub enum SelfUpdateLockAcquisition {
    Acquired(SelfUpdateLock),
    Busy,
}

#[derive(Debug)]
pub struct SelfUpdateLock {
    file: File,
    released: bool,
}

impl SelfUpdateLock {
    /// Explicitly unlocks the dedicated self-update lock.
    ///
    /// # Errors
    /// Returns an I/O error if unlocking the OS file lock fails.
    pub fn release(mut self) -> io::Result<()> {
        self.released = true;
        self.file.unlock()
    }
}

impl Drop for SelfUpdateLock {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.file.unlock();
        }
    }
}

/// Attempts to acquire the non-blocking exclusive self-update lock for `paths`.
///
/// # Errors
/// Returns an I/O error if the state directory or lock file cannot be opened, locked, or updated.
pub fn try_acquire_lock(paths: &StatePaths) -> io::Result<SelfUpdateLockAcquisition> {
    fs::create_dir_all(paths.state_dir())?;
    let lock_path = self_update_lock_path(paths);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            writeln!(file, "pid={}", std::process::id())?;
            Ok(SelfUpdateLockAcquisition::Acquired(SelfUpdateLock {
                file,
                released: false,
            }))
        }
        Err(TryLockError::WouldBlock) => Ok(SelfUpdateLockAcquisition::Busy),
        Err(TryLockError::Error(error)) => Err(error),
    }
}
