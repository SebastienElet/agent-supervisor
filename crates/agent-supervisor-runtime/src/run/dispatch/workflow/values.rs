use std::collections::BTreeMap;

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::naming::{
    default_github_issue_branch, post_merge_validation_branch, workflow_branch,
};
use agent_supervisor_forge::dispatch::{DispatchForgePort, DispatchIssue, DispatchLinearPort};
use agent_supervisor_planning::{Candidate, StepTrigger};
use agent_supervisor_store::store::MachineState;

use super::super::{DispatchRepository, error};
use crate::run::{RunError, WakeupBatch};

pub(super) fn resolve_values(
    forge: &dyn DispatchForgePort,
    linear: &dyn DispatchLinearPort,
    entry: &DispatchRepository,
    batch: &WakeupBatch,
    candidate: &Candidate,
    state: &MachineState,
) -> Result<(BTreeMap<String, String>, String), RunError> {
    let repo = candidate
        .repository
        .as_ref()
        .ok_or_else(|| error("missing repository"))?;
    let mut values = BTreeMap::new();
    let branch = if let Some(pr) = super::super::ci::pull_request(batch, state) {
        if WorkflowForge::try_from(pr.forge()).ok() != Some(entry.forge) {
            return Err(error(
                "pull request forge does not match repository configuration",
            ));
        }
        let details = forge
            .view_pull_request(repo, pr.number().get())
            .map_err(error)?;
        if details.head_ref_oid.as_deref() != Some(pr.head_sha().as_str()) {
            return Err(error("PR head changed before dispatch"));
        }
        for (variable, value) in [
            ("pr.id", details.number),
            ("pr.title", details.title),
            ("pr.description", details.body),
            ("pr.url", details.url),
            ("pr.head", details.head_ref_oid),
            ("pr.base", details.base_ref_name),
            ("pr.author", details.author),
        ] {
            if let Some(value) = value {
                values.insert(variable.to_owned(), value);
            }
        }
        details
            .head_ref_name
            .ok_or_else(|| error("missing PR branch"))?
    } else if super::is_linear_ticket(batch.decisions.first(), candidate) {
        let details = linear.view_issue(&candidate.work_id).map_err(error)?;
        insert_ticket_values(&mut values, &candidate.work_id, details);
        if candidate.trigger == StepTrigger::PostMergeValidation
            || batch.decisions.first().is_some_and(|decision| {
                decision.kind().as_str() == crate::run::KIND_POST_MERGE_VALIDATION
            })
        {
            post_merge_validation_branch(&candidate.work_id)
        } else {
            workflow_branch(&candidate.work_id)
        }
    } else {
        let number = candidate
            .work_id
            .rsplit_once('#')
            .map(|(_, number)| number)
            .ok_or_else(|| error("ticket has no forge number"))?;
        let details = forge.view_issue(repo, number).map_err(error)?;
        insert_ticket_values(&mut values, &candidate.work_id, details);
        default_github_issue_branch(number)
    };
    Ok((values, branch))
}

fn insert_ticket_values(
    values: &mut BTreeMap<String, String>,
    work_id: &str,
    details: DispatchIssue,
) {
    values.insert("ticket.id".to_owned(), work_id.to_owned());
    for (variable, value) in [
        ("ticket.title", details.title),
        ("ticket.description", details.body),
        ("ticket.links", details.url),
        ("ticket.acceptance", details.body_text),
    ] {
        if let Some(value) = value {
            values.insert(variable.to_owned(), value);
        }
    }
}
