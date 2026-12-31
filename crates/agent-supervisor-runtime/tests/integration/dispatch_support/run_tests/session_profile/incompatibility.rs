use agent_supervisor_domain::{NonEmptyText, RepositoryId};
use agent_supervisor_planning::Reason;
use agent_supervisor_store::{
    derive_decision_id,
    planning::Execution,
    store::{DecisionKind, DecisionRecord, DecisionStatus},
};
use serde_json::{Value, json};

use super::*;

fn seed_incompatible_session_state(h: &Harness, mode: &str) -> TestResult {
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("baseline state")?;
    state.planning_mut().profiled_work.insert(WORK.to_owned());
    if mode == "mismatched_profile" {
        let mut other_profile = h
            .policy
            .workflow_resolutions
            .get(&RepositoryId::parse(REPO)?)
            .and_then(|res| res.profile("ticket", "fix_ci"))
            .ok_or("profile")?;
        other_profile.definition.model = Some("qwen3-coder".to_owned());
        state.planning_mut().executions.insert(
            WORK.to_owned(),
            Execution {
                profile: Some(other_profile),
                decision_id: "prior-start-1".to_owned(),
                workflow: "ticket".to_owned(),
                step: "start".to_owned(),
                terminal_id: "term-1".to_owned(),
                runtime: agent_supervisor_domain::HerdrRuntime::Tui,
                before_seq: 1,
                before_completion: None,
                submitted: true,
                verified: true,
                expects_pr: true,
                completion: None,
            },
        );
    }
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn incompatible_or_unverified_session_parks_in_awaiting_human_and_unblocks_next_candidate()
-> TestResult {
    for mode in ["missing_execution", "mismatched_profile"] {
        let mut h = Harness::new(true)?;
        write_profiled_ci_and_ticket_config(&mut h, "gpt-5", false)?;
        let initial_adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
        let baseline = Source(adapter_with_pr_and_second_ticket(
            &initial_adapter,
            "in_progress",
            None,
            false,
        )?);
        let failing_with_second = Source(adapter_with_pr_and_second_ticket(
            &initial_adapter,
            "completed",
            Some("failure"),
            true,
        )?);
        let dispatcher = dispatcher_with(h.config()?, MultiAgentCommands::with_idle_issue_one());
        run_pass_at(
            &h,
            minute_ts(14, 0)?,
            &dispatcher.commands,
            &[&baseline],
            &dispatcher,
        )?;
        seed_incompatible_session_state(&h, mode)?;

        let pass1 = run_pass_at(
            &h,
            minute_ts(14, 2)?,
            &dispatcher.commands,
            &[&failing_with_second],
            &dispatcher,
        )?;
        let plan1 = pass1.plan.as_ref().ok_or("pass1 plan")?;
        assert!(
            plan1
                .items
                .iter()
                .any(|item| item.candidate.work_id == WORK && item.reason == Reason::Selected),
            "{mode}: expected {WORK} selected on pass 1"
        );
        assert!(
            plan1.items.iter().any(|item| {
                item.candidate.work_id == format!("{REPO}#2") && item.reason == Reason::Selected
            }),
            "{mode}: expected lower-priority ticket selected on pass 1"
        );
        assert_eq!(pass1.sent_decisions.len(), 1, "{mode}");
        assert_eq!(dispatcher.commands.prompts_for_pane("pane-1"), 0, "{mode}");
        assert_eq!(dispatcher.commands.prompt_count(), 1, "{mode}");
        let state_after_pass1 = h.store.load_state()?.ok_or("state after pass 1")?;
        let ci_decision = state_after_pass1
            .decisions()
            .iter()
            .find(|decision| decision.kind().as_str() == "ci_failure")
            .ok_or("ci_failure decision")?;
        assert_eq!(
            ci_decision.status(),
            DecisionStatus::AwaitingHuman,
            "{mode}"
        );
        assert!(
            ci_decision
                .transitions()
                .last()
                .and_then(|transition| transition.reason())
                .is_some_and(|reason| {
                    reason
                        .as_str()
                        .contains("existing session profile is incompatible or unverified")
                }),
            "{mode}"
        );

        let pass2 = run_pass_at(
            &h,
            minute_ts(14, 4)?,
            &dispatcher.commands,
            &[&failing_with_second],
            &dispatcher,
        )?;
        assert_eq!(dispatcher.commands.prompts_for_pane("pane-1"), 0, "{mode}");
        assert!(pass2.sent_decisions.is_empty(), "{mode}");
        assert_eq!(dispatcher.commands.prompt_count(), 1, "{mode}");
    }
    Ok(())
}

#[test]
fn prepare_worktree_opening_unverified_session_parks_decision_without_prompt() -> TestResult {
    let mut h = Harness::new(false)?;
    write_profiled_ci_and_ticket_config(&mut h, "gpt-5", false)?;
    h.state.planning_mut().profiled_work.insert(WORK.to_owned());
    let commands = Commands {
        worktrees: "worktree /tmp/worktrees/service/issue-1-workflow\0HEAD abc\0branch refs/heads/issue-1-workflow\0\0"
            .to_owned(),
        creation: json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
        ..Commands::default()
    };
    commands.exists.set(false);
    commands.has_agent.set(true);
    let dispatcher = dispatcher_with(h.config()?, commands);
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Skipped);
    assert_eq!(dispatcher.commands.prompt_count(), 0);
    let persisted = lock.load_state()?.ok_or("persisted state")?;
    let decision = persisted
        .decisions()
        .iter()
        .find(|decision| decision.id().as_str() == h.candidate.id)
        .ok_or("decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    Ok(())
}

fn configure_review_only_workflow(h: &mut Harness) -> TestResult {
    fs::write(h.root.join("prompts/review.md"), "Review {{repo}}.")?;
    let config = r#"version = 1
skills = ["code-review"]

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 3

[profiles.worker]
harness = "codex"
model = "gpt-5"
provider_pool = "codex"

[workflows.review.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
profile = "worker"
prompt = "prompts/review.md"
variables = ["repo"]

[contexts.work.repositories."acme-corp/service"]
forge = "github"
bot = "work-bot"
user = "work-bot"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
workflows = ["review"]
"#;
    fs::write(h.root.join("config.toml"), config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}

#[test]
fn parked_review_with_incompatible_session_profile_is_not_auto_resumed() -> TestResult {
    let mut h = Harness::new(true)?;
    configure_review_only_workflow(&mut h)?;

    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    let pr_obj = adapter_value
        .pointer_mut("/pull_requests/0")
        .and_then(Value::as_object_mut)
        .ok_or("pull request")?;
    pr_obj.insert("author".to_owned(), json!("contributor"));
    pr_obj.insert("requested_reviewers".to_owned(), json!(["work-bot"]));
    *adapter_value
        .pointer_mut("/pull_requests/0/ci_runs")
        .ok_or("ci_runs")? = json!([]);
    *adapter_value
        .pointer_mut("/tickets/0/has_open_pull_request")
        .ok_or("has_open_pull_request")? = json!(true);
    let source = Source(serde_json::from_value(adapter_value)?);
    let dispatcher = dispatcher_with(h.config()?, MultiAgentCommands::with_idle_issue_one());
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let pr = source.0.pull_requests().first().ok_or("pr")?.clone();
    let review_id = derive_decision_id(
        &DecisionKind::parse("review_requested")?,
        std::slice::from_ref(&pr.head_event_id()),
    )?;
    if state.active_decision(&review_id).is_none() {
        state.insert_pending_decision(DecisionRecord::new_pending(
            review_id.clone(),
            DecisionKind::parse("review_requested")?,
            vec![pr.head_event_id()],
            NonEmptyText::parse("Review requested")?,
            minute_ts(14, 0)?,
        )?)?;
    }
    state.await_decision_human(
        &review_id,
        minute_ts(14, 1)?,
        NonEmptyText::parse(
            "existing session profile is incompatible or unverified; human review required",
        )?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    let pass = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert!(pass.sent_decisions.is_empty());
    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    let review = persisted
        .decisions()
        .iter()
        .find(|decision| decision.id() == &review_id)
        .ok_or("review decision")?;
    assert_eq!(review.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(dispatcher.commands.prompt_count(), 0);
    Ok(())
}
