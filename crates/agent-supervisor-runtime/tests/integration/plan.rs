#![expect(
    clippy::indexing_slicing,
    reason = "test fixtures have fixed, asserted sizes"
)]

use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCaps, Priority, Reason, RepositoryPolicy, RepositoryRule,
    Workload,
};
use agent_supervisor_runtime::plan::{PlanPolicy, PlanSnapshot, plan};
use agent_supervisor_store::planning::PlanState;

fn now() -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse("2026-12-15T14:00:00Z")?)
}
fn policy() -> Result<PlanPolicy, Box<dyn Error>> {
    Ok(PlanPolicy {
        repositories: BTreeMap::from([(
            RepositoryId::parse("acme-corp/service")?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("acme-user".into()),
                active_cap: None,
            },
        )]),
        ..PlanPolicy::default()
    })
}
fn candidate(id: &str) -> Result<Candidate, Box<dyn Error>> {
    Ok(Candidate {
        id: id.into(),
        work_id: format!("acme-corp/service#{id}"),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        human_request: None,
        trigger: agent_supervisor_planning::StepTrigger::Automatic,
        readiness: agent_supervisor_planning::Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: now()?,
        author: Some("acme-user".into()),
        assignees: vec![],
        labels: vec![],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: vec![],
        available: true,
    })
}
const fn snapshot(candidates: Vec<Candidate>) -> PlanSnapshot {
    PlanSnapshot {
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: std::collections::BTreeMap::new(),
        candidates,
        workload: vec![],
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
    }
}

#[test]
fn policies_fail_closed_and_assignment_changes_take_effect() -> Result<(), Box<dyn Error>> {
    let mut snapshot = snapshot(vec![candidate("1")?]);
    assert_eq!(
        plan(
            &snapshot,
            &PlanPolicy::default(),
            &PlanState::default(),
            &now()?
        )?
        .items[0]
            .reason,
        Reason::Observe
    );
    let mut policy = policy()?;
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?
            .selected()
            .count(),
        1
    );
    policy
        .repositories
        .values_mut()
        .next()
        .ok_or("rule")?
        .policy = RepositoryPolicy::Assigned;
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?.items[0].reason,
        Reason::NotAssigned
    );
    snapshot.candidates[0].assignees = vec!["acme-user".into()];
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?
            .selected()
            .count(),
        1
    );
    snapshot.candidates[0].assignees.push("another-user".into());
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?.items[0].reason,
        Reason::AssignedElsewhere
    );
    Ok(())
}

#[test]
fn busy_repository_does_not_hide_the_next_candidate() -> Result<(), Box<dyn Error>> {
    let mut snapshot = snapshot(vec![candidate("1")?, candidate("2")?]);
    snapshot.candidates[1].repository = Some(RepositoryId::parse("acme-corp/web")?);
    let mut policy = policy()?;
    policy.repositories.insert(
        snapshot.candidates[1].repository.clone().ok_or("repo")?,
        policy.repositories.values().next().ok_or("rule")?.clone(),
    );
    snapshot.workload.push(Workload {
        work_id: "acme-corp/service#9".into(),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    });
    let result = plan(&snapshot, &policy, &PlanState::default(), &now()?)?;
    assert_eq!(result.items[0].reason, Reason::RepositoryCapacity);
    assert_eq!(result.items[1].reason, Reason::Selected);
    assert_eq!(policy.caps, CapacityCaps::default());
    Ok(())
}

#[test]
fn eligibility_explains_every_refusal() -> Result<(), Box<dyn Error>> {
    for (field, expected) in [
        ("no-agent", Reason::NoAgent),
        ("needs-design", Reason::NeedsDesign),
        ("incomplete", Reason::NeedsTriage),
        ("closed", Reason::Closed),
        ("linked", Reason::LinkedPr),
        ("session", Reason::ActiveSession),
        ("degraded", Reason::Degraded),
    ] {
        let mut item = candidate("1")?;
        match field {
            "no-agent" | "needs-design" => item.labels.push(field.into()),
            "incomplete" => item.metadata_complete = false,
            "closed" => item.open = false,
            "linked" => item.linked_pr = true,
            "session" => item.active_session = true,
            _ => item.available = false,
        }
        assert_eq!(
            plan(
                &snapshot(vec![item]),
                &policy()?,
                &PlanState::default(),
                &now()?
            )?
            .items[0]
                .reason,
            expected,
            "{field}"
        );
    }
    Ok(())
}

#[test]
fn native_priority_wins_labels_and_absence_falls_back() {
    assert_eq!(
        Priority::resolve(Some(Priority::P3), &["urgent".into()]),
        Priority::P3
    );
    assert_eq!(
        Priority::resolve(None, &["P1".into(), "urgent".into()]),
        Priority::P0
    );
    assert_eq!(Priority::resolve(None, &[]), Priority::P2);
}

#[test]
fn github_and_linear_metadata_are_read_without_trusting_incomplete_connections()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::metadata::{github_metadata, linear_metadata};
    use agent_supervisor_planning::DependencyResolution;
    use serde_json::json;
    let connection = |nodes| json!({"nodes": nodes, "pageInfo":{"hasNextPage": false}});
    let mut github = json!({"createdAt": now()?, "body":"## Goal\nReturn a stable result\n## Acceptance criteria\nThe regression test passes", "author":{"login":"acme-user"}, "assignees": connection(json!([])), "labels":connection(json!([{"name":"urgent"}])), "projectItems":connection(json!([{"fieldValueByName":{"name":"Low"}}])), "issueFieldValues":connection(json!([])), "blockedBy":connection(json!([{"number":2,"repository":{"nameWithOwner":"acme-corp/service"},"state":"CLOSED","stateReason":"NOT_PLANNED"}]))});
    let parsed = github_metadata(&github);
    assert!(parsed.complete);
    assert_eq!(parsed.priority, Priority::P3);
    assert_eq!(
        parsed.dependencies[0].resolution,
        DependencyResolution::NotPlanned
    );
    github["projectItems"] = connection(json!([]));
    github["issueFieldValues"] = connection(json!([{"name":"High", "field":{"name":"Priority"}}]));
    assert_eq!(github_metadata(&github).priority, Priority::P1);
    github["issueFieldValues"] = connection(json!([]));
    assert_eq!(github_metadata(&github).priority, Priority::P0);
    for field in [
        "assignees",
        "labels",
        "blockedBy",
        "projectItems",
        "issueFieldValues",
    ] {
        let mut truncated = github.clone();
        truncated[field]["pageInfo"]["hasNextPage"] = json!(true);
        assert!(!github_metadata(&truncated).complete, "{field}");
        truncated[field] = json!(null);
        assert!(!github_metadata(&truncated).complete, "{field}");
    }
    github["projectItems"] = connection(json!([{"fieldValueByName":{"name":"unknown"}}]));
    assert!(!github_metadata(&github).complete);
    github["projectItems"] =
        connection(json!([{"fieldValueByName":{"name":"P0"}},{"fieldValueByName":{"name":"P1"}}]));
    assert!(!github_metadata(&github).complete);
    let mut linear = json!({"createdAt":now()?, "description":"## Objective\nExpose the result\n## Validation\nRun the test", "creator":{"id":"acme-user"}, "assignee":null, "labels":connection(json!([{"name":"urgent"}])), "priority":0});
    for (native, expected) in [
        (0, Priority::P0),
        (1, Priority::P0),
        (2, Priority::P1),
        (3, Priority::P2),
        (4, Priority::P3),
    ] {
        linear["priority"] = json!(native);
        let parsed = linear_metadata(&linear);
        assert!(parsed.complete);
        assert_eq!(parsed.priority, expected);
    }
    linear["priority"] = json!(5);
    assert!(!linear_metadata(&linear).complete);
    assert!(!github_metadata(&json!({})).complete);
    Ok(())
}

#[test]
fn dependencies_wait_for_completion_and_surface_running_conflicts() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_planning::{Dependency, DependencyResolution};
    for (resolution, expected) in [
        (DependencyResolution::Open, Reason::WaitDependency),
        (DependencyResolution::Completed, Reason::Selected),
        (
            DependencyResolution::NotPlanned,
            Reason::DependencyConfirmation,
        ),
        (
            DependencyResolution::Unknown,
            Reason::DependencyConfirmation,
        ),
    ] {
        assert_eq!(
            serde_json::from_str::<Reason>("\"DEPENDENCY_OPEN\"")?,
            Reason::WaitDependency
        );
        let mut item = candidate("1")?;
        item.priority = Priority::P0;
        item.dependencies = vec![Dependency {
            key: "acme-corp/service#2".into(),
            resolution,
            forge_lookup: false,
        }];
        let mut snapshot = snapshot(vec![item]);
        assert_eq!(
            plan(&snapshot, &policy()?, &PlanState::default(), &now()?)?.items[0].reason,
            expected
        );
        snapshot.candidates[0].active_session = true;
        assert_eq!(
            plan(&snapshot, &policy()?, &PlanState::default(), &now()?)?.items[0].reason,
            if resolution == DependencyResolution::Completed {
                Reason::ActiveSession
            } else {
                Reason::RunningDependencyConflict
            }
        );
    }
    let mut blocked = candidate("1")?;
    blocked.priority = Priority::P0;
    blocked.dependencies = vec![Dependency {
        key: "acme-corp/service#2".into(),
        resolution: DependencyResolution::Open,
        forge_lookup: false,
    }];
    let ready = candidate("3")?;
    let plan_result = plan(
        &snapshot(vec![blocked, ready]),
        &policy()?,
        &PlanState::default(),
        &now()?,
    )?;
    assert_eq!(plan_result.items[0].reason, Reason::WaitDependency);
    assert!(
        plan_result.items[0]
            .explanation
            .contains("acme-corp/service#2")
    );
    assert_eq!(plan_result.items[1].reason, Reason::Selected);
    assert_eq!(plan_result.capacity.active.used, 0);
    assert_eq!(plan_result.capacity.open.used, 0);
    Ok(())
}

#[test]
fn rank_is_p0_then_ci_then_resume_then_new_priority_and_age() -> Result<(), Box<dyn Error>> {
    let mut policy = policy()?;
    policy.caps = CapacityCaps {
        active_agents: 20,
        open_tasks: 20,
        active_per_repo: 20,
        new_starts_per_pass: 20,
    };
    let mut items = vec![
        candidate("p3")?,
        candidate("p2-new")?,
        candidate("p1")?,
        candidate("resume")?,
        candidate("ci")?,
        candidate("p0")?,
        candidate("p2-old")?,
    ];
    items[0].priority = Priority::P3;
    items[2].priority = Priority::P1;
    items[3].kind = CandidateKind::Resume;
    items[4].kind = CandidateKind::CiFix;
    items[5].priority = Priority::P0;
    items[6].queued_at = Timestamp::parse("2026-12-14T14:00:00Z")?;
    let mut snapshot = snapshot(items);
    let result = plan(&snapshot, &policy, &PlanState::default(), &now()?)?;
    assert_eq!(
        result
            .selected()
            .map(|candidate| candidate.id.as_str())
            .collect::<Vec<_>>(),
        vec!["p0", "ci", "resume", "p1", "p2-old", "p2-new", "p3"]
    );
    snapshot.candidates.reverse();
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?,
        result
    );
    Ok(())
}

#[test]
fn capacity_counts_supervisor_workloads_and_open_tasks_without_manual_blocking()
-> Result<(), Box<dyn Error>> {
    let mut snapshot = snapshot(vec![candidate("1")?, candidate("2")?]);
    assert_eq!(
        plan(&snapshot, &policy()?, &PlanState::default(), &now()?)?.items[1].reason,
        Reason::RepositoryCapacity
    );
    let mut policy = policy()?;
    policy
        .repositories
        .values_mut()
        .next()
        .ok_or("rule")?
        .active_cap = Some(2);
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?.items[1].reason,
        Reason::PassCapacity
    );
    snapshot.workload = (0..6)
        .map(|id| Workload {
            work_id: format!("acme-corp/web#{id}"),
            repository: None,
            active_slots: 0,
            manual_slots: 0,
            provider_pool: None,
        })
        .collect();
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?.items[0].reason,
        Reason::OpenTaskCapacity
    );
    snapshot.candidates[0].kind = CandidateKind::Resume;
    snapshot.candidates[0].work_id = "acme-corp/web#0".into();
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?.items[0].reason,
        Reason::Selected
    );
    snapshot.candidates[0].kind = CandidateKind::CiFix;
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?.items[0].reason,
        Reason::Selected
    );
    snapshot.workload = vec![Workload {
        work_id: "supervisor".into(),
        repository: None,
        active_slots: 3,
        manual_slots: 0,
        provider_pool: None,
    }];
    assert_eq!(
        plan(&snapshot, &policy, &PlanState::default(), &now()?)?.items[0].reason,
        Reason::ActiveCapacity
    );
    let state = PlanState::default();
    snapshot.workload = vec![Workload {
        work_id: "acme-corp/service#9".into(),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    }];
    policy
        .repositories
        .values_mut()
        .next()
        .ok_or("rule")?
        .active_cap = None;
    assert_eq!(
        plan(&snapshot, &policy, &state, &now()?)?.items[0].reason,
        Reason::RepositoryCapacity
    );
    snapshot.candidates[0].work_id = "acme-corp/service#9".into();
    assert_eq!(
        plan(&snapshot, &policy, &state, &now()?)?.items[0].reason,
        Reason::Selected
    );
    snapshot.candidates[0].kind = CandidateKind::Cleanup;
    snapshot.candidates[1].repository = Some(RepositoryId::parse("acme-corp/web")?);
    policy.repositories.insert(
        snapshot.candidates[1].repository.clone().ok_or("repo")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("acme-user".into()),
            active_cap: None,
        },
    );
    let result = plan(&snapshot, &policy, &state, &now()?)?;
    assert_eq!(result.selected().count(), 2);
    Ok(())
}

#[test]
fn manual_sessions_above_limits_do_not_block_dispatch() -> Result<(), Box<dyn Error>> {
    let mut snapshot = snapshot(vec![candidate("1")?, candidate("2")?]);
    snapshot.candidates[0].active_session = true;
    let service_repo = RepositoryId::parse("acme-corp/service")?;
    let other_repo = RepositoryId::parse("other-org/other-repo")?;
    snapshot.workload = (0..8)
        .map(|id| Workload {
            work_id: format!("manual-{id}"),
            repository: Some(if id < 4 {
                service_repo.clone()
            } else {
                other_repo.clone()
            }),
            active_slots: 0,
            manual_slots: 1,
            provider_pool: None,
        })
        .collect();
    let result = plan(&snapshot, &policy()?, &PlanState::default(), &now()?)?;
    assert_eq!(result.items[0].reason, Reason::ActiveSession);
    assert_eq!(result.items[1].reason, Reason::Selected);
    assert_eq!(result.capacity.active.used, 0);
    assert_eq!(result.capacity.open.used, 0);
    assert_eq!(result.capacity.manual, 8);
    assert_eq!(
        serde_json::from_str::<Reason>("\"MANUAL_OVERFLOW\"")?,
        Reason::ManualOverflow
    );
    Ok(())
}

mod guards;
