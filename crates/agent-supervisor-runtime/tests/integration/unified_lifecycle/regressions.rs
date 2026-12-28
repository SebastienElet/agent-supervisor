use std::{fs, time::Duration};

use agent_supervisor_domain::{
    AgentStatus, HerdrId, NonEmptyText, PullRequestNumber,
    lifecycle::{
        EpochPullRequest, EscalationReason, LifecycleError, NoOpReason, Observation,
        ObservedCheckout, ObservedPullRequest, ObservedPullRequestState, ObservedSession,
        PublishedPullRequest, PullRequestLifecycle, Repository, SessionLifecycle, WorkItemCommand,
    },
};
use agent_supervisor_process::{command::CommandOutput, git::SystemGitAdapter};
use agent_supervisor_runtime::{
    lifecycle::{
        BatchItemInput, CheckoutInspection, ExecutedItemOutcome, GitCheckoutInspector,
        LaunchEffectOutcome, execute_github_lifecycle_batch, inspect_git_checkout,
        run_github_lifecycle_pass,
    },
    self_update::{SelfUpdateRunConfig, SelfUpdateRunner, SelfUpdateStatus},
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::*;

struct StaticUpdater {
    root: PathBuf,
}

impl SelfUpdateRunner for StaticUpdater {
    fn git(&self, _cwd: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let stdout = match args {
            ["rev-parse", "--show-toplevel"] => format!("{}\n", self.root.display()),
            ["symbolic-ref", "--quiet", "--short", "HEAD"] => "main\n".to_owned(),
            [
                "rev-parse",
                "--verify",
                "HEAD^{commit}" | "refs/remotes/origin/main^{commit}",
            ] => "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".to_owned(),
            _ => String::new(),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }

    fn build_release(&self, _cwd: &Path) -> Result<CommandOutput, String> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn verify_binary(&self, _binary: &Path) -> Result<(), String> {
        Ok(())
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises real git checkout pre-validation plus two-pass escalation without starvation"
)]
fn issue_321_prevalidates_stale_and_dirty_checkout_before_herdr_and_escalates_without_starvation()
-> TestResult {
    let dir = TempDir::new("issue-321")?;
    let repo_root = dir.0.join("repo");
    let wt_dir = dir.0.join("wt-41");
    let local_head = init_git_repo_with_worktree(&repo_root, "issue-41-workflow", &wt_dir)?;
    let expected_head = sha('b')?;

    let id_stale = work_item(REPO, "41", 1)?;
    let id_ready = work_item(REPO, "42", 1)?;
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };

    let inspected_stale = inspect_git_checkout(
        &git,
        &repo_root,
        &[],
        &id_stale,
        "issue-41-workflow",
        Some(&expected_head),
    );
    assert_eq!(
        inspected_stale,
        CheckoutInspection::Complete(ObservedCheckout::StaleHead {
            branch: NonEmptyText::parse("issue-41-workflow")?,
            expected_head: expected_head.clone(),
            local_head,
        })
    );

    fs::write(wt_dir.join("dirty.txt"), "uncommitted\n")?;
    let inspected_dirty = inspect_git_checkout(
        &git,
        &repo_root,
        &[],
        &id_stale,
        "issue-41-workflow",
        Some(&expected_head),
    );
    assert_eq!(
        inspected_dirty,
        CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
            branch: NonEmptyText::parse("issue-41-workflow")?,
        })
    );

    let store = dir.store();
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T11:00:00Z")?;
    let t1 = ts("2026-12-28T11:05:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let config = pass_config(2, 1)?;
    let port = RecordingPort::default();

    let mut obs_stale = ready_observations(&t0)?;
    obs_stale.checkout = Observation::fresh(
        ObservedCheckout::StaleHead {
            branch: NonEmptyText::parse("issue-41-workflow")?,
            expected_head,
            local_head: sha('a')?,
        },
        t0.clone(),
    );
    let obs_ready = ready_observations(&t0)?;

    let pass1 = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id_stale.clone(), Ok(obs_stale.clone())),
            BatchItemInput::new(id_ready.clone(), Ok(obs_ready)),
        ],
        &port,
        &config,
        &t0,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert_eq!(
        port.launch_calls
            .borrow()
            .first()
            .map(|call| &call.work_item_id),
        Some(&id_ready)
    );
    assert!(matches!(
        pass1.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::EscalateToHuman {
                reason: EscalationReason::StaleWorktreeCheckout { .. },
                ..
            },
            external_effect_attempted: false,
            ..
        }) if work_item_id == &id_stale
    ));
    assert!(matches!(
        pass1.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id_ready
    ));

    let id_third = work_item(REPO, "43", 1)?;
    let pass2 = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id_stale.clone(), Ok(obs_stale)),
            BatchItemInput::new(id_third.clone(), Ok(ready_observations(&t1)?)),
        ],
        &port,
        &config,
        &t1,
    )?;
    lock.release()?;
    assert!(matches!(
        pass2.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::AwaitHuman { .. },
            external_effect_attempted: false,
            ..
        }) if work_item_id == &id_stale
    ));
    assert!(matches!(
        pass2.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id_third
    ));

    let inspector = GitCheckoutInspector {
        git: &git,
        repo_root: &repo_root,
        active_worktrees: &[],
    };
    assert_eq!(
        inspector.inspect(&id_stale, "issue-41-workflow", Some(&sha('b')?)),
        CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
            branch: NonEmptyText::parse("issue-41-workflow")?,
        })
    );
    Ok(())
}

#[test]
fn issue_323_work_item_error_and_conflict_are_isolated_while_sibling_and_self_update_run()
-> TestResult {
    let dir = TempDir::new("issue-323")?;
    let store = dir.store();
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T12:00:00Z")?;
    let t1 = ts("2026-12-28T12:05:00Z")?;
    let id_41 = work_item(REPO, "41", 1)?;
    let id_42 = work_item(REPO, "42", 1)?;
    let id_43 = work_item(REPO, "43", 1)?;
    let config = pass_config(3, 3)?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let port = RecordingPort::default();
    port.launch_results
        .borrow_mut()
        .push_back(LaunchEffectOutcome::FailedBeforeEffect {
            reason: NonEmptyText::parse("branch conflict on item 42")?,
        });

    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(
                id_41.clone(),
                Err(LifecycleError::RepositoryMismatch {
                    expected: Repository::new(Forge::Github, RepositoryId::parse(REPO)?),
                    observed: Repository::new(Forge::Github, RepositoryId::parse("other/repo")?),
                }),
            ),
            BatchItemInput::new(id_42.clone(), Ok(ready_observations(&t0)?)),
            BatchItemInput::new(id_43.clone(), Ok(ready_observations(&t0)?)),
        ],
        &port,
        &config,
        &t0,
    )?;
    lock.release()?;

    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Failed { work_item_id, .. }) if work_item_id == &id_41
    ));
    assert!(matches!(
        report.outcomes.get(1),
        Some(ExecutedItemOutcome::Failed { work_item_id, .. }) if work_item_id == &id_42
    ));
    assert!(matches!(
        report.outcomes.get(2),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id_43
    ));
    assert_eq!(port.launch_calls.borrow().len(), 2);

    let update_cfg = SelfUpdateRunConfig {
        checkout: Some(dir.0.clone()),
        current_exe: None,
        git_timeout: Duration::from_secs(5),
        build_timeout: Duration::from_secs(30),
    };
    let policy = trusted_policy(REPO)?;
    let github = StaticGithub {
        result: github_issues_adapter(REPO, &[44], t1.clone())?,
    };
    let herdr = StaticHerdr::empty()?;
    let inspector = MapCheckoutInspector::absent();
    let updater = StaticUpdater {
        root: dir.0.clone(),
    };
    let pass_outcome = run_github_lifecycle_pass(
        &store,
        &t1,
        &herdr,
        &github,
        &inspector,
        &port,
        &policy,
        &config,
        Some((&update_cfg, Some(&updater))),
    )?;
    assert_eq!(
        pass_outcome.self_update.map(|r| r.status),
        Some(SelfUpdateStatus::UpToDate)
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises pre-confirm hold, confirm release, launch, and newer turn re-hold"
)]
fn issue_327_capacity_slot_is_held_until_completion_confirmed_and_reheld_on_newer_turn()
-> TestResult {
    let dir = TempDir::new("issue-327")?;
    let store = dir.store();
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:02:00Z")?;
    let t2 = ts("2026-12-28T10:05:00Z")?;
    let t3 = ts("2026-12-28T10:06:00Z")?;
    let term1 = HerdrId::parse("term-51")?;

    let id1 = work_item(REPO, "51", 1)?;
    let id2 = work_item(REPO, "52", 1)?;
    let config = pass_config(1, 1)?;
    let port = RecordingPort::default();

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let entry1 = state
        .lifecycles_mut()
        .entry_or_create(id1.clone(), t0.clone());
    let pr1 = PublishedPullRequest::for_work_item(
        &id1,
        PullRequestNumber::new(51)?,
        sha('a')?,
        Some(NonEmptyText::parse("issue-51-workflow")?),
    );
    entry1
        .lifecycle
        .set_pull_request(PullRequestLifecycle::Open {
            pr: pr1.clone(),
            is_draft: false,
        })?;
    entry1
        .lifecycle
        .set_session(SessionLifecycle::CompletionPendingConfirmation {
            terminal_id: term1.clone(),
            completion_seq: 4,
            observed_at: t0,
        });

    let make_obs1 = |at: &Timestamp, seq: u64| -> Result<WorkItemObservations, Box<dyn Error>> {
        Ok(WorkItemObservations {
            ticket: ready_observations(at)?.ticket,
            pull_request: Observation::fresh(
                ObservedPullRequest::Present(EpochPullRequest::new(
                    pr1.key().clone(),
                    id1.epoch(),
                    ObservedPullRequestState::Open {
                        is_draft: false,
                        head_sha: sha('a')?,
                    },
                    Some(NonEmptyText::parse("issue-51-workflow")?),
                )),
                at.clone(),
            ),
            session: Observation::fresh(
                ObservedSession::Live {
                    terminal_id: term1.clone(),
                    session_id: None,
                    status: AgentStatus::Idle,
                    completion_seq: Some(seq),
                },
                at.clone(),
            ),
            checkout: Observation::fresh(
                ObservedCheckout::CleanOnExpectedBranch {
                    branch: NonEmptyText::parse("issue-51-workflow")?,
                    head_sha: sha('a')?,
                },
                at.clone(),
            ),
        })
    };

    let before_confirm = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id1.clone(), Ok(make_obs1(&t1, 4)?)),
            BatchItemInput::new(id2.clone(), Ok(ready_observations(&t1)?)),
        ],
        &port,
        &config,
        &t1,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 0);
    assert!(matches!(
        before_confirm.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::NoOp {
                reason: NoOpReason::CapacityExhausted
            },
            ..
        }) if work_item_id == &id2
    ));

    let confirm_pass = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id1.clone(), Ok(make_obs1(&t2, 4)?)),
            BatchItemInput::new(id2.clone(), Ok(ready_observations(&t2)?)),
        ],
        &port,
        &config,
        &t2,
    )?;
    assert!(matches!(
        confirm_pass.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::ConfirmSessionCompletion {
                completion_seq: 4,
                ..
            },
            ..
        }) if work_item_id == &id1
    ));
    assert!(
        !state
            .lifecycles()
            .get(&id1)
            .ok_or("entry1")?
            .lifecycle
            .consumes_capacity()
    );

    let after_confirm = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id1.clone(), Ok(make_obs1(&t3, 4)?)),
            BatchItemInput::new(id2.clone(), Ok(ready_observations(&t3)?)),
        ],
        &port,
        &config,
        &t3,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(matches!(
        after_confirm.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id2
    ));

    let newer_turn = state
        .lifecycles()
        .get(&id1)
        .ok_or("entry1")?
        .lifecycle
        .session()
        .observe_live_turn(term1, None, AgentStatus::Idle, Some(5), t3);
    assert!(newer_turn.consumes_capacity());
    lock.release()?;
    Ok(())
}
