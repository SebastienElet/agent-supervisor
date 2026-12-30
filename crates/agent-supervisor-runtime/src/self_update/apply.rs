use std::{fmt::Write as _, fs, io, path::Path};

use agent_supervisor_process::self_update::{SelfUpdateRunner, summarize_output};

use super::{
    SelfUpdateReport, SelfUpdateStatus, UpdatePlan, failure,
    git::{
        create_binary_backup, release_binary_path, remove_backup, rollback_after_failure,
        run_checked_git,
    },
    install,
};

pub(super) fn apply_update(
    plan: &UpdatePlan,
    current_exe: Option<&Path>,
    config_dir: Option<&Path>,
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
        rebuild_and_install(plan, runner, &binary_path, installed.as_deref(), config_dir)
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
            installed.is_some()
                || matches!(
                    reason,
                    "binary_verification_failed" | "config_validation_failed"
                ),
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
    config_dir: Option<&Path>,
) -> Result<(), (&'static str, String)> {
    run_build(runner, &plan.root).map_err(|detail| ("rebuild_failed", detail))?;
    runner
        .verify_binary(binary_path)
        .map_err(|detail| ("binary_verification_failed", detail))?;
    if let Some(config_dir) = config_dir {
        runner
            .validate_config(binary_path, config_dir)
            .map_err(|detail| ("config_validation_failed", detail))?;
    }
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
