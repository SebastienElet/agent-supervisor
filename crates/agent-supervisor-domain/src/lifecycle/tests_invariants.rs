use std::{error::Error, num::NonZeroU64};

use crate::{
    AgentStatus, Forge, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber, RepositoryId,
};

use super::{
    ActiveIntention, EpochPullRequest, FencingToken, IdempotencyKey, IntentionKind, IntentionState,
    LifecycleError, NoOpReason, Observation, ObservationCoverage, ObservationDimension,
    ObservedPullRequest, ObservedPullRequestState, ObservedSession, ProbeOutcome, ProbeResolution,
    PublishedPullRequest, PullRequestLifecycle, ReconcileContext, Repository, SuspendReason,
    UnknownReason, WorkItemCommand, WorkItemEpoch, WorkItemLifecycle, reconcile,
    test_support::{lease, ready_observations, sha, ts, work_item},
};

#[test]
fn invariant_1_at_most_one_intention_and_monotonic_fencing() -> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let obs = ready_observations(&now)?;
    let ctx = ReconcileContext {
        now: now.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };

    let token1 = FencingToken::new(1)?;
    let key1 = IdempotencyKey::derive(&id, IntentionKind::StartSession, NonZeroU64::MIN);
    lifecycle.register_intention(ActiveIntention::new_pending(
        key1.clone(),
        IntentionKind::StartSession,
        lease("sup-a", 1, "2026-12-28T10:00:00Z", "2026-12-28T10:05:00Z")?,
        now.clone(),
    ))?;

    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::DispatchPendingIntention {
            idempotency_key: key1.clone(),
            kind: IntentionKind::StartSession,
            fencing_token: token1,
        }
    );

    let key2 = IdempotencyKey::derive(
        &id,
        IntentionKind::StartSession,
        NonZeroU64::new(2).ok_or("non-zero")?,
    );
    let duplicate = ActiveIntention::new_pending(
        key2,
        IntentionKind::StartSession,
        lease("sup-a", 2, "2026-12-28T10:00:10Z", "2026-12-28T10:05:10Z")?,
        now,
    );
    assert_eq!(
        lifecycle.register_intention(duplicate),
        Err(LifecycleError::IntentionAlreadyInFlight { key: key1.clone() })
    );

    lifecycle.mark_intention_dispatched(token1, ts("2026-12-28T10:00:05Z")?)?;
    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::NoOp {
            reason: NoOpReason::IntentionInFlight {
                idempotency_key: key1,
            },
        }
    );

    let stale_token = FencingToken::new(99)?;
    assert_eq!(
        lifecycle.mark_intention_uncertain(
            stale_token,
            ts("2026-12-28T10:00:15Z")?,
            NonEmptyText::parse("rpc timeout")?,
        ),
        Err(LifecycleError::StaleFencingToken {
            expected: token1,
            received: stale_token,
        })
    );
    Ok(())
}

#[test]
fn invariant_1_uncertain_intention_requires_probe_before_reemission() -> Result<(), Box<dyn Error>>
{
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let obs = ready_observations(&now)?;
    let ctx = ReconcileContext {
        now: now.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };

    let token1 = FencingToken::new(1)?;
    let key1 = IdempotencyKey::derive(&id, IntentionKind::StartSession, NonZeroU64::MIN);
    lifecycle.register_intention(ActiveIntention::new_pending(
        key1.clone(),
        IntentionKind::StartSession,
        lease("sup-a", 1, "2026-12-28T10:00:00Z", "2026-12-28T10:05:00Z")?,
        now.clone(),
    ))?;
    lifecycle.mark_intention_dispatched(token1, ts("2026-12-28T10:00:05Z")?)?;
    lifecycle.mark_intention_uncertain(
        token1,
        ts("2026-12-28T10:00:15Z")?,
        NonEmptyText::parse("rpc timeout")?,
    )?;
    assert!(lifecycle.requires_intention_probe());

    let cmd = reconcile(&lifecycle, &obs, &ctx);
    assert_eq!(
        cmd,
        WorkItemCommand::ProbeUncertainIntention {
            idempotency_key: key1.clone(),
            kind: IntentionKind::StartSession,
            fencing_token: token1,
        }
    );
    assert!(!cmd.has_external_effect());
    assert_eq!(
        lifecycle.confirm_intention(token1, ts("2026-12-28T10:00:20Z")?),
        Err(LifecycleError::ProbeRequiredBeforeReemission { key: key1 })
    );
    let still_unknown = ProbeOutcome::StillUnknown {
        reason: UnknownReason::Unobserved,
    };
    assert_eq!(
        lifecycle.resolve_uncertain_intention(
            token1,
            &still_unknown,
            ts("2026-12-28T10:00:25Z")?
        )?,
        ProbeResolution::RemainsUncertain
    );
    assert_eq!(
        lifecycle.resolve_uncertain_intention(
            token1,
            &ProbeOutcome::EffectConfirmedAbsent,
            ts("2026-12-28T10:00:30Z")?,
        )?,
        ProbeResolution::ClearedForReemission
    );

    let key2 = IdempotencyKey::derive(
        &id,
        IntentionKind::StartSession,
        NonZeroU64::new(2).ok_or("non-zero")?,
    );
    let stale_reemission = ActiveIntention::new_pending(
        key2,
        IntentionKind::StartSession,
        lease("sup-old", 1, "2026-12-28T10:00:31Z", "2026-12-28T10:05:31Z")?,
        now,
    );
    assert_eq!(
        lifecycle.register_intention(stale_reemission),
        Err(LifecycleError::StaleFencingToken {
            expected: token1,
            received: token1,
        })
    );
    Ok(())
}

#[test]
fn invariant_1_probe_effect_observed_confirms_without_reemission() -> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let token = FencingToken::new(2)?;
    let key = IdempotencyKey::derive(
        &id,
        IntentionKind::StartSession,
        NonZeroU64::new(2).ok_or("non-zero")?,
    );
    lifecycle.register_intention(ActiveIntention::new_pending(
        key,
        IntentionKind::StartSession,
        lease("sup-b", 2, "2026-12-28T10:00:35Z", "2026-12-28T10:05:35Z")?,
        now,
    ))?;
    lifecycle.mark_intention_uncertain(
        token,
        ts("2026-12-28T10:00:40Z")?,
        NonEmptyText::parse("disconnect")?,
    )?;
    let observed = lifecycle.resolve_uncertain_intention(
        token,
        &ProbeOutcome::EffectObserved,
        ts("2026-12-28T10:00:45Z")?,
    )?;
    assert_eq!(observed, ProbeResolution::Confirmed);
    assert!(matches!(
        lifecycle.active_intention().map(ActiveIntention::state),
        Some(IntentionState::Confirmed { .. })
    ));
    lifecycle.clear_confirmed_intention(token)?;
    assert!(lifecycle.active_intention().is_none());
    Ok(())
}

#[test]
fn invariant_2_exact_repository_identity_rejects_cross_repo_and_forge() -> Result<(), Box<dyn Error>>
{
    let now = ts("2026-12-28T10:00:00Z")?;
    let id_epoch1 = work_item("acme/service", "issue-42", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id_epoch1);

    let wrong_repo_pr = PullRequestLifecycle::Open {
        pr: PublishedPullRequest::new(
            PullRequestKey::new(
                Forge::Github,
                RepositoryId::parse("other/service")?,
                PullRequestNumber::new(7)?,
            ),
            WorkItemEpoch::new(1)?,
            sha('a')?,
            None,
        ),
        is_draft: false,
    };
    assert_eq!(
        lifecycle.set_pull_request(wrong_repo_pr),
        Err(LifecycleError::RepositoryMismatch {
            expected: Repository::new(Forge::Github, RepositoryId::parse("acme/service")?),
            observed: Repository::new(Forge::Github, RepositoryId::parse("other/service")?),
        })
    );

    let wrong_forge_pr = PullRequestLifecycle::Open {
        pr: PublishedPullRequest::new(
            PullRequestKey::new(
                Forge::Bitbucket,
                RepositoryId::parse("acme/service")?,
                PullRequestNumber::new(7)?,
            ),
            WorkItemEpoch::new(1)?,
            sha('a')?,
            None,
        ),
        is_draft: false,
    };
    assert_eq!(
        lifecycle.set_pull_request(wrong_forge_pr),
        Err(LifecycleError::RepositoryMismatch {
            expected: Repository::new(Forge::Github, RepositoryId::parse("acme/service")?),
            observed: Repository::new(Forge::Bitbucket, RepositoryId::parse("acme/service")?),
        })
    );

    let mut obs_wrong_repo = ready_observations(&now)?;
    obs_wrong_repo.pull_request = Observation::fresh(
        ObservedPullRequest::Present(EpochPullRequest::new(
            PullRequestKey::new(
                Forge::Github,
                RepositoryId::parse("other/service")?,
                PullRequestNumber::new(7)?,
            ),
            WorkItemEpoch::new(1)?,
            ObservedPullRequestState::Open {
                is_draft: false,
                head_sha: sha('a')?,
            },
            None,
        )),
        now.clone(),
    );
    let ctx = ReconcileContext {
        now,
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    let suspend_cmd = reconcile(&lifecycle, &obs_wrong_repo, &ctx);
    assert_eq!(
        suspend_cmd,
        WorkItemCommand::Suspend {
            reason: SuspendReason::RepositoryIdentityMismatch {
                expected: Repository::new(Forge::Github, RepositoryId::parse("acme/service")?),
                observed: Repository::new(Forge::Github, RepositoryId::parse("other/service")?),
            },
        }
    );
    assert!(!suspend_cmd.has_external_effect());
    Ok(())
}

#[test]
fn invariant_2_epoch_isolates_historical_merged_pr_from_reopened_work() -> Result<(), Box<dyn Error>>
{
    let now = ts("2026-12-28T10:00:00Z")?;
    let id_epoch1 = work_item("acme/service", "issue-42", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id_epoch1.clone());
    let ctx = ReconcileContext {
        now: now.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };

    let merged_epoch1 = EpochPullRequest::new(
        PullRequestKey::new(
            Forge::Github,
            RepositoryId::parse("acme/service")?,
            PullRequestNumber::new(10)?,
        ),
        WorkItemEpoch::new(1)?,
        ObservedPullRequestState::Merged {
            head_sha: sha('b')?,
            merged_at: ts("2026-12-28T09:00:00Z")?,
        },
        None,
    );
    lifecycle.set_pull_request(merged_epoch1.to_lifecycle())?;
    let mut obs_with_merged_e1 = ready_observations(&now)?;
    obs_with_merged_e1.pull_request =
        Observation::fresh(ObservedPullRequest::Present(merged_epoch1), now);

    assert_eq!(
        reconcile(&lifecycle, &obs_with_merged_e1, &ctx),
        WorkItemCommand::NoOp {
            reason: NoOpReason::PullRequestTerminalInEpoch,
        }
    );

    let reopened_epoch2 = lifecycle.reopen_next_epoch()?;
    assert_eq!(reopened_epoch2.id().epoch(), WorkItemEpoch::new(2)?);
    assert!(reopened_epoch2.id().same_ticket_in_repo(&id_epoch1));
    assert_eq!(
        reconcile(&reopened_epoch2, &obs_with_merged_e1, &ctx),
        WorkItemCommand::StartSession
    );
    Ok(())
}

#[test]
fn invariant_3_unknown_and_partial_retained_observations_suspend_all_external_effects()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-99", 1)?;
    let lifecycle = WorkItemLifecycle::new(id.clone());
    let ctx = ReconcileContext {
        now: now.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };

    let reason = UnknownReason::SourceUnavailable {
        detail: NonEmptyText::parse("github api 503")?,
    };
    for dimension in [
        ObservationDimension::Ticket,
        ObservationDimension::PullRequest,
        ObservationDimension::Session,
        ObservationDimension::Checkout,
    ] {
        let mut obs = ready_observations(&now)?;
        match dimension {
            ObservationDimension::Ticket => obs.ticket = Observation::unknown(reason.clone()),
            ObservationDimension::PullRequest => {
                obs.pull_request = Observation::unknown(reason.clone());
            }
            ObservationDimension::Session => obs.session = Observation::unknown(reason.clone()),
            ObservationDimension::Checkout => obs.checkout = Observation::unknown(reason.clone()),
        }
        let cmd = reconcile(&lifecycle, &obs, &ctx);
        assert_eq!(
            cmd,
            WorkItemCommand::Suspend {
                reason: SuspendReason::UnknownObservation {
                    dimension,
                    reason: reason.clone(),
                },
            }
        );
        assert!(cmd.is_suspended());
        assert!(!cmd.has_external_effect());
    }

    let mut partial_obs = ready_observations(&now)?;
    partial_obs.pull_request = Observation::retained(
        ObservedPullRequest::None,
        ts("2026-12-28T09:50:00Z")?,
        ObservationCoverage::Partial {
            scope: NonEmptyText::parse("graphql_issues_partial")?,
        },
    );
    let partial_cmd = reconcile(&lifecycle, &partial_obs, &ctx);
    assert!(partial_cmd.is_suspended());
    assert!(!partial_cmd.has_external_effect());

    let mut complete_retained = ready_observations(&now)?;
    complete_retained.pull_request = Observation::retained(
        ObservedPullRequest::None,
        ts("2026-12-28T09:58:00Z")?,
        ObservationCoverage::Complete,
    );
    assert_eq!(
        reconcile(&lifecycle, &complete_retained, &ctx),
        WorkItemCommand::StartSession
    );

    let mut pending_lifecycle = WorkItemLifecycle::new(id.clone());
    let key = IdempotencyKey::derive(&id, IntentionKind::StartSession, NonZeroU64::MIN);
    pending_lifecycle.register_intention(ActiveIntention::new_pending(
        key,
        IntentionKind::StartSession,
        lease("sup-a", 1, "2026-12-28T10:00:00Z", "2026-12-28T10:05:00Z")?,
        now.clone(),
    ))?;
    let mut unknown_session = ready_observations(&now)?;
    unknown_session.session = Observation::unknown(UnknownReason::Unobserved);
    let pending_cmd = reconcile(&pending_lifecycle, &unknown_session, &ctx);
    assert!(pending_cmd.is_suspended());
    assert!(!pending_cmd.has_external_effect());

    let mut unknown_agent_status = ready_observations(&now)?;
    unknown_agent_status.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-1")?,
            session_id: None,
            status: AgentStatus::Unknown,
            completion_seq: None,
        },
        now,
    );
    let status_cmd = reconcile(&lifecycle, &unknown_agent_status, &ctx);
    assert!(status_cmd.is_suspended());
    assert!(!status_cmd.has_external_effect());
    Ok(())
}
