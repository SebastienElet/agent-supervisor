use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, EventId, Forge, NonEmptyText, RepositoryId, Ticket, TicketKey,
    Timestamp, Tracker,
};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    claims::ClaimStore,
    derive_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
        StatePaths, StateStore,
    },
};

use super::{
    DegradedScopes, RunError,
    evaluate::{KIND_ISSUE_START, KIND_TICKET_COMMENT},
};
use crate::plan::PlanPolicy;

const MAX_TICKET_STARTS: usize = 3;

pub(super) fn enqueue_open_issues(
    state: &mut MachineState,
    paths: &StatePaths,
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    now: &Timestamp,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    if herdr.has_unresolved_workspaces() {
        return Ok(Vec::new());
    }
    let sessions = herdr.active_issue_sessions();
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let claims = ClaimStore::new(paths.clone());
    let store = StateStore::new(paths.root(), paths.mode());
    let mut created = Vec::new();
    let tickets: Vec<_> = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .filter(|ticket| can_start_ticket(ticket))
        .cloned()
        .collect();
    for ticket in tickets {
        let mut candidate = super::planning::issue_candidate(
            &ticket,
            format!("issue:{}", ticket.key()),
            sessions,
            now,
        );
        if ticket.tracker() == Tracker::Linear {
            let Some(repo) = policy
                .candidate_repository(&candidate)
                .filter(|repo| policy.workflow_resolutions.contains_key(*repo))
            else {
                continue;
            };
            candidate.repository = Some(repo.clone());
        }
        super::pr_links::apply_ticket_publication(&mut candidate, state, policy, degraded);
        if crate::plan::eligibility(&candidate, policy).is_some()
            || crate::lifecycle::legacy_ticket_excluded_by_lifecycle(state, &ticket, policy)
        {
            continue;
        }
        let work = ticket.key().as_str();
        let execution = state.planning().executions.get(work);
        let event = ticket.event_id();
        if state.planning().session_cleanups.values().any(|record| {
            record.work_id == work
                && record.blocks_ticket_start()
                && (!record.requires_publication_check()
                    || super::pr_links::ready_cleanup_merged(state, record))
        }) || sessions.contains(ticket.key())
            || execution.is_some_and(|execution| {
                !execution.verified || !execution.is_completion_confirmed()
            })
            || completed_ticket_revision(state, work, std::slice::from_ref(&event))
            || delivered_ticket_revision(state, work, std::slice::from_ref(&event), policy)
            || candidate.dependencies.iter().any(|dependency| {
                dependency.resolution != agent_supervisor_domain::DependencyResolution::Completed
            })
        {
            continue;
        }
        let adapter_id = match ticket.tracker() {
            Tracker::GithubIssues => AdapterId::Github,
            Tracker::Linear => AdapterId::Linear,
            Tracker::GitlabIssues => continue,
        };
        let key = crate::control::work_key(&event);
        if ignored.contains(&key)
            || degraded.get(&adapter_id).is_none_or(|scopes| {
                scopes.covers_ticket(ticket.tracker(), ticket.id(), Some(&ticket))
            })
        {
            continue;
        }
        let Some(attempt) = next_ticket_start(
            state,
            &ticket,
            execution,
            &claims,
            &store,
            now,
            |decision| !is_unresolved_pending_comment(decision, state, herdr, policy),
        )?
        else {
            continue;
        };
        let kind = DecisionKind::parse(KIND_ISSUE_START).map_err(RunError::Store)?;
        let base_id =
            derive_decision_id(&kind, std::slice::from_ref(&event)).map_err(RunError::Store)?;
        let id = DecisionId::parse(format!("{base_id}-{attempt}")).map_err(RunError::Store)?;
        let reason = NonEmptyText::parse(format!(
            "Eligible issue {}; no open pull request or active supervisor session",
            ticket.key()
        ))
        .map_err(RunError::Validation)?;
        state
            .insert_pending_decision(
                DecisionRecord::new_pending(id.clone(), kind, vec![event], reason, now.clone())
                    .map_err(RunError::Store)?,
            )
            .map_err(RunError::Store)?;
        created.push(id);
    }
    Ok(created)
}

pub(super) fn has_handled_ticket_revision(state: &MachineState, events: &[EventId]) -> bool {
    state.history().iter().any(|origin| {
        origin.status() == DecisionStatus::Handled
            && !super::dispatch::is_notification(origin)
            && events.iter().any(|event| {
                matches!(event, EventId::Ticket { .. }) && origin.event_ids().contains(event)
            })
    })
}

pub(super) fn delivered_ticket_revision(
    state: &MachineState,
    work: &str,
    events: &[EventId],
    policy: &PlanPolicy,
) -> bool {
    has_handled_ticket_revision(state, events)
        && super::pr_links::work_is_published(state, work, policy)
}

pub(super) fn completed_ticket_revision(
    state: &MachineState,
    work: &str,
    events: &[EventId],
) -> bool {
    state
        .planning()
        .executions
        .get(work)
        .filter(|execution| {
            execution.submitted && execution.verified && execution.is_completion_confirmed()
        })
        .and_then(|execution| DecisionId::parse(&execution.decision_id).ok())
        .and_then(|id| state.find_decision(&id))
        .is_some_and(|origin| {
            origin.status() == DecisionStatus::Handled
                && events.iter().any(|event| {
                    matches!(event, EventId::Ticket { .. }) && origin.event_ids().contains(event)
                })
        })
}

fn is_unresolved_pending_comment(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> bool {
    decision.kind().as_str() == KIND_TICKET_COMMENT
        && decision.status() == DecisionStatus::Pending
        && !decision.has_unverified_direct_submission()
        && super::planning::decision_candidate(decision, state, herdr).is_some_and(|candidate| {
            policy
                .candidate_repository(&candidate)
                .and_then(|repo| policy.workflow_resolutions.get(repo))
                .is_some_and(|resolution| {
                    super::dispatch::resolved_step_for_candidate(
                        resolution,
                        &candidate,
                        Some(decision),
                        state,
                    )
                    .is_err()
                })
        })
}

fn next_ticket_start(
    state: &MachineState,
    ticket: &Ticket,
    execution: Option<&agent_supervisor_store::planning::Execution>,
    claims: &ClaimStore,
    store: &StateStore,
    now: &Timestamp,
    blocks_start: impl Fn(&DecisionRecord) -> bool,
) -> Result<Option<usize>, RunError> {
    let event = ticket.event_id();
    let key = crate::control::work_key(&event);
    let work = ticket.key().as_str();
    let related: Vec<_> = state
        .decisions()
        .iter()
        .chain(state.history())
        .filter(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| crate::control::work_key(event) == key)
        })
        .collect();
    if related.iter().any(|decision| {
        decision.status().is_active()
            && !super::dispatch::is_notification(decision)
            && blocks_start(decision)
    }) {
        return Ok(None);
    }
    let terminal = execution.map(|execution| execution.terminal_id.as_str());
    if state.decisions().iter().any(|decision| {
        super::human::blocks_ticket_restart(state, decision, work, &event, terminal)
    }) || related.iter().any(|decision| {
        decision.kind().as_str() == KIND_ISSUE_START
            && decision
                .human_context()
                .is_some_and(|context| context.question.is_some())
    }) || related
        .iter()
        .filter(|decision| {
            decision.kind().as_str() == KIND_ISSUE_START
                && decision.transitions().iter().any(|transition| {
                    matches!(
                        transition.to(),
                        DecisionStatus::Sent | DecisionStatus::Handled
                    )
                })
        })
        .count()
        >= MAX_TICKET_STARTS
        || has_live_lease(&related, claims, now)?
    {
        return Ok(None);
    }
    for decision in &related {
        if decision.kind().as_str() == KIND_ISSUE_START
            && decision.delivery_channel() != Some(DeliveryChannel::Direct)
            && decision.event_ids().contains(&event)
            && (decision.last_claim_number().is_some()
                && decision.status() == DecisionStatus::Handled
                || store
                    .read_handled_record(decision.id())
                    .map_err(RunError::Store)?
                    .is_some())
        {
            return Ok(None);
        }
    }
    Ok(Some(related.len()))
}

fn can_start_ticket(ticket: &Ticket) -> bool {
    !ticket.has_open_pull_request()
        && !ticket.forge_pull_requests_unavailable()
        && ticket.scheduling().unresolved_pull_requests.is_empty()
        && matches!(
            (ticket.tracker(), ticket.state().as_str()),
            (Tracker::GithubIssues, "open") | (Tracker::Linear, "backlog" | "todo" | "in_progress")
        )
}

fn has_live_lease(
    related: &[&DecisionRecord],
    claims: &ClaimStore,
    now: &Timestamp,
) -> Result<bool, RunError> {
    for decision in related {
        if claims
            .read_lease(decision.id())
            .map_err(|error| RunError::WakeupDispatch {
                message: error.to_string(),
            })?
            .is_some_and(|lease| !lease.is_expired_at(now))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn is_personal(decision: &DecisionRecord, state: &MachineState, policy: &PlanPolicy) -> bool {
    !decision.event_ids().is_empty()
        && decision
            .event_ids()
            .iter()
            .all(|event| event_allows_dispatch(decision, event, state, policy))
}

pub fn may_dispatch(decision: &DecisionRecord, state: &MachineState, policy: &PlanPolicy) -> bool {
    is_personal(decision, state, policy)
        && no_conflicting_active_issue_start(decision, state)
        && !crate::lifecycle::legacy_decision_excluded_by_pilot(decision, state, policy)
}

pub(super) use may_dispatch as may_dispatch_for_policy;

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
    let (repo, forge) = match event {
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => (Some(pr.repository().clone()), Some(pr.forge())),
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => {
            let forge = match tracker {
                Tracker::GithubIssues => Some(Forge::Github),
                Tracker::GitlabIssues => Some(Forge::Gitlab),
                Tracker::Linear => None,
            };
            let repo = state
                .adapters()
                .values()
                .flat_map(AdapterResult::tickets)
                .find(|t| t.tracker() == *tracker && t.id() == ticket_id)
                .and_then(|t| work_repository(t.key().as_str(), policy))
                .or_else(from_ctx);
            (repo, forge)
        }
        EventId::Herdr { terminal_id, .. } => {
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
    super::parse_work_repository(work_id).or_else(|| policy.linear_target(work_id).cloned())
}

fn no_conflicting_active_issue_start(decision: &DecisionRecord, state: &MachineState) -> bool {
    decision.kind().as_str() != KIND_ISSUE_START
        || !state.decisions().iter().any(|other| {
            other.id() != decision.id()
                && !super::dispatch::is_notification(other)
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

pub fn has_active_session(
    decision: &DecisionRecord,
    state: &MachineState,
    sessions: &[TicketKey],
) -> bool {
    decision.event_ids().iter().any(|event| match event {
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => state
            .adapters()
            .values()
            .flat_map(AdapterResult::tickets)
            .any(|ticket| {
                ticket.tracker() == *tracker
                    && ticket.id() == ticket_id
                    && sessions.contains(ticket.key())
            }),
        EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Review { .. }
        | EventId::Comment { .. }
        | EventId::Task { .. }
        | EventId::Herdr { .. } => false,
    })
}

pub(super) fn preserve_uncertain_ticket_submissions(
    state: &mut MachineState,
    inputs: &super::PassInputs,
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
                    KIND_ISSUE_START | super::evaluate::KIND_TICKET_UPDATE
                )
        }) {
            state
                .await_decision_human(
                    &id,
                    inputs.now.clone(),
                    NonEmptyText::parse("The worktree survived an unverified submission. Inspect it before relaunch.")
                        .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
        }
    }
    Ok(())
}
