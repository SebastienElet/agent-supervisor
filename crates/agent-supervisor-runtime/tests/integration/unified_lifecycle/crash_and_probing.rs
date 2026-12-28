use agent_supervisor_domain::{
    AgentStatus, CoordinatorId, HerdrId, NonEmptyText,
    lifecycle::{
        FencingToken, IntentionKind, IntentionState, ObservedSession, ProbeOutcome,
        SessionLifecycle, UnknownReason, WorkItemCommand,
    },
};
use agent_supervisor_runtime::lifecycle::{
    BatchItemInput, ExecutedItemOutcome, ExternalProbeResult, LaunchEffectOutcome,
    execute_github_lifecycle_batch,
};
use agent_supervisor_store::{
    lifecycle::IntentionTarget,
    store::{MachineState, RunMode},
};

use super::*;

#[test]
fn crash_between_pending_persistence_and_external_effect_never_duplicates() -> TestResult {
    let dir = TempDir::new("crash-after-pending")?;
    let store = dir.store();
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:00:30Z")?;
    let id = work_item(REPO, "30", 1)?;
    let config = pass_config(1, 1)?;

    let lock = acquire_lock(&store)?;
    let mut crashed_state = MachineState::empty(RunMode::Live, t0.clone());
    crashed_state
        .lifecycles_mut()
        .entry_or_create(id.clone(), t0.clone());
    let pending = crashed_state.lifecycles_mut().register_pending_intention(
        &id,
        IntentionKind::StartSession,
        CoordinatorId::parse("supervisor-live")?,
        IntentionTarget {
            branch: Some("issue-30-workflow".to_owned()),
            ..IntentionTarget::default()
        },
        t0,
        300,
    )?;
    lock.save_state(&crashed_state)?;
    lock.release()?;

    let lock = acquire_lock(&store)?;
    let mut recovered = lock.load_state()?.ok_or("reloaded state")?;
    let port = RecordingPort::default();
    let obs = ready_observations(&t1)?;
    let report = execute_github_lifecycle_batch(
        &lock,
        &mut recovered,
        &[BatchItemInput::new(id.clone(), Ok(obs))],
        &port,
        &config,
        &t1,
    )?;
    lock.release()?;

    assert_eq!(port.probe_calls.borrow().len(), 1);
    assert_eq!(port.launch_calls.borrow().len(), 1);
    let call = port
        .launch_calls
        .borrow()
        .first()
        .cloned()
        .ok_or("launch")?;
    assert_eq!(call.idempotency_key, *pending.idempotency_key());
    assert_eq!(call.fencing_token, pending.fencing_token());
    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::DispatchPendingIntention {
                idempotency_key,
                fencing_token,
                ..
            },
            external_effect_attempted: true,
            ..
        }) if idempotency_key == pending.idempotency_key() && *fencing_token == pending.fencing_token()
    ));

    let persisted = store.load_state()?.ok_or("persisted state")?;
    let entry = persisted.lifecycles().get(&id).ok_or("entry")?;
    assert!(entry.lifecycle.active_intention().is_none());
    assert!(matches!(
        entry.lifecycle.session(),
        SessionLifecycle::Active { .. }
    ));
    let outbox = persisted
        .lifecycles()
        .outbox_entry(pending.idempotency_key())
        .ok_or("outbox")?;
    assert!(matches!(outbox.state, IntentionState::Confirmed { .. }));
    assert!(outbox.cleared);
    Ok(())
}

#[test]
fn crash_after_external_effect_probes_and_confirms_without_duplicate_launch() -> TestResult {
    let dir = TempDir::new("crash-after-dispatched")?;
    let store = dir.store();
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:00:30Z")?;
    let id = work_item(REPO, "31", 1)?;
    let config = pass_config(1, 1)?;

    let lock = acquire_lock(&store)?;
    let mut crashed_state = MachineState::empty(RunMode::Live, t0.clone());
    crashed_state
        .lifecycles_mut()
        .entry_or_create(id.clone(), t0.clone());
    let intention = crashed_state.lifecycles_mut().register_pending_intention(
        &id,
        IntentionKind::StartSession,
        CoordinatorId::parse("supervisor-live")?,
        IntentionTarget {
            branch: Some("issue-31-workflow".to_owned()),
            ..IntentionTarget::default()
        },
        t0.clone(),
        300,
    )?;
    crashed_state.lifecycles_mut().mark_intention_dispatched(
        &id,
        intention.fencing_token(),
        None,
        t0,
    )?;
    lock.save_state(&crashed_state)?;
    lock.release()?;

    let lock = acquire_lock(&store)?;
    let mut state = lock.load_state()?.ok_or("reloaded")?;
    let port = RecordingPort::default();
    port.probe_results
        .borrow_mut()
        .push_back(ExternalProbeResult {
            outcome: ProbeOutcome::EffectObserved,
            observed_session: Some(ObservedSession::Live {
                terminal_id: HerdrId::parse("term-31")?,
                session_id: None,
                status: AgentStatus::Working,
                completion_seq: Some(0),
            }),
            observed_pr: None,
        });
    let obs = ready_observations(&t1)?;
    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(id.clone(), Ok(obs))],
        &port,
        &config,
        &t1,
    )?;
    lock.release()?;

    assert_eq!(port.probe_calls.borrow().len(), 1);
    assert_eq!(port.launch_calls.borrow().len(), 0);
    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::ProbeUncertainIntention {
                idempotency_key,
                fencing_token,
                ..
            },
            external_effect_attempted: false,
            ..
        }) if idempotency_key == intention.idempotency_key() && *fencing_token == intention.fencing_token()
    ));

    let persisted = store.load_state()?.ok_or("persisted")?;
    let entry = persisted.lifecycles().get(&id).ok_or("entry")?;
    assert!(entry.lifecycle.active_intention().is_none());
    assert_eq!(
        entry.lifecycle.session().terminal_id().map(HerdrId::as_str),
        Some("term-31")
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end 4-pass uncertain probe and fencing advancement scenario"
)]
fn uncertain_probe_still_unknown_blocks_reemission_and_absent_advances_fencing_token() -> TestResult
{
    let dir = TempDir::new("uncertain-probe-lifecycle")?;
    let store = dir.store();
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let t2 = ts("2026-12-28T10:02:00Z")?;
    let t3 = ts("2026-12-28T10:03:00Z")?;
    let id = work_item(REPO, "32", 1)?;
    let config = pass_config(1, 1)?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let port = RecordingPort::default();
    port.launch_results
        .borrow_mut()
        .push_back(LaunchEffectOutcome::Uncertain {
            reason: NonEmptyText::parse("herdr rpc timeout")?,
            terminal_id: None,
            pane_id: Some("pane-32".to_owned()),
        });

    let _ = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(
            id.clone(),
            Ok(ready_observations(&t0)?),
        )],
        &port,
        &config,
        &t0,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    let first_token = state
        .lifecycles()
        .get(&id)
        .and_then(|e| e.lifecycle.active_intention())
        .map(agent_supervisor_domain::lifecycle::ActiveIntention::fencing_token)
        .ok_or("expected uncertain intention")?;
    assert_eq!(first_token, FencingToken::INITIAL);

    port.probe_results
        .borrow_mut()
        .push_back(ExternalProbeResult {
            outcome: ProbeOutcome::StillUnknown {
                reason: UnknownReason::SourceUnavailable {
                    detail: NonEmptyText::parse("herdr unreachable")?,
                },
            },
            observed_session: None,
            observed_pr: None,
        });
    let still_uncertain = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(
            id.clone(),
            Ok(ready_observations(&t1)?),
        )],
        &port,
        &config,
        &t1,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(matches!(
        still_uncertain.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::ProbeUncertainIntention { .. },
            external_effect_attempted: false,
            ..
        })
    ));
    assert!(
        state
            .lifecycles()
            .get(&id)
            .ok_or("entry")?
            .lifecycle
            .requires_intention_probe()
    );

    port.probe_results
        .borrow_mut()
        .push_back(ExternalProbeResult {
            outcome: ProbeOutcome::EffectConfirmedAbsent,
            observed_session: Some(ObservedSession::Absent),
            observed_pr: None,
        });
    let _ = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(
            id.clone(),
            Ok(ready_observations(&t2)?),
        )],
        &port,
        &config,
        &t2,
    )?;
    assert!(
        state
            .lifecycles()
            .get(&id)
            .ok_or("entry")?
            .lifecycle
            .active_intention()
            .is_none()
    );
    assert_eq!(port.launch_calls.borrow().len(), 1);

    let reemitted = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(id, Ok(ready_observations(&t3)?))],
        &port,
        &config,
        &t3,
    )?;
    lock.release()?;
    assert_eq!(port.launch_calls.borrow().len(), 2);
    let second_call = port.launch_calls.borrow().get(1).cloned().ok_or("second")?;
    assert!(second_call.fencing_token > first_token);
    assert!(matches!(
        reemitted.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::StartSession,
            fencing_token: Some(tok),
            external_effect_attempted: true,
            ..
        }) if *tok > first_token
    ));
    let journal = store.load_pass_journal(None)?;
    assert_eq!(journal.len(), 4);
    assert!(
        journal
            .iter()
            .all(|entry| entry.status == "lifecycle_batch")
    );
    assert_eq!(
        journal.first().map(|entry| entry.intentions_in_flight),
        Some(1)
    );
    assert_eq!(
        journal.last().map(|entry| entry.intentions_in_flight),
        Some(0)
    );
    Ok(())
}
