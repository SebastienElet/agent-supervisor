use std::error::Error;

use crate::{
    CommitSha, CoordinatorId, ExternalId, Forge, RepositoryId, TicketState, Timestamp, Tracker,
};

use super::{
    FencingToken, Observation, ObservedCheckout, ObservedPullRequest, ObservedSession,
    ObservedTicket, OwnershipLease, Repository, TicketIdentity, WorkItemEpoch, WorkItemId,
    WorkItemObservations,
};

pub fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub fn sha(byte: char) -> Result<CommitSha, Box<dyn Error>> {
    Ok(CommitSha::parse(
        std::iter::repeat_n(byte, 40).collect::<String>(),
    )?)
}

pub fn work_item(
    repo_slug: &str,
    ticket_id: &str,
    epoch: u64,
) -> Result<WorkItemId, Box<dyn Error>> {
    Ok(WorkItemId::new(
        Repository::new(Forge::Github, RepositoryId::parse(repo_slug)?),
        TicketIdentity::new(Tracker::GithubIssues, ExternalId::parse(ticket_id)?),
        WorkItemEpoch::new(epoch)?,
    ))
}

pub fn ready_observations(now: &Timestamp) -> Result<WorkItemObservations, Box<dyn Error>> {
    Ok(WorkItemObservations {
        ticket: Observation::fresh(
            ObservedTicket {
                state: TicketState::parse("open")?,
                assigned_to_supervisor: true,
            },
            now.clone(),
        ),
        pull_request: Observation::fresh(ObservedPullRequest::None, now.clone()),
        session: Observation::fresh(ObservedSession::Absent, now.clone()),
        checkout: Observation::fresh(ObservedCheckout::Absent, now.clone()),
    })
}

pub fn lease(
    owner: &str,
    token: u64,
    acquired: &str,
    expires: &str,
) -> Result<OwnershipLease, Box<dyn Error>> {
    Ok(OwnershipLease::new(
        CoordinatorId::parse(owner)?,
        FencingToken::new(token)?,
        ts(acquired)?,
        ts(expires)?,
    )?)
}
