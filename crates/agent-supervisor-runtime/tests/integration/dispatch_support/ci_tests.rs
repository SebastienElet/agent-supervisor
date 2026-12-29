#[path = "ci_tests/checkout_verification.rs"]
mod checkout_verification;
#[path = "ci_tests/classification_and_heads.rs"]
mod classification_and_heads;
#[path = "ci_tests/dedup_and_limits.rs"]
mod dedup_and_limits;
#[path = "ci_tests/interventions.rs"]
mod interventions;
#[path = "ci_tests/job_logs.rs"]
mod job_logs;
#[path = "ci_tests/superseded_head.rs"]
mod superseded_head;

use std::{cell::RefCell, path::Path, rc::Rc};

use agent_supervisor_domain::{AdapterId, AdapterResult, EventId, NonEmptyText};
use agent_supervisor_runtime::run::{RunError, RunReport, WakeupBatch};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord, MachineState};

use super::{
    dispatch_support::{
        REPO, SHA,
        harness::{EmptyHerdr, StaticAdapter, dispatcher_with, run_pass_at},
        minute_ts,
    },
    *,
};

type RecordingDispatcher = (WorkflowDispatcher<Commands>, Rc<RefCell<Vec<WakeupBatch>>>);

struct RecordingNotifications(Rc<RefCell<Vec<WakeupBatch>>>);

impl WakeupDispatcher for RecordingNotifications {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.0.borrow_mut().push(batch.clone());
        Ok(WakeupOutcome::Sent)
    }
}

fn recording_dispatcher(h: &Harness) -> Result<RecordingDispatcher, Box<dyn std::error::Error>> {
    let notifications = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(RecordingNotifications(Rc::clone(&notifications))),
    };
    Ok((dispatcher, notifications))
}

fn assert_no_checkout_mutation(calls: &[(String, Vec<String>)], label: &str) {
    assert!(
        !calls.iter().any(|(program, args)| {
            (program == "git"
                && args.get(2).is_some_and(|cmd| {
                    matches!(
                        cmd.as_str(),
                        "checkout" | "reset" | "pull" | "clean" | "stash"
                    )
                }))
                || (program == "herdr" && args.get(1).is_some_and(|cmd| cmd == "remove"))
        }),
        "{label}: deferral must preserve local changes"
    );
}

fn configure_fix_ci_workflow(root: &Path) -> TestResult {
    fs::write(
        root.join("prompts/fix_ci.md"),
        "Fix CI on {{repo}} at {{pr.head}}",
    )?;
    fs::write(
        root.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement", "tdd"]
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
next = {{pr_opened = "wait"}}
[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 80
action = "agent"
prompt = "prompts/fix_ci.md"
skills = ["tdd"]
variables = ["repo", "pr.head"]
[workflows.ticket.steps.wait]
on = ["ci_passed"]
priority = 0
action = "wait"
next = {{ci_failed = "fix_ci"}}
[contexts.work]
bots = ["work-bot"]
[contexts.work.repositories."{REPO}"]
forge = "github"
"#
        ),
    )?;
    Ok(())
}

fn pr_adapter_with_head(
    base: &AdapterResult,
    head_sha: &str,
    check_id: &str,
    status: &str,
    conclusion: Option<&str>,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(base)?;
    *value
        .pointer_mut("/tickets/0/has_open_pull_request")
        .ok_or("ticket")? = serde_json::json!(true);
    *value
        .pointer_mut("/pull_requests/0/head_sha")
        .ok_or("head_sha")? = serde_json::json!(head_sha);
    *value
        .pointer_mut("/pull_requests/0/ci_runs")
        .ok_or("ci_runs")? = serde_json::json!([{
        "id": check_id,
        "name": "test",
        "attempt": 1,
        "status": status,
        "conclusion": conclusion,
        "updated_at": "2026-12-15T14:05:00Z"
    }]);
    Ok(serde_json::from_value(value)?)
}

fn initial_github_adapter(h: &Harness) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    Ok(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone())
}

fn run_in_progress_baseline(
    h: &Harness,
    initial_adapter: &AdapterResult,
    dispatcher: &WorkflowDispatcher<Commands>,
) -> TestResult {
    let baseline = StaticAdapter(pr_adapter_with_head(
        initial_adapter,
        SHA,
        "10",
        "in_progress",
        None,
    )?);
    run_pass_at(h, now()?, &dispatcher.commands, &[&baseline], dispatcher)?;
    Ok(())
}

fn run_ci_failure_pass(
    h: &Harness,
    initial_adapter: &AdapterResult,
    dispatcher: &WorkflowDispatcher<Commands>,
    minute: u8,
) -> Result<(Result<RunReport, RunError>, StaticAdapter), Box<dyn std::error::Error>> {
    let failing = StaticAdapter(pr_adapter_with_head(
        initial_adapter,
        SHA,
        "10",
        "completed",
        Some("failure"),
    )?);
    let outcome = run_pass_at(
        h,
        minute_ts(14, minute)?,
        &dispatcher.commands,
        &[&failing],
        dispatcher,
    );
    Ok((outcome, failing))
}

fn insert_pending_intervention(
    h: &Harness,
    id: &str,
    events: Vec<EventId>,
    summary: &str,
    configure: impl FnOnce(&mut MachineState) -> TestResult,
) -> Result<DecisionId, Box<dyn std::error::Error>> {
    let intervention_id = DecisionId::parse(id)?;
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let record = DecisionRecord::new_pending(
        intervention_id.clone(),
        DecisionKind::parse("ci_intervention")?,
        events,
        NonEmptyText::parse(summary)?,
        now()?,
    )?;
    state.insert_pending_decision(record)?;
    configure(&mut state)?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok(intervention_id)
}
