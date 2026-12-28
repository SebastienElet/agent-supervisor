use std::{error::Error, fs, path::PathBuf, process::Command};

#[test]
fn views_read_missing_state_without_creating_it() -> Result<(), Box<dyn Error>> {
    let root =
        std::env::temp_dir().join(format!("supervisor-inspect-missing-{}", std::process::id()));
    for (view, flag) in [("status", "--json"), ("top", "--snapshot")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
        command.args([view, "--state-dir"]).arg(&root).env_clear();
        command.arg(flag);
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{view}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if view == "status" {
            let _: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        } else {
            assert!(!output.stdout.is_empty());
        }
        assert!(!root.exists());
    }
    Ok(())
}

fn temporary_root(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let root =
        std::env::temp_dir().join(format!("supervisor-inspect-{name}-{}", std::process::id()));
    fs::create_dir_all(&root)?;
    Ok(root)
}

#[test]
fn status_and_top_do_not_take_the_run_lock_or_change_existing_state() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};
    let root = temporary_root("locked")?;
    let store = StateStore::new(&root, RunMode::Live);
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
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([view, flag, "--state-dir"])
            .arg(&root)
            .env_clear()
            .output()?;
        assert!(output.status.success());
        if view == "top" {
            let text = String::from_utf8(output.stdout)?;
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
    fs::remove_dir_all(root)?;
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
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["top", "--snapshot", "--view", view, "--state-dir"])
            .arg(&fixture)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout)?;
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
    let root = temporary_root("bad-blocked")?;
    let file = root.join("blocked.json");
    fs::write(&file, b"invalid")?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("Blocked tracking unavailable"));
    assert_eq!(fs::read(&file)?, b"invalid");
    fs::remove_dir_all(root)?;
    Ok(())
}

fn policy_observations_json(gh_policy: &str, bb_policy: &str) -> serde_json::Value {
    serde_json::json!({
        "passes": [],
        "state_updated_at": "2026-12-01T10:12:00Z",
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
                    "quota_used_percent": null
                },
                "policy": {
                    "repositories": {
                        "demo-org/agent-supervisor": {"policy": gh_policy},
                        "demo-team/backend": {"policy": bb_policy}
                    }
                },
                "state": {},
                "evaluated_at": "2026-12-01T10:12:00Z"
            }
        }
    })
}

#[test]
fn work_source_decisions_are_observations_in_the_pipeline() -> Result<(), Box<dyn Error>> {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect/state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(fixture)?)?;
    let decisions = state
        .get_mut("decisions")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("decisions")?;
    let mut decision = decisions.get(1).ok_or("pending decision")?.clone();
    *decision.get_mut("id").ok_or("decision id")? = serde_json::json!("work-ci");
    *decision.get_mut("event_ids").ok_or("decision events")? =
        serde_json::json!(["bitbucket:demo-team/backend#18:ci=check-18:attempt=1:failure"]);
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
        let root = temporary_root(label)?;
        fs::write(root.join("state.json"), serde_json::to_vec(&state)?)?;
        fs::write(
            root.join("observations.json"),
            serde_json::to_vec(&policy_observations_json(gh_policy, bb_policy))?,
        )?;
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["top", "--snapshot", "--view", "observations", "--state-dir"])
            .arg(&root)
            .output()?;
        assert!(output.status.success());
        let frame = String::from_utf8(output.stdout)?;
        assert!(frame.contains(observed_ref), "{label}:\n{frame}");
        assert!(
            frame.contains("Observation only · no wake-up"),
            "{label}:\n{frame}"
        );
        assert!(frame.contains(observed_url), "{label}:\n{frame}");
        assert!(!frame.contains(dispatch_title), "{label}:\n{frame}");

        let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["status", "--json", "--state-dir"])
            .arg(&root)
            .output()?;
        assert!(status_out.status.success());
        let status: serde_json::Value = serde_json::from_slice(&status_out.stdout)?;
        let decision_rows = status
            .get("decisions")
            .and_then(serde_json::Value::as_array)
            .ok_or("status decisions")?;
        let obs_flag = |id: &str| {
            decision_rows
                .iter()
                .find(|row| row.get("id").and_then(|v| v.as_str()) == Some(id))
                .and_then(|row| row.get("observation_only"))
                .and_then(serde_json::Value::as_bool)
        };
        assert_eq!(obs_flag("demo-ci"), Some(gh_policy == "observe"), "{label}");
        assert_eq!(obs_flag("work-ci"), Some(bb_policy == "observe"), "{label}");
        fs::remove_dir_all(root)?;
    }
    Ok(())
}

#[test]
fn human_readable_status_digest_works_without_json_and_never_takes_run_lock()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};

    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect");
    let human_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--state-dir",
            fixture.to_str().ok_or("fixture path")?,
            "--at",
            "2026-12-01T10:12:30Z",
        ])
        .env_clear()
        .output()?;
    assert!(
        human_out.status.success(),
        "{}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let digest = String::from_utf8(human_out.stdout)?;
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

    let json_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--json",
            "--state-dir",
            fixture.to_str().ok_or("fixture path")?,
            "--at",
            "2026-12-01T10:12:30Z",
        ])
        .env_clear()
        .output()?;
    assert!(json_out.status.success());
    let json_value: serde_json::Value = serde_json::from_slice(&json_out.stdout)?;
    assert_eq!(json_value.get("mode"), Some(&serde_json::json!("live")));
    assert!(json_value.get("decisions").is_some());
    assert!(json_value.get("capacity").is_some());
    assert!(json_value.get("metrics").is_some());

    let root = temporary_root("status-digest-locked")?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
    ))?;
    let before = fs::read(store.paths().database_file())?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout)?;
    assert!(text.contains("AGENT SUPERVISOR [LIVE]"), "{text}");
    assert_eq!(fs::read(store.paths().database_file())?, before);
    lock.release()?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn top_and_status_recover_cleanly_from_legacy_pr_fixes_state_without_mutating_files()
-> Result<(), Box<dyn Error>> {
    let root = temporary_root("legacy-pr-fixes-upgrade")?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/agent-supervisor-store/tests/fixtures/state_v0_4_1_pr_fixes.json");
    let state_bytes = fs::read(&fixture)?;
    fs::write(root.join("state.json"), &state_bytes)?;

    let legacy_observations = serde_json::json!({
        "passes": [
            {
                "at": "2026-12-15T14:00:00Z",
                "outcome": "evaluated",
                "errors": [],
                "failed_wakeup": false,
                "counters": null,
                "deferred_by": null
            }
        ],
        "state_updated_at": "2026-12-15T14:00:00Z",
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
                    "quota_used_percent": 15.0
                },
                "policy": {},
                "state": {
                    "pr_fixes": {}
                },
                "evaluated_at": "2026-12-15T14:00:00Z"
            }
        }
    });
    let obs_bytes = serde_json::to_vec_pretty(&legacy_observations)?;
    fs::write(root.join("observations.json"), &obs_bytes)?;

    let top_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "top",
            "--snapshot",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            "2026-12-15T14:01:00Z",
        ])
        .env_clear()
        .output()?;
    assert!(
        top_out.status.success(),
        "top --snapshot failed: {}",
        String::from_utf8_lossy(&top_out.stderr)
    );
    let top_text = String::from_utf8(top_out.stdout)?;
    assert!(!top_text.contains("State unavailable"), "{top_text}");
    assert!(top_text.contains("LIVE"), "{top_text}");

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--json",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            "2026-12-15T14:01:00Z",
        ])
        .env_clear()
        .output()?;
    assert!(
        status_out.status.success(),
        "status --json failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout)?;
    assert_eq!(
        status_json.get("initialized"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        status_json.get("planning_inputs_available"),
        Some(&serde_json::json!(true))
    );

    assert_eq!(fs::read(root.join("state.json"))?, state_bytes);
    assert_eq!(fs::read(root.join("observations.json"))?, obs_bytes);
    fs::remove_dir_all(root)?;
    Ok(())
}

fn test_issue_candidate(
    repo: &agent_supervisor_domain::RepositoryId,
    queued_at: &agent_supervisor_domain::Timestamp,
    num: u64,
    assignees: &[&str],
    open: bool,
    labels: &[&str],
) -> agent_supervisor_planning::Candidate {
    agent_supervisor_planning::Candidate {
        id: format!("issue:acme/service#{num}"),
        work_id: format!("acme/service#{num}"),
        repository: Some(repo.clone()),
        human_request: None,
        trigger: agent_supervisor_planning::StepTrigger::Automatic,
        readiness: agent_supervisor_planning::Readiness::Ready,
        step_score: None,
        kind: agent_supervisor_planning::CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: agent_supervisor_planning::Priority::P2,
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

fn seed_degraded_excluded_and_sent_state(root: &std::path::Path) -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{EventId, NonEmptyText, RepositoryId, Timestamp};
    use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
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

    let store = StateStore::new(root, RunMode::Live);
    let now = Timestamp::parse("2026-12-23T15:40:00Z")?;
    let repo = RepositoryId::parse("acme/service")?;

    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let ticket_event: EventId =
        "github_issues:I_kwDO_42:state=open:updated=2026-12-23T15:30:00Z".parse()?;
    let decision_id = DecisionId::parse("dec-sent-42")?;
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
        repo.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("alice".into()),
            active_cap: None,
        },
    );

    let queued_at = Timestamp::parse("2026-12-23T15:00:00Z")?;
    let snapshot = PlanSnapshot {
        candidates: vec![
            test_issue_candidate(&repo, &queued_at, 10, &[], true, &[]),
            test_issue_candidate(&repo, &queued_at, 11, &["bob"], true, &[]),
            test_issue_candidate(&repo, &queued_at, 12, &["alice"], false, &[]),
            test_issue_candidate(&repo, &queued_at, 13, &["alice"], true, &["no-agent"]),
            test_issue_candidate(&repo, &queued_at, 14, &["alice"], true, &["needs-design"]),
            test_issue_candidate(&repo, &queued_at, 42, &["alice"], true, &[]),
        ],
        workload: Vec::new(),
        quota_used_percent: Some(15.0),
        default_provider_pool: None,
        profile_routes: std::collections::BTreeMap::new(),
        unresolved_workflow_events: std::collections::BTreeMap::new(),
        non_launching_steps: std::collections::BTreeMap::new(),
        review_yield_details: std::collections::BTreeMap::new(),
    };
    let planned = plan(&snapshot, &policy, &PlanState::default(), &now)?;

    let mut observations: Observations = serde_json::from_str(
        r#"{
            "passes": [
                {"at":"2026-12-23T15:39:00Z","outcome":"evaluated","errors":[],"failed_wakeup":false,"counters":null,"deferred_by":null}
            ],
            "state_updated_at": "2026-12-23T15:35:00Z",
            "queue": [],
            "sources": {
                "dec-sent-42": [
                    {"reference":"github_issues:acme/service#42","repository":"acme/service","url":"https://github.com/acme/service/issues/42"}
                ]
            }
        }"#,
    )?;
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
    let root = temporary_root("degraded-excluded-and-sent")?;
    seed_degraded_excluded_and_sent_state(&root)?;

    let top_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "top",
            "--snapshot",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            "2026-12-23T15:40:00Z",
        ])
        .env_clear()
        .output()?;
    assert!(
        top_out.status.success(),
        "{}",
        String::from_utf8_lossy(&top_out.stderr)
    );
    let frame = String::from_utf8(top_out.stdout)?;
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

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            "2026-12-23T15:40:00Z",
        ])
        .env_clear()
        .output()?;
    assert!(status_out.status.success());
    let digest = String::from_utf8(status_out.stdout)?;
    assert!(
        !digest.contains("DEGRADED"),
        "unexpected DEGRADED:\n{digest}"
    );
    assert!(
        digest.contains("acme/service#42"),
        "missing active sent ticket in status:\n{digest}"
    );

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn status_hides_sent_decision_for_closed_ticket() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{EventId, NonEmptyText, RepositoryId, Timestamp};
    use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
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

    let root = temporary_root("closed-sent-ticket-status")?;
    let store = StateStore::new(&root, RunMode::Live);
    let now = Timestamp::parse("2026-12-23T15:40:00Z")?;
    let repo = RepositoryId::parse("acme/service")?;

    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let ticket_event: EventId =
        "github_issues:I_kwDO_42:state=open:updated=2026-12-23T15:30:00Z".parse()?;
    let decision_id = DecisionId::parse("dec-sent-closed-42")?;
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
        repo.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("alice".into()),
            active_cap: None,
        },
    );
    let snapshot = PlanSnapshot {
        candidates: vec![test_issue_candidate(
            &repo,
            &Timestamp::parse("2026-12-23T15:00:00Z")?,
            42,
            &["alice"],
            false,
            &[],
        )],
        workload: Vec::new(),
        quota_used_percent: Some(15.0),
        default_provider_pool: None,
        profile_routes: std::collections::BTreeMap::new(),
        unresolved_workflow_events: std::collections::BTreeMap::new(),
        non_launching_steps: std::collections::BTreeMap::new(),
        review_yield_details: std::collections::BTreeMap::new(),
    };
    let planned = plan(&snapshot, &policy, &PlanState::default(), &now)?;

    let mut observations: Observations = serde_json::from_str(
        r#"{
            "passes": [
                {"at":"2026-12-23T15:39:00Z","outcome":"evaluated","errors":[],"failed_wakeup":false,"counters":null,"deferred_by":null}
            ],
            "state_updated_at": "2026-12-23T15:40:00Z",
            "queue": [],
            "sources": {
                "dec-sent-closed-42": [
                    {"reference":"github_issues:acme/service#42","repository":"acme/service","url":"https://github.com/acme/service/issues/42"}
                ]
            }
        }"#,
    )?;
    observations.plan = Some(planned);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.save_observations(&observations)?;
    lock.release()?;

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            "2026-12-23T15:40:00Z",
        ])
        .env_clear()
        .output()?;
    assert!(status_out.status.success());
    let digest = String::from_utf8(status_out.stdout)?;
    assert!(
        !digest.contains("acme/service#42"),
        "closed issue leaked as open sent decision in status:\n{digest}"
    );
    assert!(
        !digest.contains("Grok Bot · sent"),
        "legacy sent label leaked for closed issue:\n{digest}"
    );

    fs::remove_dir_all(root)?;
    Ok(())
}
