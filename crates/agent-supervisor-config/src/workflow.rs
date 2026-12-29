use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::{
    Action, ConfigError, Step, Workflow, WorkflowConfig, fail, sources::identifier, template,
    validation::unique,
};

pub(crate) fn validate(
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
        let (Some(_), Some(_), Some(_)) = (&step.action, &step.on, &step.priority) else {
            return fail(format!("{label}: on, priority and action are required"));
        };
        validate_step_profiles(config, &label, step, true)?;
        if step.max_visits == Some(0) {
            return fail(format!("{label}: max_visits must be positive"));
        }
        if let Some(skill) = step
            .skills
            .iter()
            .flatten()
            .find(|skill| !config.document.skills.contains(*skill))
        {
            return fail(format!("{label}: unknown skill reference {skill:?}"));
        }
        for values in [
            &step.on,
            &step.when,
            &step.skills,
            &step.prompt_files,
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
        validate_entry_skill(config, &label, step)?;
    }
    validate_cycles(name, workflow)
}

pub(crate) fn validate_step_profiles(
    config: &WorkflowConfig,
    label: &str,
    step: &Step,
    require_agent_action: bool,
) -> Result<(), ConfigError> {
    let profiles = match (&step.profile, &step.profiles) {
        (Some(_), Some(_)) => {
            return fail(format!(
                "{label}: cannot set both profile and profiles on the same step"
            ));
        }
        (Some(profile), None) => std::slice::from_ref(profile),
        (None, Some(profiles)) => {
            if profiles.is_empty() {
                return fail(format!("{label}: profiles list must not be empty"));
            }
            unique(profiles, &format!("{label} profile"))?;
            profiles.as_slice()
        }
        (None, None) => return Ok(()),
    };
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
    Ok(())
}

fn validate_variables(
    config: &WorkflowConfig,
    label: &str,
    step: &Step,
) -> Result<(), ConfigError> {
    if let Some(variable) = step
        .variables
        .iter()
        .chain(&step.required_variables)
        .flatten()
        .find(|variable| !template::known_variable(config, variable))
    {
        return fail(format!("{label}: unknown variable {variable:?}"));
    }
    if let Some(required) = step.required_variables.iter().flatten().find(|required| {
        step.variables
            .as_ref()
            .is_none_or(|allowed| !allowed.contains(*required))
    }) {
        return fail(format!(
            "{label}: required variable {required:?} is not declared in variables"
        ));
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
    if let Some(files) = &step.prompt_files {
        if !files.is_empty() && step.prompt.is_none() {
            return fail(format!("{label}: prompt_files requires prompt"));
        }
        for path in files {
            let content = config
                .directory
                .read_markdown_file(path)
                .map_err(|error| ConfigError(format!("{label}: prompt_file {path:?}: {error}")))?;
            if content.trim().is_empty() {
                return fail(format!(
                    "{label}: prompt_file {path:?}: missing prompt content"
                ));
            }
        }
    }
    for condition in step.when.iter().flatten() {
        template::validate(config, step, condition)
            .map_err(|error| ConfigError(format!("{label}: {error}")))?;
    }
    Ok(())
}

fn valid_skill_name(skill: &str) -> bool {
    skill.split(':').all(identifier)
}

fn validate_entry_skill(
    config: &WorkflowConfig,
    label: &str,
    step: &Step,
) -> Result<(), ConfigError> {
    if let Some(skill) = &step.entry_skill {
        if step.action != Some(Action::Agent) {
            return fail(format!("{label}: entry_skill requires an agent action"));
        }
        if skill.starts_with('/') || skill.starts_with('$') {
            return fail(format!(
                "{label}: entry_skill {skill:?} must be a bare skill name without a leading '/' or '$'"
            ));
        }
        if !valid_skill_name(skill) {
            return fail(format!("{label}: invalid entry_skill {skill:?}"));
        }
        if !config.document.skills.contains(skill) {
            return fail(format!("{label}: unknown entry_skill reference {skill:?}"));
        }
        if step
            .skills
            .as_ref()
            .is_none_or(|skills| !skills.contains(skill))
        {
            return fail(format!(
                "{label}: entry_skill {skill:?} is not declared in skills"
            ));
        }
    }
    if let Some(args) = &step.entry_skill_args {
        if step.entry_skill.is_none() {
            return fail(format!("{label}: entry_skill_args requires entry_skill"));
        }
        if args.trim().is_empty() {
            return fail(format!("{label}: entry_skill_args must not be empty"));
        }
        if args.chars().any(char::is_control) {
            return fail(format!(
                "{label}: entry_skill_args must be a single line without control characters"
            ));
        }
        let parts = template::validate(config, step, args)
            .map_err(|error| ConfigError(format!("{label}: {error}")))?;
        for part in parts {
            if let template::Part::Variable(variable) = part
                && !template::is_invocation_safe_variable(variable)
            {
                return fail(format!(
                    "{label}: entry_skill_args variable {variable:?} is not allowed in a direct skill invocation"
                ));
            }
        }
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
    for target in workflow
        .steps
        .values()
        .filter(|step| step.max_visits.is_none())
        .flat_map(|step| step.next.values())
    {
        if let Some(count) = incoming.get_mut(target) {
            *count += 1;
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
        let Some(step) = workflow.steps.get(id) else {
            continue;
        };
        for target in step.next.values() {
            if let Some(count) = incoming.get_mut(target) {
                *count -= 1;
                if *count == 0 {
                    ready.push_back(target);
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
