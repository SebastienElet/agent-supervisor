use agent_supervisor_domain::{
    AdapterId, AdapterResult, CommitSha, EventId, Forge, NonEmptyText, PullRequestKey,
    PullRequestNumber, PullRequestState, RepositoryId, Timestamp,
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::run::{
    BlockedConfig, DisabledWakeupDispatcher, RunPassOptions, execute_run_pass,
};
use agent_supervisor_store::{
    planning::DirectReview,
    store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel},
};

use crate::fakes::{StaticHerdr, StubAdapter, StubCodexbar};

use super::{
    fixture::Fixture,
    ports::{PrFixtureSpec, REPO, TestResult, adapter, make_pull_request},
};

pub(super) const PR_AUTHOR: &str = "contributor";

pub(super) fn seed_direct_review(
    fixture: &mut Fixture,
    forge: Forge,
    pr_number: u64,
    reviewer: &str,
    head_sha: CommitSha,
    status: DecisionStatus,
) -> TestResult<(DecisionId, EventId)> {
    let pr = PullRequestKey::new(
        forge,
        RepositoryId::parse(REPO)?,
        PullRequestNumber::new(pr_number)?,
    );
    let event = EventId::PullRequestHead { pr, head_sha };
    let decision_id = DecisionId::parse("review-launch")?;
    let launched_at = Timestamp::parse("2026-01-02T03:00:00Z")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            decision_id.clone(),
            DecisionKind::parse("review_requested")?,
            vec![event.clone()],
            NonEmptyText::parse("Review requested")?,
            launched_at.clone(),
        )?)?;
    fixture.state.mark_decision_sent_via(
        &decision_id,
        launched_at.clone(),
        DeliveryChannel::Direct,
    )?;
    match status {
        DecisionStatus::Sent => {}
        DecisionStatus::Handled => {
            fixture.state.mark_direct_decision_completed(
                &decision_id,
                launched_at,
                NonEmptyText::parse("Review verdict observed on the reviewed head")?,
            )?;
        }
        DecisionStatus::Obsolete => {
            fixture.state.mark_decision_obsolete(
                &decision_id,
                launched_at,
                NonEmptyText::parse("pull request is no longer open")?,
            )?;
        }
        DecisionStatus::Pending | DecisionStatus::Claimed | DecisionStatus::AwaitingHuman => {
            return Err(format!("unsupported test review status: {status:?}").into());
        }
    }
    fixture.state.planning_mut().direct_reviews.insert(
        event.clone(),
        DirectReview {
            reviewer: reviewer.to_owned(),
            attempts: 1,
            step_result: "steps.review.review.result".to_owned(),
            verdict_observed: status == DecisionStatus::Handled,
            recovery_attempts: 0,
            continuation: None,
            stopped: None,
            disposition: None,
        },
    );
    let execution = fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?;
    execution.decision_id = decision_id.to_string();
    execution.expects_pr = false;
    Ok((decision_id, event))
}

pub(super) fn github_adapter_with_pr(
    at: &str,
    state: PullRequestState,
    head: CommitSha,
    author: &str,
) -> TestResult<AdapterResult> {
    let time = Timestamp::parse(at)?;
    let pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Github,
        number: 1,
        title: "Contributor PR",
        destination_branch: Some("main"),
        state,
        is_draft: false,
        head_sha: head,
        author,
        updated_at: time.clone(),
        requested_reviewers: Some(Vec::new()),
        review_viewer: None,
    })?;
    Ok(adapter(AdapterId::Github, time, vec![pr], Vec::new())?)
}

pub(super) fn run_reconcile_only_pass(
    fixture: &mut Fixture,
    at: &str,
    status: AgentStatus,
    completion_seq: Option<u64>,
    adapter_result: AdapterResult,
) -> TestResult {
    let snapshot = Fixture::snapshot_with_seq(status, false, completion_seq)?;
    let adapter_source = StubAdapter::ok(adapter_result);
    let report = execute_run_pass(
        &fixture.store,
        Timestamp::parse(at)?,
        &StaticHerdr::from_snapshot(snapshot),
        &[&adapter_source],
        &StubCodexbar::all_unavailable(),
        &DisabledWakeupDispatcher,
        RunPassOptions {
            planning: &fixture.policy,
            cleanup: None,
            self_update: None,
            policy: &WakeupPolicy::default(),
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
        },
    )?;
    assert!(report.sent_decisions.is_empty());
    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    Ok(())
}

pub(super) fn seed_and_reconcile_merged_review(
    fixture: &mut Fixture,
    reviewer: &str,
    status: AgentStatus,
    completion_seq: Option<u64>,
) -> TestResult<(DecisionId, AdapterResult)> {
    let head = fixture.git.head.clone();
    let (decision_id, _) = seed_direct_review(
        fixture,
        Forge::Github,
        1,
        reviewer,
        head.clone(),
        DecisionStatus::Sent,
    )?;
    fixture.save_and_release()?;

    let merged_adapter = github_adapter_with_pr(
        "2026-01-02T03:05:00Z",
        PullRequestState::Merged,
        head,
        PR_AUTHOR,
    )?;
    run_reconcile_only_pass(
        fixture,
        "2026-01-02T03:05:00Z",
        status,
        completion_seq,
        merged_adapter.clone(),
    )?;
    assert_eq!(
        fixture
            .state
            .find_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok((decision_id, merged_adapter))
}
