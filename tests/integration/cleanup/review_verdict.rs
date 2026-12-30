use std::{fs, path::Path, process::Command, time::Duration};

use agent_supervisor_domain::{
    CommitSha, EventId, Forge, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber,
    RepositoryId, Timestamp,
};
use agent_supervisor_process::{git::SystemGitAdapter, herdr::AgentStatus};
use agent_supervisor_runtime::cleanup::{CleanupInputs, CleanupPorts, run_with_ports};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HumanDecisionContext, RunMode,
};

use super::{
    fixture::Fixture,
    human_questions::attach_pr_decision,
    ports::{ACTOR, BRANCH, NOW, REPO, TestResult},
    review_merge::{PR_AUTHOR, seed_direct_review},
};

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

fn init_review_repo_at_head_a(fixture: &Fixture) -> TestResult<CommitSha> {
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
    fs::write(checkout.join("feature.txt"), "initial PR change\n")?;
    let head_a = commit(checkout, "initial PR commit A")?;
    git_cmd(checkout, &["push", "-u", "origin", BRANCH])?;
    Ok(head_a)
}

fn set_github_origin(root: &Path) -> TestResult {
    git_cmd(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://github.com/{REPO}.git"),
        ],
    )?;
    Ok(())
}

fn run_real_git_cleanup(fixture: &mut Fixture) -> TestResult {
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };
    let snapshot = Fixture::snapshot(AgentStatus::Done, false)?;
    let lock = fixture.lock()?;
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
            github: &fixture.github,
            git: &git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    Ok(())
}

fn seed_review_with_question(
    fixture: &mut Fixture,
    head: CommitSha,
    park_launch: bool,
) -> TestResult<(DecisionId, DecisionId)> {
    let (launch_id, _) =
        seed_direct_review(fixture, Forge::Github, 1, ACTOR, head, DecisionStatus::Sent)?;
    let question = NonEmptyText::parse("Should I request changes on this helper?")?;
    let time = Timestamp::parse("2026-01-02T03:02:00Z")?;
    fixture
        .state
        .record_agent_question(&launch_id, question.clone())?;
    if park_launch {
        fixture.state.await_decision_human(
            &launch_id,
            time.clone(),
            NonEmptyText::parse("Direct review paused on an operator question")?,
        )?;
    }
    let question_id = DecisionId::parse("review-agent-question")?;
    attach_pr_decision(
        fixture,
        &question_id,
        "agent_question",
        "Reviewer asked a question",
        &question,
        &time,
    )?;
    fixture.state.await_decision_human(
        &question_id,
        time,
        NonEmptyText::parse("Waiting for operator response")?,
    )?;
    Ok((launch_id, question_id))
}

#[test]
fn published_changes_requested_verdict_on_reviewed_head_closes_review_and_retires_questions()
-> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = fixture.git.head.clone();
    let (launch_id, question_id) = seed_review_with_question(&mut fixture, head.clone(), true)?;
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;
    fixture.github.verdict_heads = vec![head];
    fixture.git.clean = true;
    fixture.git.pushed = true;

    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_verdict_published"]);

    let saved = fixture.store.load_state()?.ok_or("saved state")?;
    for id in [&launch_id, &question_id] {
        assert!(saved.active_decision(id).is_none());
        let archived = saved.historical_decision(id).ok_or("archived decision")?;
        assert_eq!(archived.status(), DecisionStatus::Obsolete);
        assert!(
            archived
                .human_context()
                .and_then(|context| context.question.as_ref())
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn missing_verdict_or_verdict_for_another_head_keeps_review_workspace_open() -> TestResult {
    let other_head = CommitSha::parse("b".repeat(40))?;
    for (label, verdict_heads, launch_status) in [
        (
            "missing_verdict_active_launch",
            Vec::new(),
            DecisionStatus::Sent,
        ),
        (
            "missing_verdict_obsolete_launch",
            Vec::new(),
            DecisionStatus::Obsolete,
        ),
        (
            "wrong_head_verdict_active_launch",
            vec![other_head.clone()],
            DecisionStatus::Sent,
        ),
        (
            "wrong_head_verdict_obsolete_launch",
            vec![other_head],
            DecisionStatus::Obsolete,
        ),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let head = fixture.git.head.clone();
        seed_direct_review(&mut fixture, Forge::Github, 1, ACTOR, head, launch_status)?;
        fixture.github_pr("OPEN", false, PR_AUTHOR)?;
        fixture.github.verdict_heads = verdict_heads;

        fixture.pass_done()?;
        assert!(fixture.herdr.closed.borrow().is_empty(), "{label}");
        let expected = if launch_status.is_active() {
            "skipped:pending_human_decision"
        } else {
            "skipped:work_not_published_or_completed"
        };
        assert_eq!(fixture.outcomes()?, [expected], "{label}");
    }
    Ok(())
}

#[test]
fn published_verdict_still_refuses_dirty_or_unpublished_review_checkout() -> TestResult {
    for (clean, pushed, expected) in [
        (false, true, "skipped:dirty_worktree"),
        (true, false, "skipped:unpushed_commits"),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let head = fixture.git.head.clone();
        seed_review_with_question(&mut fixture, head.clone(), true)?;
        fixture.github_pr("OPEN", false, PR_AUTHOR)?;
        fixture.github.verdict_heads = vec![head];
        fixture.git.clean = clean;
        fixture.git.pushed = pushed;

        fixture.pass_done()?;
        assert!(fixture.herdr.closed.borrow().is_empty());
        assert_eq!(fixture.outcomes()?, [expected]);
    }
    Ok(())
}

#[test]
fn closing_finished_review_head_preserves_pending_review_request_for_newer_head() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let reviewed_head = fixture.git.head.clone();
    let newer_head = CommitSha::parse("c".repeat(40))?;
    let (launch_id, question_id) =
        seed_review_with_question(&mut fixture, reviewed_head.clone(), true)?;
    let newer_id = DecisionId::parse("review-newer-head")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            newer_id.clone(),
            DecisionKind::parse("review_requested")?,
            vec![EventId::PullRequestHead {
                pr: PullRequestKey::new(
                    Forge::Github,
                    RepositoryId::parse(REPO)?,
                    PullRequestNumber::new(1)?,
                ),
                head_sha: newer_head,
            }],
            NonEmptyText::parse("Review requested on newer head")?,
            Timestamp::parse(NOW)?,
        )?)?;
    fixture.state.set_decision_human_context(
        &newer_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: None,
            explicit: false,
        },
    )?;
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;
    fixture.github.verdict_heads = vec![reviewed_head];

    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_verdict_published"]);
    let saved = fixture.store.load_state()?.ok_or("saved state")?;
    assert!(saved.active_decision(&launch_id).is_none());
    assert!(saved.active_decision(&question_id).is_none());
    assert_eq!(
        saved.active_decision(&newer_id).map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}

fn seed_pending_review_request(
    fixture: &mut Fixture,
    id: &DecisionId,
    event: EventId,
    summary: &str,
) -> TestResult {
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("review_requested")?,
            vec![event],
            NonEmptyText::parse(summary)?,
            Timestamp::parse(NOW)?,
        )?)?;
    fixture.state.set_decision_human_context(
        id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: None,
            explicit: false,
        },
    )?;
    Ok(())
}

#[test]
fn descendant_head_verdict_closes_review_workspace_and_settles_launch_review() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head_a = init_review_repo_at_head_a(&fixture)?;
    let (_, launch_event) = seed_direct_review(
        &mut fixture,
        Forge::Github,
        1,
        ACTOR,
        head_a,
        DecisionStatus::Obsolete,
    )?;

    fs::write(fixture.git.tree.join("fix.txt"), "review fix commit\n")?;
    let head_b = commit(&fixture.git.tree, "review fix commit B")?;
    git_cmd(&fixture.git.tree, &["push", "origin", BRANCH])?;
    set_github_origin(&fixture.git.root)?;

    fixture.git.head = head_b.clone();
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;
    fixture.github.verdict_heads = vec![head_b.clone()];

    let pr_key = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse(REPO)?,
        PullRequestNumber::new(1)?,
    );
    let descendant_event = EventId::PullRequestHead {
        pr: pr_key.clone(),
        head_sha: head_b,
    };
    let descendant_request_id = DecisionId::parse("review-request-head-b")?;
    seed_pending_review_request(
        &mut fixture,
        &descendant_request_id,
        descendant_event.clone(),
        "Review requested on B",
    )?;
    let newer_request_id = DecisionId::parse("review-request-head-c")?;
    seed_pending_review_request(
        &mut fixture,
        &newer_request_id,
        EventId::PullRequestHead {
            pr: pr_key,
            head_sha: CommitSha::parse("c".repeat(40))?,
        },
        "Review requested on unrelated newer head C",
    )?;

    run_real_git_cleanup(&mut fixture)?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_verdict_published"]);

    let saved = fixture.store.load_state()?.ok_or("saved state")?;
    assert!(
        saved
            .planning()
            .direct_reviews
            .get(&launch_event)
            .ok_or("launch direct review")?
            .verdict_observed
    );
    assert!(
        saved
            .planning()
            .direct_reviews
            .get(&descendant_event)
            .is_some_and(|entry| entry.verdict_observed)
    );
    assert_eq!(
        saved
            .historical_decision(&descendant_request_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert_eq!(
        saved
            .active_decision(&newer_request_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    assert_eq!(
        saved
            .planning()
            .step_results
            .get(&fixture.work)
            .and_then(|steps| steps.get("steps.review.review.result"))
            .map(String::as_str),
        Some("completed")
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum MissingVerdictCase {
    None,
    SupersededLaunchHead,
    UnrelatedHead,
    SupersededCheckoutHead,
}

#[test]
fn descendant_head_without_verdict_on_current_head_keeps_workspace_open() -> TestResult {
    let unrelated = CommitSha::parse("d".repeat(40))?;
    let newer_c = CommitSha::parse("c".repeat(40))?;
    for (label, case) in [
        ("no_verdict", MissingVerdictCase::None),
        (
            "verdict_only_on_superseded_launch_head",
            MissingVerdictCase::SupersededLaunchHead,
        ),
        (
            "verdict_only_on_unrelated_head",
            MissingVerdictCase::UnrelatedHead,
        ),
        (
            "verdict_only_on_superseded_checkout_head",
            MissingVerdictCase::SupersededCheckoutHead,
        ),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let head_a = init_review_repo_at_head_a(&fixture)?;
        let (_, launch_event) = seed_direct_review(
            &mut fixture,
            Forge::Github,
            1,
            ACTOR,
            head_a.clone(),
            DecisionStatus::Obsolete,
        )?;
        fs::write(fixture.git.tree.join("fix.txt"), "review fix commit\n")?;
        let head_b = commit(&fixture.git.tree, "review fix commit B")?;
        git_cmd(&fixture.git.tree, &["push", "origin", BRANCH])?;
        set_github_origin(&fixture.git.root)?;

        fixture.git.head = if matches!(case, MissingVerdictCase::SupersededCheckoutHead) {
            newer_c.clone()
        } else {
            head_b.clone()
        };
        fixture.github_pr("OPEN", false, PR_AUTHOR)?;
        fixture.github.verdict_heads = match case {
            MissingVerdictCase::None => Vec::new(),
            MissingVerdictCase::SupersededLaunchHead => vec![head_a],
            MissingVerdictCase::UnrelatedHead => vec![unrelated.clone()],
            MissingVerdictCase::SupersededCheckoutHead => vec![head_b],
        };

        run_real_git_cleanup(&mut fixture)?;
        assert!(fixture.herdr.closed.borrow().is_empty(), "case={label}");
        assert_eq!(
            fixture.outcomes()?,
            ["skipped:work_not_published_or_completed"],
            "case={label}"
        );
        let saved = fixture.store.load_state()?.ok_or("saved state")?;
        assert!(
            !saved
                .planning()
                .direct_reviews
                .get(&launch_event)
                .ok_or("launch review")?
                .verdict_observed,
            "case={label}"
        );
    }
    Ok(())
}

#[test]
fn descendant_head_refuses_dirty_unpushed_rewritten_history_and_open_question() -> TestResult {
    for (case, expected_outcome) in [
        ("dirty", "skipped:dirty_worktree"),
        ("unpushed", "skipped:unpushed_commits"),
        (
            "rewritten_history",
            "skipped:work_not_published_or_completed",
        ),
        ("open_question", "skipped:pending_human_decision"),
        ("open_launch_question", "skipped:pending_human_decision"),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let head_a = init_review_repo_at_head_a(&fixture)?;
        let (launch_id, launch_event) = seed_direct_review(
            &mut fixture,
            Forge::Github,
            1,
            ACTOR,
            head_a,
            DecisionStatus::Obsolete,
        )?;

        let head_b = if case == "rewritten_history" {
            fs::write(fixture.git.tree.join("feature.txt"), "amended PR change\n")?;
            git_cmd(&fixture.git.tree, &["add", "--all"])?;
            git_cmd(
                &fixture.git.tree,
                &["commit", "--amend", "-m", "amended commit B"],
            )?;
            let amended = CommitSha::parse(git_cmd(&fixture.git.tree, &["rev-parse", "HEAD"])?)?;
            git_cmd(&fixture.git.tree, &["push", "--force", "origin", BRANCH])?;
            amended
        } else {
            fs::write(fixture.git.tree.join("fix.txt"), "review fix commit\n")?;
            let committed = commit(&fixture.git.tree, "review fix commit B")?;
            if case != "unpushed" {
                git_cmd(&fixture.git.tree, &["push", "origin", BRANCH])?;
            }
            committed
        };
        if case == "dirty" {
            fs::write(fixture.git.tree.join("untracked.tmp"), "dirty\n")?;
        }
        set_github_origin(&fixture.git.root)?;

        fixture.git.head = head_b.clone();
        fixture.github_pr("OPEN", false, PR_AUTHOR)?;
        fixture.github.verdict_heads = vec![head_b];

        if case == "open_question" {
            let question = NonEmptyText::parse("Should I enqueue or wait for manual sign-off?")?;
            let time = Timestamp::parse(NOW)?;
            fixture
                .state
                .record_agent_question(&launch_id, question.clone())?;
            let question_id = DecisionId::parse("open-review-question")?;
            attach_pr_decision(
                &mut fixture,
                &question_id,
                "agent_question",
                "Reviewer asked an open question",
                &question,
                &time,
            )?;
            fixture.state.await_decision_human(
                &question_id,
                time,
                NonEmptyText::parse("Waiting for operator response")?,
            )?;
        } else if case == "open_launch_question" {
            let question = NonEmptyText::parse("Should I enqueue or wait for manual sign-off?")?;
            fixture.state.record_agent_question(&launch_id, question)?;
        }

        run_real_git_cleanup(&mut fixture)?;
        assert!(fixture.herdr.closed.borrow().is_empty(), "case={case}");
        assert_eq!(fixture.outcomes()?, [expected_outcome], "case={case}");
        let saved = fixture.store.load_state()?.ok_or("saved state")?;
        assert!(
            !saved
                .planning()
                .direct_reviews
                .get(&launch_event)
                .ok_or("launch review")?
                .verdict_observed,
            "case={case}"
        );
    }
    Ok(())
}
