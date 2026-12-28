mod git;
mod install;
mod lock;

pub use lock::{
    SELF_UPDATE_LOCK_FILE_NAME, SelfUpdateLock, SelfUpdateLockAcquisition, self_update_lock_path,
    try_acquire_lock,
};

use std::{
    fmt::{self, Write as _},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use agent_supervisor_process::self_update::summarize_output;
use serde::{Deserialize, Serialize};

pub use agent_supervisor_process::self_update::{SelfUpdateRunner, SystemSelfUpdateRunner};
use git::{
    InspectionScope, check_ancestor, create_binary_backup, current_branch, inspect_commit,
    release_binary_path, remove_backup, resolve_git_root, rollback_after_failure, run_checked_git,
};

pub const DEFAULT_BUILD_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfUpdateStatus {
    UpToDate,
    Updated,
    Skipped,
    Failed,
}

impl SelfUpdateStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UpToDate => "up_to_date",
            Self::Updated => "updated",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for SelfUpdateStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdateReport {
    pub status: SelfUpdateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfUpdateRunConfig {
    pub checkout: Option<PathBuf>,
    pub current_exe: Option<PathBuf>,
    pub git_timeout: Duration,
    pub build_timeout: Duration,
}

pub(super) struct UpdatePlan {
    pub root: PathBuf,
    pub checkout_label: String,
    pub branch: String,
    pub local_head: String,
    pub remote_main: String,
}

#[must_use]
pub fn run(config: &SelfUpdateRunConfig) -> SelfUpdateReport {
    let runner = SystemSelfUpdateRunner {
        git_timeout: config.git_timeout,
        build_timeout: config.build_timeout,
    };
    run_with_runner(config, &runner)
}

#[must_use]
pub fn run_with_runner(
    config: &SelfUpdateRunConfig,
    runner: &dyn SelfUpdateRunner,
) -> SelfUpdateReport {
    match prepare_update(config, runner) {
        Ok(plan) => apply_update(&plan, config.current_exe.as_deref(), runner),
        Err(report) => *report,
    }
}

#[must_use]
pub fn discover_checkout(current_exe: &Path) -> Option<PathBuf> {
    let canonical = current_exe.canonicalize().ok()?;
    canonical
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("Cargo.toml").is_file() && dir.join(".git").exists())
        .map(Path::to_path_buf)
}

fn prepare_update(
    config: &SelfUpdateRunConfig,
    runner: &dyn SelfUpdateRunner,
) -> Result<UpdatePlan, Box<SelfUpdateReport>> {
    let checkout = resolve_checkout(config)?;
    let root = resolve_git_root(runner, &checkout).map_err(|detail| {
        report_err(
            SelfUpdateStatus::Failed,
            Some(checkout.display().to_string()),
            "not_a_git_checkout",
            detail,
        )
    })?;
    let checkout_label = root.display().to_string();
    let initial_scope = InspectionScope {
        checkout_label: &checkout_label,
        branch: None,
        local_head: None,
        remote_main: None,
    };

    run_checked_git(
        runner,
        &root,
        &[
            "fetch",
            "--no-tags",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    )
    .map_err(|detail| initial_scope.report(SelfUpdateStatus::Failed, "fetch_failed", detail))?;

    let local_head = inspect_commit(runner, &root, "HEAD^{commit}", &initial_scope)?;
    let head_scope = InspectionScope {
        local_head: Some(&local_head),
        ..initial_scope
    };
    let remote_main = inspect_commit(
        runner,
        &root,
        "refs/remotes/origin/main^{commit}",
        &head_scope,
    )?;
    let branch_scope = InspectionScope {
        remote_main: Some(&remote_main),
        ..head_scope
    };
    let branch = ensure_on_main(runner, &root, &branch_scope)?;
    let scope = InspectionScope {
        branch: Some(&branch),
        ..branch_scope
    };
    ensure_update_needed(runner, &root, &scope, &local_head, &remote_main)?;

    Ok(UpdatePlan {
        root,
        checkout_label,
        branch,
        local_head,
        remote_main,
    })
}

fn ensure_on_main(
    runner: &dyn SelfUpdateRunner,
    root: &Path,
    scope: &InspectionScope<'_>,
) -> Result<String, Box<SelfUpdateReport>> {
    match current_branch(runner, root) {
        Ok(Some(branch)) if branch == "main" => Ok(branch),
        Ok(Some(other)) => {
            let scoped = InspectionScope {
                branch: Some(&other),
                ..*scope
            };
            Err(scoped.report(
                SelfUpdateStatus::Skipped,
                "not_on_main",
                format!("checkout is on branch `{other}`; expected `main`"),
            ))
        }
        Ok(None) => Err(scope.report(
            SelfUpdateStatus::Skipped,
            "not_on_main",
            "checkout is in detached HEAD state; expected `main`".to_owned(),
        )),
        Err(detail) => Err(scope.report(SelfUpdateStatus::Failed, "git_inspection_failed", detail)),
    }
}

fn ensure_update_needed(
    runner: &dyn SelfUpdateRunner,
    root: &Path,
    scope: &InspectionScope<'_>,
    local_head: &str,
    remote_main: &str,
) -> Result<(), Box<SelfUpdateReport>> {
    if local_head == remote_main {
        return Err(Box::new(up_to_date(scope, "already at origin/main")));
    }
    if check_ancestor(runner, root, remote_main, local_head, scope)? {
        return Err(Box::new(up_to_date(
            scope,
            "local main is ahead of origin/main",
        )));
    }
    let status = run_checked_git(
        runner,
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )
    .map_err(|detail| scope.report(SelfUpdateStatus::Failed, "git_inspection_failed", detail))?;
    if !status.is_empty() {
        return Err(scope.report(
            SelfUpdateStatus::Skipped,
            "dirty_checkout",
            "source checkout has uncommitted changes".to_owned(),
        ));
    }
    if !check_ancestor(runner, root, local_head, remote_main, scope)? {
        return Err(scope.report(
            SelfUpdateStatus::Skipped,
            "cannot_fast_forward",
            "local `main` has diverged from `origin/main`".to_owned(),
        ));
    }
    Ok(())
}

fn apply_update(
    plan: &UpdatePlan,
    current_exe: Option<&Path>,
    runner: &dyn SelfUpdateRunner,
) -> SelfUpdateReport {
    let binary_path = release_binary_path(&plan.root);
    let installed = match current_exe.map(Path::canonicalize).transpose() {
        Ok(path) => path.filter(|path| {
            path != &binary_path
                && !binary_path
                    .canonicalize()
                    .is_ok_and(|release| release == *path)
        }),
        Err(error) => {
            return failure(
                plan,
                "binary_install_failed",
                format!("cannot resolve running executable: {error}"),
            );
        }
    };
    let backup_path = match create_binary_backup(&binary_path) {
        Ok(backup) => backup,
        Err(error) if installed.is_some() => {
            return failure(
                plan,
                "binary_backup_failed",
                format!("cannot back up {}: {error}", binary_path.display()),
            );
        }
        Err(_) => None,
    };

    if let Err(detail) = run_checked_git(
        runner,
        &plan.root,
        &["merge", "--ff-only", &plan.remote_main],
    ) {
        remove_backup(backup_path.as_deref());
        return failure(plan, "fast_forward_failed", detail);
    }

    if let Err((reason, mut detail)) =
        rebuild_and_install(plan, runner, &binary_path, installed.as_deref())
    {
        if installed.is_some()
            && backup_path.is_none()
            && let Err(error) = fs::remove_file(&binary_path)
            && error.kind() != io::ErrorKind::NotFound
        {
            let _ = write!(detail, "; rebuilt binary removal failed: {error}");
        }
        rollback_after_failure(
            runner,
            plan,
            &binary_path,
            backup_path.as_deref(),
            installed.is_some() || reason == "binary_verification_failed",
            &mut detail,
        );
        return failure(plan, reason, detail);
    }

    remove_backup(backup_path.as_deref());
    SelfUpdateReport {
        status: SelfUpdateStatus::Updated,
        checkout: Some(plan.checkout_label.clone()),
        branch: Some(plan.branch.clone()),
        from_commit: Some(plan.local_head.clone()),
        to_commit: Some(plan.remote_main.clone()),
        binary_path: Some(
            installed
                .as_deref()
                .unwrap_or(&binary_path)
                .display()
                .to_string(),
        ),
        reason: None,
        detail: Some(if installed.is_some() {
            "replaced installed executable; next pass runs the updated binary".to_owned()
        } else {
            "rebuilt release binary; next pass runs the updated binary".to_owned()
        }),
    }
}

fn rebuild_and_install(
    plan: &UpdatePlan,
    runner: &dyn SelfUpdateRunner,
    binary_path: &Path,
    installed: Option<&Path>,
) -> Result<(), (&'static str, String)> {
    run_build(runner, &plan.root).map_err(|detail| ("rebuild_failed", detail))?;
    runner
        .verify_binary(binary_path)
        .map_err(|detail| ("binary_verification_failed", detail))?;
    if let Some(installed) = installed {
        install::replace_installed_binary(binary_path, installed).map_err(|error| {
            (
                "binary_install_failed",
                format!("cannot replace {}: {error}", installed.display()),
            )
        })?;
    }
    Ok(())
}

fn run_build(runner: &dyn SelfUpdateRunner, root: &Path) -> Result<(), String> {
    let output = runner.build_release(root)?;
    if output.exit_code == Some(0) {
        return Ok(());
    }
    let summary = summarize_output(&output);
    Err(if summary.is_empty() {
        format!("cargo build exited with status {:?}", output.exit_code)
    } else {
        summary
    })
}

fn resolve_checkout(config: &SelfUpdateRunConfig) -> Result<PathBuf, Box<SelfUpdateReport>> {
    if let Some(path) = &config.checkout {
        let canonical = path.canonicalize().map_err(|error| {
            report_err(
                SelfUpdateStatus::Failed,
                Some(path.display().to_string()),
                "checkout_unavailable",
                format!("cannot access checkout directory: {error}"),
            )
        })?;
        if !canonical.is_dir() {
            return Err(report_err(
                SelfUpdateStatus::Failed,
                Some(canonical.display().to_string()),
                "checkout_unavailable",
                "configured checkout path is not a directory".to_owned(),
            ));
        }
        return Ok(canonical);
    }
    config
        .current_exe
        .as_deref()
        .and_then(discover_checkout)
        .ok_or_else(|| {
            report_err(
                SelfUpdateStatus::Skipped,
                None,
                "checkout_not_found",
                "could not locate source checkout from executable path; set global.self_update.checkout"
                    .to_owned(),
            )
        })
}

fn up_to_date(scope: &InspectionScope<'_>, detail: &str) -> SelfUpdateReport {
    SelfUpdateReport {
        status: SelfUpdateStatus::UpToDate,
        checkout: Some(scope.checkout_label.to_owned()),
        branch: scope.branch.map(str::to_owned),
        from_commit: scope.local_head.map(str::to_owned),
        to_commit: scope.remote_main.map(str::to_owned),
        binary_path: None,
        reason: None,
        detail: Some(detail.to_owned()),
    }
}

fn failure(plan: &UpdatePlan, reason: &str, detail: String) -> SelfUpdateReport {
    SelfUpdateReport {
        status: SelfUpdateStatus::Failed,
        checkout: Some(plan.checkout_label.clone()),
        branch: Some(plan.branch.clone()),
        from_commit: Some(plan.local_head.clone()),
        to_commit: Some(plan.remote_main.clone()),
        binary_path: None,
        reason: Some(reason.to_owned()),
        detail: Some(detail),
    }
}

fn report_err(
    status: SelfUpdateStatus,
    checkout: Option<String>,
    reason: &str,
    detail: String,
) -> Box<SelfUpdateReport> {
    Box::new(SelfUpdateReport {
        status,
        checkout,
        branch: None,
        from_commit: None,
        to_commit: None,
        binary_path: None,
        reason: Some(reason.to_owned()),
        detail: Some(detail),
    })
}
