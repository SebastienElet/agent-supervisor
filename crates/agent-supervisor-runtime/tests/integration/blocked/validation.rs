use super::*;

#[test]
fn corrupt_state_and_mode_mismatch_fail_closed_without_mutating_state() -> Result<(), Box<dyn Error>>
{
    let tmp = TempRoot::new("blocked", "fail-closed")?;
    let dry_store = tmp.store(RunMode::DryRun);
    let live_store = tmp.store(RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = open_pr(12, 'a', "2026-12-16T08:00:00Z")?.build()?;

    let _ = run_pr_pass(
        &dry_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        BlockedConfig::default(),
        &DisabledWakeupDispatcher,
    )?;
    let _ = run_pr_pass(
        &live_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        BlockedConfig::default(),
        &DisabledWakeupDispatcher,
    )?;

    let live_state_before = live_store.load_state()?.ok_or("live state")?;
    let dry_db_bytes = fs::read(dry_store.paths().database_file())?;
    let live_db_bytes = fs::read(live_store.paths().database_file())?;
    fs::write(live_store.paths().database_file(), &dry_db_bytes)?;

    let t_next = clock.advance(Duration::from_mins(1))?;
    let attempt_live = || -> Result<RunReport, Box<dyn Error>> {
        let adapter = StaticAdapter::ok(github_adapter(
            &t_next,
            vec![pr.clone()],
            Vec::new(),
            Vec::new(),
        )?);
        Ok(run_pass(
            &live_store,
            t_next.clone(),
            &StaticHerdr::from_snapshot(empty_herdr.clone()),
            &adapter,
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
        )?)
    };
    assert!(matches!(
        attempt_live().err().and_then(|e| e.downcast::<RunError>().ok()),
        Some(err) if matches!(*err, RunError::Store(_))
    ));
    assert_eq!(fs::read(live_store.paths().database_file())?, dry_db_bytes);

    fs::write(live_store.paths().database_file(), b"{corrupt")?;
    assert!(matches!(
        attempt_live().err().and_then(|e| e.downcast::<RunError>().ok()),
        Some(err) if matches!(*err, RunError::Store(_))
    ));
    fs::write(live_store.paths().database_file(), &live_db_bytes)?;
    assert_eq!(live_store.load_state()?, Some(live_state_before));
    Ok(())
}

#[test]
fn clock_regression_duplicate_keys_and_malformed_blocked_schema_fail_closed()
-> Result<(), Box<dyn Error>> {
    let pr = open_pr(12, 'a', "2026-12-16T08:00:00Z")?.build()?;
    let mut tracker = BlockedTracker::new(
        RunMode::Live,
        ts("2026-12-16T10:00:00Z")?,
        BlockedConfig::default(),
    );
    assert!(matches!(
        tracker.evaluate_at(
            ts("2026-12-16T09:59:59Z")?,
            vec![WorkObservation::from_pull_request(&pr)],
            |_| false,
            |_| None,
        ),
        Err(RunError::ClockRegression { .. })
    ));
    assert!(matches!(
        tracker.evaluate_at(
            ts("2026-12-16T10:00:00Z")?,
            vec![
                WorkObservation::from_pull_request(&pr),
                WorkObservation::from_pull_request(&pr),
            ],
            |_| false,
            |_| None,
        ),
        Err(RunError::InvalidConfig { .. })
    ));

    let bad_schema = json!({
        "schema_version": 99,
        "mode": "live",
        "updated_at": "2026-12-16T10:00:00Z",
        "works": {}
    });
    assert!(serde_json::from_value::<BlockedTrackerState>(bad_schema).is_err());

    let bad_work = json!({
        "schema_version": 1,
        "mode": "live",
        "updated_at": "2026-12-16T10:00:00Z",
        "works": {
            "herdr:term_1": {
                "progress": { "herdr": null, "pr": null },
                "last_progress_at": "2026-12-16T10:00:00Z",
                "declared_decision_id": null
            }
        }
    });
    assert!(serde_json::from_value::<BlockedTrackerState>(bad_work).is_err());

    for invalid_key in ["", "unknown:foo", "pr:github:bad", "herdr:has space"] {
        assert!(invalid_key.parse::<WorkKey>().is_err());
    }
    Ok(())
}
