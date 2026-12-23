use super::*;

#[test]
fn valid_lease_is_never_resent_and_renewal_extends_protection_past_30_minutes()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("valid-and-renew")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-valid-lease",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-long")?, &clock)?
    else {
        return Err("expected lease acquisition".into());
    };
    let token = lease.token();

    clock.advance(Duration::from_secs(1_199))?;
    let probe = StubProbe::empty();
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert!(!outcome.allows_dispatch());
    assert_eq!(probe.call_count(), 0);
    assert_eq!(
        outcome,
        ReconcileOutcome::ActiveLease {
            lease: lease.clone(),
            synced_to_claimed: true,
        }
    );
    let synced = state
        .active_decision(&id)
        .ok_or("missing active decision")?;
    assert_eq!(synced.status(), DecisionStatus::Claimed);
    assert_eq!(
        synced.last_claim_number().map(std::num::NonZeroU64::get),
        Some(1)
    );

    let renewed = claims.renew_lease(&token, &clock)?;
    assert_eq!(renewed.claim_number(), lease.claim_number());
    assert_eq!(renewed.claimed_at(), lease.claimed_at());
    assert_eq!(renewed.expires_at().as_str(), "2026-12-15T10:39:59Z");

    clock.set(ts("2026-12-15T10:35:00Z")?)?;
    let outcome_after_35m = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert!(!outcome_after_35m.allows_dispatch());
    assert_eq!(probe.call_count(), 0);
    assert_eq!(
        outcome_after_35m,
        ReconcileOutcome::ActiveLease {
            lease: renewed,
            synced_to_claimed: false,
        }
    );
    Ok(())
}

type TraceBuilder = fn(&DecisionId, ClaimNumber) -> Result<ActionTrace, Box<dyn Error>>;

fn assert_expired_lease_with_trace_marks_handled(
    raw_id: &str,
    make_trace: TraceBuilder,
) -> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new(raw_id)?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        raw_id,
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
        &ExecutionId::parse("exec-crashed-after-action")?,
        &clock,
    )?
    else {
        return Err("expected lease".into());
    };

    clock.advance(DEFAULT_LEASE_DURATION)?;
    let trace = make_trace(&id, lease.claim_number())?;
    let probe = StubProbe::with_traces(vec![trace.clone()]);
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(probe.call_count(), 1);
    assert!(!outcome.allows_dispatch());
    let ReconcileOutcome::RecoveredHandledFromTraces {
        expired_lease,
        traces,
        record,
    } = outcome
    else {
        return Err(format!("expected RecoveredHandledFromTraces, got {outcome:?}").into());
    };
    assert_eq!(expired_lease, lease);
    assert_eq!(traces, vec![trace]);
    assert_eq!(record.decision_id(), &id);
    assert_eq!(
        record.claim_number().map(std::num::NonZeroU64::get),
        Some(1)
    );

    assert!(state.active_decision(&id).is_none());
    let archived = state
        .historical_decision(&id)
        .ok_or("expected archived decision")?;
    assert_eq!(archived.status(), DecisionStatus::Handled);
    assert!(store.read_handled_record(&id)?.is_some());
    assert!(claims.read_lease(&id)?.is_none());

    let reloaded = store.load_state()?.ok_or("missing persisted state")?;
    assert_eq!(
        reloaded
            .historical_decision(&id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );

    let retry = claims.try_acquire(
        &id,
        ClaimNumber::new(2)?,
        &ExecutionId::parse("exec-late")?,
        &clock,
    )?;
    assert!(matches!(retry, ClaimAcquisition::AlreadyHandled(_)));
    Ok(())
}

#[test]
fn expired_lease_with_workspace_comment_or_merged_pr_trace_marks_handled_without_repeating()
-> Result<(), Box<dyn Error>> {
    fn workspace_trace(
        id: &DecisionId,
        claim_no: ClaimNumber,
    ) -> Result<ActionTrace, Box<dyn Error>> {
        let marker = ActionMarker::new(id.clone(), claim_no);
        let label = format!("herdr-ws [{}]", marker.render_token());
        ActionTrace::detect_workspace(text("ws-01")?, &label, id)
            .ok_or_else(|| "expected workspace trace".into())
    }

    fn comment_trace(
        id: &DecisionId,
        claim_no: ClaimNumber,
    ) -> Result<ActionTrace, Box<dyn Error>> {
        let marker = ActionMarker::new(id.clone(), claim_no);
        let body = marker.append_to_comment("Relaunched agent on branch.");
        ActionTrace::detect_comment(
            text("SebastienElet/agent-supervisor#42")?,
            text("IC_kwDO123")?,
            &body,
            id,
        )
        .ok_or_else(|| "expected comment trace".into())
    }

    fn merged_pr_trace(
        id: &DecisionId,
        claim_no: ClaimNumber,
    ) -> Result<ActionTrace, Box<dyn Error>> {
        let sha = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        let pr = sample_pr(PullRequestState::Merged, sha)?;
        let expected = CommitSha::parse(sha)?;
        let marker = ActionMarker::new(id.clone(), claim_no);
        ActionTrace::detect_merged_pr(&pr, Some(&expected), Some(marker))
            .ok_or_else(|| "expected merged PR trace".into())
    }

    assert_expired_lease_with_trace_marks_handled("dec-trace-workspace", workspace_trace)?;
    assert_expired_lease_with_trace_marks_handled("dec-trace-comment", comment_trace)?;
    assert_expired_lease_with_trace_marks_handled("dec-trace-merged-pr", merged_pr_trace)?;
    Ok(())
}

#[test]
fn expired_lease_without_traces_requeues_pending_and_next_claim_has_higher_number()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("expired-no-traces")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-requeue-1",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_1) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-1")?, &clock)?
    else {
        return Err("expected claim #1".into());
    };
    assert_eq!(lease_1.claim_number().get(), 1);

    clock.advance(DEFAULT_LEASE_DURATION)?;
    let probe = StubProbe::empty();
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(probe.call_count(), 1);
    assert!(outcome.allows_dispatch());
    assert_eq!(
        outcome,
        ReconcileOutcome::RequeuedPending {
            expired_lease: lease_1,
            next_claim_number: ClaimNumber::new(2)?,
        }
    );
    assert!(claims.read_lease(&id)?.is_none());
    let requeued = state
        .active_decision(&id)
        .ok_or("missing active decision")?;
    assert_eq!(requeued.status(), DecisionStatus::Pending);
    assert_eq!(
        requeued.last_claim_number().map(std::num::NonZeroU64::get),
        Some(1)
    );

    clock.advance(Duration::from_secs(60))?;
    state.mark_decision_sent(&id, clock.now()?)?;
    lock.save_state(&state)?;

    let decision_2 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_2) =
        claims.try_acquire_for_decision(decision_2, &ExecutionId::parse("exec-2")?, &clock)?
    else {
        return Err("expected claim #2".into());
    };
    assert_eq!(lease_2.claim_number().get(), 2);
    assert_eq!(lease_2.claimed_at().as_str(), "2026-12-15T10:21:00Z");
    assert_eq!(lease_2.expires_at().as_str(), "2026-12-15T10:41:00Z");

    clock.advance(DEFAULT_LEASE_DURATION)?;
    let outcome_2 = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(
        outcome_2,
        ReconcileOutcome::RequeuedPending {
            expired_lease: lease_2,
            next_claim_number: ClaimNumber::new(3)?,
        }
    );
    clock.advance(Duration::from_secs(60))?;
    state.mark_decision_sent(&id, clock.now()?)?;
    lock.save_state(&state)?;

    let decision_3 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_3) =
        claims.try_acquire_for_decision(decision_3, &ExecutionId::parse("exec-3")?, &clock)?
    else {
        return Err("expected claim #3".into());
    };
    assert_eq!(lease_3.claim_number().get(), 3);
    Ok(())
}

fn assert_guarded_refused(
    claims: &ClaimStore,
    token: &ClaimToken,
    clock: &ManualClock,
    side_effects: &AtomicUsize,
) -> Result<ClaimError, Box<dyn Error>> {
    let before = side_effects.load(Ordering::SeqCst);
    let result: Result<(), GuardedActionError<&str>> = claims.execute_guarded(token, clock, |_| {
        side_effects.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert_eq!(side_effects.load(Ordering::SeqCst), before);
    match result {
        Err(GuardedActionError::Claim(err)) => Ok(err),
        Ok(()) => Err("expected guarded action refusal, but action ran".into()),
        Err(GuardedActionError::Action(msg)) => {
            Err(format!("unexpected action error: {msg}").into())
        }
    }
}

#[test]
fn stale_claim_number_execution_is_refused_and_cannot_act_renew_complete_or_release()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("stale-refused")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-stale-guard",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision_1 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_1) =
        claims.try_acquire_for_decision(decision_1, &ExecutionId::parse("exec-slow-1")?, &clock)?
    else {
        return Err("expected claim #1".into());
    };
    let token_1 = lease_1.token();
    let side_effects = AtomicUsize::new(0);

    clock.advance(DEFAULT_LEASE_DURATION)?;
    assert!(matches!(
        assert_guarded_refused(&claims, &token_1, &clock, &side_effects)?,
        ClaimError::LeaseExpired { .. }
    ));

    let _ = reconcile_decision(&lock, &mut state, &id, &clock, &StubProbe::empty())?;
    assert!(matches!(
        assert_guarded_refused(&claims, &token_1, &clock, &side_effects)?,
        ClaimError::LeaseNotFound { .. }
    ));

    clock.advance(Duration::from_secs(30))?;
    state.mark_decision_sent(&id, clock.now()?)?;
    lock.save_state(&state)?;
    let decision_2 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_2) = claims.try_acquire_for_decision(
        decision_2,
        &ExecutionId::parse("exec-fresh-2")?,
        &clock,
    )?
    else {
        return Err("expected claim #2".into());
    };
    let token_2 = lease_2.token();

    let ClaimError::StaleClaimNumber {
        active, presented, ..
    } = assert_guarded_refused(&claims, &token_1, &clock, &side_effects)?
    else {
        return Err("expected StaleClaimNumber".into());
    };
    assert_eq!(active.get(), 2);
    assert_eq!(presented.get(), 1);

    assert!(matches!(
        claims.renew_lease(&token_1, &clock),
        Err(ClaimError::StaleClaimNumber { .. })
    ));
    assert!(matches!(
        claims.complete_lease(&token_1, Some(text("stale")?), &clock),
        Err(ClaimError::StaleClaimNumber { .. })
    ));
    assert!(matches!(
        claims.release_lease(&token_1),
        Err(ClaimError::StaleClaimNumber { .. })
    ));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease_2));
    assert!(store.read_handled_record(&id)?.is_none());

    let impostor = ClaimToken::new(
        id.clone(),
        ClaimNumber::new(2)?,
        ExecutionId::parse("exec-impostor")?,
    );
    assert!(matches!(
        assert_guarded_refused(&claims, &impostor, &clock, &side_effects)?,
        ClaimError::ExecutionMismatch { .. }
    ));

    let marker =
        claims.execute_guarded(&token_2, &clock, |authorized| -> Result<_, io::Error> {
            side_effects.fetch_add(1, Ordering::SeqCst);
            Ok(authorized.marker())
        })?;
    assert_eq!(side_effects.load(Ordering::SeqCst), 1);
    assert_eq!(marker.decision_id(), &id);
    assert_eq!(marker.claim_number().get(), 2);

    let handled = claims.complete_lease(&token_2, Some(text("PR merged cleanly")?), &clock)?;
    assert_eq!(
        handled.claim_number().map(std::num::NonZeroU64::get),
        Some(2)
    );
    assert!(claims.read_lease(&id)?.is_none());

    assert!(matches!(
        assert_guarded_refused(&claims, &token_2, &clock, &side_effects)?,
        ClaimError::AlreadyHandled { .. }
    ));
    Ok(())
}
