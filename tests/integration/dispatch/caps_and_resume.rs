use std::{fs, path::Path};

use agent_supervisor_domain::{AdapterId, Timestamp};
use agent_supervisor_planning::{Reason, budget::BudgetPolicy};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunPolicies, dispatch::WorkflowDispatcher, run_pass_with_planning,
    sources::RunSources,
};
use agent_supervisor_store::store::DecisionId;
use serde_json::{Value, json};

use crate::{
    cli_support::{assert_success_json, bin_command},
    fakes::{StaticHerdr, StubAdapter, StubCodexbar},
};

use super::{
    dispatch_support::{Commands, Harness, TestResult, WORK, now},
    explain_json, explain_text,
};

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

fn assert_explain_new_starts_cap(
    root: &Path,
    at: &Timestamp,
    expected_value: usize,
    expected_origin: &str,
) -> TestResult {
    let state_dir = root.join("state");
    let explain_stdout = explain_text(&state_dir, at)?;
    assert!(
        explain_stdout.contains(&format!(
            "caps.new_starts_per_pass = {expected_value} <- {expected_origin}"
        )),
        "{explain_stdout}"
    );

    let explained = explain_json(&state_dir, at)?;
    assert_eq!(
        explained.pointer("/plan/new_starts_per_pass/value"),
        Some(&json!(expected_value))
    );
    assert_eq!(
        explained.pointer("/plan/new_starts_per_pass/origin"),
        Some(&json!(expected_origin))
    );

    let explain_cfg = bin_command()
        .args(["explain", "--json", "--config-dir"])
        .arg(root)
        .args([
            "--context",
            "work",
            "--repo",
            "acme-corp/service",
            "--bot",
            "work-bot",
            "--at",
            at.as_str(),
            "--state-dir",
        ])
        .arg(&state_dir)
        .output()?;
    let explained_cfg: Value = assert_success_json(&explain_cfg, "explain --config-dir")?;
    assert_eq!(
        explained_cfg.pointer("/resolution/resolved/caps/new_starts_per_pass"),
        Some(&json!(expected_value))
    );
    assert_eq!(
        explained_cfg.pointer("/resolution/fields/caps.new_starts_per_pass/value"),
        Some(&json!(expected_value))
    );
    assert_eq!(
        explained_cfg.pointer("/resolution/fields/caps.new_starts_per_pass/winner"),
        Some(&json!(expected_origin))
    );
    Ok(())
}

#[test]
fn explain_and_pass_report_show_effective_new_starts_per_pass_and_origin() -> TestResult {
    let cases = [
        (
            "[caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = 3\n",
            "",
            3usize,
            "global.caps",
        ),
        (
            "[caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = 4\n",
            "[contexts.work.repositories.\"acme-corp/service\".caps]\nnew_starts_per_pass = 3\n",
            3usize,
            "contexts.work.repositories.acme-corp/service",
        ),
    ];

    let herdr = StaticHerdr::ok()?;
    let quota = StubCodexbar::codex_eligible();
    for (global_caps, repo_caps, expected_value, expected_origin) in cases {
        let h = Harness::new(false)?;
        fs::write(
            h.root.join("config.toml"),
            format!(
                r#"version = 1
skills = ["implement", "tdd"]
{global_caps}
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready", "ci_failed", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
next = {{pr_opened = "wait"}}
[workflows.ticket.steps.wait]
on = ["ci_passed"]
priority = 0
action = "wait"

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "/tmp/acme-corp/service"
policy = "trusted"
user = "work-bot"
{repo_caps}
"#
            ),
        )?;

        let mut sources = RunSources::load_file(&h.root.join("config.toml"))?;
        let mut budget = BudgetPolicy::default();
        sources.configure_workflow_policies(&mut budget)?;
        let dispatcher = WorkflowDispatcher {
            config: sources.dispatch.clone().ok_or("dispatch config")?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
        let policies = RunPolicies {
            planning: sources.planning.clone(),
            ..RunPolicies::default()
        };
        let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
        let report = run_pass_with_planning(
            &h.store,
            at.clone(),
            &herdr,
            &[&StubAdapter::ok(adapter)],
            &quota,
            &dispatcher,
            &policies,
        )?;
        let report_json = serde_json::to_value(&report)?;
        assert_eq!(
            report_json.pointer("/plan/new_starts_per_pass/value"),
            Some(&json!(expected_value))
        );
        assert_eq!(
            report_json.pointer("/plan/new_starts_per_pass/origin"),
            Some(&json!(expected_origin))
        );
        assert_explain_new_starts_cap(&h.root, &at, expected_value, expected_origin)?;
    }
    Ok(())
}
