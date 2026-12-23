use super::{ConfigError, WorkflowConfig, WorkflowResolution};
pub use agent_supervisor_store::profile::{Harness, Profile, ResolvedProfile};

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

pub(super) fn validate_definition(name: &str, profile: &Profile) -> Result<(), ConfigError> {
    agent_supervisor_store::profile::validate_definition(name, profile).map_err(ConfigError)
}
