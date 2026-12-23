use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::{
    Action, ConfigError, Step, Workflow, WorkflowConfig, fail, sources::identifier, template,
    validation::unique,
};

pub(super) fn validate(
    config: &WorkflowConfig,
    name: &str,
    workflow: &Workflow,
) -> Result<(), ConfigError> {
    if workflow.steps.is_empty() {
        return fail(format!("workflow {name}: no steps declared"));
    }
    for (id, step) in &workflow.steps {
        let label = format!("workflow {name} step {id}");
        if !identifier(id) {
            return fail(format!("{label}: invalid step identity"));
        }
        if step.action.is_none() || step.on.is_none() || step.priority.is_none() {
            return fail(format!("{label}: on, priority and action are required"));
        }
        validate_step_profiles(config, &label, step, true)?;
        if step.max_visits == Some(0) {
            return fail(format!("{label}: max_visits must be positive"));
        }
        for skill in step.skills.iter().flatten() {
            if !config.document.skills.contains(skill) {
                return fail(format!("{label}: unknown skill reference {skill:?}"));
            }
        }
        for values in [
            &step.on,
            &step.when,
            &step.skills,
            &step.variables,
            &step.required_variables,
        ]
        .into_iter()
        .flatten()
        {
            unique(values, &label)?;
            if values.iter().any(|value| value.trim().is_empty()) {
                return fail(format!("{label}: empty list entry"));
            }
        }
        for (event, target) in &step.next {
            if !identifier(event) || target.trim().is_empty() {
                return fail(format!(
                    "{label}: transition {event:?} without target or with invalid event"
                ));
            }
            if !workflow.steps.contains_key(target) {
                return fail(format!(
                    "{label}: transition {event:?} has unknown target {target:?}"
                ));
            }
        }
        validate_variables(config, &label, step)?;
    }
    validate_cycles(name, workflow)
}

pub(super) fn validate_step_profiles(
    config: &WorkflowConfig,
    label: &str,
    step: &Step,
    require_agent_action: bool,
) -> Result<(), ConfigError> {
    if step.profile.is_some() && step.profiles.is_some() {
        return fail(format!(
            "{label}: cannot set both profile and profiles on the same step"
        ));
    }
    if let Some(profile) = &step.profile {
        if !identifier(profile) {
            return fail(format!("{label}: invalid profile {profile:?}"));
        }
        if !config.document.profiles.contains_key(profile) {
            return fail(format!("{label}: unknown profile {profile:?}"));
        }
        if require_agent_action && step.action != Some(Action::Agent) {
            return fail(format!("{label}: profiles require an agent action"));
        }
    }
    if let Some(profiles) = &step.profiles {
        if profiles.is_empty() {
            return fail(format!("{label}: profiles list must not be empty"));
        }
        unique(profiles, &format!("{label} profile"))?;
        for profile in profiles {
            if !identifier(profile) {
                return fail(format!("{label}: invalid profile {profile:?}"));
            }
            if !config.document.profiles.contains_key(profile) {
                return fail(format!("{label}: unknown profile {profile:?}"));
            }
        }
        if require_agent_action && step.action != Some(Action::Agent) {
            return fail(format!("{label}: profiles require an agent action"));
        }
    }
    Ok(())
}

fn validate_variables(
    config: &WorkflowConfig,
    label: &str,
    step: &Step,
) -> Result<(), ConfigError> {
    for variable in step
        .variables
        .iter()
        .chain(&step.required_variables)
        .flatten()
    {
        if !template::known_variable(config, variable) {
            return fail(format!("{label}: unknown variable {variable:?}"));
        }
    }
    for required in step.required_variables.iter().flatten() {
        if step
            .variables
            .as_ref()
            .is_none_or(|allowed| !allowed.contains(required))
        {
            return fail(format!(
                "{label}: required variable {required:?} is not declared in variables"
            ));
        }
    }
    match &step.prompt {
        Some(path) => {
            if !std::path::Path::new(path)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            {
                return fail(format!(
                    "{label}: prompt must reference a Markdown .md file"
                ));
            }
            let prompt = config
                .directory
                .read(path)
                .map_err(|error| ConfigError(format!("{label}: prompt {path:?}: {error}")))?;
            if prompt.trim().is_empty() {
                return fail(format!("{label}: missing prompt content"));
            }
            template::validate(config, step, &prompt)
                .map_err(|error| ConfigError(format!("{label}: {error}")))?;
        }
        None if step.action == Some(Action::Agent) => {
            return fail(format!("{label}: missing prompt for agent action"));
        }
        None => {}
    }
    for condition in step.when.iter().flatten() {
        template::validate(config, step, condition)
            .map_err(|error| ConfigError(format!("{label}: {error}")))?;
    }
    Ok(())
}

fn validate_cycles(name: &str, workflow: &Workflow) -> Result<(), ConfigError> {
    let mut incoming: BTreeMap<_, usize> = workflow
        .steps
        .iter()
        .filter(|(_, step)| step.max_visits.is_none())
        .map(|(id, _)| (id, 0))
        .collect();
    for (id, step) in &workflow.steps {
        if !incoming.contains_key(id) {
            continue;
        }
        for target in step.next.values() {
            if let Some(count) = incoming.get_mut(target) {
                *count += 1;
            }
        }
    }
    let mut ready: VecDeque<_> = incoming
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut visited = BTreeSet::new();
    while let Some(id) = ready.pop_front() {
        visited.insert(id);
        if let Some(step) = workflow.steps.get(id) {
            for target in step.next.values() {
                if let Some(count) = incoming.get_mut(target) {
                    *count -= 1;
                    if *count == 0 {
                        ready.push_back(target);
                    }
                }
            }
        }
    }
    if visited.len() != incoming.len() {
        return fail(format!(
            "workflow {name}: unbounded cycle; every cycle must pass through a step with positive max_visits"
        ));
    }
    Ok(())
}
