use std::{collections::BTreeSet, fmt::Write as _, fs, path::Path, time::Duration};

use agent_supervisor_domain::sha256;
use agent_supervisor_process::git::{GitDiffReadPort, SystemGitAdapter};

const MAX_FINGERPRINT_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeDiffSnapshot {
    pub head_oid: String,
    pub diff_fingerprint: String,
}

/// Reads `HEAD` and computes a content-addressed, redacted SHA-256 diff fingerprint for `checkout`
/// using strictly read-only Git commands (`--no-optional-locks`).
///
/// Never retains file paths, checkout paths, or patch contents.
///
/// # Errors
/// Returns a machine-readable diagnostic reason if the checkout cannot be read or exceeds bounds.
pub fn read_worktree_diff_snapshot(
    checkout: &Path,
    timeout: Duration,
) -> Result<WorktreeDiffSnapshot, &'static str> {
    let canonical = fs::canonicalize(checkout).map_err(|_| "checkout_unreadable")?;
    if !canonical.is_dir() {
        return Err("checkout_not_directory");
    }

    let git = SystemGitAdapter { timeout };
    let head_raw = git.read(&canonical, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let head_oid = head_raw.trim().to_owned();
    if head_oid.is_empty() {
        return Err("head_commit_missing");
    }

    let status_raw = git.read(
        &canonical,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;

    let mut buffer = Vec::new();
    buffer.extend_from_slice(b"diff-v1\0");
    buffer.extend_from_slice(head_oid.as_bytes());
    buffer.push(0);

    if status_raw.is_empty() {
        buffer.extend_from_slice(b"clean");
        return Ok(WorktreeDiffSnapshot {
            head_oid,
            diff_fingerprint: sha256_hex(&buffer),
        });
    }

    buffer.extend_from_slice(status_raw.as_bytes());
    buffer.push(0);

    let staged_raw = git.read(
        &canonical,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--raw",
            "--cached",
            "-z",
            "HEAD",
            "--",
        ],
    )?;
    buffer.extend_from_slice(staged_raw.as_bytes());
    buffer.push(0);

    let working_paths = extract_working_tree_paths(&status_raw);
    let mut remaining = MAX_FINGERPRINT_BYTES;
    for rel_path in working_paths {
        buffer.extend_from_slice(rel_path.as_bytes());
        buffer.push(0);
        let full_path = canonical.join(rel_path);
        match fs::symlink_metadata(&full_path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                buffer.extend_from_slice(b"symlink\0");
                if let Ok(target) = fs::read_link(&full_path) {
                    buffer.extend_from_slice(target.to_string_lossy().as_bytes());
                }
            }
            Ok(meta) if meta.is_file() => {
                let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
                if len > remaining {
                    return Err("diff_fingerprint_bound_exceeded");
                }
                let bytes = fs::read(&full_path).map_err(|_| "working_file_unreadable")?;
                remaining = remaining.saturating_sub(bytes.len());
                buffer.extend_from_slice(b"file\0");
                buffer.extend_from_slice(&bytes);
            }
            Ok(_) => buffer.extend_from_slice(b"non-file"),
            Err(_) => buffer.extend_from_slice(b"missing"),
        }
        buffer.push(0);
    }

    Ok(WorktreeDiffSnapshot {
        head_oid,
        diff_fingerprint: sha256_hex(&buffer),
    })
}

fn extract_working_tree_paths(status_raw: &str) -> BTreeSet<&str> {
    let mut paths = BTreeSet::new();
    let mut entries = status_raw.split('\0').filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        let bytes = entry.as_bytes();
        let Some(&x) = bytes.first() else {
            continue;
        };
        let Some(&y) = bytes.get(1) else {
            continue;
        };
        let Some(path) = entry.get(3..) else {
            continue;
        };
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let _ = entries.next();
        }
        let is_untracked = x == b'?' && y == b'?';
        let is_unstaged = y != b' ' && y != b'?';
        if is_untracked || is_unstaged {
            paths.insert(path);
        }
    }
    paths
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
