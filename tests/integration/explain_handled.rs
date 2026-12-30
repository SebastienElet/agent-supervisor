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
    observations::Observations,
    plan::{Plan, PlanInput, PlanPolicy, PlanSnapshot, ResolvedCap},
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
            new_starts_per_pass: ResolvedCap::default(),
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
                new_starts_per_pass_origin: None,
            }),
        }),
        ..Observations::default()
    };
    lock.save_observations(&observations)?;
    lock.release()?;
    Ok((root, state_dir))
}

fn run_explain_json(state_dir: &std::path::Path, at: &str) -> Result<Value, Box<dyn Error>> {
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
        .pointer("/plan/items/0")
        .cloned()
        .ok_or_else(|| "missing plan item in explain --json".into())
}

fn cleanup_record(closed: bool) -> Result<SessionCleanup, Box<dyn Error>> {
    let mut record = SessionCleanup::new(
        "acme/service#7".to_owned(),
        Some(WorkspaceLaunch {
            workspace: HerdrId::parse("w1")?,
            root_pane: HerdrId::parse("p1")?,
            checkout: PathBuf::from("/tmp/acme-service-7"),
            legacy_agent_name: None,
            repository: repo()?,
            forge: Forge::Github,
            branch: "issue-7-fix".to_owned(),
        }),
    );
    record.request = Some(CloseRequest {
        reason: "finished_without_pr".to_owned(),
        merged_pull_request: None,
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
        HandledGuard::CleanupPending => {
            state
                .planning_mut()
                .session_cleanups
                .insert("term-1".to_owned(), cleanup_record(false)?);
        }
        HandledGuard::CleanupClosed => {
            state
                .planning_mut()
                .session_cleanups
                .insert("term-1".to_owned(), cleanup_record(true)?);
        }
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
        HandledGuard::CleanupPending,
        HandledGuard::CleanupClosed,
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
