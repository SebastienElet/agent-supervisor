use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{ConfigError, WorkflowConfig, WorkflowResolution, fail, sources::identifier};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    Claude,
    Codex,
    Agy,
    Cursor,
}

impl Harness {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Cursor => "cursor",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub harness: Harness,
    pub model: String,
    pub provider_pool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedProfile {
    pub name: String,
    pub origin: String,
    pub definition: Profile,
}

impl std::fmt::Display for ResolvedProfile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "profile {} ({} / {} / {}) <- {}",
            self.name,
            self.definition.harness.as_str(),
            self.definition.model,
            self.definition.provider_pool,
            self.origin
        )
    }
}

impl WorkflowResolution {
    #[must_use]
    pub fn profile(&self, workflow: &str, step: &str) -> Option<ResolvedProfile> {
        let name = self
            .resolved
            .workflows
            .get(workflow)?
            .steps
            .get(step)?
            .profile
            .as_ref()?;
        let definition = self.resolved.profiles.get(name)?.clone();
        let origin = self
            .fields
            .get(&format!("steps.{workflow}.{step}.profile"))?
            .winner
            .clone();
        Some(ResolvedProfile {
            name: name.clone(),
            origin,
            definition,
        })
    }
}

pub(super) fn validate(
    config: &WorkflowConfig,
    name: &str,
    profile: &Profile,
) -> Result<(), ConfigError> {
    validate_definition(name, profile)?;
    if let Some(settings) = &profile.settings {
        config.directory.canonical_external_file(settings)?;
    }
    Ok(())
}

pub fn validate_definition(name: &str, profile: &Profile) -> Result<(), ConfigError> {
    if !identifier(name) || !identifier(&profile.provider_pool) {
        return fail(format!(
            "profile {name:?}: invalid profile or provider pool identity"
        ));
    }
    if profile.model.is_empty()
        || profile.model.starts_with('-')
        || !profile
            .model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte))
    {
        return fail(format!("profile {name:?}: invalid model identity"));
    }
    let expected_pool = match profile.harness {
        Harness::Codex => Some("codex"),
        Harness::Agy => Some("antigravity"),
        Harness::Cursor => Some("cursor"),
        Harness::Claude => None,
    };
    if expected_pool.is_some_and(|pool| pool != profile.provider_pool) {
        return fail(format!(
            "profile {name:?}: unsupported harness/provider pool combination"
        ));
    }
    if let Some(settings) = &profile.settings {
        if profile.harness != Harness::Claude {
            return fail(format!(
                "profile {name:?}: settings are supported only by Claude"
            ));
        }
        if !settings.is_absolute() {
            return fail("profile settings path must be absolute");
        }
    }
    Ok(())
}
