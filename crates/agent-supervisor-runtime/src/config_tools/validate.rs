use std::{
    fs,
    path::{Path, PathBuf},
};

use agent_supervisor_config::{WorkflowConfig, validate_trusted_dir};

use crate::run::sources::RunSources;

/// Validates the full TOML configuration in `directory`, including `sources.toml`, `[webhook]`
/// definitions and `secret_file` permissions, and `workflows.toml` when present.
///
/// Never prints secret values. Rejects legacy `sources.json` with migration instructions.
///
/// # Errors
/// Returns a human-readable diagnostic on untrusted paths, legacy JSON files, invalid TOML,
/// weak `secret_file` permissions, or invalid workflow/source rules.
pub fn validate_config_dir(directory: &Path) -> Result<(), String> {
    let canonical_dir = validate_trusted_dir(directory).map_err(|error| error.to_string())?;
    let sources_toml = canonical_dir.join("sources.toml");
    let sources_json = canonical_dir.join("sources.json");

    let has_toml = fs::symlink_metadata(&sources_toml).is_ok();
    let has_json = fs::symlink_metadata(&sources_json).is_ok();
    if has_json {
        if !has_toml {
            return Err(format!(
                "legacy sources.json found in {}; JSON configuration is no longer supported. Run `agent-supervisor migrate --config-dir {}` to convert to TOML",
                canonical_dir.display(),
                canonical_dir.display(),
            ));
        }
        return Err(format!(
            "legacy sources.json still exists alongside sources.toml in {}; remove or move it aside after migrating to TOML",
            canonical_dir.display(),
        ));
    }
    if !has_toml {
        return Err(format!(
            "cannot read \"sources.toml\" in {}",
            canonical_dir.display()
        ));
    }

    let canonical_sources = sources_toml
        .canonicalize()
        .map_err(|error| format!("cannot read \"sources.toml\": {error}"))?;
    if !canonical_sources.starts_with(&canonical_dir) {
        return Err("path \"sources.toml\" escapes trusted config directory".to_owned());
    }

    let sources = RunSources::load_file(&canonical_sources).map_err(|error| error.to_string())?;
    let analyzed_worktrees = collect_analyzed_worktrees(&canonical_dir, &sources)?;
    if let Some(webhook) = &sources.webhook {
        webhook
            .validate_secret_file("webhook", &canonical_dir, &analyzed_worktrees)
            .map_err(|error| error.to_string())?;
    }

    let workflows_toml = canonical_dir.join("workflows.toml");
    if fs::symlink_metadata(&workflows_toml).is_ok() {
        WorkflowConfig::load(&canonical_dir).map_err(|error| error.to_string())?;
    }

    if let Some(dispatch) = &sources.dispatch {
        let same_dir = dispatch
            .config_dir
            .canonicalize()
            .is_ok_and(|resolved| resolved == canonical_dir);
        if !same_dir {
            WorkflowConfig::load(&dispatch.config_dir).map_err(|error| error.to_string())?;
        }
    }

    Ok(())
}

fn collect_analyzed_worktrees(
    canonical_dir: &Path,
    sources: &RunSources,
) -> Result<Vec<PathBuf>, String> {
    let mut worktrees = Vec::new();
    for scope in sources
        .contexts
        .values()
        .flat_map(std::collections::BTreeMap::values)
    {
        for worktree in &scope.worktrees {
            if !worktree.is_absolute() {
                return Err("sources.toml: worktrees must be absolute paths".to_owned());
            }
            let canonical = worktree
                .canonicalize()
                .map_err(|error| format!("cannot read worktree {}: {error}", worktree.display()))?;
            if canonical_dir.starts_with(&canonical) {
                return Err(
                    "trusted config directory must be outside analyzed worktrees".to_owned(),
                );
            }
            worktrees.push(canonical);
        }
    }
    Ok(worktrees)
}
