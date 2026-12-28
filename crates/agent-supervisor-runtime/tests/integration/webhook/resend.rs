use super::*;

#[test]
fn sent_without_claim_or_handled_after_30_min_is_reevaluated_and_resent_only_if_justified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sent-30m-recovery")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let secret_raw = ephemeral_test_key("recovery");

    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
    ])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pr_pass(
        &store,
        &t0,
        vec![ci_run("ci-1", 1, CiStatus::InProgress, None, &t0)?],
        Vec::new(),
        &dispatcher,
    )?;

    let t_sent = clock.advance(Duration::from_mins(2))?;
    let ci_fail = ci_run(
        "ci-1",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        &t_sent,
    )?;
    let sent_pass = run_pr_pass(
        &store,
        &t_sent,
        vec![ci_fail.clone()],
        Vec::new(),
        &dispatcher,
    )?;
    assert_eq!(sent_pass.counters.wakeups, 1);
    assert_eq!(server.requests().len(), 1);
    let decision_id = sent_pass
        .sent_decisions
        .first()
        .ok_or("expected sent decision id")?
        .clone();

    let t_before = clock.advance(Duration::from_secs(29 * 60 + 59))?;
    let before_pass = run_pr_pass(
        &store,
        &t_before,
        vec![ci_fail.clone()],
        Vec::new(),
        &dispatcher,
    )?;
    assert_eq!(before_pass.counters.wakeups, 0);
    assert!(before_pass.pending_decisions.is_empty());
    assert_eq!(server.requests().len(), 1);

    let t_30m = clock.advance(Duration::from_secs(1))?;
    let resend_pass = run_pr_pass(
        &store,
        &t_30m,
        vec![ci_fail.clone()],
        Vec::new(),
        &dispatcher,
    )?;
    assert_eq!(resend_pass.counters.wakeups, 1);
    assert_eq!(resend_pass.sent_decisions, vec![decision_id.clone()]);
    assert_eq!(server.requests().len(), 2);

    let second_req = server
        .requests()
        .get(1)
        .cloned()
        .ok_or("expected second request")?;
    let second_payload: WebhookPayload = serde_json::from_slice(&second_req.body)?;
    let second_meta = second_payload
        .decisions
        .first()
        .ok_or("expected decision meta")?;
    assert_eq!(second_meta.id, decision_id.as_str());
    assert_eq!(second_meta.kind.as_str(), KIND_CI_FAILURE);
    assert_eq!(second_meta.attempt, 2);

    let t_60m = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let ci_fixed = ci_run(
        "ci-1",
        2,
        CiStatus::Completed,
        Some(CiConclusion::Success),
        &t_60m,
    )?;
    let obsolete_pass = run_pr_pass(
        &store,
        &t_60m,
        vec![ci_fail, ci_fixed],
        Vec::new(),
        &dispatcher,
    )?;
    assert!(obsolete_pass.obsoleted_decisions.contains(&decision_id));
    assert!(!obsolete_pass.sent_decisions.contains(&decision_id));
    let final_state = store.load_state()?.ok_or("expected state")?;
    assert!(
        final_state
            .historical_decision(&decision_id)
            .is_some_and(|d| d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn sent_after_30_min_obsoletes_with_zero_resend_when_pr_event_resolved()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sent-30m-obsolete-zero-resend")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let secret_raw = ephemeral_test_key("obsolete");

    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(
        200,
        "OK",
        "{\"accepted\":true}",
    )])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pass(
        &store,
        t0.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t0, Vec::new(), Vec::new(), Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-temp", "alice", &t1)?;
    let sent = run_pass(
        &store,
        t1.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t1, Vec::new(), vec![c1], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(server.requests().len(), 1);
    let decision_id = sent
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?
        .clone();

    let t2 = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let after_30m = run_pass(
        &store,
        t2.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t2, Vec::new(), Vec::new(), Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(after_30m.counters.wakeups, 0);
    assert_eq!(after_30m.obsoleted_decisions, vec![decision_id.clone()]);
    assert!(after_30m.sent_decisions.is_empty());
    assert!(after_30m.pending_decisions.is_empty());
    assert_eq!(server.requests().len(), 1);

    let persisted = store.load_state()?.ok_or("expected state")?;
    assert!(persisted.active_decision(&decision_id).is_none());
    assert_eq!(
        persisted
            .historical_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn renewed_lease_expired_lease_and_handled_record_block_30_min_resend() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("lease-and-handled-protect")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let secret_raw = ephemeral_test_key("lease-protect");

    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(200, "OK", "{}"),
        PlannedHttpResponse::status(200, "OK", "{}"),
    ])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-long-run", "alice", &t1)?;
    let pass1 = run_pr_pass(&store, &t1, Vec::new(), vec![c1.clone()], &dispatcher)?;
    assert_eq!(pass1.counters.wakeups, 1);
    let decision_id = pass1
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?
        .clone();

    let _ = clock.advance(Duration::from_mins(1))?;
    let exec_id = ExecutionId::parse("routine-run-1")?;
    let acq = claims.try_acquire(&decision_id, ClaimNumber::first(), &exec_id, &clock)?;
    let lease = match acq {
        agent_supervisor_store::claims::ClaimAcquisition::Acquired(lease) => lease,
        agent_supervisor_store::claims::ClaimAcquisition::AlreadyClaimed { .. }
        | agent_supervisor_store::claims::ClaimAcquisition::AlreadyHandled(_) => {
            return Err(format!("expected Acquired, got {acq:?}").into());
        }
    };

    let _ = clock.advance(Duration::from_mins(17))?;
    let _renewed = claims.renew_lease(&lease.token(), &clock)?;

    let t_past_30m = clock.advance(Duration::from_mins(15))?;
    let during_renewed = run_pr_pass(
        &store,
        &t_past_30m,
        Vec::new(),
        vec![c1.clone()],
        &dispatcher,
    )?;
    assert_eq!(during_renewed.counters.wakeups, 0);
    assert_eq!(server.requests().len(), 1);

    let t_after_lease_expiry = clock.advance(Duration::from_mins(10))?;
    let with_expired_lease = run_pr_pass(
        &store,
        &t_after_lease_expiry,
        Vec::new(),
        vec![c1.clone()],
        &dispatcher,
    )?;
    assert_eq!(with_expired_lease.counters.wakeups, 0);
    assert_eq!(server.requests().len(), 1);

    let handled = HandledRecord::new(
        decision_id.clone(),
        t_after_lease_expiry,
        Some(ClaimNumber::first().as_non_zero()),
        Some(NonEmptyText::parse("Completed by routine")?),
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock".into());
    };
    lock.write_handled_record(&handled)?;
    lock.release()?;

    let t_handled = clock.advance(Duration::from_mins(2))?;
    let after_handled = run_pr_pass(&store, &t_handled, Vec::new(), vec![c1], &dispatcher)?;
    assert_eq!(after_handled.counters.wakeups, 0);
    assert_eq!(server.requests().len(), 1);

    let state = store.load_state()?.ok_or("expected state")?;
    assert!(state.active_decision(&decision_id).is_none());
    assert_eq!(
        state
            .historical_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    Ok(())
}

#[test]
fn sent_after_30_min_defers_without_obsoleting_or_resending_on_degraded_scope()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sent-30m-degraded")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let secret_raw = ephemeral_test_key("degraded");

    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pass(
        &store,
        t0.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t0, Vec::new(), Vec::new(), Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-deg", "alice", &t1)?;
    let _ = run_pass(
        &store,
        t1.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t1, Vec::new(), vec![c1], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(server.requests().len(), 1);

    let t2 = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let partial_err = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(42)?,
        },
        Some(ErrorCode::parse("graphql_partial")?),
        NonEmptyText::parse("Transient error")?,
    );
    let degraded_snapshot = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t2.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            25,
            Some(4800),
            Some(5000),
            Some(ts("2026-12-31T23:59:59Z")?),
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: vec![partial_err],
    })?;
    let degraded_pass = run_pass(
        &store,
        t2,
        &herdr,
        &StubAdapter::ok(degraded_snapshot),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(degraded_pass.counters.wakeups, 0);
    assert_eq!(degraded_pass.counters.decisions_obsoleted, 0);
    assert_eq!(degraded_pass.counters.decisions_deferred, 1);
    assert_eq!(degraded_pass.pending_decisions.len(), 1);
    assert_eq!(server.requests().len(), 1);
    Ok(())
}

#[test]
fn corrupt_claim_or_handled_record_fails_closed_during_sent_reconciliation()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("corrupt-records")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    store.ensure_layout()?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let t_later = ts("2026-12-15T14:40:00Z")?;
    let event = comment("c-1", "alice", &t0)?.id().as_str().to_owned();
    let event_id: agent_supervisor_domain::EventId =
        format!("github:acme/service#42:comment={event}").parse()?;
    let decision_id = DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?;
    let mut state = agent_supervisor_store::store::MachineState::empty(RunMode::Live, t0.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![event_id],
        NonEmptyText::parse("Comment on PR")?,
        t0.clone(),
    )?)?;
    state.mark_decision_sent(&decision_id, t0)?;

    fs::write(store.paths().claim_path(&decision_id), "{not valid json")?;
    let mut state_corrupt_claim = state.clone();
    assert!(matches!(
        reconcile_unacknowledged_sent(
            &mut state_corrupt_claim,
            store.paths(),
            &t_later,
            DEFAULT_SENT_ACK_TIMEOUT,
        ),
        Err(WebhookRecoveryError::Claim(_))
    ));
    assert_eq!(
        state_corrupt_claim
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    fs::remove_file(store.paths().claim_path(&decision_id))?;

    fs::write(store.paths().handled_path(&decision_id), "{not valid json")?;
    let mut state_corrupt_handled = state;
    assert!(matches!(
        reconcile_unacknowledged_sent(
            &mut state_corrupt_handled,
            store.paths(),
            &t_later,
            DEFAULT_SENT_ACK_TIMEOUT,
        ),
        Err(WebhookRecoveryError::Store(_))
    ));
    assert_eq!(
        state_corrupt_handled
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    Ok(())
}
