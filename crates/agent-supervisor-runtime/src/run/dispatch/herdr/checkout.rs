use std::path::Path;

use agent_supervisor_domain::{CommitSha, Forge};
use agent_supervisor_process::git::GitDispatchPort;

use crate::run::dispatch::recovery;

pub(in crate::run::dispatch) enum CheckoutAlignment {
    Aligned,
    RemoteHeadMoved(CommitSha),
    Unalignable(String),
}

pub(super) enum BaseCommitCheck {
    Available,
    Unavailable(String),
}

pub(in crate::run::dispatch) fn sanitize_reason_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.chars().any(char::is_control) {
        trimmed
            .chars()
            .flat_map(char::escape_default)
            .collect::<String>()
    } else {
        trimmed.to_owned()
    }
}

fn valid_branch_ref(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.contains("..")
        && !branch
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

pub(in crate::run::dispatch) fn verify_colliding_checkout(
    git_port: &dyn GitDispatchPort,
    path: &Path,
    forge: Forge,
    repository: &str,
    expected_branch: &str,
) -> Result<(), String> {
    let display = sanitize_reason_value(&path.to_string_lossy());
    let expected = sanitize_reason_value(expected_branch);
    let prefix = recovery::WORKTREE_COLLISION_PREFIX;
    if !path.is_absolute() || !path.is_dir() {
        return Err(format!(
            "{prefix}'{display}' is not an accessible checkout directory for {repository} ('{expected}'); resolve or remove it before relaunch"
        ));
    }
    let path_str = path.to_string_lossy();
    match git_port.repository_matches(&path_str, forge, repository) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "{prefix}'{display}' does not belong to {repository}; resolve or remove it before relaunch"
            ));
        }
        Err(_) => {
            return Err(format!(
                "{prefix}'{display}' repository could not be verified for {repository}; resolve or remove it before relaunch"
            ));
        }
    }
    let current = git_port.current_branch(&path_str).map_err(|_| {
        format!(
            "{prefix}'{display}' branch could not be verified (expected '{expected}'); resolve or remove it before relaunch"
        )
    })?;
    let trimmed = current.trim();
    if trimmed.is_empty() {
        Err(format!(
            "{prefix}'{display}' is on a detached HEAD instead of expected branch '{expected}'; resolve or remove it before relaunch"
        ))
    } else if trimmed != expected_branch || expected_branch.is_empty() {
        let actual = sanitize_reason_value(trimmed);
        Err(format!(
            "{prefix}'{display}' is on branch '{actual}' instead of expected branch '{expected}'; resolve or remove it before relaunch"
        ))
    } else {
        Ok(())
    }
}

fn verify_checkout_identity(
    git_port: &dyn GitDispatchPort,
    path: &Path,
    forge: Forge,
    repository: &str,
    expected_branch: &str,
    expected_head: &CommitSha,
) -> Result<CommitSha, String> {
    let display = sanitize_reason_value(&path.to_string_lossy());
    let expected = sanitize_reason_value(expected_branch);
    let prefix = recovery::STALE_CHECKOUT_PREFIX;
    if !path.is_absolute() {
        return Err(format!(
            "{prefix}'{display}' is not an absolute checkout path for {repository} ('{expected}'); inspect before relaunch"
        ));
    }
    let path_str = path.to_string_lossy();
    match git_port.repository_matches(&path_str, forge, repository) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "{prefix}'{display}' does not belong to {repository}; inspect before relaunch"
            ));
        }
        Err(_) => {
            return Err(format!(
                "{prefix}'{display}' repository could not be verified for {repository}; inspect before relaunch"
            ));
        }
    }
    let Ok(current) = git_port.current_branch(&path_str) else {
        return Err(format!(
            "{prefix}'{display}' branch could not be verified (expected '{expected}'); inspect before relaunch"
        ));
    };
    let trimmed = current.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "{prefix}'{display}' is on a detached HEAD instead of expected branch '{expected}'; inspect before relaunch"
        ));
    }
    if trimmed != expected_branch || expected_branch.is_empty() {
        let actual = sanitize_reason_value(trimmed);
        return Err(format!(
            "{prefix}'{display}' is on branch '{actual}' instead of expected branch '{expected}'; inspect before relaunch"
        ));
    }
    git_port.head_commit(&path_str).map_err(|_| {
        format!(
            "{prefix}'{display}' HEAD commit could not be verified against expected PR head '{expected_head}'; inspect before relaunch"
        )
    })
}

pub(in crate::run::dispatch) fn align_existing_checkout(
    git_port: &dyn GitDispatchPort,
    path: &Path,
    forge: Forge,
    repository: &str,
    expected_branch: &str,
    expected_head: &CommitSha,
) -> CheckoutAlignment {
    let local_head = match verify_checkout_identity(
        git_port,
        path,
        forge,
        repository,
        expected_branch,
        expected_head,
    ) {
        Ok(head) => head,
        Err(reason) => return CheckoutAlignment::Unalignable(reason),
    };
    if local_head == *expected_head {
        return CheckoutAlignment::Aligned;
    }
    fast_forward_clean_checkout(git_port, path, expected_branch, &local_head, expected_head)
}

fn fast_forward_clean_checkout(
    git_port: &dyn GitDispatchPort,
    path: &Path,
    expected_branch: &str,
    local_head: &CommitSha,
    expected_head: &CommitSha,
) -> CheckoutAlignment {
    let display = sanitize_reason_value(&path.to_string_lossy());
    let expected = sanitize_reason_value(expected_branch);
    let prefix = recovery::STALE_CHECKOUT_PREFIX;
    let path_str = path.to_string_lossy();
    match git_port.is_worktree_clean(&path_str) {
        Ok(true) => {}
        Ok(false) => {
            return CheckoutAlignment::Unalignable(format!(
                "{prefix}'{display}' at '{local_head}' has uncommitted local changes and cannot be fast-forwarded to '{expected_head}'; align or clean before relaunch"
            ));
        }
        Err(_) => {
            return CheckoutAlignment::Unalignable(format!(
                "{prefix}'{display}' cleanliness could not be verified before fast-forwarding '{local_head}' to '{expected_head}'; inspect before relaunch"
            ));
        }
    }
    if !valid_branch_ref(expected_branch) {
        return CheckoutAlignment::Unalignable(format!(
            "{prefix}'{display}' has invalid branch name '{expected}'; inspect before relaunch"
        ));
    }
    let refspec = format!("refs/heads/{expected_branch}");
    let fetch_head = match git_port.fetch_ref(path, &refspec) {
        Ok(head) => head,
        Err(err) => {
            return CheckoutAlignment::Unalignable(format!(
                "{prefix}'{display}' failed to fetch '{refspec}' for expected PR head '{expected_head}' ({}); inspect before relaunch",
                sanitize_reason_value(&err)
            ));
        }
    };
    if fetch_head != *expected_head {
        return CheckoutAlignment::RemoteHeadMoved(fetch_head);
    }
    match git_port.is_ancestor(&path_str, "HEAD", "FETCH_HEAD") {
        Ok(true) => {}
        Ok(false) => {
            return CheckoutAlignment::Unalignable(format!(
                "{prefix}'{display}' at '{local_head}' has diverged from expected PR head '{expected_head}'; align manually before relaunch"
            ));
        }
        Err(err) => {
            return CheckoutAlignment::Unalignable(format!(
                "{prefix}'{display}' ancestry check failed against '{expected_head}' ({}); inspect before relaunch",
                sanitize_reason_value(&err)
            ));
        }
    }
    if let Err(err) = git_port.merge_ff_only(&path_str, "FETCH_HEAD") {
        return CheckoutAlignment::Unalignable(format!(
            "{prefix}'{display}' fast-forward from '{local_head}' to '{expected_head}' failed ({}); align manually before relaunch",
            sanitize_reason_value(&err)
        ));
    }
    match git_port.head_commit(&path_str) {
        Ok(updated) if updated == *expected_head => CheckoutAlignment::Aligned,
        Ok(updated) => CheckoutAlignment::Unalignable(format!(
            "{prefix}'{display}' remained at '{updated}' after fast-forward attempt to '{expected_head}'; align manually before relaunch"
        )),
        Err(_) => CheckoutAlignment::Unalignable(format!(
            "{prefix}'{display}' HEAD commit could not be verified after fast-forward to '{expected_head}'; inspect before relaunch"
        )),
    }
}

pub(super) fn ensure_base_commit_available(
    git_port: &dyn GitDispatchPort,
    cwd: &Path,
    forge: Forge,
    repository: &str,
    branch: &str,
    pr_number: Option<u64>,
    base: &CommitSha,
) -> BaseCommitCheck {
    let prefix = recovery::MISSING_BASE_COMMIT_PREFIX;
    let expected = sanitize_reason_value(branch);
    match git_port.commit_exists(cwd, base) {
        Ok(true) => return BaseCommitCheck::Available,
        Ok(false) => {}
        Err(err) => {
            return BaseCommitCheck::Unavailable(format!(
                "{prefix}'{base}' for {repository} ('{expected}') could not be verified locally ({}); resolve before relaunch",
                sanitize_reason_value(&err)
            ));
        }
    }
    let mut refspecs = Vec::new();
    if valid_branch_ref(branch) {
        refspecs.push(format!("refs/heads/{branch}"));
    }
    if forge == Forge::Github
        && let Some(number) = pr_number
    {
        refspecs.push(format!("refs/pull/{number}/head"));
    }
    let mut last_error = None;
    for refspec in refspecs {
        match git_port.fetch_ref(cwd, &refspec) {
            Ok(_) => {
                if git_port.commit_exists(cwd, base).unwrap_or(false) {
                    return BaseCommitCheck::Available;
                }
            }
            Err(err) => last_error = Some(err),
        }
    }
    let detail = last_error.map_or_else(
        || "commit still absent after fetch".to_owned(),
        |err| format!("fetch failed: {}", sanitize_reason_value(&err)),
    );
    BaseCommitCheck::Unavailable(format!(
        "{prefix}'{base}' for {repository} ('{expected}') is unavailable locally and after fetch ({detail}); fetch or update PR before relaunch"
    ))
}
