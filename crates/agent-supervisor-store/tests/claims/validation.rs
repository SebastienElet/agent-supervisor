use super::*;

#[test]
fn inconclusive_or_mismatched_trace_probe_fails_closed_without_requeue_or_lease_loss()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("probe-fail-closed")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-probe-error",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire_for_decision(
        decision,
        &ExecutionId::parse("exec-probe-test")?,
        &clock,
    )?
    else {
        return Err("expected lease".into());
    };

    clock.advance(DEFAULT_LEASE_DURATION)?;

    let failing_probe = StubProbe::failing("github API timeout");
    let err = reconcile_decision(&lock, &mut state, &id, &clock, &failing_probe);
    assert!(matches!(err, Err(ClaimError::TraceProbeFailed { .. })));
    assert_eq!(
        state.active_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));
    assert!(store.read_handled_record(&id)?.is_none());

    let wrong_trace = ActionTrace::MarkedWorkspace {
        workspace_id: text("ws-other")?,
        marker: ActionMarker::new(DecisionId::parse("dec-other")?, ClaimNumber::first()),
    };
    let bad_probe = StubProbe::with_traces(vec![wrong_trace]);
    let err_bad = reconcile_decision(&lock, &mut state, &id, &clock, &bad_probe);
    assert!(matches!(err_bad, Err(ClaimError::InvalidTrace { .. })));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));
    assert!(store.read_handled_record(&id)?.is_none());
    Ok(())
}

#[test]
fn authorized_actions_embed_decision_and_claim_markers_and_match_head_commit()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("action-markers")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let id = DecisionId::parse("dec-merge-42")?;
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire(
        &id,
        ClaimNumber::new(3)?,
        &ExecutionId::parse("exec-merge")?,
        &clock,
    )?
    else {
        return Err("expected lease".into());
    };
    let token = lease.token();

    let sha = CommitSha::parse("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")?;
    let repo = RepositoryId::parse("SebastienElet/agent-supervisor")?;
    let pr = PullRequestNumber::new(42)?;

    let (ws_tag, comment_body, gh_args) = claims
        .execute_guarded(&token, &clock, |auth| -> Result<_, Box<dyn Error>> {
            let ws_tag = auth.workspace_marker();
            let comment_body = auth.mark_comment("Approved and queued for merge.");
            let merge = auth.pr_merge_command(
                repo.clone(),
                pr,
                sha.clone(),
                Some(MergeMethod::Squash),
                Some("Merging verified PR"),
            );
            Ok((ws_tag, comment_body, merge.gh_args()))
        })
        .map_err(|e| e.to_string())?;

    assert_eq!(ws_tag, "agent-supervisor:decision=dec-merge-42;claim=3");
    assert_eq!(
        ActionMarker::parse_token(&ws_tag)?,
        ActionMarker::new(id.clone(), ClaimNumber::new(3)?)
    );
    assert_eq!(
        comment_body,
        "Approved and queued for merge.\n\n<!-- agent-supervisor:decision=dec-merge-42;claim=3 -->"
    );
    assert_eq!(
        lease.marker().append_to_comment(&comment_body),
        comment_body
    );

    let noisy = "prefixagent-supervisor:decision=dec-1;claim=1 \
                 agent-supervisor:decision=dec-1;claim=0 \
                 agent-supervisor:decision=dec-1;claim=2abc \
                 <!-- agent-supervisor:decision=dec-merge-42;claim=3 -->";
    assert_eq!(
        ActionMarker::find_in_text(noisy),
        vec![ActionMarker::new(id, ClaimNumber::new(3)?)]
    );

    assert_eq!(
        gh_args,
        vec![
            "pr",
            "merge",
            "42",
            "--repo",
            "SebastienElet/agent-supervisor",
            "--match-head-commit",
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            "--squash",
            "--body",
            "Merging verified PR\n\n<!-- agent-supervisor:decision=dec-merge-42;claim=3 -->",
        ]
    );
    Ok(())
}

#[test]
fn validation_and_corrupt_lease_files_are_rejected_strictly() -> Result<(), Box<dyn Error>> {
    assert!(ClaimNumber::new(0).is_err());
    assert!(matches!(
        ClaimNumber::new(u64::MAX)?.next(),
        Err(ClaimError::ClaimNumberOverflow { .. })
    ));

    for valid in ["exec-1", "RUN_2026.01", "a", "01JABC-xyz_9"] {
        assert_eq!(ExecutionId::parse(valid)?.as_str(), valid);
    }
    for invalid in [
        "",
        ".hidden",
        "..",
        "a..b",
        "dir/file",
        "-dash",
        "with space",
        "line\nbreak",
    ] {
        assert!(
            ExecutionId::parse(invalid).is_err(),
            "expected ExecutionId `{invalid}` to be rejected"
        );
    }

    let dir = TempTestDir::new("corrupt-leases")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let id = DecisionId::parse("dec-corrupt")?;
    assert!(matches!(
        claims.try_acquire_with_ttl(
            &id,
            ClaimNumber::first(),
            &ExecutionId::parse("exec-1")?,
            Duration::ZERO,
            &clock,
        ),
        Err(ClaimError::InvalidField { field: "ttl", .. })
    ));

    store.ensure_layout()?;
    let claim_path = store.paths().claim_path(&id);

    for bad_json in [
        r#"{"decision_id":"dec-corrupt","claim_number":0,"execution_id":"exec-1","claimed_at":"2026-12-15T10:00:00Z","expires_at":"2026-12-15T10:20:00Z"}"#,
        r#"{"decision_id":"dec-corrupt","claim_number":1,"execution_id":"exec-1","claimed_at":"2026-12-15T10:20:00Z","expires_at":"2026-12-15T10:20:00Z"}"#,
        r#"{"decision_id":"dec-corrupt","claim_number":1,"execution_id":"exec-1","claimed_at":"2026-12-15T10:00:00Z","expires_at":"2026-12-15T10:20:00Z","extra":true}"#,
        "{not valid json",
    ] {
        fs::write(&claim_path, bad_json)?;
        assert!(
            matches!(claims.read_lease(&id), Err(ClaimError::InvalidJson { .. })),
            "expected invalid JSON rejection for: {bad_json}"
        );
    }

    fs::write(
        &claim_path,
        r#"{"decision_id":"dec-other","claim_number":1,"execution_id":"exec-1","claimed_at":"2026-12-15T10:00:00Z","expires_at":"2026-12-15T10:20:00Z"}"#,
    )?;
    assert!(matches!(
        claims.read_lease(&id),
        Err(ClaimError::LeaseIntegrityMismatch { .. })
    ));

    let sha = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    let other_sha = CommitSha::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")?;
    let open_pr = sample_pr(PullRequestState::Open, sha)?;
    assert!(ActionTrace::detect_merged_pr(&open_pr, None, None).is_none());
    let merged_pr = sample_pr(PullRequestState::Merged, sha)?;
    assert!(ActionTrace::detect_merged_pr(&merged_pr, Some(&other_sha), None).is_none());
    assert!(ActionTrace::detect_merged_pr(&merged_pr, None, None).is_some());

    let _now = agent_supervisor_store::claims::SystemClock.now()?;
    Ok(())
}

#[test]
fn completion_archives_decision_without_calling_trace_probe() -> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("complete-archive")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-complete-crash",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-worker")?, &clock)?
    else {
        return Err("expected lease".into());
    };
    let token = lease.token();

    clock.advance(Duration::from_mins(1))?;
    let handled_record =
        claims.complete_lease(&token, Some(text("Comment posted and verified")?), &clock)?;
    assert!(claims.read_lease(&id)?.is_none());

    let probe = StubProbe::failing("probe must not be called when handled record exists");
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(probe.call_count(), 0);
    assert!(!outcome.allows_dispatch());
    assert_eq!(
        outcome,
        ReconcileOutcome::CompletedFromHandledRecord {
            record: handled_record,
            released_lease: false,
        }
    );
    assert_eq!(
        state.historical_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );

    let terminal_again = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(
        terminal_again,
        ReconcileOutcome::AlreadyTerminal {
            status: DecisionStatus::Handled,
        }
    );
    Ok(())
}

#[test]
fn expired_holder_clock_regression_and_mode_mismatch_are_refused() -> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("expired-boundaries")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T11:02:00Z")?);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-expired-holder",
        "2026-12-15T11:00:00Z",
        "2026-12-15T11:01:00Z",
    )?;
    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-worker-2")?, &clock)?
    else {
        return Err("expected lease".into());
    };
    let token = lease.token();

    clock.advance(DEFAULT_LEASE_DURATION)?;
    assert!(matches!(
        claims.renew_lease(&token, &clock),
        Err(ClaimError::LeaseExpired { .. })
    ));
    assert!(matches!(
        claims.complete_lease(&token, Some(text("too late")?), &clock),
        Err(ClaimError::LeaseExpired { .. })
    ));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));
    assert!(store.read_handled_record(&id)?.is_none());

    let future_trace = ActionTrace::MarkedWorkspace {
        workspace_id: text("ws-future")?,
        marker: ActionMarker::new(id.clone(), ClaimNumber::new(9)?),
    };
    let future_probe = StubProbe::with_traces(vec![future_trace]);
    assert!(matches!(
        reconcile_decision(&lock, &mut state, &id, &clock, &future_probe),
        Err(ClaimError::InvalidTrace { .. })
    ));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));

    let earlier_clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);
    assert!(matches!(
        reconcile_decision(&lock, &mut state, &id, &earlier_clock, &StubProbe::empty()),
        Err(ClaimError::ClockRegression { .. })
    ));

    let mut dry_state = MachineState::empty(RunMode::DryRun, ts("2026-12-15T11:00:00Z")?);
    assert!(matches!(
        reconcile_decision(&lock, &mut dry_state, &id, &clock, &StubProbe::empty()),
        Err(ClaimError::Store(
            agent_supervisor_store::store::StoreError::ModeMismatch { .. }
        ))
    ));
    Ok(())
}
