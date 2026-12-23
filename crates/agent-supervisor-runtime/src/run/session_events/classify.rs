use agent_supervisor_domain::{AdapterResult, AgentStatus, SessionEventKind};
use agent_supervisor_store::{session_events::ReconciliationStatus, store::MachineState};

pub(super) fn forge_pr_present(state: &MachineState, work_id: &str) -> Option<bool> {
    let ticket = state
        .adapters()
        .values()
        .filter(|adapter| adapter.partial_errors().is_empty())
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work_id)?;
    Some(ticket.has_open_pull_request() || !ticket.scheduling().linked_pull_requests.is_empty())
}

pub(super) const fn classify_reconciliation(
    kind: SessionEventKind,
    herdr_status: Option<AgentStatus>,
    expects_pr: bool,
    authoritative_pr_present: Option<bool>,
) -> ReconciliationStatus {
    let Some(status) = herdr_status else {
        return ReconciliationStatus::UnmatchedSession;
    };
    match (kind, status) {
        (
            SessionEventKind::Start,
            AgentStatus::Working | AgentStatus::Idle | AgentStatus::Blocked,
        )
        | (SessionEventKind::PermissionWait, AgentStatus::Blocked) => {
            ReconciliationStatus::Corroborated
        }
        (SessionEventKind::Stop, AgentStatus::Done | AgentStatus::Idle) => {
            if expects_pr && !matches!(authoritative_pr_present, Some(true)) {
                ReconciliationStatus::AwaitingAuthoritativeConfirmation
            } else {
                ReconciliationStatus::Corroborated
            }
        }
        (
            SessionEventKind::Start
            | SessionEventKind::PermissionWait
            | SessionEventKind::ToolFailure
            | SessionEventKind::ApiError,
            AgentStatus::Done,
        ) => ReconciliationStatus::SupersededByAuthoritative,
        (
            SessionEventKind::PermissionWait,
            AgentStatus::Working | AgentStatus::Idle | AgentStatus::Unknown,
        )
        | (
            SessionEventKind::Stop,
            AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown,
        ) => ReconciliationStatus::AwaitingAuthoritativeConfirmation,
        (SessionEventKind::Start, AgentStatus::Unknown)
        | (
            SessionEventKind::ToolFailure | SessionEventKind::ApiError,
            AgentStatus::Idle | AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown,
        ) => ReconciliationStatus::Observed,
    }
}
