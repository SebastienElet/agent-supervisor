#![expect(
    clippy::indexing_slicing,
    reason = "test fixtures have fixed, asserted sizes"
)]

use std::error::Error;

use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::{CandidateKind, CapacityCaps, Priority, Reason, RepositoryPolicy};
use agent_supervisor_runtime::plan::{PlanPolicy, plan};
use agent_supervisor_store::planning::PlanState;

use crate::queue_support::{candidate, now, policy, snapshot};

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
