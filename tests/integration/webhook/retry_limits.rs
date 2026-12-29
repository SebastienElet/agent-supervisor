use std::{error::Error, time::Duration};

use agent_supervisor_domain::{CiConclusion, CiStatus, Timestamp};
use agent_supervisor_runtime::run::{
    BlockedConfig, RunPolicies, RunReport, run_pass_with_planning,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, RunLockAcquisition, RunMode, StateStore,
};

use crate::{
    cli_support::bin_command,
    fakes::{StaticHerdr, StubAdapter, StubCodexbar, ephemeral_test_key, ts},
    scheduling,
    temp::TempDir,
    webhook_server::{LocalWebhookServer, PlannedHttpResponse},
};

use super::{ci_run, dispatcher_for_server, pr_snapshot};

#[test]
fn configured_retry_deadline_and_limit_survive_passes_and_are_visible() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("configured-retries")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(200, "OK", "{}"),
        PlannedHttpResponse::status(200, "OK", "{}"),
    ])?;
    let dispatcher = dispatcher_for_server(
        &server.url("/hook"),
        &ephemeral_test_key("limits"),
        Duration::from_secs(5),
    )?;
    let mut planning = scheduling::policy();
    planning.webhook_retry =
        serde_json::from_value(serde_json::json!({"ack_timeout_secs":720,"max_attempts":2}))?;
    let policies = RunPolicies {
        planning,
        blocked: BlockedConfig::from_secs(7 * 86400)?,
        ..RunPolicies::default()
    };
    let pass = |time: &str, failed: bool| -> Result<RunReport, Box<dyn Error>> {
        let at = ts(time)?;
        let ci = ci_run(
            "ci-retry",
            1,
            if failed {
                CiStatus::Completed
            } else {
                CiStatus::InProgress
            },
            failed.then_some(CiConclusion::Failure),
            &at,
        )?;
        Ok(run_pass_with_planning(
            &store,
            at.clone(),
            &StaticHerdr::ok()?,
            &[&StubAdapter::ok(pr_snapshot(
                &at,
                vec![ci],
                Vec::new(),
                Vec::new(),
            )?)],
            &StubCodexbar::codex_eligible(),
            &dispatcher,
            &policies,
        )?)
    };
    pass("2026-12-15T14:00:00Z", false)?;
    let sent = pass("2026-12-15T14:02:00Z", true)?;
    let id = sent.sent_decisions.first().ok_or("sent")?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(pass("2026-12-15T14:13:59Z", true)?.counters.wakeups, 0);
    let inspection = bin_command()
        .args([
            "status",
            "--json",
            "--at",
            "2026-12-15T14:13:59Z",
            "--state-dir",
        ])
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(inspection.status.success());
    let inspection = String::from_utf8(inspection.stdout)?;
    assert!(inspection.contains("2026-12-15T14:14:00Z"));
    assert_eq!(pass("2026-12-15T14:14:00Z", true)?.counters.wakeups, 1);
    assert_eq!(pass("2026-12-15T14:15:00Z", true)?.counters.wakeups, 0);
    assert_eq!(pass("2026-12-16T14:15:00Z", true)?.counters.wakeups, 0);
    assert_eq!(server.requests().len(), 2);
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.active_decision(id).map(DecisionRecord::status),
        Some(DecisionStatus::AwaitingHuman)
    );
    for (view, flag, expected) in [
        ("status", "--json", "awaiting_human"),
        ("top", "--snapshot", "AWAITING_HUMAN"),
    ] {
        let output = bin_command()
            .args([view, flag, "--state-dir"])
            .arg(tmp.path())
            .env_clear()
            .output()?;
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout)?.contains(expected));
    }
    mark_handled(&store, id, ts("2026-12-16T14:16:00Z")?)?;
    assert_eq!(pass("2026-12-16T14:16:00Z", true)?.counters.wakeups, 0);
    assert!(
        store
            .load_state()?
            .ok_or("state")?
            .historical_decision(id)
            .is_some_and(|decision| decision.status() == DecisionStatus::Handled)
    );
    Ok(())
}

fn mark_handled(store: &StateStore, id: &DecisionId, at: Timestamp) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.mark_decision_handled(id, at, None, None)?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}
