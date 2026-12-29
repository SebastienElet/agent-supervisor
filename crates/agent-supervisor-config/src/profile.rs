use super::{ConfigError, WorkflowConfig, WorkflowResolution};
pub use agent_supervisor_domain::profile::{Harness, Profile, ResolvedProfile};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepProfileSelection {
    Single(ResolvedProfile),
    Ordered(Vec<ResolvedProfile>),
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

    #[must_use]
    pub fn profiles(&self, workflow: &str, step: &str) -> Vec<ResolvedProfile> {
        let Some(definition) = self
            .resolved
            .workflows
            .get(workflow)
            .and_then(|workflow| workflow.steps.get(step))
        else {
            return Vec::new();
        };
        if let Some(names) = &definition.profiles {
            let Some(origin) = self
                .fields
                .get(&format!("steps.{workflow}.{step}.profiles"))
                .map(|field| field.winner.clone())
            else {
                return Vec::new();
            };
            names
                .iter()
                .filter_map(|name| {
                    Some(ResolvedProfile {
                        name: name.clone(),
                        origin: origin.clone(),
                        definition: self.resolved.profiles.get(name)?.clone(),
                    })
                })
                .collect()
        } else {
            self.profile(workflow, step).into_iter().collect()
        }
    }

    #[must_use]
    pub fn profile_selection(&self, workflow: &str, step: &str) -> Option<StepProfileSelection> {
        let definition = self.resolved.workflows.get(workflow)?.steps.get(step)?;
        if definition.profiles.is_some() {
            let profiles = self.profiles(workflow, step);
            (!profiles.is_empty()).then_some(StepProfileSelection::Ordered(profiles))
        } else {
            self.profile(workflow, step)
                .map(StepProfileSelection::Single)
        }
    }
}

pub(crate) fn validate(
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

pub(crate) fn validate_definition(name: &str, profile: &Profile) -> Result<(), ConfigError> {
    agent_supervisor_domain::profile::validate_definition(name, profile).map_err(ConfigError)
}
