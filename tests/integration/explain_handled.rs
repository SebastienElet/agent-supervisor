use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    num::NonZeroU64,
    path::PathBuf,
    process::Command,
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, EventId,
    ExternalId, Forge, HerdrId, NonEmptyText, PullRequest, RepositoryId, SCHEMA_VERSION,
    SchedulingMetadata, TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCounters, HandledGuard, Priority, Readiness,
    RepositoryPolicy, RepositoryRule, StepTrigger,
};
use agent_supervisor_runtime::{
    control,
    observations::Observations,
    plan::{Plan, PlanInput, PlanPolicy, PlanSnapshot},
    projection::Source,
};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    planning::{PlanState, PostMergeValidation},
    store::{
        DecisionId, DecisionKind, DecisionRecord, HumanDecisionContext, MachineState, RunMode,
        StateStore,
    },
};
use serde_json::{Value, json};

use crate::temp::TempDir;

fn ts(value: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(value)?)
}

fn repo() -> Result<RepositoryId, Box<dyn Error>> {
    Ok(RepositoryId::parse("acme/service")?)
}

fn base_ticket(at: &str) -> Result<agent_supervisor_domain::Ticket, Box<dyn Error>> {
    Ok(agent_supervisor_domain::Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse("7")?,
        key: TicketKey::parse("acme/service#7")?,
        title: NonEmptyText::parse("Fix silent HANDLED")?,
        state: TicketState::parse("open")?,
        coordinator: None,
        has_open_pull_request: false,
        updated_at: ts(at)?,
        comments: Vec::new(),
        scheduling: SchedulingMetadata::default(),
    })?)
}

fn base_candidate(at: &str) -> Result<Candidate, Box<dyn Error>> {
    Ok(Candidate {
        id: "issue:acme/service#7".to_owned(),
        work_id: "acme/service#7".to_owned(),
        repository: Some(repo()?),
        human_request: None,
        trigger: StepTrigger::IssueStart,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: ts(at)?,
        author: Some("work-bot".to_owned()),
        assignees: vec!["work-bot".to_owned()],
        labels: Vec::new(),
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    })
}

fn base_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        repo()?,
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    Ok(policy)
}

fn merged_pr(at: &str) -> Result<PullRequest, Box<dyn Error>> {
    Ok(serde_json::from_value(json!({
        "forge": "github",
        "repository": "acme/service",
        "number": 9,
        "title": "Fix silent HANDLED (#7)",
        "state": "merged",
        "is_draft": false,
        "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "source_branch": "issue-7-fix",
        "destination_branch": "main",
        "author": "work-bot",
        "updated_at": at,
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": [],
        "requested_reviewers": []
    }))?)
}

fn seed_state(
    label: &str,
    at: &str,
    configure: impl FnOnce(&mut MachineState, &mut PlanState) -> Result<(), Box<dyn Error>>,
) -> Result<(TempDir, PathBuf), Box<dyn Error>> {
    let root = TempDir::new(&format!("explain-handled-{label}"))?;
    let state_dir = root.path().join("state");
    let store = StateStore::new(state_dir.clone(), RunMode::Live);
    let ticket = base_ticket(at)?;
    let mut state = MachineState::empty(RunMode::Live, ts(at)?);
    state.upsert_adapter(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts(at)?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests: Vec::new(),
        tickets: vec![ticket],
        partial_errors: Vec::new(),
    })?);
    let mut stored_plan_state = PlanState::default();
    configure(&mut state, &mut stored_plan_state)?;
    let lock = match store.try_acquire_run_lock()? {
        agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) => lock,
        agent_supervisor_store::store::RunLockAcquisition::Busy => return Err("busy".into()),
    };
    lock.save_state(&state)?;
    let observations = Observations {
        state_updated_at: Some(ts(at)?),
        adapters: state.adapters().values().cloned().collect(),
        plan: Some(Plan {
            items: Vec::new(),
            capacity: CapacityCounters::default(),
            input: Some(PlanInput {
                snapshot: PlanSnapshot {
                    candidates: vec![base_candidate(at)?],
                    workload: Vec::new(),
                    quota_used_percent: None,
                    default_provider_pool: None,
                    profile_routes: BTreeMap::new(),
                    unresolved_workflow_events: BTreeMap::new(),
                    non_launching_steps: BTreeMap::new(),
                    review_yield_details: BTreeMap::new(),
                },
                policy: base_policy()?,
                state: stored_plan_state,
                evaluated_at: ts(at)?,
            }),
        }),
        ..Observations::default()
    };
    lock.save_observations(&observations)?;
    lock.release()?;
    Ok((root, state_dir))
}

fn run_explain_items(state_dir: &std::path::Path, at: &str) -> Result<Vec<Value>, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "explain",
            "--state-dir",
            state_dir.to_str().ok_or("state dir utf8")?,
            "--at",
            at,
            "--json",
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "explain failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let parsed: Value = serde_json::from_slice(&output.stdout)?;
    parsed
        .pointer("/plan/items")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| "missing plan items in explain --json".into())
}

fn run_explain_json(state_dir: &std::path::Path, at: &str) -> Result<Value, Box<dyn Error>> {
    run_explain_items(state_dir, at)?
        .into_iter()
        .next()
        .ok_or_else(|| "missing plan item in explain --json".into())
}

fn cleanup_record(closed: bool) -> Result<SessionCleanup, Box<dyn Error>> {
    let mut record = SessionCleanup::new(
        "acme/service#7".to_owned(),
        Some(WorkspaceLaunch {
            workspace: HerdrId::parse("w1")?,
            root_pane: HerdrId::parse("p1")?,
            checkout: PathBuf::from("/tmp/acme-service-7"),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            legacy_agent_name: None,
            repository: repo()?,
            forge: Forge::Github,
            branch: "issue-7-fix".to_owned(),
        }),
    );
    record.request = Some(CloseRequest {
        reason: "finished_without_pr".to_owned(),
        merged_pull_request: None,
        repo_root: None,
        branch: None,
    });
    record.closed = closed;
    Ok(record)
}

fn insert_decision(
    state: &mut MachineState,
    id: &str,
    kind: &str,
    event: &EventId,
    reason: &str,
    at: &str,
) -> Result<DecisionId, Box<dyn Error>> {
    let id = DecisionId::parse(id)?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse(kind)?,
        vec![event.clone()],
        NonEmptyText::parse(reason)?,
        ts(at)?,
    )?)?;
    Ok(id)
}

fn seed_finished_without_pr(
    event: &EventId,
    at: &str,
    state: &mut MachineState,
    stored: &mut PlanState,
) -> Result<(), Box<dyn Error>> {
    let id = insert_decision(
        state,
        "finished-without-pr-1",
        "finished_without_pr",
        event,
        "Agent stopped before publishing a PR",
        at,
    )?;
    state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("acme/service#7")?,
            question: None,
            explicit: false,
        },
    )?;
    state
        .planning_mut()
        .session_cleanups
        .insert("term-1".to_owned(), cleanup_record(true)?);
    stored
        .handled_events
        .insert("issue:acme/service#7".to_owned());
    Ok(())
}

fn seed_merged_pr(
    event: &EventId,
    at: &str,
    state: &mut MachineState,
) -> Result<(), Box<dyn Error>> {
    let id = insert_decision(
        state,
        "issue-start-merged",
        "issue_start",
        event,
        "Started",
        at,
    )?;
    state.mark_direct_decision_completed(
        &id,
        ts(at)?,
        NonEmptyText::parse("Workflow step completed")?,
    )?;
    state.upsert_adapter(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts(at)?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests: vec![merged_pr(at)?],
        tickets: vec![base_ticket(at)?],
        partial_errors: Vec::new(),
    })?);
    Ok(())
}

fn seed_guard(
    guard: HandledGuard,
    event: &EventId,
    at: &str,
    state: &mut MachineState,
    stored: &mut PlanState,
) -> Result<(), Box<dyn Error>> {
    match guard {
        HandledGuard::FinishedWithoutPr => seed_finished_without_pr(event, at, state, stored)?,
        HandledGuard::AwaitingHuman => {
            let id = insert_decision(
                state,
                "issue-start-awaiting",
                "issue_start",
                event,
                "Needs human review",
                at,
            )?;
            state.await_decision_human(&id, ts(at)?, NonEmptyText::parse("Awaiting operator")?)?;
        }
        HandledGuard::DecisionSent => {
            let id = insert_decision(state, "issue-start-sent", "issue_start", event, "Sent", at)?;
            state.mark_decision_sent(&id, ts(at)?)?;
        }
        HandledGuard::DecisionClaimed => {
            let id = insert_decision(
                state,
                "issue-start-claimed",
                "issue_start",
                event,
                "Claimed",
                at,
            )?;
            state.mark_decision_sent(&id, ts(at)?)?;
            state.mark_decision_claimed(&id, NonZeroU64::new(1).ok_or("claim")?, ts(at)?)?;
        }
        HandledGuard::PostMergeValidation => {
            let id = insert_decision(
                state,
                "post-merge-1",
                "post_merge_validation",
                event,
                "Post-merge validation",
                at,
            )?;
            state.mark_direct_decision_completed(
                &id,
                ts(at)?,
                NonEmptyText::parse("Workflow step completed")?,
            )?;
            state.planning_mut().post_merge_validations.insert(
                "acme/service#7".to_owned(),
                PostMergeValidation {
                    episode: 1,
                    active: true,
                    decision_id: Some(id),
                },
            );
        }
        HandledGuard::MergedPr => seed_merged_pr(event, at, state)?,
        HandledGuard::PersistedEvent => {
            state
                .planning_mut()
                .handled_events
                .insert("issue:acme/service#7".to_owned());
        }
        HandledGuard::StoredPlan => {
            stored
                .handled_events
                .insert("issue:acme/service#7".to_owned());
        }
    }
    Ok(())
}

#[test]
fn explain_json_names_every_handled_guard_distinctly() -> Result<(), Box<dyn Error>> {
    let at = "2026-12-16T11:00:00Z";
    let event: EventId = base_ticket(at)?.event_id();
    let guards = [
        HandledGuard::FinishedWithoutPr,
        HandledGuard::AwaitingHuman,
        HandledGuard::DecisionSent,
        HandledGuard::DecisionClaimed,
        HandledGuard::PostMergeValidation,
        HandledGuard::MergedPr,
        HandledGuard::PersistedEvent,
        HandledGuard::StoredPlan,
    ];

    let mut seen_explanations = BTreeSet::new();
    for expected_guard in guards {
        let label = expected_guard.as_str();
        let (_root, state_dir) = seed_state(label, at, |state, stored| {
            seed_guard(expected_guard, &event, at, state, stored)
        })?;
        let item = run_explain_json(&state_dir, at)?;
        assert_eq!(
            item.get("reason").and_then(Value::as_str),
            Some("HANDLED"),
            "{label}"
        );
        assert_eq!(
            item.get("handled_guard").and_then(Value::as_str),
            Some(label),
            "{label}: {item}"
        );
        let expected_explanation = format!("EXCLUDED HANDLED {label}");
        let actual_explanation = item
            .get("explanation")
            .and_then(Value::as_str)
            .ok_or("explanation")?;
        assert_eq!(actual_explanation, expected_explanation, "{label}");
        assert!(
            seen_explanations.insert(actual_explanation.to_owned()),
            "duplicate explanation for {label}"
        );
    }
    Ok(())
}

fn candidate_with_id(id: &str, work_id: &str, at: &str) -> Result<Candidate, Box<dyn Error>> {
    let mut candidate = base_candidate(at)?;
    id.clone_into(&mut candidate.id);
    work_id.clone_into(&mut candidate.work_id);
    Ok(candidate)
}

fn find_item<'a>(items: &'a [Value], candidate_id: &str) -> Result<&'a Value, Box<dyn Error>> {
    items
        .iter()
        .find(|item| item.pointer("/candidate/id").and_then(Value::as_str) == Some(candidate_id))
        .ok_or_else(|| format!("missing item {candidate_id}").into())
}

fn make_ticket_for(
    tracker: Tracker,
    id: &str,
    key: &str,
    title: &str,
    at: &str,
) -> Result<agent_supervisor_domain::Ticket, Box<dyn Error>> {
    Ok(agent_supervisor_domain::Ticket::new(TicketInput {
        tracker,
        id: ExternalId::parse(id)?,
        key: TicketKey::parse(key)?,
        title: NonEmptyText::parse(title)?,
        state: TicketState::parse("open")?,
        coordinator: None,
        has_open_pull_request: false,
        updated_at: ts(at)?,
        comments: Vec::new(),
        scheduling: SchedulingMetadata::default(),
    })?)
}

fn save_state_and_observations(
    store: &StateStore,
    state: &MachineState,
    observations: &Observations,
) -> Result<(), Box<dyn Error>> {
    let lock = match store.try_acquire_run_lock()? {
        agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) => lock,
        agent_supervisor_store::store::RunLockAcquisition::Busy => return Err("busy".into()),
    };
    lock.save_state(state)?;
    lock.save_observations(observations)?;
    lock.release()?;
    Ok(())
}

fn plan_with_candidates(candidates: Vec<Candidate>, at: &str) -> Result<Plan, Box<dyn Error>> {
    Ok(Plan {
        items: Vec::new(),
        capacity: CapacityCounters::default(),
        input: Some(PlanInput {
            snapshot: PlanSnapshot {
                candidates,
                workload: Vec::new(),
                quota_used_percent: None,
                default_provider_pool: None,
                profile_routes: BTreeMap::new(),
                unresolved_workflow_events: BTreeMap::new(),
                non_launching_steps: BTreeMap::new(),
                review_yield_details: BTreeMap::new(),
            },
            policy: base_policy()?,
            state: PlanState::default(),
            evaluated_at: ts(at)?,
        }),
    })
}

#[test]
fn explain_json_drops_stale_finished_without_pr_guard_when_ticket_revision_advances()
-> Result<(), Box<dyn Error>> {
    let t1 = "2026-12-16T11:00:00Z";
    let t2 = "2026-12-16T12:00:00Z";
    let stale_event = base_ticket(t1)?.event_id();
    let (_root_open, open_dir) = seed_state("stale-finished-without-pr", t2, |state, stored| {
        seed_finished_without_pr(&stale_event, t1, state, stored)?;
        stored.handled_events.clear();
        Ok(())
    })?;

    let item = run_explain_json(&open_dir, t2)?;
    assert_eq!(
        item.get("reason").and_then(Value::as_str),
        Some("QUOTA_UNKNOWN")
    );
    assert_eq!(item.get("handled_guard").and_then(Value::as_str), None);

    let (_root_stored, stored_dir) =
        seed_state("stale-finished-without-pr-stored", t2, |state, stored| {
            seed_finished_without_pr(&stale_event, t1, state, stored)
        })?;
    let stored_item = run_explain_json(&stored_dir, t2)?;
    assert_eq!(
        stored_item.get("reason").and_then(Value::as_str),
        Some("HANDLED")
    );
    assert_eq!(
        stored_item.get("handled_guard").and_then(Value::as_str),
        Some("stored_plan")
    );
    Ok(())
}

#[test]
fn explain_json_preserves_stored_plan_lowest_precedence_and_selection_over_post_merge()
-> Result<(), Box<dyn Error>> {
    let at = "2026-12-16T11:00:00Z";
    let event = base_ticket(at)?.event_id();

    let (_root_stored, stored_dir) = seed_state("stored-plan-lowest", at, |state, stored| {
        seed_guard(HandledGuard::AwaitingHuman, &event, at, state, stored)?;
        stored
            .handled_events
            .insert("issue:acme/service#7".to_owned());
        Ok(())
    })?;
    let stored_item = run_explain_json(&stored_dir, at)?;
    assert_eq!(
        stored_item.get("handled_guard").and_then(Value::as_str),
        Some("awaiting_human")
    );

    let (_root_sel, sel_dir) = seed_state("selection-over-post-merge", at, |state, stored| {
        let issue_id = insert_decision(state, "issue-start-1", "issue_start", &event, "Done", at)?;
        state.mark_direct_decision_completed(
            &issue_id,
            ts(at)?,
            NonEmptyText::parse("Completed")?,
        )?;
        seed_guard(HandledGuard::PostMergeValidation, &event, at, state, stored)?;
        stored
            .handled_events
            .insert("issue:acme/service#7".to_owned());
        Ok(())
    })?;
    let sel_item = run_explain_json(&sel_dir, at)?;
    assert_eq!(
        sel_item.get("reason").and_then(Value::as_str),
        Some("HANDLED")
    );
    assert_eq!(
        sel_item.get("handled_guard").and_then(Value::as_str),
        Some("persisted_event")
    );
    Ok(())
}

#[test]
fn explain_json_keeps_saved_decision_sources_authoritative_on_mixed_availability()
-> Result<(), Box<dyn Error>> {
    let at = "2026-12-16T11:00:00Z";
    let root = TempDir::new("explain-handled-saved-sources")?;
    let state_dir = root.path().join("state");
    let store = StateStore::new(state_dir.clone(), RunMode::Live);

    let renamed_linear = make_ticket_for(
        Tracker::Linear,
        "lin-1",
        "ENG-10-RENAMED",
        "Renamed Linear issue",
        at,
    )?;
    let vanished_gitlab = make_ticket_for(
        Tracker::GitlabIssues,
        "42",
        "acme/service#42",
        "Vanished GitLab issue",
        at,
    )?;

    let mut state = MachineState::empty(RunMode::Live, ts(at)?);
    state.upsert_adapter(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: ts(at)?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests: Vec::new(),
        tickets: vec![renamed_linear.clone()],
        partial_errors: Vec::new(),
    })?);

    let decision_id = DecisionId::parse("multi-ticket-awaiting")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![renamed_linear.event_id(), vanished_gitlab.event_id()],
        NonEmptyText::parse("Multi-ticket work")?,
        ts(at)?,
    )?)?;
    state.await_decision_human(
        &decision_id,
        ts(at)?,
        NonEmptyText::parse("Awaiting review")?,
    )?;

    let saved_sources = BTreeMap::from([(
        decision_id.to_string(),
        vec![
            Source {
                reference: "linear:ENG-10".to_owned(),
                repository: None,
                url: Some("https://linear.app/issue/ENG-10".to_owned()),
            },
            Source {
                reference: "gitlab_issues:acme/service#42".to_owned(),
                repository: Some("acme/service".to_owned()),
                url: Some("https://gitlab.com/acme/service/-/issues/42".to_owned()),
            },
        ],
    )]);

    let observations = Observations {
        state_updated_at: Some(ts(at)?),
        adapters: state.adapters().values().cloned().collect(),
        sources: saved_sources,
        plan: Some(plan_with_candidates(
            vec![
                candidate_with_id("issue:ENG-10", "ENG-10", at)?,
                candidate_with_id("issue:acme/service#42", "acme/service#42", at)?,
                candidate_with_id("issue:ENG-10-RENAMED", "ENG-10-RENAMED", at)?,
            ],
            at,
        )?),
        ..Observations::default()
    };
    save_state_and_observations(&store, &state, &observations)?;

    let items = run_explain_items(&state_dir, at)?;
    for saved_id in ["issue:ENG-10", "issue:acme/service#42"] {
        let item = find_item(&items, saved_id)?;
        assert_eq!(item.get("reason").and_then(Value::as_str), Some("HANDLED"));
        assert_eq!(
            item.get("handled_guard").and_then(Value::as_str),
            Some("awaiting_human")
        );
    }
    let live_renamed = find_item(&items, "issue:ENG-10-RENAMED")?;
    assert_eq!(
        live_renamed.get("reason").and_then(Value::as_str),
        Some("QUOTA_UNKNOWN")
    );
    assert_eq!(
        live_renamed.get("handled_guard").and_then(Value::as_str),
        None
    );
    Ok(())
}

#[test]
fn explain_json_retains_ignored_work_from_historical_decision() -> Result<(), Box<dyn Error>> {
    let at = "2026-12-16T11:00:00Z";
    let root = TempDir::new("explain-handled-ignored-history")?;
    let state_dir = root.path().join("state");
    let store = StateStore::new(state_dir.clone(), RunMode::Live);
    let event = base_ticket(at)?.event_id();

    let mut state = MachineState::empty(RunMode::Live, ts(at)?);
    let history_id = insert_decision(
        &mut state,
        "issue-start-hist",
        "issue_start",
        &event,
        "Historical decision",
        at,
    )?;
    state.mark_direct_decision_completed(
        &history_id,
        ts(at)?,
        NonEmptyText::parse("Completed")?,
    )?;
    assert!(state.decisions().is_empty());
    assert_eq!(state.history().len(), 1);

    let observations = Observations {
        state_updated_at: Some(ts(at)?),
        plan: Some(plan_with_candidates(
            vec![candidate_with_id("issue-start-hist", "acme/service#7", at)?],
            at,
        )?),
        ..Observations::default()
    };
    save_state_and_observations(&store, &state, &observations)?;

    control::ignore(&store, &history_id)?;
    let item = run_explain_json(&state_dir, at)?;
    assert_eq!(item.get("reason").and_then(Value::as_str), Some("IGNORED"));
    Ok(())
}
