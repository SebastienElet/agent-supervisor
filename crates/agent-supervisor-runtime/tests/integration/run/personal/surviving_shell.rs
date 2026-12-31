use std::error::Error;

use agent_supervisor_domain::{NonEmptyText, RepositoryId};
use agent_supervisor_process::herdr::{
    ActiveWorktree, AgentStatus, HerdrError, HerdrId, HerdrSnapshot, parse_snapshot_str,
};
use agent_supervisor_runtime::run::{DisabledWakeupDispatcher, HerdrSource};
use agent_supervisor_store::{
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
        RunLockAcquisition, RunMode,
    },
};

use crate::{
    runtime_support::{
        adapter::StaticAdapter, codexbar::StubCodexbar, herdr::HERDR_EMPTY_FIXTURE,
        temp_root::TempRoot, ts,
    },
    scheduling::run_pass,
};

use super::super::{adapter_result, ticket};

struct ShellWorktree {
    worktree: ActiveWorktree,
    has_shell_row: bool,
}

impl HerdrSource for ShellWorktree {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        use serde_json::{Value, json};
        let mut raw: Value =
            serde_json::from_str(HERDR_EMPTY_FIXTURE).map_err(HerdrError::InvalidJson)?;
        if self.has_shell_row {
            let agents = raw.pointer_mut("/result/snapshot/agents").ok_or_else(|| {
                HerdrError::InvalidSnapshot {
                    reason: "Missing fixture agent list".to_owned(),
                }
            })?;
            *agents = json!([{
                "workspace_id": "w1", "tab_id": "w1:t1", "pane_id": "w1:p1",
                "terminal_id": "term_shell_1", "agent": null,
                "agent_status": "unknown", "focused": true, "revision": 1,
            }]);
        }
        parse_snapshot_str(&raw.to_string())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.read_snapshot()?, vec![self.worktree.clone()]))
    }
}

#[test]
fn surviving_shell_releases_verified_ticket_work_but_preserves_operator_waits()
-> Result<(), Box<dyn Error>> {
    for (verified, waiting_human, has_shell_row) in [
        (true, false, false),
        (true, false, true),
        (true, true, false),
        (false, false, true),
    ] {
        let tmp = TempRoot::new("run", "surviving-shell-restart")?;
        let store = tmp.store(RunMode::Live);
        let at = "2026-12-15T14:00:00Z";
        let now = ts(at)?;
        let ticket = ticket("11", "open", at)?;
        let id = DecisionId::parse("prior-issue-start")?;
        let mut machine = MachineState::empty(RunMode::Live, now.clone());
        let adapter = adapter_result(at, Vec::new(), vec![ticket.clone()], Vec::new())?;
        machine.upsert_adapter(adapter.clone());
        machine.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("issue_start")?,
            vec![ticket.event_id()],
            NonEmptyText::parse("Start ticket work")?,
            now.clone(),
        )?)?;
        machine.record_direct_submission(&id)?;
        if waiting_human {
            machine.await_decision_human(&id, now, NonEmptyText::parse("Choose the outcome")?)?;
        } else if verified {
            machine.mark_decision_sent_via(&id, now, DeliveryChannel::Direct)?;
        }
        machine.planning_mut().executions.insert(
            ticket.key().to_string(),
            Execution {
                profile: None,
                decision_id: id.to_string(),
                workflow: "default".to_owned(),
                step: "start".to_owned(),
                terminal_id: "term_shell_1".to_owned(),
                runtime: agent_supervisor_domain::HerdrRuntime::Tui,
                before_seq: 0,
                before_completion: None,
                submitted: true,
                verified,
                expects_pr: true,
                completion: None,
            },
        );
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("lock".into());
        };
        lock.save_state(&machine)?;
        lock.release()?;
        let report = run_pass(
            &store,
            ts("2026-12-15T14:10:00Z")?,
            &ShellWorktree {
                worktree: ActiveWorktree {
                    workspace_id: HerdrId::parse("shell-workspace")?,
                    checkout_path: tmp.join("checkout"),
                    repo_root: None,
                    agent_status: AgentStatus::Unknown,
                    repository: Some(RepositoryId::parse("acme/service")?),
                    issue_key: Some(ticket.key().clone()),
                },
                has_shell_row,
            },
            &StaticAdapter::ok(adapter),
            &StubCodexbar::all_unavailable(),
            &DisabledWakeupDispatcher,
        )?;
        assert!(report.active_issue_sessions.is_empty());
        let state = store.load_state()?.ok_or("state")?;
        assert!(state.planning().executions.is_empty());
        if verified && !waiting_human {
            assert_eq!(report.created_decisions.len(), 1);
            assert_eq!(report.obsoleted_decisions, [id]);
        } else {
            assert!(report.created_decisions.is_empty());
            assert_eq!(
                state.active_decision(&id).ok_or("operator wait")?.status(),
                DecisionStatus::AwaitingHuman
            );
        }
    }
    Ok(())
}
