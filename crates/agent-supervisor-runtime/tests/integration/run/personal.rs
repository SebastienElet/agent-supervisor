use super::*;

#[test]
fn ready_cleanup_releases_open_ticket_after_publication_stops_covering_it()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_planning::Reason;

    let tmp = TempDir::new("ready-cleanup-publication")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = "2026-12-15T14:00:00Z";
    let ticket = ticket("11", "open", at)?;
    let dispatcher = DisabledWakeupDispatcher;
    let quota = StubCodexbar::all_unavailable();
    seed_ready_cleanup(&store, &ticket, at)?;

    let repository = RepositoryId::parse("acme/service")?;
    for (at, publication, scope, expected_reason) in [
        (
            "2026-12-15T14:02:00Z",
            Some("open"),
            None,
            Some(Reason::LinkedPr),
        ),
        (
            "2026-12-15T14:04:00Z",
            Some("merged"),
            None,
            Some(Reason::Handled),
        ),
        (
            "2026-12-15T14:06:00Z",
            None,
            Some(PartialErrorScope::GithubPullRequests {
                repository: repository.clone(),
            }),
            Some(Reason::Degraded),
        ),
        (
            "2026-12-15T14:08:00Z",
            None,
            Some(PartialErrorScope::PullRequest {
                forge: Forge::Github,
                repository,
                number: PullRequestNumber::new(42)?,
            }),
            Some(Reason::Degraded),
        ),
        ("2026-12-15T14:10:00Z", None, None, None),
    ] {
        let prs = publication
            .map(|publication| -> Result<_, Box<dyn Error>> {
                let mut pr = serde_json::to_value(PrBuilder::open(42, 'a', at).build()?)?;
                let fields = pr.as_object_mut().ok_or("pull request fields")?;
                fields.insert(
                    "source_branch".to_owned(),
                    serde_json::json!("publication-branch"),
                );
                fields.insert("state".to_owned(), serde_json::json!(publication));
                Ok(serde_json::from_value::<PullRequest>(pr)?)
            })
            .transpose()?
            .into_iter()
            .collect();
        let error_message = NonEmptyText::parse("Could not read pull requests")?;
        let errors = scope
            .into_iter()
            .map(|scope| PartialError::new(scope, None, error_message.clone()))
            .collect();
        let report = run_with_result(
            &store,
            at,
            adapter_result(at, prs, vec![ticket.clone()], errors)?,
            &quota,
            &dispatcher,
        )?;
        assert_eq!(
            report.created_decisions.len(),
            usize::from(expected_reason.is_none()),
            "{publication:?}"
        );
        let plan = report.plan.ok_or("plan")?;
        let item = plan
            .items
            .iter()
            .find(|item| item.candidate.is_ticket_start())
            .ok_or("ticket start")?;
        if let Some(reason) = expected_reason {
            assert_eq!(item.reason, reason);
        } else {
            assert_ne!(item.reason, Reason::Handled);
        }
    }
    Ok(())
}

fn seed_ready_cleanup(store: &StateStore, ticket: &Ticket, at: &str) -> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch};

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let mut machine = agent_supervisor_store::store::MachineState::empty(RunMode::Live, ts(at)?);
    machine.upsert_adapter(adapter_result(
        at,
        Vec::new(),
        vec![ticket.clone()],
        Vec::new(),
    )?);
    let mut cleanup = SessionCleanup::new(
        ticket.key().to_string(),
        Some(WorkspaceLaunch {
            workspace: agent_supervisor_domain::HerdrId::parse("closed-workspace")?,
            root_pane: agent_supervisor_domain::HerdrId::parse("closed-pane")?,
            checkout: store.paths().root().join("checkout"),
            legacy_agent_name: None,
            repository: RepositoryId::parse("acme/service")?,
            forge: Forge::Github,
            branch: "publication-branch".to_owned(),
        }),
    );
    cleanup.request = Some(CloseRequest {
        reason: "pull_request_ready".to_owned(),
        merged_pull_request: None,
    });
    cleanup.closed = true;
    machine
        .planning_mut()
        .session_cleanups
        .insert("closed-terminal".to_owned(), cleanup);
    lock.save_state(&machine)?;
    lock.release()?;
    Ok(())
}

struct ShellWorktree {
    worktree: agent_supervisor_process::herdr::ActiveWorktree,
    has_shell_row: bool,
}
impl HerdrSource for ShellWorktree {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        use serde_json::{Value, json};
        let mut raw: Value =
            serde_json::from_str(HERDR_EMPTY_FIXTURE).map_err(HerdrError::InvalidJson)?;
        if self.has_shell_row {
            let agents = raw.pointer_mut("/result/snapshot/agents").ok_or_else(|| {
                HerdrError::InvalidSnapshot {
                    reason: "Missing fixture agent list".to_owned(),
                }
            })?;
            *agents = json!([{
                "workspace_id": "w1", "tab_id": "w1:t1", "pane_id": "w1:p1",
                "terminal_id": "term_shell_1", "agent": null,
                "agent_status": "unknown", "focused": true, "revision": 1,
            }]);
        }
        parse_snapshot_str(&raw.to_string())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<
        (
            HerdrSnapshot,
            Vec<agent_supervisor_process::herdr::ActiveWorktree>,
        ),
        HerdrError,
    > {
        Ok((self.read_snapshot()?, vec![self.worktree.clone()]))
    }
}

#[test]
fn surviving_shell_releases_verified_ticket_work_but_preserves_operator_waits()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_process::herdr::{ActiveWorktree, AgentStatus, HerdrId};
    use agent_supervisor_store::{planning::Execution, store::MachineState};

    for (verified, waiting_human, has_shell_row) in [
        (true, false, false),
        (true, false, true),
        (true, true, false),
        (false, false, true),
    ] {
        let tmp = TempDir::new("surviving-shell-restart")?;
        let store = StateStore::new(tmp.path(), RunMode::Live);
        let at = "2026-12-15T14:00:00Z";
        let now = ts(at)?;
        let ticket = ticket("11", "open", at)?;
        let id = DecisionId::parse("prior-issue-start")?;
        let mut machine = MachineState::empty(RunMode::Live, now.clone());
        let adapter = adapter_result(at, Vec::new(), vec![ticket.clone()], Vec::new())?;
        machine.upsert_adapter(adapter.clone());
        machine.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("issue_start")?,
            vec![ticket.event_id()],
            NonEmptyText::parse("Start ticket work")?,
            now.clone(),
        )?)?;
        machine.record_direct_submission(&id)?;
        if waiting_human {
            machine.await_decision_human(&id, now, NonEmptyText::parse("Choose the outcome")?)?;
        } else if verified {
            machine.mark_decision_sent_via(
                &id,
                now,
                agent_supervisor_store::store::DeliveryChannel::Direct,
            )?;
        }
        machine.planning_mut().executions.insert(
            ticket.key().to_string(),
            Execution {
                profile: None,
                decision_id: id.to_string(),
                workflow: "default".to_owned(),
                step: "start".to_owned(),
                terminal_id: "term_shell_1".to_owned(),
                before_seq: 0,
                before_completion: None,
                submitted: true,
                verified,
                expects_pr: true,
                completion: None,
            },
        );
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("lock".into());
        };
        lock.save_state(&machine)?;
        lock.release()?;
        let report = run_pass(
            &store,
            ts("2026-12-15T14:10:00Z")?,
            &ShellWorktree {
                worktree: ActiveWorktree {
                    workspace_id: HerdrId::parse("shell-workspace")?,
                    checkout_path: tmp.path().join("checkout"),
                    repo_root: None,
                    agent_status: AgentStatus::Unknown,
                    repository: Some(RepositoryId::parse("acme/service")?),
                    issue_key: Some(ticket.key().clone()),
                },
                has_shell_row,
            },
            &StubAdapter::ok(adapter),
            &StubCodexbar::all_unavailable(),
            &DisabledWakeupDispatcher,
        )?;
        assert!(report.active_issue_sessions.is_empty());
        let state = store.load_state()?.ok_or("state")?;
        assert!(state.planning().executions.is_empty());
        if verified && !waiting_human {
            assert_eq!(report.created_decisions.len(), 1);
            assert_eq!(report.obsoleted_decisions, [id]);
        } else {
            assert!(report.created_decisions.is_empty());
            assert_eq!(
                state.active_decision(&id).ok_or("operator wait")?.status(),
                DecisionStatus::AwaitingHuman
            );
        }
    }
    Ok(())
}

#[test]
fn multiple_sources_observe_work_and_dispatch_only_personal_decisions() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor_runtime::run::{RunPolicies, run_pass_with_sources};
    let tmp = TempDir::new("combined-dispatch")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let mut codexbar = StubCodexbar::codex_eligible();
    codexbar.usage.insert(Provider::Cursor, Ok(CommandOutput {
        exit_code: Some(0),
        stdout: r#"[{"provider":"cursor","usage":{"extraRateWindows":[{"id":"cursor-grok-bot","window":{"usedPercent":10}}]}}]"#.to_owned(),
        stderr: String::new(),
    }));
    let dispatcher = RecordingDispatcher::accepting();
    let policies = RunPolicies {
        planning: scheduling::policy(),
        ..RunPolicies::default()
    };
    let at = "2026-12-15T14:00:00Z";
    let github = StubAdapter::ok(adapter_result(at, Vec::new(), Vec::new(), Vec::new())?);
    let linear = StubAdapter::ok(linear_run_result(at, Vec::new())?);
    let _ = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github, &linear],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    let at = "2026-12-15T14:02:00Z";
    let github = StubAdapter::ok(adapter_result(
        at,
        Vec::new(),
        vec![ticket("99", "open", at)?],
        Vec::new(),
    )?);
    let linear = StubAdapter::ok(linear_run_result(at, vec![linear_run_ticket(at)?])?);
    let report = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github, &linear],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.counters.events_detected, 2);
    assert_eq!(report.counters.wakeups, 1);
    let batches = dispatcher.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches.first().ok_or("batch")?.decisions.len(), 1);
    let at = "2026-12-15T14:04:00Z";
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let state = lock.load_state()?.ok_or("state")?;
    let linear_decision = state
        .decisions()
        .iter()
        .find(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.to_string().starts_with("linear:"))
        })
        .ok_or("Linear decision")?
        .id()
        .clone();
    assert_eq!(
        state
            .active_decision(&linear_decision)
            .ok_or("Linear observation")?
            .status(),
        DecisionStatus::Pending
    );
    lock.save_state(&state)?;
    lock.release()?;
    let report = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.counters.decisions_deferred, 1);
    assert!(report.obsoleted_decisions.is_empty());
    assert_eq!(report.counters.events_detected, 0);
    assert_eq!(report.counters.wakeups, 0);
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}

fn linear_run_ticket(at: &str) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: agent_supervisor_planning::SchedulingMetadata {
            author: Some("acme-user".into()),
            complete: true,
            ..Default::default()
        },
        has_open_pull_request: false,
        tracker: Tracker::Linear,
        id: ExternalId::parse("linear-42")?,
        key: TicketKey::parse("ENG-42")?,
        title: NonEmptyText::parse("Handle work")?,
        state: TicketState::parse("started")?,
        updated_at: ts(at)?,
        coordinator: None,
        comments: Vec::new(),
    })?)
}

fn linear_run_result(at: &str, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: ts(at)?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 1, None, None, None)?,
        pull_requests: Vec::new(),
        tickets,
        partial_errors: Vec::new(),
    })?)
}

#[test]
fn all_open_personal_issues_are_queued_and_in_progress_work_is_not_launched_twice()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("all-personal-issues")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = "2026-12-15T14:00:00Z";
    let make_ticket = |id: &str, linked: bool| -> Result<Ticket, Box<dyn Error>> {
        Ok(Ticket::new(TicketInput {
            scheduling: agent_supervisor_planning::SchedulingMetadata {
                author: Some("acme-user".into()),
                complete: true,
                ..Default::default()
            },
            tracker: Tracker::GithubIssues,
            id: ExternalId::parse(id)?,
            key: TicketKey::parse(format!("acme-corp/service#{id}"))?,
            title: NonEmptyText::parse("Unlabelled open issue")?,
            state: TicketState::parse("open")?,
            updated_at: ts(at)?,
            coordinator: None,
            has_open_pull_request: linked,
            comments: Vec::new(),
        })?)
    };
    let snapshot = adapter_result(
        at,
        Vec::new(),
        vec![make_ticket("11", false)?, make_ticket("12", true)?],
        Vec::new(),
    )?;
    let dispatcher = RecordingDispatcher::accepting();
    let baseline = run_with_result(
        &store,
        at,
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let state = store.load_state()?.ok_or("state")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.summary().as_str().contains("acme-corp/service#11"))
    );
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(sent.sent_decisions.len(), 1);
    let repeated = run_with_result(
        &store,
        "2026-12-15T14:14:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(repeated.counters.wakeups, 0);
    assert_eq!(dispatcher.batches().len(), 1);
    let id = sent.sent_decisions.first().ok_or("sent issue")?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.mark_decision_handled(id, ts("2026-12-15T14:15:00Z")?, None, None)?;
    lock.save_state(&state)?;
    lock.release()?;
    let next = run_with_result(
        &store,
        "2026-12-15T14:16:00Z",
        snapshot,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(next.created_decisions.len(), 1);
    assert_ne!(next.created_decisions.first(), Some(id));
    let observations: serde_json::Value =
        serde_json::from_slice(&fs::read(tmp.path().join("observations.json"))?)?;
    assert!(
        observations
            .get("queue")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|queue| queue.len() == 2)
    );
    Ok(())
}

#[test]
fn pause_ignore_relaunch_and_observation_write_failure_preserve_delivery_guards()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("operator-controls")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    agent_supervisor_runtime::control::set_paused(store.paths(), true)?;
    let report = run_pass(
        &store,
        ts("2026-12-15T14:00:00Z")?,
        &StaticHerdr::failing("must not collect"),
        &StubAdapter::failing(AdapterId::Github, "must not collect"),
        &StubCodexbar::all_unavailable(),
        &RecordingDispatcher::failing("must not dispatch"),
    )?;
    assert_eq!(report.status, RunStatus::Paused);
    assert!(!store.paths().state_file().exists());
    agent_supervisor_runtime::control::set_paused(store.paths(), false)?;
    let dispatcher = RecordingDispatcher::accepting();
    let pr = PrBuilder::open(42, 'a', "2026-12-15T14:02:00Z").build()?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        adapter_result("2026-12-15T14:02:00Z", vec![pr], Vec::new(), Vec::new())?,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let pr = PrBuilder::open(42, 'a', "2026-12-15T14:04:00Z")
        .comment(comment("new", "alice", "2026-12-15T14:04:00Z")?)
        .build()?;
    let snapshot = adapter_result("2026-12-15T14:04:00Z", vec![pr], Vec::new(), Vec::new())?;
    let pending = run_with_result(
        &store,
        "2026-12-15T14:04:00Z",
        snapshot.clone(),
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let id = pending.pending_decisions.first().ok_or("pending")?;
    agent_supervisor_runtime::control::ignore(&store, id)?;
    let ignored = run_with_result(
        &store,
        "2026-12-15T14:06:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ignored.counters.wakeups, 0);
    assert_eq!(
        store
            .load_state()?
            .ok_or("state")?
            .historical_decision(id)
            .ok_or("ignored")?
            .status(),
        DecisionStatus::Obsolete
    );
    agent_supervisor_runtime::control::relaunch(&store, id, &ts("2026-12-15T14:07:00Z")?)?;
    fs::remove_file(tmp.path().join("observations.json"))?;
    fs::create_dir(tmp.path().join("observations.json"))?;
    let relaunched = run_with_result(
        &store,
        "2026-12-15T14:08:00Z",
        snapshot,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(relaunched.counters.wakeups, 1);
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}

#[test]
fn an_existing_personal_issue_session_defers_launch_until_the_session_ends()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("existing-session")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let mut raw = serde_json::to_value(StaticHerdr::ok()?.read_snapshot()?)?;
    raw.as_object_mut().ok_or("snapshot")?.insert(
        "active_issue_sessions".into(),
        serde_json::json!(["acme-corp/service#11"]),
    );
    let herdr = StaticHerdr {
        snapshot: Ok(serde_json::from_value(raw)?),
    };
    let snapshot = adapter_result(
        "2026-12-15T14:00:00Z",
        Vec::new(),
        vec![Ticket::new(TicketInput {
            scheduling: agent_supervisor_planning::SchedulingMetadata {
                author: Some("acme-user".into()),
                complete: true,
                ..Default::default()
            },
            tracker: Tracker::GithubIssues,
            id: ExternalId::parse("11")?,
            key: TicketKey::parse("acme-corp/service#11")?,
            title: NonEmptyText::parse("Open issue")?,
            state: TicketState::parse("open")?,
            updated_at: ts("2026-12-15T14:00:00Z")?,
            coordinator: None,
            has_open_pull_request: false,
            comments: Vec::new(),
        })?],
        Vec::new(),
    )?;
    for minute in [0, 2] {
        let report = run_pass(
            &store,
            ts(&format!("2026-12-15T14:{minute:02}:00Z"))?,
            &herdr,
            &StubAdapter::ok(snapshot.clone()),
            &StubCodexbar::codex_eligible(),
            &dispatcher,
        )?;
        assert!(report.created_decisions.is_empty());
        assert_eq!(report.counters.wakeups, 0);
    }
    assert!(dispatcher.batches().is_empty());
    let ended = run_pass(
        &store,
        ts("2026-12-15T14:04:00Z")?,
        &StaticHerdr::ok()?,
        &StubAdapter::ok(snapshot),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ended.created_decisions.len(), 1);
    assert_eq!(ended.counters.wakeups, 1);
    Ok(())
}

#[test]
fn github_merged_pr_does_not_block_open_issue_as_linked_pr_or_resolve_open_dependency()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{Dependency, DependencyResolution};
    use agent_supervisor_planning::Reason;

    let tmp = TempDir::new("github-merged-pr-follow-up")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = "2026-12-15T14:00:00Z";
    let first = ticket("11", "open", at)?;
    let second = Ticket::new(TicketInput {
        scheduling: agent_supervisor_planning::SchedulingMetadata {
            author: Some("acme-user".into()),
            assignees: vec!["acme-user".into()],
            dependencies: vec![Dependency {
                key: "acme/service#11".to_owned(),
                resolution: DependencyResolution::Open,
                forge_lookup: true,
            }],
            complete: true,
            ..Default::default()
        },
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse("12")?,
        key: TicketKey::parse("acme/service#12")?,
        title: NonEmptyText::parse("Dependent GitHub issue")?,
        state: TicketState::parse("open")?,
        updated_at: ts(at)?,
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
    })?;
    let mut pr_value = serde_json::to_value(PrBuilder::open(42, 'a', at).build()?)?;
    let fields = pr_value.as_object_mut().ok_or("pull request fields")?;
    fields.insert(
        "source_branch".to_owned(),
        serde_json::json!("issue-11-part-1"),
    );
    fields.insert("state".to_owned(), serde_json::json!("merged"));
    let merged_pr: PullRequest = serde_json::from_value(pr_value)?;

    let report = run_with_result(
        &store,
        at,
        adapter_result(
            at,
            vec![merged_pr],
            vec![first.clone(), second.clone()],
            Vec::new(),
        )?,
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
    )?;
    let plan = report.plan.ok_or("plan")?;
    let reason = |work: &str| {
        plan.items
            .iter()
            .find(|item| item.candidate.work_id == work)
            .map(|item| item.reason)
    };
    assert_eq!(reason("acme/service#11"), Some(Reason::Selected));
    assert_eq!(reason("acme/service#12"), Some(Reason::WaitDependency));

    let mut open_pr_value =
        serde_json::to_value(PrBuilder::open(43, 'b', "2026-12-15T14:05:00Z").build()?)?;
    open_pr_value
        .as_object_mut()
        .ok_or("pull request fields")?
        .insert(
            "source_branch".to_owned(),
            serde_json::json!("issue-11-part-2"),
        );
    let open_pr: PullRequest = serde_json::from_value(open_pr_value)?;
    let with_open = run_with_result(
        &store,
        "2026-12-15T14:05:00Z",
        adapter_result(
            "2026-12-15T14:05:00Z",
            vec![open_pr],
            vec![first, second],
            Vec::new(),
        )?,
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
    )?;
    let open_plan = with_open.plan.ok_or("plan with open PR")?;
    assert_eq!(
        open_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme/service#11")
            .map(|item| item.reason),
        Some(Reason::LinkedPr)
    );
    assert_eq!(
        open_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme/service#12")
            .map(|item| item.reason),
        Some(Reason::WaitDependency)
    );
    Ok(())
}

#[test]
fn closed_or_absent_ticket_obsoletes_active_sent_decision_unless_degraded()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::store::MachineState;

    let tmp = TempDir::new("closed-ticket-obsoletes-sent")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let t0 = "2026-12-15T14:00:00Z";
    let t1 = "2026-12-15T14:02:00Z";
    let t2 = "2026-12-15T14:04:00Z";
    let open_ticket = ticket("42", "open", t0)?;
    let sent_id = DecisionId::parse("sent-issue-42")?;

    let mut machine = MachineState::empty(RunMode::Live, ts(t0)?);
    machine.upsert_adapter(adapter_result(
        t0,
        Vec::new(),
        vec![open_ticket.clone()],
        Vec::new(),
    )?);
    machine.insert_pending_decision(DecisionRecord::new_pending(
        sent_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![open_ticket.event_id()],
        NonEmptyText::parse("Eligible issue acme/service#42")?,
        ts(t0)?,
    )?)?;
    machine.mark_decision_sent(&sent_id, ts(t0)?)?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    lock.save_state(&machine)?;
    lock.release()?;

    let degraded_adapter = adapter_result(
        t1,
        Vec::new(),
        Vec::new(),
        vec![PartialError::new(
            PartialErrorScope::GithubIssues {
                repository: RepositoryId::parse("acme/service")?,
            },
            None,
            NonEmptyText::parse("Issues query degraded")?,
        )],
    )?;
    let degraded_report = run_pass(
        &store,
        ts(t1)?,
        &StaticHerdr::ok()?,
        &StubAdapter::ok(degraded_adapter),
        &StubCodexbar::all_unavailable(),
        &DisabledWakeupDispatcher,
    )?;
    assert!(!degraded_report.obsoleted_decisions.contains(&sent_id));
    let after_degraded = store.load_state()?.ok_or("state after degraded")?;
    assert_eq!(
        after_degraded
            .active_decision(&sent_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );

    let closed_adapter = adapter_result(t2, Vec::new(), Vec::new(), Vec::new())?;
    let closed_report = run_pass(
        &store,
        ts(t2)?,
        &StaticHerdr::ok()?,
        &StubAdapter::ok(closed_adapter),
        &StubCodexbar::all_unavailable(),
        &DisabledWakeupDispatcher,
    )?;
    assert!(closed_report.obsoleted_decisions.contains(&sent_id));
    let after_closed = store.load_state()?.ok_or("state after closed")?;
    assert!(after_closed.active_decision(&sent_id).is_none());
    assert_eq!(
        after_closed
            .historical_decision(&sent_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}
