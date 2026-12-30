use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{
    AdapterId, Forge, HerdrId, NonEmptyText, PullRequestState, Timestamp,
};
use agent_supervisor_process::{
    git::{GitRepositoryPort, GitWorktree},
    herdr::{AgentStatus, HerdrWorkspacePort, WorkspaceWorktree},
};
use agent_supervisor_runtime::cleanup::{CleanupInputs, CleanupPorts, run_with_ports};
use agent_supervisor_store::{
    cleanup::{CloseRequest, RetainedExecution},
    planning::CompletionConfirmation,
    store::{DecisionId, RunMode},
};

use super::{
    fixture::Fixture,
    human_questions::attach_pr_decision,
    ports::{ACTOR, BRANCH, NOW, PrFixtureSpec, REPO, TestResult, adapter, make_pull_request},
};

struct RepoRootGit {
    root: PathBuf,
    origin: String,
    worktrees: Vec<GitWorktree>,
    fail_worktrees: Option<String>,
}

impl GitRepositoryPort for RepoRootGit {
    fn origin_url(&self, _: &Path) -> Result<String, String> {
        Ok(self.origin.clone())
    }

    fn worktrees(&self, _: &Path) -> Result<Vec<GitWorktree>, String> {
        if let Some(error) = &self.fail_worktrees {
            return Err(error.clone());
        }
        Ok(self.worktrees.clone())
    }

    fn head(&self, _: &Path) -> Result<agent_supervisor_domain::CommitSha, String> {
        Err("unexpected_head_read".to_owned())
    }

    fn remote_contains(
        &self,
        _: &Path,
        _: &agent_supervisor_domain::CommitSha,
    ) -> Result<bool, String> {
        Err("unexpected_remote_check".to_owned())
    }

    fn is_worktree_clean(&self, _: &Path) -> Result<bool, String> {
        Err("unexpected_clean_check".to_owned())
    }
}

struct ModeGuard {
    path: PathBuf,
    mode: u32,
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

fn prepare_missing_worktree_fixture(
    forge: Forge,
    work: &str,
) -> TestResult<(Fixture, RepoRootGit)> {
    let mut fixture = Fixture::new(RunMode::Live, forge, work)?;
    let root = fixture.git.root.clone();
    let tree = fixture.git.tree.clone();
    fs::remove_dir_all(&tree)?;
    fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .worktree = Some(WorkspaceWorktree {
        checkout_path: tree,
        repo_root: Some(root.clone()),
        is_linked_worktree: true,
    });
    let host = if forge == Forge::Github {
        "github.com"
    } else {
        "bitbucket.org"
    };
    let git = RepoRootGit {
        root: root.clone(),
        origin: format!("https://{host}/{REPO}.git"),
        worktrees: vec![GitWorktree {
            path: root,
            branch: Some("main".to_owned()),
            locked: false,
        }],
        fail_worktrees: None,
    };
    Ok((fixture, git))
}

fn run_missing_pass(
    fixture: &mut Fixture,
    git: &dyn GitRepositoryPort,
    status: AgentStatus,
    completion_seq: Option<u64>,
) -> TestResult {
    let lock = fixture.lock()?;
    let snapshot = Fixture::snapshot_with_seq(status, false, completion_seq)?;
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
            git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    Ok(())
}

#[test]
fn missing_worktree_with_merged_pr_closes_once_and_second_pass_is_noop() -> TestResult {
    let (mut fixture, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("MERGED", false, ACTOR)?;
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert!(
        fixture
            .state
            .planning()
            .session_cleanups
            .get("terminal-1")
            .is_some_and(|record| record.closed)
    );
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    assert!(git.root.is_dir());

    fixture.state = fixture.store.load_state()?.ok_or("lost state")?;
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(fixture.herdr.closed.borrow().len(), 1);
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    Ok(())
}

#[test]
fn persisted_checkout_unavailable_and_retained_records_close_when_worktree_is_gone() -> TestResult {
    for retained in [false, true] {
        let (mut fixture, git) =
            prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("MERGED", false, ACTOR)?;
        let time = Timestamp::parse(NOW)?;
        let record = fixture
            .state
            .planning_mut()
            .session_cleanups
            .get_mut("terminal-1")
            .ok_or("session")?;
        record.event(&time, "skipped:checkout_unavailable".to_owned());
        if retained {
            record.retained = Some(RetainedExecution {
                decision_id: "agent-launch".to_owned(),
                before_completion: None,
                completion: Some(CompletionConfirmation {
                    observed_at: time,
                    completion_seq: 1,
                    confirmed: true,
                }),
            });
            fixture.state.planning_mut().executions.clear();
        }
        fixture.save_and_release()?;
        fixture.state = fixture.store.load_state()?.ok_or("lost state")?;

        run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
        assert_eq!(
            fixture.herdr.closed.borrow().as_slice(),
            [HerdrId::parse("w1")?]
        );
        assert!(
            fixture
                .state
                .planning()
                .session_cleanups
                .get("terminal-1")
                .is_some_and(|record| record.closed)
        );
        assert!(
            fixture
                .outcomes()?
                .contains(&"closed:pull_request_merged".to_owned())
        );
    }
    Ok(())
}

#[test]
fn stale_worktree_entry_allows_matching_unlocked_branch_and_rejects_mismatch_or_lock() -> TestResult
{
    let (mut fixture, mut git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("MERGED", false, ACTOR)?;
    let missing = fixture.git.tree.clone();
    git.worktrees.push(GitWorktree {
        path: missing.clone(),
        branch: Some("other-branch".to_owned()),
        locked: false,
    });
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(fixture.outcomes()?, ["skipped:locked_or_changed_worktree"]);
    assert!(fixture.herdr.closed.borrow().is_empty());

    *git.worktrees.get_mut(1).ok_or("worktree")? = GitWorktree {
        path: missing.clone(),
        branch: Some(BRANCH.to_owned()),
        locked: true,
    };
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(fixture.outcomes()?, ["skipped:locked_or_changed_worktree"]);
    assert!(fixture.herdr.closed.borrow().is_empty());

    *git.worktrees.get_mut(1).ok_or("worktree")? = GitWorktree {
        path: missing,
        branch: Some(BRANCH.to_owned()),
        locked: false,
    };
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        fixture.outcomes()?,
        [
            "skipped:locked_or_changed_worktree",
            "closed:pull_request_merged"
        ]
    );
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    Ok(())
}

#[test]
fn missing_worktree_keeps_workspace_open_for_safety_conditions() -> TestResult {
    let (mut working, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    working.github_pr("MERGED", false, ACTOR)?;
    run_missing_pass(&mut working, &git, AgentStatus::Working, Some(1))?;
    assert_eq!(working.outcomes()?, ["skipped:agent_working"]);
    assert!(working.herdr.closed.borrow().is_empty());

    let (mut unconfirmed, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    unconfirmed.github_pr("MERGED", false, ACTOR)?;
    unconfirmed
        .state
        .planning_mut()
        .executions
        .get_mut(&unconfirmed.work)
        .ok_or("execution")?
        .completion = None;
    run_missing_pass(&mut unconfirmed, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(unconfirmed.outcomes()?, ["skipped:completion_unconfirmed"]);
    assert!(unconfirmed.herdr.closed.borrow().is_empty());

    let (mut extra_pane, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    extra_pane.github_pr("MERGED", false, ACTOR)?;
    extra_pane
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .pane_count = 2;
    run_missing_pass(&mut extra_pane, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        extra_pane.outcomes()?,
        ["skipped:workspace_contains_other_panes"]
    );
    assert!(extra_pane.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn missing_worktree_keeps_workspace_open_for_identity_and_ownership_mismatches() -> TestResult {
    let (mut wrong_identity, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    wrong_identity.github_pr("MERGED", false, ACTOR)?;
    wrong_identity
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?
        .launch
        .as_mut()
        .ok_or("launch")?
        .root_pane = HerdrId::parse("w1:p2")?;
    run_missing_pass(&mut wrong_identity, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(wrong_identity.outcomes()?, ["skipped:workspace_unknown"]);
    assert!(wrong_identity.herdr.closed.borrow().is_empty());

    let (mut wrong_workspace, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    wrong_workspace.github_pr("MERGED", false, ACTOR)?;
    wrong_workspace
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?
        .launch
        .as_mut()
        .ok_or("launch")?
        .workspace = HerdrId::parse("w2")?;
    run_missing_pass(&mut wrong_workspace, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(wrong_workspace.outcomes()?, ["skipped:workspace_unknown"]);
    assert!(wrong_workspace.herdr.closed.borrow().is_empty());

    let (mut wrong_terminal, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    wrong_terminal.github_pr("MERGED", false, ACTOR)?;
    wrong_terminal
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .terminal_id = Some(HerdrId::parse("terminal-2")?);
    run_missing_pass(&mut wrong_terminal, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        wrong_terminal.outcomes()?,
        ["skipped:workspace_terminal_changed"]
    );
    assert!(wrong_terminal.herdr.closed.borrow().is_empty());

    let (mut wrong_checkout, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    wrong_checkout.github_pr("MERGED", false, ACTOR)?;
    wrong_checkout
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?
        .launch
        .as_mut()
        .ok_or("launch")?
        .checkout = wrong_checkout.dir.join("other-checkout");
    run_missing_pass(&mut wrong_checkout, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(wrong_checkout.outcomes()?, ["skipped:checkout_changed"]);
    assert!(wrong_checkout.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn missing_worktree_keeps_manual_and_unverified_sessions_open() -> TestResult {
    let (mut no_launch, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    no_launch.github_pr("MERGED", false, ACTOR)?;
    no_launch
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?
        .launch = None;
    let ws = no_launch
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?;
    ws.agent_name = Some("work-bot-agent-launch".to_owned());
    ws.label = Some("service#1".to_owned());
    no_launch
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?
        .legacy_recovery_blocked = true;
    run_missing_pass(&mut no_launch, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        no_launch.outcomes()?,
        ["skipped:workspace_ownership_unverified"]
    );
    assert!(no_launch.herdr.closed.borrow().is_empty());

    let (mut manual, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    manual.github_pr("MERGED", false, ACTOR)?;
    manual.state.planning_mut().executions.clear();
    manual.state.planning_mut().session_cleanups.clear();
    run_missing_pass(&mut manual, &git, AgentStatus::Done, Some(1))?;
    assert!(manual.outcomes()?.is_empty());
    assert!(manual.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn missing_worktree_keeps_workspace_open_for_questions_publication_and_repo_checks() -> TestResult {
    let (mut questioned, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    questioned.github_pr("MERGED", false, ACTOR)?;
    let id = DecisionId::parse("missing-wt-question")?;
    let time = Timestamp::parse(NOW)?;
    let question = NonEmptyText::parse("Should we keep this branch?")?;
    attach_pr_decision(
        &mut questioned,
        &id,
        "agent_question",
        "Unanswered question",
        &question,
        &time,
    )?;
    questioned
        .state
        .await_decision_human(&id, time, NonEmptyText::parse("Waiting")?)?;
    run_missing_pass(&mut questioned, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(questioned.outcomes()?, ["skipped:pending_human_decision"]);
    assert!(questioned.herdr.closed.borrow().is_empty());

    let (mut draft, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    draft.github_pr("OPEN", true, ACTOR)?;
    run_missing_pass(&mut draft, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        draft.outcomes()?,
        ["skipped:work_not_published_or_completed"]
    );
    assert!(draft.herdr.closed.borrow().is_empty());

    let (mut foreign, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    foreign.github_pr("MERGED", false, "someone-else")?;
    run_missing_pass(&mut foreign, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        foreign.outcomes()?,
        ["skipped:pull_request_owned_by_someone_else"]
    );
    assert!(foreign.herdr.closed.borrow().is_empty());

    let (mut wrong_origin, mut git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    wrong_origin.github_pr("MERGED", false, ACTOR)?;
    git.origin = "https://github.com/other/repo.git".to_owned();
    run_missing_pass(&mut wrong_origin, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(wrong_origin.outcomes()?, ["skipped:repository_changed"]);
    assert!(wrong_origin.herdr.closed.borrow().is_empty());

    let (mut missing_root, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    missing_root.github_pr("MERGED", false, ACTOR)?;
    missing_root
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .worktree = Some(WorkspaceWorktree {
        checkout_path: missing_root.git.tree.clone(),
        repo_root: None,
        is_linked_worktree: true,
    });
    run_missing_pass(&mut missing_root, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        missing_root.outcomes()?,
        ["skipped:repository_root_unavailable"]
    );
    assert!(missing_root.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn missing_worktree_uses_recorded_bitbucket_merged_memory() -> TestResult {
    let (mut fixture, git) =
        prepare_missing_worktree_fixture(Forge::Bitbucket, "pr:bitbucket:example/service#2")?;
    let time = Timestamp::parse(NOW)?;
    let pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Merged PR",
        destination_branch: Some("main"),
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha: fixture.git.head.clone(),
        author: "forge-bot",
        updated_at: time.clone(),
        requested_reviewers: None,
        review_viewer: None,
    })?;
    let initial = adapter(AdapterId::Bitbucket, time.clone(), vec![pr], Vec::new())?;
    fixture.state.collect_events(&initial);
    fixture.adapters = vec![adapter(AdapterId::Bitbucket, time, Vec::new(), Vec::new())?];
    let source = super::ports::Bitbucket;
    let lock = fixture.lock()?;
    let snapshot = Fixture::snapshot_with_seq(AgentStatus::Done, false, Some(1))?;
    run_with_ports(
        &lock,
        &mut fixture.state,
        &CleanupInputs {
            policy: &fixture.policy,
            snapshot: &snapshot,
            adapters: &fixture.adapters,
            sources: &[&source],
        },
        &CleanupPorts {
            github: &fixture.github,
            git: &git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    Ok(())
}

#[test]
fn missing_worktree_failed_close_recovers_on_next_pass() -> TestResult {
    let (mut fixture, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("MERGED", false, ACTOR)?;
    fixture.herdr.fail.set(true);
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(fixture.outcomes()?, ["skipped:workspace_close_failed"]);
    assert!(fixture.herdr.closed.borrow().is_empty());

    fixture.herdr.fail.set(false);
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(
        fixture.outcomes()?,
        [
            "skipped:workspace_close_failed",
            "closed:pull_request_merged"
        ]
    );
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );

    let (mut interrupted, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    interrupted
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?
        .request = Some(CloseRequest {
        reason: "pull_request_merged".to_owned(),
        merged_pull_request: None,
    });
    let id = HerdrId::parse("w1")?;
    interrupted.herdr.close_workspace(&id)?;
    interrupted.herdr.closed.borrow_mut().clear();
    run_missing_pass(&mut interrupted, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(interrupted.outcomes()?, ["closed:pull_request_merged"]);
    assert!(interrupted.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn permission_denied_on_checkout_parent_does_not_trigger_missing_fallback() -> TestResult {
    let (mut fixture, git) =
        prepare_missing_worktree_fixture(Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("MERGED", false, ACTOR)?;
    let parent = fixture.dir.join("restricted");
    let checkout = parent.join("checkout");
    fs::create_dir_all(&checkout)?;
    fixture
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?
        .launch
        .as_mut()
        .ok_or("launch")?
        .checkout = checkout.clone();
    fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .worktree = Some(WorkspaceWorktree {
        checkout_path: checkout.clone(),
        repo_root: Some(git.root.clone()),
        is_linked_worktree: true,
    });
    let original_mode = fs::metadata(&parent)?.permissions().mode();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o000))?;
    let _guard = ModeGuard {
        path: parent,
        mode: original_mode,
    };
    if fs::metadata(&checkout).is_ok() {
        return Ok(());
    }
    run_missing_pass(&mut fixture, &git, AgentStatus::Done, Some(1))?;
    assert_eq!(fixture.outcomes()?, ["skipped:checkout_permission_denied"]);
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}
