use std::error::Error;

use crate::{Forge, PullRequestKey, PullRequestNumber, RepositoryId};

use super::{
    EpochPullRequest, LifecycleError, NoOpReason, Observation, ObservedPullRequest,
    ObservedPullRequestState, PublishedPullRequest, PullRequestLifecycle, Repository,
    SuspendReason, WorkItemCommand, WorkItemEpoch, WorkItemLifecycle, reconcile,
    test_support::{ready_observations, reconcile_ctx, sha, ts, work_item},
};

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
    let ctx = reconcile_ctx(now);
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
    let ctx = reconcile_ctx(now.clone());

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
    assert_eq!(reopened_epoch2.id().repository(), id_epoch1.repository());
    assert_eq!(reopened_epoch2.id().ticket(), id_epoch1.ticket());
    assert_eq!(
        reconcile(&reopened_epoch2, &obs_with_merged_e1, &ctx),
        WorkItemCommand::StartSession
    );
    Ok(())
}
