use std::{error::Error, num::NonZeroU64};

use crate::{
    AgentStatus, CommitSha, CoordinatorId, ExternalId, Forge, HerdrId, NonEmptyText,
    PullRequestNumber, RepositoryId, TicketState, Timestamp, Tracker,
};

use super::{
    ActiveIntention, EpochPullRequest, FencingToken, IdempotencyKey, IntentionKind, Observation,
    ObservedCheckout, ObservedPullRequest, ObservedPullRequestState, ObservedSession,
    ObservedTicket, OwnershipLease, PublishedPullRequest, ReconcileContext, Repository,
    TicketIdentity, WorkItemEpoch, WorkItemId, WorkItemLifecycle, WorkItemObservations,
};

pub(super) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(super) fn sha(byte: char) -> Result<CommitSha, Box<dyn Error>> {
    Ok(CommitSha::parse(
        std::iter::repeat_n(byte, 40).collect::<String>(),
    )?)
}

pub(super) fn work_item(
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

pub(super) fn ready_observations(now: &Timestamp) -> Result<WorkItemObservations, Box<dyn Error>> {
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

pub(super) fn lease(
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

pub(super) const fn reconcile_ctx(now: Timestamp) -> ReconcileContext {
    ReconcileContext {
        now,
        has_capacity: true,
        completion_confirm_secs: 300,
    }
}

pub(super) fn pending_start_intention(
    id: &WorkItemId,
    owner: &str,
    attempt: u64,
    acquired: &str,
    expires: &str,
    created_at: Timestamp,
) -> Result<(FencingToken, IdempotencyKey, ActiveIntention), Box<dyn Error>> {
    let token = FencingToken::new(attempt)?;
    let key = IdempotencyKey::derive(
        id,
        IntentionKind::StartSession,
        NonZeroU64::new(attempt).ok_or("non-zero")?,
    );
    let intention = ActiveIntention::new_pending(
        key.clone(),
        IntentionKind::StartSession,
        lease(owner, attempt, acquired, expires)?,
        created_at,
    );
    Ok((token, key, intention))
}

pub(super) fn build_published_pr_observations(
    id: &WorkItemId,
    terminal_id: &HerdrId,
    now: &Timestamp,
    completion_seq: u64,
    checkout: ObservedCheckout,
) -> Result<(PublishedPullRequest, WorkItemObservations), Box<dyn Error>> {
    let pr = PublishedPullRequest::for_work_item(
        id,
        PullRequestNumber::new(11)?,
        sha('a')?,
        Some(NonEmptyText::parse("issue-1-workflow")?),
    );
    let obs = WorkItemObservations {
        ticket: Observation::fresh(
            ObservedTicket {
                state: TicketState::parse("open")?,
                assigned_to_supervisor: true,
            },
            now.clone(),
        ),
        pull_request: Observation::fresh(
            ObservedPullRequest::Present(EpochPullRequest::new(
                pr.key().clone(),
                id.epoch(),
                ObservedPullRequestState::Open {
                    is_draft: false,
                    head_sha: sha('a')?,
                },
                Some(NonEmptyText::parse("issue-1-workflow")?),
            )),
            now.clone(),
        ),
        session: Observation::fresh(
            ObservedSession::Live {
                terminal_id: terminal_id.clone(),
                session_id: None,
                status: AgentStatus::Idle,
                completion_seq: Some(completion_seq),
            },
            now.clone(),
        ),
        checkout: Observation::fresh(checkout, now.clone()),
    };
    Ok((pr, obs))
}

pub(super) fn clean_branch_checkout(
    branch: &str,
    sha_char: char,
) -> Result<ObservedCheckout, Box<dyn Error>> {
    Ok(ObservedCheckout::CleanOnExpectedBranch {
        branch: NonEmptyText::parse(branch)?,
        head_sha: sha(sha_char)?,
    })
}

pub(super) fn setup_pending_completion(
    id: &WorkItemId,
    terminal_id: &HerdrId,
    observed_at: Timestamp,
    now: &Timestamp,
    completion_seq: u64,
) -> Result<(WorkItemLifecycle, WorkItemObservations), Box<dyn Error>> {
    let mut item = WorkItemLifecycle::new(id.clone());
    let checkout = clean_branch_checkout("issue-1-workflow", 'a')?;
    let (pr, obs) =
        build_published_pr_observations(id, terminal_id, now, completion_seq, checkout)?;
    item.set_pull_request(super::PullRequestLifecycle::Open {
        pr,
        is_draft: false,
    })?;
    item.set_session(super::SessionLifecycle::CompletionPendingConfirmation {
        terminal_id: terminal_id.clone(),
        completion_seq,
        observed_at,
    });
    Ok((item, obs))
}
