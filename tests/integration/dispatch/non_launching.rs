use std::{error::Error, fs, path::PathBuf};

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{AdapterId, RepositoryId, Timestamp};
use agent_supervisor_planning::{Reason, RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunPolicies,
    dispatch::{DispatchRepository, WorkflowDispatcher},
    run_pass_with_planning,
};

use crate::fakes::{StubAdapter, StubCodexbar};

use super::{
    dispatch_support::{Commands, Harness, REPO, TestResult, WORK, now},
    explain_text, top_view,
};

const NON_LAUNCH_WORK: &str = "acme-corp/alpha#2";

struct NonLaunchingCliFixture {
    h: Harness,
    source: StubAdapter,
    dispatcher: WorkflowDispatcher<Commands>,
    policies: RunPolicies,
}

fn non_launching_cli_fixture(action: &str) -> Result<NonLaunchingCliFixture, Box<dyn Error>> {
    let mut h = Harness::new(false)?;
    let non_launch_repo = RepositoryId::parse("acme-corp/alpha")?;
    fs::write(
        h.root.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement", "tdd"]
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready", "ci_failed", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
next = {{pr_opened = "non_launch"}}
[workflows.ticket.steps.non_launch]
on = ["ci_passed"]
priority = 0
action = "{action}"
[contexts.work]
bots = ["work-bot"]
[contexts.work.repositories."{}"]
forge = "github"
[contexts.work.repositories."{REPO}"]
forge = "github"
[contexts.work.repositories."acme-corp/alpha".steps.ticket.start]
on = ["ci_failed"]
[contexts.work.repositories."acme-corp/alpha".steps.ticket.non_launch]
on = ["ticket_ready"]
priority = 999
"#,
            non_launch_repo.as_str()
        ),
    )?;
    let mut config = h.config()?;
    config.repositories.insert(
        non_launch_repo.clone(),
        DispatchRepository {
            context: "work".to_owned(),
            forge: WorkflowForge::Github,
            bot: Some("work-bot".to_owned()),
            user: Some("work-bot".to_owned()),
            checkout: PathBuf::from("/tmp/acme-corp/alpha"),
        },
    );
    h.policy.repositories.insert(
        non_launch_repo,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    config.configure_policy(&mut h.policy)?;
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    let mut second_ticket = adapter_value.pointer("/tickets/0").ok_or("ticket")?.clone();
    *second_ticket.get_mut("id").ok_or("id")? = serde_json::json!("non-launch-item");
    *second_ticket.get_mut("key").ok_or("key")? = serde_json::json!(NON_LAUNCH_WORK);
    adapter_value
        .pointer_mut("/tickets")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("tickets")?
        .push(second_ticket);
    let source = StubAdapter::ok(serde_json::from_value(adapter_value)?);
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    Ok(NonLaunchingCliFixture {
        h,
        source,
        dispatcher,
        policies,
    })
}

#[test]
fn non_launching_wait_and_human_steps_display_in_explain_and_queue_and_dispatch_next_repo()
-> TestResult {
    let quota = StubCodexbar::codex_eligible();
    for (action, expected_reason, expected_explanation) in [
        (
            "wait",
            Reason::WorkflowWait,
            "WAIT workflow step ticket.non_launch (wait)",
        ),
        (
            "human",
            Reason::WorkflowHuman,
            "HUMAN workflow step ticket.non_launch (human)",
        ),
    ] {
        let NonLaunchingCliFixture {
            h,
            source,
            dispatcher,
            policies,
        } = non_launching_cli_fixture(action)?;
        let state_dir = h.root.join("state");
        let baseline_at = now()?;
        run_pass_with_planning(
            &h.store,
            baseline_at.clone(),
            &dispatcher.commands,
            &[&source],
            &quota,
            &dispatcher,
            &policies,
        )?;
        let baseline_stdout = explain_text(&state_dir, &baseline_at)?;
        assert!(
            baseline_stdout.contains(&format!("{NON_LAUNCH_WORK}: {expected_explanation}")),
            "{baseline_stdout}"
        );
        assert!(
            baseline_stdout.contains(&format!("{WORK}: READY")),
            "{baseline_stdout}"
        );

        let at = Timestamp::parse("2026-12-15T14:02:00Z")?;
        let report = run_pass_with_planning(
            &h.store,
            at.clone(),
            &dispatcher.commands,
            &[&source],
            &quota,
            &dispatcher,
            &policies,
        )?;
        let plan = report.plan.ok_or("plan")?;
        let non_launch = plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == NON_LAUNCH_WORK)
            .ok_or("non-launch item")?;
        assert_eq!(non_launch.reason, expected_reason);
        assert_eq!(non_launch.explanation, expected_explanation);
        assert_eq!(report.sent_decisions.len(), 1);

        let explain_stdout = explain_text(&state_dir, &at)?;
        assert!(
            explain_stdout.contains(&format!("{NON_LAUNCH_WORK}: {expected_explanation}")),
            "{explain_stdout}"
        );

        let top_stdout = top_view(&state_dir, "queue", &at)?;
        assert!(top_stdout.contains(expected_explanation), "{top_stdout}");
    }
    Ok(())
}
