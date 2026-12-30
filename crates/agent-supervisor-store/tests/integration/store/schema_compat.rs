use super::*;
use agent_supervisor_domain::Permission;
use agent_supervisor_store::store::{DeliveryChannel, PersistedWebhookRoute};

const FIXTURE_V0_3_0: &str = include_str!("../../fixtures/state_v0_3_0.json");
const FIXTURE_V0_4_1_PR_FIXES: &str = include_str!("../../fixtures/state_v0_4_1_pr_fixes.json");
const FIXTURE_V0_4_2_CURRENT: &str = include_str!("../../fixtures/state_v0_4_2_current.json");
const FIXTURE_V0_5_0_BUILD_ID: &str = include_str!("../../fixtures/state_v0_5_0_build_id.json");
const FIXTURE_V0_5_0_DELIVERY: &str =
    include_str!("../../fixtures/state_v0_5_0_delivery_channel.json");
const FIXTURE_V0_5_0_INCIDENT_GAPS: &str =
    include_str!("../../fixtures/state_v0_5_0_incident_gaps.json");
const FIXTURE_V0_5_0_COMPLETION_CONFIRM: &str =
    include_str!("../../fixtures/state_v0_5_0_completion_confirm.json");
const FIXTURE_V0_5_0_RETAINED_CLEANUP: &str =
    include_str!("../../fixtures/state_v0_5_0_retained_cleanup.json");
const FIXTURE_V0_5_0_WEBHOOK_ROUTE: &str =
    include_str!("../../fixtures/state_v0_5_0_webhook_route.json");
const FIXTURE_BITBUCKET_OPEN_PR: &str = include_str!("../../fixtures/state_bitbucket_open_pr.json");

#[test]
fn bitbucket_polling_snapshot_round_trips_and_accepts_older_memory() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("schema-compat-bitbucket")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    fs::write(store.paths().state_file(), FIXTURE_BITBUCKET_OPEN_PR)?;
    let state = store.load_state()?.ok_or("state")?;
    let polling = state
        .adapter_memory(AdapterId::Bitbucket)
        .ok_or("Bitbucket memory")?
        .polling_result(AdapterId::Bitbucket)?;
    assert_eq!(polling.pull_requests().len(), 1);
    let reloaded: MachineState = serde_json::from_slice(&serde_json::to_vec(&state)?)?;
    assert_eq!(reloaded, state);

    let mut raw: Value = serde_json::from_str(FIXTURE_BITBUCKET_OPEN_PR)?;
    let memory = raw
        .pointer_mut("/adapter_memory/bitbucket")
        .and_then(Value::as_object_mut)
        .ok_or("Bitbucket memory")?;
    memory.remove("open_pull_requests").ok_or("open snapshot")?;
    let legacy: MachineState = serde_json::from_value(raw)?;
    let legacy_polling = legacy
        .adapter_memory(AdapterId::Bitbucket)
        .ok_or("legacy Bitbucket memory")?
        .polling_result(AdapterId::Bitbucket)?;
    assert!(legacy_polling.pull_requests().is_empty());
    assert_eq!(legacy_polling.collected_at(), polling.collected_at());

    let mut invalid: Value = serde_json::from_str(FIXTURE_BITBUCKET_OPEN_PR)?;
    *invalid
        .pointer_mut("/adapter_memory/bitbucket/open_pull_requests/0/state")
        .ok_or("open pull request state")? = json!("merged");
    assert!(serde_json::from_value::<MachineState>(invalid).is_err());
    Ok(())
}

#[test]
fn previous_state_fixtures_load_and_migrate_renamed_fields_without_loss()
-> Result<(), Box<dyn Error>> {
    let v030: MachineState = serde_json::from_str(FIXTURE_V0_3_0)?;
    assert_eq!(v030.schema_version(), STATE_SCHEMA_VERSION);
    assert_eq!(v030.mode(), RunMode::Live);
    assert!(v030.planning().reviews.is_empty());
    assert!(v030.adapter_memory(AdapterId::Github).is_some());
    assert_eq!(v030.decisions().len(), 1);

    let temp = TempTestDir::new("schema-compat-v041")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    fs::write(store.paths().state_file(), FIXTURE_V0_4_1_PR_FIXES)?;

    let loaded = store
        .load_state()?
        .ok_or("expected v0.4.1 state.json to deserialize cleanly")?;
    let review = loaded
        .planning()
        .reviews
        .get("github:acme-corp/service#7")
        .ok_or("expected pr_fixes entry to migrate into planning.reviews")?;
    assert!(review.started);
    assert_eq!(
        review.evaluation.as_ref().map(|eval| eval.head.as_str()),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(review.completed, vec![Permission::Publish]);
    assert_eq!(review.intent.as_deref(), Some("approve"));
    assert_eq!(
        loaded
            .planning()
            .ci_attempts
            .get("github:acme-corp/service#7"),
        Some(&1)
    );
    assert!(loaded.adapter_memory(AdapterId::Github).is_some());

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock acquisition".into());
    };
    lock.save_state(&loaded)?;
    lock.release()?;

    assert!(store.paths().database_file().exists());
    let reloaded = store
        .load_state()?
        .ok_or("expected rewritten canonical state in sqlite to reload cleanly")?;
    let rewritten: Value = serde_json::to_value(&reloaded)?;
    assert!(rewritten.pointer("/planning/pr_fixes").is_none());
    assert!(rewritten.pointer("/planning/reservations").is_none());
    assert!(rewritten.get("adapters").is_none());
    assert_eq!(
        rewritten
            .pointer("/planning/reviews/github:acme-corp~1service#7/intent")
            .and_then(Value::as_str),
        Some("approve")
    );
    assert_eq!(reloaded.planning().reviews, loaded.planning().reviews);

    let current: MachineState = serde_json::from_str(FIXTURE_V0_4_2_CURRENT)?;
    assert_eq!(current.planning().reviews.len(), 1);
    assert_eq!(current.planning().executions.len(), 1);
    assert_eq!(current.planning().provider_circuits.len(), 1);
    let current_json: Value = serde_json::to_value(&current)?;
    assert!(current_json.pointer("/planning/loop_detection").is_none());
    assert!(current_json.pointer("/planning/incidents").is_none());
    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&current)?)?;
    assert_eq!(round_tripped, current);

    Ok(())
}

#[test]
fn delivery_channel_fixture_loads_and_round_trips() -> Result<(), Box<dyn Error>> {
    let delivery_state: MachineState = serde_json::from_str(FIXTURE_V0_5_0_DELIVERY)?;
    let unverified = delivery_state
        .active_decision(&DecisionId::parse("dec-direct-unverified")?)
        .ok_or("unverified direct decision")?;
    assert_eq!(unverified.delivery_channel(), Some(DeliveryChannel::Direct));
    assert!(unverified.has_unverified_direct_submission());
    let webhook = delivery_state
        .active_decision(&DecisionId::parse("dec-webhook-sent")?)
        .ok_or("webhook decision")?;
    assert_eq!(webhook.delivery_channel(), Some(DeliveryChannel::Webhook));
    assert!(!webhook.has_unverified_direct_submission());
    let done = delivery_state
        .historical_decision(&DecisionId::parse("dec-direct-done")?)
        .ok_or("completed direct decision")?;
    assert_eq!(done.status(), DecisionStatus::Handled);
    assert_eq!(done.delivery_channel(), Some(DeliveryChannel::Direct));
    let delivery_round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&delivery_state)?)?;
    assert_eq!(delivery_round_tripped, delivery_state);

    Ok(())
}

#[test]
fn renamed_and_unknown_planning_fields_reject_conflicting_or_corrupt_state()
-> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("schema-compat-reject")?;
    let store = StateStore::new(temp.path(), RunMode::Live);

    let mut conflicting: Value = serde_json::from_str(FIXTURE_V0_4_1_PR_FIXES)?;
    conflicting
        .pointer_mut("/planning")
        .and_then(Value::as_object_mut)
        .ok_or("planning object")?
        .insert("reviews".to_owned(), json!({}));
    fs::write(
        store.paths().state_file(),
        serde_json::to_vec(&conflicting)?,
    )?;
    assert!(matches!(
        store.load_state(),
        Err(StoreError::InvalidJson { .. })
    ));

    let mut unknown_planning_field: Value = serde_json::from_str(FIXTURE_V0_4_2_CURRENT)?;
    unknown_planning_field
        .pointer_mut("/planning")
        .and_then(Value::as_object_mut)
        .ok_or("planning object")?
        .insert("unknown_legacy_typo".to_owned(), json!({}));
    fs::write(
        store.paths().state_file(),
        serde_json::to_vec(&unknown_planning_field)?,
    )?;
    assert!(matches!(
        store.load_state(),
        Err(StoreError::InvalidJson { .. })
    ));

    Ok(())
}

#[test]
fn profile_model_persistence_keeps_existing_models_and_supports_omitted_model()
-> Result<(), Box<dyn Error>> {
    let existing: MachineState = serde_json::from_str(FIXTURE_V0_4_2_CURRENT)?;
    assert_eq!(
        existing
            .planning()
            .executions
            .get("acme-corp/service#42")
            .and_then(|exec| exec.profile.as_ref())
            .and_then(|profile| profile.definition.model.as_deref()),
        Some("gpt-5")
    );

    let mut omitted_model: Value = serde_json::from_str(FIXTURE_V0_4_2_CURRENT)?;
    omitted_model
        .pointer_mut("/planning/executions/acme-corp~1service#42/profile/definition")
        .and_then(Value::as_object_mut)
        .ok_or("profile definition object")?
        .remove("model");
    let omitted_state: MachineState = serde_json::from_value(omitted_model)?;
    assert_eq!(
        omitted_state
            .planning()
            .executions
            .get("acme-corp/service#42")
            .and_then(|exec| exec.profile.as_ref())
            .and_then(|profile| profile.definition.model.as_deref()),
        None
    );
    let omitted_json: Value = serde_json::to_value(&omitted_state)?;
    assert!(
        omitted_json
            .pointer("/planning/executions/acme-corp~1service#42/profile/definition/model")
            .is_none()
    );
    let omitted_round_tripped: MachineState = serde_json::from_value(omitted_json)?;
    assert_eq!(omitted_round_tripped, omitted_state);

    let mut empty_model: Value = serde_json::from_str(FIXTURE_V0_4_2_CURRENT)?;
    *empty_model
        .pointer_mut("/planning/executions/acme-corp~1service#42/profile/definition/model")
        .ok_or("profile definition model")? = json!("");
    assert!(serde_json::from_value::<MachineState>(empty_model).is_err());

    Ok(())
}

#[test]
fn completion_confirmation_fixture_loads_round_trips_and_rejects_inconsistent_fields()
-> Result<(), Box<dyn Error>> {
    type Mutator = fn(&mut Value);

    let loaded: MachineState = serde_json::from_str(FIXTURE_V0_5_0_COMPLETION_CONFIRM)?;
    let confirmed = loaded
        .planning()
        .executions
        .get("acme-corp/service#42")
        .ok_or("confirmed execution")?;
    let confirmed_state = confirmed.completion.as_ref().ok_or("completion state")?;
    assert_eq!(confirmed_state.observed_at.as_str(), "2026-12-15T13:54:00Z");
    assert_eq!(confirmed_state.completion_seq, 2);
    assert!(confirmed_state.confirmed);
    assert!(confirmed.is_completion_confirmed());

    let pending = loaded
        .planning()
        .executions
        .get("acme-corp/service#43")
        .ok_or("pending execution")?;
    let pending_state = pending.completion.as_ref().ok_or("pending completion")?;
    assert_eq!(pending_state.observed_at.as_str(), "2026-12-15T13:59:00Z");
    assert_eq!(pending_state.completion_seq, 1);
    assert!(!pending_state.confirmed);
    assert!(!pending.is_completion_confirmed());

    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&loaded)?)?;
    assert_eq!(round_tripped, loaded);

    let cases: [(&str, Mutator); 6] = [
        ("future completion.observed_at", |v| {
            if let Some(slot) =
                v.pointer_mut("/planning/executions/acme-corp~1service#42/completion/observed_at")
            {
                *slot = json!("2026-12-15T14:01:00Z");
            }
        }),
        ("missing completion_seq", |v| {
            if let Some(obj) = v
                .pointer_mut("/planning/executions/acme-corp~1service#43/completion")
                .and_then(Value::as_object_mut)
            {
                obj.remove("completion_seq");
            }
        }),
        ("missing observed_at", |v| {
            if let Some(obj) = v
                .pointer_mut("/planning/executions/acme-corp~1service#43/completion")
                .and_then(Value::as_object_mut)
            {
                obj.remove("observed_at");
            }
        }),
        ("completion_seq not exceeding before_completion", |v| {
            if let Some(slot) = v
                .pointer_mut("/planning/executions/acme-corp~1service#42/completion/completion_seq")
            {
                *slot = json!(1);
            }
        }),
        ("completion on unverified execution", |v| {
            if let Some(slot) = v.pointer_mut("/planning/executions/acme-corp~1service#43/verified")
            {
                *slot = json!(false);
            }
        }),
        ("unknown field in completion", |v| {
            if let Some(obj) = v
                .pointer_mut("/planning/executions/acme-corp~1service#43/completion")
                .and_then(Value::as_object_mut)
            {
                obj.insert("unexpected".to_owned(), json!(true));
            }
        }),
    ];

    for (label, mutate) in cases {
        let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_COMPLETION_CONFIRM)?;
        mutate(&mut raw);
        assert!(
            serde_json::from_value::<MachineState>(raw).is_err(),
            "expected invalid persisted execution to be rejected: {label}"
        );
    }

    Ok(())
}

#[test]
fn webhook_route_fixture_loads_round_trips_and_rejects_inconsistent_metadata()
-> Result<(), Box<dyn Error>> {
    let state: MachineState = serde_json::from_str(FIXTURE_V0_5_0_WEBHOOK_ROUTE)?;
    let work = state
        .active_decision(&DecisionId::parse("dec-work-routed")?)
        .ok_or("work decision")?;
    assert_eq!(
        work.origin_context().map(NonEmptyText::as_str),
        Some("work")
    );
    assert_eq!(
        work.webhook_route(),
        Some(&PersistedWebhookRoute::Named {
            context: NonEmptyText::parse("work")?,
            destination: NonEmptyText::parse("work_bot")?,
        })
    );
    let personal = state
        .active_decision(&DecisionId::parse("dec-personal-legacy")?)
        .ok_or("personal decision")?;
    assert_eq!(
        personal.origin_context().map(NonEmptyText::as_str),
        Some("personal")
    );
    assert_eq!(
        personal.webhook_route(),
        Some(&PersistedWebhookRoute::Legacy {
            context: Some(NonEmptyText::parse("personal")?),
        })
    );

    let round_tripped: MachineState = serde_json::from_str(&serde_json::to_string_pretty(&state)?)?;
    assert_eq!(round_tripped, state);

    let mut conflicting_context: Value = serde_json::from_str(FIXTURE_V0_5_0_WEBHOOK_ROUTE)?;
    if let Some(slot) = conflicting_context.pointer_mut("/decisions/0/origin_context") {
        *slot = json!("personal");
    }
    assert!(serde_json::from_value::<MachineState>(conflicting_context).is_err());

    let mut direct_with_webhook_route: Value = serde_json::from_str(FIXTURE_V0_5_0_WEBHOOK_ROUTE)?;
    if let Some(slot) = direct_with_webhook_route.pointer_mut("/decisions/0/delivery_channel") {
        *slot = json!("direct");
    }
    assert!(serde_json::from_value::<MachineState>(direct_with_webhook_route).is_err());

    let mut pending_routed = personal.clone();
    let t1 = Timestamp::parse("2026-12-15T14:21:00Z")?;
    assert!(
        pending_routed
            .mark_sent_via(t1.clone(), DeliveryChannel::Direct)
            .is_err()
    );
    assert!(pending_routed.record_direct_submission().is_err());
    assert!(pending_routed.verify_direct_submission().is_err());
    assert!(
        pending_routed
            .mark_direct_completed(t1, NonEmptyText::parse("Completed")?)
            .is_err()
    );

    Ok(())
}

#[test]
fn retained_cleanup_fixture_loads_round_trips_and_rejects_invalid_bindings()
-> Result<(), Box<dyn Error>> {
    type MutationCase = (&'static str, fn(&mut Value));

    let state: MachineState = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    let cleanup = state
        .planning()
        .session_cleanups
        .get("term_rc_1")
        .ok_or("retained cleanup record")?;
    let retained = cleanup.retained.as_ref().ok_or("retained execution")?;
    assert_eq!(retained.decision_id, "v050-rc-1");
    assert_eq!(retained.before_completion, Some(1));
    let completion = retained.completion.as_ref().ok_or("retained completion")?;
    assert_eq!(completion.completion_seq, 2);
    assert!(completion.confirmed);

    let round_tripped: MachineState = serde_json::from_str(&serde_json::to_string_pretty(&state)?)?;
    assert_eq!(round_tripped, state);

    let mut legacy_raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    if let Some(obj) = legacy_raw
        .pointer_mut("/planning/session_cleanups/term_rc_1")
        .and_then(Value::as_object_mut)
    {
        obj.remove("retained");
    }
    let legacy: MachineState = serde_json::from_value(legacy_raw)?;
    let legacy_cleanup = legacy
        .planning()
        .session_cleanups
        .get("term_rc_1")
        .ok_or("legacy cleanup record")?;
    assert!(legacy_cleanup.retained.is_none());
    let serialized: Value = serde_json::to_value(&legacy)?;
    assert!(
        serialized
            .pointer("/planning/session_cleanups/term_rc_1/retained")
            .is_none()
    );

    let cases: [MutationCase; 5] = [
        ("future observed_at", |v| {
            if let Some(slot) = v
                .pointer_mut("/planning/session_cleanups/term_rc_1/retained/completion/observed_at")
            {
                *slot = json!("2026-12-15T14:01:00Z");
            }
        }),
        ("completion_seq not exceeding before_completion", |v| {
            if let Some(slot) = v.pointer_mut(
                "/planning/session_cleanups/term_rc_1/retained/completion/completion_seq",
            ) {
                *slot = json!(1);
            }
        }),
        ("invalid decision_id", |v| {
            if let Some(slot) =
                v.pointer_mut("/planning/session_cleanups/term_rc_1/retained/decision_id")
            {
                *slot = json!("   ");
            }
        }),
        ("empty work_id", |v| {
            if let Some(slot) = v.pointer_mut("/planning/session_cleanups/term_rc_1/work_id") {
                *slot = json!(" ");
            }
        }),
        ("unknown field in retained", |v| {
            if let Some(obj) = v
                .pointer_mut("/planning/session_cleanups/term_rc_1/retained")
                .and_then(Value::as_object_mut)
            {
                obj.insert("unexpected".to_owned(), json!(true));
            }
        }),
    ];

    for (label, mutate) in cases {
        let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
        mutate(&mut raw);
        assert!(
            serde_json::from_value::<MachineState>(raw).is_err(),
            "expected invalid retained cleanup execution to be rejected: {label}"
        );
    }

    Ok(())
}

#[test]
fn legacy_outcome_metrics_state_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    let raw: Value = serde_json::from_str(FIXTURE_V0_4_2_CURRENT)?;
    assert!(raw.pointer("/planning/outcome_metrics").is_some());
    let loaded: MachineState = serde_json::from_value(raw)?;
    let rewritten: Value = serde_json::to_value(&loaded)?;
    assert!(rewritten.pointer("/planning/outcome_metrics").is_none());
    let round_tripped: MachineState = serde_json::from_value(rewritten)?;
    assert_eq!(round_tripped, loaded);
    Ok(())
}

#[test]
fn legacy_session_events_state_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    for fixture in [
        FIXTURE_V0_4_2_CURRENT,
        FIXTURE_V0_5_0_BUILD_ID,
        FIXTURE_V0_5_0_INCIDENT_GAPS,
    ] {
        let raw: Value = serde_json::from_str(fixture)?;
        assert!(raw.pointer("/planning/session_events").is_some());
        let loaded: MachineState = serde_json::from_value(raw)?;
        let rewritten: Value = serde_json::to_value(&loaded)?;
        assert!(rewritten.pointer("/planning/session_events").is_none());
        let round_tripped: MachineState = serde_json::from_value(rewritten)?;
        assert_eq!(round_tripped, loaded);
    }
    Ok(())
}

#[test]
fn legacy_reservations_state_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    let raw_v041: Value = serde_json::from_str(FIXTURE_V0_4_1_PR_FIXES)?;
    assert!(raw_v041.pointer("/planning/reservations").is_some());
    let loaded_v041: MachineState = serde_json::from_value(raw_v041)?;
    let rewritten_v041: Value = serde_json::to_value(&loaded_v041)?;
    assert!(rewritten_v041.pointer("/planning/reservations").is_none());
    let round_tripped_v041: MachineState = serde_json::from_value(rewritten_v041)?;
    assert_eq!(round_tripped_v041, loaded_v041);

    for fixture in [FIXTURE_V0_4_2_CURRENT, FIXTURE_V0_5_0_BUILD_ID] {
        let mut raw: Value = serde_json::from_str(fixture)?;
        raw.pointer_mut("/planning")
            .and_then(Value::as_object_mut)
            .ok_or("planning object")?
            .insert(
                "reservations".to_owned(),
                json!({
                    "acme-corp/service#42": {
                        "delivery": "Starting",
                        "candidate_id": "legacy-dec-1",
                        "work_id": "acme-corp/service#42",
                        "repository": "acme-corp/service",
                        "reserved_at": "2026-12-15T14:00:00Z",
                        "active": true
                    }
                }),
            );
        let loaded: MachineState = serde_json::from_value(raw)?;
        let rewritten: Value = serde_json::to_value(&loaded)?;
        assert!(rewritten.pointer("/planning/reservations").is_none());
        let round_tripped: MachineState = serde_json::from_value(rewritten)?;
        assert_eq!(round_tripped, loaded);
    }

    Ok(())
}

#[test]
fn legacy_incidents_state_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    for (name, fixture) in [
        ("v0.4.1_pr_fixes", FIXTURE_V0_4_1_PR_FIXES),
        ("v0.4.2_current", FIXTURE_V0_4_2_CURRENT),
        ("v0.5.0_build_id", FIXTURE_V0_5_0_BUILD_ID),
        ("v0.5.0_incident_gaps", FIXTURE_V0_5_0_INCIDENT_GAPS),
    ] {
        let raw: Value = serde_json::from_str(fixture)?;
        assert!(
            raw.pointer("/planning/incidents").is_some(),
            "{name} fixture should contain legacy planning.incidents"
        );
        let loaded: MachineState = serde_json::from_value(raw)?;
        let rewritten: Value = serde_json::to_value(&loaded)?;
        assert!(
            rewritten.pointer("/planning/incidents").is_none(),
            "{name} should discard planning.incidents on rewrite"
        );
        let round_tripped: MachineState = serde_json::from_value(rewritten)?;
        assert_eq!(round_tripped, loaded, "{name}");
    }
    Ok(())
}

#[test]
fn direct_review_continuation_round_trips_and_rejects_invalid_fields() -> Result<(), Box<dyn Error>>
{
    let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    let review = raw
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(Value::as_object_mut)
        .ok_or("fixture direct_review")?;
    review.insert(
        "continuation".to_owned(),
        json!({
            "decision_id": "review-continue-0123456789abcdef0123456789abcdef",
            "source_decision_id": "v050-rc-1",
            "answer": "Use label A (comment #42)",
            "authorized_at": "2026-12-15T13:59:00Z",
            "consumed": true
        }),
    );
    let loaded: MachineState = serde_json::from_value(raw.clone())?;
    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&loaded)?)?;
    assert_eq!(round_tripped, loaded);

    let mut future_ts = raw.clone();
    if let Some(slot) = future_ts
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(|value| value.pointer_mut("/continuation/authorized_at"))
    {
        *slot = json!("2026-12-15T14:01:00Z");
    }
    assert!(serde_json::from_value::<MachineState>(future_ts).is_err());

    let mut oversized = raw;
    if let Some(slot) = oversized
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(|value| value.pointer_mut("/continuation/answer"))
    {
        *slot = json!("a".repeat(agent_supervisor_store::control::MAX_REVIEW_ANSWER_BYTES + 1));
    }
    assert!(serde_json::from_value::<MachineState>(oversized).is_err());
    Ok(())
}

#[test]
fn direct_review_stop_round_trips_and_rejects_inconsistent_fields() -> Result<(), Box<dyn Error>> {
    let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    let review = raw
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(Value::as_object_mut)
        .ok_or("fixture direct_review")?;
    review.insert(
        "stopped".to_owned(),
        json!({
            "decision_id": "v050-rc-1",
            "terminal_id": "term_rc_1",
            "stopped_at": "2026-12-15T13:59:00Z"
        }),
    );
    let loaded: MachineState = serde_json::from_value(raw.clone())?;
    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&loaded)?)?;
    assert_eq!(round_tripped, loaded);

    let mut future_ts = raw.clone();
    if let Some(slot) = future_ts
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(|value| value.pointer_mut("/stopped/stopped_at"))
    {
        *slot = json!("2026-12-15T14:01:00Z");
    }
    assert!(serde_json::from_value::<MachineState>(future_ts).is_err());

    let mut verdict_and_stop = raw;
    if let Some(slot) = verdict_and_stop
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(|value| value.pointer_mut("/verdict_observed"))
    {
        *slot = json!(true);
    }
    assert!(serde_json::from_value::<MachineState>(verdict_and_stop).is_err());
    Ok(())
}

#[test]
fn post_merge_validation_state_round_trips_and_rejects_invalid_fields() -> Result<(), Box<dyn Error>>
{
    let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    raw.pointer_mut("/planning")
        .and_then(Value::as_object_mut)
        .ok_or("planning object")?
        .insert(
            "post_merge_validations".to_owned(),
            json!({
                "ACME-42": {
                    "episode": 1,
                    "active": true,
                    "decision_id": "post-merge-validation-0123456789abcdef0123456789abcdef"
                }
            }),
        );
    let loaded: MachineState = serde_json::from_value(raw.clone())?;
    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&loaded)?)?;
    assert_eq!(round_tripped, loaded);

    for (label, entry_key, entry_value) in [
        (
            "zero episode",
            "ACME-42",
            json!({"episode": 0, "active": true}),
        ),
        (
            "inactive with decision_id",
            "ACME-42",
            json!({"episode": 1, "active": false, "decision_id": "post-merge-validation-1"}),
        ),
        ("blank work key", " ", json!({"episode": 1, "active": true})),
        (
            "unknown field",
            "ACME-42",
            json!({"episode": 1, "active": true, "extra": 1}),
        ),
    ] {
        let mut invalid = raw.clone();
        invalid
            .pointer_mut("/planning")
            .and_then(Value::as_object_mut)
            .ok_or("planning")?
            .insert(
                "post_merge_validations".to_owned(),
                json!({ entry_key: entry_value }),
            );
        assert!(
            serde_json::from_value::<MachineState>(invalid).is_err(),
            "expected invalid post_merge_validations to be rejected: {label}"
        );
    }
    Ok(())
}

#[test]
fn direct_review_disposition_round_trips_and_rejects_invalid_combinations()
-> Result<(), Box<dyn Error>> {
    let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    let event_key = "github:acme-corp/service#42:head=0123456789abcdef0123456789abcdef01234567";
    let head = "b".repeat(40);
    raw.pointer_mut("/planning")
        .and_then(Value::as_object_mut)
        .ok_or("planning")?
        .insert(
            "direct_reviews".to_owned(),
            json!({
                event_key: {
                    "reviewer": "work-bot",
                    "attempts": 1,
                    "step_result": "steps.review.review.result",
                    "verdict_observed": false,
                    "disposition": {
                        "decision_id": "review-disp-1",
                        "terminal_id": "term_rc_1",
                        "checkout_head": head,
                        "delivered_pr": {
                            "forge": "github",
                            "repository": "acme-corp/service",
                            "number": 43
                        },
                        "reason": "Delivered in PR #43",
                        "disposed_at": "2026-12-15T14:00:00Z"
                    }
                }
            }),
        );
    let loaded: MachineState = serde_json::from_value(raw.clone())?;
    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&loaded)?)?;
    assert_eq!(round_tripped, loaded);

    let mut future_ts = raw.clone();
    *future_ts
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.get_mut(event_key))
        .and_then(|value| value.pointer_mut("/disposition/disposed_at"))
        .ok_or("disposed_at")? = json!("2027-01-01T00:00:00Z");
    assert!(serde_json::from_value::<MachineState>(future_ts).is_err());

    let mut same_pr = raw.clone();
    *same_pr
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.get_mut(event_key))
        .and_then(|value| value.pointer_mut("/disposition/delivered_pr/number"))
        .ok_or("delivered_pr number")? = json!(42);
    assert!(serde_json::from_value::<MachineState>(same_pr).is_err());

    let mut other_repo = raw.clone();
    *other_repo
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.get_mut(event_key))
        .and_then(|value| value.pointer_mut("/disposition/delivered_pr/repository"))
        .ok_or("delivered_pr repo")? = json!("other/repo");
    assert!(serde_json::from_value::<MachineState>(other_repo).is_err());

    let mut stop_and_disposition = raw;
    stop_and_disposition
        .pointer_mut("/planning/direct_reviews")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.get_mut(event_key))
        .and_then(Value::as_object_mut)
        .ok_or("review object")?
        .insert(
            "stopped".to_owned(),
            json!({
                "decision_id": "review-disp-1",
                "terminal_id": "term_rc_1",
                "stopped_at": "2026-12-15T14:00:00Z"
            }),
        );
    assert!(serde_json::from_value::<MachineState>(stop_and_disposition).is_err());
    Ok(())
}

#[test]
fn session_cleanup_delivered_event_round_trips_and_rejects_invalid_bindings()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{
        CommitSha, EventId, ExternalId, Forge, PullRequestKey, PullRequestNumber, RepositoryId,
        TicketState, Tracker,
    };

    let ticket_event = EventId::Ticket {
        tracker: Tracker::Linear,
        ticket_id: ExternalId::parse("linear-uuid-42")?,
        state: TicketState::parse("in_progress")?,
        updated_at: ts("2026-12-15T14:00:00Z")?,
    };
    let pr_event = EventId::PullRequestHead {
        pr: PullRequestKey::new(
            Forge::Github,
            RepositoryId::parse("acme/service")?,
            PullRequestNumber::new(42)?,
        ),
        head_sha: CommitSha::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?,
    };
    let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    let cleanup = raw
        .pointer_mut("/planning/session_cleanups")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(Value::as_object_mut)
        .ok_or("cleanup record")?;
    cleanup.insert("work_id".to_owned(), json!("ACME-42"));
    cleanup.insert(
        "delivered_event".to_owned(),
        serde_json::to_value(&ticket_event)?,
    );
    let loaded: MachineState = serde_json::from_value(raw.clone())?;
    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&loaded)?)?;
    assert_eq!(round_tripped, loaded);

    let mut non_ticket = raw.clone();
    non_ticket
        .pointer_mut("/planning/session_cleanups")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(Value::as_object_mut)
        .ok_or("cleanup record")?
        .insert(
            "delivered_event".to_owned(),
            serde_json::to_value(&pr_event)?,
        );
    assert!(serde_json::from_value::<MachineState>(non_ticket).is_err());

    let mut pr_work = raw;
    pr_work
        .pointer_mut("/planning/session_cleanups")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(Value::as_object_mut)
        .ok_or("cleanup record")?
        .insert("work_id".to_owned(), json!("pr:github:acme/service#42"));
    assert!(serde_json::from_value::<MachineState>(pr_work).is_err());
    Ok(())
}

fn first_cleanup_mut(
    raw: &mut Value,
) -> Result<&mut serde_json::Map<String, Value>, Box<dyn Error>> {
    raw.pointer_mut("/planning/session_cleanups")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.values_mut().next())
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "cleanup record".into())
}

#[test]
fn session_cleanup_revision_resolution_round_trips_and_validates_invariants()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{EventId, ExternalId, TicketState, Tracker};
    use agent_supervisor_store::{
        cleanup::{CleanupRevisionResolution, CleanupRevisionResolutionKind},
        store::DecisionId,
    };

    let ticket_event = EventId::Ticket {
        tracker: Tracker::Linear,
        ticket_id: ExternalId::parse("linear-uuid-42")?,
        state: TicketState::parse("in_progress")?,
        updated_at: ts("2026-12-15T14:00:00Z")?,
    };
    let res = |kind, at: &str| -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::to_value(CleanupRevisionResolution {
            decision_id: DecisionId::parse("cleanup-revision-ambiguous-1")?,
            resolution: kind,
            resolved_at: ts(at)?,
        })?)
    };
    let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_RETAINED_CLEANUP)?;
    let cleanup = first_cleanup_mut(&mut raw)?;
    cleanup.insert("work_id".to_owned(), json!("ACME-42"));
    cleanup.insert("closed".to_owned(), json!(true));
    cleanup.insert(
        "revision_resolution".to_owned(),
        res(CleanupRevisionResolutionKind::Rerun, "2026-12-15T14:00:00Z")?,
    );
    let rerun_loaded: MachineState = serde_json::from_value(raw.clone())?;
    assert_eq!(
        serde_json::from_str::<MachineState>(&serde_json::to_string(&rerun_loaded)?)?,
        rerun_loaded
    );

    let mut delivered_ok = raw.clone();
    let cleanup = first_cleanup_mut(&mut delivered_ok)?;
    cleanup.insert(
        "delivered_event".to_owned(),
        serde_json::to_value(&ticket_event)?,
    );
    cleanup.insert(
        "revision_resolution".to_owned(),
        res(
            CleanupRevisionResolutionKind::Delivered,
            "2026-12-15T14:00:00Z",
        )?,
    );
    let delivered_loaded: MachineState = serde_json::from_value(delivered_ok)?;
    assert_eq!(
        serde_json::from_str::<MachineState>(&serde_json::to_string(&delivered_loaded)?)?,
        delivered_loaded
    );

    let mut open_record = raw.clone();
    first_cleanup_mut(&mut open_record)?.insert("closed".to_owned(), json!(false));
    assert!(serde_json::from_value::<MachineState>(open_record).is_err());

    let mut pr_record = raw.clone();
    first_cleanup_mut(&mut pr_record)?
        .insert("work_id".to_owned(), json!("pr:github:acme/service#42"));
    assert!(serde_json::from_value::<MachineState>(pr_record).is_err());

    let mut future_resolution = raw.clone();
    first_cleanup_mut(&mut future_resolution)?.insert(
        "revision_resolution".to_owned(),
        res(CleanupRevisionResolutionKind::Rerun, "2026-12-16T00:00:00Z")?,
    );
    assert!(serde_json::from_value::<MachineState>(future_resolution).is_err());

    let mut delivered_missing_event = raw;
    first_cleanup_mut(&mut delivered_missing_event)?.insert(
        "revision_resolution".to_owned(),
        res(
            CleanupRevisionResolutionKind::Delivered,
            "2026-12-15T14:00:00Z",
        )?,
    );
    assert!(serde_json::from_value::<MachineState>(delivered_missing_event).is_err());
    Ok(())
}

fn make_cleanup_ambiguity_state(
    sent: bool,
    with_context: bool,
    with_cleanup: bool,
) -> Result<
    (
        MachineState,
        agent_supervisor_store::store::DecisionId,
        agent_supervisor_domain::EventId,
    ),
    Box<dyn Error>,
> {
    use agent_supervisor_domain::{EventId, ExternalId, NonEmptyText, TicketState, Tracker};
    use agent_supervisor_store::{
        cleanup::{CloseRequest, SessionCleanup},
        store::{
            DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext,
            RunMode,
        },
    };

    let created_at = ts("2026-12-15T14:00:00Z")?;
    let sent_at = ts("2026-12-15T14:05:00Z")?;
    let ticket_event = EventId::Ticket {
        tracker: Tracker::Linear,
        ticket_id: ExternalId::parse("linear-uuid-42")?,
        state: TicketState::parse("in_progress")?,
        updated_at: ts("2026-12-15T13:00:00Z")?,
    };
    let mut state = MachineState::empty(RunMode::Live, created_at.clone());
    let id = DecisionId::parse("cleanup-revision-ambiguous-test")?;
    let decision = DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("cleanup_revision_ambiguous")?,
        vec![ticket_event.clone()],
        NonEmptyText::parse("Legacy ambiguity")?,
        created_at.clone(),
    )?;
    state.insert_pending_decision(decision)?;
    if with_context {
        state.set_decision_human_context(
            &id,
            HumanDecisionContext {
                work_id: NonEmptyText::parse("ACME-42")?,
                question: Some(NonEmptyText::parse("Confirm rerun or delivered")?),
            },
        )?;
    }
    if sent {
        state.mark_decision_sent_via(&id, sent_at, DeliveryChannel::Webhook)?;
    }
    if with_cleanup {
        let mut cleanup = SessionCleanup::new("ACME-42".to_owned(), None);
        cleanup.closed = true;
        cleanup.request = Some(CloseRequest {
            reason: "pull_request_merged".to_owned(),
            merged_pull_request: None,
        });
        cleanup.event(&created_at, "closed:pull_request_merged".to_owned());
        state
            .planning_mut()
            .session_cleanups
            .insert("term-orphan".to_owned(), cleanup);
    }
    Ok((state, id, ticket_event))
}

#[test]
fn resolve_cleanup_revision_ambiguity_rejects_invalid_inputs_and_states()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::NonEmptyText;
    use agent_supervisor_store::{
        cleanup::CleanupRevisionResolutionKind,
        store::{DecisionId, DecisionKind, DecisionRecord, StoreError},
    };

    let created_at = ts("2026-12-15T14:00:00Z")?;
    let resolved_at = ts("2026-12-15T14:10:00Z")?;
    let (mut state, id, ticket_event) = make_cleanup_ambiguity_state(true, true, true)?;

    let missing = DecisionId::parse("cleanup-revision-ambiguous-missing")?;
    assert!(matches!(
        state.resolve_cleanup_revision_ambiguity(
            &missing,
            CleanupRevisionResolutionKind::Rerun,
            resolved_at.clone()
        ),
        Err(StoreError::DecisionNotFound { .. })
    ));

    let wrong_kind_id = DecisionId::parse("issue-start-wrong")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        wrong_kind_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![ticket_event],
        NonEmptyText::parse("Start issue")?,
        created_at,
    )?)?;
    assert!(matches!(
        state.resolve_cleanup_revision_ambiguity(
            &wrong_kind_id,
            CleanupRevisionResolutionKind::Rerun,
            resolved_at.clone()
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    let (mut no_ctx, no_ctx_id, _) = make_cleanup_ambiguity_state(true, false, true)?;
    assert!(matches!(
        no_ctx.resolve_cleanup_revision_ambiguity(
            &no_ctx_id,
            CleanupRevisionResolutionKind::Rerun,
            resolved_at.clone()
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    let (mut no_cleanup, no_cleanup_id, _) = make_cleanup_ambiguity_state(true, true, false)?;
    assert!(matches!(
        no_cleanup.resolve_cleanup_revision_ambiguity(
            &no_cleanup_id,
            CleanupRevisionResolutionKind::Rerun,
            resolved_at.clone()
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    assert!(matches!(
        state.resolve_cleanup_revision_ambiguity(
            &id,
            CleanupRevisionResolutionKind::Rerun,
            ts("2026-12-15T14:04:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    let (mut obsoleted, obs_id, _) = make_cleanup_ambiguity_state(true, true, true)?;
    obsoleted.mark_decision_obsolete(
        &obs_id,
        resolved_at,
        NonEmptyText::parse("An open pull request covers the work")?,
    )?;
    assert!(matches!(
        obsoleted.resolve_cleanup_revision_ambiguity(
            &obs_id,
            CleanupRevisionResolutionKind::Rerun,
            ts("2026-12-15T14:15:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));
    Ok(())
}

#[test]
fn resolve_cleanup_revision_ambiguity_is_idempotent_and_rejects_conflicts()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::{
        cleanup::CleanupRevisionResolutionKind,
        store::{DecisionRecord, DecisionStatus, StoreError},
    };

    let resolved_at = ts("2026-12-15T14:10:00Z")?;
    let (mut state, id, ticket_event) = make_cleanup_ambiguity_state(true, true, true)?;
    state.resolve_cleanup_revision_ambiguity(
        &id,
        CleanupRevisionResolutionKind::Delivered,
        resolved_at.clone(),
    )?;
    assert_eq!(
        state.find_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    let cleanup = state
        .planning()
        .session_cleanups
        .get("term-orphan")
        .ok_or("cleanup")?;
    assert_eq!(cleanup.delivered_event.as_ref(), Some(&ticket_event));
    assert!(cleanup.blocks_ticket_start());

    state.resolve_cleanup_revision_ambiguity(
        &id,
        CleanupRevisionResolutionKind::Delivered,
        ts("2026-12-15T14:15:00Z")?,
    )?;
    assert!(matches!(
        state.resolve_cleanup_revision_ambiguity(
            &id,
            CleanupRevisionResolutionKind::Rerun,
            ts("2026-12-15T14:20:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    let (mut unsent, unsent_id, _) = make_cleanup_ambiguity_state(false, true, true)?;
    unsent.resolve_cleanup_revision_ambiguity(
        &unsent_id,
        CleanupRevisionResolutionKind::Rerun,
        resolved_at,
    )?;
    assert_eq!(
        unsent.find_decision(&unsent_id).map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    assert!(
        !unsent
            .planning()
            .session_cleanups
            .get("term-orphan")
            .ok_or("cleanup")?
            .blocks_ticket_start()
    );
    Ok(())
}
