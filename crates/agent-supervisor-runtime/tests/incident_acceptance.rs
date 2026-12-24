#[path = "../../../tests/incidents_support/mod.rs"]
mod incidents_support;

use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::incidents::publish;
use agent_supervisor_store::incidents::{Action, Evidence, IncidentState, Publication};
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};
use incidents_support::{MemoryForge, TestResult, observation, setup, time};

#[test]
fn ten_passes_and_a_second_task_publish_one_issue_and_two_occurrences_across_cuts() -> TestResult {
    let root = std::env::temp_dir().join(format!(
        "supervisor-incident-acceptance-{}",
        std::process::id()
    ));
    let store = StateStore::new(&root, RunMode::Live);
    let (incidents, config, policy) = setup()?;
    let mut machine = MachineState::empty(RunMode::Live, time(0)?);
    machine.planning_mut().incidents = incidents;
    let forge = MemoryForge::default();
    for minute in 0..=10 {
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("busy".into());
        };
        let mut state = lock.load_state()?.unwrap_or_else(|| machine.clone());
        let mut incidents = state.planning().incidents.clone();
        let mut obs = observation(&minute.to_string())?;
        if minute == 10 {
            obs.task = "acme-corp/service#43".into();
        }
        incidents.observe(&[obs], &time(minute)?)?;
        forge.cut.set(minute == 0 || minute == 10);
        let result = publish(&mut incidents, &config, &policy, &forge, &mut |s| {
            state.planning_mut().incidents = s.clone();
            lock.save_state(&state).map_err(|error| error.to_string())
        });
        assert_eq!(result.is_err(), forge.cut.get());
        lock.release()?;
        if forge.cut.replace(false) {
            let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
                return Err("busy".into());
            };
            let mut state = lock.load_state()?.ok_or("durable journal")?;
            let mut incidents = state.planning().incidents.clone();
            publish(&mut incidents, &config, &policy, &forge, &mut |s| {
                state.planning_mut().incidents = s.clone();
                lock.save_state(&state).map_err(|error| error.to_string())
            })?;
            lock.release()?;
        }
    }
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(state.planning().incidents.incidents.len(), 2);
    assert_eq!(state.planning().incidents.metrics().distinct_incidents, 1);
    let writes = forge.writes.borrow();
    assert_eq!(writes.len(), 2);
    assert_eq!(
        writes
            .iter()
            .filter(|intent| intent.action == Action::Create)
            .count(),
        1
    );
    let second = writes.last().ok_or("occurrence")?;
    assert_eq!(second.action, Action::Append);
    assert_eq!(second.issue, Some(7));
    assert!(second.body.contains("Occurrences: 2"));
    assert!(
        state
            .planning()
            .incidents
            .intents
            .values()
            .all(|intent| intent.result.is_some())
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn replay_observe_only_sources_and_blocked_fixes_without_leaks_or_cascading_issues() -> TestResult {
    let (mut state, mut config, mut policy) = setup()?;
    let forge = MemoryForge::default();
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    let original = state.incidents.keys().next().ok_or("incident")?.clone();
    let mut observe = observation("observe")?;
    observe.task = "acme-corp/observe-only#1".into();
    observe.source = Some(agent_supervisor_domain::RepositoryId::parse(
        "acme-corp/observe-only",
    )?);
    let source = observe.source.clone().ok_or("source")?;
    config.allowed_sources.push(source.clone());
    policy
        .repositories
        .insert(source, RepositoryRule::default());
    state.observe(&[observe.clone()], &time(1)?)?;
    config.allowed_sources.push(config.target.clone());
    policy.repositories.insert(
        config.target.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            ..RepositoryRule::default()
        },
    );
    let mut fix = observation("fix")?;
    fix.task = "acme-corp/harness#19".into();
    fix.source = Some(config.target.clone());
    fix.evidence = Evidence::Unknown;
    state.bind_fix(&original, &fix.task)?;
    state.observe(&[fix.clone()], &time(2)?)?;
    forge.cut.set(true);
    let mut durable = state.clone();
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |s| {
            durable = s.clone();
            Ok(())
        })
        .is_err()
    );
    state = serde_json::from_slice::<IncidentState>(&serde_json::to_vec(&durable)?)?;
    forge.cut.set(false);
    for minute in 3..13 {
        state.observe(&[observe.clone(), fix.clone()], &time(minute)?)?;
        publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    }
    assert_eq!(state.incidents.len(), 3);
    assert_eq!(state.intents.len(), 2);
    assert!(
        state
            .incidents
            .values()
            .any(|incident| incident.task == fix.task
                && incident.parent.as_ref() == Some(&original)
                && incident.publication == Publication::Arbitration)
    );
    let writes = forge.writes.borrow();
    assert_eq!(writes.len(), 2);
    assert_eq!(
        writes
            .iter()
            .filter(|intent| intent.action == Action::Create)
            .count(),
        1
    );
    assert!(
        writes
            .last()
            .ok_or("enrichment")?
            .body
            .contains("Fix blocked: arbitration required")
    );
    for intent in writes.iter() {
        for forbidden in [
            "acme-corp",
            "work-bot",
            "observe-only",
            "secret=",
            "raw log",
        ] {
            assert!(!intent.body.contains(forbidden), "leaked {forbidden}");
        }
    }
    Ok(())
}

fn trusted_rule() -> RepositoryRule {
    RepositoryRule {
        policy: RepositoryPolicy::Trusted,
        user: Some("work-bot".into()),
        active_cap: None,
    }
}

fn observe_rule() -> RepositoryRule {
    RepositoryRule {
        policy: RepositoryPolicy::Observe,
        ..RepositoryRule::default()
    }
}

#[test]
fn explicit_observe_target_vetoes_writes_while_keeping_source_restrictions_and_trusted_writes()
-> TestResult {
    let (mut state, config, mut policy) = setup()?;
    let source = config
        .allowed_sources
        .first()
        .ok_or("missing source")?
        .clone();
    policy.repositories.insert(source.clone(), observe_rule());
    policy
        .repositories
        .insert(config.target.clone(), trusted_rule());
    let forge = MemoryForge::default();
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert!(forge.writes.borrow().is_empty());
    assert!(forge.reads.borrow().is_empty());
    assert!(state.intents.is_empty());

    let (mut state, config, mut policy) = setup()?;
    policy.repositories.insert(source.clone(), trusted_rule());
    policy
        .repositories
        .insert(config.target.clone(), trusted_rule());
    let forge = MemoryForge::default();
    publish(&mut state, &config, &policy, &forge, &mut |_| Ok(()))?;
    assert_eq!(forge.writes.borrow().len(), 1);

    for target_key in ["acme-corp/harness", "Acme-Corp/Harness"] {
        let (mut state, config, mut policy) = setup()?;
        policy.repositories.insert(source.clone(), trusted_rule());
        policy.repositories.insert(
            agent_supervisor_domain::RepositoryId::parse(target_key)?,
            observe_rule(),
        );
        let forge = MemoryForge::default();
        let error = match publish(&mut state, &config, &policy, &forge, &mut |_| Ok(())) {
            Ok(()) => {
                return Err(format!("expected observe target {target_key} to block writes").into());
            }
            Err(error) => error,
        };
        assert!(
            error.to_ascii_lowercase().contains("observe"),
            "missing clear observe reason: {error}"
        );
        assert!(forge.writes.borrow().is_empty());
        assert!(forge.reads.borrow().is_empty());
        assert!(state.intents.is_empty());
    }
    Ok(())
}

#[test]
fn pending_intent_recovery_blocks_when_target_changes_to_observe_and_resumes_when_trusted()
-> TestResult {
    let (mut state, config, mut policy) = setup()?;
    let source = config
        .allowed_sources
        .first()
        .ok_or("missing source")?
        .clone();
    policy.repositories.insert(source, trusted_rule());
    policy
        .repositories
        .insert(config.target.clone(), trusted_rule());
    let forge = MemoryForge::default();
    let mut durable = state.clone();
    assert!(
        publish(&mut state, &config, &policy, &forge, &mut |saved| {
            durable = saved.clone();
            Err("Cut before write".into())
        })
        .is_err()
    );
    assert!(
        durable
            .intents
            .values()
            .any(|intent| intent.result.is_none())
    );

    policy
        .repositories
        .insert(config.target.clone(), observe_rule());
    let error = match publish(&mut durable, &config, &policy, &forge, &mut |_| Ok(())) {
        Ok(()) => return Err("expected observe target to block pending recovery".into()),
        Err(error) => error,
    };
    assert!(
        error.to_ascii_lowercase().contains("observe"),
        "missing clear observe reason on recovery: {error}"
    );
    assert!(forge.writes.borrow().is_empty());
    assert!(forge.reads.borrow().is_empty());
    assert!(
        durable
            .intents
            .values()
            .any(|intent| intent.result.is_none())
    );

    policy
        .repositories
        .insert(config.target.clone(), trusted_rule());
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
