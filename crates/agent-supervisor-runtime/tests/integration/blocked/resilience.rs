use super::helpers::diagnostic_stall;
use super::*;

#[test]
fn dry_run_isolation_threshold_raise_and_crash_recovery_preserve_invariants()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "resilience")?;
    let dry_store = tmp.store(RunMode::DryRun);
    let live_store = tmp.store(RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = open_pr(12, 'a', "2026-12-16T08:00:00Z")?.build()?;

    let key = WorkKey::PullRequest(pr.key());
    let cfg_1h = BlockedConfig::from_secs(3600)?;
    let cfg_3h = BlockedConfig::default();
    let pass_dry = |at: Timestamp, cfg: BlockedConfig| {
        run_pr_pass(
            &dry_store,
            at,
            &empty_herdr,
            vec![pr.clone()],
            Vec::new(),
            cfg,
            &DisabledWakeupDispatcher,
        )
    };

    let _ = pass_dry(clock.now()?, cfg_1h)?;
    assert!(dry_store.paths().database_file().exists());
    assert!(!live_store.paths().database_file().exists());
    let blocked_before_1h = read_blocked_state(dry_store.paths())?.ok_or("expected blocked")?;

    let p1 = pass_dry(clock.advance(Duration::from_hours(1))?, cfg_1h)?;
    assert_eq!(p1.counters.decisions_created, 0);
    let d1 = diagnostic_stall(&dry_store, &key)?.ok_or("first diagnostic")?;

    {
        let RunLockAcquisition::Acquired(lock) = dry_store.try_acquire_run_lock()? else {
            return Err("expected dry lock".into());
        };
        lock.save_blocked_file(RunMode::DryRun, &blocked_before_1h)?;
        lock.release()?;
    }
    let p_recover = pass_dry(clock.advance(Duration::from_mins(1))?, cfg_1h)?;
    assert_eq!(p_recover.counters.decisions_created, 0);
    assert!(p_recover.pending_decisions.is_empty());
    assert_eq!(diagnostic_stall(&dry_store, &key)?.as_ref(), Some(&d1));

    let p_raised = pass_dry(clock.advance(Duration::from_mins(1))?, cfg_3h)?;
    assert_eq!(p_raised.counters.decisions_obsoleted, 0);
    assert!(diagnostic_stall(&dry_store, &key)?.is_none());
    assert!(p_raised.pending_decisions.is_empty());

    let p_3h = pass_dry(clock.advance(Duration::from_mins(118))?, cfg_3h)?;
    assert_eq!(p_3h.counters.decisions_created, 0);
    let d2 = diagnostic_stall(&dry_store, &key)?.ok_or("second diagnostic")?;
    assert_ne!(d1, d2);
    Ok(())
}
