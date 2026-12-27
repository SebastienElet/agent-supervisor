use std::{
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_process::{command::CommandOutput, self_update::summarize_output};

use super::{SelfUpdateReport, SelfUpdateRunner, SelfUpdateStatus, UpdatePlan};

pub(super) struct InspectionScope<'a> {
    pub checkout_label: &'a str,
    pub branch: Option<&'a str>,
    pub local_head: Option<&'a str>,
    pub remote_main: Option<&'a str>,
}

pub(super) fn resolve_git_root(
    runner: &dyn SelfUpdateRunner,
    checkout: &Path,
) -> Result<PathBuf, String> {
    let raw = run_checked_git(runner, checkout, &["rev-parse", "--show-toplevel"])?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("git did not report a worktree root".to_owned());
    }
    Path::new(trimmed)
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize git root: {error}"))
}

pub(super) fn inspect_commit(
    runner: &dyn SelfUpdateRunner,
    root: &Path,
    rev: &str,
    scope: &InspectionScope<'_>,
) -> Result<String, Box<SelfUpdateReport>> {
    run_checked_git(runner, root, &["rev-parse", "--verify", rev])
        .map(|stdout| stdout.trim().to_owned())
        .map_err(|detail| scope.report(SelfUpdateStatus::Failed, "git_inspection_failed", detail))
}

pub(super) fn current_branch(
    runner: &dyn SelfUpdateRunner,
    root: &Path,
) -> Result<Option<String>, String> {
    let output = runner.git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    match output.exit_code {
        Some(0) => {
            let name = output.stdout.trim();
            Ok((!name.is_empty()).then(|| name.to_owned()))
        }
        Some(1) if output.stderr.is_empty() => Ok(None),
        _ => Err(format_git_failure(&output)),
    }
}

pub(super) fn check_ancestor(
    runner: &dyn SelfUpdateRunner,
    root: &Path,
    ancestor: &str,
    descendant: &str,
    scope: &InspectionScope<'_>,
) -> Result<bool, Box<SelfUpdateReport>> {
    let output = runner
        .git(root, &["merge-base", "--is-ancestor", ancestor, descendant])
        .map_err(|detail| {
            scope.report(SelfUpdateStatus::Failed, "git_inspection_failed", detail)
        })?;
    match output.exit_code {
        Some(0) => Ok(true),
        Some(1) if output.stderr.is_empty() => Ok(false),
        _ => Err(scope.report(
            SelfUpdateStatus::Failed,
            "git_inspection_failed",
            format_git_failure(&output),
        )),
    }
}

pub(super) fn run_checked_git(
    runner: &dyn SelfUpdateRunner,
    root: &Path,
    args: &[&str],
) -> Result<String, String> {
    let output = runner.git(root, args)?;
    if output.exit_code != Some(0) {
        return Err(format_git_failure(&output));
    }
    Ok(output.stdout)
}

pub(super) fn format_git_failure(output: &CommandOutput) -> String {
    let detail = summarize_output(output);
    if detail.is_empty() {
        format!("git exited with status {:?}", output.exit_code)
    } else {
        detail
    }
}

pub(super) fn release_binary_path(root: &Path) -> PathBuf {
    root.join("target")
        .join("release")
        .join(format!("agent-supervisor{}", std::env::consts::EXE_SUFFIX))
}

pub(super) fn create_binary_backup(binary_path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(binary_path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(io::Error::other("release executable is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let backup = binary_path.with_file_name(format!(
        ".agent-supervisor.self-update-backup.{}",
        std::process::id()
    ));
    let _ = fs::remove_file(&backup);
    fs::hard_link(binary_path, &backup)?;
    Ok(Some(backup))
}

pub(super) fn remove_backup(backup: Option<&Path>) {
    if let Some(path) = backup {
        let _ = fs::remove_file(path);
    }
}

pub(super) fn rollback_after_failure(
    runner: &dyn SelfUpdateRunner,
    plan: &UpdatePlan,
    binary_path: &Path,
    backup: Option<&Path>,
    restore_binary: bool,
    detail: &mut String,
) {
    if restore_binary
        && let Some(backup_path) = backup
        && let Err(error) = fs::rename(backup_path, binary_path)
    {
        let _ = write!(detail, "; binary restore failed: {error}");
    } else {
        remove_backup(backup);
    }
    if let Err(error) = run_checked_git(runner, &plan.root, &["reset", "--hard", &plan.local_head])
    {
        let _ = write!(detail, "; checkout rollback failed: {error}");
    }
}

impl InspectionScope<'_> {
    pub(super) fn report(
        &self,
        status: SelfUpdateStatus,
        reason: &str,
        detail: String,
    ) -> Box<SelfUpdateReport> {
        Box::new(SelfUpdateReport {
            status,
            checkout: Some(self.checkout_label.to_owned()),
            branch: self.branch.map(str::to_owned),
            from_commit: self.local_head.map(str::to_owned),
            to_commit: self.remote_main.map(str::to_owned),
            binary_path: None,
            reason: Some(reason.to_owned()),
            detail: Some(detail),
        })
    }
}
