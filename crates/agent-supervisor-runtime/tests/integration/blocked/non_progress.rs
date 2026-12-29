use super::helpers::observe_combined_none;
use super::*;

#[test]
fn non_progress_changes_and_reordered_lists_do_not_reset_timer() -> Result<(), Box<dyn Error>> {
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let mut tracker = BlockedTracker::new(RunMode::DryRun, clock.now()?, BlockedConfig::default());

    let ci_a = ci_run_at(
        "ci-a",
        "lint",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Success),
        Some("2026-12-16T07:55:00Z"),
    )?;
    let ci_b = ci_run_at(
        "ci-b",
        "test",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some("2026-12-16T07:56:00Z"),
    )?;
    let rev_a = review_at(
        "rev-a",
        "alice",
        ReviewDecision::Commented,
        Some("2026-12-16T07:57:00Z"),
    )?;
    let rev_b = review_at(
        "rev-b",
        "bob",
        ReviewDecision::Approved,
        Some("2026-12-16T07:58:00Z"),
    )?;

    let agent_t0 = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 5,
        completion_seq: None,
        focused: false,
        revision: 10,
    })?;
    let pr_t0 = open_pr(7, 'a', "2026-12-16T08:00:00Z")?
        .title("Original title")
        .ci(ci_a.clone())
        .ci(ci_b.clone())
        .review(rev_a.clone())
        .review(rev_b.clone())
        .build()?;

    observe_combined_none(&mut tracker, &clock, &pr_t0, &agent_t0)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    let agent_t1 = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 5,
        completion_seq: None,
        focused: true,
        revision: 99,
    })?;
    let pr_t1 = open_pr(7, 'a', "2026-12-16T10:00:00Z")?
        .title("Edited title only")
        .ci(ci_b)
        .ci(ci_a)
        .review(rev_b)
        .review(rev_a)
        .comment(Comment::new(
            ExternalId::parse("c-1")?,
            ActorId::parse("bob")?,
            ts("2026-12-16T09:50:00Z")?,
            ts("2026-12-16T09:50:00Z")?,
        )?)
        .task(PullRequestTask::new(
            ExternalId::parse("task-1")?,
            TaskState::Open,
            NonEmptyText::parse("Follow-up note")?,
            Some(ts("2026-12-16T09:55:00Z")?),
        ))
        .build()?;

    observe_combined_none(&mut tracker, &clock, &pr_t1, &agent_t1)?;

    let _ = clock.advance(Duration::from_hours(1))?;
    let eval_3h = tracker.evaluate_with_clock(
        &clock,
        vec![WorkObservation::from_pull_request_and_agent(
            &pr_t1, &agent_t1,
        )],
        |_| false,
        |_| None,
    )?;
    assert_eq!(eval_3h.new_decisions.len(), 1);
    Ok(())
}
