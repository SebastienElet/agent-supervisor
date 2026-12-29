use agent_supervisor_domain::{
    NonEmptyText,
    lifecycle::{
        ActiveIntention, FencingToken, ObservedSession, ProbeOutcome, UnknownReason,
        WorkItemCommand,
    },
};
use agent_supervisor_runtime::lifecycle::{
    BatchItemInput, ExecutedItemOutcome, ExternalProbeResult, LaunchEffectOutcome,
    execute_github_lifecycle_batch,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::{
    REPO, RecordingPort, TestResult, acquire_lock, live_store, pass_config, ready_observations,
    temp_root, ts, work_item,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end 4-pass uncertain probe and fencing advancement scenario"
)]
fn uncertain_probe_still_unknown_blocks_reemission_and_absent_advances_fencing_token() -> TestResult
{
    let dir = temp_root("uncertain-probe-lifecycle")?;
    let store = live_store(&dir);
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
        .map(ActiveIntention::fencing_token)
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
