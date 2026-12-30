use std::{fs, path::Path, process::Command, time::Duration};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, BitbucketError, BktTransport,
};
use agent_supervisor_domain::{
    ActorId, AdapterId, CommitSha, ExternalId, Forge, HerdrId, NonEmptyText, PullRequest,
    PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId, SchedulingMetadata,
    Ticket, TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_process::{git::SystemGitAdapter, herdr::AgentStatus};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    run::{AdapterSource, BitbucketAdapterSource},
};
use agent_supervisor_store::store::{DecisionStatus, RunMode};
use serde_json::json;

use super::{
    fixture::Fixture,
    ports::{ACTOR, BRANCH, Bitbucket, Linear, NOW, REPO, TestResult, adapter},
    review_merge::{PR_AUTHOR, seed_direct_review},
};

const WORKING_BRANCH: &str = "fix/demo-1-work";

fn git_cmd(dir: &Path, args: &[&str]) -> TestResult<String> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Cleanup Test")
        .env("GIT_AUTHOR_EMAIL", "cleanup@example.invalid")
        .env("GIT_COMMITTER_NAME", "Cleanup Test")
        .env("GIT_COMMITTER_EMAIL", "cleanup@example.invalid")
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn commit(dir: &Path, message: &str) -> TestResult<CommitSha> {
    git_cmd(dir, &["add", "--all"])?;
    git_cmd(dir, &["commit", "-m", message])?;
    Ok(CommitSha::parse(git_cmd(dir, &["rev-parse", "HEAD"])?)?)
}

fn init_switched_worktree(
    fixture: &Fixture,
    forge: Forge,
    push_working_branch: bool,
) -> TestResult<CommitSha> {
    let remote = fixture.dir.join("remote.git");
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
    fs::create_dir_all(&remote)?;
    fs::remove_dir_all(checkout)?;

    git_cmd(&remote, &["init", "--bare"])?;
    git_cmd(root, &["init", "-b", "main"])?;
    git_cmd(
        root,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    )?;
    fs::write(root.join("README.md"), "base\n")?;
    commit(root, "initial")?;
    git_cmd(root, &["push", "-u", "origin", "main"])?;

    git_cmd(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            &checkout.to_string_lossy(),
            "main",
        ],
    )?;
    git_cmd(checkout, &["checkout", "-b", WORKING_BRANCH])?;
    fs::write(checkout.join("work.txt"), "agent work\n")?;
    let head = commit(checkout, "implement on working branch")?;
    if push_working_branch {
        git_cmd(checkout, &["push", "-u", "origin", WORKING_BRANCH])?;
    }
    let host = if forge == Forge::Github {
        "github.com"
    } else {
        "bitbucket.org"
    };
    git_cmd(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://{host}/{REPO}.git"),
        ],
    )?;
    Ok(head)
}

fn set_github_pr(
    fixture: &mut Fixture,
    branch: &str,
    state: &str,
    draft: bool,
    author: &str,
    head: CommitSha,
) -> TestResult {
    fixture.github.prs = vec![CleanupPullRequestSummary {
        number: PullRequestNumber::new(1)?,
        pull_request: CleanupPullRequest {
            state: state.to_owned(),
            is_draft: draft,
            author: CleanupAuthor {
                login: ActorId::parse(author)?,
            },
            head_ref_name: branch.to_owned(),
            head_ref_oid: head,
            is_cross_repository: false,
            base_ref_name: None,
            merge_commit: None,
        },
    }];
    Ok(())
}

fn run_real_git_cleanup(
    fixture: &mut Fixture,
    status: AgentStatus,
    sources: &[&dyn AdapterSource],
) -> TestResult {
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };
    let snapshot = Fixture::snapshot(status, false)?;
    let lock = fixture.lock()?;
    run_with_ports(
        &lock,
        &mut fixture.state,
        &CleanupInputs {
            policy: &fixture.policy,
            snapshot: &snapshot,
            adapters: &fixture.adapters,
            sources,
        },
        &CleanupPorts {
            github: &fixture.github,
            git: &git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    Ok(())
}

fn bitbucket_pr_for_branch(
    branch: &str,
    destination: Option<&str>,
    state: PullRequestState,
    head: CommitSha,
    author: &str,
) -> TestResult<PullRequest> {
    Ok(PullRequest::new(PullRequestInput {
        forge: Forge::Bitbucket,
        repository: RepositoryId::parse(REPO)?,
        number: PullRequestNumber::new(2)?,
        title: NonEmptyText::parse("Working branch PR")?,
        source_branch: Some(NonEmptyText::parse(branch)?),
        destination_branch: destination.map(NonEmptyText::parse).transpose()?,
        state,
        is_draft: false,
        head_sha: head,
        author: ActorId::parse(author)?,
        updated_at: Timestamp::parse(NOW)?,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?)
}

struct SquashResponse(String);

impl BktTransport for SquashResponse {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        match path {
            "/user" => Ok(r#"{"uuid":"forge-bot"}"#.to_owned()),
            "/repositories/example/service/pullrequests/2" => Ok(self.0.clone()),
            _ => Err(BitbucketError::InvalidResponse(format!(
                "unexpected {path}"
            ))),
        }
    }
}

#[test]
fn switched_working_branch_with_ready_or_merged_github_pr_closes_workspace() -> TestResult {
    for (pr_state, pushed, expected_outcome) in [
        ("OPEN", true, "closed:pull_request_ready"),
        ("MERGED", false, "closed:pull_request_merged"),
    ] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
        let head = init_switched_worktree(&fixture, Forge::Github, pushed)?;
        fixture.adapters.push(adapter(
            AdapterId::Linear,
            Timestamp::parse(NOW)?,
            Vec::new(),
            vec![fixture.linear_ticket("in_progress")?],
        )?);
        set_github_pr(&mut fixture, WORKING_BRANCH, pr_state, false, ACTOR, head)?;

        run_real_git_cleanup(&mut fixture, AgentStatus::Done, &[])?;

        assert_eq!(
            fixture.herdr.closed.borrow().as_slice(),
            [HerdrId::parse("w1")?]
        );
        assert_eq!(fixture.outcomes()?, [expected_outcome]);
        assert!(fixture.git.tree.is_dir());
        assert_eq!(
            fixture
                .state
                .planning()
                .session_cleanups
                .get("terminal-1")
                .and_then(|record| record.launch.as_ref())
                .map(|launch| launch.branch.as_str()),
            Some(WORKING_BRANCH)
        );
    }
    Ok(())
}

#[test]
fn switched_working_branch_closes_bitbucket_ready_and_squash_merged_prs() -> TestResult {
    let mut ready = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let head = init_switched_worktree(&ready, Forge::Bitbucket, true)?;
    let time = Timestamp::parse(NOW)?;
    let pr = bitbucket_pr_for_branch(
        WORKING_BRANCH,
        Some("main"),
        PullRequestState::Open,
        head,
        "forge-bot",
    )?;
    ready.adapters = vec![
        adapter(AdapterId::Bitbucket, time.clone(), vec![pr], Vec::new())?,
        adapter(
            AdapterId::Linear,
            time,
            Vec::new(),
            vec![ready.linear_ticket("in_progress")?],
        )?,
    ];
    run_real_git_cleanup(&mut ready, AgentStatus::Idle, &[&Bitbucket])?;
    assert_eq!(
        ready.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(ready.outcomes()?, ["closed:pull_request_ready"]);

    let mut squashed = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let root = squashed.git.root.clone();
    let checkout = squashed.git.tree.clone();
    fs::remove_dir_all(&checkout)?;
    git_cmd(&root, &["init", "-b", "develop"])?;
    git_cmd(
        &root,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://bitbucket.org/{REPO}.git"),
        ],
    )?;
    fs::write(root.join("changed"), "before\n")?;
    commit(&root, "base")?;
    git_cmd(
        &root,
        &["worktree", "add", "-b", BRANCH, &checkout.to_string_lossy()],
    )?;
    git_cmd(&checkout, &["checkout", "-b", WORKING_BRANCH])?;
    fs::write(checkout.join("changed"), "published\n")?;
    let local = commit(&checkout, "local working branch commit")?;
    fs::write(root.join("changed"), "published\n")?;
    let merge = commit(&root, "squash from forge")?;
    git_cmd(
        &root,
        &["update-ref", "refs/remotes/origin/develop", merge.as_str()],
    )?;

    let time = Timestamp::parse(NOW)?;
    let pr = bitbucket_pr_for_branch(
        WORKING_BRANCH,
        Some("develop"),
        PullRequestState::Merged,
        CommitSha::parse("a".repeat(40))?,
        "forge-bot",
    )?;
    squashed.adapters = vec![
        adapter(AdapterId::Bitbucket, time.clone(), vec![pr], Vec::new())?,
        adapter(
            AdapterId::Linear,
            time,
            Vec::new(),
            vec![squashed.linear_ticket("done")?],
        )?,
    ];
    let response = json!({
        "id": 2,
        "state": "MERGED",
        "author": { "uuid": "forge-bot" },
        "source": {
            "branch": { "name": WORKING_BRANCH },
            "commit": { "hash": "a".repeat(12) },
            "repository": { "full_name": REPO }
        },
        "destination": { "branch": { "name": "develop" }, "repository": { "full_name": REPO } },
        "merge_commit": { "hash": &merge.as_str()[..12] }
    });
    let forge = BitbucketAdapterSource::new(
        BitbucketConfig::new(vec![RepositoryId::parse(REPO)?], BitbucketEdition::Cloud)?,
        SquashResponse(response.to_string()),
    );
    let linear = Linear(squashed.linear_ticket("done")?);
    run_real_git_cleanup(&mut squashed, AgentStatus::Done, &[&linear, &forge])?;

    assert_eq!(
        squashed.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(squashed.outcomes()?, ["closed:pull_request_merged"]);
    assert_eq!(git_cmd(&checkout, &["rev-parse", "HEAD"])?, local.as_str());
    Ok(())
}

#[test]
fn switched_working_branch_still_refuses_lock_detached_head_and_missing_pr() -> TestResult {
    let mut locked = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    let head = init_switched_worktree(&locked, Forge::Github, true)?;
    git_cmd(
        &locked.git.root,
        &["worktree", "lock", &locked.git.tree.to_string_lossy()],
    )?;
    locked.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![locked.linear_ticket("in_progress")?],
    )?);
    set_github_pr(&mut locked, WORKING_BRANCH, "OPEN", false, ACTOR, head)?;
    run_real_git_cleanup(&mut locked, AgentStatus::Done, &[])?;
    assert!(locked.herdr.closed.borrow().is_empty());
    assert_eq!(locked.outcomes()?, ["skipped:locked_or_changed_worktree"]);

    let mut detached = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    let head = init_switched_worktree(&detached, Forge::Github, true)?;
    git_cmd(&detached.git.tree, &["checkout", "--detach", head.as_str()])?;
    detached.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![detached.linear_ticket("in_progress")?],
    )?);
    set_github_pr(&mut detached, WORKING_BRANCH, "OPEN", false, ACTOR, head)?;
    run_real_git_cleanup(&mut detached, AgentStatus::Done, &[])?;
    assert!(detached.herdr.closed.borrow().is_empty());
    assert_eq!(detached.outcomes()?, ["skipped:locked_or_changed_worktree"]);

    let mut unpublished = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    let head = init_switched_worktree(&unpublished, Forge::Github, true)?;
    unpublished.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![unpublished.linear_ticket("in_progress")?],
    )?);
    set_github_pr(&mut unpublished, BRANCH, "OPEN", false, ACTOR, head)?;
    run_real_git_cleanup(&mut unpublished, AgentStatus::Done, &[])?;
    assert!(unpublished.herdr.closed.borrow().is_empty());
    assert_eq!(
        unpublished.outcomes()?,
        ["skipped:work_not_published_or_completed"]
    );
    Ok(())
}

#[test]
fn switched_working_branch_still_refuses_foreign_author_and_changed_target() -> TestResult {
    let mut foreign_author = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    let head = init_switched_worktree(&foreign_author, Forge::Github, true)?;
    foreign_author.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![foreign_author.linear_ticket("in_progress")?],
    )?);
    set_github_pr(
        &mut foreign_author,
        WORKING_BRANCH,
        "OPEN",
        false,
        "someone-else",
        head,
    )?;
    run_real_git_cleanup(&mut foreign_author, AgentStatus::Done, &[])?;
    assert!(foreign_author.herdr.closed.borrow().is_empty());
    assert_eq!(
        foreign_author.outcomes()?,
        ["skipped:pull_request_owned_by_someone_else"]
    );

    let mut changed_checkout = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    let head = init_switched_worktree(&changed_checkout, Forge::Github, true)?;
    changed_checkout
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("cleanup")?
        .launch
        .as_mut()
        .ok_or("launch")?
        .checkout = changed_checkout.dir.join("other-checkout");
    changed_checkout.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![changed_checkout.linear_ticket("in_progress")?],
    )?);
    set_github_pr(
        &mut changed_checkout,
        WORKING_BRANCH,
        "OPEN",
        false,
        ACTOR,
        head,
    )?;
    run_real_git_cleanup(&mut changed_checkout, AgentStatus::Done, &[])?;
    assert!(changed_checkout.herdr.closed.borrow().is_empty());
    assert_eq!(changed_checkout.outcomes()?, ["skipped:checkout_changed"]);

    let mut changed_origin = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    let head = init_switched_worktree(&changed_origin, Forge::Github, true)?;
    git_cmd(
        &changed_origin.git.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/other/repo.git",
        ],
    )?;
    changed_origin.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![changed_origin.linear_ticket("in_progress")?],
    )?);
    set_github_pr(
        &mut changed_origin,
        WORKING_BRANCH,
        "OPEN",
        false,
        ACTOR,
        head,
    )?;
    run_real_git_cleanup(&mut changed_origin, AgentStatus::Done, &[])?;
    assert!(changed_origin.herdr.closed.borrow().is_empty());
    assert_eq!(changed_origin.outcomes()?, ["skipped:repository_changed"]);
    Ok(())
}

#[test]
fn switched_working_branch_closes_open_github_issue_and_keeps_switched_direct_review_open()
-> TestResult {
    let mut gh_issue = Fixture::new(RunMode::Live, Forge::Github, "example/service#1")?;
    let head = init_switched_worktree(&gh_issue, Forge::Github, true)?;
    let open_ticket = Ticket::new(TicketInput {
        scheduling: SchedulingMetadata {
            assignees: vec![ACTOR.to_owned()],
            complete: true,
            ..SchedulingMetadata::default()
        },
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse("issue-node")?,
        key: TicketKey::parse("example/service#1")?,
        title: NonEmptyText::parse("Example issue")?,
        state: TicketState::parse("open")?,
        updated_at: Timestamp::parse(NOW)?,
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
    })?;
    gh_issue.adapters = vec![adapter(
        AdapterId::Github,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![open_ticket],
    )?];
    set_github_pr(&mut gh_issue, WORKING_BRANCH, "OPEN", false, ACTOR, head)?;
    run_real_git_cleanup(&mut gh_issue, AgentStatus::Done, &[])?;
    assert_eq!(
        gh_issue.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(gh_issue.outcomes()?, ["closed:pull_request_ready"]);

    let mut review = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = init_switched_worktree(&review, Forge::Github, true)?;
    seed_direct_review(
        &mut review,
        Forge::Github,
        1,
        ACTOR,
        head.clone(),
        DecisionStatus::Sent,
    )?;
    set_github_pr(&mut review, BRANCH, "MERGED", false, PR_AUTHOR, head)?;
    run_real_git_cleanup(&mut review, AgentStatus::Done, &[])?;
    assert!(review.herdr.closed.borrow().is_empty());
    assert_eq!(review.outcomes()?, ["skipped:locked_or_changed_worktree"]);
    Ok(())
}
