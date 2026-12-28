use std::path::Path;

use agent_supervisor_config::WorkflowConfig;

/// Validates `config.toml` in `directory`, including `[webhook]` and `[webhooks.*]` `secret_file`
/// permissions (`0600`/`0400`), workflows, prompts, profiles, caps, and contexts.
///
/// Never prints secret values.
///
/// # Errors
/// Returns a human-readable diagnostic on untrusted paths, missing or invalid `config.toml`,
/// weak `secret_file` permissions, or invalid workflow/source rules.
pub fn validate_config_dir(directory: &Path) -> Result<(), String> {
    WorkflowConfig::load(directory).map_err(|error| error.to_string())?;
    Ok(())
}
