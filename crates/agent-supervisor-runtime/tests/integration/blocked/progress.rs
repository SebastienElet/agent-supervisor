use super::helpers::observe_combined_none;
use super::*;

#[test]
fn each_progress_signal_herdr_sha_ci_and_review_resets_the_three_hour_timer()
-> Result<(), Box<dyn Error>> {
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let mut tracker = BlockedTracker::new(RunMode::Live, clock.now()?, BlockedConfig::default());

    let mut agent = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 1,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let mut pr = open_pr(100, 'a', "2026-12-16T08:00:00Z")?.build()?;

    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    agent = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 2,
        completion_seq: Some(2),
        focused: false,
        revision: 1,
    })?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(30))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    pr = open_pr(100, 'b', "2026-12-16T13:00:00Z")?.build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(30))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    pr = open_pr(100, 'b', "2026-12-16T15:30:00Z")?
        .ci(ci_run_at("ci-1", "ci", 1, CiStatus::Queued, None, None)?)
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    let failed_ci = ci_run_at(
        "ci-1",
        "ci",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some("2026-12-16T18:00:00Z"),
    )?;
    pr = open_pr(100, 'b', "2026-12-16T18:00:00Z")?
        .ci(failed_ci.clone())
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    pr = open_pr(100, 'b', "2026-12-16T20:30:00Z")?
        .ci(failed_ci)
        .review(review_at(
            "rev-1",
            "alice",
            ReviewDecision::ChangesRequested,
            Some("2026-12-16T20:25:00Z"),
        )?)
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_secs(3 * 3600 - 1))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_secs(1))?;
    let stalled = tracker.evaluate_with_clock(
        &clock,
        vec![WorkObservation::from_pull_request_and_agent(&pr, &agent)],
        |_| false,
        |_| None,
    )?;
    assert_eq!(stalled.new_decisions.len(), 1);
    let decision = stalled.new_decisions.first().ok_or("expected decision")?;
    assert_eq!(decision.kind().as_str(), KIND_DECLARED_BLOCKED);
    assert_eq!(decision.event_ids().len(), 2);
    Ok(())
}
