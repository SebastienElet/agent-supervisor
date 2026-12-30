use std::sync::atomic::Ordering;

use agent_supervisor_domain::{NonEmptyText, PullRequest};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_runtime::{
    observations::Observations, run::execute_run_pass_with_self_update_runner,
    self_update::SelfUpdateStatus,
};
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionKind, DecisionRecord},
};
use serde_json::json;

use super::*;
use crate::dispatch::dispatch_support::builders::review_pr_json;

#[test]
fn parked_review_request_from_worktree_collision_is_not_auto_resumed() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("config.toml"))?.replace(
        "\"ticket_ready\", \"ci_failed\", \"resume\"",
        "\"ticket_ready\", \"ci_failed\", \"resume\", \"review_requested\"",
    );
    fs::write(h.root.join("config.toml"), workflow)?;
    h.config()?.configure_policy(&mut h.policy)?;

    let pr: PullRequest = serde_json::from_value(review_pr_json(SHA, "Implement result"))?;
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    *adapter_value.get_mut("tickets").ok_or("tickets")? = json!([]);
    *adapter_value.get_mut("pull_requests").ok_or("prs")? = json!([pr]);
    let source = Source(serde_json::from_value(adapter_value)?);
    let dispatcher = h.dispatcher()?;
    run_pass_at(&h, minute_ts(14, 0)?, &Herdr, &[&source], &dispatcher)?;

    let kind = DecisionKind::parse("review_requested")?;
    let events = vec![pr.head_event_id()];
    let review_id = derive_decision_id(&kind, &events)?;
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    if state.active_decision(&review_id).is_none() {
        state.insert_pending_decision(DecisionRecord::new_pending(
            review_id.clone(),
            kind,
            events,
            NonEmptyText::parse("Review requested")?,
            minute_ts(14, 0)?,
        )?)?;
    }
    let colliding = h.root.join("wt");
    fs::create_dir_all(&colliding)?;
    dispatcher
        .commands
        .branch_responses
        .borrow_mut()
        .push_back("other".to_owned());
    state.await_decision_human(
        &review_id,
        minute_ts(14, 1)?,
        NonEmptyText::parse(format!(
            "colliding worktree checkout '{}' is on branch 'other' instead of expected branch 'issue-1-workflow'; resolve or remove it before relaunch",
            colliding.display()
        ))?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    let report = run_pass_at(&h, minute_ts(14, 2)?, &Herdr, &[&source], &dispatcher)?;
    assert!(report.sent_decisions.is_empty());
    let persisted = h.store.load_state()?.ok_or("state")?;
    let review = persisted
        .find_decision(&review_id)
        .ok_or("review decision")?;
    assert_eq!(review.status(), DecisionStatus::AwaitingHuman);
    Ok(())
}

fn assert_live_pass_updater_case(dispatch_fails: bool) -> TestResult {
    let h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let create_error = if dispatch_fails {
        "worktree_create_failed: fatal: a branch named 'issue-1-workflow' already exists".to_owned()
    } else {
        let colliding = h.root.join("issue-1-workflow");
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "fix/fixture-42-follow-up",
                &colliding.to_string_lossy(),
            ],
        )?;
        format!(
            "worktree_create_failed: fatal: '{}' already exists",
            colliding.display()
        )
    };

    let (self_update_cfg, after_head) = setup_self_update_fixture(&h.root)?;
    let updater = SimUpdater::new(h.store.clone());
    let dispatcher = dispatcher_with(
        dispatch_config_with_checkout(&h, main_repo)?,
        RealGitHerdrCommands::new(create_error),
    );
    let source = h.github_source()?;
    let wakeup = WakeupPolicy::default();
    execute_run_pass_with_self_update_runner(
        &h.store,
        minute_ts(14, 0)?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        None,
        pass_options(&h.policy, &wakeup, None),
    )
    .result?;

    let outcome = execute_run_pass_with_self_update_runner(
        &h.store,
        minute_ts(14, 2)?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        Some(&updater),
        pass_options(&h.policy, &wakeup, Some(&self_update_cfg)),
    );

    assert_eq!(dispatcher.commands.herdr_worktree_open_calls(), 0);
    assert!(!updater.observed_run_lock_busy.load(Ordering::SeqCst));
    assert!(updater.observed_update_lock_busy.load(Ordering::SeqCst));
    assert_eq!(updater.build_calls.load(Ordering::SeqCst), 1);
    let update = outcome.self_update.as_ref().ok_or("expected self_update")?;
    assert_eq!(update.status, SelfUpdateStatus::Updated, "{update:?}");
    assert_eq!(update.to_commit.as_deref(), Some(after_head.as_str()));

    let observations = Observations::load(h.store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_eq!(last_pass.self_update.as_ref(), Some(update));
    if dispatch_fails {
        assert!(matches!(
            &outcome.result,
            Err(RunError::WakeupDispatch { message })
                if message.contains("a branch named 'issue-1-workflow' already exists")
        ));
        assert_eq!(last_pass.outcome, "failed");
        assert!(last_pass.failed_wakeup);
    } else {
        let report = outcome.result?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(report.self_update.as_ref(), Some(update));
        assert_eq!(last_pass.outcome, "evaluated");
        let persisted = h.store.load_state()?.ok_or("state")?;
        assert!(
            persisted
                .decisions()
                .iter()
                .all(|decision| decision.status() != DecisionStatus::AwaitingHuman)
        );
        assert!(
            report
                .partial_errors
                .iter()
                .any(|err| err.message().as_str().contains("fix/fixture-42-follow-up")),
            "{:?}",
            report.partial_errors
        );
    }
    Ok(())
}

#[test]
fn live_pass_runs_simulated_updater_on_colliding_checkout_and_on_worktree_dispatch_error()
-> TestResult {
    assert_live_pass_updater_case(false)?;
    assert_live_pass_updater_case(true)?;
    Ok(())
}
