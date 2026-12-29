use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::{ExternalId, Forge, RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, ForgeRequest, Priority, Readiness, RepositoryPolicy, RepositoryRule,
    StepTrigger,
};
use agent_supervisor_runtime::plan::{PlanPolicy, PlanSnapshot};

use crate::runtime_support::ts;

pub(crate) fn now() -> Result<Timestamp, Box<dyn Error>> {
    ts("2026-12-15T14:00:00Z")
}

pub(crate) fn policy() -> Result<PlanPolicy, Box<dyn Error>> {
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

pub(crate) fn candidate(id: &str) -> Result<Candidate, Box<dyn Error>> {
    Ok(Candidate {
        id: id.into(),
        work_id: format!("acme-corp/service#{id}"),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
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

pub(crate) const fn snapshot(candidates: Vec<Candidate>) -> PlanSnapshot {
    PlanSnapshot {
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: BTreeMap::new(),
        candidates,
        workload: vec![],
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
    }
}

pub(crate) fn review(id: &str) -> Result<Candidate, Box<dyn Error>> {
    let mut item = candidate(id)?;
    item.kind = CandidateKind::Review;
    item.issue = false;
    item.trigger = StepTrigger::ReviewRequested {
        request: ForgeRequest {
            forge: Forge::Github,
            id: ExternalId::parse(format!("request-{id}"))?,
        },
    };
    Ok(item)
}
