use std::error::Error;

use agent_supervisor_domain::{ExternalId, Forge, Timestamp};
use agent_supervisor_planning::{
    Dependency, DependencyResolution, ForgeRequest, Priority, Readiness, Reason, RepositoryPolicy,
    StepTrigger, Workload,
};
use agent_supervisor_runtime::plan::plan;
use agent_supervisor_store::planning::PlanState;

use crate::queue_support::{candidate, now, policy, review, snapshot};

#[test]
fn review_trigger_is_distinct_from_review_results_and_ci_wait_uses_no_compute()
-> Result<(), Box<dyn Error>> {
    let mut review_item = review("review")?;
    review_item.trigger = StepTrigger::Automatic;
    let mut input = snapshot(vec![review_item, candidate("ticket")?]);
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
    waiting.trigger = review("review")?.trigger;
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
fn even_human_review_requests_respect_quota_and_time_guards() -> Result<(), Box<dyn Error>> {
    let mut review_item = review("human")?;
    review_item.priority = Priority::P0;
    review_item.human_request = Some(ForgeRequest {
        forge: Forge::Github,
        id: ExternalId::parse("one-off")?,
    });
    let mut input = snapshot(vec![review_item]);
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
