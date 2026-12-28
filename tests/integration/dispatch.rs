#[path = "../../crates/agent-supervisor-runtime/tests/integration/dispatch_support/mod.rs"]
#[expect(
    dead_code,
    reason = "CLI dispatch tests share only a subset of dispatch_support"
)]
mod dispatch_support;

use std::fs;

use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RouteDecision, RunnerError,
};
use agent_supervisor_runtime::run::{
    AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies,
    dispatch::WorkflowDispatcher, run_pass_with_planning,
};
use dispatch_support::{Commands, Harness, TestResult, WORK, now};

struct Quota;
impl CodexbarRunner for Quota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("fixture unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../fixtures/codexbar/codex_usage_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../fixtures/codexbar/codex_guard_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
}

fn quota_route() -> RouteDecision {
    agent_supervisor_process::route::route_with_runner(&Quota)
}

struct Herdr;
impl HerdrSource for Herdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!("../fixtures/herdr/snapshot_no_agents.json"))
    }
}

struct Source(AdapterResult);
impl AdapterSource for Source {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }
    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct EmptyHerdr;
impl HerdrSource for EmptyHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!("../fixtures/herdr/snapshot_no_agents.json"))
    }
}

struct StaticSource(AdapterResult);
impl AdapterSource for StaticSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }
    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

#[derive(Clone, Copy)]
enum PoolQuota {
    Ok,
    ExceededUsage,
    ExceededPlanningCeiling,
    ExceededGuard,
    Unavailable,
}

struct ConfigurableQuota {
    codex: PoolQuota,
    antigravity: PoolQuota,
    cursor: PoolQuota,
}

impl ConfigurableQuota {
    const fn state(&self, provider: Provider) -> PoolQuota {
        match provider {
            Provider::Codex => self.codex,
            Provider::Antigravity => self.antigravity,
            Provider::Cursor => self.cursor,
        }
    }
}

impl CodexbarRunner for ConfigurableQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let base = match provider {
            Provider::Codex => include_str!("../fixtures/codexbar/codex_usage_ok.json"),
            Provider::Antigravity => {
                include_str!("../fixtures/codexbar/antigravity_usage_ok.json")
            }
            Provider::Cursor => include_str!("../fixtures/codexbar/cursor_usage_ok.json"),
        };
        match self.state(provider) {
            PoolQuota::Ok | PoolQuota::ExceededGuard => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: base.to_owned(),
                stderr: String::new(),
            }),
            PoolQuota::ExceededUsage => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: with_used_percent(base, 95.0),
                stderr: String::new(),
            }),
            PoolQuota::ExceededPlanningCeiling => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: with_used_percent(base, 87.0),
                stderr: String::new(),
            }),
            PoolQuota::Unavailable => Err(RunnerError::SpawnFailed(format!(
                "{provider} codexbar unavailable"
            ))),
        }
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let base = match (provider, window) {
            (Provider::Codex, _) => include_str!("../fixtures/codexbar/codex_guard_ok.json"),
            (Provider::Antigravity, _) => {
                include_str!("../fixtures/codexbar/antigravity_guard_ok.json")
            }
            (Provider::Cursor, GuardWindow::Session) => {
                include_str!("../fixtures/codexbar/cursor_guard_session_ok.json")
            }
            (Provider::Cursor, GuardWindow::Weekly) => {
                include_str!("../fixtures/codexbar/cursor_guard_weekly_ok.json")
            }
        };
        match self.state(provider) {
            PoolQuota::Ok => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: base.to_owned(),
                stderr: String::new(),
            }),
            PoolQuota::ExceededPlanningCeiling => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: with_remaining_percent(base, 13.0),
                stderr: String::new(),
            }),
            PoolQuota::ExceededGuard => Ok(CommandOutput {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "insufficient quota".to_owned(),
            }),
            PoolQuota::ExceededUsage => Ok(CommandOutput {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "usage exceeded".to_owned(),
            }),
            PoolQuota::Unavailable => Ok(CommandOutput {
                exit_code: Some(69),
                stdout: String::new(),
                stderr: "unavailable".to_owned(),
            }),
        }
    }
}

fn with_used_percent(raw: &str, percent: f64) -> String {
    let mut value: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(usage) = value.pointer_mut("/0/usage") {
        for field in ["primary", "secondary"] {
            if let Some(window) = usage
                .get_mut(field)
                .and_then(serde_json::Value::as_object_mut)
            {
                window.insert("usedPercent".to_owned(), serde_json::json!(percent));
            }
        }
        if let Some(extras) = usage
            .get_mut("extraRateWindows")
            .and_then(serde_json::Value::as_array_mut)
        {
            for extra in extras {
                if let Some(window) = extra
                    .get_mut("window")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    window.insert("usedPercent".to_owned(), serde_json::json!(percent));
                }
            }
        }
    }
    value.to_string()
}

fn with_remaining_percent(raw: &str, remaining: f64) -> String {
    let mut value: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("remainingPercent".to_owned(), serde_json::json!(remaining));
    }
    value.to_string()
}

fn configure_profile_list(harness: &mut Harness, profiles: &[&str]) -> TestResult {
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
    fs::write(
        path,
        format!(
            r#"{body}
[profiles.agy]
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
"#
        ),
    )?;
    harness.config()?.configure_policy(&mut harness.policy)?;
    Ok(())
}

fn run_two_passes(
    h: &Harness,
    quota: &dyn CodexbarRunner,
    dispatcher: &WorkflowDispatcher<Commands>,
) -> Result<(agent_supervisor_runtime::run::RunReport, Timestamp), Box<dyn std::error::Error>> {
    let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let t1 = Timestamp::parse("2026-12-15T14:02:00Z")?;
    run_pass_with_planning(
        &h.store,
        t0,
        &EmptyHerdr,
        &[&StaticSource(adapter.clone())],
        quota,
        dispatcher,
        &policies,
    )?;
    let report = run_pass_with_planning(
        &h.store,
        t1.clone(),
        &EmptyHerdr,
        &[&StaticSource(adapter)],
        quota,
        dispatcher,
        &policies,
    )?;
    Ok((report, t1))
}

#[test]
fn fallback_skips_exhausted_and_unavailable_profiles_and_reports_selection_everywhere() -> TestResult
{
    let mut h = Harness::new(false)?;
    configure_profile_list(&mut h, &["local_qwen", "agy", "codex", "cursor"])?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let quota = ConfigurableQuota {
        codex: PoolQuota::ExceededPlanningCeiling,
        antigravity: PoolQuota::ExceededUsage,
        cursor: PoolQuota::Ok,
    };
    let (report, at) = run_two_passes(&h, &quota, &dispatcher)?;
    assert_eq!(report.sent_decisions.len(), 1);
    let plan = report.plan.ok_or("plan")?;
    let item = plan
        .items
        .iter()
        .find(|item| item.candidate.work_id == WORK)
        .ok_or("candidate")?;
    assert_eq!(item.reason, Reason::Selected);
    assert_eq!(
        item.profile.as_ref().map(|profile| profile.name.as_str()),
        Some("cursor")
    );
    let skipped: Vec<_> = item
        .skipped_profiles
        .iter()
        .map(|entry| (entry.name.as_str(), entry.reason))
        .collect();
    assert_eq!(
        skipped,
        vec![
            ("local_qwen", Reason::QuotaUnknown),
            ("agy", Reason::QuotaExceeded),
            ("codex", Reason::QuotaExceeded),
        ]
    );
    assert!(item.explanation.contains("agent cursor"));
    assert!(item.explanation.contains("local_qwen: QUOTA_UNKNOWN"));
    assert!(item.explanation.contains("agy: QUOTA_EXCEEDED"));
    assert!(item.explanation.contains("codex: QUOTA_EXCEEDED"));

    let calls = dispatcher.commands.calls.borrow();
    let start = calls
        .iter()
        .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
        .ok_or("agent start")?;
    assert!(start.1.windows(2).any(|pair| pair == ["--kind", "cursor"]));
    assert!(
        start
            .1
            .windows(2)
            .any(|pair| pair == ["--model", "grok-4.7"])
    );

    assert_explain_and_top_report_fallback(&h.root.join("state"), &at)
}

fn assert_explain_and_top_report_fallback(
    state_dir: &std::path::Path,
    at: &Timestamp,
) -> TestResult {
    let explain = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--at", at.as_str(), "--state-dir"])
        .arg(state_dir)
        .output()?;
    assert!(
        explain.status.success(),
        "{}",
        String::from_utf8_lossy(&explain.stderr)
    );
    let explain_stdout = String::from_utf8(explain.stdout)?;
    assert!(explain_stdout.contains("agent cursor"), "{explain_stdout}");
    assert!(
        explain_stdout.contains("profile cursor (cursor / grok-4.7 / cursor)"),
        "{explain_stdout}"
    );
    assert!(
        explain_stdout.contains("skipped agy (antigravity): QUOTA_EXCEEDED"),
        "{explain_stdout}"
    );
    assert!(
        explain_stdout.contains("skipped codex (codex): QUOTA_EXCEEDED"),
        "{explain_stdout}"
    );

    let explain_json = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--json", "--at", at.as_str(), "--state-dir"])
        .arg(state_dir)
        .output()?;
    assert!(explain_json.status.success());
    let explained: serde_json::Value = serde_json::from_slice(&explain_json.stdout)?;
    let explained_item = explained
        .pointer("/plan/items")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|entry| entry.pointer("/candidate/work_id") == Some(&serde_json::json!(WORK)))
        })
        .ok_or("explained item")?;
    assert_eq!(
        explained_item.pointer("/profile/name"),
        Some(&serde_json::json!("cursor"))
    );
    assert_eq!(
        explained_item
            .pointer("/skipped_profiles")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(3)
    );

    let top = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "top",
            "--snapshot",
            "--view",
            "queue",
            "--at",
            at.as_str(),
            "--state-dir",
        ])
        .arg(state_dir)
        .output()?;
    assert!(
        top.status.success(),
        "{}",
        String::from_utf8_lossy(&top.stderr)
    );
    let top_stdout = String::from_utf8(top.stdout)?;
    assert!(top_stdout.contains("agent cursor"), "{top_stdout}");
    assert!(top_stdout.contains("agy: QUOTA_EXCEEDED"), "{top_stdout}");
    Ok(())
}

#[test]
fn when_no_configured_profile_is_available_nothing_launches_and_reason_is_visible() -> TestResult {
    for (codex_quota, cursor_quota, expected_reason) in [
        (
            PoolQuota::ExceededGuard,
            PoolQuota::Ok,
            Reason::QuotaExceeded,
        ),
        (
            PoolQuota::ExceededUsage,
            PoolQuota::ExceededUsage,
            Reason::QuotaExceeded,
        ),
        (PoolQuota::Unavailable, PoolQuota::Ok, Reason::QuotaUnknown),
    ] {
        let mut h = Harness::new(false)?;
        configure_profile_list(&mut h, &["agy", "codex"])?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        let quota = ConfigurableQuota {
            codex: codex_quota,
            antigravity: PoolQuota::ExceededUsage,
            cursor: cursor_quota,
        };
        let (report, at) = run_two_passes(&h, &quota, &dispatcher)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(report.counters.wakeups, 0);
        assert!(dispatcher.commands.calls.borrow().is_empty());

        let plan = report.plan.ok_or("plan")?;
        let item = plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == WORK)
            .ok_or("candidate")?;
        assert_eq!(item.reason, expected_reason);
        assert!(item.profile.is_none());
        assert_eq!(item.skipped_profiles.len(), 2);
        assert!(item.explanation.contains("no agent available"));
        assert!(item.explanation.contains("agy: QUOTA_EXCEEDED"));
        assert!(
            item.explanation
                .contains(&format!("codex: {}", expected_reason.as_str()))
        );

        for view in ["queue", "attention"] {
            let top = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
                .args([
                    "top",
                    "--snapshot",
                    "--view",
                    view,
                    "--at",
                    at.as_str(),
                    "--state-dir",
                ])
                .arg(h.root.join("state"))
                .output()?;
            assert!(
                top.status.success(),
                "{}",
                String::from_utf8_lossy(&top.stderr)
            );
            let top_stdout = String::from_utf8(top.stdout)?;
            assert!(
                top_stdout.contains(expected_reason.as_str()),
                "view={view}\n{top_stdout}"
            );
            assert!(
                top_stdout.contains("agy: QUOTA_EXCEEDED"),
                "view={view}\n{top_stdout}"
            );
        }

        let explain = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["explain", "--at", at.as_str(), "--state-dir"])
            .arg(h.root.join("state"))
            .output()?;
        assert!(explain.status.success());
        let explain_stdout = String::from_utf8(explain.stdout)?;
        assert!(
            explain_stdout.contains("no agent available"),
            "{explain_stdout}"
        );
        assert!(
            explain_stdout.contains("skipped agy (antigravity): QUOTA_EXCEEDED"),
            "{explain_stdout}"
        );
        assert!(
            explain_stdout.contains(&format!(
                "skipped codex (codex): {}",
                expected_reason.as_str()
            )),
            "{explain_stdout}"
        );
    }
    Ok(())
}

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
    let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?;
    run_pass_with_planning(
        &h.store,
        now()?,
        &Herdr,
        &[&Source(adapter.clone())],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let at = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let mut updated = serde_json::to_value(adapter)?;
    *updated
        .pointer_mut("/pull_requests/0/reviews")
        .ok_or("reviews")? = serde_json::json!([
        {"id":"review-1","author":"reviewer","decision":"commented","submitted_at":at}
    ]);
    let report = run_pass_with_planning(
        &h.store,
        at,
        &Herdr,
        &[&Source(serde_json::from_value(updated.clone())?)],
        &Quota,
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
            .any(|item| item.reason == agent_supervisor_planning::Reason::UnresolvedWorkflowStep),
        "unresolved review comment should not linger in plan: {:?}",
        plan.items
    );
    let selected = plan.selected().next().ok_or("next eligible candidate")?;
    assert_eq!(selected.work_id, WORK);
    assert_eq!(report.sent_decisions.len(), 1);
    assert_eq!(
        report
            .sent_decisions
            .first()
            .map(agent_supervisor_store::store::DecisionId::as_str),
        Some(selected.id.as_str())
    );
    let replay_at = Timestamp::parse("2026-12-15T14:04:00Z")?;
    let replay = run_pass_with_planning(
        &h.store,
        replay_at,
        &Herdr,
        &[&Source(serde_json::from_value(updated)?)],
        &Quota,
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

const NON_LAUNCH_WORK: &str = "acme-corp/alpha#2";

struct NonLaunchingCliFixture {
    h: Harness,
    source: Source,
    dispatcher: WorkflowDispatcher<Commands>,
    policies: RunPolicies,
}

fn non_launching_cli_fixture(
    action: &str,
) -> Result<NonLaunchingCliFixture, Box<dyn std::error::Error>> {
    let mut h = Harness::new(false)?;
    let non_launch_repo = agent_supervisor_domain::RepositoryId::parse("acme-corp/alpha")?;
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
[contexts.work.repositories."{}"]
forge = "github"
[contexts.work.repositories."acme-corp/alpha".steps.ticket.start]
on = ["ci_failed"]
[contexts.work.repositories."acme-corp/alpha".steps.ticket.non_launch]
on = ["ticket_ready"]
priority = 999
"#,
            non_launch_repo.as_str(),
            dispatch_support::REPO
        ),
    )?;
    let mut config = h.config()?;
    config.repositories.insert(
        non_launch_repo.clone(),
        agent_supervisor_runtime::run::dispatch::DispatchRepository {
            context: "work".to_owned(),
            forge: agent_supervisor_config::WorkflowForge::Github,
            bot: Some("work-bot".to_owned()),
            user: Some("work-bot".to_owned()),
            checkout: std::path::PathBuf::from("/tmp/acme-corp/alpha"),
        },
    );
    h.policy.repositories.insert(
        non_launch_repo,
        agent_supervisor_planning::RepositoryRule {
            policy: agent_supervisor_planning::RepositoryPolicy::Trusted,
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
    let source = Source(serde_json::from_value(adapter_value)?);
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
    for (action, expected_reason, expected_explanation) in [
        (
            "wait",
            agent_supervisor_planning::Reason::WorkflowWait,
            "WAIT workflow step ticket.non_launch (wait)",
        ),
        (
            "human",
            agent_supervisor_planning::Reason::WorkflowHuman,
            "HUMAN workflow step ticket.non_launch (human)",
        ),
    ] {
        let NonLaunchingCliFixture {
            h,
            source,
            dispatcher,
            policies,
        } = non_launching_cli_fixture(action)?;
        let baseline_at = now()?;
        run_pass_with_planning(
            &h.store,
            baseline_at.clone(),
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        let baseline_explain = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["explain", "--at", baseline_at.as_str(), "--state-dir"])
            .arg(h.root.join("state"))
            .output()?;
        assert!(
            baseline_explain.status.success(),
            "{}",
            String::from_utf8_lossy(&baseline_explain.stderr)
        );
        let baseline_stdout = String::from_utf8(baseline_explain.stdout)?;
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
            &Quota,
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

        let explain = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["explain", "--at", at.as_str(), "--state-dir"])
            .arg(h.root.join("state"))
            .output()?;
        assert!(
            explain.status.success(),
            "{}",
            String::from_utf8_lossy(&explain.stderr)
        );
        let explain_stdout = String::from_utf8(explain.stdout)?;
        assert!(
            explain_stdout.contains(&format!("{NON_LAUNCH_WORK}: {expected_explanation}")),
            "{explain_stdout}"
        );

        let top = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                "top",
                "--snapshot",
                "--view",
                "queue",
                "--at",
                at.as_str(),
                "--state-dir",
            ])
            .arg(h.root.join("state"))
            .output()?;
        assert!(
            top.status.success(),
            "{}",
            String::from_utf8_lossy(&top.stderr)
        );
        let top_stdout = String::from_utf8(top.stdout)?;
        assert!(top_stdout.contains(expected_explanation), "{top_stdout}");
    }
    Ok(())
}

fn assert_explain_new_starts_cap(
    root: &std::path::Path,
    at: &Timestamp,
    expected_value: usize,
    expected_origin: &str,
) -> TestResult {
    let state_dir = root.join("state");
    let explain = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--at", at.as_str(), "--state-dir"])
        .arg(&state_dir)
        .output()?;
    assert!(
        explain.status.success(),
        "{}",
        String::from_utf8_lossy(&explain.stderr)
    );
    let explain_stdout = String::from_utf8(explain.stdout)?;
    assert!(
        explain_stdout.contains(&format!(
            "caps.new_starts_per_pass = {expected_value} <- {expected_origin}"
        )),
        "{explain_stdout}"
    );

    let explain_json = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--json", "--at", at.as_str(), "--state-dir"])
        .arg(&state_dir)
        .output()?;
    assert!(explain_json.status.success());
    let explained: serde_json::Value = serde_json::from_slice(&explain_json.stdout)?;
    assert_eq!(
        explained.pointer("/plan/new_starts_per_pass/value"),
        Some(&serde_json::json!(expected_value))
    );
    assert_eq!(
        explained.pointer("/plan/new_starts_per_pass/origin"),
        Some(&serde_json::json!(expected_origin))
    );

    let explain_cfg = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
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
    assert!(
        explain_cfg.status.success(),
        "{}",
        String::from_utf8_lossy(&explain_cfg.stderr)
    );
    let explained_cfg: serde_json::Value = serde_json::from_slice(&explain_cfg.stdout)?;
    assert_eq!(
        explained_cfg.pointer("/resolution/resolved/caps/new_starts_per_pass"),
        Some(&serde_json::json!(expected_value))
    );
    assert_eq!(
        explained_cfg.pointer("/resolution/fields/caps.new_starts_per_pass/value"),
        Some(&serde_json::json!(expected_value))
    );
    assert_eq!(
        explained_cfg.pointer("/resolution/fields/caps.new_starts_per_pass/winner"),
        Some(&serde_json::json!(expected_origin))
    );
    Ok(())
}

#[test]
fn explain_and_pass_report_show_effective_new_starts_per_pass_and_origin() -> TestResult {
    use agent_supervisor_planning::budget::BudgetPolicy;
    use agent_supervisor_runtime::run::sources::RunSources;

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
            &EmptyHerdr,
            &[&StaticSource(adapter)],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        let report_json = serde_json::to_value(&report)?;
        assert_eq!(
            report_json.pointer("/plan/new_starts_per_pass/value"),
            Some(&serde_json::json!(expected_value))
        );
        assert_eq!(
            report_json.pointer("/plan/new_starts_per_pass/origin"),
            Some(&serde_json::json!(expected_origin))
        );
        assert_explain_new_starts_cap(&h.root, &at, expected_value, expected_origin)?;
    }
    Ok(())
}
