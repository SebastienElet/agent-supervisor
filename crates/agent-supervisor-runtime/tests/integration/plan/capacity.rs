#![expect(
    clippy::indexing_slicing,
    reason = "test fixtures have fixed, asserted sizes"
)]

use std::error::Error;

use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{
    CandidateKind, CapacityCaps, Reason, RepositoryPolicy, RepositoryRule, Workload,
};
use agent_supervisor_runtime::plan::plan;
use agent_supervisor_store::planning::PlanState;

use crate::queue_support::{candidate, now, policy, snapshot};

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
        Reason::Selected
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

#[test]
fn three_eligible_tickets_with_three_free_slots_all_start_in_one_pass_and_respect_caps()
-> Result<(), Box<dyn Error>> {
    let mut policy = policy()?;
    policy.caps = CapacityCaps {
        active_agents: 3,
        open_tasks: 6,
        active_per_repo: 3,
    };

    let three = snapshot(vec![candidate("1")?, candidate("2")?, candidate("3")?]);
    let three_plan = plan(&three, &policy, &PlanState::default(), &now()?)?;
    assert_eq!(
        three_plan
            .selected()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["1", "2", "3"]
    );

    let four = snapshot(vec![
        candidate("1")?,
        candidate("2")?,
        candidate("3")?,
        candidate("4")?,
    ]);

    policy.caps = CapacityCaps {
        active_agents: 3,
        open_tasks: 6,
        active_per_repo: 4,
    };
    let active_capped = plan(&four, &policy, &PlanState::default(), &now()?)?;
    assert_eq!(active_capped.selected().count(), 3);
    assert_eq!(active_capped.items[3].reason, Reason::ActiveCapacity);

    policy.caps = CapacityCaps {
        active_agents: 4,
        open_tasks: 6,
        active_per_repo: 2,
    };
    let repo_capped = plan(&four, &policy, &PlanState::default(), &now()?)?;
    assert_eq!(repo_capped.selected().count(), 2);
    assert_eq!(repo_capped.items[2].reason, Reason::RepositoryCapacity);
    assert_eq!(repo_capped.items[3].reason, Reason::RepositoryCapacity);

    policy.caps = CapacityCaps {
        active_agents: 4,
        open_tasks: 2,
        active_per_repo: 4,
    };
    let open_capped = plan(&four, &policy, &PlanState::default(), &now()?)?;
    assert_eq!(open_capped.selected().count(), 2);
    assert_eq!(open_capped.items[2].reason, Reason::OpenTaskCapacity);
    assert_eq!(open_capped.items[3].reason, Reason::OpenTaskCapacity);
    Ok(())
}
