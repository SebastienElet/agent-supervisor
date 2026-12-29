use std::error::Error;

use agent_supervisor_domain::AdapterId;
use agent_supervisor_runtime::run::{RunError, RunStatus};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, RunLockAcquisition, RunMode};

use super::super::{
    RecordingDispatcher, StaticAdapter, StaticHerdr, StubCodexbar, TempRoot, adapter_result,
    comment, pr_open, run_pass, run_with_result, ts,
};

#[test]
fn failures_clock_regression_and_busy_lock_fail_closed_without_corrupting_state()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "fail-closed")?;
    let store = tmp.store(RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let pr_t0 = pr_open(5, 'a', "2026-12-15T14:00:00Z")?.build()?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        adapter_result("2026-12-15T14:00:00Z", vec![pr_t0], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    let baseline_state = store.load_state()?.ok_or("baseline state")?;
    let empty_t1 = adapter_result("2026-12-15T14:02:00Z", Vec::new(), Vec::new(), Vec::new())?;

    assert!(matches!(
        run_pass(
            &store,
            ts("2026-12-15T14:02:00Z")?,
            &StaticHerdr::failing("herdr unreachable"),
            &StaticAdapter::ok(empty_t1.clone()),
            &codexbar,
            &dispatcher,
        ),
        Err(RunError::Herdr(_))
    ));
    for step in 0..3_u8 {
        let minute = 2 + step * 2;
        assert!(matches!(
            run_pass(
                &store,
                ts(&format!("2026-12-15T14:{minute:02}:00Z"))?,
                &herdr,
                &StaticAdapter::failing(AdapterId::Github, "network unreachable"),
                &StubCodexbar::all_unavailable(),
                &dispatcher,
            ),
            Err(RunError::Digest(_))
        ));
    }
    assert!(matches!(
        run_pass(
            &store,
            ts("2026-12-15T13:59:00Z")?,
            &herdr,
            &StaticAdapter::ok(empty_t1),
            &codexbar,
            &dispatcher,
        ),
        Err(RunError::ClockRegression { .. })
    ));
    assert_eq!(store.load_state()?.as_ref(), Some(&baseline_state));

    let RunLockAcquisition::Acquired(held_lock) = store.try_acquire_run_lock()? else {
        return Err("expected to hold run lock".into());
    };
    let busy_report = run_pass(
        &store,
        ts("2026-12-15T14:08:00Z")?,
        &StaticHerdr::failing("must not run while locked"),
        &StaticAdapter::failing(AdapterId::Github, "must not run while locked"),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(busy_report.status, RunStatus::LockedBusy);
    held_lock.release()?;

    let pr_t4 = pr_open(5, 'a', "2026-12-15T14:10:00Z")?
        .comment(comment("c-after-outage", "alice", "2026-12-15T14:09:00Z")?)
        .build()?;
    let failing_dispatcher = RecordingDispatcher::failing_dispatch("HTTP 503");
    assert!(matches!(
        run_pass(
            &store,
            ts("2026-12-15T14:10:00Z")?,
            &herdr,
            &StaticAdapter::ok(adapter_result(
                "2026-12-15T14:10:00Z",
                vec![pr_t4],
                Vec::new(),
                Vec::new(),
            )?),
            &codexbar,
            &failing_dispatcher,
        ),
        Err(RunError::WakeupDispatch { .. })
    ));
    let recovered = store.load_state()?.ok_or("expected persisted state")?;
    assert_eq!(
        recovered.decisions().first().map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}
