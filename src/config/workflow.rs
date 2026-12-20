use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::{
    Action, ConfigError, Step, Workflow, WorkflowConfig, fail, sources::identifier,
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
        if !known_variable(config, variable) {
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
            template_variables(config, label, step, &prompt)?;
        }
        None if step.action == Some(Action::Agent) => {
            return fail(format!("{label}: missing prompt for agent action"));
        }
        None => {}
    }
    for condition in step.when.iter().flatten() {
        template_variables(config, label, step, condition)?;
    }
    Ok(())
}

fn known_variable(config: &WorkflowConfig, variable: &str) -> bool {
    if [
        "repo",
        "ticket.id",
        "ticket.title",
        "ticket.description",
        "ticket.acceptance",
        "ticket.links",
        "pr.id",
        "pr.title",
        "pr.description",
        "pr.url",
        "pr.head",
        "pr.base",
        "pr.author",
    ]
    .contains(&variable)
    {
        return true;
    }
    let parts: Vec<_> = variable.split('.').collect();
    matches!(parts.as_slice(), ["steps", workflow, step, "result"]
        if config.document.workflows.get(*workflow).is_some_and(|value| value.steps.contains_key(*step)))
}

fn template_variables(
    config: &WorkflowConfig,
    label: &str,
    step: &Step,
    mut text: &str,
) -> Result<(), ConfigError> {
    while let Some((before, after)) = text.split_once("{{") {
        if before.contains("}}") {
            return fail(format!("{label}: unmatched variable delimiter"));
        }
        let (variable, rest) = after
            .split_once("}}")
            .ok_or_else(|| ConfigError(format!("{label}: unterminated variable")))?;
        let variable = variable.trim();
        if !known_variable(config, variable) {
            return fail(format!("{label}: unknown variable {variable:?}"));
        }
        if step
            .variables
            .as_ref()
            .is_some_and(|allowed| !allowed.iter().any(|name| name == variable))
        {
            return fail(format!(
                "{label}: variable {variable:?} is not declared in variables"
            ));
        }
        text = rest;
    }
    if text.contains("}}") {
        return fail(format!("{label}: unmatched variable delimiter"));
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
