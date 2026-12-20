use crate::{
    herdr::{AgentStatus, HerdrSnapshot},
    plan::{Candidate, CandidateKind, Priority},
    state::{EventId, Forge, RepositoryId, Ticket, Timestamp},
    store::{DecisionRecord, MachineState},
};

pub(in crate::run) fn issue_candidate(
    ticket: &Ticket,
    id: String,
    sessions: &[crate::state::TicketKey],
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
        trigger: crate::plan::StepTrigger::Automatic,
        readiness: crate::plan::Readiness::Ready,
        step_score: None,
        kind: if ticket.tracker() == crate::state::Tracker::Linear {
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
        open: matches!(ticket.state().as_str(), "open" | "todo" | "in_progress"),
        linked_pr: ticket.has_open_pull_request(),
        active_session: sessions.contains(ticket.key()),
        structured: metadata.structured,
        metadata_complete: metadata.complete,
        dependencies: metadata.dependencies.clone(),
        available: true,
    }
}

pub(super) fn decision_candidate(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> Option<Candidate> {
    if crate::run::dispatch::is_notification(decision) {
        return None;
    }
    let event = decision.event_ids().first()?;
    let mut candidate = match event {
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => {
            let ticket = state
                .adapters()
                .values()
                .flat_map(crate::state::AdapterResult::tickets)
                .find(|ticket| ticket.tracker() == *tracker && ticket.id() == ticket_id)?;
            issue_candidate(
                ticket,
                decision.id().to_string(),
                herdr.active_issue_sessions(),
                decision.created_at(),
            )
        }
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => {
            if pr.forge() != Forge::Github {
                return None;
            }
            Candidate {
                id: decision.id().to_string(),
                work_id: pr_work_id(&pr.to_string(), state),
                repository: Some(pr.repository().clone()),
                human_request: None,
                trigger: crate::plan::StepTrigger::Automatic,
                readiness: crate::plan::Readiness::Ready,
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
                structured: true,
                metadata_complete: true,
                dependencies: Vec::new(),
                available: true,
            }
        }
        EventId::Herdr { .. } => return None,
    };
    inherit_ticket_metadata(&mut candidate, state, herdr);
    if decision.id().as_str().starts_with("relaunch-") {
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
    } else if decision.kind().as_str() != crate::run::evaluate::KIND_ISSUE_START
        && decision.kind().as_str() != crate::run::KIND_TICKET_UPDATE
    {
        candidate.kind = CandidateKind::Resume;
    }
    Some(candidate)
}

pub(in crate::run) fn pr_work_id(key: &str, state: &MachineState) -> String {
    state
        .adapters()
        .values()
        .flat_map(crate::state::AdapterResult::tickets)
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
            .flat_map(crate::state::AdapterResult::tickets)
            .find(|ticket| ticket.key().as_str() == candidate.work_id)
        {
            let metadata = ticket.scheduling();
            candidate.priority = metadata.priority;
            candidate.author.clone_from(&metadata.author);
            candidate.assignees.clone_from(&metadata.assignees);
            candidate.labels.clone_from(&metadata.labels);
            candidate.dependencies.clone_from(&metadata.dependencies);
            candidate.metadata_complete = metadata.complete;
        }
        candidate.active_session = herdr
            .active_issue_sessions()
            .iter()
            .any(|key| key.as_str() == candidate.work_id);
    }
}
