use super::{collect, collect_with_build};
use crate::plan::{Plan, PlanInput, PlanPolicy, PlanSnapshot, PlannedItem};
use agent_supervisor_domain::{EventId, NonEmptyText, RepositoryId, Timestamp};
use agent_supervisor_planning::{CapacityCounters, Reason};
use agent_supervisor_process::herdr::{AgentStatus, HerdrId, HerdrSnapshot};
use agent_supervisor_store::{
    incidents::{Evidence, Observation, Receipt},
    planning::PlanState,
    store::{DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode},
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn context(
    reason: Reason,
) -> Result<(MachineState, HerdrSnapshot, Plan, Timestamp), Box<dyn std::error::Error>> {
    let now = Timestamp::parse("2026-01-01T00:00:00Z")?;
    let snapshot: HerdrSnapshot = serde_json::from_value(json!({
        "schema_version":1,"herdr_version":"0.9.5","protocol":22,
        "counters":{"workspaces":1,"tabs":1,"panes":1,"agents":1,"idle":0,"working":1,"blocked":0,"done":0,"unknown":0},
        "agents":[{"terminal_id":"work-bot","workspace_id":"w1","tab_id":"w1:t1","pane_id":"w1:p1","agent":"codex","status":"working","focused":false,"revision":1,"state_change_seq":1,"completion_seq":null,"issue_key":"acme-corp/harness#7"}]
    }))?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        DecisionId::parse("stall")?,
        DecisionKind::parse("declared_blocked")?,
        vec![EventId::Herdr {
            terminal_id: HerdrId::parse("work-bot")?,
            status: AgentStatus::Working,
            state_change_seq: 1,
        }],
        NonEmptyText::parse("No progress")?,
        now.clone(),
    )?)?;
    let candidate = serde_json::from_value(json!({
        "id":"stall","work_id":"acme-corp/harness#7","repository":"acme-corp/harness","kind":"resume","issue":false,"resume_authorized":true,"queued_at":now,"author":null,"assignees":[],"labels":[],"open":true,"linked_pr":false,"active_session":true,"metadata_complete":true,"dependencies":[],"available":true
    }))?;
    let plan = Plan {
        items: vec![PlannedItem {
            profile: None,
            skipped_profiles: Vec::new(),
            next_retry_at: None,
            provider_pool: None,
            candidate,
            reason,
            explanation: "Neutral scheduling fixture".into(),
        }],
        capacity: CapacityCounters::default(),
        new_starts_per_pass: crate::plan::ResolvedCap::default(),
        input: Some(PlanInput {
            snapshot: PlanSnapshot {
                profile_routes: std::collections::BTreeMap::new(),
                unresolved_workflow_events: std::collections::BTreeMap::new(),
                non_launching_steps: std::collections::BTreeMap::new(),
                candidates: vec![],
                workload: vec![],
                quota_used_percent: Some(20.0),
                default_provider_pool: None,
            },
            policy: PlanPolicy::default(),
            state: PlanState::default(),
            evaluated_at: now.clone(),
            new_starts_per_pass_origin: None,
        }),
    };
    Ok((state, snapshot, plan, now))
}

#[test]
fn no_progress_detection_excludes_real_ci_review_and_quota_plan_waits() -> TestResult {
    for reason in [
        Reason::Selected,
        Reason::WaitingForCi,
        Reason::ReviewNotRequested,
        Reason::QuotaUnknown,
        Reason::QuotaExceeded,
    ] {
        let (mut state, snapshot, plan, now) = context(reason)?;
        collect(&mut state, &snapshot, &now, &plan)?;
        assert_eq!(
            state.planning().incidents.incidents.len(),
            usize::from(reason == Reason::Selected)
        );
        state = serde_json::from_str(&serde_json::to_string(&state)?)?;
        collect(&mut state, &snapshot, &now, &plan)?;
        assert_eq!(
            state.planning().incidents.incidents.len(),
            usize::from(reason == Reason::Selected)
        );
    }
    let (mut state, snapshot, mut plan, now) = context(Reason::Selected)?;
    plan.input
        .as_mut()
        .ok_or("input")?
        .snapshot
        .quota_used_percent = None;
    collect(&mut state, &snapshot, &now, &plan)?;
    assert!(state.planning().incidents.incidents.is_empty());
    Ok(())
}

#[test]
fn observed_work_on_a_published_incident_is_bound_to_the_original_without_cascading() -> TestResult
{
    let (mut state, snapshot, plan, now) = context(Reason::Selected)?;
    state.planning_mut().incidents.observe(
        &[Observation {
            task: "acme-corp/service#42".into(),
            epoch: "1".into(),
            source: Some(RepositoryId::parse("acme-corp/service")?),
            step: "implement".into(),
            harness_version: "0.3.0".into(),
            harness_build_id: None,
            attempts: 1,
            blocked: true,
            wait: None,
            evidence: Evidence::StartUnverified,
        }],
        &now,
    )?;
    let original = state
        .planning()
        .incidents
        .incidents
        .keys()
        .next()
        .ok_or("original")?
        .clone();
    let incident = state
        .planning_mut()
        .incidents
        .incidents
        .get_mut(&original)
        .ok_or("original")?;
    incident.receipt = Some(Receipt {
        issue: 7,
        revision: "1".into(),
    });
    incident.target = Some(RepositoryId::parse("acme-corp/harness")?);
    collect(&mut state, &snapshot, &now, &plan)?;
    assert_eq!(
        state
            .planning()
            .incidents
            .fix_work
            .get("acme-corp/harness#7"),
        Some(&original)
    );
    assert!(
        state
            .planning()
            .incidents
            .incidents
            .values()
            .any(|incident| incident.parent.as_ref() == Some(&original)
                && incident.evidence == Evidence::FixBlocked)
    );
    Ok(())
}

#[test]
fn collect_records_optional_build_id_separately_for_same_package_version() -> TestResult {
    let (mut state, snapshot, plan, now) = context(Reason::Selected)?;
    collect_with_build(&mut state, &snapshot, &now, &plan, "0.5.0", Some("e077986"))?;
    let later = Timestamp::parse("2026-01-01T00:01:00Z")?;
    collect_with_build(
        &mut state,
        &snapshot,
        &later,
        &plan,
        "0.5.0",
        Some("2cda288"),
    )?;
    let even_later = Timestamp::parse("2026-01-01T00:02:00Z")?;
    collect_with_build(&mut state, &snapshot, &even_later, &plan, "0.5.0", None)?;

    let incidents = &state.planning().incidents;
    assert_eq!(incidents.incidents.len(), 3);
    let metrics = incidents.metrics();
    assert_eq!(metrics.by_version.len(), 1);
    let release = metrics.by_version.get("0.5.0").ok_or("release metrics")?;
    assert_eq!(release.occurrences, 3);
    assert_eq!(release.tasks, 1);

    assert_eq!(metrics.by_build.len(), 3);
    assert!(
        metrics
            .by_build
            .iter()
            .any(|entry| entry.version == "0.5.0" && entry.build_id.as_deref() == Some("e077986"))
    );
    assert!(
        metrics
            .by_build
            .iter()
            .any(|entry| entry.version == "0.5.0" && entry.build_id.as_deref() == Some("2cda288"))
    );
    assert!(
        metrics
            .by_build
            .iter()
            .any(|entry| entry.version == "0.5.0" && entry.build_id.is_none())
    );
    Ok(())
}

fn seed_unverified_execution(
    state: &mut MachineState,
    num: &str,
    work: &str,
    terminal: &str,
    origin_id: &str,
    alert_id: &str,
    at: &Timestamp,
) -> TestResult {
    use agent_supervisor_domain::{ExternalId, TicketState, Tracker};
    use agent_supervisor_store::planning::Execution;

    let event = EventId::Ticket {
        tracker: Tracker::GithubIssues,
        ticket_id: ExternalId::parse(format!("item-{num}"))?,
        state: TicketState::parse("open")?,
        updated_at: at.clone(),
    };
    state.insert_pending_decision(DecisionRecord::new_pending(
        DecisionId::parse(origin_id)?,
        DecisionKind::parse("issue_start")?,
        vec![event.clone()],
        NonEmptyText::parse("Start work")?,
        at.clone(),
    )?)?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        DecisionId::parse(alert_id)?,
        DecisionKind::parse("dispatch_start_unverified")?,
        vec![event],
        NonEmptyText::parse("Unverified start")?,
        at.clone(),
    )?)?;
    state.planning_mut().executions.insert(
        work.to_owned(),
        Execution {
            profile: None,
            decision_id: origin_id.to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: terminal.to_owned(),
            before_seq: 1,
            before_completion: None,
            submitted: true,
            verified: false,
            expects_pr: true,
            completion: None,
        },
    );
    Ok(())
}

#[test]
fn late_start_on_one_execution_resolves_only_that_tasks_unverified_start_incident() -> TestResult {
    let t0 = Timestamp::parse("2026-01-01T00:00:00Z")?;
    let t1 = Timestamp::parse("2026-01-01T00:02:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    seed_unverified_execution(
        &mut state,
        "1",
        "acme-corp/service#1",
        "term-1",
        "launch-1",
        "alert-1",
        &t0,
    )?;
    seed_unverified_execution(
        &mut state,
        "2",
        "acme-corp/service#2",
        "term-2",
        "launch-2",
        "alert-2",
        &t0,
    )?;

    let idle_snapshot: HerdrSnapshot = serde_json::from_value(json!({
        "schema_version":1,"herdr_version":"0.9.5","protocol":22,
        "counters":{"workspaces":2,"tabs":2,"panes":2,"agents":2,"idle":2,"working":0,"blocked":0,"done":0,"unknown":0},
        "agents":[
            {"terminal_id":"term-1","workspace_id":"w1","tab_id":"w1:t1","pane_id":"w1:p1","agent":"codex","status":"idle","focused":false,"revision":1,"state_change_seq":1,"completion_seq":null,"issue_key":"acme-corp/service#1"},
            {"terminal_id":"term-2","workspace_id":"w2","tab_id":"w2:t1","pane_id":"w2:p1","agent":"codex","status":"idle","focused":false,"revision":1,"state_change_seq":1,"completion_seq":null,"issue_key":"acme-corp/service#2"}
        ]
    }))?;
    let empty_plan = Plan {
        items: vec![],
        capacity: CapacityCounters::default(),
        new_starts_per_pass: crate::plan::ResolvedCap::default(),
        input: None,
    };
    collect(&mut state, &idle_snapshot, &t0, &empty_plan)?;
    assert_eq!(state.planning().incidents.active.len(), 2);

    state
        .planning_mut()
        .executions
        .get_mut("acme-corp/service#1")
        .ok_or("exec 1")?
        .verified = true;
    state.mark_decision_obsolete(
        &DecisionId::parse("alert-1")?,
        t1.clone(),
        NonEmptyText::parse("Agent start verified")?,
    )?;
    let partial_start_snapshot: HerdrSnapshot = serde_json::from_value(json!({
        "schema_version":1,"herdr_version":"0.9.5","protocol":22,
        "counters":{"workspaces":2,"tabs":2,"panes":2,"agents":2,"idle":1,"working":1,"blocked":0,"done":0,"unknown":0},
        "agents":[
            {"terminal_id":"term-1","workspace_id":"w1","tab_id":"w1:t1","pane_id":"w1:p1","agent":"codex","status":"working","focused":false,"revision":1,"state_change_seq":2,"completion_seq":null,"issue_key":"acme-corp/service#1"},
            {"terminal_id":"term-2","workspace_id":"w2","tab_id":"w2:t1","pane_id":"w2:p1","agent":"codex","status":"idle","focused":false,"revision":1,"state_change_seq":1,"completion_seq":null,"issue_key":"acme-corp/service#2"}
        ]
    }))?;
    collect(&mut state, &partial_start_snapshot, &t1, &empty_plan)?;

    let incidents = &state.planning().incidents;
    assert_eq!(incidents.active.len(), 1);
    assert!(!incidents.active.contains_key("acme-corp/service#1"));
    assert!(incidents.active.contains_key("acme-corp/service#2"));
    assert_eq!(incidents.incidents.len(), 2);
    assert!(incidents.incidents.values().any(|incident| {
        incident.task == "acme-corp/service#1"
            && incident.resolved
            && incident.evidence == Evidence::StartUnverified
    }));
    assert!(incidents.incidents.values().any(|incident| {
        incident.task == "acme-corp/service#2"
            && !incident.resolved
            && incident.evidence == Evidence::StartUnverified
    }));
    Ok(())
}
