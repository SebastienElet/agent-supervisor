mod document;
mod model;
mod paths;
mod profile;
mod prompt;
mod provenance;
mod resolve;
mod runtime_settings;
mod sources;
mod template;
#[cfg(test)]
mod tests;
mod validation;
mod webhook;
mod workflow;

use std::{collections::BTreeMap, fmt, fs, path::Path};

pub use document::{
    BitbucketSettings, BotOverride, ConfigDocument, ContextDefinition,
    DEFAULT_COMPLETION_CONFIRM_SECS, DefaultSettings, DispatchSettings, LinearSettings,
    OwnerOverride, RepositoryConfig,
};
pub use model::{
    Action, BudgetConfig, CapOverrides, Permission, ProviderPoolPolicy, ProviderPoolQuota,
    ResolvedWorkflowConfig, ReviewConfig, SelfUpdateConfig, Step, Workflow, WorkflowForge,
};
pub use paths::{
    CONFIG_FILE_NAME, LEGACY_CONFIG_FILES, detect_legacy_files, is_legacy_config_path,
    legacy_migration_hint, resolve_secret_file_path, validate_trusted_dir,
};
pub use profile::{Harness, Profile, ResolvedProfile, StepProfileSelection};
pub use prompt::{PromptPart, PromptRequest, RenderedPrompt, render_prompt};
pub use provenance::{FieldResolution, WorkflowResolution};
pub use runtime_settings::{
    DEFAULT_MAX_DELIVERY_ATTEMPTS, DEFAULT_SENT_ACK_TIMEOUT_SECS, DecisionRetryPolicy,
    WorktreeOverlapConfig,
};
pub use sources::{SourceContexts, SourceScope, exact_repo, identifier, valid_bot_id};
pub use webhook::WebhookDestinationConfig;

use paths::TrustedDirectory;

#[derive(Debug)]
pub struct ConfigError(String);

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for ConfigError {}

fn fail<T>(message: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(message.into()))
}

pub struct WorkflowConfig {
    document: ConfigDocument,
    source_contexts: SourceContexts,
    directory: TrustedDirectory,
}

impl WorkflowConfig {
    /// Loads and validates `config.toml` from a trusted directory outside analyzed worktrees,
    /// including `secret_file` permissions for `[webhook]` and `[webhooks.*]`.
    ///
    /// # Errors
    /// Returns a diagnostic for untrusted paths, legacy config files without `config.toml`,
    /// unreadable files, weak secret permissions, or invalid configuration.
    pub fn load(directory: &Path) -> Result<Self, ConfigError> {
        let config = Self::load_dir_internal(directory, true)?;
        config.validate_secrets()?;
        Ok(config)
    }

    /// Loads and validates an explicit TOML configuration file (such as `--config PATH`),
    /// anchoring relative prompt and secret paths in its parent directory.
    ///
    /// Does not inspect `secret_file` permissions on disk so dry-run previews remain usable;
    /// call [`Self::validate_secrets`] when enforcing live or `validate` secret permissions.
    ///
    /// # Errors
    /// Returns a diagnostic for legacy config paths, unreadable files, or invalid configuration.
    pub fn load_file(path: &Path) -> Result<Self, ConfigError> {
        if is_legacy_config_path(path) {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            return fail(format!(
                "legacy configuration {} is no longer supported; run `agent-supervisor migrate --config-dir {}` to convert to {CONFIG_FILE_NAME}",
                path.display(),
                parent.display(),
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| ConfigError(format!("invalid config path {}", path.display())))?;
        let directory = TrustedDirectory::open(parent)?;
        Self::load_from_trusted_dir(directory, file_name)
    }

    /// Loads and validates `config.toml` from `directory` without enforcing `secret_file`
    /// permissions (used by `run`/`tick` where dry-run defers secret file reads).
    ///
    /// # Errors
    /// Returns a diagnostic for untrusted paths, legacy config files without `config.toml`,
    /// unreadable files, or invalid configuration.
    pub fn load_dir_for_run(directory: &Path) -> Result<Self, ConfigError> {
        Self::load_dir_internal(directory, false)
    }

    fn load_dir_internal(directory: &Path, _strict_secrets: bool) -> Result<Self, ConfigError> {
        let directory = TrustedDirectory::open(directory)?;
        if !directory.exists_in_root(CONFIG_FILE_NAME) {
            let legacy = detect_legacy_files(directory.root());
            if !legacy.is_empty() {
                return fail(legacy_migration_hint(directory.root(), &legacy));
            }
            return fail(format!(
                "cannot read \"{CONFIG_FILE_NAME}\" in {}",
                directory.root().display()
            ));
        }
        Self::load_from_trusted_dir(directory, CONFIG_FILE_NAME)
    }

    fn load_from_trusted_dir(
        mut directory: TrustedDirectory,
        file_name: &str,
    ) -> Result<Self, ConfigError> {
        let body = directory.read(file_name)?;
        let mut document: ConfigDocument =
            toml::from_str(&body).map_err(|error| ConfigError(format!("{file_name}: {error}")))?;
        directory.exclude_worktrees(&document.contexts)?;
        for (name, profile) in &mut document.profiles {
            profile::validate_definition(name, profile)?;
            if let Some(settings) = &mut profile.settings {
                *settings = directory.canonical_external_file(settings)?;
            }
        }
        let source_contexts = sources::derive_source_contexts(&document.contexts);
        let config = Self {
            document,
            source_contexts,
            directory,
        };
        config.validate()?;
        Ok(config)
    }

    /// Validates `secret_file` permissions (`0600`/`0400`) and readability for `[webhook]` and
    /// all `[webhooks.*]` entries without printing secret values.
    ///
    /// # Errors
    /// Returns a diagnostic if any secret file is missing, symlinked, overly permissive, or
    /// invalid.
    pub fn validate_secrets(&self) -> Result<(), ConfigError> {
        webhook::validate_secrets(self)
    }

    /// Renders a prompt from this validated configuration snapshot.
    ///
    /// # Errors
    /// Returns invalid step, scope, template or missing value diagnostics.
    pub fn render_prompt(
        &self,
        request: PromptRequest<'_>,
        values: &BTreeMap<String, String>,
    ) -> Result<RenderedPrompt, ConfigError> {
        prompt::render(self, request, values)
    }

    /// Validates all definitions and all declared repository/bot resolutions.
    ///
    /// # Errors
    /// Returns the first invalid definition, reference, prompt or resolved workflow.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validation::validate(self)
    }

    #[must_use]
    pub const fn document(&self) -> &ConfigDocument {
        &self.document
    }

    #[must_use]
    pub fn config_dir(&self) -> &Path {
        self.directory.root()
    }

    #[must_use]
    pub const fn max_grok_bot_usage_percent(&self) -> Option<f64> {
        self.document.budget.max_grok_bot_usage_percent
    }

    #[must_use]
    pub const fn self_update(&self) -> Option<&SelfUpdateConfig> {
        self.document.self_update.as_ref()
    }

    #[must_use]
    pub const fn provider_pools(&self) -> &BTreeMap<String, ProviderPoolPolicy> {
        &self.document.provider_pools
    }

    #[must_use]
    pub const fn webhooks(&self) -> &BTreeMap<String, WebhookDestinationConfig> {
        &self.document.webhooks
    }

    #[must_use]
    pub fn context_webhooks(&self) -> BTreeMap<String, String> {
        self.document
            .contexts
            .iter()
            .filter_map(|(context, settings)| {
                settings
                    .webhook
                    .as_ref()
                    .map(|destination| (context.clone(), destination.clone()))
            })
            .collect()
    }

    #[must_use]
    pub const fn source_contexts(&self) -> &SourceContexts {
        &self.source_contexts
    }

    /// Finds the declaring `(context_name, forge)` for `repository`, if declared.
    #[must_use]
    pub fn find_repository_context(&self, repository: &str) -> Option<(&str, WorkflowForge)> {
        for (context_name, context) in &self.document.contexts {
            if let Some(repo) = context.repositories.get(repository) {
                return Some((context_name.as_str(), repo.forge));
            }
        }
        None
    }

    /// Resolves global, context, owner, repository and bot fields in that order.
    ///
    /// # Errors
    /// Returns a diagnostic for any invalid configuration or undeclared query identity.
    pub fn resolve(
        &self,
        context: &str,
        forge: WorkflowForge,
        repository: &str,
        bot: Option<&str>,
    ) -> Result<ResolvedWorkflowConfig, ConfigError> {
        self.validate()?;
        self.resolve_validated(context, forge, repository, bot)
    }

    /// Validates an in-memory `ConfigDocument` against `directory` without writing `config.toml`.
    ///
    /// # Errors
    /// Returns a diagnostic if `directory` is untrusted or `document` fails validation.
    pub fn validate_document_in_dir(
        directory: &Path,
        mut document: ConfigDocument,
    ) -> Result<Self, ConfigError> {
        let mut directory = TrustedDirectory::open(directory)?;
        directory.exclude_worktrees(&document.contexts)?;
        for (name, profile) in &mut document.profiles {
            profile::validate_definition(name, profile)?;
            if let Some(settings) = &mut profile.settings {
                *settings = directory.canonical_external_file(settings)?;
            }
        }
        let source_contexts = sources::derive_source_contexts(&document.contexts);
        let config = Self {
            document,
            source_contexts,
            directory,
        };
        config.validate()?;
        Ok(config)
    }
}

/// Returns `true` if `path` exists via `symlink_metadata` (without following symlinks).
#[must_use]
pub fn path_exists_unfollowed(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}
