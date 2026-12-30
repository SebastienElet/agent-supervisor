use agent_supervisor_domain::{
    AdapterResult, EventId, EventSubject, Forge, NonEmptyText, RepositoryId, TicketKey, Tracker,
};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::store::{DecisionId, DecisionRecord, DecisionStatus, MachineState};

use crate::{
    plan::PlanPolicy,
    run::{
        PassInputs, RunError,
        evaluate::{
            KIND_ISSUE_START, KIND_POST_MERGE_VALIDATION, KIND_TICKET_COMMENT, KIND_TICKET_UPDATE,
        },
    },
};

pub(in crate::run) fn has_handled_ticket_revision(
    state: &MachineState,
    events: &[EventId],
) -> bool {
    let matches_ticket = |recorded: &EventId| {
        events
            .iter()
            .any(|event| matches!(event, EventId::Ticket { .. }) && event == recorded)
    };
    state.history().iter().any(|origin| {
        origin.status() == DecisionStatus::Handled
            && !crate::run::dispatch::is_notification(origin)
            && origin.kind().as_str() != KIND_POST_MERGE_VALIDATION
            && origin.event_ids().iter().any(matches_ticket)
    }) || state
        .planning()
        .session_cleanups
        .iter()
        .any(|(terminal, record)| {
            let session_finished = record.closed
                || state
                    .planning()
                    .executions
                    .get(&record.work_id)
                    .is_some_and(|execution| {
                        execution.terminal_id == *terminal && execution.is_completion_confirmed()
                    });
            session_finished
                && record
                    .revision_resolution
                    .as_ref()
                    .is_none_or(|resolution| {
                        resolution.resolution
                            != agent_supervisor_store::cleanup::CleanupRevisionResolutionKind::Rerun
                    })
                && record.delivered_event.as_ref().is_some_and(matches_ticket)
        })
}

pub(crate) fn retire_absorbed_ticket_decisions(
    state: &mut MachineState,
    event: &EventId,
    at: &agent_supervisor_domain::Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let ticket_identity = event.ticket();
    let absorbed: Vec<DecisionId> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending
                && !decision.has_unverified_direct_submission()
                && ((decision.kind().as_str() == KIND_TICKET_UPDATE
                    && decision.event_ids().contains(event))
                    || (decision.kind().as_str() == KIND_TICKET_COMMENT
                        && ticket_identity.is_some()
                        && !decision.event_ids().is_empty()
                        && decision
                            .event_ids()
                            .iter()
                            .all(|other| other.ticket() == ticket_identity)))
        })
        .map(|decision| decision.id().clone())
        .collect();
    for id in &absorbed {
        state
            .mark_decision_obsolete(
                id,
                at.clone(),
                NonEmptyText::parse("Ticket revision handled by closed session")
                    .map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
    }
    Ok(absorbed)
}

pub(crate) fn is_personal(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: &PlanPolicy,
) -> bool {
    !decision.event_ids().is_empty()
        && decision
            .event_ids()
            .iter()
            .all(|event| event_allows_dispatch(decision, event, state, policy))
}

pub(crate) fn may_dispatch(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: &PlanPolicy,
) -> bool {
    is_personal(decision, state, policy)
        && no_conflicting_active_issue_start(decision, state)
        && !crate::lifecycle::legacy_decision_excluded_by_pilot(decision, state, policy)
}

fn event_allows_dispatch(
    decision: &DecisionRecord,
    event: &EventId,
    state: &MachineState,
    policy: &PlanPolicy,
) -> bool {
    let from_ctx = || {
        decision
            .human_context()
            .and_then(|ctx| work_repository(ctx.work_id.as_str(), policy))
    };
    let (repo, forge) = match event.subject() {
        EventSubject::PullRequest(pr) => (Some(pr.repository().clone()), Some(pr.forge())),
        EventSubject::Ticket { tracker, ticket_id } => {
            let forge = match tracker {
                Tracker::GithubIssues => Some(Forge::Github),
                Tracker::GitlabIssues => Some(Forge::Gitlab),
                Tracker::Linear => None,
            };
            let repo = state
                .adapters()
                .values()
                .flat_map(AdapterResult::tickets)
                .find(|t| t.tracker() == tracker && t.id() == ticket_id)
                .and_then(|t| work_repository(t.key().as_str(), policy))
                .or_else(from_ctx);
            (repo, forge)
        }
        EventSubject::Herdr { terminal_id, .. } => {
            let tid = terminal_id.as_str();
            let repo = state
                .planning()
                .executions
                .iter()
                .find(|(_, exec)| exec.terminal_id == tid)
                .and_then(|(work_id, _)| work_repository(work_id, policy))
                .or_else(|| {
                    state
                        .planning()
                        .session_cleanups
                        .get(tid)
                        .and_then(|rec| rec.launch.as_ref())
                        .map(|launch| launch.repository.clone())
                })
                .or_else(from_ctx);
            let Some(repo) = repo else {
                return policy
                    .repositories
                    .values()
                    .any(|rule| rule.policy != RepositoryPolicy::Observe);
            };
            (Some(repo), None)
        }
    };
    repo.is_some_and(|repo| {
        forge.is_none_or(|f| policy.repository_forges.get(&repo).is_none_or(|c| *c == f))
            && policy
                .repositories
                .get(&repo)
                .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
    })
}

fn work_repository(work_id: &str, policy: &PlanPolicy) -> Option<RepositoryId> {
    crate::run::parse_work_repository(work_id).or_else(|| policy.linear_target(work_id).cloned())
}

fn no_conflicting_active_issue_start(decision: &DecisionRecord, state: &MachineState) -> bool {
    decision.kind().as_str() != KIND_ISSUE_START
        || !state.decisions().iter().any(|other| {
            other.id() != decision.id()
                && !crate::run::dispatch::is_notification(other)
                && (matches!(
                    other.status(),
                    DecisionStatus::Sent | DecisionStatus::Claimed
                ) || other.has_unverified_direct_submission())
                && other.event_ids().iter().any(|event| {
                    decision
                        .event_ids()
                        .iter()
                        .any(|own| crate::control::work_key(own) == crate::control::work_key(event))
                })
        })
}

pub(crate) fn has_active_session(
    decision: &DecisionRecord,
    state: &MachineState,
    sessions: &[TicketKey],
) -> bool {
    decision.event_ids().iter().any(|event| {
        event.ticket().is_some_and(|(tracker, ticket_id)| {
            state
                .adapters()
                .values()
                .flat_map(AdapterResult::tickets)
                .any(|ticket| {
                    ticket.tracker() == tracker
                        && ticket.id() == ticket_id
                        && sessions.contains(ticket.key())
                })
        })
    })
}

pub(in crate::run) fn preserve_uncertain_ticket_submissions(
    state: &mut MachineState,
    inputs: &PassInputs,
) -> Result<(), RunError> {
    let decisions: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.submitted && !execution.verified)
        .filter(|(_, execution)| {
            inputs.herdr_snapshot.agents().iter().all(|agent| {
                agent.terminal_id().as_str() != execution.terminal_id || agent.agent().is_none()
            })
        })
        .filter(|(work, execution)| {
            let launch = state
                .planning()
                .session_cleanups
                .get(&execution.terminal_id)
                .and_then(|record| record.launch.as_ref());
            inputs.active_worktrees.iter().any(|worktree| {
                launch.map_or_else(
                    || {
                        worktree
                            .issue_key
                            .as_ref()
                            .is_some_and(|ticket| ticket.as_str() == *work)
                    },
                    |launch| worktree.workspace_id == launch.workspace,
                )
            })
        })
        .filter_map(|(_, execution)| DecisionId::parse(&execution.decision_id).ok())
        .collect();
    for id in decisions {
        if state.active_decision(&id).is_some_and(|decision| {
            decision.status() == DecisionStatus::Pending
                && matches!(
                    decision.kind().as_str(),
                    KIND_ISSUE_START | KIND_TICKET_UPDATE | KIND_POST_MERGE_VALIDATION
                )
        }) {
            state
                .await_decision_human(
                    &id,
                    inputs.now.clone(),
                    NonEmptyText::parse(
                        "The worktree survived an unverified submission. Inspect it before relaunch.",
                    )
                    .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
        }
    }
    Ok(())
}
