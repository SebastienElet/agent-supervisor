mod model;
mod paths;
mod profile;
mod prompt;
mod provenance;
mod resolve;
mod sources;
mod template;
#[cfg(test)]
mod tests;
mod validation;
mod webhook;
mod workflow;

use std::{collections::BTreeMap, fmt, path::Path};

pub use model::{
    Action, BudgetConfig, CapOverrides, Permission, ProviderPoolPolicy, ProviderPoolQuota,
    ResolvedWorkflowConfig, ReviewConfig, SelfUpdateConfig, Step, Workflow, WorkflowForge,
};
pub use paths::{resolve_secret_file_path, validate_trusted_dir};
pub use profile::{Harness, Profile, ResolvedProfile, StepProfileSelection};
pub use prompt::{PromptPart, PromptRequest, RenderedPrompt, render_prompt};
pub use provenance::{FieldResolution, WorkflowResolution};
pub use sources::{SourceCatalog, SourceContexts, SourcePlanning, SourceScope};
pub use webhook::{ContextConfig, WebhookDestinationConfig};

use model::Document;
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
    document: Document,
    sources: SourceCatalog,
    directory: TrustedDirectory,
}

impl WorkflowConfig {
    /// Loads and validates shared configuration outside analyzed worktrees.
    ///
    /// # Errors
    /// Returns a diagnostic for untrusted paths, unreadable files or invalid configuration.
    pub fn load(directory: &Path) -> Result<Self, ConfigError> {
        let mut directory = TrustedDirectory::open(directory)?;
        if !directory.exists_in_root("sources.toml") && directory.exists_in_root("sources.json") {
            return fail(format!(
                "legacy sources.json found in {}; JSON configuration is no longer supported. Run `agent-supervisor migrate --config-dir {}` to convert to TOML",
                directory.root().display(),
                directory.root().display(),
            ));
        }
        let sources: SourceCatalog = toml::from_str(&directory.read("sources.toml")?)
            .map_err(|error| ConfigError(format!("sources.toml: {error}")))?;
        sources.validate()?;
        directory.exclude_worktrees(&sources.contexts)?;
        let mut document: Document = toml::from_str(&directory.read("workflows.toml")?)
            .map_err(|error| ConfigError(format!("workflows.toml: {error}")))?;
        for (name, profile) in &mut document.profiles {
            profile::validate_definition(name, profile)?;
            if let Some(settings) = &mut profile.settings {
                *settings = directory.canonical_external_file(settings)?;
            }
        }
        let config = Self {
            document,
            sources,
            directory,
        };
        config.validate()?;
        Ok(config)
    }

    /// Renders a prompt from this validated configuration snapshot.
    ///
    /// # Errors
    /// Returns invalid step, scope, template or missing value diagnostics.
    pub fn render_prompt(
        &self,
        request: PromptRequest<'_>,
        values: &std::collections::BTreeMap<String, String>,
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
    pub const fn max_grok_bot_usage_percent(&self) -> Option<f64> {
        self.document.global.budget.max_grok_bot_usage_percent
    }

    #[must_use]
    pub const fn self_update(&self) -> Option<&SelfUpdateConfig> {
        self.document.global.self_update.as_ref()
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
        &self.sources.contexts
    }

    #[must_use]
    pub fn planning_new_starts_per_pass(&self) -> Option<usize> {
        self.sources
            .planning
            .as_ref()
            .and_then(|planning| planning.caps.new_starts_per_pass)
    }

    /// Resolves global, context/forge, owner and repository fields in that order.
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
}
