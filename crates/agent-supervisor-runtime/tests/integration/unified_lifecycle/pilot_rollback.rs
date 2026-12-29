use std::fs;

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{NonEmptyText, RepositoryId};
use agent_supervisor_runtime::{
    lifecycle::GithubLifecycleRuntime,
    run::sources::{RunSources, SourceOverrides},
};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};

use super::{
    MapCheckoutInspector, REPO, RecordingDispatcher, RecordingPort, StaticAdapter, StaticHerdr,
    TestResult, acquire_lock, github_issues_adapter, live_store,
    pilot_fixtures::{
        github_issues_with_open_pr_adapter, herdr_with_single_agent, policy_with_mode,
        run_lifecycle_pass,
    },
    sha, temp_root, ts,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies config.toml pilot opt-in, live launch, rollback to legacy, and handoff of unstarted ticket"
)]
fn pilot_rollback_to_legacy_hands_back_unstarted_work_without_relaunching_active_pilot_ticket()
-> TestResult {
    let dir = temp_root("pilot-rollback")?;
    let checkout_dir = dir.join("repo");
    fs::create_dir_all(&checkout_dir)?;
    let config_path = dir.join("config.toml");
    let write_mode = |mode: &str| {
        fs::write(
            &config_path,
            format!(
                r#"
version = 1
[contexts.work.repositories."{REPO}"]
forge = "github"
policy = "trusted"
user = "work-bot"
checkout = "{}"
lifecycle_mode = "{mode}"
"#,
                checkout_dir.display()
            ),
        )
    };
    write_mode("pilot")?;
    let loaded_pilot = RunSources::load(&SourceOverrides {
        config: Some(config_path.clone()),
        ..SourceOverrides::default()
    })?;
    assert!(
        loaded_pilot
            .planning
            .is_github_pilot(&RepositoryId::parse(REPO)?)
    );

    let store = live_store(&dir);
    let legacy_dispatcher = RecordingDispatcher::accepting();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh0 = StaticAdapter::ok(github_issues_adapter(REPO, &[42, 43], t0.clone())?);
    let herdr_empty = StaticHerdr::ok()?;
    let pass1 = run_lifecycle_pass(
        &store,
        t0,
        &herdr_empty,
        &gh0,
        &legacy_dispatcher,
        &runtime,
        &loaded_pilot.planning,
        None,
    )
    .result?;
    assert_eq!(
        pass1
            .github_lifecycle_pilot
            .as_ref()
            .map(|p| p.external_effects_attempted),
        Some(1)
    );
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(legacy_dispatcher.batches().is_empty());

    write_mode("legacy")?;
    let loaded_legacy = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        ..SourceOverrides::default()
    })?;
    assert!(
        !loaded_legacy
            .planning
            .is_github_pilot(&RepositoryId::parse(REPO)?)
    );

    let t1 = ts("2026-12-28T10:01:00Z")?;
    let head = sha('b')?;
    let gh1 = StaticAdapter::ok(github_issues_with_open_pr_adapter(
        REPO,
        &[42, 43],
        42,
        101,
        head.as_str(),
        "OPEN",
        t1.clone(),
    )?);
    let pass2 = run_lifecycle_pass(
        &store,
        t1,
        &herdr_empty,
        &gh1,
        &legacy_dispatcher,
        &runtime,
        &loaded_legacy.planning,
        None,
    )
    .result?;
    assert!(pass2.github_lifecycle_pilot.is_none());
    assert_eq!(port.launch_calls.borrow().len(), 1);
    let batches = legacy_dispatcher.batches();
    assert_eq!(batches.len(), 1);
    let first_batch = batches.first().ok_or("first legacy batch")?;
    assert_eq!(first_batch.decisions.len(), 1);
    let first_decision = first_batch.decisions.first().ok_or("first decision")?;
    assert!(
        first_decision
            .summary()
            .as_str()
            .contains(&format!("{REPO}#43"))
    );
    assert!(
        !first_decision
            .summary()
            .as_str()
            .contains(&format!("{REPO}#42"))
    );
    Ok(())
}

#[test]
fn pilot_rollback_blocks_residual_pending_ticket_decision_from_diff_pass() -> TestResult {
    let dir = temp_root("pilot-rollback-pending-decision")?;
    let store = live_store(&dir);
    let pilot_policy = policy_with_mode(REPO, GithubLifecycleMode::Pilot)?;
    let mut legacy_policy = policy_with_mode(REPO, GithubLifecycleMode::Legacy)?;
    legacy_policy.caps.active_per_repo = 2;
    let legacy_dispatcher = RecordingDispatcher::accepting();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh0_result = github_issues_adapter(REPO, &[42], t0.clone())?;
    let ticket_event = gh0_result.tickets().first().ok_or("ticket 42")?.event_id();
    let gh0 = StaticAdapter::ok(gh0_result);
    let herdr_empty = StaticHerdr::ok()?;
    run_lifecycle_pass(
        &store,
        t0,
        &herdr_empty,
        &gh0,
        &legacy_dispatcher,
        &runtime,
        &pilot_policy,
        None,
    )
    .result?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(legacy_dispatcher.batches().is_empty());

    let t1 = ts("2026-12-28T10:01:00Z")?;
    let lock = acquire_lock(&store)?;
    let mut persisted = lock.load_state()?.ok_or("persisted state")?;
    persisted.insert_pending_decision(DecisionRecord::new_pending(
        DecisionId::parse("ticket-update-42")?,
        DecisionKind::parse("ticket_update")?,
        vec![ticket_event],
        NonEmptyText::parse(format!("Ticket {REPO}#42 updated during pilot diff pass"))?,
        t1.clone(),
    )?)?;
    lock.save_state(&persisted)?;
    lock.release()?;

    let gh1_result = github_issues_adapter(REPO, &[42, 43], t1.clone())?;
    let ticket_43_event = gh1_result
        .tickets()
        .iter()
        .find(|t| t.key().as_str() == format!("{REPO}#43"))
        .ok_or("ticket 43")?
        .event_id();
    let gh1 = StaticAdapter::ok(gh1_result);
    let herdr_active = StaticHerdr::from_snapshot(herdr_with_single_agent(
        "term-42",
        REPO,
        42,
        "working",
        Some(0),
    )?);
    let pass_after_rollback = run_lifecycle_pass(
        &store,
        t1,
        &herdr_active,
        &gh1,
        &legacy_dispatcher,
        &runtime,
        &legacy_policy,
        None,
    )
    .result?;
    assert!(pass_after_rollback.github_lifecycle_pilot.is_none());
    assert_eq!(port.launch_calls.borrow().len(), 1);
    let batches = legacy_dispatcher.batches();
    let batch = batches.first().ok_or("expected legacy batch for #43")?;
    assert!(
        batch
            .decisions
            .iter()
            .all(|d| d.id().as_str() != "ticket-update-42"),
        "stale pending decision for pilot-active ticket #42 must not dispatch after rollback"
    );
    assert!(
        batch
            .decisions
            .iter()
            .any(|d| d.event_ids().contains(&ticket_43_event)),
        "unstarted ticket #43 must be handed back to legacy after rollback"
    );
    Ok(())
}
