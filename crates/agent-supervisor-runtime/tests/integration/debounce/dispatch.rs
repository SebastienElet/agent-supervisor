use super::*;

#[test]
fn debounce_delays_only_dispatch_while_2min_polling_detects_reevaluates_and_groups_pending()
-> Result<(), Box<dyn Error>> {
    assert_debounce_groups_reevaluated_pending(RunMode::Live)
}

#[test]
fn dry_run_debounce_uses_persisted_simulations_and_groups_reevaluated_pending()
-> Result<(), Box<dyn Error>> {
    assert_debounce_groups_reevaluated_pending(RunMode::DryRun)
}

fn assert_debounce_groups_reevaluated_pending(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("debounce-1400-1410", "2026-12-15T13:58:00Z", mode)?;
    let t_base = h.clock.now()?;
    let _ = h.poll_pr(
        vec![ci_run(
            "ci-1",
            "ci",
            1,
            CiStatus::InProgress,
            None,
            &t_base,
        )?],
        Vec::new(),
    )?;

    let t_1400 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v1_ok = ci_done("ci-1", 1, CiConclusion::Success, &t_1400)?;
    let pass_1400 = h.poll_pr(vec![ci_v1_ok.clone()], Vec::new())?;
    assert_eq!(pass_1400.counters.events_detected, 1);
    assert_eq!(pass_1400.counters.wakeups, 1);
    assert!(pass_1400.wakeup_deferral.is_none());

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let c_1401 = comment("c-1401", "reviewer", &ts("2026-12-15T14:01:00Z")?)?;
    let pass_1402 = h.poll_pr(vec![ci_v1_ok.clone()], vec![c_1401.clone()])?;
    assert_eq!(pass_1402.counters.events_detected, 1);
    assert_eq!(pass_1402.counters.decisions_created, 1);
    assert_eq!(pass_1402.counters.wakeups, 0);
    assert_eq!(pass_1402.pending_decisions.len(), 1);
    assert_eq!(
        pass_1402.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::Debounce,
            next_allowed_at: ts("2026-12-15T14:10:00Z")?,
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(t_1400.clone()),
        })
    );

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v2_fail = ci_done(
        "ci-1",
        2,
        CiConclusion::Failure,
        &ts("2026-12-15T14:03:00Z")?,
    )?;
    let pass_1404 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1404.counters.events_detected, 1);
    assert_eq!(pass_1404.counters.wakeups, 0);
    assert_eq!(pass_1404.pending_decisions.len(), 2);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v3_ok = ci_done(
        "ci-1",
        3,
        CiConclusion::Success,
        &ts("2026-12-15T14:05:00Z")?,
    )?;
    let pass_1406 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone(), ci_v3_ok.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1406.counters.events_detected, 1);
    assert_eq!(pass_1406.counters.decisions_obsoleted, 1);
    assert_eq!(pass_1406.counters.decisions_created, 1);
    assert_eq!(pass_1406.counters.wakeups, 0);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let pass_1408 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone(), ci_v3_ok.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1408.counters.wakeups, 0);
    assert_eq!(pass_1408.pending_decisions.len(), 2);

    let t_1410 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    assert_eq!(t_1410, ts("2026-12-15T14:10:00Z")?);
    let pass_1410 = h.poll_pr(vec![ci_v1_ok, ci_v2_fail, ci_v3_ok], vec![c_1401])?;
    assert_eq!(pass_1410.counters.wakeups, 1);
    assert_eq!(pass_1410.sent_decisions.len(), 2);
    assert!(pass_1410.pending_decisions.is_empty());

    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 2 } else { 0 }
    );
    let state = h.store.load_state()?.ok_or("expected persisted state")?;
    let second_kinds: Vec<&str> = state
        .decisions()
        .iter()
        .filter(|d| pass_1410.sent_decisions.contains(d.id()))
        .map(|d| d.kind().as_str())
        .collect();
    assert!(second_kinds.contains(&KIND_PR_COMMENT));
    assert!(second_kinds.contains(&KIND_CI_PASSED));
    assert!(!second_kinds.contains(&KIND_CI_FAILURE));

    assert_eq!(extract_wakeup_timestamps(&state)?, vec![t_1400, t_1410]);
    assert!(
        state
            .history()
            .iter()
            .any(|d| d.kind().as_str() == KIND_CI_FAILURE && d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn issue_22_sequence_detects_four_events_sends_two_batches_and_never_relays_stale_ci()
-> Result<(), Box<dyn Error>> {
    let h = RunHarness::new("issue-22", "2026-12-15T13:58:00Z")?;
    let baseline_at = h.clock.now()?;
    let baseline = h.poll_pr(
        vec![ci_run(
            "ci-1",
            "ci",
            1,
            CiStatus::InProgress,
            None,
            &baseline_at,
        )?],
        Vec::new(),
    )?;
    assert_eq!(
        baseline.counters,
        agent_supervisor_runtime::run::RunCounters::default()
    );

    let mut ci_runs = Vec::new();
    let mut comments = Vec::new();
    let mut reports = Vec::new();
    for (time, ci_change, expected) in [
        (
            "14:00:00",
            Some((1, CiConclusion::Success)),
            [1, 0, 1, 0, 1],
        ),
        ("14:01:00", None, [1, 1, 0, 0, 0]),
        (
            "14:03:00",
            Some((2, CiConclusion::Failure)),
            [1, 2, 0, 0, 0],
        ),
        (
            "14:05:00",
            Some((3, CiConclusion::Success)),
            [1, 2, 0, 1, 0],
        ),
        ("14:09:59.999999999", None, [0, 2, 0, 0, 0]),
        ("14:10:00", None, [0, 0, 2, 0, 1]),
        ("14:12:00", None, [0, 0, 0, 0, 0]),
    ] {
        h.clock.set(ts(&format!("2026-12-15T{time}Z"))?)?;
        let now = h.clock.now()?;
        if let Some((attempt, conclusion)) = ci_change {
            ci_runs.push(ci_done("ci-1", attempt, conclusion, &now)?);
        }
        if time == "14:01:00" {
            comments.push(comment("c-1401", "reviewer", &now)?);
        }
        let report = h.poll_pr(ci_runs.clone(), comments.clone())?;
        assert_eq!(
            [
                report.counters.events_detected,
                report.pending_decisions.len(),
                report.sent_decisions.len(),
                report.counters.decisions_obsoleted,
                report.counters.wakeups,
            ],
            expected,
            "unexpected events/pending/sent/obsoleted/wakeups at {time}"
        );
        if !report.pending_decisions.is_empty() {
            let deferral = report.wakeup_deferral.as_ref().ok_or("expected debounce")?;
            assert_eq!(deferral.reason, WakeupBlockReason::Debounce);
            assert_eq!(deferral.next_allowed_at, ts("2026-12-15T14:10:00Z")?);
        }
        reports.push(report);
    }

    let events: Vec<String> = reports
        .iter()
        .flat_map(|report| &report.new_events)
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        events,
        [
            "github:acme/service#42:ci=ci-1:attempt=1:success",
            "github:acme/service#42:comment=c-1401",
            "github:acme/service#42:ci=ci-1:attempt=2:failure",
            "github:acme/service#42:ci=ci-1:attempt=3:success",
        ]
    );
    assert_eq!(
        reports
            .iter()
            .map(|report| report.counters.wakeups)
            .sum::<usize>(),
        2
    );
    assert_issue_22_deliveries(&h)
}

fn assert_issue_22_deliveries(h: &RunHarness) -> Result<(), Box<dyn Error>> {
    let batches = h.dispatcher.batches();
    assert_eq!(batches.len(), 2);
    for (batch, at, expected_events) in [
        (
            batches.first().ok_or("expected first batch")?,
            "14:00:00",
            vec!["github:acme/service#42:ci=ci-1:attempt=1:success"],
        ),
        (
            batches.get(1).ok_or("expected grouped batch")?,
            "14:10:00",
            vec![
                "github:acme/service#42:ci=ci-1:attempt=3:success",
                "github:acme/service#42:comment=c-1401",
            ],
        ),
    ] {
        assert_eq!(batch.evaluated_at, ts(&format!("2026-12-15T{at}Z"))?);
        assert_eq!(batch.decisions.len(), expected_events.len());
        let mut sent_events: Vec<String> = batch
            .decisions
            .iter()
            .flat_map(agent_supervisor_store::store::DecisionRecord::event_ids)
            .map(ToString::to_string)
            .collect();
        sent_events.sort();
        assert_eq!(sent_events, expected_events);
    }
    let stale_actions = batches
        .iter()
        .flat_map(|batch| &batch.decisions)
        .filter(|decision| decision.kind().as_str() == KIND_CI_FAILURE)
        .count();
    assert_eq!(stale_actions, 0);

    let state = h.store.load_state()?.ok_or("expected persisted state")?;
    assert_eq!(
        extract_wakeup_timestamps(&state)?,
        vec![ts("2026-12-15T14:00:00Z")?, ts("2026-12-15T14:10:00Z")?]
    );
    assert_eq!(state.history().len(), 1);
    let obsolete = state
        .history()
        .first()
        .ok_or("expected archived CI failure")?;
    assert_eq!(obsolete.kind().as_str(), KIND_CI_FAILURE);
    assert_eq!(obsolete.status(), DecisionStatus::Obsolete);
    assert_eq!(
        obsolete
            .transitions()
            .iter()
            .map(|transition| (transition.from(), transition.to()))
            .collect::<Vec<_>>(),
        vec![(DecisionStatus::Pending, DecisionStatus::Obsolete)]
    );
    assert_eq!(state.decisions().len(), 3);
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Sent)
    );
    Ok(())
}

#[test]
fn debounce_enforces_exact_10_minute_boundary_and_deduplicates_instant_formats()
-> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default();
    let history = vec![ts("2026-12-15T14:00:00.500Z")?];

    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T14:10:00.499999999Z",
        &history,
        &policy,
        WakeupBlockReason::Debounce,
        "2026-12-15T14:10:00.5Z",
    )?;

    let duplicate_instant_history = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:00:00.0Z")?,
        ts("2026-12-15T10:00:00.000000000Z")?,
    ];
    let gate = evaluate_wakeup_gate(
        &ts("2026-12-15T10:10:00Z")?,
        &duplicate_instant_history,
        &policy,
    )?;
    assert_eq!(
        gate,
        WakeupGate::Allow {
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(ts("2026-12-15T10:00:00Z")?),
        }
    );
    Ok(())
}

#[test]
fn hourly_cap_of_4_blocks_fifth_wakeup_and_releases_grouped_pending_after_rolling_hour()
-> Result<(), Box<dyn Error>> {
    assert_hourly_cap(RunMode::Live)
}

#[test]
fn dry_run_hourly_cap_counts_persisted_simulations() -> Result<(), Box<dyn Error>> {
    assert_hourly_cap(RunMode::DryRun)
}

fn assert_hourly_cap(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("hourly-cap-4", "2026-12-15T09:58:00Z", mode)?;
    let mut comments = Vec::new();
    let _ = h.poll_pr(Vec::new(), comments.clone())?;

    for step in 0..4_u32 {
        let delta = if step == 0 {
            Duration::from_mins(2)
        } else {
            Duration::from_mins(10)
        };
        let now = h.clock.advance(delta)?;
        comments.push(comment(&format!("c-cap-{step}"), "alice", &now)?);
        let report = h.poll_pr(Vec::new(), comments.clone())?;
        assert_eq!(report.counters.wakeups, 1);
        h.record_handled(&report.sent_decisions, &now)?;
    }

    let t_1040 = h.clock.advance(Duration::from_mins(10))?;
    assert_eq!(t_1040, ts("2026-12-15T10:40:00Z")?);
    comments.push(comment("c-cap-4", "alice", &t_1040)?);
    let pass_1040 = h.poll_pr(Vec::new(), comments.clone())?;
    assert_eq!(pass_1040.counters.events_detected, 1);
    assert_eq!(pass_1040.counters.wakeups, 0);
    assert_eq!(pass_1040.pending_decisions.len(), 1);
    assert_eq!(
        pass_1040.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::HourlyCap,
            next_allowed_at: ts("2026-12-15T11:00:00Z")?,
            wakeups_in_last_hour: 4,
            hourly_cap: 4,
            last_wakeup_at: Some(ts("2026-12-15T10:30:00Z")?),
        })
    );

    let t_1050 = h.clock.advance(Duration::from_mins(10))?;
    comments.push(comment("c-cap-5", "bob", &t_1050)?);
    let pass_1050 = h.poll_pr(Vec::new(), comments.clone())?;
    assert_eq!(pass_1050.counters.wakeups, 0);
    assert_eq!(pass_1050.pending_decisions.len(), 2);

    let t_1059 = h.clock.advance(Duration::from_secs(9 * 60 + 59))?;
    assert_eq!(t_1059, ts("2026-12-15T10:59:59Z")?);
    assert_eq!(h.poll_pr(Vec::new(), comments.clone())?.counters.wakeups, 0);

    let t_1100 = h.clock.advance(Duration::from_secs(1))?;
    assert_eq!(t_1100, ts("2026-12-15T11:00:00Z")?);
    let pass_1100 = h.poll_pr(Vec::new(), comments)?;
    assert_eq!(pass_1100.counters.wakeups, 1);
    assert_eq!(pass_1100.sent_decisions.len(), 2);
    assert!(pass_1100.pending_decisions.is_empty());
    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 5 } else { 0 }
    );
    Ok(())
}

#[test]
fn hourly_cap_is_independent_of_debounce_and_prevents_clock_hour_boundary_burst()
-> Result<(), Box<dyn Error>> {
    let zero_debounce_policy = WakeupPolicy::default().with_min_interval(Duration::ZERO)?;
    let burst_history = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:01:00Z")?,
        ts("2026-12-15T10:02:00Z")?,
        ts("2026-12-15T10:03:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:04:00Z",
        &burst_history,
        &zero_debounce_policy,
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:00:00Z",
    )?;

    let high_cap_policy = WakeupPolicy::default().with_max_wakeups_per_hour(10)?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:09:59Z",
        &[ts("2026-12-15T10:00:00Z")?],
        &high_cap_policy,
        WakeupBlockReason::Debounce,
        "2026-12-15T10:10:00Z",
    )?;

    let cross_hour_history = vec![
        ts("2026-12-15T10:30:00Z")?,
        ts("2026-12-15T10:40:00Z")?,
        ts("2026-12-15T10:50:00Z")?,
        ts("2026-12-15T11:00:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T11:10:00Z",
        &cross_hour_history,
        &WakeupPolicy::default(),
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:30:00Z",
    )?;
    Ok(())
}
