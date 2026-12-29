use std::{error::Error, num::NonZeroU64};

use crate::{CoordinatorId, Forge, HerdrId, PullRequestKey, PullRequestNumber, RepositoryId};

use super::{
    ActiveIntention, EpochPullRequest, FencingToken, IdempotencyKey, IntentionKind, Observation,
    ObservedPullRequest, ObservedPullRequestState, OwnershipLease, SessionLifecycle,
    WorkItemCommand, WorkItemEpoch, WorkItemLifecycle, reconcile,
    test_support::{ready_observations, reconcile_ctx, sha, ts, work_item},
};

#[test]
fn reference_path_and_validation_boundaries() -> Result<(), Box<dyn Error>> {
    assert!(WorkItemEpoch::new(0).is_err());
    assert!(FencingToken::new(0).is_err());
    assert!(IdempotencyKey::parse("").is_err());
    assert!(IdempotencyKey::parse("bad key with space").is_err());
    assert!(
        OwnershipLease::new(
            CoordinatorId::parse("sup-a")?,
            FencingToken::new(1)?,
            ts("2026-12-28T10:05:00Z")?,
            ts("2026-12-28T10:05:00Z")?,
        )
        .is_err()
    );

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/app", "303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let obs = ready_observations(&t0)?;
    let ctx = reconcile_ctx(t0.clone());
    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::StartSession
    );

    let token = FencingToken::new(1)?;
    let key = IdempotencyKey::derive(&id, IntentionKind::StartSession, NonZeroU64::MIN);
    lifecycle.register_intention(ActiveIntention::new_pending(
        key,
        IntentionKind::StartSession,
        OwnershipLease::new(
            CoordinatorId::parse("sup-a")?,
            token,
            t0.clone(),
            ts("2026-12-28T10:10:00Z")?,
        )?,
        t0.clone(),
    ))?;
    lifecycle.mark_intention_dispatched(token, ts("2026-12-28T10:00:02Z")?)?;
    lifecycle.confirm_intention(token, ts("2026-12-28T10:00:05Z")?)?;
    lifecycle.clear_confirmed_intention(token)?;
    lifecycle.set_session(SessionLifecycle::Active {
        terminal_id: HerdrId::parse("term-303")?,
        session_id: None,
        last_completion_seq: None,
    });
    assert!(lifecycle.consumes_capacity());

    let encoded = serde_json::to_string(&lifecycle)?;
    let decoded: WorkItemLifecycle = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, lifecycle);

    let pr_key = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("acme/app")?,
        PullRequestNumber::new(330)?,
    );
    let mut future_obs = ready_observations(&t0)?;
    future_obs.pull_request = Observation::fresh(
        ObservedPullRequest::Present(EpochPullRequest::new(
            pr_key,
            WorkItemEpoch::new(2)?,
            ObservedPullRequestState::Open {
                is_draft: false,
                head_sha: sha('f')?,
            },
            None,
        )),
        t0,
    );
    assert!(reconcile(&lifecycle, &future_obs, &ctx).is_suspended());
    Ok(())
}
