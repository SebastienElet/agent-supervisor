use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::{AgentStatus, EventId, HerdrId, NonEmptyText, RepositoryId};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanPolicy, PlanSnapshot, plan},
    projection::decision_rows,
};
use agent_supervisor_store::{
    planning::PlanState,
    store::{DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode},
};

use crate::runtime_support::{herdr::blocked_agent, temp_root::TempRoot, ts};

#[test]
fn herdr_projection_respects_repository_observe_vs_dispatch_policy() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "herdr-policy-projection")?;
    let store = tmp.store(RunMode::Live);
    let now = ts("2026-12-15T14:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let obs_id = DecisionId::parse("herdr-observe")?;
    let disp_id = DecisionId::parse("herdr-dispatch")?;
    for (id, terminal) in [(&obs_id, "term_obs"), (&disp_id, "term_disp")] {
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("declared_blocked")?,
            vec![EventId::Herdr {
                terminal_id: HerdrId::parse(terminal)?,
                status: AgentStatus::Blocked,
                state_change_seq: 1,
            }],
            NonEmptyText::parse("Agent blocked")?,
            now.clone(),
        )?)?;
    }

    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        RepositoryId::parse("acme/gh-observe")?,
        RepositoryRule {
            policy: RepositoryPolicy::Observe,
            user: None,
            active_cap: None,
        },
    );
    policy.repositories.insert(
        RepositoryId::parse("acme/bb-dispatch")?,
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("acme-user".into()),
            active_cap: None,
        },
    );
    let planned = plan(
        &PlanSnapshot {
            candidates: Vec::new(),
            workload: Vec::new(),
            quota_used_percent: None,
            default_provider_pool: None,
            profile_routes: BTreeMap::new(),
            unresolved_workflow_events: BTreeMap::new(),
            non_launching_steps: BTreeMap::new(),
            review_yield_details: BTreeMap::new(),
        },
        &policy,
        &PlanState::default(),
        &now,
    )?;
    let observations = Observations {
        plan: Some(planned),
        agents: vec![
            blocked_agent("term_obs", "w1", Some("acme/gh-observe"), None)?,
            blocked_agent("term_disp", "w2", Some("acme/bb-dispatch"), None)?,
        ],
        ..Observations::default()
    };

    let rows = decision_rows(&state, &store, &now, &observations)?;
    let obs_row = rows.iter().find(|r| r.id == obs_id.as_str()).ok_or("obs")?;
    let disp_row = rows
        .iter()
        .find(|r| r.id == disp_id.as_str())
        .ok_or("disp")?;
    assert!(obs_row.observation_only);
    assert_eq!(
        obs_row.pending_blocker,
        Some("Observation only · no wake-up")
    );
    assert!(!disp_row.observation_only);
    assert_eq!(disp_row.pending_blocker, None);
    Ok(())
}
