use std::{error::Error, num::NonZeroU64};

use agent_supervisor_domain::{
    CommitSha, CoordinatorId, ExternalId, Forge, NonEmptyText, PullRequestKey, PullRequestNumber,
    RepositoryId, Timestamp, Tracker,
    lifecycle::{
        ActiveIntention, EpochPullRequest, FencingToken, IdempotencyKey, IntentionKind,
        ObservedPullRequestState, OwnershipLease, Repository, TicketIdentity, WorkItemEpoch,
        WorkItemId,
    },
    timestamp_from_unix_secs,
};

const BASE_UNIX_SECS: u64 = 1_798_452_000;

pub(super) struct Rng(u64);

impl Rng {
    pub(super) const fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    pub(super) const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(super) const fn next_mod(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }

    pub(super) fn next_usize(&mut self, bound: usize) -> usize {
        usize::try_from(self.next_mod(u64::try_from(bound).unwrap_or(1))).unwrap_or(0)
    }

    pub(super) const fn chance(&mut self, num: u64, den: u64) -> bool {
        self.next_mod(den) < num
    }
}

pub(super) fn ts(offset_secs: u64) -> Result<Timestamp, Box<dyn Error>> {
    Ok(timestamp_from_unix_secs(BASE_UNIX_SECS + offset_secs)?)
}

pub(super) fn sha(ch: char) -> Result<CommitSha, Box<dyn Error>> {
    Ok(CommitSha::parse(ch.to_string().repeat(40))?)
}

pub(super) fn text(raw: &str) -> Result<NonEmptyText, Box<dyn Error>> {
    Ok(NonEmptyText::parse(raw)?)
}

pub(super) const fn other_forge(forge: Forge) -> Forge {
    match forge {
        Forge::Github => Forge::Bitbucket,
        Forge::Bitbucket => Forge::Gitlab,
        Forge::Gitlab => Forge::Github,
    }
}

pub(super) fn work_item(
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

pub(super) fn make_intention(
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

pub(super) fn open_pr(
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
