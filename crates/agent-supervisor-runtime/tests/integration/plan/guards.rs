#![expect(
    clippy::indexing_slicing,
    reason = "test fixtures have fixed, asserted sizes"
)]

use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::{Priority, Reason, StepTrigger};
use agent_supervisor_runtime::plan::{PlanSnapshot, plan};
use agent_supervisor_store::planning::PlanState;

use crate::queue_support::{candidate, now, policy, snapshot};

#[test]
fn p0_ticket_start_respects_quota_calendar_and_hourly_limits() -> Result<(), Box<dyn Error>> {
    let mut item = candidate("1")?;
    item.priority = Priority::P0;
    item.trigger = StepTrigger::IssueStart;
    let mut snapshot = snapshot(vec![item]);
    for (used, expected) in [
        (None, Reason::QuotaUnknown),
        (Some(f64::NAN), Reason::QuotaUnknown),
        (Some(-1.0), Reason::QuotaUnknown),
        (Some(85.0), Reason::QuotaExceeded),
        (Some(100.0), Reason::QuotaExceeded),
        (Some(84.99), Reason::Selected),
    ] {
        snapshot.quota_used_percent = used;
        assert_eq!(
            plan(&snapshot, &policy()?, &PlanState::default(), &now()?)?.items[0].reason,
            expected
        );
    }
    snapshot.quota_used_percent = Some(10.0);
    let mut restricted = policy()?;
    restricted.wakeup = restricted.wakeup.with_weekday_hours(8, 18)?;
    for raw in ["2026-12-18T22:00:00Z", "2026-12-19T14:00:00Z"] {
        let at = Timestamp::parse(raw)?;
        assert_eq!(
            plan(&snapshot, &policy()?, &PlanState::default(), &at)?.items[0].reason,
            Reason::Selected
        );
        assert_eq!(
            plan(&snapshot, &restricted, &PlanState::default(), &at)?.items[0].reason,
            Reason::OutsideWindow
        );
    }
    let mut state = PlanState {
        wakeups: vec![Timestamp::parse("2026-12-15T13:50:01Z")?],
        ..PlanState::default()
    };
    assert_eq!(
        plan(&snapshot, &policy()?, &state, &now()?)?.items[0].reason,
        Reason::Selected
    );
    snapshot.candidates.push(candidate("2")?);
    let mixed = plan(&snapshot, &policy()?, &state, &now()?)?;
    assert_eq!(mixed.items[0].reason, Reason::Selected);
    assert_eq!(mixed.items[1].reason, Reason::Debounce);
    state.wakeups = ["13:01:00", "13:20:00", "13:30:00", "13:59:00"]
        .into_iter()
        .map(|time| Timestamp::parse(format!("2026-12-15T{time}Z")))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        plan(&snapshot, &policy()?, &state, &now()?)?.items[0].reason,
        Reason::HourlyCap
    );
    Ok(())
}

#[test]
fn durable_controls_and_duplicate_inputs_have_explicit_results() -> Result<(), Box<dyn Error>> {
    let item = candidate("1")?;
    let snapshot = snapshot(vec![item.clone()]);
    let mut state = PlanState::default();
    state
        .paused_repositories
        .insert(item.repository.clone().ok_or("repo")?);
    assert_eq!(
        plan(&snapshot, &policy()?, &state, &now()?)?.items[0].reason,
        Reason::Paused
    );
    state.paused_repositories.clear();
    state.handled_events.insert(item.id.clone());
    assert_eq!(
        plan(&snapshot, &policy()?, &state, &now()?)?.items[0].reason,
        Reason::Handled
    );
    state.handled_events.clear();
    let future = Timestamp::parse("2026-12-15T15:00:00Z")?;
    state.cooldowns.insert(item.work_id.clone(), future.clone());
    assert_eq!(
        plan(&snapshot, &policy()?, &state, &now()?)?.items[0].reason,
        Reason::Cooldown
    );
    state.cooldowns.clear();
    state.retry_after.insert(item.work_id.clone(), future);
    assert_eq!(
        plan(&snapshot, &policy()?, &state, &now()?)?.items[0].reason,
        Reason::Retry
    );
    assert!(
        plan(
            &PlanSnapshot {
                profile_routes: BTreeMap::new(),
                candidates: vec![item.clone(), item],
                ..snapshot
            },
            &policy()?,
            &state,
            &now()?
        )
        .is_err()
    );
    Ok(())
}
