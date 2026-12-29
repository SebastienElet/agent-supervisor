use std::{error::Error, num::NonZeroU32};

use agent_supervisor_domain::{EventId, NonEmptyText, RepositoryId, SCHEMA_VERSION, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrId, HerdrSnapshot, HerdrSnapshotInput,
    SnapshotCounters,
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{DisabledWakeupDispatcher, KIND_DECLARED_BLOCKED, RunPolicies, run_pass_with_planning},
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLockAcquisition, RunMode, StateStore,
};
use serde_json::{Value, json};

use crate::{
    cli_support::{assert_success_json, assert_success_utf8, bin_command},
    fakes::{StaticHerdr, StubAdapter, StubCodexbar, empty_github_adapter},
    temp::TempDir,
};

#[test]
fn cli_exposes_and_validates_blocked_after_secs() -> Result<(), Box<dyn Error>> {
    let help = bin_command().args(["run", "--help"]).output()?;
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout)?;
    assert!(help_text.contains("--blocked-after-secs"));

    let zero = bin_command()
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--blocked-after-secs",
            "0",
        ])
        .output()?;
    assert_eq!(zero.status.code(), Some(1));
    assert!(zero.stdout.is_empty());
    assert!(!zero.stderr.is_empty());
    Ok(())
}

fn agent(
    terminal_id: &str,
    workspace_id: &str,
    status: AgentStatus,
    state_change_seq: u64,
    repository: &str,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(format!("{workspace_id}:p1"))?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq,
        completion_seq: None,
        issue_key: None,
        repository: Some(RepositoryId::parse(repository)?),
    }))
}

fn seed_stale_and_active_herdr_state(
    store: &StateStore,
    t0: &Timestamp,
) -> Result<(), Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    for (id_raw, terminal, status, seq) in [
        (
            "declared_blocked-vanished",
            "term_vanished",
            AgentStatus::Blocked,
            3,
        ),
        (
            "declared_blocked-outside-1",
            "term_outside_1",
            AgentStatus::Idle,
            11,
        ),
        (
            "declared_blocked-outside-2",
            "term_outside_2",
            AgentStatus::Idle,
            12,
        ),
        (
            "declared_blocked-in-scope",
            "term_in_scope",
            AgentStatus::Blocked,
            20,
        ),
    ] {
        let id = DecisionId::parse(id_raw)?;
        let record = DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse(KIND_DECLARED_BLOCKED)?,
            vec![EventId::Herdr {
                terminal_id: HerdrId::parse(terminal)?,
                status,
                state_change_seq: seq,
            }],
            NonEmptyText::parse(format!("Herdr reports `{terminal}` blocked"))?,
            t0.clone(),
        )?;
        state.insert_pending_decision(record)?;
        state.mark_decision_sent(&id, t0.clone())?;
        state.await_decision_human(
            &id,
            t0.clone(),
            NonEmptyText::parse("Webhook delivery limit reached; awaiting human input")?,
        )?;
    }
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn run_retirement_pass(store: &StateStore, t1: &Timestamp) -> Result<(), Box<dyn Error>> {
    let snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters: SnapshotCounters {
            workspaces: 3,
            tabs: 3,
            panes: 3,
            agents: 3,
            idle: 2,
            working: 0,
            blocked: 1,
            done: 0,
            unknown: 0,
        },
        agents: vec![
            agent(
                "term_outside_1",
                "w2",
                AgentStatus::Idle,
                11,
                "outside/repo",
            )?,
            agent(
                "term_outside_2",
                "w3",
                AgentStatus::Idle,
                12,
                "outside/repo",
            )?,
            agent(
                "term_in_scope",
                "w4",
                AgentStatus::Blocked,
                20,
                "acme/service",
            )?,
        ],
    })?;
    let adapter = StubAdapter::ok(empty_github_adapter(t1.clone())?);
    let mut planning = PlanPolicy::default();
    planning.repositories.insert(
        RepositoryId::parse("acme/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Observe,
            user: None,
            active_cap: None,
        },
    );
    let policies = RunPolicies {
        planning,
        ..RunPolicies::default()
    };
    let _ = run_pass_with_planning(
        store,
        t1.clone(),
        &StaticHerdr::from_snapshot(snapshot),
        &[&adapter],
        &StubCodexbar::all_unavailable(),
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    Ok(())
}

#[test]
fn status_json_and_top_exclude_retired_stale_herdr_blocked_decisions() -> Result<(), Box<dyn Error>>
{
    let root = TempDir::new("cli-blocked-retire")?;
    let store = StateStore::new(root.path(), RunMode::Live);
    let t0 = Timestamp::parse("2026-12-23T10:00:00Z")?;
    let t1 = Timestamp::parse("2026-12-24T10:00:00Z")?;
    seed_stale_and_active_herdr_state(&store, &t0)?;
    run_retirement_pass(&store, &t1)?;

    let status_out = bin_command()
        .args(["status", "--json", "--at", t1.as_str(), "--state-dir"])
        .arg(root.path())
        .env_clear()
        .output()?;
    let status_json: Value = assert_success_json(&status_out, "status")?;
    assert_eq!(
        status_json.pointer("/counters/decisions/awaiting_human"),
        Some(&json!(1))
    );
    assert_eq!(
        status_json.pointer("/counters/decisions/obsolete"),
        Some(&json!(3))
    );

    let top_out = bin_command()
        .args(["top", "--snapshot", "--view", "attention", "--state-dir"])
        .arg(root.path())
        .env_clear()
        .output()?;
    let top_text = assert_success_utf8(&top_out, "top")?;
    assert!(
        top_text.contains("term_in_scope"),
        "missing active blocker: {top_text}"
    );
    for stale in ["term_vanished", "term_outside_1", "term_outside_2"] {
        assert!(!top_text.contains(stale), "stale {stale} shown: {top_text}");
    }
    Ok(())
}
