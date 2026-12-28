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
        parse_snapshot_str(include_str!(
            "../../../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))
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
            Provider::Codex => {
                include_str!("../../../../../tests/fixtures/codexbar/codex_usage_ok.json")
            }
            Provider::Antigravity => {
                include_str!("../../../../../tests/fixtures/codexbar/antigravity_usage_ok.json")
            }
            Provider::Cursor => {
                include_str!("../../../../../tests/fixtures/codexbar/cursor_usage_ok.json")
            }
        };
        match self.state(provider) {
            PoolQuota::Ok => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: base.to_owned(),
                stderr: String::new(),
            }),
            PoolQuota::ExceededUsage => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: with_used_percent(base, 95.0),
                stderr: String::new(),
            }),
        }
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let base = match (provider, window) {
            (Provider::Codex, _) => {
                include_str!("../../../../../tests/fixtures/codexbar/codex_guard_ok.json")
            }
            (Provider::Antigravity, _) => {
                include_str!("../../../../../tests/fixtures/codexbar/antigravity_guard_ok.json")
            }
            (Provider::Cursor, GuardWindow::Session) => {
                include_str!("../../../../../tests/fixtures/codexbar/cursor_guard_session_ok.json")
            }
            (Provider::Cursor, GuardWindow::Weekly) => {
                include_str!("../../../../../tests/fixtures/codexbar/cursor_guard_weekly_ok.json")
            }
        };
        match self.state(provider) {
            PoolQuota::Ok => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: base.to_owned(),
                stderr: String::new(),
            }),
            PoolQuota::ExceededUsage => Ok(CommandOutput {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "usage exceeded".to_owned(),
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

fn configure_optional_model_profiles(
    harness: &mut Harness,
    profiles: &[&str],
    agy_model: Option<&str>,
    codex_model: Option<&str>,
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
    let agy_model_line = agy_model.map_or_else(String::new, |model| format!("model = {model:?}\n"));
    let codex_model_line =
        codex_model.map_or_else(String::new, |model| format!("model = {model:?}\n"));
    fs::write(
        path,
        format!(
            "{body}\n[profiles.agy]\nharness = \"agy\"\n{agy_model_line}provider_pool = \"antigravity\"\n\n[profiles.codex]\nharness = \"codex\"\n{codex_model_line}provider_pool = \"codex\"\n"
        ),
    )?;
    harness.config()?.configure_policy(&mut harness.policy)?;
    Ok(())
}

#[test]
fn ordered_profiles_with_omitted_model_launch_codex_and_agy_without_model_flag() -> TestResult {
    for (agy_model, codex_model, agy_quota, expected_kind, expected_model) in [
        (None, None, PoolQuota::Ok, "agy", None),
        (None, None, PoolQuota::ExceededUsage, "codex", None),
        (
            Some("gemini-4-neon-high"),
            None,
            PoolQuota::Ok,
            "agy",
            Some("gemini-4-neon-high"),
        ),
        (
            Some("gemini-4-neon-high"),
            None,
            PoolQuota::ExceededUsage,
            "codex",
            None,
        ),
        (
            None,
            Some("gpt-5"),
            PoolQuota::ExceededUsage,
            "codex",
            Some("gpt-5"),
        ),
    ] {
        let mut h = Harness::new(false)?;
        configure_optional_model_profiles(&mut h, &["agy", "codex"], agy_model, codex_model)?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        let quota = ConfigurableQuota {
            codex: PoolQuota::Ok,
            antigravity: agy_quota,
            cursor: PoolQuota::Ok,
        };
        let (report, _) = run_two_passes(&h, &quota, &dispatcher)?;
        assert_eq!(report.sent_decisions.len(), 1);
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
        match expected_model {
            Some(model) => {
                assert!(start.1.windows(2).any(|pair| pair == ["--model", model]));
            }
            None => {
                assert!(
                    !start.1.iter().any(|arg| arg == "--" || arg == "--model"),
                    "unexpected model passthrough in {:?}",
                    start.1
                );
            }
        }
    }
    Ok(())
}
