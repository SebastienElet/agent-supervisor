use agent_supervisor_domain::{
    ActorId, AdapterId, Forge, HerdrId, PullRequestNumber, PullRequestState, RepositoryId,
    Timestamp,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupForgePort, CleanupIssue, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::cleanup::{CleanupInputs, CleanupPorts, run_with_ports};
use agent_supervisor_store::store::{DecisionStatus, RunMode};

use super::{
    fixture::Fixture,
    ports::{
        ACTOR, BRANCH, Bitbucket, NOW, PrFixtureSpec, REPO, TestResult, adapter, make_pull_request,
    },
    review_merge::{PR_AUTHOR, seed_direct_review},
};

#[test]
fn bitbucket_review_workspace_closes_for_verified_reviewer_on_merged_pr() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let time = Timestamp::parse(NOW)?;
    let head = fixture.git.head.clone();
    seed_direct_review(
        &mut fixture,
        Forge::Bitbucket,
        2,
        "forge-bot",
        head.clone(),
        DecisionStatus::Handled,
    )?;
    let pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Contributor Bitbucket PR",
        destination_branch: None,
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha: head,
        author: PR_AUTHOR,
        updated_at: time.clone(),
        requested_reviewers: None,
        review_viewer: Some("forge-bot"),
    })?;
    fixture.adapters = vec![adapter(AdapterId::Bitbucket, time, vec![pr], Vec::new())?];
    fixture.git.pushed = false;

    fixture.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    Ok(())
}

#[test]
fn active_review_decision_without_verdict_keeps_open_pr_workspace_open() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = fixture.git.head.clone();
    seed_direct_review(
        &mut fixture,
        Forge::Github,
        1,
        ACTOR,
        head,
        DecisionStatus::Sent,
    )?;
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;

    fixture.pass_done()?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:pending_human_decision"]);
    Ok(())
}

struct NumericIdGithub {
    prs: Vec<CleanupPullRequestSummary>,
    actor_id: Option<&'static str>,
}

impl CleanupForgePort for NumericIdGithub {
    fn authenticated_actor(&self) -> Result<ActorId, String> {
        ActorId::parse(ACTOR).map_err(|error| error.to_string())
    }

    fn authenticated_actor_id(&self) -> Result<Option<ActorId>, String> {
        self.actor_id
            .map(|id| ActorId::parse(id).map_err(|error| error.to_string()))
            .transpose()
    }

    fn view_issue(&self, _: &RepositoryId, _: PullRequestNumber) -> Result<CleanupIssue, String> {
        Err("unexpected view_issue".to_owned())
    }

    fn list_pull_requests_for_branch(
        &self,
        _: &RepositoryId,
        _: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>, String> {
        Ok(self.prs.clone())
    }
}

#[test]
fn github_numeric_reviewer_id_verifies_authenticated_actor_id() -> TestResult {
    for (actor_id, should_close) in [(Some("1001"), true), (Some("2002"), false), (None, false)] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let repo = RepositoryId::parse(REPO)?;
        fixture
            .policy
            .repositories
            .get_mut(&repo)
            .ok_or("repo rule")?
            .user = Some("1001".to_owned());
        let head = fixture.git.head.clone();
        seed_direct_review(
            &mut fixture,
            Forge::Github,
            1,
            "1001",
            head.clone(),
            DecisionStatus::Obsolete,
        )?;
        fixture.git.pushed = false;
        let github = NumericIdGithub {
            prs: vec![CleanupPullRequestSummary {
                number: PullRequestNumber::new(1)?,
                pull_request: CleanupPullRequest {
                    state: "MERGED".to_owned(),
                    is_draft: false,
                    author: CleanupAuthor {
                        login: ActorId::parse(PR_AUTHOR)?,
                    },
                    head_ref_name: BRANCH.to_owned(),
                    head_ref_oid: head,
                    is_cross_repository: false,
                    base_ref_name: None,
                    merge_commit: None,
                },
            }],
            actor_id,
        };
        let lock = fixture.lock()?;
        let snapshot = Fixture::snapshot(AgentStatus::Done, false)?;
        run_with_ports(
            &lock,
            &mut fixture.state,
            &CleanupInputs {
                policy: &fixture.policy,
                snapshot: &snapshot,
                adapters: &fixture.adapters,
                sources: &[],
            },
            &CleanupPorts {
                github: &github,
                git: &fixture.git,
                herdr: &fixture.herdr,
            },
        )?;
        lock.release()?;
        if should_close {
            assert_eq!(
                fixture.herdr.closed.borrow().as_slice(),
                [HerdrId::parse("w1")?]
            );
            assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
        } else {
            assert!(fixture.herdr.closed.borrow().is_empty());
            assert_eq!(
                fixture.outcomes()?,
                ["skipped:pull_request_owned_by_someone_else"]
            );
        }
    }
    Ok(())
}
