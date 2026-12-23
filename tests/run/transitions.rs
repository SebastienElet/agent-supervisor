use super::*;

fn draft_and_ticket_snapshots() -> Result<[AdapterResult; 3], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            PrBuilder::open(7, 'a', "2026-12-15T14:00:00Z")
                .ci(ci_running("ci-1", "build", 1, "2026-12-15T14:00:00Z")?)
                .build()?,
        ],
        vec![ticket("10", "open", "2026-12-15T13:50:00Z")?],
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(7, 'a', "2026-12-15T14:02:00Z")
                .ci(ci_done(
                    "ci-1",
                    "build",
                    1,
                    CiConclusion::Success,
                    "2026-12-15T14:02:00Z",
                )?)
                .review(review(
                    "rev-app",
                    "bob",
                    ReviewDecision::Approved,
                    "2026-12-15T14:02:00Z",
                )?)
                .build()?,
        ],
        vec![ticket("10", "open", "2026-12-15T14:01:00Z")?],
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:05:00Z",
        vec![
            PrBuilder::open(7, 'a', "2026-12-15T14:05:00Z")
                .draft(true)
                .ci(ci_done(
                    "ci-1",
                    "build",
                    1,
                    CiConclusion::Success,
                    "2026-12-15T14:02:00Z",
                )?)
                .review(review(
                    "rev-app",
                    "bob",
                    ReviewDecision::Approved,
                    "2026-12-15T14:02:00Z",
                )?)
                .build()?,
        ],
        vec![ticket("10", "closed", "2026-12-15T14:04:00Z")?],
        Vec::new(),
    )?;
    Ok([s0, s1, s2])
}

#[test]
fn obsoletes_pending_decisions_on_pr_draft_ticket_close_and_preserves_unknown_kinds()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("obsolete-edge-cases")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let codexbar = StubCodexbar::all_unavailable();
    let dispatcher = DisabledWakeupDispatcher;
    let [s0, s1, s2] = draft_and_ticket_snapshots()?;

    let _ = run_with_result(&store, "2026-12-15T14:00:00Z", s0, &codexbar, &dispatcher)?;
    let pass2 = run_with_result(&store, "2026-12-15T14:02:00Z", s1, &codexbar, &dispatcher)?;
    assert_eq!(pass2.counters.decisions_created, 3);

    {
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("expected dry-run lock".into());
        };
        let mut state = lock.load_state()?.ok_or("expected state")?;
        let custom_event = ticket("10", "open", "2026-12-15T14:01:00Z")?.event_id();
        state.insert_pending_decision(DecisionRecord::new_pending(
            DecisionId::parse("declared-blocked-custom")?,
            DecisionKind::parse("declared_blocked")?,
            vec![custom_event],
            NonEmptyText::parse("Custom future decision kind")?,
            ts("2026-12-15T14:02:00Z")?,
        )?)?;
        lock.save_state(&state)?;
        lock.release()?;
    }

    let pass3 = run_with_result(&store, "2026-12-15T14:05:00Z", s2, &codexbar, &dispatcher)?;
    assert_eq!(pass3.counters.decisions_obsoleted, 3);
    assert_eq!(pass3.counters.decisions_created, 0);
    assert_eq!(pass3.counters.decisions_needed, 1);
    assert_eq!(
        pass3.pending_decisions,
        vec![DecisionId::parse("declared-blocked-custom")?]
    );

    let persisted = store.load_state()?.ok_or("expected dry-run state")?;
    let obsolete_kinds: Vec<&str> = persisted
        .history()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert!(obsolete_kinds.contains(&KIND_CI_PASSED));
    assert!(obsolete_kinds.contains(&KIND_PR_APPROVED));
    assert!(obsolete_kinds.contains(&KIND_TICKET_UPDATE));
    Ok(())
}

fn switch_scenario_snapshots() -> Result<[AdapterResult; 4], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:00:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::InProgress,
                    None,
                    "2026-12-15T14:00:00Z",
                )?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:02:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::Completed,
                    Some(CiConclusion::Failure),
                    "2026-12-15T14:02:00Z",
                )?)
                .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:04:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:04:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::Completed,
                    Some(CiConclusion::Failure),
                    "2026-12-15T14:02:00Z",
                )?)
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    2,
                    CiStatus::Completed,
                    Some(CiConclusion::Success),
                    "2026-12-15T14:03:30Z",
                )?)
                .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s3 = adapter_result(
        "2026-12-15T14:06:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:06:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::Completed,
                    Some(CiConclusion::Failure),
                    "2026-12-15T14:02:00Z",
                )?)
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    2,
                    CiStatus::Completed,
                    Some(CiConclusion::Success),
                    "2026-12-15T14:03:30Z",
                )?)
                .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?)
                .comment(comment("c-real-2", "bob", "2026-12-15T14:05:30Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    Ok([s0, s1, s2, s3])
}

#[test]
fn dry_run_then_switch_to_live_starts_from_current_snapshot_with_zero_simulated_decisions()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-then-switch")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dry_dispatcher = RecordingDispatcher::accepting();
    let live_dispatcher = RecordingDispatcher::accepting();
    let [s0, s1, s2, s3] = switch_scenario_snapshots()?;

    let _ = run_pass(
        &dry_store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &StubAdapter::ok(s0),
        &codexbar,
        &dry_dispatcher,
    )?;
    let dry_pass2 = run_pass(
        &dry_store,
        ts("2026-12-15T14:02:00Z")?,
        &herdr,
        &StubAdapter::ok(s1),
        &StubCodexbar::all_unavailable(),
        &dry_dispatcher,
    )?;
    assert_eq!(dry_pass2.counters.decisions_created, 2);
    let dry_pass3 = run_pass(
        &dry_store,
        ts("2026-12-15T14:04:00Z")?,
        &herdr,
        &StubAdapter::ok(s2.clone()),
        &codexbar,
        &dry_dispatcher,
    )?;
    assert_eq!(dry_pass3.counters.decisions_obsoleted, 1);
    assert_eq!(dry_pass3.counters.decisions_needed, 2);
    assert_eq!(dry_pass3.counters.wakeups, 1);
    assert_eq!(dry_pass3.sent_decisions.len(), 2);
    assert!(dry_dispatcher.batches().is_empty());
    assert!(!live_store.paths().state_file().exists());
    let dry_before_switch = dry_store.load_state()?.ok_or("expected dry-run state")?;

    let live_pass1 = run_pass(
        &live_store,
        ts("2026-12-15T14:04:00Z")?,
        &herdr,
        &StubAdapter::ok(s2),
        &codexbar,
        &live_dispatcher,
    )?;
    assert_eq!(live_pass1.mode, RunMode::Live);
    assert_eq!(live_pass1.status, RunStatus::BaselineInitialized);
    assert_eq!(live_pass1.counters.events_detected, 0);
    assert_eq!(live_pass1.counters.decisions_needed, 0);
    assert_eq!(live_pass1.counters.wakeups, 0);
    assert!(live_dispatcher.batches().is_empty());

    let live_state = live_store.load_state()?.ok_or("expected live state")?;
    assert!(live_state.decisions().is_empty());
    assert!(live_state.history().is_empty());
    assert!(live_store.list_handled_ids()?.is_empty());
    assert_eq!(
        live_state
            .adapter_memory(AdapterId::Github)
            .map(|memory| memory
                .events
                .keys()
                .filter(|event| matches!(event, agent_supervisor_domain::EventId::Comment { .. }))
                .count()),
        Some(1)
    );
    assert_eq!(dry_store.load_state()?, Some(dry_before_switch));

    let live_pass2 = run_pass(
        &live_store,
        ts("2026-12-15T14:06:00Z")?,
        &herdr,
        &StubAdapter::ok(s3),
        &codexbar,
        &live_dispatcher,
    )?;
    assert_eq!(live_pass2.status, RunStatus::Evaluated);
    assert_eq!(live_pass2.counters.events_detected, 1);
    assert_eq!(live_pass2.counters.decisions_created, 1);
    assert_eq!(live_pass2.counters.decisions_needed, 1);
    assert_eq!(live_pass2.counters.wakeups, 1);
    assert_eq!(
        live_pass2.new_events.first().map(ToString::to_string),
        Some("github:acme/service#10:comment=c-real-2".to_owned())
    );
    Ok(())
}
