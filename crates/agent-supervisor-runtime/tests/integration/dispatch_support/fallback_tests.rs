use agent_supervisor_planning::Reason;
use agent_supervisor_process::route::Agent;
use agent_supervisor_runtime::run::{RunPolicies, preview_pass};

use crate::quota_support::{ConfigurableQuota, PoolQuota};

use super::{
    dispatch_support::{
        harness::EmptyHerdr,
        scenario_fixtures::{STANDARD_PROFILES_TOML, configure_profiles, run_two_passes},
    },
    *,
};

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
        configure_profiles(&mut h, &order, STANDARD_PROFILES_TOML)?;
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
