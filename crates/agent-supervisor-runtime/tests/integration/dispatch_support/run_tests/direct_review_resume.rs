use std::fmt::Write;

use super::*;
use crate::dispatch::dispatch_support::{REPO, SHA};
use agent_supervisor_domain::{AdapterResultInput, NonEmptyText};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::{control, run::RunReport};
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, PersistedWebhookRoute},
};
use serde_json::json;

const SHA_NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn configure(h: &mut Harness, reviewer: &str) -> TestResult {
    let path = h.root.join("config.toml");
    let base = fs::read_to_string(&path)?;
    let base = base.replace("user = \"work-bot\"", &format!("user = \"{reviewer}\""));
    let base = base.replace("bot = \"work-bot\"", &format!("bot = \"{reviewer}\""));
    let mut config = format!(
        "{base}\n[caps]\nactive_agents = 1\nactive_per_repo = 2\nnew_starts_per_pass = 2\n"
    );
    write!(
        config,
        r#"
[profiles.reviewer]
harness = "codex"
provider_pool = "codex"

[workflows.ticket.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
profile = "reviewer"
prompt = "prompts/review.md"
variables = ["pr.head"]
required_variables = ["pr.head"]
"#
    )?;
    fs::write(h.root.join("prompts/review.md"), "Review head {{pr.head}}")?;
    fs::write(path, config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}

fn set_reviewer(
    h: &mut Harness,
    reviewer: &str,
) -> Result<agent_supervisor_runtime::run::dispatch::DispatchConfig, Box<dyn std::error::Error>> {
    let path = h.root.join("config.toml");
    let updated = fs::read_to_string(&path)?.replace("work-bot", reviewer);
    fs::write(path, updated)?;
    let mut config = h.config()?;
    for entry in config.repositories.values_mut() {
        entry.bot = Some(reviewer.to_owned());
        entry.user = Some(reviewer.to_owned());
    }
    for rule in h.policy.repositories.values_mut() {
        rule.user = Some(reviewer.to_owned());
    }
    config.configure_policy(&mut h.policy)?;
    Ok(config)
}

fn source_with_options(
    h: &Harness,
    head_sha: &str,
    requested_reviewers: &[&str],
    comment_authors: &[&str],
) -> Result<Source, Box<dyn std::error::Error>> {
    let mut adapter: AdapterResultInput = serde_json::from_value(serde_json::to_value(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?,
    )?)?;
    let comment_values: Vec<_> = comment_authors
        .iter()
        .enumerate()
        .map(|(idx, author)| {
            json!({
                "id": format!("comment-{}", idx + 1),
                "author": author,
                "created_at": "2026-12-15T14:25:00Z",
                "updated_at": "2026-12-15T14:25:00Z"
            })
        })
        .collect();
    adapter.pull_requests = vec![serde_json::from_value(json!({
        "forge":"github", "repository":REPO, "number":7, "title":"Improve behavior",
        "state":"open", "is_draft":false, "head_sha":head_sha, "author":"contributor",
        "destination_branch":"develop", "updated_at":now()?.as_str(),
        "ci_runs":[], "reviews":[], "comments":comment_values, "threads":[], "tasks":[],
        "requested_reviewers": requested_reviewers,
    }))?];
    Ok(Source(AdapterResult::new(adapter)?))
}

fn save(h: &Harness) -> TestResult {
    let lock = h.lock()?;
    lock.save_state(&h.state)?;
    lock.release()?;
    Ok(())
}

fn ts(minutes: u32) -> Result<Timestamp, Box<dyn std::error::Error>> {
    let hour = 14 + minutes.div_euclid(60);
    let minute = minutes.rem_euclid(60);
    Ok(Timestamp::parse(format!(
        "2026-12-15T{hour:02}:{minute:02}:00Z"
    ))?)
}

fn run(
    h: &Harness,
    source: &Source,
    dispatcher: &WorkflowDispatcher<Commands>,
    minutes: u32,
) -> Result<RunReport, RunError> {
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let hour = 14 + minutes.div_euclid(60);
    let minute = minutes.rem_euclid(60);
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(format!("2026-12-15T{hour:02}:{minute:02}:00Z"))
            .map_err(RunError::Validation)?,
        &dispatcher.commands,
        &[source],
        &Quota,
        dispatcher,
        &policies,
    )
}

fn dispatcher(h: &Harness) -> Result<WorkflowDispatcher<Commands>, Box<dyn std::error::Error>> {
    Ok(WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    })
}

fn park_initial_review(
    h: &mut Harness,
    source: &Source,
) -> Result<DecisionId, Box<dyn std::error::Error>> {
    let pr = source.0.pull_requests().first().ok_or("pull request")?;
    let events = vec![pr.head_event_id()];
    let kind = DecisionKind::parse("review_requested")?;
    let id = derive_decision_id(&kind, &events)?;
    let mut decision = DecisionRecord::new_pending(
        id.clone(),
        kind,
        events,
        NonEmptyText::parse("Review requested")?,
        now()?,
    )?;
    decision.record_webhook_route(PersistedWebhookRoute::Named {
        context: NonEmptyText::parse("work")?,
        destination: NonEmptyText::parse("reviewer")?,
    })?;
    h.state.insert_pending_decision(decision)?;
    h.state
        .mark_decision_sent_via(&id, now()?, DeliveryChannel::Webhook)?;
    h.state.await_decision_human(
        &id,
        now()?,
        NonEmptyText::parse("Waiting for acknowledgement")?,
    )?;
    Ok(id)
}

fn finish_session(dispatcher: &WorkflowDispatcher<Commands>, completion: u64) {
    dispatcher.commands.completion.set(Some(completion));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
}

fn publish_review(dispatcher: &WorkflowDispatcher<Commands>, reviewer: &str) {
    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[{
        "user": {"id": 101, "login": reviewer},
        "state": "APPROVED",
        "commit_id": SHA,
        "submitted_at": "2026-12-15T14:40:00Z",
        "body": ""
    }]]));
}

fn prompts_sent(dispatcher: &WorkflowDispatcher<Commands>) -> Vec<String> {
    dispatcher
        .commands
        .calls
        .borrow()
        .iter()
        .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        .filter_map(|(_, args)| args.get(3).cloned())
        .collect()
}

fn reach_question_at_attempt_limit(
    h: &mut Harness,
    source: &Source,
) -> Result<(DecisionId, WorkflowDispatcher<Commands>), Box<dyn std::error::Error>> {
    let id = park_initial_review(h, source)?;
    save(h)?;
    let disp = dispatcher(h)?;
    disp.commands.has_agent.set(false);

    assert_eq!(run(h, source, &disp, 10)?.sent_decisions, vec![id.clone()]);
    finish_session(&disp, 1);
    run(h, source, &disp, 12)?;
    let requeued = run(h, source, &disp, 22)?;
    assert_eq!(requeued.sent_decisions, vec![id.clone()]);

    disp.commands
        .pane_output
        .set(Some("• Should the report use label A or label B?"));
    finish_session(&disp, 2);
    run(h, source, &disp, 24)?;
    let parked = run(h, source, &disp, 32)?;
    assert!(parked.sent_decisions.is_empty());
    let state = h.store.load_state()?.ok_or("state")?;
    let decision = state.active_decision(&id).ok_or("parked review")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(
        decision
            .human_context()
            .and_then(|ctx| ctx.question.as_ref())
            .map(NonEmptyText::as_str),
        Some("Should the report use label A or label B?")
    );
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        2
    );
    assert_eq!(prompts_sent(&disp).len(), 2);
    Ok((id, disp))
}

#[test]
fn question_after_final_attempt_resumes_once_with_answer_and_reconciles_verdict() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h, "work-bot")?;
    let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
    let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;

    let commented_source = source_with_options(&h, SHA, &["work-bot"], &["operator"])?;
    let after_comment = run(&h, &commented_source, &disp, 34)?;
    assert!(after_comment.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 2);

    let answer = NonEmptyText::parse("Use label A (PR #7 comment #42)")?;
    control::continue_direct_review(&h.store, &id, &answer, &ts(35)?)?;
    control::continue_direct_review(&h.store, &id, &answer, &ts(36)?)?;

    let other_answer = NonEmptyText::parse("Use label B instead")?;
    assert!(control::continue_direct_review(&h.store, &id, &other_answer, &ts(36)?).is_err());

    disp.commands.pane_output.set(None);
    let resumed = run(&h, &commented_source, &disp, 42)?;
    assert_eq!(resumed.sent_decisions.len(), 1);
    let continuation_id = resumed
        .sent_decisions
        .first()
        .cloned()
        .ok_or("continuation decision id")?;
    assert_ne!(continuation_id, id);

    let prompts = prompts_sent(&disp);
    assert_eq!(prompts.len(), 3);
    let resumed_prompt = prompts.last().ok_or("resumed prompt")?;
    assert!(resumed_prompt.contains("Review head"));
    assert!(resumed_prompt.contains("Use label A (PR #7 comment #42)"));
    assert!(resumed_prompt.contains("does not grant approval or merge authority"));

    let state = h.store.load_state()?.ok_or("state")?;
    let review = state
        .planning()
        .direct_reviews
        .values()
        .next()
        .ok_or("direct review")?;
    assert_eq!(review.attempts, 3);
    assert!(!review.verdict_observed);
    assert!(
        review
            .continuation
            .as_ref()
            .is_some_and(|continuation| continuation.consumed
                && continuation.decision_id == continuation_id
                && continuation.answer == answer)
    );

    control::continue_direct_review(&h.store, &id, &answer, &ts(43)?)?;
    let still_running = run(&h, &commented_source, &disp, 44)?;
    assert!(still_running.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 3);

    finish_session(&disp, 3);
    run(&h, &commented_source, &disp, 46)?;
    publish_review(&disp, "work-bot");
    let source_after_verdict = source_with_options(&h, SHA, &[], &["operator"])?;
    let reconciled = run(&h, &source_after_verdict, &disp, 54)?;
    assert!(reconciled.sent_decisions.is_empty());

    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .find_decision(&continuation_id)
            .ok_or("handled continuation")?
            .status(),
        DecisionStatus::Handled
    );
    assert!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .verdict_observed
    );
    assert_eq!(
        state
            .planning()
            .step_results
            .values()
            .find_map(|results| results.get("steps.ticket.review.result"))
            .map(String::as_str),
        Some("completed")
    );
    assert!(
        run(&h, &commented_source, &disp, 66)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(prompts_sent(&disp).len(), 3);
    Ok(())
}

#[test]
fn resumed_turn_without_verdict_stays_visibly_incomplete_and_bounded() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h, "work-bot")?;
    let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
    let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;

    let answer = NonEmptyText::parse("Use label A")?;
    control::continue_direct_review(&h.store, &id, &answer, &ts(34)?)?;
    disp.commands.pane_output.set(None);

    let resumed = run(&h, &source, &disp, 42)?;
    let continuation_id = resumed
        .sent_decisions
        .first()
        .cloned()
        .ok_or("continuation decision")?;
    assert_eq!(prompts_sent(&disp).len(), 3);

    finish_session(&disp, 3);
    run(&h, &source, &disp, 44)?;
    let incomplete = run(&h, &source, &disp, 52)?;
    assert!(incomplete.sent_decisions.is_empty());
    let plan = incomplete.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(plan.items.iter().any(|item| {
        item.candidate.id == continuation_id.as_str() && item.reason == Reason::ReviewVerdictHuman
    }));

    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .active_decision(&continuation_id)
            .ok_or("incomplete continuation")?
            .status(),
        DecisionStatus::AwaitingHuman
    );
    assert!(
        !state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .verdict_observed
    );
    assert!(
        state
            .planning()
            .step_results
            .values()
            .all(|results| !results.contains_key("steps.ticket.review.result"))
    );

    assert!(run(&h, &source, &disp, 64)?.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 3);
    assert!(
        control::continue_direct_review(&h.store, &continuation_id, &answer, &ts(65)?).is_err()
    );
    Ok(())
}

#[test]
fn stale_head_changed_reviewer_and_existing_verdict_reconcile_before_launch() -> TestResult {
    {
        let mut h = Harness::new(false)?;
        configure(&mut h, "work-bot")?;
        let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
        let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
        let answer = NonEmptyText::parse("Use label A")?;
        control::continue_direct_review(&h.store, &id, &answer, &ts(34)?)?;
        disp.commands.pane_output.set(None);

        let moved_head_source = source_with_options(&h, SHA_NEXT, &["work-bot"], &[])?;
        *disp.commands.pr_head.borrow_mut() = SHA_NEXT.to_owned();
        *disp.commands.local_head.borrow_mut() = Ok(SHA_NEXT.to_owned());
        let report = run(&h, &moved_head_source, &disp, 42)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state
                .find_decision(&id)
                .ok_or("old head decision")?
                .status(),
            DecisionStatus::Obsolete
        );
        assert!(
            !prompts_sent(&disp)
                .iter()
                .any(|prompt| prompt.contains("Use label A")),
            "stale head continuation must never be prompted"
        );
        assert!(
            !report
                .sent_decisions
                .iter()
                .any(|sent| sent.as_str().starts_with("review-continue-"))
        );
        assert!(!h.store.paths().review_continuation_path(&id).exists());
    }

    {
        let mut h = Harness::new(false)?;
        configure(&mut h, "work-bot")?;
        let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
        let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
        let answer = NonEmptyText::parse("Use label A")?;
        control::continue_direct_review(&h.store, &id, &answer, &ts(34)?)?;
        disp.commands.pane_output.set(None);

        let changed_config = set_reviewer(&mut h, "other-bot")?;
        let changed_reviewer_source = source_with_options(&h, SHA, &["other-bot"], &[])?;
        let disp = WorkflowDispatcher {
            config: changed_config,
            commands: disp.commands,
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        let report = run(&h, &changed_reviewer_source, &disp, 42)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 2);
        let state = h.store.load_state()?.ok_or("state")?;
        let active_review = state
            .decisions()
            .iter()
            .find(|d| d.kind().as_str() == "review_requested")
            .ok_or("parked review")?;
        assert_eq!(active_review.status(), DecisionStatus::AwaitingHuman);
        assert!(
            active_review
                .transitions()
                .last()
                .and_then(|t| t.reason())
                .is_some_and(|r| r.as_str().contains("reviewing account changed"))
        );
    }

    {
        let mut h = Harness::new(false)?;
        configure(&mut h, "work-bot")?;
        let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
        let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
        let answer = NonEmptyText::parse("Use label A")?;
        control::continue_direct_review(&h.store, &id, &answer, &ts(34)?)?;
        disp.commands.pane_output.set(None);

        publish_review(&disp, "work-bot");
        let cleared_request_source = source_with_options(&h, SHA, &[], &[])?;
        let report = run(&h, &cleared_request_source, &disp, 42)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 2);
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(
            state
                .planning()
                .direct_reviews
                .values()
                .next()
                .ok_or("direct review")?
                .verdict_observed
        );
        assert!(
            state
                .history()
                .iter()
                .any(|d| d.id().as_str().starts_with("review-continue-")
                    && d.status() == DecisionStatus::Handled)
        );
    }

    Ok(())
}

#[test]
fn plain_relaunch_does_not_bypass_exhausted_direct_review_limit_and_question_decision_target_works()
-> TestResult {
    {
        let mut h = Harness::new(false)?;
        configure(&mut h, "work-bot")?;
        let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
        let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
        control::relaunch(&h.store, &id, &ts(34)?)?;
        disp.commands.pane_output.set(None);
        let report = run(&h, &source, &disp, 42)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 2);
    }

    {
        let mut h = Harness::new(false)?;
        configure(&mut h, "work-bot")?;
        let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
        let (review_id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
        let state = h.store.load_state()?.ok_or("state")?;
        let question_id = state
            .decisions()
            .iter()
            .find(|d| d.kind().as_str() == "agent_question")
            .ok_or("surfaced agent_question")?
            .id()
            .clone();
        let hostile_answer = NonEmptyText::parse("```` Use label A ```")?;
        control::continue_direct_review(&h.store, &question_id, &hostile_answer, &ts(34)?)?;
        control::continue_direct_review(&h.store, &review_id, &hostile_answer, &ts(35)?)?;

        disp.commands.pane_output.set(None);
        let resumed = run(&h, &source, &disp, 42)?;
        assert_eq!(resumed.sent_decisions.len(), 1);
        let prompts = prompts_sent(&disp);
        assert_eq!(prompts.len(), 3);
        let last_prompt = prompts.last().ok_or("prompt")?;
        assert!(last_prompt.contains("`````text\n```` Use label A ```\n`````"));

        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state
                .find_decision(&question_id)
                .ok_or("question archived")?
                .status(),
            DecisionStatus::Obsolete
        );
    }
    Ok(())
}
