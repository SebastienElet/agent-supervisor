use super::*;
use agent_supervisor_domain::Permission;
use agent_supervisor_store::store::DeliveryChannel;

const FIXTURE_V0_3_0: &str = include_str!("../fixtures/state_v0_3_0.json");
const FIXTURE_V0_4_1_PR_FIXES: &str = include_str!("../fixtures/state_v0_4_1_pr_fixes.json");
const FIXTURE_V0_4_2_CURRENT: &str = include_str!("../fixtures/state_v0_4_2_current.json");
const FIXTURE_V0_5_0_BUILD_ID: &str = include_str!("../fixtures/state_v0_5_0_build_id.json");
const FIXTURE_V0_5_0_DELIVERY: &str =
    include_str!("../fixtures/state_v0_5_0_delivery_channel.json");
const FIXTURE_V0_5_0_INCIDENT_GAPS: &str =
    include_str!("../fixtures/state_v0_5_0_incident_gaps.json");
const FIXTURE_V0_5_0_COMPLETION_CONFIRM: &str =
    include_str!("../fixtures/state_v0_5_0_completion_confirm.json");
const FIXTURE_V0_5_0_BITBUCKET_OPEN_PRS: &str =
    include_str!("../fixtures/state_v0_5_0_bitbucket_open_prs.json");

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

    let rewritten: Value = serde_json::from_slice(&fs::read(store.paths().state_file())?)?;
    assert!(rewritten.pointer("/planning/pr_fixes").is_none());
    assert!(rewritten.pointer("/planning/reservations").is_none());
    assert!(rewritten.get("adapters").is_none());
    assert_eq!(
        rewritten
            .pointer("/planning/reviews/github:acme-corp~1service#7/intent")
            .and_then(Value::as_str),
        Some("approve")
    );
    let reloaded = store
        .load_state()?
        .ok_or("expected rewritten canonical state.json to reload cleanly")?;
    assert_eq!(reloaded.planning().reviews, loaded.planning().reviews);

    let current: MachineState = serde_json::from_str(FIXTURE_V0_4_2_CURRENT)?;
    assert_eq!(current.planning().reviews.len(), 1);
    assert_eq!(current.planning().executions.len(), 1);
    assert_eq!(current.planning().provider_circuits.len(), 1);
    assert_eq!(current.planning().session_events.sessions.len(), 1);
    assert_eq!(current.planning().loop_detection.attempts.len(), 1);
    assert_eq!(current.planning().outcome_metrics.tasks.len(), 1);
    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&current)?)?;
    assert_eq!(round_tripped, current);

    let v050: MachineState = serde_json::from_str(FIXTURE_V0_5_0_BUILD_ID)?;
    assert_eq!(v050.planning().incidents.incidents.len(), 2);
    assert_eq!(v050.planning().incidents.tasks_by_build.len(), 2);
    let metrics = v050.planning().incidents.metrics();
    assert_eq!(metrics.blocked_seconds, 540);
    assert_eq!(metrics.unobserved_gap_seconds, 0);
    assert_eq!(metrics.unobserved_gaps, 0);
    assert_eq!(metrics.elapsed_seconds, 540);
    assert_eq!(metrics.by_version.len(), 1);
    assert_eq!(metrics.by_build.len(), 2);
    assert!(
        metrics
            .by_build
            .iter()
            .any(|entry| entry.version == "0.5.0" && entry.build_id.as_deref() == Some("e077986"))
    );
    assert!(
        metrics
            .by_build
            .iter()
            .any(|entry| entry.version == "0.5.0" && entry.build_id.is_none())
    );
    let v050_round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&v050)?)?;
    assert_eq!(v050_round_tripped, v050);

    let gap_state: MachineState = serde_json::from_str(FIXTURE_V0_5_0_INCIDENT_GAPS)?;
    let gap_metrics = gap_state.planning().incidents.metrics();
    assert_eq!(gap_metrics.blocked_seconds, 120);
    assert_eq!(gap_metrics.unobserved_gap_seconds, 7_200);
    assert_eq!(gap_metrics.unobserved_gaps, 1);
    assert_eq!(gap_metrics.elapsed_seconds, 7_320);
    let gap_round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&gap_state)?)?;
    assert_eq!(gap_round_tripped, gap_state);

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
fn bitbucket_open_pull_requests_fixture_loads_round_trips_and_rejects_inconsistent_state()
-> Result<(), Box<dyn Error>> {
    type Mutator = fn(&mut Value);

    let loaded: MachineState = serde_json::from_str(FIXTURE_V0_5_0_BITBUCKET_OPEN_PRS)?;
    let bitbucket = loaded
        .adapter_memory(AdapterId::Bitbucket)
        .ok_or("bitbucket adapter memory")?;
    assert_eq!(bitbucket.open_pull_requests.len(), 1);
    assert_eq!(bitbucket.merged_pull_requests.len(), 1);

    let rebuilt = bitbucket.polling_result(AdapterId::Bitbucket)?;
    assert_eq!(rebuilt.pull_requests().len(), 2);
    assert!(rebuilt.pull_requests().iter().any(|pr| {
        pr.number().get() == 42 && pr.state() == agent_supervisor_domain::PullRequestState::Open
    }));
    assert!(rebuilt.pull_requests().iter().any(|pr| {
        pr.number().get() == 41 && pr.state() == agent_supervisor_domain::PullRequestState::Merged
    }));

    let round_tripped: MachineState =
        serde_json::from_str(&serde_json::to_string_pretty(&loaded)?)?;
    assert_eq!(round_tripped, loaded);

    let cases: [(&str, Mutator); 5] = [
        ("merged PR stored in open_pull_requests", |v| {
            if let Some(slot) =
                v.pointer_mut("/adapter_memory/bitbucket/open_pull_requests/0/state")
            {
                *slot = json!("merged");
            }
        }),
        ("open PR stored in merged_pull_requests", |v| {
            if let Some(slot) =
                v.pointer_mut("/adapter_memory/bitbucket/merged_pull_requests/0/state")
            {
                *slot = json!("open");
            }
        }),
        ("github PR stored in bitbucket open_pull_requests", |v| {
            if let Some(slot) =
                v.pointer_mut("/adapter_memory/bitbucket/open_pull_requests/0/forge")
            {
                *slot = json!("github");
            }
        }),
        ("duplicate PR key across open and merged", |v| {
            if let Some(slot) =
                v.pointer_mut("/adapter_memory/bitbucket/merged_pull_requests/0/number")
            {
                *slot = json!(42);
            }
        }),
        ("unknown field in adapter_memory", |v| {
            if let Some(obj) = v
                .pointer_mut("/adapter_memory/bitbucket")
                .and_then(Value::as_object_mut)
            {
                obj.insert("unexpected_field".to_owned(), json!(true));
            }
        }),
    ];

    for (label, mutate) in cases {
        let mut raw: Value = serde_json::from_str(FIXTURE_V0_5_0_BITBUCKET_OPEN_PRS)?;
        mutate(&mut raw);
        assert!(
            serde_json::from_value::<MachineState>(raw).is_err(),
            "expected invalid persisted Bitbucket memory to be rejected: {label}"
        );
    }

    Ok(())
}
