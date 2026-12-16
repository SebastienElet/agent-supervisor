use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::{
    state::{CommitSha, NonEmptyText, PullRequestNumber, RepositoryId},
    store::{DecisionId, DecisionRecord, DecisionStatus, HandledRecord, StatePaths, StateStore},
};

use super::{
    ActionMarker, ClaimError, ClaimLease, ClaimLeaseInput, ClaimNumber, ClaimToken, Clock,
    DEFAULT_LEASE_DURATION, ExecutionId, GuardedActionError, MarkedPullRequestMerge, MergeMethod,
    add_duration,
};

const CLAIM_TEMP_PREFIX: &str = ".claim.tmp.";
const HANDLED_TEMP_PREFIX: &str = ".handled.tmp.";
const CLAIMS_OPS_LOCK_NAME: &str = ".claims.lock";
const MAX_TEMP_FILE_ATTEMPTS: usize = 64;
const MAX_ACQUIRE_RACE_RETRIES: usize = 2;

static CLAIM_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimAcquisition {
    Acquired(ClaimLease),
    AlreadyClaimed {
        existing: ClaimLease,
        is_expired: bool,
    },
    AlreadyHandled(HandledRecord),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedClaim {
    lease: ClaimLease,
}

impl AuthorizedClaim {
    #[must_use]
    pub const fn new(lease: ClaimLease) -> Self {
        Self { lease }
    }

    #[must_use]
    pub const fn lease(&self) -> &ClaimLease {
        &self.lease
    }

    #[must_use]
    pub fn token(&self) -> ClaimToken {
        self.lease.token()
    }

    #[must_use]
    pub fn marker(&self) -> ActionMarker {
        self.lease.marker()
    }

    #[must_use]
    pub fn workspace_marker(&self) -> String {
        self.marker().render_token()
    }

    #[must_use]
    pub fn mark_comment(&self, body: &str) -> String {
        self.marker().append_to_comment(body)
    }

    #[must_use]
    pub fn pr_merge_command(
        &self,
        repository: RepositoryId,
        pull_request: PullRequestNumber,
        head_sha: CommitSha,
        method: Option<MergeMethod>,
        body: Option<&str>,
    ) -> MarkedPullRequestMerge {
        MarkedPullRequestMerge::new(
            repository,
            pull_request,
            head_sha,
            method,
            body,
            self.marker(),
        )
    }
}

#[derive(Debug, Clone)]
pub struct ClaimStore {
    paths: StatePaths,
}

impl ClaimStore {
    #[must_use]
    pub const fn new(paths: StatePaths) -> Self {
        Self { paths }
    }

    #[must_use]
    pub fn from_store(store: &StateStore) -> Self {
        Self::new(store.paths().clone())
    }

    #[must_use]
    pub const fn paths(&self) -> &StatePaths {
        &self.paths
    }

    /// Exclusively creates `claims/<decision-id>` with the default 20-minute lease duration.
    ///
    /// # Errors
    /// Returns [`ClaimError`] on clock, validation, or filesystem errors.
    pub fn try_acquire(
        &self,
        decision_id: &DecisionId,
        claim_number: ClaimNumber,
        execution_id: &ExecutionId,
        clock: &impl Clock,
    ) -> Result<ClaimAcquisition, ClaimError> {
        self.try_acquire_with_ttl(
            decision_id,
            claim_number,
            execution_id,
            DEFAULT_LEASE_DURATION,
            clock,
        )
    }

    /// Exclusively creates `claims/<decision-id>` with an explicit lease TTL via a synced
    /// temporary file and an atomic `hard_link` that fails when the target already exists.
    ///
    /// # Errors
    /// Returns [`ClaimError`] on invalid TTL, clock, validation, or filesystem errors.
    pub fn try_acquire_with_ttl(
        &self,
        decision_id: &DecisionId,
        claim_number: ClaimNumber,
        execution_id: &ExecutionId,
        ttl: Duration,
        clock: &impl Clock,
    ) -> Result<ClaimAcquisition, ClaimError> {
        if ttl.is_zero() {
            return Err(ClaimError::InvalidField {
                field: "ttl",
                reason: "lease duration must be strictly positive",
            });
        }

        if let Some(handled) = read_handled_record(&self.paths, decision_id)? {
            return Ok(ClaimAcquisition::AlreadyHandled(handled));
        }

        create_dir_all_checked(self.paths.claims_dir())?;
        let claim_path = self.paths.claim_path(decision_id);

        for _ in 0..MAX_ACQUIRE_RACE_RETRIES {
            let now = clock.now()?;
            let expires_at = add_duration(&now, ttl)?;
            let lease = ClaimLease::new(ClaimLeaseInput {
                decision_id: decision_id.clone(),
                claim_number,
                execution_id: execution_id.clone(),
                claimed_at: now.clone(),
                expires_at,
            })?;

            let payload = serialize_pretty_json(&lease, &claim_path)?;
            let temp_path =
                write_synced_temp_file(self.paths.claims_dir(), CLAIM_TEMP_PREFIX, &payload)?;
            let link_result = fs::hard_link(&temp_path, &claim_path);
            let cleanup_result = remove_file_if_present(&temp_path);

            match link_result {
                Ok(()) => {
                    cleanup_result?;
                    sync_dir(self.paths.claims_dir())?;
                    return Ok(ClaimAcquisition::Acquired(lease));
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    cleanup_result?;
                    if let Some(existing) = self.read_lease(decision_id)? {
                        let is_expired = existing.is_expired_at(&now);
                        return Ok(ClaimAcquisition::AlreadyClaimed {
                            existing,
                            is_expired,
                        });
                    }
                    if let Some(handled) = read_handled_record(&self.paths, decision_id)? {
                        return Ok(ClaimAcquisition::AlreadyHandled(handled));
                    }
                }
                Err(source) => {
                    let _ = cleanup_result;
                    return Err(io_err("link exclusive claim file", &claim_path, source));
                }
            }
        }

        Err(io_err(
            "link exclusive claim file",
            &claim_path,
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "concurrent claim contention prevented acquisition",
            ),
        ))
    }

    /// Exclusively acquires the next strictly increasing claim lease for a `sent` decision.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if the decision is not claimable or filesystem operations fail.
    pub fn try_acquire_for_decision(
        &self,
        decision: &DecisionRecord,
        execution_id: &ExecutionId,
        clock: &impl Clock,
    ) -> Result<ClaimAcquisition, ClaimError> {
        match decision.status() {
            DecisionStatus::Sent => {
                let next_claim = ClaimNumber::next_after(decision.last_claim_number())?;
                self.try_acquire(decision.id(), next_claim, execution_id, clock)
            }
            DecisionStatus::Claimed => {
                if let Some(existing) = self.read_lease(decision.id())? {
                    let now = clock.now()?;
                    return Ok(ClaimAcquisition::AlreadyClaimed {
                        is_expired: existing.is_expired_at(&now),
                        existing,
                    });
                }
                Err(ClaimError::DecisionNotClaimable {
                    decision_id: decision.id().clone(),
                    status: decision.status(),
                })
            }
            DecisionStatus::Handled => {
                if let Some(handled) = read_handled_record(&self.paths, decision.id())? {
                    return Ok(ClaimAcquisition::AlreadyHandled(handled));
                }
                Err(ClaimError::AlreadyHandled {
                    decision_id: decision.id().clone(),
                })
            }
            DecisionStatus::Pending | DecisionStatus::Obsolete => {
                Err(ClaimError::DecisionNotClaimable {
                    decision_id: decision.id().clone(),
                    status: decision.status(),
                })
            }
        }
    }

    /// Reads and validates `claims/<decision-id>` if present.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if the file cannot be read, contains invalid JSON, or fails
    /// integrity checks.
    pub fn read_lease(&self, decision_id: &DecisionId) -> Result<Option<ClaimLease>, ClaimError> {
        let path = self.paths.claim_path(decision_id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(io_err("read claim file", &path, source)),
        };
        let lease: ClaimLease =
            serde_json::from_slice(&bytes).map_err(|source| ClaimError::InvalidJson {
                path: path.display().to_string(),
                source,
            })?;
        if lease.decision_id() != decision_id {
            return Err(ClaimError::LeaseIntegrityMismatch {
                decision_id: decision_id.clone(),
                reason: "claim file decision_id does not match filename",
            });
        }
        Ok(Some(lease))
    }

    /// Lists all decision IDs that currently have a lease file under `claims/`, sorted.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if reading `claims/` fails or contains an invalid entry.
    pub fn list_claim_ids(&self) -> Result<Vec<DecisionId>, ClaimError> {
        let dir = self.paths.claims_dir();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(io_err("read claims directory", dir, source)),
        };

        let mut ids = Vec::new();
        for entry_res in entries {
            let entry = entry_res.map_err(|source| io_err("read claims entry", dir, source))?;
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                return Err(ClaimError::InvalidField {
                    field: "claim_entry",
                    reason: "non-UTF-8 filename in claims directory",
                });
            };
            if name_str.starts_with('.') {
                continue;
            }
            ids.push(DecisionId::parse(name_str)?);
        }
        ids.sort();
        Ok(ids)
    }

    /// Verifies that `token` currently owns an active, unexpired lease for its decision.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if the decision is already handled, the lease is missing/expired,
    /// the claim number is stale/mismatched, or the execution ID differs.
    pub fn verify_claim(
        &self,
        token: &ClaimToken,
        clock: &impl Clock,
    ) -> Result<ClaimLease, ClaimError> {
        let now = clock.now()?;
        self.verify_claim_at(token, &now)
    }

    fn verify_claim_at(
        &self,
        token: &ClaimToken,
        now: &crate::state::Timestamp,
    ) -> Result<ClaimLease, ClaimError> {
        let decision_id = token.decision_id();
        if read_handled_record(&self.paths, decision_id)?.is_some() {
            return Err(ClaimError::AlreadyHandled {
                decision_id: decision_id.clone(),
            });
        }
        let Some(lease) = self.read_lease(decision_id)? else {
            return Err(ClaimError::LeaseNotFound {
                decision_id: decision_id.clone(),
            });
        };
        check_lease_ownership(&lease, token)?;
        if lease.is_expired_at(now) {
            return Err(ClaimError::LeaseExpired {
                decision_id: decision_id.clone(),
                claim_number: lease.claim_number(),
                expires_at: lease.expires_at().clone(),
                now: now.clone(),
            });
        }
        Ok(lease)
    }

    /// Runs `action` only if `token` holds the active, unexpired lease at `clock.now()`.
    ///
    /// # Errors
    /// Returns [`GuardedActionError::Claim`] without invoking `action` if the claim check fails,
    /// or [`GuardedActionError::Action`] if `action` itself fails.
    pub fn execute_guarded<T, E, F>(
        &self,
        token: &ClaimToken,
        clock: &impl Clock,
        action: F,
    ) -> Result<T, GuardedActionError<E>>
    where
        F: FnOnce(&AuthorizedClaim) -> Result<T, E>,
    {
        let lease = self
            .verify_claim(token, clock)
            .map_err(GuardedActionError::Claim)?;
        let authorized = AuthorizedClaim::new(lease);
        action(&authorized).map_err(GuardedActionError::Action)
    }

    /// Extends an active lease held by `token` by the default 20-minute TTL from `clock.now()`.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if `token` is no longer the active, unexpired holder.
    pub fn renew_lease(
        &self,
        token: &ClaimToken,
        clock: &impl Clock,
    ) -> Result<ClaimLease, ClaimError> {
        self.renew_lease_with_ttl(token, DEFAULT_LEASE_DURATION, clock)
    }

    /// Extends an active lease held by `token` by `ttl` from `clock.now()`.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if `ttl` is zero or `token` is no longer the active holder.
    pub fn renew_lease_with_ttl(
        &self,
        token: &ClaimToken,
        ttl: Duration,
        clock: &impl Clock,
    ) -> Result<ClaimLease, ClaimError> {
        if ttl.is_zero() {
            return Err(ClaimError::InvalidField {
                field: "ttl",
                reason: "lease renewal duration must be strictly positive",
            });
        }
        let _ops_lock = acquire_ops_lock(&self.paths)?;
        let now = clock.now()?;
        let lease = self.verify_claim_at(token, &now)?;
        let candidate_expiry = add_duration(&now, ttl)?;
        let next_expiry = if candidate_expiry > *lease.expires_at() {
            candidate_expiry
        } else {
            lease.expires_at().clone()
        };
        let renewed = lease.renewed(next_expiry)?;

        let claim_path = self.paths.claim_path(token.decision_id());
        let payload = serialize_pretty_json(&renewed, &claim_path)?;

        let temp_path =
            write_synced_temp_file(self.paths.claims_dir(), CLAIM_TEMP_PREFIX, &payload)?;
        rename_and_sync_dir(&temp_path, &claim_path)?;
        Ok(renewed)
    }

    /// Atomically records `handled/<decision-id>` and releases the active lease held by `token`.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if `token` is stale, expired, mismatched, or persistence fails.
    pub fn complete_lease(
        &self,
        token: &ClaimToken,
        summary: Option<NonEmptyText>,
        clock: &impl Clock,
    ) -> Result<HandledRecord, ClaimError> {
        let _ops_lock = acquire_ops_lock(&self.paths)?;
        let now = clock.now()?;
        let lease = self.verify_claim_at(token, &now)?;

        let record = HandledRecord::new(
            lease.decision_id().clone(),
            now,
            Some(lease.claim_number().as_non_zero()),
            summary,
        );
        write_handled_record_exclusive(&self.paths, &record)?;

        let claim_path = self.paths.claim_path(lease.decision_id());
        remove_file_if_present(&claim_path)?;
        sync_dir(self.paths.claims_dir())?;
        Ok(record)
    }

    /// Releases `claims/<decision-id>` only if `token` still matches the lease on disk.
    ///
    /// # Errors
    /// Returns [`ClaimError`] if the lease is absent or owned by a different claim/execution.
    pub fn release_lease(&self, token: &ClaimToken) -> Result<(), ClaimError> {
        let _ops_lock = acquire_ops_lock(&self.paths)?;
        let decision_id = token.decision_id();
        let Some(lease) = self.read_lease(decision_id)? else {
            return Err(ClaimError::LeaseNotFound {
                decision_id: decision_id.clone(),
            });
        };
        check_lease_ownership(&lease, token)?;

        let claim_path = self.paths.claim_path(decision_id);
        remove_file_if_present(&claim_path)?;
        sync_dir(self.paths.claims_dir())?;
        Ok(())
    }

    pub(crate) fn remove_matching_lease(&self, expected: &ClaimLease) -> Result<bool, ClaimError> {
        let _ops_lock = acquire_ops_lock(&self.paths)?;
        let decision_id = expected.decision_id();
        let Some(current) = self.read_lease(decision_id)? else {
            return Ok(false);
        };
        if current != *expected {
            return Err(ClaimError::LeaseIntegrityMismatch {
                decision_id: decision_id.clone(),
                reason: "claim file changed concurrently during recovery",
            });
        }
        let claim_path = self.paths.claim_path(decision_id);
        remove_file_if_present(&claim_path)?;
        sync_dir(self.paths.claims_dir())?;
        Ok(true)
    }

    pub(crate) fn remove_lease_if_handled(
        &self,
        decision_id: &DecisionId,
    ) -> Result<bool, ClaimError> {
        let _ops_lock = acquire_ops_lock(&self.paths)?;
        if read_handled_record(&self.paths, decision_id)?.is_none() {
            return Ok(false);
        }
        let claim_path = self.paths.claim_path(decision_id);
        match fs::remove_file(&claim_path) {
            Ok(()) => {
                sync_dir(self.paths.claims_dir())?;
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(io_err("remove claim file", &claim_path, source)),
        }
    }
}

struct ClaimOpsLock {
    file: File,
}

impl Drop for ClaimOpsLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_ops_lock(paths: &StatePaths) -> Result<ClaimOpsLock, ClaimError> {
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

fn check_lease_ownership(lease: &ClaimLease, token: &ClaimToken) -> Result<(), ClaimError> {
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

fn write_handled_record_exclusive(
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

fn serialize_pretty_json<T: serde::Serialize>(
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

fn io_err(operation: &'static str, path: &Path, source: io::Error) -> ClaimError {
    ClaimError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
}

fn create_dir_all_checked(path: &Path) -> Result<(), ClaimError> {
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

fn write_synced_temp_file(dir: &Path, prefix: &str, payload: &[u8]) -> Result<PathBuf, ClaimError> {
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

fn rename_and_sync_dir(temp_path: &Path, target_path: &Path) -> Result<(), ClaimError> {
    if let Err(source) = fs::rename(temp_path, target_path) {
        let _ = fs::remove_file(temp_path);
        return Err(io_err("rename temp file into place", target_path, source));
    }
    if let Some(parent) = target_path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

fn remove_file_if_present(path: &Path) -> Result<(), ClaimError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_err("remove file", path, source)),
    }
}

fn sync_dir(dir: &Path) -> Result<(), ClaimError> {
    let handle = File::open(dir).map_err(|source| io_err("open directory", dir, source))?;
    handle
        .sync_all()
        .map_err(|source| io_err("sync directory", dir, source))
}
