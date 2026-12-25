use std::{fs, path::Path};

use agent_supervisor_config::{
    CONFIG_FILE_NAME, WorkflowConfig, detect_legacy_files, legacy_migration_hint,
    validate_trusted_dir,
};

/// Validates `config.toml` in `directory`, including `[webhook]` and `[webhooks.*]` `secret_file`
/// permissions (`0600`/`0400`), workflows, prompts, profiles, caps, and contexts.
///
/// Never prints secret values. Rejects legacy `sources.toml`, `workflows.toml` and `sources.json`
/// with migration instructions.
///
/// # Errors
/// Returns a human-readable diagnostic on untrusted paths, legacy config files, invalid TOML,
/// weak `secret_file` permissions, or invalid workflow/source rules.
pub fn validate_config_dir(directory: &Path) -> Result<(), String> {
    let canonical_dir = validate_trusted_dir(directory).map_err(|error| error.to_string())?;
    let config_toml = canonical_dir.join(CONFIG_FILE_NAME);
    let has_config = fs::symlink_metadata(&config_toml).is_ok();
    let legacy = detect_legacy_files(&canonical_dir);

    if !has_config {
        if !legacy.is_empty() {
            return Err(legacy_migration_hint(&canonical_dir, &legacy));
        }
        return Err(format!(
            "cannot read \"{CONFIG_FILE_NAME}\" in {}",
            canonical_dir.display()
        ));
    }

    if !legacy.is_empty() {
        return Err(format!(
            "legacy configuration ({}) still exists alongside {CONFIG_FILE_NAME} in {}; move or remove legacy files after migrating to {CONFIG_FILE_NAME}",
            legacy.join(", "),
            canonical_dir.display(),
        ));
    }

    WorkflowConfig::load(&canonical_dir).map_err(|error| error.to_string())?;
    Ok(())
}
