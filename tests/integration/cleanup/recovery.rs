use std::time::Duration;

use agent_supervisor_domain::{Forge, HerdrId, Timestamp};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::{
    cleanup::CleanupConfig,
    plan::{Plan, PlanPolicy},
    run::{
        BlockedConfig, RunError, RunPassOptions, WakeupBatch, WakeupDispatcher, WakeupOutcome,
        execute_run_pass,
    },
};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup},
    planning::CompletionConfirmation,
    store::{DecisionRecord, MachineState, RunLock, RunMode},
};

use crate::fakes::{StaticHerdr, StubCodexbar};

use super::{
    fixture::Fixture,
    ports::{ACTOR, Bitbucket, NOW, TestResult},
};

#[test]
fn restarted_terminal_keeps_supervisor_workspace_ownership() -> TestResult {
    for same_pane in [true, false] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        let planning = fixture.state.planning_mut();
        let execution = planning
            .executions
            .get_mut(&fixture.work)
            .ok_or("execution")?;
        execution.completion = Some(CompletionConfirmation {
            observed_at: Timestamp::parse(NOW)?,
            completion_seq: 1,
            confirmed: true,
        });
        let mut prior = planning
            .session_cleanups
            .remove("terminal-1")
            .ok_or("launch")?;
        if !same_pane {
            prior.launch.as_mut().ok_or("ownership")?.root_pane = HerdrId::parse("w1:p2")?;
        }
        planning
            .session_cleanups
            .insert("previous-terminal".to_owned(), prior);
        let mut current = SessionCleanup::new(fixture.work.clone(), None);
        current.legacy_recovery_blocked = true;
        planning
            .session_cleanups
            .insert("terminal-1".to_owned(), current);
        fixture.pass_done()?;
        fixture.state = fixture.store.load_state()?.ok_or("state")?;
        fixture.pass_done()?;
        if same_pane {
            assert_eq!(fixture.outcomes()?, ["closed:session_completed"]);
            assert_eq!(
                fixture.herdr.closed.borrow().as_slice(),
                [HerdrId::parse("w1")?]
            );
            assert!(fixture.git.tree.is_dir());
        } else {
            assert_eq!(
                fixture.outcomes()?,
                ["skipped:workspace_ownership_unverified"]
            );
            assert!(fixture.herdr.closed.borrow().is_empty());
        }
    }
    Ok(())
}

struct FailingDispatcher(bool);

impl WakeupDispatcher for FailingDispatcher {
    fn dispatch(&self, _: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        Ok(WakeupOutcome::Skipped)
    }

    fn recover(&self, _: &RunLock, _: &mut MachineState, _: &Timestamp) -> Result<(), RunError> {
        if self.0 {
            return Err(RunError::WakeupDispatch {
                message: "Recovery failed".to_owned(),
            });
        }
        Ok(())
    }

    fn record_human_steps(
        &self,
        _: &RunLock,
        _: &mut MachineState,
        _: &Plan,
        _: &[DecisionRecord],
        _: &PlanPolicy,
        _: &Timestamp,
    ) -> Result<(), RunError> {
        Err(RunError::WakeupDispatch {
            message: "Dispatch failed".to_owned(),
        })
    }
}

#[test]
fn dispatch_errors_still_run_workspace_cleanup() -> TestResult {
    for (fail_recovery, message) in [(true, "Recovery failed"), (false, "Dispatch failed")] {
        let fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.save_and_release()?;
        let inputs = StaticHerdr::from_snapshot(Fixture::snapshot(AgentStatus::Blocked, false)?);
        let result = execute_run_pass(
            &fixture.store,
            Timestamp::parse(NOW)?,
            &inputs,
            &[&Bitbucket],
            &StubCodexbar::all_unavailable(),
            &FailingDispatcher(fail_recovery),
            RunPassOptions {
                planning: &fixture.policy,
                cleanup: Some(&CleanupConfig {
                    timeout: Duration::from_secs(1),
                }),
                self_update: None,
                policy: &WakeupPolicy::default(),
                blocked_config: BlockedConfig::default(),
                blocked_scope: None,
                budget_policy: None,
            },
        );
        assert!(
            matches!(&result, Err(RunError::WakeupDispatch { message: error }) if error == message),
            "{result:?}"
        );
        assert_eq!(fixture.outcomes()?, ["skipped:agent_blocked"]);
    }
    Ok(())
}

#[test]
fn interrupted_close_recovers_from_persisted_request_without_replaying() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let record = fixture
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?;
    record.request = Some(CloseRequest {
        reason: "pull_request_ready".to_owned(),
        merged_pull_request: None,
        repo_root: None,
        branch: None,
    });
    fixture.save_and_release()?;
    fixture.state = fixture.store.load_state()?.ok_or("lost state")?;
    fixture.state.planning_mut().executions.clear();
    fixture.herdr.workspaces.borrow_mut().clear();
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert!(
        fixture
            .state
            .planning()
            .session_cleanups
            .get("terminal-1")
            .is_some_and(|record| record.closed)
    );
    Ok(())
}
