use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::{
    CoordinatorId, EventId, PullRequestNumber, RepositoryId,
    lifecycle::{IntentionKind, PublishedPullRequest, PullRequestLifecycle},
};
use agent_supervisor_store::{
    cleanup::{CleanupEvent, CleanupRecord, RetainedExecution, SessionCleanup},
    lifecycle::{IntentionTarget, LifecycleRetentionPolicy},
    planning::{DirectReview, Execution, Progress},
    retention::StoreRetentionPolicy,
    store::{MachineState, PassCommit, RunLockAcquisition, RunMode, StateStore},
};

use super::{TempDir, github_item, handled_decision, pending_decision, sample_journal_entry, ts};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises deterministic bounded retention across history, plan maps, lifecycles, and pass journal together"
)]
fn deterministic_retention_compacts_history_plan_maps_lifecycles_and_pass_journal()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("retention")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let now = ts("2026-12-28T12:00:00Z")?;
    let old = ts("2026-12-01T12:00:00Z")?;
    let recent_a = ts("2026-12-28T10:00:00Z")?;
    let recent_b = ts("2026-12-28T11:00:00Z")?;
    let future = ts("2026-12-28T13:00:00Z")?;

    let mut state = MachineState::empty(RunMode::Live, now.clone());
    state.insert_pending_decision(pending_decision("active-dec", "2026-12-28T11:30:00Z")?)?;

    let protected_exec_dec = handled_decision("hist-protected-exec", "2026-12-01T12:00:00Z")?;
    let protected_cleanup_dec = handled_decision("hist-protected-cleanup", "2026-12-01T12:00:00Z")?;
    let expired_dec = handled_decision("hist-expired", "2026-12-01T12:00:00Z")?;
    let recent_old_dec = handled_decision("hist-recent-1", "2026-12-28T10:00:00Z")?;
    let recent_new_dec = handled_decision("hist-recent-2", "2026-12-28T11:00:00Z")?;

    let mut raw = serde_json::to_value(&state)?;
    *raw.get_mut("history").ok_or("history")? = serde_json::to_value(vec![
        protected_exec_dec,
        protected_cleanup_dec,
        expired_dec,
        recent_old_dec,
        recent_new_dec,
    ])?;
    let mut state: MachineState = serde_json::from_value(raw)?;

    state.planning_mut().executions.insert(
        "acme-corp/service#active".to_owned(),
        Execution {
            profile: None,
            decision_id: "hist-protected-exec".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term-active".to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    state
        .planning_mut()
        .profiled_work
        .insert("acme-corp/service#active".to_owned());
    for idx in 0..4_u8 {
        let key = format!("acme-corp/service#old-{idx}");
        state
            .planning_mut()
            .reviews
            .insert(key.clone(), Progress::default());
        state.planning_mut().ci_attempts.insert(key.clone(), 1);
        state.planning_mut().ci_failures.insert(key.clone());
        state
            .planning_mut()
            .ci_log_diagnostics
            .insert(key.clone(), "diag".to_owned());
        state.planning_mut().step_visits.insert(key.clone(), 1);
        state
            .planning_mut()
            .step_results
            .insert(key.clone(), BTreeMap::default());
        state.planning_mut().profiled_work.insert(key.clone());
        state
            .planning_mut()
            .handled_events
            .insert(format!("evt-{idx}"));
    }
    state
        .planning_mut()
        .reviews
        .insert("acme-corp/service#active".to_owned(), Progress::default());
    state
        .planning_mut()
        .cooldowns
        .insert("expired-cd".to_owned(), recent_a.clone());
    state
        .planning_mut()
        .cooldowns
        .insert("active-cd".to_owned(), future.clone());
    state
        .planning_mut()
        .retry_after
        .insert("expired-retry".to_owned(), recent_a.clone());
    state
        .planning_mut()
        .retry_after
        .insert("active-retry".to_owned(), future);
    state.planning_mut().wakeups =
        vec![old.clone(), recent_a.clone(), recent_b.clone(), now.clone()];
    state.planning_mut().linear_status_reservations = vec![recent_a, now.clone()];

    for idx in 0..3_u8 {
        let event: EventId = format!("github:acme-corp/service#42:comment=dr-{idx}").parse()?;
        state.planning_mut().direct_reviews.insert(
            event,
            DirectReview {
                reviewer: "bot".to_owned(),
                attempts: 1,
                step_result: "ok".to_owned(),
                verdict_observed: idx != 2,
                recovery_attempts: 0,
                continuation: None,
                stopped: None,
                disposition: None,
            },
        );
    }

    let mut retained_cleanup = SessionCleanup::new("work-retained".to_owned(), None);
    retained_cleanup.closed = true;
    retained_cleanup.retained = Some(RetainedExecution {
        decision_id: "hist-protected-cleanup".to_owned(),
        before_completion: None,
        completion: None,
    });
    retained_cleanup.events.push(CleanupEvent {
        at: old.clone(),
        outcome: "closed".to_owned(),
    });
    let mut old_closed_cleanup = SessionCleanup::new("work-old".to_owned(), None);
    old_closed_cleanup.closed = true;
    old_closed_cleanup.events.push(CleanupEvent {
        at: old.clone(),
        outcome: "closed".to_owned(),
    });
    let open_cleanup = SessionCleanup::new("work-open".to_owned(), None);
    state
        .planning_mut()
        .session_cleanups
        .insert("term-retained".to_owned(), retained_cleanup);
    state
        .planning_mut()
        .session_cleanups
        .insert("term-old".to_owned(), old_closed_cleanup);
    state
        .planning_mut()
        .session_cleanups
        .insert("term-open".to_owned(), open_cleanup);

    let repo = RepositoryId::parse("acme-corp/service")?;
    state.cleanups_mut().push(CleanupRecord {
        repository: repo.clone(),
        number: PullRequestNumber::new(1)?,
        target: None,
        complete: true,
        events: vec![CleanupEvent {
            at: old.clone(),
            outcome: "done".to_owned(),
        }],
    });
    state.cleanups_mut().push(CleanupRecord {
        repository: repo,
        number: PullRequestNumber::new(2)?,
        target: None,
        complete: false,
        events: vec![CleanupEvent {
            at: old.clone(),
            outcome: "pending".to_owned(),
        }],
    });

    let old_terminal_item = github_item("acme-corp/service", "100", 1)?;
    let entry = state
        .lifecycles_mut()
        .entry_or_create(old_terminal_item.clone(), old.clone());
    entry
        .lifecycle
        .set_pull_request(PullRequestLifecycle::MergedInEpoch {
            pr: PublishedPullRequest::for_work_item(
                &old_terminal_item,
                PullRequestNumber::new(100)?,
                agent_supervisor_domain::CommitSha::parse("a".repeat(40))?,
                None,
            ),
            merged_at: old,
        })?;
    let active_item = github_item("acme-corp/service", "101", 1)?;
    state
        .lifecycles_mut()
        .entry_or_create(active_item.clone(), now.clone());
    let active_intention = state.lifecycles_mut().register_pending_intention(
        &active_item,
        IntentionKind::StartSession,
        CoordinatorId::parse("supervisor-live")?,
        IntentionTarget::default(),
        now.clone(),
        300,
    )?;

    let policy = StoreRetentionPolicy {
        lifecycle: LifecycleRetentionPolicy {
            max_items: 2,
            max_outbox_entries: 2,
            terminal_retention_secs: 7 * 86_400,
            observation_stale_budget_secs: 3_600,
        },
        max_decision_history: 3,
        decision_history_retention_secs: 7 * 86_400,
        max_plan_entries: 2,
        max_handled_events: 2,
        max_wakeups: 2,
        wakeup_retention_secs: 7 * 86_400,
        max_cleanups: 2,
        max_pass_journal_entries: 2,
        pass_journal_retention_secs: 7 * 86_400,
    };

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock".into());
    };
    for (id, at) in [
        ("journal-expired", "2026-12-01T12:00:00Z"),
        ("journal-keep-1", "2026-12-28T10:00:00Z"),
        ("journal-keep-2", "2026-12-28T11:00:00Z"),
    ] {
        let entry = sample_journal_entry(id, RunMode::Live, at, "evaluated", &state)?;
        let _ = lock.commit_pass(PassCommit::new().with_journal(entry))?;
    }

    let final_journal = sample_journal_entry(
        "journal-keep-3",
        RunMode::Live,
        "2026-12-28T12:00:00Z",
        "evaluated",
        &state,
    )?;
    let summary = lock.commit_pass(
        PassCommit::new()
            .with_state(&state)
            .with_journal(final_journal)
            .with_retention(policy)
            .with_now(now.clone()),
    )?;
    assert_eq!(summary.decision_history_evicted, 2);
    assert_eq!(summary.lifecycle_items_evicted, 1);
    assert_eq!(summary.cleanups_evicted, 1);
    assert_eq!(summary.handled_events_evicted, 2);
    assert_eq!(summary.wakeups_evicted, 2);
    assert_eq!(summary.pass_journal_entries_evicted, 2);
    assert!(summary.plan_entries_evicted > 0);

    let reloaded = store.load_state()?.ok_or("reloaded state")?;
    assert_eq!(reloaded.history().len(), 3);
    assert!(
        reloaded
            .historical_decision(&agent_supervisor_store::store::DecisionId::parse(
                "hist-protected-exec"
            )?)
            .is_some()
    );
    assert!(
        reloaded
            .historical_decision(&agent_supervisor_store::store::DecisionId::parse(
                "hist-protected-cleanup"
            )?)
            .is_some()
    );
    assert!(
        reloaded
            .historical_decision(&agent_supervisor_store::store::DecisionId::parse(
                "hist-recent-2"
            )?)
            .is_some()
    );
    assert_eq!(reloaded.planning().reviews.len(), 2);
    assert!(
        reloaded
            .planning()
            .reviews
            .contains_key("acme-corp/service#active")
    );
    assert!(
        reloaded
            .planning()
            .profiled_work
            .contains("acme-corp/service#active")
    );
    assert_eq!(reloaded.planning().cooldowns.len(), 1);
    assert!(reloaded.planning().cooldowns.contains_key("active-cd"));
    assert_eq!(reloaded.planning().retry_after.len(), 1);
    assert!(reloaded.planning().retry_after.contains_key("active-retry"));
    assert_eq!(reloaded.planning().wakeups, vec![recent_b, now.clone()]);
    assert_eq!(
        reloaded.planning().linear_status_reservations,
        vec![now.clone()]
    );
    assert_eq!(reloaded.planning().handled_events.len(), 2);
    assert!(
        reloaded
            .planning()
            .session_cleanups
            .contains_key("term-retained")
    );
    assert!(
        reloaded
            .planning()
            .session_cleanups
            .contains_key("term-open")
    );
    assert!(
        !reloaded
            .planning()
            .session_cleanups
            .contains_key("term-old")
    );
    assert_eq!(reloaded.cleanups().len(), 1);
    assert!(!reloaded.cleanups().first().ok_or("cleanup")?.complete);
    assert!(reloaded.lifecycles().get(&old_terminal_item).is_none());
    assert!(reloaded.lifecycles().get(&active_item).is_some());
    assert_eq!(
        reloaded.lifecycles().last_fencing_token(),
        Some(active_intention.fencing_token())
    );

    let journal = store.load_pass_journal(None)?;
    assert_eq!(journal.len(), 2);
    assert_eq!(
        journal.first().map(|e| e.pass_id.as_str()),
        Some("journal-keep-2")
    );
    assert_eq!(
        journal.get(1).map(|e| e.pass_id.as_str()),
        Some("journal-keep-3")
    );

    let repeat_stats = lock.compact_store(&now, &policy)?;
    assert_eq!(repeat_stats.total_evicted(), 0);
    lock.release()?;
    Ok(())
}

#[test]
fn direct_review_continuation_survives_sqlite_wal_and_compaction() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::NonEmptyText;
    use agent_supervisor_store::{
        control,
        store::{DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext},
    };

    let temp = TempDir::new("sqlite-wal-review-continuation")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let old = ts("2026-11-01T10:00:00Z")?;
    let now = ts("2026-12-15T14:00:00Z")?;
    let event: EventId =
        "github:acme-corp/service#7:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?;
    let source_id = DecisionId::parse("review-wal-source")?;

    let mut state = MachineState::empty(RunMode::Live, old.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        source_id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        NonEmptyText::parse("Review requested")?,
        old.clone(),
    )?)?;
    state.mark_decision_sent_via(&source_id, old.clone(), DeliveryChannel::Direct)?;
    state.await_decision_human(
        &source_id,
        old.clone(),
        NonEmptyText::parse(control::REVIEWER_QUESTION_WAIT_REASON)?,
    )?;
    state.set_decision_human_context(
        &source_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("github:acme-corp/service#7")?,
            question: Some(NonEmptyText::parse("Label A or B?")?),
            explicit: false,
        },
    )?;
    state.planning_mut().direct_reviews.insert(
        event.clone(),
        DirectReview {
            reviewer: "work-bot".to_owned(),
            attempts: 2,
            step_result: "steps.ticket.review.result".to_owned(),
            verdict_observed: false,
            recovery_attempts: 0,
            continuation: None,
            stopped: None,
            disposition: None,
        },
    );

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };
    lock.save_state(&state)?;

    let answer = NonEmptyText::parse("Use label A (comment #42)")?;
    control::continue_direct_review(&store, &source_id, &answer, &old)?;
    let applied = control::apply(&mut state, store.paths(), &old)?;
    state.set_updated_at(now.clone())?;
    lock.save_state(&state)?;
    control::acknowledge(store.paths(), &applied)?;

    let policy = StoreRetentionPolicy {
        max_decision_history: 0,
        decision_history_retention_secs: 60,
        max_plan_entries: 0,
        ..StoreRetentionPolicy::default()
    };
    lock.compact_store(&now, &policy)?;
    lock.release()?;

    let reloaded = store.load_state()?.ok_or("reloaded sqlite state")?;
    let review = reloaded
        .planning()
        .direct_reviews
        .get(&event)
        .ok_or("persisted direct_review")?;
    let continuation = review
        .continuation
        .as_ref()
        .ok_or("persisted continuation")?;
    assert_eq!(continuation.source_decision_id, source_id);
    assert_eq!(continuation.answer, answer);
    assert!(!continuation.consumed);
    assert!(reloaded.historical_decision(&source_id).is_some());
    assert!(
        reloaded
            .active_decision(&continuation.decision_id)
            .is_some()
    );

    control::continue_direct_review(&store, &source_id, &answer, &now)?;
    assert!(!store.paths().review_continuation_path(&source_id).exists());
    Ok(())
}

#[test]
fn direct_review_stop_is_protected_until_cleanup_closes_and_does_not_block_ticket_starts()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{HerdrId, NonEmptyText, Timestamp};
    use agent_supervisor_store::{
        cleanup::CloseRequest,
        store::{DecisionId, DecisionKind, DecisionRecord, DeliveryChannel},
    };

    let temp = TempDir::new("sqlite-wal-review-stop-retention")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let old = Timestamp::parse("2026-12-01T00:00:00Z")?;
    let now = Timestamp::parse("2026-12-15T00:00:00Z")?;
    let event: EventId =
        "bitbucket:example/service#2:head=0123456789abcdef0123456789abcdef01234567".parse()?;
    let stop_id = DecisionId::parse("review-stop-retain-1")?;

    let mut state = MachineState::empty(RunMode::Live, old.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        stop_id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        NonEmptyText::parse("Review requested")?,
        old.clone(),
    )?)?;
    state.mark_decision_sent_via(&stop_id, old.clone(), DeliveryChannel::Direct)?;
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
            profile: None,
            decision_id: stop_id.to_string(),
            workflow: "review".to_owned(),
            step: "review".to_owned(),
            terminal_id: "term-stop".to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: false,
            completion: None,
        },
    );
    state.record_direct_review_stop(&stop_id, Some(&HerdrId::parse("term-stop")?), old.clone())?;
    state.mark_decision_obsolete(
        &stop_id,
        old,
        NonEmptyText::parse("Direct review explicitly stopped and reviewer assignment withdrawn")?,
    )?;
    state.planning_mut().executions.clear();
    let mut open_cleanup = SessionCleanup::new("pr:bitbucket:example/service#2".to_owned(), None);
    open_cleanup.retained = Some(RetainedExecution {
        decision_id: stop_id.to_string(),
        before_completion: None,
        completion: None,
    });
    state
        .planning_mut()
        .session_cleanups
        .insert("term-stop".to_owned(), open_cleanup);
    state.set_updated_at(now.clone())?;

    let policy = StoreRetentionPolicy {
        max_decision_history: 0,
        decision_history_retention_secs: 60,
        max_plan_entries: 0,
        ..StoreRetentionPolicy::default()
    };
    let _ = state.compact(&now, &policy);
    assert!(state.historical_decision(&stop_id).is_some());
    assert!(state.planning().direct_reviews.contains_key(&event));

    let cleanup = state
        .planning_mut()
        .session_cleanups
        .get_mut("term-stop")
        .ok_or("cleanup")?;
    cleanup.closed = true;
    cleanup.retained = None;
    cleanup.request = Some(CloseRequest {
        reason: "review_stopped".to_owned(),
        merged_pull_request: None,
        repo_root: None,
        branch: None,
    });

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };
    let _ = state.compact(&now, &policy);
    lock.save_state(&state)?;
    lock.release()?;

    let reloaded = store.load_state()?.ok_or("reloaded")?;
    assert!(!reloaded.planning().direct_reviews.contains_key(&event));
    Ok(())
}

#[test]
fn post_merge_validation_is_protected_while_active_and_evicted_when_inactive()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{NonEmptyText, Timestamp};
    use agent_supervisor_store::{
        planning::PostMergeValidation,
        store::{DecisionId, DecisionKind, DecisionRecord, DeliveryChannel},
    };

    let temp = TempDir::new("sqlite-wal-post-merge-validation-retention")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let old = Timestamp::parse("2026-12-01T00:00:00Z")?;
    let now = Timestamp::parse("2026-12-15T00:00:00Z")?;
    let event: EventId = "linear:lin-42:state=in_progress:updated=2026-12-01T00:00:00Z".parse()?;
    let decision_id = DecisionId::parse("post-merge-validation-retain-1")?;

    let mut state = MachineState::empty(RunMode::Live, old.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse("post_merge_validation")?,
        vec![event],
        NonEmptyText::parse("Validate merged Linear ticket")?,
        old.clone(),
    )?)?;
    state.mark_decision_sent_via(&decision_id, old.clone(), DeliveryChannel::Direct)?;
    state.mark_direct_decision_completed(
        &decision_id,
        old,
        NonEmptyText::parse("Workflow step completed")?,
    )?;
    state.planning_mut().post_merge_validations.insert(
        "ACME-42".to_owned(),
        PostMergeValidation {
            episode: 1,
            active: true,
            decision_id: Some(decision_id.clone()),
        },
    );
    state.set_updated_at(now.clone())?;

    let policy = StoreRetentionPolicy {
        max_decision_history: 0,
        decision_history_retention_secs: 60,
        max_plan_entries: 0,
        ..StoreRetentionPolicy::default()
    };
    let _ = state.compact(&now, &policy);
    assert!(state.historical_decision(&decision_id).is_some());
    assert!(
        state
            .planning()
            .post_merge_validations
            .contains_key("ACME-42")
    );

    let entry = state
        .planning_mut()
        .post_merge_validations
        .get_mut("ACME-42")
        .ok_or("validation entry")?;
    entry.active = false;
    entry.decision_id = None;

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };
    let _ = state.compact(&now, &policy);
    lock.save_state(&state)?;
    lock.release()?;

    let reloaded = store.load_state()?.ok_or("reloaded")?;
    assert!(
        !reloaded
            .planning()
            .post_merge_validations
            .contains_key("ACME-42")
    );
    assert!(reloaded.historical_decision(&decision_id).is_none());
    Ok(())
}

#[test]
fn direct_review_disposition_is_protected_until_cleanup_closes() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{CommitSha, HerdrId, NonEmptyText, Timestamp};
    use agent_supervisor_store::{
        cleanup::CloseRequest,
        store::{
            DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, DirectReviewDispositionInput,
        },
    };

    let temp = TempDir::new("sqlite-wal-review-disposition-retention")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let old = Timestamp::parse("2026-12-01T00:00:00Z")?;
    let now = Timestamp::parse("2026-12-15T00:00:00Z")?;
    let event: EventId =
        "bitbucket:example/service#2:head=0123456789abcdef0123456789abcdef01234567".parse()?;
    let review_id = DecisionId::parse("review-dispose-retain-1")?;

    let mut state = MachineState::empty(RunMode::Live, old.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        review_id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        NonEmptyText::parse("Review requested")?,
        old.clone(),
    )?)?;
    state.mark_decision_sent_via(&review_id, old.clone(), DeliveryChannel::Direct)?;
    state.mark_decision_obsolete(
        &review_id,
        old.clone(),
        NonEmptyText::parse("pull request merged")?,
    )?;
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
    let mut cleanup = SessionCleanup::new("pr:bitbucket:example/service#2".to_owned(), None);
    cleanup.retained = Some(RetainedExecution {
        decision_id: review_id.to_string(),
        before_completion: None,
        completion: None,
    });
    state
        .planning_mut()
        .session_cleanups
        .insert("term-dispose".to_owned(), cleanup);
    state.record_direct_review_disposition(DirectReviewDispositionInput {
        decision_id: review_id.clone(),
        terminal_id: Some(HerdrId::parse("term-dispose")?),
        checkout_head: CommitSha::parse("b".repeat(40))?,
        delivered_pr: None,
        reason: Some(NonEmptyText::parse("Superseded")?),
        disposed_at: old.clone(),
    })?;
    state.set_updated_at(now.clone())?;

    let policy = StoreRetentionPolicy {
        max_decision_history: 0,
        decision_history_retention_secs: 60,
        max_plan_entries: 0,
        ..StoreRetentionPolicy::default()
    };
    let _ = state.compact(&now, &policy);
    assert!(state.historical_decision(&review_id).is_some());
    assert!(state.planning().direct_reviews.contains_key(&event));

    let cleanup = state
        .planning_mut()
        .session_cleanups
        .get_mut("term-dispose")
        .ok_or("cleanup")?;
    cleanup.closed = true;
    cleanup.retained = None;
    cleanup.request = Some(CloseRequest {
        reason: "review_followup_disposed".to_owned(),
        merged_pull_request: None,
        repo_root: None,
        branch: None,
    });
    cleanup.event(&old, "closed:review_followup_disposed".to_owned());

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };
    let _ = state.compact(&now, &policy);
    lock.save_state(&state)?;
    lock.release()?;

    let reloaded = store.load_state()?.ok_or("reloaded")?;
    assert!(!reloaded.planning().direct_reviews.contains_key(&event));
    assert!(reloaded.historical_decision(&review_id).is_none());
    Ok(())
}
