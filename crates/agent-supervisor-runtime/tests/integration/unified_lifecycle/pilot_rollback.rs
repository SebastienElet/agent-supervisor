use std::fs;

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    AgentStatus, CoordinatorId, HerdrId, RepositoryId,
    lifecycle::{IntentionKind, ObservedSession, ProbeOutcome},
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_runtime::{
    lifecycle::{ExternalProbeResult, GithubLifecycleRuntime},
    run::{
        execute_run_pass_with_lifecycle,
        sources::{RunSources, SourceOverrides},
    },
};
use agent_supervisor_store::{
    lifecycle::IntentionTarget,
    store::{DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode},
};

use super::{
    pilot_fixtures::{
        OkCodexbar, RecordingLegacyDispatcher, default_options, github_issues_with_open_pr_adapter,
        herdr_with_single_agent, policy_with_mode,
    },
    *,
};

#[test]
fn pilot_recovers_crashed_dispatched_intention_idempotently_without_duplicate_launch() -> TestResult
{
    let dir = TempDir::new("pilot-crash-restart")?;
    let store = dir.store();
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let id42 = work_item(REPO, "42", 1)?;

    let lock = acquire_lock(&store)?;
    let mut crashed = MachineState::empty(RunMode::Live, t0.clone());
    crashed
        .lifecycles_mut()
        .entry_or_create(id42.clone(), t0.clone());
    let intention = crashed.lifecycles_mut().register_pending_intention(
        &id42,
        IntentionKind::StartSession,
        CoordinatorId::parse("supervisor-live")?,
        IntentionTarget {
            branch: Some("issue-42-workflow".to_owned()),
            ..IntentionTarget::default()
        },
        t0.clone(),
        300,
    )?;
    crashed.lifecycles_mut().mark_intention_dispatched(
        &id42,
        intention.fencing_token(),
        None,
        t0,
    )?;
    lock.save_state(&crashed)?;
    lock.release()?;

    let policy = policy_with_mode(REPO, GithubLifecycleMode::Pilot)?;
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let port = RecordingPort::default();
    port.probe_results
        .borrow_mut()
        .push_back(ExternalProbeResult {
            outcome: ProbeOutcome::EffectObserved,
            observed_session: Some(ObservedSession::Live {
                terminal_id: HerdrId::parse("term-42")?,
                session_id: None,
                status: AgentStatus::Working,
                completion_seq: Some(0),
            }),
            observed_pr: None,
        });
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };
    let gh = StaticGithub {
        result: github_issues_adapter(REPO, &[42], t1.clone())?,
    };
    let herdr = StaticHerdr {
        snapshot: herdr_with_single_agent("term-42", REPO, 42, "working", Some(0))?,
    };
    let report = execute_run_pass_with_lifecycle(
        &store,
        t1,
        &herdr,
        &[&gh],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&policy, &wakeup),
    )
    .result?;

    let pilot = report.github_lifecycle_pilot.as_ref().ok_or("pilot")?;
    assert_eq!(pilot.external_effects_attempted, 0);
    assert_eq!(port.probe_calls.borrow().len(), 1);
    assert!(port.launch_calls.borrow().is_empty());
    assert!(legacy_dispatcher.batches.borrow().is_empty());
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies config.toml pilot opt-in, live launch, rollback to legacy, and handoff of unstarted ticket"
)]
fn pilot_rollback_to_legacy_hands_back_unstarted_work_without_relaunching_active_pilot_ticket()
-> TestResult {
    let dir = TempDir::new("pilot-rollback")?;
    let checkout_dir = dir.0.join("repo");
    fs::create_dir_all(&checkout_dir)?;
    let config_path = dir.0.join("config.toml");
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
lifecycle_mode = "pilot"
"#,
            checkout_dir.display()
        ),
    )?;
    let loaded_pilot = RunSources::load(&SourceOverrides {
        config: Some(config_path.clone()),
        ..SourceOverrides::default()
    })?;
    assert!(
        loaded_pilot
            .planning
            .is_github_pilot(&RepositoryId::parse(REPO)?)
    );

    let store = dir.store();
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh0 = StaticGithub {
        result: github_issues_adapter(REPO, &[42, 43], t0.clone())?,
    };
    let herdr_empty = StaticHerdr::empty()?;
    let pass1 = execute_run_pass_with_lifecycle(
        &store,
        t0,
        &herdr_empty,
        &[&gh0],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&loaded_pilot.planning, &wakeup),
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
    assert!(legacy_dispatcher.batches.borrow().is_empty());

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
lifecycle_mode = "legacy"
"#,
            checkout_dir.display()
        ),
    )?;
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
    let gh1 = StaticGithub {
        result: github_issues_with_open_pr_adapter(
            REPO,
            &[42, 43],
            42,
            101,
            head.as_str(),
            "OPEN",
            t1.clone(),
        )?,
    };
    let pass2 = execute_run_pass_with_lifecycle(
        &store,
        t1,
        &herdr_empty,
        &[&gh1],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&loaded_legacy.planning, &wakeup),
    )
    .result?;
    assert!(pass2.github_lifecycle_pilot.is_none());
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert_eq!(legacy_dispatcher.batches.borrow().len(), 1);
    let batches = legacy_dispatcher.batches.borrow();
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
    let dir = TempDir::new("pilot-rollback-pending-decision")?;
    let store = dir.store();
    let pilot_policy = policy_with_mode(REPO, GithubLifecycleMode::Pilot)?;
    let mut legacy_policy = policy_with_mode(REPO, GithubLifecycleMode::Legacy)?;
    legacy_policy.caps.active_per_repo = 2;
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh0 = StaticGithub {
        result: github_issues_adapter(REPO, &[42], t0.clone())?,
    };
    let herdr_empty = StaticHerdr::empty()?;
    execute_run_pass_with_lifecycle(
        &store,
        t0,
        &herdr_empty,
        &[&gh0],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&pilot_policy, &wakeup),
    )
    .result?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(legacy_dispatcher.batches.borrow().is_empty());

    let t1 = ts("2026-12-28T10:01:00Z")?;
    let ticket_event = gh0.result.tickets().first().ok_or("ticket 42")?.event_id();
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

    let gh1 = StaticGithub {
        result: github_issues_adapter(REPO, &[42, 43], t1.clone())?,
    };
    let ticket_43_event = gh1
        .result
        .tickets()
        .iter()
        .find(|t| t.key().as_str() == format!("{REPO}#43"))
        .ok_or("ticket 43")?
        .event_id();
    let herdr_active = StaticHerdr {
        snapshot: herdr_with_single_agent("term-42", REPO, 42, "working", Some(0))?,
    };
    let pass_after_rollback = execute_run_pass_with_lifecycle(
        &store,
        t1,
        &herdr_active,
        &[&gh1],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&legacy_policy, &wakeup),
    )
    .result?;
    assert!(pass_after_rollback.github_lifecycle_pilot.is_none());
    assert_eq!(port.launch_calls.borrow().len(), 1);
    let batches = legacy_dispatcher.batches.borrow();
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
