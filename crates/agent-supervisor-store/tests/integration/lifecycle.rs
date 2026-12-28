use std::{error::Error, fs, path::PathBuf, sync::atomic::AtomicU64};

use agent_supervisor_domain::{
    CommitSha, CoordinatorId, ExternalId, Forge, HerdrId, NonEmptyText, PullRequestNumber,
    RepositoryId, TicketState, Timestamp, Tracker,
    lifecycle::{
        EscalationQuestion, EscalationReason, FencingToken, IntentionKind, IntentionState,
        ObservedTicket, ProbeOutcome, ProbeResolution, PublishedPullRequest, PullRequestLifecycle,
        Repository, SessionLifecycle, TicketIdentity, WorkItemEpoch, WorkItemId,
    },
};
use agent_supervisor_store::{
    lifecycle::{
        IntentionTarget, LifecycleRetentionPolicy, LifecycleStoreError, RetainedDimension,
    },
    store::{MachineState, RunLockAcquisition, RunMode, StateStore, StoreError},
};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = DIR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-lifecycle-store-{label}-{}-{seq}",
            std::process::id()
        ));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn github_item(repo: &str, number: &str, epoch: u64) -> Result<WorkItemId, Box<dyn Error>> {
    Ok(WorkItemId::new(
        Repository::new(Forge::Github, RepositoryId::parse(repo)?),
        TicketIdentity::new(Tracker::GithubIssues, ExternalId::parse(number)?),
        WorkItemEpoch::new(epoch)?,
    ))
}

#[test]
fn lifecycle_aggregates_and_outbox_round_trip_atomically_in_state_json()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("atomic-round-trip")?;
    let store = StateStore::new(&dir.0, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:00:10Z")?;
    let t2 = ts("2026-12-28T10:00:20Z")?;
    let id = github_item("acme-corp/service", "304", 1)?;
    let owner = CoordinatorId::parse("supervisor-live")?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let entry = state
        .lifecycles_mut()
        .entry_or_create(id.clone(), t0.clone());
    entry.retained.ticket = Some(RetainedDimension::new(
        ObservedTicket {
            state: TicketState::parse("open")?,
            assigned_to_supervisor: true,
        },
        t0.clone(),
    ));

    let intention = state.lifecycles_mut().register_pending_intention(
        &id,
        IntentionKind::StartSession,
        owner,
        IntentionTarget {
            decision_id: Some("dec-304".to_owned()),
            branch: Some("issue-304-workflow".to_owned()),
            terminal_id: None,
            pane_id: None,
        },
        t0,
        300,
    )?;
    assert_eq!(intention.fencing_token(), FencingToken::INITIAL);
    lock.save_state(&state)?;

    let reloaded = store.load_state()?.ok_or("reloaded state")?;
    assert_eq!(reloaded, state);
    assert_eq!(reloaded.lifecycles().items().len(), 1);
    assert_eq!(reloaded.lifecycles().outbox().len(), 1);
    let outbox = reloaded
        .lifecycles()
        .outbox_entry(intention.idempotency_key())
        .ok_or("outbox entry")?;
    assert!(matches!(outbox.state, IntentionState::Pending { .. }));
    assert!(outbox.is_in_flight());

    let mut state = reloaded;
    state.set_updated_at(t1.clone())?;
    state.lifecycles_mut().mark_intention_dispatched(
        &id,
        intention.fencing_token(),
        Some(IntentionTarget {
            terminal_id: Some(HerdrId::parse("term-304")?),
            pane_id: Some("pane-304".to_owned()),
            ..IntentionTarget::default()
        }),
        t1,
    )?;
    state.set_updated_at(t2.clone())?;
    state
        .lifecycles_mut()
        .confirm_intention(&id, intention.fencing_token(), t2.clone())?;
    state
        .lifecycles_mut()
        .clear_confirmed_intention(&id, intention.fencing_token(), t2)?;
    lock.save_state(&state)?;
    lock.release()?;

    let final_state = store.load_state()?.ok_or("final state")?;
    let saved_entry = final_state.lifecycles().get(&id).ok_or("saved entry")?;
    assert!(saved_entry.lifecycle.active_intention().is_none());
    assert_eq!(
        saved_entry.lifecycle.last_fencing_token(),
        Some(FencingToken::INITIAL)
    );
    let outbox = final_state
        .lifecycles()
        .outbox_entry(intention.idempotency_key())
        .ok_or("settled outbox")?;
    assert!(matches!(outbox.state, IntentionState::Confirmed { .. }));
    assert!(outbox.cleared);
    assert!(!outbox.is_in_flight());
    Ok(())
}

fn seed_settled_terminal_item(
    state: &mut MachineState,
    id: &WorkItemId,
    owner: CoordinatorId,
    at: &Timestamp,
) -> Result<(), Box<dyn Error>> {
    let entry = state
        .lifecycles_mut()
        .entry_or_create(id.clone(), at.clone());
    entry
        .lifecycle
        .set_pull_request(PullRequestLifecycle::MergedInEpoch {
            pr: PublishedPullRequest::for_work_item(
                id,
                PullRequestNumber::new(10)?,
                CommitSha::parse("a".repeat(40))?,
                None,
            ),
            merged_at: at.clone(),
        })?;
    let settled = state.lifecycles_mut().register_pending_intention(
        id,
        IntentionKind::CleanupWorkspace,
        owner,
        IntentionTarget::default(),
        at.clone(),
        300,
    )?;
    state.lifecycles_mut().mark_intention_dispatched(
        id,
        settled.fencing_token(),
        None,
        at.clone(),
    )?;
    state
        .lifecycles_mut()
        .confirm_intention(id, settled.fencing_token(), at.clone())?;
    state
        .lifecycles_mut()
        .clear_confirmed_intention(id, settled.fencing_token(), at.clone())?;
    Ok(())
}

#[test]
fn bounded_compaction_evicts_old_terminal_entries_while_protecting_active_and_fencing()
-> Result<(), Box<dyn Error>> {
    let t0 = ts("2026-12-20T00:00:00Z")?;
    let t1 = ts("2026-12-21T00:00:00Z")?;
    let now = ts("2026-12-28T12:00:00Z")?;
    let owner = CoordinatorId::parse("sup-a")?;

    let mut state = MachineState::empty(RunMode::Live, now.clone());

    let old_terminal_id = github_item("acme/service", "1", 1)?;
    seed_settled_terminal_item(&mut state, &old_terminal_id, owner.clone(), &t0)?;

    let uncertain_id = github_item("acme/service", "2", 1)?;
    state
        .lifecycles_mut()
        .entry_or_create(uncertain_id.clone(), t0.clone());
    let uncertain = state.lifecycles_mut().register_pending_intention(
        &uncertain_id,
        IntentionKind::StartSession,
        owner.clone(),
        IntentionTarget::default(),
        t0.clone(),
        300,
    )?;
    state.lifecycles_mut().mark_intention_uncertain(
        &uncertain_id,
        uncertain.fencing_token(),
        NonEmptyText::parse("process crashed")?,
        t0.clone(),
    )?;

    let escalated_id = github_item("acme/service", "3", 1)?;
    let escalated = state
        .lifecycles_mut()
        .entry_or_create(escalated_id.clone(), t0.clone());
    escalated.lifecycle.escalate_to_human(
        EscalationReason::PolicyRequired {
            detail: NonEmptyText::parse("manual check")?,
        },
        EscalationQuestion::Custom(NonEmptyText::parse("Proceed?")?),
        t0,
    );

    let active_id = github_item("acme/service", "4", 1)?;
    let active = state
        .lifecycles_mut()
        .entry_or_create(active_id.clone(), t1.clone());
    active
        .lifecycle
        .set_session(SessionLifecycle::CompletionPendingConfirmation {
            terminal_id: HerdrId::parse("term-4")?,
            completion_seq: 2,
            observed_at: t1,
        });

    let recent_idle_id = github_item("acme/service", "5", 1)?;
    state
        .lifecycles_mut()
        .entry_or_create(recent_idle_id.clone(), now.clone());

    let policy = LifecycleRetentionPolicy {
        max_items: 3,
        max_outbox_entries: 1,
        terminal_retention_secs: 3 * 86_400,
        observation_stale_budget_secs: 3_600,
    };
    let summary = state.lifecycles_mut().compact(&now, &policy);
    assert_eq!(summary.items_evicted, 2);
    assert_eq!(summary.outbox_entries_evicted, 1);

    assert!(state.lifecycles().get(&old_terminal_id).is_none());
    assert!(state.lifecycles().get(&recent_idle_id).is_none());
    assert!(state.lifecycles().get(&uncertain_id).is_some());
    assert!(state.lifecycles().get(&escalated_id).is_some());
    assert!(state.lifecycles().get(&active_id).is_some());
    assert_eq!(state.lifecycles().outbox().len(), 1);
    assert_eq!(
        state.lifecycles().last_fencing_token(),
        Some(uncertain.fencing_token())
    );

    let resolution = state.lifecycles_mut().resolve_uncertain_intention(
        &uncertain_id,
        uncertain.fencing_token(),
        &ProbeOutcome::EffectConfirmedAbsent,
        now.clone(),
    )?;
    assert_eq!(resolution, ProbeResolution::ClearedForReemission);
    let next = state.lifecycles_mut().register_pending_intention(
        &uncertain_id,
        IntentionKind::StartSession,
        owner,
        IntentionTarget::default(),
        now,
        300,
    )?;
    assert!(next.fencing_token() > uncertain.fencing_token());
    Ok(())
}

#[test]
fn store_validation_rejects_mismatched_key_or_stale_high_water_mark() -> Result<(), Box<dyn Error>>
{
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let id = github_item("acme/service", "9", 1)?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    state
        .lifecycles_mut()
        .entry_or_create(id.clone(), t0.clone());
    let _ = state.lifecycles_mut().register_pending_intention(
        &id,
        IntentionKind::StartSession,
        CoordinatorId::parse("sup-a")?,
        IntentionTarget::default(),
        t0,
        300,
    )?;

    let mut raw: serde_json::Value = serde_json::to_value(&state)?;
    raw.pointer_mut("/lifecycles")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("lifecycles object")?
        .remove("last_fencing_token");
    let err = serde_json::from_value::<MachineState>(raw)
        .err()
        .ok_or("expected missing high-water mark rejection")?;
    assert!(err.to_string().contains("fencing token"));

    let mut duplicate = MachineState::empty(RunMode::Live, ts("2026-12-28T10:00:00Z")?);
    duplicate
        .lifecycles_mut()
        .entry_or_create(id.clone(), ts("2026-12-28T10:00:00Z")?);
    let first = duplicate.lifecycles_mut().register_pending_intention(
        &id,
        IntentionKind::StartSession,
        CoordinatorId::parse("sup-a")?,
        IntentionTarget::default(),
        ts("2026-12-28T10:00:00Z")?,
        300,
    )?;
    let second = duplicate.lifecycles_mut().register_pending_intention(
        &id,
        IntentionKind::StartSession,
        CoordinatorId::parse("sup-a")?,
        IntentionTarget::default(),
        ts("2026-12-28T10:00:01Z")?,
        300,
    );
    assert!(matches!(
        second,
        Err(LifecycleStoreError::Lifecycle(
            agent_supervisor_domain::lifecycle::LifecycleError::IntentionAlreadyInFlight { key }
        )) if key == *first.idempotency_key()
    ));

    let future_json = serde_json::to_string(&state)?;
    let mut future_val: serde_json::Value = serde_json::from_str(&future_json)?;
    *future_val.pointer_mut("/updated_at").ok_or("updated_at")? =
        serde_json::json!("2026-12-28T09:59:59Z");
    let res: Result<MachineState, _> = serde_json::from_value(future_val);
    assert!(res.is_err());

    let legacy_v050: MachineState =
        serde_json::from_str(include_str!("../fixtures/state_v0_5_0_webhook_route.json"))?;
    assert!(legacy_v050.lifecycles().is_empty());
    let validated = legacy_v050.lifecycles().validate(legacy_v050.updated_at());
    assert!(matches!(
        validated,
        Ok(()) | Err(StoreError::InvalidCombination { .. })
    ));
    assert!(validated.is_ok());
    Ok(())
}
