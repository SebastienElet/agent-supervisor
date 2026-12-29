use std::fmt::Write;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, NonEmptyText, Timestamp,
};
use agent_supervisor_runtime::run::{
    AdapterSource, RunError, RunReport, dispatch::WorkflowDispatcher,
};
use agent_supervisor_store::{
    derive_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext,
        PersistedWebhookRoute,
    },
};
use serde_json::{Value, json};

use crate::dispatch::dispatch_support::{
    Commands, Harness, SHA, TestResult,
    harness::{StaticAdapter, run_pass_at},
    now,
};

pub(super) fn configure_review_workflow(
    h: &mut Harness,
    repo_settings: &str,
    profile: Option<&str>,
    active_per_repo: usize,
    new_starts_per_pass: usize,
) -> TestResult {
    let path = h.root.join("config.toml");
    let base = std::fs::read_to_string(&path)?;
    let mut config = format!(
        "{base}\n{repo_settings}\n[caps]\nactive_agents = 1\nactive_per_repo = {active_per_repo}\nnew_starts_per_pass = {new_starts_per_pass}\n"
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
        std::fs::write(h.root.join("prompts/review.md"), "Review head {{pr.head}}")?;
    }
    std::fs::write(path, config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}

pub(super) fn github_source_with_pr(
    h: &Harness,
    pr: Value,
) -> Result<StaticAdapter, Box<dyn std::error::Error>> {
    let mut adapter: AdapterResultInput = serde_json::from_value(serde_json::to_value(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?,
    )?)?;
    adapter.pull_requests = vec![serde_json::from_value(pr)?];
    Ok(StaticAdapter(AdapterResult::new(adapter)?))
}

pub(super) fn offset_ts(minutes: u32) -> Result<Timestamp, Box<dyn std::error::Error>> {
    let hour = 14 + minutes.div_euclid(60);
    let minute = minutes.rem_euclid(60);
    Ok(Timestamp::parse(format!(
        "2026-12-15T{hour:02}:{minute:02}:00Z"
    ))?)
}

pub(super) fn run_review_pass(
    h: &Harness,
    source: &dyn AdapterSource,
    dispatcher: &WorkflowDispatcher<Commands>,
    minutes: u32,
) -> Result<RunReport, RunError> {
    let hour = 14 + minutes.div_euclid(60);
    let minute = minutes.rem_euclid(60);
    let at = Timestamp::parse(format!("2026-12-15T{hour:02}:{minute:02}:00Z"))
        .map_err(RunError::Validation)?;
    run_pass_at(h, at, &dispatcher.commands, &[source], dispatcher)
}

pub(super) fn park_review_decision(
    h: &mut Harness,
    source: &StaticAdapter,
    question: Option<&str>,
    with_human_context: bool,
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
    if with_human_context {
        h.state.set_decision_human_context(
            &id,
            HumanDecisionContext {
                work_id: NonEmptyText::parse(pr.key().to_string())?,
                question: question.map(NonEmptyText::parse).transpose()?,
            },
        )?;
    }
    Ok(id)
}

pub(super) fn finish_session(dispatcher: &WorkflowDispatcher<Commands>, completion: u64) {
    dispatcher.commands.completion.set(Some(completion));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
}

pub(super) fn publish_review_verdict(
    dispatcher: &WorkflowDispatcher<Commands>,
    reviewer: &str,
    submitted_at: &str,
) {
    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[{
        "user": {"id": 101, "login": reviewer},
        "state": "APPROVED",
        "commit_id": SHA,
        "submitted_at": submitted_at,
        "body": ""
    }]]));
}

pub(super) fn prompts_sent(dispatcher: &WorkflowDispatcher<Commands>) -> Vec<String> {
    dispatcher
        .commands
        .calls
        .borrow()
        .iter()
        .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        .filter_map(|(_, args)| args.get(3).cloned())
        .collect()
}
