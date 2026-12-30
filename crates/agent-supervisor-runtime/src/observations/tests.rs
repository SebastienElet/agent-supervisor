use super::*;

#[test]
fn observations_round_trip_unrestricted_and_weekday_wakeup_policies()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::plan::{PlanPolicy, PlanSnapshot, plan};
    use agent_supervisor_planning::wakeup::{WakeupPolicy, WindowTimezone};
    use agent_supervisor_store::planning::PlanState;

    let at = Timestamp::parse("2026-12-21T21:23:35Z")?;
    let snapshot = PlanSnapshot {
        profile_routes: std::collections::BTreeMap::new(),
        unresolved_workflow_events: std::collections::BTreeMap::new(),
        non_launching_steps: std::collections::BTreeMap::new(),
        review_yield_details: std::collections::BTreeMap::new(),
        candidates: Vec::new(),
        workload: Vec::new(),
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
    };
    for wakeup in [
        WakeupPolicy::default(),
        WakeupPolicy::default()
            .with_weekday_hours(9, 17)?
            .with_timezone(WindowTimezone::EuropeParis),
    ] {
        let policy = PlanPolicy {
            wakeup,
            ..PlanPolicy::default()
        };
        let observations = Observations {
            plan: Some(plan(&snapshot, &policy, &PlanState::default(), &at)?),
            state_updated_at: Some(at.clone()),
            ..Observations::default()
        };
        let bytes = serde_json::to_vec_pretty(&observations)?;
        let restored: Observations = serde_json::from_slice(&bytes)?;
        assert_eq!(restored.plan, observations.plan);
        assert_eq!(restored.state_updated_at, observations.state_updated_at);
    }
    Ok(())
}

#[test]
fn legacy_profile_route_payload_deserializes_without_fallback_fields()
-> Result<(), Box<dyn std::error::Error>> {
    let legacy = r#"{
        "profile": {
            "name": "codex",
            "origin": "global.workflow",
            "definition": {"harness": "codex", "model": "gpt-5", "provider_pool": "codex"}
        },
        "quota_used_percent": 12.5
    }"#;
    let route: crate::plan::ProfileRoute = serde_json::from_str(legacy)?;
    assert_eq!(
        route.profile.as_ref().map(|profile| profile.name.as_str()),
        Some("codex")
    );
    assert_eq!(route.selected_name, None);
    assert_eq!(route.quota_used_percent, Some(12.5));
    assert!(route.skipped.is_empty());
    let legacy_snapshot: crate::plan::PlanSnapshot =
        serde_json::from_str(r#"{"candidates":[],"workload":[],"quota_used_percent":10.0}"#)?;
    assert!(legacy_snapshot.non_launching_steps.is_empty());
    Ok(())
}

#[test]
fn legacy_observations_discard_removed_advisory_fields() -> Result<(), Box<dyn std::error::Error>> {
    let legacy = r#"{"passes":[],"state_updated_at":"2026-12-23T10:15:00Z","queue":[],"sources":{},"worktree_overlaps":{"enabled":true,"inspected_worktrees":2,"complete_coverage":true,"advisories":[]},"loop_warnings":{"enabled":true,"active_warnings":[],"counters":{"episodes_emitted":0}}}"#;
    let observations: Observations = serde_json::from_str(legacy)?;
    assert_eq!(
        observations
            .state_updated_at
            .as_ref()
            .map(Timestamp::as_str),
        Some("2026-12-23T10:15:00Z")
    );
    let serialized = serde_json::to_string(&observations)?;
    assert!(!serialized.contains("worktree_overlaps"));
    assert!(!serialized.contains("loop_warnings"));
    Ok(())
}

const LEGACY_NEW_STARTS_OBSERVATIONS: &str = r#"{
    "passes": [],
    "state_updated_at": "2026-12-23T10:15:00Z",
    "queue": [],
    "sources": {},
    "plan": {
        "items": [
            {
                "candidate": {
                    "id": "issue:acme/service#1",
                    "work_id": "acme/service#1",
                    "repository": "acme/service",
                    "kind": "issue",
                    "issue": true,
                    "resume_authorized": false,
                    "queued_at": "2026-12-23T10:00:00Z",
                    "author": "work-bot",
                    "assignees": ["work-bot"],
                    "labels": [],
                    "open": true,
                    "linked_pr": false,
                    "active_session": false,
                    "metadata_complete": true,
                    "dependencies": [],
                    "available": true
                },
                "reason": "PASS_CAPACITY",
                "explanation": "WAIT PASS_CAPACITY"
            }
        ],
        "capacity": {
            "active": {"used": 0, "limit": 3},
            "manual": 0,
            "open": {"used": 0, "limit": 6},
            "wakeups": {"used": 0, "limit": 6},
            "repositories": {}
        },
        "new_starts_per_pass": {
            "value": 1,
            "origin": "global.caps"
        },
        "input": {
            "snapshot": {
                "candidates": [
                    {
                        "id": "issue:acme/service#1",
                        "work_id": "acme/service#1",
                        "repository": "acme/service",
                        "kind": "issue",
                        "issue": true,
                        "resume_authorized": false,
                        "queued_at": "2026-12-23T10:00:00Z",
                        "author": "work-bot",
                        "assignees": ["work-bot"],
                        "labels": [],
                        "open": true,
                        "linked_pr": false,
                        "active_session": false,
                        "metadata_complete": true,
                        "dependencies": [],
                        "available": true
                    }
                ],
                "workload": [],
                "quota_used_percent": 15.0
            },
            "policy": {
                "repositories": {
                    "acme/service": {
                        "policy": "trusted",
                        "user": "work-bot",
                        "active_cap": 2
                    }
                },
                "caps": {
                    "active_agents": 3,
                    "open_tasks": 6,
                    "active_per_repo": 2,
                    "new_starts_per_pass": 1
                }
            },
            "state": {},
            "evaluated_at": "2026-12-23T10:15:00Z",
            "new_starts_per_pass_origin": "global.caps"
        }
    }
}"#;

#[test]
fn legacy_observations_with_new_starts_per_pass_and_pass_capacity_load_cleanly()
-> Result<(), Box<dyn std::error::Error>> {
    use agent_supervisor_planning::Reason;
    use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};

    let observations: Observations = serde_json::from_str(LEGACY_NEW_STARTS_OBSERVATIONS)?;
    let plan = observations.plan.as_ref().ok_or("plan")?;
    assert_eq!(
        plan.items.first().map(|item| item.reason),
        Some(Reason::ActiveCapacity)
    );
    let input = plan.input.as_ref().ok_or("input")?;
    assert_eq!(input.policy.caps.active_agents, 3);
    assert_eq!(input.policy.caps.open_tasks, 6);
    assert_eq!(input.policy.caps.active_per_repo, 2);

    let reserialized = serde_json::to_string(&observations)?;
    assert!(!reserialized.contains("new_starts_per_pass"));
    assert!(!reserialized.contains(r#""reason":"PASS_CAPACITY""#));
    assert!(reserialized.contains(r#""reason":"ACTIVE_CAPACITY""#));

    let dir = std::env::temp_dir().join(format!(
        "agent-supervisor-legacy-obs-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let store = StateStore::new(&dir, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let state = MachineState::empty(RunMode::Live, Timestamp::parse("2026-12-23T10:15:00Z")?);
    lock.save_state(&state)?;
    lock.save_observations(&observations)?;
    lock.release()?;
    let inspected = crate::inspection::read_snapshot_at(&store, Some("2026-12-23T10:16:00Z"))?;
    assert_eq!(
        inspected.planned.items.first().map(|item| item.reason),
        Some(Reason::Selected)
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
