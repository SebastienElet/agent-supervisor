use std::{error::Error, num::NonZeroU64};

use agent_supervisor_domain::{
    CommitSha, CoordinatorId, ExternalId, Forge, NonEmptyText, PullRequestKey, PullRequestNumber,
    RepositoryId, TicketState, Timestamp, Tracker,
    lifecycle::{
        ActiveIntention, EpochPullRequest, FencingToken, IdempotencyKey, IntentionKind,
        Observation, ObservationCoverage, ObservedCheckout, ObservedPullRequest,
        ObservedPullRequestState, ObservedSession, ObservedTicket, OwnershipLease, Repository,
        TicketIdentity, UnknownReason, WorkItemEpoch, WorkItemId, WorkItemObservations,
    },
    timestamp_from_unix_secs,
};

const BASE_UNIX_SECS: u64 = 1_798_452_000;

pub struct Rng(u64);

impl Rng {
    pub const fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    pub const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub const fn next_mod(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }

    pub fn next_usize(&mut self, bound: usize) -> usize {
        usize::try_from(self.next_mod(u64::try_from(bound).unwrap_or(1))).unwrap_or(0)
    }

    pub const fn chance(&mut self, num: u64, den: u64) -> bool {
        self.next_mod(den) < num
    }
}

pub fn ts(offset_secs: u64) -> Result<Timestamp, Box<dyn Error>> {
    Ok(timestamp_from_unix_secs(BASE_UNIX_SECS + offset_secs)?)
}

pub fn sha(ch: char) -> Result<CommitSha, Box<dyn Error>> {
    Ok(CommitSha::parse(ch.to_string().repeat(40))?)
}

pub fn text(raw: &str) -> Result<NonEmptyText, Box<dyn Error>> {
    Ok(NonEmptyText::parse(raw)?)
}

pub const fn other_forge(forge: Forge) -> Forge {
    match forge {
        Forge::Github => Forge::Bitbucket,
        Forge::Bitbucket => Forge::Gitlab,
        Forge::Gitlab => Forge::Github,
    }
}

pub fn work_item(
    forge: Forge,
    repo: &str,
    ticket: &str,
    epoch: u64,
) -> Result<WorkItemId, Box<dyn Error>> {
    Ok(WorkItemId::new(
        Repository::new(forge, RepositoryId::parse(repo)?),
        TicketIdentity::new(Tracker::GithubIssues, ExternalId::parse(ticket)?),
        WorkItemEpoch::new(epoch)?,
    ))
}

pub fn make_intention(
    id: &WorkItemId,
    kind: IntentionKind,
    attempt: u64,
    token_num: u64,
    now_secs: u64,
) -> Result<(FencingToken, ActiveIntention), Box<dyn Error>> {
    let token = FencingToken::new(token_num)?;
    let attempt_nz = NonZeroU64::new(attempt).ok_or("attempt must be non-zero")?;
    let lease = OwnershipLease::new(
        CoordinatorId::parse("sup-prop")?,
        token,
        ts(now_secs)?,
        ts(now_secs + 300)?,
    )?;
    let key = IdempotencyKey::derive(id, kind, attempt_nz);
    Ok((
        token,
        ActiveIntention::new_pending(key, kind, lease, ts(now_secs)?),
    ))
}

pub fn open_pr(
    forge: Forge,
    repo: &str,
    number: u64,
    epoch: WorkItemEpoch,
    is_draft: bool,
    sha_ch: char,
) -> Result<EpochPullRequest, Box<dyn Error>> {
    let key = PullRequestKey::new(
        forge,
        RepositoryId::parse(repo)?,
        PullRequestNumber::new(number)?,
    );
    let state = ObservedPullRequestState::Open {
        is_draft,
        head_sha: sha(sha_ch)?,
    };
    Ok(EpochPullRequest::new(
        key,
        epoch,
        state,
        Some(text("issue-work")?),
    ))
}

pub fn ready_obs(now_secs: u64) -> Result<WorkItemObservations, Box<dyn Error>> {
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

pub fn wrap_obs<T>(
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

pub fn gen_checkout(rng: &mut Rng) -> Result<ObservedCheckout, Box<dyn Error>> {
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

pub fn gen_pr_obs(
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
