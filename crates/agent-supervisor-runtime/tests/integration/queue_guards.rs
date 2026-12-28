use crate::queue_support;
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{
    CandidateKind, Priority, Readiness, Reason, StepTrigger, Workload,
};
use agent_supervisor_runtime::plan::plan;
use agent_supervisor_store::planning::PlanState;
use queue_support::{candidate, now, policy, review, snapshot};
use std::error::Error;

#[test]
fn review_trigger_is_distinct_from_review_results_and_ci_wait_uses_no_compute()
-> Result<(), Box<dyn Error>> {
    let mut review = review("review")?;
    review.trigger = StepTrigger::Automatic;
    let mut input = snapshot(vec![review, candidate("ticket")?]);
    let policy = policy()?;
    let state = PlanState::default();
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("review")?
            .reason,
        Reason::ReviewNotRequested
    );
    let waiting = input.candidates.first_mut().ok_or("review")?;
    waiting.trigger = queue_support::review("review")?.trigger;
    waiting.readiness = Readiness::WaitingForCi;
    input.workload.push(Workload {
        work_id: waiting.work_id.clone(),
        repository: waiting.repository.clone(),
        active_slots: 0,
        manual_slots: 0,
        provider_pool: None,
    });
    let result = plan(&input, &policy, &state, &now()?)?;
    assert_eq!(
        result.items.first().ok_or("review")?.reason,
        Reason::WaitingForCi
    );
    assert_eq!(result.selected().next().ok_or("ticket")?.id, "ticket");
    Ok(())
}

#[test]
fn blocked_p0_and_observed_human_requests_never_bypass_readiness_or_policy()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{ExternalId, Forge};
    use agent_supervisor_planning::{
        Dependency, DependencyResolution, ForgeRequest, RepositoryPolicy,
    };
    let mut p0 = review("p0")?;
    p0.priority = Priority::P0;
    p0.human_request = Some(ForgeRequest {
        forge: Forge::Github,
        id: ExternalId::parse("human-comment")?,
    });
    p0.readiness = Readiness::Blocked;
    let mut input = snapshot(vec![p0, candidate("ticket")?]);
    let mut policy = policy()?;
    let state = PlanState::default();
    let result = plan(&input, &policy, &state, &now()?)?;
    assert_eq!(result.items.first().ok_or("p0")?.reason, Reason::Blocked);
    assert_eq!(result.selected().next().ok_or("ticket")?.id, "ticket");
    let p0 = input.candidates.first_mut().ok_or("p0")?;
    p0.readiness = Readiness::Ready;
    p0.dependencies.push(Dependency {
        key: "acme-corp/service#blocked".into(),
        resolution: DependencyResolution::Open,
        forge_lookup: false,
    });
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("p0")?
            .reason,
        Reason::WaitDependency
    );
    policy
        .repositories
        .values_mut()
        .next()
        .ok_or("rule")?
        .policy = RepositoryPolicy::Observe;
    let result = plan(&input, &policy, &state, &now()?)?;
    assert!(
        result
            .items
            .iter()
            .all(|item| item.reason == Reason::Observe)
    );
    assert!(result.selected().next().is_none());
    Ok(())
}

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
fn even_human_review_requests_respect_quota_and_time_guards() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{ExternalId, Forge, Timestamp};
    use agent_supervisor_planning::ForgeRequest;
    let mut review = review("human")?;
    review.priority = Priority::P0;
    review.human_request = Some(ForgeRequest {
        forge: Forge::Github,
        id: ExternalId::parse("one-off")?,
    });
    let mut input = snapshot(vec![review]);
    let policy = policy()?;
    let mut state = PlanState::default();
    for (quota, reason) in [
        (None, Reason::QuotaUnknown),
        (Some(f64::NAN), Reason::QuotaUnknown),
        (Some(85.0), Reason::QuotaExceeded),
        (Some(84.99), Reason::Selected),
    ] {
        input.quota_used_percent = quota;
        assert_eq!(
            plan(&input, &policy, &state, &now()?)?
                .items
                .first()
                .ok_or("review")?
                .reason,
            reason
        );
    }
    let mut restricted = policy.clone();
    restricted.wakeup = restricted.wakeup.with_weekday_hours(8, 18)?;
    for day in ["2026-12-19", "2026-12-20"] {
        assert_eq!(
            plan(
                &input,
                &restricted,
                &state,
                &Timestamp::parse(format!("{day}T14:00:00Z"))?
            )?
            .items
            .first()
            .ok_or("review")?
            .reason,
            Reason::OutsideWindow
        );
    }
    state.wakeups = vec![Timestamp::parse("2026-12-15T13:50:01Z")?];
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("review")?
            .reason,
        Reason::Debounce
    );
    state.wakeups = vec![Timestamp::parse("2026-12-15T13:50:00Z")?];
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("review")?
            .reason,
        Reason::Selected
    );
    state.wakeups = ["13:10:00", "13:20:00", "13:30:00", "13:40:00"]
        .into_iter()
        .map(|time| Timestamp::parse(format!("2026-12-15T{time}Z")))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .items
            .first()
            .ok_or("review")?
            .reason,
        Reason::HourlyCap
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
    let mut review = review("review")?;
    review.readiness = Readiness::WaitingForCi;
    let state = PlanState::default();
    let mut input = snapshot(vec![review.clone(), candidate("ticket")?]);
    input.workload.push(Workload {
        work_id: review.work_id,
        repository: review.repository,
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
