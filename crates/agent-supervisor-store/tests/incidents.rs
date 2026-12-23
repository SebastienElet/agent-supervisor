use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_store::incidents::{Evidence, IncidentState, Observation, Wait, fingerprint};
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn observation() -> Result<Observation, Box<dyn std::error::Error>> {
    Ok(Observation {
        task: "acme-corp/service#42".into(),
        epoch: "1".into(),
        source: Some(RepositoryId::parse("acme-corp/service")?),
        step: "implement".into(),
        harness_version: "0.3.0".into(),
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
