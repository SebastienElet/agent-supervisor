use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::herdr::ActiveWorktree;

use super::{
    CoverageGap, CoverageGapKind, InspectedWorktree, WorktreeOverlapConfig, WorktreeRef,
    cache::{WorktreeFingerprint, WorktreeSummaryCache, sha256_hex},
    diff::{git_read, summarize_worktree},
    parse::{StatusSummary, parse_status},
};

const MAX_FINGERPRINT_BYTES: usize = 512 * 1024;

pub(super) enum InspectOutcome {
    DuplicateCheckout,
    Inspected {
        inspected: InspectedWorktree,
        cache_hit: bool,
    },
    Gap(CoverageGap),
}

struct WorktreeContext {
    checkout: PathBuf,
    repo_key: String,
    repository: String,
    base_ref: String,
    upstream_tip: String,
    head_oid: String,
    merge_base_oid: String,
    cache_key: String,
    reference: WorktreeRef,
}

enum ContextStop {
    DuplicateCheckout,
    Gap(CoverageGap),
}

pub(super) fn inspect_one(
    worktree: &ActiveWorktree,
    config: &WorktreeOverlapConfig,
    cache: &mut WorktreeSummaryCache,
    now: &Timestamp,
    timeout: Duration,
    seen_checkouts: &mut BTreeSet<PathBuf>,
) -> InspectOutcome {
    let context = match resolve_context(worktree, config, timeout, seen_checkouts) {
        Ok(context) => context,
        Err(ContextStop::DuplicateCheckout) => return InspectOutcome::DuplicateCheckout,
        Err(ContextStop::Gap(gap)) => return InspectOutcome::Gap(gap),
    };
    let Ok(status) = read_status(&context.checkout, timeout) else {
        return unreadable_gap(
            context.reference.workspace_id,
            Some(context.repository),
            "git_status_failed",
        );
    };

    let fingerprint =
        compute_working_state_digest(&context.checkout, &status, timeout).map(|digest| {
            WorktreeFingerprint {
                base_ref: context.base_ref.clone(),
                upstream_tip: context.upstream_tip.clone(),
                head_oid: context.head_oid.clone(),
                merge_base_oid: context.merge_base_oid.clone(),
                working_state_digest: digest,
                max_paths_per_worktree: config.max_paths_per_worktree,
                max_hunks_per_file: config.max_hunks_per_file,
            }
        });

    if let Some(fingerprint) = &fingerprint
        && let Some(summary) = cache.lookup(&context.cache_key, fingerprint, now)
    {
        return InspectOutcome::Inspected {
            inspected: InspectedWorktree {
                repo_key: context.repo_key,
                repository: context.repository,
                base_ref: context.base_ref,
                reference: context.reference,
                summary,
            },
            cache_hit: true,
        };
    }

    let summary = match summarize_worktree(
        &context.checkout,
        &context.merge_base_oid,
        &status,
        config,
        timeout,
    ) {
        Ok(summary) => summary,
        Err(reason) => {
            return unreadable_gap(
                context.reference.workspace_id,
                Some(context.repository),
                reason,
            );
        }
    };

    if let Some(fingerprint) = fingerprint {
        cache.insert(context.cache_key, fingerprint, summary.clone(), now.clone());
    }

    InspectOutcome::Inspected {
        inspected: InspectedWorktree {
            repo_key: context.repo_key,
            repository: context.repository,
            base_ref: context.base_ref,
            reference: context.reference,
            summary,
        },
        cache_hit: false,
    }
}

fn resolve_context(
    worktree: &ActiveWorktree,
    config: &WorktreeOverlapConfig,
    timeout: Duration,
    seen_checkouts: &mut BTreeSet<PathBuf>,
) -> Result<WorktreeContext, ContextStop> {
    let workspace_id = worktree.workspace_id.to_string();
    let repo_hint = worktree.repository.as_ref().map(ToString::to_string);

    let (checkout, common_dir) = resolve_checkout_dirs(
        &worktree.checkout_path,
        &workspace_id,
        repo_hint.as_ref(),
        timeout,
        seen_checkouts,
    )?;

    let repository = repo_hint
        .or_else(|| resolve_repository_label(&checkout, &common_dir, timeout))
        .unwrap_or_else(|| "repository".to_owned());
    let repo_key = sha256_hex(common_dir.to_string_lossy().as_bytes());

    let Some((base_ref, upstream_tip)) = resolve_base_ref(&checkout, &config.base_refs, timeout)
    else {
        return Err(missing_base_stop(
            workspace_id,
            repository,
            "base_ref_not_found",
        ));
    };

    let Ok(head_oid) = git_read(
        &checkout,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        timeout,
    ) else {
        return Err(missing_base_stop(
            workspace_id,
            repository,
            "head_commit_missing",
        ));
    };
    let head_oid = head_oid.trim().to_owned();

    let Ok(merge_base_oid) = git_read(
        &checkout,
        &["merge-base", &upstream_tip, &head_oid],
        timeout,
    ) else {
        return Err(missing_base_stop(
            workspace_id,
            repository,
            "no_common_ancestor",
        ));
    };
    let merge_base_oid = merge_base_oid.trim().to_owned();

    let branch = git_read(
        &checkout,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        timeout,
    )
    .ok()
    .map(|value| value.trim().to_owned())
    .filter(|value| !value.is_empty());

    let cache_key = sha256_hex(
        format!(
            "{}\0{}",
            common_dir.to_string_lossy(),
            checkout.to_string_lossy()
        )
        .as_bytes(),
    );

    Ok(WorktreeContext {
        checkout,
        repo_key,
        repository,
        base_ref,
        upstream_tip,
        head_oid,
        merge_base_oid,
        cache_key,
        reference: WorktreeRef {
            workspace_id,
            branch,
            issue_key: worktree.issue_key.as_ref().map(ToString::to_string),
        },
    })
}

fn resolve_checkout_dirs(
    checkout_path: &Path,
    workspace_id: &str,
    repo_hint: Option<&String>,
    timeout: Duration,
    seen_checkouts: &mut BTreeSet<PathBuf>,
) -> Result<(PathBuf, PathBuf), ContextStop> {
    let Ok(checkout) = fs::canonicalize(checkout_path) else {
        return Err(unreadable_stop(
            workspace_id.to_owned(),
            repo_hint.cloned(),
            "checkout_unreadable",
        ));
    };
    if !checkout.is_dir() {
        return Err(unreadable_stop(
            workspace_id.to_owned(),
            repo_hint.cloned(),
            "checkout_not_directory",
        ));
    }
    if !seen_checkouts.insert(checkout.clone()) {
        return Err(ContextStop::DuplicateCheckout);
    }
    let Ok(common_dir_raw) = git_read(
        &checkout,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        timeout,
    ) else {
        return Err(unreadable_stop(
            workspace_id.to_owned(),
            repo_hint.cloned(),
            "git_repository_unreadable",
        ));
    };
    let Ok(common_dir) = fs::canonicalize(common_dir_raw.trim()) else {
        return Err(unreadable_stop(
            workspace_id.to_owned(),
            repo_hint.cloned(),
            "git_common_dir_unreadable",
        ));
    };
    Ok((checkout, common_dir))
}

fn unreadable_stop(
    workspace_id: String,
    repository: Option<String>,
    reason: &'static str,
) -> ContextStop {
    ContextStop::Gap(CoverageGap {
        workspace_id,
        repository,
        kind: CoverageGapKind::UnreadableWorktree,
        reason: reason.to_owned(),
    })
}

fn unreadable_gap(
    workspace_id: String,
    repository: Option<String>,
    reason: &'static str,
) -> InspectOutcome {
    InspectOutcome::Gap(CoverageGap {
        workspace_id,
        repository,
        kind: CoverageGapKind::UnreadableWorktree,
        reason: reason.to_owned(),
    })
}

fn missing_base_stop(
    workspace_id: String,
    repository: String,
    reason: &'static str,
) -> ContextStop {
    ContextStop::Gap(CoverageGap {
        workspace_id,
        repository: Some(repository),
        kind: CoverageGapKind::MissingBase,
        reason: reason.to_owned(),
    })
}

fn resolve_repository_label(
    checkout: &Path,
    common_dir: &Path,
    timeout: Duration,
) -> Option<String> {
    if let Ok(remote) = git_read(
        checkout,
        &["config", "--local", "--get", "remote.origin.url"],
        timeout,
    ) {
        let remote = remote.trim();
        let slug = remote
            .strip_prefix("git@github.com:")
            .or_else(|| remote.strip_prefix("https://github.com/"))
            .or_else(|| remote.strip_prefix("ssh://git@github.com/"))
            .map(|repo| repo.strip_suffix(".git").unwrap_or(repo));
        if let Some(slug) = slug.filter(|slug| !slug.is_empty()) {
            return Some(slug.to_owned());
        }
    }
    common_dir
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

fn resolve_base_ref(
    checkout: &Path,
    base_refs: &[String],
    timeout: Duration,
) -> Option<(String, String)> {
    for candidate in base_refs {
        let spec = format!("{candidate}^{{commit}}");
        if let Ok(output) = git_read(
            checkout,
            &["rev-parse", "--verify", "--quiet", &spec],
            timeout,
        ) {
            let oid = output.trim();
            if !oid.is_empty() {
                return Some((candidate.clone(), oid.to_owned()));
            }
        }
    }
    None
}

fn read_status(checkout: &Path, timeout: Duration) -> Result<StatusSummary, &'static str> {
    let raw = git_read(
        checkout,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        timeout,
    )?;
    Ok(parse_status(raw))
}

fn compute_working_state_digest(
    checkout: &Path,
    status: &StatusSummary,
    timeout: Duration,
) -> Option<String> {
    if status.raw.is_empty() {
        return Some("clean".to_owned());
    }
    let mut buffer = Vec::new();
    buffer.extend_from_slice(status.raw.as_bytes());
    buffer.push(0);

    if let Ok(index_raw) = git_read(
        checkout,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        timeout,
    ) {
        let index_path = Path::new(index_raw.trim());
        if let Ok(meta) = fs::metadata(index_path) {
            if usize::try_from(meta.len()).unwrap_or(usize::MAX) > MAX_FINGERPRINT_BYTES {
                return None;
            }
            if let Ok(bytes) = fs::read(index_path) {
                buffer.extend_from_slice(&bytes);
                buffer.push(0);
            }
        }
    }

    let mut remaining = MAX_FINGERPRINT_BYTES;
    for rel_path in status
        .dirty_paths
        .iter()
        .chain(status.untracked_paths.iter())
    {
        buffer.extend_from_slice(rel_path.as_bytes());
        buffer.push(0);
        let full = checkout.join(rel_path);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if let Ok(target) = fs::read_link(&full) {
                    buffer.extend_from_slice(target.to_string_lossy().as_bytes());
                }
            }
            Ok(meta) if meta.is_file() => {
                let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
                if len > remaining {
                    return None;
                }
                let bytes = fs::read(&full).ok()?;
                remaining = remaining.saturating_sub(bytes.len());
                buffer.extend_from_slice(&bytes);
            }
            Ok(_) => buffer.extend_from_slice(b"non-file"),
            Err(_) => buffer.extend_from_slice(b"missing"),
        }
        buffer.push(0);
    }

    Some(sha256_hex(&buffer))
}
