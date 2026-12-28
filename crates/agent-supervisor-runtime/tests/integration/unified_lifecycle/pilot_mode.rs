use std::time::Duration;

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    NonEmptyText,
    lifecycle::{NoOpReason, ObservedCheckout, WorkItemCommand},
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::command::CommandOutput;
use agent_supervisor_runtime::{
    lifecycle::{CheckoutInspection, GithubLifecycleRuntime},
    observations::Observations,
    run::execute_run_pass_with_lifecycle,
    self_update::{SelfUpdateRunConfig, SelfUpdateRunner, SelfUpdateStatus},
};
use agent_supervisor_store::store::{RunMode, StateStore};

use super::{
    pilot_fixtures::{
        OkCodexbar, RecordingLegacyDispatcher, default_options, degraded_github_adapter,
        github_issues_with_open_pr_adapter, herdr_with_agents, herdr_with_single_agent,
        herdr_with_unresolved_workspace, policy_with_mode,
    },
    *,
};

struct NoOpSelfUpdater {
    root: PathBuf,
}

impl SelfUpdateRunner for NoOpSelfUpdater {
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
    reason = "exercises full reference GitHub ticket pilot path across restarts, PR publication, dirty protection, cleanup, and self_update"
)]
fn pilot_runs_one_agent_at_a_time_across_restart_pr_publication_cleanup_and_self_update()
-> TestResult {
    let dir = TempDir::new("pilot-reference-path")?;
    let state_root = dir.0.join("state");
    let store = StateStore::new(&state_root, RunMode::Live);
    let policy = policy_with_mode(REPO, GithubLifecycleMode::Pilot)?;
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let port = RecordingPort::default();
    let id42 = work_item(REPO, "42", 1)?;
    let id43 = work_item(REPO, "43", 1)?;

    let mut inspector = MapCheckoutInspector::absent();
    let run_pass =
        |store: &StateStore,
         at: Timestamp,
         herdr: &StaticHerdr,
         gh: &StaticGithub,
         inspector: &MapCheckoutInspector,
         self_update: Option<(&SelfUpdateRunConfig, &dyn SelfUpdateRunner)>| {
            let runtime = GithubLifecycleRuntime {
                checkout_inspector: Some(inspector),
                execution_port: Some(&port),
                completion_confirm_secs: 300,
                allow_external_effects: true,
                ..GithubLifecycleRuntime::default()
            };
            let mut opts = default_options(&policy, &wakeup);
            opts.self_update = self_update.map(|(cfg, _)| cfg);
            execute_run_pass_with_lifecycle(
                store,
                at,
                herdr,
                &[gh],
                &OkCodexbar,
                &legacy_dispatcher,
                self_update.map(|(_, runner)| runner),
                Some(&runtime),
                opts,
            )
        };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh0 = StaticGithub {
        result: github_issues_adapter(REPO, &[42, 43], t0.clone())?,
    };
    let herdr_empty = StaticHerdr::empty()?;
    let pass1 = run_pass(&store, t0, &herdr_empty, &gh0, &inspector, None).result?;
    let pilot1 = pass1.github_lifecycle_pilot.as_ref().ok_or("pilot1")?;
    assert_eq!(pilot1.external_effects_attempted, 1);
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert_eq!(
        port.launch_calls.borrow().first().map(|c| &c.work_item_id),
        Some(&id42)
    );
    assert_eq!(
        port.launch_calls
            .borrow()
            .first()
            .map(|c| c.branch.as_str()),
        Some("issue-42-workflow")
    );
    assert!(legacy_dispatcher.batches.borrow().is_empty());
    assert!(pass1.created_decisions.is_empty());

    let restarted_store = StateStore::new(&state_root, RunMode::Live);
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let gh1 = StaticGithub {
        result: github_issues_adapter(REPO, &[42, 43], t1.clone())?,
    };
    let herdr_working = StaticHerdr {
        snapshot: herdr_with_single_agent("term-42", REPO, 42, "working", Some(0))?,
    };
    let head = sha('a')?;
    inspector.inspections.insert(
        id42.clone(),
        CheckoutInspection::Complete(ObservedCheckout::CleanOnExpectedBranch {
            branch: NonEmptyText::parse("issue-42-workflow")?,
            head_sha: head.clone(),
        }),
    );
    let pass2 = run_pass(&restarted_store, t1, &herdr_working, &gh1, &inspector, None).result?;
    let pilot2 = pass2.github_lifecycle_pilot.as_ref().ok_or("pilot2")?;
    assert_eq!(pilot2.external_effects_attempted, 0);
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(pilot2.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#42")
            && o.command
                == Some(WorkItemCommand::NoOp {
                    reason: NoOpReason::SessionActive,
                })
    }));
    assert!(pilot2.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#43")
            && o.command
                == Some(WorkItemCommand::NoOp {
                    reason: NoOpReason::CapacityExhausted,
                })
    }));

    let t2 = ts("2026-12-28T10:02:00Z")?;
    let gh2 = StaticGithub {
        result: github_issues_with_open_pr_adapter(
            REPO,
            &[42, 43],
            42,
            101,
            head.as_str(),
            "OPEN",
            t2.clone(),
        )?,
    };
    let herdr_idle = StaticHerdr {
        snapshot: herdr_with_single_agent("term-42", REPO, 42, "idle", Some(1))?,
    };
    inspector.inspections.insert(
        id42.clone(),
        CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
            branch: NonEmptyText::parse("issue-42-workflow")?,
        }),
    );
    let pass3 = run_pass(&restarted_store, t2, &herdr_idle, &gh2, &inspector, None).result?;
    let pilot3 = pass3.github_lifecycle_pilot.as_ref().ok_or("pilot3")?;
    assert_eq!(pilot3.external_effects_attempted, 0);
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(port.cleanup_calls.borrow().is_empty());

    let t3 = ts("2026-12-28T10:08:00Z")?;
    let gh3 = StaticGithub {
        result: github_issues_with_open_pr_adapter(
            REPO,
            &[42, 43],
            42,
            101,
            head.as_str(),
            "OPEN",
            t3.clone(),
        )?,
    };
    let pass4 = run_pass(&restarted_store, t3, &herdr_idle, &gh3, &inspector, None).result?;
    let pilot4 = pass4.github_lifecycle_pilot.as_ref().ok_or("pilot4")?;
    assert!(pilot4.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#42")
            && matches!(
                o.command,
                Some(WorkItemCommand::ConfirmSessionCompletion {
                    completion_seq: 1,
                    ..
                })
            )
    }));
    assert!(port.cleanup_calls.borrow().is_empty());

    let t4 = ts("2026-12-28T10:09:00Z")?;
    let gh4 = StaticGithub {
        result: github_issues_with_open_pr_adapter(
            REPO,
            &[42, 43],
            42,
            101,
            head.as_str(),
            "OPEN",
            t4.clone(),
        )?,
    };
    let pass5 = run_pass(&restarted_store, t4, &herdr_idle, &gh4, &inspector, None).result?;
    let pilot5 = pass5.github_lifecycle_pilot.as_ref().ok_or("pilot5")?;
    assert!(pilot5.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#42")
            && o.command
                == Some(WorkItemCommand::NoOp {
                    reason: NoOpReason::UnpublishedWorkPresent,
                })
    }));
    assert!(port.cleanup_calls.borrow().is_empty());
    assert_eq!(port.launch_calls.borrow().len(), 2);
    assert_eq!(
        port.launch_calls.borrow().get(1).map(|c| &c.work_item_id),
        Some(&id43)
    );

    inspector.inspections.insert(
        id42,
        CheckoutInspection::Complete(ObservedCheckout::CleanOnExpectedBranch {
            branch: NonEmptyText::parse("issue-42-workflow")?,
            head_sha: head.clone(),
        }),
    );
    let t5 = ts("2026-12-28T10:10:00Z")?;
    let gh5 = StaticGithub {
        result: github_issues_with_open_pr_adapter(
            REPO,
            &[42, 43],
            42,
            101,
            head.as_str(),
            "OPEN",
            t5.clone(),
        )?,
    };
    let herdr_42_idle_43_working = StaticHerdr {
        snapshot: herdr_with_agents(
            REPO,
            &[
                ("term-42", 42, "idle", Some(1)),
                ("term-43", 43, "working", Some(0)),
            ],
        )?,
    };
    let pass6 = run_pass(
        &restarted_store,
        t5,
        &herdr_42_idle_43_working,
        &gh5,
        &inspector,
        None,
    )
    .result?;
    let pilot6 = pass6.github_lifecycle_pilot.as_ref().ok_or("pilot6")?;
    assert!(pilot6.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#42")
            && matches!(o.command, Some(WorkItemCommand::CleanupWorkspace { .. }))
            && o.external_effect_attempted
    }));
    assert_eq!(port.cleanup_calls.borrow().len(), 1);

    let after_cleanup_store = StateStore::new(&state_root, RunMode::Live);
    let t6 = ts("2026-12-28T10:11:00Z")?;
    let gh6 = StaticGithub {
        result: github_issues_with_open_pr_adapter(
            REPO,
            &[42, 43],
            42,
            101,
            head.as_str(),
            "OPEN",
            t6.clone(),
        )?,
    };
    let herdr_43_only = StaticHerdr {
        snapshot: herdr_with_single_agent("term-43", REPO, 43, "working", Some(0))?,
    };
    let update_cfg = SelfUpdateRunConfig {
        checkout: Some(dir.0.clone()),
        current_exe: None,
        git_timeout: Duration::from_secs(5),
        build_timeout: Duration::from_secs(30),
    };
    let updater = NoOpSelfUpdater {
        root: dir.0.clone(),
    };
    let pass7_outcome = run_pass(
        &after_cleanup_store,
        t6,
        &herdr_43_only,
        &gh6,
        &inspector,
        Some((&update_cfg, &updater)),
    );
    assert_eq!(
        pass7_outcome.self_update.as_ref().map(|r| r.status),
        Some(SelfUpdateStatus::UpToDate)
    );
    let pass7 = pass7_outcome.result?;
    let pilot7 = pass7.github_lifecycle_pilot.as_ref().ok_or("pilot7")?;
    assert!(pilot7.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#42")
            && o.command
                == Some(WorkItemCommand::NoOp {
                    reason: NoOpReason::PullRequestAlreadyPublished,
                })
    }));
    assert_eq!(port.launch_calls.borrow().len(), 2);
    assert_eq!(port.cleanup_calls.borrow().len(), 1);
    assert!(legacy_dispatcher.batches.borrow().is_empty());

    let obs = Observations::load(after_cleanup_store.paths())?;
    let history = obs
        .github_lifecycle
        .and_then(|h| h.pilot)
        .ok_or("pilot history")?;
    assert_eq!(history.total_passes, 7);
    assert_eq!(history.total_external_effects, 3);
    Ok(())
}

#[test]
fn pilot_suspends_on_unknown_observations_with_zero_external_effects() -> TestResult {
    let dir = TempDir::new("pilot-unknown")?;
    let store = dir.store();
    let policy = policy_with_mode(REPO, GithubLifecycleMode::Pilot)?;
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector {
        inspections: std::collections::BTreeMap::new(),
        default: CheckoutInspection::Unavailable {
            detail: "git unavailable".to_owned(),
        },
    };
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh = StaticGithub {
        result: degraded_github_adapter(REPO, &[42], t0.clone())?,
    };
    let herdr = StaticHerdr {
        snapshot: herdr_with_unresolved_workspace()?,
    };
    let report = execute_run_pass_with_lifecycle(
        &store,
        t0,
        &herdr,
        &[&gh],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&policy, &wakeup),
    )
    .result?;

    let pilot = report.github_lifecycle_pilot.as_ref().ok_or("pilot")?;
    assert_eq!(pilot.external_effects_attempted, 0);
    assert!(pilot.outcomes.iter().all(|o| {
        matches!(o.command, Some(WorkItemCommand::Suspend { .. })) && !o.external_effect_attempted
    }));
    assert!(port.launch_calls.borrow().is_empty());
    assert!(port.cleanup_calls.borrow().is_empty());
    assert!(legacy_dispatcher.batches.borrow().is_empty());
    Ok(())
}
