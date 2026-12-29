use std::error::Error;

use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{CandidateKind, Readiness, Reason, Workload};
use agent_supervisor_runtime::plan::plan;
use agent_supervisor_store::planning::PlanState;

use crate::queue_support::{candidate, now, policy, review, snapshot};

#[test]
fn review_and_resume_respect_active_open_and_repository_capacity() -> Result<(), Box<dyn Error>> {
    let mut input = snapshot(vec![review("review")?, candidate("ticket")?]);
    let policy = policy()?;
    let state = PlanState::default();
    input.workload = (0..3)
        .map(|id| Workload {
            work_id: format!("supervisor-{id}"),
            repository: None,
            active_slots: 1,
            manual_slots: 0,
            provider_pool: None,
        })
        .collect();
    assert!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .iter()
            .all(|item| item.reason == Reason::ActiveCapacity)
    );
    input.workload = (0..6)
        .map(|id| Workload {
            work_id: format!("open-{id}"),
            repository: None,
            active_slots: 0,
            manual_slots: 0,
            provider_pool: None,
        })
        .collect();
    assert!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .iter()
            .all(|item| item.reason == Reason::OpenTaskCapacity)
    );
    let resume = input.candidates.first_mut().ok_or("review")?;
    resume.kind = CandidateKind::Resume;
    resume.work_id = "open-0".into();
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .selected()
            .next()
            .ok_or("resume")?
            .id,
        "review"
    );
    input.workload.push(Workload {
        work_id: "busy".into(),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    });
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("resume")?
            .reason,
        Reason::RepositoryCapacity
    );
    Ok(())
}

#[test]
fn starting_and_blocked_slots_are_held_until_a_controlled_resume() -> Result<(), Box<dyn Error>> {
    let mut resume = candidate("resume")?;
    resume.kind = CandidateKind::Resume;
    let mut input = snapshot(vec![resume, candidate("ticket")?]);
    let repository = RepositoryId::parse("acme-corp/service")?;
    let state = PlanState::default();
    input.candidates.first_mut().ok_or("resume")?.active_session = true;
    input.workload.push(Workload {
        work_id: input.candidates.first().ok_or("resume")?.work_id.clone(),
        repository: Some(repository),
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    });
    input.workload.push(Workload {
        work_id: "unknown-1".into(),
        repository: None,
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    });
    input.workload.push(Workload {
        work_id: "supervisor-2".into(),
        repository: None,
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    });
    let policy = policy()?;
    let held = state.clone();
    let first = plan(&input, &policy, &state, &now()?)?;
    assert_eq!(
        first.items.first().ok_or("resume")?.reason,
        Reason::ActiveSession
    );
    assert_eq!(
        first.items.last().ok_or("ticket")?.reason,
        Reason::ActiveCapacity
    );
    assert_eq!(state, held);
    let resume = input.candidates.first_mut().ok_or("resume")?;
    resume.resume_authorized = true;
    resume.active_session = false;
    resume.readiness = Readiness::Blocked;
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("resume")?
            .reason,
        Reason::Blocked
    );
    input.candidates.first_mut().ok_or("resume")?.readiness = Readiness::Ready;
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .selected()
            .next()
            .ok_or("resume")?
            .id,
        "resume"
    );
    assert_eq!(state, held);
    Ok(())
}

#[test]
fn a_waiting_review_keeps_its_open_task_and_can_start_when_ci_finishes()
-> Result<(), Box<dyn Error>> {
    let mut review_item = review("review")?;
    review_item.readiness = Readiness::WaitingForCi;
    let state = PlanState::default();
    let mut input = snapshot(vec![review_item.clone(), candidate("ticket")?]);
    input.workload.push(Workload {
        work_id: review_item.work_id,
        repository: review_item.repository,
        active_slots: 0,
        manual_slots: 0,
        provider_pool: None,
    });
    let policy = policy()?;
    let waiting = plan(&input, &policy, &state, &now()?)?;
    assert_eq!(
        waiting.items.first().ok_or("review")?.reason,
        Reason::WaitingForCi
    );
    assert_eq!(waiting.selected().next().ok_or("ticket")?.id, "ticket");
    input.candidates.first_mut().ok_or("review")?.readiness = Readiness::Ready;
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .selected()
            .next()
            .ok_or("review")?
            .id,
        "review"
    );
    Ok(())
}

#[test]
fn linear_sessions_hold_the_target_repository() -> Result<(), Box<dyn Error>> {
    let mut policy = policy()?;
    let repository = RepositoryId::parse("acme-corp/service")?;
    policy
        .linear_targets
        .insert("ACME-1".into(), vec![repository.clone()]);
    let mut input = snapshot(vec![review("review")?]);
    input.workload.push(Workload {
        work_id: "ACME-1".into(),
        repository: None,
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    });
    let state = PlanState::default();
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("review")?
            .reason,
        Reason::RepositoryCapacity
    );
    policy.linear_targets.clear();
    input.workload.first_mut().ok_or("workload")?.repository = Some(repository);
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("review")?
            .reason,
        Reason::RepositoryCapacity
    );
    Ok(())
}
