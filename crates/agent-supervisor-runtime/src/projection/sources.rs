use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    AdapterResult, EventId, Forge, PullRequestKey, RepositoryId, Ticket, Tracker,
};
use agent_supervisor_store::store::{DecisionRecord, MachineState};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Source {
    pub reference: String,
    pub repository: Option<String>,
    pub url: Option<String>,
}

#[must_use]
pub fn pr_source(key: &PullRequestKey) -> Source {
    let repository = key.repository().to_string();
    let number = key.number();
    let url = match key.forge() {
        Forge::Github => format!("https://github.com/{repository}/pull/{number}"),
        Forge::Bitbucket => format!("https://bitbucket.org/{repository}/pull-requests/{number}"),
        Forge::Gitlab => format!("https://gitlab.com/{repository}/-/merge_requests/{number}"),
    };
    Source {
        reference: key.to_string(),
        repository: Some(repository),
        url: Some(url),
    }
}

fn url_segment(raw: &str) -> String {
    raw.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

pub(super) fn ticket_source(ticket: &Ticket) -> Source {
    let key = ticket.key().as_str();
    let (repository, url) = match ticket.tracker() {
        Tracker::GithubIssues | Tracker::GitlabIssues => {
            key.rsplit_once('#').map_or((None, None), |(repo, number)| {
                if RepositoryId::parse(repo).is_err() || number.parse::<u64>().is_err() {
                    return (None, None);
                }
                let url = if ticket.tracker() == Tracker::GithubIssues {
                    format!("https://github.com/{repo}/issues/{number}")
                } else {
                    format!("https://gitlab.com/{repo}/-/issues/{number}")
                };
                (Some(repo.to_owned()), Some(url))
            })
        }
        Tracker::Linear => (
            None,
            Some(format!("https://linear.app/issue/{}", url_segment(key))),
        ),
    };
    Source {
        reference: format!("{}:{key}", ticket.tracker()),
        repository,
        url,
    }
}

#[must_use]
pub fn event_source(event: &EventId, state: &MachineState) -> Source {
    match event {
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => pr_source(pr),
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => state
            .adapters()
            .values()
            .flat_map(AdapterResult::tickets)
            .find(|ticket| ticket.tracker() == *tracker && ticket.id() == ticket_id)
            .map_or_else(
                || Source {
                    reference: format!("{tracker}:{ticket_id}"),
                    repository: None,
                    url: None,
                },
                ticket_source,
            ),
        EventId::Herdr { .. } => Source {
            reference: event.to_string(),
            repository: None,
            url: None,
        },
    }
}

#[must_use]
pub fn sources(decision: &DecisionRecord, state: &MachineState) -> Vec<Source> {
    decision
        .event_ids()
        .iter()
        .map(|event| event_source(event, state))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
