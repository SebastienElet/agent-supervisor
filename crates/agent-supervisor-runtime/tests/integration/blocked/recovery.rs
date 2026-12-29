use super::helpers::diagnostic_stall;
use super::*;

#[test]
fn dry_run_tracks_pr_inactivity_without_creating_operator_decisions() -> Result<(), Box<dyn Error>>
{
    let tmp = TempRoot::new("blocked", "simulated-blocked-obsolete")?;
    let store = tmp.store(RunMode::DryRun);
    let herdr = StaticHerdr::from_snapshot(herdr_snapshot(Vec::new())?);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let pr_a = open_pr(55, 'a', "2026-12-16T08:00:00Z")?.build()?;
    let pr_b = open_pr(55, 'b', "2026-12-16T11:02:00Z")?.build()?;
    let pr_closed = open_pr(55, 'b', "2026-12-16T14:04:00Z")?
        .state(PullRequestState::Merged)
        .build()?;
    let short = BlockedConfig::from_secs(3600)?;
    let normal = BlockedConfig::default();

    let key = WorkKey::PullRequest(pr_a.key());
    for (at, pr, config, stalled) in [
        ("2026-12-16T08:00:00Z", pr_a.clone(), short, false),
        ("2026-12-16T09:00:00Z", pr_a.clone(), short, true),
        ("2026-12-16T09:30:00Z", pr_a.clone(), short, true),
        ("2026-12-16T09:32:00Z", pr_a.clone(), normal, false),
        ("2026-12-16T11:00:00Z", pr_a, normal, true),
        ("2026-12-16T11:02:00Z", pr_b.clone(), normal, false),
        ("2026-12-16T14:02:00Z", pr_b, normal, true),
        ("2026-12-16T14:04:00Z", pr_closed, normal, false),
    ] {
        let stamp = ts(at)?;
        let adapter = StaticAdapter::ok(github_adapter(&stamp, vec![pr], Vec::new(), Vec::new())?);
        let report = run_pass_with_blocked_config(
            &store,
            stamp,
            &herdr,
            &adapter,
            &codexbar,
            &dispatcher,
            config,
        )?;
        assert_eq!(report.counters.wakeups, 0);
        assert!(report.pending_decisions.is_empty());
        assert_eq!(diagnostic_stall(&store, &key)?.is_some(), stalled, "{at}");
    }
    let persisted = store.load_state()?.ok_or("expected state")?;
    assert!(persisted.decisions().is_empty());
    assert!(persisted.history().is_empty());
    assert!(dispatcher.batches().is_empty());
    Ok(())
}

#[test]
fn progress_resets_the_pr_inactivity_diagnostic() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "progress-then-restall")?;
    let store = tmp.store(RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T09:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let cfg = BlockedConfig::default();

    let pr_a = open_pr(55, 'a', "2026-12-16T09:00:00Z")?.build()?;
    let pr_b = open_pr(55, 'b', "2026-12-16T12:15:00Z")?.build()?;
    let pr_a_again = open_pr(55, 'a', "2026-12-16T12:20:00Z")?.build()?;
    let key = WorkKey::PullRequest(pr_a.key());
    let pass_pr = |at: Timestamp, pr: PullRequest| {
        run_pr_pass(
            &store,
            at,
            &empty_herdr,
            vec![pr],
            Vec::new(),
            cfg,
            &DisabledWakeupDispatcher,
        )
    };

    let _ = pass_pr(clock.now()?, pr_a.clone())?;

    let p1 = pass_pr(clock.advance(Duration::from_hours(3))?, pr_a.clone())?;
    assert_eq!(p1.counters.decisions_created, 0);
    let d1 = diagnostic_stall(&store, &key)?.ok_or("first diagnostic")?;

    let p2 = pass_pr(clock.advance(Duration::from_mins(10))?, pr_a)?;
    assert_eq!(p2.counters.decisions_created, 0);
    assert_eq!(p2.counters.decisions_obsoleted, 0);
    assert!(p2.pending_decisions.is_empty());
    assert_eq!(diagnostic_stall(&store, &key)?.as_ref(), Some(&d1));

    let p3 = pass_pr(clock.advance(Duration::from_mins(5))?, pr_b)?;
    assert!(p3.obsoleted_decisions.is_empty());
    assert!(diagnostic_stall(&store, &key)?.is_none());
    assert!(p3.pending_decisions.is_empty());

    let p4 = pass_pr(clock.advance(Duration::from_mins(5))?, pr_a_again.clone())?;
    assert_eq!(p4.counters.decisions_created, 0);

    let p5 = pass_pr(clock.advance(Duration::from_hours(3))?, pr_a_again)?;
    assert_eq!(p5.counters.decisions_created, 0);
    let d2 = diagnostic_stall(&store, &key)?.ok_or("second diagnostic")?;
    assert_ne!(d1, d2);
    Ok(())
}
