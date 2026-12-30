mod cleanup_guard;
mod policy;
mod post_merge;

pub(super) use cleanup_guard::{TicketCleanupBlock, classify_ticket_cleanup_block};
pub(crate) use cleanup_guard::{
    retain_blocking_session_cleanups, ticket_event_for_decision, ticket_event_from_decision,
};
pub(super) use policy::{
    completed_ticket_revision, delivered_ticket_revision, has_handled_ticket_revision,
    may_dispatch as may_dispatch_for_policy, preserve_uncertain_ticket_submissions,
};
pub(crate) use policy::{has_active_session, is_personal, may_dispatch};
pub(super) use post_merge::{
    decision_matches_post_merge_request, handled_post_merge_validation,
    reconcile_post_merge_validations, reset_prelaunch_obsolete,
};

use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DependencyResolution, NonEmptyText, Ticket, Timestamp, Tracker,
};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    derive_decision_id,
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel,
        HumanDecisionContext, MachineState, StatePaths,
    },
};

use super::{
    DegradedScopes, KIND_CLEANUP_REVISION_AMBIGUOUS, RunError,
    evaluate::{KIND_ISSUE_START, KIND_TICKET_COMMENT},
    hashed_decision_id,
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
        let adapter_id = match ticket.tracker() {
            Tracker::GithubIssues => AdapterId::Github,
            Tracker::Linear => AdapterId::Linear,
            Tracker::GitlabIssues => continue,
        };
        let work = ticket.key().as_str();
        let execution = state.planning().executions.get(work).cloned();
        if policy.is_post_merge_validation_request(&ticket) {
            if let Some(id) = post_merge::enqueue_post_merge_validation(
                state,
                &ticket,
                &candidate,
                execution.as_ref(),
                sessions,
                &ignored,
                degraded,
                now,
                policy,
            )? {
                created.push(id);
            }
            continue;
        }
        let execution = execution.as_ref();
        let event = ticket.event_id();
        if crate::plan::eligibility(&candidate, policy).is_some()
            || crate::lifecycle::legacy_ticket_excluded_by_lifecycle(state, &ticket, policy)
            || sessions.contains(ticket.key())
            || execution.is_some_and(|exec| !exec.verified || !exec.is_completion_confirmed())
            || completed_ticket_revision(state, work, std::slice::from_ref(&event))
            || delivered_ticket_revision(state, work, std::slice::from_ref(&event), policy)
            || candidate
                .dependencies
                .iter()
                .any(|dep| dep.resolution != DependencyResolution::Completed)
            || ignored.contains(&crate::control::work_key(&event))
            || degraded.get(&adapter_id).is_none_or(|scopes| {
                scopes.covers_ticket(ticket.tracker(), ticket.id(), Some(&ticket))
            })
        {
            continue;
        }
        match classify_ticket_cleanup_block(state, &[], &ticket) {
            TicketCleanupBlock::None => {}
            TicketCleanupBlock::Pending | TicketCleanupBlock::Closed => continue,
            TicketCleanupBlock::LegacyAmbiguous { terminals } => {
                if let Some(id) =
                    insert_cleanup_ambiguity_decision(state, &ticket, event, &terminals, now)?
                {
                    created.push(id);
                }
                continue;
            }
        }
        let Some(attempt) = next_ticket_start(state, &ticket, execution, |decision| {
            !is_unresolved_pending_comment(decision, state, herdr, policy)
        }) else {
            continue;
        };
        created.push(insert_issue_start_decision(
            state, &ticket, event, attempt, now,
        )?);
    }
    Ok(created)
}

fn insert_issue_start_decision(
    state: &mut MachineState,
    ticket: &Ticket,
    event: agent_supervisor_domain::EventId,
    attempt: usize,
    now: &Timestamp,
) -> Result<DecisionId, RunError> {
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
    Ok(id)
}

fn insert_cleanup_ambiguity_decision(
    state: &mut MachineState,
    ticket: &Ticket,
    event: agent_supervisor_domain::EventId,
    terminals: &[String],
    now: &Timestamp,
) -> Result<Option<DecisionId>, RunError> {
    let work = ticket.key().as_str();
    let mut payload = Vec::new();
    payload.extend_from_slice(KIND_CLEANUP_REVISION_AMBIGUOUS.as_bytes());
    payload.push(0);
    payload.extend_from_slice(work.as_bytes());
    for terminal in terminals {
        payload.push(0);
        payload.extend_from_slice(terminal.as_bytes());
    }
    let id = hashed_decision_id("cleanup-revision-ambiguous-", &payload)?;
    if state.find_decision(&id).is_some()
        || state.decisions().iter().any(|decision| {
            decision.kind().as_str() == KIND_CLEANUP_REVISION_AMBIGUOUS
                && decision
                    .human_context()
                    .is_some_and(|context| context.work_id.as_str() == work)
        })
    {
        return Ok(None);
    }
    let kind = DecisionKind::parse(KIND_CLEANUP_REVISION_AMBIGUOUS).map_err(RunError::Store)?;
    let resolve_command = format!(
        "agent-supervisor events resolve-cleanup-ambiguity --decision {id} --resolution <rerun|delivered>"
    );
    let reason = NonEmptyText::parse(format!(
        "Legacy closed cleanup record for {work} lacks the delivered ticket revision; run `{resolve_command}`"
    ))
    .map_err(RunError::Validation)?;
    let question = NonEmptyText::parse(format!(
        "Legacy closed cleanup record for {work} lacks the delivered ticket revision. Confirm whether this ticket revision needs a new run or is already delivered by running `{resolve_command}`."
    ))
    .map_err(RunError::Validation)?;
    state
        .insert_pending_decision(
            DecisionRecord::new_pending(id.clone(), kind, vec![event], reason, now.clone())
                .map_err(RunError::Store)?,
        )
        .map_err(RunError::Store)?;
    state
        .set_decision_human_context(
            &id,
            HumanDecisionContext {
                work_id: NonEmptyText::parse(work).map_err(RunError::Validation)?,
                question: Some(question),
            },
        )
        .map_err(RunError::Store)?;
    Ok(Some(id))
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
    execution: Option<&Execution>,
    blocks_start: impl Fn(&DecisionRecord) -> bool,
) -> Option<usize> {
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
    let terminal = execution.map(|execution| execution.terminal_id.as_str());
    let blocked = related.iter().any(|decision| {
        decision.status().is_active()
            && !super::dispatch::is_notification(decision)
            && blocks_start(decision)
    }) || state.decisions().iter().any(|decision| {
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
        || related.iter().any(|decision| {
            decision.kind().as_str() == KIND_ISSUE_START
                && decision.delivery_channel() != Some(DeliveryChannel::Direct)
                && decision.event_ids().contains(&event)
                && decision.last_claim_number().is_some()
                && decision.status() == DecisionStatus::Handled
        });
    (!blocked).then_some(related.len())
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
