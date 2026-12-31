use std::{
    error::Error,
    io::Write as _,
    process::{Output, Stdio},
};

use agent_supervisor_domain::{EventId, ExternalId, NonEmptyText, TicketState, Timestamp, Tracker};
use agent_supervisor_store::{
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, MachineState, RunLockAcquisition, RunMode,
        StateStore,
    },
};

use crate::{cli_support::bin_command, temp::TempDir};

mod linear_update_context;
mod pr_launches;
mod review_entry_skill_context;

pub(crate) fn run_events_cli(args: &[&str], stdin_bytes: &[u8]) -> Result<Output, Box<dyn Error>> {
    let mut child = bin_command()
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
    let output = bin_command()
        .env_clear()
        .args(["events", "ingest"])
        .output()?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
    Ok(())
}

#[test]
fn agent_question_and_linear_reservations_use_local_state() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new("events-operator-question")?;
    let store = StateStore::new(root.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("fixture lock busy".into());
    };
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, at.clone());
    let id = DecisionId::parse("example-launch")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![EventId::Ticket {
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
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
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
            root.path().to_str().ok_or("state dir")?,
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
            root.path().to_str().ok_or("state dir")?,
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
    Ok(())
}

fn seed_direct_review_for_stop_cli(
    store: &StateStore,
    id: &DecisionId,
) -> Result<EventId, Box<dyn Error>> {
    use agent_supervisor_domain::{
        CommitSha, Forge, PullRequestKey, PullRequestNumber, RepositoryId,
    };
    use agent_supervisor_store::{planning::DirectReview, store::DeliveryChannel};

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("fixture lock busy".into());
    };
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, at.clone());
    let event = EventId::PullRequestHead {
        pr: PullRequestKey::new(
            Forge::Bitbucket,
            RepositoryId::parse("example/service")?,
            PullRequestNumber::new(2)?,
        ),
        head_sha: CommitSha::parse("a".repeat(40))?,
    };
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        NonEmptyText::parse("Review requested")?,
        at.clone(),
    )?)?;
    state.mark_decision_sent_via(id, at, DeliveryChannel::Direct)?;
    state.planning_mut().direct_reviews.insert(
        event.clone(),
        DirectReview {
            reviewer: "forge-bot".to_owned(),
            attempts: 1,
            step_result: "steps.review.review.result".to_owned(),
            verdict_observed: false,
            recovery_attempts: 0,
            continuation: None,
            stopped: None,
            disposition: None,
        },
    );
    state.planning_mut().executions.insert(
        "pr:bitbucket:example/service#2".to_owned(),
        Execution {
            decision_id: id.to_string(),
            terminal_id: "terminal-1".to_owned(),
            workflow: "review".to_owned(),
            step: "review".to_owned(),
            submitted: true,
            verified: true,
            expects_pr: false,
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            completion: None,
            profile: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    Ok(event)
}

#[test]
fn events_stop_review_cli_records_idempotent_stop_and_rejects_mismatches()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::HerdrId;

    let root = TempDir::new("events-stop-review")?;
    let store = StateStore::new(root.path(), RunMode::Live);
    let id = DecisionId::parse("review-stop-cli-1")?;
    let event = seed_direct_review_for_stop_cli(&store, &id)?;

    let dir_arg = root.path().to_str().ok_or("state dir")?;
    let wrong_terminal = run_events_cli(
        &[
            "events",
            "stop-review",
            "--decision",
            id.as_str(),
            "--terminal",
            "terminal-other",
            "--state-dir",
            dir_arg,
        ],
        b"",
    )?;
    assert!(!wrong_terminal.status.success());

    let ok = run_events_cli(
        &[
            "events",
            "stop-review",
            "--decision",
            id.as_str(),
            "--terminal",
            "terminal-1",
            "--state-dir",
            dir_arg,
        ],
        b"",
    )?;
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8(ok.stdout)?.contains("Direct review stop recorded"));

    let repeat = run_events_cli(
        &[
            "events",
            "stop-review",
            "--decision",
            id.as_str(),
            "--state-dir",
            dir_arg,
        ],
        b"",
    )?;
    assert!(
        repeat.status.success(),
        "{}",
        String::from_utf8_lossy(&repeat.stderr)
    );

    let persisted = store.load_state()?.ok_or("state")?;
    let stopped = persisted
        .planning()
        .direct_reviews
        .get(&event)
        .and_then(|review| review.stopped.as_ref())
        .ok_or("recorded stop")?;
    assert_eq!(stopped.decision_id, id);
    assert_eq!(stopped.terminal_id, HerdrId::parse("terminal-1")?);
    Ok(())
}

fn seed_obsoleted_review_for_dispose_cli(
    store: &StateStore,
    id: &DecisionId,
) -> Result<EventId, Box<dyn Error>> {
    use agent_supervisor_store::cleanup::{RetainedExecution, SessionCleanup};

    let event = seed_direct_review_for_stop_cli(store, id)?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.mark_decision_obsolete(
        id,
        Timestamp::parse("2026-12-15T14:05:00Z")?,
        NonEmptyText::parse("pull request merged")?,
    )?;
    state.planning_mut().executions.clear();
    let mut cleanup = SessionCleanup::new("pr:bitbucket:example/service#2".to_owned(), None);
    cleanup.retained = Some(RetainedExecution {
        decision_id: id.to_string(),
        before_completion: None,
        completion: None,
    });
    state
        .planning_mut()
        .session_cleanups
        .insert("terminal-1".to_owned(), cleanup);
    lock.save_state(&state)?;
    lock.release()?;
    Ok(event)
}

#[test]
fn events_dispose_review_followup_cli_records_disposition_and_rejects_mismatches()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{
        CommitSha, Forge, HerdrId, PullRequestKey, PullRequestNumber, RepositoryId,
    };

    let root = TempDir::new("events-dispose-review-followup")?;
    let store = StateStore::new(root.path(), RunMode::Live);
    let id = DecisionId::parse("review-dispose-cli-1")?;
    let event = seed_obsoleted_review_for_dispose_cli(&store, &id)?;

    let dir_arg = root.path().to_str().ok_or("state dir")?;
    let head = "b".repeat(40);
    let run_dispose = |extra: &[&str]| {
        let mut args = vec![
            "events",
            "dispose-review-followup",
            "--decision",
            id.as_str(),
            "--head",
            &head,
            "--state-dir",
            dir_arg,
        ];
        args.extend_from_slice(extra);
        run_events_cli(&args, b"")
    };
    assert!(
        !run_dispose(&[
            "--terminal",
            "terminal-1",
            "--delivered-pr",
            "bitbucket:example/service#2",
        ])?
        .status
        .success()
    );
    assert!(
        !run_dispose(&["--terminal", "terminal-other"])?
            .status
            .success()
    );

    let ok = run_dispose(&[
        "--terminal",
        "terminal-1",
        "--delivered-pr",
        "bitbucket:example/service#3",
        "--reason",
        "Delivered with review amendments in PR #3",
    ])?;
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8(ok.stdout)?.contains("Direct review follow-up disposition recorded"));

    let repeat = run_dispose(&[
        "--delivered-pr",
        "bitbucket:example/service#3",
        "--reason",
        "Delivered with review amendments in PR #3",
    ])?;
    assert!(
        repeat.status.success(),
        "{}",
        String::from_utf8_lossy(&repeat.stderr)
    );

    let persisted = store.load_state()?.ok_or("state")?;
    let disposition = persisted
        .planning()
        .direct_reviews
        .get(&event)
        .and_then(|review| review.disposition.as_ref())
        .ok_or("recorded disposition")?;
    assert_eq!(disposition.decision_id, id);
    assert_eq!(disposition.terminal_id, HerdrId::parse("terminal-1")?);
    assert_eq!(disposition.checkout_head, CommitSha::parse(head)?);
    assert_eq!(
        disposition.delivered_pr,
        Some(PullRequestKey::new(
            Forge::Bitbucket,
            RepositoryId::parse("example/service")?,
            PullRequestNumber::new(3)?,
        ))
    );
    Ok(())
}
