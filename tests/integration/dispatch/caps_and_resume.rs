use std::fs;

use agent_supervisor_domain::{AdapterId, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunPolicies, dispatch::WorkflowDispatcher, run_pass_with_planning,
};
use agent_supervisor_store::store::DecisionId;
use serde_json::json;

use crate::fakes::{StaticHerdr, StubAdapter, StubCodexbar};

use super::dispatch_support::{Commands, Harness, TestResult, WORK, now};

#[test]
fn undeclared_resume_excludes_review_comment_and_dispatches_next_candidate() -> TestResult {
    let mut h = Harness::new(true)?;
    let path = h.root.join("config.toml");
    let workflow = fs::read_to_string(&path)?.replace(", \"resume\"", "");
    fs::write(&path, workflow)?;
    let config = h.config()?;
    config.configure_policy(&mut h.policy)?;
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let herdr = StaticHerdr::ok()?;
    let quota = StubCodexbar::codex_eligible();
    let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?;
    run_pass_with_planning(
        &h.store,
        now()?,
        &herdr,
        &[&StubAdapter::ok(adapter.clone())],
        &quota,
        &dispatcher,
        &policies,
    )?;
    let at = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let mut updated = serde_json::to_value(adapter)?;
    *updated
        .pointer_mut("/pull_requests/0/reviews")
        .ok_or("reviews")? = json!([
        {"id":"review-1","author":"reviewer","decision":"commented","submitted_at":at}
    ]);
    let report = run_pass_with_planning(
        &h.store,
        at,
        &herdr,
        &[&StubAdapter::ok(serde_json::from_value(updated.clone())?)],
        &quota,
        &dispatcher,
        &policies,
    )?;
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        !state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "pr_comment"),
        "unresolved review comment should not remain pending in state"
    );
    let plan = report.plan.ok_or("plan")?;
    assert!(
        !plan
            .items
            .iter()
            .any(|item| item.reason == Reason::UnresolvedWorkflowStep),
        "unresolved review comment should not linger in plan: {:?}",
        plan.items
    );
    let selected = plan.selected().next().ok_or("next eligible candidate")?;
    assert_eq!(selected.work_id, WORK);
    assert_eq!(report.sent_decisions.len(), 1);
    assert_eq!(
        report.sent_decisions.first().map(DecisionId::as_str),
        Some(selected.id.as_str())
    );
    let replay_at = Timestamp::parse("2026-12-15T14:04:00Z")?;
    let replay = run_pass_with_planning(
        &h.store,
        replay_at,
        &herdr,
        &[&StubAdapter::ok(serde_json::from_value(updated)?)],
        &quota,
        &dispatcher,
        &policies,
    )?;
    let replayed_state = h.store.load_state()?.ok_or("replayed state")?;
    assert!(
        replay.created_decisions.iter().all(|id| {
            replayed_state
                .find_decision(id)
                .is_none_or(|decision| decision.kind().as_str() != "pr_comment")
        }),
        "unresolved review comment should not be recreated on replay"
    );
    assert!(
        !replayed_state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "pr_comment"),
        "unresolved review comment should not remain pending on replay"
    );
    Ok(())
}
