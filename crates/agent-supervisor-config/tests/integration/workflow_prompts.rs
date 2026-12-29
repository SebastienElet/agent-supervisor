use std::{collections::BTreeMap, error::Error};

use agent_supervisor_config::{PromptRequest, WorkflowForge, render_prompt};

use crate::workflow_support::Harness;

pub(crate) const fn request<'a>(
    repository: &'a str,
    workflow: &'a str,
    step: &'a str,
) -> PromptRequest<'a> {
    PromptRequest {
        context: "work",
        forge: WorkflowForge::Github,
        repository,
        bot: Some("work-bot"),
        workflow,
        step,
    }
}

pub(crate) fn assert_render_error(
    harness: &Harness,
    selection: PromptRequest<'_>,
    values: &BTreeMap<String, String>,
    diagnostic: &str,
) -> Result<(), Box<dyn Error>> {
    let error = render_prompt(&harness.0, selection, values)
        .err()
        .ok_or("invalid prompt request was accepted")?
        .to_string();
    assert!(error.contains(diagnostic), "{error}");
    Ok(())
}

mod rendering;
mod validation;
