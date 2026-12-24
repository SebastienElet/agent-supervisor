use super::*;

struct Herdr(HerdrSnapshot);
impl HerdrSource for Herdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

fn agents() -> Result<Herdr, Box<dyn Error>> {
    let agents: Vec<_> = ["working", "unknown", "blocked"].into_iter().enumerate().map(|(id, status)| json!({
        "terminal_id":format!("term-{id}"), "workspace_id":"w1", "tab_id":"w1:t1", "pane_id":format!("pane-{id}"),
        "agent":"codex", "status":status, "focused":false, "revision":1, "state_change_seq":1, "completion_seq":null,
        "issue_key":null
    })).collect();
    Ok(Herdr(serde_json::from_value(json!({
        "schema_version":1, "herdr_version":"0.9.5", "protocol":22,
        "counters":{"workspaces":1,"tabs":1,"panes":3,"agents":3,"idle":0,"working":1,"blocked":1,"done":0,"unknown":1},
        "agents":agents, "active_issue_sessions":[]
    }))?))
}

fn bind_execution(
    store: &StateStore,
    work_id: &str,
    terminal_id: &str,
) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.planning_mut().executions.insert(
        work_id.to_owned(),
        agent_supervisor_runtime::run::dispatch::Execution {
            profile: None,
            decision_id: format!("decision-{terminal_id}"),
            workflow: "ticket".into(),
            step: "start".into(),
            terminal_id: terminal_id.to_owned(),
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn manual_herdr_snapshot() -> Result<Herdr, Box<dyn Error>> {
    let agents: Vec<_> = (0..9)
        .map(|id| {
            let repo = if id < 4 {
                "acme-corp/service"
            } else {
                "other-org/other-repo"
            };
            let issue_key = match id {
                0 => Some("acme-corp/service#1"),
                8 => Some("other-org/other-repo#99"),
                _ => None,
            };
            json!({
                "terminal_id": format!("manual-{id}"),
                "workspace_id": format!("w{id}"),
                "tab_id": format!("w{id}:t1"),
                "pane_id": format!("pane-{id}"),
                "agent": "codex",
                "status": if id == 8 { "idle" } else if id % 2 == 0 { "working" } else { "unknown" },
                "focused": false,
                "revision": 1,
                "state_change_seq": 1,
                "completion_seq": null,
                "issue_key": issue_key,
                "repository": repo,
            })
        })
        .collect();
    Ok(Herdr(serde_json::from_value(json!({
        "schema_version": 1,
        "herdr_version": "0.9.5",
        "protocol": 22,
        "counters": {"workspaces":9,"tabs":9,"panes":9,"agents":9,"idle":1,"working":4,"blocked":0,"done":0,"unknown":4},
        "agents": agents,
        "active_issue_sessions": ["acme-corp/service#1"]
    }))?))
}

#[test]
fn manual_sessions_above_limits_do_not_block_unrelated_ticket_but_block_same_ticket()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    {
        let mut body = source.body.borrow_mut();
        let nodes = body
            .pointer_mut("/data/r0/issues/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("nodes")?;
        let mut second = nodes.first().ok_or("first")?.clone();
        *second.get_mut("id").ok_or("id")? = json!("acme-issue-2");
        *second.get_mut("number").ok_or("number")? = json!(2);
        nodes.push(second);
    }
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let herdr = manual_herdr_snapshot()?;
    let baseline = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &h.policies,
    )?;
    let baseline_plan = baseline.plan.ok_or("baseline plan")?;
    assert_eq!(baseline_plan.capacity.active.used, 0);
    assert_eq!(baseline_plan.capacity.manual, 8);
    assert_eq!(baseline_plan.capacity.open.used, 0);
    assert_eq!(
        baseline_plan
            .capacity
            .repositories
            .get(&RepositoryId::parse("acme-corp/service")?)
            .ok_or("service cap")?
            .used,
        0
    );
    assert!(
        !baseline_plan
            .capacity
            .repositories
            .contains_key(&RepositoryId::parse("other-org/other-repo")?)
    );
    assert_eq!(
        baseline_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme-corp/service#1")
            .ok_or("issue 1")?
            .reason,
        Reason::ActiveSession
    );
    assert_eq!(
        baseline_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme-corp/service#2")
            .ok_or("issue 2")?
            .reason,
        Reason::Selected
    );
    let second_pass = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &h.policies,
    )?;
    assert_eq!(second_pass.sent_decisions.len(), 1);
    assert_eq!(dispatcher.calls.get(), 1);
    let second_plan = second_pass.plan.ok_or("second plan")?;
    assert_eq!(second_plan.capacity.active.used, 0);
    assert_eq!(second_plan.capacity.manual, 8);
    Ok(())
}

#[test]
fn run_counts_supervisor_unknown_and_blocked_sessions_as_active() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let herdr = agents()?;
    h.pass(
        0,
        &source,
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    for id in 0..3 {
        bind_execution(&h.store, &format!("other/repo#{id}"), &format!("term-{id}"))?;
    }
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &herdr,
        &[&source],
        &Quota,
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
        &h.policies,
    )?;
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 3);
    assert_eq!(plan.capacity.manual, 0);
    assert!(
        plan.items
            .iter()
            .all(|item| item.reason == Reason::ActiveCapacity)
    );
    assert_eq!(dispatcher.calls.get(), 0);
    Ok(())
}

#[test]
fn repository_capacity_tracks_live_agent_repository_and_releases_when_closed()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = agent_supervisor_runtime::run::DisabledWakeupDispatcher;
    let herdr = Herdr(serde_json::from_value(json!({
        "schema_version":1,"herdr_version":"0.9.5","protocol":22,
        "counters":{"workspaces":1,"tabs":1,"panes":1,"agents":1,"idle":0,"working":1,"blocked":0,"done":0,"unknown":0},
        "agents":[{"terminal_id":"managed-terminal","workspace_id":"workspace","tab_id":"tab","pane_id":"pane","agent":"codex","status":"working","focused":false,"revision":1,"state_change_seq":1,"completion_seq":null,"issue_key":null,"repository":"acme-corp/service"}],"active_issue_sessions":[]
    }))?);
    h.pass(0, &source, &dispatcher)?;
    bind_execution(&h.store, "acme-corp/service#99", "managed-terminal")?;
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &h.policies,
    )?;
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.manual, 0);
    assert_eq!(
        plan.capacity
            .repositories
            .get(&RepositoryId::parse("acme-corp/service")?)
            .ok_or("repository")?
            .used,
        1
    );
    assert_eq!(
        plan.items.first().ok_or("candidate")?.reason,
        Reason::RepositoryCapacity
    );
    let plan = h.pass(4, &source, &dispatcher)?.plan.ok_or("plan")?;
    assert_eq!(
        plan.capacity
            .repositories
            .get(&RepositoryId::parse("acme-corp/service")?)
            .ok_or("repository")?
            .used,
        0
    );
    assert_eq!(
        plan.items.first().ok_or("candidate")?.reason,
        Reason::Selected
    );
    Ok(())
}

struct Linear;
impl AdapterSource for Linear {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }
    fn collect(
        &self,
        _previous: Option<&agent_supervisor_domain::ApiConsumption>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let conn = |nodes| json!({"nodes":nodes,"pageInfo":{"hasNextPage":false}});
        agent_supervisor_collect::linear::parse_response(&json!({"data":{"issues":conn(json!([{
            "id":"linear-1", "identifier":"ACME-1", "title":"Expose the result", "state":{"type":"unstarted"},
            "createdAt":"2026-12-14T14:00:00Z", "updatedAt":"2026-12-15T14:00:00Z", "priority":3,
            "description":"Expose a result and run the regression.",
            "creator":{"id":"acme-user"}, "assignee":{"id":"acme-user"}, "labels":conn(json!([])), "comments":conn(json!([]))
        }]))}}).to_string(), now).map_err(RunError::Linear)
    }
}

#[test]
fn run_retains_linear_for_arbitration_and_resolves_only_one_target() -> Result<(), Box<dyn Error>> {
    let mut h = Harness::new()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    for (minute, targets, expected) in [
        (0, vec![], Reason::NeedsTriage),
        (
            2,
            vec!["acme-corp/service", "acme-corp/web"],
            Reason::NeedsTriage,
        ),
        (4, vec!["acme-corp/service"], Reason::Selected),
    ] {
        h.policies.planning.linear_targets.insert(
            "ACME-1".into(),
            targets
                .into_iter()
                .map(RepositoryId::parse)
                .collect::<Result<_, _>>()?,
        );
        let report = run_pass_with_planning(
            &h.store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))?,
            &EmptyHerdr,
            &[&Linear],
            &Quota,
            &dispatcher,
            &h.policies,
        )?;
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(plan.items.len(), 1);
        let item = plan.items.first().ok_or("Linear item")?;
        assert_eq!(item.reason, expected);
        assert_eq!(
            item.candidate.kind,
            agent_supervisor_planning::CandidateKind::LinearIssue
        );
    }
    assert_eq!(dispatcher.calls.get(), 0);
    Ok(())
}

#[test]
fn ticket_queue_age_uses_the_durable_enqueue_time() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    h.pass(0, &source, &dispatcher)?;
    let result = h.pass(2, &source, &dispatcher)?;
    let plan = result.plan.ok_or("plan")?;
    assert_eq!(
        plan.items.first().ok_or("item")?.candidate.queued_at,
        Timestamp::parse("2026-12-15T14:00:00Z")?
    );
    Ok(())
}

#[test]
fn assigned_github_issues_start_with_any_body_structure() -> Result<(), Box<dyn Error>> {
    for body in [
        "## Goal\nExpose a result\n## Acceptance criteria\nThe regression passes",
        "Expose a result and run the regression.",
        "",
    ] {
        let h = Harness::new()?;
        let source = Source::new();
        source.edit("body", json!(body))?;
        let dispatcher = Dispatcher {
            store: &h.store,
            calls: Cell::new(0),
            outcome: Some(WakeupOutcome::Sent),
        };
        let report = h.pass(0, &source, &dispatcher)?;
        assert_eq!(
            report
                .plan
                .ok_or("plan")?
                .items
                .first()
                .ok_or("candidate")?
                .reason,
            Reason::Selected
        );
        let report = h.pass(2, &source, &dispatcher)?;
        assert_eq!(report.sent_decisions.len(), 1);
        assert_eq!(dispatcher.calls.get(), 1);
    }
    Ok(())
}
