use std::{
    fmt::Write as _,
    fs::{self, File, OpenOptions, TryLockError},
    io::{Seek as _, SeekFrom, Write as _},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use agent_supervisor_domain::sha256;
use agent_supervisor_forge::{Result, Target};
use agent_supervisor_store::store::{RunLock, RunLockAcquisition, StatePaths, StateStore};

const REVIEWS_LOCK_DIR_NAME: &str = "reviews";
const LOCK_KEY_DIGEST_BYTES: usize = 16;
const RUN_LOCK_POLL_DELAY: Duration = Duration::from_millis(25);

pub(super) fn acquire_run_lock_briefly(store: &StateStore, max_wait: Duration) -> Result<RunLock> {
    let deadline = Instant::now() + max_wait;
    loop {
        match store
            .try_acquire_run_lock()
            .map_err(|error| error.to_string())?
        {
            RunLockAcquisition::Acquired(lock) => return Ok(lock),
            RunLockAcquisition::Busy => {
                let now = Instant::now();
                if now >= deadline {
                    return Err("Supervisor is busy".into());
                }
                thread::sleep(RUN_LOCK_POLL_DELAY.min(deadline.saturating_duration_since(now)));
            }
        }
    }
}

#[must_use]
pub fn review_key(target: &Target) -> String {
    format!(
        "{}/{:?}/{}/{}#{}",
        target.context, target.forge, target.bot, target.repository, target.number
    )
}

#[must_use]
pub(super) fn review_lock_path(paths: &StatePaths, target: &Target) -> PathBuf {
    let digest = sha256(review_key(target).as_bytes());
    let mut hex = String::with_capacity(LOCK_KEY_DIGEST_BYTES * 2);
    for byte in digest.iter().take(LOCK_KEY_DIGEST_BYTES) {
        let _ = write!(hex, "{byte:02x}");
    }
    paths
        .state_dir()
        .join(REVIEWS_LOCK_DIR_NAME)
        .join(format!("review-{hex}.lock"))
}

#[derive(Debug)]
pub enum ReviewLockAcquisition {
    Acquired(ReviewLock),
    Busy,
}

#[derive(Debug)]
pub struct ReviewLock {
    file: File,
    released: bool,
}

impl ReviewLock {
    /// Explicitly unlocks the per-target review lock.
    ///
    /// # Errors
    /// Returns an error if unlocking the OS file lock fails.
    pub fn release(mut self) -> Result<()> {
        self.released = true;
        self.file
            .unlock()
            .map_err(|error| format!("cannot release review lock: {error}"))
    }
}

impl Drop for ReviewLock {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.file.unlock();
        }
    }
}

/// Attempts to acquire the non-blocking exclusive lock for a single review target.
///
/// # Errors
/// Returns an error if the lock directory or file cannot be opened, locked, or updated.
pub fn try_acquire_review_lock(
    paths: &StatePaths,
    target: &Target,
) -> Result<ReviewLockAcquisition> {
    let lock_path = review_lock_path(paths, target);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create review lock directory: {error}"))?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| format!("cannot open review lock {}: {error}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            file.set_len(0)
                .map_err(|error| format!("cannot truncate review lock: {error}"))?;
            file.seek(SeekFrom::Start(0))
                .map_err(|error| format!("cannot seek review lock: {error}"))?;
            writeln!(
                file,
                "pid={}\nkey={}",
                std::process::id(),
                review_key(target)
            )
            .map_err(|error| format!("cannot write review lock metadata: {error}"))?;
            Ok(ReviewLockAcquisition::Acquired(ReviewLock {
                file,
                released: false,
            }))
        }
        Err(TryLockError::WouldBlock) => Ok(ReviewLockAcquisition::Busy),
        Err(TryLockError::Error(error)) => Err(format!(
            "cannot acquire review lock {}: {error}",
            lock_path.display()
        )),
    }
}

/// Reports whether another process currently holds the per-target review lock.
///
/// # Errors
/// Returns an error if the lock file cannot be opened or probed.
pub(crate) fn is_review_in_progress(paths: &StatePaths, target: &Target) -> Result<bool> {
    match try_acquire_review_lock(paths, target)? {
        ReviewLockAcquisition::Acquired(lock) => {
            lock.release()?;
            Ok(false)
        }
        ReviewLockAcquisition::Busy => Ok(true),
    }
}
