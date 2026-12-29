use std::path::{Component, Path, PathBuf};

use agent_supervisor_webhook::{WebhookUrl, read_secret_file};
use serde::{Deserialize, Serialize};

use super::{
    ConfigError, WorkflowConfig, fail, paths::resolve_secret_file_path, sources::identifier,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookDestinationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl WebhookDestinationConfig {
    /// Validates the declarative webhook fields without inspecting the filesystem.
    ///
    /// # Errors
    /// Returns a [`ConfigError`] if URL, secret reference, env var names, or timeout are invalid.
    pub fn validate_definition(&self, label: &str) -> Result<(), ConfigError> {
        match (&self.url, &self.url_env) {
            (Some(raw_url), None) => {
                WebhookUrl::parse(raw_url)
                    .map_err(|error| ConfigError(format!("{label}: {error}")))?;
            }
            (None, Some(url_env)) => {
                if !env_var_name(url_env) {
                    return fail(format!(
                        "invalid environment variable name {url_env:?} for {label}"
                    ));
                }
            }
            (Some(_), Some(_)) => {
                return fail(format!("{label}: cannot set both url and url_env"));
            }
            (None, None) => {
                return fail(format!("{label}: set either url or url_env"));
            }
        }

        match (&self.secret_file, &self.secret_env) {
            (Some(secret_file), None) => {
                if secret_file.as_os_str().is_empty()
                    || secret_file
                        .components()
                        .any(|component| matches!(component, Component::ParentDir))
                    || secret_file.file_name().is_none()
                {
                    return fail(format!(
                        "{label}: invalid webhook secret_file path {:?}",
                        secret_file.display()
                    ));
                }
            }
            (None, Some(secret_env)) => {
                if !env_var_name(secret_env) {
                    return fail(format!(
                        "invalid environment variable name {secret_env:?} for {label}"
                    ));
                }
            }
            (Some(_), Some(_)) => {
                return fail(format!(
                    "{label}: cannot set both secret_file and secret_env"
                ));
            }
            (None, None) => {
                return fail(format!("{label}: set either secret_file or secret_env"));
            }
        }

        if let (Some(url_env), Some(secret_env)) = (&self.url_env, &self.secret_env)
            && url_env == secret_env
        {
            return fail(format!("{label}: url_env and secret_env must be distinct"));
        }

        if self.timeout_secs == Some(0) {
            return fail(format!("{label}: timeout_secs must be >= 1"));
        }

        Ok(())
    }

    /// Resolves `secret_file` (when configured) relative to `config_dir` while enforcing trusted
    /// boundaries and without following leaf symlinks.
    ///
    /// # Errors
    /// Returns a [`ConfigError`] if the path is invalid, escapes `config_dir`, or lies in a
    /// worktree.
    fn resolve_secret_file(
        &self,
        config_dir: &Path,
        worktrees: &[PathBuf],
    ) -> Result<Option<PathBuf>, ConfigError> {
        self.secret_file
            .as_deref()
            .map(|path| resolve_secret_file_path(path, config_dir, worktrees))
            .transpose()
    }

    /// Validates `secret_file` permissions (`0600`/`0400`) and secret contents without printing
    /// the secret value.
    ///
    /// # Errors
    /// Returns a [`ConfigError`] if the secret file is missing, symlinked, overly permissive, or
    /// invalid.
    fn validate_secret_file(
        &self,
        label: &str,
        config_dir: &Path,
        worktrees: &[PathBuf],
    ) -> Result<(), ConfigError> {
        if let Some(resolved) = self.resolve_secret_file(config_dir, worktrees)? {
            let _secret = read_secret_file(&resolved)
                .map_err(|error| ConfigError(format!("{label}: {error}")))?;
        }
        Ok(())
    }
}

pub(crate) fn validate_definitions(config: &WorkflowConfig) -> Result<(), ConfigError> {
    if let Some(webhook) = &config.document.webhook {
        webhook.validate_definition("webhook")?;
    }
    for (name, destination) in &config.document.webhooks {
        if !identifier(name) {
            return fail(format!("invalid webhook destination identity {name:?}"));
        }
        let label = format!("webhook destination {name:?}");
        destination.validate_definition(&label)?;
    }

    for (context, settings) in &config.document.contexts {
        if let Some(destination) = &settings.webhook
            && (!identifier(destination) || !config.document.webhooks.contains_key(destination))
        {
            return fail(format!(
                "unknown webhook destination {destination:?} for context {context:?}"
            ));
        }
    }

    Ok(())
}

pub(crate) fn validate_secrets(config: &WorkflowConfig) -> Result<(), ConfigError> {
    if let Some(webhook) = &config.document.webhook {
        webhook.validate_secret_file(
            "webhook",
            config.directory.root(),
            config.directory.worktrees(),
        )?;
    }
    for (name, destination) in &config.document.webhooks {
        let label = format!("webhook destination {name:?}");
        destination.validate_secret_file(
            &label,
            config.directory.root(),
            config.directory.worktrees(),
        )?;
    }
    Ok(())
}

fn env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 255
        && (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}
