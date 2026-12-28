use super::*;
use crate::dispatch::dispatch_support::{REPO, SHA};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, Comment, CommitSha,
    ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_runtime::run::{AdapterSource, RunError, RunPolicies, run_pass_with_sources};
use agent_supervisor_store::store::{DecisionStatus, DeliveryChannel, RunMode, StateStore};
use std::cell::RefCell;

struct PrCommentsSource {
    comments: RefCell<Vec<Comment>>,
}

impl AdapterSource for PrCommentsSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let pr = PullRequest::new(PullRequestInput {
            forge: Forge::Github,
            repository: RepositoryId::parse(REPO).map_err(RunError::Validation)?,
            number: PullRequestNumber::new(7).map_err(RunError::Validation)?,
            title: NonEmptyText::parse("Implement result").map_err(RunError::Validation)?,
            source_branch: None,
            destination_branch: None,
            state: PullRequestState::Open,
            is_draft: false,
            head_sha: CommitSha::parse(SHA).map_err(RunError::Validation)?,
            author: ActorId::parse("work-bot").map_err(RunError::Validation)?,
            updated_at: collected_at.clone(),
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            requested_reviewers: None,
            reviewer_assignments: None,
            review_viewer: None,
            comments: self.comments.borrow().clone(),
            threads: Vec::new(),
            tasks: Vec::new(),
        })
        .map_err(RunError::Validation)?;
        AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at,
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                1,
                Some(4999),
                Some(5000),
                None,
            )
            .map_err(RunError::Validation)?,
            pull_requests: vec![pr],
            tickets: Vec::new(),
            partial_errors: Vec::new(),
        })
        .map_err(RunError::Validation)
    }
}

fn comment(id: &str, at: &str) -> Result<Comment, Box<dyn std::error::Error>> {
    let ts = Timestamp::parse(at)?;
    Ok(Comment::new(
        ExternalId::parse(id)?,
        ActorId::parse("reviewer")?,
        ts.clone(),
        ts,
    )?)
}

fn prompt_count(commands: &Commands) -> usize {
    commands
        .calls
        .borrow()
        .iter()
        .filter(|(program, args)| {
            program == "herdr" && args.get(1).is_some_and(|arg| arg == "prompt")
        })
        .count()
}

fn replay_two_comments(second_minute: u8, increment_completion: bool) -> TestResult {
    let h = Harness::new(false)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let source = PrCommentsSource {
        comments: RefCell::new(Vec::new()),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };

    let mut sent_ids = Vec::new();
    let mut completions = 0_u64;
    let mut prompts_before = 0_usize;

    for minute in (0_u8..=58).step_by(2) {
        let now_str = format!("2026-12-15T14:{minute:02}:00Z");
        if minute == 2 {
            source
                .comments
                .borrow_mut()
                .push(comment("comment-a", &now_str)?);
        }
        if minute == second_minute {
            source
                .comments
                .borrow_mut()
                .push(comment("comment-b", &now_str)?);
        }

        let current_prompts = prompt_count(&dispatcher.commands);
        if current_prompts > prompts_before {
            "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
            if increment_completion {
                completions += 1;
                dispatcher.commands.completion.set(Some(completions));
            }
            prompts_before = current_prompts;
        }

        let reloaded_store = StateStore::new(h.root.join("state"), RunMode::Live);
        let report = run_pass_with_sources(
            &reloaded_store,
            Timestamp::parse(&now_str)?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        sent_ids.extend(report.sent_decisions);
    }

    assert_eq!(
        prompt_count(&dispatcher.commands),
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
    let h = Harness::new(false)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let source = PrCommentsSource {
        comments: RefCell::new(Vec::new()),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };

    let mut sent_ids = Vec::new();
    let mut prompts_before = 0_usize;
    for minute in (0_u8..=58).step_by(2) {
        let now_str = format!("2026-12-15T14:{minute:02}:00Z");
        if minute == 2 {
            source
                .comments
                .borrow_mut()
                .push(comment("comment-only", &now_str)?);
        }
        let current_prompts = prompt_count(&dispatcher.commands);
        if current_prompts > prompts_before {
            "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
            dispatcher.commands.completion.set(Some(1));
            prompts_before = current_prompts;
        }
        let reloaded_store = StateStore::new(h.root.join("state"), RunMode::Live);
        let report = run_pass_with_sources(
            &reloaded_store,
            Timestamp::parse(&now_str)?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        sent_ids.extend(report.sent_decisions);
    }

    assert_eq!(prompt_count(&dispatcher.commands), 1);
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
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let source = PrCommentsSource {
        comments: RefCell::new(Vec::new()),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };

    let run = |minute: u8| {
        let reloaded_store = StateStore::new(h.root.join("state"), RunMode::Live);
        run_pass_with_sources(
            &reloaded_store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                .map_err(RunError::Validation)?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )
    };

    run(0)?;
    source
        .comments
        .borrow_mut()
        .push(comment("comment-uncertain", "2026-12-15T14:02:00Z")?);
    dispatcher.commands.start_effective.set(false);
    assert!(run(2).is_err());
    assert_eq!(prompt_count(&dispatcher.commands), 1);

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
        let report = run(minute)?;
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
    assert_eq!(prompt_count(&dispatcher.commands), 1);
    Ok(())
}
