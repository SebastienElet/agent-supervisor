use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::CommitSha;

use super::SystemGitAdapter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowupPublicationCheck {
    Verified,
    Ambiguous,
    NotDelivered,
}

pub(super) fn verify_followup_publication(
    adapter: &SystemGitAdapter,
    path: &Path,
    reviewed_head: &CommitSha,
    head: &CommitSha,
    destination: &str,
    merge_hash: &str,
    pr_head_hash: Option<&str>,
) -> Result<FollowupPublicationCheck, String> {
    if !CommitSha::is_abbreviated(merge_hash) && CommitSha::parse(merge_hash).is_err() {
        return Err("followup_merge_commit_unavailable".to_owned());
    }
    let merge = resolve_commit_prefix(adapter, path, merge_hash)
        .ok_or_else(|| "followup_merge_commit_unavailable".to_owned())?;
    let destination_ref = format!("refs/remotes/origin/{destination}");
    let destination_head = adapter
        .read(path, &["show-ref", "--hash", "--verify", &destination_ref])
        .map_err(|_| "followup_destination_unverified".to_owned())?;
    let destination_head = CommitSha::parse(destination_head.trim())
        .map_err(|_| "followup_destination_unverified".to_owned())?;
    if !is_ancestor(adapter, path, merge.as_str(), destination_head.as_str())? {
        return Err("followup_merge_not_on_destination".to_owned());
    }

    if is_ancestor(adapter, path, head.as_str(), merge.as_str())? {
        return Ok(FollowupPublicationCheck::Verified);
    }
    if let Some(pr_head) = pr_head_hash
        && (CommitSha::is_abbreviated(pr_head) || CommitSha::parse(pr_head).is_ok())
        && let Some(resolved_pr_head) = resolve_commit_prefix(adapter, path, pr_head)
        && is_ancestor(adapter, path, head.as_str(), resolved_pr_head.as_str())?
    {
        return Ok(FollowupPublicationCheck::Verified);
    }

    if head == reviewed_head || !is_ancestor(adapter, path, reviewed_head.as_str(), head.as_str())?
    {
        return Err("followup_reviewed_head_not_ancestor".to_owned());
    }
    let local_raw = diff_name_only(adapter, path, reviewed_head.as_str(), head.as_str())
        .map_err(|_| "followup_local_delta_unverified".to_owned())?;
    if local_raw.is_empty() || !local_raw.ends_with('\0') {
        return Err("followup_local_delta_unverified".to_owned());
    }
    let local_paths: Vec<&str> = local_raw.split_terminator('\0').collect();

    let parents = adapter.read(
        path,
        &[
            "--no-replace-objects",
            "rev-list",
            "--parents",
            "-n",
            "1",
            merge.as_str(),
        ],
    )?;
    let mut fields = parents.split_whitespace();
    let _self_sha = fields.next();
    let Some(first_parent) = fields.next() else {
        return Err("followup_merge_parent_unverified".to_owned());
    };
    let merge_raw = diff_name_only(adapter, path, first_parent, merge.as_str())
        .map_err(|_| "followup_comparison_failed".to_owned())?;
    let merge_paths: BTreeSet<&str> = merge_raw.split_terminator('\0').collect();

    let overlap = local_paths
        .iter()
        .filter(|path| merge_paths.contains(*path))
        .count();
    if overlap == 0 {
        return Ok(FollowupPublicationCheck::NotDelivered);
    }
    if overlap < local_paths.len() {
        return Ok(FollowupPublicationCheck::Ambiguous);
    }

    let mut args = vec![
        "--no-replace-objects",
        "--literal-pathspecs",
        "diff",
        "--quiet",
        "--no-ext-diff",
        "--ignore-submodules=none",
        head.as_str(),
        merge.as_str(),
        "--",
    ];
    args.extend(local_paths);
    let comparison = adapter.git(path, &args)?;
    match (comparison.exit_code, comparison.stderr.is_empty()) {
        (Some(0), true) => Ok(FollowupPublicationCheck::Verified),
        (Some(1), true) => Ok(FollowupPublicationCheck::Ambiguous),
        _ => Err("followup_comparison_failed".to_owned()),
    }
}

fn resolve_commit_prefix(adapter: &SystemGitAdapter, path: &Path, hash: &str) -> Option<CommitSha> {
    let resolved = adapter
        .read(
            path,
            &[
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                &format!("{hash}^{{commit}}"),
            ],
        )
        .ok()?;
    let sha = CommitSha::parse(resolved.trim()).ok()?;
    sha.as_str().starts_with(hash).then_some(sha)
}

pub(super) fn is_ancestor(
    adapter: &SystemGitAdapter,
    path: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, String> {
    let output = adapter.git(
        path,
        &[
            "--no-replace-objects",
            "merge-base",
            "--is-ancestor",
            ancestor,
            descendant,
        ],
    )?;
    match (output.exit_code, output.stderr.is_empty()) {
        (Some(0), true) => Ok(true),
        (Some(1), true) => Ok(false),
        _ => Err("git_inspection_failed".to_owned()),
    }
}

fn diff_name_only(
    adapter: &SystemGitAdapter,
    path: &Path,
    from: &str,
    to: &str,
) -> Result<String, String> {
    adapter.read(
        path,
        &[
            "--no-replace-objects",
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--ignore-submodules=none",
            from,
            to,
            "--",
        ],
    )
}
