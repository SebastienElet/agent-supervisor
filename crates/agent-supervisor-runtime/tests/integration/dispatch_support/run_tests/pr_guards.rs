use std::fmt::Write;

use super::*;
use crate::dispatch::dispatch_support::{REPO, SHA};
use agent_supervisor_domain::{AdapterResultInput, NonEmptyText};
use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_runtime::run::RunReport;
use agent_supervisor_store::{
    derive_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext,
        PersistedWebhookRoute,
    },
};
use serde_json::json;

const CI_SCOPE: &str = r#"
exclude_destination_branches = ["main", "staging"]
ci_fix_only_own_pull_requests = true
exclude_ci_check_keys = ["advisory"]
"#;

fn configure(h: &mut Harness, repo_settings: &str, profile: Option<&str>) -> TestResult {
    let path = h.root.join("config.toml");
    let base = fs::read_to_string(&path)?;
    let mut config = format!(
        "{base}\n{repo_settings}\n[caps]\nactive_agents = 1\nactive_per_repo = 2\nnew_starts_per_pass = 2\n"
    );
    if let Some(harness) = profile {
        write!(
            config,
            r#"
[profiles.reviewer]
harness = "{harness}"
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
    }
    fs::write(path, config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    h.state.planning_mut().reservations.clear();
    Ok(())
}

fn source(
    h: &Harness,
    destination: Option<&str>,
    author: &str,
    check: Option<&str>,
    review_requested: bool,
) -> Result<Source, Box<dyn std::error::Error>> {
    let mut adapter: AdapterResultInput = serde_json::from_value(serde_json::to_value(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?,
    )?)?;
    let ci_runs = check.map_or_else(Vec::new, |key| vec![
        json!({"id":"10","name":key,"attempt":1,"status":"completed","conclusion":"failure","updated_at":null}),
    ]);
    adapter.pull_requests = vec![serde_json::from_value(json!({
        "forge":"github", "repository":REPO, "number":7, "title":"Improve behavior",
        "state":"open", "is_draft":false, "head_sha":SHA, "author":author,
        "destination_branch":destination, "updated_at":now()?.as_str(),
        "ci_runs":ci_runs, "reviews":[], "comments":[], "threads":[], "tasks":[],
        "requested_reviewers": if review_requested { vec!["work-bot"] } else { vec![] },
    }))?];
    Ok(Source(AdapterResult::new(adapter)?))
}

fn save(h: &Harness) -> TestResult {
    let lock = h.lock()?;
    lock.save_state(&h.state)?;
    lock.release()?;
    Ok(())
}

fn run(
    h: &Harness,
    source: &Source,
    dispatcher: &WorkflowDispatcher<Commands>,
    minute: u8,
) -> Result<RunReport, RunError> {
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z")).map_err(RunError::Validation)?,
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

fn park_review(
    h: &mut Harness,
    source: &Source,
    question: Option<&str>,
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
    h.state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(pr.key().to_string())?,
            question: question.map(NonEmptyText::parse).transpose()?,
        },
    )?;
    Ok(id)
}

#[test]
fn parked_review_uses_configured_profile_and_priority_then_archives_the_head() -> TestResult {
    for profile in ["codex", "claude"] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", Some(profile))?;
        let requested_source = source(&h, Some("develop"), "contributor", None, true)?;
        let id = park_review(&mut h, &requested_source, None)?;
        save(&h)?;
        let dispatcher = dispatcher(&h)?;
        dispatcher.commands.has_agent.set(false);
        let report = run(&h, &requested_source, &dispatcher, 12)?;
        assert_eq!(report.sent_decisions, std::slice::from_ref(&id));
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(
            plan.selected()
                .next()
                .and_then(|candidate| candidate.step_score),
            Some(100)
        );
        assert!(
            plan.items
                .iter()
                .any(|item| item.candidate.kind == CandidateKind::Issue
                    && item.reason == Reason::ActiveCapacity)
        );
        assert!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.windows(2).any(|words| words == ["--kind", profile]))
        );
        let state = h.store.load_state()?.ok_or("state")?;
        let decision = state.active_decision(&id).ok_or("review")?;
        assert_eq!(decision.delivery_channel(), Some(DeliveryChannel::Direct));
        assert!(decision.webhook_route().is_none());

        dispatcher.commands.completion.set(Some(1));
        "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
        run(&h, &requested_source, &dispatcher, 14)?;
        publish_review(&dispatcher);
        let source_without_request = source(&h, Some("develop"), "contributor", None, false)?;
        run(&h, &source_without_request, &dispatcher, 20)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state.find_decision(&id).ok_or("review history")?.status(),
            DecisionStatus::Handled
        );
        let report = run(&h, &requested_source, &dispatcher, 22)?;
        assert!(
            !report
                .plan
                .ok_or("planned again")?
                .items
                .iter()
                .any(|item| item.candidate.kind == CandidateKind::Review)
        );
        assert_eq!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .filter(|(_, args)| {
                    args.get(1).is_some_and(|arg| arg == "prompt")
                        && args.iter().any(|arg| arg.contains("Review head"))
                })
                .count(),
            1
        );
    }
    Ok(())
}

fn publish_review(dispatcher: &WorkflowDispatcher<Commands>) {
    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[{
        "user": {"id": 101, "login": "work-bot"},
        "state": "APPROVED",
        "commit_id": SHA,
        "submitted_at": "2026-12-15T14:13:00Z",
        "body": ""
    }]]));
}

fn finish_session(dispatcher: &WorkflowDispatcher<Commands>, completion: u64) {
    dispatcher.commands.completion.set(Some(completion));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
}

#[test]
fn direct_review_without_published_verdict_is_not_completed() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let source = source(&h, Some("develop"), "contributor", None, true)?;
    let id = park_review(&mut h, &source, None)?;
    save(&h)?;
    let dispatcher = dispatcher(&h)?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run(&h, &source, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&id)
    );

    finish_session(&dispatcher, 1);
    let stopped = run(&h, &source, &dispatcher, 14)?;
    assert_eq!(stopped.plan.ok_or("plan")?.capacity.active.used, 1);
    *dispatcher.commands.review_lookup.borrow_mut() = Err("fixture forge unavailable".into());
    let confirmed = run(&h, &source, &dispatcher, 20)?;
    assert!(confirmed.sent_decisions.is_empty());
    assert_eq!(confirmed.plan.ok_or("plan")?.capacity.active.used, 0);
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .active_decision(&id)
            .ok_or("unresolved review")?
            .status(),
        DecisionStatus::Sent
    );
    assert!(
        state
            .planning()
            .step_results
            .values()
            .all(|results| { !results.contains_key("steps.ticket.review.result") })
    );

    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[]]));
    assert_eq!(
        run(&h, &source, &dispatcher, 22)?.sent_decisions,
        std::slice::from_ref(&id)
    );
    finish_session(&dispatcher, 2);
    run(&h, &source, &dispatcher, 24)?;
    let report = run(&h, &source, &dispatcher, 30)?;
    assert!(report.sent_decisions.is_empty());
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.id == id.as_str()
                && item.reason == Reason::ReviewVerdictHuman)
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.active_decision(&id).ok_or("review")?.status(),
        DecisionStatus::AwaitingHuman
    );
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("attempt budget")?
            .attempts,
        2
    );
    assert!(run(&h, &source, &dispatcher, 32)?.sent_decisions.is_empty());

    publish_review(&dispatcher);
    assert!(run(&h, &source, &dispatcher, 34)?.sent_decisions.is_empty());
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.find_decision(&id).ok_or("published review")?.status(),
        DecisionStatus::Handled
    );
    Ok(())
}

#[test]
fn previous_direct_review_completion_is_reconciled_after_reload() -> TestResult {
    for published in [false, true] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", Some("codex"))?;
        let source = source(&h, Some("develop"), "contributor", None, true)?;
        let pr = source.0.pull_requests().first().ok_or("pull request")?;
        let kind = DecisionKind::parse("review_requested")?;
        let event = pr.head_event_id();
        let id = derive_decision_id(&kind, std::slice::from_ref(&event))?;
        h.state
            .insert_pending_decision(DecisionRecord::new_pending(
                id.clone(),
                kind,
                vec![event],
                NonEmptyText::parse("Review requested")?,
                now()?,
            )?)?;
        h.state.mark_direct_decision_completed(
            &id,
            now()?,
            NonEmptyText::parse("Workflow step completed")?,
        )?;
        let work = format!("pr:{}", pr.key());
        let step = "steps.ticket.review.result";
        h.state
            .planning_mut()
            .step_results
            .entry(work.clone())
            .or_default()
            .insert(step.to_owned(), "completed".to_owned());
        save(&h)?;
        let dispatcher = dispatcher(&h)?;
        dispatcher.commands.has_agent.set(false);
        if published {
            publish_review(&dispatcher);
        }

        let report = run(&h, &source, &dispatcher, 12)?;
        let state = h.store.load_state()?.ok_or("state")?;
        let results = state
            .planning()
            .step_results
            .get(&work)
            .ok_or("review step results")?;
        if published {
            assert!(!report.sent_decisions.iter().any(|sent| {
                state
                    .find_decision(sent)
                    .is_some_and(|decision| decision.kind().as_str() == "review_requested")
            }));
            assert_eq!(results.get(step).map(String::as_str), Some("completed"));
        } else {
            assert_eq!(report.sent_decisions.len(), 1);
            assert_ne!(report.sent_decisions.first(), Some(&id));
            assert!(!results.contains_key(step));
            assert_eq!(
                state
                    .planning()
                    .direct_reviews
                    .values()
                    .next()
                    .ok_or("attempt budget")?
                    .attempts,
                2
            );
        }
        assert!(run(&h, &source, &dispatcher, 14)?.sent_decisions.is_empty());
    }
    Ok(())
}

#[test]
fn parked_review_only_resumes_with_a_current_request_and_without_question() -> TestResult {
    for (profile, question, requested, status) in [
        (None, None, true, DecisionStatus::AwaitingHuman),
        (
            Some("codex"),
            Some("Which behavior is intended?"),
            true,
            DecisionStatus::AwaitingHuman,
        ),
        (Some("codex"), None, false, DecisionStatus::Obsolete),
    ] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", profile)?;
        let source = source(&h, Some("develop"), "contributor", None, requested)?;
        let id = park_review(&mut h, &source, question)?;
        save(&h)?;
        let report = run(&h, &source, &dispatcher(&h)?, 12)?;
        assert!(!report.sent_decisions.contains(&id));
        let state = h.store.load_state()?.ok_or("state")?;
        let review = state.find_decision(&id).ok_or("parked review")?;
        assert_eq!(review.status(), status);
        assert_eq!(
            review
                .human_context()
                .and_then(|context| context.question.as_ref())
                .map(NonEmptyText::as_str),
            question
        );
    }
    Ok(())
}

#[test]
fn configured_review_engine_keeps_parked_requests_out_of_direct_dispatch() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let path = h.root.join("config.toml");
    let config = fs::read_to_string(&path)?
        .replace(
            "[workflows.ticket.steps.review]",
            "[workflows.review.steps.review]",
        )
        .replace(
            r#"workflows = ["ticket"]"#,
            r#"workflows = ["ticket", "review"]"#,
        );
    fs::write(
        path,
        format!(
            r#"{config}
[contexts.work.repositories."{REPO}".bots.work-bot.review]
workflow = "review"
reviewer = "work-bot"
checkout = "/tmp/review-checkout"
agent_home = "/tmp/review-agent"
tests = ["cargo", "test"]
"#
        ),
    )?;
    h.config()?.configure_policy(&mut h.policy)?;
    let source = source(&h, Some("develop"), "contributor", None, true)?;
    let id = park_review(&mut h, &source, None)?;
    save(&h)?;
    let report = run(&h, &source, &dispatcher(&h)?, 12)?;
    assert!(!report.sent_decisions.contains(&id));
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.active_decision(&id).ok_or("parked review")?.status(),
        DecisionStatus::AwaitingHuman
    );
    Ok(())
}

#[test]
fn configured_review_engine_spawns_detached_worker_with_idempotency_guard() -> TestResult {
    use agent_supervisor_config::{Permission, WorkflowForge};
    use agent_supervisor_forge::Target;
    use agent_supervisor_runtime::review::{
        Progress, ReviewLockAcquisition, review_key, try_acquire_review_lock,
    };

    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let path = h.root.join("config.toml");
    let config = fs::read_to_string(&path)?
        .replace(
            "[workflows.ticket.steps.review]",
            "[workflows.review.steps.review]",
        )
        .replace(
            r#"workflows = ["ticket"]"#,
            r#"workflows = ["ticket", "review"]"#,
        );
    fs::write(
        path,
        format!(
            r#"{config}
[contexts.work.repositories."{REPO}".bots.work-bot.review]
workflow = "review"
reviewer = "work-bot"
checkout = "/tmp/review-checkout"
agent_home = "/tmp/review-agent"
tests = ["cargo", "test"]
"#
        ),
    )?;
    h.config()?.configure_policy(&mut h.policy)?;
    let source = source(&h, Some("develop"), "contributor", None, true)?;
    save(&h)?;

    let disp = dispatcher(&h)?;
    let first = run(&h, &source, &disp, 12)?;
    assert!(first.sent_decisions.is_empty());
    let detached = disp.commands.detached_calls.borrow().clone();
    assert_eq!(detached.len(), 1, "expected one detached review spawn");
    let (_, args) = detached.first().ok_or("detached args")?;
    assert_eq!(args.first().map(String::as_str), Some("review"));
    assert!(args.windows(2).any(|pair| pair == ["--repo", REPO]));
    assert!(args.windows(2).any(|pair| pair == ["--pr", "7"]));
    assert!(args.windows(2).any(|pair| pair == ["--context", "work"]));
    assert!(args.windows(2).any(|pair| pair == ["--bot", "work-bot"]));

    let target = Target {
        context: "work".to_owned(),
        forge: WorkflowForge::Github,
        repository: REPO.to_owned(),
        number: 7,
        bot: "work-bot".to_owned(),
    };
    let ReviewLockAcquisition::Acquired(review_lock) =
        try_acquire_review_lock(h.store.paths(), &target)?
    else {
        return Err("expected to acquire review lock for idempotency test".into());
    };
    let second_disp = dispatcher(&h)?;
    let second = run(&h, &source, &second_disp, 14)?;
    review_lock.release()?;
    assert!(second.sent_decisions.is_empty());
    assert!(
        second_disp.commands.detached_calls.borrow().is_empty(),
        "idempotency guard must prevent duplicate review spawns while review lock is held"
    );

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.planning_mut().reviews.insert(
        review_key(&target),
        Progress {
            started: true,
            evaluation: None,
            completed: vec![Permission::Publish, Permission::Approve, Permission::Merge],
            intent: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;

    let third_disp = dispatcher(&h)?;
    let third = run(&h, &source, &third_disp, 16)?;
    assert_eq!(third.sent_decisions.len(), 1);
    assert!(
        third_disp.commands.detached_calls.borrow().is_empty(),
        "already merged review must mark decision sent without spawning a worker"
    );
    Ok(())
}

#[test]
fn excluded_or_missing_review_destination_leaves_the_slot_to_the_ticket() -> TestResult {
    for destination in [Some("staging"), None] {
        let mut h = Harness::new(false)?;
        configure(
            &mut h,
            r#"exclude_destination_branches = ["staging"]"#,
            Some("codex"),
        )?;
        let source = source(&h, destination, "contributor", None, true)?;
        save(&h)?;
        let report = run(&h, &source, &dispatcher(&h)?, 12)?;
        let plan = report.plan.ok_or("plan")?;
        assert!(
            plan.items
                .iter()
                .any(|item| item.candidate.kind == CandidateKind::Review
                    && item.reason != Reason::Selected)
        );
        assert_eq!(
            plan.selected().next().map(|candidate| candidate.kind),
            Some(CandidateKind::Issue)
        );
        assert_eq!(report.sent_decisions.len(), 1);
    }
    Ok(())
}

#[test]
fn ci_scope_refuses_in_planning_without_spending_an_attempt_or_slot() -> TestResult {
    for (destination, author, key) in [
        (Some("develop"), "contributor", "test"),
        (Some("develop"), "work-bot", "advisory"),
        (Some("main"), "work-bot", "test"),
        (None, "work-bot", "test"),
    ] {
        let mut h = Harness::new(true)?;
        configure(&mut h, CI_SCOPE, None)?;
        let source = source(&h, destination, author, Some(key), false)?;
        save(&h)?;
        let dispatcher = dispatcher(&h)?;
        let report = run(&h, &source, &dispatcher, 12)?;
        let plan = report.plan.ok_or("plan")?;
        assert!(
            plan.items
                .iter()
                .any(|item| item.candidate.kind == CandidateKind::CiFix
                    && item.reason != Reason::Selected)
        );
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(state.planning().ci_attempts.is_empty());
        assert!(state.planning().ci_failures.is_empty());
        assert_eq!(
            plan.selected().next().map(|candidate| candidate.kind),
            Some(CandidateKind::Issue)
        );
        assert_eq!(report.sent_decisions.len(), 1);
        assert!(
            !dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(program, args)| {
                    program == "gh"
                        && matches!(args.first().map(String::as_str), Some("pr" | "api"))
                        && args.get(1).is_none_or(|arg| arg != "list")
                })
        );
    }
    Ok(())
}

#[test]
fn ci_scope_checks_live_destination_author_and_stable_key_before_submission() -> TestResult {
    for (destination, author, key, sent) in [
        (Some("main"), Some("work-bot"), Some("test"), false),
        (None, Some("work-bot"), Some("test"), false),
        (Some("develop"), Some("contributor"), Some("test"), false),
        (Some("develop"), None, Some("test"), false),
        (Some("develop"), Some("work-bot"), Some("advisory"), false),
        (Some("develop"), Some("work-bot"), None, false),
        (Some("develop"), Some("WORK-BOT"), Some("test"), true),
    ] {
        let mut h = Harness::new(true)?;
        configure(&mut h, CI_SCOPE, None)?;
        let source = source(&h, Some("develop"), "work-bot", Some("test"), false)?;
        save(&h)?;
        let dispatcher = dispatcher(&h)?;
        dispatcher
            .commands
            .pr_targets
            .borrow_mut()
            .extend([(Some("develop"), Some("work-bot")), (destination, author)]);
        dispatcher
            .commands
            .check_keys
            .borrow_mut()
            .extend([Some("test"), key]);
        let report = run(&h, &source, &dispatcher, 12)?;
        assert!(
            report
                .plan
                .ok_or("plan")?
                .selected()
                .any(|candidate| candidate.kind == CandidateKind::CiFix)
        );
        assert_eq!(!report.sent_decisions.is_empty(), sent);
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state.planning().ci_attempts.values().copied().sum::<u8>(),
            u8::from(sent)
        );
        assert_eq!(state.planning().ci_failures.len(), usize::from(sent));
        assert_eq!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt")),
            sent
        );
    }
    Ok(())
}
