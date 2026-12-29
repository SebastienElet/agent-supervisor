use super::*;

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
            Some(baseline_at),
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
