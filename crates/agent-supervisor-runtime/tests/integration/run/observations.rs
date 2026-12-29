use std::error::Error;

use agent_supervisor_domain::CiConclusion;
use agent_supervisor_store::store::RunMode;

use crate::runtime_support::{
    adapter::RecordingDispatcher, codexbar::StubCodexbar, temp_root::TempRoot,
};

use super::{adapter_result, ci_done, ci_running, pr_open, run_with_result};

#[test]
fn cancelled_ci_observation_records_why_no_decision_was_created() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "cancelled-ci-observation")?;
    let store = tmp.store(RunMode::Live);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let before = "2026-12-15T14:00:00Z";
    let after = "2026-12-15T14:02:00Z";
    let running = pr_open(42, 'a', before)?
        .ci(ci_running("check", "CI", 1, before)?)
        .build()?;
    let cancelled = pr_open(42, 'a', after)?
        .ci(ci_done("check", "CI", 1, CiConclusion::Cancelled, after)?)
        .build()?;
    run_with_result(
        &store,
        before,
        adapter_result(before, vec![running], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    let report = run_with_result(
        &store,
        after,
        adapter_result(after, vec![cancelled], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(report.counters.events_detected, 1);
    assert!(report.created_decisions.is_empty());
    assert_eq!(report.counters.wakeups, 0);
    let event = report
        .new_events
        .first()
        .ok_or("cancelled event")?
        .to_string();
    let observations: serde_json::Value =
        store.load_observations()?.ok_or("expected observations")?;
    let reasons = observations
        .pointer("/passes/1/event_reasons")
        .ok_or("evaluation reasons")?;
    assert_eq!(
        reasons.get(event).and_then(serde_json::Value::as_str),
        Some("CI conclusion does not require a decision")
    );
    Ok(())
}
