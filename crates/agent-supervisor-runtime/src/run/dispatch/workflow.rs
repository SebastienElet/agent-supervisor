mod execution_context;
mod selection;
mod values;

use std::path::Path;

use selection::first_unmet_condition;
pub(in crate::run) use selection::resolved_step_for_candidate;
pub(super) use selection::{
    can_locally_handle_ci_failed, human_step_ready, is_linear_ticket, matching_step, selected_step,
};

use agent_supervisor_config::{
    Action, Harness, PromptRequest, ResolvedProfile, ResolvedWorkflowConfig, Step,
    StepProfileSelection, WorkflowConfig, WorkflowResolution,
};
use agent_supervisor_domain::{CommitSha, RepositoryId};
use agent_supervisor_planning::{Candidate, CandidateKind};
use agent_supervisor_process::route::Agent;
use agent_supervisor_store::store::MachineState;

use super::{DispatchConfig, DispatchPorts, DispatchRepository, error};
use crate::run::{RunError, WakeupBatch};

pub(super) struct EntrySkillDispatch {
    pub harness: Harness,
    pub skill: String,
    pub invocation: String,
    pub context: String,
}

pub(super) enum LaunchPrompt {
    Direct(String),
    EntrySkill(EntrySkillDispatch),
}

pub(super) struct Launch {
    pub profile: Option<ResolvedProfile>,
    pub workflow: String,
    pub step: String,
    pub definition: Step,
    pub prompt: LaunchPrompt,
    pub branch: String,
}

impl Launch {
    pub(super) fn into_execution(
        self,
        candidate: &Candidate,
        terminal_id: &str,
        runtime: agent_supervisor_domain::HerdrRuntime,
    ) -> (super::Execution, LaunchPrompt) {
        let expects_pr = self.definition.next.contains_key("pr_opened");
        (
            super::Execution {
                profile: self.profile,
                decision_id: candidate.id.clone(),
                workflow: self.workflow,
                step: self.step,
                terminal_id: terminal_id.to_owned(),
                runtime,
                before_seq: 0,
                before_completion: None,
                submitted: false,
                verified: false,
                expects_pr,
                completion: None,
            },
            self.prompt,
        )
    }
}

pub(super) enum ResolveOutcome {
    Ready(Box<(Launch, ResolvedWorkflowConfig)>),
    Skip,
    PrHeadChanged(CommitSha),
}

pub(super) fn resolve(
    config: &DispatchConfig,
    ports: DispatchPorts<'_>,
    batch: &WakeupBatch,
    candidate: &Candidate,
    state: &MachineState,
    planned: Option<&ResolvedProfile>,
    state_root: &Path,
) -> Result<ResolveOutcome, RunError> {
    let Some(repo) = candidate.repository.as_ref() else {
        return Err(error("missing repository"));
    };
    let Some(entry) = config.entry(repo) else {
        return Err(error("repository has no trusted checkout"));
    };
    let loaded = config.load_config()?;
    let resolution = loaded
        .resolve_with_origins(
            &entry.context,
            entry.forge,
            repo.as_str(),
            entry.bot.as_deref(),
        )
        .map_err(|failure| error(failure.to_string()))?;
    let (name, id, step) = select(&resolution.resolved, entry, batch, candidate, state)?;
    let profile = match_planned_profile(&resolution, &name, &id, planned)?;
    let resolved = resolution.resolved;
    if resolved.review.as_ref().is_some_and(|settings| {
        settings.workflow == name || candidate.kind == CandidateKind::Review
    }) {
        return Err(error(
            "configured review workflow is owned by the engine; use the review command",
        ));
    }
    if step.action != Some(Action::Agent) {
        let launch = Launch {
            profile,
            workflow: name,
            step: id,
            definition: step,
            prompt: LaunchPrompt::Direct(String::new()),
            branch: String::new(),
        };
        return Ok(ResolveOutcome::Ready(Box::new((launch, resolved))));
    }
    let (mut values, branch) =
        match values::resolve_values(ports.forge, ports.linear, entry, batch, candidate, state)? {
            values::ResolvedValues::Ready { values, branch } => (values, branch),
            values::ResolvedValues::PrHeadChanged(live_head) => {
                return Ok(ResolveOutcome::PrHeadChanged(live_head));
            }
        };
    if !super::scope::allows_target(
        &resolved,
        candidate.kind,
        values.get("pr.base").map(String::as_str),
        values.get("pr.author").map(String::as_str),
    ) {
        return Ok(ResolveOutcome::Skip);
    }
    for (key, result) in state
        .planning()
        .step_results
        .get(&candidate.work_id)
        .into_iter()
        .flatten()
    {
        values.insert(key.clone(), result.clone());
    }
    values.retain(|key, _| {
        step.variables
            .as_ref()
            .is_some_and(|allowed| allowed.contains(key))
    });
    let rendered = loaded
        .render_prompt(
            PromptRequest {
                context: &entry.context,
                forge: entry.forge,
                repository: repo.as_str(),
                bot: entry.bot.as_deref(),
                workflow: &name,
                step: &id,
            },
            &values,
        )
        .map_err(|failure| error(failure.to_string()))?;
    let prompt = build_launch_prompt(
        &rendered,
        profile.as_ref(),
        batch,
        candidate,
        state,
        state_root,
    )?;
    let launch = Launch {
        profile,
        workflow: name,
        step: id,
        definition: step,
        prompt,
        branch,
    };
    Ok(ResolveOutcome::Ready(Box::new((launch, resolved))))
}

fn build_launch_prompt(
    rendered: &agent_supervisor_config::RenderedPrompt,
    profile: Option<&ResolvedProfile>,
    batch: &WakeupBatch,
    candidate: &Candidate,
    state: &MachineState,
    state_root: &Path,
) -> Result<LaunchPrompt, RunError> {
    let mut body = rendered.to_markdown();
    if candidate.kind == CandidateKind::Review {
        super::direct_review::append_continuation_note(state, batch.decisions.first(), &mut body);
    }
    let scope = if candidate.kind != CandidateKind::Review
        && super::ci::pull_request(batch, state).is_none()
        && is_linear_ticket(batch.decisions.first(), candidate)
    {
        execution_context::ExecutionContextScope::LinearTicket
    } else {
        execution_context::ExecutionContextScope::Standard
    };
    execution_context::append_execution_context(&mut body, &candidate.id, state_root, scope)?;
    if let Some(entry_skill) = rendered.entry_skill() {
        let harness = dispatch_harness(profile, batch.route.agent)?;
        Ok(LaunchPrompt::EntrySkill(EntrySkillDispatch {
            harness,
            skill: entry_skill.skill.clone(),
            invocation: entry_skill.format_for_harness(harness),
            context: body,
        }))
    } else {
        Ok(LaunchPrompt::Direct(body))
    }
}

fn dispatch_harness(profile: Option<&ResolvedProfile>, agent: Agent) -> Result<Harness, RunError> {
    if let Some(profile) = profile {
        return Ok(profile.definition.harness);
    }
    match agent {
        Agent::Codex => Ok(Harness::Codex),
        Agent::Agy => Ok(Harness::Agy),
        Agent::Grok => Ok(Harness::Cursor),
        Agent::None => Err(error("no eligible agent")),
    }
}

fn match_planned_profile(
    resolution: &WorkflowResolution,
    workflow: &str,
    step: &str,
    planned: Option<&ResolvedProfile>,
) -> Result<Option<ResolvedProfile>, RunError> {
    match (resolution.profile_selection(workflow, step), planned) {
        (None, None) => Ok(None),
        (Some(StepProfileSelection::Single(resolved)), Some(chosen)) if resolved == *chosen => {
            Ok(Some(resolved))
        }
        (Some(StepProfileSelection::Ordered(list)), Some(chosen))
            if list.iter().any(|entry| entry == chosen) =>
        {
            Ok(Some(chosen.clone()))
        }
        _ => Err(error(
            "workflow profile changed after planning; review required",
        )),
    }
}

fn select(
    resolved: &ResolvedWorkflowConfig,
    entry: &DispatchRepository,
    batch: &WakeupBatch,
    candidate: &Candidate,
    state: &MachineState,
) -> Result<(String, String, Step), RunError> {
    let (name, id, step) = selected_step(resolved, candidate, batch.decisions.first(), state)
        .map_err(|event| error(format!("no resolved workflow step for {event}")))?;
    if let Some(condition) = first_unmet_condition(entry, candidate, batch.decisions.first(), step)
    {
        return Err(error(format!("unmet workflow condition {condition:?}")));
    }
    if candidate.kind != CandidateKind::Review
        && step.max_visits.is_some_and(|maximum| {
            state
                .planning()
                .step_visits
                .get(&format!("{}:{name}:{id}", candidate.work_id))
                .copied()
                .unwrap_or(0)
                >= maximum
        })
    {
        return Err(error(
            "workflow step visit limit reached; human intervention required",
        ));
    }
    Ok(((*name).clone(), (*id).clone(), (*step).clone()))
}

fn resolve_workflow(
    loaded: &WorkflowConfig,
    entry: &DispatchRepository,
    repo: &RepositoryId,
) -> Result<ResolvedWorkflowConfig, RunError> {
    loaded
        .resolve(
            &entry.context,
            entry.forge,
            repo.as_str(),
            entry.bot.as_deref(),
        )
        .map_err(|failure| error(failure.to_string()))
}

pub(super) fn resolve_checkout<'a, 'b>(
    config: &'a DispatchConfig,
    candidate: &'b Candidate,
) -> Result<(&'b RepositoryId, &'a DispatchRepository), RunError> {
    let Some(repo) = candidate.repository.as_ref() else {
        return Err(error("missing repository"));
    };
    let Some(entry) = config.entry(repo) else {
        return Err(error("repository has no trusted checkout"));
    };
    if !entry.checkout.is_absolute() {
        return Err(error("trusted checkout path must be absolute"));
    }
    Ok((repo, entry))
}
