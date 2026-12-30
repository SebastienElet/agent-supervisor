use std::{fs, path::Path, process::Command, time::Duration};

use agent_supervisor_domain::{
    ActorId, AdapterId, CommitSha, EventId, ExternalId, Forge, HerdrId, NonEmptyText,
    PullRequestNumber, SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState, Timestamp,
    Tracker,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_process::{git::SystemGitAdapter, herdr::AgentStatus};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    run::AdapterSource,
};
use agent_supervisor_store::{
    planning::CompletionConfirmation,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HumanDecisionContext, RunMode,
    },
};

use super::{
    fixture::Fixture,
    ports::{ACTOR, BRANCH, NOW, REPO, TestResult, adapter},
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

#[test]
fn finished_ticket_closes_regardless_of_branch_local_commits_in_progress_or_missing_pr()
-> TestResult {
    for case in [
        "different_branch",
        "local_only_commits_and_dirty",
        "ticket_still_in_progress",
        "no_pr",
    ] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
        let _head = init_switched_worktree(&fixture, Forge::Github, false)?;
        if case == "local_only_commits_and_dirty" {
            fs::write(fixture.git.tree.join("untracked.tmp"), "uncommitted\n")?;
        }
        if case == "ticket_still_in_progress" {
            fixture.adapters.push(adapter(
                AdapterId::Linear,
                Timestamp::parse(NOW)?,
                Vec::new(),
                vec![fixture.linear_ticket("in_progress")?],
            )?);
        }
        assert!(fixture.github.prs.is_empty());

        run_real_git_cleanup(&mut fixture, AgentStatus::Done, &[])?;

        assert_eq!(
            fixture.herdr.closed.borrow().as_slice(),
            [HerdrId::parse("w1")?],
            "case={case}"
        );
        assert_eq!(
            fixture.outcomes()?,
            ["closed:session_completed"],
            "case={case}"
        );
    }
    Ok(())
}

fn seed_explicit_question(
    fixture: &mut Fixture,
    q_id: &DecisionId,
    event: EventId,
    at: &Timestamp,
) -> TestResult {
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            q_id.clone(),
            DecisionKind::parse("agent_question")?,
            vec![event],
            NonEmptyText::parse("Agent recorded explicit question")?,
            at.clone(),
        )?)?;
    fixture.state.set_decision_human_context(
        q_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("DEMO-1")?,
            question: Some(NonEmptyText::parse("Which option should I pick?")?),
            explicit: true,
        },
    )?;
    fixture.state.await_decision_human(
        q_id,
        at.clone(),
        NonEmptyText::parse("Awaiting operator")?,
    )?;
    Ok(())
}

#[test]
fn explicit_question_keeps_workspace_open_until_resumed_finish_or_ticket_close() -> TestResult {
    let earlier = Timestamp::parse("2026-01-02T03:00:00Z")?;
    let mut resumed = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    resumed
        .state
        .planning_mut()
        .executions
        .get_mut("DEMO-1")
        .ok_or("execution")?
        .completion = Some(CompletionConfirmation {
        observed_at: earlier.clone(),
        completion_seq: 1,
        confirmed: true,
    });
    resumed.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![resumed.linear_ticket("in_progress")?],
    )?);
    let q_id = DecisionId::parse("agent-question-explicit")?;
    let event = EventId::Ticket {
        tracker: Tracker::Linear,
        ticket_id: ExternalId::parse("linear-1")?,
        state: TicketState::parse("in_progress")?,
        updated_at: earlier.clone(),
    };
    seed_explicit_question(&mut resumed, &q_id, event.clone(), &earlier)?;

    resumed.pass_done()?;
    assert!(resumed.herdr.closed.borrow().is_empty());
    assert_eq!(resumed.outcomes()?, ["skipped:pending_human_decision"]);

    resumed
        .state
        .planning_mut()
        .executions
        .get_mut("DEMO-1")
        .ok_or("execution")?
        .completion = Some(CompletionConfirmation {
        observed_at: Timestamp::parse(NOW)?,
        completion_seq: 2,
        confirmed: true,
    });
    resumed
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .completion_seq = Some(2);
    resumed.pass_with_seq(AgentStatus::Done, false, Some(2), &[])?;
    assert_eq!(
        resumed.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        resumed.outcomes()?,
        ["skipped:pending_human_decision", "closed:session_completed"]
    );
    assert_eq!(
        resumed
            .state
            .historical_decision(&q_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );

    let mut closed_ticket = Fixture::new(RunMode::Live, Forge::Github, "DEMO-1")?;
    closed_ticket.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![closed_ticket.linear_ticket("done")?],
    )?);
    seed_explicit_question(&mut closed_ticket, &q_id, event, &Timestamp::parse(NOW)?)?;
    closed_ticket.pass_done()?;
    assert_eq!(
        closed_ticket.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(closed_ticket.outcomes()?, ["closed:session_completed"]);
    assert_eq!(
        closed_ticket
            .state
            .historical_decision(&q_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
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
    assert_eq!(gh_issue.outcomes()?, ["closed:session_completed"]);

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
