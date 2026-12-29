use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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

    #[must_use]
    pub const fn skill_invocation_prefix(self) -> &'static str {
        match self {
            Self::Claude | Self::Agy | Self::Cursor => "/",
            Self::Codex => "$",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub harness: Harness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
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
        match self.definition.model.as_deref() {
            Some(model) => write!(
                formatter,
                "profile {} ({} / {} / {}) <- {}",
                self.name,
                self.definition.harness.as_str(),
                model,
                self.definition.provider_pool,
                self.origin
            ),
            None => write!(
                formatter,
                "profile {} ({} / {}) <- {}",
                self.name,
                self.definition.harness.as_str(),
                self.definition.provider_pool,
                self.origin
            ),
        }
    }
}

#[must_use]
pub fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

/// # Errors
/// Returns the diagnostic for an invalid identity, harness, pool or settings path.
pub fn validate_definition(name: &str, profile: &Profile) -> Result<(), String> {
    if !identifier(name) || !identifier(&profile.provider_pool) {
        return Err(format!(
            "profile {name:?}: invalid profile or provider pool identity"
        ));
    }
    if let Some(model) = &profile.model
        && (model.is_empty()
            || model.starts_with('-')
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte)))
    {
        return Err(format!("profile {name:?}: invalid model identity"));
    }
    let expected_pool = match profile.harness {
        Harness::Codex => Some("codex"),
        Harness::Agy => Some("antigravity"),
        Harness::Cursor => Some("cursor"),
        Harness::Claude => None,
    };
    if expected_pool.is_some_and(|pool| pool != profile.provider_pool) {
        return Err(format!(
            "profile {name:?}: unsupported harness/provider pool combination"
        ));
    }
    if let Some(settings) = &profile.settings {
        if profile.harness != Harness::Claude {
            return Err(format!(
                "profile {name:?}: settings are supported only by Claude"
            ));
        }
        if !settings.is_absolute() {
            return Err("profile settings path must be absolute".into());
        }
    }
    Ok(())
}
