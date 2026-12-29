use agent_supervisor_domain::{
    Forge, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber, RepositoryId,
    lifecycle::{
        EpochPullRequest, NoOpReason, Observation, ObservedPullRequest, ObservedPullRequestState,
        PublishedPullRequest, PullRequestLifecycle, SessionLifecycle, SuspendReason,
        WorkItemCommand, WorkItemEpoch,
    },
};
use agent_supervisor_runtime::lifecycle::{
    BatchItemInput, ExecutedItemOutcome, execute_github_lifecycle_batch, run_github_lifecycle_pass,
};
use agent_supervisor_store::store::{MachineState, RunMode};
use serde_json::json;

use super::{
    MapCheckoutInspector, REPO, RecordingPort, StaticAdapter, StaticHerdr, TestResult,
    acquire_lock, github_issues_adapter, live_store, pass_config, ready_observations, sha,
    temp_root, trusted_policy, ts, work_item,
};

#[test]
fn identity_replay_and_cross_repo_mismatch_never_duplicate_launches() -> TestResult {
    let dir = temp_root("identity-replay")?;
    let store = live_store(&dir);
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let policy = trusted_policy(REPO)?;
    let config = pass_config(2, 2)?;
    let github = StaticAdapter::ok(github_issues_adapter(REPO, &[1], t0.clone())?);
    let herdr = StaticHerdr::ok()?;
    let inspector = MapCheckoutInspector::absent();
    let port = RecordingPort::default();

    let first = run_github_lifecycle_pass(
        &store, &t0, &herdr, &github, &inspector, &port, &policy, &config, None,
    )?;
    assert_eq!(first.report.outcomes.len(), 1);
    assert_eq!(port.launch_calls.borrow().len(), 1);

    let live_herdr = StaticHerdr::from_snapshot(serde_json::from_value(json!({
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
    }))?);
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
    let dir = temp_root("session-lost-and-pr")?;
    let store = live_store(&dir);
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
