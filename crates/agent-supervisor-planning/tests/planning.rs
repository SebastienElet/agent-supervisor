use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCaps, PlanPolicy, PlanSnapshot, PlanState, PlanningError,
    Priority, Readiness, Reason, RepositoryPolicy, RepositoryRule, StepScores, StepTrigger, plan,
    wakeup::WakeupPolicy,
};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn blocked_priority_preserves_capacity_and_diagnostics() -> Result<(), Box<dyn std::error::Error>> {
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let repo = RepositoryId::parse("example/service")?;
    let ready = Candidate {
        id: "ready".into(),
        work_id: "ready".into(),
        repository: Some(repo.clone()),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: now.clone(),
        author: Some("user".into()),
        assignees: vec![],
        labels: vec![],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: vec![],
        available: true,
    };
    let blocked = Candidate {
        id: "blocked".into(),
        work_id: "blocked".into(),
        priority: Priority::P0,
        readiness: Readiness::Blocked,
        ..ready.clone()
    };
    let mut snapshot = PlanSnapshot::<()> {
        candidates: vec![ready.clone(), blocked],
        workload: vec![],
        quota_used_percent: Some(20.0),
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
    };
    let policy = PlanPolicy {
        only_work: None,
        repositories: &BTreeMap::from([(
            repo,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("user".into()),
                active_cap: None,
            },
        )]),
        caps: CapacityCaps::default(),
        step_scores: StepScores::default(),
        workflow_priorities: &BTreeMap::new(),
        linear_targets: &BTreeMap::new(),
        wakeup: &WakeupPolicy::default(),
    };
    let state = PlanState {
        cooldowns: &BTreeMap::new(),
        retry_after: &BTreeMap::new(),
        paused_repositories: &BTreeSet::new(),
        handled_events: &BTreeSet::new(),
        ignored_work: &BTreeSet::new(),
        wakeups: &[],
    };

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
