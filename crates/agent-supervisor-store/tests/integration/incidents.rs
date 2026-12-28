use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_store::incidents::{
    DEFAULT_MAX_OBSERVATION_GAP_SECS, Evidence, IncidentState, Observation, Wait, fingerprint,
};
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn observation() -> Result<Observation, Box<dyn std::error::Error>> {
    Ok(Observation {
        task: "acme-corp/service#42".into(),
        epoch: "1".into(),
        source: Some(RepositoryId::parse("acme-corp/service")?),
        step: "implement".into(),
        harness_version: "0.3.0".into(),
        harness_build_id: None,
        attempts: 2,
        blocked: true,
        wait: None,
        evidence: Evidence::StartUnverified,
    })
}
#[test]
fn one_incident_per_blocked_episode_survives_reobservation_and_restart() -> TestResult {
    let mut state = IncidentState::default();
    let mut obs = observation()?;
    let now = Timestamp::parse("2026-01-01T00:00:00Z")?;
    state.observe(&[obs.clone()], &now)?;
    obs.epoch = "2".into();
    state.observe(&[obs.clone()], &now)?;
    state = serde_json::from_str(&serde_json::to_string(&state)?)?;
    state.observe(&[obs.clone()], &Timestamp::parse("2026-01-01T00:01:00Z")?)?;
    assert_eq!(state.incidents.len(), 1);
    assert_eq!(
        state
            .incidents
            .values()
            .next()
            .ok_or("missing incident")?
            .blocked_seconds,
        60
    );
    obs.blocked = false;
    state.observe(&[obs.clone()], &Timestamp::parse("2026-01-01T00:02:00Z")?)?;
    obs.blocked = true;
    obs.epoch = "3".into();
    state.observe(&[obs], &Timestamp::parse("2026-01-01T00:03:00Z")?)?;
    assert_eq!(state.incidents.len(), 2);
    Ok(())
}
#[test]
fn ordinary_waits_never_create_incidents() -> TestResult {
    for wait in [Wait::Ci, Wait::Quota, Wait::Review] {
        let mut state = IncidentState::default();
        let mut obs = observation()?;
        obs.wait = Some(wait);
        state.observe(&[obs], &Timestamp::parse("2026-01-01T00:00:00Z")?)?;
        assert!(state.incidents.is_empty());
    }
    Ok(())
}
#[test]
fn fingerprint_ignores_dates_paths_and_variable_ids() {
    assert_eq!(
        fingerprint("dispatch", "start", "failed 2026-01-01 /tmp/work id=123"),
        fingerprint("dispatch", "start", "failed 2027-06-02 /home/work id=456")
    );
    assert_ne!(
        fingerprint("dispatch", "start", "failed"),
        fingerprint("dispatch", "resume", "failed")
    );
}

#[test]
fn known_observable_fact_qualifies_an_existing_unknown_incident() -> TestResult {
    let mut state = IncidentState::default();
    let mut obs = observation()?;
    obs.evidence = Evidence::Unknown;
    let now = Timestamp::parse("2026-01-01T00:00:00Z")?;
    state.observe(&[obs.clone()], &now)?;
    obs.evidence = Evidence::StartUnverified;
    state.observe(&[obs], &now)?;
    assert_eq!(state.incidents.len(), 1);
    let incident = state.incidents.values().next().ok_or("incident")?;
    assert_eq!(incident.evidence, Evidence::StartUnverified);
    assert_eq!(incident.filtered_errors, [Evidence::StartUnverified.fact()]);
    Ok(())
}

#[test]
fn qualification_distinguishes_project_environment_and_unknown_and_refuses_missing_incidents()
-> TestResult {
    let mut state = IncidentState::default();
    let now = Timestamp::parse("2026-01-01T00:00:00Z")?;
    state.observe(&[observation()?], &now)?;
    let id = state.incidents.keys().next().ok_or("incident")?.clone();
    for (evidence, expected) in [
        (
            Evidence::InfrastructureUnavailable,
            agent_supervisor_store::incidents::Classification::Environment,
        ),
        (
            Evidence::RegressionFailed,
            agent_supervisor_store::incidents::Classification::Project,
        ),
        (
            Evidence::Unknown,
            agent_supervisor_store::incidents::Classification::Uncertain,
        ),
    ] {
        state.qualify(&id, evidence)?;
        assert_eq!(
            state.incidents.get(&id).ok_or("incident")?.evidence.class(),
            expected
        );
    }
    assert!(state.qualify("missing", Evidence::StartUnverified).is_err());
    let before = serde_json::to_string(&state)?;
    assert!(
        state
            .observe(
                &[observation()?],
                &Timestamp::parse("2025-01-01T00:00:00Z")?
            )
            .is_err()
    );
    assert_eq!(before, serde_json::to_string(&state)?);
    Ok(())
}

#[test]
fn distinguishes_local_builds_sharing_one_version_while_preserving_release_aggregates() -> TestResult
{
    let mut state = IncidentState::default();
    state.record_task_for_build("acme-corp/service#41", "0.3.0", Some("e077986"));
    state.record_task_for_build("acme-corp/service#42", "0.3.0", Some("e077986"));
    state.record_task_for_build("acme-corp/service#42", "0.3.0", Some("2cda288"));
    state.record_task_for_build("acme-corp/service#43", "0.3.0", Some("2cda288"));
    state.record_task_for_build("acme-corp/service#44", "0.3.0", None);

    let mut obs_a = observation()?;
    obs_a.harness_build_id = Some("e077986".into());
    state.observe(&[obs_a], &Timestamp::parse("2026-01-01T00:00:00Z")?)?;

    let mut obs_b = observation()?;
    obs_b.harness_build_id = Some("2cda288".into());
    state.observe(&[obs_b], &Timestamp::parse("2026-01-01T00:01:00Z")?)?;

    let mut obs_unknown = observation()?;
    obs_unknown.task = "acme-corp/service#44".into();
    obs_unknown.harness_build_id = Some("feat/invalid-path".into());
    state.observe(&[obs_unknown], &Timestamp::parse("2026-01-01T00:02:00Z")?)?;

    assert_eq!(state.incidents.len(), 3);
    assert!(
        state
            .incidents
            .values()
            .any(
                |incident| incident.harness_build_id.as_deref() == Some("e077986")
                    && incident.resolved
                    && incident.blocked_seconds == 60
            )
    );
    assert!(
        state
            .incidents
            .values()
            .any(
                |incident| incident.harness_build_id.as_deref() == Some("2cda288")
                    && !incident.resolved
            )
    );
    assert!(
        state
            .incidents
            .values()
            .any(|incident| incident.task == "acme-corp/service#44"
                && incident.harness_build_id.is_none())
    );

    let metrics = state.metrics();
    let release = metrics.by_version.get("0.3.0").ok_or("release metrics")?;
    assert_eq!(release.distinct_incidents, 1);
    assert_eq!(release.occurrences, 3);
    assert_eq!(release.tasks, 4);
    assert_eq!(release.incidents_per_100_tasks, Some(25.0));

    assert_eq!(metrics.by_build.len(), 3);
    let unknown = metrics
        .by_build
        .iter()
        .find(|entry| entry.version == "0.3.0" && entry.build_id.is_none())
        .ok_or("unknown build metrics")?;
    assert_eq!(unknown.occurrences, 1);
    assert_eq!(unknown.tasks, 1);
    assert_eq!(unknown.incidents_per_100_tasks, Some(100.0));

    let build_a = metrics
        .by_build
        .iter()
        .find(|entry| entry.version == "0.3.0" && entry.build_id.as_deref() == Some("e077986"))
        .ok_or("build a metrics")?;
    assert_eq!(build_a.occurrences, 1);
    assert_eq!(build_a.tasks, 2);
    assert_eq!(build_a.incidents_per_100_tasks, Some(50.0));

    let build_b = metrics
        .by_build
        .iter()
        .find(|entry| entry.version == "0.3.0" && entry.build_id.as_deref() == Some("2cda288"))
        .ok_or("build b metrics")?;
    assert_eq!(build_b.occurrences, 1);
    assert_eq!(build_b.tasks, 2);
    assert_eq!(build_b.incidents_per_100_tasks, Some(50.0));

    assert!(
        state
            .tasks_by_build
            .values()
            .flatten()
            .all(|task| !task.contains("acme-corp"))
    );
    Ok(())
}

#[test]
fn normal_poll_and_recovery_count_only_confirmed_blocked_intervals_without_double_counting()
-> TestResult {
    let blocked = observation()?;
    let mut recovered = blocked.clone();
    recovered.blocked = false;

    let t0 = Timestamp::parse("2026-01-01T10:00:00Z")?;
    let t1 = Timestamp::parse("2026-01-01T10:02:00Z")?;
    let t2_normal = Timestamp::parse("2026-01-01T10:04:00Z")?;

    let mut normal = IncidentState::default();
    normal.observe(std::slice::from_ref(&blocked), &t0)?;
    normal.observe(&[blocked.clone(), blocked.clone()], &t1)?;
    normal.observe(&[blocked], &t1)?;
    let normal_metrics = normal.metrics();
    assert_eq!(normal_metrics.blocked_seconds, 120);
    assert_eq!(normal_metrics.unobserved_gap_seconds, 0);
    assert_eq!(normal_metrics.unobserved_gaps, 0);
    assert_eq!(normal_metrics.elapsed_seconds, 120);
    assert_eq!(
        normal_metrics.time_definition.basis,
        "observed_blocked_time"
    );
    assert_eq!(
        normal_metrics.time_definition.max_observation_gap_seconds,
        DEFAULT_MAX_OBSERVATION_GAP_SECS
    );
    assert_eq!(normal.active.len(), 1);

    normal.observe(&[recovered], &t2_normal)?;
    let resolved_normal = normal.metrics();
    assert_eq!(resolved_normal.blocked_seconds, 120);
    assert_eq!(resolved_normal.unobserved_gap_seconds, 0);
    assert_eq!(resolved_normal.unobserved_gaps, 0);
    assert_eq!(resolved_normal.elapsed_seconds, 240);
    assert_eq!(normal.active.len(), 0);
    Ok(())
}

#[test]
fn polling_gap_distinguishes_observed_blocked_time_from_unobserved_gaps_across_reload() -> TestResult
{
    let blocked = observation()?;
    let mut recovered = blocked.clone();
    recovered.blocked = false;

    let t0 = Timestamp::parse("2026-01-01T10:00:00Z")?;
    let t1 = Timestamp::parse("2026-01-01T10:02:00Z")?;
    let t_gap = Timestamp::parse("2026-01-01T12:02:00Z")?;
    let t_resumed = Timestamp::parse("2026-01-01T12:04:00Z")?;

    let mut continued = IncidentState::default();
    continued.observe(std::slice::from_ref(&blocked), &t0)?;
    continued.observe(std::slice::from_ref(&blocked), &t1)?;
    continued = serde_json::from_str(&serde_json::to_string(&continued)?)?;
    continued.observe(std::slice::from_ref(&blocked), &t1)?;
    assert_eq!(continued.metrics().blocked_seconds, 120);
    continued.observe(std::slice::from_ref(&blocked), &t_gap)?;
    continued = serde_json::from_str(&serde_json::to_string(&continued)?)?;
    continued.observe(std::slice::from_ref(&blocked), &t_gap)?;
    let after_gap = continued.metrics();
    assert_eq!(after_gap.blocked_seconds, 120);
    assert_eq!(after_gap.unobserved_gap_seconds, 7_200);
    assert_eq!(after_gap.unobserved_gaps, 1);
    assert_eq!(after_gap.elapsed_seconds, 7_320);
    assert_eq!(continued.active.len(), 1);

    continued.observe(std::slice::from_ref(&blocked), &t_resumed)?;
    let after_resume = continued.metrics();
    assert_eq!(after_resume.blocked_seconds, 240);
    assert_eq!(after_resume.unobserved_gap_seconds, 7_200);
    assert_eq!(after_resume.unobserved_gaps, 1);
    assert_eq!(after_resume.elapsed_seconds, 7_440);
    assert_eq!(continued.active.len(), 1);

    let mut resolved = IncidentState::default();
    resolved.observe(std::slice::from_ref(&blocked), &t0)?;
    resolved.observe(&[blocked], &t1)?;
    resolved = serde_json::from_str(&serde_json::to_string(&resolved)?)?;
    resolved.observe(std::slice::from_ref(&recovered), &t_gap)?;
    resolved.observe(std::slice::from_ref(&recovered), &t_gap)?;
    resolved.observe(&[recovered], &t_resumed)?;
    let resolved_gap = resolved.metrics();
    assert_eq!(resolved_gap.blocked_seconds, 120);
    assert_eq!(resolved_gap.unobserved_gap_seconds, 7_200);
    assert_eq!(resolved_gap.unobserved_gaps, 1);
    assert_eq!(resolved_gap.elapsed_seconds, 7_320);
    assert_eq!(resolved.active.len(), 0);
    Ok(())
}

#[test]
fn gap_threshold_boundary_disappearance_and_upgrade_across_gap_keep_missing_coverage_separate()
-> TestResult {
    let blocked = observation()?;
    let t0 = Timestamp::parse("2026-01-01T10:00:00Z")?;
    let t1 = Timestamp::parse("2026-01-01T10:02:00Z")?;
    let t_gap = Timestamp::parse("2026-01-01T12:02:00Z")?;
    let t_resumed = Timestamp::parse("2026-01-01T12:04:00Z")?;

    let mut boundary = IncidentState::default();
    boundary.observe(std::slice::from_ref(&blocked), &t0)?;
    boundary.observe(
        std::slice::from_ref(&blocked),
        &Timestamp::parse("2026-01-01T10:10:00Z")?,
    )?;
    assert_eq!(boundary.metrics().blocked_seconds, 600);
    assert_eq!(boundary.metrics().unobserved_gap_seconds, 0);
    boundary.observe(
        std::slice::from_ref(&blocked),
        &Timestamp::parse("2026-01-01T10:20:01Z")?,
    )?;
    assert_eq!(boundary.metrics().blocked_seconds, 600);
    assert_eq!(boundary.metrics().unobserved_gap_seconds, 601);
    assert_eq!(boundary.metrics().unobserved_gaps, 1);
    assert_eq!(boundary.metrics().elapsed_seconds, 1_201);

    let mut disappeared = IncidentState::default();
    disappeared.observe(std::slice::from_ref(&blocked), &t0)?;
    disappeared.observe(std::slice::from_ref(&blocked), &t1)?;
    disappeared.resolve(&blocked.task, &t_gap);
    disappeared.resolve(&blocked.task, &t_resumed);
    assert_eq!(disappeared.metrics().blocked_seconds, 120);
    assert_eq!(disappeared.metrics().unobserved_gap_seconds, 7_200);
    assert_eq!(disappeared.metrics().unobserved_gaps, 1);
    assert_eq!(disappeared.metrics().elapsed_seconds, 7_320);

    let mut upgraded = IncidentState::default();
    upgraded.observe(std::slice::from_ref(&blocked), &t0)?;
    upgraded.observe(std::slice::from_ref(&blocked), &t1)?;
    let mut next_ver = blocked;
    next_ver.harness_version = "0.4.0".into();
    upgraded.observe(&[next_ver], &t_gap)?;
    assert_eq!(upgraded.incidents.len(), 2);
    assert_eq!(upgraded.metrics().blocked_seconds, 120);
    assert_eq!(upgraded.metrics().unobserved_gap_seconds, 7_200);
    assert_eq!(upgraded.metrics().unobserved_gaps, 1);
    assert_eq!(upgraded.metrics().elapsed_seconds, 7_320);
    Ok(())
}
