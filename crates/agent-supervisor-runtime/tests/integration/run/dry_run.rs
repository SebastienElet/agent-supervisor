use super::*;

#[test]
fn dry_run_distinguishes_events_decisions_and_wakeups_and_writes_only_dry_run_state()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-isolation")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let pr_t0 = PrBuilder::open(42, 'a', "2026-12-15T14:00:00Z")
        .ci(ci_running("ci-main", "ci", 1, "2026-12-15T14:00:00Z")?)
        .build()?;
    let pass1 = run_with_result(
        &dry_store,
        "2026-12-15T14:00:00Z",
        adapter_result("2026-12-15T14:00:00Z", vec![pr_t0], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(pass1.mode, RunMode::DryRun);
    assert_eq!(pass1.status, RunStatus::BaselineInitialized);
    assert_eq!(pass1.counters.events_detected, 0);
    assert_eq!(pass1.counters.decisions_needed, 0);
    assert_eq!(pass1.counters.wakeups, 0);
    assert!(dry_store.paths().state_file().exists());
    assert!(!live_store.paths().state_file().exists());

    let pr_t1 = PrBuilder::open(42, 'b', "2026-12-15T14:02:00Z")
        .ci(ci_done(
            "ci-main",
            "ci",
            1,
            CiConclusion::Failure,
            "2026-12-15T14:02:00Z",
        )?)
        .ci(ci_done(
            "ci-docs",
            "docs",
            1,
            CiConclusion::Skipped,
            "2026-12-15T14:02:00Z",
        )?)
        .thread(CommentThread::new(
            ExternalId::parse("thread-1")?,
            ThreadStatus::Unresolved,
            false,
            vec![
                comment("c-1", "alice", "2026-12-15T14:01:00Z")?,
                comment("c-2", "bob", "2026-12-15T14:01:30Z")?,
            ],
        )?)
        .build()?;

    let pass2 = run_with_result(
        &dry_store,
        "2026-12-15T14:02:00Z",
        adapter_result("2026-12-15T14:02:00Z", vec![pr_t1], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert_eq!(pass2.counters.events_detected, 5);
    assert_eq!(pass2.counters.decisions_created, 2);
    assert_eq!(pass2.counters.decisions_needed, 2);
    assert_eq!(pass2.counters.wakeups, 1);
    assert_eq!(pass2.sent_decisions.len(), 2);
    assert!(pass2.pending_decisions.is_empty());
    assert!(dispatcher.batches().is_empty());
    assert!(!live_store.paths().state_file().exists());
    assert!(!live_store.paths().lock_file().exists());
    assert!(!live_store.paths().claims_dir().exists());
    assert!(!live_store.paths().handled_dir().exists());
    assert!(!dry_store.paths().claims_dir().exists());
    assert!(!dry_store.paths().handled_dir().exists());

    let persisted = dry_store.load_state()?.ok_or("expected dry-run state")?;
    let kinds: Vec<&str> = persisted
        .decisions()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(persisted.mode(), RunMode::DryRun);
    assert_eq!(kinds.len(), 2);
    assert!(kinds.contains(&KIND_CI_FAILURE));
    assert!(kinds.contains(&KIND_PR_COMMENT));
    for decision in persisted.decisions() {
        assert!(pass2.sent_decisions.contains(decision.id()));
        assert_eq!(decision.status(), DecisionStatus::Sent);
        let transition = decision
            .transitions()
            .last()
            .ok_or("expected sent transition")?;
        assert_eq!(transition.to(), DecisionStatus::Sent);
        assert_eq!(transition.at(), &ts("2026-12-15T14:02:00Z")?);
    }
    Ok(())
}

#[test]
fn dry_run_leaves_existing_live_state_untouched() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-preserves-live")?;
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = DisabledWakeupDispatcher;

    let pr = PrBuilder::open(9, 'a', "2026-12-15T14:00:00Z").build()?;
    let snap = adapter_result("2026-12-15T14:00:00Z", vec![pr], Vec::new(), Vec::new())?;
    let _ = run_pass(
        &live_store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &StubAdapter::ok(snap.clone()),
        &codexbar,
        &dispatcher,
    )?;
    let live_bytes_before = fs::read(live_store.paths().state_file())?;

    let _ = run_pass(
        &dry_store,
        ts("2026-12-15T14:01:00Z")?,
        &herdr,
        &StubAdapter::ok(snap),
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(
        fs::read(live_store.paths().state_file())?,
        live_bytes_before
    );
    assert!(dry_store.paths().state_file().exists());
    Ok(())
}

fn reevaluation_snapshots() -> Result<[AdapterResult; 3], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:00:00Z")
                .ci(ci_running("ci-main", "ci", 1, "2026-12-15T14:00:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:02:00Z")
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    1,
                    CiConclusion::Failure,
                    "2026-12-15T14:02:00Z",
                )?)
                .review(review(
                    "rev-1",
                    "alice",
                    ReviewDecision::ChangesRequested,
                    "2026-12-15T14:01:00Z",
                )?)
                .thread(CommentThread::new(
                    ExternalId::parse("thread-1")?,
                    ThreadStatus::Unresolved,
                    false,
                    vec![comment("c-1", "alice", "2026-12-15T14:01:10Z")?],
                )?)
                .task(task("task-1", TaskState::Open, "2026-12-15T14:01:20Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:05:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:05:00Z")
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    1,
                    CiConclusion::Failure,
                    "2026-12-15T14:02:00Z",
                )?)
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    2,
                    CiConclusion::Success,
                    "2026-12-15T14:04:30Z",
                )?)
                .review(review(
                    "rev-1",
                    "alice",
                    ReviewDecision::ChangesRequested,
                    "2026-12-15T14:01:00Z",
                )?)
                .review(review(
                    "rev-2",
                    "alice",
                    ReviewDecision::Approved,
                    "2026-12-15T14:04:40Z",
                )?)
                .comment(comment("c-top", "bob", "2026-12-15T14:04:50Z")?)
                .thread(CommentThread::new(
                    ExternalId::parse("thread-1")?,
                    ThreadStatus::Resolved,
                    false,
                    vec![comment("c-1", "alice", "2026-12-15T14:01:10Z")?],
                )?)
                .task(task("task-1", TaskState::Resolved, "2026-12-15T14:04:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    Ok([s0, s1, s2])
}

#[test]
fn dry_run_sent_decisions_are_not_replayed_and_are_obsoleted_when_unjustified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-no-replay")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let [baseline, justified, resolved] = reevaluation_snapshots()?;

    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        baseline,
        &codexbar,
        &dispatcher,
    )?;
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        justified.clone(),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(sent.sent_decisions.len(), 4);
    let simulated = store.load_state()?.ok_or("expected simulated state")?;

    for at in [
        "2026-12-15T14:31:59Z",
        "2026-12-15T14:32:00Z",
        "2026-12-15T15:02:00Z",
    ] {
        let unchanged = run_with_result(&store, at, justified.clone(), &codexbar, &dispatcher)?;
        assert_eq!(unchanged.counters.events_detected, 0);
        assert_eq!(unchanged.counters.wakeups, 0, "unexpected replay at {at}");
        assert!(unchanged.pending_decisions.is_empty());
        assert!(unchanged.sent_decisions.is_empty());
        let persisted = store.load_state()?.ok_or("expected simulated state")?;
        assert_eq!(persisted.decisions(), simulated.decisions());
    }

    let changed = run_with_result(
        &store,
        "2026-12-15T15:04:00Z",
        resolved,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(changed.counters.events_detected, 4);
    assert_eq!(changed.counters.decisions_obsoleted, 4);
    assert_eq!(changed.counters.wakeups, 1);
    assert_eq!(changed.sent_decisions.len(), 3);
    for id in &sent.sent_decisions {
        assert!(changed.obsoleted_decisions.contains(id));
        assert!(!changed.sent_decisions.contains(id));
    }

    let obsolete = run_with_result(
        &store,
        "2026-12-15T15:06:00Z",
        adapter_result(
            "2026-12-15T15:06:00Z",
            vec![
                PrBuilder::open(42, 'a', "2026-12-15T15:06:00Z")
                    .draft(true)
                    .build()?,
            ],
            Vec::new(),
            Vec::new(),
        )?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(obsolete.counters.events_detected, 0);
    assert_eq!(obsolete.counters.decisions_obsoleted, 3);
    assert_eq!(obsolete.counters.wakeups, 0);
    let persisted = store.load_state()?.ok_or("expected obsolete state")?;
    assert!(persisted.decisions().is_empty());
    assert_eq!(persisted.history().len(), 7);
    assert!(
        persisted
            .history()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Obsolete)
    );
    assert!(dispatcher.batches().is_empty());
    assert!(!store.paths().handled_dir().exists());
    Ok(())
}

#[test]
fn pending_decisions_are_reevaluated_before_send_and_obsoleted_when_unjustified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("reevaluate-before-send")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let [s0, s1, s2] = reevaluation_snapshots()?;

    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        s0,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let pass2 = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        s1,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(pass2.counters.events_detected, 4);
    assert_eq!(pass2.counters.decisions_created, 4);
    assert_eq!(pass2.counters.wakeups, 0);
    assert!(dispatcher.batches().is_empty());
    let old_pending_ids = pass2.pending_decisions;

    let pass3 = run_with_result(
        &store,
        "2026-12-15T14:05:00Z",
        s2,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(pass3.counters.events_detected, 4);
    assert_eq!(pass3.counters.decisions_obsoleted, 4);
    assert_eq!(pass3.counters.decisions_created, 3);
    assert_eq!(pass3.counters.decisions_needed, 3);
    assert_eq!(pass3.counters.wakeups, 1);

    let batches = dispatcher.batches();
    let sent_batch = batches.first().ok_or("expected one wakeup batch")?;
    assert_eq!(batches.len(), 1);
    assert_eq!(sent_batch.route.agent, Agent::Codex);
    let sent_kinds: Vec<&str> = sent_batch
        .decisions
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(sent_kinds.len(), 3);
    assert!(sent_kinds.contains(&KIND_CI_PASSED));
    assert!(sent_kinds.contains(&KIND_PR_APPROVED));
    assert!(sent_kinds.contains(&KIND_PR_COMMENT));
    for obsolete_id in &old_pending_ids {
        assert!(!sent_batch.decisions.iter().any(|d| d.id() == obsolete_id));
    }

    let persisted = store.load_state()?.ok_or("expected state.json")?;
    let obsolete_kinds: Vec<&str> = persisted
        .history()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(obsolete_kinds.len(), 4);
    assert!(obsolete_kinds.contains(&KIND_CI_FAILURE));
    assert!(obsolete_kinds.contains(&KIND_REVIEW_CHANGES_REQUESTED));
    assert!(obsolete_kinds.contains(&KIND_PR_COMMENT));
    assert!(obsolete_kinds.contains(&KIND_PR_TASK));
    assert!(
        persisted
            .history()
            .iter()
            .all(|d| d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}
