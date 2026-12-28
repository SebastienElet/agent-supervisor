use super::*;
use agent_supervisor_store::control;
use agent_supervisor_store::store::{load_blocked_file, load_observations, read_blocked_file};

#[test]
fn observations_and_blocked_persistence_are_atomic_and_fail_closed() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("obs-blocked")?;
    let store = StateStore::new(temp.path(), RunMode::Live);

    assert_eq!(load_observations::<Value>(store.paths())?, None);
    assert_eq!(read_blocked_file::<Value>(store.paths())?, None);
    assert_eq!(load_blocked_file::<Value>(store.paths())?, None);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };

    let obs = json!({"passes": [], "state_updated_at": "2026-12-15T14:00:00Z"});
    lock.save_observations(&obs)?;
    assert_eq!(store.load_observations::<Value>()?, Some(obs.clone()));
    assert_eq!(load_observations::<Value>(store.paths())?, Some(obs));

    let blocked = json!({"schema_version": 1, "mode": "live", "works": {}});
    assert!(matches!(
        lock.save_blocked_file(RunMode::DryRun, &blocked),
        Err(StoreError::ModeMismatch {
            expected: RunMode::Live,
            found: RunMode::DryRun
        })
    ));
    assert!(!store.paths().blocked_file().exists());

    lock.save_blocked_file(RunMode::Live, &blocked)?;
    assert_eq!(store.read_blocked_file::<Value>()?, Some(blocked.clone()));

    let stale_blocked_tmp = store.paths().state_dir().join(".blocked.json.tmp.99999.0");
    fs::write(&stale_blocked_tmp, b"partial")?;
    assert_eq!(
        read_blocked_file::<Value>(store.paths())?,
        Some(blocked.clone())
    );
    assert!(stale_blocked_tmp.exists());

    assert_eq!(load_blocked_file::<Value>(store.paths())?, Some(blocked));
    assert!(!stale_blocked_tmp.exists());

    fs::write(store.paths().database_file(), b"{corrupt-sqlite")?;
    assert!(matches!(
        load_observations::<Value>(store.paths()),
        Err(StoreError::Sqlite { .. })
    ));
    assert!(matches!(
        read_blocked_file::<Value>(store.paths()),
        Err(StoreError::Sqlite { .. })
    ));

    let legacy_temp = TempTestDir::new("obs-blocked-legacy-corrupt")?;
    let legacy_store = StateStore::new(legacy_temp.path(), RunMode::Live);
    fs::write(legacy_store.paths().observations_file(), b"{corrupt")?;
    assert!(matches!(
        load_observations::<Value>(legacy_store.paths()),
        Err(StoreError::InvalidJson { .. })
    ));
    fs::write(legacy_store.paths().blocked_file(), b"{corrupt")?;
    assert!(matches!(
        read_blocked_file::<Value>(legacy_store.paths()),
        Err(StoreError::InvalidJson { .. })
    ));

    lock.release()?;
    Ok(())
}

#[test]
fn control_markers_persist_atomically_and_enforce_idempotence() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("control-markers")?;
    let store = StateStore::new(temp.path().join("nested-absent"), RunMode::Live);

    assert!(!control::is_paused(store.paths())?);
    control::set_paused(store.paths(), false)?;
    control::set_paused(store.paths(), true)?;
    assert!(control::is_paused(store.paths())?);
    assert!(store.paths().paused_file().exists());
    control::set_paused(store.paths(), false)?;
    assert!(!control::is_paused(store.paths())?);
    assert!(!store.paths().paused_file().exists());

    let missing_id = DecisionId::parse("missing-dec")?;
    assert!(matches!(
        control::ignore(&store, &missing_id),
        Err(StoreError::DecisionNotFound { .. })
    ));
    assert!(matches!(
        control::relaunch(&store, &missing_id, &ts("2026-12-15T14:00:00Z")?),
        Err(StoreError::DecisionNotFound { .. })
    ));

    let id = DecisionId::parse("dec-ctrl-1")?;
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    state.insert_pending_decision(sample_decision("dec-ctrl-1", "2026-12-15T14:00:00Z")?)?;
    {
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("expected lock acquisition".into());
        };
        lock.save_state(&state)?;
        lock.release()?;
    }

    control::ignore(&store, &id)?;
    control::ignore(&store, &id)?;
    fs::write(store.paths().ignored_dir().join(".request-partial"), b"[")?;
    let ignored_keys = control::ignored(store.paths())?;
    assert!(ignored_keys.contains("github:SebastienElet/agent-supervisor#7"));

    let t_relaunch = ts("2026-12-15T14:05:00Z")?;
    control::relaunch(&store, &id, &t_relaunch)?;
    control::relaunch(&store, &id, &t_relaunch)?;
    assert!(!store.paths().ignored_path(&id).exists());
    assert!(matches!(
        control::relaunch(&store, &id, &ts("2026-12-15T14:05:01Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));

    let applied = control::apply(&mut state, store.paths(), &ts("2026-12-15T14:06:00Z")?)?;
    assert_eq!(applied, vec![id.clone()]);
    assert!(store.paths().relaunch_path(&id).exists());
    control::acknowledge(store.paths(), &applied)?;
    assert!(!store.paths().relaunch_path(&id).exists());
    Ok(())
}

#[test]
fn direct_review_continuation_control_enforces_eligibility_and_idempotence()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{EventId, NonEmptyText};
    use agent_supervisor_store::{
        planning::DirectReview,
        store::{
            DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, HumanDecisionContext,
        },
    };

    let temp = TempTestDir::new("review-continue-control")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let event: EventId =
        "github:SebastienElet/agent-supervisor#7:head=0123456789abcdef0123456789abcdef01234567"
            .parse()?;
    let id = DecisionId::parse("review-direct-1")?;
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let decision = DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        NonEmptyText::parse("Review requested")?,
        ts("2026-12-15T14:00:00Z")?,
    )?;
    state.insert_pending_decision(decision)?;
    state.mark_decision_sent_via(&id, ts("2026-12-15T14:01:00Z")?, DeliveryChannel::Direct)?;
    state.await_decision_human(
        &id,
        ts("2026-12-15T14:02:00Z")?,
        NonEmptyText::parse(control::REVIEWER_QUESTION_WAIT_REASON)?,
    )?;
    state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("github:SebastienElet/agent-supervisor#7")?,
            question: Some(NonEmptyText::parse("Use label A or B?")?),
        },
    )?;
    state.planning_mut().direct_reviews.insert(
        event.clone(),
        DirectReview {
            reviewer: "work-bot".to_owned(),
            attempts: 2,
            step_result: "steps.ticket.review.result".to_owned(),
            verdict_observed: false,
            continuation: None,
        },
    );
    {
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("expected lock acquisition".into());
        };
        lock.save_state(&state)?;
        lock.release()?;
    }

    let answer = NonEmptyText::parse("Use label A (PR #7 comment #1)")?;
    assert_eq!(
        control::validate_direct_review_continuation_target(&store, &id)?,
        id
    );
    control::continue_direct_review(&store, &id, &answer, &ts("2026-12-15T14:05:00Z")?)?;
    control::continue_direct_review(&store, &id, &answer, &ts("2026-12-15T14:05:30Z")?)?;
    let other = NonEmptyText::parse("Use label B")?;
    assert!(matches!(
        control::continue_direct_review(&store, &id, &other, &ts("2026-12-15T14:05:31Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));

    let applied = control::apply(&mut state, store.paths(), &ts("2026-12-15T14:06:00Z")?)?;
    assert_eq!(applied, vec![id.clone()]);
    assert!(store.paths().review_continuation_path(&id).exists());
    control::acknowledge(store.paths(), &applied)?;
    assert!(!store.paths().review_continuation_path(&id).exists());

    assert_eq!(
        state.find_decision(&id).ok_or("source")?.status(),
        DecisionStatus::Obsolete
    );
    let review = state
        .planning()
        .direct_reviews
        .get(&event)
        .ok_or("direct review")?;
    assert_eq!(review.attempts, 2);
    let continuation = review.continuation.as_ref().ok_or("continuation")?;
    assert_eq!(continuation.source_decision_id, id);
    assert_eq!(continuation.answer, answer);
    assert!(!continuation.consumed);
    assert!(state.active_decision(&continuation.decision_id).is_some());

    {
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("expected lock acquisition".into());
        };
        lock.save_state(&state)?;
        lock.release()?;
    }
    control::continue_direct_review(&store, &id, &answer, &ts("2026-12-15T14:07:00Z")?)?;
    assert!(!store.paths().review_continuation_path(&id).exists());
    Ok(())
}
