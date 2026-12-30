use std::path::Path;

use agent_supervisor_domain::CommitSha;

use super::{SquashMergeEvidence, SystemGitAdapter};

pub(super) fn verify_squash_publication(
    adapter: &SystemGitAdapter,
    path: &Path,
    head: &CommitSha,
    evidence: SquashMergeEvidence<'_>,
) -> Result<(), String> {
    let merge_hash = evidence.merge_hash;
    if !CommitSha::is_abbreviated(merge_hash) && CommitSha::parse(merge_hash).is_err() {
        return Err("squash_commit_unavailable".to_owned());
    }
    let merge = adapter
        .read(
            path,
            &[
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                &format!("{merge_hash}^{{commit}}"),
            ],
        )
        .map_err(|_| "squash_commit_unavailable")?;
    let merge = CommitSha::parse(merge.trim()).map_err(|_| "squash_commit_unavailable")?;
    if !merge.as_str().starts_with(merge_hash) {
        return Err("squash_commit_unavailable".to_owned());
    }
    let destination = format!("refs/remotes/origin/{}", evidence.destination);
    let destination_head = adapter
        .read(path, &["show-ref", "--hash", "--verify", &destination])
        .map_err(|_| "squash_destination_unverified")?;
    let destination_head =
        CommitSha::parse(destination_head.trim()).map_err(|_| "squash_destination_unverified")?;
    let ancestor = adapter.git(
        path,
        &[
            "--no-replace-objects",
            "merge-base",
            "--is-ancestor",
            merge.as_str(),
            destination_head.as_str(),
        ],
    )?;
    if ancestor.exit_code != Some(0) || !ancestor.stderr.is_empty() {
        return Err("squash_not_on_destination".to_owned());
    }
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
    let fields: Vec<_> = parents.split_whitespace().collect();
    let [_, parent, ..] = fields.as_slice() else {
        return Err("squash_parent_unverified".to_owned());
    };
    if is_local_ancestor(adapter, path, head, evidence.source_head)? {
        return Ok(());
    }
    if (head != &merge && is_local_ancestor(adapter, path, &merge, head)?)
        || (head != evidence.source_head
            && is_local_ancestor(adapter, path, evidence.source_head, head)?)
    {
        return Err("squash_local_changes_unpublished".to_owned());
    }
    if verify_squash_paths(adapter, path, head, parent, &merge).is_ok() {
        return Ok(());
    }
    verify_local_commits_predate_merge(adapter, path, head, &destination_head, &merge)
}

fn commit_exists_locally(
    adapter: &SystemGitAdapter,
    path: &Path,
    sha: &CommitSha,
) -> Result<bool, String> {
    let resolved = adapter.git(
        path,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{sha}^{{commit}}"),
        ],
    )?;
    Ok(resolved.exit_code == Some(0)
        && resolved.stderr.is_empty()
        && CommitSha::parse(resolved.stdout.trim()).ok().as_ref() == Some(sha))
}

fn is_local_ancestor(
    adapter: &SystemGitAdapter,
    path: &Path,
    ancestor: &CommitSha,
    descendant: &CommitSha,
) -> Result<bool, String> {
    if !commit_exists_locally(adapter, path, ancestor)?
        || !commit_exists_locally(adapter, path, descendant)?
    {
        return Ok(false);
    }
    let check = adapter.git(
        path,
        &[
            "--no-replace-objects",
            "merge-base",
            "--is-ancestor",
            ancestor.as_str(),
            descendant.as_str(),
        ],
    )?;
    match (check.exit_code, check.stderr.is_empty()) {
        (Some(0), true) => Ok(true),
        (Some(1), true) => Ok(false),
        _ => Err("squash_comparison_failed".to_owned()),
    }
}

fn verify_squash_paths(
    adapter: &SystemGitAdapter,
    path: &Path,
    head: &CommitSha,
    parent: &str,
    merge: &CommitSha,
) -> Result<(), String> {
    let bases = adapter.read(
        path,
        &[
            "--no-replace-objects",
            "merge-base",
            "--all",
            head.as_str(),
            parent,
        ],
    )?;
    let base = CommitSha::parse(bases.trim()).map_err(|_| "squash_base_unverified")?;
    let paths = adapter.read(
        path,
        &[
            "--no-replace-objects",
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--ignore-submodules=none",
            base.as_str(),
            head.as_str(),
            "--",
        ],
    )?;
    if paths.is_empty() || !paths.ends_with('\0') {
        return Err("squash_local_delta_unverified".to_owned());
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
    args.extend(paths.split_terminator('\0'));
    let comparison = adapter.git(path, &args)?;
    match (comparison.exit_code, comparison.stderr.is_empty()) {
        (Some(0), true) => Ok(()),
        (Some(1), true) => Err("squash_local_changes_unpublished".to_owned()),
        _ => Err("squash_comparison_failed".to_owned()),
    }
}

fn verify_local_commits_predate_merge(
    adapter: &SystemGitAdapter,
    path: &Path,
    head: &CommitSha,
    destination_head: &CommitSha,
    merge: &CommitSha,
) -> Result<(), String> {
    let base = adapter.git(
        path,
        &[
            "--no-replace-objects",
            "merge-base",
            head.as_str(),
            destination_head.as_str(),
        ],
    )?;
    if base.exit_code != Some(0) || !base.stderr.is_empty() {
        return Err("squash_base_unverified".to_owned());
    }
    let merge_time = adapter
        .read(
            path,
            &[
                "--no-replace-objects",
                "show",
                "-s",
                "--format=%ct",
                merge.as_str(),
            ],
        )
        .map_err(|_| "squash_comparison_failed")?
        .trim()
        .parse::<i64>()
        .map_err(|_| "squash_comparison_failed")?;
    let local_times = adapter
        .read(
            path,
            &[
                "--no-replace-objects",
                "log",
                "--format=%ct %at",
                head.as_str(),
                "--not",
                destination_head.as_str(),
            ],
        )
        .map_err(|_| "squash_comparison_failed")?;
    for line in local_times.lines() {
        let mut fields = line.split_whitespace();
        let (Some(committer), Some(author), None) = (fields.next(), fields.next(), fields.next())
        else {
            return Err("squash_comparison_failed".to_owned());
        };
        let committer_ts = committer
            .parse::<i64>()
            .map_err(|_| "squash_comparison_failed")?;
        let author_ts = author
            .parse::<i64>()
            .map_err(|_| "squash_comparison_failed")?;
        if committer_ts >= merge_time || author_ts >= merge_time {
            return Err("squash_local_changes_unpublished".to_owned());
        }
    }
    Ok(())
}
