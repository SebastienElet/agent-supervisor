use std::{error::Error, fs, path::PathBuf};

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{AdapterId, RepositoryId, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunPolicies, RunReport,
    dispatch::{DispatchRepository, WorkflowDispatcher},
    run_pass_with_planning,
};

use super::{
    Commands, Harness, REPO, TestResult,
    harness::{EmptyHerdr, StaticAdapter},
    minute_ts,
};

pub(crate) const STANDARD_PROFILES_TOML: &str = r#"[profiles.agy]
harness = "agy"
model = "gemini-4-neon-high"
provider_pool = "antigravity"

[profiles.codex]
harness = "codex"
model = "gpt-5"
provider_pool = "codex"

[profiles.cursor]
harness = "cursor"
model = "grok-4.7"
provider_pool = "cursor"

[profiles.local_qwen]
harness = "claude"
model = "qwen3-coder"
provider_pool = "local"
"#;

pub(crate) const NON_LAUNCH_WORK: &str = "acme-corp/alpha#2";

pub(crate) fn configure_profiles(
    harness: &mut Harness,
    profiles: &[&str],
    section: &str,
) -> TestResult {
    let path = harness.root.join("config.toml");
    let original = fs::read_to_string(&path)?;
    let list = profiles
        .iter()
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let body = original.replace(
        "[workflows.ticket.steps.start]",
        &format!("[workflows.ticket.steps.start]\nprofiles = [{list}]"),
    );
    fs::write(path, format!("{body}\n{section}"))?;
    harness.config()?.configure_policy(&mut harness.policy)?;
    Ok(())
}

pub(crate) fn run_two_passes(
    h: &Harness,
    quota: &dyn CodexbarRunner,
    dispatcher: &WorkflowDispatcher<Commands>,
) -> Result<(RunReport, Timestamp), Box<dyn Error>> {
    let source = h.github_source()?;
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let t0 = minute_ts(14, 0)?;
    let t1 = minute_ts(14, 2)?;
    run_pass_with_planning(
        &h.store,
        t0,
        &EmptyHerdr,
        &[&source],
        quota,
        dispatcher,
        &policies,
    )?;
    let report = run_pass_with_planning(
        &h.store,
        t1.clone(),
        &EmptyHerdr,
        &[&source],
        quota,
        dispatcher,
        &policies,
    )?;
    Ok((report, t1))
}

pub(crate) struct NonLaunchingSetup {
    pub h: Harness,
    pub source: StaticAdapter,
    pub dispatcher: WorkflowDispatcher<Commands>,
    pub policies: RunPolicies,
}

pub(crate) fn two_repo_non_launching_setup(
    action: &str,
) -> Result<NonLaunchingSetup, Box<dyn Error>> {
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
            herdr_runtime: agent_supervisor_config::HerdrRuntime::Tui,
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
    let source = StaticAdapter(serde_json::from_value(adapter_value)?);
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
    Ok(NonLaunchingSetup {
        h,
        source,
        dispatcher,
        policies,
    })
}
