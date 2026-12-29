use std::{error::Error, fs, path::Path};

use agent_supervisor_domain::{AdapterId, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunPolicies, RunReport, dispatch::WorkflowDispatcher,
    run_pass_with_planning,
};

use crate::fakes::{StaticHerdr, StubAdapter};

use super::{
    dispatch_support::{Commands, Harness, TestResult, WORK},
    explain_json, explain_text,
    quota::{ConfigurableQuota, PoolQuota},
    top_view,
};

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
) -> Result<(RunReport, Timestamp), Box<dyn Error>> {
    let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let herdr = StaticHerdr::ok()?;
    let source = StubAdapter::ok(adapter);
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let t1 = Timestamp::parse("2026-12-15T14:02:00Z")?;
    run_pass_with_planning(
        &h.store,
        t0,
        &herdr,
        &[&source],
        quota,
        dispatcher,
        &policies,
    )?;
    let report = run_pass_with_planning(
        &h.store,
        t1.clone(),
        &herdr,
        &[&source],
        quota,
        dispatcher,
        &policies,
    )?;
    Ok((report, t1))
}

fn assert_explain_and_top_report_fallback(state_dir: &Path, at: &Timestamp) -> TestResult {
    let explain_stdout = explain_text(state_dir, at)?;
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

    let explained = explain_json(state_dir, at)?;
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

    let top_stdout = top_view(state_dir, "queue", at)?;
    assert!(top_stdout.contains("agent cursor"), "{top_stdout}");
    assert!(top_stdout.contains("agy: QUOTA_EXCEEDED"), "{top_stdout}");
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

        let state_dir = h.root.join("state");
        for view in ["queue", "attention"] {
            let top_stdout = top_view(&state_dir, view, &at)?;
            assert!(
                top_stdout.contains(expected_reason.as_str()),
                "view={view}\n{top_stdout}"
            );
            assert!(
                top_stdout.contains("agy: QUOTA_EXCEEDED"),
                "view={view}\n{top_stdout}"
            );
        }

        let explain_stdout = explain_text(&state_dir, &at)?;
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
