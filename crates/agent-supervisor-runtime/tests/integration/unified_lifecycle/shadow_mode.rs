use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    NonEmptyText,
    lifecycle::{ObservedCheckout, WorkItemCommand},
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_runtime::{
    lifecycle::{
        CheckoutInspection, GithubLifecycleRuntime, ShadowAction, ShadowDivergenceSeverity,
    },
    observations::Observations,
    run::execute_run_pass_with_lifecycle,
};

use super::{
    pilot_fixtures::{
        OkCodexbar, RecordingLegacyDispatcher, default_options, degraded_github_adapter,
        github_issues_with_open_pr_adapter, herdr_with_single_agent,
        herdr_with_unresolved_workspace, policy_with_mode,
    },
    *,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises three-pass reference GitHub path in shadow mode with durable observation history"
)]
fn shadow_mode_has_zero_divergences_on_reference_path_and_no_duplicate_external_effects()
-> TestResult {
    let dir = TempDir::new("shadow-ref-path")?;
    let store = dir.store();
    let policy = policy_with_mode(REPO, GithubLifecycleMode::Shadow)?;
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let unified_port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&unified_port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh0 = StaticGithub {
        result: github_issues_adapter(REPO, &[42], t0.clone())?,
    };
    let herdr0 = StaticHerdr::empty()?;
    let pass1 = execute_run_pass_with_lifecycle(
        &store,
        t0,
        &herdr0,
        &[&gh0],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&policy, &wakeup),
    )
    .result?;
    let shadow1 = pass1
        .github_lifecycle_shadow
        .as_ref()
        .ok_or("shadow report")?;
    assert_eq!(shadow1.evaluated_items, 1);
    assert_eq!(shadow1.matching_items, 1);
    assert_eq!(shadow1.divergence_count, 0);
    let item1 = shadow1.items.first().ok_or("shadow1 item")?;
    assert_eq!(item1.legacy_action, ShadowAction::Launch);
    assert_eq!(item1.unified_action, ShadowAction::Launch);
    assert!(pass1.github_lifecycle_pilot.is_none());
    assert!(unified_port.launch_calls.borrow().is_empty());
    assert!(unified_port.cleanup_calls.borrow().is_empty());
    assert!(unified_port.probe_calls.borrow().is_empty());

    let t1 = ts("2026-12-28T10:01:00Z")?;
    let gh1 = StaticGithub {
        result: github_issues_adapter(REPO, &[42], t1.clone())?,
    };
    let herdr1 = StaticHerdr {
        snapshot: herdr_with_single_agent("term-42", REPO, 42, "working", Some(0))?,
    };
    let pass2 = execute_run_pass_with_lifecycle(
        &store,
        t1,
        &herdr1,
        &[&gh1],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&policy, &wakeup),
    )
    .result?;
    let shadow2 = pass2
        .github_lifecycle_shadow
        .as_ref()
        .ok_or("shadow report pass2")?;
    assert_eq!(shadow2.evaluated_items, 1);
    assert_eq!(shadow2.divergence_count, 0);
    let item2 = shadow2.items.first().ok_or("shadow2 item")?;
    assert_eq!(item2.legacy_action, ShadowAction::NoOp);
    assert_eq!(item2.unified_action, ShadowAction::NoOp);
    assert!(unified_port.launch_calls.borrow().is_empty());

    let t2 = ts("2026-12-28T10:05:00Z")?;
    let head = sha('a')?;
    let gh2 = StaticGithub {
        result: github_issues_with_open_pr_adapter(
            REPO,
            &[42],
            42,
            101,
            head.as_str(),
            "OPEN",
            t2.clone(),
        )?,
    };
    let pass3 = execute_run_pass_with_lifecycle(
        &store,
        t2,
        &herdr0,
        &[&gh2],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&policy, &wakeup),
    )
    .result?;
    let shadow3 = pass3
        .github_lifecycle_shadow
        .as_ref()
        .ok_or("shadow report pass3")?;
    assert_eq!(shadow3.evaluated_items, 1);
    assert_eq!(shadow3.divergence_count, 0);
    let item3 = shadow3.items.first().ok_or("shadow3 item")?;
    assert_eq!(item3.legacy_action, ShadowAction::NoOp);
    assert_eq!(item3.unified_action, ShadowAction::NoOp);
    assert!(unified_port.launch_calls.borrow().is_empty());
    assert!(legacy_dispatcher.batches.borrow().is_empty());

    let obs = Observations::load(store.paths())?;
    let history = obs
        .github_lifecycle
        .and_then(|h| h.shadow)
        .ok_or("shadow history persisted")?;
    assert_eq!(history.total_passes, 3);
    assert_eq!(history.total_items_evaluated, 3);
    assert_eq!(history.total_matching_items, 3);
    assert_eq!(history.total_divergences, 0);
    Ok(())
}

#[test]
fn shadow_mode_logs_and_counts_structured_divergence_without_external_effects() -> TestResult {
    let dir = TempDir::new("shadow-divergence")?;
    let store = dir.store();
    let policy = policy_with_mode(REPO, GithubLifecycleMode::Shadow)?;
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let unified_port = RecordingPort::default();
    let id42 = work_item(REPO, "42", 1)?;

    let mut inspector = MapCheckoutInspector::absent();
    inspector.inspections.insert(
        id42,
        CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
            branch: NonEmptyText::parse("issue-42-workflow")?,
        }),
    );
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&unified_port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh = StaticGithub {
        result: github_issues_adapter(REPO, &[42], t0.clone())?,
    };
    let herdr = StaticHerdr::empty()?;
    let report = execute_run_pass_with_lifecycle(
        &store,
        t0,
        &herdr,
        &[&gh],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&policy, &wakeup),
    )
    .result?;

    let shadow = report
        .github_lifecycle_shadow
        .as_ref()
        .ok_or("shadow report")?;
    assert_eq!(shadow.evaluated_items, 1);
    assert_eq!(shadow.matching_items, 0);
    assert_eq!(shadow.divergence_count, 1);
    assert_eq!(shadow.critical_divergence_count, 1);
    assert_eq!(shadow.divergences.len(), 1);
    let div = shadow.divergences.first().ok_or("shadow divergence")?;
    assert_eq!(div.work_key, format!("{REPO}#42"));
    assert_eq!(div.severity, ShadowDivergenceSeverity::Critical);
    assert_eq!(div.legacy_action, ShadowAction::Launch);
    assert_eq!(div.unified_action, ShadowAction::Escalate);
    assert!(matches!(
        div.unified_command,
        WorkItemCommand::EscalateToHuman { .. }
    ));
    assert!(unified_port.launch_calls.borrow().is_empty());
    assert!(unified_port.cleanup_calls.borrow().is_empty());

    let obs = Observations::load(store.paths())?;
    let history = obs
        .github_lifecycle
        .and_then(|h| h.shadow)
        .ok_or("shadow history")?;
    assert_eq!(history.total_divergences, 1);
    assert_eq!(history.total_critical_divergences, 1);
    assert_eq!(history.recent_divergences.len(), 1);
    assert_eq!(
        history
            .recent_divergences
            .first()
            .map(|r| r.divergence.work_key.as_str()),
        Some(format!("{REPO}#42").as_str())
    );
    Ok(())
}

#[test]
fn shadow_mode_suspends_on_unknown_observations_with_zero_external_effects() -> TestResult {
    let dir = TempDir::new("shadow-unknown")?;
    let store = dir.store();
    let policy = policy_with_mode(REPO, GithubLifecycleMode::Shadow)?;
    let wakeup = WakeupPolicy::default();
    let legacy_dispatcher = RecordingLegacyDispatcher::default();
    let unified_port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&unified_port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh_degraded = StaticGithub {
        result: degraded_github_adapter(REPO, &[42], t0.clone())?,
    };
    let herdr_unresolved = StaticHerdr {
        snapshot: herdr_with_unresolved_workspace()?,
    };
    let report = execute_run_pass_with_lifecycle(
        &store,
        t0,
        &herdr_unresolved,
        &[&gh_degraded],
        &OkCodexbar,
        &legacy_dispatcher,
        None,
        Some(&runtime),
        default_options(&policy, &wakeup),
    )
    .result?;

    let shadow = report
        .github_lifecycle_shadow
        .as_ref()
        .ok_or("shadow report")?;
    assert_eq!(shadow.evaluated_items, 1);
    assert_eq!(shadow.divergence_count, 0);
    let item = shadow.items.first().ok_or("shadow unknown item")?;
    assert_eq!(item.unified_action, ShadowAction::Suspend);
    assert!(matches!(
        item.unified_command,
        WorkItemCommand::Suspend { .. }
    ));
    assert!(unified_port.launch_calls.borrow().is_empty());
    assert!(unified_port.cleanup_calls.borrow().is_empty());
    assert!(legacy_dispatcher.batches.borrow().is_empty());
    Ok(())
}
