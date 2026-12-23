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

#[test]
fn run_counts_manual_unknown_and_blocked_sessions_as_active() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let herdr = agents()?;
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &h.policies,
    )?;
    assert!(
        report
            .plan
            .ok_or("plan")?
            .items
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
    let dispatcher = agent_supervisor::run::DisabledWakeupDispatcher;
    let herdr = Herdr(serde_json::from_value(json!({
        "schema_version":1,"herdr_version":"0.9.5","protocol":22,
        "counters":{"workspaces":1,"tabs":1,"panes":1,"agents":1,"idle":0,"working":1,"blocked":0,"done":0,"unknown":0},
        "agents":[{"terminal_id":"manual-terminal","workspace_id":"workspace","tab_id":"tab","pane_id":"pane","agent":"codex","status":"working","focused":false,"revision":1,"state_change_seq":1,"completion_seq":null,"issue_key":null,"repository":"acme-corp/service"}],"active_issue_sessions":[]
    }))?);
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &h.policies,
    )?;
    let plan = report.plan.ok_or("plan")?;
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
    let plan = h.pass(2, &source, &dispatcher)?.plan.ok_or("plan")?;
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
        _previous: Option<&agent_supervisor::state::ApiConsumption>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let conn = |nodes| json!({"nodes":nodes,"pageInfo":{"hasNextPage":false}});
        agent_supervisor::linear::parse_response(&json!({"data":{"issues":conn(json!([{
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
            agent_supervisor::plan::CandidateKind::LinearIssue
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
