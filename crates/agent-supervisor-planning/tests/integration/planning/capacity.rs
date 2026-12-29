use std::collections::BTreeMap;

use agent_supervisor_domain::{ProviderPoolPolicy, ProviderPoolQuota};
use agent_supervisor_planning::{
    Candidate, PlanningError, Priority, Readiness, Reason, Workload, plan,
};

use super::support::{
    PolicyFixture, StateFixture, TestResult, base_snapshot, repo, single_profile_route,
    test_candidate, ts,
};

#[test]
fn blocked_priority_preserves_capacity_and_diagnostics() -> TestResult {
    let now = ts("2026-12-15T14:00:00Z")?;
    let service = repo("example/service")?;
    let ready = test_candidate("ready", "ready", &service, &now);
    let blocked = Candidate {
        id: "blocked".into(),
        work_id: "blocked".into(),
        priority: Priority::P0,
        readiness: Readiness::Blocked,
        ..ready.clone()
    };
    let mut snapshot = base_snapshot::<()>(vec![ready.clone(), blocked]);
    let policy_fixture = PolicyFixture::trusted(&["example/service"])?;
    let state_fixture = StateFixture::default();
    let policy = policy_fixture.as_policy();
    let state = state_fixture.as_state();

    let result = plan(&snapshot, &policy, &state, &now)?;
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| (item.reason, item.explanation.as_str()))
            .collect::<Vec<_>>(),
        [(Reason::Blocked, "BLOCKED"), (Reason::Selected, "READY")]
    );
    snapshot.candidates.reverse();
    assert_eq!(result, plan(&snapshot, &policy, &state, &now)?);

    snapshot.candidates.push(ready);
    assert!(matches!(
        plan(&snapshot, &policy, &state, &now),
        Err(PlanningError::InvalidConfig {
            reason: "planning candidate identities must be unique"
        })
    ));
    Ok(())
}

#[test]
fn manual_sessions_are_reported_separately_and_never_reduce_supervisor_capacity() -> TestResult {
    let now = ts("2026-12-15T14:00:00Z")?;
    let service = repo("example/service")?;
    let other_repo = repo("other/repo")?;
    let mut ticket_a = test_candidate("ticket-a", "example/service#1", &service, &now);
    ticket_a.active_session = true;
    let ticket_b = test_candidate("ticket-b", "example/service#2", &service, &now);
    let mut workload: Vec<_> = (0..8)
        .map(|index| Workload {
            work_id: if index == 0 {
                "example/service#1".into()
            } else {
                format!("session:manual-{index}")
            },
            repository: Some(if index < 4 {
                service.clone()
            } else {
                other_repo.clone()
            }),
            active_slots: 0,
            manual_slots: 1,
            provider_pool: None,
        })
        .collect();
    workload.push(Workload {
        work_id: "example/service#1".into(),
        repository: Some(service.clone()),
        active_slots: 0,
        manual_slots: 0,
        provider_pool: None,
    });
    let mut snapshot = base_snapshot::<()>(vec![ticket_a, ticket_b]);
    snapshot.workload = workload;
    let policy_fixture = PolicyFixture::trusted(&["example/service"])?;
    let state_fixture = StateFixture::default();

    let result = plan(
        &snapshot,
        &policy_fixture.as_policy(),
        &state_fixture.as_state(),
        &now,
    )?;
    assert_eq!(result.capacity.active.used, 0);
    assert_eq!(result.capacity.manual, 8);
    assert_eq!(result.capacity.open.used, 1);
    assert_eq!(
        result.capacity.repositories.get(&service).map(|c| c.used),
        Some(0)
    );
    assert!(!result.capacity.repositories.contains_key(&other_repo));
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| (item.candidate.id.as_str(), item.reason))
            .collect::<Vec<_>>(),
        [
            ("ticket-a", Reason::ActiveSession),
            ("ticket-b", Reason::Selected),
        ]
    );
    Ok(())
}

#[test]
fn running_session_and_reservation_for_same_work_are_counted_once() -> TestResult {
    let now = ts("2026-12-15T14:00:00Z")?;
    let repo_a = repo("acme/api")?;
    let repo_b = repo("acme/web")?;
    let oss = test_candidate("cand-b", "acme/web#2", &repo_b, &now);
    let policy_fixture =
        PolicyFixture::trusted(&["acme/api", "acme/web"])?.with_pools(BTreeMap::from([(
            "local".to_owned(),
            ProviderPoolPolicy {
                active_agents: Some(2),
                failure_threshold: None,
                cooldown_secs: None,
                quota: ProviderPoolQuota::None,
            },
        )]));
    let state_fixture = StateFixture::default();
    let active_work = || Workload {
        work_id: "acme/api#1".into(),
        repository: Some(repo_a.clone()),
        active_slots: 1,
        manual_slots: 0,
        provider_pool: Some("local".into()),
    };
    let mut snapshot = base_snapshot(vec![oss]);
    snapshot.workload = vec![active_work(), active_work()];
    snapshot.profile_routes =
        BTreeMap::from([("cand-b".into(), single_profile_route("oss", "local", None))]);

    let result = plan(
        &snapshot,
        &policy_fixture.as_policy(),
        &state_fixture.as_state(),
        &now,
    )?;
    assert_eq!(result.capacity.active.used, 1);
    assert_eq!(
        result
            .capacity
            .provider_pools
            .get("local")
            .map(|pool| (pool.used, pool.limit)),
        Some((1, Some(2)))
    );
    assert_eq!(
        result.items.first().map(|item| item.reason),
        Some(Reason::Selected)
    );
    Ok(())
}
