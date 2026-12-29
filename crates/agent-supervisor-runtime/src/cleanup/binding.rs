use agent_supervisor_domain::{CommitSha, EventId, Forge, PullRequestKey};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_store::{
    cleanup::{SessionCleanup, WorkspaceLaunch},
    planning::CompletionConfirmation,
    store::{DecisionId, DeliveryChannel, MachineState},
};

use super::CleanupInputs;

pub(super) struct BoundExecution<'a> {
    pub decision_id: &'a str,
    pub before_completion: Option<u64>,
    pub completion: Option<&'a CompletionConfirmation>,
}

pub(super) struct VerifiedReview<'a> {
    pub event: &'a EventId,
    pub pr: &'a PullRequestKey,
    pub head_sha: &'a CommitSha,
    pub recorded_reviewer: &'a str,
    pub configured_reviewer: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopMatch {
    None,
    Matching,
    BindingChanged,
}

pub(super) fn explicit_review_stop_match(
    state: &MachineState,
    execution: &BoundExecution<'_>,
    terminal: &str,
) -> StopMatch {
    let Some(decision) = DecisionId::parse(execution.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
    else {
        return StopMatch::None;
    };
    if decision.kind().as_str() != crate::run::REVIEW_REQUESTED
        || decision.delivery_channel() != Some(DeliveryChannel::Direct)
    {
        return StopMatch::None;
    }
    let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
        return StopMatch::None;
    };
    let Some(review) = state
        .planning()
        .direct_reviews
        .get(event)
        .filter(|review| !review.verdict_observed)
    else {
        return StopMatch::None;
    };
    let Some(stop) = review.stopped.as_ref() else {
        return StopMatch::None;
    };
    if stop.decision_id.as_str() == execution.decision_id && stop.terminal_id.as_str() == terminal {
        StopMatch::Matching
    } else {
        StopMatch::BindingChanged
    }
}

pub(super) fn bound_execution<'a>(
    state: &'a MachineState,
    record: &'a SessionCleanup,
    work: &str,
    terminal: &str,
) -> Option<BoundExecution<'a>> {
    if let Some(execution) = state.planning().executions.get(work) {
        return (execution.terminal_id == terminal && execution.submitted && execution.verified)
            .then_some(BoundExecution {
                decision_id: &execution.decision_id,
                before_completion: execution.before_completion,
                completion: execution.completion.as_ref(),
            });
    }
    if state
        .planning()
        .executions
        .values()
        .any(|execution| execution.terminal_id == terminal)
    {
        return None;
    }
    if record.work_id != work {
        return None;
    }
    record.retained.as_ref().map(|retained| BoundExecution {
        decision_id: &retained.decision_id,
        before_completion: retained.before_completion,
        completion: retained.completion.as_ref(),
    })
}

pub(super) fn verified_review<'a>(
    state: &'a MachineState,
    inputs: &CleanupInputs<'a>,
    github: &dyn CleanupForgePort,
    record: &SessionCleanup,
    launch: &WorkspaceLaunch,
    decision_id: &str,
) -> Result<Option<VerifiedReview<'a>>, String> {
    let Some(decision) = DecisionId::parse(decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
    else {
        return Ok(None);
    };
    if decision.kind().as_str() != crate::run::REVIEW_REQUESTED {
        return Ok(None);
    }
    if decision.delivery_channel() != Some(DeliveryChannel::Direct) {
        return Err("workspace_ownership_unverified".to_owned());
    }
    let [event @ EventId::PullRequestHead { pr, head_sha }] = decision.event_ids() else {
        return Err("workspace_ownership_unverified".to_owned());
    };
    if pr.forge() != launch.forge
        || !pr
            .repository()
            .as_str()
            .eq_ignore_ascii_case(launch.repository.as_str())
        || record
            .work_id
            .strip_prefix("pr:")
            .is_some_and(|key| key != pr.to_string())
    {
        return Err("workspace_ownership_unverified".to_owned());
    }
    let configured = inputs
        .policy
        .requested_reviewer(&launch.repository)
        .ok_or("work_owner_unknown")?;
    let direct_review = state
        .planning()
        .direct_reviews
        .get(event)
        .ok_or("work_owner_unknown")?;
    verify_reviewer_identity(
        inputs,
        github,
        launch.forge,
        &direct_review.reviewer,
        configured,
    )?;
    Ok(Some(VerifiedReview {
        event,
        pr,
        head_sha,
        recorded_reviewer: &direct_review.reviewer,
        configured_reviewer: configured,
    }))
}

fn verify_reviewer_identity(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    forge: Forge,
    recorded_reviewer: &str,
    configured_reviewer: &str,
) -> Result<(), String> {
    let actor = super::publication::forge_actor(inputs, github, forge)?;
    let mut actor_id: Option<Option<String>> = None;
    let mut matches_live = |expected: &str| -> Result<bool, String> {
        if crate::run::same_actor(&actor, expected) {
            return Ok(true);
        }
        if forge == Forge::Github && expected.parse::<u64>().is_ok() {
            let id = if let Some(cached) = &actor_id {
                cached.as_deref()
            } else {
                let loaded = github.authenticated_actor_id()?.map(|id| id.to_string());
                actor_id.insert(loaded).as_deref()
            };
            return Ok(id.is_some_and(|live| crate::run::same_actor(live, expected)));
        }
        Ok(false)
    };
    if !matches_live(recorded_reviewer)? {
        return Err("pull_request_owned_by_someone_else".to_owned());
    }
    if forge == Forge::Github
        && !crate::run::same_actor(recorded_reviewer, configured_reviewer)
        && !matches_live(configured_reviewer)?
    {
        return Err("pull_request_owned_by_someone_else".to_owned());
    }
    Ok(())
}
