use std::error::Error;

use agent_supervisor_domain::{
    PullRequestKey, PullRequestNumber, TicketState,
    lifecycle::{
        EpochPullRequest, Observation, ObservationCoverage, ObservedCheckout, ObservedPullRequest,
        ObservedPullRequestState, ObservedSession, ObservedTicket, UnknownReason, WorkItemEpoch,
        WorkItemId, WorkItemObservations,
    },
};

use super::fixtures::{Rng, open_pr, other_forge, sha, text, ts};

pub(super) fn ready_obs(now_secs: u64) -> Result<WorkItemObservations, Box<dyn Error>> {
    let now = ts(now_secs)?;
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
        checkout: Observation::fresh(ObservedCheckout::Absent, now),
    })
}

pub(super) fn wrap_obs<T>(
    rng: &mut Rng,
    value: T,
    now_secs: u64,
) -> Result<Observation<T>, Box<dyn Error>> {
    match rng.next_mod(16) {
        0..=9 => Ok(Observation::fresh(value, ts(now_secs)?)),
        10..=12 => Ok(Observation::retained(
            value,
            ts(now_secs.saturating_sub(15))?,
            ObservationCoverage::Complete,
        )),
        13 => Ok(Observation::retained(
            value,
            ts(now_secs.saturating_sub(45))?,
            ObservationCoverage::Partial {
                scope: text("partial_page")?,
            },
        )),
        14 => Ok(Observation::unknown(UnknownReason::SourceUnavailable {
            detail: text("upstream 503")?,
        })),
        _ => Ok(Observation::unknown(UnknownReason::StaleBeyondBudget {
            observed_at: ts(now_secs.saturating_sub(600))?,
        })),
    }
}

pub(super) fn gen_checkout(rng: &mut Rng) -> Result<ObservedCheckout, Box<dyn Error>> {
    match rng.next_mod(6) {
        0 => Ok(ObservedCheckout::Absent),
        1..=2 => Ok(ObservedCheckout::CleanOnExpectedBranch {
            branch: text("issue-work")?,
            head_sha: sha('a')?,
        }),
        3 => Ok(ObservedCheckout::DirtyUnpublishedWork {
            branch: text("issue-work")?,
        }),
        4 => Ok(ObservedCheckout::StaleHead {
            branch: text("issue-work")?,
            expected_head: sha('b')?,
            local_head: sha('a')?,
        }),
        _ => Ok(ObservedCheckout::BranchConflict {
            expected_branch: text("issue-work")?,
            actual_branch: text("other-branch")?,
        }),
    }
}

pub(super) fn gen_pr_obs(
    rng: &mut Rng,
    id: &WorkItemId,
    now_secs: u64,
    current_pr: Option<&EpochPullRequest>,
) -> Result<ObservedPullRequest, Box<dyn Error>> {
    let forge = id.repository().forge();
    let repo = id.repository().id().as_str();
    match rng.next_mod(14) {
        0 => Ok(ObservedPullRequest::Present(open_pr(
            forge,
            "other/repo",
            91,
            id.epoch(),
            false,
            'c',
        )?)),
        1 => Ok(ObservedPullRequest::Present(open_pr(
            other_forge(forge),
            repo,
            92,
            id.epoch(),
            false,
            'd',
        )?)),
        2 => Ok(ObservedPullRequest::Present(open_pr(
            forge,
            repo,
            93,
            id.epoch().next()?,
            false,
            'e',
        )?)),
        3 if id.epoch().get() > 1 => {
            let prev = WorkItemEpoch::new(id.epoch().get() - 1)?;
            let key = PullRequestKey::new(
                forge,
                id.repository().id().clone(),
                PullRequestNumber::new(10 + prev.get())?,
            );
            let state = ObservedPullRequestState::Merged {
                head_sha: sha('f')?,
                merged_at: ts(now_secs.saturating_sub(120))?,
            };
            Ok(ObservedPullRequest::Present(EpochPullRequest::new(
                key, prev, state, None,
            )))
        }
        _ => Ok(match current_pr {
            Some(pr) if rng.chance(4, 5) => ObservedPullRequest::Present(pr.clone()),
            Some(_) | None => ObservedPullRequest::None,
        }),
    }
}
