use super::*;
use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, RunError, RunPolicies, preview_pass, run_pass_with_planning,
};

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
    let path = harness.root.join("workflows.toml");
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
fn configured_profile_order_overrides_legacy_default_and_launches_first_eligible() -> TestResult {
    for (order, expected_name, expected_kind, expected_model) in [
        (
            vec!["agy", "codex", "cursor"],
            "agy",
            "agy",
            "gemini-4-neon-high",
        ),
        (
            vec!["cursor", "agy", "codex"],
            "cursor",
            "cursor",
            "grok-4.7",
        ),
    ] {
        let mut h = Harness::new(false)?;
        configure_profile_list(&mut h, &order)?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        let quota = ConfigurableQuota {
            codex: PoolQuota::Ok,
            antigravity: PoolQuota::Ok,
            cursor: PoolQuota::Ok,
        };
        let (report, _) = run_two_passes(&h, &quota, &dispatcher)?;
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
            Some(expected_name)
        );
        assert!(item.skipped_profiles.is_empty());
        assert!(item.explanation.contains(&format!("agent {expected_name}")));

        let calls = dispatcher.commands.calls.borrow();
        let start = calls
            .iter()
            .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
            .ok_or("agent start")?;
        assert!(
            start
                .1
                .windows(2)
                .any(|pair| pair == ["--kind", expected_kind])
        );
        assert!(
            start
                .1
                .windows(2)
                .any(|pair| pair == ["--model", expected_model])
        );
    }
    Ok(())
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
fn preview_pass_and_legacy_step_without_profile_list_preserve_existing_routing() -> TestResult {
    let mut h = Harness::new(false)?;
    h.state.planning_mut().reservations.clear();
    let lock = h.lock()?;
    lock.save_state(&h.state)?;
    lock.release()?;
    let source = StaticSource(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let quota = ConfigurableQuota {
        codex: PoolQuota::ExceededUsage,
        antigravity: PoolQuota::Ok,
        cursor: PoolQuota::Ok,
    };
    let report = preview_pass(&h.store, now()?, &EmptyHerdr, &[&source], &quota, &policies)?;
    assert_eq!(
        report.route.as_ref().map(|route| route.agent),
        Some(agent_supervisor_process::route::Agent::Agy)
    );
    let plan = report.plan.ok_or("plan")?;
    let item = plan
        .items
        .iter()
        .find(|item| item.candidate.work_id == WORK)
        .ok_or("candidate")?;
    assert_eq!(item.reason, Reason::Selected);
    assert!(item.profile.is_none());
    assert!(item.skipped_profiles.is_empty());
    assert_eq!(item.explanation, "READY");
    Ok(())
}
