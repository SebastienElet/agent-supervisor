use super::*;

#[test]
fn cancelled_ci_observation_records_why_no_decision_was_created() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cancelled-ci-observation")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let before = "2026-12-15T14:00:00Z";
    let after = "2026-12-15T14:02:00Z";
    let running = PrBuilder::open(42, 'a', before)
        .ci(ci_running("check", "CI", 1, before)?)
        .build()?;
    let cancelled = PrBuilder::open(42, 'a', after)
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
    let observations: serde_json::Value = serde_json::from_slice(&fs::read(
        store.paths().state_dir().join("observations.json"),
    )?)?;
    let reasons = observations
        .pointer("/passes/1/event_reasons")
        .ok_or("evaluation reasons")?;
    assert_eq!(
        reasons.get(event).and_then(serde_json::Value::as_str),
        Some("CI conclusion does not require a decision")
    );
    Ok(())
}
