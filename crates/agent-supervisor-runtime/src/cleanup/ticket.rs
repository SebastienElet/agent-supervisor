use agent_supervisor_domain::{
    AdapterId, DegradedScopes, Forge, PartialErrorScope, PullRequestNumber, Ticket, Timestamp,
    Tracker,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::{cleanup::WorkspaceLaunch, control::work_key};

use super::CleanupInputs;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum TicketDeliveryState {
    #[default]
    Active,
    InReview,
    Completed,
}

pub(super) struct TicketEvidence {
    pub tracker: Tracker,
    pub key: String,
    pub delivery_state: TicketDeliveryState,
    pub has_open_pull_request: bool,
    pub forge_pull_requests_unavailable: bool,
    pub updated_at: Option<Timestamp>,
    pub author: Option<String>,
    pub assignees: Vec<String>,
    pub labels: Vec<String>,
    pub pull_requests: Vec<String>,
}

impl TicketEvidence {
    pub(super) fn verify_owner(&self, policy: RepositoryPolicy, user: &str) -> Result<(), String> {
        if self.labels.iter().any(|label| {
            label.eq_ignore_ascii_case("no-agent") || label.eq_ignore_ascii_case("needs-design")
        }) {
            return Err("ticket_excluded".to_owned());
        }
        if self
            .assignees
            .iter()
            .any(|assignee| !assignee.eq_ignore_ascii_case(user))
        {
            return Err("work_owned_by_someone_else".to_owned());
        }
        let assigned = self
            .assignees
            .iter()
            .any(|assignee| assignee.eq_ignore_ascii_case(user));
        let trusted = policy == RepositoryPolicy::Trusted
            && self
                .author
                .as_ref()
                .is_some_and(|author| author.eq_ignore_ascii_case(user));
        if !assigned && !trusted {
            return Err("work_owner_unknown".to_owned());
        }
        Ok(())
    }
}

impl From<&Ticket> for TicketEvidence {
    fn from(ticket: &Ticket) -> Self {
        let metadata = ticket.scheduling();
        let delivery_state = match (ticket.tracker(), ticket.state().as_str()) {
            (Tracker::Linear, "done" | "completed") | (Tracker::GithubIssues, "closed") => {
                TicketDeliveryState::Completed
            }
            (Tracker::Linear, "in_review") => TicketDeliveryState::InReview,
            _ => TicketDeliveryState::Active,
        };
        Self {
            tracker: ticket.tracker(),
            key: work_key(&ticket.event_id()),
            delivery_state,
            has_open_pull_request: ticket.has_open_pull_request(),
            forge_pull_requests_unavailable: ticket.forge_pull_requests_unavailable(),
            updated_at: Some(ticket.updated_at().clone()),
            author: metadata.author.clone(),
            assignees: metadata.assignees.clone(),
            labels: metadata.labels.clone(),
            pull_requests: metadata
                .linked_pull_requests
                .iter()
                .cloned()
                .chain(
                    metadata
                        .unresolved_pull_requests
                        .iter()
                        .map(ToString::to_string),
                )
                .collect(),
        }
    }
}

pub(super) fn ticket_evidence(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    work: &str,
) -> Result<TicketEvidence, String> {
    let github_issue = work.rsplit_once('#');
    if github_issue.is_some_and(|(repo, _)| {
        launch.forge != Forge::Github || !repo.eq_ignore_ascii_case(launch.repository.as_str())
    }) {
        return Err("repository_changed".to_owned());
    }
    let adapter_id = if github_issue.is_some() {
        AdapterId::Github
    } else {
        AdapterId::Linear
    };
    let adapter = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter() == adapter_id)
        .ok_or("ticket_source_unavailable")?;
    if let Some(ticket) = adapter
        .tickets()
        .iter()
        .find(|ticket| ticket.key().as_str() == work)
    {
        if DegradedScopes::from_adapter_result(adapter).covers_ticket(
            ticket.tracker(),
            ticket.id(),
            Some(ticket),
        ) || !ticket.scheduling().complete
        {
            return Err("ticket_metadata_unavailable".to_owned());
        }
        return Ok(ticket.into());
    }
    if adapter
        .partial_errors()
        .iter()
        .any(|error| error.scope() == &PartialErrorScope::Adapter)
    {
        return Err("ticket_source_unavailable".to_owned());
    }
    if let Some((_, number)) = github_issue {
        let number = number
            .parse::<u64>()
            .ok()
            .and_then(|number| PullRequestNumber::new(number).ok())
            .ok_or("invalid_ticket_number")?;
        let issue = github.view_issue(&launch.repository, number)?;
        let delivery_state = if issue.state == "CLOSED" && issue.state_reason == "COMPLETED" {
            TicketDeliveryState::Completed
        } else {
            TicketDeliveryState::Active
        };
        return Ok(TicketEvidence {
            tracker: Tracker::GithubIssues,
            key: format!("{}:{}", Tracker::GithubIssues, issue.id),
            delivery_state,
            has_open_pull_request: false,
            forge_pull_requests_unavailable: false,
            updated_at: None,
            author: Some(issue.author.login.to_string()),
            assignees: issue
                .assignees
                .into_iter()
                .map(|author| author.login.to_string())
                .collect(),
            labels: issue.labels.into_iter().map(|label| label.name).collect(),
            pull_requests: Vec::new(),
        });
    }
    inputs
        .sources
        .iter()
        .find(|source| source.adapter_id() == AdapterId::Linear)
        .ok_or("ticket_unavailable_or_excluded")?
        .cleanup_ticket(work)
        .map_err(|_| "ticket_lookup_failed".to_owned())?
        .as_ref()
        .filter(|ticket| ticket.scheduling().complete)
        .map(TicketEvidence::from)
        .ok_or("ticket_unavailable_or_excluded")
        .map_err(str::to_owned)
}

pub(super) fn forge_actor(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    forge: Forge,
) -> Result<String, String> {
    if forge == Forge::Github {
        return github.authenticated_actor().map(|actor| actor.to_string());
    }
    inputs
        .sources
        .iter()
        .find(|source| source.adapter_id().supports_forge(forge))
        .ok_or("forge_actor_unavailable")?
        .cleanup_actor()
        .map_err(|_| "forge_actor_unavailable")?
        .map(|actor| actor.to_string())
        .ok_or("forge_actor_unavailable")
        .map_err(str::to_owned)
}
