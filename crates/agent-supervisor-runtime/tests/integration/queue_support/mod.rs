use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, RepositoryPolicy, RepositoryRule,
};
use agent_supervisor_runtime::plan::{PlanPolicy, PlanSnapshot};
use std::{collections::BTreeMap, error::Error};
pub fn now() -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse("2026-12-15T14:00:00Z")?)
}
pub fn policy() -> Result<PlanPolicy, Box<dyn Error>> {
    Ok(PlanPolicy {
        repositories: BTreeMap::from([(
            RepositoryId::parse("acme-corp/service")?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("acme-user".into()),
                active_cap: None,
            },
        )]),
        ..PlanPolicy::default()
    })
}
pub fn candidate(id: &str) -> Result<Candidate, Box<dyn Error>> {
    Ok(Candidate {
        id: id.into(),
        work_id: format!("acme-corp/service#{id}"),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        human_request: None,
        trigger: agent_supervisor_planning::StepTrigger::Automatic,
        readiness: agent_supervisor_planning::Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: now()?,
        author: Some("acme-user".into()),
        assignees: vec![],
        labels: vec![],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: vec![],
        available: true,
    })
}
pub const fn snapshot(candidates: Vec<Candidate>) -> PlanSnapshot {
    PlanSnapshot {
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: std::collections::BTreeMap::new(),
        candidates,
        workload: vec![],
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
    }
}

pub fn review(id: &str) -> Result<Candidate, Box<dyn Error>> {
    let mut item = candidate(id)?;
    item.kind = CandidateKind::Review;
    item.issue = false;
    item.trigger = agent_supervisor_planning::StepTrigger::ReviewRequested {
        request: agent_supervisor_planning::ForgeRequest {
            forge: agent_supervisor_domain::Forge::Github,
            id: agent_supervisor_domain::ExternalId::parse(format!("request-{id}"))?,
        },
    };
    Ok(item)
}
