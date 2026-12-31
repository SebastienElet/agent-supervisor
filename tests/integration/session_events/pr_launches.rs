use std::error::Error;

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_store::{
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, MachineState,
        RunLockAcquisition, RunMode, StateStore, StoreError,
    },
};

use crate::temp::TempDir;

use super::run_events_cli;

#[test]
fn agent_question_accepts_submitted_review_launch() -> Result<(), Box<dyn Error>> {
    assert_agent_question_for_pr_launch(
        "review_requested",
        "github:acme/service#41:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "review",
    )
}

#[test]
fn agent_question_accepts_submitted_ci_launch() -> Result<(), Box<dyn Error>> {
    assert_agent_question_for_pr_launch(
        "ci_intervention",
        "github:acme/service#41:ci=check-1:attempt=1:failure",
        "fix",
    )
}

fn assert_agent_question_for_pr_launch(
    kind: &str,
    event: &str,
    step: &str,
) -> Result<(), Box<dyn Error>> {
    let root = TempDir::new(&format!("events-{kind}"))?;
    let store = StateStore::new(root.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("fixture lock busy".into());
    };
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, at.clone());
    let launch = DecisionId::parse("pr-launch")?;
    let foreign = DecisionId::parse("other-decision")?;
    let work_id = "github:acme/service#41";
    let question = NonEmptyText::parse("Which scenario should be accepted?")?;
    for id in [&launch, &foreign] {
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse(kind)?,
            vec![event.parse()?],
            NonEmptyText::parse("PR workflow")?,
            at.clone(),
        )?)?;
    }
    state.planning_mut().executions.insert(
        work_id.to_owned(),
        Execution {
            decision_id: launch.to_string(),
            terminal_id: "terminal-1".to_owned(),
            workflow: "pull_request".to_owned(),
            step: step.to_owned(),
            submitted: false,
            verified: false,
            expects_pr: false,
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            completion: None,
            profile: None,
        },
    );
    assert!(matches!(
        state.record_agent_question(&launch, question.clone()),
        Err(StoreError::InvalidCombination {
            reason: "question requires a submitted execution",
        })
    ));
    state
        .planning_mut()
        .executions
        .get_mut(work_id)
        .ok_or("execution missing")?
        .submitted = true;
    state.mark_decision_sent_via(&launch, at, DeliveryChannel::Direct)?;
    assert!(matches!(
        state.record_agent_question(&foreign, question.clone()),
        Err(StoreError::InvalidCombination {
            reason: "question requires a submitted execution",
        })
    ));
    lock.save_state(&state)?;
    lock.release()?;

    let output = run_events_cli(
        &[
            "events",
            "question",
            "--decision",
            launch.as_str(),
            "--state-dir",
            root.path().to_str().ok_or("state dir")?,
        ],
        question.as_str().as_bytes(),
    )?;
    let persisted = store.load_state()?.ok_or("state missing")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let context = persisted
        .find_decision(&launch)
        .and_then(DecisionRecord::human_context)
        .ok_or("launch question missing")?;
    assert_eq!(context.work_id.as_str(), work_id);
    assert_eq!(context.question.as_ref(), Some(&question));
    Ok(())
}
