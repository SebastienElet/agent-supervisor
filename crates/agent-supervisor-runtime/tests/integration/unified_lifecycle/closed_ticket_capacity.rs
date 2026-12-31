use std::collections::BTreeMap;

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, ErrorCode,
    EventId, Forge, HerdrId, NonEmptyText, PartialError, PartialErrorScope, PullRequestNumber,
    RepositoryId, SCHEMA_VERSION, TicketState, Timestamp, Tracker,
    lifecycle::{
        EpochPullRequest, ObservedPullRequest, ObservedPullRequestState, ObservedTicket,
        PublishedPullRequest, PullRequestLifecycle, SessionLifecycle, SuspendReason, UnknownReason,
        WorkItemCommand,
    },
};
use agent_supervisor_planning::{Reason, RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{lifecycle::GithubLifecycleRuntime, plan::PlanPolicy};
use agent_supervisor_store::{
    lifecycle::RetainedDimension,
    planning::Execution,
    store::{DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, MachineState, RunMode},
};

use super::{
    MapCheckoutInspector, REPO, RecordingDispatcher, RecordingPort, StaticAdapter, StaticHerdr,
    TestResult, acquire_lock, github_issues_adapter, live_store,
    pilot_fixtures::{
        github_issues_with_open_pr_adapter, herdr_with_agents, herdr_with_single_agent,
        run_lifecycle_pass,
    },
    sha, temp_root, ts, work_item,
};

fn single_repo_policy(mode: GithubLifecycleMode) -> Result<PlanPolicy, Box<dyn std::error::Error>> {
    let repo_id = RepositoryId::parse(REPO)?;
    let mut policy = PlanPolicy {
        repositories: BTreeMap::from([(
            repo_id.clone(),
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("work-bot".to_owned()),
                active_cap: Some(1),
            },
        )]),
        ..PlanPolicy::default()
    };
    policy.caps.active_per_repo = 1;
    policy.caps.active_agents = 3;
    if !mode.is_legacy() {
        policy.github_lifecycle_modes.insert(repo_id, mode);
    }
    Ok(policy)
}

fn seed_managed_ticket(
    state: &mut MachineState,
    adapter: &AdapterResult,
    issue_number: u64,
    terminal_id: &str,
    now: &Timestamp,
) -> TestResult {
    let work_key = format!("{REPO}#{issue_number}");
    let ticket = adapter
        .tickets()
        .iter()
        .find(|t| t.key().as_str() == work_key)
        .ok_or("seeded ticket")?;
    let decision_id = format!("dec-issue-{issue_number}");
    let parsed_id = DecisionId::parse(&decision_id)?;
    let dec = DecisionRecord::new_pending(
        parsed_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![ticket.event_id()],
        NonEmptyText::parse(format!("Issue {issue_number} start"))?,
        now.clone(),
    )?;
    state.insert_pending_decision(dec)?;
    state.mark_decision_sent_via(&parsed_id, now.clone(), DeliveryChannel::Direct)?;
    state.planning_mut().executions.insert(
        work_key,
        Execution {
            profile: None,
            decision_id,
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: terminal_id.to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 1,
            before_completion: Some(0),
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    Ok(())
}

fn seed_stuck_417_state(
    observed_ticket_at: &Timestamp,
    pending_since: &Timestamp,
) -> Result<MachineState, Box<dyn std::error::Error>> {
    let id417 = work_item(REPO, "417", 1)?;
    let pr419 = PublishedPullRequest::for_work_item(
        &id417,
        PullRequestNumber::new(419)?,
        sha('a')?,
        Some(NonEmptyText::parse("issue-417-workflow")?),
    );
    let mut state = MachineState::empty(RunMode::Live, pending_since.clone());
    let entry = state
        .lifecycles_mut()
        .entry_or_create(id417.clone(), pending_since.clone());
    entry
        .lifecycle
        .set_pull_request(PullRequestLifecycle::Open {
            pr: pr419.clone(),
            is_draft: false,
        })?;
    entry
        .lifecycle
        .set_session(SessionLifecycle::CompletionPendingConfirmation {
            terminal_id: HerdrId::parse("term-417")?,
            completion_seq: 1,
            observed_at: pending_since.clone(),
        });
    entry.retained.ticket = Some(RetainedDimension::new(
        ObservedTicket {
            state: TicketState::parse("open")?,
            assigned_to_supervisor: true,
        },
        observed_ticket_at.clone(),
    ));
    entry.retained.pull_request = Some(RetainedDimension::new(
        ObservedPullRequest::Present(EpochPullRequest::new(
            pr419.key().clone(),
            id417.epoch(),
            ObservedPullRequestState::Open {
                is_draft: false,
                head_sha: sha('a')?,
            },
            Some(NonEmptyText::parse("issue-417-workflow")?),
        )),
        observed_ticket_at.clone(),
    ));
    Ok(state)
}

#[expect(
    clippy::too_many_lines,
    reason = "exercises open, closed before confirmation, and post-confirmation capacity release"
)]
fn assert_closed_ticket_releases_capacity_in_mode(mode: GithubLifecycleMode) -> TestResult {
    let dir = temp_root(&format!("issue-424-{}", mode.as_str()))?;
    let store = live_store(&dir);
    let policy = single_repo_policy(mode)?;
    let dispatcher = RecordingDispatcher::accepting();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        completion_confirm_secs: 300,
        ..GithubLifecycleRuntime::default()
    };

    let t_start = ts("2026-12-29T22:30:00Z")?;
    let t0 = ts("2026-12-29T22:43:00Z")?;
    let t1 = ts("2026-12-29T22:46:00Z")?;
    let t2 = ts("2026-12-29T22:48:00Z")?;
    let t3 = ts("2026-12-29T22:51:00Z")?;
    let head = sha('a')?;

    let gh0_result = github_issues_with_open_pr_adapter(
        REPO,
        &[417],
        417,
        419,
        head.as_str(),
        "OPEN",
        t0.clone(),
    )?;
    let mut initial = MachineState::empty(RunMode::Live, t_start.clone());
    initial.upsert_adapter(gh0_result.clone());
    seed_managed_ticket(&mut initial, &gh0_result, 417, "term-417", &t_start)?;
    let lock = acquire_lock(&store)?;
    lock.save_state(&initial)?;
    lock.release()?;

    let gh0 = StaticAdapter::ok(gh0_result);
    let herdr_working = StaticHerdr::from_snapshot(herdr_with_single_agent(
        "term-417",
        REPO,
        417,
        "working",
        Some(0),
    )?);
    let _pass1 = run_lifecycle_pass(
        &store,
        t0,
        &herdr_working,
        &gh0,
        &dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;

    let gh_closed_1 = StaticAdapter::ok(github_issues_adapter(REPO, &[425], t1.clone())?);
    let herdr_done = StaticHerdr::from_snapshot(herdr_with_single_agent(
        "term-417",
        REPO,
        417,
        "done",
        Some(1),
    )?);
    let pass2 = run_lifecycle_pass(
        &store,
        t1,
        &herdr_done,
        &gh_closed_1,
        &dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;
    let plan2 = pass2.plan.as_ref().ok_or("plan2")?;
    assert_eq!(plan2.capacity.active.used, 1);
    assert_eq!(
        plan2
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#425"))
            .ok_or("issue 425 pass2")?
            .reason,
        Reason::RepositoryCapacity
    );

    let gh_closed_2 = StaticAdapter::ok(github_issues_adapter(REPO, &[425], t2.clone())?);
    let pass3 = run_lifecycle_pass(
        &store,
        t2,
        &herdr_done,
        &gh_closed_2,
        &dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;
    let plan3 = pass3.plan.as_ref().ok_or("plan3")?;
    assert_eq!(plan3.capacity.active.used, 1);
    assert_eq!(
        plan3
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#425"))
            .ok_or("issue 425 pass3")?
            .reason,
        Reason::RepositoryCapacity
    );

    let gh_closed_3 = StaticAdapter::ok(github_issues_adapter(REPO, &[425], t3.clone())?);
    let pass4 = run_lifecycle_pass(
        &store,
        t3,
        &herdr_done,
        &gh_closed_3,
        &dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;
    let plan4 = pass4.plan.as_ref().ok_or("plan4")?;
    assert_eq!(plan4.capacity.active.used, 0);
    assert_eq!(
        plan4
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#425"))
            .ok_or("issue 425 pass4")?
            .reason,
        Reason::Selected
    );
    assert!(
        dispatcher.batches().iter().any(|batch| {
            batch.decisions.iter().any(|d| {
                d.event_ids().iter().any(|event| {
                    matches!(
                        event,
                        EventId::Ticket {
                            tracker: Tracker::GithubIssues,
                            ticket_id,
                            ..
                        } if ticket_id.as_str() == "work-item-425"
                    )
                })
            })
        }),
        "ready ticket #425 should be dispatched once #417 completion is confirmed"
    );

    let persisted = store.load_state()?.ok_or("persisted state")?;
    let id417 = work_item(REPO, "417", 1)?;
    let entry417 = persisted.lifecycles().get(&id417).ok_or("entry417")?;
    assert!(!entry417.lifecycle.consumes_capacity());
    assert!(entry417.lifecycle.is_finished());
    assert!(
        !matches!(
            entry417.lifecycle.pull_request(),
            PullRequestLifecycle::Open { .. }
        ),
        "closed ticket PR must not remain Open"
    );
    assert_eq!(
        entry417
            .retained
            .ticket
            .as_ref()
            .map(|t| t.value.state.as_str()),
        Some("closed")
    );
    Ok(())
}

#[test]
fn issue_424_finished_session_for_closed_ticket_releases_capacity_in_default_and_shadow_modes()
-> TestResult {
    assert_closed_ticket_releases_capacity_in_mode(GithubLifecycleMode::Legacy)?;
    assert_closed_ticket_releases_capacity_in_mode(GithubLifecycleMode::Shadow)?;
    Ok(())
}

#[test]
fn issue_424_persisted_stuck_lifecycle_reconciles_automatically_after_upgrade() -> TestResult {
    for mode in [GithubLifecycleMode::Legacy, GithubLifecycleMode::Shadow] {
        let dir = temp_root(&format!("issue-424-upgrade-{}", mode.as_str()))?;
        let store = live_store(&dir);
        let policy = single_repo_policy(mode)?;
        let dispatcher = RecordingDispatcher::accepting();
        let port = RecordingPort::default();
        let inspector = MapCheckoutInspector::absent();
        let runtime = GithubLifecycleRuntime {
            checkout_inspector: Some(&inspector),
            execution_port: Some(&port),
            completion_confirm_secs: 300,
            ..GithubLifecycleRuntime::default()
        };

        let t_obs = ts("2026-12-29T22:43:00Z")?;
        let t_pending = ts("2026-12-29T22:46:00Z")?;
        let t_upgrade = ts("2026-12-30T09:18:00Z")?;
        let stuck = seed_stuck_417_state(&t_obs, &t_pending)?;
        let lock = acquire_lock(&store)?;
        lock.save_state(&stuck)?;
        lock.release()?;

        let gh = StaticAdapter::ok(github_issues_adapter(REPO, &[425], t_upgrade.clone())?);
        let herdr_done = StaticHerdr::from_snapshot(herdr_with_single_agent(
            "term-417",
            REPO,
            417,
            "done",
            Some(1),
        )?);
        let pass = run_lifecycle_pass(
            &store,
            t_upgrade,
            &herdr_done,
            &gh,
            &dispatcher,
            &runtime,
            &policy,
            None,
        )
        .result?;

        let plan = pass.plan.as_ref().ok_or("plan after upgrade")?;
        assert_eq!(plan.capacity.active.used, 0);
        assert_eq!(
            plan.items
                .iter()
                .find(|item| item.candidate.work_id == format!("{REPO}#425"))
                .ok_or("issue 425")?
                .reason,
            Reason::Selected
        );
        if mode == GithubLifecycleMode::Shadow {
            let shadow = pass.github_lifecycle_shadow.as_ref().ok_or("shadow")?;
            let item417 = shadow
                .items
                .iter()
                .find(|item| item.work_key == format!("{REPO}#417"))
                .ok_or("shadow item 417")?;
            assert!(
                !matches!(
                    item417.unified_command,
                    WorkItemCommand::Suspend {
                        reason: SuspendReason::UnknownObservation {
                            reason: UnknownReason::StaleBeyondBudget { .. },
                            ..
                        }
                    }
                ),
                "reconciled #417 must not remain suspended with stale_beyond_budget"
            );
        }

        let persisted = store.load_state()?.ok_or("persisted")?;
        let id417 = work_item(REPO, "417", 1)?;
        let entry417 = persisted.lifecycles().get(&id417).ok_or("entry417")?;
        assert!(!entry417.lifecycle.consumes_capacity());
        assert!(entry417.lifecycle.is_finished());
        assert!(matches!(
            entry417.lifecycle.pull_request(),
            PullRequestLifecycle::ClosedInEpoch { .. } | PullRequestLifecycle::MergedInEpoch { .. }
        ));
        assert_eq!(
            entry417
                .retained
                .ticket
                .as_ref()
                .map(|t| t.value.state.as_str()),
            Some("closed")
        );
    }
    Ok(())
}

#[test]
fn issue_424_degraded_forge_read_does_not_close_ticket_or_release_capacity() -> TestResult {
    let scopes = [
        PartialErrorScope::Repository {
            forge: Forge::Github,
            repository: RepositoryId::parse(REPO)?,
        },
        PartialErrorScope::GithubIssues {
            repository: RepositoryId::parse(REPO)?,
        },
    ];
    for (idx, scope) in scopes.into_iter().enumerate() {
        let dir = temp_root(&format!("issue-424-degraded-{idx}"))?;
        let store = live_store(&dir);
        let policy = single_repo_policy(GithubLifecycleMode::Shadow)?;
        let dispatcher = RecordingDispatcher::accepting();
        let port = RecordingPort::default();
        let inspector = MapCheckoutInspector::absent();
        let runtime = GithubLifecycleRuntime {
            checkout_inspector: Some(&inspector),
            execution_port: Some(&port),
            completion_confirm_secs: 300,
            ..GithubLifecycleRuntime::default()
        };

        let t_obs = ts("2026-12-29T22:43:00Z")?;
        let t_pending = ts("2026-12-29T22:46:00Z")?;
        let t_degraded = ts("2026-12-29T22:55:00Z")?;
        let stuck = seed_stuck_417_state(&t_obs, &t_pending)?;
        let lock = acquire_lock(&store)?;
        lock.save_state(&stuck)?;
        lock.release()?;

        let degraded_adapter = AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at: t_degraded.clone(),
            tickets: Vec::new(),
            pull_requests: Vec::new(),
            partial_errors: vec![PartialError::new(
                scope,
                Some(ErrorCode::parse("github_degraded")?),
                NonEmptyText::parse("incomplete github read")?,
            )],
            api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
        })?;
        let gh = StaticAdapter::ok(degraded_adapter);
        let herdr_done = StaticHerdr::from_snapshot(herdr_with_single_agent(
            "term-417",
            REPO,
            417,
            "done",
            Some(1),
        )?);
        let pass = run_lifecycle_pass(
            &store,
            t_degraded,
            &herdr_done,
            &gh,
            &dispatcher,
            &runtime,
            &policy,
            None,
        )
        .result?;

        let plan = pass.plan.as_ref().ok_or("degraded plan")?;
        assert_eq!(
            plan.capacity.active.used, 1,
            "degraded forge read must not release capacity"
        );
        let persisted = store.load_state()?.ok_or("persisted")?;
        let id417 = work_item(REPO, "417", 1)?;
        let entry417 = persisted.lifecycles().get(&id417).ok_or("entry417")?;
        assert!(entry417.lifecycle.consumes_capacity());
        assert_eq!(
            entry417
                .retained
                .ticket
                .as_ref()
                .map(|t| t.value.state.as_str()),
            Some("open"),
            "ticket disappearing on degraded read must not be marked closed"
        );
    }
    Ok(())
}

#[test]
fn issue_424_resumed_session_holds_slot_and_manual_sessions_remain_uncounted() -> TestResult {
    let dir = temp_root("issue-424-resumed-manual")?;
    let store = live_store(&dir);
    let policy = single_repo_policy(GithubLifecycleMode::Shadow)?;
    let dispatcher = RecordingDispatcher::accepting();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        completion_confirm_secs: 300,
        ..GithubLifecycleRuntime::default()
    };

    let t_obs = ts("2026-12-29T22:43:00Z")?;
    let t_pending = ts("2026-12-29T22:46:00Z")?;
    let t_resume = ts("2026-12-29T22:55:00Z")?;
    let stuck = seed_stuck_417_state(&t_obs, &t_pending)?;
    let lock = acquire_lock(&store)?;
    lock.save_state(&stuck)?;
    lock.release()?;

    let gh_resumed = StaticAdapter::ok(github_issues_adapter(REPO, &[425], t_resume.clone())?);
    let herdr_resumed = StaticHerdr::from_snapshot(herdr_with_single_agent(
        "term-417",
        REPO,
        417,
        "working",
        Some(1),
    )?);
    let resumed_pass = run_lifecycle_pass(
        &store,
        t_resume,
        &herdr_resumed,
        &gh_resumed,
        &dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;
    let resumed_plan = resumed_pass.plan.as_ref().ok_or("resumed plan")?;
    assert_eq!(resumed_plan.capacity.active.used, 1);
    assert_eq!(
        resumed_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#425"))
            .ok_or("issue 425 resumed")?
            .reason,
        Reason::RepositoryCapacity
    );

    let dir_manual = temp_root("issue-424-manual")?;
    let store_manual = live_store(&dir_manual);
    let t_manual = ts("2026-12-29T23:00:00Z")?;
    let gh_manual = StaticAdapter::ok(github_issues_adapter(REPO, &[425], t_manual.clone())?);
    let herdr_manual = StaticHerdr::from_snapshot(herdr_with_agents(
        REPO,
        &[("term-manual", 999, "done", Some(1))],
    )?);
    let manual_pass = run_lifecycle_pass(
        &store_manual,
        t_manual,
        &herdr_manual,
        &gh_manual,
        &dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;
    let manual_plan = manual_pass.plan.as_ref().ok_or("manual plan")?;
    assert_eq!(manual_plan.capacity.active.used, 0);
    assert_eq!(
        manual_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#425"))
            .ok_or("issue 425 manual")?
            .reason,
        Reason::Selected
    );
    Ok(())
}

#[test]
fn issue_424_merged_pr_records_merged_in_epoch_and_releases_capacity() -> TestResult {
    let dir = temp_root("issue-424-merged-pr")?;
    let store = live_store(&dir);
    let policy = single_repo_policy(GithubLifecycleMode::Shadow)?;
    let dispatcher = RecordingDispatcher::accepting();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        completion_confirm_secs: 300,
        ..GithubLifecycleRuntime::default()
    };

    let t_obs = ts("2026-12-29T22:43:00Z")?;
    let t_pending = ts("2026-12-29T22:46:00Z")?;
    let t_merged = ts("2026-12-29T22:55:00Z")?;
    let stuck = seed_stuck_417_state(&t_obs, &t_pending)?;
    let lock = acquire_lock(&store)?;
    lock.save_state(&stuck)?;
    lock.release()?;

    let head = sha('a')?;
    let gh_merged = StaticAdapter::ok(github_issues_with_open_pr_adapter(
        REPO,
        &[425],
        417,
        419,
        head.as_str(),
        "MERGED",
        t_merged.clone(),
    )?);
    let herdr_done = StaticHerdr::from_snapshot(herdr_with_single_agent(
        "term-417",
        REPO,
        417,
        "done",
        Some(1),
    )?);
    let pass = run_lifecycle_pass(
        &store,
        t_merged,
        &herdr_done,
        &gh_merged,
        &dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;

    let plan = pass.plan.as_ref().ok_or("merged plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert_eq!(
        plan.items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#425"))
            .ok_or("issue 425 merged")?
            .reason,
        Reason::Selected
    );

    let persisted = store.load_state()?.ok_or("persisted")?;
    let id417 = work_item(REPO, "417", 1)?;
    let entry417 = persisted.lifecycles().get(&id417).ok_or("entry417")?;
    assert!(!entry417.lifecycle.consumes_capacity());
    assert!(entry417.lifecycle.is_finished());
    assert!(matches!(
        entry417.lifecycle.pull_request(),
        PullRequestLifecycle::MergedInEpoch { .. }
    ));
    assert!(matches!(
        entry417.retained.pull_request.as_ref().map(|dim| &dim.value),
        Some(ObservedPullRequest::Present(pr))
            if matches!(pr.state(), ObservedPullRequestState::Merged { .. })
    ));
    assert_eq!(
        entry417
            .retained
            .ticket
            .as_ref()
            .map(|t| t.value.state.as_str()),
        Some("closed")
    );
    Ok(())
}
