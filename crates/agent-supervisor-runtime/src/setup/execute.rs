use std::{fs, path::Path};

use agent_supervisor_config::{
    CONFIG_FILE_NAME, ConfigDocument, WriteConfigOutcome, render_config_toml,
    validate_writable_config_dir, write_config_toml,
};

use crate::config_tools::validate_config_dir;

use super::{
    fs_ops::{create_dir_all_secure, validate_creatable_dir},
    model::{
        DetectedEnvironment, ServiceTarget, SetupAction, SetupActionKind, SetupActionStatus,
        SetupDefaults, SetupOutcome, SetupPlan, SetupRequest,
    },
    plan::build_config_document,
    service::{apply_service_plan, render_service_plan},
};

/// Computes the deterministic setup plan (config TOML, optional service units, and planned
/// actions) using default directory locations resolved from the environment.
///
/// # Errors
/// Returns an error if config generation, path validation, or service rendering fails.
pub fn plan_setup(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
    target: ServiceTarget,
) -> Result<SetupPlan, String> {
    let defaults = SetupDefaults::from_env(target);
    plan_setup_with_defaults(req, detected, target, &defaults)
}

/// Computes the deterministic setup plan using explicit default directories for pure testing.
///
/// # Errors
/// Returns an error if config generation, path validation, or service rendering fails.
pub fn plan_setup_with_defaults(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
    target: ServiceTarget,
    defaults: &SetupDefaults,
) -> Result<SetupPlan, String> {
    validate_writable_config_dir(&req.config_dir).map_err(|error| error.to_string())?;
    validate_creatable_dir(&req.state_dir, "state directory")?;
    let document = build_config_document(req, detected)?;
    let config_toml = render_config_toml(&document).map_err(|error| error.to_string())?;
    let config_path = req.config_dir.join(CONFIG_FILE_NAME);

    let config_status = planned_file_status(&config_path, req.force, req.dry_run);
    let mut warnings = Vec::new();
    let preserving_existing = matches!(
        config_status,
        SetupActionStatus::Preserved | SetupActionStatus::WouldPreserve
    );
    if !preserving_existing && !document_has_sources(&document) {
        warnings.push(
            "no repository or tracker source configured; add a source in config.toml or pass --repo / --bitbucket-repo / --linear-team before running"
                .to_owned(),
        );
    }

    let mut actions = Vec::new();
    if !req.state_dir.is_dir() {
        actions.push(SetupAction {
            kind: SetupActionKind::CreateDirectory,
            path: req.state_dir.clone(),
            status: if req.dry_run {
                SetupActionStatus::WouldWrite
            } else {
                SetupActionStatus::Planned
            },
            detail: Some("state directory".to_owned()),
        });
    }

    actions.push(SetupAction {
        kind: SetupActionKind::WriteConfig,
        path: config_path.clone(),
        status: config_status,
        detail: None,
    });

    let service = if req.install_service {
        let plan = render_service_plan(req, detected, target, defaults)?;
        for file in &plan.files {
            actions.push(SetupAction {
                kind: SetupActionKind::WriteServiceUnit,
                path: file.path.clone(),
                status: planned_file_status(&file.path, req.force, req.dry_run),
                detail: None,
            });
        }
        Some(plan)
    } else {
        None
    };

    Ok(SetupPlan {
        config_dir: req.config_dir.clone(),
        config_path,
        state_dir: req.state_dir.clone(),
        config_toml,
        service,
        actions,
        warnings,
    })
}

/// Plans and executes setup (or simulates it when `req.dry_run` is `true`) using environment
/// defaults.
///
/// # Errors
/// Returns an error if validation, config writing, state directory creation, or service unit
/// installation fails.
pub fn execute_setup(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
    target: ServiceTarget,
) -> Result<SetupOutcome, String> {
    let defaults = SetupDefaults::from_env(target);
    execute_setup_with_defaults(req, detected, target, &defaults)
}

/// Plans and executes setup (or simulates it when `req.dry_run` is `true`) using explicit
/// defaults.
///
/// # Errors
/// Returns an error if validation, config writing, state directory creation, or service unit
/// installation fails.
pub fn execute_setup_with_defaults(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
    target: ServiceTarget,
    defaults: &SetupDefaults,
) -> Result<SetupOutcome, String> {
    let plan = plan_setup_with_defaults(req, detected, target, defaults)?;
    let service_files = plan
        .service
        .as_ref()
        .map(|service| service.files.clone())
        .unwrap_or_default();
    if req.dry_run {
        return Ok(SetupOutcome {
            dry_run: true,
            config_dir: plan.config_dir,
            config_path: plan.config_path,
            state_dir: plan.state_dir,
            config_toml: plan.config_toml,
            actions: plan.actions,
            service_files,
            activation_command: plan.service.map(|service| service.activation_command),
            warnings: plan.warnings,
            doctor: None,
        });
    }

    if !req.force && fs::symlink_metadata(&plan.config_path).is_ok() {
        validate_config_dir(&req.config_dir).map_err(|error| {
            format!(
                "existing configuration at {} is invalid: {error}; fix it or re-run with --force to overwrite",
                plan.config_path.display()
            )
        })?;
    }

    let document = build_config_document(req, detected)?;
    let mut actions = Vec::new();
    let state_existed = req.state_dir.is_dir();
    create_dir_all_secure(&req.state_dir, "state directory")?;
    actions.push(SetupAction {
        kind: SetupActionKind::CreateDirectory,
        path: req.state_dir.clone(),
        status: if state_existed {
            SetupActionStatus::Preserved
        } else {
            SetupActionStatus::Created
        },
        detail: Some("state directory".to_owned()),
    });

    let config_outcome = write_config_toml(&req.config_dir, &document, req.force)
        .map_err(|error| error.to_string())?;
    let (config_status, config_path) = match config_outcome {
        WriteConfigOutcome::Written(path) => (SetupActionStatus::Written, path),
        WriteConfigOutcome::Preserved(path) => (SetupActionStatus::Preserved, path),
    };
    actions.push(SetupAction {
        kind: SetupActionKind::WriteConfig,
        path: config_path.clone(),
        status: config_status,
        detail: None,
    });

    let activation_command = if let Some(service_plan) = &plan.service {
        let service_actions = apply_service_plan(service_plan, &req.state_dir, req.force, false)?;
        actions.extend(service_actions);
        Some(service_plan.activation_command.clone())
    } else {
        None
    };

    Ok(SetupOutcome {
        dry_run: false,
        config_dir: plan.config_dir,
        config_path,
        state_dir: plan.state_dir,
        config_toml: plan.config_toml,
        actions,
        service_files,
        activation_command,
        warnings: plan.warnings,
        doctor: None,
    })
}

fn planned_file_status(path: &Path, force: bool, dry_run: bool) -> SetupActionStatus {
    let exists = fs::symlink_metadata(path).is_ok();
    if exists && !force {
        if dry_run {
            SetupActionStatus::WouldPreserve
        } else {
            SetupActionStatus::Preserved
        }
    } else if dry_run {
        SetupActionStatus::WouldWrite
    } else {
        SetupActionStatus::Planned
    }
}

fn document_has_sources(doc: &ConfigDocument) -> bool {
    let has_repos = doc
        .contexts
        .values()
        .any(|context| !context.repositories.is_empty());
    let has_bitbucket = doc.bitbucket.as_ref().is_some_and(|cfg| cfg.discover);
    let has_linear = doc
        .linear
        .as_ref()
        .is_some_and(|cfg| cfg.discover || cfg.team.is_some());
    has_repos || has_bitbucket || has_linear
}
