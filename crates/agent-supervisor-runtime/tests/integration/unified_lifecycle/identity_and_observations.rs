use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, DegradedScopes,
    ErrorCode, Forge, HerdrId, NonEmptyText, POLL_INTERVAL_CODE, PartialError, PartialErrorScope,
    PullRequestKey, PullRequestNumber, RepositoryId, SCHEMA_VERSION,
    lifecycle::{
        EpochPullRequest, NoOpReason, Observation, ObservationCoverage, ObservationDimension,
        ObservedCheckout, ObservedPullRequest, ObservedPullRequestState, PublishedPullRequest,
        PullRequestLifecycle, SessionLifecycle, SuspendReason, UnknownReason, WorkItemCommand,
        WorkItemEpoch,
    },
};
use agent_supervisor_runtime::lifecycle::{
    BatchItemInput, CheckoutInspection, ExecutedItemOutcome, GithubObservationContext,
    execute_github_lifecycle_batch, project_github_observations, run_github_lifecycle_pass,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::*;

#[test]
fn identity_replay_and_cross_repo_mismatch_never_duplicate_launches() -> TestResult {
    let dir = TempDir::new("identity-replay")?;
    let store = dir.store();
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let policy = trusted_policy(REPO)?;
    let config = pass_config(2, 2)?;
    let github = StaticGithub {
        result: github_issues_adapter(REPO, &[1], t0.clone())?,
    };
    let herdr = StaticHerdr::empty()?;
    let inspector = MapCheckoutInspector::absent();
    let port = RecordingPort::default();

    let first = run_github_lifecycle_pass(
        &store, &t0, &herdr, &github, &inspector, &port, &policy, &config, None,
    )?;
    assert_eq!(first.report.outcomes.len(), 1);
    assert_eq!(port.launch_calls.borrow().len(), 1);

    let live_herdr = StaticHerdr {
        snapshot: serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {"workspaces":1,"tabs":1,"panes":1,"agents":1,"idle":0,"working":1,"blocked":0,"done":0,"unknown":0},
            "agents": [{
                "terminal_id": "term-1",
                "workspace_id": "w1",
                "tab_id": "tab-1",
                "pane_id": "pane-1",
                "agent": "codex",
                "status": "working",
                "focused": false,
                "revision": 1,
                "state_change_seq": 2,
                "completion_seq": 0,
                "issue_key": "acme-corp/service#1",
                "repository": REPO
            }],
            "active_issue_sessions": ["acme-corp/service#1"]
        }))?,
    };
    let replay = run_github_lifecycle_pass(
        &store,
        &t1,
        &live_herdr,
        &github,
        &inspector,
        &port,
        &policy,
        &config,
        None,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(matches!(
        replay.report.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::NoOp {
                reason: NoOpReason::SessionActive
            },
            external_effect_attempted: false,
            ..
        })
    ));

    let lock = acquire_lock(&store)?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let id = work_item(REPO, "2", 1)?;
    let mut mismatch_obs = ready_observations(&t1)?;
    let wrong_repo = RepositoryId::parse("other-org/other-repo")?;
    mismatch_obs.pull_request = Observation::fresh(
        ObservedPullRequest::Present(EpochPullRequest::new(
            PullRequestKey::new(Forge::Github, wrong_repo, PullRequestNumber::new(9)?),
            WorkItemEpoch::INITIAL,
            ObservedPullRequestState::Open {
                is_draft: false,
                head_sha: sha('a')?,
            },
            None,
        )),
        t1.clone(),
    );
    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(id, Ok(mismatch_obs))],
        &port,
        &config,
        &t1,
    )?;
    lock.release()?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::Suspend {
                reason: SuspendReason::RepositoryIdentityMismatch { .. }
            },
            external_effect_attempted: false,
            ..
        })
    ));
    Ok(())
}

#[test]
fn missing_or_lost_session_resumes_only_when_no_published_pr_exists() -> TestResult {
    let dir = TempDir::new("session-lost-and-pr")?;
    let store = dir.store();
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:05:00Z")?;
    let config = pass_config(2, 2)?;
    let port = RecordingPort::default();

    let id_lost = work_item(REPO, "10", 1)?;
    let id_published = work_item(REPO, "11", 1)?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());

    let lost_entry = state
        .lifecycles_mut()
        .entry_or_create(id_lost.clone(), t0.clone());
    lost_entry.lifecycle.set_session(SessionLifecycle::Active {
        terminal_id: HerdrId::parse("term-old-10")?,
        session_id: None,
        last_completion_seq: Some(0),
    });

    let pr_entry = state
        .lifecycles_mut()
        .entry_or_create(id_published.clone(), t0.clone());
    pr_entry.lifecycle.set_session(SessionLifecycle::Lost {
        terminal_id: Some(HerdrId::parse("term-old-11")?),
        lost_at: t0,
        reason: NonEmptyText::parse("pane exited")?,
    });
    pr_entry
        .lifecycle
        .set_pull_request(PullRequestLifecycle::Open {
            pr: PublishedPullRequest::for_work_item(
                &id_published,
                PullRequestNumber::new(42)?,
                sha('c')?,
                Some(NonEmptyText::parse("issue-11-workflow")?),
            ),
            is_draft: false,
        })?;

    let obs_lost = ready_observations(&t1)?;
    let obs_published = ready_observations(&t1)?;
    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id_lost.clone(), Ok(obs_lost)),
            BatchItemInput::new(id_published.clone(), Ok(obs_published)),
        ],
        &port,
        &config,
        &t1,
    )?;
    lock.release()?;

    assert_eq!(report.outcomes.len(), 2);
    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::ResumeSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id_lost
    ));
    assert!(matches!(
        report.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::NoOp {
                reason: NoOpReason::PullRequestAlreadyPublished
            },
            external_effect_attempted: false,
            ..
        }) if work_item_id == &id_published
    ));
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert_eq!(
        port.launch_calls
            .borrow()
            .first()
            .map(|call| &call.work_item_id),
        Some(&id_lost)
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises degraded, fresh, retained-complete, and stale-beyond-budget observations"
)]
fn tri_state_unknown_and_degraded_observations_produce_zero_external_effects() -> TestResult {
    let dir = TempDir::new("unknown-observations")?;
    let store = dir.store();
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t_stale = ts("2026-12-28T12:00:00Z")?;
    let policy = trusted_policy(REPO)?;
    let config = pass_config(2, 2)?;
    let id = work_item(REPO, "20", 1)?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let entry = state
        .lifecycles_mut()
        .entry_or_create(id.clone(), t0.clone());

    let degraded_adapter = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t0.clone(),
        tickets: Vec::new(),
        pull_requests: Vec::new(),
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: RepositoryId::parse(REPO)?,
            },
            Some(ErrorCode::parse("github_timeout")?),
            NonEmptyText::parse("github api timeout")?,
        )],
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
    })?;
    let degraded = DegradedScopes::from_adapter_result(&degraded_adapter);
    let herdr_empty = StaticHerdr::empty()?.snapshot;

    let ctx_degraded = GithubObservationContext {
        github_adapter: Some(&degraded_adapter),
        degraded: Some(&degraded),
        include_issues: true,
        herdr: &herdr_empty,
        active_worktrees: &[],
        policy: &policy,
        now: &t0,
        stale_budget_secs: 600,
    };
    let degraded_obs = project_github_observations(
        entry,
        &ctx_degraded,
        CheckoutInspection::Unavailable {
            detail: "git unavailable".to_owned(),
        },
    );
    assert!(degraded_obs.ticket.is_unknown());
    assert!(degraded_obs.pull_request.is_unknown());
    assert!(degraded_obs.checkout.is_unknown());

    let port = RecordingPort::default();
    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(id.clone(), Ok(degraded_obs))],
        &port,
        &config,
        &t0,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 0);
    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::Suspend {
                reason: SuspendReason::UnknownObservation {
                    dimension: ObservationDimension::Ticket,
                    ..
                }
            },
            external_effect_attempted: false,
            ..
        })
    ));

    let clean_adapter = github_issues_adapter(REPO, &[20], t0.clone())?;
    let clean_degraded = DegradedScopes::from_adapter_result(&clean_adapter);
    let ctx_fresh = GithubObservationContext {
        github_adapter: Some(&clean_adapter),
        degraded: Some(&clean_degraded),
        include_issues: true,
        herdr: &herdr_empty,
        active_worktrees: &[],
        policy: &policy,
        now: &t0,
        stale_budget_secs: 600,
    };
    let fresh_obs = project_github_observations(
        state.lifecycles().get(&id).ok_or("entry")?,
        &ctx_fresh,
        CheckoutInspection::Complete(ObservedCheckout::Absent),
    );
    assert!(fresh_obs.ticket.is_fresh());
    if let Some(entry_mut) = state.lifecycles_mut().get_mut(&id) {
        agent_supervisor_runtime::lifecycle::absorb_observations(entry_mut, &fresh_obs, &t0);
    }

    let poll_skipped = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t0.clone(),
        tickets: Vec::new(),
        pull_requests: Vec::new(),
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Adapter,
            Some(ErrorCode::parse(POLL_INTERVAL_CODE)?),
            NonEmptyText::parse("poll interval not elapsed")?,
        )],
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
    })?;
    let ctx_retained = GithubObservationContext {
        github_adapter: Some(&poll_skipped),
        degraded: None,
        include_issues: true,
        herdr: &herdr_empty,
        active_worktrees: &[],
        policy: &policy,
        now: &t0,
        stale_budget_secs: 600,
    };
    let retained_obs = project_github_observations(
        state.lifecycles().get(&id).ok_or("entry")?,
        &ctx_retained,
        CheckoutInspection::Complete(ObservedCheckout::Absent),
    );
    assert!(matches!(
        retained_obs.ticket,
        Observation::Retained {
            coverage: ObservationCoverage::Complete,
            ..
        }
    ));

    let ctx_stale = GithubObservationContext {
        now: &t_stale,
        ..ctx_retained
    };
    let stale_obs = project_github_observations(
        state.lifecycles().get(&id).ok_or("entry")?,
        &ctx_stale,
        CheckoutInspection::Complete(ObservedCheckout::Absent),
    );
    assert!(matches!(
        stale_obs.ticket,
        Observation::Unknown {
            reason: UnknownReason::StaleBeyondBudget { .. }
        }
    ));

    let report_stale = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(id, Ok(stale_obs))],
        &port,
        &config,
        &t_stale,
    )?;
    lock.release()?;
    assert_eq!(port.launch_calls.borrow().len(), 0);
    assert!(matches!(
        report_stale.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::Suspend { .. },
            external_effect_attempted: false,
            ..
        })
    ));
    Ok(())
}
