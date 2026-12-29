use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{EventId, NonEmptyText, RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, RepositoryPolicy, RepositoryRule, StepTrigger,
};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanPolicy, PlanSnapshot, plan},
};
use agent_supervisor_store::{
    planning::PlanState,
    store::{
        DecisionId, DecisionKind, DecisionRecord, MachineState, RunLockAcquisition, RunMode,
        StateStore,
    },
};
use serde_json::{Value, json};

use crate::{
    cli_support::{assert_success_utf8, bin_command},
    temp::TempDir,
};

fn run_inspect(state_dir: &Path, args: &[&str], clear_env: bool) -> Result<String, Box<dyn Error>> {
    let mut cmd = bin_command();
    cmd.args(args).arg("--state-dir").arg(state_dir);
    if clear_env {
        cmd.env_clear();
    }
    let output = cmd.output()?;
    assert_success_utf8(&output, &format!("{args:?}"))
}

fn empty_plan_observations(
    passes: &Value,
    state_updated_at: &str,
    quota: &Value,
    policy: &Value,
    state: &Value,
) -> Value {
    json!({
        "passes": passes,
        "state_updated_at": state_updated_at,
        "queue": [],
        "sources": {},
        "plan": {
            "items": [],
            "capacity": {
                "active": {"used": 0, "limit": 3},
                "open": {"used": 0, "limit": 6},
                "wakeups": {"used": 0, "limit": 4},
                "repositories": {}
            },
            "input": {
                "snapshot": {
                    "candidates": [],
                    "workload": [],
                    "quota_used_percent": quota
                },
                "policy": policy,
                "state": state,
                "evaluated_at": state_updated_at
            }
        }
    })
}

#[test]
fn views_read_missing_state_without_creating_it() -> Result<(), Box<dyn Error>> {
    let root =
        std::env::temp_dir().join(format!("supervisor-inspect-missing-{}", std::process::id()));
    for (view, flag) in [("status", "--json"), ("top", "--snapshot")] {
        let text = run_inspect(&root, &[view, flag], true)?;
        if view == "status" {
            let _: Value = serde_json::from_str(&text)?;
        } else {
            assert!(!text.is_empty());
        }
        assert!(!root.exists());
    }
    Ok(())
}

#[test]
fn status_and_top_do_not_take_the_run_lock_or_change_existing_state() -> Result<(), Box<dyn Error>>
{
    let root = TempDir::new("inspect-locked")?;
    let store = StateStore::new(root.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
    ))?;
    let before = fs::read(store.paths().database_file())?;
    let metadata = fs::metadata(store.paths().database_file())?.modified()?;
    for (view, flag) in [("status", "--json"), ("top", "--snapshot")] {
        let text = run_inspect(root.path(), &[view, flag], true)?;
        if view == "top" {
            for panel in ["LIVE", "Work", "Inspector", "p pause"] {
                assert!(text.contains(panel), "missing {panel}: {text}");
            }
        }
        assert_eq!(fs::read(store.paths().database_file())?, before);
        assert_eq!(
            fs::metadata(store.paths().database_file())?.modified()?,
            metadata
        );
    }
    assert!(!root.join("observations.json").exists());
    lock.release()?;
    Ok(())
}

#[test]
fn pipeline_correlates_blocked_agents_decisions_observations_and_deliveries()
-> Result<(), Box<dyn Error>> {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect");
    for (view, expected, excluded) in [
        (
            "attention",
            vec![
                "agent-supervisor#42 codex · blocked",
                "BLOCKED 3h12m",
                "Grok Bot · HTTP 202",
                "dotfiles#23 claude · blocked",
                "38m",
                "https://github.com/demo-org/agent-supervisor/issues/42",
                "agent-supervisor#47 · CI failure",
                "DEFER",
                "Supervisor pass · debounce",
            ],
            vec!["dotfiles#43", "CI cancelled"],
        ),
        (
            "observations",
            vec![
                "#43 · CI cancelled",
                "No linked",
                "term_demo3 codex · working",
            ],
            vec!["agent-supervisor#42", "agent-supervisor#47"],
        ),
        (
            "webhooks",
            vec![
                "Grouped wake-up",
                "Grok Bot · HTTP 202",
                "demo-delivery",
                "demo-blocked",
                "codex",
            ],
            vec!["CI cancelled"],
        ),
    ] {
        let text = run_inspect(&fixture, &["top", "--snapshot", "--view", view], false)?;
        for value in expected {
            assert!(text.contains(value), "missing {value}: {text}");
        }
        for value in excluded {
            assert!(!text.contains(value), "unexpected {value}: {text}");
        }
    }
    Ok(())
}

#[test]
fn unreadable_blocked_tracking_is_visible_and_read_only() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-bad-blocked")?;
    let file = root.join("blocked.json");
    fs::write(&file, b"invalid")?;
    let text = run_inspect(root.path(), &["top", "--snapshot"], false)?;
    assert!(text.contains("Blocked tracking unavailable"));
    assert_eq!(fs::read(&file)?, b"invalid");
    Ok(())
}

#[test]
fn work_source_decisions_are_observations_in_the_pipeline() -> Result<(), Box<dyn Error>> {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect/state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(fixture)?)?;
    let decisions = state
        .get_mut("decisions")
        .and_then(Value::as_array_mut)
        .ok_or("decisions")?;
    let mut decision = decisions.get(1).ok_or("pending decision")?.clone();
    *decision.get_mut("id").ok_or("decision id")? = json!("work-ci");
    *decision.get_mut("event_ids").ok_or("decision events")? =
        json!(["bitbucket:demo-team/backend#18:ci=check-18:attempt=1:failure"]);
    decisions.push(decision);

    for (label, gh_policy, bb_policy, observed_ref, observed_url, dispatch_title) in [
        (
            "bb-observe-gh-dispatch",
            "trusted",
            "observe",
            "bitbucket:demo-team/backend#18",
            "https://bitbucket.org/demo-team/backend/pull-requests/18",
            "PR #47 · CI failure",
        ),
        (
            "gh-observe-bb-dispatch",
            "observe",
            "assigned",
            "github:demo-org/agent-supervisor#47",
            "https://github.com/demo-org/agent-supervisor/pull/47",
            "PR #18 · CI failure",
        ),
    ] {
        let root = TempDir::new(&format!("inspect-{label}"))?;
        fs::write(root.join("state.json"), serde_json::to_vec(&state)?)?;
        let obs = empty_plan_observations(
            &json!([]),
            "2026-12-01T10:12:00Z",
            &Value::Null,
            &json!({
                "repositories": {
                    "demo-org/agent-supervisor": {"policy": gh_policy},
                    "demo-team/backend": {"policy": bb_policy}
                }
            }),
            &json!({}),
        );
        fs::write(root.join("observations.json"), serde_json::to_vec(&obs)?)?;
        let frame = run_inspect(
            root.path(),
            &["top", "--snapshot", "--view", "observations"],
            false,
        )?;
        assert!(frame.contains(observed_ref), "{label}:\n{frame}");
        assert!(
            frame.contains("Observation only · no wake-up"),
            "{label}:\n{frame}"
        );
        assert!(frame.contains(observed_url), "{label}:\n{frame}");
        assert!(!frame.contains(dispatch_title), "{label}:\n{frame}");

        let status: Value =
            serde_json::from_str(&run_inspect(root.path(), &["status", "--json"], false)?)?;
        let decision_rows = status
            .get("decisions")
            .and_then(Value::as_array)
            .ok_or("status decisions")?;
        let obs_flag = |id: &str| {
            decision_rows
                .iter()
                .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
                .and_then(|row| row.get("observation_only"))
                .and_then(Value::as_bool)
        };
        assert_eq!(obs_flag("demo-ci"), Some(gh_policy == "observe"), "{label}");
        assert_eq!(obs_flag("work-ci"), Some(bb_policy == "observe"), "{label}");
    }
    Ok(())
}

#[test]
fn human_readable_status_digest_works_without_json_and_never_takes_run_lock()
-> Result<(), Box<dyn Error>> {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect");
    let digest = run_inspect(&fixture, &["status", "--at", "2026-12-01T10:12:30Z"], true)?;
    for expected in [
        "AGENT SUPERVISOR [LIVE]",
        "Capacity",
        "Alerts",
        "Activity",
        "PRIO",
        "STATE",
        "WORK",
        "AGENT",
        "AGE",
        "NEXT / BLOCKER",
        "demo-org/agent-supervisor#42",
        "3h12m",
        "Events",
        "Passes",
        "Decisions",
        "Webhooks",
    ] {
        assert!(digest.contains(expected), "missing {expected}:\n{digest}");
    }

    let json_value: Value = serde_json::from_str(&run_inspect(
        &fixture,
        &["status", "--json", "--at", "2026-12-01T10:12:30Z"],
        true,
    )?)?;
    assert_eq!(json_value.get("mode"), Some(&json!("live")));
    assert!(json_value.get("decisions").is_some());
    assert!(json_value.get("capacity").is_some());
    assert!(json_value.get("metrics").is_some());

    let root = TempDir::new("inspect-status-digest-locked")?;
    let store = StateStore::new(root.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
    ))?;
    let before = fs::read(store.paths().database_file())?;
    let text = run_inspect(root.path(), &["status"], true)?;
    assert!(text.contains("AGENT SUPERVISOR [LIVE]"), "{text}");
    assert_eq!(fs::read(store.paths().database_file())?, before);
    lock.release()?;
    Ok(())
}

#[test]
fn top_and_status_recover_cleanly_from_legacy_pr_fixes_state_without_mutating_files()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-legacy-pr-fixes-upgrade")?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/agent-supervisor-store/tests/fixtures/state_v0_4_1_pr_fixes.json");
    let state_bytes = fs::read(&fixture)?;
    fs::write(root.join("state.json"), &state_bytes)?;

    let legacy_observations = empty_plan_observations(
        &json!([{
            "at": "2026-12-15T14:00:00Z",
            "outcome": "evaluated",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }]),
        "2026-12-15T14:00:00Z",
        &json!(15.0),
        &json!({}),
        &json!({"pr_fixes": {}}),
    );
    let obs_bytes = serde_json::to_vec_pretty(&legacy_observations)?;
    fs::write(root.join("observations.json"), &obs_bytes)?;

    let top_text = run_inspect(
        root.path(),
        &["top", "--snapshot", "--at", "2026-12-15T14:01:00Z"],
        true,
    )?;
    assert!(!top_text.contains("State unavailable"), "{top_text}");
    assert!(top_text.contains("LIVE"), "{top_text}");

    let status_json: Value = serde_json::from_str(&run_inspect(
        root.path(),
        &["status", "--json", "--at", "2026-12-15T14:01:00Z"],
        true,
    )?)?;
    assert_eq!(status_json.get("initialized"), Some(&json!(true)));
    assert_eq!(
        status_json.get("planning_inputs_available"),
        Some(&json!(true))
    );

    assert_eq!(fs::read(root.join("state.json"))?, state_bytes);
    assert_eq!(fs::read(root.join("observations.json"))?, obs_bytes);
    Ok(())
}

fn test_issue_candidate(
    repo: &RepositoryId,
    queued_at: &Timestamp,
    num: u64,
    assignees: &[&str],
    open: bool,
    labels: &[&str],
) -> Candidate {
    Candidate {
        id: format!("issue:acme/service#{num}"),
        work_id: format!("acme/service#{num}"),
        repository: Some(repo.clone()),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: queued_at.clone(),
        author: Some("teammate".into()),
        assignees: assignees.iter().copied().map(str::to_owned).collect(),
        labels: labels.iter().copied().map(str::to_owned).collect(),
        open,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    }
}

fn seed_sent_ticket_state(
    root: &Path,
    decision_id_raw: &str,
    candidates: Vec<Candidate>,
    state_updated_at: &str,
) -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(root, RunMode::Live);
    let now = Timestamp::parse("2026-12-23T15:40:00Z")?;
    let repo = RepositoryId::parse("acme/service")?;

    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let ticket_event: EventId =
        "github_issues:I_kwDO_42:state=open:updated=2026-12-23T15:30:00Z".parse()?;
    let decision_id = DecisionId::parse(decision_id_raw)?;
    let decision = DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![ticket_event],
        NonEmptyText::parse("Eligible issue acme/service#42")?,
        Timestamp::parse("2026-12-23T15:30:00Z")?,
    )?;
    state.insert_pending_decision(decision)?;
    state.mark_decision_sent(&decision_id, Timestamp::parse("2026-12-23T15:31:00Z")?)?;

    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        repo,
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("alice".into()),
            active_cap: None,
        },
    );

    let snapshot = PlanSnapshot {
        candidates,
        workload: Vec::new(),
        quota_used_percent: Some(15.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: BTreeMap::new(),
    };
    let planned = plan(&snapshot, &policy, &PlanState::default(), &now)?;

    let mut observations: Observations = serde_json::from_value(json!({
        "passes": [
            {"at":"2026-12-23T15:39:00Z","outcome":"evaluated","errors":[],"failed_wakeup":false,"counters":null,"deferred_by":null}
        ],
        "state_updated_at": state_updated_at,
        "queue": [],
        "sources": {
            decision_id_raw: [
                {"reference":"github_issues:acme/service#42","repository":"acme/service","url":"https://github.com/acme/service/issues/42"}
            ]
        }
    }))?;
    observations.plan = Some(planned);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.save_observations(&observations)?;
    lock.release()?;
    Ok(())
}

#[test]
fn degraded_excluded_issues_and_active_sent_tickets_do_not_flood_top_or_trigger_degraded_banner()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-degraded-excluded-and-sent")?;
    let repo = RepositoryId::parse("acme/service")?;
    let queued_at = Timestamp::parse("2026-12-23T15:00:00Z")?;
    seed_sent_ticket_state(
        root.path(),
        "dec-sent-42",
        vec![
            test_issue_candidate(&repo, &queued_at, 10, &[], true, &[]),
            test_issue_candidate(&repo, &queued_at, 11, &["bob"], true, &[]),
            test_issue_candidate(&repo, &queued_at, 12, &["alice"], false, &[]),
            test_issue_candidate(&repo, &queued_at, 13, &["alice"], true, &["no-agent"]),
            test_issue_candidate(&repo, &queued_at, 14, &["alice"], true, &["needs-design"]),
            test_issue_candidate(&repo, &queued_at, 42, &["alice"], true, &[]),
        ],
        "2026-12-23T15:35:00Z",
    )?;

    let frame = run_inspect(
        root.path(),
        &["top", "--snapshot", "--at", "2026-12-23T15:40:00Z"],
        true,
    )?;
    assert!(!frame.contains("DEGRADED"), "unexpected DEGRADED:\n{frame}");
    assert!(
        frame.contains("AGENTS & QUEUE (1)"),
        "expected only the active ticket in AGENTS & QUEUE:\n{frame}"
    );
    assert!(
        frame.contains("#42 · Ticket"),
        "missing SENT ticket:\n{frame}"
    );
    assert!(
        !frame.contains("#42 · Issue"),
        "duplicate Issue row surfaced:\n{frame}"
    );
    for excluded in ["#10", "#11", "#12", "#13"] {
        assert!(
            !frame.contains(excluded),
            "excluded issue {excluded} leaked into Attention:\n{frame}"
        );
    }

    let digest = run_inspect(
        root.path(),
        &["status", "--at", "2026-12-23T15:40:00Z"],
        true,
    )?;
    assert!(
        !digest.contains("DEGRADED"),
        "unexpected DEGRADED:\n{digest}"
    );
    assert!(
        digest.contains("acme/service#42"),
        "missing active sent ticket in status:\n{digest}"
    );
    Ok(())
}

#[test]
fn status_hides_sent_decision_for_closed_ticket() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-closed-sent-ticket-status")?;
    let repo = RepositoryId::parse("acme/service")?;
    let queued_at = Timestamp::parse("2026-12-23T15:00:00Z")?;
    seed_sent_ticket_state(
        root.path(),
        "dec-sent-closed-42",
        vec![test_issue_candidate(
            &repo,
            &queued_at,
            42,
            &["alice"],
            false,
            &[],
        )],
        "2026-12-23T15:40:00Z",
    )?;

    let digest = run_inspect(
        root.path(),
        &["status", "--at", "2026-12-23T15:40:00Z"],
        true,
    )?;
    assert!(
        !digest.contains("acme/service#42"),
        "closed issue leaked as open sent decision in status:\n{digest}"
    );
    assert!(
        !digest.contains("Grok Bot · sent"),
        "legacy sent label leaked for closed issue:\n{digest}"
    );
    Ok(())
}
