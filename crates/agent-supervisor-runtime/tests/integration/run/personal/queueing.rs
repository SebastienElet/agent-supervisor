use std::error::Error;

use agent_supervisor_runtime::run::HerdrSource;
use agent_supervisor_store::store::RunMode;

use crate::{
    runtime_support::{
        adapter::{RecordingDispatcher, StaticAdapter, record_handled_decisions},
        codexbar::StubCodexbar,
        herdr::StaticHerdr,
        temp_root::TempRoot,
        ts,
    },
    scheduling::run_pass,
};

use super::super::{adapter_result, github_ticket, run_with_result};

fn two_issue_snapshot(
    collected_at: &str,
    issue_11_updated: &str,
    issue_12_updated: &str,
) -> Result<agent_supervisor_domain::AdapterResult, Box<dyn Error>> {
    adapter_result(
        collected_at,
        Vec::new(),
        vec![
            github_ticket(
                "acme-corp/service",
                "11",
                "Unlabelled open issue",
                "open",
                issue_11_updated,
                false,
            )?,
            github_ticket(
                "acme-corp/service",
                "12",
                "Unlabelled open issue",
                "open",
                issue_12_updated,
                true,
            )?,
        ],
        Vec::new(),
    )
}

#[test]
fn all_open_personal_issues_are_queued_and_in_progress_work_is_not_launched_twice()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "all-personal-issues")?;
    let store = tmp.store(RunMode::Live);
    let at = "2026-12-15T14:00:00Z";
    let snapshot = two_issue_snapshot(at, at, at)?;
    let dispatcher = RecordingDispatcher::accepting();
    let baseline = run_with_result(
        &store,
        at,
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let state = store.load_state()?.ok_or("state")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.summary().as_str().contains("acme-corp/service#11"))
    );
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(sent.sent_decisions.len(), 1);
    let repeated = run_with_result(
        &store,
        "2026-12-15T14:14:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(repeated.counters.wakeups, 0);
    assert_eq!(dispatcher.batches().len(), 1);
    let id = sent.sent_decisions.first().ok_or("sent issue")?;
    record_handled_decisions(
        &store,
        std::slice::from_ref(id),
        &ts("2026-12-15T14:15:00Z")?,
    )?;
    let same_revision = run_with_result(
        &store,
        "2026-12-15T14:16:00Z",
        snapshot,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert!(same_revision.created_decisions.is_empty());

    let updated_snapshot = two_issue_snapshot("2026-12-15T14:17:00Z", "2026-12-15T14:17:00Z", at)?;
    let next = run_with_result(
        &store,
        "2026-12-15T14:18:00Z",
        updated_snapshot,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(next.created_decisions.len(), 1);
    assert_ne!(next.created_decisions.first(), Some(id));
    let observations: serde_json::Value =
        store.load_observations()?.ok_or("expected observations")?;
    assert!(
        observations
            .get("queue")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|queue| queue.len() == 2)
    );
    Ok(())
}

#[test]
fn an_existing_personal_issue_session_defers_launch_until_the_session_ends()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "existing-session")?;
    let store = tmp.store(RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let mut raw = serde_json::to_value(StaticHerdr::ok()?.read_snapshot()?)?;
    raw.as_object_mut().ok_or("snapshot")?.insert(
        "active_issue_sessions".into(),
        serde_json::json!(["acme-corp/service#11"]),
    );
    let herdr = StaticHerdr::from_snapshot(serde_json::from_value(raw)?);
    let snapshot = adapter_result(
        "2026-12-15T14:00:00Z",
        Vec::new(),
        vec![github_ticket(
            "acme-corp/service",
            "11",
            "Open issue",
            "open",
            "2026-12-15T14:00:00Z",
            false,
        )?],
        Vec::new(),
    )?;
    for minute in [0, 2] {
        let report = run_pass(
            &store,
            ts(&format!("2026-12-15T14:{minute:02}:00Z"))?,
            &herdr,
            &StaticAdapter::ok(snapshot.clone()),
            &StubCodexbar::codex_eligible(),
            &dispatcher,
        )?;
        assert!(report.created_decisions.is_empty());
        assert_eq!(report.counters.wakeups, 0);
    }
    assert!(dispatcher.batches().is_empty());
    let ended = run_pass(
        &store,
        ts("2026-12-15T14:04:00Z")?,
        &StaticHerdr::ok()?,
        &StaticAdapter::ok(snapshot),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ended.created_decisions.len(), 1);
    assert_eq!(ended.counters.wakeups, 1);
    Ok(())
}
