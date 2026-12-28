use std::{
    error::Error,
    fs,
    io::Write as _,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{ExternalId, NonEmptyText, TicketState, Timestamp, Tracker};
use agent_supervisor_store::{
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, MachineState,
        RunLockAcquisition, RunMode, StateStore, StoreError,
    },
};

fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agent-supervisor-events-{label}-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn run_events_cli(args: &[&str], stdin_bytes: &[u8]) -> Result<Output, Box<dyn Error>> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env_clear()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn removed_events_ingest_subcommand_is_rejected() -> Result<(), Box<dyn Error>> {
    let output = run_events_cli(&["events", "ingest"], b"{}")?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
    Ok(())
}

#[test]
fn agent_question_and_linear_reservations_use_local_state() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("operator-question")?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("fixture lock busy".into());
    };
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, at.clone());
    let id = DecisionId::parse("example-launch")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![agent_supervisor_domain::EventId::Ticket {
            tracker: Tracker::Linear,
            ticket_id: ExternalId::parse("example-issue")?,
            state: TicketState::parse("todo")?,
            updated_at: at.clone(),
        }],
        NonEmptyText::parse("Example launch")?,
        at.clone(),
    )?)?;
    state.planning_mut().executions.insert(
        "ENG-1".to_owned(),
        Execution {
            decision_id: id.to_string(),
            terminal_id: "terminal-1".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            submitted: true,
            verified: true,
            expects_pr: true,
            before_seq: 0,
            before_completion: None,
            completion: None,
            profile: None,
        },
    );
    let unknown = DecisionId::parse("unknown-launch")?;
    assert!(
        state
            .record_agent_question(&unknown, NonEmptyText::parse("Example?")?)
            .is_err()
    );
    for minute in 0..5 {
        let reservation = Timestamp::parse(format!("2026-12-15T14:0{minute}:00Z"))?;
        state.reserve_linear_status_update(&id, reservation)?;
    }
    assert!(
        state
            .reserve_linear_status_update(&id, Timestamp::parse("2026-12-15T14:04:59Z")?)
            .is_err()
    );
    assert!(state.reserve_linear_status_update(&id, at).is_err());
    state.reserve_linear_status_update(&id, Timestamp::parse("2026-12-15T14:05:00Z")?)?;
    lock.save_state(&state)?;
    lock.release()?;

    let reserve_out = run_events_cli(
        &[
            "events",
            "reserve-linear-update",
            "--decision",
            id.as_str(),
            "--state-dir",
            root.to_str().ok_or("state dir")?,
        ],
        b"",
    )?;
    assert!(
        reserve_out.status.success(),
        "{}",
        String::from_utf8_lossy(&reserve_out.stderr)
    );
    assert!(String::from_utf8(reserve_out.stdout)?.contains("Linear update slot reserved"));

    let result = run_events_cli(
        &[
            "events",
            "question",
            "--decision",
            id.as_str(),
            "--state-dir",
            root.to_str().ok_or("state dir")?,
        ],
        b"Which scenario should be accepted?\n",
    )?;
    assert!(result.status.success());
    let persisted = store.load_state()?.ok_or("state")?;
    assert!(!persisted.planning().linear_status_reservations.is_empty());
    let context = persisted
        .active_decision(&id)
        .and_then(DecisionRecord::human_context)
        .ok_or("context")?;
    assert_eq!(context.work_id.as_str(), "ENG-1");
    assert_eq!(
        context.question.as_ref().map(NonEmptyText::as_str),
        Some("Which scenario should be accepted?")
    );
    fs::remove_dir_all(&root)?;
    Ok(())
}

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
    let root = temp_dir(kind)?;
    let store = StateStore::new(&root, RunMode::Live);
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
            root.to_str().ok_or("state dir")?,
        ],
        question.as_str().as_bytes(),
    )?;
    let persisted = store.load_state()?.ok_or("state missing")?;
    fs::remove_dir_all(&root)?;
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
