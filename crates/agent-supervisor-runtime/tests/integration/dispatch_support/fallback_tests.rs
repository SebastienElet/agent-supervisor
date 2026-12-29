#[path = "fallback_tests/quota.rs"]
mod quota;

use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::Reason;
use agent_supervisor_process::route::Agent;
use agent_supervisor_runtime::run::{RunPolicies, RunReport, preview_pass, run_pass_with_planning};

use super::{
    dispatch_support::{harness::EmptyHerdr, minute_ts},
    *,
};
use quota::{ConfigurableQuota, PoolQuota};

fn configure_profiles(harness: &mut Harness, profiles: &[&str], section: &str) -> TestResult {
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

fn run_two_passes(
    h: &Harness,
    quota: &dyn CodexbarRunner,
    dispatcher: &WorkflowDispatcher<Commands>,
) -> Result<(RunReport, Timestamp), Box<dyn std::error::Error>> {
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

fn assert_start_call(
    commands: &Commands,
    expected_kind: &str,
    expected_model: Option<&str>,
) -> TestResult {
    let calls = commands.calls.borrow();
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
        Some(model) => assert!(start.1.windows(2).any(|pair| pair == ["--model", model])),
        None => assert!(
            !start.1.iter().any(|arg| arg == "--" || arg == "--model"),
            "unexpected model passthrough in {:?}",
            start.1
        ),
    }
    Ok(())
}

#[test]
fn configured_profile_order_overrides_legacy_default_and_launches_first_eligible() -> TestResult {
    let section = r#"[profiles.agy]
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
        configure_profiles(&mut h, &order, section)?;
        let dispatcher = h.dispatcher()?;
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
        assert_start_call(&dispatcher.commands, expected_kind, Some(expected_model))?;
    }
    Ok(())
}

#[test]
fn preview_pass_and_legacy_step_without_profile_list_preserve_existing_routing() -> TestResult {
    let h = Harness::new(false)?;
    h.save_state()?;
    let source = h.github_source()?;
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
        Some(Agent::Agy)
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
        let agy_line = agy_model.map_or_else(String::new, |model| format!("model = {model:?}\n"));
        let codex_line =
            codex_model.map_or_else(String::new, |model| format!("model = {model:?}\n"));
        let section = format!(
            "[profiles.agy]\nharness = \"agy\"\n{agy_line}provider_pool = \"antigravity\"\n\n[profiles.codex]\nharness = \"codex\"\n{codex_line}provider_pool = \"codex\"\n"
        );
        configure_profiles(&mut h, &["agy", "codex"], &section)?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        let quota = ConfigurableQuota {
            codex: PoolQuota::Ok,
            antigravity: agy_quota,
            cursor: PoolQuota::Ok,
        };
        let (report, _) = run_two_passes(&h, &quota, &dispatcher)?;
        assert_eq!(report.sent_decisions.len(), 1);
        assert_start_call(&dispatcher.commands, expected_kind, expected_model)?;
    }
    Ok(())
}
