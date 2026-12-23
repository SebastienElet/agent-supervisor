use agent_supervisor_domain::RepositoryId;
use agent_supervisor_forge::priority::{PriorityPort, github_target};
use agent_supervisor_planning::{Candidate, CandidateKind, Priority, Reason, RepositoryPolicy};
use agent_supervisor_process::herdr::HerdrControlPort;
use agent_supervisor_store::store::StateStore;

use crate::{
    observations::Observations,
    plan::{Plan, PlanPolicy, plan},
    run::sources::RunSources,
};

#[must_use]
pub fn is_writable(policy: &PlanPolicy, repository: Option<&RepositoryId>) -> bool {
    repository
        .and_then(|repo| policy.repositories.get(repo))
        .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
}

/// Checks whether a candidate can be started as a guarded one-off pass under `policy`.
///
/// # Errors
/// Returns an error if planning inputs are missing or the candidate is blocked by guards.
pub fn check_start_candidate(
    planned: &Plan,
    policy: &PlanPolicy,
    candidate: &Candidate,
) -> Result<(), String> {
    let input = planned
        .input
        .as_ref()
        .ok_or("Planning inputs unavailable")?;
    let mut scoped_policy = policy.clone();
    scoped_policy.only_work = Some(candidate.work_id.clone());
    let replanned = plan(
        &input.snapshot,
        &scoped_policy,
        &input.state,
        &input.evaluated_at,
    )
    .map_err(|error| error.to_string())?;
    let item = replanned
        .items
        .iter()
        .find(|item| item.candidate.id == candidate.id)
        .ok_or("Selected item is no longer available")?;
    if item.reason != Reason::Selected {
        return Err(format!("Start blocked: {}", item.explanation));
    }
    Ok(())
}

/// Writes an operator priority update through the provided [`PriorityPort`] after verifying
/// repository write authorization and target uniqueness.
///
/// # Errors
/// Returns an error if the target is read-only/dry-run, lacks a unique target, or the forge
/// write fails or is unconfirmed.
pub fn write_priority(
    sources: &RunSources,
    dry_run: bool,
    candidate: &Candidate,
    repository: Option<&RepositoryId>,
    priority: Priority,
    writer: &dyn PriorityPort,
) -> Result<String, String> {
    if dry_run || !is_writable(&sources.planning, repository) {
        return Err(
            "DISABLED: observe, unresolved repository or dry-run priority write".to_owned(),
        );
    }
    if candidate.kind == CandidateKind::LinearIssue {
        let targets = sources
            .planning
            .linear_targets
            .get(&candidate.work_id)
            .ok_or("Arbitrate a unique Linear target first")?;
        if targets.is_empty() || targets.iter().any(|repo| Some(repo) != repository) {
            return Err("Arbitrate a unique Linear target first".to_owned());
        }
        return writer.set_linear_priority(
            &candidate.work_id,
            sources.linear_workspace.as_deref(),
            priority,
        );
    }
    let (repo, number) = github_target(candidate)?;
    writer.set_github_priority(&repo, number, priority)
}

/// Resolves the unique observed Herdr pane for an inspected item/session and focuses it.
///
/// # Errors
/// Returns an error if no unique Herdr session or pane is observed, or focusing fails.
pub fn join_session(
    store: &StateStore,
    terminal_id: Option<&str>,
    work_id: Option<&str>,
    herdr: &dyn HerdrControlPort,
) -> Result<String, String> {
    let state = store.load_state().map_err(|error| error.to_string())?;
    let observations = Observations::load(store.paths()).map_err(|error| error.to_string())?;
    let sessions = observations
        .agents
        .iter()
        .filter(|agent| {
            work_id.is_some_and(|work| agent.issue_key().is_some_and(|key| key.as_str() == work))
        })
        .collect::<Vec<_>>();
    let terminal = terminal_id
        .or_else(|| {
            let work = work_id?;
            state
                .as_ref()?
                .planning()
                .executions
                .get(work)
                .map(|execution| execution.terminal_id.as_str())
                .filter(|id| !id.is_empty())
        })
        .or_else(|| {
            if let [session] = sessions.as_slice() {
                Some(session.terminal_id().as_str())
            } else {
                None
            }
        })
        .ok_or("No unique known Herdr session for this item")?;
    let pane = observations
        .agents
        .iter()
        .find(|agent| agent.terminal_id().as_str() == terminal)
        .ok_or("No observed Herdr pane for this session")?
        .pane_id();
    herdr.focus_pane(pane.as_str())?;
    Ok("Joined Herdr session".to_owned())
}
