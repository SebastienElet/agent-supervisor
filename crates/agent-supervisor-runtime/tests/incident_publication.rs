#[path = "../../../tests/incidents_support/mod.rs"]
mod incidents_support;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_runtime::incidents::publish;
use agent_supervisor_store::incidents::{Action, Evidence, Publication};
use incidents_support::{MemoryForge, TestResult, observation, setup, time};

#[test]
fn sanitized_publication_is_verifiable_and_contains_no_work_context_or_raw_errors() -> TestResult {
    let (mut state, config, policy) = setup()?;
    let incident = state
        .incidents
        .values_mut()
        .next()
        .ok_or("missing incident")?;
    incident.task = "acme-corp/private-client#42 secret=synthetic-secret".into();
    incident.step = "/Users/work-bot/private-project ghp_synthetic-secret".into();
    let forge = MemoryForge::default();
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    let writes = forge.writes.borrow();
    let body = &writes.first().ok_or("no publication")?.body;
    for forbidden in [
        "acme-corp/service",
        "private-client",
        "private-project",
        "work-bot",
        "ghp_",
        "synthetic-secret",
        "/Users/",
    ] {
        assert!(!body.contains(forbidden), "leaked {forbidden}");
    }
    for required in [
        "Expected",
        "Observed",
        "Minimal repro",
        "Hypothesis",
        "Proposed fix",
        "Regression test",
        "Frequency and time lost",
        "Occurrences: 1",
        "Cumulative blocked seconds: 0",
        "Human review",
        "Automatic approval and merge are disabled",
    ] {
        assert!(body.contains(required), "missing {required}");
    }
    Ok(())
}

#[test]
fn sanitization_failure_suspends_without_any_forge_access() -> TestResult {
    for invalid in ["unknown", "secret-error", "version"] {
        let (mut state, config, policy) = setup()?;
        let incident = state
            .incidents
            .values_mut()
            .next()
            .ok_or("missing incident")?;
        match invalid {
            "unknown" => incident.evidence = Evidence::Unknown,
            "version" => incident.harness_version = "secret=synthetic-secret".into(),
            _ => incident
                .filtered_errors
                .push("raw log secret=synthetic-secret".into()),
        }
        let forge = MemoryForge::default();
        publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
        assert_eq!(
            state
                .incidents
                .values()
                .next()
                .ok_or("missing")?
                .publication,
            Publication::Suspended
        );
        assert!(forge.writes.borrow().is_empty());
        assert!(forge.reads.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn observe_and_disallowed_sources_stay_local() -> TestResult {
    for case in ["observe", "not-allowed", "unknown-source"] {
        let (mut state, mut config, mut policy) = setup()?;
        match case {
            "observe" => {
                for rule in policy.repositories.values_mut() {
                    rule.policy = RepositoryPolicy::Observe;
                }
            }
            "not-allowed" => config.allowed_sources.clear(),
            _ => state.incidents.values_mut().next().ok_or("missing")?.source = None,
        }
        let forge = MemoryForge::default();
        publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
        assert!(forge.writes.borrow().is_empty());
        assert!(forge.reads.borrow().is_empty());
        assert!(state.intents.is_empty());
    }
    Ok(())
}

#[test]
fn stable_fingerprint_appends_only_new_occurrences_with_cumulative_time() -> TestResult {
    let (mut state, config, policy) = setup()?;
    let forge = MemoryForge::default();
    state.observe(&[observation("1")?], &time(1)?)?;
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    state.observe(&[observation("1")?], &time(2)?)?;
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(forge.writes.borrow().len(), 1);
    let mut obs = observation("2")?;
    obs.blocked = false;
    state.observe(&[obs.clone()], &time(2)?)?;
    obs.blocked = true;
    state.observe(&[obs.clone()], &time(3)?)?;
    state.observe(&[obs], &time(4)?)?;
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    let writes = forge.writes.borrow();
    assert_eq!(writes.len(), 2);
    let last = writes.last().ok_or("missing occurrence")?;
    assert_eq!(last.action, Action::Append);
    assert_eq!(last.issue, Some(7));
    assert!(last.body.contains("Occurrences: 2"));
    assert!(last.body.contains("Cumulative blocked seconds: 180"));
    Ok(())
}

#[test]
fn cut_after_issue_or_comment_publication_recovers_marker_before_any_retry() -> TestResult {
    for append in [false, true] {
        let (mut state, config, policy) = setup()?;
        let forge = MemoryForge::default();
        if append {
            publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
            let mut obs = observation("2")?;
            obs.blocked = false;
            state.observe(&[obs.clone()], &time(1)?)?;
            obs.blocked = true;
            state.observe(&[obs], &time(2)?)?;
        }
        let mut durable = state.clone();
        forge.cut.set(true);
        assert!(
            publish(&mut state, &config, &policy, &forge, &mut |s| {
                durable = s.clone();
                Ok(())
            })
            .is_err()
        );
        assert!(durable.intents.values().any(|i| i.result.is_none()));
        let writes_before_restart = forge.writes.borrow().len();
        state = serde_json::from_str(&serde_json::to_string(&durable)?)?;
        forge.cut.set(false);
        forge.reads.borrow_mut().clear();
        publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
        assert_eq!(forge.writes.borrow().len(), writes_before_restart);
        assert!(!forge.reads.borrow().is_empty());
        assert!(state.intents.values().all(|i| i.result.is_some()));
    }
    Ok(())
}

#[test]
fn failed_checkpoint_or_incomplete_discovery_never_writes() -> TestResult {
    let (mut state, config, policy) = setup()?;
    let forge = MemoryForge::default();
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |_| Err(
            "Disk full".into()
        ))
        .is_err()
    );
    assert!(forge.writes.borrow().is_empty());
    forge.fail_read.set(true);
    assert!(publish(&mut state, &config, &policy, &forge, &mut |_| Ok(())).is_err());
    assert!(forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn blocked_fix_enriches_original_issue_without_a_cascade() -> TestResult {
    let (mut state, config, policy) = setup()?;
    let forge = MemoryForge::default();
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    let original = state
        .incidents
        .keys()
        .next()
        .ok_or("missing incident")?
        .clone();
    let mut obs = observation("fix-1")?;
    obs.task = "acme-corp/harness#7".into();
    state.fix_work.insert(obs.task.clone(), original);
    state.observe(&[obs], &time(2)?)?;
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(
        forge
            .writes
            .borrow()
            .iter()
            .filter(|i| i.action == Action::Create)
            .count(),
        1
    );
    let writes = forge.writes.borrow();
    let last = writes.last().ok_or("missing enrichment")?;
    assert_eq!(last.action, Action::Append);
    assert_eq!(last.issue, Some(7));
    assert!(last.body.contains("Fix blocked: arbitration required"));
    Ok(())
}

#[test]
fn pending_body_is_rechecked_before_retry() -> TestResult {
    let (mut state, config, policy) = setup()?;
    let forge = MemoryForge::default();
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |_| Err(
            "cut".into()
        ))
        .is_err()
    );
    state
        .intents
        .values_mut()
        .next()
        .ok_or("missing intent")?
        .body
        .push_str("secret=synthetic-secret");
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert!(forge.writes.borrow().is_empty());
    assert_eq!(
        state
            .incidents
            .values()
            .next()
            .ok_or("missing")?
            .publication,
        Publication::Suspended
    );
    Ok(())
}

#[test]
fn checkpoint_after_confirmation_can_fail_and_recover_without_a_duplicate() -> TestResult {
    let (mut state, config, policy) = setup()?;
    let forge = MemoryForge::default();
    let mut durable = state.clone();
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |s| {
            if s.intents.values().any(|intent| intent.result.is_some()) {
                return Err("Cut before receipt checkpoint".into());
            }
            durable = s.clone();
            Ok(())
        })
        .is_err()
    );
    durable.observe(&[observation("1")?], &time(1)?)?;
    publish(&mut durable, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(forge.writes.borrow().len(), 1);
    assert!(
        durable
            .intents
            .values()
            .all(|intent| intent.result.is_some())
    );
    Ok(())
}

#[test]
fn recovery_without_a_remote_marker_retries_once_and_unauthorized_pending_work_blocks_new_writes()
-> TestResult {
    let (mut state, mut config, policy) = setup()?;
    let forge = MemoryForge::default();
    let mut durable = state.clone();
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |s| {
            durable = s.clone();
            Err("Cut before write".into())
        })
        .is_err()
    );
    publish(&mut durable, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(forge.writes.borrow().len(), 1);
    assert!(
        durable
            .intents
            .values()
            .all(|intent| intent.result.is_some())
    );
    config.allowed_sources.clear();
    assert!(publish(&mut state, &config, &policy, &forge, &mut |_| Ok(())).is_err());
    assert_eq!(forge.writes.borrow().len(), 1);
    Ok(())
}

#[test]
fn an_unknown_blocked_fix_is_an_observable_fact_on_the_original_issue() -> TestResult {
    let (mut state, mut config, mut policy) = setup()?;
    let forge = MemoryForge::default();
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    let original = state.incidents.keys().next().ok_or("incident")?.clone();
    let mut obs = observation("fix")?;
    obs.task = "acme-corp/harness#7".into();
    obs.source = Some(config.target.clone());
    obs.evidence = Evidence::Unknown;
    config.allowed_sources.push(config.target.clone());
    policy.repositories.insert(
        config.target.clone(),
        agent_supervisor_planning::RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            ..agent_supervisor_planning::RepositoryRule::default()
        },
    );
    state.fix_work.insert(obs.task.clone(), original);
    state.observe(&[obs.clone()], &time(2)?)?;
    state.observe(&[obs], &time(3)?)?;
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(forge.writes.borrow().len(), 2);
    let writes = forge.writes.borrow();
    let enrichment = writes.last().ok_or("enrichment")?;
    assert_eq!(enrichment.action, Action::Append);
    assert!(enrichment.body.contains("Occurrences: 2"));
    assert!(enrichment.body.contains("Cumulative blocked seconds: 60"));
    assert!(
        enrichment
            .body
            .contains("An incident fix entered a blocked state")
    );
    assert!(
        state
            .incidents
            .values()
            .any(|incident| incident.parent.is_some()
                && incident.publication == Publication::Arbitration)
    );
    Ok(())
}

#[test]
fn fix_binding_and_immutable_qualification_refuse_invalid_inputs() -> TestResult {
    let (mut state, config, policy) = setup()?;
    let forge = MemoryForge::default();
    let id = state.incidents.keys().next().ok_or("incident")?.clone();
    assert!(state.bind_fix(&id, "acme-corp/harness#7").is_err());
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert!(state.qualify(&id, Evidence::RegressionFailed).is_err());
    for work in [
        "missing",
        "acme-corp/harness#0",
        "acme-corp/harness#01",
        "acme-corp/harness#wrong",
        "bad/repo/path#7",
    ] {
        assert!(state.bind_fix(&id, work).is_err());
    }
    state.bind_fix(&id, "acme-corp/harness#7")?;
    state.bind_fix(&id, "acme-corp/harness#7")?;
    assert!(state.bind_fix("missing", "acme-corp/harness#8").is_err());
    assert_eq!(state.fix_work.len(), 1);
    Ok(())
}

#[test]
fn invalid_target_is_refused_before_any_forge_operation() -> TestResult {
    let (mut state, mut config, policy) = setup()?;
    config.target = agent_supervisor_domain::RepositoryId::parse("acme-corp/group/harness")?;
    let forge = MemoryForge::default();
    assert!(publish(&mut state, &config, &policy, &forge, &mut |_| Ok(())).is_err());
    assert!(forge.writes.borrow().is_empty());
    assert!(forge.reads.borrow().is_empty());
    Ok(())
}

#[test]
fn explicit_observe_target_vetoes_writes_and_cut_after_write_recovery() -> TestResult {
    let (mut state, config, mut policy) = setup()?;
    policy.repositories.insert(
        config.target.clone(),
        agent_supervisor_planning::RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("work-bot".into()),
            active_cap: None,
        },
    );
    let forge = MemoryForge::default();
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(forge.writes.borrow().len(), 1);

    let (mut state, config, mut policy) = setup()?;
    policy.repositories.insert(
        config.target.clone(),
        agent_supervisor_planning::RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".into()),
            active_cap: None,
        },
    );
    let forge = MemoryForge::default();
    let mut durable = state.clone();
    forge.cut.set(true);
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |saved| {
            durable = saved.clone();
            Ok(())
        })
        .is_err()
    );
    assert_eq!(forge.writes.borrow().len(), 1);
    assert!(
        durable
            .intents
            .values()
            .any(|intent| intent.result.is_none())
    );

    forge.cut.set(false);
    forge.reads.borrow_mut().clear();
    policy.repositories.insert(
        config.target.clone(),
        agent_supervisor_planning::RepositoryRule {
            policy: RepositoryPolicy::Observe,
            ..agent_supervisor_planning::RepositoryRule::default()
        },
    );
    let error = match publish(&mut durable, &config, &policy, &forge, &mut |_| Ok(())) {
        Ok(()) => return Err("expected observe target to block recovery".into()),
        Err(error) => error,
    };
    assert!(
        error.to_ascii_lowercase().contains("observe"),
        "missing clear observe reason: {error}"
    );
    assert!(forge.reads.borrow().is_empty());
    assert_eq!(forge.writes.borrow().len(), 1);
    assert!(
        durable
            .intents
            .values()
            .any(|intent| intent.result.is_none())
    );

    policy.repositories.insert(
        config.target.clone(),
        agent_supervisor_planning::RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".into()),
            active_cap: None,
        },
    );
    publish(&mut durable, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert!(!forge.reads.borrow().is_empty());
    assert_eq!(forge.writes.borrow().len(), 1);
    assert!(
        durable
            .intents
            .values()
            .all(|intent| intent.result.is_some())
    );
    Ok(())
}

#[test]
fn local_build_metadata_never_enters_public_incident_payloads() -> TestResult {
    for raw_build in [
        "e077986-local",
        "feat/private-branch",
        "/Users/work-bot/agent-supervisor",
    ] {
        let (mut state, config, policy) = setup()?;
        let incident = state
            .incidents
            .values_mut()
            .next()
            .ok_or("missing incident")?;
        incident.harness_build_id = Some(raw_build.into());
        let forge = MemoryForge::default();
        publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
        let writes = forge.writes.borrow();
        assert_eq!(writes.len(), 1);
        let body = &writes.first().ok_or("publication")?.body;
        assert!(body.contains("Harness version: 0.3.0"));
        assert!(
            !body.contains(raw_build),
            "leaked build metadata {raw_build}"
        );
        assert!(!body.contains("e077986"));
        assert!(!body.contains("private-branch"));
        assert!(!body.contains("/Users/"));
    }
    Ok(())
}
