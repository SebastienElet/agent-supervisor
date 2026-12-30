use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use agent_supervisor_domain::{
    ProviderCircuit, ProviderPoolPolicy, ProviderPoolQuota, RepositoryId, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCaps, PlanPolicy, PlanSnapshot, PlanState, Priority,
    ProfileOption, ProfileRoute, Readiness, RepositoryPolicy, RepositoryRule, StepScores,
    StepTrigger, wakeup::WakeupPolicy,
};

pub(super) type TestResult = Result<(), Box<dyn Error>>;

pub(super) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(super) fn repo(name: &str) -> Result<RepositoryId, Box<dyn Error>> {
    Ok(RepositoryId::parse(name)?)
}

pub(super) fn test_candidate(
    id: &str,
    work_id: &str,
    repo: &RepositoryId,
    now: &Timestamp,
) -> Candidate {
    Candidate {
        id: id.into(),
        work_id: work_id.into(),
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
    }
}

pub(super) const fn base_snapshot<P>(candidates: Vec<Candidate>) -> PlanSnapshot<P> {
    PlanSnapshot {
        candidates,
        workload: Vec::new(),
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: BTreeMap::new(),
    }
}

pub(super) fn single_profile_route(
    name: &str,
    pool: &str,
    quota: Option<f64>,
) -> ProfileRoute<String> {
    ProfileRoute {
        profile: Some(name.to_owned()),
        selected_name: None,
        provider_pool: Some(pool.to_owned()),
        quota_used_percent: quota,
        skipped: Vec::new(),
        options: vec![ProfileOption {
            name: name.to_owned(),
            provider_pool: pool.to_owned(),
            profile: name.to_owned(),
            quota_used_percent: quota,
            quota_detail: None,
        }],
        ordered_fallback: false,
    }
}

pub(super) fn trusted_repos(
    names: &[&str],
) -> Result<BTreeMap<RepositoryId, RepositoryRule>, Box<dyn Error>> {
    let mut repositories = BTreeMap::new();
    for name in names {
        repositories.insert(
            repo(name)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("user".into()),
                active_cap: None,
            },
        );
    }
    Ok(repositories)
}

pub(super) const fn wide_caps() -> CapacityCaps {
    CapacityCaps {
        active_agents: 5,
        open_tasks: 10,
        active_per_repo: 2,
        new_starts_per_pass: 5,
    }
}

pub(super) const fn local_pool_policy(
    active_agents: usize,
    failure_threshold: u32,
) -> ProviderPoolPolicy {
    ProviderPoolPolicy {
        active_agents: Some(active_agents),
        failure_threshold: Some(failure_threshold),
        cooldown_secs: Some(300),
        quota: ProviderPoolQuota::None,
    }
}

pub(super) struct PolicyFixture {
    pub repositories: BTreeMap<RepositoryId, RepositoryRule>,
    pub caps: CapacityCaps,
    pub provider_pools: BTreeMap<String, ProviderPoolPolicy>,
    workflow_priorities: BTreeMap<RepositoryId, BTreeMap<String, i64>>,
    linear_targets: BTreeMap<String, Vec<RepositoryId>>,
    linear_team_targets: BTreeMap<String, RepositoryId>,
    wakeup: WakeupPolicy,
}

impl PolicyFixture {
    pub(super) fn trusted(names: &[&str]) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            repositories: trusted_repos(names)?,
            caps: CapacityCaps::default(),
            provider_pools: BTreeMap::new(),
            workflow_priorities: BTreeMap::new(),
            linear_targets: BTreeMap::new(),
            linear_team_targets: BTreeMap::new(),
            wakeup: WakeupPolicy::default(),
        })
    }

    pub(super) const fn with_caps(mut self, caps: CapacityCaps) -> Self {
        self.caps = caps;
        self
    }

    pub(super) fn with_pools(mut self, pools: BTreeMap<String, ProviderPoolPolicy>) -> Self {
        self.provider_pools = pools;
        self
    }

    pub(super) fn as_policy(&self) -> PlanPolicy<'_> {
        PlanPolicy {
            only_work: None,
            repositories: &self.repositories,
            caps: self.caps,
            provider_pools: &self.provider_pools,
            step_scores: StepScores::default(),
            workflow_priorities: &self.workflow_priorities,
            linear_targets: &self.linear_targets,
            linear_team_targets: &self.linear_team_targets,
            wakeup: &self.wakeup,
        }
    }
}

#[derive(Default)]
pub(super) struct StateFixture {
    cooldowns: BTreeMap<String, Timestamp>,
    retry_after: BTreeMap<String, Timestamp>,
    pub provider_circuits: BTreeMap<String, ProviderCircuit>,
    paused_repositories: BTreeSet<RepositoryId>,
    pub handled_events: BTreeSet<String>,
    pub handled_guards: BTreeMap<String, agent_supervisor_planning::HandledGuard>,
    pub closed_ticket_starts: BTreeSet<String>,
    pub closed_ticket_guards: BTreeMap<String, agent_supervisor_planning::HandledGuard>,
    pub ignored_work: BTreeSet<String>,
}

impl StateFixture {
    pub(super) const fn as_state(&self) -> PlanState<'_> {
        PlanState {
            cooldowns: &self.cooldowns,
            retry_after: &self.retry_after,
            provider_circuits: &self.provider_circuits,
            paused_repositories: &self.paused_repositories,
            handled_events: &self.handled_events,
            handled_guards: &self.handled_guards,
            closed_ticket_starts: &self.closed_ticket_starts,
            closed_ticket_guards: &self.closed_ticket_guards,
            ignored_work: &self.ignored_work,
            wakeups: &[],
        }
    }
}
