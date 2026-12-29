#![expect(
    clippy::indexing_slicing,
    reason = "test fixtures have fixed, asserted sizes"
)]

use std::error::Error;

use agent_supervisor_planning::{Dependency, DependencyResolution, Priority, Reason};
use agent_supervisor_runtime::plan::plan;
use agent_supervisor_store::planning::PlanState;

use crate::queue_support::{candidate, now, policy, snapshot};

#[test]
fn dependencies_wait_for_completion_and_surface_running_conflicts() -> Result<(), Box<dyn Error>> {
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
