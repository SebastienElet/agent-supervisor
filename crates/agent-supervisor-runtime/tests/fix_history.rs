#[path = "../../../tests/incidents_support/mod.rs"]
mod incidents_support;

use agent_supervisor_runtime::incidents::publish;
use agent_supervisor_store::incidents::{
    Evidence, FixAssessment, FixScope, IncidentState, ValidatedFix,
};
use incidents_support::{MemoryForge, TestResult, observation, setup, time};

fn remember(scope: FixScope) -> Result<(IncidentState, ValidatedFix), Box<dyn std::error::Error>> {
    let (mut state, config, policy) = setup()?;
    publish(
        &mut state,
        &config,
        &policy,
        &MemoryForge::default(),
        &mut |_| Ok(()),
    )?;
    let incident = state.incidents.values().next().ok_or("incident")?;
    let fix = ValidatedFix {
        fingerprint: incident.fingerprint.clone(),
        step: incident.step.clone(),
        component: incident.evidence.component().into(),
        source: incident.source.clone(),
        repository: config.target,
        pull_request: 19,
        merged_at: time(1)?,
        merge_commit: "a".repeat(40),
        regression_test: "unacknowledged_start_survives_restart".into(),
        scope,
        fixed_version: "0.4.0".into(),
    };
    let id = incident.id.clone();
    state.record_fix(&id, fix.clone())?;
    Ok((state, fix))
}

#[test]
fn history_is_a_version_checked_lead_and_never_qualifies_unknown_evidence() -> TestResult {
    let (state, _) = remember(FixScope::Harness)?;
    for (version, evidence, assessment) in [
        (
            "0.3.9",
            Evidence::StartUnverified,
            FixAssessment::UpgradeRequired,
        ),
        (
            "0.4.0",
            Evidence::StartUnverified,
            FixAssessment::PossibleRecurrence,
        ),
        (
            "0.10.0",
            Evidence::StartUnverified,
            FixAssessment::PossibleRecurrence,
        ),
        (
            "unknown",
            Evidence::StartUnverified,
            FixAssessment::VersionUnknown,
        ),
        ("0.4.0", Evidence::Unknown, FixAssessment::SimilarBlockage),
    ] {
        let mut obs = observation("next")?;
        obs.task = "acme-corp/service#43".into();
        obs.harness_version = version.into();
        obs.evidence = evidence;
        let mut replay: IncidentState = serde_json::from_str(&serde_json::to_string(&state)?)?;
        replay.observe(&[obs], &time(2)?)?;
        let next = replay
            .incidents
            .values()
            .find(|incident| incident.task.ends_with("#43"))
            .ok_or("next")?;
        assert_eq!(next.history.first().ok_or("lead")?.assessment, assessment);
        assert_eq!(next.evidence, evidence);
        assert_eq!(
            replay.metrics().post_deployment_recurrences,
            usize::from(assessment == FixAssessment::PossibleRecurrence)
        );
    }
    Ok(())
}

#[test]
fn scope_step_fingerprint_and_merge_time_bound_history() -> TestResult {
    for scope in [FixScope::Harness, FixScope::Repository] {
        let (state, _) = remember(scope)?;
        let mut obs = observation("next")?;
        obs.source = Some(agent_supervisor_domain::RepositoryId::parse(
            "acme-corp/other",
        )?);
        assert_eq!(
            state.consult(&obs, &time(2)?).len(),
            usize::from(scope == FixScope::Harness)
        );
        obs.source = observation("next")?.source;
        assert!(state.consult(&obs, &time(0)?).is_empty());
        obs.step = "review".into();
        assert!(state.consult(&obs, &time(2)?).is_empty());
        obs.step = "implement".into();
        obs.evidence = Evidence::MissingPullRequest;
        assert!(state.consult(&obs, &time(2)?).is_empty());
    }
    Ok(())
}

#[test]
fn recording_replays_are_idempotent_and_invalid_or_conflicting_metadata_preserves_memory()
-> TestResult {
    let (mut state, fix) = remember(FixScope::Repository)?;
    let id = state.incidents.keys().next().ok_or("incident")?.clone();
    state.record_fix(&id, fix.clone())?;
    assert_eq!(state.fixes.len(), 1);
    for invalid in [
        "version",
        "commit",
        "test",
        "fingerprint",
        "repository",
        "conflict",
        "number",
        "unqualified",
    ] {
        let mut next = fix.clone();
        match invalid {
            "version" => next.fixed_version = "0.04.0".into(),
            "commit" => next.merge_commit.clear(),
            "test" => next.regression_test = "\n".into(),
            "fingerprint" => next.fingerprint = "b".repeat(64),
            "repository" => {
                next.repository = agent_supervisor_domain::RepositoryId::parse("acme-corp/other")?;
            }
            "number" => next.pull_request = 0,
            "unqualified" => {
                state.incidents.get_mut(&id).ok_or("incident")?.evidence = Evidence::Unknown;
            }
            _ => next.regression_test = "different_test".into(),
        }
        let before = state.clone();
        assert!(state.record_fix(&id, next).is_err(), "accepted {invalid}");
        assert_eq!(state, before);
    }
    Ok(())
}

#[test]
fn upgrading_during_a_blockage_starts_a_versioned_occurrence_without_reclassifying_history()
-> TestResult {
    let (mut state, _) = remember(FixScope::Harness)?;
    let mut obs = observation("1")?;
    state.observe(&[obs.clone()], &time(2)?)?;
    assert_eq!(state.metrics().post_deployment_recurrences, 0);
    obs.harness_version = "0.4.0".into();
    state.observe(&[obs.clone()], &time(3)?)?;
    state.observe(&[obs], &time(4)?)?;
    assert_eq!(state.incidents.len(), 2);
    assert_eq!(state.metrics().post_deployment_recurrences, 1);
    assert_eq!(state.metrics().blocked_seconds, 240);
    Ok(())
}

#[test]
fn recurrence_publication_references_only_safe_fix_metadata() -> TestResult {
    let (mut state, mut fix) = remember(FixScope::Harness)?;
    let id = state.incidents.keys().next().ok_or("incident")?.clone();
    state.fixes.clear();
    fix.regression_test = "private-project secret=synthetic-secret".into();
    state.record_fix(&id, fix)?;
    let (_, config, policy) = setup()?;
    let mut obs = observation("next")?;
    obs.task = "acme-corp/service#43".into();
    obs.harness_version = "0.4.0".into();
    state.observe(&[obs], &time(2)?)?;
    let forge = MemoryForge::default();
    forge.cut.set(true);
    let mut durable = state.clone();
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |s| {
            durable = s.clone();
            Ok(())
        })
        .is_err()
    );
    forge.cut.set(false);
    publish(&mut durable, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(forge.writes.borrow().len(), 1);
    let writes = forge.writes.borrow();
    let body = &writes.first().ok_or("publication")?.body;
    assert!(body.contains("Previous validated fix: PR #19; fixed version 0.4.0"));
    assert!(body.contains("possible recurrence"));
    assert!(!body.contains("private-project"));
    assert!(!body.contains("synthetic-secret"));
    Ok(())
}

#[test]
fn legacy_state_preserves_publication_and_does_not_invent_task_denominators() -> TestResult {
    let (state, _) = remember(FixScope::Harness)?;
    let mut legacy = serde_json::to_value(&state)?;
    let object = legacy.as_object_mut().ok_or("state")?;
    object.remove("fixes");
    object.remove("tasks_by_version");
    object.remove("tasks_by_build");
    for incident in object
        .get_mut("incidents")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("incidents")?
        .values_mut()
    {
        let entry = incident.as_object_mut().ok_or("incident")?;
        entry.remove("history");
        entry.remove("harness_build_id");
    }
    let mut restored: IncidentState = serde_json::from_value(legacy)?;
    assert!(restored.fixes.is_empty());
    assert!(restored.tasks_by_version.is_empty());
    assert!(restored.tasks_by_build.is_empty());
    assert!(
        restored
            .incidents
            .values()
            .all(|incident| incident.harness_build_id.is_none())
    );
    assert_eq!(restored.intents, state.intents);
    assert_eq!(restored.active, state.active);
    let metrics = restored.metrics();
    assert_eq!(
        metrics
            .by_version
            .get("0.3.0")
            .ok_or("version")?
            .incidents_per_100_tasks,
        None
    );
    let unknown_build = metrics
        .by_build
        .iter()
        .find(|entry| entry.version == "0.3.0" && entry.build_id.is_none())
        .ok_or("unknown build")?;
    assert_eq!(unknown_build.tasks, 0);
    assert_eq!(unknown_build.incidents_per_100_tasks, None);
    let (_, config, policy) = setup()?;
    let forge = MemoryForge::default();
    publish(&mut restored, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert!(forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn version_rates_include_healthy_tasks_and_deduplicate_replayed_observations() -> TestResult {
    let mut state = IncidentState::default();
    for number in 0..100 {
        for _ in 0..10 {
            state.record_task(&format!("acme-corp/service#{number}"), "0.4.0");
        }
    }
    let mut obs = observation("1")?;
    obs.harness_version = "0.4.0".into();
    state.observe(&[obs.clone()], &time(0)?)?;
    state.observe(&[obs], &time(1)?)?;
    state.record_task("acme-corp/service#42", "0.10.0");
    state.record_task("acme-corp/service#42", "unknown");
    let metrics = state.metrics();
    let current = metrics.by_version.get("0.4.0").ok_or("version")?;
    assert_eq!(current.tasks, 100);
    assert_eq!(current.incidents_per_100_tasks, Some(1.0));
    assert_eq!(metrics.by_version.get("0.10.0").ok_or("version")?.tasks, 1);
    assert_eq!(metrics.by_version.len(), 2);
    assert!(
        state
            .tasks_by_version
            .values()
            .flatten()
            .all(|task| !task.contains("acme-corp"))
    );
    Ok(())
}

#[test]
fn qualification_consults_the_incident_step_and_does_not_rewrite_its_origin() -> TestResult {
    let (mut state, _) = remember(FixScope::Harness)?;
    let mut obs = observation("next")?;
    obs.task = "acme-corp/service#43".into();
    obs.harness_version = "0.4.0".into();
    obs.evidence = Evidence::Unknown;
    state.observe(&[obs.clone()], &time(2)?)?;
    obs.step = "review".into();
    obs.evidence = Evidence::StartUnverified;
    state.observe(&[obs], &time(3)?)?;
    let next = state
        .incidents
        .values()
        .find(|incident| incident.task.ends_with("#43"))
        .ok_or("next")?;
    assert_eq!(next.step, "implement");
    assert_eq!(
        next.history.first().ok_or("lead")?.assessment,
        FixAssessment::PossibleRecurrence
    );
    Ok(())
}

#[test]
fn build_identifiers_never_override_numeric_version_comparisons_for_fix_memory() -> TestResult {
    let (mut state, _) = remember(FixScope::Harness)?;
    for (minute, task, version, build_id, expected) in [
        (
            2,
            "acme-corp/service#43",
            "0.3.9",
            Some("2cda288"),
            FixAssessment::UpgradeRequired,
        ),
        (
            3,
            "acme-corp/service#44",
            "0.4.0",
            Some("e077986"),
            FixAssessment::PossibleRecurrence,
        ),
        (
            4,
            "acme-corp/service#45",
            "0.4.0",
            Some("2cda288"),
            FixAssessment::PossibleRecurrence,
        ),
        (
            5,
            "acme-corp/service#46",
            "0.4.0",
            None,
            FixAssessment::PossibleRecurrence,
        ),
    ] {
        let mut obs = observation("next")?;
        obs.task = task.into();
        obs.harness_version = version.into();
        obs.harness_build_id = build_id.map(str::to_owned);
        state.observe(&[obs], &time(minute)?)?;
        let recorded = state
            .incidents
            .values()
            .find(|incident| incident.task == task)
            .ok_or("recorded incident")?;
        assert_eq!(recorded.harness_build_id.as_deref(), build_id);
        assert_eq!(recorded.history.first().ok_or("lead")?.assessment, expected);
    }

    let metrics = state.metrics();
    let v040 = metrics.by_version.get("0.4.0").ok_or("v0.4.0 metrics")?;
    assert_eq!(v040.occurrences, 3);
    assert_eq!(v040.tasks, 3);
    assert_eq!(
        metrics
            .by_build
            .iter()
            .filter(|entry| entry.version == "0.4.0")
            .count(),
        3
    );
    Ok(())
}
