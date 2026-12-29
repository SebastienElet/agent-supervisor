use std::error::Error;

use agent_supervisor_domain::{
    AgentStatus, HerdrId, NonEmptyText, PullRequestNumber, Timestamp,
    lifecycle::{
        EpochPullRequest, NoOpReason, Observation, ObservedCheckout, ObservedPullRequest,
        ObservedPullRequestState, ObservedSession, PublishedPullRequest, PullRequestLifecycle,
        SessionLifecycle, WorkItemCommand, WorkItemObservations,
    },
};
use agent_supervisor_runtime::lifecycle::{
    BatchItemInput, ExecutedItemOutcome, execute_github_lifecycle_batch,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::{
    REPO, RecordingPort, TestResult, acquire_lock, live_store, pass_config, ready_observations,
    sha, temp_root, ts, work_item,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises pre-confirm hold, confirm release, launch, and newer turn re-hold"
)]
fn issue_327_capacity_slot_is_held_until_completion_confirmed_and_reheld_on_newer_turn()
-> TestResult {
    let dir = temp_root("issue-327")?;
    let store = live_store(&dir);
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:02:00Z")?;
    let t2 = ts("2026-12-28T10:05:00Z")?;
    let t3 = ts("2026-12-28T10:06:00Z")?;
    let term1 = HerdrId::parse("term-51")?;

    let id1 = work_item(REPO, "51", 1)?;
    let id2 = work_item(REPO, "52", 1)?;
    let config = pass_config(1, 1)?;
    let port = RecordingPort::default();

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let entry1 = state
        .lifecycles_mut()
        .entry_or_create(id1.clone(), t0.clone());
    let pr1 = PublishedPullRequest::for_work_item(
        &id1,
        PullRequestNumber::new(51)?,
        sha('a')?,
        Some(NonEmptyText::parse("issue-51-workflow")?),
    );
    entry1
        .lifecycle
        .set_pull_request(PullRequestLifecycle::Open {
            pr: pr1.clone(),
            is_draft: false,
        })?;
    entry1
        .lifecycle
        .set_session(SessionLifecycle::CompletionPendingConfirmation {
            terminal_id: term1.clone(),
            completion_seq: 4,
            observed_at: t0,
        });

    let make_obs1 = |at: &Timestamp, seq: u64| -> Result<WorkItemObservations, Box<dyn Error>> {
        Ok(WorkItemObservations {
            ticket: ready_observations(at)?.ticket,
            pull_request: Observation::fresh(
                ObservedPullRequest::Present(EpochPullRequest::new(
                    pr1.key().clone(),
                    id1.epoch(),
                    ObservedPullRequestState::Open {
                        is_draft: false,
                        head_sha: sha('a')?,
                    },
                    Some(NonEmptyText::parse("issue-51-workflow")?),
                )),
                at.clone(),
            ),
            session: Observation::fresh(
                ObservedSession::Live {
                    terminal_id: term1.clone(),
                    session_id: None,
                    status: AgentStatus::Idle,
                    completion_seq: Some(seq),
                },
                at.clone(),
            ),
            checkout: Observation::fresh(
                ObservedCheckout::CleanOnExpectedBranch {
                    branch: NonEmptyText::parse("issue-51-workflow")?,
                    head_sha: sha('a')?,
                },
                at.clone(),
            ),
        })
    };

    let before_confirm = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id1.clone(), Ok(make_obs1(&t1, 4)?)),
            BatchItemInput::new(id2.clone(), Ok(ready_observations(&t1)?)),
        ],
        &port,
        &config,
        &t1,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 0);
    assert!(matches!(
        before_confirm.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::NoOp {
                reason: NoOpReason::CapacityExhausted
            },
            ..
        }) if work_item_id == &id2
    ));

    let confirm_pass = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id1.clone(), Ok(make_obs1(&t2, 4)?)),
            BatchItemInput::new(id2.clone(), Ok(ready_observations(&t2)?)),
        ],
        &port,
        &config,
        &t2,
    )?;
    assert!(matches!(
        confirm_pass.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::ConfirmSessionCompletion {
                completion_seq: 4,
                ..
            },
            ..
        }) if work_item_id == &id1
    ));
    assert!(
        !state
            .lifecycles()
            .get(&id1)
            .ok_or("entry1")?
            .lifecycle
            .consumes_capacity()
    );

    let after_confirm = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id1.clone(), Ok(make_obs1(&t3, 4)?)),
            BatchItemInput::new(id2.clone(), Ok(ready_observations(&t3)?)),
        ],
        &port,
        &config,
        &t3,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(matches!(
        after_confirm.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id2
    ));

    let newer_turn = state
        .lifecycles()
        .get(&id1)
        .ok_or("entry1")?
        .lifecycle
        .session()
        .observe_live_turn(term1, None, AgentStatus::Idle, Some(5), t3);
    assert!(newer_turn.consumes_capacity());
    lock.release()?;
    Ok(())
}
