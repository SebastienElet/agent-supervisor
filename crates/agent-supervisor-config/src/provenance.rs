use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use agent_supervisor_planning::CapacityCaps;

use super::{
    BudgetConfig, CapOverrides, ConfigError, Permission, ResolvedWorkflowConfig, SelfUpdateConfig,
    WorkflowConfig, WorkflowForge, model::Settings,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldResolution {
    pub value: Value,
    pub winner: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkflowResolution {
    pub resolved: ResolvedWorkflowConfig,
    pub fields: BTreeMap<String, FieldResolution>,
}

impl WorkflowConfig {
    /// Resolves configuration and reports the winning rule for each field.
    ///
    /// # Errors
    /// Returns a diagnostic for invalid configuration or an undeclared identity.
    pub fn resolve_with_origins(
        &self,
        context: &str,
        forge: WorkflowForge,
        repository: &str,
        bot: Option<&str>,
    ) -> Result<WorkflowResolution, ConfigError> {
        self.validate()?;
        self.resolution(context, forge, repository, bot)
    }
}

pub(crate) fn initial(
    resolved: &ResolvedWorkflowConfig,
    global_caps: &CapOverrides,
    budget: &BudgetConfig,
    self_update: Option<&SelfUpdateConfig>,
    prohibited: &[Permission],
) -> Result<BTreeMap<String, FieldResolution>, ConfigError> {
    let mut fields = BTreeMap::new();
    flatten(
        &mut fields,
        "caps",
        &value(&CapacityCaps::default())?,
        "default",
    );
    flatten(&mut fields, "caps", &value(global_caps)?, "global.caps");
    flatten(&mut fields, "budget", &value(budget)?, "global.budget");
    if let Some(self_update) = self_update {
        flatten(
            &mut fields,
            "self_update",
            &value(self_update)?,
            "global.self_update",
        );
    }
    flatten(
        &mut fields,
        "permissions",
        &value(&resolved.permissions)?,
        "global.defaults",
    );
    flatten(
        &mut fields,
        "prohibited",
        &value(&prohibited)?,
        "global.prohibited",
    );
    for (name, profile) in &resolved.profiles {
        flatten(
            &mut fields,
            &format!("profiles.{name}"),
            &value(profile)?,
            "global.profile",
        );
    }
    for (name, pool) in &resolved.provider_pools {
        flatten(
            &mut fields,
            &format!("provider_pools.{name}"),
            &value(pool)?,
            "global.provider_pool",
        );
    }
    for (name, workflow) in &resolved.workflows {
        for (step, definition) in &workflow.steps {
            flatten(
                &mut fields,
                &format!("steps.{name}.{step}"),
                &value(definition)?,
                "global.workflow",
            );
        }
    }
    Ok(fields)
}

pub(crate) fn record(
    fields: &mut BTreeMap<String, FieldResolution>,
    settings: &Settings,
    winner: &str,
) -> Result<(), ConfigError> {
    flatten(fields, "", &value(settings)?, winner);
    for (workflow, steps) in &settings.steps {
        for (step, patch) in steps {
            if patch.profile.is_some() {
                fields.remove(&format!("steps.{workflow}.{step}.profiles"));
            } else if patch.profiles.is_some() {
                fields.remove(&format!("steps.{workflow}.{step}.profile"));
            }
        }
    }
    Ok(())
}

fn value(value: &impl Serialize) -> Result<Value, ConfigError> {
    serde_json::to_value(value)
        .map_err(|error| ConfigError(format!("cannot describe configuration: {error}")))
}

fn flatten(
    fields: &mut BTreeMap<String, FieldResolution>,
    path: &str,
    value: &Value,
    winner: &str,
) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                flatten(fields, &path, value, winner);
            }
        }
        Value::Null => {}
        value @ (Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_)) => {
            fields.insert(
                path.to_owned(),
                FieldResolution {
                    value: value.clone(),
                    winner: winner.to_owned(),
                },
            );
        }
    }
}
