#[path = "replay_tests/harness.rs"]
mod harness;

use agent_supervisor_store::store::{DecisionStatus, DeliveryChannel};

use super::{
    dispatch_support::{REPO, minute_ts},
    *,
};
use harness::{PrCommentsSource, replay_comment_schedule, run_reloaded_pass};

fn replay_two_comments(second_minute: u8, increment_completion: bool) -> TestResult {
    let (h, dispatcher, sent_ids) = replay_comment_schedule(
        &[(2, "comment-a"), (second_minute, "comment-b")],
        increment_completion,
    )?;
    assert_eq!(
        dispatcher.commands.prompt_count(),
        2,
        "second_minute={second_minute}, increment_completion={increment_completion}, sent_ids={sent_ids:?}"
    );
    assert_eq!(
        sent_ids.len(),
        2,
        "second_minute={second_minute}, increment_completion={increment_completion}, sent_ids={sent_ids:?}"
    );
    assert_ne!(sent_ids.first(), sent_ids.get(1));

    let final_state = h.store.load_state()?.ok_or("final state")?;
    for id in &sent_ids {
        let decision = final_state.find_decision(id).ok_or("persisted decision")?;
        assert_eq!(
            decision.delivery_channel(),
            Some(DeliveryChannel::Direct),
            "direct decision {id} should persist direct delivery channel"
        );
        if increment_completion {
            assert_eq!(
                decision.status(),
                DecisionStatus::Handled,
                "completed direct decision {id} should be persisted as handled"
            );
        }
    }
    if !increment_completion {
        let observations =
            agent_supervisor_runtime::observations::Observations::load(h.store.paths())?;
        let rows = agent_supervisor_runtime::projection::decision_rows(
            &final_state,
            &h.store,
            final_state.updated_at(),
            &observations,
        )?;
        for id in &sent_ids {
            assert!(
                rows.iter()
                    .find(|row| row.id == id.as_str())
                    .is_some_and(|row| row.next_retry_at.is_none()),
                "superseded direct decision {id} must not expose a webhook retry deadline"
            );
        }
    }
    Ok(())
}

#[test]
fn single_pr_comment_sends_once_and_persists_direct_completion() -> TestResult {
    let (h, dispatcher, sent_ids) = replay_comment_schedule(&[(2, "comment-only")], true)?;
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    assert_eq!(sent_ids.len(), 1);
    let final_state = h.store.load_state()?.ok_or("final state")?;
    let id = sent_ids.first().ok_or("decision id")?;
    let decision = final_state.historical_decision(id).ok_or("historical")?;
    assert_eq!(decision.status(), DecisionStatus::Handled);
    assert_eq!(decision.delivery_channel(), Some(DeliveryChannel::Direct));
    Ok(())
}

macro_rules! replay_two_comments_schedule_test {
    ($name:ident, $minute:literal) => {
        #[test]
        fn $name() -> TestResult {
            replay_two_comments($minute, true)
        }
    };
}

replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_12, 12);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_14, 14);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_16, 16);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_18, 18);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_20, 20);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_22, 22);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_24, 24);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_26, 26);
replay_two_comments_schedule_test!(two_pr_comments_schedule_minute_28, 28);

#[test]
fn superseded_direct_decision_without_observed_completion_is_not_requeued_by_webhook_timer()
-> TestResult {
    replay_two_comments(14, false)
}

#[test]
fn uncertain_direct_submission_stays_protected_after_execution_replacement_and_reload() -> TestResult
{
    let h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    let source = PrCommentsSource::new();

    run_reloaded_pass(&h, minute_ts(14, 0)?, &source, &dispatcher)?;
    source.push("comment-uncertain", minute_ts(14, 2)?)?;
    dispatcher.commands.start_effective.set(false);
    let uncertain_report = run_reloaded_pass(&h, minute_ts(14, 2)?, &source, &dispatcher)?;
    assert!(uncertain_report.sent_decisions.is_empty());
    assert!(
        uncertain_report
            .partial_errors
            .iter()
            .any(|err| err.message().as_str().contains("start remains unverified")),
        "{:?}",
        uncertain_report.partial_errors
    );
    assert_eq!(dispatcher.commands.prompt_count(), 1);

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let work_key = format!("pr:github:{REPO}#7");
    let execution = state
        .planning_mut()
        .executions
        .get_mut(&work_key)
        .ok_or("execution")?;
    execution.decision_id = "other-step-decision".to_owned();
    execution.verified = true;
    lock.save_state(&state)?;
    lock.release()?;

    dispatcher.commands.start_effective.set(true);
    for minute in (4_u8..=40).step_by(2) {
        let report = run_reloaded_pass(&h, minute_ts(14, minute)?, &source, &dispatcher)?;
        assert!(
            report.sent_decisions.is_empty(),
            "minute {minute} replayed uncertain direct submission: {:?}",
            report.sent_decisions
        );
    }
    let persisted = h.store.load_state()?.ok_or("state")?;
    let uncertain = persisted
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "pr_comment")
        .ok_or("uncertain pr_comment decision")?;
    assert_eq!(uncertain.delivery_channel(), Some(DeliveryChannel::Direct));
    assert!(uncertain.has_unverified_direct_submission());
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    Ok(())
}
