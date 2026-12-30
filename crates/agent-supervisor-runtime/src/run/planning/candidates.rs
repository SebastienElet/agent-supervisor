use agent_supervisor_domain::{
    AdapterResult, EventId, EventSubject, Forge, RepositoryId, Ticket, TicketKey, Timestamp,
    Tracker, find_ticket,
};
use agent_supervisor_planning::{Candidate, CandidateKind, Priority, Readiness, StepTrigger};
use agent_supervisor_process::herdr::{AgentStatus, HerdrSnapshot};
use agent_supervisor_store::store::{DecisionRecord, MachineState};

pub(in crate::run) fn issue_candidate(
    ticket: &Ticket,
    id: String,
    sessions: &[TicketKey],
    queued_at: &Timestamp,
) -> Candidate {
    let repository = ticket
        .key()
        .as_str()
        .rsplit_once('#')
        .and_then(|(repo, _)| RepositoryId::parse(repo).ok());
    let metadata = ticket.scheduling();
    Candidate {
        id,
        work_id: ticket.key().to_string(),
        repository,
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: if ticket.tracker() == Tracker::Linear {
            CandidateKind::LinearIssue
        } else {
            CandidateKind::Issue
        },
        issue: true,
        resume_authorized: false,
        priority: metadata.priority,
        queued_at: queued_at.clone(),
        author: metadata.author.clone(),
        assignees: metadata.assignees.clone(),
        labels: metadata.labels.clone(),
        open: ticket.state().is_open_for_work(),
        linked_pr: ticket.has_open_pull_request(),
        active_session: sessions.contains(ticket.key()),
        metadata_complete: ticket.scheduling().complete,
        dependencies: metadata.dependencies.clone(),
        available: !ticket.forge_pull_requests_unavailable()
            && ticket.scheduling().unresolved_pull_requests.is_empty(),
    }
}

pub(in crate::run) fn decision_candidate(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> Option<Candidate> {
    if (crate::run::dispatch::is_notification(decision)
        && decision.kind().as_str() != crate::run::human::REVIEW_REQUESTED)
        || crate::run::human::is_inactive_pr_decision(decision)
    {
        return None;
    }
    let event = decision.event_ids().first()?;
    let mut candidate = match event.subject() {
        EventSubject::Ticket { tracker, ticket_id } => {
            let ticket = find_ticket(state.adapters(), tracker, ticket_id)?;
            issue_candidate(
                ticket,
                decision.id().to_string(),
                herdr.active_issue_sessions(),
                decision.created_at(),
            )
        }
        EventSubject::PullRequest(pr) => {
            if !matches!(pr.forge(), Forge::Github | Forge::Bitbucket) {
                return None;
            }
            pull_request_candidate(decision, pr, state)
        }
        EventSubject::Herdr { .. } => return None,
    };
    if candidate.kind == CandidateKind::LinearIssue && candidate.linked_pr {
        return Some(candidate);
    }
    inherit_ticket_metadata(&mut candidate, state, herdr);
    if decision.kind().as_str() == crate::run::human::REVIEW_REQUESTED {
        candidate.kind = CandidateKind::Review;
        if let EventId::PullRequestHead { pr, .. } = event {
            candidate.trigger = StepTrigger::ReviewRequested {
                request: agent_supervisor_planning::ForgeRequest {
                    forge: pr.forge(),
                    id: agent_supervisor_domain::ExternalId::parse(pr.number().to_string()).ok()?,
                },
            };
        }
    } else if decision.id().as_str().starts_with("relaunch-") {
        candidate.kind = CandidateKind::Resume;
        candidate.resume_authorized = true;
        let sessions: Vec<_> = herdr
            .agents()
            .iter()
            .filter(|agent| {
                agent
                    .issue_key()
                    .is_some_and(|key| key.as_str() == candidate.work_id)
            })
            .collect();
        if !sessions.is_empty()
            && sessions.iter().all(|agent| {
                matches!(
                    agent.status(),
                    AgentStatus::Blocked | AgentStatus::Idle | AgentStatus::Done
                )
            })
        {
            candidate.active_session = false;
        }
    } else if decision.kind().as_str() == crate::run::KIND_CI_FAILURE {
        candidate.kind = CandidateKind::CiFix;
        candidate.active_session = herdr.agents().iter().any(|agent| {
            agent
                .issue_key()
                .is_some_and(|key| key.as_str() == candidate.work_id)
                && matches!(
                    agent.status(),
                    AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
                )
        });
    } else if decision.kind().as_str() == crate::run::evaluate::KIND_ISSUE_START {
        candidate.trigger = StepTrigger::IssueStart;
    } else if decision.kind().as_str() == crate::run::KIND_POST_MERGE_VALIDATION {
        candidate.kind = CandidateKind::Resume;
        candidate.trigger = StepTrigger::PostMergeValidation;
    } else if decision.kind().as_str() != crate::run::KIND_TICKET_UPDATE {
        candidate.kind = CandidateKind::Resume;
    }
    if candidate.is_ticket_start()
        && (crate::run::personal::has_handled_ticket_revision(state, decision.event_ids())
            || has_confirmed_execution_for_revision(
                state,
                &candidate.work_id,
                decision.id().as_str(),
                decision.event_ids(),
            ))
    {
        candidate.readiness = Readiness::DispatchBlocked;
    }
    Some(candidate)
}

fn has_confirmed_execution_for_revision(
    state: &MachineState,
    work_id: &str,
    decision_id: &str,
    events: &[EventId],
) -> bool {
    state
        .planning()
        .executions
        .get(work_id)
        .filter(|execution| {
            execution.decision_id == decision_id
                && execution.submitted
                && execution.verified
                && execution.is_completion_confirmed()
        })
        .and_then(|execution| {
            agent_supervisor_store::store::DecisionId::parse(&execution.decision_id).ok()
        })
        .and_then(|id| state.find_decision(&id))
        .is_some_and(|origin| {
            events.iter().any(|event| {
                matches!(event, EventId::Ticket { .. }) && origin.event_ids().contains(event)
            })
        })
}

fn pull_request_candidate(
    decision: &DecisionRecord,
    pr: &agent_supervisor_domain::PullRequestKey,
    state: &MachineState,
) -> Candidate {
    Candidate {
        id: decision.id().to_string(),
        work_id: pr_work_id(&pr.to_string(), state),
        repository: Some(pr.repository().clone()),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Resume,
        issue: false,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: decision.created_at().clone(),
        author: None,
        assignees: Vec::new(),
        labels: Vec::new(),
        open: true,
        linked_pr: true,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    }
}

pub(in crate::run) fn decision_work_id(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> Option<String> {
    decision_candidate(decision, state, herdr).map(|candidate| candidate.work_id)
}

pub(in crate::run) fn pr_work_id(key: &str, state: &MachineState) -> String {
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .find(|ticket| {
            ticket
                .scheduling()
                .linked_pull_requests
                .iter()
                .any(|linked| linked == key)
        })
        .map_or_else(|| format!("pr:{key}"), |ticket| ticket.key().to_string())
}

fn inherit_ticket_metadata(candidate: &mut Candidate, state: &MachineState, herdr: &HerdrSnapshot) {
    if !candidate.issue {
        if let Some(ticket) = state
            .adapters()
            .values()
            .flat_map(AdapterResult::tickets)
            .find(|ticket| ticket.key().as_str() == candidate.work_id)
        {
            let metadata = ticket.scheduling();
            candidate.priority = metadata.priority;
            candidate.author.clone_from(&metadata.author);
            candidate.assignees.clone_from(&metadata.assignees);
            candidate.labels.clone_from(&metadata.labels);
            candidate.dependencies.clone_from(&metadata.dependencies);
            candidate.metadata_complete = ticket.scheduling().complete;
        }
        candidate.active_session = herdr
            .active_issue_sessions()
            .iter()
            .any(|key| key.as_str() == candidate.work_id);
    }
}
